//! JSON account credentials, compatible with Antigravity-Manager account exports.
use crate::oauth::types::{Account, unix_time};
use crate::{AppConfig, Provider, Route, Snapshot, Store};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fs::{self, OpenOptions},
    io::{Read, Write},
    path::Path,
};

const LIMIT: usize = 16 * 1024 * 1024;

#[derive(Default, Clone)]
pub struct Selection {
    pub accounts: Vec<String>,
    pub providers: Vec<String>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Bundle {
    version: u8,
    created_at: u64,
    pub(crate) accounts: Vec<Account>,
    pub(crate) providers: Vec<Provider>,
    pub(crate) routes: Vec<Route>,
    #[serde(skip)]
    pending: HashSet<String>,
}

pub struct Item {
    pub id: String,
    pub name: String,
    pub detail: String,
    pub official: bool,
    pub models: usize,
    pub duplicate: bool,
}

pub struct ImportResult {
    pub snapshot: Snapshot,
    pub accounts_added: usize,
    pub providers_added: usize,
    pub routes_added: usize,
    pub skipped: usize,
}

/// Parsing and file I/O run on a blocking worker; preview never contacts providers.
pub fn read(path: &Path) -> Result<Bundle> {
    let file = fs::File::open(path).context("无法打开凭证文件")?;
    ensure!(file.metadata()?.is_file(), "请选择 JSON 凭证文件");
    let mut bytes = Vec::new();
    file.take((LIMIT + 1) as u64)
        .read_to_end(&mut bytes)
        .context("无法读取凭证文件")?;
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| anyhow::anyhow!("请选择 JSON 或文本凭证，不再使用 .arcred 加密文件"))?;
    parse(text)
}

