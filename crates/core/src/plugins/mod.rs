//! Trusted CPA executor host. Authorization records are per account,
//! encrypted separately from the portable configuration and exported routes.
mod adapter;
mod channels;
mod check;
mod execute;
mod features;
pub use features::{Action, Entry, Field, STATUS, Site, Tone};
use features::{Extra, Features, Readings};
pub use adapter::worker as adapter_worker;
pub use channels::{
    ChannelInfo, ChannelRole, ChannelRuntime, Kind as ChannelKind, Spec as ChannelSpec,
    PACKAGE, validate_channels,
};
pub use check::{CheckOptions, Save};
use check::Check;
mod http;
mod login;
pub use login::PluginLogin;
#[cfg_attr(local_plugins, path = "../../../../plugins/mod.rs")]
#[cfg_attr(not(local_plugins), path = "plain.rs")]
pub(crate) mod local;
pub use local::isolate;
/// Whether this is the program as it is published, without support that stays on one machine.
pub const PUBLISHED: bool = cfg!(not(local_plugins));
mod native;
mod pipe;
mod python;
mod worker;
pub use worker::worker as native_worker;
#[cfg(target_os = "linux")]
mod handoff;
mod stream;
mod vault;
#[cfg(target_os = "linux")]
pub use handoff::account_handoff;

use crate::{
    AppConfig, Capabilities, Protocol, Provider, Route, Store, config::random_id, protocol::Request,
};
use anyhow::{Context, Result, ensure};
use axum::http::Response;
use base64::{Engine, engine::general_purpose::STANDARD};
use bytes::Bytes;
use native::{Failure, Native};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    path::PathBuf,
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, Ordering},
    },
};
use stream::Stream;
use tokio::sync::{Semaphore, mpsc};
pub(crate) use vault::{Credential, Merge, Vault};

const PROCESS_VERSION: u64 = 1;
fn check_version(hello: &Value) -> Result<()> {
    ensure!(
        hello["protocol_version"] == PROCESS_VERSION,
        "process 管道协议不兼容，请使用返回 protocol_version = 1 的 SDK"
    );
    ensure!(
        matches!(hello["schema_version"].as_u64(), Some(1..=10)),
        "插件 JSON 版本不兼容，请返回 schema_version 1–10"
    );
    Ok(())
}

const MAX_RPC: usize = 96 * 1024 * 1024;
const MAX_FRAME: usize = crate::sse::MAX_EVENT - 16;
const PLUGIN: &str = "plugin://";
pub(crate) fn is_plugin(p: &Provider) -> bool {
    p.base_url.starts_with(PLUGIN)
}
#[derive(Serialize)]
pub struct Info {
    pub id: String,
    /// Logical service, distinct from the native plugin that owns the account.
    pub channel: String,
    pub models: Vec<String>,
    pub needs_auth: bool,
    pub observation_blocked: bool,
    pub formats: Vec<Protocol>,
    pub accounts: Vec<AccountInfo>,
    pub pending_save: bool,
    /// The plug-in signs accounts in through a browser.
    pub login: bool,
    /// Inputs for adding an account by hand. Empty asks for the whole JSON.
    pub form: Vec<Entry>,
}
#[derive(Serialize)]
pub struct AccountInfo {
    pub id: String,
    pub channel: String,
    pub enabled: bool,
    pub models: usize,
    pub needs_attention: bool,
    pub catalog_pending: bool,
    pub catalog_checked_at: u64,
    pub following: bool,
    pub managed_here: bool,
    pub expires_at: Option<u64>,
    /// Carries its own renewable grant.
    pub renewable: bool,
    /// What the plug-in reports about the account, with its buttons.
    pub fields: Vec<Field>,
}
pub struct Pending {
    id: String,
    data: Vault,
    previous: u64,
    instance: std::sync::Weak<Plugin>,
}

struct Callbacks {
    process: bool,
    check: Option<Check>,
    store: Arc<Store>,
    id: std::sync::OnceLock<String>,
    refresh_models: AtomicBool,
    auth: RwLock<Vault>,
    streams: Mutex<HashMap<String, Arc<Stream>>>,
    unsaved: AtomicBool,
    no_refresh: bool,
    http: http::Http,
}
impl Callbacks {
    fn library_id(&self) -> Option<&str> {
        self.id.get().filter(|_| !self.process).map(String::as_str)
    }
    fn passed(&self, step: &str) {
        if let Some(check) = &self.check {
            (check.report)(step);
        }
    }

