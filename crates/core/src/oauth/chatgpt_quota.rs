//! Read ChatGPT plan usage with the already-authorized account's OAuth token.
//! This endpoint reports Codex plan windows, not a pay-as-you-go API balance.
use super::{
    diagnostics::{AccountQuota, QuotaCredits, QuotaMetric},
    json_request_timeout,
};
use anyhow::{Result, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::Client;
use serde_json::Value;
use std::time::{Duration, UNIX_EPOCH};

pub(super) const USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";
// Published by CPA's quota adapter; only applies to the plan-usage request.
const USER_AGENT: &str =
    "codex-tui/0.149.1 (Mac OS 26.5.2; arm64) iTerm.app/3.6.11 (codex-tui; 0.149.1)";

// Only extracts the account routing identifier from credentials already accepted
// by the OAuth/import lifecycle. This is not an identity or signature verifier.
pub(super) fn account_id(access_token: &str, id_token: &str) -> Option<String> {
    [id_token, access_token].into_iter().find_map(|token| {
        if token.len() > 32768 {
            return None;
        }
        let payload = token.split('.').nth(1)?;
        let bytes = URL_SAFE_NO_PAD.decode(payload).ok()?;
        let claims: Value = serde_json::from_slice(&bytes).ok()?;
        let id = claims["https://api.openai.com/auth"]["chatgpt_account_id"].as_str()?;
        (!id.is_empty() && id.len() <= 256 && !id.chars().any(char::is_control))
            .then(|| id.to_owned())
    })
}

pub(super) async fn read(
    client: &Client,
    token: &str,
    account: Option<&str>,
    url: &str,
) -> Result<AccountQuota> {
    let mut request = client
        .get(url)
        .bearer_auth(token)
        .header(reqwest::header::ACCEPT, "application/json")
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .header(reqwest::header::USER_AGENT, USER_AGENT);
    if let Some(account) =
        account.filter(|id| !id.is_empty() && id.len() <= 256 && !id.chars().any(char::is_control))
    {
        request = request.header("Chatgpt-Account-Id", account);
    }
    let value = json_request_timeout(request, Duration::from_secs(15)).await?;
    parse(&value, super::unix_time())
}

fn text(value: &Value) -> Option<String> {
    value
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.chars().filter(|c| !c.is_control()).take(80).collect())
}

fn number(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str()?.parse().ok())
        .filter(|v| v.is_finite())
}

fn integer(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| value.as_str()?.parse().ok())
}

fn field<'a>(value: &'a Value, snake: &str, camel: &str) -> &'a Value {
    value
        .get(snake)
        .or_else(|| value.get(camel))
        .unwrap_or(&Value::Null)
}

fn reset_at(window: &Value, now: u64) -> Option<String> {
    let absolute = field(window, "reset_at", "resetAt");
    if let Some(iso) = absolute.as_str().filter(|s| {
        s.len() <= 96 && s.contains('T') && s.contains('-') && !s.chars().any(char::is_control)
    }) {
        return Some(iso.into());
    }
    let seconds = integer(absolute)
        .map(|n| if n >= 100_000_000_000 { n / 1000 } else { n })
        .filter(|n| *n > 0 && *n <= 253402300799)
        .or_else(|| {
            now.checked_add(integer(field(
                window,
                "reset_after_seconds",
                "resetAfterSeconds",
            ))?)
        })?;
    if seconds > 253402300799 {
        return None;
    }
    let time = UNIX_EPOCH.checked_add(Duration::from_secs(seconds))?;
    Some(httpdate::fmt_http_date(time))
}

fn window_name(window: &Value, fallback: &str) -> String {
    match integer(field(window, "limit_window_seconds", "limitWindowSeconds")) {
        Some(18000) => "5 小时".into(),
        Some(604800) => "每周".into(),
        Some(seconds) if seconds > 0 && seconds <= 31536000 => {
            if seconds % 86400 == 0 {
                format!("{} 天", seconds / 86400)
            } else if seconds % 3600 == 0 {
                format!("{} 小时", seconds / 3600)
            } else {
                format!("{} 分钟", seconds.div_ceil(60))
            }
        }
        _ => fallback.into(),
    }
}

