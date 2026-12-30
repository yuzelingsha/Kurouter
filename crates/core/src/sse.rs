use crate::{config::Protocol, protocol::ApiError};
use bytes::{Bytes, BytesMut};
use futures_util::{Stream, StreamExt};
use serde_json::Value;
use std::{borrow::Cow, pin::Pin, time::Duration};
use tokio::time::{Instant, timeout_at};
use tokio_util::sync::CancellationToken;

pub(crate) const MAX_EVENT: usize = 4 * 1024 * 1024;

pub struct Event {
    pub raw: Bytes,
    pub value: Option<Value>,
    pub terminal: bool,
    pub meaningful: bool,
    pub error_status: Option<u16>,
}

pub struct Reader {
    stream: Pin<Box<dyn Stream<Item = Result<Bytes, reqwest::Error>> + Send>>,
    buffer: BytesMut,
    pending: Bytes,
    event_limit: usize,
    ready_steps: u8,
    /// Every choice has ended although no [DONE] followed yet.
    finished: bool,
    choices: std::collections::BTreeMap<u64, bool>,
    expected: usize,
    closed: bool,
    pub(crate) produced: bool,
    image: Option<u64>,
    protocol: Protocol,
    deadline: Instant,
    idle: Duration,
    shutdown: CancellationToken,
}

impl Reader {
    pub fn new(
        response: reqwest::Response,
        protocol: Protocol,
        deadline: Instant,
        idle: Duration,
        shutdown: CancellationToken,
    ) -> Self {
        Self {
            stream: Box::pin(response.bytes_stream()),
            buffer: BytesMut::with_capacity(8192),
            pending: Bytes::new(),
            event_limit: MAX_EVENT,
            ready_steps: 0,
            finished: false,
            choices: Default::default(),
            expected: 1,
            closed: false,
            produced: false,
            image: None,
            protocol,
            deadline,
            idle,
            shutdown,
        }
    }

