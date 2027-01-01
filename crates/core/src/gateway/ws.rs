//! Responses WebSocket transport. Non-stored history stays on this socket.
//! Explicitly stored ChatGPT responses can be resumed across connections.
//! Every real turn goes through the same live inference path as HTTP.
use super::*;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use std::collections::{BTreeMap, HashSet};
use tokio::sync::OwnedSemaphorePermit;

const CONNECTIONS: usize = 32;
const HISTORY_BYTES: usize = 64 * 1024 * 1024;
const P: Protocol = Protocol::Responses;

#[derive(Clone)]
pub(super) struct Connections {
    slots: Arc<Semaphore>,
    history: Arc<Semaphore>,
}
impl Default for Connections {
    fn default() -> Self {
        Self {
            slots: Arc::new(Semaphore::new(CONNECTIONS)),
            history: Arc::new(Semaphore::new(HISTORY_BYTES)),
        }
    }
}
impl Connections {
    pub async fn drain(self) {
        // Upgrades outlive hyper's HTTP connections. Wait for in-flight
        // guards to account for cancelled turns before the final usage flush.
        let _ = self.slots.acquire_many(CONNECTIONS as u32).await;
    }
}

pub(super) async fn upgrade(
    State(live): State<Live>,
    Extension(pool): Extension<Connections>,
    axum::extract::ConnectInfo(activity): axum::extract::ConnectInfo<transport::Activity>,
    service: Option<Extension<Arc<Service>>>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Result<Response, ApiError> {
    let current = live.0.read().unwrap().clone();
    let service = service.map(|s| s.0);
    let client = current.authorize(&headers, P, service.as_deref()).await?;
    let slot = pool.slots.try_acquire_owned().map_err(|_| {
        ApiError::new(
            P,
            429,
            "rate_limit_error",
            "WebSocket connection limit reached",
        )
    })?;
    let mut kept = HeaderMap::new();
    for name in [
        "authorization",
        "x-api-key",
        "x-goog-api-key",
        "x-session-id",
        "session_id",
        "session-id",
        "x-codex-turn-metadata",
        "x-codex-turn-state",
        "x-codex-window-id",
        "x-client-request-id",
    ] {
        if let Some(value) = headers.get(name) {
            kept.insert(name, value.clone());
        }
    }
    if !["x-session-id", "session_id", "session-id"]
        .iter()
        .any(|name| kept.contains_key(*name))
    {
        let id = crate::config::random_id(16).map_err(|_| unavailable())?;
        kept.insert("x-session-id", request_id_header(&id));
    }
    let limit = current.config.settings.max_request_mib * 1024 * 1024;
    let shutdown = current.shutdown.clone();
    let session = Session {
        live,
        service,
        client,
        headers: kept,
        budget: pool.history,
        last: None,
    };
    let mut response = upgrade
        .max_frame_size(limit)
        .max_message_size(limit)
        .write_buffer_size(0)
        .max_write_buffer_size(34 * 1024 * 1024)
        .on_upgrade(move |socket| async move {
            let _slot = slot;
            let _active = activity.enter();
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => (),
                _ = session.run(socket) => (),
            }
        });
    if let Some(state) = headers
        .get("x-codex-turn-state")
        .filter(|s| s.len() <= 4096)
    {
        response
            .headers_mut()
            .insert("x-codex-turn-state", state.clone());
    }
    Ok(response)
}

struct Session {
    live: Live,
    service: Option<Arc<Service>>,
    client: String,
    headers: HeaderMap,
    budget: Arc<Semaphore>,
    last: Option<History>,
}
struct History {
    id: String,
    origin: Option<background::Parent>,
    // Retain compact JSON only, and never a partial transcript. A missing
    // buffer requires an explicit full replay from the client.
    data: Option<Transcript>,
}

// Keep the input and the completed output as separate compact fragments.
// This lets the parsed request move into the normal gateway unchanged.
struct Transcript {
    input: Vec<u8>,
    items: usize,
    output: Vec<u8>,
    permit: OwnedSemaphorePermit,
}
// Settings retained only for an explicit continuation on this connection.
// Never start another hosted clock phase from a previous deadline.
const TURN_SETTINGS: &[&str] = &[
    "instructions", "tools", "reasoning", "text", "tool_choice", "parallel_tool_calls",
];

