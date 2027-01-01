use crate::{
    access::ClientScope,
    config::{AppConfig, Protocol, Provider},
    endpoint::Operation,
    protocol::ApiError,
    routing::{Candidate, HealthSnapshot, Router as ModelRouter},
    sse,
    stats::{InFlight, Stats},
};
use anyhow::{Context, Result};
use axum::{
    Extension, Json, Router,
    body::{Body, to_bytes},
    extract::{Path, Request, State},
    http::HeaderMap,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use bytes::Bytes;
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::{
    convert::Infallible,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    sync::{Arc, Mutex, RwLock, atomic::Ordering::Relaxed},
    time::{Duration, SystemTime},
};
use tokio::{
    net::TcpListener,
    sync::Semaphore,
    task::JoinHandle,
    time::{Instant, timeout, timeout_at},
};
use tokio_util::sync::CancellationToken;

mod background;
pub use background::run_response_worker;
mod clock;
mod reason;
mod transport;

/// Apply the gateway's socket and idle limits to other loopback HTTP listeners.
pub fn bounded_listener(listener: TcpListener) -> impl axum::serve::Listener<Addr = SocketAddr> {
    transport::Incoming::new(listener)
}
pub(crate) mod ws;

const MAX_RESPONSE: usize = 16 * 1024 * 1024;
const MAX_IMAGE_RESPONSE: usize = 64 * 1024 * 1024;

// The hosted deadline governs model work. Leave the regular timeout as
// grace for an in-progress step and delivery of the final event.
const PERSISTENT_WINDOW: Duration = Duration::from_secs(24 * 60 * 60);

#[cfg(test)]
#[path = "gateway_checks.rs"]
mod checks;

/// A managed listener takes one immutable configuration per request, including
/// the entire lifetime of any streamed response.
#[derive(Clone)]
pub struct Live(Arc<RwLock<Arc<Gateway>>>);

/// Late results from a stream which survived a reload are relevant only
/// when both the credential and the route still identify the same upstream.
pub(crate) struct Successor(
    std::sync::Weak<RwLock<Arc<Gateway>>>,
    Option<std::sync::Weak<crate::plugins::Plugins>>,
);
impl Successor {
    pub fn record(&self, c: &Candidate, f: impl FnOnce(&mut ModelRouter)) {
        let Some(live) = self.0.upgrade() else { return };
        let next = live.read().unwrap().clone();
        if let Some(packages) = &self.1
            && !packages
                .upgrade()
                .zip(next.plugins.as_ref())
                .is_some_and(|(a, b)| a.same_channel(b, &c.provider))
        {
            return;
        }
        if next.config.providers.contains(&c.provider)
            && next.config.routes.iter().any(|r| {
                r.id == c.route.id
                    && r.provider_id == c.route.provider_id
                    && r.upstream_model == c.route.upstream_model
                    && r.public_model == c.route.public_model
            })
        {
            f(&mut next.router.lock().unwrap());
        }
    }
}
impl axum::extract::FromRef<Live> for Arc<Gateway> {
    fn from_ref(live: &Live) -> Self {
        live.0.read().unwrap().clone()
    }
}

pub struct Service {
    tailscale_ip: std::sync::OnceLock<Ipv4Addr>,
    response_store: std::sync::OnceLock<Arc<background::Journal>>,
    pub access: Arc<crate::access::Access>,
    plugins: RwLock<Arc<crate::plugins::Plugins>>,
    pub inventory: crate::cpa::Inventory,
    codex: transport::Catalog,
    admission: Mutex<()>,
}
impl Service {
    /// The managed server can opt in to one additional inference socket.
    /// Do not inherit this from an imported config or a mutable web setting.
    pub fn enable_tailscale(&self, ip: Ipv4Addr) -> Result<()> {
        anyhow::ensure!(
            matches!(ip.octets(), [100, 64..=127, _, _]),
            "KUROUTER_TAILSCALE_IP requires an address in 100.64.0.0/10"
        );
        self.tailscale_ip
            .set(ip)
            .map_err(|_| anyhow::anyhow!("Tailscale listener already configured"))
    }

    /// Use the live gateway port even if a new port has been saved for the next start.
    pub fn tailscale_address(&self, port: u16) -> Option<SocketAddrV4> {
        self.tailscale_ip.get().map(|ip| SocketAddrV4::new(*ip, port))
    }

    // Enabled by kurouter run/web. Standalone library callers do
    // not implicitly launch a binary or take ownership of a manager's jobs.
    pub fn enable_response_storage(
        &self,
        store: Arc<crate::Store>,
        channels: Option<std::path::PathBuf>,
        observer: Option<std::path::PathBuf>,
        no_refresh: bool,
    ) -> Result<()> {
        let journal =
            background::Journal::open(store, self.access.clone(), channels, observer, no_refresh)?;
        self.response_store
            .set(Arc::new(journal))
            .map_err(|_| anyhow::anyhow!("Response journal already open"))
    }
    pub fn plugins(&self) -> Arc<crate::plugins::Plugins> {
        self.plugins.read().unwrap().clone()
    }
    pub fn replace_channels(&self, next: Arc<crate::plugins::Plugins>) {
        *self.plugins.write().unwrap() = next;
    }
    pub fn new(access: Arc<crate::access::Access>, plugins: crate::plugins::Plugins) -> Arc<Self> {
        Self::with_inventory(access, plugins, Default::default())
    }
    pub fn with_inventory(
        access: Arc<crate::access::Access>,
        plugins: crate::plugins::Plugins,
        inventory: crate::cpa::Inventory,
    ) -> Arc<Self> {
        Arc::new(Self {
            tailscale_ip: Default::default(),
            response_store: Default::default(),
            access,
            plugins: RwLock::new(Arc::new(plugins)),
            inventory,
            codex: Default::default(),
            admission: Mutex::default(),
        })
    }
}

struct Dispatch {
    job: Option<Arc<background::Job>>,
    inference: crate::protocol::Request,
    operation: Operation,
    session: Option<String>,
    headers: HeaderMap,
    deadline: Instant,
    active: Option<transport::Active>,
    in_flight: InFlight,
    request_id: String,
}

pub struct Gateway {
    responses: Arc<background::Registry>,
    plugins: Option<Arc<crate::plugins::Plugins>>,
    pub config: AppConfig,
    pub stats: Arc<Stats>,
    client: reqwest::Client,
    router: Mutex<ModelRouter>,
    permits: Arc<Semaphore>,
    shutdown: CancellationToken,
    accounts: Option<Arc<crate::oauth::Accounts>>,
}

pub struct RunningGateway {
    pub wsl: crate::wsl::Links,
    pub gateway: Arc<Gateway>,
    pub address: SocketAddr,
    task: Option<JoinHandle<Result<()>>>,
    connections: Arc<Semaphore>,
}

/// Finds out whether a gateway still answers, without holding it.
pub struct Pulse {
    address: SocketAddr,
    connections: Arc<Semaphore>,
    gateway: Arc<Gateway>,
}
impl Pulse {
    pub async fn answers(self) -> bool {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let Self { address, connections, gateway } = self;
        // A lock which nobody returns stops every request, but not this check.
        if tokio::task::spawn_blocking(move || drop(gateway.router.lock())).await.is_err() {
            return false;
        }
        // Another connection would only wait for one of the open ones.
        if connections.available_permits() == 0 {
            return true;
        }
        let ask = async {
            let mut stream = tokio::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, address.port())).await?;
            stream.write_all(b"GET /healthz HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n").await?;
            let mut head = [0; 12];
            stream.read_exact(&mut head).await?;
            std::io::Result::Ok(head.ends_with(b" 200"))
        };
        ask.await.unwrap_or(false)
    }
}

impl Gateway {
    pub async fn start(config: AppConfig) -> Result<RunningGateway> {
        anyhow::ensure!(
            config.providers.iter().all(|p| p.oauth_account.is_none()),
            "OAuth routes require account storage"
        );
        Self::start_inner(config, None, Default::default(), None)
            .await
            .map(|p| p.0)
    }

    pub async fn start_with_accounts(
        config: AppConfig,
        accounts: Arc<crate::oauth::Accounts>,
    ) -> Result<RunningGateway> {
        Self::start_managed(config, accounts, None)
            .await
            .map(|p| p.0)
    }

    pub async fn start_managed(
        config: AppConfig,
        accounts: Arc<crate::oauth::Accounts>,
        service: Option<Arc<Service>>,
    ) -> Result<(RunningGateway, Live)> {
        let store = accounts.store.clone();
        let standalone = service.is_none();
        let (config, prices, scope) = tokio::task::spawn_blocking(move || {
            let scope = if standalone {
                store.standalone_scope(&crate::config::resolve_secret(&config.gateway_key)?)?
            } else {
                Default::default()
            };
            Ok::<_, anyhow::Error>((config, store.load_model_prices()?, scope))
        }).await??;
        let mut config = Self::attach(config, &accounts).await?;
        // Include routes materialized for new accounts. Keep disabled routes
        // in place so syncing the shared catalog cannot recreate them.
        if !scope.unrestricted() {
            for r in &mut config.routes {
                r.enabled &= config.providers.iter()
                    .any(|p| p.id == r.provider_id && scope.allows(p, &r.public_model));
            }
        }
        Self::start_inner(config, Some(accounts), prices, service).await
    }

    async fn attach(mut config: AppConfig, accounts: &crate::oauth::Accounts) -> Result<AppConfig> {
        let summaries = accounts.list().await?;
        let (stored_providers, stored_routes) = (config.providers.len(), config.routes.len());
        config.sync_official_models()?;
        for account in &summaries {
            if config
                .official_models
                .iter()
                .any(|model| model.kind == account.kind)
            {
                config.attach_official_account(account)?;
            }
        }
        // Routes materialized solely for this runtime must have the same
        // identity in another process and after restart. Never rewrite a
        // saved provider/route id or match a different account by alias.
        fn runtime_id(parts: &[&str]) -> String {
            let material = serde_json::to_vec(parts).expect("string tuple");
            let hash = ring::digest::digest(&ring::digest::SHA256, &material);
            hash.as_ref()[..12]
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect()
        }
        for p in config
            .providers
            .iter_mut()
            .skip(stored_providers)
            .filter(|p| p.protocol == Protocol::Responses)
        {
            let Some(account) = p.oauth_account.as_deref() else {
                continue;
            };
            let id = runtime_id(&["chatgpt-provider", account]);
            for r in config
                .routes
                .iter_mut()
                .skip(stored_routes)
                .filter(|r| r.provider_id == p.id)
            {
                r.provider_id = id.clone();
            }
            p.id = id;
        }
        for r in config.routes.iter_mut().skip(stored_routes) {
            if config.providers.iter().any(|p| {
                p.id == r.provider_id
                    && p.protocol == Protocol::Responses
                    && p.oauth_account.is_some()
            }) {
                r.id = runtime_id(&[
                    "chatgpt-route",
                    &r.provider_id,
                    &r.public_model,
                    &r.upstream_model,
                ]);
            }
        }
        for provider in &config.providers {
            if let Some(id) = &provider.oauth_account {
                let account = summaries
                    .iter()
                    .find(|a| &a.id == id)
                    .context("供应商引用的官方账号已删除，请更新配置")?;
                anyhow::ensure!(
                    matches!(
                        (account.kind, provider.protocol),
                        (crate::oauth::AccountKind::Chatgpt, Protocol::Responses)
                            | (crate::oauth::AccountKind::Antigravity, Protocol::Gemini)
                    ),
                    "官方账号与供应商协议不匹配"
                );
            }
        }
        Ok(config)
    }

    pub async fn prepare_plugin(
        config: AppConfig,
        accounts: &crate::oauth::Accounts,
        service: &Service,
        pending: &crate::plugins::Pending,
    ) -> Result<AppConfig> {
        Self::prepare(
            Self::attach(config, accounts).await?,
            Some(service),
            Some(pending),
            Some(&service.plugins()),
        )
    }

    fn prepare(
        mut config: AppConfig,
        service: Option<&Service>,
        pending: Option<&crate::plugins::Pending>,
        plugins: Option<&crate::plugins::Plugins>,
    ) -> Result<AppConfig> {
        config.validate()?;
        config.sync_official_models()?;
        if let Some(p) = plugins {
            p.apply_packages(&mut config)?;
        }
        let mut config = config.resolve_environment()?;
        if let Some(service) = service {
            anyhow::ensure!(
                service.access.valid_default(&config.gateway_key),
                "默认 API Key 与管理密钥、其他 API Key 或已撤销的记录冲突"
            );
            plugins
                .context("缺少渠道快照")?
                .attach(&mut config, pending)?;
        }
        Ok(config)
    }

