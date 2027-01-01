mod actions;
mod browser;
mod catalog;
mod compat;
mod control;
mod plugin_login;
mod plugin_package;
mod release;
mod remote;
mod tunnel;
mod usage;
mod views;
mod watchdog;

use anyhow::{Context, Result};
use kurouter_core::{
    RunningGateway, Store,
    access::Access,
    config::{constant_time_equal, random_id},
    gateway::{Live, Service},
    oauth::Accounts,
    plugins::Plugins,
    stats::Stats,
};
use axum::{
    Form, Router,
    extract::{DefaultBodyLimit, Path, Query, Request, State},
    http::{HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    net::Ipv4Addr,
    sync::{Arc, Mutex},
};
use tokio::{
    net::TcpListener,
    sync::{Mutex as AsyncMutex, Semaphore},
};
use tokio_util::sync::CancellationToken;

pub(super) static STYLE: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    kurouter_core::ui_tokens::web_stylesheet(include_str!("style.css"))
});
const PAGE_SCRIPT: &str = include_str!("page.js");
const KEY_SCRIPT: &str = include_str!("client-keys.js");
const KEY_PATH: &str = "/manage/client/value";
const LOGIN: &str = "/manage/login";
const OVERVIEW: &str = "/manage/overview";
const COOKIE: &str = "kurouter_manager";

struct Web {
    store: Arc<Store>,
    accounts: Arc<Accounts>,
    port: u16,
    browser: browser::Manager,
    run: AsyncMutex<Run>,
    connector: tunnel::Connector,
    catalog: catalog::Catalog,
    logins: plugin_login::Logins,
    remote: remote::Remote,
    oauth: AsyncMutex<OAuthStatus>,
    shutdown: CancellationToken,
    /// Ends the whole service, from outside or for a new version.
    quit: CancellationToken,
    updates: Arc<crate::update::Updates>,
    /// When the monitor last got through everything.
    rounds: Mutex<std::time::Instant>,
    slots: Semaphore,
    request_logging: bool,
    sync_keys: Option<std::path::PathBuf>,
    follow: bool,
    projection: Mutex<Option<serde_json::Value>>,
    service: Arc<Service>,
    observe: bool,

    changes: AsyncMutex<()>,
    proofs: Mutex<BTreeMap<String, u64>>,
}

#[derive(Default)]
struct Run {
    desired: bool,
    gateway: Option<RunningGateway>,
    tunnel: Option<kurouter_core::tunnel::RunningTunnel>,
    live: Option<Live>,
    stats: Option<Arc<Stats>>,
    providers: Arc<BTreeMap<String, String>>,
    revision: i64,
    plugin_revision: u64,
}

#[derive(Default)]
struct OAuthStatus {
    pending: Option<CancellationToken>,
    message: &'static str,
}

// A newly logged-in account may not have a provider yet. It will join the
// shared catalog on its first configuration change. Imported catalogs stay separate.
fn shared_account_kinds(
    cfg: &kurouter_core::AppConfig,
    accounts: &[kurouter_core::oauth::AccountSummary],
) -> Vec<kurouter_core::oauth::AccountKind> {
    let mut kinds = Vec::new();
    for a in accounts {
        if !kinds.contains(&a.kind)
            && !cfg.providers.iter().any(|p| {
                p.oauth_account.as_deref() == Some(a.id.as_str())
                    && cfg.settings.independent_catalogs.contains(&p.id)
            })
        {
            kinds.push(a.kind);
        }
    }
    kinds
}

#[derive(Clone, Default, Deserialize)]
#[serde(default)]
struct Filter {
    tab: String,
    request_source: String,
    request_model: String,
    request_protocol: String,
    request_cost: String,
    request_from: String,
    request_until: String,
    request_scope: String,
    request_client: String,
    request_order: String,
    request_focus: String,
    request_attempt: Option<usize>,
    account_q: String,
    account_tab: String,
    account_focus: String,
    plot: String,
    expand: String,
    q: String,
    source: String,
    errors: String,
    mode: String,
    page: usize,
    done: String,
    edit: String,
    // Prefills a new route or narrows the model list. Never a request filter.
    model: String,
    days: Option<u64>,
    start_date: String,
    end_date: String,
    usage_model: String,
    usage_client: String,
    rank: String,
    refresh: String,
}

