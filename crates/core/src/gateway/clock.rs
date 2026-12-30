//! Serve the hosted Responses clock on the ChatGPT Codex transport.
//! Only the clock declared here is local. The caller owns all other tools.
//! Continuations are pulled by the HTTP body (or WS turn), never detached.
use super::*;
use crate::{oauth, protocol::Request as Inference, stats::TokenUsage};
use std::collections::{HashMap, HashSet, VecDeque};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

const P: Protocol = Protocol::Responses;
const MAX_CLOCK_CALLS: usize = 256;
const MAX_ITEMS: usize = 16384;
const CLOCK: &str = "clock";
const TIME: &str = "curr_time";

fn bad(message: &'static str) -> ApiError {
    ApiError::new(P, 400, "invalid_request_error", message)
}
fn invalid() -> ApiError {
    ApiError::new(P, 502, "api_error", "Invalid upstream persistent response")
}
fn limit() -> ApiError {
    ApiError::response_limit(P)
}
fn too_large() -> ApiError {
    ApiError::new(
        P,
        413,
        "invalid_request_error",
        "Persistent history exceeds the configured request limit",
    )
}
fn expired() -> ApiError {
    bad("The persistent deadline has passed. Send a configuration_update to renew it.")
}
fn utc(epoch: i64) -> String {
    let d = OffsetDateTime::from_unix_timestamp(epoch).expect("validated UTC time");
    format!(
        "{}T{:02}:{:02}:{:02}Z",
        d.date(),
        d.hour(),
        d.minute(),
        d.second()
    )
}
fn parse_time(value: &Value) -> Result<i64, ApiError> {
    value
        .as_str()
        .and_then(|s| OffsetDateTime::parse(s, &Rfc3339).ok())
        .filter(|t| t.offset().is_utc())
        .map(|t| t.unix_timestamp())
        .ok_or_else(|| bad("Expected an RFC 3339 UTC time in persistent history"))
}
fn call_id(item: &Value) -> Result<&str, ApiError> {
    item["call_id"]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 512)
        .ok_or_else(|| bad("Invalid clock call_id"))
}
fn clock_result(id: &str, time: &str) -> Value {
    json!({"type":"function_call_output","call_id":id,"output":time})
}
fn internal(item: &Value) -> bool {
    item["type"] == "function_call" && item["namespace"] == CLOCK && item["name"] == TIME
}

struct Window {
    cutoff: i64,
    reason: Option<&'static str>,
    call_ids: HashSet<String>,
}

