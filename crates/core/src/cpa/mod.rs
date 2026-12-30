//! Local CPA migration. Never hand arbitrary file paths, YAML or account
//! payloads to network clients. Only the explicit offline importer can write.
#[cfg(target_os = "linux")]
pub mod observe;
pub(crate) mod rules;
mod source;
use crate::{
    AppConfig, Capabilities, Protocol, Provider, Route, Store,
    config::random_id,
    credentials::{same_account, same_supplier},
    oauth::{AccountKind, types::Account},
    plugins::{Credential, Vault},
};
use anyhow::{Context, Result, ensure};
use rules::Rules;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

#[derive(Default)]
pub struct Options {
    pub path: PathBuf,
    pub auth_dir: Option<PathBuf>,
    pub catalog: Option<PathBuf>,
    pub codex_catalog: Option<PathBuf>,
    pub gateway_port: Option<u16>,
    pub skip_clients: bool,
    pub allow_partial: bool,
    pub update_existing: bool,
}

pub(crate) fn read_client_value(path: &Path, hash: &[u8]) -> Result<String> {
    let cfg = source::config(path)?;
    source::client_values(&cfg, true)?
        .get(hash)
        .map(|v| (*v).to_owned())
        .context("来源中不再有该 API Key")
}

pub(crate) fn read_client_hashes(path: &Path) -> Result<BTreeSet<Vec<u8>>> {
    source::clients(&source::config(path)?, true)
}

#[derive(Default, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub(crate) struct ContextData {
    pub proxy: String,
    pub plugins: BTreeMap<String, Value>,
    pub force: bool,
    pub imported: bool,
    pub expected: BTreeSet<String>,
    pub owners: BTreeMap<String, String>,
    pub excluded: BTreeMap<String, Vec<String>>,
    pub aliases: BTreeMap<String, Vec<rules::Alias>>,
}
const CONTEXT: &str = "cpa_context_v1";
const CODEX_CATALOG: &str = "cpa_codex_catalog_v1";

pub(crate) fn read_slot<T: serde::de::DeserializeOwned + Default>(
    store: &Store,
    db: &rusqlite::Connection,
    slot: &str,
) -> Result<T> {
    let record = db
        .query_row("SELECT payload FROM state WHERE slot=?1", [slot], |r| {
            r.get::<_, Vec<u8>>(0)
        })
        .optional()?;
    match record {
        Some(b) => store.open_payload(b, slot.as_bytes()),
        None => Ok(T::default()),
    }
}
pub(crate) fn write_slot<T: Serialize>(
    store: &Store,
    db: &rusqlite::Connection,
    slot: &str,
    value: &T,
) -> Result<()> {
    let data = store.seal_payload(value, slot.as_bytes())?;
    db.execute("INSERT INTO state VALUES (?1,?2,1) ON CONFLICT(slot) DO UPDATE SET payload=excluded.payload,revision=state.revision+1",params![slot,data])?;
    Ok(())
}
impl Store {
    pub(crate) fn cpa_context(&self) -> Result<ContextData> {
        read_slot(self, &self.connect()?, CONTEXT)
    }
}