    async fn start_inner(
        config: AppConfig,
        accounts: Option<Arc<crate::oauth::Accounts>>,
        prices: crate::pricing::ModelPrices,
        service: Option<Arc<Service>>,
    ) -> Result<(RunningGateway, Live)> {
        let plugins = service.as_ref().map(|s| s.plugins());
        let config = Self::prepare(config, service.as_deref(), None, plugins.as_deref())?;
        let ip = crate::config::listen_address()?;
        let address = SocketAddr::from((ip, config.settings.port));
        let listener = TcpListener::bind(address)
            .await
            .context("Cannot bind gateway port; another instance may be running")?;
        let mut incoming = transport::Incoming::new(listener);
        // Listening everywhere already includes the Tailscale address.
        let direct = service.as_ref().filter(|_| ip.is_loopback());
        if let Some(addr) = direct.and_then(|s| s.tailscale_address(address.port())) {
            incoming
                .bind_tailscale(addr)
                .context("Cannot bind Tailscale inference socket")?;
        }
        let client = match &accounts {
            Some(accounts) => accounts.client.clone(),
            None => http_client()?,
        };
        let stats = Arc::new(Stats::default());
        stats.set_model_prices(prices);
        if let Some(access) = service.as_ref().map(|s| s.access.clone()) {
            let saved = tokio::task::spawn_blocking(move || {
                access.history(Default::default(), crate::stats::RECENT_LIMIT)
            })
            .await?;
            match saved {
                Ok(history) => stats.restore_recent(history.records),
                Err(_) => tracing::warn!("Request history unavailable"),
            }
        }
        let gateway = Arc::new(Self {
            responses: Arc::new(background::Registry::with_store(
                service
                    .as_ref()
                    .and_then(|s| s.response_store.get())
                    .cloned(),
            )),
            plugins,
            permits: Arc::new(Semaphore::new(if service.is_some() {
                256
            } else {
                config.settings.max_concurrent
            })),
            config,
            stats,
            client,
            router: Mutex::new(ModelRouter::default()),
            shutdown: CancellationToken::new(),
            accounts,
        });
        gateway.responses.recover(&gateway, true).await?;
        let live = Live(Arc::new(RwLock::new(gateway.clone())));
        let sockets = ws::Connections::default();
        let mut app = Router::<Live>::new()
            .route("/healthz", get(|| async { Json(json!({"status":"ok"})) }))
            .route("/v1/models", get(models))
            .route("/v1/models/{*model}", get(models))
            .route("/v1beta/models", get(models))
            .route("/v1/chat/completions", post(chat))
            .route("/v1/messages", post(messages))
            .route("/v1/messages/count_tokens", post(messages))
            .route("/v1/responses/compact", post(responses))
            .route(
                "/backend-api/codex/responses",
                post(responses).get(ws::upgrade),
            )
            .route("/backend-api/codex/responses/compact", post(responses))
            .route("/v1/images/generations", post(responses))
            .route("/v1/images/edits", post(responses))
            .route("/backend-api/codex/images/generations", post(responses))
            .route("/backend-api/codex/images/edits", post(responses))
            .route("/v1/responses", post(responses).get(ws::upgrade))
            .route(
                "/v1/responses/{id}",
                get(background::control).delete(background::control),
            )
            .route("/v1/responses/{id}/cancel", post(background::control))
            .route(
                "/backend-api/codex/responses/{id}",
                get(background::control).delete(background::control),
            )
            .route(
                "/backend-api/codex/responses/{id}/cancel",
                post(background::control),
            )
            .route("/v1beta/models/{*action}", get(models).post(gemini))
            .fallback(unknown)
            .method_not_allowed_fallback(wrong_method)
            .layer(Extension(sockets.clone()))
            .with_state(live.clone());
        if let Some(service) = service {
            app = app.layer(Extension(service));
        }
        let connections = incoming.slots.clone();
        let shutdown = gateway.shutdown.clone();
        let responses = gateway.responses.clone();
        responses.start(shutdown.clone(), &live);
        let task = tokio::spawn(async move {
            let result = axum::serve(
                incoming,
                app.into_make_service_with_connect_info::<transport::Activity>(),
            )
            .with_graceful_shutdown(shutdown.clone().cancelled_owned())
            .await;
            shutdown.cancel();
            responses.drain().await;
            sockets.drain().await;
            result.context("Gateway listener failed")
        });
        Ok((
            RunningGateway {
                wsl: crate::wsl::Links::default(),
                gateway,
                address,
                task: Some(task),
                connections,
            },
            live,
        ))
    }

    pub async fn published_models(&self) -> Result<Vec<String>, ApiError> {
        self.models_for(None, &[], &ClientScope::default()).await
    }
    async fn models_for(
        &self,
        protocol: Option<Protocol>,
        codex_rows: &[Value],
        scope: &ClientScope,
    ) -> Result<Vec<String>, ApiError> {
        // Codex keeps dedicated image models as hidden metadata. Never
        // publish them as selectable text models or restore a disabled route.
        let hidden_images: std::collections::HashSet<_> = codex_rows
            .iter()
            .filter(|row| row["visibility"] == "hide")
            .filter_map(|row| row["slug"].as_str())
            .collect();
        let accounts = self
            .available_accounts(protocol.unwrap_or(Protocol::Openai), None)
            .await?;
        let mut router = self.router.lock().expect("router lock");
        router.observe_accounts(&self.config, &accounts);
        let mut names: Vec<_> = self
            .config
            .routes
            .iter()
            .filter(|r| {
                r.enabled
                    && self.config.providers.iter().any(|p| {
                        p.id == r.provider_id
                            && p.enabled
                            && scope.allows(p, &r.public_model)
                            && router.published(p, r)
                            && (p.oauth_account.is_some() || !p.protocols.is_empty())
                            && protocol.is_none_or(|target| {
                                let images = self.config.settings.image_routes.contains(&r.id);
                                (Operation::Inference.accepts(p, r, images)
                                    && crate::bridge::routable(target, p))
                                    || (target == Protocol::Responses
                                        && hidden_images.contains(r.public_model.as_str())
                                        && Operation::Generate.accepts(p, r, images))
                            })
                            && p.oauth_account
                                .as_ref()
                                .is_none_or(|id| accounts.contains_key(id))
                    })
            })
            .map(|r| r.public_model.clone())
            .collect();
        drop(router);
        names.sort();
        names.dedup();
        Ok(names)
    }
    pub fn health(&self) -> Vec<HealthSnapshot> {
        self.router
            .lock()
            .expect("router lock")
            .snapshot(&self.config)
    }

    pub fn apply_quota(&self, id: &str, quota: &crate::oauth::AccountQuota) {
        if self
            .config
            .providers
            .iter()
            .any(|p| p.oauth_account.as_deref() == Some(id))
        {
            self.router.lock().unwrap().apply_quota(id, quota);
        }
    }
    fn permit(&self, service: Option<&Service>) -> Option<tokio::sync::OwnedSemaphorePermit> {
        if service.is_some_and(|s| s.access.ledger_full()) {
            return None;
        }
        let _gate = service.map(|s| s.admission.lock().unwrap());
        if service.is_some()
            && 256 - self.permits.available_permits() >= self.config.settings.max_concurrent
        {
            return None;
        }
        self.permits.clone().try_acquire_owned().ok()
    }
    // Older CPA Claude catalogs exposed a reversible alias. A saved client
    // may continue sending it long after the gateway has been replaced.
    fn legacy_claude_id(&self, name: &str, service: Option<&Service>) -> Option<String> {
        let suffix = name.strip_prefix("claude-fable-5-dd-")?;
        if suffix.is_empty()
            || suffix.len() > 256
            || !service.is_some_and(|s| s.inventory.imported)
            || self.config.routes.iter().any(|r| r.public_model == name)
        {
            return None;
        }
        let decoded: String = suffix.chars().rev().collect();
        self.config
            .routes
            .iter()
            .any(|r| r.public_model == decoded)
            .then_some(decoded)
    }

    // Re-read after queuing: a key revoked while waiting must never fall
    // back to the unrestricted policy used by standalone listeners.
    fn client_scope(
        service: Option<&Service>,
        id: &str,
        protocol: Protocol,
    ) -> Result<Arc<ClientScope>, ApiError> {
        match service {
            None => Ok(Default::default()),
            Some(s) => s.access.scope(id).ok_or_else(|| {
                ApiError::new(protocol, 401, "authentication_error", "Gateway access is no longer valid")
            }),
        }
    }

    async fn authorize(
        &self,
        headers: &HeaderMap,
        protocol: Protocol,
        service: Option<&Service>,
    ) -> Result<String, ApiError> {
        let bearer = headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "));
        let api_key = headers.get("x-api-key").and_then(|v| v.to_str().ok());
        let google = headers.get("x-goog-api-key").and_then(|v| v.to_str().ok());
        let key = bearer.or(api_key).or(google).unwrap_or("");
        if crate::config::constant_time_equal(key.as_bytes(), self.config.gateway_key.as_bytes())
            && service.is_none_or(|s| s.access.valid_default(key))
        {
            return Ok("local".into());
        }
        if let Some(s) = service.filter(|_| !key.is_empty()) {
            if let Some(client) = s.access.identify(key, false) {
                return Ok(client);
            }
            s.access.refresh_clients().await.map_err(|_| {
                ApiError::new(
                    protocol,
                    503,
                    "overloaded_error",
                    "Gateway client source is temporarily unavailable",
                )
            })?;
        }
        service
            .and_then(|s| s.access.identify(key, true))
            .ok_or_else(|| {
                ApiError::new(
                    protocol,
                    401,
                    "authentication_error",
                    "A valid gateway API key is required",
                )
            })
    }

    async fn inference(
        self: &Arc<Self>,
        protocol: Protocol,
        request: Request,
        gemini_model: Option<(String, bool)>,
    ) -> Response {
        let service = request.extensions().get::<Arc<Service>>().map(Arc::as_ref);
        let client_id = match self.authorize(request.headers(), protocol, service).await {
            Ok(id) => id,
            Err(e) => return e.into_response(),
        };
        // Only a background task can be looked up again without a slot.
        let keyed = protocol == Protocol::Responses
            && Operation::from_path(request.uri().path()) == Operation::Inference
            && request.headers().contains_key("idempotency-key");
        let admission = if keyed {
            self.admit(protocol, service)
        } else {
            let _waiting = request
                .extensions()
                .get::<axum::extract::ConnectInfo<transport::Activity>>()
                .map(|a| a.0.enter());
            self.queue(protocol, service).await
        };
        let permit = match admission {
            Ok(p) => p,
            Err(e) => {
                // A running background request can occupy the last inference
                // slot. A lost POST acknowledgement must still be recoverable.
                // These bounded readers never route, bill or enqueue work.
                if keyed
                    && let Some(_reader) = self.responses.retry_reader()
                {
                    let (parts, body) = request.into_parts();
                    let _active = parts
                        .extensions
                        .get::<axum::extract::ConnectInfo<transport::Activity>>()
                        .map(|a| a.0.enter());
                    let deadline = Instant::now()
                        + Duration::from_secs(self.config.settings.request_timeout_secs.min(30));
                    let lookup = async {
                        let payload = self
                            .read_payload(
                                protocol,
                                Operation::Inference,
                                body,
                                &parts.headers,
                                deadline,
                            )
                            .await?;
                        let known = self
                            .responses
                            .retry(&client_id, &parts.headers, &payload, "")
                            .await?;
                        Ok::<_, ApiError>((known, payload))
                    };
                    tokio::select! {
                        _ = self.shutdown.cancelled() => (),
                        result = timeout_at(deadline, lookup) => match result {
                            Ok(Ok((std::ops::ControlFlow::Break(response), _))) => return response,
                            // Nothing to recover, so it waits like any other request.
                            Ok(Ok((_, payload))) => {
                                let service = parts.extensions.get::<Arc<Service>>().map(Arc::as_ref);
                                let permit = match self.queue(protocol, service).await {
                                    Ok(permit) => permit,
                                    Err(e) => return e.into_response(),
                                };
                                let mut request = Request::from_parts(parts, Body::empty());
                                request.extensions_mut().insert(Buffered);
                                return self
                                    .admitted(protocol, request, gemini_model, client_id, permit, Some(payload))
                                    .await;
                            }
                            Ok(Err(error)) => return error.into_response(),
                            _ => (),
                        },
                    }
                    return e.into_response();
                }
                if !keyed {
                    return e.into_response();
                }
                // It is looked up once it has its turn.
                match self.queue(protocol, service).await {
                    Ok(permit) => permit,
                    Err(e) => return e.into_response(),
                }
            }
        };
        self.admitted(protocol, request, gemini_model, client_id, permit, None)
            .await
    }

