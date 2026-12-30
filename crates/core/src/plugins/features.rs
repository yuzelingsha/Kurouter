//! What a plug-in declares about itself. The host and the pages act on these
//! declarations and never on the name of a plug-in.
use super::*;
use serde::Deserialize;

/// One of several services behind the same plug-in, with its own accounts.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Site {
    /// Channel identifier in routes, filters and usage.
    pub id: String,
    pub label: String,
    /// Text of the sign-in button. Empty when accounts can only be imported.
    pub login: String,
    /// Value which marks the site inside a stored grant.
    #[serde(skip)]
    pub(super) key: String,
    /// Allowed hosts of the sign-in address. Empty accepts any.
    #[serde(skip)]
    pub(super) hosts: Vec<String>,
}

/// A button on an account card.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Action {
    pub id: String,
    pub label: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Tone {
    #[default]
    Plain,
    Good,
    Warn,
}

/// An input for adding an account without a browser.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Entry {
    pub id: String,
    pub label: String,
    pub secret: bool,
}

/// One value of an account card, such as a balance.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Field {
    pub label: String,
    pub value: String,
    /// Small text right behind the value, such as " / 500".
    pub unit: String,
    /// One line each below the value.
    pub notes: Vec<String>,
    pub tone: Tone,
    /// Draws a bar, from 0 to 1.
    pub ratio: Option<f64>,
    pub hint: String,
    #[serde(skip_deserializing)]
    pub checked_at: Option<u64>,
    #[serde(skip_deserializing)]
    pub actions: Vec<Action>,
}

/// Reads the balance or state of an account. Always the first button.
pub const STATUS: &str = "status";

#[derive(Clone, Default)]
pub(super) struct Features {
    pub login: bool,
    pub sites: Vec<Site>,
    pub site_field: String,
    /// Channel of accounts whose site is not declared.
    pub stray: String,
    pub status: bool,
    pub actions: Vec<Action>,
    pub form: Vec<Entry>,
    /// Look for new models regularly, also between two rotations.
    pub refresh_models: bool,
    pub label: Option<&'static str>,
    pub icon: Option<Arc<str>>,
    /// The library chooses its own account file name.
    pub own_names: bool,
    /// Shares a grant with another program and must rest while that one runs.
    pub exclusive: bool,
    /// Accounts can follow the grants of a service that still owns them.
    pub follows: bool,
}

fn text(v: &Value, limit: usize) -> Option<String> {
    v.as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= limit && !s.chars().any(char::is_control))
        .map(str::to_owned)
}
fn token(v: &Value) -> Option<String> {
    text(v, 64).filter(|s| s.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)))
}
fn list<'a>(v: &'a Value, what: &str) -> Result<&'a [Value]> {
    if v.is_null() {
        return Ok(&[]);
    }
    let all = v.as_array().with_context(|| format!("{what} 应为数组"))?;
    ensure!(all.len() <= 8, "{what} 最多 8 项");
    Ok(all)
}

