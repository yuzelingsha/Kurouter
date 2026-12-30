//! Responses facade for the existing, bounded Antigravity converter.
use super::{MAX_PARTS, array, fields, invalid, push_frame, string, upstream, validate_part};
use crate::{
    Protocol, Provider,
    protocol::{ApiError, Request},
    sse::Event,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use bytes::Bytes;
use serde_json::{Value, json};

const P: Protocol = Protocol::Responses;
pub(super) const CONTEXT: &str = "ar_gemini_context_v1_";
const MAX_BYTES: usize = 16 * 1024 * 1024;

pub(super) fn request(
    source: &Request,
    provider: &Provider,
    model: &str,
) -> Result<Request, ApiError> {
    let to_chat = provider.oauth_account.is_none()
        && (provider.supports_protocol(Protocol::Openai)
            || provider.supports_protocol(Protocol::Claude));
    let value = &source.payload;
    fields(
        value,
        &[
            "model",
            "input",
            "instructions",
            "stream",
            "max_output_tokens",
            "temperature",
            "top_p",
            "tools",
            "tool_choice",
            "reasoning",
            "text",
            "store",
            "include",
            "metadata",
            "parallel_tool_calls",
        ],
        P,
        "Responses request",
    )?;
    if !to_chat && value.get("parallel_tool_calls").is_some() {
        return Err(invalid(P, "Parallel tool policy requires a native route"));
    }
    // Encrypted reasoning is only included where there is any, and a summary
    // is what other upstreams return as reasoning anyway.
    if value.get("store").is_some_and(|v| v != false) {
        return Err(invalid(
            P,
            "Responses conversion requires store: false; send complete input history",
        ));
    }
    if let Some(include) = value.get("include") {
        if array(include, P)?
            .iter()
            .any(|v| v != "reasoning.encrypted_content")
        {
            return Err(invalid(
                P,
                "Only reasoning.encrypted_content can be included on this converted route",
            ));
        }
    }
    if value.get("metadata").is_some_and(|v| !v.is_object()) {
        return Err(invalid(P, "Responses metadata must be an object"));
    }
    let mut messages = Vec::new();
    let mut outstanding = std::collections::HashSet::new();
    if let Some(instructions) = value.get("instructions") {
        if !instructions.is_string() {
            return Err(invalid(P, "Responses instructions must be text"));
        }
        if instructions != "" {
            messages.push(json!({"role":"system","content":instructions}));
        }
    }
    if let Some(text) = value["input"].as_str() {
        messages.push(json!({"role":"user","content":text}));
    } else {
        let items = array(&value["input"], P)?;
        let items = if to_chat { answered_first(items) } else { items.iter().collect() };
        for item in items {
            let kind = item["type"].as_str().unwrap_or("message");
            if to_chat
                && !outstanding.is_empty()
                && !matches!(kind, "function_call" | "function_call_output")
            {
                return Err(invalid(
                    P,
                    "Missing function result before the next message",
                ));
            }
            match kind {
                "message" => {
                    fields(
                        item,
                        &["type", "id", "role", "content", "status", "extra_content", "phase"],
                        P,
                        "Responses message",
                    )?;
                    // Commentary or final answer, a display hint for the client.
                    if item.get("phase").is_some_and(|v| !v.is_null() && !v.is_string()) {
                        return Err(invalid(P, "Responses message phase must be a string"));
                    }
                    let role = string(item, "role", P)?;
                    if !matches!(role, "system" | "developer" | "user" | "assistant") {
                        return Err(invalid(P, "Unsupported Responses message role"));
                    }
                    let mut message = json!({"role":role,"content":content(&item["content"])?});
                    if let Some(extra) = item.get("extra_content") {
                        if to_chat {
                            return Err(invalid(
                                P,
                                "Provider-specific history requires the matching upstream",
                            ));
                        }
                        message["extra_content"] = extra.clone();
                    }
                    messages.push(message);
                }
                "function_call" => {
                    fields(
                        item,
                        &["type", "id", "call_id", "name", "arguments", "status"],
                        P,
                        "Responses function call",
                    )?;
                    let id = string(item, "call_id", P)?;
                    let call = json!({"id":id,"type":"function","function":{"name":string(item,"name",P)?,"arguments":string(item,"arguments",P)?}});
                    if to_chat {
                        if id.is_empty() || !outstanding.insert(id) {
                            return Err(invalid(P, "Duplicate or empty call ID"));
                        }
                        if let Some(calls) = messages
                            .last_mut()
                            .and_then(|v| v.get_mut("tool_calls"))
                            .and_then(Value::as_array_mut)
                        {
                            calls.push(call);
                            continue;
                        }
                        if outstanding.len() != 1 {
                            return Err(invalid(
                                P,
                                "Interleaved function call and tool result groups",
                            ));
                        }
                    }
                    messages.push(json!({"role":"assistant","content":null,"tool_calls":[call]}));
                }
                "function_call_output" => {
                    fields(
                        item,
                        &["type", "id", "call_id", "output", "status"],
                        P,
                        "Responses tool result",
                    )?;
                    let id = string(item, "call_id", P)?;
                    if to_chat && !outstanding.remove(id) {
                        return Err(invalid(P, "Missing or duplicate function call ID"));
                    }
                    messages.push(
                        json!({"role":"tool","tool_call_id":id,"content":tool_output(&item["output"])?}),
                    );
                }
                "reasoning" => {
                    fields(
                        item,
                        &["type", "id", "summary", "encrypted_content", "status"],
                        P,
                        "Responses reasoning",
                    )?;
                    let summary = summary(item)?;
                    if let Some(context) = item.get("encrypted_content") {
                        if to_chat {
                            return Err(invalid(
                                P,
                                "Encrypted reasoning requires the original provider",
                            ));
                        }
                        let encoded = context.as_str().and_then(|s| s.strip_prefix(CONTEXT))
                            .filter(|s| s.len() <= MAX_BYTES)
                            .ok_or_else(|| invalid(P, "Reasoning context belongs to a different upstream; use its native route"))?;
                        let bytes = URL_SAFE_NO_PAD
                            .decode(encoded)
                            .map_err(|_| invalid(P, "Invalid Antigravity reasoning context"))?;
                        let parts: Value = serde_json::from_slice(&bytes)
                            .map_err(|_| invalid(P, "Invalid Antigravity reasoning context"))?;
                        let parts = array(&parts, P)?;
                        if parts.iter().any(|part| part.get("functionCall").is_some()) {
                            return Err(invalid(
                                P,
                                "Reasoning context cannot contain function calls",
                            ));
                        }
                        let mut message = super::openai_message(parts, P)
                            .map_err(|_| invalid(P, "Invalid Antigravity reasoning context"))?;
                        if message["reasoning_content"].as_str().unwrap_or("") != summary
                            || !message["content"].is_null()
                        {
                            return Err(invalid(
                                P,
                                "Reasoning summary no longer matches its native context",
                            ));
                        }
                        message["extra_content"] = json!({"google":{"parts":parts}});
                        messages.push(message);
                    } else if !summary.is_empty() {
                        messages.push(
                            json!({"role":"assistant","content":null,"reasoning_content":summary}),
                        );
                    }
                }
                _ => {
                    return Err(invalid(
                        P,
                        "This Responses input item has no lossless mapping; use a native Responses route",
                    ));
                }
            }
        }
    }
    if !outstanding.is_empty() {
        return Err(invalid(P, "Missing function results"));
    }
    if to_chat {
        messages = joined(messages);
    }
    let mut chat = json!({"model":model,"messages":messages,"stream":source.stream});
    if to_chat {
        if let Some(parallel) = value.get("parallel_tool_calls") {
            if !parallel.is_boolean() {
                return Err(invalid(P, "Invalid parallel_tool_calls"));
            }
            chat["parallel_tool_calls"] = parallel.clone();
        }
        if source.stream {
            chat["stream_options"] = json!({"include_usage":true});
        }
    }
    for (from, to) in [
        ("max_output_tokens", "max_completion_tokens"),
        ("temperature", "temperature"),
        ("top_p", "top_p"),
    ] {
        if let Some(value) = value.get(from) {
            chat[to] = value.clone();
        }
    }
    if let Some(reasoning) = value.get("reasoning") {
        fields(
            reasoning,
            &["effort", "summary"],
            P,
            "Responses reasoning configuration",
        )?;
        if let Some(effort) = reasoning.get("effort") {
            chat["reasoning_effort"] = effort.clone();
        }
        if let Some(summary) = reasoning.get("summary").filter(|v| !v.is_null()) {
            if !matches!(summary.as_str(), Some("auto" | "concise" | "detailed")) {
                return Err(invalid(P, "Unsupported reasoning summary mode"));
            }
        }
    }
    if let Some(text) = value.get("text") {
        fields(text, &["format"], P, "Responses text configuration")?;
        if let Some(format) = text.get("format") {
            fields(
                format,
                &["type", "schema", "name", "description", "strict"],
                P,
                "Responses text format",
            )?;
            match format["type"].as_str() {
                Some("text") if format.as_object().is_some_and(|o| o.len() == 1) => {}
                Some("json_object") if format.as_object().is_some_and(|o| o.len() == 1) => {
                    chat["response_format"] = json!({"type":"json_object"});
                }
                Some("json_schema") => {
                    string(format, "name", P)?;
                    let mut schema = format.clone();
                    schema.as_object_mut().expect("text format").remove("type");
                    chat["response_format"] = json!({"type":"json_schema","json_schema":schema});
                }
                _ => {
                    return Err(invalid(P, "Unsupported Responses text format"));
                }
            }
        }
    }
    if let Some(tools) = value.get("tools") {
        let mut converted = Vec::new();
        for tool in array(tools, P)? {
            fields(
                tool,
                &["type", "name", "description", "parameters", "strict"],
                P,
                "Responses tool",
            )?;
            if tool["type"] != "function"
                || !to_chat
                    && tool
                        .get("strict")
                        .is_some_and(|v| v != false && !v.is_null())
            {
                return Err(invalid(
                    P,
                    "Only non-strict function tools have an exact Antigravity mapping; use native Responses for custom, hosted or strict tools",
                ));
            }
            let mut function = json!({"name":string(tool,"name",P)?});
            if to_chat {
                function["strict"] = tool.get("strict").cloned().unwrap_or(false.into());
            }
            for field in ["description", "parameters"] {
                if let Some(value) = tool.get(field) {
                    function[field] = value.clone();
                }
            }
            converted.push(json!({"type":"function","function":function}));
        }
        chat["tools"] = converted.into();
    }
    if let Some(choice) = value.get("tool_choice") {
        chat["tool_choice"] = if choice.is_string() {
            choice.clone()
        } else {
            fields(choice, &["type", "name"], P, "Responses tool_choice")?;
            if choice["type"] != "function" {
                return Err(invalid(P, "Unsupported Responses tool choice"));
            }
            json!({"type":"function","function":{"name":string(choice,"name",P)?}})
        };
    }
    let chat = Request::parse(Protocol::Openai, chat).map_err(|mut error| {
        error.protocol = P;
        error
    })?;
    if to_chat {
        return Ok(chat);
    }
    let mut request = super::request(&chat, provider, model).map_err(|mut error| {
        error.protocol = P;
        error
    })?;
    if value.pointer("/reasoning/summary").is_some_and(|v| !v.is_null())
        && value.pointer("/reasoning/effort").and_then(Value::as_str) != Some("none")
    {
        if !request.payload["generationConfig"]["thinkingConfig"].is_object() {
            request.payload["generationConfig"]["thinkingConfig"] = json!({});
        }
        request.payload["generationConfig"]["thinkingConfig"]["includeThoughts"] = true.into();
    }
    Request::parse(Protocol::Gemini, request.payload).map_err(|mut error| {
        error.protocol = P;
        error
    })
}

/// Chat upstreams expect the results right after the calls. Responses allows
/// other items in between, those follow the last result.
fn answered_first(items: &[Value]) -> Vec<&Value> {
    let mut out = Vec::with_capacity(items.len());
    let mut later = Vec::new();
    let mut open = std::collections::HashSet::new();
    for item in items {
        let id = item["call_id"].as_str().unwrap_or("");
        match item["type"].as_str() {
            Some("function_call") => {
                open.insert(id);
            }
            Some("function_call_output") => {
                open.remove(id);
            }
            _ if !open.is_empty() => {
                later.push(item);
                continue;
            }
            _ => {}
        }
        out.push(item);
        if open.is_empty() {
            out.append(&mut later);
        }
    }
    out.append(&mut later);
    out
}

/// Responses keeps reasoning, text and calls of one turn as separate items.
/// Chat upstreams refuse a message that has only reasoning, so it goes to what
/// it led to.
fn joined(messages: Vec<Value>) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::with_capacity(messages.len());
    let mut thoughts = String::new();
    for mut message in messages {
        if message["role"] == "assistant" {
            if message["content"].is_null() && message.get("tool_calls").is_none() {
                thoughts.push_str(message["reasoning_content"].as_str().unwrap_or(""));
                continue;
            }
            // Text, and then the calls it announced.
            if message.get("tool_calls").is_some()
                && let Some(last) = out.last_mut()
                && last["role"] == "assistant"
                && last.get("tool_calls").is_none()
                && thoughts.is_empty()
            {
                last["tool_calls"] = message["tool_calls"].take();
                continue;
            }
            if !thoughts.is_empty() {
                message["reasoning_content"] = std::mem::take(&mut thoughts).into();
            }
        } else {
            thoughts.clear();
        }
        out.push(message);
    }
    out
}