impl Window {
    // Convert stateless replay (including WS-expanded histories) back to
    // the same function calls the model saw. Never execute a replayed call.
    fn restore(payload: &mut Value, started_at: i64) -> Result<Self, ApiError> {
        let now = OffsetDateTime::now_utc().unix_timestamp();
        let mut cutoff = None;
        let mut renew = None;
        let mut final_answer = false;
        let mut pending = HashSet::new();
        let mut seen = HashSet::new();
        let mut input = Vec::new();
        let rows = match payload["input"].take() {
            Value::String(s) => vec![
                json!({"type":"message","role":"user","content":[{"type":"input_text","text":s}]}),
            ],
            Value::Array(rows) if rows.len() <= MAX_ITEMS => rows,
            _ => return Err(bad("Invalid persistent input")),
        };
        for mut row in rows {
            match row["type"].as_str() {
                Some("reasoning_deadline") => {
                    let t = parse_time(&row["deadline"])?;
                    if t > now + PERSISTENT_WINDOW.as_secs() as i64 {
                        return Err(bad("The replayed deadline exceeds the 24h window"));
                    }
                    cutoff = Some(t);
                    final_answer = false;
                    renew = None;
                    continue;
                }
                Some("configuration_update")
                    if !row["reasoning"]["experimental"]["persistent"].is_null() =>
                {
                    if row["reasoning"]["experimental"]["persistent"]["deadline"] != "24h"
                        || !row["reasoning"]["effort"].is_null()
                        || row
                            .as_object()
                            .unwrap()
                            .keys()
                            .any(|k| !matches!(k.as_str(), "type" | "reasoning" | "id"))
                    {
                        return Err(bad("Invalid persistent configuration_update"));
                    }
                    renew = Some("updated");
                    continue;
                }
                // A counter can run out while the model is still producing
                // the call. No result or function input exists for that item.
                Some("clock_call") if row["status"] == "incomplete" => continue,
                Some("clock_call") => {
                    let id = call_id(&row)?.to_owned();
                    if !seen.insert(id.clone()) {
                        return Err(bad("Duplicate clock call_id"));
                    }
                    pending.insert(id.clone());
                    row = json!({"type":"function_call","namespace":CLOCK,"name":TIME,"arguments":"{}","call_id":id});
                }
                Some("clock_call_output") => {
                    let id = call_id(&row)?;
                    if !pending.remove(id) {
                        return Err(bad("Unmatched clock result"));
                    }
                    row = clock_result(id, &utc(parse_time(&row["output"])?));
                }
                Some("current_time_reminder") => {
                    // Historical reminders are not instructions. Supply fresh
                    // time below instead of treating client text as trusted.
                    parse_time(&row["current_time"])?;
                    continue;
                }
                Some("function_call") if row["namespace"] == CLOCK => {
                    return Err(bad("Use clock_call items to replay the hosted clock"));
                }
                _ => {}
            }
            if row["role"] == "assistant" {
                final_answer = row["phase"].is_null() || row["phase"] == "final_answer";
                if let Some(map) = row.as_object_mut() {
                    map.remove("internal_chat_message_metadata_passthrough");
                }
            } else if row["role"] == "user" && final_answer && cutoff.is_some() {
                renew.get_or_insert("turn_start");
                final_answer = false;
            }
            input.push(row);
        }
        if !pending.is_empty() {
            return Err(bad("Missing clock_call_output in replayed history"));
        }
        if cutoff.is_none() {
            renew.get_or_insert("activated");
        }
        let cutoff = match (cutoff, renew) {
            (Some(t), None) => t,
            _ => started_at + PERSISTENT_WINDOW.as_secs() as i64,
        };
        if cutoff <= now {
            return Err(expired());
        }
        payload["input"] = Value::Array(input);
        Ok(Self {
            cutoff,
            reason: renew,
            call_ids: seen,
        })
    }
}

fn translate(payload: &mut Value, window: &Window) -> Result<(), ApiError> {
    let tools = payload["tools"]
        .as_array_mut()
        .ok_or_else(|| bad("Expected clock tool"))?;
    if tools.iter().any(|t| t["name"] == CLOCK)
        || tools.iter().filter(|t| t["type"] == CLOCK).count() != 1
    {
        return Err(bad(
            "The hosted clock needs a single, unambiguous clock declaration",
        ));
    }
    let tool = tools.iter_mut().find(|t| t["type"] == CLOCK).unwrap();
    *tool = json!({"type":"namespace","name":CLOCK,"description":"Hosted UTC clock",
        "tools":[{"type":"function","name":TIME,"description":"Read the current UTC time. Returns an RFC 3339 timestamp.",
        "parameters":{"type":"object","properties":{},"additionalProperties":false},"strict":true}]});
    let reasoning = payload["reasoning"].as_object_mut().unwrap();
    let mut experimental = reasoning.remove("experimental").unwrap();
    experimental.as_object_mut().unwrap().remove("persistent");
    if experimental.as_object().is_some_and(|v| !v.is_empty()) {
        reasoning.insert("experimental".into(), experimental);
    }
    reasoning.insert("effort".into(), "disabled".into());
    let instructions = match payload.get("instructions") {
        None | Some(Value::Null) => "",
        Some(Value::String(s)) => s,
        _ => return Err(bad("Invalid instructions")),
    };
    payload["instructions"] = format!(
        "{instructions}\nWork persistently on the user's task until it is complete or the deadline is reached. Verify progress as needed. Finish as soon as the task is complete. The UTC deadline is {}. The current UTC time at request start is {}. Use clock.curr_time to check the time when needed. Waiting for tools counts toward this deadline.",
        utc(window.cutoff), utc(OffsetDateTime::now_utc().unix_timestamp())
    ).into();
    Ok(())
}