    async fn read_payload(
        &self,
        protocol: Protocol,
        operation: Operation,
        body: Body,
        headers: &HeaderMap,
        deadline: Instant,
    ) -> Result<Value, ApiError> {
        let raw = timeout_at(
            deadline,
            to_bytes(body, self.config.settings.max_request_mib * 1024 * 1024),
        )
        .await
        .map_err(|_| ApiError::new(protocol, 408, "timeout_error", "Request body timed out"))?
        .map_err(|_| {
            ApiError::new(
                protocol,
                413,
                "invalid_request_error",
                format!(
                    "Request body is over the gateway limit of {} MiB or cannot be read",
                    self.config.settings.max_request_mib
                ),
            )
        })?;
        let raw = crate::endpoint::decode_body(
            raw,
            headers,
            self.config.settings.max_request_mib * 1024 * 1024,
            protocol,
            deadline,
        )
        .await?;
        let content_type = headers
            .get("content-type")
            .and_then(|h| h.to_str().ok())
            .unwrap_or("");
        operation.body(raw, content_type, protocol).await
    }

    fn admit(
        &self,
        protocol: Protocol,
        service: Option<&Service>,
    ) -> Result<tokio::sync::OwnedSemaphorePermit, ApiError> {
        self.permit(service).ok_or_else(|| busy(protocol))
    }

    /// A burst waits its turn instead of failing. Bodies are not read before.
    async fn queue(
        &self,
        protocol: Protocol,
        service: Option<&Service>,
    ) -> Result<tokio::sync::OwnedSemaphorePermit, ApiError> {
        static PLACES: Semaphore = Semaphore::const_new(256);
        static TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        // Nobody overtakes those already waiting.
        if PLACES.available_permits() == 256
            && let Some(permit) = self.permit(service)
        {
            return Ok(permit);
        }
        let full = || {
            let mut e = busy(protocol);
            e.retry_after = Some(5);
            e
        };
        let _place = PLACES.try_acquire().map_err(|_| full())?;
        let turn = async {
            let _turn = TURN.lock().await;
            loop {
                if let Some(permit) = self.permit(service) {
                    return Ok(permit);
                }
                tokio::select! {
                    _ = self.shutdown.cancelled() => return Err(ApiError::new(protocol, 503, "api_error", "Gateway is stopping")),
                    _ = tokio::time::sleep(Duration::from_millis(25)) => (),
                }
            }
        };
        let patience = Duration::from_secs(self.config.settings.request_timeout_secs.min(30));
        timeout(patience, turn).await.unwrap_or_else(|_| Err(full()))
    }

    // Both transports have already authenticated against this exact gateway
    // snapshot and reserved a slot. A WebSocket frame is already parsed.
    async fn admitted(
        self: &Arc<Self>,
        protocol: Protocol,
        request: Request,
        gemini_model: Option<(String, bool)>,
        client_id: String,
        permit: tokio::sync::OwnedSemaphorePermit,
        parsed: Option<Value>,
    ) -> Response {
        let (parts, body) = request.into_parts();
        let active = parts
            .extensions
            .get::<axum::extract::ConnectInfo<transport::Activity>>()
            .map(|connection| connection.0.enter());
        let operation = Operation::from_path(parts.uri.path());
        let service = parts.extensions.get::<Arc<Service>>().cloned();
        let request_id = crate::config::random_id(8).unwrap_or_else(|_| "request".into());
        use std::ops::ControlFlow::{Break, Continue};
        let mut in_flight = InFlight::new(
            self.stats.clone(),
            permit,
            protocol,
            request_id.clone(),
            self.shutdown.clone(),
        );
        let buffered = parts.extensions.get::<Buffered>().is_some();
        in_flight.operation(operation, parsed.is_some() && !buffered);
        if let Some(s) = &service {
            in_flight.attach_client(s.access.clone(), client_id.clone());
        }
        let deadline =
            Instant::now() + Duration::from_secs(self.config.settings.request_timeout_secs);
        let result = async {
            let mut payload = if let Some(value) = parsed {
                value
            } else {
                self.read_payload(protocol, operation, body, &parts.headers, deadline)
                    .await?
            };
            if let Some((model, stream)) = gemini_model {
                let object = payload.as_object_mut().ok_or_else(|| {
                    ApiError::new(
                        protocol,
                        400,
                        "invalid_request_error",
                        "Request body must be a JSON object",
                    )
                })?;
                if object.contains_key("model") || object.contains_key("stream") {
                    return Err(ApiError::new(
                        protocol,
                        400,
                        "invalid_request_error",
                        "Gemini model and streaming mode belong in the URL",
                    ));
                }
                object.insert("model".into(), Value::String(model));
                object.insert("stream".into(), Value::Bool(stream));
            }
            if protocol == Protocol::Openai
                && payload["stream"] == true
                && service
                    .as_ref()
                    .is_some_and(|s| s.access.from_cpa(&client_id))
            {
                if payload["stream_options"].is_null() {
                    payload["stream_options"] = json!({});
                }
                if let Some(options) = payload["stream_options"].as_object_mut() {
                    options.entry("include_usage").or_insert(true.into());
                }
            }
            if protocol == Protocol::Claude {
                if let Some(canonical) = payload["model"]
                    .as_str()
                    .and_then(|id| self.legacy_claude_id(id, service.as_deref()))
                {
                    payload["model"] = canonical.into();
                }
            }
            let retry = if protocol == Protocol::Responses
                && operation == Operation::Inference
                && parts.headers.contains_key("idempotency-key")
            {
                match self
                    .responses
                    .retry(&client_id, &parts.headers, &payload, &request_id)
                    .await?
                {
                    Break(response) => return Ok(Break(response)),
                    Continue(attempt) => attempt,
                }
            } else {
                None
            };
            let parent = if protocol == Protocol::Responses && operation == Operation::Inference {
                for k in ["store", "background"] {
                    if !payload[k].is_null() && !payload[k].is_boolean() {
                        return Err(ApiError::new(
                            protocol,
                            400,
                            "invalid_request_error",
                            "store and background must be booleans",
                        ));
                    }
                }
                if let Some(parent) = parts.extensions.get::<background::Parent>() {
                    Some(parent.clone())
                } else {
                    self.responses.restore(
                        &client_id,
                        &mut payload,
                        self.config.settings.max_request_mib * 1024 * 1024,
                    )?
                }
            } else {
                None
            };
            let inference = operation.parse(protocol, payload)?;
            let scope = Self::client_scope(service.as_deref(), &client_id, protocol)?;
            // Keep only configured model names, including when route planning fails.
            if let Some(route) = self
                .config
                .routes
                .iter()
                .find(|route| route.public_model == inference.model)
            {
                in_flight.metadata(&route.public_model, inference.stream);
            }
            let session = parts
                .headers
                .get("x-session-id")
                .or_else(|| parts.headers.get("session_id"))
                .or_else(|| parts.headers.get("session-id"))
                .and_then(|v| v.to_str().ok())
                .filter(|v| v.len() <= 256)
                .map(|value| {
                    if client_id == "local" {
                        value.to_owned()
                    } else {
                        format!("{client_id}:{value}")
                    }
                });
            let mut accounts = self
                .available_accounts(protocol, Some(&inference.model))
                .await?;
            if let Some(parent) = &parent
                && !accounts.contains_key(parent.account())
                && let Some(grants) = &self.accounts
            {
                // During a refresh the pinned grant is briefly omitted from
                // public routing. Never turn that gap into a missing history.
                timeout_at(deadline, grants.wait_for_verification(parent.account()))
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .ok_or_else(|| {
                        ApiError::new(
                            protocol,
                            503,
                            "account_unavailable_error",
                            "Account verification pending",
                        )
                    })?;
                accounts = self
                    .available_accounts(protocol, Some(&inference.model))
                    .await?;
            }
            let mut held = None;
            let patience = deadline.min(Instant::now() + Duration::from_secs(10));
            let mut candidates = loop {
                let planned = {
                    let mut router = self.router.lock().expect("router lock");
                    router.observe_accounts(&self.config, &accounts);
                    router.plan_for(
                        &self.config,
                        &inference,
                        session.as_deref(),
                        |p| {
                            p.oauth_account
                                .as_ref()
                                .is_none_or(|id| accounts.contains_key(id))
                        },
                        operation,
                        &scope,
                    )
                };
                match planned {
                    Err(e) if e.hold.is_some_and(|d| Instant::now() + d < patience) => {
                        if !self.may_wait(&mut held) {
                            return Err(e);
                        }
                        tokio::time::sleep(e.hold.unwrap_or_default()).await;
                    }
                    planned => break planned?,
                }
            };
            if let Some(pin) = &parent {
                candidates.retain(|(p, r)| pin.matches(p, r));
                if candidates.is_empty() {
                    let known = self.config.routes.iter().any(|r| {
                        self.config
                            .providers
                            .iter()
                            .any(|p| p.id == r.provider_id && pin.matches(p, r))
                    });
                    return Err(if known {
                        ApiError::new(
                            protocol,
                            503,
                            "overloaded_error",
                            "The account that holds this conversation is not available right now",
                        )
                    } else {
                        ws::missing()
                    });
                }
            }
            Ok::<_, ApiError>(Continue((inference, session, candidates, parent, retry)))
        };
        let prepared = tokio::select! {
            _ = self.shutdown.cancelled() => Err(ApiError::new(protocol,503,"api_error","Gateway is stopping")),
            result = result => result,
        };
        let (mut inference, session, mut candidates, parent, retry) = match prepared {
            Ok(Continue(p)) => p,
            Ok(Break(response)) => {
                in_flight.ignore_replay();
                return response;
            }
            Err(e) => {
                return in_flight.error_response(e);
            }
        };
        let responses = protocol == Protocol::Responses && operation == Operation::Inference;
        let requested = responses
            && (inference.payload["background"] == true || inference.payload["store"] == true);
        let managed = |p: &Provider| p.protocol == Protocol::Responses && p.oauth_account.is_some();
        if requested && inference.payload["background"] == true && candidates.iter().any(|(p, _)| managed(p)) {
            candidates.retain(|(p, _)| managed(p));
        }
        if requested
            && let Some(&(provider, route)) = candidates.first()
            && provider.protocol == Protocol::Responses
            && provider.oauth_account.is_some()
        {
            let candidate = Candidate::from((provider, route));
            let launch = match self.responses.register(
                client_id,
                &mut inference,
                &candidate,
                parent,
                &in_flight,
                self.shutdown.clone(),
                retry,
            ) {
                Ok(background::Admission::New(launch)) => launch,
                Ok(background::Admission::Existing(response)) => {
                    in_flight.ignore_replay();
                    return response;
                }
                Err(e) => return in_flight.error_response(e),
            };
            // No inbound authentication headers or socket extensions cross
            // the task boundary. Pin this request to its chosen account.
            let dispatch = Dispatch {
                job: Some(launch.job.clone()),
                inference,
                operation,
                session,
                headers: clock::forwarded(&parts.headers),
                active: None,
                deadline,
                in_flight,
                request_id: request_id.clone(),
            };
            if launch.job.is_background()
                && let Some(journal) = self.responses.journal()
            {
                return launch
                    .persist(self.responses.clone(), journal, dispatch, candidate, active)
                    .await;
            }
            let gateway = self.clone();
            return launch
                .run(
                    async move { gateway.execute(dispatch, std::iter::once(candidate)).await },
                    request_id,
                    active,
                )
                .await;
        }
        if retry.is_some() {
            // Never silently send a keyed background job to a supplier that
            // bypasses the durable journal, even when routing changes.
            return in_flight.error_response(ApiError::new(
                protocol,
                400,
                "invalid_request_error",
                "Idempotent background tasks require a managed ChatGPT Responses route",
            ));
        }
        if responses && inference.payload["background"] == true {
            // Nobody could fetch, cancel or bill the result here.
            return in_flight.error_response(ApiError::new(
                protocol,
                400,
                "invalid_request_error",
                "Background tasks require a managed ChatGPT Responses route. Send the request without background",
            ));
        }
        if responses
            && inference.payload["background"] == false
            && candidates.first().is_some_and(|(p, _)| {
                p.protocol == Protocol::Responses && p.oauth_account.is_some()
            })
        {
            inference
                .payload
                .as_object_mut()
                .unwrap()
                .remove("background");
        }
        let dispatch = Dispatch {
            job: None,
            inference,
            operation,
            session,
            headers: parts.headers,
            active,
            deadline,
            in_flight,
            request_id,
        };
        self.execute(dispatch, candidates.into_iter().map(Candidate::from))
            .await
    }