fn inherit_settings(obj: &mut serde_json::Map<String, Value>, old: &mut Value) {
    let new_tools = obj.contains_key("tools");
    for &key in TURN_SETTINGS {
        if obj.contains_key(key)
            || (key == "tool_choice" && new_tools)
            || (key == "reasoning" && obj.contains_key("reasoning_effort"))
        {
            continue;
        }
        if let Some(value) = old.get_mut(key) {
            obj.insert(key.to_owned(), value.take());
        }
    }
}

impl Transcript {
    fn capture(request: &Value, budget: &Arc<Semaphore>, cap: usize) -> Option<Self> {
        let mut fields: BTreeMap<_, _> = request
            .as_object()?
            .iter()
            .filter(|(k, _)| matches!(k.as_str(), "model" | "input") || TURN_SETTINGS.contains(&k.as_str()))
            .map(|(k, v)| (k.as_str(), v))
            .collect();
        if crate::protocol::persistent_reasoning(request) {
            fields.remove("reasoning");
        }
        let mut safe_tools;
        if let Some(tools) = request["tools"].as_array()
            && tools.iter().any(|t| t["type"] == "mcp" && (t.get("authorization").is_some() || t.get("headers").is_some()))
        {
            safe_tools = request["tools"].clone();
            for tool in safe_tools.as_array_mut()?.iter_mut().filter(|t| t["type"] == "mcp") {
                if let Some(m) = tool.as_object_mut() {
                    m.remove("authorization");
                    m.remove("headers");
                }
            }
            fields.insert("tools", &safe_tools);
        }
        let size = json_size(&fields, cap)?;
        let permit = budget.clone().try_acquire_many_owned(size as u32).ok()?;
        let mut input = Vec::with_capacity(size);
        serde_json::to_writer(&mut input, &fields).ok()?;
        Some(Self {
            input,
            items: request["input"].as_array()?.len(),
            output: Vec::new(),
            permit,
        })
    }

    fn complete(
        mut self,
        mut items: Vec<Value>,
        budget: &Arc<Semaphore>,
        cap: usize,
    ) -> Option<Self> {
        if self.items + items.len() > 16384 {
            return None;
        }
        if items.is_empty() {
            return Some(self);
        }
        for item in &mut items {
            if let Some(obj) = item.as_object_mut() {
                obj.remove("internal_chat_message_metadata_passthrough");
            }
        }
        let size = json_size(&items, cap.checked_sub(self.input.len())?)?;
        self.permit
            .merge(budget.clone().try_acquire_many_owned(size as u32).ok()?);
        self.output = Vec::with_capacity(size);
        serde_json::to_writer(&mut self.output, &items).ok()?;
        Some(self)
    }
}

fn invalid(msg: &'static str) -> ApiError {
    ApiError::new(P, 400, "invalid_request_error", msg)
}
fn unavailable() -> ApiError {
    ApiError::new(P, 503, "api_error", "Cannot prepare the WebSocket turn")
}
pub(super) fn missing() -> ApiError {
    ApiError::new(
        P,
        409,
        "previous_response_not_found",
        "Send full input or use a stored response ID belonging to this client",
    )
}
enum End {
    Closed,
    Error(ApiError),
    Interrupted(String),
}
impl From<ApiError> for End {
    fn from(e: ApiError) -> Self {
        Self::Error(e)
    }
}

async fn send(socket: &mut WebSocket, value: &Value) -> Result<(), End> {
    let payload = value.to_string();
    // Give large final frames time to drain on a slow but progressing
    // link. The transport still cuts off 30 seconds of stalled writes.
    let allowance = (payload.len() as u64 / (128 * 1024)).min(240);
    let message = Message::Text(payload.into());
    timeout(Duration::from_secs(15 + allowance), socket.send(message))
        .await
        .map_err(|_| End::Closed)?
        .map_err(|_| End::Closed)
}
async fn send_error(socket: &mut WebSocket, err: ApiError) -> Result<(), End> {
    let mut event = err.payload();
    event["type"] = "error".into();
    event["status"] = err.status.as_u16().into();
    if let Some(secs) = err.retry_after {
        event["headers"] = json!({"Retry-After":secs.to_string()});
    }
    send(socket, &event).await
}

