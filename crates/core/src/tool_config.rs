//! User-initiated, recoverable edits to coding tools' user-level configuration.
mod files;
mod formats;
mod remote;
pub use remote::{ToolTarget, helper_main as wsl_helper_main};

use crate::{AppConfig, Protocol, Store, config::resolve_secret};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

pub const MAX_FILE_BYTES: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolKind {
    Claude,
    Codex,
}

impl ToolKind {
    pub const ALL: [Self; 2] = [Self::Claude, Self::Codex];
    pub fn id(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Claude => "Claude Code",
            Self::Codex => "Codex",
        }
    }
    pub fn parse(value: &str) -> Result<Self> {
        Self::ALL
            .into_iter()
            .find(|t| t.id() == value)
            .context("工具应为 claude 或 codex")
    }
    pub fn protocols(self) -> &'static [Protocol] {
        match self {
            Self::Claude => &[Protocol::Claude],
            Self::Codex => &[Protocol::Responses],
        }
    }
}

#[derive(Serialize, Deserialize)]
pub struct ToolProfile {
    pub label: String,
    pub base_url: String,
    pub model: String,
    pub protocol: Protocol,
    pub key: String,
    pub bearer_auth: bool,
    pub claude_subtasks: bool,
    #[serde(default)]
    pub claude_models: ClaudeModels,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ClaudeModels {
    pub sonnet: String,
    pub opus: String,
    pub haiku: String,
    pub subagent: String,
}

impl ClaudeModels {
    pub fn overrides(&self) -> impl Iterator<Item = &str> {
        [&self.sonnet, &self.opus, &self.haiku, &self.subagent]
            .into_iter()
            .map(String::as_str)
            .filter(|model| !model.is_empty())
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct ToolStatus {
    pub kind: ToolKind,
    pub files: Vec<PathBuf>,
    pub configured: bool,
    pub command_found: bool,
    pub conflict: Option<String>,
    #[serde(default)]
    pub current: Option<ToolCurrent>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct ToolCurrent {
    pub base_url: String,
    pub model: String,
    pub claude_models: ClaudeModels,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct BackupMeta {
    pub id: String,
    pub kind: ToolKind,
    pub created_at: u64,
    pub label: String,
    pub status: String,
}

#[derive(Serialize, Deserialize)]
pub struct ToolOverview {
    pub home: PathBuf,
    pub tools: Vec<ToolStatus>,
    pub backups: Vec<BackupMeta>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct BackupData {
    pub id: String,
    pub kind: ToolKind,
    pub home: PathBuf,
    pub created_at: u64,
    pub label: String,
    pub files: Vec<FileEdit>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct FileEdit {
    pub path: PathBuf,
    pub before: Option<String>,
    pub after: Option<String>,
}

pub fn home_dir() -> PathBuf {
    #[cfg(windows)]
    if let Some(home) = std::env::var_os("USERPROFILE") {
        return home.into();
    }
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn models(config: &AppConfig, protocol: Protocol, provider_id: Option<&str>) -> Vec<String> {
    let Some(id) = provider_id else {
        return routed_models(config, protocol, None);
    };
    let names: BTreeSet<_> = config
        .routes
        .iter()
        .filter(|route| route.provider_id == id && route.capabilities.tools)
        .filter_map(|route| {
            config
                .providers
                .iter()
                .find(|provider| {
                    provider.id == id
                        && provider.enabled
                        && provider.oauth_account.is_none()
                        && provider.supports_protocol(protocol)
                })
                .map(|_| route.upstream_model.clone())
        })
        .collect();
    names.into_iter().collect()
}

pub fn routed_models(
    config: &AppConfig,
    protocol: Protocol,
    provider_id: Option<&str>,
) -> Vec<String> {
    let names: BTreeSet<_> = config
        .routes
        .iter()
        .filter(|route| {
            route.enabled
                && route.capabilities.tools
                && provider_id.is_none_or(|id| route.provider_id == id)
        })
        .filter_map(|route| {
            let provider = config
                .providers
                .iter()
                .find(|provider| provider.id == route.provider_id && provider.enabled)?;
            crate::bridge::routable(protocol, provider)
                .then(|| route.public_model.clone())
        })
        .collect();
    names.into_iter().collect()
}

pub fn profile(
    config: &AppConfig,
    kind: ToolKind,
    protocol: Protocol,
    provider_id: Option<&str>,
    model: &str,
    claude_subtasks: bool,
) -> Result<ToolProfile> {
    ensure!(kind.protocols().contains(&protocol), "此工具不支持所选协议");
    ensure!(
        models(config, protocol, provider_id)
            .iter()
            .any(|m| m == model),
        "请选择可用且支持工具调用的模型"
    );
    let (label, root, key, bearer_auth) = if let Some(id) = provider_id {
        let provider = config
            .providers
            .iter()
            .find(|p| p.id == id && p.enabled && p.oauth_account.is_none())
            .context("供应商不可用，请重新选择")?;
        (
            provider.name.clone(),
            provider.base_url.clone(),
            resolve_secret(&provider.api_key)?,
            provider.bearer_auth,
        )
    } else {
        (
            "本地聚合网关".into(),
            format!("http://127.0.0.1:{}", config.settings.port),
            resolve_secret(&config.gateway_key)?,
            true,
        )
    };
    let base_url = endpoint(kind, &root, protocol)?;
    Ok(ToolProfile {
        label,
        base_url,
        model: model.into(),
        protocol,
        key,
        bearer_auth,
        claude_subtasks,
        claude_models: ClaudeModels::default(),
    })
}

pub fn endpoint(_kind: ToolKind, root: &str, protocol: Protocol) -> Result<String> {
    let mut url = reqwest::Url::parse(root).map_err(|_| anyhow::anyhow!("API 地址格式不正确"))?;
    ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "API 地址不能包含凭据、查询参数或片段"
    );
    let path = url.path().trim_end_matches('/');
    let path = match protocol {
        Protocol::Openai | Protocol::Responses if !path.ends_with("/v1") => format!("{path}/v1"),
        Protocol::Claude => path.strip_suffix("/v1").unwrap_or(path).to_owned(),
        _ => path.to_owned(),
    };
    url.set_path(&path);
    Ok(url.to_string().trim_end_matches('/').into())
}

pub fn inspect(store: &Store, home: &Path) -> Result<ToolOverview> {
    let mut overview = inspect_files(home)?;
    overview.backups = store.tool_backups(&overview.home)?;
    Ok(overview)
}

fn inspect_files(home: &Path) -> Result<ToolOverview> {
    let canonical = files::home(home)?;
    let tools = ToolKind::ALL
        .into_iter()
        .map(|kind| {
            let found = files::command_found(kind.id());
            match files::locations(home, kind) {
                Ok(paths) => {
                    let current = paths
                        .first()
                        .map(|path| files::read(path))
                        .transpose()
                        .and_then(|source| match source.flatten() {
                            Some(source) => formats::current(kind, &source),
                            None => Ok(None),
                        });
                    let (current, conflict) = match current {
                        Ok(current) => (current, None),
                        Err(error) => (None, Some(error.to_string())),
                    };
                    ToolStatus {
                        kind,
                        configured: paths.iter().any(|p| p.is_file()),
                        files: paths,
                        command_found: found,
                        conflict,
                        current,
                    }
                }
                Err(error) => ToolStatus {
                    kind,
                    files: vec![],
                    configured: false,
                    command_found: found,
                    conflict: Some(error.to_string()),
                    current: None,
                },
            }
        })
        .collect();
    Ok(ToolOverview {
        backups: Vec::new(),
        home: canonical,
        tools,
    })
}

pub fn apply(
    store: &Store,
    home: &Path,
    kind: ToolKind,
    profile: &ToolProfile,
) -> Result<Option<String>> {
    let id = apply_with(home, kind, profile, |backup| store.save_tool_backup(backup))?;
    if let Some(id) = &id {
        store.set_tool_backup_status(id, "applied")?;
    }
    Ok(id)
}

fn apply_with(
    home: &Path,
    kind: ToolKind,
    profile: &ToolProfile,
    before_write: impl FnOnce(&BackupData) -> Result<()>,
) -> Result<Option<String>> {
    ensure!(
        kind.protocols().contains(&profile.protocol),
        "此工具不支持所选协议"
    );
    ensure!(
        !profile.model.trim().is_empty()
            && profile.model.len() <= 256
            && !profile.model.chars().any(char::is_control),
        "模型名称不正确"
    );
    ensure!(
        profile
            .claude_models
            .overrides()
            .all(|model| model.len() <= 256 && !model.chars().any(char::is_control)),
        "模型名称不正确"
    );
    ensure!(
        !profile.key.is_empty()
            && profile.key.len() <= 8192
            && !profile.key.chars().any(char::is_control),
        "密钥不正确"
    );
    endpoint(kind, &profile.base_url, profile.protocol)?;
    let canonical = files::home(home)?;
    let _lock = files::lock(&canonical)?;
    let paths = files::locations(home, kind)?;
    let mut edits = Vec::new();
    for path in paths {
        let path = files::resolved_path(&path)?;
        let before = files::read(&path)?;
        let after = formats::edit(kind, &path, before.as_deref().unwrap_or(""), profile)?;
        ensure!(
            after.len() <= MAX_FILE_BYTES,
            "修改后的配置超过 1 MiB，未写入"
        );
        if before.as_deref() != Some(&after) {
            edits.push(FileEdit {
                path,
                before,
                after: Some(after),
            });
        }
    }
    if edits.is_empty() {
        return Ok(None);
    }
    let backup = BackupData {
        id: crate::config::random_id(12)?,
        kind,
        home: canonical,
        created_at: crate::oauth::types::unix_time(),
        label: format!("{} · {}", profile.label, profile.model),
        files: edits,
    };
    before_write(&backup)?;
    if let Err(error) = files::replace_batch(&backup.files, false) {
        bail!("切换未完成：{error}。加密备份编号：{}", backup.id);
    }
    Ok(Some(backup.id))
}

pub fn restore(store: &Store, home: &Path, id: &str) -> Result<()> {
    ensure!(
        id.len() == 24 && id.bytes().all(|b| b.is_ascii_hexdigit()),
        "备份编号不正确"
    );
    let canonical = files::home(home)?;
    let _lock = files::lock(&canonical)?;
    let backup = store.load_tool_backup(id)?;
    ensure!(backup.home == canonical, "此备份不属于当前用户目录");
    files::replace_batch(&backup.files, true)?;
    store.set_tool_backup_status(id, "restored")?;
    Ok(())
}