impl Features {
    pub fn read(id: &str, caps: &Value) -> Result<Self> {
        let mut out = Self {
            login: caps["auth_login"] == true,
            site_field: "site".into(),
            stray: format!("{id}:other"),
            status: caps["account_status"] == true,
            refresh_models: caps["model_refresh"] == true,
            ..Default::default()
        };
        for row in list(&caps["auth_sites"], "auth_sites")? {
            let key = token(&row["id"]).context("auth_sites 的 id 只能用字母、数字、点、下划线和连字符")?;
            let label = text(&row["label"], 64).context("auth_sites 缺少 label")?;
            ensure!(key != "other" && !out.sites.iter().any(|s| s.key == key), "auth_sites 的 id 重复，或用了保留的 other");
            out.sites.push(Site {
                id: format!("{id}:{key}"),
                login: if out.login { format!("登录{label}") } else { String::new() },
                label,
                key,
                hosts: Vec::new(),
            });
        }
        for row in list(&caps["account_actions"], "account_actions")? {
            let action = Action {
                id: token(&row["id"]).context("account_actions 的 id 只能用字母、数字、点、下划线和连字符")?,
                label: text(&row["label"], 24).context("account_actions 缺少 label，或超过 24 字节")?,
            };
            ensure!(
                action.id != STATUS && !out.actions.iter().any(|a| a.id == action.id),
                "account_actions 的 id 重复，或用了保留的 status"
            );
            out.actions.push(action);
        }
        for row in list(&caps["account_fields"], "account_fields")? {
            let entry = Entry {
                id: token(&row["id"]).context("account_fields 的 id 只能用字母、数字、点、下划线和连字符")?,
                label: text(&row["label"], 64).context("account_fields 缺少 label")?,
                secret: row["secret"] != false,
            };
            ensure!(
                entry.id != "type" && entry.id != out.site_field && !out.form.iter().any(|f| f.id == entry.id),
                "account_fields 的 id 重复，或用了保留的 type、site"
            );
            out.form.push(entry);
        }
        Ok(out)
    }
    pub fn site(&self, channel: &str) -> Option<&Site> {
        self.sites.iter().find(|s| s.id == channel)
    }
    /// The site of a grant, or None for a plug-in with a single service.
    pub fn channel(&self, grant: &Value) -> Option<&str> {
        if self.sites.is_empty() {
            return None;
        }
        let key = grant[self.site_field.as_str()].as_str().unwrap_or_default();
        Some(self.sites.iter().find(|s| s.key == key).map_or(&self.stray, |s| &s.id))
    }
}