fn add_windows(metrics: &mut Vec<QuotaMetric>, name: &str, limits: &Value, now: u64) {
    for (snake, camel, fallback) in [
        ("primary_window", "primaryWindow", "短期额度"),
        ("secondary_window", "secondaryWindow", "长期额度"),
    ] {
        let window = field(limits, snake, camel);
        if !window.is_object() {
            continue;
        }
        let remaining = number(field(window, "used_percent", "usedPercent"))
            .filter(|used| (0.0..=100.0).contains(used))
            .map(|used| ((100.0 - used) / 100.0) as f32);
        metrics.push(QuotaMetric {
            name: name.into(),
            window: window_name(window, fallback),
            remaining,
            resets_at: reset_at(window, now),
        });
    }
}

fn parse(value: &Value, now: u64) -> Result<AccountQuota> {
    let mut metrics = Vec::new();
    add_windows(
        &mut metrics,
        "Codex",
        field(value, "rate_limit", "rateLimit"),
        now,
    );
    add_windows(
        &mut metrics,
        "代码审查",
        field(value, "code_review_rate_limit", "codeReviewRateLimit"),
        now,
    );
    if let Some(additional) =
        field(value, "additional_rate_limits", "additionalRateLimits").as_array()
    {
        for limit in additional.iter().take(12) {
            let name = text(field(limit, "limit_name", "limitName"))
                .or_else(|| text(field(limit, "metered_feature", "meteredFeature")))
                .unwrap_or_else(|| "附加额度".into());
            add_windows(
                &mut metrics,
                &name,
                field(limit, "rate_limit", "rateLimit"),
                now,
            );
        }
    }
    let credit = &value["credits"];
    let balance = number(&credit["balance"])
        .filter(|n| *n >= 0.0)
        .map(|n| n.to_string());
    let unlimited = credit["unlimited"].as_bool();
    let credits = (balance.is_some() || unlimited == Some(true))
        .then_some(QuotaCredits { balance, unlimited });
    ensure!(
        !metrics.is_empty() || credits.is_some(),
        "官方未返回可读取的 ChatGPT 套餐额度数据"
    );
    Ok(AccountQuota {
        metrics,
        plan: text(field(value, "plan_type", "planType")),
        credits,
        note: (field(
            field(value, "rate_limit", "rateLimit"),
            "limit_reached",
            "limitReached",
        )
        .as_bool()
            == Some(true))
        .then(|| "当前套餐额度已达到限制，恢复时间见下方。".into()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Json, Router,
        http::{HeaderMap, StatusCode},
        routing::get,
    };
    use serde_json::json;

    #[test]
    fn chatgpt_quota_windows_preserve_used_remaining_and_unknown() {
        let quota=parse(&json!({
            "plan_type":"plus",
            "rate_limit":{
                "primary_window":{"used_percent":25,"limit_window_seconds":18000,"reset_at":1792112400},
                "secondary_window":{"used_percent":100,"limit_window_seconds":604800,"reset_after_seconds":3600}
            },
            "code_review_rate_limit":{"primary_window":{"used_percent":null}},
            "additional_rate_limits":[{"limit_name":"Example model","rate_limit":{
                "primary_window":{"used_percent":0},"secondary_window":{"used_percent":101}
            }}],
            "credits":{"balance":"0.00","unlimited":false}
        }),1792108800).ok().unwrap();
        assert_eq!(quota.plan.as_deref(), Some("plus"));
        assert_eq!(quota.metrics.len(), 5);
        assert_eq!(quota.metrics[0].remaining, Some(0.75));
        assert_eq!(quota.metrics[0].window, "5 小时");
        assert!(
            quota.metrics[0]
                .resets_at
                .as_deref()
                .unwrap()
                .contains("GMT")
        );
        assert_eq!(quota.metrics[1].remaining, Some(0.0));
        assert_eq!(quota.metrics[1].window, "每周");
        assert_eq!(quota.metrics[2].remaining, None);
        assert_eq!(quota.metrics[3].remaining, Some(1.0));
        assert_eq!(quota.metrics[4].remaining, None);
        assert_eq!(quota.credits.unwrap().balance.as_deref(), Some("0"));
        assert!(parse(&json!({"plan_type":"plus"}), 1792108800).is_err());
        let camel = parse(
            &json!({"planType":"pro","rateLimit":{"primaryWindow":{
                "usedPercent":"40","limitWindowSeconds":18000,"resetAt":1792112400000_u64
            }}}),
            1792108800,
        )
        .ok()
        .unwrap();
        assert_eq!(camel.metrics[0].remaining, Some(0.6));
        assert_eq!(camel.metrics[0].resets_at, quota.metrics[0].resets_at);
    }

    #[test]
    fn chatgpt_quota_account_header_uses_claim_not_openid_subject() {
        fn token(claims: Value) -> String {
            format!(
                "fixture.{}.fixture",
                URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).unwrap())
            )
        }
        let id_token = token(
            json!({"sub":"openid-user","https://api.openai.com/auth":{"chatgpt_account_id":"account-from-id"}}),
        );
        let access = token(
            json!({"sub":"other-sub","https://api.openai.com/auth":{"chatgpt_account_id":"account-from-access"}}),
        );
        assert_eq!(
            account_id(&access, &id_token).as_deref(),
            Some("account-from-id")
        );
        assert_eq!(
            account_id("opaque-access", &id_token).as_deref(),
            Some("account-from-id")
        );
        assert!(account_id(&token(json!({"sub":"not-an-account"})), "").is_none());
        assert!(
            account_id(
                &token(json!({"https://api.openai.com/auth":{"chatgpt_account_id":"bad\nheader"}})),
                ""
            )
            .is_none()
        );
    }

    #[tokio::test]
    async fn chatgpt_quota_uses_authorized_account_and_preserves_http_errors() {
        let app = Router::new()
            .route(
                "/backend-api/wham/usage",
                get(|headers: HeaderMap| async move {
                    assert_eq!(headers["chatgpt-account-id"], "fixture-account");
                    assert_eq!(
                        headers[reqwest::header::AUTHORIZATION],
                        "Bearer local-fake-access"
                    );
                    assert_eq!(headers[reqwest::header::USER_AGENT], USER_AGENT);
                    assert_eq!(headers[reqwest::header::CONTENT_TYPE], "application/json");
                    Json(json!({"rate_limit":{"primary_window":{"used_percent":20}}}))
                }),
            )
            .route(
                "/default-account",
                get(|headers: HeaderMap| async move {
                    assert!(!headers.contains_key("chatgpt-account-id"));
                    Json(json!({"rate_limit":{"primary_window":{"used_percent":50}}}))
                }),
            )
            .route(
                "/denied",
                get(|| async {
                    (
                        StatusCode::FORBIDDEN,
                        Json(json!({"error":{"message":"private upstream detail"}})),
                    )
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = Client::builder().no_proxy().build().unwrap();
        let quota = read(
            &client,
            "local-fake-access",
            Some("fixture-account"),
            &format!("{base}/backend-api/wham/usage"),
        )
        .await
        .ok()
        .unwrap();
        assert_eq!(quota.metrics[0].remaining, Some(0.8));
        let error = read(
            &client,
            "local-fake-access",
            Some("fixture-account"),
            &format!("{base}/denied"),
        )
        .await
        .err()
        .unwrap();
        assert_eq!(
            error
                .downcast_ref::<super::super::LoginError>()
                .unwrap()
                .status,
            403
        );
        assert!(!error.to_string().contains("private upstream detail"));
        let default = read(
            &client,
            "local-fake-access",
            None,
            &format!("{base}/default-account"),
        )
        .await
        .ok()
        .unwrap();
        assert_eq!(default.metrics[0].remaining, Some(0.5));
        server.abort();
    }
}
