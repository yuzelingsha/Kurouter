//! Chat Completions facade for the official ChatGPT Responses transport.
use crate::{
    Protocol,
    protocol::{ApiError, Request},
    sse::Event,
};
use bytes::Bytes;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

const NS: &str = "kurouter";
/// Histories from before the project was renamed carry its old name.
fn ours(name: &Value) -> bool {
    name == NS || name == "apirouter"
}
const MAX_ITEMS: usize = 4096;
const MAX_TOOLS: usize = 128;

fn invalid(message: impl Into<String>) -> ApiError {
    ApiError::new(Protocol::Openai, 400, "invalid_request_error", message)
}
fn upstream(message: impl Into<String>) -> ApiError {
    ApiError::new(Protocol::Openai, 502, "api_error", message)
}
fn fields(value: &Value, allowed: &[&str], location: &str) -> Result<(), ApiError> {
    let map = value
        .as_object()
        .ok_or_else(|| invalid(format!("{location} must be an object")))?;
    if let Some(key) = map.keys().find(|key| !allowed.contains(&key.as_str())) {
        return Err(invalid(format!(
            "{location} contains {} without a supported ChatGPT mapping; use a matching API-key route",
            crate::bridge::named(key)
        )));
    }
    Ok(())
}
fn text<'a>(value: &'a Value, field: &str) -> Result<&'a str, ApiError> {
    value[field]
        .as_str()
        .ok_or_else(|| invalid("Invalid text or tool field"))
}
fn list(value: &Value) -> Result<&Vec<Value>, ApiError> {
    value
        .as_array()
        .filter(|a| a.len() <= MAX_ITEMS)
        .ok_or_else(|| invalid("Expected an array with at most 4096 entries"))
}