/// Only the deliberately supplied public catalog and plugin identifiers are
/// visible outside the importer. Never expose the YAML or credential file paths.
#[derive(Default)]
pub struct Inventory {
    pub imported: bool,
    pub(crate) owners: BTreeMap<String, String>,
    pub(crate) codex: Vec<Value>,
    pub excluded: BTreeMap<String, Vec<String>>,
    pub aliases: Value,
    expected: BTreeSet<String>,
    required: BTreeSet<String>,
}
#[derive(Serialize)]
pub struct Comparison {
    pub expected: usize,
    pub published: Option<usize>,
    pub missing_count: usize,
    pub extra_count: usize,
    pub missing: Vec<String>,
    pub extra: Vec<String>,
    pub unloaded: Vec<String>,
}
impl Store {
    pub fn cpa_inventory(&self) -> Result<Inventory> {
        let ctx = self.cpa_context()?;
        let required = ctx
            .plugins
            .keys()
            .map(|s| s.strip_prefix("cpa-").unwrap_or(s).to_owned())
            .collect();
        let mut codex: Vec<Value> = read_slot(self, &self.connect()?, CODEX_CATALOG)?;
        for row in &mut codex {
            expose_persistent_effort(row);
        }
        Ok(Inventory {
            imported: ctx.imported,
            expected: ctx.expected,
            owners: ctx.owners,
            excluded: ctx.excluded,
            aliases: serde_json::json!(ctx.aliases),
            codex,
            required,
        })
    }
}
// Older catalogs cap the effort list at xhigh while preserving the
// model's own persistent budget and clock. Repair only the published
// list, without manufacturing instructions or changing a stored catalog.
fn expose_persistent_effort(row: &mut Value) {
    let messages = &row["model_messages"];
    let budget = &messages["persistent_turn_budget"];
    if budget["budget_seconds"] != 86400
        || ![
            &budget["instructions"],
            &budget["deadline_template"],
            &messages["persistent_instructions"],
        ]
        .iter()
        .all(|v| v.as_str().is_some_and(|s| !s.trim().is_empty()))
        || !row["experimental_supported_tools"]
            .as_array()
            .is_some_and(|tools| tools.iter().any(|tool| tool == "clock"))
    {
        return;
    }
    if let Some(levels) = row
        .get_mut("supported_reasoning_levels")
        .and_then(Value::as_array_mut)
        && !levels.iter().any(|level| level["effort"] == "persistent")
    {
        levels.push(serde_json::json!({
            "effort": "persistent",
            "description": "Keep working on long-running tasks"
        }));
    }
}

impl Inventory {
    pub fn compare(
        &self,
        models: Option<Vec<String>>,
        plugins: &[crate::plugins::Info],
    ) -> Comparison {
        self.compare_with(models, plugins, None)
    }
    pub fn expected_count(&self) -> usize {
        self.expected.len()
    }
    pub fn compare_with(
        &self,
        models: Option<Vec<String>>,
        plugins: &[crate::plugins::Info],
        live: Option<&BTreeSet<String>>,
    ) -> Comparison {
        let expected = live.unwrap_or(&self.expected);
        let unloaded = self
            .required
            .iter()
            .filter(|s| !plugins.iter().any(|p| p.id == **s))
            .cloned()
            .collect();
        let published = models.as_ref().map(Vec::len);
        let current: BTreeSet<_> = models.unwrap_or_default().into_iter().collect();
        let mut diff = Comparison {
            expected: expected.len(),
            published,
            missing_count: 0,
            extra_count: 0,
            missing: vec![],
            extra: vec![],
            unloaded,
        };
        if published.is_some() && !expected.is_empty() {
            let missing = expected.difference(&current);
            let extra = current.difference(expected);
            diff.missing_count = missing.clone().count();
            diff.extra_count = extra.clone().count();
            diff.missing = missing.take(40).cloned().collect();
            diff.extra = extra.take(40).cloned().collect();
        }
        diff
    }
}
struct Supplier {
    provider: Provider,
    routes: Vec<(String, String)>,
    priority: u32,
    images: BTreeSet<String>,
}

struct Raw {
    marker: Vec<u8>,
    data: Value,
}