    async fn execute(
        self: &Arc<Self>,
        dispatch: Dispatch,
        mut candidates: impl Iterator<Item = Candidate> + Send,
    ) -> Response {
        let Dispatch {
            job,
            mut inference,
            operation,
            session,
            headers,
            active,
            deadline,
            mut in_flight,
            request_id,
        } = dispatch;
        let protocol = inference.protocol;
        let mut last = ApiError::new(
            protocol,
            503,
            "overloaded_error",
            "No upstream is available",
        );
        let persistent = protocol == Protocol::Responses
            && operation == Operation::Inference
            && crate::protocol::persistent_reasoning(&inference.payload);
        let hosted_clock =
            persistent && !inference.payload["reasoning"]["experimental"]["persistent"].is_null();
        let response_deadline = if persistent {
            deadline + PERSISTENT_WINDOW
        } else {
            deadline
        };
        let images = operation.may_generate_images(&inference);
        let limit = if images {
            MAX_IMAGE_RESPONSE
        } else {
            MAX_RESPONSE
        };
        let mut reauthorized = None;
        let mut selected = 0usize;
        // Paused routes, for the case that no other one gets as far as sending.
        let mut spare = std::collections::VecDeque::new();
        // Turned away for the moment or not reached, nothing was done. Worth two
        // more tries before the client has to fail.
        let mut again: Option<Candidate> = None;
        let mut repeats = 0;
        let mut patience = None;
        let background = job.as_ref().is_some_and(|t| t.is_background());
        // Lost on the way back, it may well have been answered. Once more is
        // what the client would do itself.
        let lost = |c: &Candidate, again: &mut Option<Candidate>, repeats: u32, why: &str| {
            tracing::warn!(request_id = %request_id, provider_id = %c.provider.id, why, "No usable answer arrived");
            if repeats == 0 && !background {
                again.get_or_insert_with(|| c.clone());
            }
        };
        loop {
            // Retrying one refreshed credential does not select a new upstream.
            let (candidate, retried) = if let Some(retry) = reauthorized.take() {
                (retry, true)
            } else if selected < self.config.settings.max_attempts {
                if let Some(next) = candidates.next() {
                    if !self.router.lock().expect("router lock").available(&next) {
                        spare.push_back(next);
                        continue;
                    }
                    (next, false)
                } else if let Some(next) = spare.pop_front().filter(|_| selected == 0) {
                    (next, false)
                } else if let Some(next) = again.take().filter(|_| repeats < 2) {
                    let named = self.router.lock().expect("router lock").refusal(&next);
                    let mut wait = named.unwrap_or_default().max(PAUSE + PAUSE * 2 * repeats);
                    repeats += 1;
                    let patience = *patience
                        .get_or_insert_with(|| deadline.min(Instant::now() + Duration::from_secs(10)));
                    let mut held = None;
                    let ready = loop {
                        if Instant::now() + wait >= patience || !self.may_wait(&mut held) {
                            break false;
                        }
                        tokio::select! {
                            _ = self.shutdown.cancelled() => break false,
                            _ = tokio::time::sleep(wait) => (),
                        }
                        match self.router.lock().expect("router lock").turn(&next) {
                            Ok(()) => break true,
                            Err(more) => wait = more,
                        }
                    };
                    if !ready {
                        break;
                    }
                    (next, false)
                } else {
                    break;
                }
            } else {
                break;
            };
            // Another request may have learned more in the meantime.
            if self
                .router
                .lock()
                .expect("router lock")
                .refused(&candidate.provider, &candidate.route)
            {
                continue;
            }
            if self.shutdown.is_cancelled() {
                return in_flight.error_response(ApiError::new(
                    protocol,
                    503,
                    "api_error",
                    "Gateway is stopping",
                ));
            }
            if Instant::now() >= deadline {
                return in_flight.error_response(ApiError::new(
                    protocol,
                    504,
                    "timeout_error",
                    "Gateway request timed out",
                ));
            }
            let upstream_model = &candidate.route.upstream_model;
            let plugin = crate::plugins::is_plugin(&candidate.provider);
            let plugin_version = plugin.then(|| Arc::new(std::sync::OnceLock::<u64>::new()));
            if operation == Operation::Count
                && (plugin || !candidate.provider.supports_protocol(Protocol::Claude))
            {
                in_flight.local_estimate();
                let count = crate::token_count::estimate(inference.payload, deadline).await;
                match count {
                    Ok(n) => {
                        in_flight.finish(true);
                        let mut r = Json(json!({"input_tokens":n})).into_response();
                        r.headers_mut()
                            .insert("x-kurouter-token-estimate", "o200k_base".parse().unwrap());
                        r.headers_mut()
                            .insert("x-request-id", request_id_header(&request_id));
                        return r;
                    }
                    Err(e) => return in_flight.error_response(e),
                }
            }
            let mut routed = if operation != Operation::Inference
                || (crate::bridge::native(protocol, &candidate.provider)
                    && ((!plugin && candidate.provider.oauth_account.is_none())
                        || upstream_model == &inference.model))
            {
                None
            } else {
                match crate::bridge::request(&inference, &candidate.provider, upstream_model) {
                    Ok(request) => Some(request),
                    Err(error) => {
                        last = error;
                        continue;
                    }
                }
            };
            let upstream_inference = routed.as_ref().unwrap_or(&inference);
            let upstream_protocol = upstream_inference.protocol;
            if persistent && upstream_protocol != Protocol::Responses {
                last = ApiError::new(
                    protocol,
                    400,
                    "invalid_request_error",
                    "Persistent reasoning requires a native Responses route",
                );
                continue;
            }
            if upstream_protocol != protocol
                && !fits_json_limit(
                    &upstream_inference.payload,
                    self.config.settings.max_request_mib * 1024 * 1024,
                )
            {
                last = ApiError::new(
                    protocol,
                    413,
                    "invalid_request_error",
                    "Converted request exceeds the configured body limit",
                );
                continue;
            }
            let mut bridge = crate::bridge::Output::new(&inference, upstream_protocol, &request_id);
            let chatgpt_sse = operation == Operation::Inference
                && candidate.provider.oauth_account.is_some()
                && upstream_protocol == Protocol::Responses;
            let mut credential_version = None;
            let mut official_codex = false;
            let mut clock = None;
            let mut compact_grant = None;
            let mut summarized = false;
            // Planning, conversion, credential refresh and request construction
            // do not consume a send. Count replays, but charge the route only once.
            let mut started = false;
            let mut dispatch = |flight: &mut InFlight, fallback: bool| {
                if selected > 0 {
                    self.stats.retries.fetch_add(1, Relaxed);
                }
                if !retried && !fallback {
                    selected += 1;
                }
                if fallback {
                    flight.failure(&upstream_error(protocol, 404));
                }
                flight.attempt_provider(&candidate.provider, &candidate.route.id);
                if !plugin && candidate.provider.oauth_account.is_none() {
                    flight.sending_supplier(&candidate.provider.id);
                }
                started = true;
            };
            let sent = if plugin {
                let plugins = self
                    .plugins
                    .as_ref()
                    .expect("plugin routes require a manager");
                if Instant::now() >= deadline {
                    return in_flight.error_response(upstream_error(protocol, 504));
                }
                let run = plugins.execute_tracked(
                    &candidate.provider, upstream_inference, &inference.payload,
                    session.as_deref(), plugin_version.as_ref().unwrap().clone(),
                    || dispatch(&mut in_flight, false),
                );
                tokio::select! {
                    biased;
                    _=self.shutdown.cancelled()=>Err(ApiError::new(protocol,503,"api_error","Gateway is stopping")),
                    result=timeout_at(deadline,run)=>match result{
                        Ok(Ok(r))=>Ok(r),
                        Ok(Err(_))=>Err(ApiError::new(protocol,502,"api_error","Plugin execution failed")),
                        Err(_)=>Err(ApiError::new(protocol,504,"timeout_error","Plugin execution timed out"))
                    }
                }
            } else {
                let adapter = self
                    .plugins
                    .as_ref()
                    .and_then(|p| p.adapter(&candidate.provider));
                let credential = if let Some(id) = &candidate.provider.oauth_account {
                    let accounts = self
                        .accounts
                        .as_ref()
                        .expect("OAuth storage validated at startup");
                    let access = tokio::select! {
                        _ = self.shutdown.cancelled() => return in_flight.error_response(ApiError::new(protocol,503,"api_error","Gateway is stopping")),
                        result = timeout_at(deadline, accounts.inference_access(id)) => result,
                    };
                    let credential = match access {
                        Ok(Ok(credential)) => credential,
                        _ => {
                            last = ApiError::new(
                                protocol,
                                503,
                                "account_unavailable_error",
                                "The official account is unavailable; check its status or sign in again",
                            );
                            self.record_failure(
                                &candidate,
                                503,
                                None,
                                false,
                                credential_version,
                                &request_id,
                            );
                            continue;
                        }
                    };
                    credential_version = Some(credential.generation);
                    official_codex = credential.chatgpt_codex;
                    Some(credential)
                } else {
                    None
                };
                let mut adapted = if let Some(grant) = credential
                    .as_ref()
                    .filter(|_| hosted_clock && official_codex)
                {
                    let context = match clock::Session::new(
                        self.clone(),
                        &candidate,
                        &inference,
                        &request_id,
                        session.as_deref(),
                        &headers,
                        in_flight.started_at(),
                        response_deadline,
                    ) {
                        Ok(c) => c,
                        Err(e) => return in_flight.error_response(e),
                    };
                    let body = tokio::select! {
                        _ = self.shutdown.cancelled() => return in_flight.error_response(ApiError::new(protocol,503,"api_error","Gateway is stopping")),
                        result = timeout_at(deadline,context.prepare(grant)) => result.unwrap_or_else(|_| Err(upstream_error(protocol,504))),
                    };
                    match body {
                        Ok(body) => {
                            clock = Some(context);
                            Some(body)
                        }
                        Err(error) => {
                            last = error;
                            continue;
                        }
                    }
                } else if let Some(driver) = adapter {
                    let result = tokio::select! {
                        _=self.shutdown.cancelled()=>return in_flight.error_response(ApiError::new(protocol,503,"api_error","Gateway is stopping")),
                        r=timeout_at(deadline,driver.adapt(upstream_inference,operation,upstream_model,credential.as_ref(),&request_id,session.as_deref(),self.config.settings.max_request_mib*1024*1024))=>r
                    };
                    match result {
                        Ok(Ok(body)) => Some(body),
                        other => {
                            last = match other {
                                Ok(Err(mut e)) => {
                                    e.protocol = protocol;
                                    e
                                }
                                _ => ApiError::new(
                                    protocol,
                                    504,
                                    "timeout_error",
                                    "Channel adapter timed out",
                                ),
                            };
                            continue;
                        }
                    }
                } else {
                    None
                };
                let mut outgoing = if let Some(credential) = credential {
                    let req = if operation != Operation::Inference {
                        let req = crate::oauth::inference::operation(
                            &self.client,
                            upstream_inference,
                            &credential,
                            operation,
                            upstream_model,
                            session.as_deref(),
                            adapted.take(),
                        );
                        if operation == Operation::Compact && official_codex {
                            compact_grant = Some(credential);
                        }
                        req
                    } else if let Some(body) = adapted.take() {
                        crate::oauth::inference::prepared(
                            &self.client,
                            &candidate.provider,
                            upstream_inference,
                            &credential,
                            session.as_deref(),
                            body,
                        )
                    } else if let Some(mut converted) = routed.take() {
                        let payload = converted.payload.take();
                        crate::oauth::inference::build_request(
                            &self.client,
                            &candidate.provider,
                            &converted,
                            credential,
                            &request_id,
                            session.as_deref(),
                            payload,
                        )
                    } else {
                        crate::oauth::inference::request(
                            &self.client,
                            &candidate.provider,
                            &inference,
                            credential,
                            &request_id,
                            session.as_deref(),
                        )
                    };
                    match req {
                        Ok(request) => request,
                        Err(mut error) => {
                            error.protocol = protocol;
                            last = error;
                            continue;
                        }
                    }
                } else if operation != Operation::Inference {
                    let p = &candidate.provider;
                    let req = self.client.post(format!(
                        "{}/{}",
                        p.base_url.trim_end_matches('/'),
                        operation.suffix()
                    ));
                    let body = adapted.as_mut().unwrap_or(&mut inference.payload);
                    let original =
                        std::mem::replace(&mut body["model"], upstream_model.clone().into());
                    let req = if operation == Operation::Edit
                        && headers
                            .get("content-type")
                            .and_then(|h| h.to_str().ok())
                            .is_some_and(|h| {
                                h.to_ascii_lowercase().starts_with("multipart/form-data")
                            }) {
                        match crate::endpoint::image_form(body, protocol) {
                            Ok(f) => req.multipart(f),
                            Err(e) => return in_flight.error_response(e),
                        }
                    } else {
                        req.json(body)
                    };
                    body["model"] = original;
                    if operation == Operation::Count && !p.bearer_auth {
                        req.header("x-api-key", &p.api_key)
                    } else {
                        req.bearer_auth(&p.api_key)
                    }
                } else if let Some(mut body) = adapted {
                    upstream_request(
                        &self.client,
                        &candidate.provider,
                        &mut body,
                        upstream_model,
                        upstream_protocol,
                    )
                } else if let Some(mut converted) = routed.take() {
                    upstream_request(
                        &self.client,
                        &candidate.provider,
                        &mut converted.payload,
                        upstream_model,
                        upstream_protocol,
                    )
                } else {
                    upstream_request(
                        &self.client,
                        &candidate.provider,
                        &mut inference.payload,
                        upstream_model,
                        upstream_protocol,
                    )
                };
                drop(routed.take());
                if official_codex && upstream_protocol == Protocol::Responses && !operation.image()
                {
                    outgoing = outgoing.headers(clock::forwarded(&headers));
                }
                if upstream_protocol == Protocol::Claude {
                    outgoing = outgoing.header(
                        "anthropic-version",
                        headers
                            .get("anthropic-version")
                            .cloned()
                            .unwrap_or_else(|| axum::http::HeaderValue::from_static("2023-06-01")),
                    );
                    for value in headers.get_all("anthropic-beta") {
                        outgoing = outgoing.header("anthropic-beta", value);
                    }
                }
                // For an SSE upstream only extend the read window after
                // headers arrive. Buffered suppliers may compute before headers.
                let send_deadline = if inference.stream || chatgpt_sse {
                    deadline
                } else {
                    response_deadline
                };
                // No connection, or an idle one which was already gone, so the
                // upstream has seen nothing of the request.
                let unreached = std::sync::atomic::AtomicBool::new(false);
                let mut send = async |outgoing: reqwest::RequestBuilder, flight: &mut InFlight, fallback: bool| {
                    let run = async {
                        let (client, request) = outgoing.build_split();
                        let invalid = || ApiError::new(protocol, 502, "api_error", "Cannot build upstream request");
                        let request = request.map_err(|_| invalid())?;
                        // reqwest also checks this URI inside execute.
                        if request.url().as_str().parse::<axum::http::Uri>().is_err() {
                            return Err(invalid());
                        }
                        if Instant::now() >= send_deadline {
                            return Err(upstream_error(protocol, 504));
                        }
                        dispatch(flight, fallback);
                        let sent = Instant::now();
                        client.execute(request).await.map_err(|e| {
                            let cut = !e.is_timeout() && sent.elapsed() < Duration::from_secs(1);
                            unreached.store(e.is_connect() || cut, Relaxed);
                            let (status, text) = if e.is_timeout() {
                                (504, "Upstream request timed out")
                            } else if e.is_connect() {
                                (502, "Cannot connect to upstream")
                            } else {
                                (502, "Upstream closed the connection without an answer")
                            };
                            ApiError::new(protocol, status, "api_error", text)
                        })
                    };
                    tokio::select! {
                        biased;
                        _ = self.shutdown.cancelled() => Err(ApiError::new(protocol, 503, "api_error", "Gateway is stopping")),
                        result = timeout_at(send_deadline, run) => result.unwrap_or_else(|_| {
                            Err(ApiError::new(protocol, 504, "timeout_error", "Upstream request timed out"))
                        }),
                    }
                };
                if let Some(clock) = &clock
                    && let Err(e) = clock.check_start()
                {
                    return in_flight.error_response(e);
                }
                if let Some(task) = &job
                    && task.is_background()
                {
                    let checkpoint = in_flight.sending_meter(clock.is_some(), true);
                    if let Err(e) = self.responses.before_send(self, checkpoint).await {
                        return in_flight.error_response(e);
                    }
                    // Policy and disk checks can span the last second.
                    if let Some(clock) = &clock
                        && let Err(e) = clock.check_start()
                    {
                        return in_flight.error_response(e);
                    }
                }
                if Instant::now() >= send_deadline {
                    return in_flight.error_response(upstream_error(protocol, 504));
                }
                let result = send(outgoing, &mut in_flight, false).await;
                // Often a proxy which is starting again.
                if unreached.load(Relaxed) && !job.as_ref().is_some_and(|t| t.is_background()) {
                    again.get_or_insert(candidate.clone());
                }
                if result.as_ref().is_ok_and(|r| r.status() == 404)
                    && let Some(credential) = compact_grant.take()
                    && let Some(req) = crate::oauth::inference::summarize(
                        &self.client,
                        &credential,
                        &inference,
                        upstream_model,
                        session.as_deref(),
                        self.config.settings.max_request_mib * 1024 * 1024,
                    )
                {
                    drop(result);
                    summarized = true;
                    send(req, &mut in_flight, true).await
                } else {
                    result
                }
            };
            // The plugin ABI has consumed the converted payload as well.
            drop(routed);
            let response = match sent {
                Ok(r) => r,
                Err(error) if !started => {
                    last = error;
                    continue;
                }
                Err(error) => {
                    if images {
                        return in_flight.error_response(error);
                    }
                    self.record_failure(
                        &candidate,
                        error.status.as_u16(),
                        None,
                        false,
                        credential_version,
                        &request_id,
                    );
                    last = error;
                    in_flight.failure(&last);
                    // A timeout has used up the time for another attempt.
                    if last.status.as_u16() == 502 {
                        lost(&candidate, &mut again, repeats, &last.message);
                    }
                    continue;
                }
            };
            let plugin_version = plugin_version.as_deref();
            let recover = |status: u16| {
                let provider = &candidate.provider;
                let service = self.plugins.as_ref();
                async move {
                    if status != 401 || retried {
                        return false;
                    }
                    let action = async {
                        if let (Some(g), Some(id), Some(accounts)) =
                            (credential_version, &provider.oauth_account, &self.accounts)
                        {
                            if self.responses.refresh_grants(self).await.is_err() {
                                return false;
                            }
                            return accounts.recover_rejected(id, g).await.unwrap_or(false);
                        }
                        if let (Some(g), Some(s)) =
                            (plugin_version.and_then(|v| v.get()).copied(), service)
                        {
                            return s.recover_rejected(provider, g).await;
                        }
                        false
                    };
                    tokio::select! {
                        _=self.shutdown.cancelled()=>false,
                        r=timeout_at(deadline,action)=>r.unwrap_or(false),
                    }
                }
            };
            let affect_route = move |status| status != 404 || operation == Operation::Inference;
            let allow_retry = |status| {
                retryable(status)
                    && !(status == 403 && candidate.provider.oauth_account.is_some())
                    && (!images || matches!(status, 401 | 403 | 404 | 429))
            };
            let status = response.status().as_u16();
            let retry_after = response
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(parse_retry_after);
            if !response.status().is_success() {
                if plugin && response.headers().contains_key("x-kurouter-busy") {
                    last =
                        ApiError::new(protocol, 503, "overloaded_error", "Plugin capacity reached");
                    last.retry_after = retry_after;
                    in_flight.failure(&last);
                    return in_flight.error_response(last);
                }
                let quota = plugin
                    && response
                        .headers()
                        .contains_key("x-kurouter-insufficient-quota");
                let submitted = plugin && response.headers().contains_key("x-kurouter-submitted");
                let upstream = if status == 403 && !plugin {
                    denied(protocol, response, deadline, self.shutdown.clone()).await
                } else if status == 404 && operation == Operation::Compact {
                    let mut e = ApiError::new(
                        protocol,
                        404,
                        "not_found_error",
                        "This upstream does not offer compaction for the selected model",
                    );
                    e.upstream_status = Some(404);
                    e
                } else {
                    let mut e = executor_error(protocol, status, quota);
                    if matches!(status, 400 | 404 | 413 | 422 | 429) {
                        let soon = deadline.min(Instant::now() + Duration::from_secs(2));
                        let body = read_json(response, soon, self.shutdown.clone(), protocol, 65536).await;
                        reason::explain(&mut e, &body.unwrap_or_default(), &candidate.provider.api_key);
                    }
                    e
                };
                let status = upstream.routing_status();
                if !submitted && recover(status).await {
                    in_flight.failure(&upstream_error(protocol, status));
                    reauthorized = Some(candidate);
                    continue;
                }
                self.mark_account_failure(&candidate, status, credential_version, retried)
                    .await;
                // Upstream error text may reflect a credential. Return a classified message only.
                last = upstream;
                last.retry_after = retry_after.or(last.retry_after);
                in_flight.failure(&last);
                if submitted {
                    return in_flight.error_response(last);
                }
                if retryable(status) && affect_route(status) {
                    self.record_failure(
                        &candidate,
                        status,
                        last.retry_after,
                        last.spent,
                        credential_version,
                        &request_id,
                    );
                }
                if allow_retry(status) {
                    let passing = matches!(status, 503 | 529) || status == 429 && !last.spent;
                    if passing && !images && !job.as_ref().is_some_and(|t| t.is_background()) {
                        again.get_or_insert(candidate);
                    }
                    continue;
                }
                return in_flight.error_response(last);
            }
            let chatgpt_sse = chatgpt_sse || summarized;
            if inference.stream || chatgpt_sse {
                let content_type = response
                    .headers()
                    .get("content-type")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                // Native ChatGPT may label valid SSE with a generic MIME type.
                // The bounded reader below still requires valid protocol events
                // before any client response is committed.
                if !chatgpt_sse
                    && !content_type
                        .split(';')
                        .next()
                        .is_some_and(|s| s.trim().eq_ignore_ascii_case("text/event-stream"))
                {
                    self.record_failure(&candidate, 502, None, false, credential_version, &request_id);
                    last = ApiError::new(
                        protocol,
                        502,
                        "api_error",
                        "Upstream did not return an SSE response",
                    );
                    if images {
                        return in_flight.error_response(last);
                    }
                    in_flight.failure(&last);
                    continue;
                }
                if let Some(session) = &mut clock {
                    session.state_header(&response);
                }
                let mut reader = sse::Reader::new(
                    response,
                    upstream_protocol,
                    response_deadline,
                    if persistent {
                        PERSISTENT_WINDOW
                    } else {
                        Duration::from_secs(self.config.settings.idle_timeout_secs)
                    },
                    self.shutdown.clone(),
                );
                reader.expect(inference.payload["n"].as_u64().unwrap_or(1));
                if operation.image() {
                    reader.image_mode(inference.payload["n"].as_u64().unwrap_or(1));
                } else if images {
                    reader.allow_image_events();
                }
                let mut reader =
                    clock::Reader::new(reader, upstream_protocol, clock, &mut in_flight);
                if inference.stream {
                    reader.capture = job.clone().map(background::Capture::new);
                }
                if !inference.stream {
                    let completed =
                        collect_response(&mut reader, protocol, &mut in_flight, limit, persistent, &candidate.provider.api_key)
                            .await
                            .and_then(|value| {
                                if summarized {
                                    crate::oauth::inference::summary_response(value)
                                } else {
                                    Ok(value)
                                }
                            })
                            .and_then(|value| match &bridge {
                                Some(bridge) => bridge.response(&value),
                                None => Ok(value),
                            });
                    match completed {
                        Ok(mut value) => {
                            if let Some(job) = &job
                                && let Err(e) = job.complete(&mut value)
                            {
                                return in_flight.error_response(e);
                            }
                            self.router.lock().expect("router lock").success(
                                &candidate,
                                protocol,
                                &inference.model,
                                session.as_deref(),
                            );
                            let mut response = transport::json(&value, in_flight.finish_buffered());
                            if summarized {
                                response.headers_mut().insert(
                                    "x-kurouter-compaction",
                                    "model-summary".parse().unwrap(),
                                );
                            }
                            response
                                .headers_mut()
                                .insert("x-request-id", request_id_header(&request_id));
                            return response;
                        }
                        Err(error) => {
                            if error.is_response_limit()
                                || (images && error.upstream_status.is_none())
                            {
                                return in_flight.error_response(error);
                            }
                            let status = error.upstream_status.unwrap_or(error.status.as_u16());
                            let credential_version = reader.generation().or(credential_version);
                            let replay = !reader.produced && !in_flight.metered();
                            if replay && recover(status).await {
                                in_flight.failure(&error);
                                reauthorized = Some(candidate);
                                continue;
                            }
                            self.mark_account_failure(
                                &candidate,
                                status,
                                credential_version,
                                retried,
                            )
                            .await;
                            last = error;
                            last.retry_after = last.retry_after.or(retry_after);
                            in_flight.failure(&last);
                            if retryable(status) && affect_route(status) {
                                self.record_failure(
                                    &candidate,
                                    status,
                                    last.retry_after,
                                    last.spent,
                                    credential_version,
                                    &request_id,
                                );
                            }
                            if replay && allow_retry(status) {
                                continue;
                            }
                            return in_flight.error_response(last);
                        }
                    }
                }
                if persistent {
                    reader.first_heartbeat = Some(Instant::now() + Duration::from_secs(20));
                }
                let mut prelude = Vec::new();
                let first = loop {
                    match reader.next(&mut in_flight).await {
                        Ok(Some(event)) if event.error_status.is_some() => {
                            let quota = plugin
                                && event
                                    .value
                                    .as_ref()
                                    .is_some_and(|v| v["error"]["insufficient_quota"] == true);
                            let mut error =
                                executor_error(protocol, event.error_status.unwrap(), quota);
                            if let Some(v) = &event.value {
                                reason::explain(&mut error, v, &candidate.provider.api_key);
                            }
                            if plugin {
                                if let Some(v) = event.value {
                                    error.retry_after = v["error"]["retry_after"].as_u64().or(error.retry_after);
                                    if v["error"]["busy"] == true {
                                        let mut busy = ApiError::new(protocol, 503, "overloaded_error", "Plugin capacity reached");
                                        busy.retry_after = error.retry_after;
                                        in_flight.failure(&busy);
                                        return in_flight.error_response(busy);
                                    }
                                    if v["error"]["submitted"] == true {
                                        in_flight.failure(&error);
                                        return in_flight.error_response(error);
                                    }
                                }
                            }
                            break Err(error);
                        }
                        Ok(Some(event))
                            if event.meaningful
                                || (event.terminal
                                    && upstream_protocol == Protocol::Openai
                                    && bridge.is_some()) =>
                        {
                            let startup = upstream_protocol == Protocol::Responses
                                && event
                                    .value
                                    .as_ref()
                                    .and_then(|v| v["type"].as_str())
                                    .is_some_and(|k| {
                                        matches!(
                                            k,
                                            "response.created"
                                                | "response.queued"
                                                | "response.in_progress"
                                        )
                                    });
                            let chunks = match &mut bridge {
                                Some(bridge) => bridge.event_chunks(&event),
                                None => Ok(if event.raw.is_empty() {
                                    Vec::new()
                                } else {
                                    vec![event.raw.clone()]
                                }),
                            };
                            match chunks {
                                Ok(chunks)
                                    if chunks.iter().all(Bytes::is_empty) && !event.terminal =>
                                {
                                    continue;
                                }
                                Ok(chunks) if startup && !persistent => {
                                    let added: usize = chunks.iter().map(Bytes::len).sum();
                                    if prelude.len().saturating_add(added) > 512 * 1024 {
                                        break Err(ApiError::response_limit(protocol));
                                    }
                                    for chunk in chunks {
                                        prelude.extend_from_slice(&chunk);
                                    }
                                    continue;
                                }
                                Ok(chunks) if !prelude.is_empty() => {
                                    let mut out = Vec::with_capacity(chunks.len() + 1);
                                    out.push(Bytes::from(prelude));
                                    out.extend(chunks.into_iter().filter(|c| !c.is_empty()));
                                    break Ok((event.terminal, out));
                                }
                                result => break result.map(|chunks| (event.terminal, chunks)),
                            }
                        }
                        Ok(Some(event)) if event.terminal => {
                            break Err(ApiError::new(
                                protocol,
                                502,
                                "api_error",
                                "Upstream ended before a valid response",
                            ));
                        }
                        Ok(Some(_)) => continue,
                        Ok(None) => {
                            break Err(ApiError::new(
                                protocol,
                                502,
                                "api_error",
                                "Upstream closed before a valid response",
                            ));
                        }
                        Err(mut e) => {
                            e.protocol = protocol;
                            break Err(e);
                        }
                    }
                };
                reader.first_heartbeat = None;
                match first {
                    Ok((first_terminal, first_chunks)) => {
                        let model = inference.model;
                        in_flight.commit();
                        let gateway = self.clone();
                        let request_header = request_id_header(&request_id);
                        let body = async_stream::stream! {
                            let _active = active;
                            if first_terminal {
                                gateway.router.lock().expect("router lock").success(&candidate,protocol,&model,session.as_deref());
                                in_flight.finish(true);
                            }
                            for chunk in first_chunks {
                                if !chunk.is_empty() {
                                    yield Ok::<Bytes,Infallible>(chunk);
                                }
                            }
                            while !first_terminal {
                                let result = if persistent {
                                    let next = reader.next(&mut in_flight);
                                    tokio::pin!(next);
                                    loop {
                                        match timeout(Duration::from_secs(20), &mut next).await {
                                            Ok(result) => break result,
                                            Err(_) => yield Ok(Bytes::from_static(b": keep-alive\n\n")),
                                        }
                                    }
                                } else {
                                    reader.next(&mut in_flight).await
                                };
                                let credential_version = reader.generation().or(credential_version);
                                match result {
                                    Ok(Some(event)) => {
                                        if let Some(status) = event.error_status {
                                            let quota=plugin && event.value.as_ref()
                                                .is_some_and(|v|v["error"]["insufficient_quota"]==true);
                                            let mut error=executor_error(protocol,status,quota);
                                            if let Some(v) = &event.value {
                                                reason::explain(&mut error, v, &candidate.provider.api_key);
                                            }
                                            error.retry_after = event.value.as_ref().filter(|_| plugin)
                                                .and_then(|v| v["error"]["retry_after"].as_u64()).or(error.retry_after).or(retry_after);
                                            let effective=error.routing_status();
                                            gateway.mark_account_failure(&candidate,effective,credential_version,retried).await;
                                            gateway.record_failure(&candidate,effective,error.retry_after,error.spent,credential_version, &request_id);
                                            in_flight.failure(&error);
                                            in_flight.finish(false);
                                            yield Ok(error.sse());
                                            break;
                                        }
                                        let chunks = match &mut bridge {
                                            Some(bridge) => bridge.event_chunks(&event),
                                            None => Ok(if event.raw.is_empty() {
                                                Vec::new()
                                            } else {
                                                vec![event.raw.clone()]
                                            }),
                                        };
                                        let chunks = match chunks {
                                            Ok(chunks) => chunks,
                                            Err(error) => {
                                                if !error.is_response_limit(){
                                                    gateway.record_failure(&candidate,error.status.as_u16(),None,false,credential_version, &request_id);
                                                }
                                                in_flight.failure(&error);
                                                in_flight.finish(false);
                                                yield Ok(error.sse());
                                                break;
                                            }
                                        };
                                        let terminal = event.terminal;
                                        drop(event);
                                        if terminal {
                                            gateway.router.lock().expect("router lock").success(&candidate,protocol,&model,session.as_deref());
                                            in_flight.finish(true);
                                        }
                                        for chunk in chunks {
                                            if !chunk.is_empty() {
                                                yield Ok(chunk);
                                            }
                                        }
                                        if terminal {
                                            break;
                                        }
                                    }
                                    result => {
                                        let mut error = result.err().unwrap_or_else(|| ApiError::new(protocol,502,"api_error","Upstream stream ended without its completion event"));
                                        error.protocol = protocol;
                                        in_flight.failure(&error);
                                        if !gateway.shutdown.is_cancelled() {
                                            let status = error.routing_status();
                                            if !error.is_response_limit() && retryable(status) && affect_route(status) {
                                                gateway.record_failure(&candidate,status,error.retry_after,error.spent,credential_version, &request_id);
                                            }
                                            in_flight.finish(false);
                                        }
                                        yield Ok(error.sse());
                                        break;
                                    }
                                }
                            }
                        };
                        let mut response = Response::new(Body::from_stream(body));
                        response
                            .headers_mut()
                            .insert("content-type", "text/event-stream".parse().unwrap());
                        response
                            .headers_mut()
                            .insert("cache-control", "no-cache, no-transform".parse().unwrap());
                        response
                            .headers_mut()
                            .insert("x-accel-buffering", "no".parse().unwrap());
                        response
                            .headers_mut()
                            .insert("x-request-id", request_header);
                        return response;
                    }
                    Err(error) => {
                        if error.is_response_limit() || (images && error.upstream_status.is_none())
                        {
                            return in_flight.error_response(error);
                        }
                        let source_status = error.routing_status();
                        let replay = !reader.produced && !in_flight.metered();
                        if replay && recover(source_status).await {
                            in_flight.failure(&error);
                            reauthorized = Some(candidate);
                            continue;
                        }
                        self.mark_account_failure(
                            &candidate,
                            source_status,
                            credential_version,
                            retried,
                        )
                        .await;
                        let retry = replay && allow_retry(source_status);
                        if retryable(source_status) && affect_route(source_status) {
                            self.record_failure(
                                &candidate,
                                source_status,
                                error.retry_after.or(retry_after),
                                error.spent,
                                credential_version,
                                &request_id,
                            );
                        }
                        last = error;
                        last.retry_after = last.retry_after.or(retry_after);
                        in_flight.failure(&last);
                        if retry {
                            continue;
                        }
                        return in_flight.error_response(last);
                    }
                }
            }
            let result = read_json(
                response,
                response_deadline,
                self.shutdown.clone(),
                protocol,
                limit,
            )
            .await
            .map(|mut value| {
                if upstream_protocol == Protocol::Gemini {
                    if let Some(inner) = value.get_mut("response") {
                        return inner.take();
                    }
                }
                value
            });
            if let Ok(value) = &result {
                in_flight.observe_usage(upstream_protocol, value);
            }
            match result {
                Ok(value)
                    if value.get("error").is_some_and(|v| !v.is_null())
                        || (upstream_protocol == Protocol::Gemini
                            && value.pointer("/promptFeedback/blockReason").is_some()) =>
                {
                    let status = if value.pointer("/promptFeedback/blockReason").is_some() {
                        400
                    } else {
                        sse::error_status(&value)
                    };
                    last = upstream_error(protocol, status);
                    reason::explain(&mut last, &value, &candidate.provider.api_key);
                    last.retry_after = retry_after.or(last.retry_after);
                    in_flight.failure(&last);
                    let replay = !in_flight.metered();
                    if replay && recover(status).await {
                        reauthorized = Some(candidate);
                        continue;
                    }
                    self.mark_account_failure(&candidate, status, credential_version, retried)
                        .await;
                    if retryable(status) && affect_route(status) {
                        self.record_failure(
                            &candidate,
                            status,
                            last.retry_after,
                            last.spent,
                            credential_version,
                            &request_id,
                        );
                    }
                    if replay && allow_retry(status) {
                        continue;
                    }
                    return in_flight.error_response(last);
                }
                Ok(value) => {
                    let valid = if operation != Operation::Inference {
                        operation.valid(&value)
                    } else {
                        match upstream_protocol {
                            Protocol::Openai => value["choices"].as_array().is_some_and(|a| !a.is_empty()),
                            Protocol::Claude => {
                                value.get("type").and_then(Value::as_str) == Some("message")
                                    && value.get("content").is_some_and(Value::is_array)
                            }
                            Protocol::Responses => {
                                value["object"].as_str() == Some("response")
                                    && sse::response_finished(&value)
                            }
                            Protocol::Gemini => value["candidates"].is_array(),
                        }
                    };
                    if !valid {
                        self.record_failure(&candidate, 502, None, false, credential_version, &request_id);
                        last = ApiError::new(
                            protocol,
                            502,
                            "api_error",
                            "Upstream returned an invalid response envelope",
                        );
                        if images || in_flight.metered() {
                            return in_flight.error_response(last);
                        }
                        in_flight.failure(&last);
                        lost(&candidate, &mut again, repeats, &last.message);
                        continue;
                    }
                    let value = match &bridge {
                        Some(bridge) => match bridge.response(&value) {
                            Ok(value) => value,
                            // The upstream completed a valid response. A local
                            // conversion error must never send the prompt again.
                            Err(error) => return in_flight.error_response(error),
                        },
                        None => value,
                    };
                    self.router.lock().expect("router lock").success(
                        &candidate,
                        protocol,
                        &inference.model,
                        session.as_deref(),
                    );
                    let mut response = transport::json(&value, in_flight.finish_buffered());
                    response
                        .headers_mut()
                        .insert("x-request-id", request_id_header(&request_id));
                    return response;
                }
                Err(e) => {
                    if images || e.is_response_limit() {
                        return in_flight.error_response(e);
                    }
                    self.record_failure(
                        &candidate,
                        e.status.as_u16(),
                        None,
                        false,
                        credential_version,
                        &request_id,
                    );
                    last = e;
                    in_flight.failure(&last);
                    if last.status.as_u16() == 502 {
                        lost(&candidate, &mut again, repeats, &last.message);
                    }
                }
            }
        }
        in_flight.error_response(last)
    }

