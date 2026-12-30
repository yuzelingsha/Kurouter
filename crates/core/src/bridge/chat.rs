//! Opt-in, loss-checked Claude Messages / Responses to OpenAI Chat.
//! Native requests never pass through this adapter.
use super::{array, fields, invalid, push_frame, string, upstream};
use crate::{
    Protocol, Provider,
    protocol::{ApiError, Request},
    sse::Event,
};
use bytes::Bytes;
use serde_json::{Value, json};
use std::collections::BTreeMap;
const CLAUDE: Protocol = Protocol::Claude;
const MAX: usize = 16 * 1024 * 1024;

pub(super) fn accepts(p: Protocol, provider: &Provider) -> bool {
    provider.oauth_account.is_none()
        && matches!(p, Protocol::Claude | Protocol::Responses)
        && provider.supports_protocol(Protocol::Openai)
        && !provider.supports_protocol(p)
}

fn text(value: &Value) -> Result<String, ApiError> {
    if let Some(s) = value.as_str() {
        return Ok(s.to_owned());
    }
    let mut result = String::new();
    for part in array(value, CLAUDE)? {
        fields(
            part,
            &["type", "text", "cache_control"],
            CLAUDE,
            "Text block",
        )?;
        if part["type"] != "text" {
            return Err(invalid(CLAUDE, "Expected plain text blocks"));
        }
        result.push_str(string(part, "text", CLAUDE)?);
    }
    Ok(result)
}

