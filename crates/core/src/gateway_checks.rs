//! Real loopback HTTP checks of conversion and the SSE commitment boundary.
//! The private fixture bypasses production URL validation solely to target a
//! local fake service. Production OAuth destinations remain fixed and validated.
use super::*;
use crate::{
    Capabilities, Route, Store,
    oauth::{AccountKind, Accounts, types::Account, unix_time},
};
use std::{path::PathBuf, sync::atomic::AtomicUsize};

#[derive(Clone, Copy)]
enum Mode {
    Json,
    Before,
    After,
}
struct Mock {
    mode: Mode,
    official: AtomicUsize,
    fallback: AtomicUsize,
    received: Mutex<Vec<Value>>,
}
async fn official(State(mock): State<Arc<Mock>>, Json(payload): Json<Value>) -> Response {
    mock.official.fetch_add(1, Relaxed);
    mock.received.lock().unwrap().push(payload);
    match mock.mode {
        Mode::Json => Json(json!({"response":{"candidates":[{"content":{"role":"model","parts":[{"text":"converted answer"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":2,"cachedContentTokenCount":1,"candidatesTokenCount":3,"thoughtsTokenCount":4}}})).into_response(),
        Mode::Before => ([ ("content-type","text/event-stream") ], "data: {\"error\":{\"code\":429}}\n\n").into_response(),
        Mode::After => ([ ("content-type","text/event-stream") ], concat!(
            "data: {\"response\":{\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"first account\"}]}}]}}\n\n",
            "data: {\"error\":{\"code\":429}}\n\n"
        )).into_response(),
    }
}
async fn fallback(State(mock): State<Arc<Mock>>, Json(_): Json<Value>) -> Response {
    mock.fallback.fetch_add(1, Relaxed);
    (
        [("content-type", "text/event-stream")],
        concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"fallback answer\"}}]}\n\n",
            "data: [DONE]\n\n"
        ),
    )
        .into_response()
}
async fn chatgpt_official(State(mock): State<Arc<Mock>>, Json(payload): Json<Value>) -> Response {
    mock.official.fetch_add(1, Relaxed);
    mock.received.lock().unwrap().push(payload);
    let failed = json!({"type":"response.failed","response":{"error":{"code":"subscription_sharing_usage_limit_exceeded"}}});
    let wire = match mock.mode {
        Mode::Before => format!("data: {failed}\n\n"),
        Mode::After => format!(
            "data: {}\n\ndata: {}\n\ndata: {failed}\n\n",
            json!({"type":"response.created","response":{"id":"resp_fake","object":"response"}}),
            json!({"type":"response.output_text.delta","output_index":0,"content_index":0,"delta":"first account"})
        ),
        Mode::Json => {
            tokio::time::sleep(Duration::from_millis(15)).await;
            let complete = json!({"type":"response.completed","response":{"id":"resp_fake","object":"response","status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"ChatGPT converted answer","annotations":[]}]}],"usage":{"input_tokens":3,"output_tokens":5,"total_tokens":8,"input_tokens_details":{"cached_tokens":2}}}});
            format!(
                "data: {}\n\ndata: {}\n\ndata: {complete}\n\n",
                json!({"type":"response.created","response":{"id":"resp_fake","object":"response"}}),
                json!({"type":"response.output_text.delta","output_index":0,"content_index":0,"delta":"ChatGPT converted answer"})
            )
        }
    };
    ([("content-type", "text/event-stream")], wire).into_response()
}
struct Fixture {
    running: RunningGateway,
    upstream: JoinHandle<()>,
    mock: Arc<Mock>,
    data: PathBuf,
    key: String,
}
async fn multi_api(
    State(mock): State<Arc<Mock>>,
    uri: axum::http::Uri,
    headers: HeaderMap,
    Json(payload): Json<Value>,
) -> Response {
    let claude = uri.path().ends_with("/messages");
    let authenticated = if claude {
        headers
            .get("x-api-key")
            .is_some_and(|value| value == "fake-multi-key")
            && headers.get("anthropic-version").is_some()
    } else {
        headers
            .get("authorization")
            .is_some_and(|value| value == "Bearer fake-multi-key")
    };
    if !authenticated {
        return axum::http::StatusCode::UNAUTHORIZED.into_response();
    }
    mock.received.lock().unwrap().push(payload);
    if claude {
        Json(json!({"type":"message","content":[{"type":"text","text":"multi Claude"}]}))
            .into_response()
    } else if uri.path().ends_with("/responses") {
        Json(json!({"object":"response","status":"completed","output":[]})).into_response()
    } else {
        Json(json!({"choices":[{"message":{"role":"assistant","content":"multi OpenAI"}}]}))
            .into_response()
    }
}
impl Fixture {
    async fn new(mode: Mode) -> Self {
        Self::new_for(mode, AccountKind::Antigravity).await
    }
    async fn new_for(mode: Mode, kind: AccountKind) -> Self {
        Self::new_variant(mode, kind, false).await
    }
    async fn new_variant(mode: Mode, kind: AccountKind, multi: bool) -> Self {
        let mock = Arc::new(Mock {
            mode,
            official: AtomicUsize::new(0),
            fallback: AtomicUsize::new(0),
            received: Mutex::new(Vec::new()),
        });
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new()
            .route("/v1internal:generateContent", post(official))
            .route("/v1internal:streamGenerateContent", post(official))
            .route("/chat/completions", post(fallback))
            .route("/responses", post(chatgpt_official))
            .route("/v1/chat/completions", post(multi_api))
            .route("/v1/messages", post(multi_api))
            .route("/v1/responses", post(multi_api))
            .with_state(mock.clone());
        let upstream = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let data = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../work")
            .join(format!(
                "bridge-http-check-{}",
                crate::config::random_id(8).unwrap()
            ));
        let store = Arc::new(Store::open(&data).unwrap());
        store
            .save_account(&Account {
                id: "fake-account".into(),
                kind,
                subject: "fake-subject".into(),
                email: "fixture@example.invalid".into(),
                name: "Fixture".into(),
                client_id: "fake-native-client".into(),
                project_id: Some("fake-project".into()),
                enabled: true,
                needs_login: false,
                scope: if kind == AccountKind::Chatgpt {
                    "chatgpt.tokens.use.direct"
                } else {
                    "cloud-platform"
                }
                .into(),
                access_token: "fake-access-local-fixture".into(),
                refresh_token: "fake-refresh-local-fixture".into(),
                id_token: String::new(),
                expires_at: unix_time() + 3600,
                earliest_refresh_at: 0,
                revision: -1,
            })
            .unwrap();
        let accounts = Accounts::new(store).unwrap();
        let mut config = AppConfig::fresh().unwrap();
        config.providers = vec![
            Provider {
                id: "official".into(),
                name: "Fake official".into(),
                protocols: Vec::new(),
                protocol: if kind == AccountKind::Chatgpt {
                    Protocol::Responses
                } else {
                    Protocol::Gemini
                },
                base_url: base.clone(),
                api_key: String::new(),
                enabled: true,
                bearer_auth: true,
                oauth_account: Some("fake-account".into()),
            },
            Provider {
                id: "fallback".into(),
                name: "Fake fallback".into(),
                protocol: Protocol::Openai,
                protocols: vec![Protocol::Openai],
                base_url: base,
                api_key: "fake-local-key".into(),
                enabled: true,
                bearer_auth: true,
                oauth_account: None,
            },
        ];
        config.routes = vec![
            Route {
                id: "first".into(),
                public_model: "public-model".into(),
                provider_id: "official".into(),
                upstream_model: "native-model".into(),
                priority: 1,
                enabled: true,
                capabilities: Capabilities::default(),
            },
            Route {
                id: "second".into(),
                public_model: "public-model".into(),
                provider_id: "fallback".into(),
                upstream_model: "fallback-model".into(),
                priority: 2,
                enabled: true,
                capabilities: Capabilities::default(),
            },
        ];
        if multi {
            config.providers.truncate(1);
            let provider = &mut config.providers[0];
            provider.protocol = Protocol::Openai;
            provider.protocols = vec![Protocol::Openai, Protocol::Claude, Protocol::Responses];
            provider.base_url.push_str("/v1");
            provider.api_key = "fake-multi-key".into();
            provider.oauth_account = None;
            provider.bearer_auth = false;
            config.routes.truncate(1);
            config.validate().unwrap();
        }
        let key = config.gateway_key.clone();
        let gateway = Arc::new(Gateway {
            responses: Arc::new(background::Registry::default()),
            plugins: None,
            permits: Arc::new(Semaphore::new(4)),
            client: accounts.client.clone(),
            config,
            stats: Arc::new(Stats::default()),
            router: Mutex::new(ModelRouter::default()),
            shutdown: CancellationToken::new(),
            accounts: Some(accounts),
        });
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new()
            .route("/v1/chat/completions", post(chat))
            .route("/v1/messages", post(messages))
            .route("/v1/responses", post(responses))
            .with_state(gateway.clone());
        let shutdown = gateway.shutdown.clone();
        let task = tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(shutdown.cancelled_owned())
                .await
                .context("fixture serve")
        });
        Self {
            running: RunningGateway {
                wsl: crate::wsl::Links::default(),
                gateway,
                address,
                connections: Arc::new(Semaphore::new(1)),
                task: Some(task),
            },
            upstream,
            mock,
            data,
            key,
        }
    }
    async fn call(&self, p: Protocol, stream: bool) -> reqwest::Response {
        let mut payload = json!({"model":"public-model","messages":[{"role":"user","content":"hello"}],"stream":stream});
        if p == Protocol::Claude {
            payload["max_tokens"] = 1024.into();
        }
        if p == Protocol::Responses {
            payload = json!({"model":"public-model","input":[{"role":"user","content":"hello"}],"stream":stream});
        }
        http_client()
            .unwrap()
            .post(format!(
                "http://{}/v1/{}",
                self.running.address,
                p.endpoint()
            ))
            .bearer_auth(&self.key)
            .json(&payload)
            .timeout(Duration::from_secs(5))
            .send()
            .await
            .unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.running.gateway.shutdown.cancel();
        self.upstream.abort();
        let _ = std::fs::remove_dir_all(&self.data);
    }
}

#[tokio::test]
async fn official_conversion_runs_through_supported_http_interfaces() {
    let fixture = Fixture::new(Mode::Json).await;
    let response = fixture.call(Protocol::Claude, false).await;
    assert_eq!(response.status().as_u16(), 200);
    let value: Value = response.json().await.unwrap();
    assert_eq!(value["content"][0]["text"], "converted answer");
    assert_eq!(value["model"], "public-model");
    let response = fixture.call(Protocol::Openai, false).await;
    let value: Value = response.json().await.unwrap();
    assert_eq!(
        value["choices"][0]["message"]["content"],
        "converted answer"
    );
    let response = fixture.call(Protocol::Responses, false).await;
    assert_eq!(response.status().as_u16(), 200);
    let value: Value = response.json().await.unwrap();
    assert_eq!(value["output"][0]["content"][0]["text"], "converted answer");
    assert_eq!(value["object"], "response");
    let received = fixture.mock.received.lock().unwrap();
    assert_eq!(received[0]["model"], "native-model");
    assert_eq!(received[0]["project"], "fake-project");
    assert_eq!(
        received[0]["request"]["contents"][0]["parts"][0]["text"],
        "hello"
    );
    let stats = fixture.running.gateway.stats.snapshot();
    assert_eq!(stats.succeeded, 3);
    assert_eq!(stats.output_tokens, 21);
    let records = fixture.running.gateway.stats.recent();
    assert_eq!(records.len(), 3);
    for record in records {
        assert_eq!(record.usage.input, Some(2));
        assert_eq!(record.usage.output, Some(7));
        assert_eq!(record.usage.cache_hit_rate(), Some(0.5));
    }
}

#[tokio::test]
async fn converted_stream_can_fail_over_before_commit() {
    let fixture = Fixture::new(Mode::Before).await;
    let response = fixture.call(Protocol::Openai, true).await;
    assert_eq!(response.status().as_u16(), 200);
    let text = response.text().await.unwrap();
    assert!(text.contains("fallback answer"));
    assert!(text.ends_with("data: [DONE]\n\n"));
    assert_eq!(fixture.mock.official.load(Relaxed), 1);
    assert_eq!(fixture.mock.fallback.load(Relaxed), 1);
    assert_eq!(fixture.running.gateway.stats.snapshot().retries, 1);
    wait_diagnostics(&fixture.running.gateway.stats).await;
    let records = fixture.running.gateway.stats.recent();
    assert_eq!(records.len(), 1);
    assert!(records[0].outcome == crate::stats::Outcome::Success);
    assert_eq!(records[0].attempts.len(), 2);
    assert_eq!(records[0].attempts[0].provider_id, "official");
    assert_eq!(
        records[0].attempts[0]
            .failure
            .as_ref()
            .unwrap()
            .upstream_status,
        Some(429)
    );
    assert_eq!(records[0].attempts[1].provider_id, "fallback");
    assert!(records[0].failure.is_none());
}

#[tokio::test]
async fn converted_stream_never_failsover_after_commit() {
    for protocol in [Protocol::Openai, Protocol::Responses] {
        let fixture = Fixture::new(Mode::After).await;
        let response = fixture.call(protocol, true).await;
        assert_eq!(response.status().as_u16(), 200);
        let text = response.text().await.unwrap();
        assert!(text.contains("first account"));
        assert!(text.contains("rate_limit_error"));
        assert!(!text.contains("fallback answer"));
        assert!(!text.contains("[DONE]"));
        assert_eq!(fixture.mock.official.load(Relaxed), 1);
        assert_eq!(fixture.mock.fallback.load(Relaxed), 0);
        assert_eq!(fixture.running.gateway.stats.snapshot().failed, 1);
        wait_diagnostics(&fixture.running.gateway.stats).await;
        let records = fixture.running.gateway.stats.recent();
        assert!(records[0].outcome == crate::stats::Outcome::Interrupted);
        assert_eq!(records[0].http_status, Some(200));
        assert_eq!(
            records[0].failure.as_ref().unwrap().upstream_status,
            Some(429)
        );
        assert_eq!(records[0].attempts.len(), 1);
    }
}

async fn wait_diagnostics(stats: &Stats) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while stats.snapshot().active != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("completed request guard");
}

#[tokio::test]
async fn diagnostics_are_bounded_private_and_match_error_ids() {
    let fixture = Fixture::new_variant(Mode::Json, AccountKind::Antigravity, true).await;
    let client = http_client().unwrap();
    let url = format!("http://{}/v1/chat/completions", fixture.running.address);
    let response=client.post(&url).bearer_auth(&fixture.key).json(&json!({"model":"unknown-sensitive-model-marker","messages":[{"role":"user","content":"private-prompt-marker"}]})).send().await.unwrap();
    assert_eq!(response.status().as_u16(), 404);
    let id = response.headers()["x-request-id"]
        .to_str()
        .unwrap()
        .to_owned();
    response.bytes().await.unwrap();
    wait_diagnostics(&fixture.running.gateway.stats).await;
    let records = fixture.running.gateway.stats.recent();
    assert_eq!(records[0].id, id);
    assert!(records[0].model.is_none());
    assert!(records[0].attempts.is_empty());
    let metadata = serde_json::to_string(&records).unwrap();
    for secret in [
        "unknown-sensitive-model-marker",
        "private-prompt-marker",
        fixture.key.as_str(),
        "fake-multi-key",
        "fake-access-local-fixture",
    ] {
        assert!(!metadata.contains(secret));
    }
    let response = client
        .post(&url)
        .bearer_auth(&fixture.key)
        .body("invalid-json-with-private-marker")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 400);
    assert!(response.headers().contains_key("x-request-id"));
    response.bytes().await.unwrap();
    wait_diagnostics(&fixture.running.gateway.stats).await;
    assert!(
        !serde_json::to_string(&fixture.running.gateway.stats.recent())
            .unwrap()
            .contains("private-marker")
    );
    let response = client
        .post(&url)
        .json(&json!({"model":"public-model","messages":[{"role":"user","content":"hello"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 401);
    response.bytes().await.unwrap();
    assert_eq!(fixture.running.gateway.stats.recent().len(), 2);
    for _ in 0..70 {
        fixture
            .call(Protocol::Openai, false)
            .await
            .bytes()
            .await
            .unwrap();
    }
    wait_diagnostics(&fixture.running.gateway.stats).await;
    let records = fixture.running.gateway.stats.recent();
    assert_eq!(records.len(), 64);
    assert!(records.iter().all(|r| r.id != id));
    assert!(
        records
            .iter()
            .all(|r| r.model.as_deref() == Some("public-model") && r.http_status == Some(200))
    );
    let total = fixture.running.gateway.stats.snapshot().requests;
    fixture.running.gateway.stats.clear_recent();
    assert!(fixture.running.gateway.stats.recent().is_empty());
    assert_eq!(fixture.running.gateway.stats.snapshot().requests, total);
}

#[tokio::test]
async fn diagnostics_preserve_configured_models_during_cooldown() {
    let fixture = Fixture::new_variant(Mode::Json, AccountKind::Antigravity, true).await;
    let gateway = &fixture.running.gateway;
    let candidate = Candidate {
        provider: gateway.config.providers[0].clone(),
        route: gateway.config.routes[0].clone(),
    };
    {
        let mut router = gateway.router.lock().unwrap();
        router.failure(&candidate, 500, None, 30);
        // The remaining fraction of the first cooldown second is still cooling.
        assert_eq!(router.snapshot(&gateway.config)[0].cooldown_secs, 1);
        router.failure(&candidate, 429, Some(30), 30);
    }
    let response = fixture.call(Protocol::Openai, true).await;
    assert_eq!(response.status().as_u16(), 503);
    response.bytes().await.unwrap();
    wait_diagnostics(&gateway.stats).await;
    let records = gateway.stats.recent();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].model.as_deref(), Some("public-model"));
    assert_eq!(records[0].stream, Some(true));
    assert_eq!(records[0].http_status, Some(503));
    assert!(records[0].attempts.is_empty());
    assert_eq!(fixture.mock.official.load(Relaxed), 0);
    assert_eq!(fixture.mock.fallback.load(Relaxed), 0);
}

#[tokio::test]
async fn a_guessed_pause_never_blocks_the_only_route() {
    let fixture = Fixture::new_variant(Mode::Json, AccountKind::Antigravity, true).await;
    let gateway = &fixture.running.gateway;
    let candidate = Candidate {
        provider: gateway.config.providers[0].clone(),
        route: gateway.config.routes[0].clone(),
    };
    let fail = |status, after| gateway.router.lock().unwrap().failure(&candidate, status, after, 30);
    let refused = || gateway.router.lock().unwrap().snapshot(&gateway.config)[0].refused;
    // Neither a bare 429 nor a single timeout says that the next call fails.
    for status in [429, 504] {
        fail(status, None);
        assert!(!gateway.router.lock().unwrap().available(&candidate) && !refused());
        let response = fixture.call(Protocol::Openai, false).await;
        assert_eq!(response.status().as_u16(), 200, "{status}");
        response.bytes().await.unwrap();
    }
    assert_eq!(fixture.mock.received.lock().unwrap().len(), 2);
    // Rate limits are answers and do not add up with a later fault.
    for status in [429, 429, 429, 502] {
        fail(status, None);
    }
    assert!(!refused());
    // One that names its delay is left alone.
    fail(503, Some(30));
    assert!(refused());
    assert_eq!(fixture.call(Protocol::Openai, false).await.status().as_u16(), 503);
    assert_eq!(fixture.mock.received.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn an_unwell_upstream_is_tried_every_second_unless_there_are_others() {
    let fixture = Fixture::new_variant(Mode::Json, AccountKind::Antigravity, true).await;
    let mut config = fixture.running.gateway.config.clone();
    config.providers[0].oauth_account = None;
    let pick = |c: &crate::AppConfig, n: usize| Candidate { provider: c.providers[n].clone(), route: c.routes[n].clone() };
    let ask = crate::protocol::Request::parse(Protocol::Openai,
        json!({"model": "public-model", "messages": [{"role": "user", "content": "hi"}]})).ok().unwrap();
    let mut router = ModelRouter::default();
    // Forty requests which fail in the same moment are one interruption.
    for _ in 0..40 {
        router.failure(&pick(&config, 0), 502, None, 30);
    }
    for _ in 0..3 {
        assert_eq!(router.plan(&config, &ask, None, |_| true).ok().unwrap().len(), 1);
    }
    for _ in 0..5 {
        router.a_moment_later();
        router.failure(&pick(&config, 0), 502, None, 30);
    }
    assert!(!router.available(&pick(&config, 0)));
    assert_eq!(router.plan(&config, &ask, None, |_| true).ok().unwrap().len(), 1);
    let held = router.plan(&config, &ask, None, |_| true).err().unwrap();
    assert!(held.status.as_u16() == 503 && held.hold.is_some_and(|d| d <= Duration::from_secs(1)));
    // Trying one that hangs is slower, nobody waits for that.
    router.a_moment_later();
    let mut hangs = ModelRouter::default();
    for _ in 0..3 {
        hangs.a_moment_later();
        hangs.failure(&pick(&config, 0), 504, None, 30);
    }
    assert!(hangs.plan(&config, &ask, None, |_| true).is_ok());
    assert!(hangs.plan(&config, &ask, None, |_| true).err().unwrap().hold.is_some_and(|d| d > Duration::from_secs(9)));
    let mut second = (config.providers[0].clone(), config.routes[0].clone());
    second.0.id = "second".into();
    second.1.id = "second".into();
    second.1.provider_id = "second".into();
    config.providers.push(second.0);
    config.routes.push(second.1);
    let order: Vec<_> = router.plan(&config, &ask, None, |_| true).ok().unwrap().into_iter().map(|c| c.route.id).collect();
    assert_eq!(order, ["second"]);
    router.success(&pick(&config, 0), Protocol::Openai, "public-model", None);
    assert_eq!(router.plan(&config, &ask, None, |_| true).ok().unwrap().len(), 2);
}

#[tokio::test]
async fn a_limit_on_one_plugin_model_leaves_the_others_callable() {
    let fixture = Fixture::new_variant(Mode::Json, AccountKind::Antigravity, true).await;
    let mut config = fixture.running.gateway.config.clone();
    config.providers[0].base_url = "plugin://demo".into();
    config.providers[0].oauth_account = None;
    let mut other = config.routes[0].clone();
    other.id = "other".into();
    other.public_model = "other-model".into();
    other.upstream_model = "other-upstream".into();
    config.routes.push(other);
    let mut alias = config.routes[0].clone();
    alias.id = "alias".into();
    alias.public_model = "alias-model".into();
    config.routes.push(alias);
    let pick = |n: usize| Candidate { provider: config.providers[0].clone(), route: config.routes[n].clone() };
    let mut router = ModelRouter::default();
    let refused = |r: &ModelRouter, n: usize| r.refused(&pick(n).provider, &pick(n).route);
    router.failure(&pick(0), 429, Some(30), 30);
    // Only the limited model waits, the other one is merely asked later.
    assert!(refused(&router, 0) && !refused(&router, 1));
    assert!(!router.available(&pick(1)));
    let ask = |model: &str| crate::protocol::Request::parse(Protocol::Openai,
        json!({"model": model, "messages": [{"role": "user", "content": "hi"}]})).ok().unwrap();
    assert_eq!(router.plan(&config, &ask("other-model"), None, |_| true).ok().unwrap().len(), 1);
    let held = router.plan(&config, &ask("public-model"), None, |_| true).err().unwrap();
    assert!(held.status.as_u16() == 503 && held.retry_after == Some(30));
    // Neither another name, a shorter guess, a late success nor a new label
    // of the channel ends a delay which the upstream named.
    assert!(refused(&router, 2));
    router.failure(&pick(0), 429, None, 1);
    router.success(&pick(0), Protocol::Openai, "public-model", None);
    let mut renamed = config.clone();
    renamed.providers[0].name = "New name".into();
    let router = router.for_reload(&config, &renamed);
    assert!(refused(&router, 0) && refused(&router, 2) && !refused(&router, 1));
}

#[tokio::test]
async fn a_limit_without_a_delay_is_probed_and_ranked_last() {
    let fixture = Fixture::new_variant(Mode::Json, AccountKind::Antigravity, true).await;
    let mut config = fixture.running.gateway.config.clone();
    config.providers[0].oauth_account = None;
    let pick = |c: &crate::AppConfig, n: usize| Candidate { provider: c.providers[n].clone(), route: c.routes[n].clone() };
    let ask = crate::protocol::Request::parse(Protocol::Openai,
        json!({"model": "public-model", "messages": [{"role": "user", "content": "hi"}]})).ok().unwrap();
    let mut router = ModelRouter::default();
    router.failure(&pick(&config, 0), 429, None, 30);
    // One request tries the only route, the others wait for what it learns.
    assert_eq!(router.plan(&config, &ask, None, |_| true).ok().unwrap().len(), 1);
    let held = router.plan(&config, &ask, None, |_| true).err().unwrap();
    assert!(held.status.as_u16() == 429 && held.hold.is_some_and(|d| d <= Duration::from_secs(1)));
    router.success(&pick(&config, 0), Protocol::Openai, "public-model", None);
    for _ in 0..3 {
        assert_eq!(router.plan(&config, &ask, None, |_| true).ok().unwrap().len(), 1);
    }
    // A route in good health goes first and the limited one stays in reserve.
    let mut second = (config.providers[0].clone(), config.routes[0].clone());
    second.0.id = "second".into();
    second.1.id = "second".into();
    second.1.provider_id = "second".into();
    config.providers.push(second.0);
    config.routes.push(second.1);
    router.failure(&pick(&config, 0), 429, None, 30);
    for _ in 0..3 {
        let order: Vec<_> = router.plan(&config, &ask, None, |_| true).ok().unwrap()
            .into_iter().map(|c| c.route.id).collect();
        assert_eq!(order, ["second", config.routes[0].id.as_str()]);
    }
    // An account that has nothing left is not asked at all.
    router.failure_for(&pick(&config, 0), 429, None, 30, None, true);
    assert!(router.refused(&config.providers[0], &config.routes[0]));
    assert_eq!(router.plan(&config, &ask, None, |_| true).ok().unwrap().len(), 1);
}

#[tokio::test]
async fn diagnostics_distinguish_cancel_and_shutdown_without_health_penalty() {
    async fn slow() -> Response {
        let stream = async_stream::stream! {
            yield Ok::<Bytes,Infallible>(Bytes::from_static(b"data: {\"choices\":[{\"delta\":{\"content\":\"private-response-marker\"}}]}\n\n"));
            tokio::time::sleep(Duration::from_secs(30)).await;
            yield Ok(Bytes::from_static(b"data: [DONE]\n\n"));
        };
        let mut response = Response::new(Body::from_stream(stream));
        response
            .headers_mut()
            .insert("content-type", "text/event-stream".parse().unwrap());
        response
    }
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let upstream = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new().route("/chat/completions", post(slow)),
        )
        .await
        .unwrap();
    });
    let reserve = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = reserve.local_addr().unwrap().port();
    drop(reserve);
    let mut config = AppConfig::fresh().unwrap();
    config.settings.port = port;
    config.providers.push(Provider {
        id: "local-test".into(),
        name: "Local test".into(),
        protocol: Protocol::Openai,
        protocols: vec![Protocol::Openai],
        base_url: format!("http://{address}"),
        api_key: "fake-test-key".into(),
        enabled: true,
        bearer_auth: true,
        oauth_account: None,
    });
    config.routes.push(Route {
        id: "slow".into(),
        public_model: "slow".into(),
        provider_id: "local-test".into(),
        upstream_model: "slow".into(),
        priority: 1,
        enabled: true,
        capabilities: Capabilities::default(),
    });
    let key = config.gateway_key.clone();
    let running = Gateway::start(config).await.unwrap();
    let stats = running.gateway.stats.clone();
    let client = http_client().unwrap();
    let url = format!("http://{}/v1/chat/completions", running.address);
    let body = json!({"model":"slow","messages":[{"role":"user","content":"private-prompt-marker"}],"stream":true});
    let mut response = client
        .post(&url)
        .bearer_auth(&key)
        .json(&body)
        .send()
        .await
        .unwrap();
    assert!(response.chunk().await.unwrap().is_some());
    drop(response);
    wait_diagnostics(&stats).await;
    assert!(stats.recent()[0].outcome == crate::stats::Outcome::Cancelled);
    assert_eq!(running.gateway.health()[0].failures, 0);
    let mut response = client
        .post(&url)
        .bearer_auth(&key)
        .json(&body)
        .send()
        .await
        .unwrap();
    assert!(response.chunk().await.unwrap().is_some());
    running.stop().await.unwrap();
    drop(response);
    wait_diagnostics(&stats).await;
    let records = stats.recent();
    assert!(records[0].outcome == crate::stats::Outcome::Stopped);
    assert_eq!(stats.snapshot().failed, 0);
    let metadata = serde_json::to_string(&records).unwrap();
    assert!(
        !metadata.contains("private-prompt-marker")
            && !metadata.contains("private-response-marker")
            && !metadata.contains(&key)
    );
    upstream.abort();
}

#[tokio::test]
async fn chatgpt_chat_json_and_sse_use_responses_transport() {
    let fixture = Fixture::new_for(Mode::Json, AccountKind::Chatgpt).await;
    let response = fixture.call(Protocol::Openai, false).await;
    assert_eq!(response.status().as_u16(), 200);
    let value: Value = response.json().await.unwrap();
    assert_eq!(value["object"], "chat.completion");
    assert_eq!(
        value["choices"][0]["message"]["content"],
        "ChatGPT converted answer"
    );
    assert_eq!(value["model"], "public-model");
    let response = fixture.call(Protocol::Openai, true).await;
    assert_eq!(response.status().as_u16(), 200);
    let stream = response.text().await.unwrap();
    assert!(stream.contains("ChatGPT converted answer"));
    assert!(stream.contains("chat.completion.chunk"));
    assert!(stream.ends_with("data: [DONE]\n\n"));
    let calls = fixture.mock.received.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert!(calls.iter().all(|value| value["store"] == false
        && value["stream"] == true
        && value["model"] == "native-model"));
    assert_eq!(calls[0]["input"][0]["content"][0]["type"], "input_text");
    assert_eq!(fixture.running.gateway.stats.snapshot().output_tokens, 10);
    wait_diagnostics(&fixture.running.gateway.stats).await;
    let records = fixture.running.gateway.stats.recent();
    assert_eq!(records.len(), 2);
    for record in records {
        assert_eq!(record.usage.input, Some(3));
        assert_eq!(record.usage.output, Some(5));
        assert_eq!(record.usage.cache_read, Some(2));
        assert!(record.average_tps.is_some_and(|n| n > 0.0 && n < 1000.0));
    }
}
#[tokio::test]
async fn chatgpt_quota_errors_respect_the_commitment_boundary() {
    let before = Fixture::new_for(Mode::Before, AccountKind::Chatgpt).await;
    let response = before.call(Protocol::Openai, true).await;
    assert!(response.text().await.unwrap().contains("fallback answer"));
    assert_eq!(before.mock.fallback.load(Relaxed), 1);
    let after = Fixture::new_for(Mode::After, AccountKind::Chatgpt).await;
    let response = after.call(Protocol::Openai, true).await;
    let wire = response.text().await.unwrap();
    assert!(wire.contains("rate_limit_error"));
    assert!(!wire.contains("fallback answer"));
    assert!(!wire.contains("[DONE]"));
    assert_eq!(after.mock.fallback.load(Relaxed), 0);
}

#[tokio::test]
async fn one_key_and_base_url_support_multiple_native_protocols() {
    let fixture = Fixture::new_variant(Mode::Json, AccountKind::Antigravity, true).await;
    for protocol in [Protocol::Openai, Protocol::Claude, Protocol::Responses] {
        let response = fixture.call(protocol, false).await;
        assert_eq!(response.status().as_u16(), 200);
        let value: Value = response.json().await.unwrap();
        assert!(value.get("error").is_none());
    }
    let received = fixture.mock.received.lock().unwrap();
    assert_eq!(received.len(), 3);
    assert!(
        received
            .iter()
            .all(|value| value["model"] == "native-model")
    );
    assert!(received[0].get("messages").is_some());
    assert_eq!(received[1]["max_tokens"], 1024);
    assert!(received[2].get("input").is_some());
    let original_base = &fixture.running.gateway.config.providers[0].base_url;
    assert!(original_base.starts_with("http://127.0.0.1:") && original_base.ends_with("/v1"));
    assert_eq!(fixture.running.gateway.stats.snapshot().succeeded, 3);
}

#[tokio::test]
async fn antigravity_missing_project_remains_eligible_for_context_recovery() {
    let fixture = Fixture::new(Mode::Json).await;
    let store = fixture
        .running
        .gateway
        .accounts
        .as_ref()
        .unwrap()
        .store
        .clone();
    store
        .update_account("fake-account", |account| {
            account.project_id = None;
            Ok(())
        })
        .unwrap();
    let eligible = fixture
        .running
        .gateway
        .available_accounts(Protocol::Openai, None)
        .await
        .ok()
        .unwrap();
    assert!(eligible.contains_key("fake-account"));
    store.enable_account("fake-account", false).unwrap();
    assert!(
        !fixture
            .running
            .gateway
            .available_accounts(Protocol::Openai, None)
            .await
            .ok()
            .unwrap()
            .contains_key("fake-account")
    );
    store.enable_account("fake-account", true).unwrap();
    store
        .update_account("fake-account", |account| {
            account.needs_login = true;
            Ok(())
        })
        .unwrap();
    assert!(
        !fixture
            .running
            .gateway
            .available_accounts(Protocol::Openai, None)
            .await
            .ok()
            .unwrap()
            .contains_key("fake-account")
    );
    let chatgpt = Fixture::new_for(Mode::Json, AccountKind::Chatgpt).await;
    let store = chatgpt
        .running
        .gateway
        .accounts
        .as_ref()
        .unwrap()
        .store
        .clone();
    store
        .update_account("fake-account", |account| {
            account.scope.clear();
            Ok(())
        })
        .unwrap();
    assert!(
        !chatgpt
            .running
            .gateway
            .available_accounts(Protocol::Openai, None)
            .await
            .ok()
            .unwrap()
            .contains_key("fake-account")
    );
}

#[tokio::test]
async fn available_accounts_filters_by_model() {
    let fixture = Fixture::new(Mode::Json).await;
    let matched = fixture
        .running
        .gateway
        .available_accounts(Protocol::Openai, Some("public-model"))
        .await
        .ok()
        .unwrap();
    assert!(matched.contains_key("fake-account"));
    let unmatched = fixture
        .running
        .gateway
        .available_accounts(Protocol::Openai, Some("unknown-model"))
        .await
        .ok()
        .unwrap();
    assert!(unmatched.is_empty());
}
