//! Official browser authorization. Account credentials are kept out of gateway configuration.
mod callback;
mod catalog;
mod chatgpt;
mod chatgpt_quota;
#[cfg(test)]
mod checks;
mod diagnostics;
mod google;
mod importing;
pub(crate) use importing::{cpa_account, known_free};
pub(crate) mod inference;
mod oidc;
pub(crate) mod types;

use crate::{Store, config::random_id};
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
pub use callback::PendingLogin;
use futures_util::StreamExt;
use ring::digest::{SHA256, digest};
use serde::Deserialize;
use serde_json::Value;
use std::{sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;
use types::Account;
pub use types::{AccountKind, AccountSummary, unix_time};

const OPENAI_TOKEN: &str = "https://auth.openai.com/api/accounts/oauth/token";
pub const CHATGPT_BASE: &str = "https://chatgpt.com/backend-api/codex";
pub const CHATGPT_DIRECT_BASE: &str = "https://api.openai.com/v1";
pub const ANTIGRAVITY_BASE: &str = "https://daily-cloudcode-pa.googleapis.com";
const RESOURCE: &str = "https://api.openai.com/v1";

#[derive(Clone)]
pub struct Accounts {
    pub(crate) store: Arc<Store>,
    pub(crate) client: reqwest::Client,
    pub(crate) no_refresh: bool,
    packages: Arc<std::sync::RwLock<Option<std::sync::Weak<crate::plugins::Plugins>>>>,
    pub(crate) followed: Arc<std::sync::RwLock<std::collections::BTreeMap<String, GrantSource>>>,
    rotations: Arc<tokio::sync::RwLock<()>>,
}

// 只有 Linux 能跟随 CPA，其他系统上这部分用不到。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Clone)]
pub(crate) enum GrantSource {
    Original(Option<(i64, String, u64)>),
    Local { identity: Vec<u8>, confirmed: bool },
}
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
impl GrantSource {
    pub(crate) fn pause(&mut self) {
        match self {
            Self::Original(overlay) => *overlay = None,
            Self::Local { confirmed, .. } => *confirmed = false,
        }
    }
}

pub use catalog::{
    AccountModel, AccountModelSource, antigravity_model_presets, merge_account_models,
};
pub use diagnostics::{AccountQuota, ConnectionCheck, QuotaCredits, QuotaMetric};

pub(crate) struct Credential {
    pub kind: AccountKind,
    pub access_token: String,
    pub project_id: Option<String>,
    pub chatgpt_account_id: Option<String>,
    pub chatgpt_codex: bool,
    pub can_infer: bool,
    pub generation: [u8; 32],
}

pub(crate) fn token_generation(access: &str) -> [u8; 32] {
    digest(&SHA256, access.as_bytes())
        .as_ref()
        .try_into()
        .expect("SHA256 length")
}
impl From<Account> for Credential {
    fn from(account: Account) -> Self {
        let can_infer = account.summary().can_infer;
        let chatgpt_account_id = (account.kind == AccountKind::Chatgpt)
            .then(|| chatgpt_quota::account_id(&account.access_token, &account.id_token))
            .flatten();
        Self {
            generation: token_generation(&account.access_token),
            kind: account.kind,
            access_token: account.access_token,
            project_id: account.project_id,
            chatgpt_account_id,
            chatgpt_codex: account.kind == AccountKind::Chatgpt
                && account.client_id == chatgpt::CLIENT_ID,
            can_infer,
        }
    }
}

#[derive(Deserialize)]
struct Tokens {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    id_token: Option<String>,
    expires_in: u64,
    token_type: String,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    earliest_refresh_at: Option<u64>,
}

#[derive(Debug)]
struct LoginError {
    status: u16,
    invalidated: bool,
}
impl std::fmt::Display for LoginError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.invalidated {
            write!(f, "授权已失效，请重新登录官方账号")
        } else if self.status == 401 {
            write!(f, "官方登录凭据被拒绝（HTTP 401），请重新登录该账号")
        } else {
            write!(
                f,
                "官方服务返回 HTTP {}，请稍后重试或检查账号权限",
                self.status
            )
        }
    }
}
impl std::error::Error for LoginError {}

impl Accounts {
    pub fn new(store: Arc<Store>) -> Result<Arc<Self>> {
        Self::managed(store, false)
    }

    pub fn managed(store: Arc<Store>, no_refresh: bool) -> Result<Arc<Self>> {
        let proxy = store.cpa_context()?.proxy;
        // A standalone command has no evidence that CPA has released a grant.
        // Only bind + a successful observer snapshot can enable these rows.
        let locked = store
            .transfers(&store.connect()?)?
            .into_keys()
            .map(|id| (id, GrantSource::Original(None)))
            .collect();
        Ok(Arc::new(Self {
            store,
            client: crate::gateway::http_client_for(&proxy)?,
            no_refresh,
            followed: Arc::new(std::sync::RwLock::new(locked)),
            rotations: Default::default(),
            packages: Default::default(),
        }))
    }