    fn slot(&self) -> Result<String> {
        Ok(format!("cpa_auth_{}", self.id.get().context("插件未注册")?))
    }
    fn load(&self) -> Result<()> {
        *self.auth.write().unwrap() =
            crate::cpa::read_slot(&self.store, &self.store.connect()?, &self.slot()?)?;
        Ok(())
    }
    fn persist(&self, auth: &Vault) -> Result<()> {
        crate::cpa::write_slot(&self.store, &self.store.connect()?, &self.slot()?, auth)
    }
    fn rotated(&self, auth: &mut Vault) -> bool {
        auth.revision = auth.revision.saturating_add(1);
        let saved = self.persist(auth).is_ok();
        if let Some(check) = &self.check {
            check.keep(auth);
        }
        self.unsaved.store(!saved, Ordering::Release);
        if !saved {
            tracing::error!("Plugin credential refresh pending persistence");
        }
        saved
    }
    fn finish(&self, id: &str) -> Option<Arc<Stream>> {
        self.http.end(id);
        self.streams.lock().unwrap().remove(id)
    }
    fn receive(&self, method: &[u8], mut body: Value) -> Option<Value> {
        match method {
            b"host.log" => {
                // Some libraries report a cached catalog only in their log.
                // Keep just this flag for the current RPC.
                if local::cached(self.library_id(), &body)
                    && let Some(owner) = body["host_callback_id"].as_str()
                {
                    self.http.fallback(owner);
                }
                Some(json!({}))
            }
            b"host.auth.save" => {
                let name = body["name"].as_str()?.to_owned();
                if !body["json"].is_object() || body["json"].to_string().len() > 128 * 1024 {
                    return None;
                }
                let mut guard = self.auth.write().unwrap();
                // A stale callback must not overwrite a rotation, replacement or disable.
                let old = guard.accounts.iter_mut().find(|c| {
                    !c.disabled
                        && !c.blocked
                        && !c.observing(self.no_refresh)
                        && c.overlay["source_missing"] != true
                        && c.save_name() == name
                })?;
                if old.taken_over
                    && (vault::same_principal(&old.storage, &body["json"]) != Some(true)
                        || body["json"]["refresh_token"]
                            .as_str()
                            .is_none_or(str::is_empty))
                {
                    return None;
                }
                if self.refresh_models.load(Ordering::Relaxed)
                    && old.storage["model_snapshot"] != body["json"]["model_snapshot"]
                {
                    old.catalog_pending = true;
                }
                old.storage = body["json"].take();
                old.generation = old.generation.saturating_add(1);
                old.refresh_at = 0;
                if old.metadata.is_object() {
                    for (key, v) in old.storage.as_object()? {
                        if old.metadata.get(key).is_some() {
                            old.metadata[key] = v.clone()
                        }
                    }
                }
                self.rotated(&mut guard)
                    .then(|| json!({"name":name,"path":name}))
            }
            b"host.auth.list" => {
                let auth = self.auth.read().unwrap();
                let entries:Vec<_>=auth.accounts.iter().map(|c|json!({"name":c.save_name(),"id":c.identity(),"auth_index":c.name,"provider":self.id.get(),"disabled":c.disabled,"status":if c.blocked{"error"}else{"active"}})).collect();
                Some(json!({"files":entries}))
            }
            b"host.auth.get" | b"host.auth.get_runtime" | b"host.auth.models" => {
                let auth = self.auth.read().unwrap();
                let id = body["auth_index"].as_str().unwrap_or_default();
                if method == b"host.auth.models" {
                    let rows:Vec<_>=auth.accounts.iter().filter(|a|id.is_empty()||a.name==id).map(|a|json!({"id":a.name,"auth_index":a.name,"provider":self.id.get(),"models":a.models.iter().map(|m|json!({"id":m})).collect::<Vec<_>>()})).collect();
                    return Some(json!({"credentials":rows}));
                }
                let a = auth
                    .accounts
                    .iter()
                    .find(|a| a.name == id && a.overlay["source_missing"] != true)?;
                if method == b"host.auth.get_runtime" {
                    Some(
                        json!({"auth":{"id":a.identity(),"auth_index":a.name,"provider":self.id.get(),"disabled":a.disabled}}),
                    )
                } else {
                    Some(
                        json!({"auth_index":a.name,"name":a.save_name(),"path":a.save_name(),"json":a.for_plugin(self.no_refresh).storage}),
                    )
                }
            }
            b"host.stream.emit" | b"host.stream.close" => {
                let id = body["stream_id"].as_str()?;
                let end = method == b"host.stream.close";
                let stream = if end {
                    self.finish(id)
                } else {
                    self.streams.lock().unwrap().get(id).cloned()
                };
                let ok = stream.map_or(end, |s| s.emit(&body, end, self.library_id()));
                if !ok && !end {
                    self.finish(id);
                }
                ok.then(|| json!({}))
            }
            _ if method.starts_with(b"host.http.") => self.http.receive(method, &body),
            _ => None,
        }
    }
}
fn failure_event(e: Failure, usage: Option<&Value>) -> Bytes {
    Bytes::from(format!(
        "data: {}\n\n",
        json!({"usage":usage,"error":{"code":e.status,"submitted":e.submitted,"busy":e.busy,"retry_after":e.retry,
            "insufficient_quota":e.quota,"message":e.said,"reason":e.reason}})
    ))
}
struct RefreshBackoff {
    generation: u64,
    until: std::time::Instant,
    forced: bool,
}
type AccountRefresh = Arc<Mutex<Option<RefreshBackoff>>>;
struct Plugin {
    id: String,
    native: Native,
    needs_auth: bool,
    models: Vec<String>,
    slots: Arc<Semaphore>,
    formats: Vec<(Protocol, String)>,
    static_accounts: bool,
    host: Value,
    metadata: Value,
    no_refresh: bool,
    // Edits remain exclusive. Different accounts can refresh independently.
    refresh: RwLock<()>,
    refreshes: Mutex<HashMap<String, AccountRefresh>>,
    features: Features,
    extra: Option<Box<dyn Extra>>,
    readings: RwLock<Readings>,
}
fn private_folder(dir: &std::path::Path) -> Result<()> {
    if let Some(parent) = dir.parent()
        && parent.symlink_metadata().is_ok_and(|m| !m.is_dir())
    {
        anyhow::bail!("插件的数据目录不能经过符号链接");
    }
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir).context("无法建立插件的数据目录")?;
    let meta = dir.symlink_metadata()?;
    ensure!(meta.is_dir(), "插件的数据目录不能是符号链接");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o077 != 0 {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).context("插件的数据目录要设为仅自己可读")?;
        }
    }
    Ok(())
}
fn names(reply: &Value, id: &str) -> Result<Vec<String>> {
    let data = reply["registrations"]
        .as_array()
        .and_then(|r| r.iter().find(|row| row["provider"] == id))
        .unwrap_or(reply);
    ensure!(
        data["Provider"]
            .as_str()
            .is_none_or(|s| s.is_empty() || s == id),
        "插件模型来源不匹配"
    );
    let list = data
        .get("Models")
        .or_else(|| data.get("models"))
        .and_then(Value::as_array)
        .context("插件没有返回模型列表")?;
    ensure!(list.len() <= 256, "插件模型超过 256 个");
    let mut models = BTreeSet::new();
    for item in list {
        let name = item["ID"]
            .as_str()
            .or_else(|| item["id"].as_str())
            .filter(|s| !s.trim().is_empty() && s.len() <= 256 && !s.chars().any(char::is_control))
            .context("插件模型 ID 无效")?;
        models.insert(name.to_owned());
    }
    Ok(models.into_iter().collect())
}