pub(crate) fn request(source: &Request, model: &str) -> Result<Request, ApiError> {
    request_for_route(source, model, false)
}
pub(crate) fn request_for_route(
    source: &Request,
    model: &str,
    flat: bool,
) -> Result<Request, ApiError> {
    let value = &source.payload;
    fields(
        value,
        &[
            "model",
            "messages",
            "stream",
            "max_tokens",
            "max_completion_tokens",
            "temperature",
            "top_p",
            "tools",
            "tool_choice",
            "parallel_tool_calls",
            "reasoning_effort",
            "stream_options",
            "response_format",
            "verbosity",
            "n",
        ],
        "Request",
    )?;
    if value.get("n").is_some_and(|v| v.as_u64() != Some(1)) {
        return Err(invalid("ChatGPT conversion supports n: 1 only"));
    }
    if let Some(options) = value.get("stream_options") {
        fields(options, &["include_usage"], "stream_options")?;
        if options
            .get("include_usage")
            .is_some_and(|v| !v.is_boolean())
        {
            return Err(invalid("include_usage must be boolean"));
        }
    }
    let mut input = Vec::new();
    let mut pending = HashSet::new();
    let mut ids = HashSet::new();
    for message in list(&value["messages"])? {
        fields(
            message,
            &[
                "role",
                "content",
                "tool_calls",
                "tool_call_id",
                "reasoning_content",
                "extra_content",
                "refusal",
            ],
            "Message",
        )?;
        let role = text(message, "role")?;
        if role == "tool" {
            fields(message, &["role", "content", "tool_call_id"], "Tool result")?;
            let id = text(message, "tool_call_id")?;
            if !pending.remove(id) {
                return Err(invalid(
                    "Tool result must match one earlier unanswered call",
                ));
            }
            input.push(json!({"type":"function_call_output","call_id":id,"output":text(message,"content")?}));
            continue;
        }
        if !matches!(role, "system" | "developer" | "user" | "assistant") {
            return Err(invalid("Unsupported message role"));
        }
        if role != "assistant" {
            fields(message, &["role", "content"], "Input message")?;
            input.push(json!({"role":if role=="system" {"developer"} else {role},"content":content(&message["content"],false)?}));
            continue;
        }
        let visible = assistant_items(message)?;
        // Only exact native Responses output can restore encrypted reasoning.
        let items = if let Some(extra) = message.get("extra_content") {
            fields(extra, &["openai"], "extra_content")?;
            fields(&extra["openai"], &["output"], "extra_content.openai")?;
            let output = list(&extra["openai"]["output"])?;
            let restored = visible_message(output)
                .map_err(|_| invalid("Invalid native Responses history metadata"))?;
            // A client may have shortened or edited the message since. Then what
            // it shows is what counts.
            let same = ["content", "tool_calls", "reasoning_content", "refusal"].iter().all(|field| {
                let field = *field;
                let a = restored.get(field).filter(|v| {
                    !v.is_null()
                        && v.as_str() != Some("")
                        && !(field == "tool_calls" && v.as_array().is_some_and(Vec::is_empty))
                });
                let b = message.get(field).filter(|v| {
                    !v.is_null()
                        && v.as_str() != Some("")
                        && !(field == "tool_calls" && v.as_array().is_some_and(Vec::is_empty))
                });
                a == b || field == "reasoning_content" && b.is_none()
            });
            if same { output.clone() } else { visible }
        } else {
            // A summary alone cannot restore the native item. The upstream
            // continues without it.
            visible
        };
        for item in &items {
            if item["type"] == "function_call" {
                let id = item["call_id"]
                    .as_str()
                    .ok_or_else(|| invalid("Tool call requires call_id"))?;
                if id.is_empty() || id.len() > 512 || !ids.insert(id.to_owned()) {
                    return Err(invalid(
                        "Tool call IDs must be unique, nonempty and at most 512 bytes",
                    ));
                }
                if ids.len() > MAX_ITEMS {
                    return Err(invalid("Too many tool calls"));
                }
                pending.insert(id.to_owned());
            }
        }
        input.extend(items);
        if input.len() > MAX_ITEMS {
            return Err(invalid("Converted history exceeds 4096 items"));
        }
    }
    if !pending.is_empty() {
        return Err(invalid(
            "Every tool call needs a matching result before requesting another response",
        ));
    }
    if input.len() > MAX_ITEMS {
        return Err(invalid("Converted history exceeds 4096 items"));
    }
    let mut result = json!({"model":model,"input":input,"stream":source.stream,"store":false,"include":["reasoning.encrypted_content"]});
    if value.get("max_tokens").is_some() && value.get("max_completion_tokens").is_some() {
        return Err(invalid("Supply only one output token limit"));
    }
    if let Some(budget) = value
        .get("max_tokens")
        .or_else(|| value.get("max_completion_tokens"))
    {
        result["max_output_tokens"] = budget
            .as_u64()
            .filter(|n| *n > 0)
            .ok_or_else(|| invalid("Invalid output token limit"))?
            .into();
    }
    for k in ["temperature", "top_p"] {
        if let Some(n) = value.get(k) {
            if !n.is_number() {
                return Err(invalid("Expected a sampling parameter"));
            }
            result[k] = n.clone();
        }
    }
    if let Some(effort) = value.get("reasoning_effort") {
        if !matches!(
            effort.as_str(),
            Some("none" | "minimal" | "low" | "medium" | "high" | "xhigh")
        ) {
            return Err(invalid("Unsupported reasoning_effort"));
        }
        result["reasoning"] = json!({"effort":effort,"summary":"auto"});
    }
    if let Some(parallel) = value.get("parallel_tool_calls") {
        if !parallel.is_boolean() {
            return Err(invalid("parallel_tool_calls must be boolean"));
        }
        result["parallel_tool_calls"] = parallel.clone();
    }
    if let Some(tools) = value.get("tools") {
        let tools = list(tools)?;
        if tools.len() > MAX_TOOLS {
            return Err(invalid("At most 128 tools are supported"));
        }
        let mut names = HashSet::new();
        let mut functions = Vec::new();
        for tool in tools {
            fields(tool, &["type", "function"], "Tool")?;
            if tool["type"] != "function" {
                return Err(invalid(
                    "ChatGPT chat conversion accepts function tools only",
                ));
            }
            let f = &tool["function"];
            fields(
                f,
                &["name", "description", "parameters", "strict"],
                "Function",
            )?;
            let name = text(f, "name")?;
            if name.is_empty()
                || name.len() > 64
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
                || !names.insert(name)
            {
                return Err(invalid(
                    "Function names must be unique, 1–64 ASCII letters/digits/underscores/hyphens",
                ));
            }
            let mut function = f.clone();
            function["type"] = "function".into();
            if f.get("parameters").is_some_and(|v| !v.is_object())
                || f.get("description").is_some_and(|v| !v.is_string())
                || f.get("strict").is_some_and(|v| !v.is_boolean())
            {
                return Err(invalid("Invalid function declaration"));
            }
            // Responses defaults strict to true; Chat Completions defaults false.
            if f.get("strict").is_none() {
                function["strict"] = false.into();
            }
            functions.push(function);
        }
        if !functions.is_empty() {
            result["tools"] = json!([{"type":"namespace","name":NS,"description":"Functions supplied by the calling application","tools":functions}]);
        }
    }
    let mut flat = flat;
    if let Some(choice) = value.get("tool_choice") {
        if matches!(choice.as_str(), Some("auto" | "none" | "required")) {
            result["tool_choice"] = choice.clone();
        } else if choice["type"] == "function" {
            fields(choice, &["type", "function"], "Tool choice")?;
            fields(&choice["function"], &["name"], "Selected function")?;
            let name = text(&choice["function"], "name")?;
            if !result["tools"][0]["tools"]
                .as_array()
                .is_some_and(|tools| tools.iter().any(|t| t["name"] == name))
            {
                return Err(invalid("Selected function is not declared in tools"));
            }
            // A named selection must refer to a flat declaration. The legacy
            // plan adapter rejects flat tools before making a network call.
            flat = true;
            result["tool_choice"] = json!({"type":"function","name":name});
        } else {
            return Err(invalid(
                "Expected auto, none, required, or a named function",
            ));
        }
    }
    if flat {
        if let Some(tools) = result.pointer("/tools/0/tools").cloned() {
            result["tools"] = tools;
        }
        if let Some(input) = result["input"].as_array_mut() {
            for item in input {
                if item["type"] == "function_call" && ours(&item["namespace"]) {
                    if let Some(map) = item.as_object_mut() {
                        map.remove("namespace");
                    }
                }
            }
        }
    }
    if let Some(format) = value.get("response_format") {
        fields(format, &["type", "json_schema"], "response_format")?;
        result["text"] = match format["type"].as_str() {
            Some("text" | "json_object") if format.get("json_schema").is_none() => {
                json!({"format":{"type":format["type"]}})
            }
            Some("json_schema") => {
                let schema = &format["json_schema"];
                fields(
                    schema,
                    &["name", "description", "schema", "strict"],
                    "json_schema",
                )?;
                if !schema["schema"].is_object()
                    || schema["name"].as_str().is_none_or(str::is_empty)
                    || schema.get("description").is_some_and(|v| !v.is_string())
                    || schema.get("strict").is_some_and(|v| !v.is_boolean())
                {
                    return Err(invalid("Invalid json_schema format"));
                }
                let mut converted = schema.clone();
                converted["type"] = "json_schema".into();
                if schema.get("strict").is_none() {
                    converted["strict"] = false.into();
                }
                json!({"format":converted})
            }
            _ => return Err(invalid("Unsupported response_format")),
        };
    }
    if let Some(verbosity) = value.get("verbosity") {
        if !matches!(verbosity.as_str(), Some("low" | "medium" | "high")) {
            return Err(invalid("Unsupported verbosity"));
        }
        result["text"]["verbosity"] = verbosity.clone();
    }
    Request::parse(Protocol::Responses, result).map_err(|mut e| {
        e.protocol = Protocol::Openai;
        e
    })
}