impl Filter {
    fn custom_dates(&self) -> bool {
        !self.start_date.is_empty() || !self.end_date.is_empty()
    }

    fn preset(&self) -> Self {
        Self {
            start_date: String::new(),
            end_date: String::new(),
            page: 1,
            ..self.clone()
        }
    }

    // Cache statistics, request filters and daily pagination are independent.
    fn overview_params(&self) -> Vec<(&'static str, String)> {
        let mut params = Vec::new();
        if self.tab == "ranking" {
            params.push(("tab", self.tab.clone()));
        }
        // The usage split is on the overview. Carry its scope through the
        // request and channel pages so returning keeps the same view.
        if !self.usage_client.is_empty() {
            params.push(("usage_client", self.usage_client.clone()));
        }
        if !self.usage_model.is_empty() {
            params.push(("usage_model", self.usage_model.clone()));
        }
        for (name, value) in [
            ("source", &self.source),
            ("request_scope", &self.request_scope),
            ("request_model", &self.request_model),
            ("request_protocol", &self.request_protocol),
            ("request_cost", &self.request_cost),
            ("request_from", &self.request_from),
            ("request_until", &self.request_until),
            ("request_client", &self.request_client),
            ("account_q", &self.account_q),
            ("account_tab", &self.account_tab),
            ("account_focus", &self.account_focus),
            ("q", &self.q),
        ] {
            if !value.is_empty() {
                params.push((name, value.clone()));
            }
        }
        if Self::is_request_id(&self.request_focus) {
            params.push(("request_focus", self.request_focus.clone()));
        }
        if matches!(self.request_order.as_str(), "first" | "elapsed") {
            params.push(("request_order", self.request_order.clone()));
        }
        if matches!(
            self.mode.as_str(),
            "stream" | "websocket" | "local" | "retry" | "image"
        ) {
            params.push(("mode", self.mode.clone()));
        }
        if matches!(self.errors.as_str(), "yes" | "failed" | "interrupted" | "cancelled" | "stopped" | "success" | "recovered" | "attempt") {
            params.push(("errors", self.errors.clone()));
        }
        if usage::token_label(&self.plot).is_some() {
            params.push(("plot", self.plot.clone()));
        }
        if self.rank == "failed" || usage::token_label(&self.rank).is_some() {
            params.push(("rank", self.rank.clone()));
        }
        if self.custom_dates() {
            params.push(("start_date", self.start_date.clone()));
            params.push(("end_date", self.end_date.clone()));
        } else if let Some(days) = self.days {
            params.push(("days", days.clamp(1, 366).to_string()));
        }
        if self.page > 1 {
            params.push(("page", self.page.min(20000).to_string()));
        }
        params
    }

    fn overview_url(&self) -> String {
        let path = if self.tab == "requests" { "/manage/requests" } else { OVERVIEW };
        Self::local_query(path, self.overview_params())
    }

    fn local_query(path: &str, params: Vec<(&str, String)>) -> String {
        if params.is_empty() {
            return path.to_owned();
        }
        let mut url = reqwest::Url::parse("http://localhost/").unwrap();
        url.query_pairs_mut().extend_pairs(params);
        format!("{path}?{}", url.query().unwrap_or_default())
    }

    fn access_url(&self) -> String {
        let mut url = Self::local_query("/manage/access", self.overview_params());
        if !self.account_focus.is_empty() {
            url.push_str("#selected-account");
        }
        url
    }

    fn is_request_id(id: &str) -> bool {
        id.len() == 16 && id.bytes().all(|b| b.is_ascii_hexdigit())
    }

