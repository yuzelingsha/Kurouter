//! Read-only account diagnostics. No configuration changes or automatic probes.
use super::{
    ANTIGRAVITY_BASE, AccountKind, Accounts, CHATGPT_BASE, LoginError, json_request_timeout,
};
use crate::{Protocol, Provider, protocol::Request, sse};
use anyhow::{Context, Result, ensure};
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

#[derive(serde::Serialize)]
pub struct QuotaMetric {
    pub name: String,
    pub window: String,
    pub remaining: Option<f32>,
    pub resets_at: Option<String>,
}

pub struct QuotaCredits {
    pub balance: Option<String>,
    pub unlimited: Option<bool>,
}

pub struct AccountQuota {
    pub metrics: Vec<QuotaMetric>,
    pub plan: Option<String>,
    pub credits: Option<QuotaCredits>,
    pub note: Option<String>,
}

pub struct ConnectionCheck {
    pub model: String,
    pub elapsed_ms: u64,
}

impl Accounts {
    pub async fn quota(self: &Arc<Self>, id: &str) -> Result<AccountQuota> {
        tokio::time::timeout(Duration::from_secs(40), async {
            let mut credential = self.access(id, false).await?;
            // A quota endpoint can reject a usable inference token. Only the
            // token exchange can establish that the refresh grant is gone.
            match credential.kind {
                AccountKind::Chatgpt => {
                    ensure!(
                        credential.chatgpt_codex,
                        "当前账号使用旧版登录授权，请点击「重新登录」升级后读取额度"
                    );
                    super::chatgpt_quota::read(
                        &self.client,
                        &credential.access_token,
                        credential.chatgpt_account_id.as_deref(),
                        super::chatgpt_quota::USAGE_URL,
                    )
                    .await
                }
                AccountKind::Antigravity => {
                    if credential.project_id.is_none() {
                        if let Ok(Some(project)) =
                            self.google_project(&credential.access_token).await
                        {
                            credential = self.remember_project(id, &credential, project).await?;
                        }
                    }
                    antigravity_quota(
                        &self.client,
                        &credential.access_token,
                        credential.project_id.as_deref(),
                        ANTIGRAVITY_BASE,
                    )
                    .await
                }
            }
            .map_err(|e| {
                if e.downcast_ref::<LoginError>()
                    .is_some_and(|err| err.status == 401)
                {
                    e.context("额度接口拒绝了本次请求（HTTP 401），已保留账号登录")
                } else {
                    e
                }
            })
        })
        .await
        .map_err(|_| anyhow::anyhow!("读取额度超时，请稍后重试"))?
    }

