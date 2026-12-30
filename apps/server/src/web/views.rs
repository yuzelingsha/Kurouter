mod access;
mod availability;
mod diagnostics;
mod plugins;
pub(super) use availability::RouteStates;
use availability::State as RouteState;
use super::Filter;
pub(super) use access::access;
pub(super) use plugins::plugins;
use kurouter_core::{
    AppConfig, Protocol, Provider, Route, Snapshot, plugins::ChannelInfo,
    oauth::{AccountSummary, antigravity_model_presets},
    access::history::{History, LIMITS}, stats::{Outcome, RequestRecord, Stats, UsageSummary},
};
use maud::{DOCTYPE, Markup, html};
use std::collections::BTreeMap;

const PAGES: [(&str, &str); 7] = [
    ("overview", "总览"),
    ("requests", "调用记录"),
    ("access", "渠道管理"),
    ("models", "模型管理"),
    ("plugins", "插件管理"),
    ("api", "API Key"),
    ("remote", "远程访问"),
];

// A CDN may keep a stylesheet longer than the origin's five-minute TTL.
static STYLE_URL: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    let hash = ring::digest::digest(&ring::digest::SHA256, super::STYLE.as_bytes());
    format!(
        "/manage/style.css?v={}",
        URL_SAFE_NO_PAD.encode(&hash.as_ref()[..12])
    )
});

// A link changing only the fragment never reaches the server. Render a new
// query on each page so repeated refreshes still request fresh data.
pub(super) fn refresh_url(path: &str, section: &str) -> String {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let join = if path.contains('?') { '&' } else { '?' };
    format!("{path}{join}refresh={stamp}#{section}")
}
pub(super) fn checked_at(epoch: u64) -> String {
    let t = (epoch + 28800) % 86400;
    format!("北京时间 {:02}:{:02}:{:02}", t / 3600, t / 60 % 60, t % 60)
}
pub(super) fn document(title: &str, content: Markup) -> Markup {
    html! { (DOCTYPE) html lang="zh-CN" { head {
        meta charset="utf-8"; meta name="viewport" content="width=device-width, initial-scale=1";
        title { (title) " · Kurouter" }
        link rel="stylesheet" href=(STYLE_URL.as_str());
    } body { (content) } } }
}

pub(super) fn icon(name: &str) -> Markup {
    let path = match name {
        "overview" => "M3 3h7v7H3zM14 3h7v7h-7zM3 14h7v7H3zM14 14h7v7h-7z",
        "access" => "M8 3v5m8-5v5M5 8h14v3a7 7 0 0 1-14 0zM12 18v3",
        "models" => "M3 6l9-4 9 4-9 4zM3 11.5l9 4 9-4M3 17l9 4 9-4",
        "plugins" => "M10 4a2 2 0 1 1 4 0v2h5v5h-2a2 2 0 1 0 0 4h2v5H5v-5h2a2 2 0 1 0 0-4H5V6h5z",
        "activity" => "M2 12h5l3-8 4 16 3-8h5",
        "remote" => {
            "M2 12a10 10 0 1 0 20 0a10 10 0 1 0-20 0M2 12h20M12 2c-6 5-6 15 0 20 6-5 6-15 0-20Z"
        }
        "menu" => "M3 5h18M3 12h18M3 19h18",
        "daily" => "M4 20V10h4v10zM10 20V4h4v16zM16 20v-7h4v7z",
        "cloud" => "M7 18a5 5 0 1 1 1-10 6 6 0 0 1 11 3 3.5 3.5 0 1 1-1 7H7Z",
        "mcp" => "M4 3h6v6H4zM14 15h6v6h-6zM7 9v6a3 3 0 0 0 3 3h4M16 4v6M13 7h6",
        "down" => "M6 9l6 6 6-6",
        "close" => "M6 6l12 12M18 6 6 18",
        "calendar" => "M4 5h16v15H4zM4 10h16M8 3v4m8-4v4",
        "download" => "M12 4v11m-5-5 5 5 5-5M4 20h16",
        "chevron" => "M9 5l7 7-7 7",
        "plus" => "M12 5v14M5 12h14",
        "search" => "M18 10a7.5 7.5 0 1 1-15 0 7.5 7.5 0 1 1 15 0m-2 6 5 5",
        "check" => "m5 12 5 5L20 6",
        "copy" => "M9 9h12v12H9zM15 5V3H3v12h2",
        "eye" => {
            "M2 12s3.5-7 10-7 10 7 10 7-3.5 7-10 7S2 12 2 12zM9 12a3 3 0 1 0 6 0 3 3 0 0 0-6 0"
        }
        "hide" => {
            "M3 3l18 18M5.5 6.5C3 8.7 2 12 2 12s3.5 7 10 7c1.8 0 3.4-.5 4.7-1.2M9 5.4A11 11 0 0 1 12 5c6.5 0 10 7 10 7s-.6 1.4-2.1 3.1"
        }
        "alert" => "M12 3 2 20h20L12 3Zm0 6v4m0 3v.1",
        "bolt" => "M13 2 4 14h7l-1 8L20 9h-8z",
        "link" => {
            "M10 13a5 5 0 0 0 7.5.5l3-3a5 5 0 0 0-7-7l-1.8 1.8M14 11a5 5 0 0 0-7.5-.5l-3 3a5 5 0 0 0 7 7l1.8-1.8"
        }
        "api" | "key" => "M14 13a5.5 5.5 0 1 0-3-3L3 18v3h4v-3h3v-2zM16.5 7.5h.01",
        "next" => "M4 12h16m-6-6 6 6-6 6",
        "stop" => "M6 6h12v12H6z",
        "start" => "M7 4l13 8-13 8z",
        "exit" => "M10 4H4v16h6m-1-8h12m-4-4 4 4-4 4",
        "refresh" => "M20 10a8 8 0 1 0-.5 6M20 4v6h-6",
        "memory" => "M5 5h14v14H5zM9 9h6v6H9zM9 2v3m6-3v3M9 19v3m6-3v3M2 9h3m-3 6h3m14-6h3m-3 6h3",
        "speed" => "M4 18a10 10 0 1 1 16 0H4zM10 15l6-7M5 12h1m12 0h1M12 5v1",
        "cache" => "M12 3a9 9 0 1 0 9 9h-9zM16 2.5V8h5.5A10 10 0 0 0 16 2.5z",
        "requests" => "M5 3h14v18H5zM9 8h6m-6 4h6m-6 4h3",
        "pair" => {
            "M4 4h16a2 2 0 0 1 2 2v11a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V6a2 2 0 0 1 2-2ZM2 9h20M8 14h8m-4-3v6"
        }
        "monitor" => {
            "M4 4h16a2 2 0 0 1 2 2v10a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V6a2 2 0 0 1 2-2ZM8 21h8m-4-3v3"
        }
        "phone" => "M8 2h8a2 2 0 0 1 2 2v16a2 2 0 0 1-2 2H8a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2ZM11 18h2",
        "logo" => "M3 17 13 7h7m-5-4 5 4-5 4M4 7h1.5L9 10.5M12 14l3 3h5m-5-4 5 4-5 4",
        _ => "M5 12h14M12 5v14",
    };
    html! { svg.icon viewBox="0 0 24 24" fill="none" stroke="currentColor"
        stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true" {
        path d=(path) {}
    } }
}