impl Plugin {
    fn channel(&self, account: &Credential) -> &str {
        self.features.channel(&account.storage).unwrap_or(&self.id)
    }

    fn auth_rpc(
        &self,
        method: &'static std::ffi::CStr,
        cred: &Credential,
    ) -> Result<(Value, bool)> {
        let cred = cred.for_plugin(self.no_refresh);
        let scope = self.native.callbacks.http.scope()?;
        let reply=self.native.call(method,json!({"Plugin":self.metadata,"Host":self.host,"AuthID":cred.identity(),"AuthProvider":self.id,
          "StorageJSON":cred.encoded(),"Metadata":cred.meta(),"Attributes":cred.attrs(),"host_callback_id":scope.id}))
        .map_err(|e|e.told("插件授权操作失败"))?;
        Ok((reply, self.native.callbacks.http.used_fallback(&scope.id)))
    }
    fn discover(&self, c: &mut Credential, mut live: Option<&mut u64>) -> Result<()> {
        // A library which derives a canonical ID on refresh must be free to
        // choose the same one during initial parsing.
        let filename = if self.features.own_names { "" } else { c.name.as_str() };
        if let Some(m) = c.overlay.as_object_mut() {
            m.remove("discover_on_use");
        }
        let due_before_parse = c.due();
        let mut rotated = false;
        let parsed=self.native.call(c"auth.parse",json!({"Provider":self.id,"FileName":filename,"Path":filename,"RawJSON":c.for_plugin(self.no_refresh).encoded(),"Host":self.host}))
            .map_err(|e|e.told("插件无法解析授权"))?;
        ensure!(parsed["Handled"] == true, "插件未接受此账号");
        let a = match parsed["Auths"].as_array().filter(|a| !a.is_empty()) {
            Some(arr) => {
                ensure!(arr.len() == 1, "单份授权展开多个子账号，需分别导入");
                &arr[0]
            }
            None => &parsed["Auth"],
        };
        let observing = c.observing(self.no_refresh);
        c.absorb(a, self, observing)?;
        if c.disabled {
            return Ok(());
        }
        // Never rotate an uncommitted grant. Offline imports already have a
        // durable slot, even on the first start. A brand new Web upload does not.
        if !observing && (due_before_parse || c.due()) {
            if let Some(g) = live.as_deref_mut() {
                self.rotate_and_save(c, g)?;
                rotated = true;
            }
        }
        if self.static_accounts {
            c.models = self.models.clone();
            c.catalog_checked_at = crate::oauth::unix_time();
            c.catalog_pending = false;
            c.blocked = false;
            c.routes()?;
            return Ok(());
        }
        self.load_catalog(c)?;
        if c.models.is_empty()
            && !rotated
            && !observing
            && c.storage["model_discovery_failure"] == "auth_rejected"
        {
            if let Some(g) = live {
                self.rotate_and_save(c, g)?;
                self.load_catalog(c)?;
            }
        }
        Ok(())
    }

    fn load_catalog(&self, c: &mut Credential) -> Result<()> {
        let (reply, cached) = self
            .auth_rpc(c"model.for_auth", c)
            .context("插件未能发现账号模型")?;
        ensure!(
            !cached || c.models.is_empty(),
            "上游暂时只返回了缓存，保留已有模型列表"
        );
        let update = &reply["AuthUpdate"];
        if update["StorageJSON"]
            .as_str()
            .is_some_and(|s| !s.is_empty())
            || update["Metadata"].is_object()
            || update["Attributes"].is_object()
        {
            c.absorb(update, self, c.observing(self.no_refresh))?;
        }
        c.models = names(&reply, &self.id)?;
        if !cached {
            c.catalog_checked_at = crate::oauth::unix_time();
        }
        c.blocked = c.models.is_empty();
        c.routes()?;
        c.catalog_pending = cached;
        Ok(())
    }