    /// Those who wait for an upstream keep their place among the running
    /// requests, so some places have to stay free for other models.
    fn may_wait(&self, held: &mut Option<tokio::sync::SemaphorePermit<'static>>) -> bool {
        static HELD: Semaphore = Semaphore::const_new(256);
        if held.is_none() {
            let places = self.config.settings.max_concurrent;
            // See `permit`, a managed gateway counts up to the setting itself.
            let all = if self.plugins.is_some() { 256 } else { places };
            if 256 - HELD.available_permits() >= places / 2
                && all - self.permits.available_permits().min(all) + places / 4 >= places
            {
                return false;
            }
            *held = HELD.try_acquire().ok();
        }
        true
    }
    fn record_failure(
        &self,
        candidate: &Candidate,
        status: u16,
        retry_after: Option<u64>,
        spent: bool,
        generation: Option<[u8; 32]>,
        request_id: &str,
    ) {
        if self.shutdown.is_cancelled() {
            return;
        }
        self.router.lock().expect("router lock").failure_for(
            candidate,
            status,
            retry_after,
            self.config.settings.cooldown_secs,
            generation,
            spent,
        );
        tracing::warn!(request_id, provider_id = %candidate.provider.id, status, "Upstream attempt failed");
    }

    async fn mark_account_failure(
        &self,
        candidate: &Candidate,
        status: u16,
        generation: Option<[u8; 32]>,
        retried: bool,
    ) {
        // The OAuth refresh path marks an explicitly revoked grant itself. A
        // failed or timed out refresh is not evidence of revoked credentials.
        if status == 401
            && retried
            && self
                .accounts
                .as_ref()
                .is_some_and(|accounts| !accounts.no_refresh)
        {
            if let (Some(id), Some(accounts), Some(generation)) = (
                &candidate.provider.oauth_account,
                &self.accounts,
                generation,
            ) {
                let _ = accounts.mark_login_required(id, generation).await;
            }
        }
    }