    pub async fn check_connection(
        self: &Arc<Self>,
        id: &str,
        preferred_model: Option<&str>,
    ) -> Result<ConnectionCheck> {
        if let Some(model) = preferred_model {
            ensure!(
                !model.trim().is_empty()
                    && model.len() <= 256
                    && !model.chars().any(char::is_control),
                "请选择有效的测试模型"
            );
        }
        let started = Instant::now();
        tokio::time::timeout(Duration::from_secs(30), async {
            let credential = self.inference_access(id).await?;
            let kind = credential.kind;
            let model = if let Some(model) = preferred_model {
                model.to_owned()
            } else if kind == AccountKind::Chatgpt {
                // Account health tests use a native ID returned for this account,
                // independent of configured public aliases and route settings.
                self.models(id).await?.into_iter().next()
                    .context("官方未返回可用于连通测试的模型")?.id
            } else {
                super::antigravity_model_presets().into_iter().next()
                    .context("未配置 Antigravity 测试模型")?.id
            };
            let (protocol, base, payload) = match kind {
                AccountKind::Antigravity => (Protocol::Gemini, ANTIGRAVITY_BASE, json!({
                    "model": model, "stream":true, "contents": [{"role":"user", "parts":[{"text":"Reply with OK only."}]}],
                    "generationConfig":{"maxOutputTokens":32}
                })),
                AccountKind::Chatgpt => (Protocol::Responses, CHATGPT_BASE, json!({
                    "model":model, "instructions":"Reply with OK only. Do not use tools.",
                    "input":[{"role":"user","content":[{"type":"input_text","text":"Connection test. Reply OK."}]}],
                    "store":false, "stream":true
                })),
            };
            let provider = Provider {
                id:"account-connection-check".into(), name:"Account connection check".into(),
                protocol, protocols:Vec::new(), base_url:base.into(), api_key:String::new(),
                enabled:true, bearer_auth:true, oauth_account:Some(id.into()),
            };
            let inference = Request::parse(protocol, payload)
                .map_err(|_| anyhow::anyhow!("无法构造测试请求"))?;
            let request_id=crate::config::random_id(8)?;
            let request = super::inference::request(&self.client, &provider, &inference,
                credential, &request_id, None)
                .map_err(|error| anyhow::anyhow!("{}", error.message))?;
            let response = request.timeout(Duration::from_secs(25)).send().await
                .map_err(|error| anyhow::anyhow!(if error.is_timeout() {
                    "连接官方推理服务超时，请检查系统代理或网络"
                } else if error.is_connect() {
                    "无法建立官方服务连接，请检查系统代理、网络或证书"
                } else { "无法发送连通测试请求" }))?;
            let status = response.status();
            if !status.is_success() {
                let mut body = Vec::new();
                let mut chunks = response.bytes_stream();
                while let Some(Ok(chunk)) = chunks.next().await {
                    if body.len() + chunk.len() > 64 * 1024 { break; }
                    body.extend_from_slice(&chunk);
                }
                let value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                let reason = connection_failure_message(status.as_u16(), &value);
                return Err(anyhow::Error::new(LoginError {
                    status:status.as_u16(), invalidated:false
                }).context(reason));
            }
            // All Antigravity models support the native streaming transport;
            // hosted Claude models require it even for a short connection probe.
            // Judge actual frames, rather than the upstream MIME label.
            let mut reader=sse::Reader::new(response, protocol,
                tokio::time::Instant::now()+Duration::from_secs(25),
                Duration::from_secs(15), CancellationToken::new());
            let mut bytes=0;
            let mut completed=false;
            while let Some(event)=reader.next().await
                .map_err(|_| anyhow::anyhow!("测试流式响应中断或格式错误"))? {
                bytes+=event.raw.len();
                ensure!(bytes <= 512*1024, "测试响应超过大小限制");
                ensure!(event.error_status.is_none(), "官方服务返回了失败的流式结果");
                if event.terminal && event.meaningful {completed=true;break;}
            }
            ensure!(completed, "测试流在请求完成前结束");
            Ok(ConnectionCheck { model, elapsed_ms:started.elapsed().as_millis().min(u64::MAX as u128) as u64 })
        }).await.map_err(|_| anyhow::anyhow!("连通测试超时，请稍后重试"))?
    }
}

// Upstream error text can echo submitted content. Classify it in memory and
// expose only fixed descriptions; never return or log the response body.
fn connection_failure_message(status: u16, value: &Value) -> String {
    let message = value
        .pointer("/error/message")
        .and_then(Value::as_str)
        .or_else(|| value.get("detail").and_then(Value::as_str))
        .or_else(|| value.get("message").and_then(Value::as_str))
        .unwrap_or_default()
        .to_ascii_lowercase();
    let reason = if status == 401 {
        "推理接口拒绝了本次请求，已保留账号登录"
    } else if message.contains("model")
        && [
            "not found",
            "not exist",
            "not supported",
            "unsupported",
            "not available",
            "unknown model",
            "invalid model",
        ]
        .iter()
        .any(|text| message.contains(text))
    {
        "当前账号不支持所选测试模型，请检查模型设置中的上游模型 ID"
    } else if message.contains("instructions")
        && (message.contains("required") || message.contains("missing"))
    {
        "测试请求缺少官方要求的 instructions 字段"
    } else if message.contains("version") || message.contains("user-agent") {
        "官方拒绝了客户端版本或请求标识"
    } else if status == 403 && (message.contains("validation") || message.contains("verify")) {
        "官方要求验证账号，请在官方客户端完成验证"
    } else if status == 403
        && (message.contains("region")
            || message.contains("location")
            || message.contains("country"))
    {
        "官方服务不支持当前访问地区"
    } else if status == 403 {
        "官方拒绝了推理请求；账号额度可读取不代表该模型可调用"
    } else if status == 429 {
        "当前账号或模型触发调用限额，请稍后重试"
    } else if status >= 500 {
        "官方推理服务暂时不可用"
    } else if status == 400 || status == 422 {
        "官方拒绝了测试请求的模型或参数格式"
    } else {
        "官方未接受连通测试请求"
    };
    format!("HTTP {status}：{reason}")
}

