//! OpenAI clients on a Messages-only executor. Responses requests share
//! the existing function/history adapter with the Chat endpoint.
use super::{array, fields, invalid, string, upstream};
use crate::{
    Protocol, Provider,
    protocol::{ApiError, Request},
    sse::Event,
};
use bytes::Bytes;
use serde_json::{Value, json};
use std::collections::HashMap;
const O: Protocol = Protocol::Openai;
const LIMIT: usize = 16 * 1024 * 1024;

pub(super) fn accepts(p: Protocol, provider: &Provider) -> bool {
    provider.oauth_account.is_none()
        && matches!(p, Protocol::Openai | Protocol::Responses)
        && provider.supports_protocol(Protocol::Claude)
        && !provider.supports_protocol(p)
        && !provider.supports_protocol(Protocol::Openai)
}
pub(super) fn request(
    source: &Request,
    provider: &Provider,
    model: &str,
) -> Result<Request, ApiError> {
    let via;
    let req = if source.protocol == Protocol::Responses {
        via = super::responses::request(source, provider, model)?;
        &via
    } else {
        source
    };
    to_messages(req, model).map_err(|mut e| {
        e.protocol = source.protocol;
        e
    })
}
fn parts(v: &Value, images: bool) -> Result<Vec<Value>, ApiError> {
    if v.is_null() {
        return Ok(vec![]);
    }
    if let Some(text) = v.as_str() {
        return Ok(if text.is_empty() {
            vec![]
        } else {
            vec![json!({"type":"text","text":text})]
        });
    }
    let mut out = Vec::new();
    for part in array(v, O)? {
        match part["type"].as_str() {
            Some("text") => {
                fields(part, &["type", "text"], O, "Text part")?;
                out.push(json!({"type":"text","text":string(part,"text",O)?}));
            }
            Some("image_url") if images => {
                fields(part, &["type", "image_url"], O, "Image")?;
                fields(&part["image_url"], &["url", "detail"], O, "Image URL")?;
                let url = string(&part["image_url"], "url", O)?;
                let (media, data) = url
                    .strip_prefix("data:")
                    .and_then(|s| s.split_once(";base64,"))
                    .filter(|(m, d)| {
                        matches!(*m, "image/jpeg" | "image/png" | "image/webp" | "image/gif")
                            && !d.is_empty()
                    })
                    .ok_or_else(|| invalid(O, "Messages conversion expects inline images"))?;
                out.push(json!({"type":"image","source":{"type":"base64","media_type":media,"data":data}}));
            }
            _ => return Err(invalid(O, "Unsupported Chat content for Messages")),
        }
    }
    Ok(out)
}
fn to_messages(req: &Request, model: &str) -> Result<Request, ApiError> {
    let v = &req.payload;
    fields(
        v,
        &[
            "model",
            "messages",
            "stream",
            "stream_options",
            "max_tokens",
            "max_completion_tokens",
            "temperature",
            "top_p",
            "stop",
            "tools",
            "tool_choice",
            "parallel_tool_calls",
            "n",
            "reasoning_effort",
            "user",
            "metadata",
        ],
        O,
        "Chat request",
    )?;
    if v.get("n").is_some_and(|n| n.as_u64() != Some(1)) {
        return Err(invalid(O, "Messages requires one completion"));
    }
    if v.get("max_tokens").is_some() && v.get("max_completion_tokens").is_some() {
        return Err(invalid(O, "Choose one output budget"));
    }
    let limit = v
        .get("max_tokens")
        .or_else(|| v.get("max_completion_tokens"))
        .cloned()
        .unwrap_or(json!(4096));
    let mut out = json!({"model":model,"stream":req.stream,"max_tokens":limit});
    let mut system = Vec::new();
    let mut rows = Vec::<Value>::new();
    let mut pending = std::collections::HashSet::new();
    for message in array(&v["messages"], O)? {
        fields(
            message,
            &[
                "role",
                "content",
                "tool_calls",
                "tool_call_id",
                "reasoning_content",
            ],
            O,
            "Message",
        )?;
        let role = string(message, "role", O)?;
        if matches!(role, "system" | "developer") {
            if !rows.is_empty() {
                return Err(invalid(O, "Place instructions before Chat history"));
            }
            system.extend(parts(&message["content"], false)?);
            continue;
        }
        if role != "tool" && !pending.is_empty() {
            return Err(invalid(O, "Missing tool result"));
        }
        let mut content = match role {
            "user" | "assistant" => parts(&message["content"], role == "user")?,
            "tool" => {
                let id = string(message, "tool_call_id", O)?;
                if !pending.remove(id) {
                    return Err(invalid(O, "Tool result without matching call"));
                }
                vec![
                    json!({"type":"tool_result","tool_use_id":id,"content":parts(&message["content"],true)?}),
                ]
            }
            _ => return Err(invalid(O, "Unsupported role for Messages")),
        };
        if role == "assistant" && !message["tool_calls"].is_null() {
            for call in array(&message["tool_calls"], O)? {
                let id = string(call, "id", O)?;
                if call["type"] != "function" || id.is_empty() || !pending.insert(id.to_owned()) {
                    return Err(invalid(O, "Invalid or duplicate tool call"));
                }
                let f = &call["function"];
                let args = serde_json::from_str::<Value>(string(f, "arguments", O)?)
                    .ok()
                    .filter(Value::is_object)
                    .ok_or_else(|| invalid(O, "Function arguments must be a JSON object"))?;
                content.push(
                    json!({"type":"tool_use","id":id,"name":string(f,"name",O)?,"input":args}),
                );
            }
        }
        // An empty answer, or only the summary of its thinking. Messages takes
        // no empty rows and only signed thinking.
        if content.is_empty() && role == "assistant" {
            continue;
        }
        if content.is_empty() {
            return Err(invalid(O, "Expected nonempty message content"));
        }
        let role = if role == "tool" { "user" } else { role };
        if let Some(last) = rows.last_mut().filter(|row| row["role"] == role) {
            last["content"].as_array_mut().unwrap().extend(content);
        } else {
            rows.push(json!({"role":role,"content":content}));
        }
    }
    if !pending.is_empty() {
        return Err(invalid(O, "Missing tool result"));
    }
    if !system.is_empty() {
        out["system"] = system.into()
    }
    out["messages"] = rows.into();
    for k in ["temperature", "top_p"] {
        if let Some(n) = v.get(k) {
            out[k] = n.clone()
        }
    }
    if let Some(stop) = v.get("stop").filter(|v| !v.is_null()) {
        out["stop_sequences"] = if stop.is_string() {
            json!([stop])
        } else {
            Value::Array(array(stop, O)?.clone())
        };
    }
    if let Some(tools) = v.get("tools") {
        let mut converted = vec![];
        for tool in array(tools, O)? {
            if tool["type"] != "function" {
                return Err(invalid(O, "Only function tools are supported"));
            }
            let f = &tool["function"];
            fields(
                f,
                &["name", "description", "parameters", "strict"],
                O,
                "Function",
            )?;
            let mut t = json!({"name":string(f,"name",O)?,"input_schema":f.get("parameters").cloned().unwrap_or(json!({"type":"object","properties":{}}))});
            for field in ["description", "strict"] {
                if let Some(v) = f.get(field) {
                    t[field] = v.clone()
                }
            }
            converted.push(t);
        }
        out["tools"] = converted.into();
    }
    if v.get("tool_choice").is_some() || v.get("parallel_tool_calls").is_some() {
        let choice = &v["tool_choice"];
        let mut c = match choice.as_str() {
            Some("none" | "auto") => json!({"type":choice}),
            Some("required") => json!({"type":"any"}),
            None if choice["type"] == "function" => {
                json!({"type":"tool","name":string(&choice["function"],"name",O)?})
            }
            None if choice.is_null() => json!({"type":"auto"}),
            _ => return Err(invalid(O, "Invalid Chat tool choice")),
        };
        if let Some(flag) = v.get("parallel_tool_calls").and_then(Value::as_bool) {
            c["disable_parallel_tool_use"] = (!flag).into();
        }
        out["tool_choice"] = c;
    }
    if let Some(effort) = v["reasoning_effort"].as_str() {
        if effort == "none" {
            out["thinking"] = json!({"type":"disabled"})
        } else {
            let budget: u64 = match effort {
                "minimal" | "low" => 1024,
                "medium" => 4096,
                "high" => 8192,
                "xhigh" => 16384,
                _ => return Err(invalid(O, "Unsupported reasoning effort")),
            };
            if limit.as_u64().unwrap_or(0) <= 1024 {
                return Err(invalid(
                    O,
                    "Messages thinking requires a larger output budget",
                ));
            }
            // A turn that began with a tool call must continue with the signed
            // thinking before it, which other protocols cannot carry.
            let within_turn = out["messages"].as_array().and_then(|m| m.last()).is_some_and(|m| {
                m["role"] == "user"
                    && m["content"].as_array().is_some_and(|c| c.iter().any(|p| p["type"] == "tool_result"))
            });
            if within_turn {
                return Request::parse(Protocol::Claude, out);
            }
            out["thinking"] =
                json!({"type":"enabled","budget_tokens":budget.min(limit.as_u64().unwrap()-1)});
        }
    }
    Request::parse(Protocol::Claude, out)
}