/// Extra behaviour of one library that a declaration cannot express.
pub(super) trait Extra: Send + Sync {
    fn fields(&self, plugin: &Plugin, account: &Credential, all: &[Credential]) -> Vec<Field>;
    fn act(&self, plugin: &Plugin, account: &str, action: &str) -> Result<()>;
    /// Accounts with scheduled work due now.
    fn due(&self, plugin: &Plugin) -> Vec<String>;
    fn run(&self, plugin: &Plugin, account: &str) -> Result<()>;
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct Reading {
    checked_at: u64,
    fields: Vec<Field>,
}
pub(super) type Readings = BTreeMap<String, Reading>;

impl Plugin {
    /// Whether accounts share a list which is known without any of them.
    pub(super) fn declares_static_models(&self) -> bool {
        self.static_accounts || !self.models.is_empty()
    }
    pub(super) fn readings_slot(&self) -> String {
        format!("plugin_status_{}", self.id)
    }
    /// The caller holds the vault, so the accounts come from there.
    pub(super) fn fields(&self, a: &Credential, all: &[Credential]) -> Vec<Field> {
        if let Some(extra) = &self.extra {
            return extra.fields(self, a, all);
        }
        let f = &self.features;
        if !f.status && f.actions.is_empty() {
            return Vec::new();
        }
        let saved = self.readings.read().unwrap().get(&a.name).cloned();
        let known = saved.is_some();
        let mut fields = saved.map_or_else(Vec::new, |r| {
            let mut fields = r.fields;
            if let Some(first) = fields.first_mut() {
                first.checked_at = Some(r.checked_at);
            }
            fields
        });
        if fields.is_empty() {
            fields.push(Field { label: "账号状态".into(), value: if known { "没有内容" } else { "还没查过" }.into(), ..Default::default() });
        }
        if !a.disabled && !a.blocked && a.overlay["source_missing"] != true {
            if f.status {
                fields[0].actions.push(Action { id: STATUS.into(), label: if known { "刷新" } else { "查询" }.into() });
            }
            fields[0].actions.extend(f.actions.iter().cloned());
        }
        fields
    }
    /// Renews the grant first, so that a query never fails on an expired one.
    pub(super) fn freshen(&self, name: &str) -> Result<()> {
        let stale = {
            let auth = self.native.callbacks.auth.read().unwrap();
            let a = auth
                .accounts
                .iter()
                .find(|a| a.name == name && !a.disabled)
                .context("账号已变更或停用")?;
            (!a.observing(self.no_refresh) && (a.due() || a.expired())).then(|| (a.generation, a.expired()))
        };
        match stale {
            Some((generation, expired)) => self.refresh_credential(name, generation, expired),
            None => Ok(()),
        }
    }
    pub(super) fn act(&self, name: &str, action: &str) -> Result<()> {
        if let Some(extra) = &self.extra {
            return extra.act(self, name, action);
        }
        let query = action == STATUS;
        ensure!(
            if query { self.features.status } else { self.features.actions.iter().any(|a| a.id == action) },
            "插件没有这个操作"
        );
        self.freshen(name)?;
        let _editing = self.refresh.read().unwrap();
        let state = self.account_lock(name);
        let _single = state.try_lock().map_err(|_| anyhow::anyhow!("账号正在更新，请稍后重试"))?;
        let cb = &self.native.callbacks;
        let account = cb
            .auth
            .read()
            .unwrap()
            .accounts
            .iter()
            .find(|a| a.name == name && !a.disabled && a.overlay["source_missing"] != true)
            .cloned()
            .context("账号已变更或停用")?;
        ensure!(!account.expired(), "账号授权已过期，请先更新授权");
        let reply = self.account_rpc(if query { c"account.status" } else { c"account.action" }, &account, action)?;
        let mut fields: Vec<Field> = serde_json::from_value(reply["Fields"].clone())
            .map_err(|_| anyhow::anyhow!("插件返回的账号状态格式不对"))?;
        ensure!(fields.len() <= 6, "插件返回的账号状态超过 6 项");
        for f in &mut fields {
            let fits = |s: &str, n: usize| s.len() <= n && !s.chars().any(char::is_control);
            ensure!(
                !f.label.is_empty() && fits(&f.label, 64) && fits(&f.value, 120) && fits(&f.unit, 64)
                    && fits(&f.hint, 200) && f.notes.len() <= 4 && f.notes.iter().all(|n| fits(n, 120)),
                "插件返回的账号状态太长"
            );
            f.ratio = f.ratio.filter(|r| r.is_finite()).map(|r| r.clamp(0.0, 1.0));
        }
        // The account page holds the vault while it looks at the readings, never the other way round.
        let names: BTreeSet<_> = cb.auth.read().unwrap().accounts.iter().map(|a| a.name.clone()).collect();
        let mut all = self.readings.write().unwrap();
        all.insert(name.to_owned(), Reading { checked_at: crate::oauth::unix_time(), fields });
        all.retain(|k, _| names.contains(k));
        crate::cpa::write_slot(&cb.store, &cb.store.connect()?, &self.readings_slot(), &*all)
    }
    fn account_rpc(&self, method: &'static std::ffi::CStr, account: &Credential, action: &str) -> Result<Value> {
        let c = account.for_plugin(self.no_refresh);
        let scope = self.native.callbacks.http.scope()?;
        self.native
            .call(method, json!({"Plugin":self.metadata,"Host":self.host,"AuthID":c.identity(),"AuthProvider":self.id,
                "StorageJSON":c.encoded(),"Metadata":c.meta(),"Attributes":c.attrs(),"Action":action,"host_callback_id":scope.id}))
            .map_err(|e| e.told("插件没有完成这次操作，请稍后重试"))
    }
}

impl Plugins {
    /// Builds the grant from the inputs a plug-in declared.
    pub fn compose(&self, id: &str, site: Option<&str>, value: impl Fn(&str) -> Option<String>) -> Result<String> {
        let p = self.0.get(id).filter(|p| p.needs_auth).context("插件未启用")?;
        ensure!(!p.features.form.is_empty(), "请提供账号授权 JSON");
        let mut grant = json!({"type":p.id});
        for entry in &p.features.form {
            let text = value(&entry.id).map(|v| v.trim().to_owned()).filter(|v| !v.is_empty());
            grant[&entry.id] = text.with_context(|| format!("请填写{}", entry.label))?.into();
        }
        if let Some(site) = site.and_then(|s| p.features.site(s)) {
            grant[&p.features.site_field] = site.key.clone().into();
        }
        Ok(grant.to_string())
    }
    /// Runs a declared account action and returns the channel it belongs to.
    pub fn act(&self, id: &str, account: &str, action: &str) -> Result<String> {
        let p = self.0.get(id).filter(|p| p.needs_auth).context("插件未启用")?;
        let channel = {
            let auth = p.native.callbacks.auth.read().unwrap();
            let a = auth.accounts.iter().find(|a| a.name == account).context("账号已变更")?;
            p.channel(a).to_owned()
        };
        p.act(account, action)?;
        Ok(channel)
    }
    pub fn due_work(&self) -> Vec<(String, String)> {
        self.0
            .values()
            .filter_map(|p| Some((p, p.extra.as_ref()?)))
            .flat_map(|(p, extra)| extra.due(p).into_iter().map(|name| (p.id.clone(), name)))
            .collect()
    }
    pub fn run_work(&self, id: &str, account: &str) -> Result<()> {
        let p = self.0.get(id).context("插件未启用")?;
        p.extra.as_ref().context("插件没有定时任务")?.run(p, account)
    }
    /// Rotates one grant and reads it back. Returns the old and new expiry.
    pub fn renew(&self, id: &str, name: &str) -> Result<(u64, u64)> {
        let p = self.0.get(id).filter(|p| p.needs_auth && !p.features.exclusive).context("插件未启用")?;
        let cb = &p.native.callbacks;
        let before = cb
            .auth
            .read()
            .unwrap()
            .accounts
            .iter()
            .find(|a| {
                a.name == name
                    && !a.disabled
                    && !a.observing(p.no_refresh)
                    && a.overlay["source_missing"] != true
                    && a.overlay.get("grant").is_none()
            })
            .cloned()
            .context("请选择已启用的本机账号")?;
        p.refresh_credential(name, before.generation, true)?;
        ensure!(!cb.unsaved.load(Ordering::Acquire), "新授权正等待保存，请勿重启");
        let vault: Vault = crate::cpa::read_slot(&cb.store, &cb.store.connect()?, &cb.slot()?)?;
        let after = vault.accounts.iter().find(|a| a.name == name).context("账号已变更")?;
        ensure!(
            after.generation > before.generation
                && vault::same_principal(&before.storage, &after.storage) == Some(true)
                && after.storage["refresh_token"].as_str().is_some_and(|s| !s.is_empty())
                && after.expiry() > crate::oauth::unix_time()
                && (before.expiry() != after.expiry()
                    || before.storage["access_token"] != after.storage["access_token"]
                    || before.storage["refresh_token"] != after.storage["refresh_token"]),
            "未确认授权已更新，请先核对账号状态"
        );
        Ok((before.expiry(), after.expiry()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn declared_sites_and_actions() {
        let f = Features::read("demo", &json!({
            "auth_login": true, "account_status": true,
            "auth_sites": [{"id":"cn","label":"国内版"},{"id":"intl","label":"国际版"}],
            "account_actions": [{"id":"reset","label":"重置"}]
        })).unwrap();
        assert_eq!(f.channel(&json!({"site":"cn"})), Some("demo:cn"));
        assert_eq!(f.channel(&json!({"site":"other"})), Some("demo:other"));
        assert_eq!(f.site("demo:intl").unwrap().login, "登录国际版");
        assert_eq!(Features::read("demo", &json!({})).unwrap().channel(&json!({"site":"cn"})), None);
        for bad in [
            json!({"auth_sites":{}}),
            json!({"auth_sites":[{"id":"a/b","label":"x"}]}),
            json!({"auth_sites":[{"id":"a","label":"x"},{"id":"a","label":"y"}]}),
            json!({"account_actions":[{"id":"status","label":"查询"}]}),
            json!({"account_actions":[{"id":"x"}]}),
            json!({"account_fields":[{"id":"site","label":"站点"}]}),
        ] {
            assert!(Features::read("demo", &bad).is_err(), "{bad}");
        }
    }
}