    pub(crate) fn allow_local_events(&mut self, limit: usize) {
        self.event_limit = limit;
    }
    pub(crate) fn allow_image_events(&mut self) {
        self.event_limit = 32 * 1024 * 1024;
    }
    /// How many answers the request asked for.
    pub(crate) fn expect(&mut self, n: u64) {
        self.expected = n.clamp(1, 128) as usize;
    }
    pub(crate) fn image_mode(&mut self, n: u64) {
        self.allow_image_events();
        self.image = Some(n);
    }
    pub async fn next(&mut self) -> Result<Option<Event>, ApiError> {
        let read_deadline = self.deadline.min(Instant::now() + self.idle);
        let mut scan_from = 0;
        loop {
            // Buffered frames and a continuously ready transport can avoid
            // timeout_at entirely. Give cancellation and the job journal a
            // chance to run even on a flood of comments or small deltas.
            self.ready_steps += 1;
            if self.ready_steps >= 64 {
                self.ready_steps = 0;
                tokio::task::yield_now().await;
            }
            if self.shutdown.is_cancelled() {
                return Err(ApiError::new(
                    self.protocol,
                    503,
                    "api_error",
                    "Gateway is stopping",
                ));
            }
            if Instant::now() >= read_deadline {
                return Err(ApiError::new(
                    self.protocol,
                    504,
                    "timeout_error",
                    "Upstream stream timed out",
                ));
            }
            if let Some(end) = event_end(&self.buffer[scan_from..]) {
                let raw = self.buffer.split_to(scan_from + end).freeze();
                let mut event = parse(self.protocol, raw).map_err(|e| {
                    if self.closed { incomplete(self.protocol) } else { e }
                })?;
                if self.protocol == Protocol::Openai
                    && let Some(rows) = event.value.as_ref().and_then(|v| v["choices"].as_array())
                {
                    for c in rows {
                        let index = c["index"].as_u64().unwrap_or(0);
                        if self.choices.len() < 128 || self.choices.contains_key(&index) {
                            *self.choices.entry(index).or_default() |=
                                c["finish_reason"].as_str().is_some_and(|r| !r.is_empty());
                        }
                    }
                }
                self.finished = !event.terminal
                    && self.choices.len() >= self.expected
                    && self.choices.values().all(|ended| *ended);
                if let Some(remaining) = self.image.as_mut() {
                    if let Some(value) = &event.value {
                        let ty = value["type"].as_str().unwrap_or_default();
                        let complete =
                            matches!(ty, "image_generation.completed" | "image_edit.completed");
                        if complete {
                            *remaining = remaining.saturating_sub(1);
                        }
                        event.terminal = complete && *remaining == 0;
                        event.meaningful = complete
                            || matches!(
                                ty,
                                "image_generation.partial_image" | "image_edit.partial_image"
                            );
                    }
                }
                if event.terminal && self.image.is_some_and(|remaining| remaining > 0) {
                    return Err(ApiError::new(
                        self.protocol,
                        502,
                        "api_error",
                        "Upstream ended before all images completed",
                    ));
                }
                // A buffered Responses request may already have generated
                // billable output even though the downstream still sees no bytes.
                if event.meaningful && event.error_status.is_none() {
                    let prelude = self.protocol == Protocol::Responses
                        && event
                            .value
                            .as_ref()
                            .and_then(|v| v["type"].as_str())
                            .is_some_and(|k| {
                                matches!(
                                    k,
                                    "response.created" | "response.queued" | "response.in_progress"
                                )
                            });
                    self.produced |= !prelude;
                }
                return Ok(Some(event));
            }
            // Only the trailing LF or LF-CR can start a delimiter in the next chunk.
            scan_from = self.buffer.len().saturating_sub(2);
            // The transport can put the end of one event and the beginning of
            // the next in a single chunk. Apply the bound to individual frames.
            let space = self.event_limit.saturating_sub(self.buffer.len());
            if space == 0 {
                return Err(ApiError::response_limit(self.protocol));
            }
            if !self.pending.is_empty() {
                let n = space.min(self.pending.len());
                self.buffer.extend_from_slice(&self.pending.split_to(n));
                continue;
            }
            if self.closed {
                // The answer is complete, only its closing line is missing.
                return Ok(std::mem::take(&mut self.finished).then(|| Event {
                    raw: Bytes::from_static(b"data: [DONE]\n\n"),
                    value: None,
                    terminal: true,
                    meaningful: false,
                    error_status: None,
                }));
            }
            let chunk = tokio::select! {
                _ = self.shutdown.cancelled() => return Err(ApiError::new(self.protocol,503,"api_error","Gateway is stopping")),
                result = timeout_at(read_deadline, self.stream.next()) => result.map_err(|_| ApiError::new(self.protocol,504,"timeout_error","Upstream stream timed out"))?,
            };
            match chunk {
                Some(Ok(bytes)) => self.pending = bytes,
                Some(Err(_)) if self.finished && self.buffer.is_empty() => self.closed = true,
                Some(Err(_)) => {
                    return Err(ApiError::new(
                        self.protocol,
                        502,
                        "api_error",
                        "Upstream stream connection failed",
                    ));
                }
                None => {
                    self.closed = true;
                    // The last event may lack its blank line. Half an event
                    // still fails, it does not hold valid JSON.
                    if !self.buffer.is_empty() {
                        self.buffer.extend_from_slice(b"\n\n");
                        scan_from = 0;
                    }
                }
            }
        }
    }
}

fn incomplete(protocol: Protocol) -> ApiError {
    ApiError::new(protocol, 502, "api_error", "Upstream ended an incomplete SSE event")
}

pub(crate) fn event_end(bytes: &[u8]) -> Option<usize> {
    // CRLF-CRLF has the same LF-CR-LF suffix as an LF followed by CRLF.
    bytes
        .windows(2)
        .enumerate()
        .find_map(|(i, pair)| match pair {
            b"\n\n" => Some(i + 2),
            b"\n\r" if bytes.get(i + 2) == Some(&b'\n') => Some(i + 3),
            _ => None,
        })
}

pub(crate) fn response_finished(value: &Value) -> bool {
    value["output"].is_array()
        && (value["status"] == "completed"
            || (value["status"] == "incomplete"
                && matches!(
                    value["incomplete_details"]["reason"].as_str(),
                    Some("max_output_tokens" | "reasoning_deadline_exceeded")
                )))
}