async fn antigravity_quota(
    client: &reqwest::Client,
    token: &str,
    project: Option<&str>,
    base: &str,
) -> Result<AccountQuota> {
    let payload = project
        .map(|id| json!({"project": id}))
        .unwrap_or_else(|| json!({}));
    // Model quotas are the primary result. The grouped quota endpoint is optional.
    // A permission error on the primary call must not trigger endpoint/account rotation.
    let value = json_request_timeout(
        client
            .post(format!("{base}/v1internal:fetchAvailableModels"))
            .bearer_auth(token)
            .header(
                reqwest::header::USER_AGENT,
                super::google::NATIVE_OAUTH_USER_AGENT,
            )
            .json(&payload),
        Duration::from_secs(10),
    )
    .await?;
    let model_quota = parse_model_quota(&value);
    let summary = json_request_timeout(
        client
            .post(format!("{base}/v1internal:retrieveUserQuotaSummary"))
            .bearer_auth(token)
            .header(
                reqwest::header::USER_AGENT,
                super::google::NATIVE_OAUTH_USER_AGENT,
            )
            .json(&payload),
        Duration::from_secs(5),
    )
    .await
    .and_then(|value| parse_summary(&value));
    match (model_quota, summary) {
        (model_quota, Ok(mut summary)) => {
            if let Ok(model_quota) = model_quota {
                for metric in model_quota.metrics {
                    if !summary
                        .metrics
                        .iter()
                        .any(|existing| existing.name == metric.name)
                    {
                        summary.metrics.push(metric);
                    }
                }
            }
            Ok(summary)
        }
        (Ok(mut quota), Err(error)) => {
            quota.note = Some(match error.downcast_ref::<LoginError>() {
                Some(status) => {
                    format!("共享额度已更新，分时窗口暂不可用（HTTP {}）", status.status)
                }
                None => "共享额度已更新，暂未取得分时窗口".into(),
            });
            Ok(quota)
        }
        (Err(error), Err(_)) => Err(error),
    }
}

fn safe_label(value: &Value, fallback: &str) -> String {
    value
        .as_str()
        .unwrap_or(fallback)
        .chars()
        .filter(|c| !c.is_control())
        .take(80)
        .collect()
}

fn fraction(value: &Value, percent: bool) -> Option<f32> {
    let n = value
        .as_f64()
        .or_else(|| value.as_str()?.trim().trim_end_matches('%').parse().ok())?;
    let n = if percent { n / 100.0 } else { n };
    (n.is_finite() && (0.0..=1.0).contains(&n)).then_some(n as f32)
}

fn reset(value: &Value) -> Option<String> {
    value
        .as_str()
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().filter(|c| !c.is_control()).take(96).collect())
}

fn parse_summary(value: &Value) -> Result<AccountQuota> {
    let groups = value
        .get("groups")
        .or_else(|| value["quotaSummary"].get("groups"))
        .and_then(Value::as_array)
        .context("官方未返回可读取的分时额度数据")?;
    let mut metrics: Vec<QuotaMetric> = Vec::new();
    let mut ambiguous = false;
    for group in groups.iter().take(16) {
        let label = safe_label(&group["displayName"], "").to_ascii_lowercase();
        let name = if label.contains("gemini") {
            "Gemini"
        } else if label.contains("claude") || label.contains("gpt") || label.contains("3p") {
            "Claude / GPT"
        } else {
            continue;
        };

        let Some(buckets) = group["buckets"].as_array() else {
            continue;
        };
        for bucket in buckets.iter().take(2) {
            let identifier = format!(
                "{} {} {}",
                safe_label(&bucket["window"], ""),
                safe_label(&bucket["bucketId"], ""),
                safe_label(&bucket["name"], "")
            )
            .to_ascii_lowercase();
            let window = if identifier.contains("week")
                || identifier.contains("7d")
                || identifier.contains("seven_days")
            {
                "每周".into()
            } else if identifier.contains("5h") || identifier.contains("hour") {
                "5 小时".into()
            } else {
                safe_label(&bucket["displayName"], "分时额度")
            };
            let metric = QuotaMetric {
                name: name.to_owned(),
                window,
                remaining: fraction(&bucket["remainingFraction"], false),
                resets_at: reset(&bucket["resetTime"]),
            };
            if let Some(existing) = metrics
                .iter_mut()
                .find(|existing| existing.name == metric.name && existing.window == metric.window)
            {
                if existing.remaining != metric.remaining || existing.resets_at != metric.resets_at
                {
                    existing.remaining = None;
                    existing.resets_at = None;
                    ambiguous = true;
                }
            } else {
                metrics.push(metric);
            }
        }
    }
    ensure!(!metrics.is_empty(), "官方未返回可读取的分时额度数据");
    Ok(AccountQuota {
        metrics,
        plan: None,
        credits: None,
        note: ambiguous.then(|| "官方返回的同组窗口不一致，暂不合并其数值".into()),
    })
}