fn content(value: &Value, assistant: bool) -> Result<Value, ApiError> {
    if let Some(text) = value.as_str() {
        return Ok(json!([{"type":if assistant {"output_text"} else {"input_text"},"text":text}]));
    }
    let mut parts = Vec::new();
    for part in list(value)? {
        match part["type"].as_str() {
            Some("text") => {
                fields(part, &["type", "text"], "Text content")?;
                parts.push(json!({"type":if assistant {"output_text"} else {"input_text"},"text":text(part,"text")?}));
            }
            Some("image_url") if !assistant => {
                fields(part, &["type", "image_url"], "Image")?;
                fields(&part["image_url"], &["url", "detail"], "Image URL")?;
                let image = &part["image_url"];
                let mut converted = json!({"type":"input_image","image_url":text(image,"url")?});
                if let Some(detail) = image.get("detail") {
                    if !matches!(detail.as_str(), Some("auto" | "low" | "high" | "original")) {
                        return Err(invalid("Invalid image detail"));
                    }
                    converted["detail"] = detail.clone();
                }
                parts.push(converted);
            }
            _ => return Err(invalid("Unsupported chat content for ChatGPT conversion")),
        }
    }
    Ok(parts.into())
}
fn assistant_items(message: &Value) -> Result<Vec<Value>, ApiError> {
    if message
        .get("reasoning_content")
        .is_some_and(|v| !v.is_null() && !v.is_string())
    {
        return Err(invalid("reasoning_content must be text or null"));
    }
    let mut items = Vec::new();
    let mut parts = if !message["content"].is_null() {
        content(&message["content"], true)?
            .as_array()
            .unwrap()
            .clone()
    } else {
        Vec::new()
    };
    if let Some(refusal) = message.get("refusal").filter(|v| !v.is_null()) {
        if !refusal.is_string() {
            return Err(invalid("Refusal must be text"));
        }
        parts.push(json!({"type":"refusal","refusal":refusal}));
    }
    if !parts.is_empty() {
        items.push(json!({"type":"message","role":"assistant","content":parts}));
    }
    if let Some(calls) = message.get("tool_calls").filter(|v| !v.is_null()) {
        for call in list(calls)? {
            fields(call, &["id", "type", "function"], "Tool call")?;
            fields(&call["function"], &["name", "arguments"], "Function call")?;
            if call["type"] != "function" {
                return Err(invalid("Only function calls can be converted"));
            }
            let args = text(&call["function"], "arguments")?;
            let parsed: Value = serde_json::from_str(args)
                .map_err(|_| invalid("Function arguments must be JSON"))?;
            if !parsed.is_object() {
                return Err(invalid("Function arguments must be an object"));
            }
            items.push(json!({"type":"function_call","namespace":NS,"call_id":text(call,"id")?,"name":text(&call["function"],"name")?,"arguments":args}));
        }
    }
    Ok(items)
}