#[derive(Default, Serialize)]
pub struct Report {
    pub applied: bool,
    pub revision: i64,
    pub gateway_port: u16,
    pub request_limit_mib: usize,
    pub max_attempts: usize,
    pub catalog_models: usize,
    pub codex_models: usize,
    pub clients_added: usize,
    pub official_added: usize,
    pub official_updated: usize,
    pub plugin_accounts_updated: usize,
    pub suppliers_updated: usize,
    pub suppliers_added: usize,
    pub routes_added: usize,
    pub plugin_accounts_added: BTreeMap<String, usize>,
    pub enabled_plugins: Vec<String>,
    pub disabled: usize,
    pub duplicates: usize,
    pub skipped: usize,
    pub proxy_configured: bool,
    pub warnings: BTreeSet<&'static str>,
}
impl Report {
    fn skip(&mut self, msg: &'static str) {
        self.skipped += 1;
        self.warn(msg)
    }
    fn warn(&mut self, msg: &'static str) {
        self.warnings.insert(msg);
    }
}

struct Batch {
    report: Report,
    clients: BTreeSet<Vec<u8>>,
    accounts: Vec<(Account, Supplier)>,
    api: Vec<Supplier>,
    codex: Option<Vec<Value>>,
    plugins: BTreeMap<String, Vec<Credential>>,
    settings: ContextData,
    attempts: Option<usize>,
    body_limit: Option<usize>,
}

fn catalog(options: &Options) -> Result<BTreeMap<String, BTreeSet<String>>> {
    let mut out = BTreeMap::<String, BTreeSet<String>>::new();
    let Some(path) = &options.catalog else {
        return Ok(out);
    };
    let v: Value = serde_json::from_slice(&source::read(path, 2 * 1024 * 1024)?)
        .ok()
        .context("模型目录需要 /v1/models 的 JSON 返回值")?;
    for row in v["data"]
        .as_array()
        .filter(|v| v.len() <= 4096)
        .context("模型目录缺少 data 列表或条目过多")?
    {
        let owner = row["owned_by"].as_str().unwrap_or("");
        let name = row["id"]
            .as_str()
            .filter(|s| rules::valid_name(s))
            .context("目录中的模型 ID 无效")?;
        out.entry(owner.to_ascii_lowercase())
            .or_default()
            .insert(name.to_owned());
    }
    Ok(out)
}
fn official_models(
    kind: AccountKind,
    rules: &Rules,
    raw: &Value,
    catalog: &BTreeMap<String, BTreeSet<String>>,
    report: &mut Report,
) -> Result<Vec<(String, String)>> {
    let owners = if kind == AccountKind::Chatgpt {
        ["codex", "openai"]
    } else {
        ["antigravity", "google-antigravity"]
    };
    let mut names = BTreeSet::new();
    for v in raw["models"].as_array().into_iter().flatten() {
        if let Some(name) = v.as_str().or_else(|| v["name"].as_str()) {
            names.insert(name.to_owned());
        }
    }
    for name in owners.into_iter().filter_map(|o| catalog.get(o)).flatten() {
        let name = if rules.prefix.is_empty() {
            name.as_str()
        } else if let Some(rest) = name.strip_prefix(&format!("{}/", rules.prefix)) {
            rest
        } else if rules.force {
            continue;
        } else {
            name.as_str()
        };
        let source = rules
            .aliases
            .iter()
            .find(|a| a.alias == name)
            .map(|a| a.name.as_str())
            .unwrap_or(name);
        names.insert(source.to_owned());
    }
    if names.is_empty() {
        report.warn("官方账号未提供目录，使用本地候选模型，实际权限待验证。可通过 --catalog 指定原服务模型列表");
        if kind == AccountKind::Chatgpt {
            names.extend(
                ["gpt-6-chat-thinking", "gpt-6-luna", "gpt-6.1-terra"]
                    .into_iter()
                    .map(String::from),
            );
            if raw["plan_type"]
                .as_str()
                .is_some_and(|v| matches!(v, "pro" | "plus" | "team" | "business" | "go"))
            {
                names.extend(
                    ["gpt-6.2-sol", "gpt-6.3-astra"]
                        .into_iter()
                        .map(String::from),
                );
            }
        } else {
            names.extend(
                crate::oauth::antigravity_model_presets()
                    .into_iter()
                    .map(|m| m.id),
            );
        }
        names.extend(rules.aliases.iter().map(|a| a.name.clone()));
    }
    if kind == AccountKind::Chatgpt && crate::oauth::known_free(raw) {
        names.retain(|m| !m.to_ascii_lowercase().starts_with("gpt-image-"));
    }
    rules.expand(names)
}

