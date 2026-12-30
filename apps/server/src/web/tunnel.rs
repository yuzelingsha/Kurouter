//! Browser controls never accept a program path or an origin port.
use super::*;
use anyhow::{bail, ensure};
use kurouter_core::tunnel::{self, Mode, Phase, RunningTunnel};
use maud::{Markup, html};

#[derive(Default)]
pub(super) struct Connector {
    operation: AsyncMutex<()>,
    detected: Mutex<Option<String>>,
    installing: Mutex<Option<String>>,
}

impl Run {
    pub(super) async fn stop_tunnel(&mut self) {
        if let Some(tunnel) = self.tunnel.take() {
            if tunnel.stop().await.is_err() {
                tracing::warn!("Connector stop did not complete cleanly");
            }
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Input {
    version: String,
    mode: String,
    public_url: String,
    token: String,
    clear: bool,
    confirm: bool,
}

pub(super) async fn handle(
    State(web): State<Arc<Web>>,
    Path(action): Path<String>,
    Form(form): Form<Input>,
) -> WebResult {
    let done = operate(&web, &action, form).await?;
    Ok(Redirect::to(&format!("/manage/remote?done={done}#tunnel")).into_response())
}

async fn detect_label(dir: &std::path::Path, custom: Option<std::path::PathBuf>) -> String {
    match tunnel::detect(dir, custom).await {
        Ok(Some(bin)) => bin.version,
        Ok(None) => "未找到 cloudflared".to_owned(),
        Err(e) => format!("检测失败 · {e}"),
    }
}
pub(super) async fn operate(web: &Arc<Web>, action: &str, form: Input) -> Result<&'static str> {
    let dir = web.store.directory().to_owned();
    let connector = &web.connector;
    let _transition = if matches!(action, "start" | "stop") {
        Some(web.changes.lock().await)
    } else {
        None
    };
    if action == "stop" {
        if let Some(t) = web.run.lock().await.tunnel.take() {
            t.stop().await?;
        }
        return Ok("tunnel-stop");
    }
    let _op = connector
        .operation
        .try_lock()
        .context("另一项隧道操作正在进行")?;
    ensure!(
        connector.installing.lock().unwrap().as_deref() != Some("正在安装"),
        "正在安装 cloudflared，请稍后刷新"
    );
    if action != "detect" {
        ensure!(
            web.run
                .lock()
                .await
                .tunnel
                .as_ref()
                .is_none_or(|t| t.is_finished()),
            "请先停止当前隧道"
        );
    }
    let store = web.store.clone();
    if action == "restore" {
        ensure!(form.confirm, "请确认恢复上版配置");
        tokio::task::spawn_blocking(move || store.restore_tunnel_version(Some(&form.version)))
            .await??;
        *connector.detected.lock().unwrap() = None;
        return Ok("tunnel-restored");
    }
    let db = store.clone();
    let (mut s, version) = tokio::task::spawn_blocking(move || db.tunnel_snapshot()).await??;
    if action != "detect" {
        ensure!(form.version == version, "隧道配置已变更，请刷新后重试");
    }
    match action {
        "save" => {
            let old = s.clone();
            s.mode = match form.mode.as_str() {
                "named" => Mode::Named,
                "quick" => Mode::Quick,
                _ => bail!("请选择隧道类型"),
            };
            let url = form.public_url.trim();
            s.public_url = if url.is_empty() {
                String::new()
            } else {
                tunnel::public_url(url)?
            };
            let token = form.token.trim();
            ensure!(
                token.len() <= 8192
                    && !token.starts_with("env:")
                    && !token.chars().any(char::is_control),
                "请填写有效的 Tunnel Token"
            );
            ensure!(!form.clear || token.is_empty(), "不能同时清除和替换 Token");
            if form.clear || !token.is_empty() {
                s.token = token.to_owned();
            }
            if old != s {
                tokio::task::spawn_blocking(move || store.update_tunnel(&s, Some(&version)))
                    .await??;
            }
            Ok("tunnel-saved")
        }
        "install" => {
            ensure!(
                form.confirm && s.executable.is_none(),
                "请确认安装，并先在本机移除自定义路径"
            );
            *connector.installing.lock().unwrap() = Some("正在安装".into());
            let app = web.clone();
            tokio::spawn(async move {
                let result = tunnel::install(&dir).await;
                let message = match result {
                    Ok(bin) => {
                        *app.connector.detected.lock().unwrap() = Some(bin.version);
                        "安装完成".to_owned()
                    }
                    Err(e) => format!("安装失败 · {e}"),
                };
                *app.connector.installing.lock().unwrap() = Some(message);
            });
            Ok("tunnel-install")
        }
        "detect" => {
            let label = detect_label(&dir, s.executable).await;
            *connector.detected.lock().unwrap() = Some(label);
            *connector.installing.lock().unwrap() = None;
            Ok("tunnel-detected")
        }
        "start" => {
            ensure!(form.confirm, "请明确确认开放公网");
            let port = web
                .run
                .lock()
                .await
                .gateway
                .as_ref()
                .filter(|g| !g.is_finished())
                .context("请先启动网关")?
                .address
                .port();
            let t = RunningTunnel::start(s, dir, port).await?;
            let mut run = web.run.lock().await;
            ensure!(
                run.gateway.as_ref().is_some_and(|g| !g.is_finished()),
                "网关已停止"
            );
            run.tunnel = Some(t);
            Ok("tunnel-start")
        }
        _ => bail!("未知隧道操作"),
    }
}

type System = tunnel::system::External;
const MODEL_PATH: &str = "^/(v1|v1beta|backend-api/codex)(/.*)?$";

impl Web {
    pub(super) async fn system_tunnel(&self) -> Option<System> {
        let file = kurouter_core::config::env("CLOUDFLARED_CONFIG")?;
        let mut origins = Vec::new();
        if let Some(origin) = self.browser.origin.as_ref() {
            origins.push(origin.clone());
        }
        if let Some(origin) = kurouter_core::config::env("INFERENCE_ORIGIN").and_then(|v| v.into_string().ok())
            && let Ok(url) = tunnel::public_url(origin.trim())
        {
            origins.push(url);
        }
        Some(tunnel::system::inspect(file.into(), origins).await)
    }
}
/// One forwarding rule of the system connector, in words.
struct Rule<'a> {
    label: &'static str,
    path: &'a str,
    problem: Option<&'static str>,
}
async fn rules<'a>(s: &'a System, web: &Web, running: Option<u16>, configured: u16) -> Vec<Rule<'a>> {
    let remote = web.remote.configured_port().await;
    let mcp_on = web.remote.listening().await;
    s.routes.iter().map(|item| {
        let p = item.port;
        let model = item.path == MODEL_PATH;
        let (label, online) = if model { ("模型 API", running == Some(p)) }
            else if p == web.port { ("管理控制台", true) }
            else if p == running.unwrap_or(configured) { ("模型 API", running.is_some()) }
            else if remote == Some(p) { ("MCP 与 OAuth", mcp_on) }
            else { ("其他本机端口", false) };
        Rule {
            label,
            path: match item.path.as_str() {
                "^/$|^/manage(/.*)?$" => "/、/manage/*",
                MODEL_PATH => "/v1/*、/v1beta/*、/backend-api/codex/*",
                "" => "其余路径",
                pattern => pattern,
            },
            problem: if model && running.is_some_and(|v| v != p) { Some("与当前网关端口不符") }
                else if online { None }
                else if label == "其他本机端口" { Some("检查端口") }
                else { Some("服务未启动") },
        }
    }).collect()
}