fn name(item: &Value) -> Result<&str, ApiError> {
    if item
        .get("namespace")
        .is_some_and(|n| !ours(n) && !n.is_null())
    {
        return Err(upstream("Upstream called an unexpected tool namespace"));
    }
    item["name"]
        .as_str()
        .filter(|n| !n.is_empty())
        .ok_or_else(|| upstream("Upstream function call has no name"))
}
fn visible_message(output: &[Value]) -> Result<Value, ApiError> {
    let mut text = String::new();
    let mut reasoning = String::new();
    let mut refusal = String::new();
    let mut calls = Vec::new();
    let mut call_ids = HashSet::new();
    for item in output {
        match item["type"].as_str() {
            Some("message") => {
                if item["role"] != "assistant" {
                    return Err(upstream("Unexpected output message role"));
                }
                for part in item["content"]
                    .as_array()
                    .ok_or_else(|| upstream("Invalid output content"))?
                {
                    match part["type"].as_str() {
                        Some("output_text") => {
                            // Citations have no place in a Chat answer, its text is whole without.
                            text.push_str(
                                part["text"]
                                    .as_str()
                                    .ok_or_else(|| upstream("Invalid output text"))?,
                            );
                        }
                        Some("refusal") => refusal.push_str(
                            part["refusal"]
                                .as_str()
                                .ok_or_else(|| upstream("Invalid refusal text"))?,
                        ),
                        _ => {
                            return Err(upstream(
                                "Output content cannot be converted without loss; use Responses",
                            ));
                        }
                    }
                }
            }
            Some("reasoning") => {
                let summary = match item.get("summary") {
                    None | Some(Value::Null) => &[][..],
                    Some(summary) => summary
                        .as_array()
                        .ok_or_else(|| upstream("Invalid reasoning summary"))?
                        .as_slice(),
                };
                for part in summary {
                    if part["type"] != "summary_text" {
                        return Err(upstream("Unsupported reasoning summary content"));
                    }
                    reasoning.push_str(
                        part["text"]
                            .as_str()
                            .ok_or_else(|| upstream("Invalid reasoning summary text"))?,
                    );
                }
            }
            Some("function_call") => {
                if calls.len() >= MAX_TOOLS {
                    return Err(upstream("Too many function calls"));
                }
                let id = item["call_id"]
                    .as_str()
                    .filter(|id| !id.is_empty() && id.len() <= 512)
                    .ok_or_else(|| upstream("Invalid function call ID"))?;
                let args = item["arguments"]
                    .as_str()
                    .ok_or_else(|| upstream("Invalid function arguments"))?;
                if !call_ids.insert(id)
                    || !serde_json::from_str::<Value>(args).is_ok_and(|args| args.is_object())
                {
                    return Err(upstream(
                        "Function call IDs must be unique and arguments must be a JSON object",
                    ));
                }
                calls.push(json!({"id":id,"type":"function","function":{"name":name(item)?,"arguments":args}}));
            }
            // Work the upstream did itself. Only calls wait for the client.
            Some(kind) if !waits(kind) => {}
            _ => {
                return Err(upstream(
                    "This output item requires the native Responses endpoint",
                ));
            }
        }
    }
    let mut message =
        json!({"role":"assistant","content":if text.is_empty(){Value::Null}else{text.into()}});
    if !reasoning.is_empty() {
        message["reasoning_content"] = reasoning.into();
    }
    if !refusal.is_empty() {
        message["refusal"] = refusal.into();
    }
    if !calls.is_empty() {
        message["tool_calls"] = calls.into();
    }
    Ok(message)
}
/// Whether the conversation cannot go on before the client answers this item.
fn waits(kind: &str) -> bool {
    matches!(
        kind,
        "function_call" | "custom_tool_call" | "computer_call" | "local_shell_call" | "shell_call"
            | "apply_patch_call" | "mcp_approval_request"
    )
}
fn usage(response: &Value) -> Value {
    let native = &response["usage"];
    if !native.is_object() {
        return Value::Null;
    }
    let mut usage = json!({});
    for (src, dst) in [
        ("input_tokens", "prompt_tokens"),
        ("output_tokens", "completion_tokens"),
        ("total_tokens", "total_tokens"),
    ] {
        if let Some(n) = native[src].as_u64() {
            usage[dst] = n.into();
        }
    }
    if let Some(details) = native.get("input_tokens_details") {
        usage["prompt_tokens_details"] = details.clone();
    }
    if let Some(details) = native.get("output_tokens_details") {
        usage["completion_tokens_details"] = details.clone();
    }
    usage
}