    async fn available_accounts(
        &self,
        protocol: Protocol,
        model: Option<&str>,
    ) -> Result<Arc<crate::storage::AvailableAccounts>, ApiError> {
        let Some(accounts) = self.accounts.as_ref().filter(|_| {
            self.config.providers.iter().any(|p| {
                p.enabled
                    && p.oauth_account.is_some()
                    && model.is_none_or(|name| {
                        self.config
                            .routes
                            .iter()
                            .any(|r| r.enabled && r.public_model == name && r.provider_id == p.id)
                    })
            })
        }) else {
            return Ok(Default::default());
        };
        timeout(Duration::from_secs(10), accounts.available_ids())
            .await
            .ok()
            .and_then(Result::ok)
            .ok_or_else(|| {
                ApiError::new(
                    protocol,
                    503,
                    "account_unavailable_error",
                    "Cannot load official account status",
                )
            })
    }
}

impl RunningGateway {
    pub async fn prepare_reload(&self, config: AppConfig, service: &Service) -> Result<AppConfig> {
        self.prepare_channels(config, service, &service.plugins())
            .await
    }
    pub async fn prepare_channels(
        &self,
        config: AppConfig,
        service: &Service,
        plugins: &crate::plugins::Plugins,
    ) -> Result<AppConfig> {
        let accounts = self.gateway.accounts.as_deref().context("需要账号存储")?;
        let mut config = Gateway::attach(config, accounts).await?;
        config.settings.port = self.address.port();
        Gateway::prepare(config, Some(service), None, Some(plugins))
    }

