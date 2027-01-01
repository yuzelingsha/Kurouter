//! Service credentials have their own encrypted slot. Restoring a routing
//! configuration must never bring back a revoked client or replace the admin.
use crate::{
    Store,
    config::{constant_time_equal, random_id},
    stats::{Outcome, RequestRecord},
};
use anyhow::{Context, Result, ensure};
use ring::digest::{SHA256, digest};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    sync::{Arc, Mutex, RwLock},
};

pub mod history;
pub mod hourly;

pub const DEFAULT_KEY_NAME: &str = "默认 API Key";
const POLICY: &[u8] = b"apirouter-service-keys-v1";
const TOTALS: &[u8] = b"apirouter-service-usage-v1";

/// Empty sets leave that dimension unrestricted. Channel identities are the
/// same logical sites used by usage reports, never individual OAuth accounts.
#[derive(Default, Hash, Serialize, Deserialize)]
pub struct ClientScope {
    pub channels: BTreeSet<String>,
    pub models: BTreeSet<String>,
}

impl ClientScope {
    pub fn unrestricted(&self) -> bool {
        self.channels.is_empty() && self.models.is_empty()
    }

    pub(crate) fn allows(&self, provider: &crate::Provider, model: &str) -> bool {
        (self.models.is_empty() || self.models.contains(model))
            && (self.channels.is_empty() || self.channels.contains(&hourly::channel_key(provider)))
    }

