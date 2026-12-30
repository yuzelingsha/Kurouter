//! Separate loopback origin for OAuth and Streamable HTTP. No manager routes or cookies.
mod admin;
mod oauth;
mod transport;
use super::*;
pub(super) use admin::manage;
use anyhow::{bail, ensure};
use kurouter_core::oauth::unix_time;
use axum::{Json, body::Bytes, http::HeaderMap};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use maud::{Markup, html};
use reqwest::Url;
use ring::digest::{SHA256, digest};
use serde::Serialize;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::sync::OwnedMutexGuard;

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
struct Config {
    port: u16,
    issuer: String,
    write: bool,
    enabled: bool,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            port: 8319,
            issuer: String::new(),
            write: false,
            enabled: false,
        }
    }
}
impl Config {
    fn origin(&self) -> String {
        if self.issuer.is_empty() {
            format!("http://127.0.0.1:{}", self.port)
        } else {
            self.issuer.clone()
        }
    }
    fn resource(&self) -> String {
        format!("{}/mcp", self.origin())
    }
    fn scopes(&self) -> Vec<&'static str> {
        if self.write {
            vec!["mcp:read", "mcp:write"]
        } else {
            vec!["mcp:read"]
        }
    }
    fn check(&self, manager: u16) -> Result<()> {
        ensure!(
            self.port >= 1024 && self.port != manager,
            "请输入 1024 至 65535 之间的端口，不能与管理端口相同"
        );
        if !self.issuer.is_empty() {
            ensure!(
                self.issuer.len() <= 512
                    && kurouter_core::tunnel::public_url(&self.issuer)? == self.issuer,
                "请填写完整的 HTTPS 地址，不带路径"
            );
        }
        Ok(())
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct Saved {
    config: Config,
    clients: BTreeMap<String, Client>,
    grants: BTreeMap<String, Grant>,
}
#[derive(Clone, Serialize, Deserialize)]
struct Client {
    name: String,
    redirects: Vec<String>,
    method: String,
    secret_hash: Option<String>,
    refresh: bool,
}
#[derive(Clone, Serialize, Deserialize)]
struct Grant {
    client: String,
    redirect: String,
    write: bool,
    access: String,
    access_until: u64,
    refresh: String,
    until: u64,
    used: Vec<String>,
}
#[derive(Clone)]
struct RequestInfo {
    client: String,
    registration: Client,
    redirect: String,
    challenge: String,
    state: Option<String>,
    write: bool,
    expires: u64,
}
struct Pending {
    request: RequestInfo,
    browser: String,
    decision: Option<Decision>,
}
#[derive(Clone, Copy)]
enum Decision {
    Denied,
    Allow(bool),
}

#[derive(Default)]
struct Book {
    saved: Saved,
    corrupt: bool,
    new_clients: BTreeMap<String, (u64, Client)>,
    pending: BTreeMap<String, Pending>,
    codes: BTreeMap<String, RequestInfo>,
}
impl Book {
    fn clean(&mut self) {
        let now = unix_time();
        self.pending.retain(|_, v| v.request.expires > now);
        self.new_clients.retain(|id, v| {
            v.0 > now
                || self.pending.values().any(|p| p.request.client == *id)
                || self
                    .codes
                    .values()
                    .any(|c| c.client == *id && c.expires > now)
        });
        self.codes.retain(|_, v| v.expires > now);
        self.saved.grants.retain(|_, g| g.until > now);
    }
    fn client(&self, id: &str) -> Option<&Client> {
        self.saved
            .clients
            .get(id)
            .or_else(|| self.new_clients.get(id).map(|v| &v.1))
    }
}

fn hash(value: &str) -> String {
    URL_SAFE_NO_PAD.encode(digest(&SHA256, value.as_bytes()))
}
fn same(a: &str, b: &str) -> bool {
    constant_time_equal(a.as_bytes(), b.as_bytes())
}
fn scope(write: bool) -> &'static str {
    if write {
        "mcp:read mcp:write"
    } else {
        "mcp:read"
    }
}

