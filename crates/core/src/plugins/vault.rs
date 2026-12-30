use super::*;
use crate::cpa::rules::Rules;
use serde::{Deserialize, Deserializer};

// Never serialize this type into a view or an MCP result. Public IDs are
// generated here, even when the plugin tries to use an email as its ID.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Credential {
    pub(super) name: String,
    #[serde(default)]
    pub(super) auth_id: String,
    #[serde(default)]
    pub(super) observed: bool,
    // This bit lives only in the encrypted vault, never in plugin JSON.
    #[serde(default)]
    pub(super) taken_over: bool,
    #[serde(skip)]
    pub(super) overlay: Value,
    pub(super) storage: Value,
    pub(super) models: Vec<String>,
    #[serde(default)]
    pub(super) catalog_pending: bool,
    #[serde(default)]
    pub(super) catalog_checked_at: u64,
    #[serde(default)]
    pub(super) marker: Vec<u8>,
    #[serde(default)]
    pub(super) rules: Rules,
    #[serde(default)]
    pub(super) disabled: bool,
    #[serde(default)]
    pub(super) metadata: Value,
    #[serde(default)]
    pub(super) attributes: Value,
    #[serde(default)]
    pub(super) refresh_at: u64,
    #[serde(default)]
    pub(super) blocked: bool,
    #[serde(default)]
    pub(super) generation: u64,
}