    // Reject a stale edit that would silently undo a newer restriction.
    pub fn stamp(&self) -> u64 {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let mut hash = DefaultHasher::new();
        self.hash(&mut hash);
        hash.finish()
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct ClientLabel {
    name: String,
    #[serde(default)]
    note: String,
    #[serde(default)]
    scope: Arc<ClientScope>,
}

impl ClientLabel {
    fn gateway() -> Self {
        Self {
            name: DEFAULT_KEY_NAME.into(),
            ..Default::default()
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Client {
    #[serde(flatten)]
    label: ClientLabel,
    hash: Vec<u8>,
    // Only locally issued or rotated keys. Keep the live authentication
    // policy free of their plaintext, including during ordinary syncs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    sealed_value: Vec<u8>,
    #[serde(default)]
    paused: bool,
    #[serde(default)]
    cpa: bool,
    #[serde(default)]
    missing: bool,
}

#[derive(Clone, Serialize, Deserialize)]
struct Policy {
    admin: String,
    #[serde(default)]
    local: ClientLabel,
    clients: BTreeMap<String, Client>,
    #[serde(default)]
    revoked_cpa: BTreeSet<Vec<u8>>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Usage {
    pub requests: u64,
    pub succeeded: u64,
    pub failed: u64,
    pub cancelled: u64,
    pub input: Option<u64>,
    pub output: Option<u64>,
    #[serde(default)]
    pub cache_read: Option<u64>,
    #[serde(default)]
    pub cache_write: Option<u64>,
    #[serde(default)]
    pub streamed: u64,
    #[serde(default)]
    pub measured: u64,
}
impl Usage {
    pub fn add(&mut self, other: &Self) {
        self.requests += other.requests;
        self.succeeded += other.succeeded;
        self.failed += other.failed;
        self.cancelled += other.cancelled;
        self.streamed += other.streamed;
        self.measured += other.measured;
        for (dst, src) in [
            (&mut self.input, other.input),
            (&mut self.output, other.output),
            (&mut self.cache_read, other.cache_read),
            (&mut self.cache_write, other.cache_write),
        ] {
            if let Some(n) = src {
                *dst = Some(dst.unwrap_or(0).saturating_add(n));
            }
        }
    }
}
#[derive(Serialize)]
pub struct DailyUsage {
    pub date: String,
    pub client: String,
    pub model: String,
    pub usage: Usage,
}
/// Both ledgers group by the local calendar day of the request start.
/// Resolve "today" once so the range cannot move during a midnight query.
#[derive(Clone, Copy)]
pub struct UsageRange {
    first: u64,
    last: u64,
    current_hour: u64,
}

impl UsageRange {
    pub fn recent(days: u64) -> Result<Self> {
        ensure!((1..=366).contains(&days), "查询范围无效");
        let current_hour = (crate::oauth::unix_time() + 8 * 3600) / 3600;
        let last = current_hour / 24;
        Ok(Self { first: last.saturating_sub(days - 1), last, current_hour })
    }

    pub fn dates(start: &str, end: &str) -> Result<Self> {
        let parse = |s: &str| -> Result<u64> {
            let date = time::Date::parse(s, &time::format_description::well_known::Iso8601::DATE)
                .context("日期格式应为年-月-日")?;
            ensure!(date.to_string() == s, "日期格式应为年-月-日");
            // The date already represents UTC+8. Its day number matches
            // (started_at + 8 hours) / 86400, without another time shift.
            u64::try_from(date.midnight().assume_utc().unix_timestamp() / 86400)
                .context("请选择近 366 天内的日期")
        };
        ensure!(!start.is_empty() && !end.is_empty(), "请同时选择开始和结束日期");
        let first = parse(start)?;
        let last = parse(end)?;
        let bounds = Self::recent(366)?;
        ensure!(first <= last, "开始日期不能晚于结束日期");
        ensure!(first >= bounds.first && last <= bounds.last, "请选择近 366 天内的日期，最晚到北京时间今天");
        Ok(Self { first, last, ..bounds })
    }

    pub fn first(self) -> u64 { self.first }
    pub fn last(self) -> u64 { self.last }
    pub fn today(self) -> u64 { self.current_hour / 24 }
    pub fn current_hour(self) -> u64 { self.current_hour }
    pub fn days(self) -> u64 { self.last - self.first + 1 }
}

/// Calendar date of a local day number.
pub fn date_text(day: u64) -> String {
    time::OffsetDateTime::from_unix_timestamp(day.saturating_mul(86400) as i64)
        .map_or_else(|_| "—".into(), |t| t.date().to_string())
}

/// Only manager-issued identifiers can appear in a usage selector.
pub fn is_client_id(id: &str) -> bool {
    id == "local" || (id.len() == 24 && id.bytes().all(|c| c.is_ascii_hexdigit()))
}

/// The daily table and its charts share one snapshot, including revoked keys.
#[derive(Default)]
pub struct UsageReport {
    pub daily: Vec<(String, Usage)>,
    pub total: Usage,
    pub models: Option<BTreeMap<String, Usage>>,
    pub rows: Vec<DailyUsage>,
    pub clients: BTreeSet<String>,
    pub clients_truncated: bool,
}

type Buckets = BTreeMap<(u64, String), BTreeMap<String, Usage>>;
fn day_aad(day: u64, id: &str) -> String {
    format!("apirouter-usage-day-v1/{day}/{id}")
}

#[derive(Serialize)]
pub struct ClientInfo {
    pub id: String,
    pub name: String,
    // Management-only text. MCP usage reports share this type.
    #[serde(skip_serializing)]
    pub note: String,
    #[serde(skip_serializing)]
    pub scope: Arc<ClientScope>,
    #[serde(skip_serializing)]
    pub copyable: bool,
    pub cpa: bool,
    pub paused: bool,
    pub missing: bool,
    pub usage: Usage,
}

#[derive(Default)]
struct Totals {
    usage: BTreeMap<String, Usage>,
    dirty: bool,
    pending: Buckets,
    hourly: hourly::Hours,
    pending_count: usize,
}

/// The only writer is the manager holding the service lock. Inference reads
/// the live policy, independently of route reloads or long-running streams.
pub struct Access {
    source: std::sync::OnceLock<std::path::PathBuf>,
    source_state: Mutex<Option<SourceVersion>>,
    source_gate: Arc<tokio::sync::Semaphore>,
    pending_refresh: Mutex<Option<tokio::sync::watch::Receiver<bool>>>,
    store: Arc<Store>,
    _lock: File,
    policy: RwLock<Policy>,
    writer: Mutex<()>,
    totals: Mutex<Totals>,
    log: history::Log,
    hourly_since: u64,
    cpa_unavailable: std::sync::atomic::AtomicBool,
}

impl Store {
    /// No schema, policy or directory creation when a stdio client probes
    /// a different data directory or the service is not yet initialized.
    pub fn existing_admin_key(directory: &std::path::Path) -> Result<String> {
        let store = Self::open_mode(directory, false)?;
        let db = rusqlite::Connection::open_with_flags(
            crate::config::database(directory),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        let payload = db.query_row(
            "SELECT payload FROM state WHERE slot='service_keys'",
            [],
            |r| r.get::<_, Vec<u8>>(0),
        )?;
        Ok(store.open_payload::<Policy>(payload, POLICY)?.admin)
    }
    fn service_policy(&self) -> Result<Policy> {
        let db = self.connect()?;
        let read = || {
            db.query_row(
                "SELECT payload FROM state WHERE slot='service_keys'",
                [],
                |r| r.get::<_, Vec<u8>>(0),
            )
            .optional()
        };
        let blob = match read()? {
            Some(blob) => blob,
            None => {
                let policy = Policy::new()?;
                db.execute(
                    "INSERT OR IGNORE INTO state VALUES ('service_keys',?1,0)",
                    [self.seal_payload(&policy, POLICY)?],
                )?;
                read()?.context("管理密钥初始化失败")?
            }
        };
        self.open_policy(blob)
    }

    fn open_policy(&self, blob: Vec<u8>) -> Result<Policy> {
        let mut policy: Policy = self.open_payload(blob, POLICY)?;
        // The old format had no editable gateway label. Normalize on read,
        // then persist with the next policy write, never on a page view.
        if policy.local.name.is_empty() {
            policy.local = ClientLabel::gateway();
            // A previous release allowed this new default name on a custom key.
            if policy
                .clients
                .values()
                .any(|c| c.label.name == DEFAULT_KEY_NAME)
            {
                policy.local.name = "默认网关".into();
            }
            policy.rename_legacy_clients()?;
        }
        Ok(policy)
    }

    // A standalone listener has no live manager. Take the saved key's scope
    // at startup, leaving an unrelated --config key independent.
    pub(crate) fn standalone_scope(&self, key: &str) -> Result<Arc<ClientScope>> {
        let blob = self.connect()?.query_row(
            "SELECT payload FROM state WHERE slot='service_keys'",
            [],
            |row| row.get::<_, Vec<u8>>(0),
        ).optional()?;
        let Some(blob) = blob else { return Ok(Default::default()) };
        let policy = self.open_policy(blob)?;
        let hash = digest(&SHA256, key.as_bytes());
        ensure!(
            !policy.revoked_cpa.contains(hash.as_ref())
                && !constant_time_equal(key.as_bytes(), policy.admin.as_bytes()),
            "此密钥不可用于推理"
        );
        if let Some(client) = policy.clients.values().find(|c| constant_time_equal(hash.as_ref(), &c.hash)) {
            ensure!(!client.paused && !client.missing, "此 API Key 已暂停或移除");
            return Ok(client.label.scope.clone());
        }
        if !policy.local.scope.unrestricted() && self.load()?.config.accepts_gateway_key(key)? {
            return Ok(policy.local.scope);
        }
        Ok(Default::default())
    }

    // A background worker receives only an opaque client id. Verify the
    // current policy without exposing a key or creating a new policy.
    fn job_policy(&self, db: &rusqlite::Connection) -> Result<Policy> {
        let blob = db.query_row(
            "SELECT payload FROM state WHERE slot='service_keys'",
            [],
            |r| r.get(0),
        )?;
        self.open_policy(blob)
    }
    pub(crate) fn job_scope(
        &self,
        db: &rusqlite::Connection,
        id: &str,
    ) -> Result<Option<Arc<ClientScope>>> {
        Ok(self.job_policy(db)?.enabled_scope(id).cloned())
    }
    pub(crate) fn job_owner_enabled(
        &self,
        id: &str,
        source: Option<&std::path::Path>,
    ) -> Result<bool> {
        if id == "local" {
            return Ok(true);
        }
        let policy = self.job_policy(&self.connect()?)?;
        let Some(client) = policy.clients.get(id).filter(|c| !c.paused && !c.missing) else {
            return Ok(false);
        };
        // A worker outlives the manager's mirror refresh loop. Compare only
        // the hash for this owner and never persist a second client list.
        if client.cpa
            && let Some(path) = source
        {
            #[cfg(target_os = "linux")]
            if path.extension().is_some_and(|ext| ext == "sock") {
                return Ok(crate::cpa::observe::clients(path)?.contains(&client.hash));
            }
            let version = SourceVersion::read(path)?;
            let clients = crate::cpa::read_client_hashes(path)?;
            ensure!(version == SourceVersion::read(path)?, "同步期间配置已变更");
            return Ok(clients.contains(&client.hash));
        }
        Ok(true)
    }

    pub fn admin_key(&self) -> Result<String> {
        Ok(self.service_policy()?.admin)
    }
}

impl Access {
    pub fn open(store: Arc<Store>) -> Result<Arc<Self>> {
        let lock = store.service_lock()?;
        let policy = store.service_policy()?;
        let payload = store
            .connect()?
            .query_row(
                "SELECT payload FROM state WHERE slot='service_usage'",
                [],
                |r| r.get::<_, Vec<u8>>(0),
            )
            .optional()?;
        let usage = match payload {
            Some(b) => store.open_payload(b, TOTALS)?,
            None => BTreeMap::new(),
        };
        let db = store.connect()?;
        db.execute(
            "INSERT OR IGNORE INTO installation (name,value) VALUES ('usage_hourly_since',?1)",
            [crate::oauth::unix_time().to_string()],
        )?;
        let hourly_since = db.query_row(
            "SELECT value FROM installation WHERE name='usage_hourly_since'",
            [], |row| row.get::<_, String>(0),
        )?.parse::<u64>()?;
        let log = history::Log::open(&store, &db)?;
        Ok(Arc::new(Self {
            hourly_since,
            log,
            store,
            _lock: lock,
            source: Default::default(),
            source_state: Default::default(),
            source_gate: Arc::new(tokio::sync::Semaphore::new(1)),
            pending_refresh: Mutex::new(None),
            policy: RwLock::new(policy),
            writer: Mutex::default(),
            cpa_unavailable: Default::default(),
            totals: Mutex::new(Totals {
                usage,
                ..Default::default()
            }),
        }))
    }
    pub fn admin(&self, key: &str) -> bool {
        constant_time_equal(key.as_bytes(), self.policy.read().unwrap().admin.as_bytes())
    }
    pub(crate) fn valid_default(&self, key: &str) -> bool {
        let policy = self.policy.read().unwrap();
        let hash = digest(&SHA256, key.as_bytes());
        !constant_time_equal(key.as_bytes(), policy.admin.as_bytes())
            && !policy.revoked_cpa.contains(hash.as_ref())
            && policy
                .clients
                .values()
                .all(|c| !constant_time_equal(hash.as_ref(), &c.hash))
    }
    pub fn verify_rpc(&self, body: &[u8], proof: &[u8]) -> bool {
        use ring::hmac;
        let key = hmac::Key::new(
            hmac::HMAC_SHA256,
            self.policy.read().unwrap().admin.as_bytes(),
        );
        hmac::verify(&key, body, proof).is_ok()
    }
    pub(crate) fn identify(&self, key: &str, fresh: bool) -> Option<String> {
        let hash = digest(&SHA256, key.as_bytes());
        self.policy
            .read()
            .unwrap()
            .clients
            .iter()
            .find(|(_, c)| {
                !c.paused
                    && !c.missing
                    && (!c.cpa || (fresh && self.cpa_available()))
                    && constant_time_equal(hash.as_ref(), &c.hash)
            })
            .map(|(id, _)| id.clone())
    }
    pub(crate) fn from_cpa(&self, id: &str) -> bool {
        self.policy
            .read()
            .unwrap()
            .clients
            .get(id)
            .is_some_and(|c| c.cpa)
    }
    pub(crate) fn scope(&self, id: &str) -> Option<Arc<ClientScope>> {
        self.policy.read().unwrap().enabled_scope(id).cloned()
    }
    pub fn clients(&self) -> Vec<ClientInfo> {
        let policy = self.policy.read().unwrap();
        let totals = self.totals.lock().unwrap();
        let info = |id: &str, label: &ClientLabel, client: Option<&Client>| ClientInfo {
            id: id.to_owned(),
            name: label.name.clone(),
            note: label.note.clone(),
            scope: label.scope.clone(),
            copyable: client.is_none_or(|c| {
                if c.cpa {
                    !c.missing && self.source.get().is_some() && self.cpa_available()
                } else {
                    !c.sealed_value.is_empty()
                }
            }),
            cpa: client.is_some_and(|c| c.cpa),
            paused: client.is_some_and(|c| c.paused),
            missing: client.is_some_and(|c| c.missing),
            usage: totals.usage.get(id).cloned().unwrap_or_default(),
        };
        std::iter::once(info("local", &policy.local, None))
            .chain(
                policy
                    .clients
                    .iter()
                    .map(|(id, c)| info(id, &c.label, Some(c))),
            )
            .collect()
    }
    pub fn revoked_usage(&self) -> Usage {
        let policy = self.policy.read().unwrap();
        let mut total = Usage::default();
        for (id, usage) in &self.totals.lock().unwrap().usage {
            if id != "local" && !policy.clients.contains_key(id) {
                total.add(usage)
            }
        }
        total
    }
    fn update(&self, change: impl FnOnce(&mut Policy) -> Result<()>) -> Result<()> {
        self.update_policy(None, change)
    }
    fn update_policy(
        &self,
        new_default: Option<&str>,
        change: impl FnOnce(&mut Policy) -> Result<()>,
    ) -> Result<()> {
        let _guard = self.writer.lock().unwrap();
        let mut policy = self.policy.read().unwrap().clone();
        change(&mut policy)?;
        let mut db = self.store.connect()?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if let Some(value) = new_default {
            // The default is also used by the local CLI. Commit it together
            // with the retired digest, including the routing rollback slot.
            let mut current = self.store.load()?.config;
            ensure!(
                !current.gateway_key.starts_with("env:"),
                "默认 API Key 由环境变量管理，请在原处更改"
            );
            ensure!(
                !current.accepts_gateway_key(value)?,
                "请填写与原值不同的新密钥"
            );
            policy.revoked_cpa.insert(
                digest(&SHA256, current.gateway_key.as_bytes())
                    .as_ref()
                    .to_vec(),
            );
            current.gateway_key = value.to_owned();
            current.validate()?;
            ensure!(
                tx.execute(
                    "UPDATE state SET payload=?1,revision=revision+1 WHERE slot='current'",
                    [self.store.encrypt(&current)?]
                )? == 1,
                "无法更新默认密钥"
            );
            if let Some(payload) = tx
                .query_row("SELECT payload FROM state WHERE slot='previous'", [], |r| {
                    r.get::<_, Vec<u8>>(0)
                })
                .optional()?
            {
                let mut previous = self.store.decrypt(payload)?;
                previous.gateway_key = value.to_owned();
                tx.execute(
                    "UPDATE state SET payload=?1 WHERE slot='previous'",
                    [self.store.encrypt(&previous)?],
                )?;
            }
        }
        let encrypted = self.store.seal_payload(&policy, POLICY)?;
        let changed = tx.execute(
            "UPDATE state SET payload=?1,revision=revision+1 WHERE slot='service_keys'",
            [encrypted],
        )?;
        ensure!(changed == 1, "无法保存访问设置");
        let mut live = self.policy.write().unwrap();
        tx.commit()?;
        *live = policy;
        // Revocation changes admission, never past billing or the final
        // settlement of streams which were already admitted.
        Ok(())
    }
    fn validate_value(&self, name: &str, note: &str, key: &str, check_source: bool) -> Result<()> {
        ensure!(
            (24..=8192).contains(&key.len()) && key.bytes().all(|b| b.is_ascii_graphic()),
            "API Key 须为 24–8192 个可见 ASCII 字符，不能含空格或换行"
        );
        ensure!(
            !key.starts_with("env:"),
            "请填写 API Key 的实际值，不能使用环境变量引用"
        );
        ensure!(
            !name.contains(key) && !note.contains(key),
            "请勿在名称或备注中填写密钥"
        );
        if check_source && let Some(path) = self.source.get() {
            self.refresh_source(path, true)
                .context("暂时无法核对导入的 API Key，请稍后再试")?;
        }
        Ok(())
    }
    fn available_hash(&self, p: &Policy, key: &str) -> Result<Vec<u8>> {
        let hash = digest(&SHA256, key.as_bytes());
        ensure!(
            !constant_time_equal(key.as_bytes(), p.admin.as_bytes())
                && !self.store.load()?.config.accepts_gateway_key(key)?
                && !p.revoked_cpa.contains(hash.as_ref())
                && p.clients
                    .values()
                    .all(|c| !constant_time_equal(hash.as_ref(), &c.hash)),
            "这个 API Key 已使用、已撤销或不可用，请更换密钥值"
        );
        Ok(hash.as_ref().to_vec())
    }
    /// Only the authenticated browser's single-key action calls this.
    /// Never put a secret in ClientInfo, usage reports or the MCP response.
    pub fn client_value(&self, id: &str) -> Result<String> {
        if id == "local" {
            let _guard = self.writer.lock().unwrap();
            let value = self.store.load()?.config.gateway_key;
            ensure!(
                !value.starts_with("env:") && self.valid_default(&value),
                "默认密钥不可复制"
            );
            return Ok(value);
        }
        let client = self
            .policy
            .read()
            .unwrap()
            .clients
            .get(id)
            .cloned()
            .context("找不到这个 API Key")?;
        ensure!(!client.missing, "来源已移除");
        let value: String = if client.cpa {
            let path = self.source.get().context("未配置同步来源")?;
            self.refresh_source(path, true)?;
            self.read_imported_value(path, &client.hash)?
        } else {
            self.store.open_payload(client.sealed_value, &client.hash)?
        };
        // Sync, revocation and value replacement may race with source I/O.
        // Never fall back to a prior copy, including after detaching from CPA.
        let policy = self.policy.read().unwrap();
        let current = policy.clients.get(id).context("找不到这个 API Key")?;
        ensure!(
            current.cpa == client.cpa
                && !current.missing
                && (!current.cpa || self.cpa_available())
                && current.hash == client.hash
                && !policy.revoked_cpa.contains(&current.hash)
                && constant_time_equal(digest(&SHA256, value.as_bytes()).as_ref(), &current.hash)
                && !constant_time_equal(value.as_bytes(), policy.admin.as_bytes()),
            "API Key 已变化，请刷新后重试"
        );
        Ok(value)
    }

    fn read_imported_value(&self, path: &std::path::Path, hash: &[u8]) -> Result<String> {
        #[cfg(target_os = "linux")]
        if path.extension().is_some_and(|ext| ext == "sock") {
            return crate::cpa::observe::client_value(path, hash);
        }
        let before = SourceVersion::read(path)?;
        let value = crate::cpa::read_client_value(path, hash)?;
        ensure!(before == SourceVersion::read(path)?, "读取期间来源发生变化");
        Ok(value)
    }

    pub fn issue(&self, name: &str, note: &str, supplied: &str, scope: ClientScope) -> Result<()> {
        let generated = supplied
            .is_empty()
            .then(|| random_id(32).map(|s| format!("arc_{s}")))
            .transpose()?;
        let key = generated.as_deref().unwrap_or(supplied);
        self.validate_value(name, note, key, generated.is_none())?;
        self.update(|p| {
            let hash = self.available_hash(p, key)?;
            ensure!(
                p.clients.values().filter(|c| !c.missing).count() < 128,
                "最多可用 128 个 API Key"
            );
            let label = p.client_label(None, name, note, scope)?;
            p.clients.insert(
                random_id(12)?,
                Client {
                    label,
                    sealed_value: self.store.seal_payload(&key, &hash)?,
                    hash,
                    cpa: false,
                    missing: false,
                    paused: false,
                },
            );
            Ok(())
        })
    }
    pub fn edit_client(
        &self,
        id: &str,
        name: &str,
        note: &str,
        value: &str,
        scope: ClientScope,
        previous_scope: u64,
    ) -> Result<()> {
        let replacement = (!value.is_empty()).then_some(value);
        if let Some(key) = replacement {
            self.validate_value(name, note, key, true)?;
        }
        self.update_policy(replacement.filter(|_| id == "local"), |p| {
            let prior = if id == "local" {
                &p.local
            } else {
                &p.clients.get(id).context("找不到这个 API Key")?.label
            };
            ensure!(prior.scope.stamp() == previous_scope, "可用范围已变更，请刷新后再编辑");
            let label = p.client_label(Some(id), name, note, scope)?;
            let hash = replacement
                .map(|key| self.available_hash(p, key))
                .transpose()?;
            if id == "local" {
                p.local = label;
            } else {
                let client = p.clients.get_mut(id).context("找不到这个 API Key")?;
                client.label = label;
                if let Some(hash) = hash {
                    ensure!(!client.missing, "来源已移除，请新建 API Key");
                    // Preserve billing and suspension. A retired imported value
                    // must not reappear as a new key during the next mirror.
                    client.sealed_value = self.store.seal_payload(&value, &hash)?;
                    p.revoked_cpa
                        .insert(std::mem::replace(&mut client.hash, hash));
                    client.cpa = false;
                }
            }
            Ok(())
        })
    }
    pub fn set_paused(&self, id: &str, paused: bool) -> Result<()> {
        self.update(|p| {
            p.clients.get_mut(id).context("找不到这个 API Key")?.paused = paused;
            Ok(())
        })
    }
    pub fn revoke(&self, id: &str) -> Result<()> {
        self.update(|p| {
            let removed = p.clients.remove(id).context("API Key 已撤销或不存在")?;
            // A locally issued key may have been copied into an external
            // client list. Explicit revocation always wins over later imports.
            p.revoked_cpa.insert(removed.hash);
            Ok(())
        })
    }
    fn usage_delta(r: &RequestRecord) -> (u64, &str, Usage) {
        let known = r.known_usage();
        let delta = Usage {
            requests: 1,
            succeeded: (r.outcome == Outcome::Success) as u64,
            failed: matches!(r.outcome, Outcome::Failed | Outcome::Interrupted) as u64,
            cancelled: matches!(r.outcome, Outcome::Cancelled | Outcome::Stopped) as u64,
            input: known.input,
            output: known.output,
            cache_read: known.cache_read,
            cache_write: known.cache_write,
            streamed: (r.stream == Some(true)) as u64,
            measured: (r.usage.input.is_some() && r.usage.output.is_some()) as u64,
        };
        let day = (r.started_at + 8 * 3600) / 86400;
        let model = if r.local_estimate {
            "（本地计数）"
        } else {
            r.model.as_deref().unwrap_or("（未匹配）")
        };
        (day, model, delta)
    }
    pub(crate) fn record(&self, id: &str, r: &RequestRecord, channel: Option<&str>) {
        let (day, model, delta) = Self::usage_delta(r);
        let mut totals = self.totals.lock().unwrap();
        totals.usage.entry(id.into()).or_default().add(&delta);
        totals
            .pending
            .entry((day, id.to_owned()))
            .or_default()
            .entry(model.into())
            .or_default()
            .add(&delta);
        self.add_hour(&mut totals.hourly, r, channel);
        totals.pending_count += 1;
        totals.dirty = true;
    }

    pub(crate) fn ledger_full(&self) -> bool {
        self.totals.lock().unwrap().pending_count >= 4096
    }

    pub(crate) fn job_client_source(&self) -> Option<std::path::PathBuf> {
        self.source.get().cloned()
    }

    // A failed mirror read is not evidence of revocation. The producer
    // verifies the source independently before it may spend another round.
    pub(crate) fn job_allowed(&self, id: &str) -> bool {
        self.scope(id).is_some()
    }

    fn write_daily(&self, tx: &rusqlite::Transaction<'_>, delta: &Buckets) -> Result<()> {
        for ((day, id), models) in delta {
            let key = day_aad(*day, id);
            let prior = tx
                .query_row(
                    "SELECT payload FROM usage_daily WHERE day=?1 AND client=?2",
                    params![day, id],
                    |r| r.get::<_, Vec<u8>>(0),
                )
                .optional()?;
            let mut merged: BTreeMap<String, Usage> = match prior {
                Some(b) => self.store.open_payload(b, key.as_bytes())?,
                None => BTreeMap::new(),
            };
            for (model, u) in models {
                merged.entry(model.clone()).or_default().add(u);
            }
            let payload = self.store.seal_payload(&merged, key.as_bytes())?;
            tx.execute("INSERT INTO usage_daily VALUES (?1,?2,?3) ON CONFLICT(day,client) DO UPDATE SET payload=excluded.payload",params![day,id,payload])?;
        }
        Ok(())
    }

    // Only the live manager writes the ledger. Claim a terminal receipt,
    // merge the durable total, daily and hourly buckets, and acknowledge the receipt
    // in ONE transaction. The regular unflushed in-memory batch is separate.
    pub(crate) fn settle_job(&self, job: &str, r: &RequestRecord, expires: u64) -> Result<bool> {
        let id = r.client_id.as_deref().context("Missing job owner")?;
        let (day, model, delta) = Self::usage_delta(r);
        let _guard = self.writer.lock().unwrap();
        let mut db = self.store.connect()?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if tx.execute(
            "UPDATE response_jobs SET phase=3, meter=NULL, expires=?2 WHERE id=?1 AND phase=2",
            params![job, expires],
        )? != 1
        {
            return Ok(false);
        }
        let prior = tx
            .query_row(
                "SELECT payload FROM state WHERE slot='service_usage'",
                [],
                |r| r.get::<_, Vec<u8>>(0),
            )
            .optional()?;
        let mut saved: BTreeMap<String, Usage> = match prior {
            Some(v) => self.store.open_payload(v, TOTALS)?,
            None => BTreeMap::new(),
        };
        saved.entry(id.to_owned()).or_default().add(&delta);
        let payload = self.store.seal_payload(&saved, TOTALS)?;
        tx.execute("INSERT INTO state VALUES ('service_usage',?1,1) ON CONFLICT(slot) DO UPDATE SET payload=excluded.payload,revision=state.revision+1",params![payload])?;
        let batch = BTreeMap::from([(
            (day, id.to_owned()),
            BTreeMap::from([(model.to_owned(), delta.clone())]),
        )]);
        self.write_daily(&tx, &batch)?;
        // The durable worker is pinned to an official ChatGPT Responses
        // provider. A job cancelled before an attempt stays unassigned.
        let mut hours = hourly::Hours::new();
        self.add_hour(&mut hours, r, Some(hourly::CHATGPT));
        self.write_hours(&tx, &hours)?;
        tx.commit()?;
        self.totals
            .lock()
            .unwrap()
            .usage
            .entry(id.to_owned())
            .or_default()
            .add(&delta);
        Ok(true)
    }

    pub fn flush(&self) -> Result<()> {
        let _guard = self.writer.lock().unwrap();
        let log = self.log.take();
        let (usage, delta, hours, n) = {
            let mut totals = self.totals.lock().unwrap();
            if !totals.dirty && log.is_empty() {
                return Ok(());
            }
            totals.dirty = false;
            // Keep counting the in-flight batch for admission backpressure.
            (
                totals.usage.clone(),
                std::mem::take(&mut totals.pending),
                std::mem::take(&mut totals.hourly),
                totals.pending_count,
            )
        };
        let result = (|| -> Result<()> {
            let mut conn = self.store.connect()?;
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let payload = self.store.seal_payload(&usage, TOTALS)?;
            tx.execute("INSERT INTO state VALUES ('service_usage',?1,1) ON CONFLICT(slot) DO UPDATE SET payload=excluded.payload,revision=state.revision+1",params![payload])?;
            self.write_daily(&tx, &delta)?;
            self.write_hours(&tx, &hours)?;
            self.log.write(&self.store, &tx, &log)?;
            tx.commit()?;
            Ok(())
        })();
        let mut totals = self.totals.lock().unwrap();
        if result.is_ok() {
            totals.pending_count = totals.pending_count.saturating_sub(n);
        } else {
            self.log.restore(log);
            hourly::restore(&mut totals.hourly, hours);
            for (k, models) in delta {
                let dst = totals.pending.entry(k).or_default();
                for (model, u) in models {
                    dst.entry(model).or_default().add(&u);
                }
            }
            totals.dirty = true;
        }
        result
    }

    pub fn ledger(&self, days: u64, offset: usize, limit: usize) -> Result<Vec<DailyUsage>> {
        self.ledger_rows(UsageRange::recent(days)?, offset, limit, None, None, None)
    }

    pub fn ledger_for(
        &self,
        range: UsageRange,
        model: Option<&str>,
        client: Option<&str>,
        limit: usize,
    ) -> Result<Vec<DailyUsage>> {
        self.ledger_rows(range, 0, limit, None, model, client)
    }

    /// Without a detail page the overview uses the most recent committed
    /// checkpoint. Opening it does not force the gateway to write to disk.
    pub fn usage_report(
        &self,
        days: u64,
        offset: Option<usize>,
        model: Option<&str>,
    ) -> Result<UsageReport> {
        self.usage_report_in(UsageRange::recent(days)?, offset, model)
    }

    pub fn usage_report_in(
        &self,
        range: UsageRange,
        offset: Option<usize>,
        model: Option<&str>,
    ) -> Result<UsageReport> {
        self.usage_report_for(range, offset, model, None)
    }

    pub fn usage_report_for(
        &self,
        range: UsageRange,
        offset: Option<usize>,
        model: Option<&str>,
        client: Option<&str>,
    ) -> Result<UsageReport> {
        let mut report = UsageReport::default();
        if offset.is_none() {
            report.models = Some(BTreeMap::new());
        }
        let rows = self.ledger_rows(
            range,
            offset.unwrap_or(0),
            if offset.is_some() { 51 } else { 0 },
            Some(&mut report),
            model,
            client,
        )?;
        report.rows = rows;
        Ok(report)
    }

    fn ledger_rows(
        &self,
        range: UsageRange,
        offset: usize,
        limit: usize,
        report: Option<&mut UsageReport>,
        selected: Option<&str>,
        selected_client: Option<&str>,
    ) -> Result<Vec<DailyUsage>> {
        ensure!(selected_client.is_none_or(is_client_id), "无效的 API Key 编号");
        ensure!(
            limit <= 10001 && offset <= 1000000,
            "查询范围无效"
        );
        if report.is_none() || limit > 0 {
            self.flush()?;
        }
        let db = self.store.connect()?;
        self.store.read_daily(&db, range, offset, limit, report, selected, selected_client)
    }
}

impl Store {
    fn read_daily(
        &self,
        db: &rusqlite::Connection,
        range: UsageRange,
        offset: usize,
        limit: usize,
        mut report: Option<&mut UsageReport>,
        selected: Option<&str>,
        selected_client: Option<&str>,
    ) -> Result<Vec<DailyUsage>> {
        let first = range.first;
        let last = range.last;
        let date_of = |day: u64| -> Result<String> {
            Ok(
                time::OffsetDateTime::from_unix_timestamp((day * 86400) as i64)?
                    .date()
                    .to_string(),
            )
        };
        if let Some(chart) = report.as_deref_mut() {
            for day in first..=last {
                chart.daily.push((date_of(day)?, Usage::default()));
            }
        }
        let mut q = db.prepare(
            "SELECT day,client,payload FROM usage_daily WHERE day BETWEEN ?1 AND ?2 ORDER BY day DESC,client",
        )?;
        let mut result = Vec::new();
        let mut skip = offset;
        let mut rows = q.query([first, last])?;
        let mut export_date = None;
        while let Some(row) = rows.next()? {
            let day = row.get::<_, u64>(0)?;
            let client = row.get_ref(1)?.as_str()?;
            // The selector spans all days, independently of the model and page.
            // Do not infer revoked clients from the in-memory request list.
            if let Some(chart) = report.as_deref_mut()
                && is_client_id(client) && !chart.clients.contains(client)
            {
                if chart.clients.len() < 1024 || selected_client == Some(client) {
                    chart.clients.insert(client.to_owned());
                } else {
                    chart.clients_truncated = true;
                }
            }
            if selected_client.is_some_and(|id| id != client) {
                continue;
            }
            // A key filter still needs all selector IDs, but only the matching
            // encrypted blobs have to cross the SQLite/Rust boundary.
            let models: BTreeMap<String, Usage> = self
                .open_payload(row.get(2)?, day_aad(day, client).as_bytes())?;
            for (model, usage) in models {
                // Filter the saved alias before totals and pagination, including CSV.
                if selected.is_some_and(|name| name != model) {
                    continue;
                }
                if let Some(chart) = report.as_deref_mut() {
                    chart.daily[(day - first) as usize].1.add(&usage);
                    chart.total.add(&usage);
                    // If the number of distinct historical labels is excessive,
                    // show the exact daily series instead of a partial ranking.
                    if let Some(groups) = &mut chart.models {
                        if let Some(total) = groups.get_mut(&model) {
                            total.add(&usage);
                        } else if groups.len() < 1024 {
                            groups.insert(model.clone(), usage.clone());
                        } else {
                            chart.models = None;
                        }
                    }
                    if result.len() >= limit {
                        continue;
                    }
                }
                if skip != 0 {
                    skip -= 1;
                    continue;
                }
                let date = match report.as_deref() {
                    Some(chart) => chart.daily[(day - first) as usize].0.clone(),
                    None => match &export_date {
                        Some((cached_day, date)) if *cached_day == day => String::clone(date),
                        _ => {
                            let date = date_of(day)?;
                            export_date = Some((day, date.clone()));
                            date
                        }
                    },
                };
                result.push(DailyUsage {
                    date,
                    client: client.to_owned(),
                    model,
                    usage,
                });
                if report.is_none() && result.len() >= limit {
                    return Ok(result);
                }
            }
        }
        Ok(result)
    }
}

impl Policy {
    fn new() -> Result<Self> {
        Ok(Self {
            admin: format!("arm_{}", random_id(32)?),
            local: ClientLabel::gateway(),
            clients: BTreeMap::new(),
            revoked_cpa: BTreeSet::new(),
        })
    }

    fn enabled_scope(&self, id: &str) -> Option<&Arc<ClientScope>> {
        if id == "local" {
            return Some(&self.local.scope);
        }
        self.clients.get(id).filter(|c| !c.paused && !c.missing).map(|c| &c.label.scope)
    }

    fn name_available(&self, except: Option<&str>, name: &str) -> bool {
        (except == Some("local") || (name != self.local.name && name != DEFAULT_KEY_NAME))
            && self
                .clients
                .iter()
                .all(|(id, c)| except == Some(id.as_str()) || name != c.label.name)
    }

    fn client_label(&self, id: Option<&str>, name: &str, note: &str, scope: ClientScope) -> Result<ClientLabel> {
        ensure!(scope.channels.len() <= 128 && scope.models.len() <= 1024, "最多可指定 128 个渠道和 1024 个模型");
        let name = name.trim();
        let note = note.trim().replace("\r\n", "\n");
        ensure!(
            !name.is_empty() && name.chars().count() <= 64 && !name.chars().any(char::is_control),
            "请填写不超过 64 个字符的 API Key 名称"
        );
        ensure!(
            note.chars().count() <= 256 && !note.chars().any(|c| c.is_control() && c != '\n'),
            "请填写不超过 256 个字符的备注，或留空"
        );
        ensure!(
            self.name_available(id, name),
            "这个 API Key 名称已被使用或保留"
        );
        Ok(ClientLabel {
            name: name.to_owned(),
            note,
            scope: Arc::new(scope),
        })
    }

    fn next_client_name(&self) -> Result<String> {
        // Includes paused, missing and default clients.
        (1..=self.clients.len() + 2)
            .map(|i| format!("API Key {i:02}"))
            .find(|name| self.name_available(None, name))
            .context("无法分配 API Key 名称")
    }

    fn rename_legacy_clients(&mut self) -> Result<()> {
        let mut collisions = Vec::new();
        let mut used: BTreeSet<_> = self
            .clients
            .values()
            .map(|c| c.label.name.clone())
            .collect();
        used.insert(self.local.name.clone());
        for (id, c) in self.clients.iter_mut().filter(|(_, c)| c.cpa) {
            let Some(suffix) = c.label.name.strip_prefix("CPA ") else {
                continue;
            };
            let Ok(i) = suffix.parse::<usize>() else {
                continue;
            };
            if !(1..=641).contains(&i) || suffix != format!("{i:02}") {
                continue;
            }
            let name = format!("API Key {suffix}");
            if used.insert(name.clone()) {
                c.label.name = name;
            } else {
                collisions.push(id.clone());
            }
        }
        for id in collisions {
            let name = self.next_client_name()?;
            self.clients.get_mut(&id).unwrap().label.name = name;
        }
        Ok(())
    }
}

// CPA access.api-keys are downstream credentials, never upstream or admin keys.
// Only their digests are mirrored. A manual revocation wins over later sync.
impl Policy {
    fn merge_cpa(
        &mut self,
        hashes: &BTreeSet<Vec<u8>>,
        default: &str,
        mirror: bool,
    ) -> Result<usize> {
        let before = self.clients.len();
        let mut restored = 0;
        for c in self.clients.values_mut().filter(|c| c.cpa) {
            if hashes.contains(&c.hash) {
                restored += usize::from(c.missing);
                c.missing = false;
            } else if mirror {
                c.missing = true;
            }
        }
        ensure!(
            self.clients.values().filter(|c| c.missing).count() <= 512,
            "请先清理已从来源移除的 API Key"
        );
        let admin = digest(&SHA256, self.admin.as_bytes());
        let local = digest(&SHA256, default.as_bytes());
        for hash in hashes {
            ensure!(
                hash.as_slice() != admin.as_ref() && hash.as_slice() != local.as_ref(),
                "导入的 API Key 与管理密钥或默认 API Key 冲突"
            );
            if self.revoked_cpa.contains(hash) {
                continue;
            }
            if let Some(found) = self.clients.values().find(|c| &c.hash == hash) {
                ensure!(found.cpa, "导入的 API Key 与本机创建的 API Key 重复");
                continue;
            }
            ensure!(
                self.clients.values().filter(|c| !c.missing).count() < 128,
                "导入后 API Key 将超过 128 个"
            );
            let name = self.next_client_name()?;
            self.clients.insert(
                random_id(12)?,
                Client {
                    label: ClientLabel { name, ..Default::default() },
                    hash: hash.clone(),
                    sealed_value: Vec::new(),
                    cpa: true,
                    missing: false,
                    paused: false,
                },
            );
        }
        ensure!(
            self.clients.values().filter(|c| !c.missing).count() <= 128,
            "导入后 API Key 将超过 128 个"
        );
        Ok(self.clients.len() + restored - before)
    }
}

impl Store {
    pub(crate) fn import_cpa_clients(
        &self,
        tx: &rusqlite::Transaction<'_>,
        hashes: &BTreeSet<Vec<u8>>,
        default: &str,
        apply: bool,
    ) -> Result<usize> {
        if hashes.is_empty() {
            return Ok(0);
        }
        let old = tx
            .query_row(
                "SELECT payload FROM state WHERE slot='service_keys'",
                [],
                |r| r.get::<_, Vec<u8>>(0),
            )
            .optional()?;
        let mut policy = match old {
            Some(b) => self.open_policy(b)?,
            None => Policy::new()?,
        };
        let added = policy.merge_cpa(hashes, default, false)?;
        if added > 0 && apply {
            tx.execute("INSERT INTO state VALUES('service_keys',?1,1) ON CONFLICT(slot) DO UPDATE SET payload=excluded.payload,revision=state.revision+1",[self.seal_payload(&policy,POLICY)?])?;
        }
        Ok(added)
    }
}

#[derive(PartialEq, Eq)]
struct SourceVersion {
    modified: std::time::SystemTime,
    len: u64,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
}
impl SourceVersion {
    fn read(path: &std::path::Path) -> Result<Self> {
        let meta = path.symlink_metadata()?;
        ensure!(meta.is_file(), "需要常规 CPA 配置文件");
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Ok(Self {
            modified: meta.modified()?,
            len: meta.len(),
            #[cfg(unix)]
            identity: (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec()),
        })
    }
}
impl Access {
    pub fn cpa_available(&self) -> bool {
        !self
            .cpa_unavailable
            .load(std::sync::atomic::Ordering::Acquire)
    }
    pub fn sync_cpa(&self, path: &std::path::Path) -> Result<()> {
        let fixed = self.source.get_or_init(|| path.to_owned());
        ensure!(fixed == path, "API Key 同步路径发生变化");
        self.refresh_source(path, true)
    }
    // A configuration replacement must take effect on the first new request.
    // The periodic reload also handles filesystems with coarse timestamps.
    pub(crate) async fn refresh_clients(self: &Arc<Self>) -> Result<()> {
        if self.source.get().is_none() {
            return Ok(());
        }
        // Batch only callers waiting for a read to START. A request arriving
        // after that point must observe any intervening key revocation.
        let mut reply = {
            let mut pending = self.pending_refresh.lock().unwrap();
            if let Some(rx) = pending.as_ref().filter(|rx| rx.has_changed().is_ok()) {
                rx.clone()
            } else {
                let (tx, rx) = tokio::sync::watch::channel(false);
                *pending = Some(rx.clone());
                let this = self.clone();
                tokio::spawn(async move {
                    let Ok(slot) = this.source_gate.clone().acquire_owned().await else { return };
                    let _ = tokio::task::spawn_blocking(move || {
                        let _slot = slot;
                        this.pending_refresh.lock().unwrap().take();
                        let ok = this.refresh_source(this.source.get().unwrap(), false).is_ok();
                        let _ = tx.send(ok);
                    }).await;
                });
                rx
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(2), reply.changed()).await??;
        ensure!(*reply.borrow(), "API Key 同步来源暂不可用");
        Ok(())
    }
    fn refresh_source(&self, path: &std::path::Path, force: bool) -> Result<()> {
        let mut last = self.source_state.lock().unwrap();
        let r = (|| -> Result<()> {
            #[cfg(target_os = "linux")]
            if path.extension().is_some_and(|ext| ext == "sock") {
                let hashes = crate::cpa::observe::clients(path)?;
                return self.replace_mirror(&hashes);
            }
            let version = SourceVersion::read(path).inspect_err(|_| *last = None)?;
            if !force && last.as_ref() == Some(&version) {
                ensure!(self.cpa_available(), "API Key 同步来源暂不可用");
                return Ok(());
            }
            // Cache invalid versions too. The periodic forced read still
            // retries transient failures and coarse filesystem timestamps.
            *last = Some(version);
            let hashes = crate::cpa::read_client_hashes(path)?;
            ensure!(
                last.as_ref() == Some(&SourceVersion::read(path)?),
                "同步期间配置已变更"
            );
            self.replace_mirror(&hashes)
        })();
        self.cpa_unavailable
            .store(r.is_err(), std::sync::atomic::Ordering::Release);
        r
    }

    fn replace_mirror(&self, hashes: &BTreeSet<Vec<u8>>) -> Result<()> {
        let changed = {
            let p = self.policy.read().unwrap();
            ensure!(
                !p.clients
                    .values()
                    .any(|c| !c.cpa && hashes.contains(&c.hash)),
                "导入的 API Key 与本机创建的 API Key 重复"
            );
            p.clients
                .values()
                .any(|c| c.cpa && c.missing == hashes.contains(&c.hash))
                || hashes
                    .iter()
                    .any(|h| !p.revoked_cpa.contains(h) && p.clients.values().all(|c| &c.hash != h))
        };
        let default = crate::config::resolve_secret(&self.store.load()?.config.gateway_key)?;
        let fingerprint = digest(&SHA256, default.as_bytes());
        ensure!(
            self.valid_default(&default) && !hashes.contains(fingerprint.as_ref()),
            "同步的 API Key 与默认 API Key 冲突"
        );
        if changed {
            self.update(|p| p.merge_cpa(hashes, &default, true).map(|_| ()))?;
        }
        Ok(())
    }
}