pub(crate) fn parse(protocol: Protocol, raw: Bytes) -> Result<Event, ApiError> {
    let invalid = || {
        ApiError::new(
            protocol,
            502,
            "api_error",
            "Upstream returned malformed SSE data",
        )
    };
    let text = std::str::from_utf8(&raw).map_err(|_| invalid())?;
    let mut lines = text.lines().filter_map(|line| {
        line.strip_prefix("data:")
            .map(|data| data.strip_prefix(' ').unwrap_or(data))
    });
    let mut data = Cow::Borrowed(lines.next().unwrap_or_default());
    for line in lines {
        let joined = data.to_mut();
        joined.push('\n');
        joined.push_str(line);
    }
    if data.is_empty() {
        return Ok(Event {
            raw,
            value: None,
            terminal: false,
            meaningful: false,
            error_status: None,
        });
    }
    if data == "[DONE]" && protocol == Protocol::Openai {
        return Ok(Event {
            raw,
            value: None,
            terminal: true,
            meaningful: false,
            error_status: None,
        });
    }
    let mut value: Value = serde_json::from_str(&data).map_err(|_| invalid())?;
    let mut raw = raw;
    if protocol == Protocol::Gemini {
        if let Some(response) = value.get_mut("response") {
            value = response.take();
            raw = Bytes::from(format!("data: {value}\n\n"));
        }
    }
    // Some Responses executors use response.done for all terminal states.
    // Normalize both views: native SSE clients consume raw, bridges consume value.
    if protocol == Protocol::Responses && value["type"] == "response.done" {
        let terminal = match value["response"]["status"].as_str() {
            Some("completed") => "response.completed",
            Some("incomplete") => "response.incomplete",
            _ => "response.failed",
        };
        value["type"] = terminal.into();
        raw = Bytes::from(format!("event: {terminal}\ndata: {value}\n\n"));
    }
    let kind = value.get("type").and_then(Value::as_str).unwrap_or("");
    let error_status = if value.get("error").is_some_and(|v| !v.is_null())
        || kind == "error"
        || kind == "response.failed"
        || (matches!(kind, "response.incomplete" | "response.completed")
            && (!response_finished(&value["response"])
                || (kind == "response.incomplete")
                    != (value["response"]["status"] == "incomplete")))
    {
        Some(error_status(&value))
    } else if protocol == Protocol::Gemini && value.pointer("/promptFeedback/blockReason").is_some()
    {
        Some(400)
    } else {
        None
    };
    let meaningful = match protocol {
        Protocol::Openai => value.get("choices").is_some_and(Value::is_array),
        Protocol::Claude => matches!(
            kind,
            "message_start"
                | "message_delta"
                | "content_block_start"
                | "content_block_delta"
                | "content_block_stop"
        ),
        Protocol::Responses => {
            error_status.is_none()
                && match kind {
                    "response.created" | "response.in_progress" => {
                        value.pointer("/response/id").is_some_and(Value::is_string)
                            && value.pointer("/response/object").and_then(Value::as_str)
                                == Some("response")
                    }
                    "response.completed" | "response.incomplete" => value
                        .pointer("/response/output")
                        .is_some_and(Value::is_array),
                    "response.output_item.added" | "response.output_item.done" => {
                        value["item"].is_object()
                    }
                    "response.content_part.added" | "response.content_part.done" => {
                        value["part"].is_object()
                    }
                    "response.output_text.delta"
                    | "response.reasoning_text.delta"
                    | "response.reasoning_summary_text.delta"
                    | "response.function_call_arguments.delta"
                    | "response.custom_tool_call_input.delta" => value["delta"].is_string(),
                    _ => false,
                }
        }
        Protocol::Gemini => value["candidates"]
            .as_array()
            .is_some_and(|a| !a.is_empty()),
    };
    Ok(Event {
        raw,
        terminal: (protocol == Protocol::Claude && kind == "message_stop")
            || (protocol == Protocol::Responses
                && error_status.is_none()
                && matches!(kind, "response.completed" | "response.incomplete"))
            || (protocol == Protocol::Gemini
                && value["candidates"].as_array().is_some_and(|a| {
                    !a.is_empty()
                        && a.iter().all(|c| {
                            c["finishReason"]
                                .as_str()
                                .is_some_and(|s| !s.is_empty() && s != "FINISH_REASON_UNSPECIFIED")
                        })
                })),
        meaningful,
        error_status,
        value: Some(value),
    })
}