struct Call {
    index: usize,
    id: String,
    name: String,
    sent: usize,
    digest: ring::digest::Context,
    done: bool,
}
pub(crate) struct Bridge {
    model: String,
    id: String,
    created: u64,
    started: bool,
    include_usage: bool,
    calls: HashMap<usize, Call>,
    seen_items: HashSet<usize>,
    done_items: HashSet<usize>,
    items: crate::gateway::ws::Items,
    text_seen: bool,
    refusal_seen: bool,
    reasoning_seen: bool,
    text_digest: ring::digest::Context,
    refusal_digest: ring::digest::Context,
    reasoning_digest: ring::digest::Context,
}
impl Bridge {
    pub(crate) fn new(request: &Request, id: &str) -> Self {
        Self {
            model: request.model.clone(),
            id: format!("ar_{id}"),
            created: crate::oauth::unix_time(),
            started: false,
            include_usage: request.protocol == Protocol::Claude
                || request.payload.pointer("/stream_options/include_usage") == Some(&json!(true)),
            calls: HashMap::new(),
            seen_items: HashSet::new(),
            done_items: HashSet::new(),
            items: Default::default(),
            text_seen: false,
            refusal_seen: false,
            reasoning_seen: false,
            text_digest: ring::digest::Context::new(&ring::digest::SHA256),
            refusal_digest: ring::digest::Context::new(&ring::digest::SHA256),
            reasoning_digest: ring::digest::Context::new(&ring::digest::SHA256),
        }
    }
    pub(crate) fn response(&self, response: &Value) -> Result<Value, ApiError> {
        if response["status"] == "incomplete"
            && response["incomplete_details"]["reason"] == "reasoning_deadline_exceeded"
        {
            return Err(upstream("Persistent reasoning requires native Responses"));
        }
        if !crate::sse::response_finished(response) {
            return Err(upstream("Response did not complete"));
        }
        let output = response["output"]
            .as_array()
            .filter(|a| a.len() <= MAX_ITEMS)
            .ok_or_else(|| upstream("Invalid completed output"))?;
        let mut message = visible_message(output)?;
        let tools = message["tool_calls"].is_array();
        message["extra_content"] = json!({"openai":{"output":output}});
        let result = json!({"id":self.id,"object":"chat.completion","created":self.created,"model":self.model,"choices":[{"index":0,"message":message,"finish_reason":if response["status"]=="incomplete"{"length"}else if tools{"tool_calls"}else{"stop"}}],"usage":usage(response)});
        if result.to_string().len() > 16 * 1024 * 1024 {
            return Err(ApiError::response_limit(Protocol::Openai));
        }
        Ok(result)
    }
    fn chunk(&self, delta: Value, finish: Value) -> Value {
        json!({"id":self.id,"object":"chat.completion.chunk","created":self.created,"model":self.model,"choices":[{"index":0,"delta":delta,"finish_reason":finish}]})
    }
    pub(crate) fn event(&mut self, event: &Event) -> Result<Bytes, ApiError> {
        let Some(value) = &event.value else {
            return Ok(Bytes::new());
        };
        let kind = value["type"].as_str().unwrap_or("");
        let mut output = String::new();
        let index = value["output_index"]
            .as_u64()
            .and_then(|n| usize::try_from(n).ok());
        if let Some(index) = index {
            if index >= MAX_ITEMS {
                return Err(ApiError::response_limit(Protocol::Openai));
            }
        }
        if !self.started
            && matches!(
                kind,
                "response.created"
                    | "response.in_progress"
                    | "response.completed"
                    | "response.incomplete"
                    | "response.output_text.delta"
                    | "response.reasoning_summary_text.delta"
                    | "response.output_item.added"
                    | "response.refusal.delta"
            )
        {
            self.started = true;
            append(
                &mut output,
                self.chunk(json!({"role":"assistant","content":""}), Value::Null),
            );
        }
        match kind {
            "response.output_text.delta"
            | "response.refusal.delta"
            | "response.reasoning_summary_text.delta" => {
                let delta = value["delta"]
                    .as_str()
                    .ok_or_else(|| upstream("Invalid text delta"))?;
                let field = match kind {
                    "response.refusal.delta" => {
                        self.refusal_seen = true;
                        self.refusal_digest.update(delta.as_bytes());
                        "refusal"
                    }
                    "response.reasoning_summary_text.delta" => {
                        self.reasoning_seen = true;
                        self.reasoning_digest.update(delta.as_bytes());
                        "reasoning_content"
                    }
                    _ => {
                        self.text_seen = true;
                        self.text_digest.update(delta.as_bytes());
                        "content"
                    }
                };
                append(&mut output, self.chunk(json!({field:delta}), Value::Null));
            }
            "response.output_item.added" => {
                let index = index.ok_or_else(|| upstream("Output item lacks an index"))?;
                if !self.seen_items.insert(index) {
                    return Err(upstream("Duplicate output item"));
                }
                let item = &value["item"];
                match item["type"].as_str() {
                    Some("function_call") => {
                        if self.calls.len() >= MAX_TOOLS {
                            return Err(upstream("Too many streamed function calls"));
                        }
                        let name = name(item)?.to_owned();
                        let id = item["call_id"]
                            .as_str()
                            .filter(|s| !s.is_empty() && s.len() <= 512)
                            .ok_or_else(|| upstream("Invalid streamed call ID"))?
                            .to_owned();
                        if self.calls.values().any(|call| call.id == id) {
                            return Err(upstream("Duplicate streamed call ID"));
                        }
                        let args = item["arguments"]
                            .as_str()
                            .ok_or_else(|| upstream("Invalid streamed arguments"))?;
                        let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
                        digest.update(args.as_bytes());
                        let call = Call {
                            index: self.calls.len(),
                            id: id.clone(),
                            name: name.clone(),
                            sent: args.len(),
                            digest,
                            done: false,
                        };
                        append(&mut output,self.chunk(json!({"tool_calls":[{"index":call.index,"id":id,"type":"function","function":{"name":name,"arguments":args}}]}),Value::Null));
                        self.calls.insert(index, call);
                    }
                    Some("message" | "reasoning") => {}
                    Some(kind) if !waits(kind) => {}
                    _ => {
                        return Err(upstream(
                            "Stream output requires the native Responses endpoint",
                        ));
                    }
                }
            }
            "response.function_call_arguments.delta" => {
                let index = index.ok_or_else(|| upstream("Arguments delta lacks output index"))?;
                let delta = value["delta"]
                    .as_str()
                    .ok_or_else(|| upstream("Invalid arguments delta"))?;
                let call = self
                    .calls
                    .get_mut(&index)
                    .ok_or_else(|| upstream("Arguments arrived before their function call"))?;
                if call.done {
                    return Err(upstream("Arguments arrived after their call completed"));
                }
                call.sent = call.sent.saturating_add(delta.len());
                call.digest.update(delta.as_bytes());
                if call.sent > 16 * 1024 * 1024 {
                    return Err(ApiError::response_limit(Protocol::Openai));
                }
                let call_index = call.index;
                append(
                    &mut output,
                    self.chunk(
                        json!({"tool_calls":[{"index":call_index,"function":{"arguments":delta}}]}),
                        Value::Null,
                    ),
                );
            }
            "response.output_item.done" => {
                let index = index.ok_or_else(|| upstream("Completed item lacks an index"))?;
                if !self.seen_items.contains(&index) || !self.done_items.insert(index) {
                    return Err(upstream(
                        "Completed item was not announced or completed twice",
                    ));
                }
                self.items.record_ref(value);
                let item = &value["item"];
                // Validate the full item before returning its native history metadata.
                visible_message(std::slice::from_ref(item))?;
                if item["type"] == "function_call" {
                    let call = self
                        .calls
                        .get_mut(&index)
                        .ok_or_else(|| upstream("Completed function call was never announced"))?;
                    if item["call_id"] != call.id || name(item)? != call.name {
                        return Err(upstream("Completed call identity changed"));
                    }
                    let args = item["arguments"]
                        .as_str()
                        .ok_or_else(|| upstream("Invalid completed arguments"))?;
                    if call.sent > args.len()
                        || !args.is_char_boundary(call.sent)
                        || call.digest.clone().finish().as_ref()
                            != ring::digest::digest(
                                &ring::digest::SHA256,
                                args[..call.sent].as_bytes(),
                            )
                            .as_ref()
                    {
                        return Err(upstream(
                            "Function argument deltas do not match the completed item",
                        ));
                    }
                    let suffix = args[call.sent..].to_owned();
                    let call_index = call.index;
                    call.sent = args.len();
                    call.digest.update(suffix.as_bytes());
                    call.done = true;
                    if !suffix.is_empty() {
                        append(&mut output,self.chunk(json!({"tool_calls":[{"index":call_index,"function":{"arguments":suffix}}]}),Value::Null));
                    }
                }
            }
            "response.completed" | "response.incomplete" => {
                // Some services send the items one by one and close with none.
                let mut whole = None;
                if value["response"]["output"].as_array().is_some_and(Vec::is_empty) && !self.done_items.is_empty() {
                    let mut event = value.clone();
                    std::mem::take(&mut self.items)
                        .finish(&mut event)
                        .ok_or_else(|| upstream("Completed response lost its output"))?;
                    whole = Some(event);
                }
                let response = &whole.as_ref().unwrap_or(value)["response"];
                let converted = self.response(response)?;
                let message = &converted["choices"][0]["message"];
                for (seen, digest, field) in [
                    (self.text_seen, &self.text_digest, "content"),
                    (self.refusal_seen, &self.refusal_digest, "refusal"),
                    (
                        self.reasoning_seen,
                        &self.reasoning_digest,
                        "reasoning_content",
                    ),
                ] {
                    if seen
                        && digest.clone().finish().as_ref()
                            != ring::digest::digest(
                                &ring::digest::SHA256,
                                message[field].as_str().unwrap_or("").as_bytes(),
                            )
                            .as_ref()
                    {
                        return Err(upstream("Text deltas do not match the completed response"));
                    }
                }
                if !self.calls.is_empty() {
                    let final_calls = message["tool_calls"]
                        .as_array()
                        .ok_or_else(|| upstream("Completed response lost its function calls"))?;
                    if final_calls.len() != self.calls.len() {
                        return Err(upstream("Completed response changed its function calls"));
                    }
                    for call in self.calls.values() {
                        let final_call = &final_calls[call.index];
                        let arguments = final_call["function"]["arguments"].as_str().unwrap_or("");
                        if !call.done
                            || final_call["id"] != call.id
                            || final_call["function"]["name"] != call.name
                            || call.sent != arguments.len()
                            || call.digest.clone().finish().as_ref()
                                != ring::digest::digest(&ring::digest::SHA256, arguments.as_bytes())
                                    .as_ref()
                        {
                            return Err(upstream(
                                "Streamed calls do not match the completed response",
                            ));
                        }
                    }
                }
                if !self.text_seen {
                    if let Some(text) = message["content"].as_str() {
                        append(
                            &mut output,
                            self.chunk(json!({"content":text}), Value::Null),
                        );
                    }
                }
                if !self.refusal_seen {
                    if let Some(text) = message["refusal"].as_str() {
                        append(
                            &mut output,
                            self.chunk(json!({"refusal":text}), Value::Null),
                        );
                    }
                }
                if !self.reasoning_seen {
                    if let Some(text) = message["reasoning_content"].as_str() {
                        append(
                            &mut output,
                            self.chunk(json!({"reasoning_content":text}), Value::Null),
                        );
                    }
                }
                if self.calls.is_empty() && message["tool_calls"].is_array() {
                    for (index, call) in
                        message["tool_calls"].as_array().unwrap().iter().enumerate()
                    {
                        let mut call = call.clone();
                        call["index"] = index.into();
                        append(
                            &mut output,
                            self.chunk(json!({"tool_calls":[call]}), Value::Null),
                        );
                    }
                }
                if !response["output"].as_array().unwrap().is_empty() {
                    append(
                        &mut output,
                        self.chunk(
                            json!({"extra_content":{"openai":{"output":response["output"]}}}),
                            Value::Null,
                        ),
                    );
                }
                append(
                    &mut output,
                    self.chunk(json!({}), converted["choices"][0]["finish_reason"].clone()),
                );
                if self.include_usage && converted["usage"].is_object() {
                    append(
                        &mut output,
                        json!({"id":self.id,"object":"chat.completion.chunk","created":self.created,"model":self.model,"choices":[],"usage":converted["usage"]}),
                    );
                }
                output.push_str("data: [DONE]\n\n");
            }
            "response.custom_tool_call_input.delta" => {
                return Err(upstream(
                    "This stream event has no lossless Chat Completions mapping; use Responses",
                ));
            }
            // Metadata, progress of hosted tools, citations and the closing
            // events of parts contribute no Chat delta. New ones get added.
            _ => {}
        }
        if output.len() > 2 * 1024 * 1024 {
            return Err(ApiError::response_limit(Protocol::Openai));
        }
        Ok(Bytes::from(output))
    }
}
fn append(output: &mut String, value: Value) {
    output.push_str("data: ");
    output.push_str(&value.to_string());
    output.push_str("\n\n");
}