    pub fn channels(&self, plugins: &Arc<crate::plugins::Plugins>) {
        *self.packages.write().unwrap() = Some(Arc::downgrade(plugins));
    }
    pub(crate) fn channel_enabled(&self, kind: AccountKind) -> bool {
        self.packages
            .read()
            .unwrap()
            .as_ref()
            .is_none_or(|w| w.upgrade().is_some_and(|p| p.official_enabled(kind)))
    }
    pub fn managed_here(&self, id: &str) -> bool {
        match self.followed.read().unwrap().get(id) {
            Some(GrantSource::Local { confirmed, .. }) => *confirmed,
            Some(GrantSource::Original(_)) => false,
            None => !self.no_refresh,
        }
    }
    pub fn following(&self, id: &str) -> bool {
        matches!(
            self.followed.read().unwrap().get(id),
            Some(GrantSource::Original(_))
        )
    }
    pub fn ownership_blocked(&self, id: &str) -> bool {
        matches!(
            self.followed.read().unwrap().get(id),
            Some(GrantSource::Local {
                confirmed: false,
                ..
            })
        )
    }
    // Re-read the durable ownership decision inside the send transaction.
    // A worker can span a handoff performed while the manager is stopped.
    pub(crate) fn response_enabled(&self, db: &rusqlite::Connection, id: &str) -> Result<bool> {
        let Some(row) = self.store.response_grant(db, id)? else {
            return Ok(false);
        };
        let a = &row.account;
        if !a.enabled || a.kind != AccountKind::Chatgpt {
            return Ok(false);
        }
        ensure!(row.pending_identity.is_none(), "账号身份核验仍在进行");
        Ok(match self.followed.read().unwrap().get(id) {
            Some(GrantSource::Local {
                identity,
                confirmed,
            }) => {
                *confirmed
                    && !a.needs_login
                    && row
                        .transfer
                        .as_ref()
                        .is_some_and(|b| b.owned && b.identity == *identity)
            }
            Some(GrantSource::Original(Some((revision, _, expires)))) => {
                *revision == a.revision
                    && *expires > unix_time()
                    && !row.transfer.is_some_and(|b| b.owned)
            }
            Some(GrantSource::Original(None)) => false,
            None => row.transfer.is_none() && !a.needs_login,
        })
    }
    pub async fn drain_rotations(&self) {
        let _drained = self.rotations.write().await;
    }

    fn apply_projection(&self, a: &mut Account) {
        let grants = self.followed.read().unwrap();
        let Some(grant) = grants.get(&a.id) else {
            return;
        };
        match grant {
            GrantSource::Local {
                confirmed: true, ..
            } => (),
            GrantSource::Original(Some((version, access, expires)))
                if *version == a.revision && *expires > unix_time() =>
            {
                a.access_token.clone_from(access);
                a.expires_at = *expires;
                a.needs_login = false;
            }
            _ => {
                a.access_token.clear();
                a.expires_at = 0;
                a.needs_login = true;
            }
        }
    }
    pub fn summaries(&self) -> Result<Vec<AccountSummary>> {
        if self.followed.read().unwrap().is_empty() {
            return self.store.account_summaries();
        }
        self.store.read_accounts(&self.store.connect()?, |mut a| {
            self.apply_projection(&mut a);
            let mut s = a.summary();
            s.can_infer &= !s.needs_login;
            s
        })
    }
    pub async fn list(&self) -> Result<Vec<AccountSummary>> {
        let service = self.clone();
        tokio::task::spawn_blocking(move || service.summaries()).await?
    }

    pub async fn summary(&self, id: &str) -> Result<AccountSummary> {
        Ok(self.record(id).await?.summary())
    }

    pub(crate) async fn available_ids(&self) -> Result<Arc<crate::storage::AvailableAccounts>> {
        let store = self.store.clone();
        let mut result =
            tokio::task::spawn_blocking(move || store.available_account_ids()).await??;
        let followed = self.followed.read().unwrap();
        if !followed.is_empty() {
            let ids = Arc::make_mut(&mut result);
            for (id, grant) in followed.iter() {
                if matches!(
                    grant,
                    GrantSource::Local {
                        confirmed: true,
                        ..
                    }
                ) {
                    continue;
                }
                if let GrantSource::Original(Some((_, access, expires))) = grant
                    && *expires > unix_time()
                {
                    if let Some(generation) = ids.get_mut(id) {
                        *generation = token_generation(access)
                    }
                } else {
                    ids.remove(id);
                }
            }
        }
        Ok(result)
    }

    async fn record(&self, id: &str) -> Result<Account> {
        let store = self.store.clone();
        let id = id.to_owned();
        let mut a = tokio::task::spawn_blocking(move || store.account(&id)).await??;
        self.apply_projection(&mut a);
        Ok(a)
    }