pub(super) fn request(
    req: &Request,
    provider: &Provider,
    model: &str,
) -> Result<Request, ApiError> {
    if req.protocol == Protocol::Responses {
        return super::responses::request(req, provider, model);
    }
    let v = &req.payload;
    fields(
        v,
        &[
            "model",
            "messages",
            "stream",
            "system",
            "max_tokens",
            "temperature",
            "top_p",
            "stop_sequences",
            "thinking",
            "output_config",
            "metadata",
            "cache_control",
            "tools",
            "tool_choice",
        ],
        CLAUDE,
        "Messages request",
    )?;
    let mut messages = Vec::new();
    if let Some(system) = v.get("system") {
        messages.push(json!({"role":"system","content":text(system)?}));
    }
    for message in array(&v["messages"], CLAUDE)? {
        fields(message, &["role", "content"], CLAUDE, "Message")?;
        let role = string(message, "role", CLAUDE)?;
        if !matches!(role, "user" | "assistant") {
            return Err(invalid(CLAUDE, "Unsupported role"));
        }
        if message["content"].is_string() {
            messages.push(message.clone());
            continue;
        }
        let mut parts = Vec::new();
        let mut calls = Vec::new();
        let mut summary = String::new();
        for part in array(&message["content"], CLAUDE)? {
            match part["type"].as_str() {
                Some("thinking") if role == "assistant" => {
                    // The Chat adapter emits unsigned reasoning summaries. Signed
                    // thinking and encrypted blocks still need native Messages.
                    fields(part, &["type", "thinking"], CLAUDE, "Thinking summary")?;
                    summary.push_str(string(part, "thinking", CLAUDE)?);
                }
                Some("text") if role == "assistant" || calls.is_empty() => {
                    fields(
                        part,
                        &["type", "text", "cache_control"],
                        CLAUDE,
                        "Text block",
                    )?;
                    string(part, "text", CLAUDE)?;
                    parts.push(json!({"type":"text","text":part["text"]}));
                }
                Some("image") if role == "user" => {
                    fields(part, &["type", "source", "cache_control"], CLAUDE, "Image")?;
                    let src = &part["source"];
                    fields(src, &["type", "media_type", "data"], CLAUDE, "Image source")?;
                    let mime = string(src, "media_type", CLAUDE)?;
                    if src["type"] != "base64"
                        || !matches!(
                            mime,
                            "image/png" | "image/jpeg" | "image/gif" | "image/webp"
                        )
                    {
                        return Err(invalid(CLAUDE, "Only inline images are supported"));
                    }
                    let data = string(src, "data", CLAUDE)?;
                    parts.push(json!({"type":"image_url","image_url":{"url":format!("data:{mime};base64,{data}")}}));
                }
                Some("tool_use") if role == "assistant" && part["input"].is_object() => {
                    fields(
                        part,
                        &["type", "id", "name", "input", "cache_control"],
                        CLAUDE,
                        "Tool use",
                    )?;
                    calls.push(json!({"id":string(part,"id",CLAUDE)?,"type":"function","function":{"name":string(part,"name",CLAUDE)?,"arguments":part["input"].to_string()}}));
                }
                Some("tool_result") if role == "user" && parts.is_empty() => {
                    fields(
                        part,
                        &["type", "tool_use_id", "content", "is_error", "cache_control"],
                        CLAUDE,
                        "Tool result",
                    )?;
                    let failed = match part.get("is_error") {
                        None => false,
                        Some(v) => v
                            .as_bool()
                            .ok_or_else(|| invalid(CLAUDE, "is_error must be a boolean"))?,
                    };
                    let mut result = match part.get("content") {
                        None => String::new(),
                        Some(content) => text(content)?,
                    };
                    // Chat has no error marker. A failed command is an ordinary
                    // step of an agent, so tell the model in the text instead.
                    if failed {
                        result = if result.is_empty() {
                            "Tool execution failed.".into()
                        } else {
                            format!("Tool error: {result}")
                        };
                    }
                    messages.push(json!({"role":"tool","tool_call_id":string(part,"tool_use_id",CLAUDE)?,"content":result}));
                }
                _ => {
                    return Err(invalid(
                        CLAUDE,
                        "This content block or ordering needs a native Claude upstream",
                    ));
                }
            }
        }
        // A dual-protocol provider can still be using its Chat endpoint.
        // Preserve even a reasoning-only turn on that path.
        let keep_summary = !summary.is_empty() && accepts(req.protocol, provider);
        if !parts.is_empty() || !calls.is_empty() || keep_summary {
            let mut msg = json!({"role":role,"content":if parts.is_empty(){Value::Null}else{Value::Array(parts)}});
            if keep_summary {
                msg["reasoning_content"] = summary.into();
            }
            if !calls.is_empty() {
                msg["tool_calls"] = calls.into()
            }
            messages.push(msg);
        }
    }
    let mut chat =
        json!({"model":model,"stream":req.stream,"messages":messages,"max_tokens":v["max_tokens"]});
    for (from, to) in [
        ("temperature", "temperature"),
        ("top_p", "top_p"),
        ("stop_sequences", "stop"),
    ] {
        if let Some(value) = v.get(from) {
            chat[to] = value.clone()
        }
    }
    if let Some(thinking) = v.get("thinking") {
        fields(
            thinking,
            &["type", "budget_tokens", "display"],
            CLAUDE,
            "Thinking",
        )?;
        let effort = match thinking["type"].as_str() {
            Some("disabled") => "none",
            Some("adaptive") => "medium",
            Some("enabled") => match thinking["budget_tokens"].as_u64() {
                Some(1..=2048) => "low",
                Some(2049..=8192) => "medium",
                Some(8193..) => "high",
                _ => return Err(invalid(CLAUDE, "Expected a thinking budget")),
            },
            _ => return Err(invalid(CLAUDE, "Unsupported thinking policy")),
        };
        chat["reasoning_effort"] = effort.into();
    }
    if let Some(config) = v.get("output_config") {
        fields(config, &["effort"], CLAUDE, "Output config")?;
        if let Some(effort) = config["effort"].as_str() {
            chat["reasoning_effort"] = match effort {
                "low" | "medium" | "high" | "xhigh" => effort,
                "max" => "xhigh",
                _ => return Err(invalid(CLAUDE, "Unsupported effort")),
            }
            .into();
        }
    }
    if let Some(tools) = v.get("tools") {
        let mut functions = Vec::new();
        for tool in array(tools, CLAUDE)? {
            fields(
                tool,
                &[
                    "name",
                    "description",
                    "input_schema",
                    "strict",
                    "cache_control",
                ],
                CLAUDE,
                "Tool definition",
            )?;
            if !tool["input_schema"].is_object() {
                return Err(invalid(CLAUDE, "Expected input_schema"));
            }
            let mut f =
                json!({"name":string(tool,"name",CLAUDE)?,"parameters":tool["input_schema"]});
            for field in ["description", "strict"] {
                if let Some(value) = tool.get(field) {
                    f[field] = value.clone()
                }
            }
            functions.push(json!({"type":"function","function":f}))
        }
        chat["tools"] = functions.into();
    }
    if let Some(choice) = v.get("tool_choice") {
        fields(
            choice,
            &["type", "disable_parallel_tool_use", "name"],
            CLAUDE,
            "Tool choice",
        )?;
        chat["tool_choice"] = match choice["type"].as_str() {
            Some("auto" | "none") => choice["type"].clone(),
            Some("any") => "required".into(),
            Some("tool") => {
                json!({"type":"function","function":{"name":string(choice,"name",CLAUDE)?}})
            }
            _ => return Err(invalid(CLAUDE, "Unsupported tool choice")),
        };
        if let Some(disable) = choice.get("disable_parallel_tool_use") {
            chat["parallel_tool_calls"] = (!disable
                .as_bool()
                .ok_or_else(|| invalid(CLAUDE, "Invalid parallel tool policy"))?)
            .into();
        }
    }
    if req.stream {
        chat["stream_options"] = json!({"include_usage":true})
    }
    Request::parse(Protocol::Openai, chat).map_err(|mut e| {
        e.protocol = CLAUDE;
        e
    })
}

