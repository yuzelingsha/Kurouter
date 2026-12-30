mod official;
pub use official::{OfficialModel, official_kind};

use anyhow::{Context, Result, bail, ensure};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    net::Ipv4Addr,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum Protocol {
    Openai,
    Claude,
    Responses,
    Gemini,
}

impl Protocol {
    pub fn endpoint(self) -> &'static str {
        match self {
            Self::Openai => "chat/completions",
            Self::Claude => "messages",
            Self::Responses => "responses",
            Self::Gemini => "generateContent",
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Openai => "OpenAI",
            Self::Claude => "Claude",
            Self::Responses => "Responses",
            Self::Gemini => "Gemini",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Always;
impl Serialize for Always {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_bool(true)
    }
}
impl<'de> Deserialize<'de> for Always {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        bool::deserialize(d).map(|_| Self)
    }
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    // Conversion is always available. Releases which still had a switch for
    // it read this key, and settings they saved must keep loading.
    chat_conversion: Always,
    /// Imported account-specific catalogs must not inherit blocked aliases
    /// or publish their private prefixes to other accounts of the same kind.
    #[serde(skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub independent_catalogs: std::collections::BTreeSet<String>,
    /// CPA's image flag adds the generation/edit endpoints to this route.
    #[serde(skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub image_routes: std::collections::BTreeSet<String>,
    /// Plug-in catalogs are rebuilt from the plug-in, so the models an owner
    /// turned off are remembered here as `channel/model`.
    #[serde(skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub disabled_plugin_models: std::collections::BTreeSet<String>,
    pub port: u16,
    pub request_timeout_secs: u64,
    pub idle_timeout_secs: u64,
    pub max_concurrent: usize,
    pub max_request_mib: usize,
    pub max_attempts: usize,
    pub cooldown_secs: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            chat_conversion: Always,
            independent_catalogs: Default::default(),
            image_routes: Default::default(),
            disabled_plugin_models: Default::default(),
            port: 8317,
            request_timeout_secs: 300,
            idle_timeout_secs: 90,
            max_concurrent: 16,
            max_request_mib: 32,
            max_attempts: 3,
            cooldown_secs: 30,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct Capabilities {
    pub tools: bool,
    pub thinking: bool,
    pub vision: bool,
}

impl Default for Capabilities {
    fn default() -> Self {
        Self {
            tools: true,
            thinking: true,
            vision: true,
        }
    }
}

#[derive(Clone, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Provider {
    pub id: String,
    pub name: String,
    #[serde(default = "default_protocol")]
    pub protocol: Protocol,
    // Preserve an explicit empty selection; missing legacy lists are migrated on load.
    pub protocols: Vec<Protocol>,
    pub base_url: String,
    pub api_key: String,
    #[serde(default = "yes")]
    pub enabled: bool,
    #[serde(default)]
    pub bearer_auth: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth_account: Option<String>,
}

impl<'de> Deserialize<'de> for Provider {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Fields {
            id: String,
            name: String,
            #[serde(default = "default_protocol")]
            protocol: Protocol,
            #[serde(default)]
            protocols: Option<Vec<Protocol>>,
            base_url: String,
            api_key: String,
            #[serde(default = "yes")]
            enabled: bool,
            #[serde(default)]
            bearer_auth: bool,
            #[serde(default)]
            oauth_account: Option<String>,
        }
        let fields = Fields::deserialize(deserializer)?;
        Ok(Self {
            protocols: fields.protocols.unwrap_or_else(|| vec![fields.protocol]),
            id: fields.id,
            name: fields.name,
            protocol: fields.protocol,
            base_url: fields.base_url,
            api_key: fields.api_key,
            enabled: fields.enabled,
            bearer_auth: fields.bearer_auth,
            oauth_account: fields.oauth_account,
        })
    }
}