fn frame(msg: Message, limit: usize) -> Result<Option<Value>, ApiError> {
    let bytes: &[u8] = match &msg {
        Message::Text(text) => text.as_bytes(),
        Message::Binary(bytes) => bytes,
        _ => return Ok(None),
    };
    if bytes.len() > limit {
        return Err(ApiError::new(
            P,
            413,
            "invalid_request_error",
            "WebSocket input exceeds the configured limit",
        ));
    }
    let value =
        serde_json::from_slice::<Value>(bytes).map_err(|_| invalid("Expected a JSON object"))?;
    if !value.is_object() {
        return Err(invalid("Expected a JSON object"));
    }
    Ok(Some(value))
}

// Keep one probe state for the entire turn. The gateway's internal
// keep-alive comments (and busy output) are not signs of a live client.
struct TurnProbe {
    next: Instant,
    waiting: bool,
}
impl TurnProbe {
    fn new() -> Self {
        Self {
            next: Instant::now() + Duration::from_secs(30),
            waiting: false,
        }
    }
    async fn ping(&mut self, socket: &mut WebSocket) -> Result<(), End> {
        if self.waiting {
            return Err(End::Closed);
        }
        timeout(
            Duration::from_secs(15),
            socket.send(Message::Ping(Bytes::from_static(b"kurouter"))),
        )
        .await
        .map_err(|_| End::Closed)?
        .map_err(|_| End::Closed)?;
        self.waiting = true;
        self.next = Instant::now() + Duration::from_secs(90);
        Ok(())
    }
}

// Read control messages while the upstream is starting or streaming. Dropping
// the future on disconnect releases the ordinary HTTP request and its permit.
async fn during<T>(
    socket: &mut WebSocket,
    probe: &mut TurnProbe,
    current_id: Option<&str>,
    pending: impl std::future::Future<Output = T>,
) -> Result<T, End> {
    tokio::pin!(pending);
    loop {
        // A large in-progress write can outlast the probe timeout while
        // the matching Pong is already queued. Read it before disconnecting.
        let msg = if probe.waiting && Instant::now() >= probe.next {
            timeout(Duration::from_millis(250), socket.recv())
                .await
                .map_err(|_| End::Closed)?
        } else {
            tokio::select! {
                ready = &mut pending => return Ok(ready),
                _ = tokio::time::sleep_until(probe.next) => {
                    if !probe.waiting { probe.ping(socket).await?; }
                    continue;
                },
                msg = socket.recv() => msg,
            }
        };
        let Some(Ok(msg)) = msg else {
            return Err(End::Closed);
        };
        if matches!(msg, Message::Close(_)) {
            return Err(End::Closed);
        }
        if let Message::Pong(bytes) = &msg
            && probe.waiting
            && bytes.as_ref() == b"kurouter"
        {
            *probe = TurnProbe::new();
            continue;
        }
        if probe.waiting && Instant::now() >= probe.next {
            return Err(End::Closed);
        }
        let event = match frame(msg, 64 * 1024) {
            Ok(None) => continue,
            Ok(Some(event)) => event,
            Err(e) => {
                send_error(socket, e).await?;
                continue;
            }
        };
        let cancel = event["type"] == "response.cancel";
        if !cancel && event["type"] != "response.interrupt" {
            send_error(
                socket,
                ApiError::new(
                    P,
                    409,
                    "response_in_progress",
                    "Wait for the active response to finish",
                ),
            )
            .await?;
            continue;
        }
        let requested = event["response_id"].as_str();
        if !(cancel && event.get("response_id").is_none())
            && (current_id.is_none() || requested != current_id)
        {
            send_error(socket, missing()).await?;
            continue;
        }
        return match current_id {
            Some(id) => Err(End::Interrupted(id.into())),
            None => Err(End::Error(ApiError::new(
                P,
                409,
                "response_cancelled",
                "Response cancelled",
            ))),
        };
    }
}

