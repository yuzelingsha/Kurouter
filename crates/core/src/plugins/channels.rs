//! Trusted local channel packages. Web/MCP clients never supply a file path,
//! executable name, environment variable or callback policy.
use super::adapter::Adapter;
use super::*;
use crate::oauth::AccountKind;
use serde::Deserialize;
use std::{fs, io::Read, path::Path};

const MUTED: &str = "channel_muted_v1";
#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Native,
    Process,
    Chatgpt,
    Antigravity,
    Api,
    Supplier,
}
impl Kind {
    pub fn is_plugin(self) -> bool {
        matches!(self, Self::Native | Self::Process)
    }
}

#[derive(Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Spec {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub version: String,
    pub kind: Kind,
    #[serde(default)]
    pub path: Option<PathBuf>,
    /// SVG file next to the manifest, shown in the manager.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<PathBuf>,
    #[serde(skip)]
    mark: Option<Arc<str>>,
    #[serde(default = "idle")]
    pub idle_seconds: u64,
    #[serde(skip)]
    stamp: Option<(std::time::SystemTime, u64)>,
    /// Lives in its own folder, so a mistake in it stays its own.
    #[serde(skip)]
    package: bool,
    #[serde(default)]
    pub config: Value,
    #[serde(default)]
    provider: Option<Provider>,
    #[serde(default)]
    pub provider_id: Option<String>,
    #[serde(default)]
    exclude: BTreeSet<String>,
    #[serde(default)]
    models: BTreeMap<String, String>,
}
const ICON: u64 = 32 * 1024;
fn drawing(path: &Path) -> Result<Arc<str>> {
    let problem = "icon 应指向 32 KiB 以内的 SVG 文件";
    let meta = path.symlink_metadata().context(problem)?;
    ensure!(meta.is_file() && meta.len() <= ICON, problem);
    let data = fs::read_to_string(path).context(problem)?;
    ensure!(data.len() as u64 <= ICON && data.contains("<svg"), problem);
    Ok(data.into())
}
fn idle() -> u64 {
    60
}
impl Spec {
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        ensure!(bytes.len() <= 128 * 1024, "清单超过 128 KiB");
        serde_json::from_slice(bytes).map_err(|e| {
            anyhow::anyhow!(
                "清单第 {} 行第 {} 列有误，请核对 JSON 和字段类型",
                e.line(),
                e.column()
            )
        })
    }
    pub fn read(file: &Path, source: bool) -> Result<Self> {
        let meta = file.symlink_metadata().context("找不到清单文件")?;
        ensure!(
            meta.is_file() && meta.len() <= 128 * 1024,
            "清单必须是 128 KiB 以内的常规文件"
        );
        let mut bytes = Vec::with_capacity(meta.len() as usize);
        fs::File::open(file)?
            .take(128 * 1024 + 1)
            .read_to_end(&mut bytes)?;
        let mut spec = Self::decode(&bytes)?;
        let folder = std::path::absolute(file)?.parent().context("无法确定清单目录")?.to_owned();
        if source
            && let Some(path) = &mut spec.path
            && path.is_relative()
        {
            *path = folder.join(&*path);
        }
        spec.validate()?;
        if let Some(icon) = &spec.icon {
            ensure!(
                !icon.components().any(|c| c == std::path::Component::ParentDir),
                "icon 不能包含 .."
            );
            spec.mark = Some(drawing(&folder.join(icon))?);
        }
        if let Some(path) = &spec.path {
            let meta = path.metadata()?;
            spec.stamp = Some((meta.modified()?, meta.len()));
        }
        Ok(spec)
    }
    fn validate(&self) -> Result<()> {
        ensure!(
            !matches!(self.id.as_str(), "" | "." | "..")
                && self.id.len() <= 96
                && self
                    .id
                    .bytes()
                    .all(|x| x.is_ascii_alphanumeric() || b"._-".contains(&x)),
            "id 应为 1–96 个英文字母、数字、点、下划线或连字符"
        );
        ensure!(
            !self.label.is_empty()
                && self.label.len() <= 128
                && self.version.len() <= 64
                && (5..=3600).contains(&self.idle_seconds),
            "请检查 label（1–128 字节）、version（最多 64 字节）和 idle_seconds（5–3600）"
        );
        ensure!(
            self.config.is_null() || self.config.is_object(),
            "渠道参数必须是对象"
        );
        ensure!(
            self.provider_id
                .as_ref()
                .is_none_or(|id| self.kind == Kind::Api && !id.is_empty() && id.len() <= 256),
            "仅 API 渠道可指定已有供应商"
        );
        ensure!(
            self.exclude.is_empty() || (self.kind == Kind::Api && self.provider_id.is_none()),
            "仅默认 API 渠道可排除来源"
        );
        match self.kind {
            Kind::Native | Kind::Process => {
                ensure!(self.path.is_some(), "缺少渠道程序")
            }
            _ => {}
        }
        if let Some(path) = &self.path {
            ensure!(
                path.is_absolute() && path.symlink_metadata().is_ok_and(|m| m.is_file()),
                "请检查 path，应指向已存在的常规程序文件，不能是符号链接"
            );
            #[cfg(unix)]
            if self.kind == Kind::Process && !super::python::is_script(path) {
                use std::os::unix::fs::PermissionsExt;
                ensure!(
                    path.metadata()?.permissions().mode() & 0o111 != 0,
                    "程序不可执行，请先执行 chmod +x"
                );
            }
        }
        if self.kind == Kind::Supplier {
            let p = self.provider.as_ref().context("渠道缺少 HTTP 供应商")?;
            ensure!(
                p.id == self.id
                    && p.oauth_account.is_none()
                    && p.api_key.starts_with("env:")
                    && !self.models.is_empty(),
                "供应商需要同名 ID、环境变量密钥引用和模型"
            );
        } else {
            ensure!(
                self.provider.is_none() && self.models.is_empty(),
                "只有供应商清单可以定义路由"
            );
        }
        Ok(())
    }
}
#[derive(Default, Clone)]
pub(super) struct Channels {
    pub(super) root: Option<PathBuf>,
    store: Option<Arc<Store>>,
    flags: (bool, bool),
    pub(super) specs: BTreeMap<String, Spec>,
    disabled: BTreeSet<String>,
    pub(super) draining: BTreeMap<String, Arc<Plugin>>,
    drivers: BTreeMap<String, Arc<Adapter>>,
    deferred: bool,
    /// Packages that are present but could not be started, with the reason.
    failed: BTreeMap<String, String>,
}
/// Where a manager lists the process. Official accounts and suppliers may run
/// in a driver of their own without being plugins.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ChannelRole {
    Plugin,
    Official,
    Supplier,
}
/// How the channel program is attached to the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ChannelRuntime {
    /// CPA ABI library, loaded by a worker process.
    Library,
    /// Stand-alone executable speaking the same RPC, built with the SDK.
    Process,
    /// Stateless HTTP request adapter.
    Adapter,
    /// Manifest only, the host forwards requests itself.
    Direct,
}
#[derive(Serialize)]
pub struct ChannelInfo {
    pub role: ChannelRole,
    pub runtime: ChannelRuntime,
    /// File name of the installed program, never its directory.
    pub program: Option<String>,
    pub id: String,
    pub label: String,
    /// SVG source of the plug-in's own mark. Serve it as an image only.
    #[serde(skip)]
    pub icon: Option<Arc<str>>,
    /// Services with their own accounts and usage behind this plug-in.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sites: Vec<super::Site>,
    /// Channel of accounts whose site is not declared.
    #[serde(skip)]
    pub stray: Option<String>,
    pub version: String,
    pub enabled: bool,
    pub draining: bool,
    pub pid: Option<u32>,
    pub starts: u64,
    pub idle_seconds: u64,
    pub idle_for: u64,
    pub resident_bytes: Option<u64>,
    pub stateless: bool,
    pub managed: bool,
    /// Why an installed package is not running.
    pub problem: Option<String>,
}
pub fn validate_channels<'a>(specs: impl Iterator<Item = &'a Spec>) -> Result<()> {
    let mut roles = BTreeSet::new();
    let mut ids = BTreeSet::new();
    let mut plugins = 0;
    for spec in specs {
        ensure!(ids.insert(&spec.id), "渠道标识重复");
        ensure!(ids.len() <= 64, "渠道上限为 64 个");
        if spec.kind.is_plugin() {
            plugins += 1;
            ensure!(plugins <= 16, "native 和 process 渠道合计上限为 16 个");
        } else if spec.kind != Kind::Supplier {
            ensure!(
                roles.insert((spec.kind as u8, &spec.provider_id)),
                "同一类账号只能指定一个渠道程序"
            );
        }
    }
    Ok(())
}