async fn system_view(s: &System, web: &Web, running: Option<u16>, configured: u16) -> Markup {
    let rules = rules(s, web, running, configured).await;
    let mut domains = std::collections::BTreeSet::new();
    for item in &s.routes {
        domains.insert(item.domain.as_str());
    }
    html! {
        div.rowhead {
            h2{(views::picture("cloudflare")) "Cloudflare 隧道"}
            div.actions{
                span.status.live[s.ready==Some(true)].warning[s.ready!=Some(true)]{@if s.config_read {"已配置 · "} (s.label())}
                a.button.mini href=(views::refresh_url("/manage/remote","tunnel")) {(views::icon("refresh")) "刷新状态"}
            }
        }
        div.external-summary{
            @for domain in domains{strong{(domain)}}
            @if let Some(n)=s.connections{span{(n) " 条连接"}}
            @if let Some(v)=&s.version{small{"cloudflared " (v)}}
            a.button.mini href="/manage/overview#endpoints"{(views::icon("link")) "接入地址"}
        }
        small.foot{"由服务器的 cloudflared 服务运行，不用在这里配置。"}
        @if !s.config_read{p.warning{"无法读取系统隧道配置，请检查文件和本机监控地址。"}}
        @else if s.ready.is_none(){p.warning{"暂时无法查询 cloudflared 的连接状态。"}}
        @else if s.ready==Some(false){p.warning{"cloudflared 尚未与 Cloudflare 建立可用连接。"}}
        @if s.config_read && s.routes.is_empty(){p.warning{"配置中没有当前域名的本机转发规则。"}}
        @if !s.routes.is_empty(){
            div.ingress{
                @for (item,rule) in s.routes.iter().zip(&rules) {
                    div{
                        strong{(rule.label)}
                        span { @if s.routes.iter().any(|r|r.domain!=item.domain) {(item.domain) " · "} (rule.path) }
                        code{"127.0.0.1:" (item.port)}
                        @if let Some(why)=rule.problem {small.warning{(why)}}
                    }
                }
            }
        }
    }
}

