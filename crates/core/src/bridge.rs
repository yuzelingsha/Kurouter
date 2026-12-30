//! Explicit, bounded conversion for official Antigravity accounts.
//! Native routes remain transparent. Unknown request fields are never discarded.
use crate::{
    Protocol, Provider,
    protocol::{ApiError, Request},
    sse::Event,
};
mod chat;
mod claude;
mod responses;
mod tidy;

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use bytes::Bytes;
use serde_json::{Value, json};
use std::collections::HashMap;

const CALL_PREFIX: &str = "call_ar1_";
const MAX_CALL_ID: usize = 192 * 1024;
const MAX_PARTS: usize = 4096;

pub(crate) fn native(source: Protocol, provider: &Provider) -> bool {
    if provider.oauth_account.is_some() {
        source == provider.protocol
    } else {
        provider.supports_protocol(source)
    }
}

pub(crate) fn routable(source: Protocol, provider: &Provider) -> bool {
    supports(source, provider)
        || chat::accepts(source, provider)
        || claude::accepts(source, provider)
        || via_responses(source, provider)
}
fn via_responses(source: Protocol, p: &Provider) -> bool {
    matches!(source, Protocol::Claude | Protocol::Openai)
        && p.supports_protocol(Protocol::Responses)
}
pub(crate) fn supports(source: Protocol, provider: &Provider) -> bool {
    native(source, provider)
        || (crate::plugins::is_plugin(provider)
            && (chat::accepts(source, provider) || claude::accepts(source, provider)))
        || (provider.protocol == Protocol::Gemini
            && provider.oauth_account.is_some()
            && matches!(
                source,
                Protocol::Openai | Protocol::Claude | Protocol::Responses
            ))
        || (matches!(source, Protocol::Openai | Protocol::Claude)
            && provider.protocol == Protocol::Responses
            && provider.oauth_account.is_some())
}

fn invalid(protocol: Protocol, message: impl Into<String>) -> ApiError {
    ApiError::new(protocol, 400, "invalid_request_error", message)
}
fn upstream(protocol: Protocol, message: impl Into<String>) -> ApiError {
    ApiError::new(protocol, 502, "api_error", message)
}
/// Names a field for the client. Anything that does not look like one stays out.
pub(crate) fn named(key: &str) -> String {
    let plain = key.len() <= 40 && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    if plain { format!("the field \"{key}\"") } else { "a field".into() }
}
fn fields(
    value: &Value,
    allowed: &[&str],
    protocol: Protocol,
    location: &str,
) -> Result<(), ApiError> {
    let object = value
        .as_object()
        .ok_or_else(|| invalid(protocol, format!("{location} must be an object")))?;
    if let Some(key) = object.keys().find(|key| !allowed.contains(&key.as_str())) {
        return Err(invalid(
            protocol,
            format!(
                "{location} contains {} that cannot be converted on this route; use a native route",
                named(key)
            ),
        ));
    }
    Ok(())
}
fn string<'a>(value: &'a Value, field: &str, protocol: Protocol) -> Result<&'a str, ApiError> {
    value[field]
        .as_str()
        .ok_or_else(|| invalid(protocol, "Invalid text, role or tool identifier"))
}
fn array<'a>(value: &'a Value, protocol: Protocol) -> Result<&'a Vec<Value>, ApiError> {
    value
        .as_array()
        .filter(|a| a.len() <= MAX_PARTS)
        .ok_or_else(|| invalid(protocol, "Expected an array with at most 4096 entries"))
}