#[derive(Clone, Default)]
struct Function {
    id: String,
    name: String,
    args: String,
}

#[derive(Clone)]
pub(crate) struct Bridge {
    p: Protocol,
    id: String,
    model: String,
    created: u64,
    metadata: Value,
    text: String,
    reasoning: String,
    tools: BTreeMap<usize, Function>,
    slots: BTreeMap<u64, usize>,
    finish: Option<String>,
    usage: Value,
    started: bool,
    sequence: u64,
    bytes: usize,
    stream: bool,
}

impl Bridge {
    pub(super) fn new(req: &Request, id: &str) -> Self {
        Self {
            p: req.protocol,
            id: format!("ar_{id}"),
            model: req.model.clone(),
            created: crate::oauth::unix_time(),
            metadata: req
                .payload
                .get("metadata")
                .cloned()
                .unwrap_or_else(|| json!({})),
            text: String::new(),
            reasoning: String::new(),
            tools: BTreeMap::new(),
            slots: BTreeMap::new(),
            finish: None,
            usage: Value::Null,
            started: false,
            sequence: 0,
            bytes: 0,
            stream: req.stream,
        }
    }
    fn emit(&mut self, wire: &mut Vec<Bytes>, kind: &str, mut body: Value) -> Result<(), ApiError> {
        if !self.stream {
            return Ok(());
        }
        body["type"] = kind.into();
        if self.p == Protocol::Responses {
            body["sequence_number"] = self.sequence.into();
            self.sequence += 1
        }
        push_frame(wire, kind, &body, self.p)
    }
    fn usage(&self) -> Value {
        if self.usage.is_null() {
            return Value::Null;
        }
        let mut u = json!({});
        for (src, dst) in [
            ("prompt_tokens", "input_tokens"),
            ("completion_tokens", "output_tokens"),
        ] {
            if let Some(n) = self.usage[src].as_u64() {
                u[dst] = n.into()
            }
        }
        if self.p == Protocol::Responses {
            for (src, dst) in [
                ("total_tokens", "total_tokens"),
                ("prompt_tokens_details", "input_tokens_details"),
                ("completion_tokens_details", "output_tokens_details"),
            ] {
                if let Some(v) = self.usage.get(src) {
                    u[dst] = v.clone()
                }
            }
        } else if let (Some(input), Some(read)) = (
            u["input_tokens"].as_u64(),
            self.usage
                .pointer("/prompt_tokens_details/cached_tokens")
                .and_then(Value::as_u64),
        ) {
            if read <= input {
                u["input_tokens"] = (input - read).into();
                u["cache_read_input_tokens"] = read.into()
            }
        }
        u
    }
    fn envelope(&self, items: Vec<Value>, finished: bool) -> Value {
        let length = matches!(self.finish.as_deref(), Some("length" | "max_tokens"));
        let filtered = matches!(self.finish.as_deref(), Some("content_filter" | "sensitive"));
        let cut = length || filtered;
        if self.p == CLAUDE {
            let stop = if !finished {
                Value::Null
            } else if length {
                "max_tokens".into()
            } else if filtered {
                "refusal".into()
            } else if !self.tools.is_empty() {
                "tool_use".into()
            } else {
                "end_turn".into()
            };
            json!({"type":"message","id":format!("msg_{}",self.id),"role":"assistant","model":self.model,"content":items,
            "stop_reason":stop,"stop_sequence":null,"usage":self.usage()})
        } else {
            json!({"object":"response","id":format!("resp_{}",self.id),"created_at":self.created,"model":self.model,
            "store":false,"output":items,"metadata":self.metadata,"usage":self.usage(),"error":null,
            "status":if !finished{"in_progress"}else if cut{"incomplete"}else{"completed"},
            "incomplete_details":if finished&&cut{json!({"reason":if length{"max_output_tokens"}else{"content_filter"}})}else{Value::Null}})
        }
    }
    fn start(&mut self, wire: &mut Vec<Bytes>) -> Result<(), ApiError> {
        if self.started {
            return Ok(());
        }
        self.started = true;
        let v = self.envelope(vec![], false);
        if self.p == CLAUDE {
            self.emit(wire, "message_start", json!({"message":v}))?
        } else {
            self.emit(wire, "response.created", json!({"response":v}))?;
            self.emit(wire, "response.in_progress", json!({"response":v}))?;
        }
        Ok(())
    }
    /// Which call a fragment belongs to. Its index can be missing, or be the
    /// same for calls which their IDs tell apart.
    fn slot(&mut self, index: Option<u64>, id: &str) -> usize {
        let known = |s: &Self| s.tools.iter().find(|(_, f)| !id.is_empty() && f.id == id).map(|(n, _)| *n);
        let next = self.tools.last_key_value().map_or(0, |(n, _)| n + 1);
        let Some(index) = index else {
            return known(self).unwrap_or(if id.is_empty() { next.saturating_sub(1) } else { next });
        };
        let slot = self.slots.get(&index).copied().unwrap_or(next);
        let other = !id.is_empty() && self.tools.get(&slot).is_some_and(|f| !f.id.is_empty() && f.id != id);
        let slot = if other { known(self).unwrap_or(next) } else { slot };
        if self.slots.len() < 128 {
            self.slots.insert(index, slot);
        }
        slot
    }
    fn ingest(&mut self, v: &Value, wire: &mut Vec<Bytes>) -> Result<(), ApiError> {
        let p = self.p;
        let bad = || {
            upstream(
                p,
                "Invalid or unsupported Chat response for the requested protocol",
            )
        };
        if v["usage"].is_object() {
            self.usage = v["usage"].clone()
        }
        // Services differ in what they send besides the answer: blocks without
        // choices, more blocks after the reason, nulls instead of objects.
        // Only a missing or damaged answer is a failure.
        let choices = v["choices"].as_array().map(Vec::as_slice).unwrap_or_default();
        let first = |c: &&Value| c["index"].as_u64().unwrap_or(0) == 0;
        let Some(choice) = choices.iter().find(first) else {
            return Ok(());
        };
        let msg = if choice["message"].is_null() { &choice["delta"] } else { &choice["message"] };
        if !msg.is_object() && !msg.is_null()
            || !msg["audio"].is_null()
            || !msg["function_call"].is_null()
        {
            return Err(bad());
        }
        let summary = ["reasoning_content", "reasoning"].iter().find_map(|k| msg[*k].as_str());
        if let Some(summary) = summary.filter(|s| !s.is_empty()) {
            if self.reasoning.len().saturating_add(summary.len()) > MAX {
                return Err(bad());
            }
            self.reasoning.push_str(summary);
        }
        let joined;
        let mut said = msg["content"].as_str().unwrap_or("");
        if let Some(parts) = msg["content"].as_array() {
            joined = parts.iter().filter_map(|p| p["text"].as_str()).collect::<String>();
            said = &joined;
        } else if !msg["content"].is_null() && !msg["content"].is_string() {
            return Err(bad());
        }
        if said.is_empty() {
            said = msg["refusal"].as_str().unwrap_or("");
        }
        if !said.is_empty() {
            let delta = said;
            self.start(wire)?;
            let id = format!("msg_{}", self.id);
            if self.text.is_empty() {
                if p == CLAUDE {
                    self.emit(
                        wire,
                        "content_block_start",
                        json!({"index":0,"content_block":{"type":"text","text":""}}),
                    )?
                } else {
                    self.emit(wire,"response.output_item.added",json!({"output_index":0,"item":{"id":id,"type":"message","role":"assistant","status":"in_progress","content":[]}}))?;
                    self.emit(wire,"response.content_part.added",json!({"output_index":0,"content_index":0,"item_id":id,"part":{"type":"output_text","text":"","annotations":[]}}))?;
                }
            }
            if p == CLAUDE {
                self.emit(
                    wire,
                    "content_block_delta",
                    json!({"index":0,"delta":{"type":"text_delta","text":delta}}),
                )?
            } else {
                self.emit(
                    wire,
                    "response.output_text.delta",
                    json!({"output_index":0,"content_index":0,"item_id":id,"delta":delta}),
                )?
            }
            self.text.push_str(delta);
        }
        if !msg["tool_calls"].is_null() {
            for (pos, call) in msg["tool_calls"]
                .as_array()
                .ok_or_else(bad)?
                .iter()
                .enumerate()
            {
                if call.get("type").is_some_and(|t| !t.is_null() && t != "" && t != "function") {
                    return Err(bad());
                }
                let id = call["id"].as_str().unwrap_or("");
                let index = if self.stream { call["index"].as_u64() } else { Some(pos as u64) };
                let slot = self.slot(index, id);
                if slot >= 128 {
                    return Err(bad());
                }
                let f = self.tools.entry(slot).or_default();
                if f.id.is_empty() {
                    f.id = id.into();
                }
                // Usually told once, by some with every fragment.
                if let Some(name) = call["function"]["name"].as_str()
                    && f.name != name
                {
                    f.name.push_str(name)
                }
                match &call["function"]["arguments"] {
                    Value::String(args) => f.args.push_str(args),
                    Value::Object(args) if !args.is_empty() => {
                        f.args.push_str(&call["function"]["arguments"].to_string())
                    }
                    _ => {}
                }
            }
        }
        if let Some(finish) = choice["finish_reason"].as_str().filter(|r| !r.is_empty())
            && self.finish.is_none()
        {
            self.finish = Some(finish.into());
        }
        Ok(())
    }
    fn complete(&mut self, wire: &mut Vec<Bytes>) -> Result<Value, ApiError> {
        let p = self.p;
        let bad = || upstream(p, "Incomplete Chat response or tool arguments");
        // The end was announced, only the reason is missing.
        if self.finish.is_none() && !(self.text.is_empty() && self.tools.is_empty()) {
            self.finish = Some("stop".into());
        }
        let cut = self.finish.as_deref().ok_or_else(bad)?;
        let length = matches!(cut, "length" | "max_tokens");
        let filtered = matches!(cut, "content_filter" | "sensitive");
        self.start(wire)?;
        // The last call can be cut off in the middle. The rest is still valid.
        for f in self.tools.values_mut() {
            if f.args.trim().is_empty() {
                f.args = "{}".into();
            }
        }
        if length || filtered {
            self.tools.retain(|_, f| serde_json::from_str::<Value>(&f.args).is_ok_and(|a| a.is_object()));
        }
        let status = if length || filtered { "incomplete" } else { "completed" };
        let mut items = vec![];
        if !self.text.is_empty() {
            if p == CLAUDE {
                items.push(json!({"type":"text","text":self.text}));
                self.emit(wire, "content_block_stop", json!({"index":0}))?;
            } else {
                let id = format!("msg_{}", self.id);
                let part = json!({"type":"output_text","text":self.text,"annotations":[]});
                let item = json!({"id":id,"type":"message","role":"assistant","status":status,"content":[part]});
                self.emit(
                    wire,
                    "response.output_text.done",
                    json!({"item_id":id,"output_index":0,"content_index":0,"text":self.text}),
                )?;
                self.emit(
                    wire,
                    "response.content_part.done",
                    json!({"item_id":id,"output_index":0,"content_index":0,"part":part}),
                )?;
                self.emit(
                    wire,
                    "response.output_item.done",
                    json!({"output_index":0,"item":item}),
                )?;
                items.push(item);
            }
        }
        // Reasoning summaries are unsigned. Never fabricate a signature.
        if !self.reasoning.is_empty() {
            let index = items.len();
            if p == CLAUDE {
                self.emit(
                    wire,
                    "content_block_start",
                    json!({"index":index,"content_block":{"type":"thinking","thinking":""}}),
                )?;
                self.emit(wire,"content_block_delta",json!({"index":index,"delta":{"type":"thinking_delta","thinking":self.reasoning}}))?;
                self.emit(wire, "content_block_stop", json!({"index":index}))?;
                items.push(json!({"type":"thinking","thinking":self.reasoning}));
            } else {
                let id = format!("rs_{}", self.id);
                let item = json!({"id":id,"type":"reasoning","summary":[{"type":"summary_text","text":self.reasoning}]});
                self.emit(
                    wire,
                    "response.output_item.added",
                    json!({"output_index":index,"item":{"id":id,"type":"reasoning","summary":[]}}),
                )?;
                self.emit(wire,"response.reasoning_summary_text.delta",json!({"output_index":index,"item_id":id,"summary_index":0,"delta":self.reasoning}))?;
                self.emit(
                    wire,
                    "response.output_item.done",
                    json!({"output_index":index,"item":item}),
                )?;
                items.push(item);
            }
        }
        // Interleaved argument fragments are kept separate by Chat call index.
        // Publish only complete calls; a missing [DONE] never commits a tool.
        for (n, mut f) in self.tools.values().cloned().enumerate().collect::<Vec<_>>() {
            if f.name.is_empty() {
                return Err(bad());
            }
            if f.id.is_empty() {
                f.id = format!("call_{}_{n}", self.id);
            }
            let args = serde_json::from_str::<Value>(&f.args)
                .ok()
                .filter(Value::is_object)
                .ok_or_else(bad)?;
            let index = items.len();
            if p == CLAUDE {
                self.emit(wire,"content_block_start",json!({"index":index,"content_block":{"type":"tool_use","id":f.id,"name":f.name,"input":{}}}))?;
                self.emit(wire,"content_block_delta",json!({"index":index,"delta":{"type":"input_json_delta","partial_json":f.args}}))?;
                self.emit(wire, "content_block_stop", json!({"index":index}))?;
                items.push(json!({"type":"tool_use","id":f.id,"name":f.name,"input":args}));
            } else {
                let id = format!("fc_{}_{n}", self.id);
                let mut item = json!({"type":"function_call","id":id,"call_id":f.id,"name":f.name,"arguments":"","status":"in_progress"});
                self.emit(
                    wire,
                    "response.output_item.added",
                    json!({"output_index":index,"item":item}),
                )?;
                self.emit(
                    wire,
                    "response.function_call_arguments.delta",
                    json!({"output_index":index,"item_id":id,"delta":f.args}),
                )?;
                self.emit(
                    wire,
                    "response.function_call_arguments.done",
                    json!({"output_index":index,"item_id":id,"name":f.name,"arguments":f.args}),
                )?;
                item["arguments"] = f.args.into();
                item["status"] = status.into();
                self.emit(
                    wire,
                    "response.output_item.done",
                    json!({"output_index":index,"item":item}),
                )?;
                items.push(item);
            }
        }
        let response = self.envelope(items, true);
        if p == CLAUDE {
            self.emit(wire,"message_delta",json!({"delta":{"stop_reason":response["stop_reason"],"stop_sequence":null},"usage":response["usage"]}))?;
            self.emit(wire, "message_stop", json!({}))?;
        } else {
            self.emit(
                wire,
                if length || filtered {
                    "response.incomplete"
                } else {
                    "response.completed"
                },
                json!({"response":response}),
            )?
        }
        if crate::gateway::json_size(&response, MAX).is_none() {
            return Err(ApiError::response_limit(self.p));
        }
        Ok(response)
    }
    pub(super) fn response(&self, v: &Value) -> Result<Value, ApiError> {
        let mut b = self.clone();
        let mut wire = Vec::new();
        b.ingest(v, &mut wire)?;
        b.complete(&mut wire)
    }
    pub(super) fn chat_frames(&mut self, frames: &[u8]) -> Result<Vec<Bytes>, ApiError> {
        let bad = || upstream(CLAUDE, "Invalid intermediate Chat stream");
        let mut out = Vec::new();
        self.bytes = self.bytes.saturating_add(frames.len());
        if self.bytes > MAX {
            return Err(ApiError::response_limit(self.p));
        }
        for line in std::str::from_utf8(frames)
            .map_err(|_| bad())?
            .lines()
            .filter(|s| !s.is_empty())
        {
            let data = line.strip_prefix("data:").ok_or_else(bad)?.trim();
            if data == "[DONE]" {
                self.complete(&mut out)?;
            } else {
                self.ingest(&serde_json::from_str(data).map_err(|_| bad())?, &mut out)?;
            }
        }
        Ok(out)
    }
    pub(super) fn event(&mut self, event: &Event) -> Result<Vec<Bytes>, ApiError> {
        self.bytes = self.bytes.saturating_add(event.raw.len());
        if self.bytes > MAX {
            return Err(ApiError::response_limit(self.p));
        }
        let mut wire = Vec::new();
        if let Some(v) = &event.value {
            self.ingest(v, &mut wire)?
        }
        if event.terminal {
            self.complete(&mut wire)?;
        }
        Ok(wire)
    }
}