    // Rotation is irreversible at the upstream. Save the grant immediately,
    // independently of catalog discovery or a later Web/MCP edit transaction.
    fn rotate_and_save(&self, next: &mut Credential, generation: &mut u64) -> Result<()> {
        ensure!(
            !next.observing(self.no_refresh) && next.overlay["source_missing"] != true,
            "此账号不由本机续期"
        );
        let cb = &self.native.callbacks;
        // Once for each check. A grant which is due again at once is a mistake to be seen.
        ensure!(cb.check.as_ref().is_none_or(|c| c.renew.swap(false, Ordering::AcqRel)), "{}", check::RENEW);
        {
            let data = cb.auth.read().unwrap();
            ensure!(
                data.accounts
                    .iter()
                    .any(|a| a.name == next.name && a.generation == *generation),
                "账号已变更"
            );
            ensure!(!cb.unsaved.load(Ordering::Acquire), "上次轮换尚未保存");
        }
        let before = (next.storage.clone(), next.metadata.clone());
        let (response, _) = self.auth_rpc(c"auth.refresh", next)?;
        let update = &response["Auth"];
        ensure!(
            update["StorageJSON"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
                || update["Metadata"].is_object(),
            "插件没有更新授权"
        );
        next.absorb(update, self, false)?;
        let when = vault::timestamp(&response["NextRefreshAfter"]);
        if when > 0 {
            next.refresh_at = when;
        }
        let mut data = cb.auth.write().unwrap();
        let old = data
            .accounts
            .iter_mut()
            // A library may have saved something else meanwhile. As long as the token
            // it holds is the one just used up, only this answer still works.
            .find(|a| {
                a.name == next.name
                    && (a.generation == *generation
                        || before.0["refresh_token"].as_str().is_some_and(|t| !t.is_empty())
                            && a.storage["refresh_token"] == before.0["refresh_token"])
            })
            .context("账号刚刚更新，请重试")?;
        if old.generation != *generation {
            next.storage = vault::changes(&before.0, &next.storage, &old.storage);
            next.metadata = vault::changes(&before.1, &next.metadata, &old.metadata);
        }
        next.generation = next.generation.max(old.generation.saturating_add(1));
        if self.features.refresh_models
            && (old.storage["model_snapshot"] != next.storage["model_snapshot"]
                || old.storage["model_discovery_failure"]
                    != next.storage["model_discovery_failure"])
        {
            next.catalog_pending = true;
        }
        // The as-yet-unpublished enablement, rules and catalog stay private to
        // the edit until their combined route graph has passed validation.
        let mut installed = next.clone();
        installed.rules = old.rules.clone();
        installed.models = old.models.clone();
        installed.blocked = old.blocked;
        installed.disabled = old.disabled;
        if installed.storage.get("disabled").is_some() {
            installed.storage["disabled"] = old.disabled.into();
        }
        *generation = installed.generation;
        *old = installed;
        cb.rotated(&mut data);
        Ok(())
    }
    fn account_lock(&self, name: &str) -> AccountRefresh {
        self.refreshes
            .lock()
            .unwrap()
            .entry(name.to_owned())
            .or_default()
            .clone()
    }
    // No database mutex spans the call into third-party code. Only accept
    // refresh results that still belong to the generation which requested them.
    fn refresh_credential(&self, name: &str, generation: u64, force: bool) -> Result<()> {
        let _editing = self.refresh.read().unwrap();
        let state = self.account_lock(name);
        let mut backoff = state.lock().unwrap();
        let cb = &self.native.callbacks;
        let mut next = cb
            .auth
            .read()
            .unwrap()
            .accounts
            .iter()
            .find(|a| a.name == name && !a.disabled)
            .cloned()
            .context("插件账号已变更")?;
        ensure!(
            !next.observing(self.no_refresh) && next.overlay["source_missing"] != true,
            "此账号不由本机续期"
        );
        if next.generation != generation {
            return Ok(());
        }
        if backoff.as_ref().is_some_and(|b| {
            b.generation == generation
                && std::time::Instant::now() < b.until
                && (!force || b.forced)
        }) {
            ensure!(!force, "插件授权刷新稍后重试");
            return Ok(());
        }
        *backoff = None;
        let defer = |generation, forced| {
            Some(RefreshBackoff {
                generation,
                forced,
                until: std::time::Instant::now() + std::time::Duration::from_secs(30),
            })
        };
        let mut generation = generation;
        if force || next.due() {
            if let Err(e) = self.rotate_and_save(&mut next, &mut generation) {
                *backoff = defer(generation, force);
                return Err(e);
            }
        }
        if !next.catalog_pending {
            return Ok(());
        }
        // The plugin is authoritative for public prefixes and model filters.
        // Failure here leaves the saved credential and previous routes usable.
        if self.load_catalog(&mut next).is_err()
            || (next.models.is_empty()
                && !next.disabled
                && next.storage["model_discovery_failure"] != "auth_rejected")
        {
            *backoff = defer(generation, false);
            tracing::warn!(plugin=%self.id,"Plugin catalog refresh deferred");
            return Ok(());
        }
        let mut auth = cb.auth.write().unwrap();
        if let Some(old) = auth
            .accounts
            .iter_mut()
            .find(|a| a.name == name && a.generation == generation && !a.disabled)
        {
            next.generation = next.generation.max(generation.saturating_add(1));
            *old = next;
            cb.rotated(&mut auth);
        }
        Ok(())
    }
    fn observation_blocked(&self) -> bool {
        self.no_refresh && self.features.exclusive
    }
    fn initialize(&self, follow: bool) -> Result<()> {
        let cb = &self.native.callbacks;
        cb.load()?;
        if follow && self.features.follows {
            for a in &mut cb.auth.write().unwrap().accounts {
                if !a.marker.is_empty() {
                    a.overlay = json!({"source_missing":true});
                }
            }
        }
        *self.readings.write().unwrap() =
            crate::cpa::read_slot(&cb.store, &cb.store.connect()?, &self.readings_slot())?;
        // Initialization must never rotate an account or block startup on a
        // remote provider. Existing catalogs can be served entirely from disk.
        for a in &mut cb.auth.write().unwrap().accounts {
            if !a.disabled
                && (a.auth_id.is_empty() || a.models.is_empty() || (!self.no_refresh && a.observed))
            {
                a.catalog_pending = true;
            }
        }
        Ok(())
    }
}
pub struct Plugins(BTreeMap<String, Arc<Plugin>>, channels::Channels);
impl Plugins {
    pub fn load(store: Arc<Store>, paths: Vec<PathBuf>, no_refresh: bool) -> Result<Self> {
        Self::load_mode(store, paths, no_refresh, false)
    }
    pub fn load_mode(
        store: Arc<Store>,
        paths: Vec<PathBuf>,
        no_refresh: bool,
        follow: bool,
    ) -> Result<Self> {
        Self::load_with(store, paths, no_refresh, follow, None, false, None)
    }
    fn load_with(
        store: Arc<Store>,
        paths: Vec<PathBuf>,
        no_refresh: bool,
        follow: bool,
        spec: Option<&ChannelSpec>,
        probe: bool,
        check: Option<Check>,
    ) -> Result<Self> {
        ensure!(!follow || no_refresh, "Invalid CPA mode");
        ensure!(paths.len() <= 16, "最多可启用 16 个原生插件");
        let process = spec.is_some_and(|s| s.kind == ChannelKind::Process);
        let context = store.cpa_context()?;
        let mut registry = BTreeMap::new();
        let mut seen = HashSet::new();
        for path in paths {
            ensure!(
                path.is_absolute() && path.is_file(),
                "请指定受信任插件的绝对文件路径"
            );
            let path = path.canonicalize()?;
            ensure!(seen.insert(path.clone()), "插件路径重复");
            // A script name must never select a library's private configuration.
            let key = if process {
                None
            } else {
                let stem = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .context("插件文件名无效")?;
                Some(
                    stem.rsplit_once("-v")
                        .filter(|(_, v)| v.starts_with(|c: char| c.is_ascii_digit()))
                        .map_or(stem, |(k, _)| k),
                )
            };
            let independent = local::independent(key, &path);
            let no_refresh = no_refresh && !independent;
            let mut config = key
                .and_then(|k| context.plugins.get(k))
                .cloned()
                .unwrap_or_else(|| json!({"enabled":true}));
            if let Some(values) = spec.and_then(|s| s.config.as_object()) {
                for (k, v) in values {
                    config[k] = v.clone();
                }
            }
            if let Some(spec) = spec.filter(|_| process) {
                // A place for what must survive a restart, such as a device ID.
                let dir = match &check {
                    Some(check) => check.dir.join("data"),
                    None => store.plugin_directory(&spec.id)?,
                };
                private_folder(&dir)?;
                config["data_dir"] = dir.to_str().context("插件目录编码无效")?.into();
            }
            let extra = local::configure(
                key,
                &mut config,
                &local::Start {
                    store: &store,
                    imported: key.is_some_and(|k| context.plugins.contains_key(k)),
                    no_refresh,
                    follow,
                    probe,
                },
            )?;
            // JSON is valid YAML and needs no YAML parser in a standalone process.
            let yaml = if process {
                serde_json::to_string(&config)?
            } else {
                serde_yaml::to_string(&config).map_err(|_| anyhow::anyhow!("插件配置不可用"))?
            };
            let native = Native::load(
                &path,
                Callbacks {
                    process,
                    check: check.clone(),
                    store: store.clone(),
                    id: Default::default(),
                    refresh_models: Default::default(),
                    auth: Default::default(),
                    streams: Default::default(),
                    unsaved: Default::default(),
                    no_refresh,
                    http: http::Http::new(&context.proxy, check.as_ref().is_some_and(|c| !c.online))?,
                },
            )?;
            let mut registration = json!({"schema_version":10,"multi_auth_providers":true,"config_yaml":STANDARD.encode(yaml)});
            if process {
                registration["protocol_version"] = PROCESS_VERSION.into();
            }
            let hello = native.call(c"plugin.register", registration).map_err(|e| {
                if process {
                    anyhow::anyhow!("plugin.register 失败（{}），请检查依赖和 protocol_version 1，用 plugin check --trace 看原因", e.status)
                } else {
                    anyhow::anyhow!("插件注册失败，状态 {}", e.status)
                }
            })?;
            if process {
                check_version(&hello)?;
            }
            let caps = &hello["capabilities"];
            let chat = |field: &str| {
                caps[field]
                    .as_array()
                    .is_none_or(|a| a.is_empty() || a.iter().any(|v| v == "openai"))
            };
            ensure!(
                hello["schema_version"].as_u64().unwrap_or(1) <= 10
                    && caps["executor"] == true
                    && (caps["model_provider"] == true || caps["model_registrar"] == true),
                "插件缺少兼容的 CPA 执行器或模型接口"
            );
            let mut formats = Vec::new();
            if chat("executor_input_formats") && chat("executor_output_formats") {
                formats.push((Protocol::Openai, "openai".to_owned()))
            }
            for (p, name) in [
                (Protocol::Openai, "chat-completions"),
                (Protocol::Claude, "anthropic"),
                (Protocol::Claude, "claude"),
                (Protocol::Responses, "openai-response"),
                (Protocol::Gemini, "gemini"),
            ] {
                if ["executor_input_formats", "executor_output_formats"]
                    .iter()
                    .all(|key| {
                        caps[*key]
                            .as_array()
                            .is_some_and(|a| a.iter().any(|v| v == name))
                    })
                    && !formats.iter().any(|(k, _)| *k == p)
                {
                    formats.push((p, name.into()));
                }
            }
            ensure!(!formats.is_empty(), "插件缺少受支持的输入输出协议");
            native.callbacks.passed("plugin.register 握手和协议能力");
            let identity = native
                .call(c"executor.identifier", json!({}))
                .map_err(|_| {
                    anyhow::anyhow!("executor.identifier 失败，请返回包含 identifier 的对象")
                })?;
            let id = identity["identifier"]
                .as_str()
                .filter(|s| {
                    !s.is_empty()
                        && s.len() <= 96
                        && s.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                })
                .context("插件标识无效")?
                .to_owned();
            ensure!(spec.is_none_or(|s| s.id == id), "插件返回的 ID 与清单不同");
            ensure!(!independent || key == Some(&id), "独立授权的插件标识错误");
            ensure!(!registry.contains_key(&id), "插件标识重复");
            ensure!(
                process || local::standard_name(key, &id),
                "请保留插件的标准文件名，以便正确隔离配置"
            );
            native
                .callbacks
                .passed("executor.identifier 与清单 id 一致");
            let _ = native.callbacks.id.set(id.clone());
            let metadata = hello["metadata"].clone();
            let needs_auth = caps["auth_provider"] == true;
            let static_accounts = needs_auth && caps["executor_model_scope"] == "static";
            let mut features = Features::read(&id, caps)?;
            if !process {
                local::describe(&id, &mut features);
            }
            native.callbacks.refresh_models.store(features.refresh_models, Ordering::Relaxed);
            let host = json!({"ProxyURL":context.proxy,"ForceModelPrefix":context.force,"AuthDir":"","OAuthModelAlias":{},"ExcludedModels":{}});
            let models = if !needs_auth || static_accounts || caps["executor_model_scope"] == "both"
            {
                let method = if caps["model_provider"] == true {
                    c"model.static"
                } else {
                    c"model.register"
                };
                let reply = native
                    .call(
                        method,
                        json!({"Plugin":metadata,"Host":host,"multi_provider_models":true}),
                    )
                    .map_err(|_| {
                        anyhow::anyhow!(
                            "静态模型获取失败，请检查 {} 返回的 Models 数组",
                            method.to_string_lossy()
                        )
                    })?;
                if needs_auth
                    && reply["Models"].is_null()
                    && (!process || reply["models"].is_null())
                    && reply["registrations"].is_null()
                {
                    vec![]
                } else {
                    names(&reply, &id)?
                }
            } else {
                Vec::new()
            };
            let plugin = Plugin {
                id: id.clone(),
                native,
                needs_auth,
                models,
                slots: Arc::new(Semaphore::new(16)),
                formats,
                static_accounts,
                host,
                metadata,
                no_refresh,
                refresh: RwLock::new(()),
                refreshes: Mutex::default(),
                features,
                extra,
                readings: RwLock::default(),
            };
            if needs_auth && !probe {
                plugin.initialize(follow)?
            }
            if check.is_none() {
                plugin.native.reap(0);
            }
            registry.insert(id, Arc::new(plugin));
        }
        Ok(Self(registry, Default::default()))
    }
    // Vault revisions only increase. Any rotation or background update must
    // be visible to the running listener even if the main config is unchanged.
    pub fn revision(&self) -> u64 {
        self.0.values().fold(0u64, |sum, p| {
            sum.wrapping_add(p.native.callbacks.auth.read().unwrap().revision)
        })
    }
    pub fn flush(&self) -> Result<()> {
        for p in self.0.values().chain(self.1.draining.values()) {
            let cb = &p.native.callbacks;
            if cb.unsaved.load(Ordering::Acquire) {
                let auth = cb.auth.read().unwrap();
                cb.persist(&auth)?;
                cb.unsaved.store(false, Ordering::Release);
            }
        }
        Ok(())
    }

