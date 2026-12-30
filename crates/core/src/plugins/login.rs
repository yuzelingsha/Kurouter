//! Browser login state belongs to one loaded worker. Only the approved
//! browser gets the sign-in URL. The worker's lookup key stays on this host.
use super::*;
use std::time::{Duration, Instant};

pub struct PluginLogin {
    id: String,
    site: String,
    account: Option<String>,
    url: String,
    state: String,
    started: Instant,
    worker: Arc<pipe::Process>,
    plugin: std::sync::Weak<Plugin>,
}
impl PluginLogin {
    pub fn valid(&self) -> bool {
        self.started.elapsed() < Duration::from_secs(300)
            && self.worker.alive()
            && self.plugin.strong_count() > 0
    }
    pub fn url(&self) -> &str {
        &self.url
    }
    /// Channel which receives the account.
    pub fn site(&self) -> &str {
        &self.site
    }
    pub fn host(&self) -> String {
        reqwest::Url::parse(&self.url).ok().and_then(|u| u.host_str().map(str::to_owned)).unwrap_or_default()
    }
}
fn login_target(p: &Plugin, site: &str, name: &str) -> Result<()> {
    let guard = p.native.callbacks.auth.read().unwrap();
    let a = guard
        .accounts
        .iter()
        .find(|a| a.name == name)
        .context("找不到要重新登录的账号")?;
    ensure!(
        p.channel(a) == site
            && a.overlay.get("grant").is_none()
            && a.overlay["source_missing"] != true,
        "请在对应站点登录由本机管理的账号"
    );
    Ok(())
}

/// Provider and Metadata.site of the two sign-in calls.
fn login_scope(p: &Plugin, site: &str) -> (String, String) {
    let key = p.features.site(site).map_or(site, |s| &s.key).to_owned();
    (if p.native.callbacks.process { p.id.clone() } else { key.clone() }, key)
}

impl Plugins {
    /// `site` is the channel identifier, equal to the plug-in for a single service.
    pub fn login(&self, id: &str, site: String, account: Option<String>) -> Result<PluginLogin> {
        let p = self
            .0
            .get(id)
            .filter(|p| p.needs_auth && p.features.login)
            .context("这个插件没有网页登录，请导入授权")?;
        ensure!(!p.observation_blocked(), "这个插件暂停中，不能登录");
        let declared = p.features.site(&site);
        ensure!(
            if p.features.sites.is_empty() { site == p.id } else { declared.is_some_and(|s| !s.login.is_empty()) },
            "请选择登录站点"
        );
        if let Some(name) = account.as_deref() {
            login_target(p, &site, name)?;
        }
        let started = Instant::now();
        let worker = p.native.pin()?;
        let scope = p.native.callbacks.http.scope()?;
        let (provider, key) = login_scope(p, &site);
        let reply = p
            .native
            .ask(&worker, c"auth.login.start", &json!({
                "Provider":provider, "Metadata":{"site":key,"is_webui":true}, "host_callback_id":scope.id
            }))
            .map_err(|e| e.told("无法请求插件登录，请检查网络或插件版本"))?;
        let state = reply["State"]
            .as_str()
            .filter(|s| (16..=512).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_graphic()))
            .context("插件登录状态无效")?;
        let url = reply["URL"]
            .as_str()
            .filter(|s| s.len() <= 8192)
            .and_then(|s| reqwest::Url::parse(s).ok())
            .context("登录地址无效")?;
        let allowed = |host: &str| declared.is_none_or(|s| s.hosts.is_empty() || s.hosts.iter().any(|h| h == host));
        // The author may try it against a service on the same machine.
        let trial = p.native.callbacks.check.is_some()
            && url.host_str().is_some_and(|h| matches!(h, "127.0.0.1" | "localhost" | "[::1]"));
        ensure!(
            url.host_str().is_some_and(allowed)
                && (trial || url.scheme() == "https" && url.port().is_none())
                && url.username().is_empty()
                && url.password().is_none()
                && reply["Provider"] == provider
                && reply["Metadata"]["site"] == key,
            "登录地址与当前站点不符"
        );
        Ok(PluginLogin {
            id: p.id.clone(),
            site,
            account,
            started,
            worker,
            plugin: Arc::downgrade(p),
            url: url.to_string(),
            state: state.to_owned(),
        })
    }
    pub fn poll_login(&self, login: &PluginLogin) -> Result<Option<Pending>> {
        let p = self.0.get(&login.id).context("插件已停用或移除")?;
        ensure!(
            login.valid() && login.plugin.ptr_eq(&Arc::downgrade(p)),
            "登录已过期或插件已重启，请重新登录"
        );
        if let Some(id) = login.account.as_deref() {
            login_target(p, &login.site, id)?;
        }
        let scope = p.native.callbacks.http.scope()?;
        let (provider, key) = login_scope(p, &login.site);
        let reply = p
            .native
            .ask(&login.worker, c"auth.login.poll", &json!({
                "Provider":provider, "Metadata":{"site":key,"is_webui":true}, "State":login.state, "host_callback_id":scope.id
            }))
            .map_err(|e| e.told("无法查询插件登录状态，请重试"))?;
        if reply["Status"] == "pending" {
            return Ok(None);
        }
        ensure!(
            reply["Status"] == "success"
                && reply["Auth"]["Provider"].as_str().is_none_or(|v| v.is_empty() || v == p.id)
                && login.valid(),
            "登录未成功或已过期，请重新登录"
        );
        let raw = reply["Auth"]["StorageJSON"]
            .as_str()
            .filter(|s| s.len() <= 180000)
            .and_then(|s| STANDARD.decode(s).ok())
            .context("插件没有返回有效授权")?;
        let json: Value = serde_json::from_slice(&raw)
            .ok()
            .context("账号授权格式错误")?;
        ensure!(
            json.is_object()
                && p.features.channel(&json).is_none_or(|site| site == login.site)
                && local::accepts_login(p.native.callbacks.library_id(), &json),
            "账号所属站点不符或缺少身份信息"
        );
        // A successful login is single-use. Commit the grant before a second
        // network operation can fail. Discovery is resumed by the account
        // maintenance loop and retains any previously validated route list.
        let _editing = p.refresh.write().unwrap();
        let mut data = p.native.callbacks.auth.read().unwrap().clone();
        let previous = data.revision;
        let mut c = Credential::import(json, vec![], Default::default(), false)?;
        c.catalog_pending = true;
        if let Some(name) = login.account.as_deref() {
            login_target(p, &login.site, name)?;
            let current = data
                .accounts
                .iter_mut()
                .find(|a| a.name == name)
                .context("账号已变更")?;
            ensure!(
                vault::same_principal(&c.storage, &current.storage) == Some(true),
                "登录的账号或工作区不同，未覆盖原授权"
            );
            c.name = current.name.clone();
            c.preserve_source(current)?;
            c.rules = current.rules.clone();
            c.models = current.models.clone();
            c.auth_id = current.auth_id.clone();
            c.disabled = current.disabled;
            c.catalog_checked_at = current.catalog_checked_at;
            c.generation = current.generation.saturating_add(1);
            *current = c;
        } else {
            c.blocked = true;
            data.add(c)?;
        }
        data.revision = previous.saturating_add(1);
        Ok(Some(Pending {
            id: p.id.clone(),
            data,
            previous,
            instance: Arc::downgrade(p),
        }))
    }
}