pub(super) fn forwarded(headers: &HeaderMap) -> HeaderMap {
    let mut kept = HeaderMap::new();
    for name in [
        "x-codex-turn-metadata",
        "x-codex-turn-state",
        "x-codex-window-id",
        "x-client-request-id",
    ] {
        if let Some(v) = headers
            .get(name)
            .filter(|v| v.len() <= 4096 && !v.is_empty())
        {
            kept.insert(name, v.clone());
        }
    }
    kept
}

pub(super) struct Session {
    gateway: Arc<Gateway>,
    candidate: Candidate,
    request_id: String,
    session: Option<String>,
    headers: HeaderMap,
    request: Inference,
    remaining_tools: Option<Value>,
    generation: Option<[u8; 32]>,
    public_fields: Value,
    window: Window,
    deadline: Instant,
    response_id: Option<String>,
    created: Option<Value>,
    sequence: usize,
    calls: usize,
    output: Vec<Value>,
    round: Round,
    pending: VecDeque<sse::Event>,
    // Hold the last upstream envelope until a continuation actually starts.
    resume: Option<Value>,
    // Sum reasoning details separately; they are already part of output_tokens.
    reasoning: Option<u64>,
}

#[derive(Default)]
struct Round {
    items: ws::Items,
    clocks: HashMap<usize, String>,
    added: HashSet<usize>,
    done: HashSet<usize>,
    reasoning: Option<u64>,
}

impl Session {
    pub(super) fn new(
        gateway: Arc<Gateway>,
        candidate: &Candidate,
        source: &Inference,
        request_id: &str,
        session: Option<&str>,
        headers: &HeaderMap,
        started_at: i64,
        deadline: Instant,
    ) -> Result<Box<Self>, ApiError> {
        let mut payload = source.payload.clone();
        let mut public_fields = json!({
            "model":source.model, "tools":payload["tools"], "reasoning":payload["reasoning"],
            "tool_choice":payload.get("tool_choice").cloned().unwrap_or_else(|| json!("auto")),
            "instructions":payload["instructions"]
        });
        if let Some(max) = payload.get("max_output_tokens") {
            if !max.as_u64().is_some_and(|n| n >= 16) {
                return Err(bad("ChatGPT requires max_output_tokens of at least 16"));
            }
            public_fields["max_output_tokens"] = max.clone();
        }
        payload["model"] = candidate.route.upstream_model.clone().into();
        // Never reflect MCP credentials from the original tool declaration.
        if let Some(tools) = public_fields["tools"].as_array_mut() {
            for tool in tools.iter_mut().filter(|t| t["type"] == "mcp") {
                if let Some(fields) = tool.as_object_mut() {
                    fields.remove("authorization");
                    fields.remove("headers");
                }
            }
        }
        if !fits_json_limit(&public_fields, MAX_RESPONSE - 2048) {
            return Err(too_large());
        }
        let window = Window::restore(&mut payload, started_at)?;
        translate(&mut payload, &window)?;
        // Codex accepts "required" but rejects selecting a namespaced
        // function by name. Restrict only the first step to the hosted tool.
        let remaining_tools = if payload["tool_choice"]["type"] == CLOCK {
            let only = payload["tools"]
                .as_array()
                .unwrap()
                .iter()
                .find(|t| t["type"] == "namespace" && t["name"] == CLOCK)
                .unwrap()
                .clone();
            payload["tool_choice"] = "required".into();
            Some(std::mem::replace(&mut payload["tools"], json!([only])))
        } else {
            None
        };
        let request = Inference::parse(P, payload)?;
        Ok(Box::new(Self {
            gateway,
            candidate: candidate.clone(),
            request_id: request_id.into(),
            session: session.map(str::to_owned),
            headers: forwarded(headers),
            request,
            remaining_tools,
            generation: None,
            public_fields,
            window,
            deadline,
            response_id: None,
            created: None,
            sequence: 0,
            calls: 0,
            output: Vec::new(),
            round: Round::default(),
            pending: VecDeque::new(),
            resume: None,
            reasoning: Some(0),
        }))
    }