    /// Physical plugin inventory, including account-to-site bindings.
    pub fn list(&self) -> Vec<Info> {
        self.describe(false)
    }

    /// Per-site account and model catalog. Never infer the site from optional
    /// model prefixes. Routing, grants and worker lifecycle retain their IDs.
    pub fn catalogs(&self) -> Vec<Info> {
        self.describe(true)
    }

    fn describe(&self, split: bool) -> Vec<Info> {
        let mut result = Vec::new();
        for p in self.0.values() {
            let cb = &p.native.callbacks;
            let auth = cb.auth.read().unwrap();
            let mut groups: BTreeMap<&str, (Vec<AccountInfo>, BTreeSet<String>)> = BTreeMap::new();
            if split && !p.features.sites.is_empty() {
                for site in &p.features.sites {
                    groups.entry(&site.id).or_default();
                }
            } else if auth.accounts.is_empty() || !p.needs_auth {
                groups.insert(&p.id, (Vec::new(), p.models.iter().cloned().collect()));
            }
            for a in &auth.accounts {
                let channel = p.channel(a);
                let (accounts, active) = groups
                    .entry(if split { channel } else { &p.id })
                    .or_default();
                let models = a.routes().unwrap_or_default();
                let count = models.len();
                let unavailable = a.blocked
                    || a.overlay["source_missing"] == true
                    || (a.observing(p.no_refresh) && a.expired());
                if !p.observation_blocked() && !a.disabled && !unavailable {
                    active.extend(models.into_iter().map(|(name, _)| name))
                }
                accounts.push(AccountInfo {
                    id: a.name.clone(),
                    channel: channel.into(),
                    enabled: !a.disabled,
                    models: count,
                    catalog_pending: a.catalog_pending,
                    catalog_checked_at: a.catalog_checked_at,
                    following: !a.taken_over
                        && (a.overlay.get("grant").is_some()
                            || a.overlay["source_missing"] == true),
                    managed_here: !a.observing(p.no_refresh) && a.overlay["source_missing"] != true,
                    expires_at: Some(a.expiry()).filter(|v| *v > 0),
                    renewable: a.renewable(),
                    fields: p.fields(a, &auth.accounts),
                    needs_attention: !p.observation_blocked()
                        && (unavailable || (!a.disabled && count == 0)),
                });
            }
            for (channel, (accounts, active)) in groups {
                result.push(Info {
                    id: p.id.clone(),
                    channel: channel.into(),
                    models: active.into_iter().collect(),
                    needs_auth: p.needs_auth,
                    formats: p.formats.iter().map(|(p, _)| *p).collect(),
                    observation_blocked: p.observation_blocked(),
                    accounts,
                    pending_save: cb.unsaved.load(Ordering::Acquire),
                    form: p.features.form.clone(),
                    login: p.features.login
                        && (p.features.sites.is_empty()
                            || p.features.site(channel).is_some_and(|s| !s.login.is_empty())),
                });
            }
        }
        result
    }