/// Accept exported account arrays, a single account, or Antigravity refresh tokens.
pub fn parse(text: &str) -> Result<Bundle> {
    ensure!(text.len() <= LIMIT, "凭证内容超过 16 MiB 上限");
    let text = text.trim().trim_start_matches('\u{feff}').trim();
    let value: serde_json::Value = if text.starts_with('[') || text.starts_with('{') {
        serde_json::from_str(text).map_err(|_| anyhow::anyhow!("JSON 格式不正确"))?
    } else {
        let tokens: Vec<_> = text.split_whitespace().collect();
        ensure!(
            !tokens.is_empty() && tokens.len() <= 128,
            "请粘贴账号 JSON 或 Antigravity Refresh Token"
        );
        ensure!(
            tokens.iter().all(|t| google_token(t)),
            "请粘贴账号 JSON 或以 1// 开头的 Antigravity Refresh Token"
        );
        serde_json::Value::Array(
            tokens
                .into_iter()
                .map(|t| serde_json::json!({"refresh_token": t}))
                .collect(),
        )
    };
    let entries = match value {
        serde_json::Value::Array(entries) => entries,
        serde_json::Value::Object(mut object) if object.contains_key("accounts") => {
            // Accept older Kurouter JSON bundles without requiring that wrapper for exports.
            if object.contains_key("version")
                && object.contains_key("providers")
                && object.contains_key("routes")
            {
                let bundle: Bundle = serde_json::from_value(serde_json::Value::Object(object))
                    .map_err(|_| anyhow::anyhow!("凭证内容格式不正确"))?;
                bundle.validate()?;
                return Ok(bundle);
            }
            object
                .remove("accounts")
                .and_then(|v| v.as_array().cloned())
                .context("accounts 必须为账号数组")?
        }
        value @ serde_json::Value::Object(_) => vec![value],
        _ => anyhow::bail!("凭证内容需要是账号 JSON 对象或数组"),
    };
    ensure!(
        !entries.is_empty() && entries.len() <= 256,
        "凭证列表为空或超过 256 项上限"
    );
    let mut bundle = Bundle {
        version: 1,
        created_at: unix_time(),
        accounts: Vec::new(),
        providers: Vec::new(),
        routes: Vec::new(),
        pending: HashSet::new(),
    };
    let mut seen_refresh = HashSet::new();
    for entry in entries {
        ensure!(entry.is_object(), "凭证条目必须为 JSON 对象");
        if entry["type"].as_str() == Some("api") {
            let provider: Provider = serde_json::from_value(entry["provider"].clone())
                .map_err(|_| anyhow::anyhow!("API 供应商凭证格式不正确"))?;
            ensure!(
                provider.oauth_account.is_none(),
                "API 供应商条目不能包含官方账号引用"
            );
            bundle.providers.push(provider);
            if let Some(routes) = entry.get("routes") {
                bundle.routes.extend(
                    serde_json::from_value::<Vec<Route>>(routes.clone())
                        .map_err(|_| anyhow::anyhow!("模型路由格式不正确"))?,
                );
            }
            continue;
        }
        let mut account: Account;
        let complete = entry.get("subject").is_some()
            && entry.get("client_id").is_some()
            && entry.get("kind").is_some();
        if complete {
            account = serde_json::from_value(entry.clone())
                .map_err(|_| anyhow::anyhow!("官方账号 JSON 缺少必要字段"))?;
            account.revision = 0;
            account.earliest_refresh_at = 0;
        } else {
            let kind = entry
                .get("kind")
                .or_else(|| entry.get("type"))
                .and_then(|v| v.as_str());
            ensure!(
                kind.is_none_or(|k| k.eq_ignore_ascii_case("antigravity")),
                "ChatGPT 凭证需包含完整授权信息，请使用 Kurouter 导出的 JSON 或官方登录"
            );
            let token = entry
                .get("refresh_token")
                .or_else(|| entry.get("token").and_then(|v| v.get("refresh_token")))
                .and_then(|v| v.as_str())
                .context("账号 JSON 缺少 refresh_token")?;
            ensure!(google_token(token), "Antigravity Refresh Token 格式不正确");
            if !seen_refresh.insert(token.to_owned()) {
                continue;
            }
            let id = crate::config::random_id(16)?;
            let email = entry
                .get("email")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_owned();
            account = Account {
                id: id.clone(),
                kind: crate::oauth::AccountKind::Antigravity,
                subject: format!("pending:{id}"),
                email,
                name: "Antigravity 账号（待验证）".into(),
                client_id: "pending".into(),
                project_id: None,
                enabled: true,
                needs_login: false,
                scope: String::new(),
                access_token: String::new(),
                refresh_token: token.into(),
                id_token: String::new(),
                expires_at: 0,
                earliest_refresh_at: 0,
                revision: 0,
            };
            bundle.pending.insert(id);
        }
        let mut providers = match entry.get("providers") {
            Some(value) => serde_json::from_value::<Vec<Provider>>(value.clone())
                .map_err(|_| anyhow::anyhow!("官方账号供应商配置格式不正确"))?,
            None => Vec::new(),
        };
        let routes = match entry.get("routes") {
            Some(value) => serde_json::from_value::<Vec<Route>>(value.clone())
                .map_err(|_| anyhow::anyhow!("模型路由格式不正确"))?,
            None => Vec::new(),
        };
        ensure!(
            providers
                .iter()
                .all(|p| p.oauth_account.as_deref() == Some(&account.id)),
            "账号条目包含其他账号或 API 供应商配置"
        );
        let provider_ids: HashSet<_> = providers.iter().map(|p| p.id.as_str()).collect();
        ensure!(
            routes
                .iter()
                .all(|r| provider_ids.contains(r.provider_id.as_str())),
            "账号条目包含无关联的模型路由"
        );
        if providers.is_empty() {
            let (protocol, base) = match account.kind {
                crate::oauth::AccountKind::Antigravity => {
                    (crate::Protocol::Gemini, crate::oauth::ANTIGRAVITY_BASE)
                }
                crate::oauth::AccountKind::Chatgpt => {
                    (crate::Protocol::Responses, crate::oauth::CHATGPT_BASE)
                }
            };
            providers.push(Provider {
                id: crate::config::random_id(8)?,
                name: format!(
                    "{} · {}",
                    account.kind.label(),
                    if account.email.is_empty() {
                        "待验证账号"
                    } else {
                        &account.email
                    }
                ),
                protocol,
                protocols: Vec::new(),
                base_url: base.into(),
                api_key: String::new(),
                enabled: account.enabled,
                bearer_auth: false,
                oauth_account: Some(account.id.clone()),
            });
        }
        bundle.accounts.push(account);
        bundle.providers.extend(providers);
        bundle.routes.extend(routes);
    }
    bundle.validate()?;
    Ok(bundle)
}