pub(crate) fn request(
    source: &Request,
    provider: &Provider,
    model: &str,
) -> Result<Request, ApiError> {
    if native(source.protocol, provider) {
        let mut payload = source.payload.clone();
        payload["model"] = model.into();
        // The source was validated on entry and the route model at gateway startup.
        return Ok(Request {
            protocol: source.protocol,
            model: model.to_owned(),
            stream: source.stream,
            tools: source.tools,
            thinking: source.thinking,
            vision: source.vision,
            payload,
        });
    }
    let source = &tidy::request(source, provider);
    if claude::accepts(source.protocol, provider) {
        return claude::request(source, provider, model);
    }
    if chat::accepts(source.protocol, provider) {
        return chat::request(source, provider, model);
    }
    if via_responses(source.protocol, provider) {
        let mid;
        let chat = if source.protocol == Protocol::Claude {
            mid = chat::request(source, provider, model)?;
            &mid
        } else {
            source
        };
        return crate::chatgpt_bridge::request_for_route(
            chat,
            model,
            provider.oauth_account.is_none(),
        )
        .map_err(|mut e| {
            e.protocol = source.protocol;
            e
        });
    }
    if !supports(source.protocol, provider) {
        return Err(invalid(
            source.protocol,
            "This upstream cannot convert the requested protocol",
        ));
    }
    if provider.protocol == Protocol::Responses {
        return crate::chatgpt_bridge::request(source, model);
    }
    if source.protocol == Protocol::Responses {
        return responses::request(source, provider, model);
    }
    let p = source.protocol;
    let value = &source.payload;
    let allowed: &[&str] = if p == Protocol::Claude {
        &[
            "model",
            "messages",
            "stream",
            "max_tokens",
            "system",
            "temperature",
            "top_p",
            "top_k",
            "stop_sequences",
            "tools",
            "tool_choice",
            "thinking",
            "output_config",
            "metadata",
            "cache_control",
        ]
    } else {
        &[
            "model",
            "messages",
            "stream",
            "max_tokens",
            "max_completion_tokens",
            "temperature",
            "top_p",
            "stop",
            "tools",
            "tool_choice",
            "reasoning_effort",
            "n",
            "stream_options",
            "response_format",
        ]
    };
    fields(value, allowed, p, "Request")?;
    if let Some(n) = value.get("n") {
        if n.as_u64() != Some(1) {
            return Err(invalid(p, "Antigravity conversion supports n: 1 only"));
        }
    }
    if let Some(options) = value.get("stream_options") {
        fields(options, &["include_usage"], p, "stream_options")?;
        if options
            .get("include_usage")
            .is_some_and(|v| !v.is_boolean())
        {
            return Err(invalid(p, "include_usage must be a boolean"));
        }
    }
    let mut result = json!({"model":model,"stream":source.stream,"contents":[]});
    let mut generation = json!({"candidateCount":1});
    for (from, to) in [
        ("temperature", "temperature"),
        ("top_p", "topP"),
        ("top_k", "topK"),
        ("max_tokens", "maxOutputTokens"),
        ("max_completion_tokens", "maxOutputTokens"),
    ] {
        if let Some(v) = value.get(from) {
            if generation.get(to).is_some() {
                return Err(invalid(p, "Specify only one output token limit"));
            }
            if !v.is_number() {
                return Err(invalid(p, "Generation parameters must be numbers"));
            }
            generation[to] = v.clone();
        }
    }
    if let Some(stop) = value.get(if p == Protocol::Claude {
        "stop_sequences"
    } else {
        "stop"
    }) {
        generation["stopSequences"] = if stop.is_string() {
            json!([stop])
        } else {
            let stops = array(stop, p)?;
            if stops.iter().any(|s| !s.is_string()) {
                return Err(invalid(p, "Stop sequences must be strings"));
            }
            stop.clone()
        };
    }
    if let Some(metadata) = value.get("metadata") {
        if !metadata.is_object() {
            return Err(invalid(p, "Metadata must be an object"));
        }
    }
    if let Some(thinking) = value.get("thinking") {
        fields(
            thinking,
            &["type", "budget_tokens", "display"],
            p,
            "thinking",
        )?;
        generation["thinkingConfig"] = match thinking["type"].as_str() {
            Some("disabled") => json!({"thinkingBudget":0}),
            Some("adaptive") => json!({"thinkingLevel":"medium","includeThoughts":true}),
            Some("enabled") => {
                let budget = thinking["budget_tokens"]
                    .as_u64()
                    .filter(|n| *n > 0)
                    .ok_or_else(|| {
                        invalid(p, "Enabled thinking requires a positive budget_tokens")
                    })?;
                json!({"thinkingBudget":budget,"includeThoughts":true})
            }
            _ => {
                return Err(invalid(
                    p,
                    "This thinking mode has no exact Antigravity mapping; use native Gemini thinkingConfig",
                ));
            }
        };
    }
    if let Some(config) = value.get("output_config") {
        fields(config, &["effort"], p, "Output config")?;
        if let Some(effort) = config.get("effort") {
            let level = match effort.as_str() {
                Some("low" | "medium" | "high") => effort.as_str().unwrap(),
                Some("xhigh" | "max") => "high",
                _ => return Err(invalid(p, "Unsupported effort")),
            };
            generation["thinkingConfig"] =
                json!({"thinkingLevel":level,"includeThoughts":true});
        }
    }
    if let Some(effort) = value.get("reasoning_effort") {
        generation["thinkingConfig"] = match effort.as_str() {
            Some("none") => json!({"thinkingBudget":0}),
            Some("low" | "medium" | "high" | "minimal") => {
                json!({"thinkingLevel":effort,"includeThoughts":true})
            }
            _ => {
                return Err(invalid(
                    p,
                    "Unsupported reasoning_effort; use native Gemini thinkingConfig",
                ));
            }
        };
    }
    if let Some(format) = value.get("response_format") {
        fields(format, &["type", "json_schema"], p, "response_format")?;
        match format["type"].as_str() {
            Some("text") if format.get("json_schema").is_none() => {}
            Some("json_object") if format.get("json_schema").is_none() => {
                generation["responseMimeType"] = "application/json".into();
            }
            Some("json_schema") => {
                let schema = &format["json_schema"];
                // Gemini always enforces the schema and has no place for its label.
                fields(
                    schema,
                    &["schema", "name", "description", "strict"],
                    p,
                    "json_schema",
                )?;
                if !schema["schema"].is_object() {
                    return Err(invalid(p, "json_schema requires a schema object"));
                }
                generation["responseMimeType"] = "application/json".into();
                generation["responseJsonSchema"] = schema["schema"].clone();
            }
            _ => return Err(invalid(p, "Unsupported response_format")),
        }
    }
    let mut system = Vec::new();
    if let Some(s) = value.get("system") {
        system.extend(text_parts(s, p)?);
    }
    let mut contents: Vec<Value> = Vec::new();
    let mut calls = HashMap::new();
    let mut pending_calls = std::collections::HashSet::new();
    for message in array(&value["messages"], p)? {
        if p == Protocol::Claude {
            fields(message, &["role", "content"], p, "Message")?;
        } else {
            fields(
                message,
                &[
                    "role",
                    "content",
                    "tool_calls",
                    "tool_call_id",
                    "reasoning_content",
                    "extra_content",
                ],
                p,
                "Message",
            )?;
        }
        let role = string(message, "role", p)?;
        if matches!(role, "system" | "developer") && p == Protocol::Openai {
            fields(message, &["role", "content"], p, "System/developer message")?;
            if !contents.is_empty() {
                return Err(invalid(
                    p,
                    "System/developer messages must precede conversation messages for Antigravity conversion",
                ));
            }
            system.extend(text_parts(&message["content"], p)?);
            continue;
        }
        let mut parts = Vec::new();
        if p == Protocol::Claude {
            if !matches!(role, "user" | "assistant") {
                return Err(invalid(p, "Invalid Claude message role"));
            }
            if let Some(text) = message["content"].as_str() {
                parts.push(json!({"text":text}));
            } else {
                for block in array(&message["content"], p)? {
                    match block["type"].as_str() {
                        Some("text") => {
                            fields(
                                block,
                                &["type", "text", "extra_content", "cache_control"],
                                p,
                                "Text block",
                            )?;
                            let mut part = json!({"text":string(block,"text",p)?});
                            restore_extra(&mut part, block.get("extra_content"), p)?;
                            parts.push(part);
                        }
                        Some("thinking") if role == "assistant" => {
                            fields(
                                block,
                                &[
                                    "type",
                                    "thinking",
                                    "signature",
                                    "extra_content",
                                    "cache_control",
                                ],
                                p,
                                "Thinking block",
                            )?;
                            let mut part =
                                json!({"text":string(block,"thinking",p)?,"thought":true});
                            if let Some(sig) = block.get("signature") {
                                if !sig.is_string() {
                                    return Err(invalid(p, "Thinking signature must be a string"));
                                }
                                if sig.as_str() != Some("") {
                                    part["thoughtSignature"] = sig.clone();
                                }
                            }
                            restore_extra(&mut part, block.get("extra_content"), p)?;
                            parts.push(part);
                        }
                        Some("image") if role == "user" => {
                            fields(
                                block,
                                &["type", "source", "cache_control"],
                                p,
                                "Image block",
                            )?;
                            let source = &block["source"];
                            fields(source, &["type", "media_type", "data"], p, "Image source")?;
                            if source["type"].as_str() != Some("base64") {
                                return Err(invalid(
                                    p,
                                    "Antigravity conversion accepts base64 images only",
                                ));
                            }
                            parts.push(inline_image(
                                string(source, "media_type", p)?,
                                string(source, "data", p)?,
                                p,
                            )?);
                        }
                        Some("tool_use") if role == "assistant" => {
                            fields(
                                block,
                                &["type", "id", "name", "input", "cache_control"],
                                p,
                                "Tool call",
                            )?;
                            if !block["input"].is_object() {
                                return Err(invalid(p, "Tool input must be an object"));
                            }
                            let id = string(block, "id", p)?;
                            let name = string(block, "name", p)?;
                            parts.push(call_part(id, name, block["input"].clone(), p)?);
                            register_call(&mut calls, &mut pending_calls, id, name, p)?;
                        }
                        Some("tool_result") if role == "user" => {
                            fields(
                                block,
                                &["type", "tool_use_id", "content", "is_error", "cache_control"],
                                p,
                                "Tool result",
                            )?;
                            let id = string(block, "tool_use_id", p)?;
                            let name = calls.get(id).ok_or_else(|| {
                                invalid(p, "Tool result must match an earlier tool call")
                            })?;
                            if !pending_calls.remove(id) {
                                return Err(invalid(p, "Duplicate tool result"));
                            }
                            if block.get("is_error").is_some_and(|v| !v.is_boolean()) {
                                return Err(invalid(p, "is_error must be a boolean"));
                            }
                            text_parts(&block["content"], p)?;
                            let output = block["content"].clone();
                            let response = if block["is_error"] == true {
                                json!({"error":output})
                            } else {
                                json!({"output":output})
                            };
                            parts.push(result_part(id, name, response, p)?);
                        }
                        _ => {
                            return Err(invalid(
                                p,
                                "This content block cannot be converted without losing information",
                            ));
                        }
                    }
                }
            }
        } else {
            if !matches!(role, "user" | "assistant" | "tool") {
                return Err(invalid(p, "Invalid OpenAI message role"));
            }
            if role == "tool" {
                fields(
                    message,
                    &["role", "tool_call_id", "content"],
                    p,
                    "Tool result",
                )?;
                let id = string(message, "tool_call_id", p)?;
                let name = calls
                    .get(id)
                    .ok_or_else(|| invalid(p, "Tool result must match an earlier tool call"))?;
                if !pending_calls.remove(id) {
                    return Err(invalid(p, "Duplicate tool result"));
                }
                parts.push(result_part(
                    id,
                    name,
                    json!({"output":string(message,"content",p)?}),
                    p,
                )?);
            } else {
                if let Some(reasoning) = message
                    .get("reasoning_content")
                    .filter(|v| !v.is_null() && v.as_str() != Some(""))
                {
                    if role != "assistant" || !reasoning.is_string() {
                        return Err(invalid(p, "Invalid reasoning_content"));
                    }
                    parts.push(json!({"text":reasoning,"thought":true}));
                }
                if !message["content"].is_null() {
                    parts.extend(openai_content(&message["content"], p)?);
                }
                if let Some(tool_calls) = message.get("tool_calls") {
                    if role != "assistant" {
                        return Err(invalid(p, "Only assistant messages may contain tool calls"));
                    }
                    for call in array(tool_calls, p)? {
                        fields(call, &["id", "type", "function"], p, "Tool call")?;
                        fields(
                            &call["function"],
                            &["name", "arguments"],
                            p,
                            "Function call",
                        )?;
                        if call["type"].as_str() != Some("function") {
                            return Err(invalid(p, "Only function tools can be converted"));
                        }
                        let id = string(call, "id", p)?;
                        let name = string(&call["function"], "name", p)?;
                        let args: Value =
                            serde_json::from_str(string(&call["function"], "arguments", p)?)
                                .map_err(|_| invalid(p, "Tool arguments must be valid JSON"))?;
                        if !args.is_object() {
                            return Err(invalid(p, "Tool arguments must be an object"));
                        }
                        parts.push(call_part(id, name, args, p)?);
                        register_call(&mut calls, &mut pending_calls, id, name, p)?;
                    }
                }
                if let Some(extra) = message.get("extra_content") {
                    if role != "assistant" {
                        return Err(invalid(
                            p,
                            "Native history metadata is only supported on assistant messages",
                        ));
                    }
                    fields(extra, &["google"], p, "extra_content")?;
                    fields(&extra["google"], &["parts"], p, "extra_content.google")?;
                    let original = array(&extra["google"]["parts"], p)?;
                    // Compare the visible content before restoring exact part
                    // boundaries/signatures. A client may have shortened or edited
                    // the message since, then what it shows is what counts.
                    let mut visible = openai_message(original, p)
                        .map_err(|_| invalid(p, "Invalid native Gemini history metadata"))?;
                    if let Some(calls) = visible["tool_calls"].as_array_mut() {
                        for (index, call) in calls.iter_mut().enumerate() {
                            call["id"] = message["tool_calls"][index]["id"].clone();
                        }
                    }
                    let same = visible["content"] == message["content"]
                        && visible["tool_calls"] == message["tool_calls"]
                        && visible["reasoning_content"] == message["reasoning_content"]
                        && parts
                            .iter()
                            .filter(|v| v.get("functionCall").is_some())
                            .collect::<Vec<_>>()
                            == original
                                .iter()
                                .filter(|v| v.get("functionCall").is_some())
                                .collect::<Vec<_>>();
                    if same {
                        parts = original.clone();
                    }
                }
            }
        }
        if parts.is_empty() {
            return Err(invalid(
                p,
                "Conversation messages must contain text, images or tool data",
            ));
        }
        if parts.len() > MAX_PARTS {
            return Err(invalid(p, "Too many content parts"));
        }
        // Adjacent tool results belong to one user turn, without changing part order.
        let mapped_role = if role == "assistant" { "model" } else { "user" };
        if let Some(last) = contents
            .last_mut()
            .filter(|last| last["role"] == mapped_role)
        {
            last["parts"].as_array_mut().unwrap().extend(parts);
        } else {
            contents.push(json!({"role":mapped_role,"parts":parts}));
        }
    }
    if contents.is_empty() {
        return Err(invalid(p, "At least one conversation message is required"));
    }
    if !pending_calls.is_empty() {
        return Err(invalid(
            p,
            "Every tool call must have a matching tool result before requesting another response",
        ));
    }
    if contents.iter().any(|content| {
        content["parts"]
            .as_array()
            .is_some_and(|parts| parts.len() > MAX_PARTS)
    }) {
        return Err(invalid(p, "A conversation turn exceeds 4096 content parts"));
    }
    result["contents"] = contents.into();
    if !system.is_empty() {
        result["systemInstruction"] = json!({"parts":system});
    }
    result["generationConfig"] = generation;
    if let Some(tools) = value.get("tools") {
        let mut declarations = Vec::new();
        for tool in array(tools, p)? {
            let function = if p == Protocol::Claude {
                tool
            } else {
                fields(tool, &["type", "function"], p, "Tool")?;
                if tool["type"].as_str() != Some("function") {
                    return Err(invalid(p, "Only function tools can be converted"));
                }
                &tool["function"]
            };
            fields(
                function,
                if p == Protocol::Claude {
                    &["name", "description", "input_schema", "strict", "cache_control"]
                } else {
                    &["name", "description", "parameters"]
                },
                p,
                "Tool declaration",
            )?;
            if p == Protocol::Claude && function.get("strict").is_some_and(|v| !v.is_boolean()) {
                return Err(invalid(p, "Tool strict must be a boolean"));
            }
            let mut declaration = json!({"name":string(function,"name",p)?});
            if let Some(description) = function.get("description") {
                if !description.is_string() {
                    return Err(invalid(p, "Tool description must be a string"));
                }
                declaration["description"] = description.clone();
            }
            let schema = function.get(if p == Protocol::Claude {
                "input_schema"
            } else {
                "parameters"
            });
            if let Some(schema) = schema {
                if !schema.is_object() {
                    return Err(invalid(p, "Tool parameter schema must be an object"));
                }
                declaration["parametersJsonSchema"] = schema.clone();
            }
            declarations.push(declaration);
        }
        if !declarations.is_empty() {
            result["tools"] = json!([{"functionDeclarations":declarations}]);
        }
    }
    if let Some(choice) = value.get("tool_choice") {
        let (mode, name) = if p == Protocol::Claude {
            fields(
                choice,
                &["type", "name"],
                p,
                "tool_choice (parallel policy has no exact mapping)",
            )?;
            match choice["type"].as_str() {
                Some("auto") => ("AUTO", None),
                Some("any") => ("ANY", None),
                Some("none") => ("NONE", None),
                Some("tool") => ("ANY", Some(string(choice, "name", p)?)),
                _ => return Err(invalid(p, "Unsupported tool choice")),
            }
        } else {
            match choice.as_str() {
                Some("auto") => ("AUTO", None),
                Some("required") => ("ANY", None),
                Some("none") => ("NONE", None),
                None => {
                    fields(choice, &["type", "function"], p, "tool_choice")?;
                    fields(&choice["function"], &["name"], p, "tool_choice.function")?;
                    if choice["type"] != "function" {
                        return Err(invalid(p, "Unsupported tool choice"));
                    }
                    ("ANY", Some(string(&choice["function"], "name", p)?))
                }
                _ => return Err(invalid(p, "Unsupported tool choice")),
            }
        };
        let mut config = json!({"mode":mode});
        if let Some(name) = name {
            config["allowedFunctionNames"] = json!([name]);
        }
        result["toolConfig"] = json!({"functionCallingConfig":config});
    }
    Request::parse(Protocol::Gemini, result).map_err(|mut e| {
        e.protocol = p;
        e
    })
}