    pub(super) async fn prepare(&self, credential: &oauth::Credential) -> Result<Value, ApiError> {
        let limit = self.gateway.config.settings.max_request_mib * 1024 * 1024;
        if !fits_json_limit(&self.request.payload, limit) {
            return Err(too_large());
        }
        if let Some(adapter) = self
            .gateway
            .plugins
            .as_ref()
            .and_then(|p| p.adapter(&self.candidate.provider))
        {
            return adapter
                .adapt(
                    &self.request,
                    Operation::Inference,
                    &self.candidate.route.upstream_model,
                    Some(credential),
                    &self.request_id,
                    self.session.as_deref(),
                    limit,
                )
                .await;
        }
        let body = oauth::inference::prepare_body(
            credential.kind,
            true,
            None,
            self.request.stream,
            &self.request_id,
            self.session.as_deref(),
            self.request.payload.clone(),
        )
        .map_err(|message| ApiError::new(P, 400, "invalid_request_error", message))?;
        if !fits_json_limit(&body, limit) {
            return Err(too_large());
        }
        Ok(body)
    }

    pub(super) fn state_header(&mut self, response: &reqwest::Response) {
        if let Some(state) = response
            .headers()
            .get("x-codex-turn-state")
            .filter(|v| !v.is_empty() && v.len() <= 4096)
        {
            self.headers.insert("x-codex-turn-state", state.clone());
        }
    }

    fn expired(&self) -> bool {
        OffsetDateTime::now_utc().unix_timestamp() >= self.window.cutoff
    }

    pub(super) fn check_start(&self) -> Result<(), ApiError> {
        if self.expired() {
            Err(expired())
        } else {
            Ok(())
        }
    }

    async fn send(&mut self, flight: &mut InFlight) -> Result<Option<reqwest::Response>, ApiError> {
        let accounts = self.gateway.accounts.as_ref().ok_or_else(invalid)?;
        let provider = &self.candidate.provider;
        let id = provider.oauth_account.as_deref().ok_or_else(invalid)?;
        let mut refreshed = false;
        loop {
            if self.expired() {
                return Ok(None);
            }
            self.gateway.responses.refresh_grants(&self.gateway).await?;
            let credential = accounts.inference_access(id).await.map_err(|_| {
                ApiError::new(
                    P,
                    503,
                    "account_unavailable_error",
                    "Clock continuation account unavailable",
                )
            })?;
            if !credential.chatgpt_codex {
                return Err(ApiError::new(
                    P,
                    503,
                    "account_unavailable_error",
                    "Clock continuation account changed",
                ));
            }
            let body = self.prepare(&credential).await?;
            let request = oauth::inference::prepared(
                &self.gateway.client,
                provider,
                &self.request,
                &credential,
                self.session.as_deref(),
                body,
            )?
            .headers(self.headers.clone());
            // Preparing the next step can take time (including token refresh).
            // An in-progress step may finish late, but a new one must not start.
            if self.expired() {
                return Ok(None);
            }
            self.gateway
                .responses
                .before_send(&self.gateway, flight.sending_meter(!refreshed, refreshed))
                .await?;
            if self.expired() {
                return Ok(None);
            }
            let (client, request) = request.build_split();
            let request = request.map_err(|_| upstream_error(P, 502))?;
            self.generation = Some(credential.generation);
            if !refreshed {
                // A disconnect while awaiting headers leaves this round unknown.
                flight.begin_clock_round();
            } else {
                flight.retry_clock_round();
            }
            let response = client
                .execute(request)
                .await
                .map_err(|e| upstream_error(P, if e.is_timeout() { 504 } else { 502 }))?;
            if response.status().as_u16() == 401
                && !refreshed
                && !self.expired()
                && self
                    .gateway
                    .responses
                    .refresh_grants(&self.gateway)
                    .await
                    .is_ok()
                && accounts
                    .recover_rejected(id, credential.generation)
                    .await
                    .unwrap_or(false)
            {
                // Only replay a rejected, unstarted step on this same account.
                refreshed = true;
                continue;
            }
            if !response.status().is_success() {
                let mut error = upstream_error(P, response.status().as_u16());
                error.retry_after = response
                    .headers()
                    .get("retry-after")
                    .and_then(|s| s.to_str().ok())
                    .and_then(parse_retry_after);
                return Err(error);
            }
            return Ok(Some(response));
        }
    }