pub(super) fn picture(mark: &str) -> Markup {
    match mark {
        "api" => return icon("link"),
        "plugin" => return icon("plugins"),
        _ => {}
    }
    if mark.starts_with('/') {
        return html! {img.brand-image src=(mark) alt="";};
    }
    html! { svg.brand-image aria-hidden="true" focusable="false" {use href={"#ar-" (mark)} {}} }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Channel<'a> {
    Official(&'static str),
    Plugin(&'a str),
    Supplier(&'a str),
}

fn channel(p: &Provider) -> Channel<'_> {
    if let Some(kind) = kurouter_core::config::official_kind(p) {
        Channel::Official(kind_value(kind))
    } else if p.base_url.starts_with("plugin://") {
        // The runtime provider carries the logical site, not a user-supplied name.
        Channel::Plugin(&p.name)
    } else {
        Channel::Supplier(&p.id)
    }
}

impl<'a> Channel<'a> {
    fn token(self) -> String {
        match self {
            Self::Official(kind) => format!("oauth:{kind}"),
            Self::Plugin(id) => format!("plugin:{id}"),
            Self::Supplier(id) => format!("supplier:{id}"),
        }
    }

    fn title(self, channels: &[ChannelInfo], fallback: &str) -> String {
        match self {
            Self::Official("chatgpt") => "ChatGPT OAuth".to_owned(),
            Self::Official(_) => "Antigravity OAuth".to_owned(),
            Self::Plugin(id) => plugin_label(id, channels),
            Self::Supplier(_) => fallback.to_owned(),
        }
    }

    fn mark(self, channels: &[ChannelInfo]) -> String {
        match self {
            Self::Official(kind) => kind.into(),
            Self::Plugin(id) => plugin_mark(id, channels),
            Self::Supplier(_) => "api".into(),
        }
    }
}

// A model family is independent of the channel that accepted the request.
pub(super) fn model_image(name: &str) -> Markup {
    let normalized = name.rsplit('/').next().unwrap_or(name).to_ascii_lowercase();
    let family = [
        ("gpt-", "openai"),
        ("chatgpt-", "openai"),
        ("codex", "openai"),
        ("claude", "claude"),
        ("gemini", "gemini"),
        ("deepseek", "deepseek"),
        ("qwen", "qwen"),
        ("glm", "zhipu"),
        ("kimi", "kimi"),
        ("minimax", "minimax"),
        ("grok", "grok"),
    ]
    .into_iter()
    .find(|(prefix, _)| normalized.starts_with(*prefix))
    .map(|(_, icon)| icon);
    html! {span.model-image{@if let Some(f)=family{(picture(f))}@else{(icon("models"))}}}
}

pub(super) fn brand() -> Markup {
    html! { span.brand { span.mark { (icon("logo")) } "Kurouter" } }
}

pub(super) fn login(error: Option<&str>, public: bool) -> Markup {
    document(
        "登录",
        html! { main.entry {
            div.welcome {
                div.illustration {
                    (brand())
                    (maud::PreEscaped(include_str!("routing.svg")))
                    div.legend aria-hidden="true" { span { "客户端" } span { "本机网关" } span { "模型服务" } }
                }
                section.signin {
                    div { h1 { "登录管理端" } p.muted { "登录需要管理密钥。API Key 只能调用模型。" } }
                    form method="post" action="/manage/login" {
                        label for="admin" { "管理密钥" }
                        div.secret { (icon("key"))
                            input id="admin" type="password" name="key" autocomplete="current-password" maxlength="8192"
                                aria-invalid=(if error.is_some() {"true"} else {"false"}) placeholder="请输入管理密钥" autofocus required;
                        }
                        @if let Some(message) = error { p.error role="alert" { (message) } }
                        button.primary { "进入管理端" (icon("next")) }
                    }
                    @if public {
                        form.help method="post" action="/manage/device/start" {
                            button {(icon("pair")) "配对此浏览器"}
                            p{"也可以用已登录的浏览器批准登录。"}
                        }
                    } @else {details.help {
                        summary { "如何获取管理密钥？" }
                        p { "在运行服务的终端中，进入项目根目录后执行" }
                        code { "./target/release/kurouter admin-key" }
                        p { "如果启动时指定了 " code { "--data-dir" } "，请加上相同的目录参数。" }
                    }}
                }
            }
        } },
    )
}

pub(super) fn problem(message: &str, back: (&str, &str)) -> Markup {
    document(
        "操作未完成",
        html! { main.entry { section.login {
            (brand()) h1 { "操作未完成" } p.error role="alert" { (message) } a.button href=(back.0) { (back.1) }
        } } },
    )
}

pub(super) fn authorize(url: &str, back: &str) -> Markup {
    document(
        "账号授权",
        html! { main.entry { section.login { (brand()) h1 { "连接官方账号" }
            p { "授权完成后，回到渠道管理就能看到账号。" }
            a.button.primary href=(url) target="_blank" rel="noreferrer" { "打开官方授权页面" }
            a.button href=(back) { "返回渠道管理" }
        } } },
    )
}

pub(super) fn layout(
    page: &str,
    running: Option<u16>,
    configured_port: u16,
    changed: bool,
    filter: &Filter,
    retrying: bool,
    body: Markup,
) -> Markup {
    let done = filter.done.as_str();
    let dismiss = if page == "models" {
        filter.route_url(filter.page, None, false)
    } else if page == "access" {
        Filter { done: String::new(), ..filter.clone() }.access_url()
    } else {
        format!("/manage/{page}")
    };
    let title = PAGES.iter().find(|p| p.0 == page).map_or(if page == "release" { "更新" } else { "设置" }, |p| p.1);
    let navigation = html! {
        nav aria-label="主导航" {
            @for (slug,label) in PAGES {
                @let selected = page == slug;
                @let destination=match (page,slug) {
                    ("overview"|"requests"|"access","access") => filter.access_url(),
                    ("access"|"overview"|"requests","requests") => filter.request_url(),
                    ("models","requests") if !filter.request_focus.is_empty() => filter.request_url(),
                    ("overview","overview") if filter.tab.is_empty() => filter.overview_url(),
                    _ => format!("/manage/{slug}"),
                };
                a.current[selected] data-page=(slug) href=(destination) aria-current=[selected.then_some("page")] {
                    (icon(slug)) span { (label) }
                }
            }
        }
    };
    document(
        title,
        html! {
        (maud::PreEscaped(include_str!("brands.svg")))
        div.shell {
            a.skip-link href="#main-content" { "跳到主要内容" }
            header.mast {div.bar {
                button.open-menu popovertarget="mobile-menu" aria-label="打开菜单"{(icon("menu"))}
                a.home href="/manage/overview" aria-label="Kurouter 总览" { (brand()) }
                (&navigation)
                div.mobile-menu id="mobile-menu" popover="auto" { (navigation) }
                details.gateway {
                    summary title="网关操作与退出登录" {
                        span.status.live[running.is_some()] { @if running.is_some() { "网关运行中" } @else if retrying { "重试中" } @else { "网关已停止" } }
                        (icon("down"))
                    }
                    div.gatewaymenu {
                        small { "本机网关" } code { "127.0.0.1:" (running.unwrap_or(configured_port)) }
                        form method="post" action=(if running.is_some() || retrying { "/manage/gateway/stop" } else { "/manage/gateway/start" }) {
                            button.primary[running.is_none() && !retrying] { @if running.is_some() { (icon("stop")) "停止网关" } @else if retrying { (icon("stop")) "停止重试" } @else { (icon("start")) "启动网关" } }
                        }
                        form method="post" action="/manage/release/check" { button.quiet { (icon("refresh")) "检查更新" } }
                        form method="post" action="/manage/logout" { button.quiet aria-label="退出管理端" { (icon("exit")) "退出管理端" } }
                    }
                }
            }}
            main.workspace id="main-content" tabindex="-1" aria-label=(title) {
                h1.sr-only { (title) }
                @if retrying{div.notice{"网关启动失败，正在自动重试。请检查端口、渠道设置和环境变量。" form.inline method="post" action="/manage/gateway/stop"{button.mini{"停止重试"}}}}
                @if changed { p.notice role="status" { "新配置已保存，网关仍在使用上一版。" } }
                @else if done == "saved" && !matches!(page,"api"|"settings") { div.notice.success role="status" { @match page {"models"=>{"模型设置已保存。"},"access"=>{"渠道设置已保存。"},"plugins"=>{"插件设置已保存。"},"requests"=>{"保留条数已保存。"},_=>{"配置已保存。"}} a href=(dismiss) aria-label="关闭提示" { "×" } } }
                @if done == "wsl" { p.notice role="status" { "网关已启动，部分 WSL 分发版未连接。" } }
                (body)
            }
        }
        (page_script())
        },
    )
}

// Hashed in the content security policy, so the text must stay unescaped.
fn page_script() -> Markup {
    html! {script data-cfasync="false" {(maud::PreEscaped(super::PAGE_SCRIPT))}}
}

pub(super) fn overview_fields(filter: &Filter, exclude: &[&str]) -> Markup {
    html! {
        @for (name,value) in filter.overview_params() {
            @if !exclude.contains(&name) { input type="hidden" name=(name) value=(value); }
        }
    }
}
fn amount(n: u64) -> String {
    super::usage::amount(n)
}
fn count(n: Option<u64>) -> String {
    super::usage::tokens(n)
}
fn rate(n: Option<f64>) -> String {
    n.map(|n| format!("{:.1}%", n * 100.0))
        .unwrap_or_else(|| "—".into())
}
fn tps(n: Option<f64>) -> String {
    n.map(|n| format!("{n:.1}")).unwrap_or_else(|| "—".into())
}
// Cancellation can also come from the gateway. A durable job can be
// interrupted before any HTTP status is available.
fn outcome_label(outcome: Outcome) -> &'static str {
    match outcome {
        Outcome::Cancelled => "取消",
        Outcome::Interrupted => "中断",
        other => other.label(),
    }
}
// A failure is shown as its status code in red. The reason is in the details.
fn result(r: &RequestRecord) -> Markup {
    if r.outcome == Outcome::Failed && let Some(code) = failed_status(r) {
        let reason = r.failure.as_ref().map_or("失败", |f| f.label());
        return bad_code(code, reason);
    }
    html! {span.result.ok[r.outcome==Outcome::Success].bad[diagnostics::failed(r)] { (outcome_label(r.outcome)) }}
}
/// What the caller received, or the diagnosed code when the response had already started.
fn failed_status(r: &RequestRecord) -> Option<u16> {
    r.http_status.filter(|code| *code >= 400).or_else(|| r.failure.as_ref().map(failure_code))
}
fn failure_code(f: &kurouter_core::stats::Failure) -> u16 {
    f.upstream_status.unwrap_or(f.status)
}
fn bad_code(code: u16, reason: &str) -> Markup {
    html! {span.result.bad title=(reason) aria-label={"失败 " (code)} {(code)}}
}
fn source<'a>(providers: &'a BTreeMap<String, String>, r: &'a RequestRecord) -> &'a str {
    if r.local_estimate {
        return "本地估算";
    }
    r.attempts
        .last()
        .map(|a| {
            providers
                .get(&a.provider_id)
                .map_or("已下线渠道", String::as_str)
        })
        .unwrap_or("未选择渠道")
}
fn source_select(
    providers: &BTreeMap<String, String>,
    selected: &str,
    name: &str,
    label: &str,
    default_label: &str,
) -> Markup {
    html! { select name=(name) aria-label=(label) {
        option value="" { (default_label) }
        @if !selected.is_empty() && !providers.contains_key(selected) {
            option value=(selected) selected { "原渠道已下线" }
        }
        @for (id, name) in providers { option value=(id) selected[id == selected] { (name) } }
    } }
}

// Provider and account switches are independent of the route switch. Keep
// Antigravity eligible for project discovery, like the gateway's account list.
fn unavailable_sources<'a>(
    cfg: &'a AppConfig,
    accounts: &[AccountSummary],
    authority: &kurouter_core::oauth::Accounts,
) -> BTreeMap<&'a str, &'static str> {
    let accounts: BTreeMap<_, _> = accounts.iter().map(|a| (a.id.as_str(), a)).collect();
    cfg.providers
        .iter()
        .filter_map(|p| {
            let reason = if !p.enabled {
                "渠道已停用"
            } else if p.oauth_account.is_none() && p.protocols.is_empty() {
                "未选择协议"
            } else {
                match accounts.get(p.oauth_account.as_deref()?) {
                    None => "账号已移除",
                    Some(a) if !a.enabled => "账号已停用",
                    Some(a) if authority.ownership_blocked(&a.id) => "交接待确认",
                    Some(a) if a.needs_login && authority.following(&a.id) => "等待原服务授权",
                    Some(a)
                        if a.needs_login
                            || (a.kind == kurouter_core::oauth::AccountKind::Chatgpt
                                && !a.can_infer) =>
                    {
                        "需重新登录"
                    }
                    _ => return None,
                }
            };
            Some((p.id.as_str(), reason))
        })
        .collect()
}

pub(super) struct Endpoints {
    pub running: Option<u16>,
    pub port: u16,
    pub tailscale: Option<std::net::SocketAddrV4>,
    pub public: Option<String>,
    pub tunnel: Option<kurouter_core::tunnel::system::External>,
}

// The button needs the page script. Without it the text is still selectable.
pub(super) fn copy_field(value: &str) -> Markup {
    html! {
        span.copy-field {
            code dir="ltr" {(value)}
            button.copy type="button" data-copy=(value) title="复制" aria-label={"复制 " (value)} {(icon("copy")) (icon("check"))}
        }
    }
}

pub(super) fn endpoints(e: &Endpoints) -> Markup {
    let local = format!("http://127.0.0.1:{}", e.running.unwrap_or(e.port));
    let mut rows = Vec::new();
    if let Some(url) = &e.public {
        rows.push(("net-public", "公网", "任何网络可用", url.trim_end_matches('/').to_owned()));
    }
    if let Some(addr) = e.tailscale {
        rows.push(("net-lan", "内网", "连上 Tailscale 时用，更快", format!("http://{addr}")));
    }
    rows.push(("net-local", "本机", "仅这台服务器上的程序可用", local));
    html! {
        aside.endpoints id="endpoints" {
            @for (i,(id,..)) in rows.iter().enumerate() {
                input.choice type="radio" name="net" id=(id) data-keep checked[i==0];
            }
            div.rowhead {
                h3{"接入地址"}
                a.button.mini href="/manage/api#clients" {(icon("key")) "API Key"}
            }
            @if rows.len()>1 {
                div.tabs role="group" aria-label="从哪里访问" {
                    @for (id,name,..) in &rows {label for=(id) {(name)}}
                }
            }
            @for (id,_,note,base) in &rows {
                div class={"endpoint-group " (id)} {
                    small{(note)}
                    @for (label,mark,path) in [("OpenAI、Codex","openai","/v1"),("Claude","claude",""),("Gemini","gemini","/v1beta")] {
                        div.endpoint-row{span.protocol-name{(picture(mark)) (label)} (copy_field(&format!("{base}{path}")))}
                    }
                }
            }
        }
    }
}

