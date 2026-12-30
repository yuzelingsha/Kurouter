//! Focused checks for the new authentication boundary; no live accounts involved.
use super::*;
use serde_json::json;
use std::path::PathBuf;

struct Data(PathBuf);
impl Data {
    fn new() -> Self {
        Self(
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../work")
                .join(format!("oauth-check-{}", random_id(8).unwrap())),
        )
    }
}
impl Drop for Data {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn fake_account() -> Account {
    Account {
        id: "check-account".into(),
        kind: AccountKind::Chatgpt,
        subject: "check-user".into(),
        email: "check@example.invalid".into(),
        name: "Local check".into(),
        client_id: "oaiapp_check".into(),
        project_id: None,
        enabled: true,
        needs_login: false,
        scope: "chatgpt.tokens.use.direct".into(),
        access_token: "fake-access-for-local-check".into(),
        refresh_token: "fake-refresh-for-local-check".into(),
        id_token: String::new(),
        expires_at: unix_time() + 3600,
        earliest_refresh_at: 0,
        revision: -1,
    }
}

#[tokio::test]
async fn stale_inference_rejection_cannot_invalidate_a_new_login() {
    let data = Data::new();
    let store = Arc::new(Store::open(&data.0).unwrap());
    let old = fake_account();
    store.save_account(&old).unwrap();
    let credential: Credential = old.into();
    store
        .update_account("check-account", |a| {
            a.access_token = "fake-new-login-access".into();
            a.refresh_token = "fake-new-login-refresh".into();
            Ok(())
        })
        .unwrap();
    let accounts = Accounts::new(store.clone()).unwrap();
    accounts
        .mark_login_required("check-account", credential.generation)
        .await
        .unwrap();
    assert!(!store.account("check-account").unwrap().needs_login);
    let current: Credential = store.account("check-account").unwrap().into();
    accounts
        .mark_login_required("check-account", current.generation)
        .await
        .unwrap();
    assert!(store.account("check-account").unwrap().needs_login);
}

#[test]
fn encrypted_accounts_and_refresh_serialization() {
    let data = Data::new();
    let store = Store::open(&data.0).unwrap();
    let account = fake_account();
    store.save_account(&account).unwrap();
    let db = rusqlite::Connection::open(data.0.join("kurouter.db")).unwrap();
    let payload: Vec<u8> = db
        .query_row("SELECT payload FROM accounts", [], |r| r.get(0))
        .unwrap();
    assert!(
        !payload
            .windows(account.access_token.len())
            .any(|w| w == account.access_token.as_bytes())
    );
    assert!(
        !payload
            .windows(account.refresh_token.len())
            .any(|w| w == account.refresh_token.as_bytes())
    );
    assert!(store.acquire_refresh(&account.id, "one").unwrap());
    assert!(!store.acquire_refresh(&account.id, "two").unwrap());
    store.release_refresh(&account.id, "two").unwrap();
    assert!(!store.acquire_refresh(&account.id, "two").unwrap());
    let stale = store.account(&account.id).unwrap();
    store.enable_account(&account.id, false).unwrap();
    store
        .update_account(&account.id, |a| {
            a.refresh_token = "fake-rotated-check".into();
            Ok(())
        })
        .unwrap();
    let updated = store.account(&account.id).unwrap();
    assert!(!updated.enabled);
    assert_eq!(updated.refresh_token, "fake-rotated-check");
    assert!(store.save_account(&stale).is_err());
    store.release_refresh(&account.id, "one").unwrap();
    assert!(store.acquire_refresh(&account.id, "two").unwrap());
    assert_eq!(
        store.oauth_host_id().unwrap(),
        store.oauth_host_id().unwrap()
    );
    db.execute("UPDATE accounts SET id='other'", []).unwrap();
    assert!(store.account("other").is_err());
}

#[tokio::test]
async fn callback_state_pkce_and_cancellation() {
    let data = Data::new();
    let store = Arc::new(Store::open(&data.0).unwrap());
    let legacy = fake_account();
    store.save_account(&legacy).unwrap();
    let accounts = Accounts::new(store).unwrap();
    let cancel = CancellationToken::new();
    let mut login = accounts
        .begin(
            AccountKind::Chatgpt,
            Some(legacy.id.clone()),
            cancel.clone(),
        )
        .await
        .unwrap();
    let url = reqwest::Url::parse(login.authorization_url()).unwrap();
    assert_eq!(url.host_str(), Some("auth.openai.com"));
    let params: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
    assert_eq!(url.path(), "/oauth/authorize");
    assert_eq!(params["client_id"], chatgpt::CLIENT_ID);
    assert_eq!(params["scope"], chatgpt::SCOPES);
    assert_eq!(params["login_hint"], legacy.email);
    assert_eq!(params["codex_cli_simplified_flow"], "true");
    assert!(!params.contains_key("resource"));
    assert!(!params.contains_key("ext_agent_host_id"));
    assert_eq!(params["code_challenge_method"], "S256");
    assert_eq!(
        params["code_challenge"],
        URL_SAFE_NO_PAD.encode(digest(&SHA256, login.verifier.as_bytes()).as_ref())
    );
    assert_eq!(login.redirect_uri, "http://localhost:1455/auth/callback");
    assert_eq!(params["redirect_uri"], login.redirect_uri);
    let response = accounts
        .client
        .get(&login.redirect_uri)
        .query(&[("state", "wrong"), ("code", "fake-code")])
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 400);
    let response = accounts
        .client
        .get(&login.redirect_uri)
        .query(&[
            ("state", params["state"].as_str()),
            ("code", "fake-code"),
            ("client_id", chatgpt::CLIENT_ID),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 200);
    let code = login.code().await.unwrap();
    assert_eq!(code.value, "fake-code");
    assert_eq!(code.client_id.as_deref(), Some(chatgpt::CLIENT_ID));
    drop(login);
    let cancel = CancellationToken::new();
    let mut cancelled = accounts
        .begin(AccountKind::Antigravity, None, cancel.clone())
        .await
        .unwrap();
    cancel.cancel();
    assert!(cancelled.code().await.is_err());
}

#[tokio::test]
async fn unsigned_identity_and_custom_credential_destination_are_rejected() {
    let token = format!(
        "{}.{}.x",
        URL_SAFE_NO_PAD.encode(br#"{"alg":"none"}"#),
        URL_SAFE_NO_PAD.encode(br#"{"sub":"other-user"}"#)
    );
    assert!(
        oidc::validate_id(
            &crate::gateway::http_client().unwrap(),
            &token,
            "oaiapp_check",
            Some("check-nonce")
        )
        .await
        .is_err()
    );
    let mut config = crate::AppConfig::fresh().unwrap();
    config.providers.push(crate::Provider {
        id: "official".into(),
        name: "Official".into(),
        protocol: crate::Protocol::Responses,
        protocols: Vec::new(),
        base_url: "https://example.invalid/v1".into(),
        api_key: String::new(),
        enabled: true,
        bearer_auth: true,
        oauth_account: Some("check-account".into()),
    });
    assert!(config.validate().is_err());
    config.providers[0].base_url = CHATGPT_BASE.into();
    assert!(config.validate().is_ok());
    config.providers[0].base_url = CHATGPT_DIRECT_BASE.into();
    assert!(config.validate().is_ok());
    assert!(crate::Gateway::start(config).await.is_err());
    assert!(official_openai_url("https://auth.openai.com:444/keys").is_err());
    assert!(official_openai_url("https://example.invalid/keys").is_err());
}

#[test]
fn official_inference_envelopes_keep_tools_and_reject_unsupported_fields() {
    let client = crate::gateway::http_client().unwrap();
    let provider = crate::Provider {
        id: "official".into(),
        name: "Official".into(),
        protocol: crate::Protocol::Responses,
        protocols: Vec::new(),
        base_url: CHATGPT_BASE.into(),
        api_key: String::new(),
        enabled: true,
        bearer_auth: true,
        oauth_account: Some("check-account".into()),
    };
    let payload = json!({"model":"check-model","input":[{"role":"user","content":"check"}],"tools":[{"type":"namespace","name":"local","tools":[{"type":"function","name":"local_tool","parameters":{"type":"object"}}]}],"reasoning":{"effort":"high"},"stream":false});
    let parsed = crate::protocol::Request::parse(crate::Protocol::Responses, payload.clone())
        .ok()
        .unwrap();
    let request = inference::request(
        &client,
        &provider,
        &parsed,
        fake_account().into(),
        "check",
        None,
    )
    .ok()
    .unwrap()
    .build()
    .unwrap();
    assert_eq!(
        request.url().as_str(),
        "https://api.openai.com/v1/responses"
    );
    let body: Value = serde_json::from_slice(request.body().unwrap().as_bytes().unwrap()).unwrap();
    assert_eq!(body["tools"], payload["tools"]);
    assert_eq!(body["reasoning"], payload["reasoning"]);
    assert_eq!(body["stream"], true);
    assert_eq!(body["store"], false);
    // Existing direct grants keep their original endpoint; Codex OAuth uses its backend.
    let mut codex = fake_account();
    codex.client_id = chatgpt::CLIENT_ID.into();
    codex.scope = chatgpt::SCOPES.into();
    let claims =
        json!({"https://api.openai.com/auth":{"chatgpt_account_id":"fixture-openai-account"}});
    codex.id_token = format!(
        "fixture.{}.fixture",
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).unwrap())
    );
    assert!(codex.summary().can_infer);
    assert!(!codex.summary().login_upgrade_required);
    assert!(fake_account().summary().login_upgrade_required);
    let codex_payload = json!({"model":"check-model","input":[{"role":"user","content":"check"}],
        "tools":[{"type":"function","name":"local_tool","parameters":{"type":"object"}}],
        "reasoning":{"effort":"high"},"stream":true});
    let codex_parsed =
        crate::protocol::Request::parse(crate::Protocol::Responses, codex_payload.clone())
            .ok()
            .unwrap();
    let codex_request = inference::request(
        &client,
        &provider,
        &codex_parsed,
        codex.into(),
        "check",
        None,
    )
    .ok()
    .unwrap()
    .build()
    .unwrap();
    assert_eq!(
        codex_request.url().as_str(),
        "https://chatgpt.com/backend-api/codex/responses"
    );
    assert_eq!(
        codex_request.headers()["chatgpt-account-id"],
        "fixture-openai-account"
    );
    assert_eq!(codex_request.headers()["originator"], "codex_cli_rs");
    let codex_body: Value =
        serde_json::from_slice(codex_request.body().unwrap().as_bytes().unwrap()).unwrap();
    assert_eq!(codex_body["tools"], codex_payload["tools"]);
    assert_eq!(codex_body["reasoning"], codex_payload["reasoning"]);
    assert_eq!(codex_body["instructions"], "");
    let mut unsupported = payload;
    unsupported["temperature"] = json!(0.5);
    let parsed = crate::protocol::Request::parse(crate::Protocol::Responses, unsupported)
        .ok()
        .unwrap();
    assert!(
        inference::request(
            &client,
            &provider,
            &parsed,
            fake_account().into(),
            "check",
            None
        )
        .is_err()
    );
    let mut google = fake_account();
    google.kind = AccountKind::Antigravity;
    google.project_id = Some("check-project".into());
    let mut provider = provider;
    provider.protocol = crate::Protocol::Gemini;
    provider.base_url = ANTIGRAVITY_BASE.into();
    let payload = json!({"model":"check-model","stream":true,"contents":[{"role":"model","parts":[{"functionCall":{"name":"local_tool","args":{"value":1}},"thoughtSignature":"check-signature"}]}],"generationConfig":{"thinkingConfig":{"thinkingBudget":128}},"safetySettings":[{"category":"check-category","threshold":"check-threshold"}]});
    let parsed = crate::protocol::Request::parse(crate::Protocol::Gemini, payload.clone())
        .ok()
        .unwrap();
    let request = inference::request(
        &client,
        &provider,
        &parsed,
        google.into(),
        "check",
        Some("check-session"),
    )
    .ok()
    .unwrap()
    .build()
    .unwrap();
    let body: Value = serde_json::from_slice(request.body().unwrap().as_bytes().unwrap()).unwrap();
    for field in ["contents", "generationConfig", "safetySettings"] {
        assert_eq!(body["request"][field], payload[field]);
    }
    assert_eq!(body["project"], "check-project");
    assert_eq!(body["model"], "check-model");
}

#[tokio::test]
async fn antigravity_project_recovery_cannot_cross_login_or_enable_a_disabled_account() {
    let data = Data::new();
    let store = Arc::new(Store::open(&data.0).unwrap());
    let mut account = fake_account();
    account.kind = AccountKind::Antigravity;
    store.save_account(&account).unwrap();
    let old: Credential = account.clone().into();
    assert!(!account.summary().can_infer);
    let accounts = Accounts::new(store.clone()).unwrap();
    store
        .update_account(&account.id, |latest| {
            latest.access_token = "fake-new-google-login".into();
            latest.refresh_token = "fake-new-google-refresh".into();
            Ok(())
        })
        .unwrap();
    assert!(
        accounts
            .remember_project(&account.id, &old, "stale-project".into())
            .await
            .is_err()
    );
    assert!(store.account(&account.id).unwrap().project_id.is_none());
    let current: Credential = store.account(&account.id).unwrap().into();
    store.enable_account(&account.id, false).unwrap();
    assert!(
        accounts
            .remember_project(&account.id, &current, "disabled-project".into())
            .await
            .is_err()
    );
    assert!(!store.account(&account.id).unwrap().enabled);
    assert!(store.account(&account.id).unwrap().project_id.is_none());
    store.enable_account(&account.id, true).unwrap();
    let resolved = accounts
        .remember_project(&account.id, &current, "authorized-project".into())
        .await
        .unwrap();
    assert!(resolved.can_infer);
    assert_eq!(resolved.project_id.as_deref(), Some("authorized-project"));
    assert_eq!(
        store.account(&account.id).unwrap().project_id.as_deref(),
        Some("authorized-project")
    );
}