    async fn save(&self, account: Account) -> Result<AccountSummary> {
        let summary = account.summary();
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || store.save_account(&account)).await??;
        Ok(summary)
    }

    async fn repairable(&self, a: &Account) -> Result<bool> {
        if !a.needs_login || !self.managed_here(&a.id) || !self.no_refresh {
            return Ok(false);
        }
        let store = self.store.clone();
        let id = a.id.clone();
        tokio::task::spawn_blocking(move || -> Result<bool> {
            Ok(store.pending_grant(&id)?.is_none())
        })
        .await?
    }

    pub async fn begin(
        &self,
        kind: AccountKind,
        previous: Option<String>,
        cancel: CancellationToken,
    ) -> Result<PendingLogin> {
        ensure!(self.channel_enabled(kind), "对应登录渠道未启用");
        let old = if let Some(id) = &previous {
            Some(self.record(id).await?)
        } else {
            None
        };
        ensure!(
            old.as_ref().is_none_or(|a| a.kind == kind),
            "账号类型不匹配"
        );
        let locked = old
            .as_ref()
            .is_some_and(|a| self.followed.read().unwrap().contains_key(&a.id));
        if let Some(a) = old.as_ref().filter(|_| locked) {
            ensure!(
                self.repairable(a).await?,
                "请勿覆盖跟随中、有效或待核验的授权"
            );
        }
        let (mut login, state) = PendingLogin::listen(kind, cancel).await?;
        login.previous_id = previous;
        login.client_id = match kind {
            AccountKind::Antigravity => google::CLIENT_ID.to_owned(),
            AccountKind::Chatgpt => chatgpt::CLIENT_ID.to_owned(),
        };
        let challenge = URL_SAFE_NO_PAD.encode(digest(&SHA256, login.verifier.as_bytes()).as_ref());
        let mut url = reqwest::Url::parse(match kind {
            AccountKind::Antigravity => "https://accounts.google.com/o/oauth2/v2/auth",
            AccountKind::Chatgpt => chatgpt::AUTH_URL,
        })?;
        {
            let mut query = url.query_pairs_mut();
            query
                .append_pair("client_id", &login.client_id)
                .append_pair("redirect_uri", &login.redirect_uri)
                .append_pair("response_type", "code")
                .append_pair("state", &state)
                .append_pair("code_challenge_method", "S256")
                .append_pair("code_challenge", &challenge);
            match kind {
                AccountKind::Antigravity => {
                    query
                        .append_pair("scope", google::SCOPES)
                        .append_pair("access_type", "offline")
                        .append_pair("prompt", "consent")
                        .append_pair("include_granted_scopes", "true");
                }
                AccountKind::Chatgpt => {
                    query
                        .append_pair("scope", chatgpt::SCOPES)
                        .append_pair("nonce", &login.nonce)
                        .append_pair("prompt", "login")
                        .append_pair("id_token_add_organizations", "true")
                        .append_pair("codex_cli_simplified_flow", "true");
                }
            }
            if let Some(old) = &old {
                query.append_pair("login_hint", &old.email);
            }
        }
        login.url = url.to_string();
        Ok(login)
    }

    pub async fn finish(&self, mut login: PendingLogin) -> Result<AccountSummary> {
        let callback = login.code().await?;
        ensure!(self.channel_enabled(login.kind), "对应登录渠道未启用");
        let mut old = if let Some(id) = &login.previous_id {
            Some(self.record(id).await?)
        } else {
            None
        };
        ensure!(
            callback
                .client_id
                .as_ref()
                .is_none_or(|id| id == &login.client_id),
            "返回的授权不属于本次登录客户端"
        );
        let client_id = login.client_id.clone();
        let mut form = vec![
            ("grant_type", "authorization_code".to_owned()),
            ("client_id", client_id.clone()),
            ("code", callback.value),
            ("redirect_uri", login.redirect_uri.clone()),
            ("code_verifier", login.verifier.clone()),
        ];
        match login.kind {
            AccountKind::Antigravity => google::client_parameter(&mut form),
            AccountKind::Chatgpt => {}
        }
        let tokens = self.token_request(login.kind, form).await?;
        let identity = match login.kind {
            AccountKind::Chatgpt => {
                oidc::validate_id(
                    &self.client,
                    tokens
                        .id_token
                        .as_deref()
                        .context("官方登录没有返回身份凭据")?,
                    &client_id,
                    Some(&login.nonce),
                )
                .await?
            }
            AccountKind::Antigravity => {
                json_request(
                    self.client
                        .get("https://www.googleapis.com/oauth2/v2/userinfo")
                        .bearer_auth(&tokens.access_token),
                )
                .await?
            }
        };
        let subject = identity
            .get("sub")
            .or_else(|| identity.get("id"))
            .and_then(Value::as_str)
            .context("官方账号缺少用户标识")?
            .to_owned();
        if let Some(old) = &old {
            ensure!(
                old.subject == subject
                    && (old.client_id == client_id
                        || (login.kind == AccountKind::Chatgpt && client_id == chatgpt::CLIENT_ID)),
                "登录返回了其他账号，请使用添加账号入口"
            );
        }
        if old.is_none() {
            let store = self.store.clone();
            let subject = subject.clone();
            let client_id = client_id.clone();
            let kind = login.kind;
            old =
                tokio::task::spawn_blocking(move || store.find_account(kind, &subject, &client_id))
                    .await??;
        }
        let repairing = old
            .as_ref()
            .is_some_and(|a| self.followed.read().unwrap().contains_key(&a.id));
        if repairing {
            let a = old.as_ref().context("交接账号缺失")?;
            ensure!(
                login.previous_id.as_ref() == Some(&a.id) && self.repairable(a).await?,
                "请勿用添加账号覆盖交接授权"
            );
        }
        let project = if login.kind == AccountKind::Antigravity {
            // OAuth identity is valid even when optional project discovery is unavailable.
            self.google_project(&tokens.access_token)
                .await
                .ok()
                .flatten()
                .or_else(|| old.as_ref().and_then(|account| account.project_id.clone()))
        } else {
            None
        };
        let account = Account {
            id: old.as_ref().map(|a| a.id.clone()).unwrap_or(random_id(16)?),
            kind: login.kind,
            subject,
            email: identity["email"]
                .as_str()
                .unwrap_or("未提供邮箱")
                .to_owned(),
            name: identity["name"]
                .as_str()
                .unwrap_or(login.kind.label())
                .to_owned(),
            client_id,
            project_id: project,
            enabled: old.as_ref().is_none_or(|a| a.enabled),
            needs_login: false,
            scope: tokens.scope.unwrap_or_else(|| {
                if login.kind == AccountKind::Antigravity {
                    google::SCOPES.into()
                } else {
                    chatgpt::SCOPES.into()
                }
            }),
            access_token: tokens.access_token,
            refresh_token: tokens
                .refresh_token
                .or_else(|| old.as_ref().map(|a| a.refresh_token.clone()))
                .context("官方登录未授权持续访问，请重新登录并同意授权")?,
            id_token: tokens.id_token.unwrap_or_default(),
            expires_at: unix_time().saturating_add(tokens.expires_in),
            earliest_refresh_at: tokens.earliest_refresh_at.unwrap_or(0),
            revision: old.as_ref().map(|a| a.revision).unwrap_or(-1),
        };
        ensure!(!login.is_cancelled(), "登录已取消");
        #[cfg(target_os = "linux")]
        if repairing {
            let _lease = RefreshLease::acquire(self.store.clone(), &account.id)
                .await?
                .context("请等待账号续期完成")?;
            ensure!(self.managed_here(&account.id), "交接账号已暂停");
            let store = self.store.clone();
            let id = account.id.clone();
            let saved = tokio::task::spawn_blocking(move || {
                store.update_stored_grant(&id, |row| {
                    let binding = row.transfer.as_mut().context("缺少交接标记")?;
                    ensure!(
                        binding.owned
                            && binding.identity == crate::cpa::observe::identity(&account)
                            && row.account.needs_login
                            && row.account.revision == account.revision
                            && row.pending_identity.is_none(),
                        "账号、工作区或授权状态不匹配"
                    );
                    binding.exchanging = false;
                    binding.renewed_at = unix_time();
                    let mut fresh = account;
                    fresh.name = row.account.name.clone();
                    row.account = fresh;
                    Ok(())
                })
            })
            .await??;
            return Ok(saved.summary());
        }
        self.save(account).await
    }

    async fn token_request(&self, kind: AccountKind, form: Vec<(&str, String)>) -> Result<Tokens> {
        ensure!(self.channel_enabled(kind), "渠道已停用");
        let codex = kind == AccountKind::Chatgpt
            && form
                .iter()
                .any(|(key, value)| *key == "client_id" && value == chatgpt::CLIENT_ID);
        let code_exchange = form
            .iter()
            .any(|(key, value)| *key == "grant_type" && value == "authorization_code");
        let value = json_request(
            self.client
                .post(match kind {
                    AccountKind::Antigravity => "https://oauth2.googleapis.com/token",
                    AccountKind::Chatgpt if codex => chatgpt::TOKEN_URL,
                    AccountKind::Chatgpt => OPENAI_TOKEN,
                })
                .header(reqwest::header::ACCEPT, "application/json")
                .form(&form),
        )
        .await?;
        let tokens: Tokens =
            serde_json::from_value(value).map_err(|_| anyhow::anyhow!("官方授权响应格式不正确"))?;
        ensure!(
            tokens.token_type.eq_ignore_ascii_case("bearer")
                && !tokens.access_token.is_empty()
                && tokens.access_token.len() <= 32768
                && !tokens.access_token.chars().any(char::is_control)
                && (1..=if codex { 30 * 86400 } else { 86400 }).contains(&tokens.expires_in),
            "官方授权响应缺少有效的访问凭据"
        );
        for token in [&tokens.refresh_token, &tokens.id_token]
            .into_iter()
            .flatten()
        {
            ensure!(
                !token.is_empty() && token.len() <= 32768 && !token.chars().any(char::is_control),
                "官方授权返回了无效的续期或身份凭据"
            );
        }
        ensure!(
            kind != AccountKind::Chatgpt || !code_exchange || tokens.refresh_token.is_some(),
            "ChatGPT 授权未返回续期凭据，请重新登录并同意持续访问"
        );
        Ok(tokens)
    }

    pub async fn renew_chatgpt(self: &Arc<Self>, id: &str) -> Result<(u64, u64)> {
        ensure!(self.managed_here(id), "此账号尚未取得本机续期权");
        let before = self.record(id).await?;
        ensure!(
            before.kind == AccountKind::Chatgpt && before.enabled && !before.needs_login,
            "请选择已登录的 ChatGPT 账号"
        );
        ensure!(
            before.earliest_refresh_at <= unix_time() || before.expires_at <= unix_time(),
            "官方允许续期的时间尚未到达"
        );
        self.access(id, true).await?;
        let after = self.record(id).await?;
        ensure!(
            after.revision > before.revision
                && !after.needs_login
                && after.expires_at > unix_time()
                && !after.refresh_token.is_empty()
                && after.subject == before.subject
                && (after.expires_at != before.expires_at
                    || after.access_token != before.access_token
                    || after.refresh_token != before.refresh_token),
            "未确认授权已更新"
        );
        Ok((before.expires_at, after.expires_at))
    }

    pub async fn refresh(self: &Arc<Self>, id: &str) -> Result<AccountSummary> {
        self.access(id, true).await?;
        self.inference_access(id).await?;
        Ok(self.record(id).await?.summary())
    }

    pub(crate) async fn access(self: &Arc<Self>, id: &str, force: bool) -> Result<Credential> {
        self.access_version(id, force, None).await
    }
    pub(crate) async fn recover_rejected(
        self: &Arc<Self>,
        id: &str,
        generation: [u8; 32],
    ) -> Result<bool> {
        if !self.managed_here(id) {
            // An observer never rotates a grant. A fresh projection may
            // already hold a replacement from the original owner.
            if !self.following(id) {
                return Ok(false);
            }
            let current = self.record(id).await?;
            return Ok(self.channel_enabled(current.kind)
                && current.enabled
                && !current.needs_login
                && current.expires_at > unix_time()
                && !current.access_token.is_empty()
                && token_generation(&current.access_token) != generation);
        }
        let cred = self.access_version(id, true, Some(generation)).await?;
        Ok(cred.generation != generation)
    }
    // A rotated token is intentionally unavailable until the same owner
    // has verified its identity. Wait only while that exact phase is live.
    pub(crate) async fn wait_for_verification(&self, id: &str) -> Result<()> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
        while self.managed_here(id) {
            let store = self.store.clone();
            let name = id.to_owned();
            if !tokio::task::spawn_blocking(move || store.verifying_grant(&name)).await?? {
                break;
            }
            ensure!(
                tokio::time::Instant::now() < deadline,
                "账号身份核验仍在进行"
            );
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        Ok(())
    }
    async fn access_version(
        self: &Arc<Self>,
        id: &str,
        force: bool,
        rejected: Option<[u8; 32]>,
    ) -> Result<Credential> {
        let mut initial = self.record(id).await?;
        if initial.enabled && initial.needs_login && self.managed_here(id) {
            self.wait_for_verification(id).await?;
            initial = self.record(id).await?;
        }
        ensure!(self.channel_enabled(initial.kind), "渠道已停用");
        ensure!(initial.enabled, "账号已停用");
        ensure!(!initial.needs_login, "账号授权已失效，需要重新登录");
        let now = unix_time();
        if rejected.is_some_and(|g| digest(&SHA256, initial.access_token.as_bytes()).as_ref() != g)
        {
            return Ok(initial.into());
        }
        if !self.managed_here(id) {
            ensure!(
                !force && initial.expires_at > now,
                "当前为并行观察模式，不会轮换授权"
            );
            return Ok(initial.into());
        }
        if (!force && initial.expires_at > now + 120)
            || (initial.earliest_refresh_at > now && initial.expires_at > now)
        {
            return Ok(initial.into());
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
        let lease = loop {
            if let Some(lease) = RefreshLease::acquire(self.store.clone(), id).await? {
                break lease;
            }
            ensure!(
                tokio::time::Instant::now() < deadline,
                "其他进程正在刷新此账号，请稍后重试"
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
            let mut updated = self.record(id).await?;
            if updated.enabled && updated.needs_login {
                self.wait_for_verification(id).await?;
                updated = self.record(id).await?;
            }
            ensure!(
                updated.enabled && !updated.needs_login && self.channel_enabled(updated.kind),
                "账号已停用或需要重新登录"
            );
            if token_generation(&updated.access_token) != token_generation(&initial.access_token)
                && updated.expires_at > unix_time() + 120
            {
                return Ok(updated.into());
            }
        };
        // A cancelled inference must not discard an already rotated refresh token.
        // The database lease allows at most one bounded refresh worker per account.
        let service = self.clone();
        let id = id.to_owned();
        let rotation = self.rotations.clone().read_owned().await;
        tokio::spawn(async move {
            let _rotation = rotation;
            service.refresh_locked(&id, force, lease, rejected).await
        })
        .await?
    }

    async fn refresh_locked(
        &self,
        id: &str,
        force: bool,
        lease: RefreshLease,
        rejected: Option<[u8; 32]>,
    ) -> Result<Credential> {
        ensure!(self.managed_here(id), "账号续期权已暂停");
        let current = self.record(id).await?;
        ensure!(
            current.enabled && !current.needs_login,
            "账号已停用或需要重新登录"
        );
        if rejected.is_some_and(|g| digest(&SHA256, current.access_token.as_bytes()).as_ref() != g)
        {
            return Ok(current.into());
        }
        let now = unix_time();
        if (!force && current.expires_at > now + 120)
            || (current.earliest_refresh_at > now && current.expires_at > now)
        {
            return Ok(current.into());
        }
        // A long-running CLI may predate the transfer. Check the persisted
        // owner again after obtaining the cross-process lease.
        let store = self.store.clone();
        let key = id.to_owned();
        let binding = tokio::task::spawn_blocking(move || -> Result<_> {
            Ok(store.transfers(&store.connect()?)?.remove(&key))
        })
        .await??;
        let handed_off = binding.is_some();
        if let Some(b) = binding {
            ensure!(
                b.owned
                    && matches!(self.followed.read().unwrap().get(id),Some(GrantSource::Local{identity,confirmed:true}) if *identity==b.identity),
                "未确认本机拥有该账号的续期权"
            );
        }
        ensure!(self.managed_here(id), "该账号的续期已暂停");
        let mut form = vec![
            ("grant_type", "refresh_token".into()),
            ("client_id", current.client_id.clone()),
            ("refresh_token", current.refresh_token.clone()),
        ];
        match current.kind {
            AccountKind::Antigravity => google::client_parameter(&mut form),
            AccountKind::Chatgpt if current.client_id == chatgpt::CLIENT_ID => {
                form.push(("scope", "openid profile email".into()));
            }
            AccountKind::Chatgpt => form.push(("resource", RESOURCE.into())),
        }
        if handed_off {
            let store = self.store.clone();
            let key = id.to_owned();
            let revision = current.revision;
            let ready = tokio::task::spawn_blocking(move || -> Result<bool> {
                let mut ready = false;
                store.update_stored_grant(&key, |row| {
                    let binding = row.transfer.as_mut().context("缺少交接标记")?;
                    ensure!(
                        binding.owned
                            && row.account.revision == revision
                            && row.pending_identity.is_none()
                            && row.account.enabled
                            && !row.account.needs_login,
                        "账号状态已变化"
                    );
                    if binding.exchanging {
                        // Previous worker exited without recording the result.
                        // Never submit its old refresh token a second time.
                        row.account.needs_login = true;
                    } else {
                        binding.exchanging = true;
                        ready = true;
                    }
                    Ok(())
                })?;
                Ok(ready)
            })
            .await??;
            ensure!(ready, "上一次续期结果未能保存，请重新授权");
        }
        let tokens = match self.token_request(current.kind, form).await {
            Ok(tokens) => tokens,
            Err(error) => {
                let invalidated = error
                    .downcast_ref::<LoginError>()
                    .is_some_and(|e| e.invalidated);
                if handed_off || invalidated {
                    let store = self.store.clone();
                    let id = id.to_owned();
                    // A rejected request or a failed connection never returned a
                    // grant. A malformed success or broken response is ambiguous.
                    let uncertain = handed_off
                        && !error.is::<LoginError>()
                        && !error
                            .downcast_ref::<TransportFailure>()
                            .is_some_and(|f| f.1);
                    tokio::task::spawn_blocking(move || {
                        store.update_stored_grant(&id, |row| {
                            let a = &mut row.account;
                            if a.refresh_token == current.refresh_token
                                && a.access_token == current.access_token
                            {
                                if let Some(b) = &mut row.transfer {
                                    b.exchanging = uncertain;
                                }
                                if invalidated {
                                    row.pending_identity = None;
                                    a.needs_login = true;
                                }
                            }
                            Ok(())
                        })
                    })
                    .await??;
                }
                return Err(error);
            }
        };
        let verify_identity = current.kind == AccountKind::Chatgpt && tokens.id_token.is_some();
        let store = self.store.clone();
        let account_id = id.to_owned();
        // Retry only local persistence, never the already completed exchange.
        let expiry = unix_time().saturating_add(tokens.expires_in);
        tokio::task::spawn_blocking(move || {
            let save = || {
                store.update_stored_grant(&account_id, |row| {
                    if let Some(b) = &mut row.transfer {
                        ensure!(b.owned && b.exchanging, "续期归属已变化");
                        b.exchanging = false;
                        b.renewed_at = unix_time();
                    }
                    let a = &mut row.account;
                    let pending = &mut row.pending_identity;
                    ensure!(
                        a.subject == current.subject
                            && a.client_id == current.client_id
                            && a.refresh_token == current.refresh_token
                            && a.access_token == current.access_token,
                        "账号在刷新过程中已重新登录"
                    );
                    *pending = verify_identity.then(|| crate::storage::PendingIdentity {
                        workspace: chatgpt_quota::account_id(&a.access_token, &a.id_token),
                        retry_at: 0,
                    });
                    a.access_token.clone_from(&tokens.access_token);
                    if let Some(refresh) = &tokens.refresh_token {
                        a.refresh_token.clone_from(refresh);
                    }
                    if let Some(id_token) = &tokens.id_token {
                        a.id_token.clone_from(id_token);
                    }
                    if let Some(scope) = &tokens.scope {
                        a.scope.clone_from(scope);
                    }
                    a.expires_at = expiry;
                    a.earliest_refresh_at = tokens.earliest_refresh_at.unwrap_or(0);
                    a.needs_login = verify_identity;
                    Ok(())
                })
            };
            for delay in [150, 500, 1500] {
                match save() {
                    Err(e) if e.is::<rusqlite::Error>() => {
                        std::thread::sleep(Duration::from_millis(delay))
                    }
                    other => return other,
                }
            }
            save()
        })
        .await??;
        if verify_identity {
            self.verify_pending(id).await?;
        }
        let latest = self.record(id).await?;
        ensure!(
            latest.enabled && !latest.needs_login,
            "账号已停用或需要重新登录"
        );
        let credential = latest.into();
        drop(lease);
        Ok(credential)
    }

    async fn verify_pending(&self, id: &str) -> Result<()> {
        let store = self.store.clone();
        let account_id = id.to_owned();
        let Some((current, ticket)) =
            tokio::task::spawn_blocking(move || store.pending_grant(&account_id)).await??
        else {
            return Ok(());
        };
        if !current.needs_login
            || current.kind != AccountKind::Chatgpt
            || ticket.retry_at > unix_time()
        {
            return Ok(());
        }
        let result = oidc::validate_id(&self.client, &current.id_token, &current.client_id, None)
            .await
            .and_then(|claims| {
                ensure!(
                    claims["sub"].as_str() == Some(&current.subject),
                    "刷新返回的账号身份不匹配"
                );
                if let Some(workspace) = ticket.workspace.as_deref() {
                    ensure!(
                        chatgpt_quota::account_id(&current.access_token, &current.id_token)
                            .as_deref()
                            == Some(workspace),
                        "刷新返回的工作区不匹配"
                    );
                }
                Ok(())
            });
        let retry = result.as_ref().err().is_some_and(|e| {
            e.is::<TransportFailure>()
                || e.downcast_ref::<LoginError>()
                    .is_some_and(|e| matches!(e.status, 408 | 429 | 500..=599))
        });
        let ok = result.is_ok();
        let store = self.store.clone();
        let id = id.to_owned();
        tokio::task::spawn_blocking(move || {
            store.update_grant(&id, |a, pending| {
                ensure!(
                    pending.as_ref() == Some(&ticket)
                        && a.needs_login
                        && a.subject == current.subject
                        && a.client_id == current.client_id
                        && a.access_token == current.access_token
                        && a.id_token == current.id_token,
                    "待核验的账号已变化"
                );
                if retry {
                    if let Some(mark) = pending {
                        mark.retry_at = unix_time() + 60;
                    }
                } else {
                    *pending = None;
                    a.needs_login = !ok;
                }
                Ok(())
            })
        })
        .await??;
        result
    }

    /// Pending identity checks and renewals share the encrypted account scan.
    /// An unverified grant must never be exchanged again to retry verification.
    pub async fn maintain_chatgpt(
        self: &Arc<Self>,
        cooldown: &mut std::collections::BTreeMap<String, u64>,
        stop: &CancellationToken,
    ) -> Result<()> {
        if !self.channel_enabled(AccountKind::Chatgpt)
            || (self.no_refresh
                && !self.followed.read().unwrap().values().any(|v| {
                    matches!(
                        v,
                        GrantSource::Local {
                            confirmed: true,
                            ..
                        }
                    )
                }))
        {
            return Ok(());
        }
        let store = self.store.clone();
        let (ids, due) = tokio::task::spawn_blocking(move || store.chatgpt_maintenance()).await??;
        cooldown.retain(|id, _| due.contains(id));
        for id in ids.into_iter().filter(|id| self.managed_here(id)).take(8) {
            if stop.is_cancelled() || !self.channel_enabled(AccountKind::Chatgpt) {
                break;
            }
            if let Some(_lease) = RefreshLease::acquire(self.store.clone(), &id).await? {
                if self.verify_pending(&id).await.is_err() {
                    tracing::warn!("Official account identity verification unavailable");
                }
            }
        }
        for id in due
            .into_iter()
            .filter(|id| {
                self.managed_here(id) && cooldown.get(id).is_none_or(|at| *at <= unix_time())
            })
            .take(4)
            .collect::<Vec<_>>()
        {
            if stop.is_cancelled() || !self.channel_enabled(AccountKind::Chatgpt) {
                break;
            }
            // Use the request path, which rechecks expiry under the database
            // lease. Do not interrupt a rotation already sent to the provider.
            if self.access(&id, false).await.is_err() {
                tracing::warn!("ChatGPT scheduled renewal deferred");
            }
            cooldown.insert(id, unix_time() + 60);
        }
        Ok(())
    }

    async fn google_project(&self, token: &str) -> Result<Option<String>> {
        google::project(&self.client, token).await
    }

    async fn remember_project(
        &self,
        id: &str,
        credential: &Credential,
        project: String,
    ) -> Result<Credential> {
        let store = self.store.clone();
        let id = id.to_owned();
        let generation = credential.generation;
        let updated = tokio::task::spawn_blocking(move || {
            store.update_account(&id, |account| {
                ensure!(
                    account.kind == AccountKind::Antigravity
                        && account.enabled
                        && !account.needs_login
                        && digest(&SHA256, account.access_token.as_bytes()).as_ref() == generation,
                    "账号在同步调用信息时发生变化，请重试"
                );
                account.project_id.get_or_insert(project);
                Ok(())
            })
        })
        .await??;
        Ok(updated.into())
    }

    pub(crate) async fn inference_access(self: &Arc<Self>, id: &str) -> Result<Credential> {
        let credential = self.access(id, false).await?;
        if credential.kind == AccountKind::Antigravity && credential.project_id.is_none() {
            if let Some(project) = self.google_project(&credential.access_token).await? {
                return self.remember_project(id, &credential, project).await;
            }
        }
        Ok(credential)
    }

    pub async fn models(self: &Arc<Self>, id: &str) -> Result<Vec<AccountModel>> {
        let mut credential = self.access(id, false).await?;
        let value = match credential.kind {
            AccountKind::Chatgpt => {
                ensure!(
                    credential.can_infer,
                    "此账号尚未完成 ChatGPT 调用授权，请重新登录"
                );
                let mut request = self
                    .client
                    .get(format!(
                        "{}/models",
                        if credential.chatgpt_codex {
                            CHATGPT_BASE
                        } else {
                            CHATGPT_DIRECT_BASE
                        }
                    ))
                    .bearer_auth(&credential.access_token);
                if credential.chatgpt_codex {
                    request = chatgpt::headers(request, credential.chatgpt_account_id.as_deref())
                        .query(&[("client_version", chatgpt::VERSION)]);
                }
                json_request(request).await?
            }
            AccountKind::Antigravity => {
                if credential.project_id.is_none() {
                    // Project metadata is optional for model discovery. An absent project
                    // is not a permission rejection from the model service.
                    if let Ok(Some(project)) = self.google_project(&credential.access_token).await {
                        credential = self.remember_project(id, &credential, project).await?;
                    }
                }
                google::available_models(
                    &self.client,
                    &credential.access_token,
                    credential.project_id.as_deref(),
                )
                .await?
            }
        };
        let mut models = Vec::new();
        match credential.kind {
            AccountKind::Chatgpt => {
                let entries = value["models"]
                    .as_array()
                    .context("官方模型列表格式不正确")?;
                for item in entries
                    .iter()
                    .filter(|m| m["visibility"].as_str() == Some("list"))
                    .take(4096)
                {
                    if let Some(id) = item["slug"]
                        .as_str()
                        .filter(|s| !s.is_empty() && s.len() <= 256)
                    {
                        models.push(AccountModel {
                            source: AccountModelSource::Official,
                            id: id.into(),
                            name: item["display_name"]
                                .as_str()
                                .unwrap_or(id)
                                .chars()
                                .take(128)
                                .collect(),
                        });
                    }
                }
            }
            AccountKind::Antigravity => {
                let entries = value["models"]
                    .as_object()
                    .context("官方模型列表格式不正确")?;
                for (id, item) in entries.iter().take(4096) {
                    if !id.is_empty() && id.len() <= 256 {
                        models.push(AccountModel {
                            source: AccountModelSource::Official,
                            id: id.clone(),
                            name: item["displayName"]
                                .as_str()
                                .unwrap_or(id)
                                .chars()
                                .take(128)
                                .collect(),
                        });
                    }
                }
            }
        }
        Ok(models)
    }

    pub async fn delete(&self, id: &str) -> Result<bool> {
        ensure!(
            !self.followed.read().unwrap().contains_key(id),
            "请勿撤销正在跟随或交接的账号"
        );
        self.enable(id, false).await?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
        let _lease = loop {
            if let Some(lease) = RefreshLease::acquire(self.store.clone(), id).await? {
                break lease;
            }
            ensure!(
                tokio::time::Instant::now() < deadline,
                "账号正在刷新，已停用；请稍后再删除"
            );
            tokio::time::sleep(Duration::from_millis(250)).await;
        };
        let store = self.store.clone();
        let key = id.to_owned();
        tokio::task::spawn_blocking(move || -> Result<()> {
            ensure!(
                !store.transfers(&store.connect()?)?.contains_key(&key),
                "不能撤销交接授权"
            );
            Ok(())
        })
        .await??;
        let account = self.record(id).await?;
        let result = match account.kind {
            AccountKind::Antigravity => self
                .client
                .post("https://oauth2.googleapis.com/revoke")
                .form(&[("token", account.refresh_token.as_str())])
                .timeout(Duration::from_secs(15))
                .send()
                .await
                .map(|r| r.status().is_success())
                .unwrap_or(false),
            AccountKind::Chatgpt => {
                let discovery = get_json(
                    &self.client,
                    "https://auth.openai.com/.well-known/openid-configuration",
                )
                .await;
                if let Ok(discovery) = discovery {
                    if let Some(endpoint) = discovery["revocation_endpoint"]
                        .as_str()
                        .filter(|url| official_openai_url(url).is_ok())
                    {
                        self.client
                            .post(endpoint)
                            .form(&[
                                ("token", account.refresh_token.as_str()),
                                ("token_type_hint", "refresh_token"),
                                ("client_id", account.client_id.as_str()),
                            ])
                            .timeout(Duration::from_secs(15))
                            .send()
                            .await
                            .map(|r| r.status().is_success())
                            .unwrap_or(false)
                    } else {
                        false
                    }
                } else {
                    false
                }
            }
        };
        let store = self.store.clone();
        let id = id.to_owned();
        tokio::task::spawn_blocking(move || store.delete_account(&id)).await??;
        Ok(result)
    }

    pub async fn enable(&self, id: &str, enabled: bool) -> Result<()> {
        let store = self.store.clone();
        let id = id.to_owned();
        tokio::task::spawn_blocking(move || store.enable_account(&id, enabled)).await?
    }

    pub(crate) async fn mark_login_required(&self, id: &str, generation: [u8; 32]) -> Result<()> {
        if !self.managed_here(id) {
            return Ok(());
        }
        let store = self.store.clone();
        let id = id.to_owned();
        tokio::task::spawn_blocking(move || {
            store.update_grant(&id, |a, pending| {
                if pending.is_none()
                    && ring::digest::digest(&SHA256, a.access_token.as_bytes()).as_ref()
                        == generation
                {
                    *pending = None;
                    a.needs_login = true;
                }
                Ok(())
            })
        })
        .await??;
        Ok(())
    }
}

struct RefreshLease {
    store: Arc<Store>,
    id: String,
    owner: String,
}
impl RefreshLease {
    async fn acquire(store: Arc<Store>, id: &str) -> Result<Option<Self>> {
        let id = id.to_owned();
        tokio::task::spawn_blocking(move || {
            // Return the guard itself. If the waiter disappears during the
            // DB write, dropping the task result still releases the lease.
            let owner = random_id(16)?;
            Ok(if store.acquire_refresh(&id, &owner)? {
                Some(Self { store, id, owner })
            } else {
                None
            })
        })
        .await?
    }
}
impl Drop for RefreshLease {
    fn drop(&mut self) {
        let store = self.store.clone();
        let id = self.id.clone();
        let owner = self.owner.clone();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn_blocking(move || {
                let _ = store.release_refresh(&id, &owner);
            });
        }
    }
}

