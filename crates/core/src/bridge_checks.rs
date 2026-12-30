//! Conversion contracts use fake data only; no provider calls.
use super::*;

fn provider() -> Provider {
    Provider {
        id: "official".into(),
        name: "Fake account".into(),
        protocol: Protocol::Gemini,
        protocols: Vec::new(),
        base_url: crate::oauth::ANTIGRAVITY_BASE.into(),
        api_key: String::new(),
        enabled: true,
        bearer_auth: true,
        oauth_account: Some("fake-account".into()),
    }
}
fn parsed(p: Protocol, value: Value) -> Request {
    Request::parse(p, value).ok().expect("valid fixture")
}
fn native(parts: Value) -> Value {
    json!({"candidates":[{"index":0,"content":{"role":"model","parts":parts},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":12,"candidatesTokenCount":7,"thoughtsTokenCount":3}})
}
fn parts() -> Value {
    json!([
        {"text":"Plan","thought":true,"thoughtSignature":"fake-thinking-signature"},
        {"functionCall":{"id":"native-call","name":"lookup","args":{"key":"value"}},"thoughtSignature":"fake-call-signature","thought":false},
        {"text":"Ready","thoughtSignature":"fake-text-signature","thought":false}
    ])
}
fn initial(p: Protocol, stream: bool) -> Request {
    let mut value = json!({"model":"public-name","messages":[{"role":"user","content":"hello"}],"stream":stream});
    if p == Protocol::Claude {
        value["max_tokens"] = 1024.into();
    }
    parsed(p, value)
}

#[test]
fn claude_tools_thinking_and_signed_text_round_trip() {
    let source = initial(Protocol::Claude, false);
    let output = Bridge::new(&source, "fixture")
        .response(&native(parts()))
        .ok()
        .expect("convert response");
    assert_eq!(output["model"], "public-name");
    assert_eq!(output["stop_reason"], "tool_use");
    assert_eq!(output["usage"]["output_tokens"], 10);
    let followup = parsed(
        Protocol::Claude,
        json!({"model":"public-name","max_tokens":1024,
        "system":[{"type":"text","text":"System"}],"thinking":{"type":"enabled","budget_tokens":512},
        "tools":[{"name":"lookup","description":"Look up","input_schema":{"type":"object","properties":{"key":{"type":"string"}},"additionalProperties":false}}],
        "messages":[{"role":"user","content":"hello"},{"role":"assistant","content":output["content"]},{"role":"user","content":[{"type":"tool_result","tool_use_id":output["content"][1]["id"],"content":"found"}]}]}),
    );
    let converted = request(&followup, &provider(), "native-model")
        .ok()
        .expect("convert request");
    assert_eq!(converted.payload["contents"][1]["parts"], parts());
    assert_eq!(
        converted.payload["contents"][2]["parts"][0]["functionResponse"],
        json!({"id":"native-call","name":"lookup","response":{"output":"found"}})
    );
    assert_eq!(
        converted.payload["tools"][0]["functionDeclarations"][0]["parametersJsonSchema"]["additionalProperties"],
        false
    );
    assert_eq!(
        converted.payload["generationConfig"]["thinkingConfig"],
        json!({"thinkingBudget":512,"includeThoughts":true})
    );
}

#[test]
fn openai_native_history_and_standard_tool_ids_round_trip() {
    let source = initial(Protocol::Openai, false);
    let output = Bridge::new(&source, "fixture")
        .response(&native(parts()))
        .ok()
        .expect("convert response");
    let message = &output["choices"][0]["message"];
    let followup = parsed(
        Protocol::Openai,
        json!({"model":"public-name","messages":[{"role":"user","content":"hello"},message,{"role":"tool","tool_call_id":message["tool_calls"][0]["id"],"content":"found"}]}),
    );
    let converted = request(&followup, &provider(), "native-model")
        .ok()
        .expect("convert request");
    assert_eq!(converted.payload["contents"][1]["parts"], parts());
    // Standard clients keep tool IDs even if they omit optional native metadata.
    let mut standard = followup.payload;
    standard["messages"][1]
        .as_object_mut()
        .unwrap()
        .remove("extra_content");
    let converted = request(
        &parsed(Protocol::Openai, standard),
        &provider(),
        "native-model",
    )
    .ok()
    .expect("standard tool history");
    assert_eq!(
        converted.payload["contents"][1]["parts"][2]["thoughtSignature"],
        "fake-call-signature"
    );
    let mut changed = followup_payload(message);
    changed["messages"][1]["content"] = "Changed after completion".into();
    let edited = request(&parsed(Protocol::Openai, changed), &provider(), "native-model").ok().unwrap().payload;
    assert_eq!(edited["contents"][1]["parts"][0]["text"], "Plan");
    assert!(edited.to_string().contains("Changed after completion") && !edited.to_string().contains("fake-text-signature"));
}
fn followup_payload(message: &Value) -> Value {
    json!({"model":"public-name","messages":[{"role":"user","content":"hello"},message,{"role":"tool","tool_call_id":message["tool_calls"][0]["id"],"content":"found"}]})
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
        .filter_map(|line| line.strip_prefix("data: "))
        .filter(|line| *line != "[DONE]")
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn sse_emits_claude_tool_and_signature_events_and_openai_completion() {
    let source = initial(Protocol::Claude, true);
    let mut bridge = Bridge::new(&source, "fixture");
    let first = json!({"candidates":[{"content":{"parts":[{"text":"Plan","thought":true,"thoughtSignature":"fake-thinking"}]}}]});
    let bytes = bridge
        .event(&event(first, false))
        .ok()
        .expect("first event");
    let events = data(&bytes);
    assert_eq!(events[0]["type"], "message_start");
    assert!(
        events
            .iter()
            .any(|v| v.pointer("/delta/signature") == Some(&json!("fake-thinking")))
    );
    let bytes = bridge
        .event(&event(native(json!([parts()[1]])), true))
        .ok()
        .expect("terminal event");
    let events = data(&bytes);
    let call = events
        .iter()
        .find(|v| v.pointer("/content_block/type") == Some(&json!("tool_use")))
        .unwrap();
    let metadata = call_metadata(
        call["content_block"]["id"].as_str().unwrap(),
        Protocol::Claude,
    )
    .ok()
    .flatten()
    .unwrap();
    assert_eq!(metadata["thoughtSignature"], "fake-call-signature");
    assert_eq!(events.last().unwrap()["type"], "message_stop");
    assert!(
        events
            .iter()
            .any(|v| v.pointer("/delta/stop_reason") == Some(&json!("tool_use")))
    );
    let mut source = initial(Protocol::Openai, true);
    source.payload["stream_options"] = json!({"include_usage":true});
    let mut bridge = Bridge::new(&source, "fixture");
    let bytes = bridge
        .event(&event(native(parts()), true))
        .ok()
        .expect("OpenAI events");
    assert!(bytes.ends_with(b"data: [DONE]\n\n"));
    let events = data(&bytes);
    assert!(
        events
            .iter()
            .any(|v| v.pointer("/choices/0/finish_reason") == Some(&json!("tool_calls")))
    );
    assert!(
        events
            .iter()
            .any(|v| v.pointer("/usage/completion_tokens") == Some(&json!(10)))
    );
    assert!(events.iter().any(|v| {
        v.pointer("/choices/0/delta/extra_content/google/parts/0/thoughtSignature")
            == Some(&json!("fake-call-signature"))
    }));
}

#[test]
fn unsupported_fields_are_explicit_and_native_routes_stay_transparent() {
    let legacy:Provider=serde_json::from_value(json!({"id":"legacy","name":"Saved custom provider","protocol":"claude","base_url":"https://example.invalid/custom/v1","api_key":"fake-key"})).unwrap();
    assert!(legacy.supports_protocol(Protocol::Claude));
    assert!(!legacy.supports_protocol(Protocol::Openai));
    assert_eq!(legacy.base_url, "https://example.invalid/custom/v1");
    let mut multi = legacy.clone();
    multi.protocols = vec![Protocol::Openai, Protocol::Claude, Protocol::Responses];
    for protocol in [Protocol::Openai, Protocol::Claude, Protocol::Responses] {
        assert!(super::supports(protocol, &multi));
    }
    let saved: Provider = serde_json::from_value(serde_json::to_value(&multi).unwrap()).unwrap();
    assert_eq!(saved.protocols, multi.protocols);
    assert_eq!(saved.base_url, legacy.base_url);
    let mut single = multi.clone();
    single.protocols = vec![Protocol::Responses];
    assert!(!super::supports(Protocol::Openai, &single));
    assert!(super::supports(Protocol::Responses, &single));
    assert_eq!(single.discovery_protocol(), Protocol::Responses);
    let new_format:Provider=serde_json::from_value(json!({"id":"multi","name":"One provider","protocols":["claude","responses"],"base_url":"https://example.invalid/custom/v1","api_key":"fake-key"})).unwrap();
    assert!(!new_format.supports_protocol(Protocol::Openai));
    assert!(new_format.supports_protocol(Protocol::Claude));
    assert_eq!(new_format.discovery_protocol(), Protocol::Responses);
    let mut unchecked = new_format.clone();
    unchecked.protocols.clear();
    let reloaded: Provider =
        serde_json::from_value(serde_json::to_value(&unchecked).unwrap()).unwrap();
    assert!(reloaded.protocols.is_empty());
    assert!(!reloaded.supports_protocol(Protocol::Openai));
    assert!(!reloaded.supports_protocol(Protocol::Claude));
    assert!(!reloaded.supports_protocol(Protocol::Responses));
    let null_reasoning = parsed(
        Protocol::Openai,
        json!({"model":"public-name","messages":[{"role":"user","content":"hello"},{"role":"assistant","content":"answer","reasoning_content":null},{"role":"user","content":"next"}]}),
    );
    assert!(request(&null_reasoning, &provider(), "native-model").is_ok());
    let mut value = initial(Protocol::Openai, false).payload;
    value["logprobs"] = true.into();
    let source = parsed(Protocol::Openai, value.clone());
    assert!(request(&source, &provider(), "native-model").is_err());
    let mut native_provider = provider();
    native_provider.protocol = Protocol::Openai;
    native_provider.protocols = vec![Protocol::Openai];
    native_provider.oauth_account = None;
    let passthrough = request(&source, &native_provider, "upstream-name")
        .ok()
        .expect("native transparent route");
    assert_eq!(passthrough.payload["logprobs"], true);
    assert_eq!(passthrough.payload["model"], "upstream-name");
    let mut value = initial(Protocol::Claude, false).payload;
    value["mcp_servers"] = json!([{"type":"url"}]);
    assert!(
        request(
            &parsed(Protocol::Claude, value),
            &provider(),
            "native-model"
        )
        .is_err()
    );
    let source = initial(Protocol::Claude, false);
    assert!(
        Bridge::new(&source, "fixture")
            .response(&native(
                json!([{"inlineData":{"mimeType":"image/png","data":"fake"}}])
            ))
            .is_err()
    );
}

#[test]
fn signature_only_parts_and_base64_images_are_preserved() {
    let source = initial(Protocol::Claude, false);
    let signed = json!([{"thoughtSignature":"fake-final-signature"},{"thought":true,"thoughtSignature":"fake-hidden-thought"}]);
    let response = Bridge::new(&source, "fixture")
        .response(&native(signed.clone()))
        .ok()
        .expect("signature-only response");
    let request_data = json!({"model":"public-name","max_tokens":1024,"messages":[{"role":"user","content":"hello"},{"role":"assistant","content":response["content"]},{"role":"user","content":[{"type":"image","source":{"type":"base64","media_type":"image/png","data":"aGVsbG8="}}]}]});
    let converted = request(
        &parsed(Protocol::Claude, request_data),
        &provider(),
        "native-model",
    )
    .ok()
    .expect("signature-only history");
    assert_eq!(converted.payload["contents"][1]["parts"], signed);
    assert_eq!(
        converted.payload["contents"][2]["parts"][0],
        json!({"inlineData":{"mimeType":"image/png","data":"aGVsbG8="}})
    );
    let source = parsed(
        Protocol::Responses,
        json!({"model":"public-name","input":"hello"}),
    );
    let response = Output::new(&source, Protocol::Gemini, "signature-only")
        .unwrap()
        .response(&native(signed.clone()))
        .ok()
        .unwrap();
    let mut input = vec![json!({"role":"user","content":"hello"})];
    input.extend(response["output"].as_array().unwrap().iter().cloned());
    input.push(json!({"role":"user","content":"continue"}));
    let converted = request(
        &parsed(
            Protocol::Responses,
            json!({"model":"public-name","input":input}),
        ),
        &provider(),
        "native",
    )
    .ok()
    .unwrap();
    assert_eq!(converted.payload["contents"][1]["parts"], signed);
}

#[test]
fn unsigned_claude_text_stream_uses_one_block_without_buffering() {
    let source = initial(Protocol::Claude, true);
    let mut bridge = Bridge::new(&source, "fixture");
    let first = bridge
        .event(&event(
            json!({"candidates":[{"content":{"parts":[{"text":"one"}]}}]}),
            false,
        ))
        .ok()
        .unwrap();
    let second = bridge
        .event(&event(
            json!({"candidates":[{"content":{"parts":[{"text":"two"}]}}]}),
            false,
        ))
        .ok()
        .unwrap();
    let final_event = bridge.event(&event(native(json!([])), true)).ok().unwrap();
    assert_eq!(
        data(&first)
            .iter()
            .filter(|v| v["type"] == "content_block_start")
            .count(),
        1
    );
    assert!(
        !data(&second)
            .iter()
            .any(|v| v["type"] == "content_block_start")
    );
    assert_eq!(data(&second)[0]["delta"]["text"], "two");
    assert_eq!(data(&final_event)[0]["type"], "content_block_stop");
}

#[test]
fn responses_signed_reasoning_tools_and_text_preserve_native_history() {
    let source = parsed(
        Protocol::Responses,
        json!({"model":"public-name","input":"hello"}),
    );
    assert!(supports(Protocol::Responses, &provider()));
    let output = Output::new(&source, Protocol::Gemini, "responses-fixture")
        .unwrap()
        .response(&native(parts()))
        .ok()
        .expect("Responses output");
    assert_eq!(output["object"], "response");
    assert_eq!(output["model"], "public-name");
    assert_eq!(output["usage"]["input_tokens"], 12);
    assert_eq!(output["usage"]["output_tokens"], 10);
    let mut input = vec![json!({"role":"user","content":"hello"})];
    input.extend(output["output"].as_array().unwrap().iter().cloned());
    input.push(json!({"type":"function_call_output","call_id":output["output"][1]["call_id"],"output":"found"}));
    let followup = parsed(
        Protocol::Responses,
        json!({
            "model":"public-name","input":input,"store":false,"instructions":"Keep context",
            "include":["reasoning.encrypted_content"],"reasoning":{"effort":"high","summary":"auto"},
            "tools":[{"type":"function","name":"lookup","strict":false,"parameters":{"type":"object","properties":{"key":{"type":"string"}},"additionalProperties":false}}]
        }),
    );
    let converted = request(&followup, &provider(), "native-model")
        .ok()
        .expect("Responses tool followup");
    assert_eq!(converted.protocol, Protocol::Gemini);
    assert_eq!(converted.payload["contents"][1]["parts"], parts());
    assert_eq!(
        converted.payload["contents"][2]["parts"][0]["functionResponse"],
        json!({"id":"native-call","name":"lookup","response":{"output":"found"}})
    );
    assert_eq!(
        converted.payload["generationConfig"]["thinkingConfig"],
        json!({"thinkingLevel":"high","includeThoughts":true})
    );
    let signed_call = parsed(
        Protocol::Responses,
        json!({"model":"public-name","input":[output["output"][1],{"type":"function_call_output","call_id":output["output"][1]["call_id"],"output":"found"}]}),
    );
    assert!(signed_call.thinking);
    let mut changed = followup.payload;
    changed["input"][1]["summary"][0]["text"] = "Changed".into();
    assert!(
        request(
            &parsed(Protocol::Responses, changed),
            &provider(),
            "native-model"
        )
        .is_err()
    );
}

#[test]
fn responses_stream_sends_deltas_before_completion_without_adding_usage_twice() {
    let source = parsed(
        Protocol::Responses,
        json!({"model":"public-name","input":"hello","stream":true}),
    );
    let mut bridge = Output::new(&source, Protocol::Gemini, "responses-stream").unwrap();
    let first=bridge.event(&event(json!({"candidates":[{"content":{"parts":[{"text":"one"}]}}],"usageMetadata":{"promptTokenCount":12,"candidatesTokenCount":7,"thoughtsTokenCount":3}}),false)).ok().unwrap();
    assert!(
        data(&first)
            .iter()
            .any(|v| v["type"] == "response.output_text.delta" && v["delta"] == "one")
    );
    assert!(
        !data(&first)
            .iter()
            .any(|v| v["type"] == "response.completed")
    );
    let second = bridge
        .event(&event(
            json!({"candidates":[{"content":{"parts":[{"text":"two"}]}}],"usageMetadata":{"candidatesTokenCount":8}}),
            false,
        ))
        .ok()
        .unwrap();
    let mut final_native = native(json!([]));
    final_native["usageMetadata"] = json!({"thoughtsTokenCount":4});
    let final_event = bridge.event(&event(final_native, true)).ok().unwrap();
    let events = [data(&first), data(&second), data(&final_event)].concat();
    assert_eq!(
        events
            .iter()
            .filter(|v| v["type"] == "response.output_item.added")
            .count(),
        1
    );
    for (index, value) in events.iter().enumerate() {
        assert_eq!(value["sequence_number"], index);
    }
    let final_response = &events.last().unwrap()["response"];
    assert_eq!(final_response["output"][0]["content"][0]["text"], "onetwo");
    assert_eq!(final_response["usage"]["total_tokens"], 24);
    assert_eq!(
        final_response["usage"]["output_tokens_details"]["reasoning_tokens"],
        4
    );
    let mut limited = native(json!([{"text":"partial"}]));
    limited["candidates"][0]["finishReason"] = "MAX_TOKENS".into();
    let mut bridge = Output::new(&source, Protocol::Gemini, "limited").unwrap();
    let events = data(&bridge.event(&event(limited, true)).ok().unwrap());
    assert_eq!(events.last().unwrap()["type"], "response.incomplete");
    assert_eq!(
        events.last().unwrap()["response"]["output"][0]["status"],
        "incomplete"
    );
    assert_eq!(
        events.last().unwrap()["response"]["incomplete_details"]["reason"],
        "max_output_tokens"
    );
}

#[test]
fn responses_unmappable_fields_fail_explicitly_and_native_routes_stay_native() {
    for extension in [
        json!({"previous_response_id":"fixture"}),
        json!({"store":true}),
        json!({"tools":[{"type":"custom","name":"apply_patch","format":{"type":"text"}}]}),
        json!({"tools":[{"type":"function","name":"strict","strict":true}]}),
    ] {
        let mut value = json!({"model":"public-name","input":"hello"});
        value
            .as_object_mut()
            .unwrap()
            .extend(extension.as_object().unwrap().clone());
        let source = parsed(Protocol::Responses, value);
        let error = request(&source, &provider(), "native")
            .err()
            .expect("explicit rejection");
        assert_eq!(error.protocol, Protocol::Responses);
        let mut api = provider();
        api.oauth_account = None;
        api.protocol = Protocol::Responses;
        api.protocols = vec![Protocol::Responses];
        let native = request(&source, &api, "api-model")
            .ok()
            .expect("native remains transparent");
        assert_eq!(native.payload["tools"], source.payload["tools"]);
    }
    let source = parsed(
        Protocol::Responses,
        json!({"model":"public-name","input":[{"role":"user","content":[{"type":"input_image","image_url":"data:image/png;base64,aGVsbG8="}]}],"max_output_tokens":128}),
    );
    let native = request(&source, &provider(), "native").ok().unwrap();
    assert_eq!(
        native.payload["contents"][0]["parts"][0]["inlineData"],
        json!({"mimeType":"image/png","data":"aGVsbG8="})
    );
    assert_eq!(native.payload["generationConfig"]["maxOutputTokens"], 128);
    let source = parsed(
        Protocol::Responses,
        json!({"model":"public-name","input":"hello","reasoning":{"effort":"none","summary":"auto"}}),
    );
    assert!(!source.thinking);
    let native = request(&source, &provider(), "native").ok().unwrap();
    assert_eq!(
        native.payload["generationConfig"]["thinkingConfig"],
        json!({"thinkingBudget":0})
    );
}

fn api(protocol: Protocol) -> Provider {
    let mut api = provider();
    api.oauth_account = None;
    api.protocol = protocol;
    api.protocols = vec![protocol];
    api
}

#[test]
fn claude_agent_turns_with_failed_tools_and_cache_hints_reach_chat() {
    let turn = |is_error: Value| {
        parsed(
            Protocol::Claude,
            json!({"model":"public-name","max_tokens":128,"messages":[
                {"role":"user","content":[
                    {"type":"image","source":{"type":"base64","media_type":"image/png","data":"aGVsbG8="},"cache_control":{"type":"ephemeral"}}]},
                {"role":"assistant","content":[
                    {"type":"tool_use","id":"a","name":"run","input":{},"cache_control":{"type":"ephemeral"}},
                    {"type":"tool_use","id":"b","name":"run","input":{}}]},
                {"role":"user","content":[
                    {"type":"tool_result","tool_use_id":"a","content":"exit 1","is_error":is_error,"cache_control":{"type":"ephemeral"}},
                    {"type":"tool_result","tool_use_id":"b"},
                    {"type":"text","text":"go on"}]}
            ]}),
        )
    };
    let chat = request(&turn(true.into()), &api(Protocol::Openai), "native").ok().unwrap();
    let messages = &chat.payload["messages"];
    assert_eq!(messages[2], json!({"role":"tool","tool_call_id":"a","content":"Tool error: exit 1"}));
    assert_eq!(messages[3], json!({"role":"tool","tool_call_id":"b","content":""}));
    assert_eq!(messages[4]["role"], "user");
    let chat = request(&turn(false.into()), &api(Protocol::Openai), "native").ok().unwrap();
    assert_eq!(chat.payload["messages"][2]["content"], "exit 1");
    assert!(request(&turn("yes".into()), &api(Protocol::Openai), "native").is_err());
}

#[test]
fn claude_code_requests_convert_to_gemini_and_report_cached_tokens() {
    let hint = json!({"type":"ephemeral"});
    let source = parsed(
        Protocol::Claude,
        json!({"model":"public-name","max_tokens":128,"metadata":{"user_id":"x"},
            "thinking":{"type":"adaptive"},"output_config":{"effort":"max"},
            "system":[{"type":"text","text":"short","cache_control":hint}],
            "tools":[{"name":"run","input_schema":{"type":"object"},"strict":true,"cache_control":hint}],
            "messages":[{"role":"user","content":[{"type":"text","text":"hi","cache_control":hint}]}]}),
    );
    let gemini = request(&source, &provider(), "native").ok().unwrap();
    assert_eq!(gemini.payload["generationConfig"]["thinkingConfig"]["thinkingLevel"], "high");
    let mut reply = native(json!([{"text":"ok"}]));
    reply["usageMetadata"] =
        json!({"promptTokenCount":100,"cachedContentTokenCount":40,"candidatesTokenCount":5});
    let claude = Bridge::new(&source, "cached").response(&reply).ok().unwrap();
    assert_eq!(claude["usage"], json!({"input_tokens":60,"output_tokens":5,"cache_read_input_tokens":40}));
    let mut large = native(json!([{"text":"x".repeat(3 * 1024 * 1024)}]));
    large["usageMetadata"] = json!({});
    assert!(Bridge::new(&source, "large").response(&large).is_ok());
}

#[test]
fn current_codex_items_and_schemas_convert_from_responses() {
    let schema = json!({"type":"object","properties":{"a":{"type":"string"}}});
    let source = parsed(
        Protocol::Responses,
        json!({"model":"public-name","reasoning":{"effort":"low","summary":null},
            "text":{"format":{"type":"json_schema","name":"answer","strict":true,"schema":schema}},
            "input":[
                {"type":"message","role":"assistant","phase":"commentary","content":[{"type":"refusal","refusal":"no"}]},
                {"type":"function_call","call_id":"a","name":"run","arguments":"{}"},
                {"type":"function_call_output","call_id":"a","output":[{"type":"input_text","text":"one"},{"type":"input_text","text":"two"}]}]}),
    );
    let chat = request(&source, &api(Protocol::Openai), "native").ok().unwrap().payload;
    assert_eq!(chat["messages"][0]["content"], "no");
    assert_eq!(chat["messages"][0]["tool_calls"][0]["id"], "a");
    assert_eq!(chat["messages"][1]["content"], "onetwo");
    assert_eq!(
        chat["response_format"],
        json!({"type":"json_schema","json_schema":{"name":"answer","strict":true,"schema":schema}})
    );
    let gemini = request(&source, &provider(), "native").ok().unwrap().payload;
    assert_eq!(gemini["generationConfig"]["responseJsonSchema"], schema);
}

#[test]
fn unset_fields_and_hints_do_not_stop_a_conversion() {
    let chat = json!({"model":"public-name","stream":null,"n":1,"tools":[],"tool_choice":"auto","parallel_tool_calls":true,
        "temperature":null,"stop":null,"seed":7,"store":false,"user":"u","metadata":{"a":"b"},"service_tier":"auto",
        "prompt_cache_key":"k","frequency_penalty":0,"presence_penalty":0.0,"logprobs":false,"top_logprobs":null,
        "logit_bias":{},"modalities":["text"],"response_format":{"type":"text"},"verbosity":"low","max_tokens":null,
        "stream_options":{"include_usage":null,"include_obfuscation":false},"messages":[
        {"role":"system","content":[{"type":"text","text":"s","cache_control":{"type":"ephemeral"}}]},
        {"role":"user","name":"x","content":"a"},
        {"role":"assistant","content":"b","refusal":null,"annotations":[],"audio":null,"function_call":null,"tool_calls":[],
            "reasoning_content":"r","extra_content":{"other":{}}},
        {"role":"assistant","content":""},
        {"role":"user","content":"c"}]});
    for upstream in [api(Protocol::Claude), api(Protocol::Responses), provider()] {
        let made = request(&parsed(Protocol::Openai, chat.clone()), &upstream, "native")
            .unwrap_or_else(|e| panic!("{:?} {}", upstream.protocol, e.message)).payload;
        assert!(!made.to_string().contains("null"), "{made}");
        assert_eq!(made["text"]["verbosity"] == "low", upstream.protocol == Protocol::Responses);
    }
    // What would change the answer is still refused, by name.
    for (key, value) in [("stop", json!(["x"])), ("logprobs", json!(true)), ("frequency_penalty", json!(1))] {
        let mut more = chat.clone();
        more[key] = value;
        let told = request(&parsed(Protocol::Openai, more), &api(Protocol::Responses), "native").err().unwrap().message;
        assert!(told.contains(&format!("the field \"{key}\"")), "{told}");
    }
    let mut odd = chat.clone();
    odd["sk secret"] = 1.into();
    let told = request(&parsed(Protocol::Openai, odd), &api(Protocol::Claude), "native").err().unwrap().message;
    assert!(!told.contains("secret"));
    // A null deep inside a call or a schema belongs to the application.
    let call = json!({"model":"public-name","max_tokens":null,"tools":[{"type":"function","function":{"name":"f","description":null,"parameters":{"type":"object","default":null}}}],
        "messages":[{"role":"user","content":"a"}]});
    let made = request(&parsed(Protocol::Openai, call), &api(Protocol::Claude), "native").ok().unwrap().payload;
    assert_eq!(made["tools"][0]["input_schema"], json!({"type":"object","default":null}));
    let codex = json!({"model":"public-name","input":"hi","include":["reasoning.encrypted_content"],"reasoning":{"effort":"low","summary":"auto"},
        "text":{"verbosity":"low"},"store":false,"prompt_cache_key":"k","client_metadata":{},"service_tier":null,"parallel_tool_calls":true});
    for upstream in [api(Protocol::Openai), api(Protocol::Claude), provider()] {
        let mut codex = codex.clone();
        codex["max_output_tokens"] = 9000.into();
        assert!(request(&parsed(Protocol::Responses, codex), &upstream, "native").is_ok());
    }
}

#[test]
fn an_answer_with_thinking_from_messages_can_be_sent_back() {
    let ask = |more: Value| {
        let mut input = vec![
            json!({"type":"message","role":"user","content":"hi"}),
            json!({"type":"reasoning","id":"rs_1","summary":[{"type":"summary_text","text":"thought"}]}),
        ];
        input.extend(more.as_array().unwrap().iter().cloned());
        let source = parsed(Protocol::Responses, json!({"model":"public-name","max_output_tokens":9000,"reasoning":{"effort":"low"},"input":input}));
        request(&source, &api(Protocol::Claude), "native").ok().unwrap().payload
    };
    let next = ask(json!([{"type":"message","role":"assistant","content":[{"type":"output_text","text":"hello"}]},
        {"type":"message","role":"user","content":"more"}]));
    assert_eq!(next["messages"].as_array().unwrap().len(), 3);
    assert_eq!(next["messages"][1]["content"], json!([{"type":"text","text":"hello"}]));
    assert_eq!(next["thinking"]["type"], "enabled");
    // Upstream wants the signed thinking of a turn which has not ended yet.
    let tool = ask(json!([{"type":"function_call","call_id":"a","name":"run","arguments":"{}"},
        {"type":"function_call_output","call_id":"a","output":"done"}]));
    assert_eq!(tool["messages"][1]["content"][0]["type"], "tool_use");
    assert!(tool["thinking"].is_null());
}

#[test]
fn conversion_needs_no_setting_and_old_settings_still_load() {
    for (source, upstream) in [
        (Protocol::Claude, Protocol::Openai),
        (Protocol::Responses, Protocol::Openai),
        (Protocol::Openai, Protocol::Claude),
        (Protocol::Responses, Protocol::Claude),
        (Protocol::Openai, Protocol::Responses),
        (Protocol::Claude, Protocol::Responses),
    ] {
        assert!(routable(source, &api(upstream)), "{source:?} to {upstream:?}");
    }
    let saved = serde_json::to_value(crate::config::Settings::default()).unwrap();
    assert_eq!(saved["chat_conversion"], true);
    for old in [json!({}), json!({"chat_conversion":false}), json!({"chat_conversion":true})] {
        let read: crate::config::Settings = serde_json::from_value(old).unwrap();
        assert!(read == crate::config::Settings::default());
    }
}

/// A panic ends the whole gateway, so nothing a client or an upstream sends
/// may cause one. Valid messages with a few parts swapped for odd ones reach
/// deeper than noise would.
mod mutations {
    use super::*;
    use std::panic::{AssertUnwindSafe, catch_unwind};

    struct Dice(u64);
    impl Dice {
        fn roll(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % n.max(1) as u64) as usize
        }
        fn odd(&mut self) -> Value {
            let all = [
                Value::Null, json!(true), json!(-1), json!(0), json!(u64::MAX), json!(i64::MIN), json!(1.5e300), json!(""),
                json!("汉é\u{0}"), json!("{"), json!("{}"), json!("null"), json!([]), json!({}), json!([null]), json!([[]]), json!([1, "x"]),
                json!({"type": null}), json!({"type": "text"}), json!([{"type": "text", "text": 3}]), json!("tool"), json!("assistant"), json!(4095),
            ];
            let n = self.roll(all.len());
            all[n].clone()
        }
        fn mutate(&mut self, value: &mut Value) {
            let mut at = value;
            // Mostly go down, so that inner fields are hit more than the root.
            loop {
                let len = at.as_array().map(Vec::len).or_else(|| at.as_object().map(|o| o.len())).unwrap_or(0);
                if len == 0 || self.roll(5) == 0 {
                    break;
                }
                let n = self.roll(len);
                at = match at {
                    Value::Array(a) => &mut a[n],
                    Value::Object(o) => o.values_mut().nth(n).unwrap(),
                    _ => unreachable!(),
                };
            }
            match (self.roll(4), &mut *at) {
                (0, Value::Object(o)) if !o.is_empty() => {
                    let key = o.keys().nth(self.roll(o.len())).unwrap().clone();
                    o.remove(&key);
                }
                (1, Value::Array(a)) if !a.is_empty() => {
                    let copy = a[self.roll(a.len())].clone();
                    a.push(copy);
                }
                _ => *at = self.odd(),
            }
        }
    }

    fn requests() -> Vec<(Protocol, Value)> {
        vec![
            (Protocol::Openai, json!({"model":"m","stream":true,"stream_options":{"include_usage":true},"max_tokens":9000,"temperature":0.5,"stop":["x"],
                "reasoning_effort":"low","response_format":{"type":"json_schema","json_schema":{"name":"n","schema":{"type":"object"},"strict":true}},"messages":[
                {"role":"system","content":"s"},{"role":"user","name":"n","content":[{"type":"text","text":"a"},{"type":"image_url","image_url":{"url":"data:image/png;base64,aGk=","detail":"low"}}]},
                {"role":"assistant","content":null,"reasoning_content":"r","tool_calls":[{"id":"c","type":"function","function":{"name":"f","arguments":"{\"a\":1}"}}]},
                {"role":"tool","tool_call_id":"c","content":"done"},{"role":"assistant","content":"x","extra_content":{"google":{"parts":[{"text":"x"}]}}},{"role":"user","content":"b"}],
                "tools":[{"type":"function","function":{"name":"f","description":"d","parameters":{"type":"object"},"strict":false}}],"tool_choice":{"type":"function","function":{"name":"f"}},"parallel_tool_calls":false})),
            (Protocol::Openai, json!({"model":"m","messages":[{"role":"user","content":"a"},{"role":"assistant","content":"x","extra_content":{"openai":{"output":[
                {"type":"reasoning","summary":[{"type":"summary_text","text":"s"}],"encrypted_content":"e"},{"type":"message","role":"assistant","content":[{"type":"output_text","text":"x","annotations":[]}]}]}}},{"role":"user","content":"b"}]})),
            (Protocol::Claude, json!({"model":"m","stream":true,"max_tokens":9000,"system":[{"type":"text","text":"s","cache_control":{"type":"ephemeral"}}],"thinking":{"type":"enabled","budget_tokens":2000},
                "output_config":{"effort":"low"},"metadata":{"user_id":"u"},"stop_sequences":["x"],"messages":[{"role":"user","content":[{"type":"text","text":"a"},{"type":"image","source":{"type":"base64","media_type":"image/png","data":"aGk="}}]},
                {"role":"assistant","content":[{"type":"thinking","thinking":"t","signature":""},{"type":"tool_use","id":"c","name":"f","input":{"a":1}}]},
                {"role":"user","content":[{"type":"tool_result","tool_use_id":"c","content":[{"type":"text","text":"done"}],"is_error":false}]}],
                "tools":[{"name":"f","description":"d","input_schema":{"type":"object"}}],"tool_choice":{"type":"auto","disable_parallel_tool_use":true}})),
            (Protocol::Responses, json!({"model":"m","stream":true,"instructions":"i","max_output_tokens":9000,"reasoning":{"effort":"low","summary":"auto"},"include":["reasoning.encrypted_content"],"store":false,
                "text":{"format":{"type":"json_schema","name":"n","schema":{"type":"object"}},"verbosity":"low"},"input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"a"},{"type":"input_image","image_url":"data:image/png;base64,aGk="}]},
                {"type":"reasoning","id":"r","summary":[{"type":"summary_text","text":"s"}]},{"type":"function_call","call_id":"c","name":"f","arguments":"{}"},
                {"type":"function_call_output","call_id":"c","output":[{"type":"input_text","text":"done"}]},{"type":"message","role":"assistant","content":[{"type":"output_text","text":"x","annotations":[]}]},{"role":"user","content":"b"}],
                "tools":[{"type":"function","name":"f","description":"d","parameters":{"type":"object"},"strict":false}],"tool_choice":{"type":"function","name":"f"}})),
        ]
    }

    /// Complete streams, the last event ends each of them.
    fn streams() -> Vec<(Protocol, Vec<Value>)> {
        let item = json!({"type":"function_call","namespace":"kurouter","call_id":"c","name":"f","arguments":"{\"a\":\"é\"}"});
        let text = json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"hé","annotations":[]}]});
        let usage = json!({"input_tokens":5,"output_tokens":7,"input_tokens_details":{"cached_tokens":2},"output_tokens_details":{"reasoning_tokens":1}});
        vec![
            (Protocol::Openai, vec![
                json!({"id":"i","choices":[{"index":0,"delta":{"role":"assistant","reasoning_content":"r"},"finish_reason":null}]}),
                json!({"id":"i","choices":[{"index":0,"delta":{"content":"hé"},"finish_reason":null}]}),
                json!({"id":"i","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"c","type":"function","function":{"name":"f","arguments":"{\"a\""}}]}}]}),
                json!({"id":"i","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":":1}"}}]},"finish_reason":"tool_calls"}]}),
                json!({"id":"i","choices":[],"usage":{"prompt_tokens":5,"completion_tokens":7,"total_tokens":12,"prompt_tokens_details":{"cached_tokens":2}}}), json!("[DONE]")]),
            (Protocol::Claude, vec![
                json!({"type":"message_start","message":{"id":"i","role":"assistant","content":[],"usage":{"input_tokens":5,"cache_read_input_tokens":2,"output_tokens":1}}}),
                json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"t"}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"s"}}),
                json!({"type":"content_block_stop","index":0}),
                json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"c","name":"f","input":{}}}),
                json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"a\":1}"}}),
                json!({"type":"content_block_stop","index":1}),
                json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":7}}),
                json!({"type":"message_stop"})]),
            (Protocol::Responses, vec![
                json!({"type":"response.created","response":{"id":"r","status":"in_progress","output":[]}}),
                json!({"type":"response.reasoning_summary_text.delta","delta":"s"}),
                json!({"type":"response.output_item.added","output_index":0,"item":{"type":"message","role":"assistant","content":[]}}),
                json!({"type":"response.output_text.delta","output_index":0,"delta":"hé"}),
                json!({"type":"response.output_item.done","output_index":0,"item":text}),
                json!({"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","namespace":"kurouter","call_id":"c","name":"f","arguments":""}}),
                json!({"type":"response.function_call_arguments.delta","output_index":1,"delta":"{\"a\":\"é"}),
                json!({"type":"response.output_item.done","output_index":1,"item":item}),
                json!({"type":"response.completed","response":{"id":"r","object":"response","status":"completed","usage":usage,"output":[
                    {"type":"reasoning","summary":[{"type":"summary_text","text":"s"}],"encrypted_content":"e"},text,item]}})]),
            (Protocol::Gemini, vec![
                json!({"response":{"candidates":[{"index":0,"content":{"role":"model","parts":[{"text":"t","thought":true,"thoughtSignature":"s"}]}}]}}),
                json!({"candidates":[{"index":0,"content":{"role":"model","parts":[{"text":"hé"},{"functionCall":{"id":"c","name":"f","args":{"a":1}},"thoughtSignature":"s"}]}}]}),
                native(json!([{"text":"."}]))]),
        ]
    }
    fn answers() -> Vec<(Protocol, Value)> {
        let last = |p: usize| streams()[p].1.last().unwrap().clone();
        vec![
            (Protocol::Openai, json!({"id":"i","choices":[{"index":0,"message":{"role":"assistant","content":"hé","reasoning_content":"r","tool_calls":[{"id":"c","type":"function","function":{"name":"f","arguments":"{}"}}]},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":5,"completion_tokens":7}})),
            (Protocol::Claude, json!({"type":"message","content":[{"type":"thinking","thinking":"t"},{"type":"text","text":"hé"},{"type":"tool_use","id":"c","name":"f","input":{}}],"stop_reason":"tool_use","usage":{"input_tokens":5,"output_tokens":7}})),
            (Protocol::Responses, last(2)["response"].clone()),
            (Protocol::Gemini, native(parts())),
        ]
    }

    /// Runs one input and returns it when it ended in a panic.
    fn survives(what: &str, input: &dyn Fn() -> String, run: impl FnOnce()) -> Option<String> {
        catch_unwind(AssertUnwindSafe(run)).err().map(|_| {
            let mut text = input();
            text.truncate((0..=1500.min(text.len())).rev().find(|n| text.is_char_boundary(*n)).unwrap());
            format!("{what} {text}")
        })
    }

    /// Takes out what has no counterpart at some upstream, so that the rest of
    /// the sample gets through.
    fn plain(mut value: Value) -> Value {
        for key in ["response_format", "stop", "stop_sequences", "parallel_tool_calls", "text"] {
            value.as_object_mut().unwrap().remove(key);
        }
        value.pointer_mut("/tool_choice").and_then(Value::as_object_mut).map(|v| v.remove("disable_parallel_tool_use"));
        value
    }

    #[test]
    fn the_samples_reach_every_converter() {
        for (p, value) in requests() {
            for upstream in [api(Protocol::Openai), api(Protocol::Claude), api(Protocol::Responses), provider()] {
                if let Err(e) = request(&parsed(p, plain(value.clone())), &upstream, "native") {
                    panic!("{p:?}→{:?} {}", upstream.protocol, e.message);
                }
            }
        }
        for p in [Protocol::Openai, Protocol::Claude, Protocol::Responses] {
            for (upstream, events) in streams() {
                convert(p, upstream, &events).unwrap_or_else(|e| panic!("{upstream:?}→{p:?} {e}"));
            }
            for (upstream, value) in answers() {
                if let Some(Err(e)) = Output::new(&source(p, json!({})), upstream, "fixture").map(|b| b.response(&value)) { panic!("{upstream:?}→{p:?} {}", e.message) }
            }
        }
    }

    fn frame(e: &Value) -> Bytes {
        e.as_str().map_or_else(|| format!("data: {e}\n\n"), |s| format!("data: {s}\n\n")).into()
    }
    fn source(p: Protocol, payload: Value) -> Request {
        Request { protocol: p, model: "m".into(), stream: true, tools: true, thinking: true, vision: false, payload }
    }
    /// What a client reads of a stream: text, reasoning, calls and the reason.
    fn convert(p: Protocol, upstream: Protocol, events: &[Value]) -> Result<Value, String> {
        let Some(mut bridge) = Output::new(&source(p, json!({})), upstream, "fixture") else { return Ok(Value::Null) };
        let mut wire = Vec::new();
        for e in events {
            let event = crate::sse::parse(upstream, frame(e)).map_err(|e| e.message)?;
            wire.extend(bridge.event_chunks(&event).map_err(|e| e.message)?);
        }
        let (mut text, mut calls, mut end) = (String::new(), Vec::<(String, String)>::new(), Value::Null);
        for v in data(&wire.concat()) {
            let part = |at: &str| v.pointer(at).and_then(Value::as_str).unwrap_or("").to_owned();
            match p {
                Protocol::Openai => {
                    text += &part("/choices/0/delta/content");
                    for call in v.pointer("/choices/0/delta/tool_calls").and_then(Value::as_array).into_iter().flatten() {
                        let n = call["index"].as_u64().unwrap() as usize;
                        if calls.len() <= n { calls.push((call["function"]["name"].as_str().unwrap().into(), String::new())) }
                        calls[n].1 += call["function"]["arguments"].as_str().unwrap_or("");
                    }
                    if v.pointer("/choices/0/finish_reason").is_some_and(|v| !v.is_null()) { end = v["choices"][0]["finish_reason"].clone() }
                }
                Protocol::Claude => {
                    text += &part("/delta/text");
                    if v.pointer("/content_block/type").is_some_and(|v| v == "tool_use") { calls.push((part("/content_block/name"), String::new())) }
                    if v.pointer("/delta/partial_json").is_some() { calls.last_mut().unwrap().1 += &part("/delta/partial_json") }
                    if v["type"] == "message_delta" { end = v["delta"]["stop_reason"].clone() }
                }
                _ => {
                    if v["type"] == "response.output_text.delta" { text += &part("/delta") }
                    if v["type"] == "response.output_item.done" && v["item"]["type"] == "function_call" { calls.push((part("/item/name"), part("/item/arguments"))) }
                    if matches!(v["type"].as_str(), Some("response.completed" | "response.incomplete")) { end = v["response"]["status"].clone() }
                }
            }
        }
        if end.is_null() { return Err("no end".into()) }
        Ok(json!({"text": text, "calls": calls, "end": end}))
    }

    #[test]
    fn answers_with_the_habits_of_other_services_get_through() {
        let chat = |choice: Value| { let mut c = choice; c["index"] = 0.into(); json!({"id":"i","choices":[c]}) };
        let done = json!("[DONE]");
        let call = |v: Value| chat(json!({"delta":{"tool_calls":[v]}}));
        let cases: Vec<(&str, Vec<Value>, Value)> = vec![
            ("空的结束原因", vec![chat(json!({"delta":{"content":"a"},"finish_reason":""})), chat(json!({"delta":{"content":"b"},"finish_reason":""})), chat(json!({"delta":{},"finish_reason":"stop"})), done.clone()], json!(["ab", [], "stop"])),
            ("没见过的结束原因", vec![chat(json!({"delta":{"content":"a"}})), chat(json!({"delta":{},"finish_reason":"eos"})), done.clone()], json!(["a", [], "stop"])),
            ("开头只有审核结果", vec![json!({"id":"","choices":[],"prompt_filter_results":[]}), chat(json!({"delta":{"content":"a"}})), chat(json!({"delta":{},"finish_reason":"stop"})), done.clone()], json!(["a", [], "stop"])),
            ("结束后还有空块和用量", vec![chat(json!({"delta":{"content":"a"}})), chat(json!({"delta":{},"finish_reason":"stop"})), chat(json!({"delta":{"content":""},"finish_reason":null})), chat(json!({"delta":null,"finish_reason":"stop"})), json!({"choices":[],"usage":{"prompt_tokens":1,"completion_tokens":1}}), done.clone()], json!(["a", [], "stop"])),
            ("最后一块没有内容", vec![chat(json!({"delta":{"content":"a"}})), chat(json!({"finish_reason":"stop"})), done.clone()], json!(["a", [], "stop"])),
            ("工具没有序号", vec![call(json!({"id":"c","type":"function","function":{"name":"f","arguments":"{\"a\""}})), call(json!({"function":{"arguments":":1}"}})), chat(json!({"delta":{},"finish_reason":"tool_calls"})), done.clone()], json!(["", [["f", "{\"a\":1}"]], "tool_calls"])),
            ("每块重复名字、编号为空", vec![call(json!({"index":0,"id":"c","type":"function","function":{"name":"f","arguments":"{\"a\""}})), call(json!({"index":0,"id":"","type":"","function":{"name":"f","arguments":":1}"}})), chat(json!({"delta":{},"finish_reason":"tool_calls"})), done.clone()], json!(["", [["f", "{\"a\":1}"]], "tool_calls"])),
            ("两个工具同一个序号", vec![call(json!({"index":0,"id":"c","function":{"name":"f","arguments":"{}"}})), call(json!({"index":0,"id":"d","function":{"name":"g","arguments":"{}"}})), chat(json!({"delta":{},"finish_reason":"tool_calls"})), done.clone()], json!(["", [["f", "{}"], ["g", "{}"]], "tool_calls"])),
            ("序号从一开始、没有编号", vec![call(json!({"index":1,"function":{"name":"f","arguments":"{}"}})), chat(json!({"delta":{},"finish_reason":"stop"})), done.clone()], json!(["", [["f", "{}"]], "tool_calls"])),
            ("没有参数", vec![call(json!({"index":0,"id":"c","function":{"name":"f","arguments":""}})), chat(json!({"delta":{},"finish_reason":"tool_calls"})), done.clone()], json!(["", [["f", "{}"]], "tool_calls"])),
            ("工具之后还有正文", vec![call(json!({"index":0,"id":"c","function":{"name":"f","arguments":"{}"}})), chat(json!({"delta":{"content":"\n"}})), chat(json!({"delta":{},"finish_reason":"tool_calls"})), done.clone()], json!(["\n", [["f", "{}"]], "tool_calls"])),
            ("说要用工具却没有", vec![chat(json!({"delta":{"content":"a"}})), chat(json!({"delta":{},"finish_reason":"tool_calls"})), done.clone()], json!(["a", [], "stop"])),
            ("只有结束标记", vec![chat(json!({"delta":{"content":"a"}})), done.clone()], json!(["a", [], "stop"])),
            ("被审核截断", vec![chat(json!({"delta":{"content":"a"}})), chat(json!({"delta":{},"finish_reason":"content_filter"})), done.clone()], json!(["a", [], "content_filter"])),
            ("参数写到一半用完长度", vec![chat(json!({"delta":{"content":"a"}})), call(json!({"index":0,"id":"c","function":{"name":"f","arguments":"{\"a"}})), chat(json!({"delta":{},"finish_reason":"length"})), done.clone()], json!(["a", [], "length"])),
        ];
        let ends = |end: &str, p| match (end, p) {
            ("stop", Protocol::Claude) => "end_turn",
            ("tool_calls", Protocol::Claude) => "tool_use",
            ("length", Protocol::Claude) => "max_tokens",
            ("content_filter", Protocol::Claude) => "refusal",
            ("length" | "content_filter", _) => "incomplete",
            _ => "completed",
        }.to_owned();
        let mut bad = Vec::new();
        for (name, events, want) in cases {
            for p in [Protocol::Claude, Protocol::Responses] {
                let want = json!({"text":want[0],"calls":want[1],"end":ends(want[2].as_str().unwrap(), p)});
                match convert(p, Protocol::Openai, &events) {
                    Ok(got) if got == want => {}
                    got => bad.push(format!("{name}→{p:?} {got:?}，应为 {want}")),
                }
            }
        }
        // Additions of Claude and Responses that a client cannot be shown.
        let mut claude = streams()[1].1.clone();
        claude.insert(1, json!({"type":"content_block_start","index":7,"content_block":{"type":"server_tool_use","id":"s","name":"web_search","input":{}}}));
        claude.insert(2, json!({"type":"content_block_delta","index":7,"delta":{"type":"input_json_delta","partial_json":"{}"}}));
        claude.insert(3, json!({"type":"content_block_stop","index":7}));
        claude.insert(4, json!({"type":"something_new"}));
        let mut responses = streams()[2].1.clone();
        responses.insert(1, json!({"type":"response.reasoning_text.delta","delta":"x"}));
        responses.insert(2, json!({"type":"response.web_search_call.searching","output_index":0}));
        responses.insert(3, json!({"type":"response.output_text.annotation.added","annotation":{}}));
        responses.insert(4, json!({"type":"response.something.new"}));
        let gemini = vec![json!({"candidates":[{"content":{"parts":[{"functionCall":{"name":"f"}}]}}]}), native(json!([]))];
        for p in [Protocol::Openai, Protocol::Claude, Protocol::Responses] {
            for (upstream, events, args) in [(Protocol::Claude, &claude, "{\"a\":1}"), (Protocol::Responses, &responses, "{\"a\":\"é\"}"), (Protocol::Gemini, &gemini, "{}")] {
                match convert(p, upstream, events) {
                    Ok(got) if got.is_null() || got["calls"] == json!([["f", args]]) => {}
                    got => bad.push(format!("{upstream:?}→{p:?} {got:?}")),
                }
            }
        }
        assert!(bad.is_empty(), "{}", bad.join("\n"));
    }

    #[test]
    fn a_conversation_can_move_to_another_upstream() {
        let mut bad = Vec::new();
        let all = [api(Protocol::Openai), api(Protocol::Claude), api(Protocol::Responses), provider()];
        let base = [
            (Protocol::Openai, json!({"model":"m","max_tokens":99,"messages":[{"role":"user","content":"a"}]})),
            (Protocol::Claude, json!({"model":"m","max_tokens":99,"messages":[{"role":"user","content":"a"}]})),
            (Protocol::Responses, json!({"model":"m","store":false,"input":[{"role":"user","content":"a"}]})),
        ];
        for (p, first) in base {
            let mut sources = answers();
            // Native answers, as the client keeps them.
            sources.push((p, match p {
                Protocol::Openai => sources[0].1.clone(),
                Protocol::Claude => json!({"content":[{"type":"thinking","thinking":"t","signature":"sig"},{"type":"redacted_thinking","data":"x"},{"type":"text","text":"hé"},{"type":"tool_use","id":"c","name":"f","input":{}}]}),
                _ => json!({"output":[{"type":"reasoning","id":"rs","summary":[],"encrypted_content":"secret"},{"type":"web_search_call","id":"ws","status":"completed"},
                    {"type":"message","id":"m","status":"completed","role":"assistant","phase":"commentary","content":[{"type":"output_text","text":"hé","annotations":[{"type":"url_citation"}],"logprobs":[]}]},{"type":"function_call","id":"fc","call_id":"c","name":"f","arguments":""}]}),
            }));
            for (from, value) in sources {
                let answer = match Output::new(&source(p, first.clone()), from, "fixture") {
                    Some(bridge) => bridge.response(&value).unwrap_or_else(|e| panic!("{from:?}→{p:?} {}", e.message)),
                    None => value,
                };
                let mut next = first.clone();
                let rows = if p == Protocol::Responses { "input" } else { "messages" };
                let rows = next[rows].as_array_mut().unwrap();
                match p {
                    Protocol::Openai => {
                        let message = answer["choices"][0]["message"].clone();
                        let id = message["tool_calls"][0]["id"].clone();
                        rows.extend([message, json!({"role":"tool","tool_call_id":id,"content":"found"})]);
                    }
                    Protocol::Claude => {
                        let id = answer["content"].as_array().unwrap().iter().find_map(|v| v.get("id")).unwrap_or_else(|| panic!("{from:?} {answer}")).clone();
                        rows.extend([json!({"role":"assistant","content":answer["content"]}), json!({"role":"user","content":[{"type":"tool_result","tool_use_id":id,"content":"found"}]})]);
                    }
                    _ => {
                        let output = answer["output"].as_array().unwrap();
                        let id = output.iter().find_map(|v| v.get("call_id")).unwrap().clone();
                        rows.extend(output.iter().cloned());
                        rows.push(json!({"type":"function_call_output","call_id":id,"output":"found"}));
                    }
                }
                for upstream in &all {
                    if upstream.protocol == p { continue }
                    let made = match request(&parsed(p, next.clone()), upstream, "native") {
                        Ok(made) => made.payload,
                        // Signed for another model of the same kind.
                        Err(e) => { bad.push(format!("{p:?} 从 {from:?} 换到 {:?}：{}", upstream.protocol, e.message)); continue }
                    };
                    let text = made.to_string();
                    let ids = |v: &Value| v.as_str().is_none_or(|s| s.len() <= 40);
                    let mut long = false;
                    walk(&made, &mut |k, v| long |= matches!(k, "id" | "tool_call_id" | "call_id" | "tool_use_id") && !ids(v));
                    if !text.contains("hé") && !text.contains("Ready") || !text.contains("found") || long && upstream.protocol != Protocol::Gemini {
                        bad.push(format!("{p:?} 从 {from:?} 换到 {:?}：{text}", upstream.protocol));
                    }
                    for row in made["messages"].as_array().into_iter().flatten().filter(|v| v["role"] == "assistant") {
                        if row["content"].is_null() && row.get("tool_calls").is_none() {
                            bad.push(format!("{p:?} 从 {from:?} 换到 {:?} 有空消息：{text}", upstream.protocol));
                        }
                    }
                }
            }
        }
        assert!(bad.is_empty(), "{}", bad.join("\n"));
    }
    fn walk(value: &Value, see: &mut dyn FnMut(&str, &Value)) {
        match value {
            Value::Object(map) => map.iter().for_each(|(k, v)| { see(k, v); walk(v, see) }),
            Value::Array(list) => list.iter().for_each(|v| walk(v, see)),
            _ => {}
        }
    }

    #[test]
    fn odd_messages_never_end_the_gateway() {
        let upstreams = [api(Protocol::Openai), api(Protocol::Claude), api(Protocol::Responses), provider()];
        let rounds: usize = std::env::var("ROUNDS").ok().and_then(|n| n.parse().ok()).unwrap_or(4000);
        let mut dice = Dice(std::env::var("SEED").ok().and_then(|n| n.parse().ok()).unwrap_or(0x9E37_79B9_7F4A_7C15));
        let mut bad = Vec::new();
        let (requests, streams, answers) = (requests(), streams(), answers());
        for _ in 0..rounds {
            let (p, mut value) = requests[dice.roll(requests.len())].clone();
            for _ in 0..=dice.roll(3) {
                dice.mutate(&mut value);
            }
            bad.extend(survives("request", &|| format!("{p:?} {value}"), || {
                if let Ok(source) = Request::parse(p, value.clone()) {
                    for upstream in &upstreams {
                        let _ = request(&source, upstream, "native");
                    }
                }
            }));
            let (upstream, mut events) = streams[dice.roll(streams.len())].clone();
            let (_, plain) = &requests[dice.roll(requests.len())];
            for _ in 0..=dice.roll(2) {
                let n = dice.roll(events.len());
                match dice.roll(6) {
                    0 => { events.remove(n); }
                    1 => { let e = events[n].clone(); events.insert(dice.roll(n + 1), e); }
                    _ => dice.mutate(&mut events[n]),
                }
                if events.is_empty() { break; }
            }
            let p = [Protocol::Openai, Protocol::Claude, Protocol::Responses][dice.roll(3)];
            let source = source(p, plain.clone());
            bad.extend(survives("stream", &|| format!("{upstream:?}→{p:?} {}", Value::from(events.clone())), || {
                let mut bridge = Output::new(&source, upstream, "fixture");
                let mut usage = crate::sse::Usage::default();
                for e in &events {
                    let Ok(event) = crate::sse::parse(upstream, frame(e)) else { break };
                    if let Some(v) = &event.value {
                        usage.observe(upstream, v);
                    }
                    if let Some(bridge) = &mut bridge
                        && bridge.event_chunks(&event).is_err() { break; }
                }
            }));
            let (upstream, mut value) = answers[dice.roll(answers.len())].clone();
            for _ in 0..=dice.roll(2) {
                dice.mutate(&mut value);
            }
            bad.extend(survives("answer", &|| format!("{upstream:?}→{p:?} {value}"), || {
                crate::sse::Usage::default().observe(upstream, &value);
                crate::sse::error_status(&value);
                if let Some(bridge) = Output::new(&source, upstream, "fixture") {
                    let _ = bridge.response(&value);
                }
            }));
            if bad.len() > 5 {
                break;
            }
        }
        assert!(bad.is_empty(), "{}", bad.join("\n"));
    }
}