    /// No await or I/O between persistence and publication. Requests already
    /// admitted keep the previous snapshot and share the same global budget.
    pub fn publish(&mut self, live: &Live, config: AppConfig) {
        self.publish_channels(live, config, self.gateway.plugins.clone())
    }
    pub fn publish_channels(
        &mut self,
        live: &Live,
        config: AppConfig,
        plugins: Option<Arc<crate::plugins::Plugins>>,
    ) {
        let old = &self.gateway;
        let changed = old
            .plugins
            .as_ref()
            .zip(plugins.as_ref())
            .is_some_and(|(a, b)| !Arc::ptr_eq(a, b));
        let mut previous = old.router.lock().unwrap();
        let router = if changed {
            let mut prior = old.config.clone();
            let a = old.plugins.as_ref().unwrap();
            let b = plugins.as_ref().unwrap();
            prior.providers.retain(|p| a.same_channel(b, p));
            previous.for_reload(&prior, &config)
        } else {
            previous.for_reload(&old.config, &config)
        };
        let next = Arc::new(Gateway {
            responses: old.responses.clone(),
            plugins,
            config,
            router: Mutex::new(router),
            stats: old.stats.clone(),
            client: old.client.clone(),
            shutdown: old.shutdown.clone(),
            accounts: old.accounts.clone(),
            permits: old.permits.clone(),
        });
        *live.0.write().unwrap() = next.clone();
        previous.successor = Some(Successor(
            Arc::downgrade(&live.0),
            old.plugins.as_ref().map(Arc::downgrade),
        ));
        drop(previous);
        self.gateway = next;
    }
    pub fn pulse(&self) -> Pulse {
        Pulse { address: self.address, connections: self.connections.clone(), gateway: self.gateway.clone() }
    }
    pub fn is_finished(&self) -> bool {
        self.task.as_ref().is_none_or(|t| t.is_finished())
    }
    pub async fn stop(mut self) -> Result<()> {
        self.wsl.stop().await;
        self.gateway.shutdown.cancel();
        self.gateway.responses.drain().await;
        if let Some(mut task) = self.task.take() {
            match timeout(Duration::from_secs(3), &mut task).await {
                Ok(result) => result.context("Gateway task failed")??,
                Err(_) => {
                    task.abort();
                    let _ = task.await;
                }
            }
        }
        Ok(())
    }
    pub async fn wait(&mut self) -> Result<()> {
        if let Some(task) = &mut self.task {
            task.await.context("Gateway task failed")??;
        }
        self.task.take();
        Ok(())
    }
}

impl Drop for RunningGateway {
    fn drop(&mut self) {
        self.wsl.cancel();
        self.gateway.shutdown.cancel();
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

async fn chat(State(gateway): State<Arc<Gateway>>, request: Request) -> Response {
    gateway.inference(Protocol::Openai, request, None).await
}
async fn messages(State(gateway): State<Arc<Gateway>>, request: Request) -> Response {
    gateway.inference(Protocol::Claude, request, None).await
}
async fn responses(State(gateway): State<Arc<Gateway>>, request: Request) -> Response {
    gateway.inference(Protocol::Responses, request, None).await
}
async fn gemini(
    State(gateway): State<Arc<Gateway>>,
    Path(action): Path<String>,
    request: Request,
) -> Response {
    let service = request.extensions().get::<Arc<Service>>().map(Arc::as_ref);
    let client = match gateway
        .authorize(request.headers(), Protocol::Gemini, service)
        .await
    {
        Ok(id) => id,
        Err(e) => return e.into_response(),
    };
    let Some((model, action)) = action.rsplit_once(':') else {
        return ApiError::new(
            Protocol::Gemini,
            400,
            "invalid_request_error",
            "Expected model:generateContent or model:streamGenerateContent",
        )
        .into_response();
    };
    let stream = match action {
        "generateContent" => false,
        "streamGenerateContent" => true,
        _ => {
            return ApiError::new(
                Protocol::Gemini,
                400,
                "invalid_request_error",
                "Unsupported Gemini action",
            )
            .into_response();
        }
    };
    let permit = match gateway.queue(Protocol::Gemini, service).await {
        Ok(permit) => permit,
        Err(e) => return e.into_response(),
    };
    gateway
        .admitted(
            Protocol::Gemini,
            request,
            Some((model.to_owned(), stream)),
            client,
            permit,
            None,
        )
        .await
}

async fn models(
    State(gateway): State<Arc<Gateway>>,
    service: Option<Extension<Arc<Service>>>,
    path: Option<Path<String>>,
    uri: axum::http::Uri,
    headers: HeaderMap,
) -> Response {
    let service = service.as_ref().map(|s| s.0.as_ref());
    let target = if uri.path().starts_with("/v1beta/") {
        Protocol::Gemini
    } else if uri.query().is_some_and(|q| {
        q.split('&')
            .any(|p| p.split('=').next() == Some("client_version"))
    }) {
        Protocol::Responses
    } else if headers.contains_key("anthropic-version")
        || headers
            .get("user-agent")
            .and_then(|s| s.to_str().ok())
            .is_some_and(|s| s.starts_with("claude-cli/"))
    {
        Protocol::Claude
    } else {
        Protocol::Openai
    };
    let client = match gateway.authorize(&headers, target, service).await {
        Ok(id) => id,
        Err(e) => return e.into_response(),
    };
    let permit = match gateway.queue(target, service).await {
        Ok(permit) => permit,
        Err(e) => return e.into_response(),
    };
    let select = (target != Protocol::Openai).then_some(target);
    let codex_rows = service
        .filter(|_| target == Protocol::Responses)
        .map(|s| s.inventory.codex.as_slice())
        .unwrap_or(&[]);
    let scope = match Gateway::client_scope(service, &client, target) {
        Ok(scope) => scope,
        Err(e) => return e.into_response(),
    };
    let names = match gateway.models_for(select, codex_rows, &scope).await {
        Ok(rows) => rows,
        Err(e) => return e.into_response(),
    };
    let missing = || {
        ApiError::new(
            target,
            404,
            "model_not_found",
            "No published model with this ID",
        )
        .into_response()
    };
    if target == Protocol::Responses {
        let items: Vec<_> = codex_rows
            .iter()
            .filter(|row| {
                row["slug"]
                    .as_str()
                    .is_some_and(|slug| names.binary_search_by(|n| n.as_str().cmp(slug)).is_ok())
            })
            .collect();
        if let Some(Path(name)) = path {
            return match items.into_iter().find(|v| v["slug"] == name) {
                Some(item) => transport::json(item, permit),
                None => missing(),
            };
        }
        // Serialize borrowed metadata once, without duplicating large instruction strings.
        #[derive(serde::Serialize)]
        struct CodexModels<'a> {
            models: Vec<&'a Value>,
        }
        let models = CodexModels { models: items };
        return match service {
            Some(s) => s.codex.response(names, &models, permit),
            None => transport::json(&models, permit),
        };
    }
    let describe = |name: &str| match target {
        Protocol::Gemini => {
            json!({"name":format!("models/{name}"),"displayName":name,"description":name,"supportedGenerationMethods":["generateContent","streamGenerateContent"]})
        }
        Protocol::Claude => {
            json!({"id":name,"type":"model","display_name":name,"created_at":"1970-01-01T00:00:00Z"})
        }
        _ => {
            json!({"id":name,"object":"model","created":0,"owned_by":service.and_then(|s|s.inventory.owners.get(name)).map(String::as_str).unwrap_or("kurouter")})
        }
    };
    if let Some(Path(name)) = path {
        let name = if target == Protocol::Claude {
            gateway.legacy_claude_id(&name, service).unwrap_or(name)
        } else {
            name
        };
        return if names.binary_search(&name).is_ok() {
            Json(describe(&name)).into_response()
        } else {
            missing()
        };
    }
    let rows: Vec<_> = names.iter().map(|n| describe(n)).collect();
    transport::json(
        &match target {
            Protocol::Gemini => json!({"models":rows}),
            Protocol::Claude => {
                json!({"data":rows,"has_more":false,"first_id":names.first(),"last_id":names.last()})
            }
            _ => json!({"object":"list","data":rows}),
        },
        permit,
    )
}

pub fn http_client() -> Result<reqwest::Client> {
    http_client_for("")
}
pub(crate) fn http_client_for(proxy: &str) -> Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder();
    if !proxy.is_empty() {
        builder = builder.proxy(
            reqwest::Proxy::all(proxy)
                .ok()
                .context("无法使用已配置的 CPA 代理")?,
        );
    }
    builder
        .connect_timeout(Duration::from_secs(10))
        .pool_idle_timeout(Duration::from_secs(60))
        .pool_max_idle_per_host(2)
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(concat!("Kurouter/", env!("CARGO_PKG_VERSION")))
        .build()
        .context("Create HTTP client")
}