fn register_call(
    calls: &mut HashMap<String, String>,
    pending: &mut std::collections::HashSet<String>,
    id: &str,
    name: &str,
    p: Protocol,
) -> Result<(), ApiError> {
    if calls.len() >= MAX_PARTS
        || id.is_empty()
        || name.is_empty()
        || calls.insert(id.into(), name.into()).is_some()
    {
        return Err(invalid(
            p,
            "Tool call identifiers must be unique and nonempty; at most 4096 calls are supported",
        ));
    }
    pending.insert(id.into());
    Ok(())
}
fn text_parts(value: &Value, p: Protocol) -> Result<Vec<Value>, ApiError> {
    if let Some(text) = value.as_str() {
        return Ok(vec![json!({"text":text})]);
    }
    let allowed: &[&str] = if p == Protocol::Claude {
        &["type", "text", "cache_control"]
    } else {
        &["type", "text"]
    };
    array(value, p)?
        .iter()
        .map(|block| {
            fields(block, allowed, p, "Text content")?;
            if block["type"] != "text" {
                return Err(invalid(p, "Only text is supported here"));
            }
            Ok(json!({"text":string(block,"text",p)?}))
        })
        .collect()
}
fn openai_content(value: &Value, p: Protocol) -> Result<Vec<Value>, ApiError> {
    if value.is_string() {
        return text_parts(value, p);
    }
    array(value,p)?.iter().map(|block| {
        match block["type"].as_str() {
            Some("text") => {
                fields(block,&["type","text"],p,"Text content")?;
                Ok(json!({"text":string(block,"text",p)?}))
            }
            Some("image_url") => {
                fields(block,&["type","image_url"],p,"Image content")?;
                fields(&block["image_url"],&["url","detail"],p,"Image URL")?;
                if block["image_url"].get("detail").is_some_and(|v| v != "auto") {
                    return Err(invalid(p,"Image detail has no exact Antigravity mapping"));
                }
                let data=string(&block["image_url"],"url",p)?;
                let (mime,encoded)=data.strip_prefix("data:").and_then(|v| v.split_once(";base64,"))
                    .ok_or_else(|| invalid(p,"Use a base64 data URL; remote image URLs are not fetched by the gateway"))?;
                inline_image(mime,encoded,p)
            }
            _ => Err(invalid(p,"Unsupported OpenAI content type for Antigravity")),
        }
    }).collect()
}
fn inline_image(mime: &str, data: &str, p: Protocol) -> Result<Value, ApiError> {
    if !matches!(
        mime,
        "image/png" | "image/jpeg" | "image/webp" | "image/gif"
    ) || data.is_empty()
    {
        return Err(invalid(p, "Unsupported base64 image type"));
    }
    let mut decoder = base64::read::DecoderReader::new(
        data.as_bytes(),
        &base64::engine::general_purpose::STANDARD,
    );
    std::io::copy(&mut decoder, &mut std::io::sink())
        .map_err(|_| invalid(p, "Invalid base64 image data"))?;
    Ok(json!({"inlineData":{"mimeType":mime,"data":data}}))
}