fn parse_model_quota(value: &Value) -> Result<AccountQuota> {
    let models = value["models"]
        .as_object()
        .context("官方额度响应格式不正确")?;
    // The model catalog mirrors shared pools. Read one fixed representative per pool;
    // never add model fractions or invent a "lowest model" account quota.
    let groups: [(&str, &[&str]); 2] = [
        (
            "Gemini",
            &["gemini-3.8-flash-medium", "gemini-3.8-flash-high"],
        ),
        (
            "Claude / GPT",
            &[
                "claude-opus-4-6-thinking",
                "gpt-oss-120b",
                "gpt-oss-120b-medium",
            ],
        ),
    ];
    let metrics = groups
        .into_iter()
        .filter_map(|(name, ids)| {
            let native = ids.iter().find_map(|id| models.get(*id))?;
            let quota = &native["quotaInfo"];
            Some(QuotaMetric {
                name: name.into(),
                window: "共享额度".into(),
                remaining: fraction(&quota["remainingFraction"], false),
                resets_at: reset(&quota["resetTime"]),
            })
        })
        .collect::<Vec<_>>();
    ensure!(!metrics.is_empty(), "官方未返回可读取的分组额度");
    Ok(AccountQuota {
        metrics,
        plan: None,
        credits: None,
        note: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Json, Router,
        http::{HeaderMap, StatusCode},
        routing::post,
    };
    use std::sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    };

    #[test]
    fn connection_failures_explain_known_causes_without_echoing_content() {
        let message = connection_failure_message(
            400,
            &json!({"error":{"message":
            "The model 'private-example-model' is not supported. user content: private-content"}}),
        );
        assert!(message.contains("上游模型 ID"));
        assert!(!message.contains("private-example-model"));
        assert!(!message.contains("private-content"));
        assert!(
            connection_failure_message(
                403,
                &json!({"error":{"message":"Client version is outdated"}})
            )
            .contains("客户端版本")
        );
        assert!(connection_failure_message(429, &Value::Null).contains("调用限额"));
    }

    #[test]
    fn antigravity_quota_missing_values_stay_unknown() {
        let quota = parse_summary(&json!({"quotaSummary":{"groups":[
            {"displayName":"Gemini", "modelIds":["gemini-3.8-flash-medium"], "buckets":[
                {"name":"QUOTA_BUCKET_NAME_FIVE_HOURS","remainingFraction":0.25},
                {"name":"QUOTA_BUCKET_NAME_SEVEN_DAYS","remainingFraction":null}
            ]},
            {"displayName":"Claude", "modelIds":["claude-opus-4-6-thinking"], "buckets":[
                {"name":"QUOTA_BUCKET_NAME_FIVE_HOURS","remainingFraction":1.01}
            ]}
        ]}}))
        .ok()
        .unwrap();
        assert_eq!(quota.metrics.len(), 3);
        assert_eq!(quota.metrics[0].name, "Gemini");
        assert_eq!(quota.metrics[0].window, "5 小时");
        assert_eq!(quota.metrics[0].remaining, Some(0.25));
        assert_eq!(quota.metrics[1].window, "每周");
        assert_eq!(quota.metrics[1].remaining, None);
        assert_eq!(quota.metrics[2].remaining, None);
        assert!(parse_summary(&json!({"quotaSummary":{"groups":[]}})).is_err());
        let shared = parse_model_quota(&json!({"models":{
            "gemini-3.8-flash-medium":{"quotaInfo":{"remainingFraction":0.8}},
            "gemini-3.8-flash-high":{"quotaInfo":{"remainingFraction":0.8}},
            "claude-opus-4-6-thinking":{"quotaInfo":{"remainingFraction":0.4}},
            "gpt-oss-120b-medium":{"quotaInfo":{"remainingFraction":0.4}}
        }}))
        .unwrap();
        assert_eq!(shared.metrics.len(), 2);
        assert_eq!(shared.metrics[0].name, "Gemini");
        assert_eq!(shared.metrics[1].name, "Claude / GPT");
        assert_eq!(shared.metrics[1].remaining, Some(0.4));

        let native = parse_summary(&json!({"groups":[{"displayName":"Gemini", "buckets":[
            {"bucketId":"gemini-5h","window":"5h","remainingFraction":0.6},
            {"bucketId":"gemini-weekly","window":"weekly","remainingFraction":0.2}
        ]}]}))
        .ok()
        .unwrap();
        assert_eq!(native.metrics[0].window, "5 小时");
        assert_eq!(native.metrics[1].window, "每周");
        assert_eq!(native.metrics[1].remaining, Some(0.2));
        let zero = parse_model_quota(&json!({"models":{
            "gpt-oss-120b":{"quotaInfo":{"remainingFraction":0}},
            "gemini-3.8-flash-medium":{"quotaInfo":{}}
        }}))
        .ok()
        .unwrap();
        assert!(
            zero.metrics
                .iter()
                .any(|m| m.name == "Claude / GPT" && m.remaining == Some(0.0))
        );
        assert!(
            zero.metrics
                .iter()
                .any(|m| m.name == "Gemini" && m.remaining.is_none())
        );
    }

    #[tokio::test]
    async fn antigravity_quota_summary_403_preserves_model_quota() {
        let calls = Arc::new(Mutex::new(Vec::<String>::new()));
        let model_calls = calls.clone();
        let summary_calls = calls.clone();
        let denied_summary = Arc::new(AtomicUsize::new(0));
        let denied_seen = denied_summary.clone();
        let app=Router::new()
            .route("/partial/v1internal:fetchAvailableModels", post(move |headers:HeaderMap, Json(body):Json<Value>| {
                let calls=model_calls.clone();
                async move {
                    assert_eq!(headers[reqwest::header::USER_AGENT],super::super::google::NATIVE_OAUTH_USER_AGENT);
                    assert_eq!(headers[reqwest::header::AUTHORIZATION],"Bearer local-fake-access");
                    assert_eq!(body,json!({"project":"fixture-project"}));
                    calls.lock().unwrap().push("models".into());
                    Json(json!({"models":{"gpt-oss-120b-medium":{"quotaInfo":{"remainingFraction":0.75}}}}))
                }
            }))
            .route("/partial/v1internal:retrieveUserQuotaSummary", post(move |headers:HeaderMap, Json(body):Json<Value>| {
                let calls=summary_calls.clone();
                async move {
                    assert_eq!(headers[reqwest::header::USER_AGENT],super::super::google::NATIVE_OAUTH_USER_AGENT);
                    assert_eq!(body,json!({"project":"fixture-project"}));
                    calls.lock().unwrap().push("summary".into());
                    StatusCode::FORBIDDEN
                }
            }))
            .route("/denied/v1internal:fetchAvailableModels", post(|| async { StatusCode::FORBIDDEN }))
            .route("/denied/v1internal:retrieveUserQuotaSummary",post(move || {
                let seen=denied_seen.clone();
                async move { seen.fetch_add(1,Ordering::SeqCst); Json(json!({})) }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let quota = antigravity_quota(
            &client,
            "local-fake-access",
            Some("fixture-project"),
            &format!("{base}/partial"),
        )
        .await
        .ok()
        .unwrap();
        assert_eq!(quota.metrics[0].remaining, Some(0.75));
        assert!(quota.note.as_deref().unwrap().contains("403"));
        assert_eq!(*calls.lock().unwrap(), vec!["models", "summary"]);
        let error = antigravity_quota(
            &client,
            "local-fake-access",
            None,
            &format!("{base}/denied"),
        )
        .await
        .err()
        .unwrap();
        assert_eq!(error.downcast_ref::<LoginError>().unwrap().status, 403);
        assert_eq!(denied_summary.load(Ordering::SeqCst), 0);
        server.abort();
    }
}