pub(super) fn overview(
    states: &RouteStates<'_>,
    memory: Option<&kurouter_core::memory::ProcessMemory>,
    channels: &[ChannelInfo],
    stats: Option<&Stats>,
    filter: &Filter,
    usage: super::usage::OverviewUsage,
    endpoint: &Endpoints,
) -> Markup {
    let totals = stats.map(Stats::snapshot).unwrap_or_default();
    let recent = stats.map(Stats::recent_snapshot).unwrap_or_default();
    let summary = UsageSummary::from_records(recent.iter().map(AsRef::as_ref));
    let mib = |b: u64| format!("{:.1} MiB", b as f64 / 1048576.0);
    let children = channels
        .iter()
        .filter(|c| c.pid.is_some())
        .map(|c| c.resident_bytes)
        .sum::<Option<u64>>();
    let used = memory.and_then(|m| m.bytes).zip(children);
    let failed = recent.iter().filter(|r| diagnostics::failed(r)).count();
    html! {
        div.statusbar id="usage" {
            // The menu always shows the gateway, only trouble is worth repeating.
            @if endpoint.running.is_none() {span.status.warning{"网关已停止"}}
            span.fact{"处理中 " b{(totals.active)}}
            @if let Some((p,c))=used {
                span.fact title={"主进程 " (mib(p)) "，渠道进程 " (mib(c))} {"内存 " b{(mib(p+c))}}
            }
            @if let Some(speed)=summary.average_tps() {
                span.fact title={"最近 " (recent.len()) " 条请求的平均值，含等待时间"} {"输出速度 " b{(format!("{speed:.1}"))} " Token/秒"}
            }
            @if let Some(t)=&endpoint.tunnel {
                span.fact{"Cloudflare 隧道 " b.live[t.ready==Some(true)].warning[t.ready!=Some(true)]{(t.label())}}
            }
            div.actions {
                @if failed>0 {a.button.mini.bad href=(Filter{errors:"failed".into(), ..filter.clear_requests()}.request_url()) {(icon("alert")) "最近失败 " (failed) " 次"}}
                @if states.all.held>0 {a.button.mini.warn href="/manage/models?mode=cooling" {(icon("alert")) (states.all.held) " 条线路暂停"}}
                a.button.mini href=(refresh_url(&filter.overview_url(),"today")) {(icon("refresh")) "刷新"}
            }
        }
        (usage.home)
        (usage.body)
    }
}

fn success_meter(usage: &kurouter_core::access::Usage) -> Markup {
    let settled = usage.succeeded + usage.failed;
    if settled == 0 {
        return html! {};
    }
    let pct = 100.0 * usage.succeeded as f64 / settled as f64;
    html! {svg.success-meter viewBox="0 0 100 5" preserveAspectRatio="none" aria-hidden="true" {
        rect.track width="100" height="5" {}
        rect.good width=(pct) height="5" {}
    }}
}

fn revision(n: i64) -> Markup {
    html! { input type="hidden" name="revision" value=(n); }
}
fn toggle(action: &str, id: &str, enabled: bool, rev: i64) -> Markup {
    html! { form.inline method="post" action=(action) { (revision(rev)) input type="hidden" name="id" value=(id);
        input type="hidden" name="enabled" value=(if enabled { "no" } else { "yes" });
        button.mini { @if enabled { "停用" } @else { "启用" } }
    } }
}
pub(super) fn kind_value(k: kurouter_core::oauth::AccountKind) -> &'static str {
    match k {
        kurouter_core::oauth::AccountKind::Antigravity => "antigravity",
        kurouter_core::oauth::AccountKind::Chatgpt => "chatgpt",
    }
}

/// The plug-in behind a channel, which can be one of its sites.
fn plugin_of<'a>(id: &str, channels: &'a [ChannelInfo]) -> Option<&'a ChannelInfo> {
    channels
        .iter()
        .find(|c| c.id == id && c.sites.is_empty())
        .or_else(|| channels.iter().find(|c| c.sites.iter().any(|s| s.id == id) || c.stray.as_deref() == Some(id)))
        .or_else(|| channels.iter().find(|c| c.id == id))
}

pub(super) fn plugin_label(id: &str, channels: &[ChannelInfo]) -> String {
    let Some(c) = plugin_of(id, channels) else { return id.to_owned() };
    match c.sites.iter().find(|s| s.id == id) {
        Some(site) if site.label.contains(&c.label) => site.label.clone(),
        Some(site) => format!("{} {}", c.label, site.label),
        None if c.stray.as_deref() == Some(id) => format!("{} 未识别站点", c.label),
        None => c.label.clone(),
    }
}

/// What `picture` draws for a plug-in: its own icon or the general one.
pub(super) fn plugin_mark(id: &str, channels: &[ChannelInfo]) -> String {
    let Some((c, svg)) = plugin_of(id, channels).and_then(|c| Some((c, c.icon.as_ref()?))) else {
        return "plugin".into();
    };
    // A new drawing gets a new address, so that the old one can stay cached.
    let hash = ring::digest::digest(&ring::digest::SHA256, svg.as_bytes());
    let version: String = hash.as_ref()[..6].iter().map(|b| format!("{b:02x}")).collect();
    format!("/manage/plugin/icon/{}?v={version}", c.id)
}

// Only an official account binding identifies OAuth. Other providers can
// use the same API protocol, and their own display names must stay intact.
pub(super) fn provider_label(cfg: &AppConfig, provider: &Provider) -> String {
    use kurouter_core::config::official_kind;
    let Some(kind) = official_kind(provider) else {
        return provider.name.clone();
    };
    let label = format!("{} OAuth", kind.label());
    let mut peers = cfg
        .providers
        .iter()
        .filter(|p| official_kind(p) == Some(kind));
    if peers.clone().nth(1).is_some()
        && let Some(index) = peers.position(|p| p.id == provider.id)
    {
        format!("{label} · 账号 {}", index + 1)
    } else {
        label
    }
}

fn supplier_form(rev: i64, p: Option<&Provider>) -> Markup {
    html! { form.edit method="post" action="/manage/update/supplier" { (revision(rev))
        @if let Some(p) = p { input type="hidden" name="id" value=(p.id); }
        div.fields {
            label { "名称" input name="name" maxlength="256" value=[p.map(|p| &p.name)] placeholder="自己认得出就行" required; }
            label { "Base URL" input type="url" name="base_url" placeholder="https://api.example.com/v1" value=[p.map(|p| &p.base_url)] required; }
            label { "API Key" input type="password" name="key" maxlength="8192" required[p.is_none()] autocomplete="new-password"
                placeholder=(if p.is_some() { "留空则不更换" } else { "供应商提供的密钥" }); }
        }
        fieldset { legend { "它支持哪些接口" } div.checks {
            @for (name, proto) in [("openai", Protocol::Openai), ("claude", Protocol::Claude), ("responses", Protocol::Responses)] {
                label { input type="checkbox" name=(name) checked[p.map_or(proto == Protocol::Openai, |p| p.supports_protocol(proto))]; (proto.label()) }
            }
            label title="少数 Claude 兼容服务用 Authorization: Bearer 而不是 x-api-key" { input type="checkbox" name="bearer" checked[p.is_some_and(|p| p.bearer_auth)]; "Claude 接口用 Bearer 认证" }
        } }
        div.actions { button.primary { @if p.is_some() { "保存" } @else { "添加" } }
            a.button href="/manage/access?account_tab=suppliers" { "取消" }
        }
    } }
}

fn route_limits(cfg: &AppConfig, provider: &Provider, r: &Route, focused: bool) -> Markup {
    let entries = kurouter_core::routing::route_endpoints(cfg, provider, r);
    let names = |protocols: &[Protocol]| protocols.iter().map(|p| match p {
        Protocol::Openai => "Chat",
        _ => p.label(),
    }).collect::<Vec<_>>().join("、");
    let text = !entries.native.is_empty() || !entries.converted.is_empty();
    let caps = r.capabilities;
    let blocked: Vec<_> = [
        (!caps.tools, "工具"), (!caps.thinking, "思考"), (!caps.vision, "图片输入"),
    ].into_iter().filter_map(|(off, name)| off.then_some(name)).collect();
    html! {
        details.route-limits open[focused] {
            summary {
                (icon("chevron")) "接口和限制"
                @if entries.is_empty() {span.warning{"无匹配入口"}}
                @else if !text {span{"仅图片接口"}}
                @else if !blocked.is_empty() {span.warning{(blocked.join("、")) " 受限"}}
            }
            div {
                @if !entries.native.is_empty() {span{"原生推理 · " (names(&entries.native))}}
                @if !entries.converted.is_empty() {span{"经转换 · " (names(&entries.converted))}}
                @if !text {span{"无常规推理入口"}}
                @if text {
                    @if blocked.is_empty() {span{"本地未禁用工具、思考或图片输入"}}
                    @else {span{"路由禁用 · " (blocked.join("、"))}}
                }
                span{"独立图片接口 · "
                    @if entries.image_generation {"生成"} @else {"不可生成"}
                    " / "
                    @if entries.image_edit {"编辑"}
                    @else if entries.image_generation && !caps.vision {"不可编辑（图片输入已禁用）"}
                    @else {"不可编辑"}
                }
                small{"仅核对路由规则。转换可能限制字段，上游能力未验证。"}
            }
        }
    }
}

struct Line<'a> {
    route: &'a Route,
    provider: Option<&'a Provider>,
    state: RouteState,
}