pub(super) async fn panel(
    web: &Web,
    running: Option<u16>,
    configured: u16,
    done: &str,
    external: Option<&System>,
) -> Markup {
    let own = application(web, running, configured, done, external.is_some()).await;
    if let Some(s) = external {
        let is_active = web
            .run
            .lock()
            .await
            .tunnel
            .as_ref()
            .is_some_and(|t| !t.is_finished());
        let sys = system_view(s, web, running, configured).await;
        return html! {section.panel.connect id="tunnel"{
            (sys)
            details.app-connector open[is_active||done.starts_with("tunnel-")]{
                summary.button.mini{"另外再开一条隧道" @if is_active {span.status.live{"运行中"}} (views::icon("down"))}
                (own)
            }
        }};
    }
    html! {section.panel.connect id="tunnel"{(own)}}
}
/// The tunnel this application can run by itself.
struct Own {
    saved: Option<(tunnel::Settings, String)>,
    status: Option<tunnel::Status>,
    active: bool,
    detected: Option<String>,
    install: Option<String>,
    busy: bool,
}
impl Own {
    fn written(&self) -> bool {
        self.saved.as_ref().is_some_and(|(s, _)| s.mode == Mode::Quick || !s.public_url.is_empty() || !s.token.is_empty())
    }
}
async fn own(web: &Web, managed: bool) -> Own {
    let store = web.store.clone();
    let saved = tokio::task::spawn_blocking(move || store.tunnel_snapshot()).await;
    let run = web.run.lock().await;
    let status = run.tunnel.as_ref().map(RunningTunnel::status);
    let active = run.tunnel.as_ref().is_some_and(|t| !t.is_finished());
    drop(run);
    // Discover the managed/PATH connector on first use. A custom program is
    // only executed after an explicit Detect or Start operation.
    let needs_detection = !managed && web.connector.detected.lock().unwrap().is_none();
    let saved = saved.ok().and_then(Result::ok);
    if let Some((s, _)) = &saved
        && s.executable.is_none()
        && needs_detection
        && let Ok(_op) = web.connector.operation.try_lock()
        && web
            .connector
            .installing
            .try_lock()
            .is_ok_and(|state| state.is_none())
    {
        let label = detect_label(web.store.directory(), None).await;
        *web.connector.detected.lock().unwrap() = Some(label);
    }
    let detected = web.connector.detected.lock().unwrap().clone();
    let install = web.connector.installing.lock().unwrap().clone();
    let busy = install.as_deref() == Some("正在安装");
    Own { saved, status, active, detected, install, busy }
}