#[cfg(test)]
mod checks {
    use super::*;
    fn source(stream: bool) -> Request {
        Request::parse(Protocol::Openai,json!({"model":"public","messages":[{"role":"user","content":"hello"}],"stream":stream,"stream_options":{"include_usage":true}})).ok().unwrap()
    }
    fn item() -> Value {
        json!({"type":"function_call","id":"fc_fake","namespace":NS,"name":"lookup","call_id":"call_fake","arguments":"{\"x\":1}","status":"completed"})
    }
    fn response() -> Value {
        json!({"id":"resp_fake","object":"response","status":"completed","output":[{"type":"reasoning","id":"rs_fake","summary":[{"type":"summary_text","text":"Summary"}],"encrypted_content":"fake-encrypted-reasoning"},item()],"usage":{"input_tokens":10,"output_tokens":20,"total_tokens":30,"output_tokens_details":{"reasoning_tokens":12}}})
    }
    fn event(value: Value, terminal: bool) -> Event {
        Event {
            raw: Bytes::new(),
            value: Some(value),
            terminal,
            meaningful: true,
            error_status: None,
        }
    }
    fn data(bytes: &[u8]) -> Vec<Value> {
        std::str::from_utf8(bytes)
            .unwrap()
            .lines()
            .filter_map(|l| l.strip_prefix("data: "))
            .filter(|l| *l != "[DONE]")
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }
    #[test]
    fn tool_namespace_and_reasoning_history_round_trip() {
        let input = source(false);
        let output = Bridge::new(&input, "fixture")
            .response(&response())
            .ok()
            .unwrap();
        let message = &output["choices"][0]["message"];
        assert_eq!(message["tool_calls"][0]["id"], "call_fake");
        assert_eq!(message["reasoning_content"], "Summary");
        let followup=Request::parse(Protocol::Openai,json!({"model":"public","messages":[{"role":"system","content":"Be brief"},{"role":"user","content":"hello"},message,{"role":"tool","tool_call_id":"call_fake","content":"found"}],"tools":[{"type":"function","function":{"name":"lookup","description":"Find","parameters":{"type":"object","additionalProperties":true}}}],"reasoning_effort":"high"})).ok().unwrap();
        let converted = request(&followup, "native").ok().unwrap();
        assert_eq!(converted.payload["input"][0]["role"], "developer");
        assert_eq!(converted.payload["input"][2], response()["output"][0]);
        assert_eq!(converted.payload["input"][3], item());
        assert_eq!(converted.payload["input"][4]["call_id"], "call_fake");
        assert_eq!(converted.payload["tools"][0]["type"], "namespace");
        assert_eq!(converted.payload["tools"][0]["tools"][0]["strict"], false);
        assert_eq!(
            converted.payload["tools"][0]["tools"][0]["parameters"]["additionalProperties"],
            true
        );
        assert_eq!(converted.payload["reasoning"]["effort"], "high");
        let mut changed = followup.payload;
        changed["messages"][2]["tool_calls"][0]["function"]["arguments"] = "{}".into();
        let edited = request(&Request::parse(Protocol::Openai, changed).ok().unwrap(), "native").ok().unwrap();
        assert!(!edited.payload.to_string().contains("fake-encrypted"));
        assert!(edited.payload["input"].as_array().unwrap().iter().any(|v| v["type"] == "function_call" && v["arguments"] == "{}"));
    }
    #[test]
    fn unsupported_settings_are_rejected_and_images_map() {
        let output = json!([{"type":"reasoning","encrypted_content":"fake-encrypted-only"},{"type":"message","role":"assistant","content":[{"type":"output_text","text":"answer","annotations":[]}]}]);
        let history=Request::parse(Protocol::Openai,json!({"model":"public","messages":[{"role":"assistant","content":"answer","tool_calls":[],"extra_content":{"openai":{"output":output}}},{"role":"user","content":"next"}]})).ok().unwrap();
        let converted = request(&history, "native").ok().unwrap();
        assert_eq!(
            converted.payload["input"][0]["encrypted_content"],
            "fake-encrypted-only"
        );
        assert!(converted.payload["input"][0].get("summary").is_none());
        let input = source(false);
        for field in ["metadata", "stop", "logprobs"] {
            let mut value = input.payload.clone();
            value[field] = 1.into();
            assert!(
                request(
                    &Request::parse(Protocol::Openai, value).ok().unwrap(),
                    "native"
                )
                .is_err()
            );
        }
        let mut mapped = input.payload.clone();
        mapped["temperature"] = json!(0.5);
        mapped["max_completion_tokens"] = 128.into();
        let converted = request(
            &Request::parse(Protocol::Openai, mapped).ok().unwrap(),
            "native",
        )
        .ok()
        .unwrap();
        assert_eq!(converted.payload["temperature"], json!(0.5));
        assert_eq!(converted.payload["max_output_tokens"], 128);
        let mut both_limits = input.payload.clone();
        both_limits["max_tokens"] = 64.into();
        both_limits["max_completion_tokens"] = 128.into();
        assert!(
            request(
                &Request::parse(Protocol::Openai, both_limits).ok().unwrap(),
                "native"
            )
            .is_err()
        );
        let mut value = input.payload;
        value["messages"][0]["content"] = json!([{"type":"image_url","image_url":{"url":"data:image/png;base64,aGVsbG8=","detail":"low"}}]);
        let converted = request(
            &Request::parse(Protocol::Openai, value).ok().unwrap(),
            "native",
        )
        .ok()
        .unwrap();
        assert_eq!(
            converted.payload["input"][0]["content"][0]["type"],
            "input_image"
        );
        assert_eq!(converted.payload["input"][0]["content"][0]["detail"], "low");
    }
    #[test]
    fn streamed_function_arguments_and_completion() {
        let mut bridge = Bridge::new(&source(true), "fixture");
        let mut initial = item();
        initial["arguments"] = "".into();
        initial["status"] = "in_progress".into();
        let first = bridge
            .event(&event(
                json!({"type":"response.output_item.added","output_index":0,"item":initial}),
                false,
            ))
            .ok()
            .unwrap();
        assert_eq!(
            data(&first)[1]["choices"][0]["delta"]["tool_calls"][0]["function"]["name"],
            "lookup"
        );
        bridge.event(&event(json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"x\":"}),false)).ok().unwrap();
        bridge.event(&event(json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":"1}"}),false)).ok().unwrap();
        let done = bridge
            .event(&event(
                json!({"type":"response.output_item.done","output_index":0,"item":item()}),
                false,
            ))
            .ok()
            .unwrap();
        assert!(
            data(&done)
                .iter()
                .all(|v| v.pointer("/choices/0/delta/tool_calls").is_none())
        );
        let mut completed = response();
        completed["output"] = json!([item()]);
        let last = bridge
            .event(&event(
                json!({"type":"response.completed","response":completed}),
                true,
            ))
            .ok()
            .unwrap();
        assert!(last.ends_with(b"data: [DONE]\n\n"));
        assert!(
            data(&last)
                .iter()
                .any(|v| v.pointer("/choices/0/finish_reason") == Some(&json!("tool_calls")))
        );
        assert!(data(&last).iter().any(|v| {
            v.pointer("/usage/completion_tokens_details/reasoning_tokens") == Some(&json!(12))
        }));
    }
    #[test]
    fn items_sent_one_by_one_make_up_for_an_empty_final_output() {
        let mut bridge = Bridge::new(&source(true), "fixture");
        let mut feed = |v: Value, end| bridge.event(&event(v, end)).ok().unwrap();
        let text = json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"hello","annotations":[]}]});
        feed(json!({"type":"response.output_item.added","output_index":0,"item":{"type":"message","role":"assistant","content":[]}}), false);
        feed(json!({"type":"response.output_text.delta","output_index":0,"delta":"hello"}), false);
        feed(json!({"type":"response.output_item.done","output_index":0,"item":text}), false);
        feed(json!({"type":"response.output_item.added","output_index":1,"item":item()}), false);
        feed(json!({"type":"response.output_item.done","output_index":1,"item":item()}), false);
        let mut completed = response();
        completed["output"] = json!([]);
        let last = feed(json!({"type":"response.completed","response":completed}), true);
        assert!(last.ends_with(b"data: [DONE]\n\n"));
        assert!(data(&last).iter().any(|v| v.pointer("/choices/0/finish_reason") == Some(&json!("tool_calls"))));
    }
    #[test]
    fn inconsistent_stream_and_hosted_output_do_not_complete() {
        let mut summary_first = Bridge::new(&source(true), "fixture");
        let wire = summary_first
            .event(&event(
                json!({"type":"response.reasoning_summary_text.delta","delta":"summary"}),
                false,
            ))
            .ok()
            .unwrap();
        assert_eq!(data(&wire)[0]["choices"][0]["delta"]["role"], "assistant");
        assert_eq!(
            data(&wire)[1]["choices"][0]["delta"]["reasoning_content"],
            "summary"
        );
        let mut bridge = Bridge::new(&source(true), "fixture");
        bridge
            .event(&event(
                json!({"type":"response.output_text.delta","delta":"wrong"}),
                false,
            ))
            .ok()
            .unwrap();
        let complete = json!({"status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"right","annotations":[]}]}]});
        assert!(
            bridge
                .event(&event(
                    json!({"type":"response.completed","response":complete}),
                    true
                ))
                .is_err()
        );
        let mut bridge = Bridge::new(&source(true), "fixture");
        assert!(bridge.event(&event(json!({"type":"response.output_item.added","output_index":0,"item":{"type":"web_search_call"}}),false)).is_ok());
        assert!(bridge.event(&event(json!({"type":"response.output_item.added","output_index":1,"item":{"type":"custom_tool_call"}}),false)).is_err());
        let completed = json!({"status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"cite","annotations":[{"type":"url_citation"}]}]}]});
        assert_eq!(bridge.response(&completed).ok().unwrap()["choices"][0]["message"]["content"], "cite");
    }
}