fn google_token(token: &str) -> bool {
    token.starts_with("1//")
        && (4..=32768).contains(&token.len())
        && token[3..]
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn encode(bundle: &Bundle) -> Result<Vec<u8>> {
    let mut entries = Vec::new();
    for account in &bundle.accounts {
        let mut value = serde_json::to_value(account).context("无法编码账号凭证")?;
        let providers: Vec<_> = bundle
            .providers
            .iter()
            .filter(|p| p.oauth_account.as_deref() == Some(&account.id))
            .collect();
        let ids: HashSet<_> = providers.iter().map(|p| p.id.as_str()).collect();
        let routes: Vec<_> = bundle
            .routes
            .iter()
            .filter(|r| ids.contains(r.provider_id.as_str()))
            .collect();
        if !providers.is_empty() {
            value["providers"] = serde_json::to_value(providers)?;
        }
        if !routes.is_empty() {
            value["routes"] = serde_json::to_value(routes)?;
        }
        entries.push(value);
    }
    for provider in bundle
        .providers
        .iter()
        .filter(|p| p.oauth_account.is_none())
    {
        let routes: Vec<_> = bundle
            .routes
            .iter()
            .filter(|r| r.provider_id == provider.id)
            .collect();
        entries.push(serde_json::json!({"type":"api", "provider":provider, "routes":routes}));
    }
    let bytes = serde_json::to_vec_pretty(&entries).context("无法编码 JSON 凭证")?;
    ensure!(bytes.len() <= LIMIT, "凭证文件超过 16 MiB 上限");
    Ok(bytes)
}

fn write(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path).map_err(|e| match e.kind() {
        std::io::ErrorKind::AlreadyExists => anyhow::anyhow!("文件已存在，请换一个文件名"),
        _ => anyhow::anyhow!("无法创建凭证文件，请检查目录和写入权限"),
    })?;
    if file.write_all(bytes).and_then(|_| file.sync_all()).is_err() {
        drop(file);
        let _ = fs::remove_file(path);
        anyhow::bail!("写入凭证文件失败");
    }
    Ok(())
}

impl Bundle {
    fn validate(&self) -> Result<()> {
        ensure!(self.version == 1, "不支持此凭证文件版本");
        ensure!(self.accounts.len() <= 128, "凭证文件超过 128 个账号上限");
        let mut ids = HashSet::new();
        let mut identities = HashSet::new();
        for account in &self.accounts {
            account
                .validate()
                .map_err(|_| anyhow::anyhow!("官方账号凭证格式不正确"))?;
            ensure!(ids.insert(account.id.as_str()), "凭证文件包含重复账号");
            ensure!(
                identities.insert((account.kind as u8, &account.subject, &account.client_id)),
                "凭证文件包含重复授权"
            );
            ensure!(
                !account.access_token.is_empty() || !account.refresh_token.is_empty(),
                "官方账号缺少授权凭证"
            );
            for label in [
                &account.id,
                &account.subject,
                &account.email,
                &account.name,
                &account.client_id,
            ] {
                ensure!(
                    !label.chars().any(char::is_control),
                    "官方账号标识包含无效字符"
                );
            }
            if let Some(project) = &account.project_id {
                ensure!(
                    !project.is_empty()
                        && project.len() <= 512
                        && !project.chars().any(char::is_control),
                    "官方账号项目标识不正确"
                );
            }
        }
        let mut config = AppConfig {
            gateway_key: "credential-validation-placeholder".into(),
            settings: Default::default(),
            providers: self.providers.clone(),
            routes: self.routes.clone(),
            official_models: vec![],
        };
        // The same validation boundary as manually configured suppliers and routes.
        config
            .validate()
            .map_err(|_| anyhow::anyhow!("凭证文件的供应商或模型配置不正确"))?;
        for provider in &mut config.providers {
            if let Some(id) = &provider.oauth_account {
                let account = self
                    .accounts
                    .iter()
                    .find(|a| &a.id == id)
                    .context("官方供应商缺少关联账号")?;
                let expected = match account.kind {
                    crate::oauth::AccountKind::Antigravity => crate::Protocol::Gemini,
                    crate::oauth::AccountKind::Chatgpt => crate::Protocol::Responses,
                };
                ensure!(provider.protocol == expected, "官方账号与供应商协议不匹配");
            }
        }
        Ok(())
    }