async fn application(
    web: &Web,
    running: Option<u16>,
    configured: u16,
    done: &str,
    managed: bool,
) -> Markup {
    let own = own(web, managed).await;
    let configured_here = own.written();
    let Own { saved, status, active, detected, install, busy } = own;
    let phase = status.as_ref().map_or(Phase::Stopped, |s| s.phase);
    let notice = match done {
        "tunnel-stop" => Some("隧道已停止。"),
        "tunnel-start" => Some("已发起连接，请刷新状态确认结果。"),
        "tunnel-restored" => Some("已恢复上一版配置，隧道尚未启动。"),
        "tunnel-saved" => Some("配置已保存，隧道尚未启动。"),
        _ => None,
    };
    html! {
        div.own-tunnel {
            div.rowhead { h2 {@if managed {"另一条隧道"} @else {(views::picture("cloudflare")) "Cloudflare 隧道"}}
                div.actions {
                    @if !managed || active || configured_here {span.status.live[phase==Phase::Connected].warning[phase==Phase::Reconnecting||phase==Phase::Failed] {(phase.label())}}
                    @if !managed{a.button.mini href=(views::refresh_url("/manage/remote","tunnel")) {"刷新状态"}}
                    @if active {form.inline method="post" action="/manage/tunnel/stop"{button.mini.danger name="confirm" value="true"{"停止隧道"}}}
                }
            }
            @if managed{p.muted{"上面那条已经在用，一般不需要再开。"}}
            @if let Some(n)=notice {div.notice.success role="status"{(n) a href="/manage/remote#tunnel" aria-label="关闭提示"{"×"}}}
            @if let Some(st)=&status {
                @if !st.detail.is_empty(){p.warning{(st.detail)}}
                @if active {
                    div.facts { @if let Some(url)=&st.public_url {code{(url)}}
                        @if let Some(pid)=st.process_id {small{"PID " (pid)}}
                        @if let Some(bytes)=st.process_bytes {small{(format!("{:.1} MiB",bytes as f64/1048576.0))}}
                        small {"已重启 " (st.restarts) " 次"}
                    }
                }
            }
            @if let Some((s,version))=saved {
                div.actions {
                    strong {(detected.as_deref().unwrap_or("尚未检查 cloudflared 版本"))}
                    @if s.executable.is_some() {small {"本机自定义路径"}}
                    form.inline method="post" action="/manage/tunnel/detect"{button.mini name="confirm" value="true" disabled[busy]{"检测版本"}}
                    @if !active && !busy && s.executable.is_none(){
                        details {summary{"安装或更新"} form.edit method="post" action="/manage/tunnel/install"{
                            input type="hidden" name="version" value=(version);
                            small{"下载 Cloudflare 官方版本，核验 SHA-256 后安装到应用目录。将替换 Kurouter 已安装的版本。"}
                            button name="confirm" value="true" {"确认下载并安装"}
                        }}
                    }
                    @if let Some(message)=&install {small.error[message.starts_with("安装失败")]{(message)}}
                }
                @if !managed || active || configured_here {div.facts {
                    span.count { @if s.mode==Mode::Named {"固定域名"} @else {"临时隧道"} }
                    @if s.mode==Mode::Named {
                        code {(if s.public_url.is_empty(){"未填域名"}else{&s.public_url})}
                        small { @if s.token.is_empty() {"Token 未配置"} @else {"Token 已保存"} }
                    } @else { small.warning{"临时隧道不支持流式响应（SSE）。"} }
                    @if !active && running.is_some() && (s.mode==Mode::Quick || (!s.public_url.is_empty() && !s.token.is_empty())) {
                        details{summary{"启动隧道"} form.edit method="post" action="/manage/tunnel/start"{
                            input type="hidden" name="version" value=(version);
                            small {"启动后，Cloudflare 为这条隧道配置的所有域名都可能对公网开放。"}
                            button.primary name="confirm" value="true"{"确认开放公网"}
                        }}
                    }
                }}
                small {"本机模型 API 地址 " code {"http://127.0.0.1:" (running.unwrap_or(configured))}
                    @if running.is_none() {"（网关已停止）"}
                    "。"}
                @if !active {
                    details.editor {summary{"配置隧道"}
                        form.edit method="post" action="/manage/tunnel/save" autocomplete="off" {
                            input type="hidden" name="version" value=(version);
                            div.fields{
                                label{"隧道类型" select name="mode"{option value="named" selected[s.mode==Mode::Named]{"固定域名 · Named"} option value="quick" selected[s.mode==Mode::Quick]{"临时地址 · Quick"}}}
                                label{"固定 HTTPS 地址" input type="url" name="public_url" value=(tunnel::public_url(&s.public_url).unwrap_or_default()) maxlength="512" placeholder="https://api.example.com";}
                                label{"Tunnel Token" input type="password" autocomplete="new-password" name="token" maxlength="8192" placeholder="留空保留已保存的 Token";}
                            }
                            div.actions {button.primary disabled[busy]{"保存配置"} @if !s.token.is_empty(){label.check{input type="checkbox" name="clear" value="true";"清除已保存的 Token"}}}
                        }
                        form.inline method="post" action="/manage/tunnel/restore" {
                            input type="hidden" name="version" value=(version);
                            label.check {input type="checkbox" name="confirm" value="true" required;"恢复上一版配置，包括当时保存的隧道令牌"}
                            button.mini disabled[busy]{"恢复配置"}
                        }
                    }
                }
            } @else {p.error{"无法读取隧道配置，请检查本地存储。"}}
        }
    }
}