pub(crate) fn equal(a: &[u8], b: &[u8]) -> bool {
    let mut diff = a.len() ^ b.len();
    for (i, byte) in a.iter().enumerate() {
        diff |= (byte ^ b.get(i).copied().unwrap_or(0)) as usize;
    }
    diff == 0
}

pub(crate) fn official_openai_url(url: &str) -> Result<()> {
    let url = reqwest::Url::parse(url)?;
    ensure!(
        url.scheme() == "https"
            && url.host_str() == Some("auth.openai.com")
            && url.port_or_known_default() == Some(443)
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "官方登录配置返回了不受信任的地址"
    );
    Ok(())
}

pub(crate) async fn get_json(client: &reqwest::Client, url: &str) -> Result<Value> {
    json_request(client.get(url)).await
}

async fn json_request(request: reqwest::RequestBuilder) -> Result<Value> {
    json_request_timeout(request, Duration::from_secs(25)).await
}

#[derive(Debug)]
struct TransportFailure(&'static str, bool);
impl std::fmt::Display for TransportFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for TransportFailure {}

async fn json_request_timeout(
    request: reqwest::RequestBuilder,
    timeout: Duration,
) -> Result<Value> {
    let response =
        request.timeout(timeout).send().await.map_err(|e| {
            TransportFailure("无法连接官方账号服务，请检查网络后重试", e.is_connect())
        })?;
    let status = response.status();
    let mut stream = response.bytes_stream();
    let mut body = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| TransportFailure("官方账号服务连接中断", false))?;
        ensure!(
            body.len() + chunk.len() <= 1024 * 1024,
            "官方账号服务响应过大"
        );
        body.extend_from_slice(&chunk);
    }
    let parsed: Result<Value, _> = serde_json::from_slice(&body);
    if !status.is_success() {
        let value = parsed.unwrap_or(Value::Null);
        let error = value["error"]
            .as_str()
            .or_else(|| value.pointer("/error/code").and_then(Value::as_str))
            .unwrap_or("");
        let invalidated = matches!(
            error,
            "invalid_grant"
                | "refresh_token_expired"
                | "refresh_token_reused"
                | "refresh_token_invalidated"
                | "invalid_token"
        );
        return Err(LoginError {
            status: status.as_u16(),
            invalidated,
        }
        .into());
    }
    parsed.map_err(|_| anyhow::anyhow!("官方账号服务响应格式不正确"))
}

#[cfg(target_os = "linux")]
pub(crate) fn workspace(a: &Account) -> Option<String> {
    chatgpt_quota::account_id(&a.access_token, &a.id_token)
}
pub(crate) fn same_workspace(a: &Account, b: &Account) -> bool {
    chatgpt_quota::account_id(&a.access_token, &a.id_token)
        == chatgpt_quota::account_id(&b.access_token, &b.id_token)
}