    pub async fn prepare(
        self,
        selected: &Selection,
        oauth: &crate::oauth::Accounts,
    ) -> Result<Self> {
        let mut bundle = self.selected(selected)?;
        tokio::time::timeout(std::time::Duration::from_secs(180), async {
            for account in &mut bundle.accounts {
                if bundle.pending.contains(&account.id) {
                    let mut verified = oauth.import_antigravity(&account.refresh_token).await?;
                    verified.id = account.id.clone();
                    *account = verified;
                    for provider in bundle
                        .providers
                        .iter_mut()
                        .filter(|p| p.oauth_account.as_deref() == Some(&account.id))
                    {
                        provider.name = format!("Antigravity · {}", account.email);
                    }
                }
            }
            Ok::<_, anyhow::Error>(())
        })
        .await
        .map_err(|_| anyhow::anyhow!("账号验证超时，请重试或减少一次导入的数量"))??;
        bundle.pending.clear();
        bundle.validate()?;
        Ok(bundle)
    }

    pub fn items(&self) -> Vec<Item> {
        let mut items = Vec::new();
        for account in &self.accounts {
            let ids: HashSet<_> = self
                .providers
                .iter()
                .filter(|p| p.oauth_account.as_deref() == Some(&account.id))
                .map(|p| p.id.as_str())
                .collect();
            items.push(Item {
                id: account.id.clone(),
                name: if account.email.is_empty() {
                    account.name.clone()
                } else {
                    account.email.clone()
                },
                detail: account.kind.label().into(),
                official: true,
                models: self
                    .routes
                    .iter()
                    .filter(|r| ids.contains(r.provider_id.as_str()))
                    .count(),
                duplicate: false,
            });
        }
        for provider in self.providers.iter().filter(|p| p.oauth_account.is_none()) {
            items.push(Item {
                id: provider.id.clone(),
                name: provider.name.clone(),
                detail: provider.protocol_labels(),
                official: false,
                models: self
                    .routes
                    .iter()
                    .filter(|r| r.provider_id == provider.id)
                    .count(),
                duplicate: false,
            });
        }
        items
    }

    fn selected(mut self, selected: &Selection) -> Result<Self> {
        self.accounts.retain(|a| selected.accounts.contains(&a.id));
        self.pending.retain(|id| selected.accounts.contains(id));
        self.providers.retain(|p| match &p.oauth_account {
            Some(id) => selected.accounts.contains(id),
            None => selected.providers.contains(&p.id),
        });
        let ids: HashSet<_> = self.providers.iter().map(|p| p.id.as_str()).collect();
        self.routes.retain(|r| ids.contains(r.provider_id.as_str()));
        ensure!(
            !self.accounts.is_empty() || !self.providers.is_empty(),
            "请至少选择一个账号或供应商"
        );
        self.validate()?;
        Ok(self)
    }
}

pub(crate) fn same_account(a: &Account, b: &Account) -> bool {
    a.kind == b.kind
        && (a.subject == b.subject && a.client_id == b.client_id
            || !a.refresh_token.is_empty() && a.refresh_token == b.refresh_token)
}
pub(crate) fn same_supplier(a: &Provider, b: &Provider) -> bool {
    a.oauth_account.is_none()
        && b.oauth_account.is_none()
        && (a.id == b.id
            || (a.base_url.trim_end_matches('/') == b.base_url.trim_end_matches('/')
                && a.api_key == b.api_key
                && a.protocol == b.protocol
                && a.protocols == b.protocols))
}

