//! Local management and explicitly enabled HTTPS management have separate sessions.
//! Both administrators can approve a pairing. Only the requesting browser can finish it.
use super::*;
use kurouter_core::oauth::unix_time;
use axum::{Extension, http::HeaderMap};
use maud::{Markup, html};
use remote::header_str;
use ring::digest::{SHA256, digest};

const HTTPS_COOKIE: &str = "__Secure-kurouter_manager";
const PROOF: &str = "__Secure-kurouter_device";
const LOCAL_SESSIONS: usize = 8;
const LIFETIME: u64 = 14 * 86400;
const START: &str = "/manage/device/start";
const FINISH: &str = "/manage/device/finish";

#[derive(Clone, Copy)]
pub(super) struct Public(pub bool);

#[derive(Default, Clone, serde::Serialize, Deserialize)]
struct Sessions {
    origin: String,
    // Random session identifiers are held only by the browser.
    hashes: BTreeMap<String, u64>,
    // Keep legacy sessions valid. Neither cookies nor their lookup hashes
    // are ever put in the device list or used as form values.
    #[serde(default)]
    devices: BTreeMap<String, Device>,
}

#[derive(Clone, serde::Serialize, Deserialize)]
struct Device {
    id: String,
    label: String,
    paired: bool,
}
impl Device {
    fn new(label: String, paired: bool) -> Result<Self> {
        Ok(Self {
            id: random_id(12)?,
            label,
            paired,
        })
    }
}
fn device_label(h: &HeaderMap) -> String {
    // Store only allow-listed families. A client-supplied label is for
    // display, never for authentication or proof of device identity.
    let ua = header_str(h, "user-agent").unwrap_or("");
    let family = |choices: &[(&str, &'static str)], fallback: &'static str| {
        choices
            .iter()
            .find(|(needle, _)| ua.contains(*needle))
            .map_or(fallback, |(_, name)| *name)
    };
    let browser = family(
        &[
            ("Edg/", "Edge"),
            ("EdgA/", "Edge"),
            ("EdgiOS/", "Edge"),
            ("Firefox/", "Firefox"),
            ("FxiOS/", "Firefox"),
            ("OPR/", "Opera"),
            ("Chrome/", "Chrome"),
            ("CriOS/", "Chrome"),
            ("Safari/", "Safari"),
        ],
        "浏览器",
    );
    let os = family(
        &[
            ("Android", "Android"),
            ("iPhone", "iPhone"),
            ("iPad", "iPad"),
            ("Windows", "Windows"),
            ("CrOS", "ChromeOS"),
            ("Macintosh", "macOS"),
            ("Linux", "Linux"),
        ],
        "",
    );
    if os.is_empty() {
        browser.to_string()
    } else {
        format!("{browser} · {os}")
    }
}
fn timestamp(epoch: u64) -> String {
    let Ok(t) = time::OffsetDateTime::from_unix_timestamp(epoch.saturating_add(8 * 3600) as i64)
    else {
        return "—".into();
    };
    format!(
        "{:02}-{:02} {:02}:{:02}",
        t.month() as u8,
        t.day(),
        t.hour(),
        t.minute()
    )
}
#[derive(Clone)]
enum Approval {
    Local,
    Public(String),
}

fn hash(value: &str) -> String {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    URL_SAFE_NO_PAD.encode(digest(&SHA256, value.as_bytes()))
}
struct Pair {
    proof: String,
    until: u64,
    approval: Option<Approval>,
}
#[derive(Default)]
struct Attempts {
    since: u64,
    total: usize,
    by_ip: BTreeMap<std::net::IpAddr, usize>,
    pending: BTreeMap<String, Pair>,
}
pub(super) struct Manager {
    pub(super) origin: Option<String>,
    // The desktop window and browsers of this machine, oldest first.
    local: Mutex<Vec<String>>,
    sessions: Arc<AsyncMutex<Sessions>>,
    attempts: Mutex<Attempts>,
    // Serialize grants and revocations, including the durable commit.
    writes: AsyncMutex<()>,
}

impl Manager {
    pub(super) async fn load(store: Arc<Store>) -> Result<Self> {
        let origin = match kurouter_core::config::env("MANAGEMENT_ORIGIN").map(|v| v.into_string()) {
            Some(Ok(v)) if !v.trim().is_empty() => Some(kurouter_core::tunnel::public_url(v.trim())?),
            Some(Err(_)) => anyhow::bail!("管理端域名格式错误"),
            _ => None,
        };
        let mut sessions = Sessions::default();
        if let Some(ref url) = origin {
            let saved =
                tokio::task::spawn_blocking(move || store.load_web_sessions::<Sessions>()).await?;
            match saved {
                Ok(s) if s.origin == *url => sessions = s,
                Ok(_) => sessions.origin = url.clone(),
                Err(_) => {
                    tracing::warn!("Unable to load saved web sessions, log in again");
                    sessions.origin = url.clone();
                }
            }
        }
        sessions.hashes.retain(|_, until| *until > unix_time());
        sessions
            .devices
            .retain(|key, _| sessions.hashes.contains_key(key));
        for key in sessions.hashes.keys() {
            if !sessions.devices.contains_key(key) {
                sessions
                    .devices
                    .insert(key.clone(), Device::new(String::new(), false)?);
            }
        }
        Ok(Self {
            writes: Default::default(),
            origin,
            local: Mutex::default(),
            sessions: Arc::new(AsyncMutex::new(sessions)),
            attempts: Mutex::default(),
        })
    }
    fn allow(&self, h: &HeaderMap) -> bool {
        let mut a = self.attempts.lock().expect("login limit");
        let now = unix_time();
        if now >= a.since + 60 {
            a.since = now;
            a.by_ip.clear();
            a.total = 0;
        }
        if a.total >= 80 {
            return false;
        }
        let ip = header_str(h, "cf-connecting-ip")
            .and_then(|v| v.parse().ok())
            .unwrap_or(std::net::IpAddr::V4(Ipv4Addr::UNSPECIFIED));
        let n = a.by_ip.entry(ip).or_default();
        if *n >= 10 {
            return false;
        }
        *n += 1;
        a.total += 1;
        true
    }
    /// A new session of this machine, as the cookie to send with it.
    pub(super) fn open_local(&self) -> Option<String> {
        let session = random_id(32).ok()?;
        let cookie = format!("{COOKIE}={session}");
        let mut local = self.local.lock().expect("local session");
        if local.len() >= LOCAL_SESSIONS {
            local.remove(0);
        }
        local.push(session);
        Some(cookie)
    }
    async fn authenticated(&self, public: bool, h: &HeaderMap) -> bool {
        if public {
            let Some(value) = cookie(h, HTTPS_COOKIE) else {
                return false;
            };
            self.sessions
                .lock()
                .await
                .hashes
                .get(&hash(value))
                .is_some_and(|until| *until > unix_time())
        } else {
            let Some(value) = cookie(h, COOKIE) else {
                return false;
            };
            self.local
                .lock()
                .expect("local session")
                .iter()
                .any(|s| constant_time_equal(value.as_bytes(), s.as_bytes()))
        }
    }
    async fn update(
        &self,
        store: Arc<Store>,
        remove: Option<String>,
        add: Option<(String, Device)>,
        all: bool,
    ) -> Result<()> {
        let mut sessions = self.sessions.clone().lock_owned().await;
        let mut next = sessions.clone();
        let now = unix_time();
        next.hashes
            .retain(|k, v| !all && *v > now && Some(k) != remove.as_ref());
        if let Some((k, device)) = add {
            if next.hashes.len() >= 24 {
                if let Some(old) = next
                    .hashes
                    .iter()
                    .min_by_key(|(_, v)| *v)
                    .map(|(k, _)| k.clone())
                {
                    next.hashes.remove(&old);
                }
            }
            next.devices.insert(k.clone(), device);
            next.hashes.insert(k, now + LIFETIME);
        }
        next.devices.retain(|k, _| next.hashes.contains_key(k));
        tokio::task::spawn_blocking(move || -> Result<()> {
            store.save_web_sessions(&next)?;
            *sessions = next;
            Ok(())
        })
        .await?
    }
    pub(super) async fn panel(&self, Public(public): Public, h: &HeaderMap, done: &str) -> Markup {
        use views::icon;
        let Some(origin) = &self.origin else {
            return html! {};
        };
        let current = public.then(|| cookie(h, HTTPS_COOKIE).map(hash)).flatten();
        let now = unix_time();
        let sessions = self.sessions.lock().await;
        let mut devices: Vec<_> = sessions
            .hashes
            .iter()
            .filter(|(_, until)| **until > now)
            .filter_map(|(key, until)| {
                Some((
                    current.as_ref() == Some(key),
                    *until,
                    sessions.devices.get(key)?,
                ))
            })
            .collect();
        devices.sort_by_key(|(here, until, _)| std::cmp::Reverse((*here, *until)));
        let message = match done {
            "device-approved" if public => {
                Some("已批准。请在新浏览器点击「完成登录」，在此之前请保持当前浏览器登录。")
            }
            "device-approved" => Some("已批准。请在新浏览器点击「完成登录」。"),
            "device-revoked" => Some("已退出所有公网浏览器，并取消未完成的配对。"),
            "device-removed" => Some("该浏览器已退出登录。"),
            "device-connected" => Some("此浏览器已登录。"),
            _ => None,
        };
        html! {
            section.panel.device-panel id="browsers" {
                div.rowhead { h2{(icon("monitor")) "浏览器登录"} small{(origin.trim_start_matches("https://"))} }
                @if let Some(text)=message {
                    div.notice.success role="status"{ (text) a href="/manage/remote#browsers" aria-label="关闭提示"{"×"} }
                }
                details.pair-box{
                    summary.pair-title{(icon("pair")) "配对新浏览器" (icon("down"))}
                    p{"在新浏览器选择「配对此浏览器」，把显示的 12 位配对码填在这里。"}
                    form method="post" action="/manage/device/approve" autocomplete="off"{
                        input name="pair" aria-label="浏览器配对码" placeholder="输入浏览器配对码" minlength="12" maxlength="20" spellcheck="false" autocapitalize="characters" required;
                        button.primary{(icon("check")) "批准登录"}
                    }
                    small{"配对码 5 分钟内有效。请只批准自己的设备，新浏览器将获得全部管理权限。"}
                }
                div.rowhead.device-head {
                    h3{"已登录浏览器" span.count{(devices.len())}}
                    @if !devices.is_empty() {
                        button.mini.quiet popovertarget="clear-devices" { "全部退出" }
                        div.action-dialog id="clear-devices" popover="auto" role="dialog" aria-labelledby="clear-title" {
                            h3 id="clear-title" {"退出所有公网浏览器？"}
                            p{"将取消所有未完成的配对。" @if public{"当前浏览器也会退出，请确保可以使用管理密钥重新登录。"} @else {"本机登录会保留。"}}
                            form.dialog-buttons method="post" action="/manage/device/clear" {
                                button type="button" popovertarget="clear-devices" popovertargetaction="hide" {"取消"}
                                button.danger name="confirm" value="true" {"确认全部退出"}
                            }
                        }
                    }
                }
                @if devices.is_empty(){p.empty{"暂无已登录的公网浏览器"}}
                @for (here,until,d) in devices {
                    @let old=d.label.is_empty();
                    @let name=if old&&here{device_label(h)}else if old{"此前登录的浏览器".into()}else{d.label.clone()};
                    @let pop=format!("out-{}",d.id);
                    div.device-row{
                        span.device-glyph{(icon(if ["iPhone","iPad","Android"].iter().any(|x| name.contains(*x)){"phone"}else{"monitor"}))}
                        div.device-info{
                            div{ strong{(name)} @if here{span.here{"当前浏览器"}} }
                            small{ (timestamp(until.saturating_sub(LIFETIME))) " 登录" @if !old {" · " @if d.paired{"浏览器配对"}@else{"管理密钥"}} }
                        }
                        small.expiry{ (timestamp(until)) " 到期" }
                        @if here {
                            form method="post" action="/manage/logout"{button.mini{"退出登录"}}
                        }@else{
                            button.mini popovertarget=(pop){"退出登录"}
                            div.action-dialog id=(pop) popover="auto" role="dialog" aria-label="确认退出登录" {
                                h3{"退出这个浏览器的登录？"} p{(name) " · " (timestamp(until.saturating_sub(LIFETIME))) " 登录。退出后需重新登录。"}
                                form.dialog-buttons method="post" action="/manage/device/revoke"{
                                    input type="hidden" name="id" value=(d.id);
                                    button type="button" popovertarget=(pop) popovertargetaction="hide" {"取消"}
                                    button.danger name="confirm" value="true" {"确认退出"}
                                }
                            }
                        }
                    }
                }
                small.foot{"登录有效期 14 天，时间均为北京时间。" @if !public{"此处只列出通过公网登录的浏览器。"}}
            }
        }
    }
}
fn cookie<'a>(h: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let mut values = h
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|line| line.split(';'))
        .filter_map(|f| f.trim().split_once('='))
        .filter_map(|(k, v)| (k == name).then_some(v));
    let v = values.next()?;
    (values.next().is_none() && v.len() == 64).then_some(v)
}
pub(super) fn login_owner(h: &HeaderMap, public: bool) -> Option<String> {
    cookie(h, if public { HTTPS_COOKIE } else { COOKIE }).map(hash)
}
fn secure_cookie(name: &str, value: &str, seconds: u64) -> HeaderValue {
    HeaderValue::from_str(&format!(
        "{name}={value}; HttpOnly; Secure; SameSite=Strict; Path=/manage; Max-Age={seconds}"
    ))
    .expect("hex cookie")
}
const BASE_CSP: &str = "default-src 'none'; style-src 'self'; img-src 'self'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'";
fn script_hash(source: &str) -> String {
    use base64::{Engine, engine::general_purpose::STANDARD};
    let hash = digest(&SHA256, source.replace("\r\n", "\n").as_bytes());
    format!("'sha256-{}'", STANDARD.encode(hash.as_ref()))
}
// Only the two built-in scripts may run. The key script also needs fetch.
static PAGE_CSP: std::sync::LazyLock<HeaderValue> = std::sync::LazyLock::new(|| {
    HeaderValue::from_str(&format!("{BASE_CSP}; script-src {}", script_hash(PAGE_SCRIPT)))
        .expect("fixed page script policy")
});
static KEY_CSP: std::sync::LazyLock<HeaderValue> = std::sync::LazyLock::new(|| {
    HeaderValue::from_str(&format!(
        "{BASE_CSP}; script-src {} {}; connect-src 'self'",
        script_hash(PAGE_SCRIPT),
        script_hash(KEY_SCRIPT)
    ))
    .expect("fixed key script policy")
});