    // Focus is separate from the search term. Replacing q with the ID would
    // narrow the totals and lose the previous failure or latency selection.
    fn request_url(&self) -> String {
        let mut previous = self.requests_view();
        // Inspecting a later retry's account must not change the source of an
        // earlier account's "failed attempts" list.
        if let Some(id) = self.request_scope.strip_prefix("attempt:")
            && self.account_focus != id
        {
            previous.account_focus = id.to_owned();
            previous.account_tab.clear();
            previous.account_q.clear();
        }
        let mut url = previous.overview_url();
        if Self::is_request_id(&self.request_focus) {
            url.push_str("#request-");
            url.push_str(&self.request_focus);
        } else {
            url.push_str("#usage");
        }
        url
    }

    fn focus_url(&self, provider: &str) -> String {
        let mut next = self.clone();
        if provider != self.account_focus {
            next.account_q.clear();
            next.account_tab.clear();
        }
        next.account_focus = provider.to_owned();
        next.access_url()
    }

    fn has_request_filters(&self) -> bool {
        !self.request_focus.is_empty() || !self.request_order.is_empty()
            || !self.request_scope.is_empty() || !self.request_client.is_empty() || !self.q.is_empty()
            || !self.errors.is_empty()
            || !self.request_model.is_empty() || !self.request_protocol.is_empty()
            || !self.request_cost.is_empty() || !self.request_from.is_empty() || !self.request_until.is_empty()
            || matches!(self.mode.as_str(), "stream" | "websocket" | "local" | "retry" | "image")
    }

    fn requests_view(&self) -> Self {
        Self {
            tab: "requests".into(),
            page: 1,
            request_attempt: None,
            ..self.clone()
        }
    }

    fn client_requests(&self, id: &str) -> String {
        Self {
            request_client: id.to_owned(),
            request_focus: String::new(),
            ..self.requests_view()
        }.overview_url() + "#usage"
    }

    fn check_usage_client(&self) -> Result<(), Problem> {
        if self.usage_client.is_empty() || kurouter_core::access::is_client_id(&self.usage_client) {
            Ok(())
        } else {
            Err(Problem(StatusCode::BAD_REQUEST, "无效的 API Key 编号".into()))
        }
    }

    // A new key link only needs the opaque identifier, not free-text searches.
    fn ledger_client(&self, id: &str) -> Self {
        Self {
            usage_client: id.to_owned(),
            request_focus: String::new(),
            page: 1,
            q: String::new(),
            account_q: String::new(),
            ..self.clone()
        }
    }

    fn clear_requests(&self) -> Self {
        Self {
            tab: "requests".into(),
            source: self.source.clone(),
            account_focus: self.account_focus.clone(),
            account_tab: self.account_tab.clone(),
            account_q: self.account_q.clone(),
            days: self.days,
            start_date: self.start_date.clone(),
            end_date: self.end_date.clone(),
            rank: self.rank.clone(),
            plot: self.plot.clone(),
            usage_client: self.usage_client.clone(),
            usage_model: self.usage_model.clone(),
            ..Self::default()
        }
    }

    fn ranking_url(&self, days: u64, rank: &str) -> String {
        Self {
            days: Some(days),
            tab: "ranking".into(),
            rank: rank.to_owned(),
            ..self.requests_view()
        }
        .overview_url()
            + "#models-usage"
    }