    // Discovery may fail before the first request has a route. Reuse the
    // revision-checked edit path and never let a background job re-enable an
    // account, rotate an observed grant or wake a resting plug-in.
    pub fn recovery_candidates(&self, started: u64) -> Vec<(String, String, u64)> {
        let now = crate::oauth::unix_time();
        let mut result = Vec::new();
        for p in self
            .0
            .values()
            .filter(|p| p.needs_auth && !p.observation_blocked())
        {
            for a in &p.native.callbacks.auth.read().unwrap().accounts {
                if a.disabled
                    || a.overlay["source_missing"] == true
                    || (a.observing(p.no_refresh) && a.expired())
                {
                    continue;
                }
                if a.blocked
                    || a.models.is_empty()
                    || a.catalog_pending
                    // A removed or newly introduced model may never produce
                    // a routable request. Refresh even idle catalogs hourly,
                    // leaving cold workers asleep during startup.
                    || (p.features.refresh_models && now.saturating_sub(started)>=60 &&
                        now.saturating_sub(if a.catalog_checked_at==0 {started} else {a.catalog_checked_at})>=3600)
                    || (!a.observing(p.no_refresh) && a.due())
                {
                    result.push((p.id.clone(), a.name.clone(), a.generation));
                }
            }
        }
        result
    }

