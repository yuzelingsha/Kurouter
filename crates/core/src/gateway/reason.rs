//! What an upstream says about a request it did not accept. The words go back
//! to the client that sent the request and are neither logged nor stored.
use super::*;

const LONGEST: usize = 600;

/// Adds the upstream's own explanation when the request itself is at fault.
/// Other failures concern credentials and accounts, which stay classified.
pub(super) fn explain(error: &mut ApiError, value: &Value, key: &str) {
    if error.routing_status() == 429 {
        allowance(error, value);
    }
    if !matches!(error.upstream_status, Some(400 | 404 | 413 | 422)) || error.routing_status() == 429 {
        return;
    }
    let said = [value.pointer("/response/error"), value.get("error"), Some(value)]
        .into_iter()
        .flatten()
        .find_map(|e| {
            let text = [Some(e), e.get("message"), e.get("detail"), e.get("msg")]
                .into_iter()
                .flatten()
                .find_map(Value::as_str)?;
            Some((text, e["code"].as_str().unwrap_or_default()))
        });
    let (text, code) = match said {
        Some((text, code)) => (tidy(text, key), code),
        None => (tidy(&fields(value), key), ""),
    };
    if text.is_empty() {
        return;
    }
    let lower = text.to_lowercase();
    let too_long = code == "context_length_exceeded"
        || ["context length", "context window", "maximum context", "prompt is too long", "上下文长度", "上下文过长"]
            .iter()
            .any(|s| lower.contains(s));
    // Coding tools compact the conversation when they recognise these.
    let known = if !too_long {
        ""
    } else if error.protocol == Protocol::Claude {
        if lower.contains("prompt is too long") { "" } else { "prompt is too long: " }
    } else {
        error.code = Some("context_length_exceeded");
        ""
    };
    error.message = format!("{}: {known}{text}", error.message);
}

/// Lists such as {"detail":[{"loc":["body","messages"],"msg":"Field required"}]}.
/// The rejected input itself stays out.
fn fields(value: &Value) -> String {
    let rows = value["detail"].as_array().or_else(|| value["errors"].as_array());
    let told = rows.into_iter().flatten().take(5).filter_map(|row| {
        let text = row["msg"].as_str().or_else(|| row["message"].as_str())?;
        let place: Vec<_> = row["loc"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|p| p.as_str().map_or_else(|| p.to_string(), str::to_owned))
            .collect();
        Some(if place.is_empty() { text.to_owned() } else { format!("{}: {text}", place.join(".")) })
    });
    told.collect::<Vec<_>>().join("; ")
}

/// Tells an account that has nothing left from one that is asked too often. Only
/// the first is worth stopping for when the upstream names no delay.
fn allowance(error: &mut ApiError, value: &Value) {
    for e in [value.pointer("/response/error"), value.get("error"), Some(value)].into_iter().flatten() {
        error.spent |= [&e["code"], &e["type"]].iter().any(|v| {
            matches!(
                v.as_str(),
                Some("insufficient_quota" | "usage_limit_reached" | "billing_hard_limit_reached")
            )
        });
        error.retry_after = error.retry_after.or_else(|| {
            ["resets_in_seconds", "retry_after"]
                .iter()
                .find_map(|k| e[*k].as_f64())
                .filter(|v| *v > 0.0)
                .map(|v| v.ceil() as u64)
        });
    }
}

/// One short line without anything that looks like a credential.
fn tidy(text: &str, key: &str) -> String {
    let text = if key.len() >= 6 { text.replace(key, "***") } else { text.to_owned() };
    let mut out = String::new();
    let mut word = String::new();
    for c in text.chars().take(LONGEST).chain(std::iter::once(' ')) {
        if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
            word.push(c);
            continue;
        }
        out.push_str(if secret(&word) { "***" } else { &word });
        word.clear();
        if !c.is_control() && !c.is_whitespace() {
            out.push(c);
        } else if !out.ends_with(' ') {
            out.push(' ');
        }
    }
    out.trim().to_owned()
}

fn secret(word: &str) -> bool {
    let has = |f: fn(&char) -> bool| word.chars().any(|c| f(&c));
    let mixed = has(char::is_ascii_digit) && has(char::is_ascii_lowercase);
    (word.starts_with("sk-") && word.len() > 8)
        || (word.len() >= 20 && mixed && has(char::is_ascii_uppercase))
        || (word.len() >= 32 && mixed && !word.contains(['-', '_']))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn told(protocol: Protocol, status: u16, value: Value) -> ApiError {
        let mut error = upstream_error(protocol, status);
        explain(&mut error, &value, "plain-key");
        error
    }

    #[test]
    fn a_used_up_allowance_is_told_from_a_busy_moment() {
        let e = told(Protocol::Openai, 429, json!({"error":{"type":"usage_limit_reached","resets_in_seconds":90.5}}));
        assert_eq!((e.spent, e.retry_after), (true, Some(91)));
        let e = told(Protocol::Openai, 429, json!({"error":{"code":"insufficient_quota","message":"why"}}));
        assert!(e.spent && !e.message.contains("why"));
        let e = told(Protocol::Openai, 429, json!({"error":{"code":"rate_limit_exceeded"}}));
        assert_eq!((e.spent, e.retry_after), (false, None));
    }

    #[test]
    fn the_reason_reaches_the_client_without_credentials() {
        let long = json!({"error":{"message":"This model's maximum context length is 128000 tokens.","code":"context_length_exceeded"}});
        let e = told(Protocol::Openai, 400, long.clone());
        assert!(e.message.ends_with(": This model's maximum context length is 128000 tokens."));
        assert_eq!(e.payload()["error"]["code"], "context_length_exceeded");
        assert_eq!(e.payload()["error"]["type"], "invalid_request_error");
        assert!(told(Protocol::Claude, 400, long).message.contains("prompt is too long: This"));
        let e = told(Protocol::Openai, 422, json!({"detail":"bad plain-key\n sk-abcdef123456 Abcdefghij0123456789X deadbeefdeadbeefdeadbeefdeadbeef01 messages.1.content"}));
        assert!(e.message.ends_with(": bad *** *** *** *** messages.1.content"), "{}", e.message);
        let e = told(Protocol::Openai, 422, json!({"detail":[{"loc":["body","messages",0],"msg":"Field required","input":"private"}]}));
        assert!(e.message.ends_with(": body.messages.0: Field required"), "{}", e.message);
        assert!(!told(Protocol::Openai, 401, json!({"error":"why"})).message.contains("why"));
        assert_eq!(told(Protocol::Openai, 400, json!({"error":{"message":null}})).message, upstream_error(Protocol::Openai, 400).message);
    }
}
