use crate::config::{Capabilities, Protocol};
use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};

pub struct Request {
    pub protocol: Protocol,
    pub model: String,
    pub stream: bool,
    pub tools: bool,
    pub thinking: bool,
    pub vision: bool,
    // Keep the complete protocol payload. Only `model` is changed for routing.
    pub payload: Value,
}

pub(crate) fn persistent_reasoning(payload: &Value) -> bool {
    // The public Responses API hosts clock. Codex instead supplies its
    // own clock namespace and manages the deadline across tool results.
    !payload["reasoning"]["experimental"]["persistent"].is_null()
        || (payload["reasoning"]["effort"] == "disabled"
            && payload["tools"].as_array().is_some_and(|tools| {
                tools
                    .iter()
                    .any(|t| t["type"] == "namespace" && t["name"] == "clock")
            }))
}

fn validate_persistent(payload: &Value) -> Result<(), ApiError> {
    let bad = |message| ApiError::new(Protocol::Responses, 400, "invalid_request_error", message);
    if payload["reasoning"]["experimental"]["persistent"]["deadline"] != "24h" {
        return Err(bad("Persistent reasoning requires a 24h deadline"));
    }
    if !payload["reasoning"]["effort"].is_null() || !payload["reasoning_effort"].is_null() {
        return Err(bad("Omit reasoning effort when using persistent reasoning"));
    }
    if !payload["tools"]
        .as_array()
        .is_some_and(|tools| tools.iter().any(|t| t["type"] == "clock"))
    {
        return Err(bad("Persistent reasoning requires the hosted clock tool"));
    }
    if ["conversation", "truncation", "multi_agent"]
        .iter()
        .any(|field| !payload[*field].is_null())
    {
        return Err(bad(
            "Persistent reasoning does not support conversation, truncation or multi_agent",
        ));
    }
    Ok(())
}

impl Request {
    pub fn parse(protocol: Protocol, payload: Value) -> Result<Self, ApiError> {
        let invalid = || {
            ApiError::new(
                protocol,
                400,
                "invalid_request_error",
                "Expected a model, valid protocol input and an optional boolean stream",
            )
        };
        let model = payload
            .get("model")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty() && s.len() <= 256)
            .ok_or_else(invalid)?
            .to_owned();
        let messages: &[Value] = match protocol {
            Protocol::Openai | Protocol::Claude => payload
                .get("messages")
                .and_then(Value::as_array)
                .filter(|m| !m.is_empty())
                .ok_or_else(invalid)?,
            Protocol::Gemini => payload
                .get("contents")
                .and_then(Value::as_array)
                .filter(|m| !m.is_empty())
                .ok_or_else(invalid)?,
            Protocol::Responses => {
                if !payload["reasoning"]["experimental"]["persistent"].is_null() {
                    validate_persistent(&payload)?;
                }
                let input = payload.get("input").ok_or_else(invalid)?;
                if input.as_str().is_some_and(|s| !s.is_empty()) {
                    &[]
                } else {
                    input
                        .as_array()
                        .filter(|a| !a.is_empty())
                        .ok_or_else(invalid)?
                        .as_slice()
                }
            }
        };
        let stream = match payload.get("stream") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(b)) => *b,
            _ => return Err(invalid()),
        };
        if protocol == Protocol::Claude
            && payload
                .get("max_tokens")
                .and_then(Value::as_u64)
                .filter(|n| *n > 0)
                .is_none()
        {
            return Err(ApiError::new(
                protocol,
                400,
                "invalid_request_error",
                "Claude requests require a positive max_tokens",
            ));
        }
        let tools = payload
            .get("tools")
            .is_some_and(|v| v.as_array().is_none_or(|a| !a.is_empty()))
            || messages.iter().any(|m| {
                m.get("role").and_then(Value::as_str) == Some("tool")
                    || m.get("tool_calls").is_some()
            });
        let thinking = payload.get("thinking").is_some_and(|t| {
            !t.is_null() && t.get("type").and_then(Value::as_str) != Some("disabled")
        }) || messages.iter().any(|m| {
            m["reasoning_content"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
        }) || payload
            .get("reasoning_effort")
            .is_some_and(|t| !t.is_null() && t.as_str() != Some("none"))
            || payload
                .get("reasoning")
                .is_some_and(|r| !r.is_null() && r["effort"].as_str() != Some("none"));
        let mut features = Capabilities {
            tools,
            thinking,
            vision: false,
        };
        inspect_features(&payload, &mut features);
        Ok(Self {
            protocol,
            model,
            stream,
            tools: features.tools,
            thinking: features.thinking,
            vision: features.vision,
            payload,
        })
    }
}