#[derive(Clone, Default, Serialize)]
pub(crate) struct Vault {
    pub(super) accounts: Vec<Credential>,
    pub(super) revision: u64,
}
impl<'de> Deserialize<'de> for Vault {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Layout {
            Multi {
                accounts: Vec<Credential>,
                revision: u64,
            },
            Single(Credential),
        }
        Ok(match Layout::deserialize(d)? {
            Layout::Multi { accounts, revision } => Self { accounts, revision },
            Layout::Single(c) => Self {
                accounts: vec![c],
                revision: 0,
            },
        })
    }
}
fn strip_refresh(value: &mut Value) {
    match value {
        Value::Array(items) => items.iter_mut().for_each(strip_refresh),
        Value::Object(fields) => {
            fields.retain(|k, _| {
                let norm = k.replace(['_', '-'], "").to_ascii_lowercase();
                !matches!(
                    norm.as_str(),
                    "refresh" | "refreshtoken" | "refreshkey" | "clientsecret"
                )
            });
            fields.values_mut().for_each(strip_refresh);
        }
        _ => {}
    }
}
pub(crate) enum Merge {
    Added,
    Unchanged,
    Preserved,
    Updated,
    Conflict,
}
// Only compare identifiers with stable provider semantics. A file name alone
// cannot establish who owns a rotated grant.
pub(super) fn same_principal(a: &Value, b: &Value) -> Option<bool> {
    if a["type"] != b["type"] {
        return None;
    }
    let keys = local::identity(a["type"].as_str()?).unwrap_or(&["sub"]);
    if [a, b]
        .iter()
        .any(|v| v[keys[0]].as_str().is_none_or(str::is_empty))
    {
        return None;
    }
    Some(keys.iter().all(|k| a[*k] == b[*k]))
}
impl Vault {
    pub fn len(&self) -> usize {
        self.accounts.len()
    }
    fn match_source(&self, c: &Credential) -> Option<usize> {
        self.accounts.iter().position(|a| {
            same_principal(&a.storage, &c.storage) == Some(true)
                || (!a.marker.is_empty() && a.marker == c.marker)
                || (!a.auth_id.is_empty() && a.auth_id == c.auth_id)
                || a.storage == c.storage
                || ["refresh_token", "access_token"].iter().any(|k| {
                    a.storage[*k]
                        .as_str()
                        .is_some_and(|t| !t.is_empty() && c.storage[*k] == t)
                })
        })
    }
    pub fn duplicate(&self, c: &Credential) -> bool {
        self.match_source(c).is_some()
    }
    pub fn merge(&mut self, mut c: Credential, update: bool) -> Result<Merge> {
        let Some(index) = self.match_source(&c) else {
            self.add(c)?;
            return Ok(Merge::Added);
        };
        let old = &self.accounts[index];
        if old.taken_over {
            return Ok(Merge::Conflict);
        }
        let identity = same_principal(&old.storage, &c.storage);
        let same_access = ["access_token", "refresh_token"].iter().any(|k| {
            old.storage[*k]
                .as_str()
                .is_some_and(|v| !v.is_empty() && c.storage[*k] == v)
        });
        if identity == Some(false)
            || (identity.is_none() && !same_access && c.storage != old.storage)
        {
            return Ok(Merge::Conflict);
        }
        let changed = old.disabled != c.disabled
            || old.rules != c.rules
            || [
                "access_token",
                "refresh_token",
                "expires_at",
                "expired",
                "model_snapshot",
            ]
            .iter()
            .chain(local::grant_fields())
            .any(|k| old.storage[*k] != c.storage[*k]);
        if !changed {
            return Ok(Merge::Unchanged);
        }
        if !update {
            return Ok(Merge::Preserved);
        }
        // Retain the public handle. Reset derived catalog and parse state.
        c.name = old.name.clone();
        c.auth_id = old.auth_id.clone();
        c.generation = old.generation.saturating_add(1);
        self.accounts[index] = c;
        self.revision = self.revision.saturating_add(1);
        Ok(Merge::Updated)
    }
    pub fn add(&mut self, c: Credential) -> Result<()> {
        ensure!(self.accounts.len() < 128, "插件账号超过 128 个");
        ensure!(!self.duplicate(&c), "该插件授权已存在");
        self.accounts.push(c);
        self.revision = self.revision.saturating_add(1);
        Ok(())
    }
}
pub(super) fn timestamp(v: &Value) -> u64 {
    if let Some(n) = v.as_u64().or_else(|| v.as_str()?.parse().ok()) {
        return if n > 100000000000 { n / 1000 } else { n };
    }
    v.as_str()
        .and_then(|s| {
            time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339).ok()
        })
        .map(|d| d.unix_timestamp().max(0) as u64)
        .unwrap_or_default()
}
/// What a call changed, put on top of what was saved while it ran.
pub(super) fn changes(before: &Value, after: &Value, latest: &Value) -> Value {
    let (Some(after), Some(latest)) = (after.as_object(), latest.as_object()) else {
        return if after == before { latest.clone() } else { after.clone() };
    };
    let mut out = latest.clone();
    for (key, value) in after {
        if before.get(key) != Some(value) {
            out.insert(key.clone(), value.clone());
        }
    }
    out.into()
}
pub(super) fn expiry_of(v: &Value) -> u64 {
    let start = timestamp(&v["timestamp"]);
    let duration = timestamp(&v["expires_in"]);
    let relative = if start > 0 && duration > 0 {
        start.saturating_add(duration)
    } else {
        0
    };
    [
        timestamp(&v["expires_at"]),
        timestamp(&v["expired"]),
        relative,
    ]
    .into_iter()
    .filter(|t| *t > 0)
    .min()
    .unwrap_or(0)
}
impl Credential {
    pub fn import(storage: Value, marker: Vec<u8>, rules: Rules, disabled: bool) -> Result<Self> {
        ensure!(
            storage.is_object() && storage.to_string().len() <= 128 * 1024,
            "无效的插件授权"
        );
        Ok(Self {
            name: format!("{}.json", random_id(16)?),
            auth_id: String::new(),
            observed: false,
            taken_over: false,
            overlay: Value::Null,
            storage,
            models: vec![],
            catalog_pending: false,
            catalog_checked_at: 0,
            marker,
            rules,
            disabled,
            metadata: Value::Null,
            attributes: Value::Null,
            refresh_at: 0,
            blocked: false,
            generation: 0,
        })
    }
    pub(super) fn preserve_source(&mut self, old: &Self) -> Result<()> {
        ensure!(
            same_principal(&old.storage, &self.storage) != Some(false),
            "替换的授权身份不同，请单独添加账号"
        );
        self.marker = old.marker.clone();
        self.taken_over = old.taken_over;
        if old.taken_over {
            self.overlay = old.overlay.clone();
        }
        Ok(())
    }
    pub(super) fn observing(&self, no_refresh: bool) -> bool {
        no_refresh && !(self.taken_over && self.overlay["local"] == true)
    }
    pub(super) fn identity(&self) -> &str {
        if self.auth_id.is_empty() {
            &self.name
        } else {
            &self.auth_id
        }
    }
    /// Only a projection goes across the ABI in observation mode. The encrypted
    /// source stays intact even if the plugin serializes an empty refresh field.
    pub(super) fn for_plugin(&self, observe: bool) -> Self {
        let mut out = self.clone();
        if self.observing(observe) {
            if let Some(grant) = self.overlay.get("grant") {
                if let Some(meta) = self.overlay.get("metadata") {
                    out.metadata = meta.clone();
                }
                if let Some(attrs) = self.overlay.get("attributes") {
                    out.attributes = attrs.clone();
                }
                for target in [&mut out.storage, &mut out.metadata, &mut out.attributes] {
                    if let Some(map) = target.as_object_mut() {
                        for key in [
                            "access_token",
                            "expired",
                            "expires_at",
                            "timestamp",
                            "expires_in",
                        ] {
                            let had = map.remove(key).is_some();
                            if (had
                                || map.contains_key("uid")
                                || map.contains_key("type"))
                                && let Some(value) = grant.get(key)
                            {
                                map.insert(key.to_owned(), value.clone());
                            }
                        }
                    }
                }
            }
            for key in ["model_snapshot", "model_discovery_failure", "file_name"] {
                if let Some(v) = self.overlay.get(key) {
                    out.storage[key] = v.clone();
                }
            }
            strip_refresh(&mut out.storage);
            strip_refresh(&mut out.metadata);
            strip_refresh(&mut out.attributes);
        }
        out
    }
    pub(super) fn save_name(&self) -> String {
        format!(
            "{}-{}.json",
            self.name.trim_end_matches(".json"),
            self.generation
        )
    }
    pub(super) fn encoded(&self) -> String {
        STANDARD.encode(self.storage.to_string())
    }
    pub(super) fn absorb(&mut self, a: &Value, plugin: &Plugin, observe: bool) -> Result<()> {
        ensure!(
            a.is_object()
                && a["Provider"]
                    .as_str()
                    .is_none_or(|v| v.is_empty() || v == plugin.id),
            "插件返回的账号来源不匹配"
        );
        if let Some(id) = a["ID"].as_str().filter(|s| !s.is_empty()) {
            ensure!(
                id.len() <= 512 && !id.chars().any(char::is_control),
                "插件账号标识无效"
            );
            ensure!(
                self.auth_id.is_empty() || self.auth_id == id,
                "插件更新时账号身份改变"
            );
            self.auth_id = id.into()
        }
        self.observed = observe;
        if let Some(raw) = a["StorageJSON"].as_str().filter(|v| !v.is_empty()) {
            let decoded = STANDARD
                .decode(raw)
                .ok()
                .filter(|b| b.len() <= 128 * 1024)
                .context("插件凭据长度无效")?;
            let fresh = serde_json::from_slice::<Value>(&decoded)
                .ok()
                .filter(Value::is_object)
                .context("插件凭据无效")?;
            if !observe {
                if self.taken_over {
                    ensure!(
                        same_principal(&self.storage, &fresh) == Some(true)
                            && fresh["refresh_token"]
                                .as_str()
                                .is_some_and(|t| !t.is_empty()),
                        "插件返回的授权不完整或账号身份不同"
                    );
                }
                self.storage = fresh;
            } else if plugin.features.follows {
                for k in ["model_snapshot", "model_discovery_failure", "file_name"] {
                    if let Some(v) = fresh.get(k) {
                        self.overlay[k] = v.clone();
                    }
                }
            }
        }
        if a["Metadata"].is_object() {
            if observe && self.overlay.get("grant").is_some() {
                self.overlay["metadata"] = a["Metadata"].clone()
            } else {
                self.metadata = a["Metadata"].clone()
            }
        }
        if a["Attributes"].is_object() {
            if observe && self.overlay.get("grant").is_some() {
                self.overlay["attributes"] = a["Attributes"].clone()
            } else {
                self.attributes = a["Attributes"].clone()
            }
        }
        if let Some(prefix) = a["Prefix"].as_str().filter(|p| !p.is_empty()) {
            if self.rules.prefix.is_empty() {
                self.rules.prefix = prefix.trim_matches('/').to_owned()
            }
        }
        self.disabled |= a["Disabled"] == true;
        self.refresh_at = timestamp(&a["NextRefreshAfter"]);
        self.generation = self.generation.saturating_add(1);
        Ok(())
    }
    pub(super) fn expiry(&self) -> u64 {
        expiry_of(self.overlay.get("grant").unwrap_or(&self.storage))
    }
    pub(super) fn expired(&self) -> bool {
        let expiry = self.expiry();
        expiry > 0 && expiry <= crate::oauth::unix_time()
    }
    pub(super) fn renewable(&self) -> bool {
        self.storage["refresh_token"].as_str().is_some_and(|s| !s.is_empty())
    }
    pub(super) fn due(&self) -> bool {
        let epoch = crate::oauth::unix_time();
        let expiry = self.expiry();
        (self.refresh_at > 0 && epoch >= self.refresh_at)
            || (expiry > 0
                && expiry <= epoch + 60
                && self.renewable())
    }
    pub(super) fn routes(&self) -> Result<Vec<(String, String)>> {
        self.rules.expand(self.models.clone())
    }
    pub(super) fn attrs(&self) -> Value {
        let mut a = if self.attributes.is_object() {
            self.attributes.clone()
        } else {
            json!({})
        };
        a["path"] = self.save_name().into();
        a
    }
    pub(super) fn meta(&self) -> &Value {
        if self.metadata.is_object() {
            &self.metadata
        } else {
            &self.storage
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_late_answer_keeps_what_was_saved_meanwhile() {
        let before = json!({"access_token":"a","refresh_token":"r","device":"1"});
        let latest = json!({"access_token":"b","refresh_token":"r","device":"2"});
        // Nothing but metadata came back.
        assert_eq!(changes(&before, &before, &latest), latest);
        let after = json!({"access_token":"c","refresh_token":"s","device":"1"});
        assert_eq!(changes(&before, &after, &latest), json!({"access_token":"c","refresh_token":"s","device":"2"}));
        assert_eq!(changes(&Value::Null, &Value::Null, &json!({"x":1})), json!({"x":1}));
    }
}