fn finish(reason: &Value) -> Result<&'static str, ApiError> {
    match reason.as_str() {
        Some("end_turn" | "stop_sequence" | "pause_turn") => Ok("stop"),
        Some("max_tokens" | "model_context_window_exceeded") => Ok("length"),
        Some("tool_use") => Ok("tool_calls"),
        Some("refusal") => Ok("content_filter"),
        // Reasons get added. The answer itself is complete.
        Some(_) => Ok("stop"),
        _ => Err(upstream(O, "Messages response has no valid stop reason")),
    }
}
fn usage(native: &Value) -> Value {
    let mut result = json!({});
    let read = native["cache_read_input_tokens"].as_u64();
    let write = native["cache_creation_input_tokens"].as_u64();
    if let Some(input) = native["input_tokens"].as_u64() {
        result["prompt_tokens"] = input
            .saturating_add(read.unwrap_or(0))
            .saturating_add(write.unwrap_or(0))
            .into();
    }
    if let Some(read) = read {
        result["prompt_tokens_details"] = json!({"cached_tokens":read})
    }
    if let Some(output) = native["output_tokens"].as_u64() {
        result["completion_tokens"] = output.into();
        if let Some(input) = result["prompt_tokens"].as_u64() {
            result["total_tokens"] = input.saturating_add(output).into()
        }
    }
    if result.as_object().unwrap().is_empty() {
        Value::Null
    } else {
        result
    }
}

