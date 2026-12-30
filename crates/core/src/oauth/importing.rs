use super::{Account, AccountKind, Accounts, google, json_request, unix_time};
use anyhow::{Context, Result};
use serde_json::Value;

impl Accounts {
    /// Resolve imported Google refresh credentials through the existing official client.
    /// Nothing is saved until the credential import transaction succeeds.
    pub(crate) async fn import_antigravity(&self, refresh_token: &str) -> Result<Account> {
        let mut form = vec![
            ("grant_type", "refresh_token".to_owned()),
            ("client_id", google::CLIENT_ID.to_owned()),
            ("refresh_token", refresh_token.to_owned()),
        ];
        google::client_parameter(&mut form);
        let tokens = self.token_request(AccountKind::Antigravity, form).await?;
        let identity = json_request(
            self.client
                .get("https://www.googleapis.com/oauth2/v2/userinfo")
                .bearer_auth(&tokens.access_token),
        )
        .await?;
        let subject = identity
            .get("sub")
            .or_else(|| identity.get("id"))
            .and_then(Value::as_str)
            .context("Google 未返回账号标识")?
            .to_owned();
        let email = identity["email"]
            .as_str()
            .context("Google 未返回账号邮箱")?
            .to_owned();
        let account = Account {
            id: crate::config::random_id(16)?,
            kind: AccountKind::Antigravity,
            subject,
            email,
            name: identity["name"]
                .as_str()
                .unwrap_or("Antigravity")
                .to_owned(),
            client_id: google::CLIENT_ID.into(),
            // Model discovery already resolves missing projects; importing does not need a quota request.
            project_id: None,
            enabled: true,
            needs_login: false,
            scope: tokens.scope.unwrap_or_else(|| google::SCOPES.into()),
            access_token: tokens.access_token,
            refresh_token: tokens
                .refresh_token
                .unwrap_or_else(|| refresh_token.to_owned()),
            id_token: tokens.id_token.unwrap_or_default(),
            expires_at: unix_time().saturating_add(tokens.expires_in),
            earliest_refresh_at: 0,
            revision: 0,
        };
        account
            .validate()
            .map_err(|_| anyhow::anyhow!("Google 返回的账号信息不完整"))?;
        Ok(account)
    }
}

pub(crate) fn known_free(v: &Value) -> bool {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    if let Some(plan) = v["plan_type"].as_str().filter(|s| !s.is_empty()) {
        return plan.eq_ignore_ascii_case("free");
    }
    ["access_token", "id_token"]
        .iter()
        .find_map(|field| {
            let raw = v[*field].as_str()?.split('.').nth(1)?;
            let claims: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(raw).ok()?).ok()?;
            Some(
                claims["https://api.openai.com/auth"]["chatgpt_plan_type"]
                    .as_str()?
                    .eq_ignore_ascii_case("free"),
            )
        })
        .unwrap_or(false)
}

// A file import is local credential transfer, not a new login. Decode only
// routing metadata here. A later OAuth rotation uses the usual OIDC verifier.
pub(crate) fn cpa_account(kind: AccountKind, v: &Value) -> Result<Account> {
    use anyhow::ensure;
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    let get = |k: &str| v[k].as_str().unwrap_or("").to_owned();
    let access_token = get("access_token");
    let refresh_token = get("refresh_token");
    let id_token = get("id_token");
    ensure!(!refresh_token.is_empty(), "官方账号缺少续期凭据");
    ensure!(v["use_siwc"] != true, "不支持此 Codex 登录类型");
    let claims = |token: &str| -> Option<Value> {
        if token.len() > 32768 {
            return None;
        }
        let bytes = URL_SAFE_NO_PAD.decode(token.split('.').nth(1)?).ok()?;
        serde_json::from_slice(&bytes).ok()
    };
    let access = claims(&access_token).unwrap_or_default();
    let id = claims(&id_token).unwrap_or_default();
    let (client, scope, subject) = match kind {
        AccountKind::Chatgpt => {
            let client = super::chatgpt::CLIENT_ID;
            let aud = &id["aud"];
            ensure!(
                aud.is_null()
                    || aud == client
                    || aud
                        .as_array()
                        .is_some_and(|a| a.iter().any(|x| x == client)),
                "Codex 客户端不匹配"
            );
            ensure!(
                v["client_id"].as_str().is_none_or(|s| s == client)
                    && access["client_id"].as_str().is_none_or(|s| s == client),
                "Codex 客户端不匹配"
            );
            let subject = id["sub"]
                .as_str()
                .or_else(|| access["sub"].as_str())
                .context("Codex 缺少可识别的用户身份")?;
            ensure!(
                id["sub"]
                    .as_str()
                    .zip(access["sub"].as_str())
                    .is_none_or(|(a, b)| a == b),
                "Codex 用户身份不匹配"
            );
            if let Some(workspace) = v["account_id"].as_str().filter(|s| !s.is_empty()) {
                ensure!(
                    super::chatgpt_quota::account_id(&access_token, &id_token).as_deref()
                        == Some(workspace),
                    "Codex 工作区标识缺失或不匹配"
                );
            }
            (client, super::chatgpt::SCOPES, subject)
        }
        AccountKind::Antigravity => {
            let subject = v["sub"]
                .as_str()
                .or_else(|| v["user_id"].as_str())
                .or_else(|| id["sub"].as_str())
                .filter(|s| !s.is_empty() && !s.contains('@'))
                .context("Antigravity 缺少身份，须通过凭证导入完成登录")?;
            (google::CLIENT_ID, google::SCOPES, subject)
        }
    };
    // CPA snapshots can use RFC3339, epoch seconds or epoch milliseconds.
    // Misreading a seconds timestamp as milliseconds would rotate a fresh grant.
    let epoch = |value: &Value| -> Option<u64> {
        if let Some(n) = value.as_u64().or_else(|| value.as_str()?.parse().ok()) {
            return Some(if n > 100_000_000_000 { n / 1000 } else { n });
        }
        time::OffsetDateTime::parse(
            value.as_str()?,
            &time::format_description::well_known::Rfc3339,
        )
        .ok()
        .map(|d| d.unix_timestamp().max(0) as u64)
    };
    let expires_at = epoch(&v["expired"])
        .filter(|t| *t > 1)
        .or_else(|| epoch(&v["expires_at"]).filter(|t| *t > 1))
        .or_else(|| epoch(&access["exp"]))
        .or_else(|| Some(epoch(&v["timestamp"])?.saturating_add(v["expires_in"].as_u64()?)))
        .unwrap_or_default();
    let account = Account {
        id: crate::config::random_id(16)?,
        kind,
        subject: subject.to_owned(),
        email: v["email"]
            .as_str()
            .or_else(|| id["email"].as_str())
            .unwrap_or_default()
            .into(),
        name: kind.label().into(),
        client_id: client.into(),
        project_id: v["project_id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(String::from),
        enabled: v["disabled"] != true,
        needs_login: false,
        scope: v["scope"].as_str().unwrap_or(scope).into(),
        expires_at: if access_token.is_empty() {
            0
        } else {
            expires_at
        },
        access_token,
        refresh_token,
        id_token,
        earliest_refresh_at: epoch(&v["earliest_refresh_at"]).unwrap_or_default(),
        revision: 0,
    };
    account.validate()?;
    Ok(account)
}