    fn emit(&mut self, mut value: Value, terminal: bool) -> Result<(), ApiError> {
        value["sequence_number"] = self.sequence.into();
        self.sequence += 1;
        if let Some(response_id) = value.get_mut("response_id") {
            *response_id = json!(self.response_id);
        }
        let kind = value["type"]
            .as_str()
            .filter(|s| {
                !s.is_empty()
                    && s.len() <= 128
                    && s.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
            })
            .ok_or_else(invalid)?;
        // Native upstream frames are bounded by the SSE parser. A local
        // completed envelope can combine output from many such frames.
        if !fits_json_limit(&value, MAX_RESPONSE - 1024) {
            return Err(limit());
        }
        let raw = Bytes::from(format!("event: {kind}\ndata: {value}\n\n"));
        self.pending.push_back(sse::Event {
            raw,
            value: Some(value),
            terminal,
            meaningful: true,
            error_status: None,
        });
        Ok(())
    }

    fn lifecycle(&mut self, response: &mut Value) -> Result<(), ApiError> {
        if self.response_id.is_none() {
            self.response_id = Some(
                response["id"]
                    .as_str()
                    .filter(|s| !s.is_empty() && s.len() <= 512)
                    .ok_or_else(invalid)?
                    .to_owned(),
            );
            self.created = response.get("created_at").cloned();
        }
        response["id"] = json!(self.response_id);
        if let Some(created) = &self.created {
            response["created_at"] = created.clone();
        }
        for (key, value) in self.public_fields.as_object().unwrap() {
            response[key] = value.clone();
        }
        Ok(())
    }

    fn timing(&mut self, item: Value) -> Result<(), ApiError> {
        let index = self.output.len();
        if index >= MAX_ITEMS {
            return Err(limit());
        }
        for ty in ["response.output_item.added", "response.output_item.done"] {
            self.emit(json!({"type":ty,"output_index":index,"item":item}), false)?;
        }
        self.output.push(item);
        Ok(())
    }

    fn start(&mut self) -> Result<(), ApiError> {
        if !self.output.is_empty() {
            return Ok(());
        }
        if let Some(reason) = self.window.reason {
            self.timing(
                json!({"type":"reasoning_deadline","id":format!("rd_{}", self.request_id),
                "deadline":utc(self.window.cutoff),"reason":reason}),
            )?;
        }
        self.timing(
            json!({"type":"current_time_reminder","id":format!("ctr_{}",self.request_id),
            "current_time":utc(OffsetDateTime::now_utc().unix_timestamp())}),
        )?;
        Ok(())
    }

    fn clock_item(&self, index: usize, id: &str) -> Value {
        json!({"type":"clock_call","id":format!("cc_{}_{index}",self.request_id),"call_id":id})
    }

    fn public_usage(&self, usage: TokenUsage) -> Value {
        let total = usage
            .input
            .zip(usage.output)
            .and_then(|(a, b)| a.checked_add(b));
        if usage.input.is_none() && usage.output.is_none() {
            return Value::Null;
        }
        json!({"input_tokens":usage.input,"input_tokens_details":{"cached_tokens":usage.cache_read},
            "output_tokens":usage.output,"output_tokens_details":{"reasoning_tokens":self.reasoning},
            "total_tokens":total})
    }