fn inspect_features(value: &Value, features: &mut Capabilities) {
    if features.tools && features.thinking && features.vision {
        return;
    }
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                match key.as_str() {
                    "type" => match child.as_str() {
                        Some(
                            "tool_use"
                            | "tool_result"
                            | "server_tool_use"
                            | "function_call"
                            | "function_call_output",
                        ) => features.tools = true,
                        Some("thinking" | "redacted_thinking" | "reasoning") => {
                            features.thinking = true
                        }
                        Some("image" | "image_url" | "input_image") => features.vision = true,
                        _ => {}
                    },
                    "functionCall" | "functionResponse" => features.tools = true,
                    "thinkingConfig" | "thoughtSignature" => features.thinking = true,
                    "inlineData" | "fileData" => features.vision = true,
                    "id" | "tool_call_id" | "tool_use_id" | "call_id" if !features.thinking => {
                        features.thinking =
                            child.as_str().is_some_and(crate::bridge::signed_tool_id);
                    }
                    _ => {}
                }
                inspect_features(child, features);
            }
        }
        Value::Array(items) => {
            for item in items {
                inspect_features(item, features);
            }
        }
        _ => {}
    }
}

pub struct ApiError {
    pub protocol: Protocol,
    pub status: StatusCode,
    pub kind: &'static str,
    pub message: String,
    pub retry_after: Option<u64>,
    pub upstream_status: Option<u16>,
    /// A more specific code that clients act on.
    pub code: Option<&'static str>,
    /// The account has nothing left, whatever the client gets to see.
    pub(crate) spent: bool,
    /// Worth asking the router again after this time.
    pub(crate) hold: Option<std::time::Duration>,
}

impl ApiError {
    pub fn new(
        protocol: Protocol,
        status: u16,
        kind: &'static str,
        message: impl Into<String>,
    ) -> Self {
        Self {
            protocol,
            status: StatusCode::from_u16(status).expect("static HTTP status"),
            kind,
            message: message.into(),
            retry_after: None,
            upstream_status: None,
            code: None,
            spent: false,
            hold: None,
        }
    }
    // A local size limit is terminal. It says nothing about the health of the
    // selected credential, and replaying the request could bill the user twice.
    pub(crate) fn response_limit(protocol: Protocol) -> Self {
        Self::new(
            protocol,
            502,
            "response_too_large",
            "Upstream response exceeds the gateway size limit",
        )
    }
    pub(crate) fn is_response_limit(&self) -> bool {
        self.kind == "response_too_large"
    }
    // Retain the executor's actual status for diagnostics while scheduling
    // quota failures across all aliases sharing the exhausted account.
    pub(crate) fn routing_status(&self) -> u16 {
        if self.kind == "insufficient_quota" {
            429
        } else {
            self.upstream_status.unwrap_or(self.status.as_u16())
        }
    }
    pub fn payload(&self) -> Value {
        match self.protocol {
            Protocol::Claude => {
                let kind = if self.kind == "insufficient_quota" {
                    "rate_limit_error"
                } else {
                    self.kind
                };
                json!({"type":"error","error":{"type":kind,"message":self.message}})
            }
            Protocol::Openai | Protocol::Responses => {
                json!({"error":{"type":self.kind,"message":self.message,"code":self.code.unwrap_or(self.kind)}})
            }
            Protocol::Gemini => {
                json!({"error":{"code":self.status.as_u16(),"message":self.message,"status":self.kind}})
            }
        }
    }
    pub fn sse(&self) -> bytes::Bytes {
        if self.protocol == Protocol::Responses {
            return bytes::Bytes::from(format!(
                "event: error\ndata: {}\n\n",
                json!({"type":"error","code":self.code.unwrap_or(self.kind),"message":self.message})
            ));
        }
        let event = if self.protocol == Protocol::Claude {
            "event: error\n"
        } else {
            ""
        };
        bytes::Bytes::from(format!("{event}data: {}\n\n", self.payload()))
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut response = (self.status, Json(self.payload())).into_response();
        if self.status == StatusCode::PAYLOAD_TOO_LARGE {
            // The limited request body is incomplete and cannot be reused on HTTP/1.
            response
                .headers_mut()
                .insert("connection", "close".parse().expect("static header"));
        }
        if let Some(seconds) = self.retry_after {
            response.headers_mut().insert(
                "retry-after",
                seconds.to_string().parse().expect("integer header"),
            );
        }
        response
    }
}