impl Session {
    async fn run(mut self, mut socket: WebSocket) -> Result<(), End> {
        loop {
            let deadline = Instant::now() + Duration::from_secs(300);
            let msg = loop {
                match timeout_at(deadline, socket.recv()).await {
                    Ok(Some(Ok(Message::Ping(_) | Message::Pong(_)))) => continue,
                    Ok(Some(Ok(m))) if !matches!(m, Message::Close(_)) => break m,
                    _ => return Ok(()),
                }
            };
            let gateway = self.live.0.read().unwrap().clone();
            // A revoked or reassigned client must not resume the old history,
            // including a local generate:false prewarm.
            let identity = gateway
                .authorize(&self.headers, P, self.service.as_deref())
                .await;
            match identity {
                Ok(id) if id == self.client => {}
                Err(e) if e.status.as_u16() == 503 => {
                    send_error(&mut socket, e).await?;
                    continue;
                }
                _ => {
                    send_error(
                        &mut socket,
                        ApiError::new(
                            P,
                            401,
                            "authentication_error",
                            "Gateway access is no longer valid",
                        ),
                    )
                    .await?;
                    return Ok(());
                }
            }
            let limit = gateway.config.settings.max_request_mib * 1024 * 1024;
            // The client may leave or cancel while it waits for its turn.
            let mut probe = TurnProbe::new();
            let place = gateway.queue(P, self.service.as_deref());
            let permit = match during(&mut socket, &mut probe, None, place).await? {
                Ok(permit) => permit,
                Err(e) => {
                    send_error(&mut socket, e).await?;
                    continue;
                }
            };
            let result = match frame(msg, limit) {
                Ok(Some(frame)) => self.turn(&mut socket, gateway, frame, limit, permit).await,
                Ok(None) => continue,
                Err(e) => Err(End::Error(e)),
            };
            match result {
                Ok(()) => (),
                Err(End::Closed) => return Ok(()),
                Err(End::Error(e)) => send_error(&mut socket, e).await?,
                Err(End::Interrupted(id)) => {
                    send(
                        &mut socket,
                        &json!({"type":"response.incomplete","response":{
                        "id":id,"object":"response","status":"incomplete","output":[],
                        "incomplete_details":{"reason":"interrupted"}}}),
                    )
                    .await?;
                }
            }
        }
    }