// Opaque tool IDs carry the provider's signature unchanged through clients that
// retain only standard tool fields. No signature is generated or bypassed.
fn call_id(part: &Value, p: Protocol) -> Result<String, ApiError> {
    let mut metadata = json!({"name":part["functionCall"]["name"]});
    if let Some(id) = part["functionCall"].get("id") {
        metadata["id"] = id.clone();
    }
    if let Some(signature) = part.get("thoughtSignature") {
        metadata["thoughtSignature"] = signature.clone();
    }
    if let Some(thought) = part.get("thought") {
        metadata["thought"] = thought.clone();
    }
    // A nonce distinguishes equal-name/equal-arguments calls with no upstream ID.
    metadata["nonce"] = crate::config::random_id(8)
        .map_err(|_| upstream(p, "Cannot create tool identifier"))?
        .into();
    let id = format!(
        "{CALL_PREFIX}{}",
        URL_SAFE_NO_PAD.encode(metadata.to_string())
    );
    if id.len() > MAX_CALL_ID {
        return Err(ApiError::response_limit(p));
    }
    Ok(id)
}
fn call_metadata(id: &str, p: Protocol) -> Result<Option<Value>, ApiError> {
    let Some(encoded) = id.strip_prefix(CALL_PREFIX) else {
        return Ok(None);
    };
    if id.len() > MAX_CALL_ID {
        return Err(invalid(p, "Tool identifier exceeds the conversion limit"));
    }
    let bytes = URL_SAFE_NO_PAD
        .decode(encoded)
        .map_err(|_| invalid(p, "Invalid Antigravity tool identifier"))?;
    let metadata: Value = serde_json::from_slice(&bytes)
        .map_err(|_| invalid(p, "Invalid Antigravity tool identifier"))?;
    fields(
        &metadata,
        &["name", "id", "thoughtSignature", "thought", "nonce"],
        p,
        "Tool identifier",
    )?;
    string(&metadata, "name", p)?;
    if metadata.get("id").is_some_and(|v| !v.is_string())
        || metadata.get("thought").is_some_and(|v| v != false)
        || metadata
            .get("thoughtSignature")
            .is_some_and(|v| !v.is_string())
    {
        return Err(invalid(p, "Invalid Antigravity tool identifier metadata"));
    }
    Ok(Some(metadata))
}
/// What tells an ID made by `call_id` apart from all others.
fn call_nonce(id: &str) -> Option<String> {
    let nonce = call_metadata(id, Protocol::Openai).ok()??["nonce"].as_str()?.to_owned();
    (!nonce.is_empty() && nonce.len() <= 32).then_some(nonce)
}
pub(crate) fn signed_tool_id(id: &str) -> bool {
    call_metadata(id, Protocol::Openai)
        .ok()
        .flatten()
        .is_some_and(|metadata| {
            metadata["thoughtSignature"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
        })
}
fn call_part(id: &str, name: &str, args: Value, p: Protocol) -> Result<Value, ApiError> {
    let mut part = json!({"functionCall":{"name":name,"args":args}});
    if let Some(metadata) = call_metadata(id, p)? {
        if metadata["name"] != name {
            return Err(invalid(
                p,
                "Tool identifier does not match the function name",
            ));
        }
        if let Some(id) = metadata.get("id") {
            part["functionCall"]["id"] = id.clone();
        }
        if let Some(signature) = metadata.get("thoughtSignature") {
            part["thoughtSignature"] = signature.clone();
        }
        if let Some(thought) = metadata.get("thought") {
            part["thought"] = thought.clone();
        }
    }
    Ok(part)
}
fn result_part(id: &str, name: &str, response: Value, p: Protocol) -> Result<Value, ApiError> {
    let mut part = json!({"functionResponse":{"name":name,"response":response}});
    if let Some(metadata) = call_metadata(id, p)? {
        if let Some(id) = metadata.get("id") {
            part["functionResponse"]["id"] = id.clone();
        }
    }
    Ok(part)
}
fn restore_extra(part: &mut Value, extra: Option<&Value>, p: Protocol) -> Result<(), ApiError> {
    if let Some(extra) = extra {
        fields(extra, &["google"], p, "extra_content")?;
        fields(
            &extra["google"],
            &["thoughtSignature", "signatureOnly", "thought"],
            p,
            "extra_content.google",
        )?;
        if let Some(sig) = extra["google"].get("thoughtSignature") {
            if !sig.is_string() {
                return Err(invalid(p, "Invalid thoughtSignature"));
            }
            part["thoughtSignature"] = sig.clone();
        }
        if let Some(only) = extra["google"].get("signatureOnly") {
            if only != true || part["text"] != "" || !part["thoughtSignature"].is_string() {
                return Err(invalid(p, "Invalid signature-only content part"));
            }
            part.as_object_mut().unwrap().remove("text");
        }
        if let Some(thought) = extra["google"].get("thought") {
            if thought != false {
                return Err(invalid(p, "Invalid text thought marker"));
            }
            part["thought"] = thought.clone();
        }
    }
    Ok(())
}

fn validate_part(part: &Value, p: Protocol) -> Result<(), ApiError> {
    let valid = part.as_object().is_some_and(|m| {
        m.keys().all(|k| {
            matches!(
                k.as_str(),
                "text" | "thought" | "thoughtSignature" | "functionCall"
            )
        })
    }) && ((part["text"].is_string() ^ part["functionCall"].is_object())
        || (part.get("text").is_none()
            && part.get("functionCall").is_none()
            && part["thoughtSignature"].is_string()))
        && part.get("thought").is_none_or(Value::is_boolean)
        && part.get("thoughtSignature").is_none_or(Value::is_string);
    if !valid {
        return Err(upstream(
            p,
            "Upstream returned a content part that cannot be converted without loss; use the native Gemini endpoint",
        ));
    }
    if let Some(call) = part.get("functionCall") {
        if !call.as_object().is_some_and(|m| {
            m.keys()
                .all(|k| matches!(k.as_str(), "name" | "args" | "id"))
        }) || call["name"].as_str().is_none_or(str::is_empty)
            || !call["args"].is_object()
            || call.get("id").is_some_and(|v| !v.is_string())
            || part["thought"] == true
        {
            return Err(upstream(p, "Upstream returned an invalid function call"));
        }
    }
    Ok(())
}
fn openai_message(parts: &[Value], p: Protocol) -> Result<Value, ApiError> {
    let mut text = String::new();
    let mut reasoning = String::new();
    let mut calls = Vec::new();
    for part in parts {
        validate_part(part, p)?;
        if let Some(content) = part["text"].as_str() {
            if part["thought"] == true {
                reasoning.push_str(content);
            } else {
                text.push_str(content);
            }
        } else if part.get("functionCall").is_some() {
            calls.push(json!({"id":call_id(part,p)?,"type":"function","function":{"name":part["functionCall"]["name"],"arguments":part["functionCall"]["args"].to_string()}}));
        }
    }
    let mut message = json!({"role":"assistant","content":if text.is_empty() { Value::Null } else { text.into() }});
    if !reasoning.is_empty() {
        message["reasoning_content"] = reasoning.into();
    }
    if !calls.is_empty() {
        message["tool_calls"] = calls.into();
    }
    Ok(message)
}

fn candidate<'a>(value: &'a Value, p: Protocol) -> Result<&'a Value, ApiError> {
    let candidates = value["candidates"]
        .as_array()
        .filter(|a| a.len() == 1)
        .ok_or_else(|| upstream(p, "Antigravity conversion requires exactly one candidate"))?;
    let candidate = &candidates[0];
    if candidate
        .get("index")
        .is_some_and(|n| n.as_u64() != Some(0))
    {
        return Err(upstream(p, "Unexpected Antigravity candidate index"));
    }
    if candidate
        .get("finishReason")
        .and_then(Value::as_str)
        .is_some_and(|reason| {
            !matches!(reason, "STOP" | "MAX_TOKENS" | "FINISH_REASON_UNSPECIFIED")
        })
    {
        // A damaged call or an unnamed reason is no fault of the request, and
        // another attempt can succeed.
        if matches!(
            candidate["finishReason"].as_str(),
            Some("MALFORMED_FUNCTION_CALL" | "UNEXPECTED_TOOL_CALL" | "OTHER")
        ) {
            return Err(upstream(p, "Antigravity ended the response without a usable answer"));
        }
        return Err(ApiError::new(
            p,
            400,
            "invalid_request_error",
            "Antigravity stopped the response for safety or an unsupported finish reason",
        ));
    }
    Ok(candidate)
}
fn token_usage(value: &Value) -> Value {
    let usage = &value["usageMetadata"];
    let input = usage["promptTokenCount"].as_u64().unwrap_or(0);
    let thoughts = usage["thoughtsTokenCount"].as_u64().unwrap_or(0);
    let output = usage["candidatesTokenCount"]
        .as_u64()
        .unwrap_or(0)
        .saturating_add(thoughts);
    let mut result = json!({"prompt_tokens":input,"completion_tokens":output,"total_tokens":input.saturating_add(output),"completion_tokens_details":{"reasoning_tokens":thoughts}});
    if let Some(cached) = usage["cachedContentTokenCount"].as_u64() {
        result["prompt_tokens_details"] = json!({"cached_tokens":cached});
    }
    result
}
fn claude_usage(usage: &Value, output_tokens: Value) -> Value {
    let input = usage["prompt_tokens"].as_u64().unwrap_or(0);
    let mut result = json!({"input_tokens":input,"output_tokens":output_tokens});
    if let Some(cached) = usage
        .pointer("/prompt_tokens_details/cached_tokens")
        .and_then(Value::as_u64)
    {
        if cached <= input {
            result["input_tokens"] = (input - cached).into();
            result["cache_read_input_tokens"] = cached.into();
        }
    }
    result
}