    pub fn prepare(
        &self,
        id: &str,
        account: Option<&str>,
        site: Option<&str>,
        supplied: Option<&str>,
        enabled: Option<bool>,
    ) -> Result<Pending> {
        let plugin = self
            .0
            .get(id)
            .filter(|p| p.needs_auth)
            .context("请选择支持认证的插件")?;
        ensure!(
            !plugin.observation_blocked(),
            "并行观察时不使用这个插件"
        );
        let _single = plugin.refresh.write().unwrap();
        let cb = &plugin.native.callbacks;
        let mut data = cb.auth.read().unwrap().clone();
        let mut previous = data.revision;
        if let Some(raw) = supplied {
            ensure!(raw.len() <= 128 * 1024, "授权文件过大");
            let v: Value = serde_json::from_str(raw)
                .ok()
                .filter(Value::is_object)
                .context("请提供单个授权 JSON 对象")?;
            let mut c = Credential::import(v, vec![], Default::default(), false)?;
            ensure!(
                site.is_none_or(|s| s == plugin.channel(&c)),
                "授权不属于这个站点，请在对应渠道添加账号"
            );
            if let Some(name) = account {
                let current = data
                    .accounts
                    .iter()
                    .find(|a| a.name == name)
                    .context("插件账号已变更")?;
                ensure!(
                    plugin.channel(&c) == plugin.channel(current),
                    "账号站点不一致，请在对应渠道添加账号"
                );
                ensure!(
                    current.overlay.get("grant").is_none()
                        && current.overlay["source_missing"] != true,
                    "此账号的授权由原 CPA 管理，不能在观察期间覆盖"
                );
                c.name = current.name.clone();
                c.generation = current.generation;
                c.preserve_source(current)?;
                c.rules = current.rules.clone();
            }
            plugin.discover(&mut c, None)?;
            ensure!(
                !c.disabled && !c.models.is_empty(),
                "账号未启用或没有可用模型"
            );
            if let Some(name) = account {
                ensure!(
                    !data
                        .accounts
                        .iter()
                        .any(|a| a.name != name && !a.auth_id.is_empty() && a.auth_id == c.auth_id),
                    "该插件账号已存在"
                );
                let current = data
                    .accounts
                    .iter_mut()
                    .find(|a| a.name == name)
                    .context("账号已变更")?;
                ensure!(
                    current.auth_id.is_empty() || c.auth_id == current.auth_id,
                    "替换的授权身份不同，请单独添加账号"
                );
                c.preserve_source(current)?;
                c.disabled = current.disabled;
                if c.storage.get("disabled").is_some() {
                    c.storage["disabled"] = current.disabled.into();
                }
                *current = c;
            } else {
                data.add(c)?;
            }
        } else {
            let name = account.context("请选择插件账号")?;
            let a = data
                .accounts
                .iter_mut()
                .find(|a| a.name == name)
                .context("插件账号已变更")?;
            let mut generation = a.generation;
            if let Some(enabled) = enabled {
                ensure!(
                    !enabled || a.overlay["source_missing"] != true,
                    "来源账号已停用或已移除"
                );
                a.disabled = !enabled;
                if a.storage.get("disabled").is_some() {
                    a.storage["disabled"] = a.disabled.into();
                }
                a.generation = a.generation.saturating_add(1);
                if enabled && (a.blocked || a.models.is_empty()) {
                    plugin.discover(a, Some(&mut generation))?;
                }
            } else {
                ensure!(
                    !a.disabled && a.overlay["source_missing"] != true,
                    "账号已停用或来源不可用"
                );
                plugin.discover(a, Some(&mut generation))?;
                ensure!(
                    !a.blocked && !a.models.is_empty(),
                    "插件暂时未发现模型，保留已有目录"
                );
            }
            // Rebase only the edited account. Other accounts may have saved
            // their own grants while discovery was in flight.
            let mut current = cb.auth.read().unwrap().clone();
            let live = current
                .accounts
                .iter_mut()
                .find(|c| c.name == name && c.generation == generation)
                .context("插件账号刚刚变更，请重试")?;
            *live = a.clone();
            previous = current.revision;
            data = current;
        }
        data.revision = previous.saturating_add(1);
        Ok(Pending {
            id: id.into(),
            data,
            previous,
            instance: Arc::downgrade(plugin),
        })
    }