struct Listener {
    cancel: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}
pub(super) struct Remote {
    store: Arc<Store>,
    book: Arc<AsyncMutex<Book>>,
    listener: AsyncMutex<Option<Listener>>,
}
struct Endpoint {
    web: Arc<Web>,
    config: Config,
    cancel: CancellationToken,
    slots: Semaphore,
}
impl Remote {
    pub(super) async fn load(store: Arc<Store>) -> Self {
        let disk = store.clone();
        let book = match tokio::task::spawn_blocking(move || disk.load_mcp_state::<Saved>()).await {
            Ok(Ok(saved)) => Book {
                saved,
                ..Default::default()
            },
            _ => Book {
                corrupt: true,
                ..Default::default()
            },
        };
        Self {
            store,
            book: Arc::new(AsyncMutex::new(book)),
            listener: AsyncMutex::new(None),
        }
    }
    async fn lock(&self) -> OwnedMutexGuard<Book> {
        let mut guard = self.book.clone().lock_owned().await;
        guard.clean();
        guard
    }
    // Keep the lock through both the durable write and publication, even on disconnect.
    async fn commit(&self, book: OwnedMutexGuard<Book>, next: Saved) -> Result<()> {
        self.commit_exchange(book, next, None).await
    }
    async fn commit_exchange(
        &self,
        mut book: OwnedMutexGuard<Book>,
        next: Saved,
        code: Option<String>,
    ) -> Result<()> {
        ensure!(!book.corrupt, "无法读取 MCP 授权记录");
        let disk = self.store.clone();
        tokio::task::spawn_blocking(move || -> Result<()> {
            disk.save_mcp_state(&next)?;
            book.saved = next;
            if let Some(code) = code {
                if let Some(request) = book.codes.remove(&code) {
                    book.new_clients.remove(&request.client);
                }
            }
            Ok(())
        })
        .await?
    }
    pub(super) async fn resume(&self, web: &Arc<Web>) {
        let config = self.lock().await.saved.config.clone();
        if config.enabled && self.enable(web, config, true).await.is_err() {
            tracing::warn!("Remote MCP unavailable; use local settings to retry");
        }
    }
    pub(super) async fn listening(&self) -> bool {
        self.listener
            .lock()
            .await
            .as_ref()
            .is_some_and(|l| !l.task.is_finished())
    }
    pub(super) async fn configured_port(&self) -> Option<u16> {
        let book = self.book.lock().await;
        let cfg = &book.saved.config;
        cfg.enabled.then_some(cfg.port)
    }
    async fn enable(&self, web: &Arc<Web>, config: Config, resume: bool) -> Result<()> {
        let _change = web.changes.lock().await;
        let mut current = self.listener.lock().await;
        ensure!(
            current.as_ref().is_none_or(|l| l.task.is_finished()),
            "远程 MCP 已运行"
        );
        config.check(web.port)?;
        let db = self.store.clone();
        let port = tokio::task::spawn_blocking(move || db.load().map(|s| s.config.settings.port))
            .await??;
        ensure!(config.port != port, "远程 MCP 和模型 API 不能使用同一端口");
        let socket = TcpListener::bind((kurouter_core::config::listen_address()?, config.port))
            .await
            .context("MCP 端口占用，请换一个端口")?;
        let book = self.lock().await;
        if resume {
            ensure!(
                book.saved.config == config && config.enabled,
                "MCP 配置已变更，请刷新后重试"
            );
        } else {
            ensure!(!book.saved.config.enabled, "请先关闭原来的远程 MCP 配置");
            self.commit(
                book,
                Saved {
                    config: config.clone(),
                    ..Default::default()
                },
            )
            .await?;
        }
        let cancel = web.shutdown.child_token();
        let e = Arc::new(Endpoint {
            web: web.clone(),
            config,
            cancel: cancel.clone(),
            slots: Semaphore::new(24),
        });
        let app = Router::new()
            .route(
                "/.well-known/oauth-protected-resource/mcp",
                get(oauth::resource),
            )
            .route(
                "/.well-known/oauth-protected-resource",
                get(oauth::resource),
            )
            .route(
                "/.well-known/oauth-authorization-server",
                get(oauth::metadata),
            )
            .route("/oauth/register", post(oauth::register))
            .route(
                "/oauth/authorize",
                get(oauth::authorize).post(oauth::finish),
            )
            .route("/oauth/token", post(oauth::token))
            .route("/oauth/revoke", post(oauth::revoke))
            .route("/mcp", post(transport::call).get(transport::get_mcp))
            .route(
                "/style.css",
                get(|| async {
                    (
                        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
                        super::STYLE.as_str(),
                    )
                }),
            )
            .layer(DefaultBodyLimit::max(crate::mcp::LIMIT))
            .layer(middleware::from_fn_with_state(e.clone(), guard))
            .with_state(e);
        let stop = cancel.clone();
        let task = tokio::spawn(async move {
            let _ = axum::serve(kurouter_core::gateway::bounded_listener(socket), app)
                .with_graceful_shutdown(stop.cancelled_owned())
                .await;
        });
        *current = Some(Listener { cancel, task });
        Ok(())
    }
    async fn stop(current: &mut Option<Listener>) {
        if let Some(mut l) = current.take() {
            l.cancel.cancel();
            if tokio::time::timeout(Duration::from_secs(2), &mut l.task)
                .await
                .is_err()
            {
                l.task.abort();
            }
        }
    }
    pub(super) async fn shutdown(&self) {
        Self::stop(&mut *self.listener.lock().await).await;
    }
    async fn disable(&self) -> Result<()> {
        let mut current = self.listener.lock().await;
        let mut book = self.lock().await;
        let mut config = book.saved.config.clone();
        config.enabled = false;
        book.pending.clear();
        book.codes.clear();
        book.new_clients.clear();
        self.commit(
            book,
            Saved {
                config,
                ..Default::default()
            },
        )
        .await?;
        Self::stop(&mut current).await;
        Ok(())
    }
}
impl Endpoint {
    async fn book(&self) -> oauth::Answer<OwnedMutexGuard<Book>> {
        let b = self.web.remote.lock().await;
        if self.cancel.is_cancelled() || !b.saved.config.enabled {
            return Err(oauth::Fail("temporarily_unavailable"));
        }
        Ok(b)
    }
}
pub(super) fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let mut v = headers.get_all(name).iter();
    let first = v.next()?.to_str().ok()?;
    if v.next().is_some() {
        None
    } else {
        Some(first)
    }
}
async fn guard(State(e): State<Arc<Endpoint>>, req: Request, next: Next) -> Response {
    let h = req.headers();
    let origin = e.config.origin();
    let host = origin.split_once("://").unwrap().1;
    let forwarded = [
        "x-forwarded-for",
        "cf-connecting-ip",
        "cf-ray",
        "forwarded",
        "x-forwarded-host",
        "x-forwarded-proto",
    ]
    .iter()
    .any(|k| h.contains_key(*k));
    if header_str(h, "host") != Some(host)
        || (e.config.issuer.is_empty() && forwarded)
        || (!e.config.issuer.is_empty() && header_str(h, "x-forwarded-proto") != Some("https"))
        || ((h.contains_key("origin")
            || (req.uri().path() == "/oauth/authorize" && req.method() == Method::POST))
            && header_str(h, "origin") != Some(origin.as_str()))
        || e.cancel.is_cancelled()
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Ok(_slot) = e.slots.try_acquire() else {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    };
    let mut resp = match tokio::time::timeout(Duration::from_secs(55), next.run(req)).await {
        Ok(r) => r,
        Err(_) => StatusCode::REQUEST_TIMEOUT.into_response(),
    };
    let h = resp.headers_mut();
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("same-origin"),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'none'; style-src 'self'; frame-ancestors 'none'; base-uri 'none'",
        ),
    );
    resp
}