pub(crate) struct Bridge {
    model: String,
    id: String,
    created: u64,
    include_usage: bool,
    start: bool,
    finish: Option<String>,
    usage: Value,
    tools: HashMap<u64, (usize, String)>,
    completed: std::collections::HashSet<u64>,
    broken: bool,
    inner: Option<super::chat::Bridge>,
    bytes: usize,
}
impl Bridge {
    pub fn new(req: &Request, id: &str) -> Self {
        Self {
            model: req.model.clone(),
            id: format!("chatcmpl-{id}"),
            created: crate::oauth::unix_time(),
            include_usage: req.payload.pointer("/stream_options/include_usage")
                == Some(&Value::Bool(true))
                || req.protocol == Protocol::Responses,
            inner: (req.protocol == Protocol::Responses).then(|| super::chat::Bridge::new(req, id)),
            start: false,
            finish: None,
            usage: json!({}),
            tools: Default::default(),
            completed: Default::default(),
            broken: false,
            bytes: 0,
        }
    }
    pub fn response(&self, v: &Value) -> Result<Value, ApiError> {
        let mut text = String::new();
        let mut thinking = String::new();
        let mut calls = Vec::new();
        let bad = || upstream(O, "Invalid Messages response content");
        for part in v["content"].as_array().ok_or_else(bad)? {
            match part["type"].as_str() {
                Some("text") => text.push_str(part["text"].as_str().ok_or_else(bad)?),
                Some("thinking") => thinking.push_str(part["thinking"].as_str().ok_or_else(bad)?),
                Some("tool_use")
                    if part["input"].is_object()
                        && part["id"].is_string()
                        && part["name"].is_string() =>
                {
                    calls.push(json!({"id":part["id"],"type":"function","function":{"name":part["name"],"arguments":part["input"].to_string()}}));
                }
                // Neither text nor a call the client could act on.
                Some(kind) if kind != "tool_use" => {}
                _ => return Err(bad()),
            }
        }
        let mut message = json!({"role":"assistant","content":text});
        if !calls.is_empty() {
            message["tool_calls"] = calls.into()
        }
        if !thinking.is_empty() {
            message["reasoning_content"] = thinking.into()
        }
        let result = json!({"id":self.id,"model":self.model,"object":"chat.completion","created":self.created,
            "choices":[{"index":0,"message":message,"finish_reason":finish(&v["stop_reason"])?}],"usage":usage(&v["usage"])});
        if let Some(inner) = &self.inner {
            inner.response(&result)
        } else {
            Ok(result)
        }
    }
    fn push(&self, out: &mut String, delta: Value, finish: Value) {
        super::append(
            out,
            None,
            json!({"id":self.id,"model":self.model,"object":"chat.completion.chunk","created":self.created,
            "choices":[{"index":0,"delta":delta,"finish_reason":finish}]}),
        )
    }
    pub fn event(&mut self, event: &Event) -> Result<Vec<Bytes>, ApiError> {
        let Some(v) = &event.value else {
            return Ok(Vec::new());
        };
        let bad = || upstream(O, "Incomplete or invalid Messages stream");
        self.bytes = self.bytes.saturating_add(event.raw.len());
        if self.bytes > LIMIT {
            return Err(ApiError::response_limit(O));
        }
        let mut out = String::new();
        let index = || v["index"].as_u64().filter(|i| *i < 4096).ok_or_else(bad);
        let usage_value = v.get("usage").or_else(|| v.pointer("/message/usage"));
        if let Some(native) = usage_value.and_then(Value::as_object) {
            for (k, n) in native {
                if n.is_u64() {
                    self.usage[k] = n.clone()
                }
            }
        }
        match v["type"].as_str() {
            Some("message_start") if !self.start => {
                self.start = true;
                self.push(
                    &mut out,
                    json!({"role":"assistant","content":""}),
                    Value::Null,
                );
            }
            Some("content_block_start") if self.start => {
                let block = &v["content_block"];
                match block["type"].as_str() {
                    Some("text" | "thinking") => {
                        let thinking = block["type"] == "thinking";
                        if let Some(s) = block[if thinking { "thinking" } else { "text" }]
                            .as_str()
                            .filter(|s| !s.is_empty())
                        {
                            self.push(
                                &mut out,
                                if thinking {
                                    json!({"reasoning_content":s})
                                } else {
                                    json!({"content":s})
                                },
                                Value::Null,
                            )
                        }
                    }
                    Some("tool_use") => {
                        let n = self.tools.len();
                        let key = index()?;
                        if !block["id"].is_string()
                            || !block["name"].is_string()
                            || n >= 128
                            || self.tools.contains_key(&key)
                        {
                            return Err(bad());
                        }
                        let args = if block["input"].as_object().is_some_and(|a| !a.is_empty()) {
                            block["input"].to_string()
                        } else {
                            String::new()
                        };
                        self.push(&mut out,json!({"tool_calls":[{"index":n,"id":block["id"],"type":"function","function":{"name":block["name"],"arguments":args}}]}),Value::Null);
                        self.tools.insert(key, (n, args));
                    }
                    Some(_) => {}
                    None => return Err(bad()),
                }
            }
            Some("content_block_delta") if self.start => {
                let delta = &v["delta"];
                let part = match delta["type"].as_str() {
                    Some("text_delta") => {
                        json!({"content":delta["text"].as_str().ok_or_else(bad)?})
                    }
                    Some("thinking_delta") => {
                        json!({"reasoning_content":delta["thinking"].as_str().ok_or_else(bad)?})
                    }
                    Some("input_json_delta") => {
                        let i = index()?;
                        if self.completed.contains(&i) {
                            return Err(bad());
                        }
                        // Of a tool that ran at the upstream.
                        let Some((n, args)) = self.tools.get_mut(&i) else {
                            return Ok(Vec::new());
                        };
                        let data = delta["partial_json"].as_str().ok_or_else(bad)?;
                        args.push_str(data);
                        json!({"tool_calls":[{"index":*n,"function":{"arguments":data}}]})
                    }
                    // Signatures, citations and whatever gets added.
                    Some(_) => return Ok(Vec::new()),
                    None => return Err(bad()),
                };
                self.push(&mut out, part, Value::Null);
            }
            Some("content_block_stop") => {
                let i = index()?;
                if let Some((n, args)) = self.tools.get(&i) {
                    if !self.completed.insert(i) {
                        return Err(bad());
                    }
                    if args.is_empty() {
                        self.push(
                            &mut out,
                            json!({"tool_calls":[{"index":n,"function":{"arguments":"{}"}}]}),
                            Value::Null,
                        )
                    } else if !serde_json::from_str::<Value>(args).is_ok_and(|a| a.is_object()) {
                        self.broken = true;
                    }
                }
            }
            Some("message_delta") if self.start => {
                if !v["delta"]["stop_reason"].is_null() {
                    self.finish = Some(finish(&v["delta"]["stop_reason"])?.into())
                }
            }
            Some("message_stop") if self.start => {
                // Arguments may only end early when the whole answer did.
                let cut = self.finish.as_deref() == Some("length");
                if self.completed.len() != self.tools.len() || self.broken && !cut {
                    return Err(bad());
                }
                self.push(
                    &mut out,
                    json!({}),
                    self.finish.as_ref().ok_or_else(bad)?.clone().into(),
                );
                let u = usage(&self.usage);
                if self.include_usage && !u.is_null() {
                    super::append(
                        &mut out,
                        None,
                        json!({"id":self.id,"model":self.model,"object":"chat.completion.chunk","created":self.created,"choices":[],"usage":u}),
                    )
                }
                out.push_str("data: [DONE]\n\n");
            }
            Some("content_block_start" | "content_block_delta" | "message_delta" | "message_stop") | None => {
                return Err(bad());
            }
            // Pings, and events that were added since.
            Some(_) => {}
        }
        if let Some(inner) = &mut self.inner {
            inner.chat_frames(out.as_bytes())
        } else if out.is_empty() {
            Ok(Vec::new())
        } else {
            Ok(vec![out.into()])
        }
    }
}