    // Keep navigation within the manager. Carry the exact source, search, state and page.
    fn route_url(&self, page: usize, edit: Option<&str>, saved: bool) -> String {
        // In a focused view, q/source/mode belong to the request list.
        // Resolve the route from the retained attempt, never from a model name.
        if let Some(index) = self.request_attempt && Self::is_request_id(&self.request_focus) {
            let mut params = self.requests_view().overview_params();
            params.push(("request_attempt", index.to_string()));
            if let Some(id) = edit {
                params.push(("edit", id.to_owned()));
            }
            if saved {
                params.push(("done", "saved".into()));
            }
            return Self::local_query("/manage/models", params);
        }
        let mut url = reqwest::Url::parse("http://localhost/manage/models").unwrap();
        if !self.q.is_empty() && self.q.len() <= 1024 {
            url.query_pairs_mut().append_pair("q", &self.q);
        }
        if !self.source.is_empty() && self.source.len() <= 256 {
            url.query_pairs_mut().append_pair("source", &self.source);
        }
        if !self.expand.is_empty() && self.expand.len() <= 320 {
            url.query_pairs_mut().append_pair("expand", &self.expand);
        }
        if !self.model.is_empty() && self.model.len() <= 1024 {
            url.query_pairs_mut().append_pair("model", &self.model);
        }
        if matches!(self.mode.as_str(), "ready" | "hidden" | "disabled" | "cooling") {
            url.query_pairs_mut().append_pair("mode", &self.mode);
        }
        if page > 0 {
            url.query_pairs_mut().append_pair("page", &page.to_string());
        }
        if let Some(id) = edit {
            url.query_pairs_mut().append_pair("edit", id);
        }
        if saved {
            url.query_pairs_mut().append_pair("done", "saved");
        }
        match url.query() {
            Some(query) => format!("{}?{query}", url.path()),
            None => url.path().to_owned(),
        }
    }
}

struct Problem(StatusCode, String);
#[derive(Clone)]
struct FormError(String);
type WebResult = Result<Response, Problem>;

impl From<anyhow::Error> for Problem {
    fn from(error: anyhow::Error) -> Self {
        Problem(StatusCode::BAD_REQUEST, error.to_string())
    }
}
impl IntoResponse for Problem {
    fn into_response(self) -> Response {
        // The browser middleware picks a local return link from the operation.
        (self.0, axum::Extension(FormError(self.1))).into_response()
    }
}

pub(super) struct Launch {
    pub store: Arc<Store>,
    pub port: u16,
    /// Takes any free port when this one is in use.
    pub other_port: bool,
    pub request_logging: bool,
    /// Starts the gateway together with the manager.
    pub auto: bool,
    pub plugins: Vec<std::path::PathBuf>,
    pub channel_dir: Option<std::path::PathBuf>,
    pub sync_keys: Option<std::path::PathBuf>,
    pub no_refresh: bool,
    pub follow: bool,
    /// Hears the port once the manager listens.
    pub ready: Option<std::sync::mpsc::SyncSender<u16>>,
    pub quit: CancellationToken,
}

