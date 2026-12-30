// Public installed-application OAuth parameters published by CLIProxyAPI (MIT).
// These identify the Google desktop client; user tokens are never stored here.
pub(super) const CLIENT_ID: &str =
    "1071006060591-tmhssin2h21lcre235vtolojh4g403ep.apps.googleusercontent.com";
pub(super) const SCOPES: &str = "https://www.googleapis.com/auth/cloud-platform https://www.googleapis.com/auth/userinfo.email https://www.googleapis.com/auth/userinfo.profile https://www.googleapis.com/auth/cclog https://www.googleapis.com/auth/experimentsandconfigs";
pub(super) fn client_parameter(form: &mut Vec<(&str, String)>) {
    form.push((
        "client_secret",
        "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".into(),
    ));
}

use super::{ANTIGRAVITY_BASE, json_request, json_request_timeout};
use anyhow::Result;
use reqwest::Client;
use serde_json::{Value, json};
use std::time::Duration;

// Native OAuth transport identifier used by Antigravity's quota/project API.
// Compatibility value from the published client protocol; not Kurouter's version.
pub(super) const NATIVE_OAUTH_USER_AGENT: &str = "vscode/1.X.X (Antigravity/4.3.0)";

// Published Hub transport compatibility version; the application identifies itself.
pub(super) const NATIVE_INFERENCE_USER_AGENT: &str = if cfg!(target_os = "windows") {
    "antigravity/hub/2.23.0 windows/amd64 Kurouter"
} else {
    "antigravity/hub/2.23.0 linux/amd64 Kurouter"
};

pub(super) async fn project(client: &Client, token: &str) -> Result<Option<String>> {
    project_at(
        client,
        token,
        &[ANTIGRAVITY_BASE, "https://cloudcode-pa.googleapis.com"],
    )
    .await
}

async fn project_at(client: &Client, token: &str, bases: &[&str]) -> Result<Option<String>> {
    let mut last_error = None;
    let mut answered = false;
    for base in bases {
        let result = json_request_timeout(
            client
                .post(format!("{base}/v1internal:loadCodeAssist"))
                .bearer_auth(token)
                .header(reqwest::header::USER_AGENT, NATIVE_OAUTH_USER_AGENT)
                .json(&json!({"metadata":{"ideType":"ANTIGRAVITY"}})),
            Duration::from_secs(8),
        )
        .await;
        match result {
            Ok(value) => {
                answered = true;
                if let Some(project) = project_id(&value) {
                    return Ok(Some(project));
                }
            }
            Err(error) => {
                if error
                    .downcast_ref::<super::LoginError>()
                    .is_some_and(|e| e.invalidated || matches!(e.status, 401 | 403))
                {
                    return Err(error);
                }
                last_error = Some(error);
            }
        }
    }
    if answered {
        Ok(None)
    } else {
        match last_error {
            Some(error) => Err(error),
            None => Ok(None),
        }
    }
}

fn project_id(value: &Value) -> Option<String> {
    ["cloudaicompanionProject", "projectId", "project"]
        .into_iter()
        .filter_map(|field| value.get(field))
        .filter_map(|value| {
            value
                .as_str()
                .or_else(|| value.get("id").and_then(Value::as_str))
        })
        .map(str::trim)
        .find(|id| !id.is_empty() && id.len() <= 256 && !id.chars().any(char::is_control))
        .map(str::to_owned)
}

pub(super) async fn available_models(
    client: &Client,
    token: &str,
    project: Option<&str>,
) -> Result<Value> {
    models_at(client, token, project, ANTIGRAVITY_BASE).await
}

async fn models_at(
    client: &Client,
    token: &str,
    project: Option<&str>,
    base: &str,
) -> Result<Value> {
    let payload = match project {
        Some(id) => json!({"project": id}),
        None => json!({}),
    };
    json_request(
        client
            .post(format!("{base}/v1internal:fetchAvailableModels"))
            .bearer_auth(token)
            .header(reqwest::header::USER_AGENT, NATIVE_OAUTH_USER_AGENT)
            .json(&payload),
    )
    .await
}

#[cfg(test)]
mod checks {
    use super::*;
    use axum::{Json, Router, http::StatusCode, routing::post};
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    };

    #[tokio::test]
    async fn antigravity_discovery_accepts_missing_metadata_without_inventing_permission() {
        let fallback_calls = Arc::new(AtomicUsize::new(0));
        let model_bodies = Arc::new(Mutex::new(Vec::<Value>::new()));
        let fallback_seen = fallback_calls.clone();
        let bodies = model_bodies.clone();
        let router = Router::new()
            .route("/primary/v1internal:loadCodeAssist", post(|| async {
                Json(json!({"cloudaicompanionProject": null}))
            }))
            .route("/fallback/v1internal:loadCodeAssist", post(move || {
                let seen = fallback_seen.clone();
                async move {
                    seen.fetch_add(1, Ordering::SeqCst);
                    Json(json!({"cloudaicompanionProject": null, "projectId": {"id": "provider-project"}}))
                }
            }))
            .route("/blocked/v1internal:loadCodeAssist", post(|| async {
                (StatusCode::FORBIDDEN, Json(json!({"error":{"code":"PERMISSION_DENIED"}})))
            }))
            .route("/v1internal:fetchAvailableModels", post(move |Json(body): Json<Value>| {
                let bodies = bodies.clone();
                async move {
                    bodies.lock().unwrap().push(body);
                    Json(json!({"models":{"provider-model":{"displayName":"Provider model"}}}))
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let client = Client::builder().no_proxy().build().unwrap();
        let primary = format!("{base}/primary");
        let fallback = format!("{base}/fallback");
        let blocked = format!("{base}/blocked");
        let project = project_at(&client, "local-fake-access", &[&primary, &fallback])
            .await
            .unwrap()
            .unwrap();
        assert_eq!(project, "provider-project");
        assert_eq!(fallback_calls.load(Ordering::SeqCst), 1);
        assert!(
            project_at(&client, "local-fake-access", &[&primary])
                .await
                .unwrap()
                .is_none()
        );
        let value = models_at(&client, "local-fake-access", None, &base)
            .await
            .unwrap();
        assert!(value["models"]["provider-model"].is_object());
        models_at(&client, "local-fake-access", Some(&project), &base)
            .await
            .unwrap();
        assert_eq!(
            *model_bodies.lock().unwrap(),
            vec![json!({}), json!({"project":"provider-project"})]
        );
        let error = project_at(&client, "local-fake-access", &[&blocked, &fallback])
            .await
            .unwrap_err();
        assert_eq!(
            error
                .downcast_ref::<super::super::LoginError>()
                .unwrap()
                .status,
            403
        );
        assert_eq!(fallback_calls.load(Ordering::SeqCst), 1);
        server.abort();
    }
}
