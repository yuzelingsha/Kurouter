//! What a client adds without meaning to change the answer. Clients serialize
//! unset options as null and send hints for one service to every other. Only
//! converted requests come here, native routes forward everything.
use super::{chat, claude, via_responses};
use crate::{Protocol, Provider, protocol::Request};
use serde_json::{Map, Value, json};

/// Accounting, caching and best effort hints. No answer depends on them.
const HINTS: &[&str] = &[
    "user",
    "metadata",
    "service_tier",
    "safety_identifier",
    "prompt_cache_key",
    "prompt_cache_retention",
];

const HOSTED: &[&str] =
    &["web_search_call", "file_search_call", "code_interpreter_call", "image_generation_call"];

pub(super) fn request(source: &Request, provider: &Provider) -> Request {
    let p = source.protocol;
    let mut value = source.payload.clone();
    if let Some(map) = value.as_object_mut() {
        options(p, map);
        // The gateway adds this itself, so it can only be read by its own kind.
        let history = if claude::accepts(p, provider) {
            ""
        } else if via_responses(p, provider) || provider.protocol == Protocol::Responses {
            "openai"
        } else if chat::accepts(p, provider) {
            ""
        } else {
            "google"
        };
        let rows = if p == Protocol::Responses { "input" } else { "messages" };
        for row in map.get_mut(rows).and_then(Value::as_array_mut).into_iter().flatten() {
            message(p, row, history);
            if history != "google" {
                foreign(p, row);
            }
            // How closely to look at an image, where it cannot be told.
            if history != "openai" {
                for part in row.get_mut("content").and_then(Value::as_array_mut).into_iter().flatten() {
                    drop_keys(part, &["detail"]);
                    part.get_mut("image_url").map(|v| drop_keys(v, &["detail"]));
                }
            }
        }
        // What an upstream looked up by itself. Its answer follows as text.
        if let Some(input) = map.get_mut("input").and_then(Value::as_array_mut) {
            input.retain(|row| !row["type"].as_str().is_some_and(|t| HOSTED.contains(&t)));
        }
        // How wordy an answer is, which only Responses upstreams can be told.
        if history != "openai" {
            map.remove("verbosity");
            if let Some(text) = map.get_mut("text") {
                drop_keys(text, &["verbosity"]);
            }
        }
        for tool in map.get_mut("tools").and_then(Value::as_array_mut).into_iter().flatten() {
            unset(tool);
            if let Some(function) = tool.get_mut("function") {
                unset(function);
                if history == "google" && function.get("strict").is_some_and(|v| v == false) {
                    drop_keys(function, &["strict"]);
                }
            }
            if p == Protocol::Openai {
                drop_keys(tool, &["cache_control"]);
            }
        }
    }
    Request { payload: value, model: source.model.clone(), ..*source }
}

fn options(p: Protocol, map: &mut Map<String, Value>) {
    map.retain(|_, v| !v.is_null());
    for key in ["stream_options", "reasoning", "text", "response_format", "tool_choice", "output_config"] {
        if let Some(v) = map.get_mut(key) {
            unset(v);
        }
    }
    if let Some(v) = map.get_mut("tool_choice")
        && v.get("disable_parallel_tool_use").is_some_and(|v| v == false)
    {
        drop_keys(v, &["disable_parallel_tool_use"]);
    }
    let mut without = |key: &str, same: &dyn Fn(&Value) -> bool| {
        if map.get(key).is_some_and(same) {
            map.remove(key);
        }
    };
    let empty = |v: &Value| {
        v.as_array().is_some_and(Vec::is_empty) || v.as_object().is_some_and(Map::is_empty)
    };
    without("tools", &empty);
    match p {
        Protocol::Openai => {
            for key in HINTS.iter().chain(&["store", "seed", "prediction"]) {
                without(key, &|_| true);
            }
            for key in ["frequency_penalty", "presence_penalty"] {
                without(key, &|v| v.as_f64() == Some(0.0));
            }
            for key in ["stop", "functions", "logit_bias"] {
                without(key, &empty);
            }
            without("logprobs", &|v| v == false);
            without("top_logprobs", &|v| v == 0);
            without("n", &|v| v == 1);
            without("modalities", &|v| *v == json!(["text"]));
            without("response_format", &|v| *v == json!({"type":"text"}));
        }
        Protocol::Claude => {
            without("service_tier", &|_| true);
            // Only shortens long histories, which the client still sends whole.
            without("context_management", &|_| true);
            for key in ["mcp_servers", "stop_sequences"] {
                without(key, &empty);
            }
        }
        Protocol::Responses => {
            for key in HINTS.iter().chain(&["client_metadata", "stream_options"]) {
                without(key, &|_| true);
            }
            without("background", &|v| v == false);
            without("truncation", &|v| v == "disabled");
            without("top_logprobs", &|v| v == 0);
        }
        Protocol::Gemini => {}
    }
    if p != Protocol::Claude {
        // Every service calls tools in parallel unless told otherwise.
        without("parallel_tool_calls", &|v| v == true);
        if !map.contains_key("tools") {
            map.remove("parallel_tool_calls");
            if map.get("tool_choice").is_some_and(|v| v == "auto" || v == "none") {
                map.remove("tool_choice");
            }
        }
    }
    if let Some(v) = map.get_mut("stream_options") {
        drop_keys(v, &["include_obfuscation"]);
    }
}