pub(super) async fn serve(launch: Launch) -> Result<()> {
    let Launch { store, port, other_port, request_logging, auto, plugins: paths, channel_dir, sync_keys, no_refresh, follow, ready, quit } = launch;
    anyhow::ensure!(port != 0, "Web 管理端口必须在 1 到 65535 之间");
    let ip = kurouter_core::config::listen_address()?;
    let listener = match TcpListener::bind((ip, port)).await {
        Err(_) if other_port => TcpListener::bind((ip, 0)).await,
        bound => bound,
    }
    .context("Web 管理端口已被占用，请使用 --web-port 更换")?;
    let port = listener.local_addr()?.port();
    let watched = watchdog::start();
    let disk = store.clone();
    let source = sync_keys.clone();

    let (service, accounts) = tokio::task::spawn_blocking(move || -> Result<_> {
        // Holds the lock of the data. A start which fails must not change the owner.
        let access = Access::open(disk.clone())?;
        if follow || !no_refresh {
            disk.set_following(follow)?;
        }
        let journal_root = disk.clone();
        let job_channels = channel_dir.clone();
        let observer = if follow { source.clone() } else { None };
        if let Some(file) = source {
            if access.sync_cpa(&file).is_err() {
                tracing::warn!("CPA client source unavailable, mirrored clients suspended");
            }
        }
        let inventory = disk.cpa_inventory()?;
        let accounts = Accounts::managed(disk.clone(), no_refresh)?;
        #[cfg(target_os = "linux")]
        if follow {
            kurouter_core::cpa::observe::bind(&accounts)?;
        }
        let plugins = match channel_dir {
            Some(dir) => Plugins::from_directory(disk, dir, no_refresh, follow)?,
            None => Plugins::load_mode(disk, paths, no_refresh, follow)?,
        };
        let service = Service::with_inventory(access, plugins, inventory);
        if let Some(value) = kurouter_core::config::env("TAILSCALE_IP") {
            let ip = value
                .to_str()
                .and_then(|s| s.parse().ok())
                .context("KUROUTER_TAILSCALE_IP requires an IPv4 address")?;
            service.enable_tailscale(ip)?;
        }
        service.enable_response_storage(journal_root, job_channels, observer, no_refresh)?;
        accounts.channels(&service.plugins());
        Ok((service, accounts))
    })
    .await??;
    let remote = remote::Remote::load(store.clone()).await;
    let updates = crate::update::Updates::new(store.directory());
    let web = Arc::new(Web {
        remote,
        browser: browser::Manager::load(store.clone()).await?,
        connector: tunnel::Connector::default(),
        catalog: catalog::Catalog::default(),
        logins: plugin_login::Logins::default(),
        observe: no_refresh,
        service,
        changes: AsyncMutex::default(),
        proofs: Mutex::default(),
        accounts,
        sync_keys,
        follow,
        projection: Mutex::default(),
        store,
        port,
        request_logging,

        run: AsyncMutex::default(),
        oauth: AsyncMutex::default(),
        slots: Semaphore::new(16),
        shutdown: CancellationToken::new(),
        quit: quit.clone(),
        updates: Arc::new(updates),
        rounds: Mutex::new(std::time::Instant::now()),
    });
    let _ = watched.set(web.clone());
    web.sync_grants().await;
    web.remote.resume(&web).await;
    if auto && web.switch("start").await.is_err() {
        tracing::warn!("Gateway startup failed. Manager remains available for recovery.");
    }
    let app = Router::new()
        .route("/", get(|| async { Redirect::to(OVERVIEW) }))
        .route(
            "/manage/style.css",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
                    STYLE.as_str(),
                )
            }),
        )
        .route(LOGIN, get(browser::login_page).post(browser::login))
        .route("/manage", get(|| async { Redirect::to(OVERVIEW) }))
        .route("/manage/", get(|| async { Redirect::to(OVERVIEW) }))
        .route("/manage/logout", post(browser::logout))
        .route("/manage/device/{action}", post(browser::device))
        .route(KEY_PATH, post(actions::client_value))
        .route("/manage/client/{action}", post(actions::client))
        .route("/manage/usage.csv", get(usage::export))
        .route("/v8/management/{*endpoint}", get(compat::read))
        .route("/manage/tunnel/{action}", post(tunnel::handle))
        .route("/manage/mcp/{action}", post(remote::manage))
        .route("/manage/plugin/login", post(plugin_login::handle))
        .route(
            "/manage/plugin/package",
            post(plugin_package::import).layer(DefaultBodyLimit::max(plugin_package::LIMIT)),
        )
        .route("/manage/plugin/remove", post(plugin_package::remove))
        .route("/manage/plugin/icon/{id}", get(plugin_icon))
        .route("/manage/plugin/{action}", post(actions::plugin))
        .route("/manage/channel/{action}", post(actions::channel))
        .route("/manage/supplier/{action}", post(actions::supplier))
        .route("/manage/history/limit", post(actions::history_limit))
        .route("/internal/tool", post(control::rpc))
        .route("/manage/ready.svg", get(release::sign))
        .route("/manage/release", get(release::page))
        .route("/manage/release/{action}", post(release::act))
        .route("/manage/{page}", get(page))
        .route("/manage/gateway/{action}", post(actions::gateway))
        .route("/manage/update/{action}", post(actions::edit))
        .route("/manage/account/{action}", post(actions::account))
        .layer(DefaultBodyLimit::max(128 * 1024))
        .layer(middleware::from_fn_with_state(web.clone(), browser::guard))
        .with_state(web.clone());
    // A desktop on the same data finds the running manager by this.
    let note = web.store.clone();
    let _ = tokio::task::spawn_blocking(move || note.note_manager(port)).await;
    println!("Kurouter Web  http://127.0.0.1:{port}");
    if let Some(ready) = ready {
        let _ = ready.send(port);
    }
    let stop = web.shutdown.clone();
    let manager = web.clone();
    let monitor = tokio::spawn(async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(5));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _=manager.shutdown.cancelled()=>break,
                _=tick.tick()=>{
                    if let Some(source)=manager.sync_keys.clone(){
                        let access=manager.service.access.clone();
                        let was_ok=access.cpa_available();
                        if !matches!(tokio::task::spawn_blocking(move||access.sync_cpa(&source)).await,Ok(Ok(()))) && was_ok{
                            tracing::warn!("CPA client sync failed, mirrored clients suspended");
                        }
                    }
                    manager.sync_grants().await;
                    if manager.recover().await.is_err(){tracing::warn!("Gateway unavailable; manager will retry");}
                    if manager.reload(false).await.is_err(){tracing::warn!("Reload deferred, retaining active routes");}
                    if manager.flush().await.is_err(){tracing::warn!("Usage checkpoint pending");}
                    *manager.rounds.lock().unwrap()=std::time::Instant::now();
                }
            }
        }
    });
    let keeper = tokio::spawn(web.clone().maintain_accounts());
    let work = tokio::spawn(web.clone().plugin_work());
    let channels = tokio::spawn(web.clone().manage_channels());
    let result = axum::serve(kurouter_core::gateway::bounded_listener(listener), app)
        .with_graceful_shutdown(async move {
            quit.cancelled().await;
            stop.cancel();
        })
        .await;
    web.shutdown.cancel();
    let _ = monitor.await;
    let _ = keeper.await;
    let _ = work.await;
    let _ = channels.await;
    web.remote.shutdown().await;
    let mut run = web.run.lock().await;
    run.stop_tunnel().await;
    let stopped = if let Some(gateway) = run.gateway.take() {
        gateway.stop().await
    } else {
        Ok(())
    };
    drop(run);
    web.accounts.drain_rotations().await;
    web.flush().await?;
    stopped?;
    result.context("Web listener stopped")
}