fn content(value: &Value) -> Result<Value, ApiError> {
    if value.is_string() {
        return Ok(value.clone());
    }
    let mut result = Vec::new();
    for part in array(value, P)? {
        match part["type"].as_str() {
            Some("input_text" | "output_text") => {
                fields(
                    part,
                    &["type", "text", "annotations"],
                    P,
                    "Responses text part",
                )?;
                if part
                    .get("annotations")
                    .is_some_and(|v| v.as_array().is_none_or(|v| !v.is_empty()))
                {
                    return Err(invalid(
                        P,
                        "Annotated Responses text requires a native route",
                    ));
                }
                result.push(json!({"type":"text","text":string(part,"text",P)?}));
            }
            Some("input_image") => {
                fields(
                    part,
                    &["type", "image_url", "detail"],
                    P,
                    "Responses image part",
                )?;
                if part.get("detail").is_some_and(|v| v != "auto") {
                    return Err(invalid(
                        P,
                        "Image detail policies require a native Responses route",
                    ));
                }
                result.push(
                    json!({"type":"image_url","image_url":{"url":string(part,"image_url",P)?}}),
                );
            }
            Some("refusal") => {
                fields(part, &["type", "refusal"], P, "Responses refusal part")?;
                result.push(json!({"type":"text","text":string(part,"refusal",P)?}));
            }
            _ => {
                return Err(invalid(
                    P,
                    "This Responses content part requires a native route",
                ));
            }
        }
    }
    if result.iter().all(|part| part["type"] == "text") {
        Ok(result
            .iter()
            .filter_map(|part| part["text"].as_str())
            .collect::<String>()
            .into())
    } else {
        Ok(result.into())
    }
}
// A tool result is plain text or a list of parts. Chat only takes text there.
fn tool_output(value: &Value) -> Result<String, ApiError> {
    if let Some(text) = value.as_str() {
        return Ok(text.to_owned());
    }
    match content(value)? {
        Value::String(text) => Ok(text),
        _ => Err(invalid(P, "Images in a tool result require a native route")),
    }
}
fn summary(item: &Value) -> Result<String, ApiError> {
    let mut text = String::new();
    for part in array(&item["summary"], P)? {
        fields(part, &["type", "text"], P, "Responses reasoning summary")?;
        if part["type"] != "summary_text" {
            return Err(invalid(P, "Unsupported reasoning summary part"));
        }
        text.push_str(string(part, "text", P)?);
    }
    Ok(text)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Message,
    Reasoning,
}
#[derive(Clone)]
struct Active {
    index: usize,
    kind: Kind,
    parts: Vec<Value>,
}
#[derive(Clone)]
pub(crate) struct Bridge {
    id: String,
    model: String,
    created: u64,
    metadata: Value,
    output: Vec<Value>,
    active: Option<Active>,
    usage: Value,
    native_usage: serde_json::Map<String, Value>,
    bytes: usize,
    parts: usize,
    sequence: u64,
    started: bool,
    finished: bool,
    streaming: bool,
}
impl Bridge {
    pub(super) fn new(request: &Request, id: &str) -> Self {
        Self {
            id: format!("resp_ar_{id}"),
            model: request.model.clone(),
            created: crate::oauth::unix_time(),
            metadata: request
                .payload
                .get("metadata")
                .cloned()
                .unwrap_or_else(|| json!({})),
            output: Vec::new(),
            active: None,
            usage: Value::Null,
            native_usage: serde_json::Map::new(),
            bytes: 0,
            parts: 0,
            sequence: 0,
            started: false,
            finished: false,
            streaming: request.stream,
        }
    }
    fn emit(&mut self, wire: &mut Vec<Bytes>, kind: &str, mut value: Value) -> Result<(), ApiError> {
        if !self.streaming {
            return Ok(());
        }
        value["type"] = kind.into();
        value["sequence_number"] = self.sequence.into();
        self.sequence += 1;
        push_frame(wire, kind, &value, P)
    }
    fn response_value(&self, status: &str) -> Value {
        json!({"id":self.id,"object":"response","created_at":self.created,"status":status,
            "model":self.model,"output":self.output,"usage":self.usage,"error":null,
            "incomplete_details":if status=="incomplete" { json!({"reason":"max_output_tokens"}) } else { Value::Null },
            "metadata":self.metadata,"store":false})
    }
    fn close(&mut self, wire: &mut Vec<Bytes>, status: &str) -> Result<(), ApiError> {
        let Some(active) = self.active.take() else {
            return Ok(());
        };
        let index = active.index;
        let id = self.output[index]["id"].clone();
        self.output[index]["status"] = status.into();
        match active.kind {
            Kind::Reasoning => {
                let encoded = URL_SAFE_NO_PAD.encode(
                    serde_json::to_vec(&active.parts)
                        .map_err(|_| upstream(P, "Unable to preserve reasoning context"))?,
                );
                self.output[index]["encrypted_content"] = format!("{CONTEXT}{encoded}").into();
                self.emit(wire,"response.reasoning_summary_text.done",json!({"item_id":id,"output_index":index,"summary_index":0,"text":self.output[index]["summary"][0]["text"]}))?;
                self.emit(wire,"response.reasoning_summary_part.done",json!({"item_id":id,"output_index":index,"summary_index":0,"part":self.output[index]["summary"][0]}))?;
            }
            Kind::Message => {
                if active.parts.iter().any(|part| {
                    part.get("thoughtSignature").is_some() || part.get("thought").is_some()
                }) {
                    self.output[index]["extra_content"] = json!({"google":{"parts":active.parts}});
                }
                self.emit(wire,"response.output_text.done",json!({"item_id":id,"output_index":index,"content_index":0,"text":self.output[index]["content"][0]["text"]}))?;
                self.emit(wire,"response.content_part.done",json!({"item_id":id,"output_index":index,"content_index":0,"part":self.output[index]["content"][0]}))?;
            }
        }
        self.emit(
            wire,
            "response.output_item.done",
            json!({"output_index":index,"item":self.output[index]}),
        )?;
        Ok(())
    }
    fn part(&mut self, part: &Value, wire: &mut Vec<Bytes>) -> Result<(), ApiError> {
        validate_part(part, P)?;
        self.parts += 1;
        let size = crate::gateway::json_size(part, MAX_BYTES / 2)
            .ok_or_else(|| ApiError::response_limit(P))?;
        self.bytes = self.bytes.saturating_add(size);
        if self.parts > MAX_PARTS || self.bytes > MAX_BYTES / 2 {
            return Err(ApiError::response_limit(P));
        }
        if part.get("functionCall").is_some() {
            self.close(wire, "completed")?;
            let index = self.output.len();
            let id = format!("fc_{}_{}", self.id, index);
            let call = &part["functionCall"];
            let call_id = super::call_id(part, P)?;
            let args = call["args"].to_string();
            let mut item = json!({"type":"function_call","id":id,"call_id":call_id,"name":call["name"],"arguments":"","status":"in_progress"});
            self.emit(
                wire,
                "response.output_item.added",
                json!({"output_index":index,"item":item}),
            )?;
            self.emit(
                wire,
                "response.function_call_arguments.delta",
                json!({"item_id":id,"output_index":index,"delta":args}),
            )?;
            item["arguments"] = args.clone().into();
            item["status"] = "completed".into();
            self.emit(
                wire,
                "response.function_call_arguments.done",
                json!({"item_id":id,"output_index":index,"arguments":args}),
            )?;
            self.emit(
                wire,
                "response.output_item.done",
                json!({"output_index":index,"item":item}),
            )?;
            self.output.push(item);
            return Ok(());
        }
        let signature_only = part.get("text").is_none() && part.get("thoughtSignature").is_some();
        let kind = if signature_only {
            self.active
                .as_ref()
                .map(|a| a.kind)
                .unwrap_or(Kind::Reasoning)
        } else if part["thought"] == true {
            Kind::Reasoning
        } else {
            Kind::Message
        };
        if self.active.as_ref().is_some_and(|a| a.kind != kind) {
            self.close(wire, "completed")?;
        }
        if self.active.is_none() {
            let index = self.output.len();
            let id = format!(
                "{}_{}_{}",
                if kind == Kind::Reasoning { "rs" } else { "msg" },
                self.id,
                index
            );
            let item = if kind == Kind::Reasoning {
                json!({"type":"reasoning","id":id,"summary":[]})
            } else {
                json!({"type":"message","id":id,"role":"assistant","status":"in_progress","content":[]})
            };
            self.emit(
                wire,
                "response.output_item.added",
                json!({"output_index":index,"item":item}),
            )?;
            self.output.push(item);
            let part = if kind == Kind::Reasoning {
                json!({"type":"summary_text","text":""})
            } else {
                json!({"type":"output_text","text":"","annotations":[]})
            };
            if kind == Kind::Reasoning {
                self.output[index]["summary"] = json!([part]);
                self.emit(
                    wire,
                    "response.reasoning_summary_part.added",
                    json!({"item_id":id,"output_index":index,"summary_index":0,"part":part}),
                )?;
            } else {
                self.output[index]["content"] = json!([part]);
                self.emit(
                    wire,
                    "response.content_part.added",
                    json!({"item_id":id,"output_index":index,"content_index":0,"part":part}),
                )?;
            }
            self.active = Some(Active {
                index,
                kind,
                parts: Vec::new(),
            });
        }
        let active = self.active.as_mut().unwrap();
        active.parts.push(part.clone());
        let index = active.index;
        let text = part["text"].as_str().unwrap_or("");
        let field = if kind == Kind::Reasoning {
            "summary"
        } else {
            "content"
        };
        let target = &mut self.output[index][field][0]["text"];
        if let Value::String(target) = target {
            target.push_str(text);
        }
        if !text.is_empty() {
            let id = self.output[index]["id"].clone();
            let mut delta = json!({"item_id":id,"output_index":index,"delta":text});
            delta[if kind == Kind::Reasoning {
                "summary_index"
            } else {
                "content_index"
            }] = 0.into();
            self.emit(
                wire,
                if kind == Kind::Reasoning {
                    "response.reasoning_summary_text.delta"
                } else {
                    "response.output_text.delta"
                },
                delta,
            )?;
        }
        Ok(())
    }
    fn ingest(&mut self, value: &Value, terminal: bool, wire: &mut Vec<Bytes>) -> Result<(), ApiError> {
        if self.finished {
            return Err(upstream(P, "Upstream sent data after its final response"));
        }
        let candidate = super::candidate(value, P)?;
        if !self.started {
            self.started = true;
            self.emit(
                wire,
                "response.created",
                json!({"response":self.response_value("in_progress")}),
            )?;
            self.emit(
                wire,
                "response.in_progress",
                json!({"response":self.response_value("in_progress")}),
            )?;
        }
        if let Some(usage) = value.get("usageMetadata") {
            for name in [
                "promptTokenCount",
                "candidatesTokenCount",
                "thoughtsTokenCount",
                "cachedContentTokenCount",
            ] {
                if let Some(count) = usage[name].as_u64() {
                    self.native_usage.insert(name.into(), count.into());
                }
            }
            let count = |name: &str| self.native_usage.get(name).and_then(Value::as_u64);
            let input = count("promptTokenCount");
            let output = count("candidatesTokenCount")
                .map(|output| output.saturating_add(count("thoughtsTokenCount").unwrap_or(0)));
            self.usage = json!({});
            if let Some(input) = input {
                self.usage["input_tokens"] = input.into();
            }
            if let Some(output) = output {
                self.usage["output_tokens"] = output.into();
            }
            if let Some(cached) = count("cachedContentTokenCount") {
                self.usage["input_tokens_details"] = json!({"cached_tokens":cached});
            }
            if let Some(thoughts) = count("thoughtsTokenCount") {
                self.usage["output_tokens_details"] = json!({"reasoning_tokens":thoughts});
            }
            if let (Some(input), Some(output)) = (input, output) {
                self.usage["total_tokens"] = input.saturating_add(output).into();
            }
        }
        if let Some(parts) = candidate.pointer("/content/parts") {
            for part in array(parts, P)? {
                self.part(part, wire)?;
            }
        }
        if terminal {
            if !matches!(
                candidate["finishReason"].as_str(),
                Some("STOP" | "MAX_TOKENS")
            ) {
                return Err(upstream(
                    P,
                    "Antigravity response has no supported finish reason",
                ));
            }
            let incomplete = candidate["finishReason"] == "MAX_TOKENS";
            self.close(
                wire,
                if incomplete {
                    "incomplete"
                } else {
                    "completed"
                },
            )?;
            let response = self.response_value(if incomplete {
                "incomplete"
            } else {
                "completed"
            });
            if crate::gateway::json_size(&response, MAX_BYTES).is_none() {
                return Err(ApiError::response_limit(P));
            }
            self.emit(
                wire,
                if incomplete {
                    "response.incomplete"
                } else {
                    "response.completed"
                },
                json!({"response":response}),
            )?;
            self.finished = true;
        }
        Ok(())
    }
    pub(super) fn response(&self, value: &Value) -> Result<Value, ApiError> {
        let mut bridge = self.clone();
        bridge.streaming = false;
        bridge.ingest(value, true, &mut Vec::new())?;
        Ok(bridge.response_value(
            if value.pointer("/candidates/0/finishReason") == Some(&json!("MAX_TOKENS")) {
                "incomplete"
            } else {
                "completed"
            },
        ))
    }
    pub(super) fn event(&mut self, event: &Event) -> Result<Vec<Bytes>, ApiError> {
        let mut wire = Vec::new();
        if let Some(value) = &event.value {
            self.ingest(value, event.terminal, &mut wire)?;
        }
        Ok(wire)
    }
}