// Channels with equal priority share a step because the gateway rotates them.
fn steps(lines: &[Line<'_>]) -> Vec<usize> {
    let mut n = 0;
    lines.iter().enumerate().map(|(i, l)| {
        if i > 0 && l.route.priority != lines[i - 1].route.priority { n += 1; }
        n
    }).collect()
}

fn step(n: usize) -> String {
    char::from_u32(0x2460 + n as u32).filter(|_| n < 20).map_or_else(|| format!("{}.", n + 1), String::from)
}

pub(super) fn models(
    saved: &Snapshot,
    filter: &Filter,
    stats: Option<&Stats>,
    active: Option<&kurouter_core::Gateway>,
    labels: &BTreeMap<String, String>,
    states: &RouteStates<'_>,
    channels: &[ChannelInfo],
    published: Option<std::collections::BTreeSet<String>>,
    history: Option<&History>,
) -> Markup {
    let cfg = active.map_or(&saved.config, |g| &g.config);
    let providers: BTreeMap<_, _> = cfg.providers.iter().map(|p| (p.id.as_str(), p)).collect();
    let saved_labels;
    let names = if active.is_some() {
        labels
    } else {
        saved_labels = cfg.providers.iter()
            .map(|p| (p.id.clone(), provider_label(cfg, p)))
            .collect::<BTreeMap<_, _>>();
        &saved_labels
    };
    let source_name = |r: &Route| names.get(&r.provider_id).map_or("渠道已移除", String::as_str);
    let mut prior_model = None;
    let focused = if let Some(index) = filter.request_attempt {
        let attempt = stats.and_then(|stats| {
            let recent = stats.recent_snapshot();
            let saved = history.map(|h| &h.records);
            let r = recent.iter().map(|r| &**r).chain(saved.into_iter().flatten()).find(|r| r.id == filter.request_focus)?;
            prior_model = r.model.clone();
            r.attempts.get(index.checked_sub(1)?).cloned()
        });
        let Some(attempt) = attempt else {
            return html! {div.notice role="status" {
                "调用记录里已找不到这次尝试，无法定位线路。"
                a.button.mini href=(filter.request_url()) {"返回请求列表"}
            }};
        };
        Some(attempt)
    } else {
        None
    };
    let query = filter.q.trim().to_lowercase();
    // A name keeps all of its channels. Hiding a fallback because it does not
    // match the search would misstate the order requests actually follow.
    let mut groups: BTreeMap<&str, Vec<Line<'_>>> = BTreeMap::new();
    for r in &cfg.routes {
        if let Some(a) = &focused {
            // Plugin route IDs contain a catalog index that may be reused on reload.
            if r.provider_id != a.provider_id || r.id != a.route_id
                || prior_model.as_ref().is_none_or(|model| model != &r.public_model)
            {
                continue;
            }
        }
        groups.entry(&r.public_model).or_default().push(Line {
            route: r, provider: providers.get(r.provider_id.as_str()).copied(), state: states.state(r),
        });
    }
    if groups.is_empty() && let Some(a) = &focused {
        return html! {div.notice role="status" {
            "当前配置里找不到这次尝试用的线路，模型列表可能已变化。"
            a.button.mini href=(filter.request_url()) {"返回原请求"}
            a.button.mini href=(filter.focus_url(&a.provider_id)) {"查看原渠道"}
        }};
    }
    if focused.is_none() {
        groups.retain(|name, lines| {
            (filter.source.is_empty() || lines.iter().any(|l| l.route.provider_id == filter.source))
                && (query.is_empty() || name.to_lowercase().contains(&query) || lines.iter().any(|l| {
                    l.route.upstream_model.to_lowercase().contains(&query)
                        || source_name(l.route).to_lowercase().contains(&query)
                }))
        });
    }
    for lines in groups.values_mut() {
        lines.sort_by_key(|l| (l.route.priority, source_name(l.route)));
    }
    let usable = |lines: &[Line<'_>]| lines.iter().any(|l| matches!(l.state, RouteState::Try | RouteState::Retry));
    let held = |lines: &[Line<'_>]| lines.iter().any(|l| matches!(l.state, RouteState::Held(..)));
    let off = |lines: &[Line<'_>]| lines.iter().any(|l| matches!(l.state, RouteState::Off(_)));
    let listed = |name: &str| published.as_ref().map(|set| set.contains(name));
    let shows = |mode: &str, name: &str, lines: &[Line<'_>]| match mode {
        "ready" => usable(lines),
        "hidden" => listed(name) == Some(false),
        "cooling" => held(lines),
        "disabled" => off(lines),
        _ => true,
    };
    let total = |mode: &str| groups.iter().filter(|(name, lines)| shows(mode, name, lines)).count();
    let visible: Vec<_> = groups.iter()
        .filter(|(name, lines)| focused.is_some() || shows(&filter.mode, name, lines)).collect();
    const LIMIT: usize = 64;
    let pages = visible.len().div_ceil(LIMIT).max(1);
    let page = filter.page.min(pages - 1);
    let editable = |p: &Provider| {
        !p.base_url.starts_with("plugin://")
            && (p.oauth_account.is_none() || cfg.settings.independent_catalogs.contains(&p.id))
    };
    let editing = saved.config.routes.iter().find(|r| {
        r.id == filter.edit
            && focused.as_ref().is_none_or(|a| r.id == a.route_id && r.provider_id == a.provider_id)
            && saved.config.providers.iter().any(|p| p.id == r.provider_id && editable(p))
    });
    let can_add = saved.config.providers.iter().any(editable);
    let base = Filter { model: String::new(), ..filter.clone() };
    let url = base.route_url(page, None, false);
    let suffix = url.strip_prefix("/manage/models").unwrap_or_default();
    let filtered = !query.is_empty() || !filter.source.is_empty() || !filter.mode.is_empty();
    let list_url = |mode: &str| Filter {
        mode: mode.into(), q: filter.q.clone(), source: filter.source.clone(), ..Default::default()
    }.route_url(0, None, false);
    let manage = |r: &Route, p: Option<&Provider>| match p.map(channel) {
        Some(Channel::Official(kind)) => format!("/manage/access?account_tab={kind}"),
        Some(Channel::Plugin(site)) => format!("/manage/access?account_tab=plugin-{site}"),
        _ => filter.focus_url(&r.provider_id),
    };
    html! {
        section.models-page {
            @if let Some(a)=&focused {
                div.notice.request-context {
                    span{"第 " (filter.request_attempt.unwrap_or_default()) " 次尝试用的线路，下面是它现在的状态。"}
                    div.actions {
                        a.button.mini href=(filter.request_url()) {"返回原请求"}
                        a.button.mini href=(filter.focus_url(&a.provider_id)) {"管理此渠道"}
                    }
                }
            } @else {
                div.panel.model-intro {
                    div {
                        p{
                            "在应用里填下面的模型名就能调用。同一个名字可以接几个渠道：先用 " b{"①"} "，它失败了自动换 " b{"②"} "。"
                        }
                        small {
                            @if let Some(set)=&published {
                                code{"/v1/models"} " 现在向应用提供 " b{(set.len())} " 个模型。"
                            } @else if let Some(reason)=states.offline {(reason) "，下面是已保存的配置。"}
                        }
                    }
                    @if can_add && editing.is_none() {
                        a.button.primary href=(base.route_url(page,Some("new"),false)){(icon("plus")) "添加模型"}
                    } @else if !can_add {
                        a.button.primary href="/manage/access?account_tab=suppliers&mode=new#supplier-editor"{(icon("plus")) "添加渠道"}
                    }
                }
            }
            @if can_add && (editing.is_some() || (focused.is_none() && filter.edit=="new")) {
                section.panel.routeedit id="route-editor" {
                    div.rowhead{
                        h2 { @if editing.is_some() {"编辑线路"} @else if !filter.model.is_empty() {"给 " (filter.model) " 加一个备用渠道"} @else {"添加模型"} }
                        a.button.mini href=(url){(icon("close")) "关闭"}
                    }
                    (route_form(saved, editing, &filter.model, &url, suffix))
                }
            }
            @if focused.is_none() {
                div.toolbar {
                    div.tabs.mode-tabs aria-label="模型状态" {
                        @for (tag,label) in [("","全部"),("ready","可调用"),("hidden","未提供"),("cooling","暂停中"),("disabled","有停用")] {
                            @let n=total(tag);
                            @if matches!(tag,""|"ready") || n>0 || filter.mode==tag {
                                a href=(list_url(tag)) aria-current=[(filter.mode==tag).then_some("page")]
                                    title=[match tag {
                                        "ready"=>Some("至少有一个渠道现在可以用"),
                                        "hidden"=>Some("已配置，但 /v1/models 没有列出"),
                                        "cooling"=>Some("有渠道刚出错，正在等待恢复"),
                                        "disabled"=>Some("有渠道已停用或需要处理"),
                                        _=>None,
                                    }] {(label) span{@if states.offline.is_some() && matches!(tag,"ready"|"cooling") {"—"} @else {(n)}}}
                            }
                        }
                    }
                    form.model-search data-auto method="get" action="/manage/models" {
                        @if !filter.mode.is_empty(){input type="hidden" name="mode" value=(filter.mode);}
                        label.find{ (icon("search")) input type="search" name="q" value=(filter.q) aria-label="搜索模型或渠道" placeholder="搜索模型" maxlength="256"; }
                        (source_select(names,&filter.source,"source","按渠道筛选","全部渠道"))
                        button.no-js {"筛选"}
                        @if filtered {a.button.mini href="/manage/models" {"清除"}}
                    }
                }
            }
            @if visible.is_empty() {
                div.empty.panel {
                    @if cfg.routes.is_empty() {"还没有模型。先添加渠道，再从渠道获取模型。" a.button.mini href="/manage/access" {"去添加渠道"}}
                    @else {"没有符合条件的模型。" a.button.mini href="/manage/models" {"查看全部"}}
                }
            } @else {
                div.panel.model-list {
                    div.model-row.model-head aria-hidden="true" {
                        span{"模型名"} span{"渠道顺序"} span{"可用接口"} span{"/v1/models"} span{"状态"} span{}
                    }
                    @for (name,lines) in visible.iter().skip(page*LIMIT).take(LIMIT) {
                        @let entries:Vec<_>=lines.iter().filter_map(|l|l.provider.map(|p|kurouter_core::routing::route_endpoints(cfg,p,l.route))).collect();
                        @let has=|p:Protocol|entries.iter().any(|e|e.native.contains(&p)||e.converted.contains(&p));
                        @let ready=lines.iter().filter(|l|matches!(l.state,RouteState::Try|RouteState::Retry)).count();
                        @let open=focused.is_some() || filter.expand==**name || editing.is_some_and(|r|r.public_model==**name);
                        details.model-item open[open] {
                            summary.model-row {
                                span.model-name{(model_image(name)) strong{(name)}}
                                span.model-chain {
                                    @for (l,tier) in lines.iter().zip(steps(lines)) {
                                        @let mark=l.provider.map_or("api".into(),|p|channel(p).mark(channels));
                                        span.chain-item.off[matches!(l.state,RouteState::Off(_))].warn[matches!(l.state,RouteState::Held(..))]
                                            title={(source_name(l.route)) @if l.route.upstream_model!=**name {" · 渠道内叫 " (l.route.upstream_model)}} {
                                            @if lines.len()>1 {b{(step(tier))}}
                                            (access::symbol(&mark)) (l.provider.map_or("渠道已移除".to_owned(),|p|channel(p).title(channels,source_name(l.route))))
                                        }
                                    }
                                }
                                span.model-api {
                                    @for (p,label) in [(Protocol::Openai,"Chat"),(Protocol::Responses,"Responses"),(Protocol::Claude,"Claude"),(Protocol::Gemini,"Gemini")] {
                                        @if has(p) {span.protocol-tag{(label)}}
                                    }
                                    @if entries.iter().any(|e|e.image_generation) {span.protocol-tag{"生图"}}
                                }
                                span.model-listed {
                                    @match listed(name) {
                                        Some(true)=>{span.yes{(icon("check")) "提供"}}
                                        Some(false)=>{span.muted{"未提供"}}
                                        None=>{span.muted{"—"}}
                                    }
                                }
                                span.model-state {
                                    @if states.offline.is_some() {span.status{"未运行"}}
                                    @else if ready==lines.len() {span.status.live{"正常"}}
                                    @else if ready>0 {span.status.warning{(ready) " / " (lines.len()) " 可用"}}
                                    @else if lines.iter().all(|l|matches!(l.state,RouteState::Off(_))) {span.status{"已停用"}}
                                    @else {span.status.warning{"暂不可用"}}
                                }
                                (icon("down"))
                            }
                            div.model-detail {
                                div.model-actions {
                                    (copy_field(name))
                                    @if can_add && focused.is_none() {
                                        a.button.mini href={(Filter{model:(**name).to_owned(),..base.clone()}.route_url(page,Some("new"),false)) "#route-editor"} {(icon("plus")) "添加备用渠道"}
                                    }
                                }
                                @for (l,tier) in lines.iter().zip(steps(lines)) {
                                    @let r=l.route;
                                    @let shared=lines.iter().filter(|o|o.route.priority==r.priority).count()>1;
                                    @let target=Filter{expand:(**name).to_owned(),..base.clone()};
                                    @let target_url=target.route_url(page,None,false);
                                    div.model-line {
                                        span.line-order title={"顺序数字 " (r.priority) "，小的先用"} {(step(tier)) @if shared {small{"轮流"}}}
                                        div.line-source {
                                            strong{(source_name(r))}
                                            @if r.upstream_model!=r.public_model {small{"渠道内叫 " code{(r.upstream_model)}}}
                                            @if let Some(p)=l.provider {(route_limits(cfg,p,r,focused.is_some()))}
                                        }
                                        div.line-state{(l.state.cell())}
                                        div.actions {
                                            @if l.provider.is_some_and(editable) {
                                                a.button.mini href={(target.route_url(page,Some(&r.id),false)) "#route-editor"} {"编辑"}
                                                (toggle(&format!("/manage/update/route-state{}",target_url.strip_prefix("/manage/models").unwrap_or_default()),&r.id,r.enabled,saved.revision))
                                                (confirm(&format!("drop-{}",r.id),"删除",
                                                    html!{"从 " (source_name(r)) " 移除 " strong{(r.public_model)} "？"},
                                                    if lines.len()==1 {"这是它唯一的渠道，删除后应用将无法调用这个模型。"} else {"其他渠道不受影响。"},
                                                    &format!("/manage/update/route-delete{suffix}"),&r.id,saved.revision))
                                            } @else {
                                                a.button.mini href=(manage(r,l.provider)) {"在渠道里管理" (icon("chevron"))}
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            @if pages > 1 { div.pager {
                @if page > 0 { a.button href=(base.route_url(page - 1, None, false)) { "上一页" } }
                span { (page + 1) " / " (pages) }
                @if page + 1 < pages { a.button href=(base.route_url(page + 1, None, false)) { "下一页" } }
            } }
        }
    }
}

// A popover works without scripts and keeps the destructive button away from the row.
fn confirm(menu: &str, label: &str, title: Markup, note: &str, action: &str, id: &str, rev: i64) -> Markup {
    html! {
        button.mini.danger type="button" popovertarget=(menu) {(label)}
        (confirm_dialog(menu, label, title, note, action, id, html!{(revision(rev))}))
    }
}
fn confirm_dialog(menu: &str, label: &str, title: Markup, note: &str, action: &str, id: &str, hidden: Markup) -> Markup {
    html! {
        div.action-dialog id=(menu) popover="auto" role="dialog" aria-label=(label) {
            h3{(title)}
            p{(note)}
            form.dialog-buttons method="post" action=(action) {
                (hidden)
                button type="button" popovertarget=(menu) popovertargetaction="hide" {"取消"}
                button.danger name="id" value=(id) {(label)}
            }
        }
    }
}

fn route_form(saved: &Snapshot, route: Option<&Route>, model: &str, url: &str, suffix: &str) -> Markup {
    let mut choices: Vec<_> = saved.config.providers.iter()
        .filter(|p| p.oauth_account.is_none() || saved.config.settings.independent_catalogs.contains(&p.id))
        // A backup for a model should start with a channel it does not have yet.
        .map(|p| (route.is_none() && saved.config.routes.iter()
            .any(|r| r.provider_id == p.id && r.public_model == model), p.oauth_account.is_some(), p))
        .collect();
    choices.sort_by_key(|(used, official, _)| (*used, *official));
    let choices: Vec<_> = choices.into_iter().map(|(_, _, p)| p).collect();
    html! { form.edit method="post" action={ "/manage/update/route" (suffix) } { (revision(saved.revision))
        @if let Some(r) = route { input type="hidden" name="id" value=(r.id); }
        div.fields {
            label { "模型名" small{"应用里填这个名字"} input name="model" value=(route.map_or(model, |r| &r.public_model)) maxlength="256" required; }
            label { "渠道" small{"请求发到哪里"} select name="provider" { @for p in &choices {
                option value=(p.id) selected[route.is_some_and(|r| r.provider_id == p.id)] { (provider_label(&saved.config,p)) }
            } } }
            label { "渠道内的模型名" small{"渠道自己用的名字，多数与模型名相同"} input name="upstream" value=(route.map_or(model, |r| &r.upstream_model)) maxlength="256" required; }
            label { "顺序" small{"小的先用，留空排在最后"} input type="number" name="priority" min="0" max="4294967295" value=[route.map(|r| r.priority)] placeholder="自动"; }
        }
        fieldset { legend { "这个模型支持" } div.checks {
            label { input type="checkbox" name="tools" checked[route.is_none_or(|r| r.capabilities.tools)]; "工具调用" }
            label { input type="checkbox" name="thinking" checked[route.is_none_or(|r| r.capabilities.thinking)]; "思考" }
            label { input type="checkbox" name="vision" checked[route.is_none_or(|r| r.capabilities.vision) ]; "图片输入" }
        } }
        div.actions { button.primary { @if route.is_some() { "保存" } @else { "添加" } } a.button href=(url) {"取消"} }
    } }
}

pub(super) fn pick_models(saved: &Snapshot, provider: &Provider, models: &[String], prefix: &str) -> Markup {
    const BACK: &str = "/manage/access?account_tab=suppliers";
    let have = |m: &str| saved.config.routes.iter().any(|r| r.provider_id == provider.id && r.upstream_model == m);
    let fresh = models.iter().filter(|m| !have(m)).count();
    document("选择模型", html! {
        (maud::PreEscaped(include_str!("brands.svg")))
        main.entry { section.login.pick-models {
            h1{"从 " (provider.name) " 添加模型"}
            @if models.is_empty() {p{"供应商返回了空的模型列表。"} a.button href=(BACK) {"返回"}}
            @else {
                p.muted{"共 " (models.len()) " 个，其中 " (models.len()-fresh) " 个已添加。勾选后应用就能用同名调用。"}
                form method="post" action="/manage/update/supplier-models" {
                    (revision(saved.revision)) input type="hidden" name="id" value=(provider.id);
                    div.pick-tools {
                        label.find.js-only {(icon("search")) input type="search" data-find aria-label="查找模型" placeholder="查找模型";}
                        label.check.js-only {input type="checkbox" data-all disabled[fresh==0]; "全选"}
                    }
                    div.pick-list {
                        @for m in models {
                            label.pick {
                                input type="checkbox" data-pick name={(prefix) (m)} disabled[have(m)] checked[have(m)];
                                (model_image(m)) span{(m)} @if have(m) {small{"已添加"}}
                            }
                        }
                    }
                    div.actions {
                        button.primary disabled[fresh==0] {"添加所选" span.js-only{" (" span data-count {"0"} ")"}}
                        a.button href=(BACK) {"返回"}
                    }
                }
            }
        } }
        (page_script())
    })
}

fn matches_failure(f: &kurouter_core::stats::Failure, q: &str) -> bool {
    f.kind.contains(q) || f.label().to_lowercase().contains(q)
}

pub(super) fn requests(
    states: &RouteStates<'_>,
    effective: &AppConfig,
    keys: &[kurouter_core::access::ClientInfo],
    plugins: &[kurouter_core::plugins::Info],
    channels: &[ChannelInfo],
    history: Option<&History>,
    limit: usize,
    providers: &BTreeMap<String, String>,
    filter: &Filter,
) -> Markup {
    let Some(history) = history else {
        return html! {div.notice role="alert" {
            "暂时无法读取调用记录。" a.button.mini href=(refresh_url(&filter.overview_url(),"usage")) {"重试"}
        }};
    };
    let sources = effective.providers.iter().map(|p| (p.id.as_str(), channel(p))).collect();
    let bindings = diagnostics::Bindings::new(effective, plugins, states);
    html! {
        section.panel.traffic.calls id="usage" aria-label="调用记录" {
            (activity(history,limit,providers,&sources,channels,keys,filter,&bindings))
        }
    }
}

// datetime-local is interpreted as Beijing time. Include the whole end minute.
pub(super) fn request_minute(value: &str) -> Option<u64> {
    let (date, clock) = value.split_once('T')?;
    let (hour, minute) = clock.split_once(':')?;
    if hour.len()!=2 || minute.len()!=2 || !clock.bytes().all(|v|v.is_ascii_digit() || v==b':') {
        return None;
    }
    let date = time::Date::parse(date, &time::format_description::well_known::Iso8601::DATE).ok()?;
    let stamp = date.with_hms(hour.parse().ok()?,minute.parse().ok()?,0).ok()?
        .assume_utc().unix_timestamp() - 8 * 3600;
    u64::try_from(stamp).ok().map(|s| s / 60)
}

fn activity(
    history: &History,
    limit: usize,
    providers: &BTreeMap<String, String>,
    sources: &BTreeMap<&str, Channel<'_>>,
    channels: &[ChannelInfo],
    keys: &[kurouter_core::access::ClientInfo],
    filter: &Filter,
    bindings: &diagnostics::Bindings<'_>,
) -> Markup {
    use kurouter_core::pricing::RequestCost;
    let records = &history.records;
    let from = request_minute(&filter.request_from);
    let until = request_minute(&filter.request_until);
    let invalid_time = (!filter.request_from.is_empty() && from.is_none())
        || (!filter.request_until.is_empty() && until.is_none())
        || from.zip(until).is_some_and(|(a,b)| a>b);
    let models: std::collections::BTreeSet<_> = records.iter().filter_map(|r|r.model.as_deref()).collect();
    let modes = [
        ("", "全部类型"),
        ("stream", "流式请求"),
        ("websocket", "WebSocket"),
        ("local", "本地估算"),
        ("retry", "发生重试"),
        ("image", "图片请求"),
    ];
    let outcomes = [
        ("", "全部结果"), ("yes", "全部非成功"), ("failed", "失败（含中断）"),
        ("interrupted", "中断"), ("cancelled", "取消"), ("stopped", "服务停止"),
        ("success", "成功"), ("recovered", "重试后成功"), ("attempt", "有失败尝试"),
    ];
    let mut scopes = BTreeMap::new();
    for channel in sources.values().copied() {
        if !matches!(channel, Channel::Supplier(_)) {
            scopes.entry(channel.token()).or_insert_with(|| format!("{} · 全部账号",channel.title(channels,"")));
        }
    }
    for (id,name) in providers {
        scopes.insert(format!("provider:{id}"),name.clone());
    }
    // Names are display-only. Use only ClientInfo.id and the opaque client_id
    // already captured with each request, including records from revoked clients.
    let mut clients: BTreeMap<_, _> = keys.iter().map(|c| (c.id.as_str(), c.name.clone())).collect();
    for id in records.iter().filter_map(|r| r.client_id.as_deref()) {
        clients.entry(id).or_insert_with(|| format!("已撤销 · {}", id.chars().take(6).collect::<String>()));
    }
    let scope = filter.request_scope.as_str();
    let participant = scope.strip_prefix("attempt:");
    if let Some(id) = participant {
        let name = providers.get(id).map_or("原账号", String::as_str);
        scopes.insert(scope.to_owned(), format!("{name} · 含重试前尝试"));
    }
    let q = filter.q.trim().to_lowercase();
    // A three-digit status lookup must not match a random substring of a request ID.
    let http_only = q.starts_with("http ");
    let status = q.strip_prefix("http ").unwrap_or(&q);
    let code = status.parse::<u16>().ok().filter(|v| (100..600).contains(v) && status.len()==3);
    let mut selected: Vec<_> = records
        .iter()
        .filter(|r: &&RequestRecord| {
            let in_scope = |a: &kurouter_core::stats::Attempt| {
                participant.is_none_or(|id| a.provider_id == id)
            };
            let final_matches = participant.is_none() || (!r.local_estimate && r.attempts.last().is_some_and(in_scope));
            // A cancelled retry can still carry the previous source's request-level
            // diagnostic. In a participant view match that on its own attempt.
            let final_error = participant.is_none() || (final_matches && diagnostics::failed(r));
            let linked = if scope.is_empty() {
                true
            } else if participant.is_some() {
                // A failed remote count can be followed by a local estimate.
                r.attempts.iter().any(in_scope)
            } else if r.local_estimate {
                false
            } else {
                r.attempts.last().is_some_and(|a| {
                    if let Some(id) = scope.strip_prefix("provider:") {
                        a.provider_id == id
                    } else {
                        sources.get(a.provider_id.as_str()).is_some_and(|key| key.token() == scope)
                    }
                })
            };
            (filter.request_client.is_empty() || r.client_id.as_deref() == Some(filter.request_client.as_str()))
                && !invalid_time
                && from.is_none_or(|start| r.started_at/60 >= start)
                && until.is_none_or(|end| r.started_at/60 <= end)
                && (filter.request_model.is_empty() || r.model.as_deref() == Some(filter.request_model.as_str()))
                && (filter.request_protocol.is_empty() || r.protocol.label() == filter.request_protocol)
                && match filter.request_cost.as_str() {
                    "estimated" => matches!(r.cost, RequestCost::Estimated{..}),
                    "unpriced" => matches!(r.cost, RequestCost::Unpriced),
                    "incomplete" => matches!(r.cost, RequestCost::UnknownUsage),
                    _ => true,
                }
                && (match filter.errors.as_str() {
                "yes" => r.outcome != Outcome::Success,
                "failed" => diagnostics::failed(r),
                "interrupted" => r.outcome == Outcome::Interrupted,
                "cancelled" => r.outcome == Outcome::Cancelled,
                "stopped" => r.outcome == Outcome::Stopped,
                "success" => r.outcome == Outcome::Success,
                "recovered" => diagnostics::recovered(r),
                "attempt" => r.attempts.iter().enumerate().any(|(i,a)| in_scope(a) && diagnostics::failed_attempt(r,i)),
                _ => true,
            })
                && match filter.mode.as_str() {
                    "stream" => r.stream == Some(true),
                    "websocket" => r.transport == "websocket",
                    "local" => r.local_estimate,
                    "retry" => r.attempts.len() > 1,
                    "image" => matches!(r.operation, "image_edit" | "image_generation"),
                    _ => true,
                }
                && linked
                && (if let Some(code) = code {
                    let matches_code = |f: &kurouter_core::stats::Failure| {
                        f.status == code || f.upstream_status == Some(code)
                    };
                    (final_matches && r.transport == "http" && r.http_status == Some(code))
                        || (!http_only && ((final_error && r.failure.as_ref().is_some_and(matches_code))
                            || r.attempts.iter().any(|a| in_scope(a) && a.failure.as_ref().is_some_and(matches_code))))
                } else {
                    q.is_empty() || r.id.to_lowercase().contains(&q)
                    || r.protocol.label().to_lowercase().contains(&q)
                    || outcome_label(r.outcome).contains(&q)
                    || r.outcome.label().contains(&q)
                    || (final_error && r.failure.as_ref().is_some_and(|f| matches_failure(f, &q)))
                    || r.attempts.iter().any(|a| in_scope(a) && a.failure.as_ref().is_some_and(|f| matches_failure(f, &q)))
                    || r.model
                        .as_ref()
                        .is_some_and(|m| m.to_lowercase().contains(&q))
                    || source(providers, r).to_lowercase().contains(&q)
                })
        })
        .collect();
    // Stable sort leaves ties (and unmeasured requests) newest first.
    // Retain all rows in the summary, including local estimates.
    let timed = matches!(filter.request_order.as_str(), "first" | "elapsed");
    let timing = |r: &RequestRecord| {
        if r.local_estimate { None }
        else if filter.request_order == "first" { r.first_event_ms }
        else { Some(r.elapsed_ms) }
    };
    if timed {
        selected.sort_by_key(|r| std::cmp::Reverse(timing(r)));
    }
    let advanced = timed || !filter.mode.is_empty() || !filter.request_cost.is_empty() || !q.is_empty();
    let reset = filter.clear_requests();
    let has_time = !filter.request_from.is_empty() || !filter.request_until.is_empty();
    // A linked request opens on whichever page it now falls.
    const PAGE: usize = 50;
    let pages = selected.len().div_ceil(PAGE).max(1);
    let page = if filter.page > 1 { filter.page - 1 } else {
        selected.iter().position(|r| !filter.request_focus.is_empty() && r.id == filter.request_focus).unwrap_or(0) / PAGE
    }.min(pages - 1);
    html! {
        @if !filter.account_focus.is_empty() || !filter.account_q.is_empty() || !filter.account_tab.is_empty() || participant.is_some() {
            div.account-return {
                a href=(filter.access_url()) {(icon("access")) @if filter.account_focus.is_empty() {"返回渠道筛选"} @else {"返回来源账号"}}
                @if participant.is_some() {
                    span{"按该账号参与的尝试筛选。请求结果和用量含后续换渠道或本地估算。"}
                    @if filter.errors!="attempt" {
                        a href={(Filter{errors:"attempt".into(),request_focus:String::new(),..filter.clone()}.overview_url()) "#usage"} {"仅看此账号尝试失败"}
                    }
                }
            }
        }
        form.call-filters data-auto method="get" action="/manage/requests#usage" {
            (overview_fields(filter,&["q","request_scope","request_client","mode","errors","request_order","request_focus",
                "request_from","request_until","request_model","request_cost","request_protocol","page"]))
            details.call-period open[invalid_time] {
                summary class="button" title="按请求开始时间筛选，北京时间，包含结束分钟" {
                    (icon("daily"))
                    @if has_time {
                        @if !filter.request_from.is_empty() {(filter.request_from.replace('T'," "))} @else {"最早"}
                        " – "
                        @if !filter.request_until.is_empty() {(filter.request_until.replace('T'," "))} @else {"现在"}
                    } @else {"全部时间"}
                    (icon("down"))
                }
                div.call-dates data-manual {
                    label{"开始 · 北京时间" input type="datetime-local" name="request_from" value=(filter.request_from);}
                    label{"结束 · 含该分钟" input type="datetime-local" name="request_until" value=(filter.request_until);}
                    button.primary{"应用时间"}
                }
            }
            select name="request_model" aria-label="模型" {
                option value="" {"全部模型"}
                @if !filter.request_model.is_empty() && !models.contains(filter.request_model.as_str()) {
                    option value=(filter.request_model) selected {"原模型已没有记录"}
                }
                @for m in models {option value=(m) selected[m==filter.request_model] {(m)}}
            }
            (source_select(&scopes, scope, "request_scope","请求渠道或账号","全部渠道"))
            select name="request_client" aria-label="按 API Key 名称或编号筛选" {
                option value="" {"全部 API Key"}
                @if !filter.request_client.is_empty() && !clients.contains_key(filter.request_client.as_str()) {
                    option value="gone" selected {"原 API Key 已没有记录"}
                }
                @for (id,label) in &clients {
                    option value=(id) selected[*id==filter.request_client] {
                        (label)
                        @if !label.starts_with("已撤销 · ") { " · " (id.chars().take(6).collect::<String>()) }
                    }
                }
            }
            select name="request_protocol" aria-label="协议" {
                option value="" {"全部协议"}
                @for proto in [Protocol::Responses,Protocol::Openai,Protocol::Claude,Protocol::Gemini] {
                    option value=(proto.label()) selected[filter.request_protocol==proto.label()] {(proto.label())}
                }
            }
            select name="errors" aria-label="请求结果" {
                @for (key,label) in outcomes { option value=(key) selected[filter.errors == key] { (label) } }
            }
            details.call-more open[advanced] {
                summary.button { "更多筛选" (icon("down")) }
                div {
                    label.find{(icon("search")) input type="search" name="q" value=(filter.q) placeholder="模型、编号、渠道或错误码" title="数字匹配诊断码和 HTTP 状态，输入 HTTP 502 只看网关 HTTP 状态" aria-label="搜索请求或尝试中的错误码" maxlength="256";}
                    select name="request_cost" aria-label="估价状态" {
                        @for (key,label) in [("","全部估价"),("estimated","已估价"),("unpriced","未定价"),("incomplete","用量不完整")] {
                            option value=(key) selected[filter.request_cost==key] {(label)}
                        }
                    }
                    select name="mode" aria-label="请求类型" {
                        @for (key,label) in modes { option value=(key) selected[filter.mode == key] { (label) } }
                    }
                    select name="request_order" aria-label="请求耗时排序" {
                        option value="" selected[!timed] {"最近结束优先"}
                        option value="elapsed" selected[filter.request_order=="elapsed"] {"总耗时最长"}
                        option value="first" selected[filter.request_order=="first"] {"首事件最慢"}
                    }
                }
            }
            div.call-actions {
                button.primary.no-js { "搜索" }
                a.button href=(reset.request_url()) { "重置" }
                a.button href=(refresh_url(&filter.overview_url(),"usage")) title="刷新调用记录" aria-label="刷新调用记录" {(icon("refresh"))}
            }
        }
        @if invalid_time {div.notice role="alert" {"请检查开始和结束时间，开始不能晚于结束。"}}
        @if code.is_some() {
            small.scope-note {
                @if http_only {"仅匹配记录的网关 HTTP 状态。输入三位数字可同时查诊断码和渠道状态。"}
                @else {"同时匹配网关 HTTP 状态、诊断码和渠道 HTTP 状态。只查网关状态请输入 HTTP " (status) "。"}
            }
        }
        @if !filter.request_focus.is_empty() && !selected.iter().any(|r| r.id==filter.request_focus) {
            div.notice id={"request-" (filter.request_focus)} role="status" {
                @if records.iter().any(|r| r.id==filter.request_focus) {
                    "原请求不符合当前筛选。"
                    a href=(Filter{q:filter.request_focus.clone(),..reset.clone()}.request_url()) {"按编号查看"}
                } @else {
                    "原请求的记录已被清理。"
                }
                a href={(Filter{request_focus:String::new(),..filter.clone()}.overview_url()) "#usage"} {"保留筛选，返回列表"}
            }
        }
        @if !invalid_time && selected.is_empty() {
            div.empty {
                @if records.is_empty() {
                    span{@if history.total==0 {"还没有调用记录。"} @else {"这段时间没有调用记录。"}}
                    a.button.mini href="/manage/overview#endpoints" { "查看接入地址" (icon("chevron")) }
                } @else { "没有符合条件的记录。" }
            }
        } @else if !invalid_time {
            @if timed {
                @let n=selected.iter().filter(|r| timing(r).is_some()).count();
                div.timing-note {
                    strong{(n) " / " (selected.len()) " 条可比较"}
                    span{"本地估算和缺失耗时排在最后。"}
                    @if filter.request_order=="first" {span{"首事件可能是保活，不能当作首个 Token。"}}
                    span{"仅计网关内耗时，未到网关的连接超时不会出现在这里。"}
                }
            }
            (records_table(&selected[page*PAGE..selected.len().min((page+1)*PAGE)], providers, &clients, filter, &q, bindings))
            @if pages>1 {
                @let to=|n: usize| Filter{page:n+1,request_focus:String::new(),..filter.clone()}.overview_url()+"#usage";
                div.pager role="navigation" aria-label="翻页" {
                    @if page>0 {a.button.mini href=(to(page-1)) {"上一页"}}
                    span{(page+1) " / " (pages)}
                    @if page+1<pages {a.button.mini href=(to(page+1)) {"下一页"}}
                }
            }
            @if history.truncated {small.foot{"这里只查了最近 " (amount(records.len() as u64)) " 条，更早的请用时间筛选。"}}
        }
        div.call-kept {
            span {
                @if selected.len()!=records.len() {"符合筛选 " (amount(selected.len() as u64)) " 条，"}
                "共保存 " (amount(history.total)) " 条，其中失败 " (amount(history.failed)) " 条"
            }
            button.mini type="button" popovertarget="history-limit" title="失败和中断的记录一直保留，其他记录超过上限后从最旧的开始清理" {
                "最多保留 " (amount(limit as u64)) " 条"
            }
            div.action-dialog id="history-limit" popover="auto" role="dialog" aria-labelledby="history-limit-title" {
                h3 id="history-limit-title" {"调用记录保留多少条"}
                p{"超过后从最旧的开始清理。失败和中断的记录不计入上限，一直保留。用量统计不受影响。"}
                form method="post" action="/manage/history/limit" {
                    label for="history-size" {"最多保留"}
                    input id="history-size" type="number" name="limit" value=(limit) min=(LIMITS.start()) max=(LIMITS.end()) required;
                    small{(LIMITS.start()) " 到 " (LIMITS.end()) " 条。改小会马上清理多出的旧记录，不能恢复。"}
                    div.dialog-buttons {
                        button type="button" popovertarget="history-limit" popovertargetaction="hide" {"取消"}
                        button.primary{"保存"}
                    }
                }
            }
        }
    }
}

fn duration(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms} ms")
    } else {
        format!("{:.2} s", ms as f64 / 1000.0)
    }
}

fn operation(r: &RequestRecord) -> &'static str {
    match r.operation {
        "count_tokens" if r.local_estimate => "本地估算",
        "count_tokens" => "Token 计数",
        "image_generation" => "生成图片",
        "image_edit" => "编辑图片",
        "compact" => "压缩上下文",
        _ => "推理",
    }
}

fn started(seconds: u64) -> String {
    match seconds {
        0 => "刚刚".into(),
        1..60 => format!("{seconds} 秒前"),
        60..3600 => format!("{} 分钟前", seconds / 60),
        3600..86400 => format!("{} 小时前", seconds / 3600),
        _ => format!("{} 天前", seconds / 86400),
    }
}

pub(super) fn request_time(epoch: u64) -> String {
    let Ok(t) = time::OffsetDateTime::from_unix_timestamp(epoch.saturating_add(28800) as i64)
    else { return "—".into() };
    format!("{} {:02}:{:02}:{:02} 北京时间", t.date(), t.hour(), t.minute(), t.second())
}

/// Today's calls need only the clock. Older ones also need their day.
fn call_time(epoch: u64, now: u64) -> String {
    let (full, today) = (request_time(epoch), request_time(now));
    let Some((date, clock)) = full.strip_suffix(" 北京时间").and_then(|t| t.split_once(' ')) else { return full };
    if today.starts_with(date) { clock.into() } else { format!("{} {}", &date[5..], &clock[..5]) }
}

fn records_table<'a>(
    records: &[&'a RequestRecord],
    providers: &BTreeMap<String, String>,
    clients: &BTreeMap<&str, String>,
    filter: &Filter,
    query: &str,
    bindings: &diagnostics::Bindings<'_>,
) -> Markup {
    let first_order = filter.request_order == "first";
    let now = kurouter_core::oauth::unix_time();
    // Without any price the column would repeat the same word on every line.
    let priced = records.iter().any(|r| !matches!(r.cost, kurouter_core::pricing::RequestCost::Unpriced));
    html! {
        div.history.unpriced[!priced] {
            div.call-row.listhead aria-hidden="true" {
                span.call-stamp {"请求时间"}
                span.model {"模型"}
                span.call-source {"渠道"}
                span.protocol {"协议"}
                span.tokens {"输入 / 输出"}
                span.cache {"缓存读 / 写"}
                span.price {"预估费用"}
                span.timing {
                    @if first_order {"首事件 ↓"} @else if filter.request_order=="elapsed" {"总耗时 ↓"} @else {"总耗时"}
                }
                span.speed {"TPS"}
                span.outcome {"结果"}
                span.disclosure {}
            }
            @for &r in records {
                @let first = r.first_event_ms.map(duration).unwrap_or_else(|| "—".into());
                @let known=UsageSummary::from_records([r]);
                @let focus=Filter::is_request_id(&r.id);
                @let origin=Filter {
                    request_focus: if focus {r.id.clone()} else {String::new()},
                    // Never add account search text (which may be an email) to a new diagnostic link.
                    account_q: String::new(),
                    ..filter.clone()
                };
                details.record id=[focus.then(|| format!("request-{}",r.id))]
                    open[r.id.eq_ignore_ascii_case(query) || (focus && r.id==filter.request_focus)] {
                    @let time=call_time(r.started_at,now);
                    @let provider=source(providers,r);
                    summary.call-row {
                        span.call-stamp title=(request_time(r.started_at)) {(time)}
                        span.model {
                            span.model-name{ (model_image(r.model.as_deref().unwrap_or(""))) strong { (r.model.as_deref().unwrap_or("未确定模型")) } }
                            small.call-subsource {(provider)}
                        }
                        span.call-source {(provider)}
                        span.protocol { (r.protocol.label()) }
                        span.tokens title="输入已包含缓存读，输出另计" {
                            @if known.input.is_none() && known.output.is_none() {span.muted{"—"}}
                            @else {span {i{"↑ "} (count(known.input))} small {i{"↓ "} (count(known.output))}}
                        }
                        span.cache title={"缓存命中率 " (rate(r.usage.cache_hit_rate()))} {
                            @if known.cache_read.is_some() {span.hit{(count(known.cache_read))}} @else {span.muted{"—"}}
                            @if known.cache_write.is_some() {small{(count(known.cache_write))}}
                        }
                        span.price.muted[known.costs.estimated==0] {(r.cost.label())}
                        span.timing {
                            @if first_order {(first) small{"共 " (duration(r.elapsed_ms))}}
                            @else {(duration(r.elapsed_ms)) @if r.first_event_ms.is_some() {small{"首 " (first)}}}
                        }
                        span.speed {(tps(r.average_tps))}
                        span.outcome { (result(r))
                            @if r.attempts.len() > 1 { small.warning { "重试 " (r.attempts.len() - 1) " 次" } }
                        }
                        span.disclosure {(icon("chevron"))}
                        span.mobile-stats {
                            span { (time) " · " (r.protocol.label()) }
                            span { @if first_order {"首事件 " (first) " · "} (duration(r.elapsed_ms)) }
                            @if known.input.is_some() || known.output.is_some() {span { "输入 " (count(known.input)) " · 输出 " (count(known.output)) }}
                            @if priced {span { (r.cost.label()) }}
                        }
                    }
                    (call_details(r,providers,clients,filter,&origin,bindings))
                }
            }
        }
    }
}

fn call_details(
    r: &RequestRecord,
    providers: &BTreeMap<String, String>,
    clients: &BTreeMap<&str, String>,
    filter: &Filter,
    origin: &Filter,
    bindings: &diagnostics::Bindings<'_>,
) -> Markup {
    use access::field;
    let none = || html! {};
    let known = UsageSummary::from_records([r]);
    let name = |id: &str| providers.get(id).map_or("已下线渠道", String::as_str).to_owned();
    let links = |i: usize, a: &kurouter_core::stats::Attempt| html! {
        @if Filter::is_request_id(&r.id) {
            a.button.mini href=(Filter{request_attempt:Some(i+1),..origin.clone()}.route_url(0,None,false)) {"查看线路"}
        }
        a.button.mini href=(origin.focus_url(&a.provider_id)) {"管理渠道"}
    };
    // One plain attempt is already described by the row and the fault line.
    let steps = r.attempts.len() > 1 || (r.local_estimate && !r.attempts.is_empty());
    let note = match r.outcome {
        Outcome::Cancelled => "请求被取消，可能是调用方断开，也可能是网关提前结束。",
        Outcome::Stopped => "服务停止时请求还没完成。",
        Outcome::Interrupted if r.http_status == Some(200) => "已经开始返回内容，中途断开。",
        _ if r.local_estimate && steps => "渠道都没有返回结果，改用本地估算。",
        _ => "",
    };
    html! {
        div.recordinfo {
            @if let Some(f) = &r.failure {
                div.call-fault.quiet[!diagnostics::failed(r)] {
                    strong{(f.label())}
                    @if let Some(status)=f.upstream_status {span{"渠道返回 " (status)}}
                    @else if Some(f.status)!=r.http_status {span{"诊断码 " (f.status)}}
                    code{(f.kind)}
                }
            }
            @if !note.is_empty() {small{(note)}}
            div.card-fields {
                (field("请求时间",html!{(request_time(r.started_at).trim_end_matches(" 北京时间").get(5..).unwrap_or("—"))},none()))
                @if let Some(id)=r.client_id.as_deref() && let Some(name)=clients.get(id) {
                    (field("API Key",html!{a href=(filter.client_requests(id)) title="只看这个 API Key 的调用" {(name)}},none()))
                }
                (field("类型",html!{(operation(r))},html!{
                    @if r.transport=="websocket" {span{"WebSocket"}} @else if r.stream==Some(true) {span{"流式"}}
                    @if !r.clock_rounds.is_empty() {span{"共 " (r.clock_rounds.len()) " 轮"}}
                }))
                @if let Some(ms)=r.first_event_ms {(field("首次响应",html!{(duration(ms))},none()))}
                @if r.average_tps.is_some() {(field("输出速度",html!{(tps(r.average_tps)) " Token/秒"},none()))}
                @if !r.local_estimate && let Some(hit)=r.usage.cache_hit_rate() {
                    (field("缓存命中",html!{(rate(Some(hit)))},html!{
                        span{"读 " (count(known.cache_read))}
                        @if known.cache_write.is_some() {span{"写 " (count(known.cache_write))}}
                    }))
                }
                @if known.output.is_some() && !r.local_estimate {(field("预估费用",html!{(r.cost.label())},none()))}
            }
            @if steps {
                ol.call-steps { @for (i,a) in r.attempts.iter().enumerate() {
                    @let last=i+1==r.attempts.len() && !r.local_estimate;
                    li.current-attempt[filter.request_scope.strip_prefix("attempt:")==Some(a.provider_id.as_str())] {
                        span.step-name {
                            strong{(name(&a.provider_id))}
                            @if i>0 {small{(bindings.step(&r.attempts[i-1],a))}}
                        }
                        span.step-result {
                            @if last && matches!(r.outcome,Outcome::Cancelled|Outcome::Stopped) {
                                span.result{(outcome_label(r.outcome))}
                            } @else if let Some(f)=&a.failure {
                                (bad_code(failure_code(f),f.label())) span{(f.label())}
                            } @else if last {(result(r))}
                        }
                        span.step-links {(links(i,a))}
                    }
                } }
            }
            div.call-foot {
                @if !steps && let Some(a)=r.attempts.first() {(links(0,a))}
                span.call-id {"请求编号" (copy_field(&r.id))}
            }
        }
    }
}

fn client_dialog(client: Option<&kurouter_core::access::ClientInfo>) -> Markup {
    let (id, title, action, submit) = match client {
        Some(c) => (
            format!("edit-client-{}", c.id),
            "编辑 API Key",
            "/manage/client/edit",
            "保存",
        ),
        None => (
            "issue-client".into(),
            "创建 API Key",
            "/manage/client/issue",
            "创建 API Key",
        ),
    };
    html! {
        div.action-dialog.client-dialog id=(id) popover="auto" role="dialog" aria-labelledby={(id) "-title"} {
            h3 id={(id) "-title"}{(title)}
            form method="post" action=(action) {
                @if let Some(c)=client {input type="hidden" name="id" value=(c.id);}
                label for={(id) "-name"} {"名称"}
                input id={(id) "-name"} name="name" value=(client.map_or("", |c| c.name.as_str())) placeholder="例如 Codex" maxlength="64" autocomplete="off" required;
                @if !client.is_some_and(|c|c.missing) {
                    label for={(id) "-value"} {@if client.is_some() {"新密钥值"} @else {"密钥值"} span.muted{"（可选）"}}
                    input id={(id) "-value"} name="value" type="password" dir="ltr" autocomplete="new-password" spellcheck="false" autocapitalize="none" minlength="24" maxlength="8192" pattern="[!-~]{24,8192}" aria-describedby={(id) "-hint"} placeholder=(if client.is_some() {"留空保持原值"}else{"留空自动生成"});
                    small.key-hint id={(id) "-hint"} {
                        "24–8192 个英文字母、数字或半角符号，不含空格。"
                        @if let Some(c)=client {
                            @if c.cpa {"换值后由 Kurouter 单独管理，原发钥服务不会同步新值。"}
                            @else if c.id=="local" {"更换后，请更新使用默认密钥的工具。"}
                            "旧值会立即失效。"
                        }
                    }
                }
                label for={(id) "-note"} {"备注" span.muted{"（可选）"}}
                textarea id={(id) "-note"} name="note" rows="3" maxlength="256" autocomplete="off" placeholder="设备、用途或使用人" {(client.map_or("", |c| c.note.as_str()))}
                div.dialog-buttons{
                    button type="button" popovertarget=(id) popovertargetaction="hide" {"取消"}
                    button.primary {(submit)}
                }
            }
        }
    }
}

pub(super) fn api(
    saved: &Snapshot,
    clients: &[kurouter_core::access::ClientInfo],
    running: Option<u16>,
    synced: bool,
    done: &str,
) -> Markup {
    let just_saved = done == "saved";
    let feedback = match done {
        "created" => Some("API Key 已创建，可在列表中复制。"),
        "rotated" => Some("密钥值已更换，旧值已失效。原有状态和用量已保留。"),
        "renamed" => Some("名称和备注已保存。"),
        "paused" => Some("已暂停此 API Key。"),
        "resumed" => Some("已取消暂停。"),
        "revoked" => Some("已撤销此 API Key，历史用量已保留。"),
        _ => None,
    };
    let s = &saved.config.settings;
    let brief = super::usage::brief_tokens;
    html! { div.api-settings {
        section.panel id="clients" {
            div.rowhead.clients-head {
                h2{"API Key" span.count{(clients.len())}}
                div.actions {
                    a.button href="/manage/overview#endpoints" {(icon("link")) "接入地址"}
                    button.primary popovertarget="issue-client" {(icon("plus")) "创建 API Key"}
                }
            }
            @if !synced && clients.iter().any(|c|c.cpa && !c.missing){
                p.notice.warn{"与原服务的同步中断，导入的 API Key 暂不可用，正在重试。"}
            }
            @if let Some(message)=feedback{div.notice.success role="status"{(message) a href="/manage/api#clients" aria-label="关闭提示"{"×"}}}
            (client_dialog(None))
            div.client-list {table.key-table{
                thead{tr{th scope="col"{"名称"} th scope="col"{"密钥"} th scope="col"{"累计请求"} th scope="col"{"累计 Token"} th scope="col"{"状态"} th scope="col"{"操作"}}}
                tbody{@for c in clients{tr.inactive[c.paused||c.missing]{
                    @let local=c.id=="local";
                    @let menu=format!("more-{}",c.id);
                    @let settled=c.usage.succeeded+c.usage.failed;
                    td{
                        div.key-name{
                            strong{(c.name)}
                            @if local && c.name != kurouter_core::access::DEFAULT_KEY_NAME {span.origin-tag{"默认"}} @else if c.cpa{span.origin-tag title="从 CPA 导入，跟随原服务同步"{"导入"}}
                        }
                        @if !c.note.is_empty(){small.key-note title=(c.note){(c.note)}}
                    }
                    td.key-cell {
                        @if local && saved.config.gateway_key.starts_with("env:") {
                            small{"由环境变量管理"}
                        } @else if c.copyable && (!c.cpa || synced) {
                            div.key-field data-client=(c.id) {
                                code dir="ltr" aria-label="密钥已隐藏" {"••••••••••••"}
                                button.key-toggle type="button" disabled title="显示密钥" aria-label={"显示 " (c.name) " 的密钥"} aria-pressed="false" {
                                    (icon("eye")) (icon("hide"))
                                }
                                button.key-copy type="button" disabled title="复制密钥" aria-label={"复制 " (c.name) " 的密钥"} {
                                    (icon("copy")) (icon("check")) span aria-live="polite" {"复制"}
                                }
                            }
                            small.key-result role="status" {}
                        } @else if c.missing || (c.cpa && !synced) {
                            small{"暂不可复制"}
                        } @else {
                            small{"未保存原值，换值后可复制"}
                        }
                    }
                    td data-label="累计请求" {
                        div.key-figure {
                            strong{(count(Some(c.usage.requests)))}
                            @if settled>0 {small{"成功率 " (format!("{:.1}%",100.0*c.usage.succeeded as f64/settled as f64))}}
                            @else {small{"还没用过"}}
                        }
                        (success_meter(&c.usage))
                    }
                    td data-label="累计 Token" {
                        div.key-tokens {
                            span{small{"输入"} (brief(c.usage.input))}
                            span{small{"输出"} (brief(c.usage.output))}
                        }
                    }
                    td data-label="状态" {
                        @if c.missing {span.status.warning{"来源已移除"}}
                        @else if c.paused {span.status{"已暂停"}}
                        @else if c.cpa && !synced {span.status.warning{"同步中断"}}
                        @else {span.status.live{"可用"}}
                    }
                    td{
                        div.key-actions {
                            a.button.mini href=(Filter::default().client_requests(&c.id)) {"调用记录"}
                            button.mini.edit-key popovertarget={"edit-client-" (c.id)} aria-label={"编辑 " (c.name)} {"编辑"}
                            @if !local {
                                @if !c.missing && (!c.paused || !c.cpa || synced) {
                                form method="post" action=(if c.paused{"/manage/client/resume"}else{"/manage/client/pause"}){
                                    button.mini name="id" value=(c.id){@if c.paused{"恢复"}@else{"暂停"}}
                                }
                                }
                                button.mini.danger popovertarget=(menu) aria-label={"撤销 " (c.name)} {"撤销"}
                            }
                        }
                        (client_dialog(Some(c)))
                        @if !local {
                            div.action-dialog id=(menu) popover="auto" role="dialog" aria-label="撤销 API Key" {
                                h3{"撤销 " (c.name) "？"}
                                p{"使用此 API Key 的应用将立即无法调用，且不能恢复。历史用量会保留。只想临时停用，请选“暂停”。"}
                                @if c.cpa{small{"原服务中的 API Key 不受影响。"}}
                                form.dialog-buttons method="post" action="/manage/client/revoke"{
                                    button type="button" popovertarget=(menu) popovertargetaction="hide" {"取消"}
                                    button.danger name="id" value=(c.id) {"永久撤销"}
                                }
                            }
                        }
                    }
                }}}
            }}
            noscript { small {"请启用浏览器脚本以查看或复制密钥。"} }
            script data-cfasync="false" { (maud::PreEscaped(super::KEY_SCRIPT)) }
        }
        details.panel.gateway-params open[just_saved || running.is_some_and(|p| p!=s.port)] {
            summary { "网关参数" small{"端口 " (s.port) " · 并发上限 " (s.max_concurrent) " · 超时 " (s.request_timeout_secs) " 秒"} (icon("down")) }
            div id="gateway" {
                @if just_saved {div.notice.success role="status" {"配置已保存。" a href="/manage/api#gateway" aria-label="关闭提示" {"×"}}}
                @if running.is_some_and(|p| p != s.port){p.notice{"新端口已保存，重启网关后生效。"}}
                form.edit method="post" action="/manage/update/settings" { (revision(saved.revision))
                    div.fields { @for (field, label, v, min, max) in [
                        ("port","监听端口",s.port as u64,1,65535), ("max_concurrent","并发请求数",s.max_concurrent as u64,1,256),
                        ("max_request_mib","单次请求大小上限（MiB）",s.max_request_mib as u64,1,64), ("max_attempts","单次请求尝试上限",s.max_attempts as u64,1,8),
                        ("request_timeout_secs","总超时（秒）",s.request_timeout_secs,5,3600), ("idle_timeout_secs","流式响应空闲超时（秒）",s.idle_timeout_secs,1,600),
                        ("cooldown_secs","渠道出错后的初始等待时间（秒）",s.cooldown_secs,1,3600)
                    ] { label { (label) input type="number" name=(field) value=(v) min=(min) max=(max) required; } } }
                    button.primary { "保存设置" }
                }
            }
        }
    }}
}

pub(super) fn quotas(quota: &kurouter_core::oauth::AccountQuota) -> Markup {
    document(
        "账号额度",
        html! {main.entry{section.login.quota-result{
            (brand()) h1{"账号额度"}
            small{"本次查询 · " (request_time(kurouter_core::oauth::unix_time()))}
            @if let Some(plan)=&quota.plan {p{"套餐 " strong{(plan)}}}
            @if let Some(note)=&quota.note {
                p.warning{(note.strip_suffix("，恢复时间见下方。").unwrap_or(note))}
            }
            @if let Some(c)=&quota.credits {
                div.quota-row {
                    @if c.unlimited==Some(true) {strong{"积分不限额"}}
                    @if let Some(balance)=&c.balance {
                        span{"积分余额 " strong{(balance)}}
                    }
                }
            } @else {
                small{"未上报余额"}
            }
            @for m in &quota.metrics {
                div.quota-row {
                    strong{(m.name) " · " (m.window)}
                    @if let Some(n)=m.remaining {
                        span{"剩余 "
                            @if n>0.0 && n<0.001 {"不足 0.1%"}
                            @else if n>0.999 && n<1.0 {"超过 99.9%"}
                            @else {(rate(Some(f64::from(n))))}
                        }
                    } @else {span{"剩余比例未知"}}
                    @if let Some(reset)=&m.resets_at {small{"重置时间（上游原值） " (reset)}}
                    @else {small{"重置时间未知"}}
                }
            }
            @if quota.metrics.is_empty(){small{"未上报限额窗口和重置时间"}}
            a.button href="/manage/access"{"返回渠道管理"}
        }}},
    )
}