impl Provider {
    pub fn supports_protocol(&self, protocol: Protocol) -> bool {
        if self.protocols.is_empty() && self.oauth_account.is_some() {
            self.protocol == protocol
        } else {
            self.protocols.contains(&protocol)
        }
    }
    pub fn protocol_labels(&self) -> String {
        if self.protocols.is_empty() && self.oauth_account.is_some() {
            self.protocol.label().into()
        } else if self.protocols.is_empty() {
            "未选择协议".into()
        } else {
            self.protocols
                .iter()
                .map(|p| p.label())
                .collect::<Vec<_>>()
                .join(" / ")
        }
    }
    pub fn discovery_protocol(&self) -> Protocol {
        if self.supports_protocol(Protocol::Openai) {
            Protocol::Openai
        } else if self.supports_protocol(Protocol::Responses) {
            Protocol::Responses
        } else if self.supports_protocol(Protocol::Claude) {
            Protocol::Claude
        } else {
            self.protocol
        }
    }
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Route {
    pub id: String,
    pub public_model: String,
    pub provider_id: String,
    pub upstream_model: String,
    #[serde(default = "priority")]
    pub priority: u32,
    #[serde(default = "yes")]
    pub enabled: bool,
    #[serde(default)]
    pub capabilities: Capabilities,
}

fn yes() -> bool {
    true
}
fn default_protocol() -> Protocol {
    Protocol::Openai
}
fn priority() -> u32 {
    100
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AppConfig {
    pub gateway_key: String,
    #[serde(default)]
    pub settings: Settings,
    #[serde(default)]
    pub providers: Vec<Provider>,
    #[serde(default)]
    pub routes: Vec<Route>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub official_models: Vec<OfficialModel>,
}

impl AppConfig {
    pub fn fresh() -> Result<Self> {
        Ok(Self {
            gateway_key: format!("ar_{}", random_id(32)?),
            settings: Settings::default(),
            providers: vec![],
            routes: vec![],
            official_models: vec![],
        })
    }

    pub fn validate(&self) -> Result<()> {
        validate_secret(&self.gateway_key).context("Gateway API key")?;
        ensure!(
            self.gateway_key.starts_with("env:") || self.gateway_key.len() >= 24,
            "Gateway API key must have at least 24 characters"
        );
        let s = &self.settings;
        ensure!(s.image_routes.len() <= 1024, "图片路由超过上限");
        ensure!(s.independent_catalogs.len() <= 128, "独立目录超过上限");
        ensure!(
            s.disabled_plugin_models.len() <= 1024
                && s.disabled_plugin_models.iter().all(|m| m.len() <= 512),
            "停用的插件模型超过上限"
        );
        ensure!(s.port > 0, "Port must be 1..65535");
        ensure!(
            (1..=256).contains(&s.max_concurrent),
            "Concurrency must be 1..256"
        );
        ensure!(
            (1..=64).contains(&s.max_request_mib),
            "Request limit must be 1..64 MiB"
        );
        ensure!((1..=8).contains(&s.max_attempts), "Attempts must be 1..8");
        ensure!(
            (1..=3600).contains(&s.cooldown_secs),
            "Cooldown must be 1..3600 seconds"
        );
        ensure!(
            (5..=3600).contains(&s.request_timeout_secs),
            "Request timeout must be 5..3600 seconds"
        );
        ensure!(
            (1..=600).contains(&s.idle_timeout_secs),
            "Idle timeout must be 1..600 seconds"
        );
        ensure!(
            self.providers.len() <= 128 && self.routes.len() <= 1024,
            "Maximum 128 providers and 1024 routes"
        );
        self.validate_official_models()?;
        let mut ids = HashSet::new();
        for p in &self.providers {
            validate_label(&p.id)?;
            ensure!(ids.insert(&p.id), "Duplicate provider ID");
            validate_label(&p.name)?;
            ensure!(
                p.protocols.len() <= 3,
                "A provider supports at most three API protocols"
            );
            let mut protocols = HashSet::new();
            ensure!(
                p.protocols
                    .iter()
                    .all(|protocol| protocols.insert(protocol)),
                "Duplicate provider protocol"
            );
            let url = reqwest::Url::parse(&p.base_url).context("Invalid upstream URL")?;
            ensure!(
                matches!(url.scheme(), "http" | "https") && url.host_str().is_some(),
                "Upstream must be an HTTP(S) URL"
            );
            ensure!(
                url.username().is_empty()
                    && url.password().is_none()
                    && url.query().is_none()
                    && url.fragment().is_none(),
                "Do not put credentials, query parameters or fragments in upstream URLs"
            );
            if let Some(account) = &p.oauth_account {
                validate_label(account)?;
                ensure!(p.api_key.is_empty(), "OAuth 账号不应填写 API Key");
                ensure!(
                    p.protocols.is_empty() || p.protocols == vec![p.protocol],
                    "Official account protocols are managed by their adapter"
                );
                let valid = match p.protocol {
                    Protocol::Responses => {
                        p.base_url == crate::oauth::CHATGPT_BASE
                            || p.base_url == crate::oauth::CHATGPT_DIRECT_BASE
                    }
                    Protocol::Gemini => p.base_url == crate::oauth::ANTIGRAVITY_BASE,
                    _ => false,
                };
                ensure!(valid, "官方账号只能使用对应的官方地址和协议");
            } else {
                ensure!(
                    !p.supports_protocol(Protocol::Gemini),
                    "Gemini 上游目前仅支持官方 Antigravity 账号"
                );
                validate_secret(&p.api_key).context("Upstream API key")?;
            }
        }
        let mut route_ids = HashSet::new();
        let mut targets = HashSet::new();
        for r in &self.routes {
            validate_label(&r.id)?;
            ensure!(route_ids.insert(&r.id), "Duplicate route ID");
            validate_label(&r.public_model)?;
            validate_label(&r.upstream_model)?;
            ensure!(
                ids.contains(&r.provider_id),
                "Route references a missing provider"
            );
            ensure!(
                targets.insert((&r.public_model, &r.provider_id, &r.upstream_model)),
                "Duplicate model route"
            );
        }
        Ok(())
    }

    pub fn accepts_gateway_key(&self, supplied: &str) -> Result<bool> {
        let key = resolve_secret(&self.gateway_key)?;
        Ok(constant_time_equal(supplied.as_bytes(), key.as_bytes()))
    }

    pub fn resolve_environment(mut self) -> Result<Self> {
        self.gateway_key = resolve_secret(&self.gateway_key)?;
        for p in &mut self.providers {
            if p.oauth_account.is_none() {
                p.api_key = resolve_secret(&p.api_key)?;
            }
        }
        self.validate()?;
        Ok(self)
    }
}

fn validate_label(s: &str) -> Result<()> {
    ensure!(
        !s.trim().is_empty() && s.len() <= 256 && !s.chars().any(char::is_control),
        "Names and IDs must be nonempty, at most 256 bytes, without control characters"
    );
    Ok(())
}

fn validate_secret(s: &str) -> Result<()> {
    ensure!(
        !s.is_empty() && s.len() <= 8192 && !s.chars().any(char::is_control),
        "API key is empty, too long or contains control characters"
    );
    if let Some(name) = s.strip_prefix("env:") {
        ensure!(
            !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'),
            "Invalid environment variable name"
        );
    }
    Ok(())
}

pub(crate) fn resolve_secret(value: &str) -> Result<String> {
    if let Some(name) = value.strip_prefix("env:") {
        let resolved = std::env::var(name)
            .with_context(|| format!("Required environment variable {name} is not set"))?;
        if resolved.starts_with("env:") {
            bail!("An environment secret cannot contain another environment reference");
        }
        validate_secret(&resolved)?;
        Ok(resolved)
    } else {
        Ok(value.into())
    }
}

pub fn constant_time_equal(left: &[u8], right: &[u8]) -> bool {
    let mut difference = left.len() ^ right.len();
    for (i, byte) in right.iter().enumerate() {
        difference |= (*byte ^ left.get(i).copied().unwrap_or(0)) as usize;
    }
    difference == 0
}

pub fn random_id(bytes: usize) -> Result<String> {
    let mut data = vec![0_u8; bytes];
    SystemRandom::new()
        .fill(&mut data)
        .map_err(|_| anyhow::anyhow!("System random generator failed"))?;
    Ok(data.iter().map(|b| format!("{b:02x}")).collect())
}

/// `KUROUTER_<name>`. The project used to be called ApiRouter, installations from
/// that time keep their variables, data directory and database file.
pub fn env(name: &str) -> Option<std::ffi::OsString> {
    std::env::var_os(format!("KUROUTER_{name}"))
        .or_else(|| std::env::var_os(format!("APIROUTER_{name}")))
}

/// Where the servers listen. `KUROUTER_LISTEN=0.0.0.0` opens them to a container
/// network. Everything on this machine still reaches them on the loopback address,
/// so a single other interface is not accepted.
pub fn listen_address() -> Result<Ipv4Addr> {
    parse_listen(env("LISTEN").as_deref())
}
fn parse_listen(value: Option<&std::ffi::OsStr>) -> Result<Ipv4Addr> {
    match value.map(|v| v.to_str()) {
        None | Some(Some("" | "127.0.0.1")) => Ok(Ipv4Addr::LOCALHOST),
        Some(Some("0.0.0.0")) => Ok(Ipv4Addr::UNSPECIFIED),
        _ => bail!("KUROUTER_LISTEN 只能是 127.0.0.1 或 0.0.0.0"),
    }
}

/// The database of a data directory, whether it exists yet or not.
pub fn database(directory: &Path) -> PathBuf {
    let path = directory.join("kurouter.db");
    let old = directory.join("apirouter.db");
    if !path.exists() && old.exists() { old } else { path }
}

pub fn data_dir() -> PathBuf {
    if let Some(dir) = env("DATA_DIR") {
        return dir.into();
    }
    let pick = |base: PathBuf, name: &str, old: &str| {
        let (path, old) = (base.join(name), base.join(old));
        if !database(&path).exists() && database(&old).exists() { old } else { path }
    };
    #[cfg(windows)]
    if let Some(dir) = std::env::var_os("LOCALAPPDATA") {
        return pick(dir.into(), "Kurouter", "ApiRouter");
    }
    #[cfg(not(windows))]
    {
        if let Some(dir) = std::env::var_os("XDG_DATA_HOME") {
            return pick(dir.into(), "kurouter", "apirouter");
        }
        if let Some(dir) = std::env::var_os("HOME") {
            return pick(PathBuf::from(dir).join(".local/share"), "kurouter", "apirouter");
        }
    }
    PathBuf::from(".kurouter")
}

#[cfg(test)]
mod checks {
    use super::*;

    #[test]
    fn listens_locally_unless_opened() {
        let listen = |v: &str| parse_listen(Some(v.as_ref())).ok();
        assert_eq!(parse_listen(None).unwrap(), Ipv4Addr::LOCALHOST);
        assert_eq!(listen(""), Some(Ipv4Addr::LOCALHOST));
        assert_eq!(listen("127.0.0.1"), Some(Ipv4Addr::LOCALHOST));
        assert_eq!(listen("0.0.0.0"), Some(Ipv4Addr::UNSPECIFIED));
        for wrong in ["192.168.1.2", "::", "true", "0.0.0.0:8317"] {
            assert_eq!(listen(wrong), None, "{wrong}");
        }
    }
}