pub(crate) struct Bridge {
    protocol: Protocol,
    model: String,
    id: String,
    created: u64,
    started: bool,
    index: usize,
    tool_index: usize,
    has_tools: bool,
    include_usage: bool,
    active_block: Option<&'static str>,
}

pub(crate) enum Output {
    Chat(chat::Bridge),
    Messages(claude::Bridge, Protocol),
    Antigravity(Bridge),
    Chatgpt(crate::chatgpt_bridge::Bridge),
    ClaudeViaResponses(crate::chatgpt_bridge::Bridge, chat::Bridge),
    Responses(responses::Bridge),
}
impl Output {
    pub(crate) fn new(request: &Request, upstream: Protocol, id: &str) -> Option<Self> {
        if request.protocol == upstream {
            return None;
        }
        Some(if upstream == Protocol::Claude {
            Self::Messages(claude::Bridge::new(request, id), request.protocol)
        } else if upstream == Protocol::Openai {
            Self::Chat(chat::Bridge::new(request, id))
        } else if request.protocol == Protocol::Responses && upstream == Protocol::Gemini {
            Self::Responses(responses::Bridge::new(request, id))
        } else if upstream == Protocol::Responses && request.protocol == Protocol::Claude {
            Self::ClaudeViaResponses(
                crate::chatgpt_bridge::Bridge::new(request, id),
                chat::Bridge::new(request, id),
            )
        } else if upstream == Protocol::Responses {
            Self::Chatgpt(crate::chatgpt_bridge::Bridge::new(request, id))
        } else {
            Self::Antigravity(Bridge::new(request, id))
        })
    }
    pub(crate) fn response(&self, value: &Value) -> Result<Value, ApiError> {
        let filled = self.filled(value);
        let value = filled.as_ref().unwrap_or(value);
        match self {
            Self::Messages(b, p) => b.response(value).map_err(|mut e| {
                e.protocol = *p;
                e
            }),
            Self::Chat(bridge) => bridge.response(value),
            Self::Antigravity(bridge) => bridge.response(value),
            Self::ClaudeViaResponses(first, second) => first
                .response(value)
                .and_then(|v| second.response(&v))
                .map_err(|mut e| {
                    e.protocol = Protocol::Claude;
                    e
                }),
            Self::Chatgpt(bridge) => bridge.response(value),
            Self::Responses(bridge) => bridge.response(value),
        }
    }
    #[cfg(test)]
    pub(crate) fn event(&mut self, event: &Event) -> Result<Bytes, ApiError> {
        self.event_chunks(event).map(|chunks| Bytes::from(chunks.concat()))
    }
    /// Gemini leaves out the arguments of a call without any.
    fn filled(&self, value: &Value) -> Option<Value> {
        let bare = |part: &Value| part["functionCall"].is_object() && part["functionCall"]["args"].is_null();
        let parts = value.pointer("/candidates/0/content/parts")?.as_array()?;
        if !matches!(self, Self::Antigravity(_) | Self::Responses(_)) || !parts.iter().any(bare) {
            return None;
        }
        let mut value = value.clone();
        for part in value.pointer_mut("/candidates/0/content/parts")?.as_array_mut()? {
            if bare(part) {
                part["functionCall"]["args"] = json!({});
            }
        }
        Some(value)
    }
    pub(crate) fn event_chunks(&mut self, event: &Event) -> Result<Vec<Bytes>, ApiError> {
        let filled = event.value.as_ref().and_then(|v| self.filled(v)).map(|value| Event {
            raw: event.raw.clone(),
            value: Some(value),
            ..*event
        });
        let event = filled.as_ref().unwrap_or(event);
        let single = |res: Result<Bytes, ApiError>| {
            res.map(|b| if b.is_empty() { Vec::new() } else { vec![b] })
        };
        match self {
            Self::Messages(b, p) => b.event(event).map_err(|mut e| {
                e.protocol = *p;
                e
            }),
            Self::Chat(bridge) => bridge.event(event),
            Self::Antigravity(bridge) => single(bridge.event(event)),
            Self::ClaudeViaResponses(first, second) => first
                .event(event)
                .and_then(|v| second.chat_frames(&v))
                .map_err(|mut e| {
                    e.protocol = Protocol::Claude;
                    e
                }),
            Self::Chatgpt(bridge) => single(bridge.event(event)),
            Self::Responses(bridge) => bridge.event(event),
        }
    }
}
impl Bridge {
    pub(crate) fn new(request: &Request, id: &str) -> Self {
        Self {
            protocol: request.protocol,
            model: request.model.clone(),
            id: format!("ar_{id}"),
            created: crate::oauth::unix_time(),
            started: false,
            index: 0,
            tool_index: 0,
            has_tools: false,
            include_usage: request.payload.pointer("/stream_options/include_usage")
                == Some(&Value::Bool(true)),
            active_block: None,
        }
    }
    pub(crate) fn response(&self, value: &Value) -> Result<Value, ApiError> {
        let c = candidate(value, self.protocol)?;
        if !matches!(c["finishReason"].as_str(), Some("STOP" | "MAX_TOKENS")) {
            return Err(upstream(
                self.protocol,
                "Antigravity response is missing its finish reason",
            ));
        }
        let parts = c
            .pointer("/content/parts")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        if parts.len() > MAX_PARTS {
            return Err(upstream(self.protocol, "Too many upstream content parts"));
        }
        let usage = token_usage(value);
        let has_tools = parts.iter().any(|p| p.get("functionCall").is_some());
        let stop = if c["finishReason"] == "MAX_TOKENS" {
            "length"
        } else if has_tools {
            "tool_calls"
        } else {
            "stop"
        };
        let response = if self.protocol == Protocol::Openai {
            let mut message = openai_message(parts, self.protocol)?;
            message["extra_content"] = json!({"google":{"parts":parts}});
            // Keep the same opaque IDs in visible fields and native history metadata.
            json!({"id":self.id,"object":"chat.completion","created":self.created,"model":self.model,"choices":[{"index":0,"message":message,"finish_reason":stop}],"usage":usage})
        } else {
            let content = parts
                .iter()
                .map(|p| self.claude_block(p))
                .collect::<Result<Vec<_>, _>>()?;
            json!({"id":self.id,"type":"message","role":"assistant","model":self.model,"content":content,"stop_reason":if stop=="length" {"max_tokens"} else if has_tools {"tool_use"} else {"end_turn"},"stop_sequence":null,"usage":claude_usage(&usage, usage["completion_tokens"].clone())})
        };
        if crate::gateway::json_size(&response, 16 * 1024 * 1024).is_none() {
            return Err(ApiError::response_limit(self.protocol));
        }
        Ok(response)
    }
    fn claude_block(&self, part: &Value) -> Result<Value, ApiError> {
        validate_part(part, self.protocol)?;
        if part["functionCall"].is_object() {
            Ok(
                json!({"type":"tool_use","id":call_id(part,self.protocol)?,"name":part["functionCall"]["name"],"input":part["functionCall"]["args"]}),
            )
        } else if part["thought"] == true {
            let mut block = json!({"type":"thinking","thinking":part["text"].as_str().unwrap_or(""),"signature":part["thoughtSignature"].as_str().unwrap_or("")});
            if part.get("text").is_none() {
                block["extra_content"] = json!({"google":{"signatureOnly":true}});
            }
            Ok(block)
        } else {
            let mut block = json!({"type":"text","text":part["text"].as_str().unwrap_or("")});
            if let Some(signature) = part.get("thoughtSignature") {
                block["extra_content"] = json!({"google":{"thoughtSignature":signature}});
            }
            if let Some(thought) = part.get("thought") {
                block["extra_content"]["google"]["thought"] = thought.clone();
            }
            if part.get("text").is_none() {
                block["extra_content"]["google"]["signatureOnly"] = true.into();
            }
            Ok(block)
        }
    }
    fn chunk(&self, delta: Value, finish: Value) -> Value {
        json!({"id":self.id,"object":"chat.completion.chunk","created":self.created,"model":self.model,"choices":[{"index":0,"delta":delta,"finish_reason":finish}]})
    }
    fn close_block(&mut self, output: &mut String) {
        if self.active_block.take().is_some() {
            append(
                output,
                Some("content_block_stop"),
                json!({"type":"content_block_stop","index":self.index}),
            );
            self.index += 1;
        }
    }
    pub(crate) fn event(&mut self, event: &Event) -> Result<Bytes, ApiError> {
        let Some(value) = event
            .value
            .as_ref()
            .filter(|v| v.get("candidates").is_some())
        else {
            return Ok(Bytes::new());
        };
        let c = candidate(value, self.protocol)?;
        let parts = c
            .pointer("/content/parts")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        if parts.len() > MAX_PARTS || self.index.saturating_add(parts.len()) > 1_000_000 {
            return Err(upstream(self.protocol, "Too many streamed content parts"));
        }
        for part in parts {
            validate_part(part, self.protocol)?;
        }
        let mut output = String::new();
        let usage = token_usage(value);
        if !self.started {
            self.started = true;
            if self.protocol == Protocol::Claude {
                append(
                    &mut output,
                    Some("message_start"),
                    json!({"type":"message_start","message":{"id":self.id,"type":"message","role":"assistant","model":self.model,"content":[],"stop_reason":null,"stop_sequence":null,"usage":claude_usage(&usage, json!(0))}}),
                );
            } else {
                append(
                    &mut output,
                    None,
                    self.chunk(json!({"role":"assistant","content":""}), Value::Null),
                );
            }
        }
        for part in parts {
            self.has_tools |= part.get("functionCall").is_some();
            if self.protocol == Protocol::Claude {
                let block = self.claude_block(part)?;
                let kind = match block["type"].as_str().unwrap() {
                    "tool_use" => "tool_use",
                    "thinking" => "thinking",
                    _ => "text",
                };
                // Coalesce only unsigned text deltas. Signed parts and function
                // calls retain their own boundaries and exact signatures.
                let coalesce = kind == "text"
                    && part.get("thoughtSignature").is_none()
                    && part.get("thought").is_none();
                if self.active_block != Some(kind) || !coalesce {
                    self.close_block(&mut output);
                }
                let (start, delta, signature) = match block["type"].as_str().unwrap() {
                    "tool_use" => (
                        json!({"type":"tool_use","id":block["id"],"name":block["name"],"input":{}}),
                        json!({"type":"input_json_delta","partial_json":block["input"].to_string()}),
                        None,
                    ),
                    "thinking" => {
                        let mut start = json!({"type":"thinking","thinking":"","signature":""});
                        if let Some(extra) = block.get("extra_content") {
                            start["extra_content"] = extra.clone();
                        }
                        (
                            start,
                            json!({"type":"thinking_delta","thinking":block["thinking"]}),
                            Some(block["signature"].clone()),
                        )
                    }
                    _ => {
                        let mut start = json!({"type":"text","text":""});
                        if let Some(extra) = block.get("extra_content") {
                            start["extra_content"] = extra.clone();
                        }
                        (
                            start,
                            json!({"type":"text_delta","text":block["text"]}),
                            None,
                        )
                    }
                };
                if self.active_block.is_none() {
                    append(
                        &mut output,
                        Some("content_block_start"),
                        json!({"type":"content_block_start","index":self.index,"content_block":start}),
                    );
                    self.active_block = Some(kind);
                }
                append(
                    &mut output,
                    Some("content_block_delta"),
                    json!({"type":"content_block_delta","index":self.index,"delta":delta}),
                );
                if let Some(signature) =
                    signature.filter(|s| s.as_str().is_some_and(|s| !s.is_empty()))
                {
                    append(
                        &mut output,
                        Some("content_block_delta"),
                        json!({"type":"content_block_delta","index":self.index,"delta":{"type":"signature_delta","signature":signature}}),
                    );
                }
                if !coalesce {
                    self.close_block(&mut output);
                }
            } else {
                let mut message = openai_message(std::slice::from_ref(part), self.protocol)?;
                message.as_object_mut().unwrap().remove("role");
                if part.get("functionCall").is_some() {
                    message["tool_calls"][0]["index"] = self.tool_index.into();
                    self.tool_index += 1;
                }
                message["extra_content"] = json!({"google":{"parts":[part]}});
                append(&mut output, None, self.chunk(message, Value::Null));
                self.index += 1;
            }
        }
        if event.terminal {
            let length = c["finishReason"] == "MAX_TOKENS";
            if self.protocol == Protocol::Claude {
                self.close_block(&mut output);
                append(
                    &mut output,
                    Some("message_delta"),
                    json!({"type":"message_delta","delta":{"stop_reason":if length {"max_tokens"} else if self.has_tools {"tool_use"} else {"end_turn"},"stop_sequence":null},"usage":claude_usage(&usage, usage["completion_tokens"].clone())}),
                );
                append(
                    &mut output,
                    Some("message_stop"),
                    json!({"type":"message_stop"}),
                );
            } else {
                append(
                    &mut output,
                    None,
                    self.chunk(
                        json!({}),
                        json!(if length {
                            "length"
                        } else if self.has_tools {
                            "tool_calls"
                        } else {
                            "stop"
                        }),
                    ),
                );
                if self.include_usage {
                    append(
                        &mut output,
                        None,
                        json!({"id":self.id,"object":"chat.completion.chunk","created":self.created,"model":self.model,"choices":[],"usage":usage}),
                    );
                }
                output.push_str("data: [DONE]\n\n");
            }
        }
        if output.len() > 2 * 1024 * 1024 {
            return Err(ApiError::response_limit(self.protocol));
        }
        Ok(Bytes::from(output))
    }
}
// A completion can repeat the same text in several distinct events. Bound
// each encoded event independently, keeping the adapter's total payload limit.
const MAX_FRAME_BYTES: usize = 2 * 1024 * 1024;
fn push_frame(
    frames: &mut Vec<Bytes>,
    event: &str,
    payload: &Value,
    protocol: Protocol,
) -> Result<(), ApiError> {
    struct BoundedVec {
        buf: Vec<u8>,
        limit: usize,
    }
    impl std::io::Write for BoundedVec {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            if self.buf.len().saturating_add(data.len()) > self.limit {
                return Err(std::io::Error::from(std::io::ErrorKind::FileTooLarge));
            }
            self.buf.extend_from_slice(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut writer = BoundedVec {
        buf: Vec::with_capacity(event.len() + 144),
        limit: MAX_FRAME_BYTES,
    };
    writer.buf.extend_from_slice(b"event: ");
    writer.buf.extend_from_slice(event.as_bytes());
    writer.buf.push(b'\n');
    writer.buf.extend_from_slice(b"data: ");
    serde_json::to_writer(&mut writer, payload)
        .map_err(|_| ApiError::response_limit(protocol))?;
    if writer.buf.len().saturating_add(2) > MAX_FRAME_BYTES {
        return Err(ApiError::response_limit(protocol));
    }
    writer.buf.extend_from_slice(b"\n\n");
    frames.push(Bytes::from(writer.buf));
    Ok(())
}
fn append(output: &mut String, event: Option<&str>, value: Value) {
    if let Some(event) = event {
        output.push_str("event: ");
        output.push_str(event);
        output.push('\n');
    }
    output.push_str("data: ");
    output.push_str(&value.to_string());
    output.push_str("\n\n");
}

#[cfg(test)]
#[path = "bridge_checks.rs"]
mod checks;