pub fn error_status(value: &Value) -> u16 {
    // OpenAI-compatible errors may use a broad type and a more specific code.
    if let Some(status) = value
        .pointer("/error/code")
        .and_then(Value::as_u64)
        .filter(|s| (400..=599).contains(s))
    {
        return status as u16;
    }
    for path in [
        "/error/code",
        "/error/type",
        "/response/error/code",
        "/code",
        "/error/status",
    ] {
        let status = match value.pointer(path).and_then(Value::as_str).unwrap_or("") {
            "rate_limit_error"
            | "rate_limit_exceeded"
            | "usage_limit_reached"
            | "insufficient_quota"
            | "subscription_sharing_usage_limit_exceeded"
            | "RESOURCE_EXHAUSTED" => 429,
            "server_is_overloaded"
            | "server_overloaded"
            | "overloaded_error"
            | "subscription_sharing_usage_unavailable"
            | "subscription_sharing_user_unavailable" => 503,
            "authentication_error" | "invalid_api_key" => 401,
            "permission_error"
            | "PERMISSION_DENIED"
            | "subscription_sharing_user_not_eligible"
            | "subscription_sharing_route_not_supported"
            | "chatpass_v2_scope_not_authorized"
            | "chatpass_v2_invalid_authorization_context" => 403,
            "subscription_sharing_invalid_user" => 401,
            "not_found_error" | "model_not_found" => 404,
            "invalid_request_error"
            | "context_length_exceeded"
            | "subscription_sharing_unsupported_capability" => 400,
            _ => continue,
        };
        return status;
    }
    502
}

#[derive(Default)]
pub struct Usage {
    pub tokens: crate::stats::TokenUsage,
    base_input: Option<u64>,
    generated: Option<u64>,
    thoughts: Option<u64>,
}

impl Usage {
    pub fn observe(&mut self, protocol: Protocol, value: &Value) {
        let value = if protocol == Protocol::Gemini {
            value.get("response").unwrap_or(value)
        } else {
            value
        };
        let Some(usage) = value
            .get("usage")
            .or_else(|| value.pointer("/message/usage"))
            .or_else(|| value.pointer("/response/usage"))
            .or_else(|| value.get("usageMetadata"))
        else {
            return;
        };
        // Stream usage is cumulative. Preserve missing fields as unknown, including cache hits.
        observe_max(
            &mut self.base_input,
            usage
                .get("prompt_tokens")
                .or_else(|| usage.get("input_tokens"))
                .or_else(|| usage.get("promptTokenCount")),
        );
        observe_max(
            &mut self.generated,
            usage
                .get("completion_tokens")
                .or_else(|| usage.get("output_tokens"))
                .or_else(|| usage.get("candidatesTokenCount")),
        );
        match protocol {
            Protocol::Claude => {
                observe_max(
                    &mut self.tokens.cache_read,
                    usage.get("cache_read_input_tokens"),
                );
                observe_max(
                    &mut self.tokens.cache_write,
                    usage.get("cache_creation_input_tokens"),
                );
            }
            Protocol::Openai => {
                observe_max(
                    &mut self.tokens.cache_read,
                    usage
                        .pointer("/prompt_tokens_details/cached_tokens")
                        .or_else(|| usage.get("prompt_cache_hit_tokens")),
                );
            }
            Protocol::Responses => {
                observe_max(
                    &mut self.tokens.cache_read,
                    usage.pointer("/input_tokens_details/cached_tokens"),
                );
            }
            Protocol::Gemini => {
                observe_max(
                    &mut self.tokens.cache_read,
                    usage.get("cachedContentTokenCount"),
                );
                observe_max(&mut self.thoughts, usage.get("thoughtsTokenCount"));
            }
        }
        // Claude's input_tokens excludes cache reads and writes; other protocols include reads.
        self.tokens.input = self.base_input.map(|n| {
            if protocol == Protocol::Claude {
                n.saturating_add(self.tokens.cache_read.unwrap_or(0))
                    .saturating_add(self.tokens.cache_write.unwrap_or(0))
            } else {
                n
            }
        });
        self.tokens.output = self.generated.or(self.thoughts).map(|_| {
            self.generated
                .unwrap_or(0)
                .saturating_add(self.thoughts.unwrap_or(0))
        });
    }
}