    fn prepare(
        &self,
        mut frame: Value,
        limit: usize,
        registry: &background::Registry,
    ) -> Result<(Value, bool, Option<background::Parent>), ApiError> {
        let obj = frame
            .as_object_mut()
            .ok_or_else(|| invalid("Expected an object"))?;
        let append = match obj.remove("type").as_ref().and_then(Value::as_str) {
            Some("response.create") => false,
            Some("response.append") => true,
            _ => return Err(invalid("Expected response.create or response.append")),
        };
        let warm = match obj.remove("generate") {
            None | Some(Value::Bool(true)) => false,
            Some(Value::Bool(false)) => true,
            _ => return Err(invalid("generate must be a boolean")),
        };
        if obj
            .get("background")
            .is_some_and(|b| !b.is_null() && b != false)
        {
            return Err(invalid("Use HTTP POST for background execution"));
        }
        if append
            && obj.get("previous_response_id").is_none_or(Value::is_null)
            && let Some(last) = &self.last
            && background::Registry::local(&last.id)
        {
            obj.insert("previous_response_id".into(), last.id.clone().into());
        }
        if let Some(id) = obj.get("previous_response_id").and_then(Value::as_str)
            && background::Registry::local(id)
            && warm
        {
            return Err(invalid("Prewarm with full input, not a stored response"));
        }
        // On this connection append may omit the previous turn settings.
        // Shared records deliberately never retain top-level credentials.
        if let Some(last) = &self.last
            && obj.get("previous_response_id").and_then(Value::as_str) == Some(last.id.as_str())
            && background::Registry::local(&last.id)
            && let Some(saved) = &last.data
        {
            let mut old: Value = serde_json::from_slice(&saved.input).map_err(|_| missing())?;
            inherit_settings(obj, &mut old);
        }
        let mut origin = registry.restore(&self.client, &mut frame, limit)?;
        let restored = origin.is_some();
        let obj = frame.as_object_mut().unwrap();
        let prior_id = obj.remove("previous_response_id");
        let id = match prior_id.as_ref() {
            None | Some(Value::Null) => None,
            Some(Value::String(id)) if !id.is_empty() => Some(id),
            _ => return Err(invalid("Invalid previous_response_id")),
        };
        if id.is_some() && self.last.as_ref().map(|h| &h.id) != id {
            return Err(missing());
        }
        if !restored && append && self.last.is_none() {
            return Err(invalid("Send response.create before appending"));
        }
        let mut input = match obj.remove("input") {
            Some(Value::Array(a)) => a,
            Some(Value::String(t)) if !t.is_empty() => {
                let mut item = json!({"role":"user"});
                item["content"] = Value::String(t);
                vec![item]
            }
            None if warm => vec![],
            _ => return Err(invalid("Expected input items")),
        };
        // Independent creates never inherit another turn's instructions.
        // An explicit append always extends the previous transcript, even
        // when the added items include assistant messages or tool calls.
        if !restored && (append || id.is_some()) {
            origin = self.last.as_ref().and_then(|h| h.origin.clone());
            let saved = self
                .last
                .as_ref()
                .and_then(|h| h.data.as_ref())
                .ok_or_else(missing)?;
            let mut old: Value = serde_json::from_slice(&saved.input).map_err(|_| missing())?;
            if obj.contains_key("model") && obj.get("model") != old.get("model") {
                return Err(missing());
            }
            if !obj.contains_key("model") {
                obj.insert("model".to_owned(), old["model"].take());
            }
            inherit_settings(obj, &mut old);
            let Value::Array(mut history) = old["input"].take() else {
                return Err(missing());
            };
            if !saved.output.is_empty() {
                let output: Vec<Value> =
                    serde_json::from_slice(&saved.output).map_err(|_| missing())?;
                history.extend(output);
            }
            history.append(&mut input);
            input = history;
        }
        if obj
            .get("model")
            .and_then(Value::as_str)
            .is_none_or(|s| s.trim().is_empty() || s.len() > 256)
        {
            return Err(invalid("Missing or invalid model"));
        }
        if input.len() > 16384 || (!warm && input.is_empty()) {
            return Err(invalid("Invalid number of input items"));
        }
        validate_tools(&input)?;
        obj.insert("stream".into(), true.into());
        obj.insert("input".into(), Value::Array(input));
        if !fits_json_limit(&frame, limit) {
            return Err(ApiError::new(
                P,
                413,
                "invalid_request_error",
                "Combined input exceeds the configured limit",
            ));
        }
        Ok((frame, warm, origin))
    }