fn message(p: Protocol, row: &mut Value, history: &str) {
    unset(row);
    for part in row.get_mut("content").and_then(Value::as_array_mut).into_iter().flatten() {
        unset(part);
        if p == Protocol::Openai {
            drop_keys(part, &["cache_control"]);
        }
    }
    if p == Protocol::Claude
        && let Some(parts) = row.get_mut("content").and_then(Value::as_array_mut)
    {
        // Only Claude itself can read these.
        parts.retain(|part| part["type"] != "redacted_thinking");
        for part in parts {
            if part.get("signature").is_some_and(|v| v == "") {
                drop_keys(part, &["signature"]);
            }
        }
    }
    if p == Protocol::Responses {
        no_arguments(row);
        drop_keys(row, &["phase", "namespace"]);
        for part in row.get_mut("content").and_then(Value::as_array_mut).into_iter().flatten() {
            drop_keys(part, &["annotations", "logprobs"]);
        }
        let own = |v: &Value| v.as_str().is_some_and(|s| s.starts_with(super::responses::CONTEXT));
        if row["type"] == "reasoning" {
            if row.get("encrypted_content").is_some_and(|v| !own(v)) {
                drop_keys(row, &["encrypted_content"]);
            }
            drop_keys(row, &["content"]);
        }
    }
    if p != Protocol::Openai {
        return;
    }
    drop_keys(row, &["name", "annotations", "cache_control"]);
    for call in row.get_mut("tool_calls").and_then(Value::as_array_mut).into_iter().flatten() {
        if let Some(function) = call.get_mut("function") {
            no_arguments(function);
        }
    }
    for call in row.get_mut("tool_calls").and_then(Value::as_array_mut).into_iter().flatten() {
        unset(call);
        drop_keys(call, &["index"]);
    }
    if row["tool_calls"].as_array().is_some_and(Vec::is_empty) {
        drop_keys(row, &["tool_calls"]);
    }
    if row.get("extra_content").is_some_and(|v| v.get(history).is_none()) {
        drop_keys(row, &["extra_content"]);
    }
}

/// A conversation can move to another upstream at any time. What the one before
/// added for itself means nothing to the next, which would refuse the whole
/// conversation from then on. The visible text and calls stay.
fn foreign(p: Protocol, row: &mut Value) {
    match p {
        Protocol::Openai => {
            short(row, "tool_call_id");
            for call in row.get_mut("tool_calls").and_then(Value::as_array_mut).into_iter().flatten() {
                short(call, "id");
            }
        }
        Protocol::Claude => {
            for part in row.get_mut("content").and_then(Value::as_array_mut).into_iter().flatten() {
                drop_keys(part, &["signature", "extra_content"]);
                short(part, "id");
                short(part, "tool_use_id");
            }
        }
        Protocol::Responses => {
            drop_keys(row, &["extra_content", "encrypted_content"]);
            short(row, "call_id");
        }
        Protocol::Gemini => {}
    }
}

fn no_arguments(call: &mut Value) {
    if call.get("arguments").is_some_and(|v| v == "") {
        call["arguments"] = "{}".into();
    }
}

/// Services limit call IDs to as little as 40 characters. Those made for Gemini
/// carry a signature and are far longer.
fn short(value: &mut Value, key: &str) {
    if let Some(id) = value.get_mut(key)
        && let Some(nonce) = id.as_str().and_then(super::call_nonce)
    {
        *id = format!("call_{nonce}").into();
    }
}

fn unset(value: &mut Value) {
    if let Some(map) = value.as_object_mut() {
        map.retain(|_, v| !v.is_null());
    }
}

fn drop_keys(value: &mut Value, keys: &[&str]) {
    if let Some(map) = value.as_object_mut() {
        map.retain(|k, _| !keys.contains(&k.as_str()));
    }
}