impl Batch {
    fn parse(opts: &Options) -> Result<Self> {
        let cfg = source::config(&opts.path)?;
        let mut settings = source::metadata(&cfg)?;
        settings.imported = true;
        let mut report = Report {
            enabled_plugins: settings.plugins.keys().cloned().collect(),
            proxy_configured: !settings.proxy.is_empty(),
            ..Default::default()
        };
        let clients = if opts.skip_clients {
            Default::default()
        } else {
            source::clients(&cfg, false)?
        };
        let api = source::api(&cfg, &settings, &mut report)?;
        let mut accounts = Vec::new();
        let mut plugins = BTreeMap::<String, Vec<Credential>>::new();
        let catalog = catalog(opts)?;
        let codex = opts
            .codex_catalog
            .as_deref()
            .map(source::codex_catalog)
            .transpose()?;
        report.codex_models = codex.as_ref().map_or(0, Vec::len);
        settings.expected = catalog.values().flatten().cloned().collect();
        // Only the explicitly supplied public catalog may name owners to
        // downstream clients. Private account and supplier names stay private.
        for (owner, names) in &catalog {
            if !source::valid_id(owner) {
                continue;
            }
            for name in names {
                settings
                    .owners
                    .entry(name.clone())
                    .or_insert_with(|| owner.clone());
            }
        }
        report.catalog_models = settings.expected.len();
        if opts.catalog.is_some() {
            ensure!(!settings.expected.is_empty(), "模型目录缺少有效模型");
        }
        for (kind, raw) in source::credentials(&cfg, opts)? {
            let value = &raw.data;
            let mut rules = Rules::new(&cfg, &kind, value)?;
            let disabled = value["disabled"] == true;
            if disabled {
                report.disabled += 1
            }
            let official = match kind.as_str() {
                "codex" => Some(AccountKind::Chatgpt),
                "antigravity" => Some(AccountKind::Antigravity),
                _ => None,
            };
            if let Some(official) = official {
                if !source::compatible_proxy(value, &settings)
                    || value["headers"].as_object().is_some_and(|h| !h.is_empty())
                {
                    report.skip("官方授权带有独立代理或请求头");
                    continue;
                }
                let a = match crate::oauth::cpa_account(official, value) {
                    Ok(a) => a,
                    Err(_) => {
                        report.skip("官方授权身份、登录方式、续期凭据或工作区不匹配，需要重新登录");
                        continue;
                    }
                };
                let routes = official_models(official, &rules, value, &catalog, &mut report)?;
                let (protocol, base) = match official {
                    AccountKind::Chatgpt => (Protocol::Responses, crate::oauth::CHATGPT_BASE),
                    AccountKind::Antigravity => (Protocol::Gemini, crate::oauth::ANTIGRAVITY_BASE),
                };
                let provider = Provider {
                    id: random_id(8)?,
                    name: format!("CPA · {}", official.label()),
                    protocol,
                    protocols: vec![],
                    base_url: base.into(),
                    api_key: String::new(),
                    enabled: true,
                    bearer_auth: true,
                    oauth_account: Some(a.id.clone()),
                };
                if routes.is_empty() {
                    report.warn("官方账号经排除后没有模型")
                }
                accounts.push((
                    a,
                    Supplier {
                        provider,
                        routes,
                        images: BTreeSet::new(),
                        priority: rules.order(),
                    },
                ));
            } else {
                let configured = settings
                    .plugins
                    .iter()
                    .find(|(k, _)| k.as_str() == kind || k.strip_prefix("cpa-") == Some(&kind));
                let Some((_, plugin)) = configured else {
                    report.skip("有未启用插件或暂不支持的授权类型");
                    continue;
                };
                if rules.priority.is_none() {
                    rules.priority = plugin["priority"]
                        .as_i64()
                        .map(|p| p.clamp(-1000000, 1000000) as i32);
                }
                let cred = Credential::import(raw.data, raw.marker, rules, disabled)?;
                plugins.entry(kind).or_default().push(cred);
            }
        }
        if !plugins.is_empty() {
            report.warn("插件授权将加密保存，首次用 --plugin 启动时由对应执行器解析并发现模型")
        }
        if cfg["oauth"]["settings"]
            .as_object()
            .is_some_and(|s| !s.is_empty())
        {
            report.warn("未迁移 OAuth 自定义模型元数据")
        }
        let attempts = cfg["routing"]["retry"]
            .get("request-retry")
            .unwrap_or(&cfg["request-retry"])
            .as_u64()
            .map(|v| v.min(7) as usize + 1);
        let body_limit = cfg["server"]["max-request-body-bytes"].as_u64().map(|v| {
            if v == 0 {
                32
            } else {
                v.div_ceil(1024 * 1024).clamp(1, 64) as usize
            }
        });
        Ok(Self {
            report,
            clients,
            accounts,
            api,
            codex,
            plugins,
            settings,
            attempts,
            body_limit,
        })
    }
}