pub(super) async fn guard(State(web): State<Arc<Web>>, mut req: Request, next: Next) -> Response {
    let headers = req.headers();
    let Some(host) = header_str(headers, "host") else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let local =
        host == format!("127.0.0.1:{}", web.port) || host == format!("localhost:{}", web.port);
    let path = req.uri().path();
    let rpc = path == "/internal/tool";
    let icon = path.starts_with("/manage/plugin/icon/");
    let legacy = path.starts_with("/v8/management/");
    let origin = if local {
        if [
            "cf-connecting-ip",
            "x-forwarded-for",
            "x-forwarded-host",
            "x-forwarded-proto",
            "forwarded",
            "cf-ray",
        ]
        .iter()
        .any(|name| headers.contains_key(*name))
            || matches!(path, START | FINISH)
        {
            return StatusCode::FORBIDDEN.into_response();
        }
        format!("http://{host}")
    } else {
        let external = format!("https://{host}");
        if web.browser.origin.as_deref() != Some(external.as_str())
            || header_str(headers, "x-forwarded-proto") != Some("https")
            || !(matches!(path, "/" | "/manage") || path.starts_with("/manage/"))
        {
            return StatusCode::FORBIDDEN.into_response();
        }
        external
    };
    if (rpc && headers.contains_key(header::ORIGIN))
        || (!rpc
            && (req.method() == Method::POST || headers.contains_key(header::ORIGIN))
            && header_str(headers, "origin") != Some(origin.as_str()))
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Ok(_slot) = web.slots.try_acquire() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let back = match path {
        LOGIN | START | FINISH => (LOGIN, "返回登录页"),
        "/manage/update/settings" => ("/manage/api", "返回 API 管理"),
        "/manage/update/route" | "/manage/update/route-state" | "/manage/update/route-delete" => {
            ("/manage/models", "返回模型管理")
        }
        p if p.starts_with("/manage/client/") => ("/manage/api#clients", "返回 API Key 列表"),
        p if p.starts_with("/manage/device/") => ("/manage/remote#browsers", "返回浏览器登录"),
        p if p.starts_with("/manage/mcp/") => ("/manage/remote#mcp", "返回远程 MCP"),
        p if p.starts_with("/manage/tunnel/") => ("/manage/remote#tunnel", "返回隧道设置"),
        "/manage/plugin/package" | "/manage/plugin/remove" => ("/manage/plugins", "返回插件管理"),
        p if [
            "/manage/plugin/",
            "/manage/channel/",
            "/manage/account/",
            "/manage/update/supplier",
            "/manage/update/official-model",
            "/manage/update/plugin-model",
            "/manage/supplier/",
        ]
        .iter()
        .any(|prefix| p.starts_with(prefix)) =>
        {
            ("/manage/access", "返回渠道管理")
        }
        p if p.starts_with("/manage/release") => ("/manage/release", "返回更新页"),
        "/manage/usage.csv" => ("/manage/overview#models-usage", "返回总览"),
        _ => (OVERVIEW, "返回总览"),
    };
    let stylesheet = path == "/manage/style.css";
    let key_page = matches!(path, "/manage/api" | "/manage/settings");
    let free = matches!(path, "/" | LOGIN | "/manage/style.css" | "/manage/ready.svg" | START | FINISH);
    let mut response = if !local
        && matches!(path, LOGIN | START | FINISH)
        && req.method() == Method::POST
        && !web.browser.allow(headers)
    {
        Problem(
            StatusCode::TOO_MANY_REQUESTS,
            "登录请求过多，请稍后再试".into(),
        )
        .into_response()
    } else if legacy {
        let key = header_str(headers, "authorization")
            .and_then(|h| h.strip_prefix("Bearer "))
            .or_else(|| header_str(headers, "x-management-key"));
        if local
            && !headers.contains_key(header::ORIGIN)
            && key.is_some_and(|s| web.service.access.admin(s))
        {
            next.run(req).await
        } else {
            StatusCode::UNAUTHORIZED.into_response()
        }
    } else if rpc || free || web.browser.authenticated(!local, headers).await {
        req.extensions_mut().insert(Public(!local));
        next.run(req).await
    } else if path == KEY_PATH {
        StatusCode::UNAUTHORIZED.into_response()
    } else {
        Redirect::to(LOGIN).into_response()
    };
    if let Some(FormError(message)) = response.extensions_mut().remove::<FormError>() {
        response = (
            response.status(),
            Html(views::problem(&message, back).into_string()),
        )
            .into_response();
    }
    let icon = icon && response.status().is_success();
    let h = response.headers_mut();
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(if stylesheet {
            "public, max-age=300"
        } else if icon {
            "private, max-age=604800"
        } else {
            "no-store"
        }),
    );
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
        if icon {
            // Also when someone opens the drawing as a page of its own.
            HeaderValue::from_static("default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'")
        } else if key_page {
            KEY_CSP.clone()
        } else if !free && !legacy && !rpc {
            PAGE_CSP.clone()
        } else {
            HeaderValue::from_static(BASE_CSP)
        },
    );
    response
}
pub(super) async fn login_page(Extension(Public(public)): Extension<Public>) -> Html<String> {
    Html(views::login(None, public).into_string())
}
#[derive(Deserialize)]
pub(super) struct Login {
    key: String,
}
pub(super) async fn login(
    State(web): State<Arc<Web>>,
    Extension(Public(public)): Extension<Public>,
    headers: HeaderMap,
    Form(form): Form<Login>,
) -> WebResult {
    let _write = web.browser.writes.lock().await;
    if !web.service.access.admin(&form.key) {
        return Ok((
            StatusCode::UNAUTHORIZED,
            Html(views::login(Some("管理密钥不正确"), public).into_string()),
        )
            .into_response());
    }
    if public {
        return sign_in(&web, &headers, OVERVIEW, false).await;
    }
    let session = web.browser.open_local().context("系统随机数不可用")?;
    let cookie = HeaderValue::from_str(&format!("{session}; HttpOnly; SameSite=Strict; Path=/manage")).expect("hex session");
    Ok(([(header::SET_COOKIE, cookie)], Redirect::to(OVERVIEW)).into_response())
}
async fn sign_in(web: &Web, h: &HeaderMap, to: &str, paired: bool) -> WebResult {
    let session = random_id(32)?;
    web.browser
        .update(
            web.store.clone(),
            cookie(h, HTTPS_COOKIE).map(hash),
            Some((hash(&session), Device::new(device_label(h), paired)?)),
            false,
        )
        .await?;
    let mut resp = Redirect::to(to).into_response();
    resp.headers_mut().append(
        header::SET_COOKIE,
        secure_cookie(HTTPS_COOKIE, &session, LIFETIME),
    );
    resp.headers_mut()
        .append(header::SET_COOKIE, secure_cookie(PROOF, "", 0));
    Ok(resp)
}
pub(super) async fn logout(
    State(web): State<Arc<Web>>,
    Extension(Public(public)): Extension<Public>,
    h: HeaderMap,
) -> WebResult {
    let _write = web.browser.writes.lock().await;
    if !web.browser.authenticated(public, &h).await {
        return Ok(Redirect::to(LOGIN).into_response());
    }
    let clear = if public {
        web.browser
            .update(
                web.store.clone(),
                cookie(&h, HTTPS_COOKIE).map(hash),
                None,
                false,
            )
            .await?;
        secure_cookie(HTTPS_COOKIE, "", 0)
    } else {
        let own = cookie(&h, COOKIE).unwrap_or_default();
        web.browser
            .local
            .lock()
            .expect("local session")
            .retain(|s| !constant_time_equal(own.as_bytes(), s.as_bytes()));
        HeaderValue::from_static(
            "kurouter_manager=; HttpOnly; SameSite=Strict; Path=/manage; Max-Age=0",
        )
    };
    Ok(([(header::SET_COOKIE, clear)], Redirect::to(LOGIN)).into_response())
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct DeviceForm {
    pair: String,
    id: String,
    confirm: bool,
}
fn waiting(pair: &str, retry: bool) -> Response {
    Html(views::document("配对浏览器",html!{
        main.entry{section.login.pair-page{
            (views::brand())
            div{h1{"配对此浏览器"} p.muted{"在已登录的设备上打开「远程访问」，展开「配对新浏览器」，输入下方配对码并批准登录。"}}
            div.pair-number{
                small{"浏览器配对码 · 5 分钟内有效"}
                code.pair-code{(pair)}
            }
            @if retry {p.warning role="status"{"还未收到批准。请在已登录的设备上确认后再试。"}}
            form method="post" action=(FINISH) {
                input type="hidden" name="pair" value=(pair);
                button.primary{"完成登录" (views::icon("next"))}
            }
            small{"请勿转发配对码。"}
            a href=(LOGIN){"返回登录页"}
        }}
    }).into_string()).into_response()
}

pub(super) async fn device(
    State(web): State<Arc<Web>>,
    Extension(Public(public)): Extension<Public>,
    Path(action): Path<String>,
    h: HeaderMap,
    Form(f): Form<DeviceForm>,
) -> WebResult {
    change_devices(web, public, false, action, h, f).await
}

/// `trusted` callers proved the administrator key instead of a session.
pub(super) async fn change_devices(
    web: Arc<Web>,
    public: bool,
    trusted: bool,
    action: String,
    h: HeaderMap,
    f: DeviceForm,
) -> WebResult {
    // A request that disconnects during the SQLite write must still finish
    // consuming its pairing, or clearing all pending approvals.
    tokio::spawn(async move {
        let mgr = &web.browser;
        let _write = mgr.writes.lock().await;
        let public_flow = public && matches!(action.as_str(), "start" | "finish");
        if !public_flow && !trusted && !mgr.authenticated(public, &h).await {
            return Ok(Redirect::to(LOGIN).into_response());
        }
        let actor = cookie(&h, HTTPS_COOKIE).map(hash);
        let now = unix_time();
        let pair = f
            .pair
            .chars()
            .filter(|c| !c.is_ascii_whitespace() && *c != '-')
            .collect::<String>()
            .to_ascii_uppercase();
        match action.as_str() {
            "clear" if f.confirm => {
                mgr.update(web.store.clone(), None, None, true).await?;
                mgr.attempts.lock().unwrap().pending.clear();
                if public {
                    return Ok((
                        [(header::SET_COOKIE, secure_cookie(HTTPS_COOKIE, "", 0))],
                        Redirect::to(LOGIN),
                    )
                        .into_response());
                }
                Ok(Redirect::to("/manage/remote?done=device-revoked#browsers").into_response())
            }
            "revoke" if f.confirm => {
                let target = {
                    let s = mgr.sessions.lock().await;
                    s.devices
                        .iter()
                        .find(|(key, d)| {
                            d.id == f.id && s.hashes.get(*key).is_some_and(|until| *until > now)
                        })
                        .map(|(k, _)| k.clone())
                        .context("该设备已下线，请刷新设备列表")?
                };
                if public && actor.as_ref() == Some(&target) {
                    return Err(Problem(
                        StatusCode::BAD_REQUEST,
                        "请使用当前浏览器的退出登录按钮".into(),
                    ));
                }
                mgr.update(web.store.clone(), Some(target), None, false)
                    .await?;
                Ok(Redirect::to("/manage/remote?done=device-removed#browsers").into_response())
            }
            "start" if public => {
                let proof = random_id(32)?;
                let id = random_id(6)?.to_ascii_uppercase();
                let mut a = mgr.attempts.lock().unwrap();
                a.pending.retain(|_, v| v.until > now);
                if a.pending.len() >= 128 || a.pending.contains_key(&id) {
                    return Err(Problem(
                        StatusCode::TOO_MANY_REQUESTS,
                        "配对请求过多，请稍后再试".into(),
                    ));
                }
                a.pending.insert(
                    id.clone(),
                    Pair {
                        proof: hash(&proof),
                        until: now + 300,
                        approval: None,
                    },
                );
                let mut page = waiting(&id, false);
                page.headers_mut()
                    .insert(header::SET_COOKIE, secure_cookie(PROOF, &proof, 300));
                Ok(page)
            }
            "approve" => {
                if public && !mgr.allow(&h) {
                    return Err(Problem(
                        StatusCode::TOO_MANY_REQUESTS,
                        "批准请求过多，请稍后再试".into(),
                    ));
                }
                let mut a = mgr.attempts.lock().unwrap();
                let p = a
                    .pending
                    .get_mut(&pair)
                    .filter(|p| p.until > now)
                    .context("配对码无效或已过期，请在新浏览器重新配对")?;
                if public && cookie(&h, PROOF).is_some_and(|s| hash(s) == p.proof) {
                    return Err(Problem(
                        StatusCode::BAD_REQUEST,
                        "请在另一台已登录的设备上批准".into(),
                    ));
                }
                p.approval = Some(if public {
                    Approval::Public(actor.context("请先登录管理端")?)
                } else {
                    Approval::Local
                });
                Ok(Redirect::to("/manage/remote?done=device-approved#browsers").into_response())
            }
            "finish" if public => {
                let approval = {
                    let a = mgr.attempts.lock().unwrap();
                    let Some(p) = a.pending.get(&pair).filter(|p| p.until > now) else {
                        return Ok(expired());
                    };
                    if !cookie(&h, PROOF).is_some_and(|s| hash(s) == p.proof) {
                        return Err(Problem(
                            StatusCode::FORBIDDEN,
                            "请使用发起配对的浏览器".into(),
                        ));
                    }
                    p.approval.clone()
                };
                match approval {
                    None => return Ok(waiting(&pair, true)),
                    Some(Approval::Public(issuer)) => {
                        if !mgr
                            .sessions
                            .lock()
                            .await
                            .hashes
                            .get(&issuer)
                            .is_some_and(|until| *until > now)
                        {
                            mgr.attempts.lock().unwrap().pending.remove(&pair);
                            return Ok(expired());
                        }
                    }
                    Some(Approval::Local) => {}
                }
                let response = sign_in(
                    &web,
                    &h,
                    "/manage/remote?done=device-connected#browsers",
                    true,
                )
                .await?;
                mgr.attempts.lock().unwrap().pending.remove(&pair);
                Ok(response)
            }
            _ => Err(Problem(
                StatusCode::BAD_REQUEST,
                "请选择有效的设备操作并确认".into(),
            )),
        }
    })
    .await
    .context("无法完成设备操作")?
}

fn expired() -> Response {
    Html(
        views::document(
            "重新配对",
            html! {
                main.entry{section.login.pair-page{
                    (views::brand()) h1{"配对已失效"}
                    p.muted{"配对码已过期、已使用或批准已撤回。请重新获取配对码。"}
                    form method="post" action=(START){button.primary{"重新配对"}}
                    a href=(LOGIN){"返回登录页"}
                }}
            },
        )
        .into_string(),
    )
    .into_response()
}