fn observe_max(total: &mut Option<u64>, value: Option<&Value>) {
    if let Some(value) = value.and_then(Value::as_u64) {
        *total = Some(total.unwrap_or(0).max(value));
    }
}

#[cfg(test)]
mod checks {
    use super::*;
    #[test]
    fn usage_keeps_cache_denominators_and_missing_values() {
        use serde_json::json;
        let mut usage = Usage::default();
        usage.observe(Protocol::Openai, &json!({"choices":[]}));
        assert!(usage.tokens.input.is_none() && usage.tokens.output.is_none());
        assert!(usage.tokens.cache_hit_rate().is_none());
        usage.observe(Protocol::Openai, &json!({"usage":{"prompt_tokens":1000,"completion_tokens":0,"prompt_tokens_details":{"cached_tokens":0}}}));
        assert_eq!(usage.tokens.output, Some(0));
        assert_eq!(usage.tokens.cache_hit_rate(), Some(0.0));
        let mut usage = Usage::default();
        // Claude reports the uncached input separately; repeated start/delta usage isn't additive.
        let start = json!({"message":{"usage":{"input_tokens":100,"cache_read_input_tokens":800,"cache_creation_input_tokens":100,"output_tokens":1}}});
        usage.observe(Protocol::Claude, &start);
        usage.observe(Protocol::Claude, &start);
        usage.observe(Protocol::Claude, &json!({"usage":{"output_tokens":25}}));
        assert_eq!(usage.tokens.input, Some(1000));
        assert_eq!(usage.tokens.output, Some(25));
        assert_eq!(usage.tokens.cache_hit_rate(), Some(0.8));
        assert_eq!(usage.tokens.cache_write, Some(100));
        let mut usage = Usage::default();
        usage.observe(Protocol::Responses, &json!({"response":{"usage":{"input_tokens":1000,"output_tokens":40,"input_tokens_details":{"cached_tokens":600},"output_tokens_details":{"reasoning_tokens":20}}}}));
        assert_eq!(usage.tokens.output, Some(40)); // Reasoning already included.
        assert_eq!(usage.tokens.cache_hit_rate(), Some(0.6));
        let mut usage = Usage::default();
        usage.observe(Protocol::Gemini, &json!({"response":{"usageMetadata":{"promptTokenCount":1000,"cachedContentTokenCount":500,"candidatesTokenCount":20,"thoughtsTokenCount":30}}}));
        assert_eq!(usage.tokens.output, Some(50));
        assert_eq!(usage.tokens.cache_hit_rate(), Some(0.5));
        let mut usage = Usage::default();
        usage.observe(Protocol::Openai, &json!({"usage":{"prompt_tokens":1000,"completion_tokens":25,"prompt_cache_hit_tokens":700}}));
        assert_eq!(usage.tokens.cache_hit_rate(), Some(0.7));
        assert!(usage.tokens.cache_write.is_none());
    }

    #[test]
    fn native_completion_and_tool_fields() {
        let completed=parse(Protocol::Responses,Bytes::from_static(b"event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[]}}\n\n")).ok().expect("valid local event fixture");
        assert!(completed.terminal && completed.meaningful);
        let failed=parse(Protocol::Responses,Bytes::from_static(b"data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"rate_limit_exceeded\"}}}\n\n")).ok().expect("valid local event fixture");
        assert_eq!(failed.error_status, Some(429));
        assert!(!failed.terminal);
        assert!(parse(Protocol::Responses, Bytes::from_static(b"data: [DONE]\n\n")).is_err());
        let gemini=parse(Protocol::Gemini,Bytes::from_static(b"data: {\"response\":{\"candidates\":[{\"content\":{\"parts\":[{\"functionCall\":{\"name\":\"local_tool\"},\"thoughtSignature\":\"check-signature\"}]},\"finishReason\":\"STOP\"}]}}\n\n")).ok().expect("valid local event fixture");
        assert!(gemini.meaningful && gemini.terminal);
        let value = gemini.value.unwrap();
        assert_eq!(
            value
                .pointer("/candidates/0/content/parts/0/thoughtSignature")
                .and_then(Value::as_str),
            Some("check-signature")
        );
        assert!(
            String::from_utf8(gemini.raw.to_vec())
                .unwrap()
                .contains("functionCall")
        );
    }
}