// Serialize into a byte budget without allocating another copy of a converted request.
fn fits_json_limit(value: &Value, limit: usize) -> bool {
    json_size(value, limit).is_some()
}
pub(crate) fn json_size(value: &impl serde::Serialize, limit: usize) -> Option<usize> {
    struct Budget(usize);
    impl std::io::Write for Budget {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self
                .0
                .checked_sub(bytes.len())
                .ok_or(std::io::ErrorKind::FileTooLarge)?;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut budget = Budget(limit);
    serde_json::to_writer(&mut budget, value).ok()?;
    Some(limit - budget.0)
}

fn upstream_request(
    client: &reqwest::Client,
    provider: &Provider,
    payload: &mut Value,
    upstream_model: &str,
    protocol: Protocol,
) -> reqwest::RequestBuilder {
    // The builder serializes synchronously. Restore the public alias for the next candidate.
    let name = &mut payload["model"];
    let original = (name.as_str() != Some(upstream_model))
        .then(|| std::mem::replace(name, Value::from(upstream_model)));
    let builder = client
        .post(format!(
            "{}/{}",
            provider.base_url.trim_end_matches('/'),
            protocol.endpoint()
        ))
        .json(payload);
    if let Some(original) = original {
        payload["model"] = original;
    }
    if protocol != Protocol::Claude || provider.bearer_auth {
        builder.bearer_auth(&provider.api_key)
    } else {
        builder.header("x-api-key", &provider.api_key)
    }
}

pub async fn discover_models(provider: Provider) -> Result<Vec<String>> {
    anyhow::ensure!(!provider.protocols.is_empty(), "请先选择支持的协议");
    anyhow::ensure!(
        provider.oauth_account.is_none(),
        "Official accounts use account-specific model discovery"
    );
    let key = if let Some(name) = provider.api_key.strip_prefix("env:") {
        std::env::var(name).context("Upstream key environment variable is not set")?
    } else {
        provider.api_key.clone()
    };
    let client = http_client()?;
    let protocol = provider.discovery_protocol();
    let builder = client
        .get(format!(
            "{}/models",
            provider.base_url.trim_end_matches('/')
        ))
        .timeout(Duration::from_secs(20));
    let builder = if protocol != Protocol::Claude || provider.bearer_auth {
        builder.bearer_auth(key)
    } else {
        builder
            .header("x-api-key", key)
            .header("anthropic-version", "2023-06-01")
    };
    let response = builder
        .send()
        .await
        .map_err(|_| anyhow::anyhow!("Cannot connect to the upstream model-list endpoint"))?;
    anyhow::ensure!(
        response.status().is_success(),
        "Upstream model list returned HTTP {}",
        response.status().as_u16()
    );
    let value = read_json(
        response,
        Instant::now() + Duration::from_secs(20),
        CancellationToken::new(),
        protocol,
        MAX_RESPONSE,
    )
    .await
    .map_err(|e| anyhow::anyhow!("{}", e.message))?;
    let data = value
        .get("data")
        .and_then(Value::as_array)
        .context("Model list must contain a data array")?;
    let mut models: Vec<_> = data
        .iter()
        .filter_map(|v| {
            v.get("id")
                .and_then(Value::as_str)
                .filter(|id| id.len() <= 256)
                .map(str::to_owned)
        })
        .take(4096)
        .collect();
    models.sort();
    models.dedup();
    Ok(models)
}

async fn read_json(
    response: reqwest::Response,
    deadline: Instant,
    shutdown: CancellationToken,
    protocol: Protocol,
    limit: usize,
) -> Result<Value, ApiError> {
    let mut stream = response.bytes_stream();
    let mut buffer = Vec::new();
    loop {
        let next = tokio::select! {
            _ = shutdown.cancelled() => return Err(ApiError::new(protocol,503,"api_error","Gateway is stopping")),
            result = timeout_at(deadline,stream.next()) => result.map_err(|_|ApiError::new(protocol,504,"timeout_error","Upstream response timed out"))?,
        };
        match next {
            Some(Ok(chunk)) => {
                if buffer.len().saturating_add(chunk.len()) > limit {
                    return Err(ApiError::response_limit(protocol));
                }
                buffer.extend_from_slice(&chunk);
            }
            Some(Err(_)) => {
                return Err(ApiError::new(
                    protocol,
                    502,
                    "api_error",
                    "Cannot read upstream response",
                ));
            }
            None => break,
        }
    }
    serde_json::from_slice(&buffer)
        .map_err(|_| ApiError::new(protocol, 502, "api_error", "Upstream returned invalid JSON"))
}

async fn collect_response(
    reader: &mut clock::Reader,
    protocol: Protocol,
    in_flight: &mut InFlight,
    limit: usize,
    persistent: bool,
    key: &str,
) -> Result<Value, ApiError> {
    let mut size = 0usize;
    let mut items = ws::Items::default();
    while let Some(mut event) = reader.next(in_flight).await.map_err(|mut error| {
        error.protocol = protocol;
        error
    })? {
        // A long response can send many times its final size in discarded
        // deltas and heartbeats. Frames, retained items, the final payload
        // and total lifetime are each bounded independently.
        if !persistent {
            size = size.saturating_add(event.raw.len());
            if size > limit {
                return Err(ApiError::response_limit(protocol));
            }
        }
        if let Some(status) = event.error_status {
            let mut error = upstream_error(protocol, status);
            if let Some(value) = &event.value {
                reason::explain(&mut error, value, key);
            }
            return Err(error);
        }
        if let Some(value) = event.value.as_mut() {
            if value["type"] == "response.output_item.done" {
                items.record(value);
            }
        }
        if event.terminal {
            if let Some(value) = event.value.as_mut() {
                let empty = value
                    .pointer("/response/output")
                    .and_then(Value::as_array)
                    .is_some_and(Vec::is_empty);
                if items.finish(value).is_none() && empty {
                    return Err(ApiError::new(
                        protocol,
                        502,
                        "api_error",
                        "Incomplete response output",
                    ));
                }
            }
            let response = event
                .value
                .and_then(|mut v| v.get_mut("response").map(Value::take));
            if persistent
                && response
                    .as_ref()
                    .is_some_and(|v| !fits_json_limit(v, limit))
            {
                return Err(ApiError::response_limit(protocol));
            }
            return response.filter(sse::response_finished).ok_or_else(|| {
                ApiError::new(
                    protocol,
                    502,
                    "api_error",
                    "Upstream returned an invalid completed response",
                )
            });
        }
    }
    Err(ApiError::new(
        protocol,
        502,
        "api_error",
        "Upstream stream ended without response.completed",
    ))
}

fn busy(protocol: Protocol) -> ApiError {
    ApiError::new(protocol, 429, "rate_limit_error", "Gateway concurrency limit reached")
}

/// The body of this HTTP request was read before it was admitted.
#[derive(Clone)]
struct Buffered;

/// Before asking the same upstream once more.
const PAUSE: Duration = Duration::from_secs(1);

fn retryable(status: u16) -> bool {
    matches!(status, 401 | 403 | 404 | 408 | 429 | 500 | 502..=504 | 520..=524 | 529)
}
/// Usually a base URL without its /v1, or an interface that does not exist here.
async fn unknown(uri: axum::http::Uri) -> Response {
    let hint = if uri.path().starts_with("/v1/") {
        "This gateway offers /v1/chat/completions, /v1/messages, /v1/responses, /v1/images and /v1/models"
    } else {
        "Unknown path. The base URL of OpenAI clients ends with /v1"
    };
    ApiError::new(Protocol::Openai, 404, "not_found_error", hint).into_response()
}
async fn wrong_method() -> Response {
    let hint = "This path does not take this method";
    ApiError::new(Protocol::Openai, 405, "invalid_request_error", hint).into_response()
}
fn executor_error(protocol: Protocol, status: u16, quota: bool) -> ApiError {
    // 402 asks for payment, which another account may not need.
    if !quota && status != 402 {
        return upstream_error(protocol, status);
    }
    let mut error = ApiError::new(
        protocol,
        429,
        "insufficient_quota",
        "Upstream account quota is exhausted",
    );
    error.upstream_status = Some(status);
    error.spent = true;
    error
}

// Only a fixed classification can leave this function. Never reflect an
// upstream diagnostic, HTML challenge or identifier to a downstream client.
async fn denied(
    protocol: Protocol,
    response: reqwest::Response,
    deadline: Instant,
    stop: CancellationToken,
) -> ApiError {
    let mut e = upstream_error(protocol, 403);
    let challenge = response
        .headers()
        .get("cf-mitigated")
        .is_some_and(|s| s == "challenge");
    let html = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("text/html"));
    let value = read_json(
        response,
        deadline.min(Instant::now() + Duration::from_secs(2)),
        stop,
        protocol,
        32768,
    )
    .await
    .unwrap_or_default();
    let error = &value["error"];
    let mut detail = String::new();
    for v in [
        &error["type"],
        &error["code"],
        &error["message"],
        &value["message"],
        error,
        &value["detail"],
        &value["code"],
    ] {
        if let Some(s) = v.as_str() {
            detail.push_str(&s.to_ascii_lowercase());
            detail.push(' ');
        }
    }
    let has = |list: &[&str]| list.iter().any(|s| detail.contains(s));
    let (kind, reason) = if challenge || html {
        ("upstream_access_denied", "Upstream web access was denied")
    } else if has(&[
        "insufficient_quota",
        "insufficient balance",
        "quota exceeded",
        "insufficient credits",
        "out of credits",
        "余额不足",
        "额度不足",
    ]) {
        return executor_error(protocol, 403, true);
    } else if has(&[
        "unsupported_country",
        "region is not supported",
        "country is not supported",
        "地区限制",
    ]) {
        (
            "upstream_region_denied",
            "The upstream does not serve this region",
        )
    } else if has(&[
        "model_not_allowed",
        "model not allowed",
        "access to model",
        "model access",
        "模型权限",
        "不允许使用此模型",
    ]) {
        (
            "upstream_model_denied",
            "Upstream model access is restricted",
        )
    } else if has(&[
        "invalid_api_key",
        "invalid api key",
        "api key is invalid",
        "key expired",
        "key disabled",
        "密钥无效",
        "令牌已过期",
    ]) {
        ("upstream_key_denied", "The upstream API key was rejected")
    } else if has(&[
        "ip not allowed",
        "ip is not allowed",
        "ip whitelist",
        "ip address",
        "ip 白名单",
    ]) {
        (
            "upstream_ip_denied",
            "Upstream network access is restricted",
        )
    } else if has(&[
        "client not allowed",
        "only allowed",
        "only supports",
        "only codex",
        "仅支持",
        "仅限",
    ]) {
        (
            "upstream_client_denied",
            "Upstream access is limited to supported clients",
        )
    } else {
        ("upstream_forbidden", "Upstream denied the request")
    };
    e.kind = kind;
    e.message = reason.into();
    e
}
fn upstream_error(protocol: Protocol, status: u16) -> ApiError {
    let source_status = status;
    let (status, kind, message) = match status {
        413 => (
            413,
            "invalid_request_error",
            "Request exceeds the upstream payload limit",
        ),
        400 | 422 => (
            400,
            "invalid_request_error",
            "Upstream rejected the request parameters",
        ),
        401 | 403 => (
            502,
            "api_error",
            "Upstream rejected its configured credentials",
        ),
        404 => (
            502,
            "api_error",
            "Upstream model or endpoint is unavailable",
        ),
        408 | 504 | 522 | 524 => (504, "timeout_error", "Upstream timed out"),
        529 => (503, "overloaded_error", "Upstream is overloaded"),
        429 => (429, "rate_limit_error", "Upstream rate limit reached"),
        _ => (502, "api_error", "Upstream request failed"),
    };
    let mut error = ApiError::new(protocol, status, kind, message);
    error.upstream_status = Some(source_status);
    error
}
fn parse_retry_after(value: &str) -> Option<u64> {
    value
        .parse::<u64>()
        .ok()
        .or_else(|| {
            httpdate::parse_http_date(value)
                .ok()?
                .duration_since(SystemTime::now())
                .ok()
                .map(|d| d.as_secs())
        })
        .map(|n| n.clamp(1, 3600))
}
fn request_id_header(value: &str) -> axum::http::HeaderValue {
    value.parse().expect("hexadecimal request ID")
}