    // Overlapping streamed items keep their relative slots. A clock call
    // occupies its original slot; its result follows this round's items.
    fn process(&mut self, event: sse::Event, usage: TokenUsage) -> Result<(), ApiError> {
        if event.error_status.is_some() {
            self.pending.push_back(event);
            return Ok(());
        }
        let Some(mut value) = event.value else {
            return Ok(());
        };
        if let Some(n) = value
            .pointer("/response/usage/output_tokens_details/reasoning_tokens")
            .or_else(|| value.pointer("/usage/output_tokens_details/reasoning_tokens"))
            .and_then(Value::as_u64)
        {
            self.round.reasoning = Some(n.max(self.round.reasoning.unwrap_or_default()));
        }
        match value["type"].as_str().unwrap_or("") {
            "response.created" | "response.queued" | "response.in_progress" => {
                if self.calls == 0 {
                    self.lifecycle(&mut value["response"])?;
                    self.emit(value, false)?;
                }
                return Ok(());
            }
            "response.completed" | "response.incomplete" => {
                self.start()?;
                return self.complete(value, usage);
            }
            _ => {}
        }
        self.start()?;
        if let Some(index) = value.get("output_index") {
            let i = index
                .as_u64()
                .filter(|&n| n < MAX_ITEMS as u64)
                .ok_or_else(invalid)? as usize;
            let offset = self.output.len() + i;
            if offset >= MAX_ITEMS {
                return Err(limit());
            }
            let added = value["type"] == "response.output_item.added";
            let done = value["type"] == "response.output_item.done";
            if added || done {
                if added && !self.round.added.insert(i) {
                    return Err(invalid());
                }
                let item = &value["item"];
                let public = if internal(item) {
                    let id = call_id(item).map_err(|_| invalid())?;
                    if self
                        .round
                        .clocks
                        .insert(i, id.to_owned())
                        .is_some_and(|prior| prior != id)
                    {
                        return Err(invalid());
                    }
                    Some(self.clock_item(offset, id))
                } else {
                    if self.round.clocks.contains_key(&i) || item["namespace"] == CLOCK {
                        return Err(invalid());
                    }
                    None
                };
                if done {
                    if !self.round.done.insert(i) {
                        return Err(invalid());
                    }
                    self.round.items.record_ref(&value);
                }
                if let Some(mut item) = public {
                    if done && self.round.added.insert(i) {
                        self.emit(json!({"type":"response.output_item.added","output_index":offset,"item":item}), false)?;
                    }
                    if done && value["item"]["status"] == "incomplete" {
                        item["status"] = "incomplete".into();
                    }
                    value["item"] = item;
                } else if let Some(map) = value["item"].as_object_mut() {
                    map.remove("internal_chat_message_metadata_passthrough");
                }
            } else if self.round.clocks.contains_key(&i) {
                // The internal function's argument stream isn't a public tool.
                return Ok(());
            }
            value["output_index"] = offset.into();
        }
        self.emit(value, false)
    }