pub const PACKAGE: &str = "channel.json";
type Broken = Vec<(String, String)>;

/// `*.json` manifests plus one folder per plug-in. A bad manifest file stops
/// the scan as before. A bad folder is skipped and reported, so copying files
/// into the directory never takes the other channels down.
fn scan(dir: &Path) -> Result<(BTreeMap<String, Spec>, Broken)> {
    let mut all = BTreeMap::new();
    let mut folders = Vec::new();
    let mut broken = Vec::new();
    for item in fs::read_dir(dir)? {
        let item = item?;
        let path = item.path();
        if item.file_type()?.is_dir() {
            let name = item.file_name().to_string_lossy().into_owned();
            // In a checkout the SDK sits beside the plug-ins.
            if !name.starts_with('.') && !path.join("channel.schema.json").is_file() {
                folders.push((name, path.join(PACKAGE)));
            }
            continue;
        }
        if path.extension().is_none_or(|s| s != "json") {
            continue;
        }
        ensure!(all.len() < 64, "渠道上限为 64 个");
        let spec = Spec::read(&path, false)?;
        ensure!(all.insert(spec.id.clone(), spec).is_none(), "渠道标识重复");
    }
    validate_channels(all.values())?;
    folders.sort();
    for (name, manifest) in folders {
        let added = (|| {
            ensure!(manifest.is_file(), "里面没有 {PACKAGE}");
            let mut spec = Spec::read(&manifest, true)?;
            ensure!(spec.kind.is_plugin(), "文件夹里只能放 process 或 native 插件");
            ensure!(!all.contains_key(&spec.id), "标识 {} 已被其他渠道使用", spec.id);
            spec.package = true;
            validate_channels(all.values().chain([&spec]))?;
            all.insert(spec.id.clone(), spec);
            Ok(())
        })();
        if let Err(e) = added {
            broken.push((name, e.to_string()));
        }
    }
    Ok((all, broken))
}
fn specs(dir: &Path) -> Result<BTreeMap<String, Spec>> {
    Ok(scan(dir)?.0)
}
impl Plugins {
    // A detached Responses worker needs just the stateless ChatGPT mapper.
    // Never open another native plug-in vault or run a second manager.
    pub(crate) fn for_response(store: &Store, root: Option<std::path::PathBuf>) -> Result<Self> {
        let mut channels = Channels::default();
        if let Some(root) = root {
            ensure!(
                root.is_absolute() && root.symlink_metadata()?.is_dir(),
                "Invalid channel directory"
            );
            channels.disabled = crate::cpa::read_slot(store, &store.connect()?, MUTED)?;
            let (id, spec) = specs(&root)?
                .into_iter()
                .find(|(id, s)| s.kind == Kind::Chatgpt && !channels.disabled.contains(id))
                .context("ChatGPT channel unavailable")?;
            if let Some(path) = &spec.path {
                let adapter = Adapter::new(path, &id, &spec.config)?;
                channels.drivers.insert(id.clone(), Arc::new(adapter));
            }
            channels.specs.insert(id, spec);
            channels.root = Some(root);
        }
        Ok(Self(Default::default(), channels))
    }
    pub fn from_directory(
        store: Arc<Store>,
        dir: PathBuf,
        no_refresh: bool,
        follow: bool,
    ) -> Result<Self> {
        ensure!(
            dir.is_absolute() && dir.symlink_metadata()?.is_dir(),
            "请指定受信任的渠道目录"
        );
        let disabled = crate::cpa::read_slot(&store, &store.connect()?, MUTED)?;
        let source = Self(
            Default::default(),
            Channels {
                root: Some(dir),
                store: Some(store),
                flags: (no_refresh, follow),
                disabled,
                deferred: true,
                ..Default::default()
            },
        );
        source.rescan(None)?.context("无法装载渠道目录")
    }
    pub fn rescan(&self, edit: Option<(String, bool)>) -> Result<Option<Self>> {
        let Some(root) = &self.1.root else {
            ensure!(edit.is_none(), "未使用渠道目录");
            return Ok(None);
        };
        let all = specs(root)?;
        let mut next = self.1.clone();
        if let Some((id, enabled)) = edit {
            ensure!(
                all.contains_key(&id) && self.1.specs.get(&id) == all.get(&id),
                "渠道已更换，请刷新"
            );
            if enabled {
                next.disabled.remove(&id);
            } else {
                next.disabled.insert(id);
            }
        }
        if all == next.specs && next.disabled == self.1.disabled && !self.1.deferred {
            return Ok(None);
        }
        let store = next.store.clone().unwrap();
        // Two references belong to the old and candidate catalogs. Live
        // snapshots and StreamGuards must release all other references.
        next.draining.retain(|_, old| {
            if Arc::strong_count(old) > 2 {
                return true;
            }
            old.native.reap(0);
            let cb = &old.native.callbacks;
            if Arc::strong_count(cb) > 1 {
                return true;
            }
            cb.unsaved.load(Ordering::Acquire) && cb.persist(&cb.auth.read().unwrap()).is_err()
        });
        next.drivers.clear();
        next.deferred = !next.draining.is_empty();
        next.failed.clear();
        let mut active = BTreeMap::new();
        for (id, p) in &self.0 {
            if next.disabled.contains(id) || all.get(id) != self.1.specs.get(id) {
                // The old gateway snapshot retains admission for its already
                // accepted requests. Never give a second runtime its vault.
                if let Some(s) = all
                    .get(id)
                    .filter(|s| s.kind.is_plugin() && !next.disabled.contains(id))
                {
                    // A registration-only probe cannot open the active vault.
                    let probe = Self::load_with(
                        store.clone(),
                        vec![s.path.clone().unwrap()],
                        next.flags.0,
                        next.flags.1,
                        Some(s),
                        true,
                        None,
                    );
                    if let Err(e) = probe
                        && !s.package
                    {
                        return Err(e);
                    }
                }
                next.draining.insert(id.clone(), p.clone());
                next.deferred = true;
            }
        }
        for (id, spec) in &all {
            if next.disabled.contains(id) {
                continue;
            }
            let unchanged = self.1.specs.get(id) == Some(spec);
            if spec.kind.is_plugin() {
                if let Some(p) = self.0.get(id).filter(|_| unchanged) {
                    active.insert(id.clone(), p.clone());
                    continue;
                }
                if next.draining.contains_key(id) {
                    next.deferred = true;
                    continue;
                }
                let loaded = Self::load_with(
                    store.clone(),
                    vec![spec.path.clone().unwrap()],
                    next.flags.0,
                    next.flags.1,
                    Some(spec),
                    false,
                    None,
                )
                .and_then(|mut bundle| {
                    bundle.0.remove(id).context("插件返回的 ID 与清单不同")
                });
                match loaded {
                    Ok(p) => {
                        active.insert(id.clone(), p);
                    }
                    Err(e) if spec.package => {
                        next.failed.insert(id.clone(), format!("{e:#}"));
                    }
                    Err(e) => return Err(e),
                }
            } else if let Some(path) = &spec.path {
                let driver = match self.1.drivers.get(id).filter(|_| unchanged) {
                    Some(d) => d.clone(),
                    None => Arc::new(Adapter::new(path, id, &spec.config)?),
                };
                next.drivers.insert(id.clone(), driver);
            }
        }
        if next.deferred
            && self.1.deferred
            && all == self.1.specs
            && next.disabled == self.1.disabled
            && active.keys().eq(self.0.keys())
            && next.draining.keys().eq(self.1.draining.keys())
        {
            return Ok(None);
        }
        next.specs = all;
        Ok(Some(Self(active, next)))
    }
    pub fn save_switches(&self) -> Result<()> {
        if let Some(store) = &self.1.store {
            crate::cpa::write_slot(store, &store.connect()?, MUTED, &self.1.disabled)?;
        }
        Ok(())
    }
    /// Folders in the channel directory that are not usable yet.
    pub fn broken_packages(&self) -> Vec<(String, String)> {
        self.1.root.as_deref().and_then(|dir| scan(dir).ok()).map(|v| v.1).unwrap_or_default()
    }
    /// Shown to the owner as the place for plug-in folders, never accepted back.
    pub fn directory(&self) -> Option<&Path> {
        self.1.root.as_deref()
    }
    pub fn channels(&self) -> Vec<ChannelInfo> {
        let make = |id: &str, spec: Option<&Spec>| {
            let native = self.0.get(id).or_else(|| self.1.draining.get(id));
            let driver = self.1.drivers.get(id);
            let (pid, idle_for, starts) = native
                .map(|p| p.native.snapshot())
                .or_else(|| driver.map(|d| d.snapshot()))
                .unwrap_or_default();
            ChannelInfo {
                role: match spec.map(|s| s.kind) {
                    None | Some(Kind::Native | Kind::Process) => ChannelRole::Plugin,
                    Some(Kind::Chatgpt | Kind::Antigravity) => ChannelRole::Official,
                    Some(Kind::Api | Kind::Supplier) => ChannelRole::Supplier,
                },
                runtime: match spec {
                    None if native.is_some_and(|p| p.native.callbacks.process) => {
                        ChannelRuntime::Process
                    }
                    None => ChannelRuntime::Library,
                    Some(s) if s.kind == Kind::Process => ChannelRuntime::Process,
                    Some(s) if s.kind == Kind::Native => ChannelRuntime::Library,
                    Some(s) if s.path.is_some() => ChannelRuntime::Adapter,
                    Some(_) => ChannelRuntime::Direct,
                },
                program: spec
                    .and_then(|s| s.path.as_ref()?.file_name())
                    .map(|n| n.to_string_lossy().into_owned()),
                id: id.into(),
                label: spec
                    .map(|s| s.label.as_str())
                    .or_else(|| native.and_then(|p| p.features.label))
                    .unwrap_or(id)
                    .into(),
                icon: spec
                    .and_then(|s| s.mark.clone())
                    .or_else(|| native.and_then(|p| p.features.icon.clone())),
                sites: native.map(|p| p.features.sites.clone()).unwrap_or_default(),
                stray: native.filter(|p| !p.features.sites.is_empty()).map(|p| p.features.stray.clone()),
                version: spec.map(|s| s.version.clone()).unwrap_or_default(),
                managed: spec.is_some(),
                enabled: !self.1.disabled.contains(id) && (spec.is_some() || self.1.root.is_none()),
                draining: self.1.draining.contains_key(id),
                pid,
                starts,
                idle_for,
                idle_seconds: spec.map_or_else(idle, |s| s.idle_seconds),
                resident_bytes: pid.and_then(crate::memory::process_bytes_for),
                stateless: spec.is_some_and(|s| s.path.is_none()),
                problem: self.1.failed.get(id).cloned(),
            }
        };
        if self.1.root.is_none() {
            return self.0.keys().map(|id| make(id, None)).collect();
        }
        self.1
            .specs
            .iter()
            .map(|(id, s)| make(id, Some(s)))
            .chain(
                self.1
                    .draining
                    .keys()
                    .filter(|id| !self.1.specs.contains_key(*id))
                    .map(|id| make(id, None)),
            )
            .collect()
    }
    pub fn reap_idle(&self) {
        for (id, p) in &self.0 {
            p.native
                .reap(self.1.specs.get(id).map_or_else(idle, |s| s.idle_seconds));
        }
        for (id, d) in &self.1.drivers {
            d.reap(self.1.specs[id].idle_seconds);
        }
    }
    fn kind_of(&self, p: &Provider) -> Kind {
        if p.oauth_account.is_some() {
            if p.protocol == Protocol::Gemini {
                Kind::Antigravity
            } else {
                Kind::Chatgpt
            }
        } else if self
            .1
            .specs
            .get(&p.id)
            .is_some_and(|s| s.kind == Kind::Supplier)
        {
            Kind::Supplier
        } else {
            Kind::Api
        }
    }
    fn find(&self, p: &Provider) -> Option<&Spec> {
        let kind = self.kind_of(p);
        if kind == Kind::Api {
            let api = || self.1.specs.values().filter(|s| s.kind == Kind::Api);
            // An explicit binding takes precedence even when it is muted.
            // Never reactivate an account through the generic adapter.
            return api()
                .find(|s| s.provider_id.as_ref() == Some(&p.id))
                .or_else(|| api().find(|s| s.provider_id.is_none() && !s.exclude.contains(&p.id)))
                .filter(|s| !self.1.disabled.contains(&s.id));
        }
        self.1.specs.values().find(|s| {
            s.kind == kind
                && (kind != Kind::Supplier || s.id == p.id)
                && !self.1.disabled.contains(&s.id)
        })
    }
    // A worker uses the original mapper, but an explicit channel disable
    // must take effect before the next upstream continuation.
    pub(crate) fn response_enabled(
        &self,
        store: &Store,
        db: &rusqlite::Connection,
    ) -> Result<bool> {
        if self.1.root.is_none() {
            return Ok(true);
        }
        let disabled: BTreeSet<String> = crate::cpa::read_slot(store, db, MUTED)?;
        Ok(self
            .1
            .specs
            .values()
            .any(|s| s.kind == Kind::Chatgpt && !disabled.contains(&s.id)))
    }
    pub fn official_enabled(&self, kind: AccountKind) -> bool {
        let role = match kind {
            AccountKind::Chatgpt => Kind::Chatgpt,
            AccountKind::Antigravity => Kind::Antigravity,
        };
        self.1.root.is_none()
            || self
                .1
                .specs
                .values()
                .any(|s| s.kind == role && !self.1.disabled.contains(&s.id))
    }
    pub(crate) fn adapter(&self, p: &Provider) -> Option<Arc<Adapter>> {
        self.1.drivers.get(&self.find(p)?.id).cloned()
    }
    pub(crate) fn same_channel(&self, other: &Self, p: &Provider) -> bool {
        if let Some(id) = p.base_url.strip_prefix(PLUGIN) {
            return self
                .0
                .get(id)
                .zip(other.0.get(id))
                .is_some_and(|(a, b)| Arc::ptr_eq(a, b));
        }
        self.find(p) == other.find(p)
    }
    pub(crate) fn apply_packages(&self, c: &mut AppConfig) -> Result<()> {
        if self.1.root.is_none() {
            return Ok(());
        }
        for spec in self.1.specs.values().filter(|s| s.kind == Kind::Supplier) {
            ensure!(
                !c.providers.iter().any(|p| p.id == spec.id),
                "渠道标识与已保存的来源冲突"
            );
            if self.1.disabled.contains(&spec.id) {
                continue;
            }
            c.providers.push(spec.provider.clone().unwrap());
            for (index, (public, upstream)) in spec.models.iter().enumerate() {
                c.routes.push(Route {
                    id: format!("ext:{}:{}", spec.id, index),
                    provider_id: spec.id.clone(),
                    public_model: public.clone(),
                    upstream_model: upstream.clone(),
                    priority: 100,
                    enabled: true,
                    capabilities: Default::default(),
                });
            }
        }
        c.validate()?;
        c.providers.retain(|p| self.find(p).is_some());
        c.routes
            .retain(|r| c.providers.iter().any(|p| p.id == r.provider_id));
        Ok(())
    }
}