fn add_supplier(
    config: &mut AppConfig,
    mut supplier: Supplier,
    report: &mut Report,
    update: bool,
) -> Result<()> {
    let existing = config.providers.iter_mut().find(|p| {
        if let Some(id) = &supplier.provider.oauth_account {
            p.oauth_account.as_ref() == Some(id)
        } else {
            // Equal credentials in separately named CPA groups may have
            // different aliases, priorities and enablement.
            p.name == supplier.provider.name
                && p.bearer_auth == supplier.provider.bearer_auth
                && same_supplier(p, &supplier.provider)
        }
    });
    let mut add = true;
    if let Some(p) = existing {
        add = false;
        report.duplicates += 1;
        if p.oauth_account.is_some() && !config.settings.independent_catalogs.contains(&p.id) {
            report.warn("已存在的官方账号使用共享目录，保留其模型和设置");
            return Ok(());
        }
        if p.oauth_account.is_none() && p.enabled != supplier.provider.enabled {
            if !update {
                report.warn("重复供应商的启停状态不同，保留现有设置，未合并该项路由");
                return Ok(());
            }
            p.enabled = supplier.provider.enabled;
            report.suppliers_updated += 1;
        }
        supplier.provider.id = p.id.clone();
    }
    let id = &supplier.provider.id;
    if supplier.provider.oauth_account.is_some() {
        config.settings.independent_catalogs.insert(id.clone());
    } else if add {
        report.suppliers_added += 1;
    }
    if !supplier.provider.enabled {
        report.disabled += 1
    }
    for (public_model, upstream_model) in supplier.routes {
        let image = supplier.images.contains(&upstream_model);
        if let Some(r) = config.routes.iter_mut().find(|r| {
            &r.provider_id == id
                && r.upstream_model == upstream_model
                && r.public_model == public_model
        }) {
            if update {
                r.priority = supplier.priority;
                if image {
                    config.settings.image_routes.insert(r.id.clone());
                } else {
                    config.settings.image_routes.remove(&r.id);
                }
            }
            continue;
        }
        ensure!(config.routes.len() < 1024, "导入后路由超过 1024 条");
        let route_id = random_id(8)?;
        if image {
            config.settings.image_routes.insert(route_id.clone());
        }
        config.routes.push(Route {
            id: route_id,
            provider_id: id.clone(),
            public_model,
            upstream_model,
            priority: supplier.priority,
            enabled: true,
            capabilities: Capabilities::default(),
        });
        report.routes_added += 1;
    }
    if add {
        config.providers.push(supplier.provider);
    }
    Ok(())
}