    fn complete(&mut self, mut event: Value, usage: TokenUsage) -> Result<(), ApiError> {
        let round = std::mem::take(&mut self.round);
        round.items.finish(&mut event).ok_or_else(invalid)?;
        self.reasoning = self
            .reasoning
            .zip(round.reasoning)
            .and_then(|(a, b)| a.checked_add(b));
        let response = &mut event["response"];
        self.lifecycle(response)?;
        let Value::Array(mut items) = response["output"].take() else {
            return Err(invalid());
        };
        let completed = response["status"] == "completed";
        if self.output.len() + items.len() > MAX_ITEMS
            || round.clocks.keys().any(|i| *i >= items.len())
        {
            return Err(invalid());
        }
        let mut external = false;
        let mut results = Vec::new();
        for (i, item) in items.iter_mut().enumerate() {
            if let Some(map) = item.as_object_mut() {
                map.remove("internal_chat_message_metadata_passthrough");
            }
            if internal(item) {
                let id = call_id(item).map_err(|_| invalid())?;
                if !self.window.call_ids.insert(id.to_owned())
                    || round.clocks.get(&i).is_some_and(|s| s != id)
                {
                    return Err(invalid());
                }
                let valid = !item["status"].as_str().is_some_and(|s| s != "completed")
                    && item["arguments"]
                        .as_str()
                        .and_then(|s| serde_json::from_str::<Value>(s).ok())
                        == Some(json!({}));
                if completed && !valid {
                    return Err(invalid());
                }
                if self.calls >= MAX_CLOCK_CALLS {
                    return Err(ApiError::new(
                        P,
                        400,
                        "clock_limit",
                        "Clock call limit reached for this response",
                    ));
                }
                let index = self.output.len();
                let mut out = self.clock_item(index, id);
                if !valid {
                    out["status"] = "incomplete".into();
                }
                if !round.added.contains(&i) {
                    self.emit(json!({"type":"response.output_item.added","output_index":index,"item":out}), false)?;
                }
                if !round.done.contains(&i) {
                    self.emit(
                        json!({"type":"response.output_item.done","output_index":index,"item":out}),
                        false,
                    )?;
                }
                self.output.push(out);
                if !valid {
                    continue;
                }
                self.calls += 1;
                let now = utc(OffsetDateTime::now_utc().unix_timestamp());
                results.push(clock_result(id, &now));
            } else {
                if round.clocks.contains_key(&i) || item["namespace"] == CLOCK {
                    return Err(invalid());
                }
                external |= matches!(
                    item["type"].as_str(),
                    Some(
                        "function_call"
                            | "custom_tool_call"
                            | "computer_call"
                            | "mcp_approval_request"
                            | "local_shell_call"
                            | "shell_call"
                            | "apply_patch_call"
                    )
                ) || (item["type"] == "tool_search_call"
                    && item["execution"] == "client");
                self.output.push(item.clone());
            }
        }
        for result in &results {
            self.timing(json!({"type":"clock_call_output","id":format!("cco_{}_{}",self.request_id,self.output.len()),
                "call_id":result["call_id"],"output":result["output"]}))?;
        }
        if completed && !external && !results.is_empty() {
            if self.expired() {
                return self.finish(event, usage, Some("reasoning_deadline_exceeded"));
            }
            // Stop before another paid continuation if the material already
            // produced cannot fit into a single deliverable response.
            if json_size(&(&event, &self.output), MAX_RESPONSE - 2048).is_none() {
                return Err(limit());
            }
            // The Codex adapter and endpoint require at least 16 tokens.
            // Never round up a remainder or reset the caller's total budget.
            if let Some(max) = self.public_fields["max_output_tokens"].as_u64() {
                let Some(left) = usage
                    .output
                    .and_then(|n| max.checked_sub(n))
                    .filter(|n| *n >= 16)
                else {
                    return self.finish(event, usage, Some("max_output_tokens"));
                };
                self.request.payload["max_output_tokens"] = left.into();
            }
            if let Some(tools) = self.remaining_tools.take() {
                self.request.payload["tools"] = tools;
            }
            let payload = &mut self.request.payload;
            if payload["tool_choice"] == "required" {
                payload["tool_choice"] = "auto".into();
            }
            let history = payload["input"].as_array_mut().ok_or_else(invalid)?;
            if history.len() + items.len() + results.len() > MAX_ITEMS {
                return Err(too_large());
            }
            history.extend(items);
            history.extend(results);
            self.resume = Some(event);
            return Ok(());
        }
        self.finish(event, usage, None)
    }

    fn finish(
        &mut self,
        mut event: Value,
        usage: TokenUsage,
        reason: Option<&str>,
    ) -> Result<(), ApiError> {
        if let Some(reason) = reason {
            event["response"]["status"] = "incomplete".into();
            event["response"]["incomplete_details"] = json!({"reason":reason});
            event["type"] = "response.incomplete".into();
        }
        event["response"]["output"] = Value::Array(std::mem::take(&mut self.output));
        event["response"]["usage"] = self.public_usage(usage);
        self.emit(event, true)
    }
}