async fn page(
    axum::Extension(public): axum::Extension<browser::Public>,
    headers: axum::http::HeaderMap,
    State(web): State<Arc<Web>>,
    Path(page): Path<String>,
    Query(mut filter): Query<Filter>,
) -> WebResult {
    if !matches!(
        page.as_str(),
        "overview" | "requests" | "access" | "models" | "plugins" | "api" | "remote" | "activity" | "settings"
    ) {
        return Err(Problem(StatusCode::NOT_FOUND, "页面不存在".into()));
    }
    if filter.q.len() > 1024
        || filter.source.len() > 256
        || filter.request_source.len() > 256
        || filter.request_model.len() > 1024 || filter.request_protocol.len() > 16
        || filter.request_cost.len() > 16 || filter.request_from.len() > 16 || filter.request_until.len() > 16
        || filter.request_scope.len() > 320
        || filter.request_client.len() > 24
        || filter.request_focus.len() > 16
        || filter.start_date.len() > 32 || filter.end_date.len() > 32
        || filter.account_q.len() > 512
        || filter.account_focus.len() > 288
        || filter.usage_model.len() > 1024 || filter.model.len() > 1024
    {
        return Err(Problem(StatusCode::BAD_REQUEST, "筛选内容过长".into()));
    }
    if !(matches!(filter.account_tab.as_str(), "suppliers" | "chatgpt" | "antigravity" | "compare")
        || filter.account_tab.strip_prefix("plugin-").is_some_and(|id| {
            (1..=192).contains(&id.len())
                && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
        }))
    {
        filter.account_tab.clear();
    }
    // The former directory search has no counterpart in the two-pane view.
    filter.account_q.clear();
    if !Filter::is_request_id(&filter.request_focus) {
        filter.request_focus.clear();
    }
    if page != "models" || filter.request_focus.is_empty() {
        filter.request_attempt = None;
    }
    // The daily ledger and channel trend pages were folded into the overview.
    if page == "overview" && matches!(filter.tab.as_str(), "daily" | "channels") {
        filter.tab = "ranking".into();
        return Ok(Redirect::to(&format!("{}#models-usage", filter.overview_url())).into_response());
    }
    filter.check_usage_client()?;
    // A route is also looked up from calls which left the recent list.
    let history = if page == "requests" || filter.request_attempt.is_some() {
        let access = web.service.access.clone();
        let period = kurouter_core::access::history::Period {
            from: views::request_minute(&filter.request_from),
            until: views::request_minute(&filter.request_until),
        };
        tokio::task::spawn_blocking(move || {
            access.history(period, kurouter_core::access::history::SCAN)
        })
        .await
        .context("无法读取调用记录")?
        .ok()
    } else {
        None
    };
    // The picker submits only a local identifier. Never echo arbitrary client input,
    // including when the corresponding client or its last recent request has gone.
    if !filter.request_client.is_empty() && filter.request_client != "gone" {
        let id = &filter.request_client;
        if !kurouter_core::access::is_client_id(id) {
            return Err(Problem(StatusCode::BAD_REQUEST, "无效的 API Key 编号".into()));
        }
        let known = web.service.access.clients().iter().any(|c| &c.id == id)
            || history.as_ref().is_some_and(|h| {
                h.records.iter().any(|r| r.client_id.as_ref() == Some(id))
            });
        if !known {
            filter.request_client = "gone".into();
        }
    }
    if page == "activity" {
        filter.request_source = std::mem::take(&mut filter.source);
    }
    // Old bookmarks select a provider, never a whole logical channel.
    if filter.request_scope.is_empty() && !filter.request_source.is_empty() {
        filter.request_scope = format!("provider:{}", filter.request_source);
    }
    // Preserve links from the former overview list. The ledger and hourly
    // views can also carry these parameters for a return to a focused call.
    let legacy_requests = page == "overview" && filter.tab.is_empty()
        && filter.has_request_filters();
    if page == "activity" || legacy_requests {
        filter.tab = "requests".into();
        return Ok(Redirect::to(&filter.overview_url()).into_response());
    }
    if page == "requests" {
        filter.tab = "requests".into();
    }
    let store = web.store.clone();
    let managed = web.accounts.clone();
    let needs_accounts = matches!(page.as_str(), "access" | "overview" | "requests" | "models" | "plugins");
    let overview = page == "overview";
    let (saved, accounts, memory) = tokio::task::spawn_blocking(move || -> Result<_> {
        Ok((
            store.load()?,
            if needs_accounts {
                managed.summaries()?
            } else {
                Vec::new()
            },
            overview.then(kurouter_core::memory::process_memory),
        ))
    })
    .await
    .context("无法读取配置")??;
    let run = web.run.lock().await;
    let running = run
        .gateway
        .as_ref()
        .filter(|g| !g.is_finished())
        .map(|g| g.address.port());
    let gateway = run
        .gateway
        .as_ref()
        .filter(|g| !g.is_finished())
        .map(|g| g.gateway.clone());
    let tunnel_url = run
        .tunnel
        .as_ref()
        .filter(|t| !t.is_finished())
        .map(|t| t.status())
        .filter(|s| s.phase == kurouter_core::tunnel::Phase::Connected)
        .and_then(|s| s.public_url);
    let stats = run.stats.clone();
    let providers = run.providers.clone();
    let active_revision = run.revision;
    let active_plugins = run.plugin_revision;
    let retrying = run.desired && running.is_none();
    drop(run);
    // Only associate live routes and cooldowns with the revision that produced them.
    let active = gateway
        .as_deref()
        .filter(|_| active_revision == saved.revision);
    let effective = active.map_or(&saved.config, |g| &g.config);
    let registry = web.service.plugins();
    let plugins = if needs_accounts { registry.catalogs() } else { Vec::new() };
    let inference_origin = kurouter_core::config::env("INFERENCE_ORIGIN")
        .and_then(|v| v.into_string().ok())
        .and_then(|v| kurouter_core::tunnel::public_url(v.trim()).ok())
        .or(tunnel_url);
    let states = || views::RouteStates::new(
        effective, active, running.is_some(), &accounts, &web.accounts,
        &plugins, registry.revision() == active_plugins,
    );
    let body = match page.as_str() {
        "requests" => views::requests(
            &states(), effective, &web.service.access.clients(), &plugins,
            &registry.channels(), history.as_ref(), web.service.access.history_limit(), &providers, &filter,
        ),
        "plugins" => views::plugins(
            &plugins, &registry.channels(), &usage::channels_today(&web).await, registry.directory(),
            &registry.broken_packages(), public.0,
        ),
        "overview" => {
            let endpoints = views::Endpoints {
                running,
                port: saved.config.settings.port,
                tailscale: running.and_then(|port| web.service.tailscale_address(port)),
                public: inference_origin,
                tunnel: web.system_tunnel().await,
            };
            let usage = usage::panel(&web, &filter, views::endpoints(&endpoints)).await;
            views::overview(
                &states(),
                memory.as_ref(),
                &registry.channels(),
                stats.as_deref(),
                &filter,
                usage,
                &endpoints,
            )
        }
        "access" => {
            let migration = web
                .comparison(
                    gateway.as_deref(),
                    &web.service.plugins().list(),
                    (filter.account_tab == "compare" || filter.mode == "compare")
                        && !filter.refresh.is_empty(),
                )
                .await;
            let today = usage::channels_today(&web).await;
            let oauth = web.oauth.lock().await;
            views::access(
                &saved,
                effective,
                &states(),
                stats.as_deref(),
                &accounts,
                &web.accounts,
                &oauth,
                &filter,
                &plugins,
                &registry.channels(),
                migration.as_ref(),
                web.observe,
                web.sync_keys
                    .as_ref()
                    .map(|_| web.service.access.cpa_available()),
                web.projection.lock().unwrap().clone(),
                &today,
            )
        }
        "models" => views::models(
            &saved,
            &filter,
            stats.as_deref(),
            active,
            &providers,
            &states(),
            &registry.channels(),
            match active {
                Some(g) => g.published_models().await.ok().map(|m| m.into_iter().collect()),
                None => None,
            },
            history.as_ref(),
        ),
        _ => {
            // Old /settings bookmarks use fragments that never reach the server.
            // Only that URL needs both groups for native fragment navigation.
            let external = if page == "api" { None } else { web.system_tunnel().await };
            let api = (page != "remote").then(|| {
                views::api(
                    &saved,
                    &web.service.access.clients(),
                    running,
                    web.service.access.cpa_available(),
                    &filter,
                    views::keys::Choices::new(effective, &registry),
                )
            });
            let remote = if page != "api" {
                Some(maud::html! {div.remote-settings {
                    (tunnel::panel(&web,running,saved.config.settings.port,&filter.done,external.as_ref()).await)
                    (web.remote.panel(&filter.done,web.port).await)
                    (web.browser.panel(public,&headers,&filter.done).await)
                }})
            } else {
                None
            };
            maud::html! {div.preferences.legacy[page=="settings"] { @if let Some(content)=api {(content)} @if let Some(content)=remote {(content)} } }
        }
    };
    Ok(Html(
        views::layout(
            &page,
            running,
            saved.config.settings.port,
            running.is_some() && saved.revision != active_revision,
            &filter,
            retrying,
            body,
        )
        .into_string(),
    )
    .into_response())
}

async fn plugin_icon(State(web): State<Arc<Web>>, Path(id): Path<String>) -> WebResult {
    let svg = web.service.plugins().channels().into_iter().find(|c| c.id == id).and_then(|c| c.icon);
    let Some(svg) = svg else { return Err(Problem(StatusCode::NOT_FOUND, "这个插件没有图标".into())) };
    Ok(([(axum::http::header::CONTENT_TYPE, "image/svg+xml")], svg.to_string()).into_response())
}