    pub fn commit(&self, pending: Pending, revision: i64) -> Result<()> {
        let p = self.0.get(&pending.id).context("插件未载入")?;
        ensure!(
            pending.instance.ptr_eq(&Arc::downgrade(p)),
            "渠道版本已变化，请刷新"
        );
        let _single = p.refresh.write().unwrap();
        let cb = &p.native.callbacks;
        let mut guard = cb.auth.write().unwrap();
        ensure!(
            guard.revision == pending.previous,
            "插件授权刚刚刷新，请重试"
        );
        let mut db = cb.store.connect()?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let current = tx.query_row("SELECT revision FROM state WHERE slot='current'", [], |r| {
            r.get::<_, i64>(0)
        })?;
        ensure!(current == revision, "配置刚刚变更，请重试");
        crate::cpa::write_slot(&cb.store, &tx, &cb.slot()?, &pending.data)?;
        tx.commit()?;
        *guard = pending.data;
        cb.unsaved.store(false, Ordering::Release);
        Ok(())
    }

    pub(crate) fn attach(&self, config: &mut AppConfig, change: Option<&Pending>) -> Result<()> {
        for p in self.0.values() {
            if p.observation_blocked() {
                continue;
            }
            let auth = p.native.callbacks.auth.read().unwrap();
            let data = change.filter(|v| v.id == p.id).map_or(&*auth, |v| &v.data);
            let mut insert = |name: &str,
                              channel: &str,
                              routes: Vec<(String, String)>,
                              priority: u32|
             -> Result<()> {
                if routes.is_empty() {
                    return Ok(());
                }
                ensure!(
                    config.providers.len() < 128 && config.routes.len() + routes.len() <= 1024,
                    "插件超出网关容量"
                );
                let provider = format!("plugin:{}:{name}", p.id);
                ensure!(
                    !config.providers.iter().any(|v| v.id == provider),
                    "插件标识冲突"
                );
                config.providers.push(Provider {
                    id: provider.clone(),
                    name: channel.to_owned(),
                    protocol: p.formats[0].0,
                    protocols: p.formats.iter().map(|(p, _)| *p).collect(),
                    base_url: format!("{PLUGIN}{}", p.id),
                    api_key: String::new(),
                    enabled: true,
                    bearer_auth: false,
                    oauth_account: None,
                });
                for (index, (public_model, upstream_model)) in routes.into_iter().enumerate() {
                    let id = format!("{provider}:{index}");
                    ensure!(
                        !config.routes.iter().any(|r| r.id == id),
                        "插件路由标识冲突"
                    );
                    let enabled = !config
                        .settings
                        .disabled_plugin_models
                        .contains(&format!("{channel}/{public_model}"));
                    config.routes.push(Route {
                        id,
                        public_model,
                        provider_id: provider.clone(),
                        upstream_model,
                        priority,
                        enabled,
                        capabilities: Capabilities::default(),
                    });
                }
                Ok(())
            };
            if !p.needs_auth {
                insert(
                    "static",
                    &p.id,
                    p.models.iter().map(|m| (m.clone(), m.clone())).collect(),
                    100,
                )?;
            }
            for a in data.accounts.iter().filter(|a| {
                !a.disabled
                    && !a.blocked
                    && a.overlay["source_missing"] != true
                    && !(a.observing(p.no_refresh) && a.expired())
            }) {
                insert(&a.name, p.channel(a), a.routes()?, a.rules.order())?
            }
        }
        Ok(())
    }
}