impl Store {
    pub fn credential_bundle(&self, config: &AppConfig) -> Result<Bundle> {
        let accounts = self
            .account_summaries()?
            .iter()
            .map(|s| self.account(&s.id))
            .collect::<Result<Vec<_>>>()?;
        let bundle = Bundle {
            version: 1,
            created_at: unix_time(),
            accounts,
            providers: config.providers.clone(),
            routes: config.routes.clone(),
            pending: HashSet::new(),
        };
        Ok(bundle)
    }

    pub fn credential_preview(&self, bundle: &Bundle, config: &AppConfig) -> Result<Vec<Item>> {
        let existing = self
            .account_summaries()?
            .iter()
            .map(|s| self.account(&s.id))
            .collect::<Result<Vec<_>>>()?;
        let mut items = bundle.items();
        for item in &mut items {
            item.duplicate = if item.official {
                let source = bundle.accounts.iter().find(|a| a.id == item.id).unwrap();
                existing
                    .iter()
                    .any(|a| a.id == source.id || same_account(a, source))
            } else {
                let source = bundle.providers.iter().find(|p| p.id == item.id).unwrap();
                config.providers.iter().any(|p| same_supplier(p, source))
            };
        }
        Ok(items)
    }

    pub fn export_credentials(
        &self,
        config: &AppConfig,
        selected: &Selection,
        path: &Path,
    ) -> Result<usize> {
        let mut bundle = self.credential_bundle(config)?.selected(selected)?;
        for provider in &mut bundle.providers {
            if provider.oauth_account.is_none() {
                provider.api_key = crate::config::resolve_secret(&provider.api_key)
                    .map_err(|_| anyhow::anyhow!("选中的供应商环境变量密钥不可用"))?;
            }
        }
        let count = bundle.accounts.len()
            + bundle
                .providers
                .iter()
                .filter(|p| p.oauth_account.is_none())
                .count();
        write(path, &encode(&bundle)?)?;
        Ok(count)
    }