    async fn turn(
        &mut self,
        socket: &mut WebSocket,
        gateway: Arc<Gateway>,
        frame: Value,
        limit: usize,
        permit: OwnedSemaphorePermit,
    ) -> Result<(), End> {
        let (payload, warm, origin) = self.prepare(frame, limit, &gateway.responses)?;
        let cap = limit.min(MAX_RESPONSE);
        if warm {
            let scope = Gateway::client_scope(self.service.as_deref(), &self.client, P)?;
            let names = gateway.models_for(Some(P), &[], &scope).await?;
            if !names.iter().any(|name| payload["model"] == *name) {
                return Err(ApiError::new(
                    P,
                    404,
                    "model_not_found",
                    "No enabled Responses route for this model",
                )
                .into());
            }
            let id = format!(
                "resp_prewarm_{}",
                crate::config::random_id(16).map_err(|_| unavailable())?
            );
            let mut response = json!({"id":id,"model":payload["model"],"object":"response",
                "status":"in_progress","output":[],"created_at":crate::oauth::unix_time(),"background":false,"error":null});
            send(
                socket,
                &json!({"type":"response.created","sequence_number":0,"response":response}),
            )
            .await?;
            response["status"] = "completed".into();
            response["usage"] = json!({"input_tokens":0,"output_tokens":0,"total_tokens":0,
                "input_tokens_details":{"cached_tokens":0},"output_tokens_details":{"reasoning_tokens":0}});
            send(
                socket,
                &json!({"type":"response.completed","sequence_number":1,"response":response}),
            )
            .await?;
            self.last = None;
            let data = Transcript::capture(&payload, &self.budget, cap);
            self.last = Some(History { id, data, origin });
            return Ok(());
        }
        let transcript = Transcript::capture(&payload, &self.budget, cap);
        let images = payload["tools"]
            .as_array()
            .is_some_and(|a| a.iter().any(|v| v["type"] == "image_generation"))
            || payload["tool_choice"]["type"] == "image_generation";
        let mut request = Request::new(Body::empty());
        *request.method_mut() = axum::http::Method::POST;
        *request.uri_mut() = axum::http::Uri::from_static("/v1/responses");
        *request.headers_mut() = self.headers.clone();
        request.headers_mut().insert(
            "content-type",
            axum::http::HeaderValue::from_static("application/json"),
        );
        if let Some(service) = &self.service {
            request.extensions_mut().insert(service.clone());
        }
        if let Some(pin) = &origin {
            request.extensions_mut().insert(pin.clone());
        }
        let settings = &gateway.config.settings;
        let mut deadline = Instant::now() + Duration::from_secs(settings.request_timeout_secs);
        let mut idle = Duration::from_secs(settings.idle_timeout_secs);
        if crate::protocol::persistent_reasoning(&payload) {
            deadline += PERSISTENT_WINDOW;
            idle = PERSISTENT_WINDOW;
        }
        let mut probe = TurnProbe::new();
        let response = during(
            socket,
            &mut probe,
            None,
            gateway.admitted(P, request, None, self.client.clone(), permit, Some(payload)),
        )
        .await?;
        if !response.status().is_success() {
            let status = response.status().as_u16();
            let retry = response
                .headers()
                .get("retry-after")
                .and_then(|header| header.to_str().ok())
                .and_then(super::parse_retry_after);
            let bytes = to_bytes(response.into_body(), 64 * 1024)
                .await
                .map_err(|_| unavailable())?;
            // All non-2xx bodies here come from our gateway's ApiError.
            let mut event: Value = serde_json::from_slice(&bytes).map_err(|_| unavailable())?;
            event["type"] = "error".into();
            event["status"] = status.into();
            if let Some(s) = retry {
                event["headers"] = json!({"Retry-After":s.to_string()});
            }
            return send(socket, &event).await;
        }
        let response = reqwest::Response::from(
            response.map(|body| reqwest::Body::wrap_stream(body.into_data_stream())),
        );
        let mut reader = sse::Reader::new(response, P, deadline, idle, gateway.shutdown.clone());
        if images {
            reader.allow_image_events();
        } else if idle == PERSISTENT_WINDOW {
            // These bytes were assembled by our HTTP gateway. The
            // upstream stream has already passed its native frame limit.
            reader.allow_local_events(MAX_RESPONSE);
        }
        let mut active: Option<String> = None;
        let mut done = Items::default();
        loop {
            let event = during(socket, &mut probe, active.as_deref(), reader.next())
                .await??
                .ok_or_else(|| {
                    ApiError::new(
                        P,
                        502,
                        "api_error",
                        "Response stream ended without a terminal event",
                    )
                })?;
            let Some(mut value) = event.value else {
                continue;
            };
            if event.error_status.is_some() {
                // An error generated after HTTP streaming began has already
                // been sanitized. Do not publish or reuse a partial response.
                if value["type"] == "error" && value.get("error").is_none() {
                    value["status"] = event.error_status.unwrap().into();
                    value["error"] = json!({"code":value["code"],"type":value["code"],"message":value["message"]});
                    return send(socket, &value).await;
                }
                return Err(super::upstream_error(P, event.error_status.unwrap()).into());
            }
            if let Some(id) = value
                .pointer("/response/id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty() && s.len() <= 512)
            {
                active = Some(id.into());
            }
            if event.terminal {
                let consistent = done.finish(&mut value).is_some();
                send(socket, &value).await?;
                self.last = None;
                if let Some(id) = active {
                    let data = transcript.and_then(|t| {
                        if !consistent {
                            return None;
                        }
                        let Value::Array(output) = value.pointer_mut("/response/output")?.take()
                        else {
                            return None;
                        };
                        t.complete(output, &self.budget, cap)
                    });
                    self.last = Some(History { id, data, origin });
                }
                return Ok(());
            }
            send(socket, &value).await?;
            if value["type"] == "response.output_item.done" {
                done.record(&mut value);
            }
        }
    }
}

pub(super) fn validate_tools(input: &[Value]) -> Result<(), ApiError> {
    let mut calls = HashSet::new();
    let mut seen = HashSet::new();
    for item in input {
        let kind = item["type"].as_str().unwrap_or("");
        let custom = matches!(kind, "custom_tool_call" | "custom_tool_call_output");
        if !custom && !matches!(kind, "function_call" | "function_call_output") {
            continue;
        }
        // Codex can send a standalone named notification (e.g. a heartbeat).
        if kind == "function_call_output"
            && item.get("call_id").is_none_or(|v| v.is_null() || v == "")
            && item["name"].as_str().is_some_and(|s| !s.trim().is_empty())
            && item.get("output").is_some()
        {
            continue;
        }
        let id = item["call_id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| invalid("Missing tool call_id"))?;
        if kind.ends_with("_output") {
            if !calls.remove(&(custom, id)) {
                return Err(invalid("Unmatched tool output"));
            }
        } else if !seen.insert(id) {
            return Err(invalid("Duplicate tool call_id"));
        } else {
            calls.insert((custom, id));
        }
    }
    if !calls.is_empty() {
        return Err(invalid("Missing result for a previous tool call"));
    }
    Ok(())
}

// Some executors emit output_item.done but leave response.output empty.
// Never silently continue with partial items when the retention limit is hit.
#[derive(Default)]
pub(crate) struct Items {
    bytes: usize,
    rows: BTreeMap<usize, Value>,
}
impl Items {
    pub(super) fn record(&mut self, event: &mut Value) {
        if let Some(index) = self.reserve_index(event) {
            self.rows.insert(index, event["item"].take());
        }
    }
    // Clock and stored streams still need the event for forwarding.
    pub(crate) fn record_ref(&mut self, event: &Value) {
        if let Some(index) = self.reserve_index(event) {
            self.rows.insert(index, event["item"].clone());
        }
    }
    fn reserve_index(&mut self, event: &Value) -> Option<usize> {
        // Only the item survives. SSE framing, sequence numbers and the
        // envelope are discarded, so don't charge those on every delta.
        let bytes = json_size(&event["item"], MAX_RESPONSE.saturating_sub(self.bytes));
        self.bytes = self
            .bytes
            .saturating_add(bytes.unwrap_or(usize::MAX))
            .saturating_add(1);
        if self.bytes > MAX_RESPONSE {
            self.rows.clear();
            return None;
        }
        if let Some(i) = event["output_index"].as_u64().filter(|n| *n < 16384) {
            Some(i as usize)
        } else {
            self.bytes = usize::MAX;
            self.rows.clear();
            None
        }
    }
    pub(crate) fn finish(self, event: &mut Value) -> Option<()> {
        let output = event.pointer_mut("/response/output")?.as_array_mut()?;
        if self.bytes > MAX_RESPONSE {
            return None;
        }
        // Match items by their stream indices. Leave the final event intact
        // on conflicting evidence, but do not cache an ambiguous transcript.
        let mut tail = Vec::new();
        for (i, item) in self.rows {
            if let Some(complete) = output.get(i) {
                if ["type", "call_id", "id"]
                    .iter()
                    .any(|k| item.get(k).is_some() && item.get(k) != complete.get(k))
                {
                    return None;
                }
            } else if i == output.len() + tail.len() {
                tail.push(item);
            } else {
                return None;
            }
        }
        output.extend(tail);
        Some(())
    }
}