// A single pull path for streaming, buffered Responses and WebSocket.
// Usage is observed exactly once on each original upstream frame.
pub(super) struct Reader {
    source: sse::Reader,
    pub(super) capture: Option<background::Capture>,
    pub(super) first_heartbeat: Option<Instant>,
    clock: Option<Box<Session>>,
    pub(super) produced: bool,
    protocol: Protocol,
}

impl Reader {
    pub(super) fn new(
        source: sse::Reader,
        protocol: Protocol,
        clock: Option<Box<Session>>,
        flight: &mut InFlight,
    ) -> Self {
        if clock.is_some() {
            flight.begin_clock_round();
        }
        Self {
            source,
            capture: None,
            first_heartbeat: None,
            clock,
            produced: false,
            protocol,
        }
    }

    pub(super) fn generation(&self) -> Option<[u8; 32]> {
        self.clock.as_ref().and_then(|c| c.generation)
    }

    pub(super) async fn next(
        &mut self,
        flight: &mut InFlight,
    ) -> Result<Option<sse::Event>, ApiError> {
        let mut next = self.pull(flight).await?;
        if let (Some(capture), Some(event)) = (&mut self.capture, &mut next) {
            capture.observe(event)?;
        }
        Ok(next)
    }

    async fn pull(&mut self, flight: &mut InFlight) -> Result<Option<sse::Event>, ApiError> {
        loop {
            if let Some(clock) = &mut self.clock {
                if clock.gateway.shutdown.is_cancelled() {
                    return Err(ApiError::new(P, 503, "api_error", "Gateway is stopping"));
                }
                if Instant::now() >= clock.deadline {
                    return Err(upstream_error(P, 504));
                }
                if let Some(frame) = clock.pending.pop_front() {
                    return Ok(Some(frame));
                }
                if let Some(envelope) = clock.resume.take() {
                    let stop = clock.gateway.shutdown.clone();
                    let deadline = clock.deadline.min(
                        Instant::now()
                            + Duration::from_secs(
                                clock.gateway.config.settings.request_timeout_secs,
                            ),
                    );
                    let response = tokio::select! {
                        _=stop.cancelled()=>return Err(ApiError::new(P,503,"api_error","Gateway is stopping")),
                        result=timeout_at(deadline,clock.send(flight))=>result.map_err(|_|upstream_error(P,504))??,
                    };
                    let Some(response) = response else {
                        clock.finish(
                            envelope,
                            flight.clock_usage(),
                            Some("reasoning_deadline_exceeded"),
                        )?;
                        continue;
                    };
                    clock.state_header(&response);
                    self.source =
                        sse::Reader::new(response, P, clock.deadline, PERSISTENT_WINDOW, stop);
                }
            }
            // Wait for an ordinary first event if it arrives promptly.
            // Once upstream accepted the SSE request, a silent model must
            // not leave an HTTP proxy waiting hours for response headers.
            // Time out only a source read, never a continuation send.
            let next = if let Some(at) = self.first_heartbeat {
                let received = if Instant::now() >= at {
                    None
                } else {
                    timeout_at(at, self.source.next()).await.ok()
                };
                let Some(received) = received else {
                    self.first_heartbeat = None;
                    return Ok(Some(sse::Event {
                        raw: Bytes::from_static(b": keep-alive\n\n"),
                        value: None,
                        terminal: false,
                        meaningful: true,
                        error_status: None,
                    }));
                };
                received
            } else {
                self.source.next().await
            };
            self.produced |= self.source.produced;
            let Some(event) = next? else {
                return Ok(None);
            };
            if let Some(value) = &event.value {
                flight.observe_usage(self.protocol, value);
            }
            let Some(clock) = &mut self.clock else {
                return Ok(Some(event));
            };
            let usage = if event.terminal {
                flight.clock_usage()
            } else {
                TokenUsage::default()
            };
            clock.process(event, usage)?;
        }
    }
}
