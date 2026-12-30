//! Manual, same-session completion. No callback, credentials or state in
//! local URLs, no automatic polling and no arbitrary plugin management RPC.
use super::*;
macro_rules! check {
    ($test:expr,$msg:literal) => {
        if !$test {
            return Err(Problem(StatusCode::BAD_REQUEST, $msg.into()));
        }
    };
}
use kurouter_core::plugins::PluginLogin;
use axum::{Extension, http::HeaderMap};
use maud::html;

#[derive(Default)]
pub(super) struct Logins {
    entries: Mutex<BTreeMap<String, Entry>>,
}
struct Entry {
    owner: String,
    login: PluginLogin,
}
impl Logins {
    pub fn expire(&self) {
        self.entries.lock().unwrap().retain(|_, v| v.login.valid());
    }
    fn wait(&self, id: String, entry: Entry, pending: bool) -> Result<Step, Problem> {
        let login = &entry.login;
        check!(login.valid(), "登录已过期，请重试");
        let step = Step::Open { id: id.clone(), site: login.site().to_owned(), url: login.url().to_owned(), host: login.host(), pending };
        let mut entries = self.entries.lock().unwrap();
        entries.retain(|_, v| v.login.valid());
        check!(entries.len() < 8, "正在登录的账号太多，请稍后重试");
        entries.insert(id, entry);
        Ok(step)
    }
}
pub(super) enum Step {
    /// Waiting for the operator to authorize in a browser.
    Open { id: String, site: String, url: String, host: String, pending: bool },
    Saved(String),
    Cancelled(String),
}
fn page(id: &str, title: &str, url: &str, host: &str, pending: bool) -> Response {
    let html = views::document(
        title,
        html! {
            main.entry{section.login{
                (views::brand()) h1{(title)}
                p{"在新标签页完成登录，再回到这里确认。登录链接 5 分钟内有效，请勿转发。"}
                @if pending{p.notice role="status"{"还没收到授权，请完成账号选择，稍后再确认。"}}
                a.button.primary href=(url) target="_blank" rel="noopener noreferrer"{"打开登录页"}
                p.hint{"登录页在 " strong{(host)} "，核对地址再输入账号。"}
                form.actions method="post" action="/manage/plugin/login"{
                    input type="hidden" name="request" value=(id);
                    button name="action" value="complete"{"我已登录，确认接入"}
                    button name="action" value="cancel"{"取消"}
                }
            }}
        },
    );
    Html(html.into_string()).into_response()
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FormData {
    action: String,
    id: Option<String>,
    site: Option<String>,
    account: Option<String>,
    request: Option<String>,
}
pub(super) async fn handle(
    State(web): State<Arc<Web>>,
    Extension(browser::Public(public)): Extension<browser::Public>,
    headers: HeaderMap,
    Form(f): Form<FormData>,
) -> WebResult {
    let owner = browser::login_owner(&headers, public).context("登录已过期")?;
    let channels = web.service.plugins().channels();
    Ok(match step(web, owner, f).await? {
        Step::Open { id, site, url, host, pending } => {
            page(&id, &format!("登录 {}", views::plugin_label(&site, &channels)), &url, &host, pending)
        }
        Step::Saved(site) => Redirect::to(&format!("/manage/access?account_tab=plugin-{site}&done=saved")).into_response(),
        Step::Cancelled(site) => Redirect::to(&format!("/manage/access?account_tab=plugin-{site}")).into_response(),
    })
}

pub(super) async fn step(web: Arc<Web>, owner: String, f: FormData) -> Result<Step, Problem> {
    let plugins = web.service.plugins();
    if f.action == "start" {
        let plugin = f.id.context("请选择插件")?;
        let site = f.site.context("请选择登录站点")?;
        web.logins.expire();
        check!(
            web.logins.entries.lock().unwrap().len() < 8,
            "正在登录的账号太多，请稍后重试"
        );
        let login = tokio::task::spawn_blocking(move || plugins.login(&plugin, site, f.account))
            .await
            .context("插件登录中断")??;
        return web.logins.wait(random_id(16)?, Entry { owner, login }, false);
    }
    check!(
        matches!(f.action.as_str(), "cancel" | "complete"),
        "登录操作无效"
    );
    let id = f.request.context("缺少登录请求")?;
    let entry = {
        let mut entries = web.logins.entries.lock().unwrap();
        check!(
            entries.get(&id).is_some_and(|e| e.owner == owner),
            "请从发起登录的浏览器操作，或重新登录"
        );
        entries.remove(&id).context("登录已过期")?
    };
    let site = entry.login.site().to_owned();
    if f.action == "complete" {
        let (entry, pending) = tokio::task::spawn_blocking(move || {
            let result = plugins.poll_login(&entry.login);
            (entry, result)
        })
        .await
        .context("插件登录中断")?;
        let Some(pending) = pending? else {
            return web.logins.wait(id, entry, true);
        };
        actions::publish_plugin(web, pending).await?;
        return Ok(Step::Saved(site));
    }
    Ok(Step::Cancelled(site))
}