    pub fn import_credentials(
        &self,
        mut config: AppConfig,
        expected_revision: i64,
        bundle: Bundle,
        selected: &Selection,
    ) -> Result<ImportResult> {
        let bundle = bundle.selected(selected)?;
        ensure!(
            bundle.pending.is_empty(),
            "请先验证待导入的 Antigravity 账号"
        );
        self.commit_credentials(expected_revision, &mut config, bundle)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Capabilities, Protocol,
        config::random_id,
        oauth::{ANTIGRAVITY_BASE, AccountKind, CHATGPT_BASE},
    };
    struct Fixture(std::path::PathBuf);
    impl Fixture {
        fn new() -> Self {
            Self(std::env::temp_dir().join(format!(
                "kurouter-credential-test-{}",
                random_id(12).unwrap()
            )))
        }
        fn store(&self, name: &str) -> Store {
            Store::open(&self.0.join(name)).unwrap()
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn source(store: &Store) -> AppConfig {
        let mut config = store.load().unwrap().config;
        config.providers.push(Provider {
            id: "api-source".into(),
            name: "Fixture supplier".into(),
            protocol: Protocol::Openai,
            protocols: vec![Protocol::Openai, Protocol::Claude],
            base_url: "https://example.invalid/v1".into(),
            api_key: "fake-supplier-credential-for-test".into(),
            enabled: true,
            bearer_auth: false,
            oauth_account: None,
        });
        for (id, kind, protocol, base) in [
            (
                "antigravity-source",
                AccountKind::Antigravity,
                Protocol::Gemini,
                ANTIGRAVITY_BASE,
            ),
            (
                "chatgpt-source",
                AccountKind::Chatgpt,
                Protocol::Responses,
                CHATGPT_BASE,
            ),
        ] {
            let account = Account {
                id: id.into(),
                kind,
                subject: format!("subject-{id}"),
                email: format!("{id}@example.invalid"),
                name: "Fixture account".into(),
                client_id: "fixture-client".into(),
                project_id: (kind == AccountKind::Antigravity).then(|| "fixture-project".into()),
                enabled: true,
                needs_login: false,
                scope: "openid chatgpt.tokens.use.direct".into(),
                access_token: "fake-access-for-unit-test".into(),
                refresh_token: format!("fake-refresh-for-{id}"),
                id_token: String::new(),
                expires_at: unix_time() + 3600,
                earliest_refresh_at: 0,
                revision: -1,
            };
            store.save_account(&account).unwrap();
            config.providers.push(Provider {
                id: format!("provider-{id}"),
                name: kind.label().into(),
                protocol,
                protocols: vec![],
                base_url: base.into(),
                api_key: String::new(),
                enabled: true,
                bearer_auth: true,
                oauth_account: Some(id.into()),
            });
        }
        for (i, provider) in config.providers.iter().enumerate() {
            config.routes.push(Route {
                id: format!("route-{i}"),
                public_model: format!("public-{i}"),
                provider_id: provider.id.clone(),
                upstream_model: format!("upstream-{i}"),
                priority: 10,
                enabled: true,
                capabilities: Capabilities::default(),
            });
        }
        config
    }
    fn all(bundle: &Bundle) -> Selection {
        Selection {
            accounts: bundle.accounts.iter().map(|a| a.id.clone()).collect(),
            providers: bundle
                .providers
                .iter()
                .filter(|p| p.oauth_account.is_none())
                .map(|p| p.id.clone())
                .collect(),
        }
    }

    #[test]
    fn portable_roundtrip_remaps_links_preserves_local_key_and_skips_duplicates() {
        let fixture = Fixture::new();
        let source_store = fixture.store("source");
        let config = source(&source_store);
        let bundle = source_store.credential_bundle(&config).unwrap();
        let selected = all(&bundle);
        let path = fixture.0.join("transfer.json");
        assert_eq!(
            source_store
                .export_credentials(&config, &selected, &path)
                .unwrap(),
            3
        );
        let bytes = fs::read(&path).unwrap();
        for secret in [
            "fake-supplier-credential-for-test",
            "fake-access-for-unit-test",
            "fake-refresh-for-chatgpt-source",
        ] {
            assert!(bytes.windows(secret.len()).any(|w| w == secret.as_bytes()));
        }
        assert!(
            !bytes
                .windows(config.gateway_key.len())
                .any(|w| w == config.gateway_key.as_bytes())
        );
        let dest = fixture.store("destination");
        let before = dest.load().unwrap();
        let local_key = before.config.gateway_key.clone();
        let imported = dest
            .import_credentials(
                before.config,
                before.revision,
                read(&path).unwrap(),
                &selected,
            )
            .unwrap();
        assert_eq!(
            (
                imported.accounts_added,
                imported.providers_added,
                imported.routes_added
            ),
            (2, 3, 3)
        );
        assert_eq!(imported.snapshot.config.gateway_key, local_key);
        for provider in &imported.snapshot.config.providers {
            assert!(!config.providers.iter().any(|p| p.id == provider.id));
            if let Some(id) = &provider.oauth_account {
                assert!(dest.account(id).is_ok());
            }
        }
        for route in &imported.snapshot.config.routes {
            assert!(
                imported
                    .snapshot
                    .config
                    .providers
                    .iter()
                    .any(|p| p.id == route.provider_id)
            );
        }
        let again = dest
            .import_credentials(
                imported.snapshot.config,
                imported.snapshot.revision,
                read(&path).unwrap(),
                &selected,
            )
            .unwrap();
        assert_eq!(
            (
                again.accounts_added,
                again.providers_added,
                again.routes_added,
                again.skipped
            ),
            (0, 0, 0, 3)
        );
        assert_eq!(dest.account_summaries().unwrap().len(), 2);
        assert_eq!(again.snapshot.config.providers.len(), 3);
        assert_eq!(again.snapshot.config.routes.len(), 3);
        // Removing accounts commits config cleanup too, while preserving their pool definitions.
        for account in dest.account_summaries().unwrap() {
            dest.delete_account(&account.id).unwrap();
        }
        let cleared = dest.load().unwrap();
        assert!(dest.account_summaries().unwrap().is_empty());
        assert_eq!(cleared.config.providers.len(), 1);
        assert_eq!(cleared.config.routes.len(), 1);
        assert_eq!(cleared.config.official_models.len(), 2);
        cleared.config.validate().unwrap();
        // The configuration before that still names one of them.
        let back = dest.restore_previous(cleared.revision).unwrap().config;
        assert!(back.providers.iter().all(|p| p.oauth_account.is_none()));
        assert!(back.routes.iter().all(|r| back.providers.iter().any(|p| p.id == r.provider_id)));
    }

    #[test]
    fn antigravity_json_and_token_import_are_bounded_and_preview_is_offline() {
        let bundle = parse(
            r#"[{"email":"fixture@example.invalid","refresh_token":"1//fake_fixture_token"}]"#,
        )
        .unwrap();
        assert_eq!(bundle.accounts.len(), 1);
        assert_eq!(bundle.providers.len(), 1);
        assert_eq!(bundle.pending.len(), 1);
        assert!(bundle.accounts[0].access_token.is_empty());
        let bare = parse("1//fake_fixture_token\n1//fake_fixture_token").unwrap();
        assert_eq!(bare.accounts.len(), 1);
        let nested = parse(r#"{"email":"fixture@example.invalid","token":{"refresh_token":"1//fake_fixture_token"}}"#).unwrap();
        assert_eq!(nested.accounts.len(), 1);
        assert!(parse(r#"[{"refresh_token":"not-a-google-token"}]"#).is_err());
        assert!(parse(r#"{"type":"chatgpt","refresh_token":"1//fake_fixture_token"}"#).is_err());
        assert!(parse(&"x".repeat(LIMIT + 1)).is_err());
        let fixture = Fixture::new();
        let store = fixture.store("source");
        let config = source(&store);
        let selected = all(&store.credential_bundle(&config).unwrap());
        let path = fixture.0.join("transfer.json");
        store.export_credentials(&config, &selected, &path).unwrap();
        let before = fs::read(&path).unwrap();
        let value: serde_json::Value = serde_json::from_slice(&before).unwrap();
        assert!(value.is_array());
        assert!(
            value
                .as_array()
                .unwrap()
                .iter()
                .any(|a| a.get("email").is_some() && a.get("refresh_token").is_some())
        );
        assert!(store.export_credentials(&config, &selected, &path).is_err());
        assert_eq!(before, fs::read(&path).unwrap());
        fs::write(&path, b"[broken-json]").unwrap();
        assert!(read(&path).is_err());
    }

    #[test]
    fn selecting_one_supplier_excludes_other_credentials_and_models() {
        let fixture = Fixture::new();
        let store = fixture.store("source");
        let config = source(&store);
        let selected = Selection {
            accounts: vec![],
            providers: vec!["api-source".into()],
        };
        let path = fixture.0.join("only-supplier.json");
        assert_eq!(
            store.export_credentials(&config, &selected, &path).unwrap(),
            1
        );
        let bundle = read(&path).unwrap();
        assert!(bundle.accounts.is_empty());
        assert_eq!(bundle.providers.len(), 1);
        assert_eq!(bundle.routes.len(), 1);
        assert_eq!(
            bundle.providers[0].protocols,
            vec![Protocol::Openai, Protocol::Claude]
        );
    }

    #[test]
    fn failed_import_rolls_back_accounts_routes_and_configuration() {
        let fixture = Fixture::new();
        let source_store = fixture.store("source");
        let config = source(&source_store);
        let bundle = source_store.credential_bundle(&config).unwrap();
        let selected = all(&bundle);
        let dest = fixture.store("destination");
        let before = dest.load().unwrap();
        let mut invalid = before.config.clone();
        invalid.settings.port = 0;
        assert!(
            dest.import_credentials(invalid, before.revision, bundle.clone(), &selected)
                .is_err()
        );
        assert!(dest.account_summaries().unwrap().is_empty());
        let after = dest.load().unwrap();
        assert_eq!(after.revision, before.revision);
        assert!(after.config == before.config);
        dest.save(&after.config, after.revision).unwrap();
        assert!(
            dest.import_credentials(before.config, before.revision, bundle, &selected)
                .is_err()
        );
        assert!(dest.account_summaries().unwrap().is_empty());
        assert!(dest.load().unwrap().config.providers.is_empty());
    }
}