/// Preview opens an existing database read-only. A new destination is planned
/// wholly in memory. Apply rechecks the *current* identities and policy under
/// a single immediate transaction, even after a previous preview.
pub fn migrate(directory: &Path, opts: Options, apply: bool) -> Result<Report> {
    let batch = Batch::parse(&opts)?;
    ensure!(
        !apply || opts.allow_partial || batch.report.skipped == 0,
        "存在未支持的条目。请先用 cpa-preview 查看原因，确认后可加 --allow-partial"
    );
    let store = if apply {
        Some(Store::open(directory)?)
    } else if crate::config::database(directory).exists() {
        Some(Store::open_mode(directory, false)?)
    } else {
        None
    };
    let _lock = if apply {
        Some(
            store
                .as_ref()
                .unwrap()
                .service_lock()
                .context("离线导入须先停止目标目录的 Kurouter 管理服务，或另选 --data-dir")?,
        )
    } else {
        None
    };
    let mut db = match &store {
        Some(s) if apply => Some(s.connect()?),
        Some(_) => Some(rusqlite::Connection::open_with_flags(
            crate::config::database(directory),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?),
        None => None,
    };
    let tx = db
        .as_mut()
        .map(|d| {
            d.transaction_with_behavior(if apply {
                rusqlite::TransactionBehavior::Immediate
            } else {
                rusqlite::TransactionBehavior::Deferred
            })
        })
        .transpose()?;
    let dest = store.as_ref().zip(tx.as_ref());
    let mut report = batch.report;
    let mut existing = Vec::<Account>::new();
    let (mut config, revision, mut ctx) = if let Some((s, t)) = dest {
        let (blob, rev) = t.query_row(
            "SELECT payload,revision FROM state WHERE slot='current'",
            [],
            |r| Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, i64>(1)?)),
        )?;
        let mut q = t.prepare("SELECT payload FROM accounts LIMIT 129")?;
        for row in q.query_map([], |r| r.get::<_, Vec<u8>>(0))? {
            existing.push(s.open_payload(row?, b"apirouter-account-v1")?)
        }
        (
            s.decrypt(blob)?,
            rev,
            read_slot::<ContextData>(s, t, CONTEXT)?,
        )
    } else {
        (AppConfig::fresh()?, 0, ContextData::default())
    };
    let original = config.clone();
    // A port-only setup already has a revision, but no upstream policy to preserve.
    // Keep the management identity, sessions and port when adopting CPA settings.
    let mut defaults = crate::config::Settings::default();
    defaults.port = config.settings.port;
    let fresh = config.providers.is_empty()
        && config.routes.is_empty()
        && existing.is_empty()
        && (revision == 0
            || (ctx == ContextData::default()
                && config.official_models.is_empty()
                && config.settings == defaults));
    let before = ctx.clone();
    ctx.imported = true;
    ctx.excluded = batch.settings.excluded.clone();
    ctx.aliases = batch.settings.aliases.clone();
    if opts.catalog.is_some() {
        ctx.expected = batch.settings.expected.clone();
        ctx.owners = batch.settings.owners.clone();
    }
    if fresh {
        if let Some(max) = batch.attempts {
            config.settings.max_attempts = max
        }
        // CPA's zero means unbounded. Keep large coding and image requests
        // viable while retaining a finite cap on both encoded and decoded input.
        config.settings.max_request_mib = batch.body_limit.unwrap_or(32);
        ctx.proxy = batch.settings.proxy.clone();
        ctx.force = batch.settings.force;
    } else if ctx.proxy != batch.settings.proxy
        && (!batch.api.is_empty() || !batch.accounts.is_empty() || !batch.plugins.is_empty())
    {
        anyhow::bail!("已有数据目录的代理配置不同，请改用独立的 --data-dir")
    }
    if let Some(port) = opts.gateway_port {
        config.settings.port = port
    }
    for (id, value) in batch.settings.plugins {
        if ctx.plugins.get(&id).is_some_and(|v| v != &value) {
            report.warn("同名插件保留了目标目录的已有配置");
        }
        ctx.plugins.entry(id).or_insert(value);
    }
    ensure!(ctx.plugins.len() <= 16, "插件总数超过上限");
    report.gateway_port = config.settings.port;
    report.request_limit_mib = config.settings.max_request_mib;
    report.max_attempts = config.settings.max_attempts;
    report.clients_added = match dest {
        Some((s, t)) => s.import_cpa_clients(
            t,
            &batch.clients,
            &crate::config::resolve_secret(&config.gateway_key)?,
            apply,
        )?,
        None => batch.clients.len(),
    };
    report.duplicates += batch.clients.len() - report.clients_added;
    let protected = dest
        .map(|(s, t)| s.transfers(t))
        .transpose()?
        .unwrap_or_default();
    for (mut account, mut supplier) in batch.accounts {
        if let Some(old) = existing.iter_mut().find(|a| same_account(a, &account)) {
            if protected.contains_key(&old.id) {
                report.skip("已保留单独交接的官方账号及其授权");
                continue;
            }
            if account.subject != old.subject
                || old.client_id != account.client_id
                || (account.kind == AccountKind::Chatgpt
                    && !crate::oauth::same_workspace(old, &account))
            {
                report.skip("相同授权关联了不同身份、登录客户端或工作区，已保留原账号");
                continue;
            }
            // A status-only snapshot may omit a provider's refresh floor.
            // Keep the stricter bound while the same grant is in use.
            if old.refresh_token == account.refresh_token {
                account.earliest_refresh_at =
                    old.earliest_refresh_at.max(account.earliest_refresh_at);
            }
            if old.access_token != account.access_token
                || old.refresh_token != account.refresh_token
                || old.enabled != account.enabled
                || old.id_token != account.id_token
                || old.expires_at != account.expires_at
                || old.earliest_refresh_at != account.earliest_refresh_at
            {
                if opts.update_existing {
                    let unchanged_grant = old.access_token == account.access_token
                        && old.refresh_token == account.refresh_token
                        && old.id_token == account.id_token;
                    account.id = old.id.clone();
                    account.name = old.name.clone();
                    if account.project_id.is_none() {
                        account.project_id = old.project_id.clone()
                    }
                    if let Some((s, t)) = dest.filter(|_| apply) {
                        let blob = if unchanged_grant {
                            // A status-only merge cannot clear a prior 401 or verification ticket.
                            let blob = t.query_row(
                                "SELECT payload FROM accounts WHERE id=?1",
                                [&old.id],
                                |r| r.get::<_, Vec<u8>>(0),
                            )?;
                            let mut stored: Value =
                                s.open_payload(blob, b"apirouter-account-v1")?;
                            stored["enabled"] = account.enabled.into();
                            stored["expires_at"] = account.expires_at.into();
                            stored["earliest_refresh_at"] = account.earliest_refresh_at.into();
                            account.needs_login = old.needs_login;
                            s.seal_payload(&stored, b"apirouter-account-v1")?
                        } else {
                            s.seal_payload(&account, b"apirouter-account-v1")?
                        };
                        ensure!(
                            t.execute(
                                "UPDATE accounts SET payload=?1,revision=revision+1 WHERE id=?2",
                                params![blob, account.id]
                            )? == 1,
                            "官方账号已变化"
                        );
                    }
                    *old = account;
                    report.official_updated += 1;
                } else {
                    report.warn("重复官方账号的授权或启停状态不同，默认保留现有账号");
                }
            }
            supplier.provider.oauth_account = Some(old.id.clone());
            add_supplier(&mut config, supplier, &mut report, opts.update_existing)?;
            continue;
        }
        ensure!(existing.len() < 128, "官方账号超过 128 个");
        if let Some((s, t)) = dest.filter(|_| apply) {
            let blob = s.seal_payload(&account, b"apirouter-account-v1")?;
            t.execute(
                "INSERT INTO accounts(id,payload,revision) VALUES (?1,?2,0)",
                params![account.id, blob],
            )?;
        }
        existing.push(account);
        report.official_added += 1;
        add_supplier(&mut config, supplier, &mut report, opts.update_existing)?;
    }
    for supplier in batch.api {
        add_supplier(&mut config, supplier, &mut report, opts.update_existing)?;
    }
    let mut total = 0;
    if let Some((s, t)) = dest {
        let mut slots =
            t.prepare("SELECT slot FROM state WHERE substr(slot,1,9)='cpa_auth_' LIMIT 129")?;
        for row in slots.query_map([], |r| r.get::<_, String>(0))? {
            let slot = row?;
            if !batch.plugins.contains_key(&slot[9..]) {
                total += read_slot::<Vault>(s, t, &slot)?.len();
            }
        }
    }
    for (id, bucket) in batch.plugins {
        let slot = format!("cpa_auth_{id}");
        let mut vault = match dest {
            Some((s, t)) => read_slot::<Vault>(s, t, &slot)?,
            None => Vault::default(),
        };
        let mut added = 0;
        let mut updated = 0;
        for c in bucket {
            use crate::plugins::Merge;
            match vault.merge(c, opts.update_existing)? {
                Merge::Added => added += 1,
                Merge::Updated => updated += 1,
                Merge::Unchanged => report.duplicates += 1,
                Merge::Preserved => {
                    report.duplicates += 1;
                    report.warn("重复插件账号的授权、启停状态或规则不同，默认保留现有账号");
                }
                Merge::Conflict => {
                    report.skip("同名插件授权无法确认属于原账号，请在独立目录重新导入")
                }
            }
        }
        total += vault.len();
        if added > 0 {
            report.plugin_accounts_added.insert(id, added);
        }
        if added + updated > 0 {
            report.plugin_accounts_updated += updated;
            if let Some((s, t)) = dest.filter(|_| apply) {
                write_slot(s, t, &slot, &vault)?
            }
        }
    }
    ensure!(
        total + config.providers.len() <= 128,
        "导入后供应商和插件账号超过 128 个"
    );
    config.validate()?;
    ensure!(
        !apply || opts.allow_partial || report.skipped == 0,
        "存在冲突，未写入。请核对 cpa-preview 的报告"
    );
    let mut catalog_changed = false;
    if let Some((s, t)) = dest {
        let old: Vec<Value> = read_slot(s, t, CODEX_CATALOG)?;
        if let Some(rows) = batch.codex {
            catalog_changed = old != rows;
            if apply && catalog_changed {
                write_slot(s, t, CODEX_CATALOG, &rows)?;
            }
        } else {
            report.codex_models = old.len();
        }
    }
    let changed = catalog_changed
        || config != original
        || ctx != before
        || report.clients_added > 0
        || report.official_updated > 0
        || report.plugin_accounts_updated > 0
        || !report.plugin_accounts_added.is_empty();
    report.revision = revision;
    if let Some((s, t)) = dest.filter(|_| apply && changed) {
        if ctx != before {
            write_slot(s, t, CONTEXT, &ctx)?
        }
        if config != original {
            t.execute("INSERT OR REPLACE INTO state SELECT 'previous',payload,revision FROM state WHERE slot='current'",[])?;
        }
        let blob = s.encrypt(&config)?;
        t.execute(
            "UPDATE state SET payload=?1,revision=revision+1 WHERE slot='current'",
            [blob],
        )?;
        report.revision += 1;
    }
    if let Some(tx) = tx.filter(|_| apply) {
        tx.commit()?
    }
    report.applied = apply;
    Ok(report)
}
