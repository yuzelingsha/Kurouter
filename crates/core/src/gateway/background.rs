//! Local Responses jobs for the stateless ChatGPT transport. Only a producer
//! owns inference; readers hold replay bytes, never a model permit or a key.
use super::*;

mod durable;
use axum::extract::Query;
pub(super) use durable::Journal;
pub use durable::run_response_worker;
use std::collections::{HashMap, VecDeque};
use tokio::sync::{OwnedSemaphorePermit, watch};
use tokio_util::task::TaskTracker;

const P: Protocol = Protocol::Responses;
const PREFIX: &str = "resp_ar_";
const MAX_ENTRIES: usize = 256;
const CACHE: usize = 256 * 1024 * 1024;
const SHORT: Duration = Duration::from_secs(600);
const MAX_EVENTS: usize = 65536;

fn bad(msg: &'static str) -> ApiError {
    ApiError::new(P, 400, "invalid_request_error", msg)
}
fn conflict(message: &'static str) -> Response {
    ApiError::new(P, 409, "idempotency_conflict", message).into_response()
}
fn busy() -> ApiError {
    ApiError::new(
        P,
        429,
        "rate_limit_error",
        "Response storage or reader limit reached",
    )
}
fn missing() -> ApiError {
    ApiError::new(
        P,
        404,
        "response_not_found",
        "Response not found or expired",
    )
}
fn unavailable() -> ApiError {
    ApiError::new(
        P,
        502,
        "api_error",
        "Could not capture the complete response",
    )
}
fn journal_delayed() -> ApiError {
    let mut error = ApiError::new(
        P,
        503,
        "response_storage_unavailable",
        "Response status is temporarily unavailable. Retry with the same response ID",
    );
    error.retry_after = Some(2);
    error
}
fn no_cache(mut r: Response) -> Response {
    r.headers_mut().insert(
        "cache-control",
        "private, no-store, no-transform".parse().unwrap(),
    );
    r
}
fn send_json(bytes: Bytes) -> Response {
    let mut response = bytes.into_response();
    response
        .headers_mut()
        .insert("content-type", "application/json".parse().unwrap());
    no_cache(response)
}
fn sse_response(body: Body) -> Response {
    let mut response = Response::new(body);
    response
        .headers_mut()
        .insert("content-type", "text/event-stream".parse().unwrap());
    response
        .headers_mut()
        .insert("x-accel-buffering", "no".parse().unwrap());
    no_cache(response)
}

// Charge the compact representation until even the last slow reader drops it.
struct Retained {
    data: Vec<u8>,
    _permit: OwnedSemaphorePermit,
}
impl AsRef<[u8]> for Retained {
    fn as_ref(&self) -> &[u8] {
        &self.data
    }
}
fn retain(pool: &Arc<Semaphore>, data: Vec<u8>) -> Result<Bytes, ApiError> {
    let size = u32::try_from(data.capacity().saturating_add(96)).map_err(|_| busy())?;
    let permit = pool
        .clone()
        .try_acquire_many_owned(size)
        .map_err(|_| busy())?;
    Ok(Bytes::from_owner(Retained {
        data,
        _permit: permit,
    }))
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct Parent {
    pub id: String,
    route: String,
    account: String,
    upstream: String,
}
impl Parent {
    pub(super) fn account(&self) -> &str {
        &self.account
    }
    pub(super) fn matches(&self, p: &Provider, r: &crate::config::Route) -> bool {
        self.route == r.id
            && self.upstream == r.upstream_model
            && p.oauth_account.as_deref() == Some(self.account.as_str())
            && p.protocol == P
    }
}

// Reusing a client-supplied key can recover a lost POST acknowledgement.
// Identical prompts without a key still represent independent calls.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct Retry {
    key: [u8; 32],
    body: [u8; 32],
    request_id: String,
}
impl Retry {
    fn new(headers: &HeaderMap, body: &Value, request_id: &str) -> Result<Option<Self>, ApiError> {
        let Some(key) = headers.get("idempotency-key") else {
            return Ok(None);
        };
        if key.is_empty()
            || key.len() > 255
            || headers.get_all("idempotency-key").iter().count() != 1
        {
            return Err(bad("Expected one Idempotency-Key of up to 255 bytes"));
        }
        fn fingerprint(b: &[u8]) -> [u8; 32] {
            ring::digest::digest(&ring::digest::SHA256, b)
                .as_ref()
                .try_into()
                .unwrap()
        }
        // Fingerprint the caller's actual JSON before resolving a parent.
        // A completed child remains retrievable even after the parent expires.
        let payload = serde_json::to_vec(&(&body["previous_response_id"], body))
            .map_err(|_| unavailable())?;
        Ok(Some(Self {
            key: fingerprint(key.as_bytes()),
            body: fingerprint(&payload),
            request_id: request_id.to_owned(),
        }))
    }
}

pub(super) enum Admission {
    New(Launch),
    Existing(Response),
}

pub(super) struct Registry {
    disk: Option<Arc<Journal>>,
    producer: Option<durable::Producer>,
    jobs: Mutex<HashMap<String, Arc<Job>>>,
    // Only IDs of rows left behind by a failed load/admission. Do not
    // re-import an entry being evicted by a concurrent admission.
    restore_pending: Mutex<std::collections::HashSet<String>>,
    readers: Arc<Semaphore>,
    retry_readers: Arc<Semaphore>,
    memory: Arc<Semaphore>,
    workers: TaskTracker,
}
impl Default for Registry {
    fn default() -> Self {
        Self {
            disk: None,
            producer: None,
            jobs: Mutex::default(),
            restore_pending: Mutex::default(),
            readers: Arc::new(Semaphore::new(32)),
            retry_readers: Arc::new(Semaphore::new(2)),
            memory: Arc::new(Semaphore::new(CACHE)),
            workers: TaskTracker::new(),
        }
    }
}
impl Registry {
    pub(super) fn with_store(disk: Option<Arc<Journal>>) -> Self {
        Self {
            disk,
            ..Default::default()
        }
    }
    pub(super) fn journal(&self) -> Option<Arc<Journal>> {
        self.disk.clone()
    }
    // The tracker is closed under the same lock as registration. A late
    // request cannot outlive the stop-time usage checkpoint.
    pub(super) fn start(self: &Arc<Self>, shutdown: CancellationToken, live: &Live) {
        let current = Arc::downgrade(&live.0);
        let registry = self.clone();
        self.workers.spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(30));
            let mut repair = tokio::time::interval(Duration::from_secs(5));
            repair.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    _ = repair.tick() => {
                        if registry.restore_pending.lock().unwrap().is_empty() { continue; }
                        let Some(live) = current.upgrade() else { break };
                        let gateway = live.read().unwrap().clone();
                        tokio::select! {
                            _ = shutdown.cancelled() => break,
                            _ = registry.recover(&gateway, false) => (),
                        }
                    }
                    _ = tick.tick() => {
                        registry.jobs.lock().unwrap().retain(|_,j| !j.expired());
                        if let Some(disk)=registry.journal() {disk.purge().await;}
                    },
                }
            }
        });
    }
    pub(super) async fn drain(&self) {
        {
            let mut jobs = self.jobs.lock().unwrap();
            self.workers.close();
            jobs.clear();
        }
        self.workers.wait().await;
    }
    pub(super) fn retry_reader(&self) -> Option<OwnedSemaphorePermit> {
        self.disk.as_ref()?;
        self.retry_readers.clone().try_acquire_owned().ok()
    }
    fn reader(&self) -> Result<OwnedSemaphorePermit, ApiError> {
        self.readers.clone().try_acquire_owned().map_err(|_| busy())
    }
    fn find(&self, client: &str, id: &str) -> Option<Arc<Job>> {
        self.jobs
            .lock()
            .unwrap()
            .get(id)
            .filter(|job| job.owner == client && !job.expired())
            .cloned()
    }
    pub(super) fn local(id: &str) -> bool {
        id.starts_with(PREFIX)
    }
    // Only input and completed output enter the next turn. The caller
    // supplies current tools, instructions and any credentials again.
    pub(super) fn restore(
        &self,
        client: &str,
        payload: &mut Value,
        limit: usize,
    ) -> Result<Option<Parent>, ApiError> {
        let Some(id) = payload["previous_response_id"]
            .as_str()
            .filter(|s| Self::local(s))
        else {
            return Ok(None);
        };
        let job = self.find(client, id).ok_or_else(ws::missing)?;
        let input = job.input.as_ref().ok_or_else(ws::missing)?;
        let saved = {
            let state = job.state.lock().unwrap();
            if !state.reusable {
                return Err(ws::missing());
            }
            state.snapshot.clone()
        };
        if !payload["model"].is_null() && payload["model"] != job.model {
            return Err(ws::missing());
        }
        let new = input_items(payload["input"].take())?;
        let mut history: Vec<Value> = serde_json::from_slice(input).map_err(|_| ws::missing())?;
        let mut old: Value = serde_json::from_slice(&saved).map_err(|_| ws::missing())?;
        let Value::Array(mut out) = old["output"].take() else {
            return Err(ws::missing());
        };
        if history.len() + out.len() + new.len() > 16384 {
            return Err(bad("Too many input items"));
        }
        for v in &mut out {
            if let Some(m) = v.as_object_mut() {
                m.remove("internal_chat_message_metadata_passthrough");
            }
        }
        history.extend(out);
        history.extend(new);
        ws::validate_tools(&history)?;
        payload["input"] = Value::Array(history);
        payload["model"] = job.model.clone().into();
        payload
            .as_object_mut()
            .unwrap()
            .remove("previous_response_id");
        if !fits_json_limit(payload, limit) {
            return Err(ApiError::new(
                P,
                413,
                "invalid_request_error",
                "Combined input exceeds the configured limit",
            ));
        }
        Ok(Some(job.pin.clone()))
    }

    fn duplicate(
        &self,
        jobs: &HashMap<String, Arc<Job>>,
        client: &str,
        attempt: &Retry,
    ) -> Option<Response> {
        let (previous, prior) = jobs.values().find_map(|j| {
            let prior = j.retry.as_ref()?;
            (j.owner == client && prior.key == attempt.key && !j.expired()).then_some((j, prior))
        })?;
        if prior.body != attempt.body
            || !previous.admitted.load(std::sync::atomic::Ordering::Acquire)
        {
            return Some(conflict(if prior.body != attempt.body {
                "Idempotency-Key has already been used with different input"
            } else {
                "Response admission still pending. Retry with the same Idempotency-Key"
            }));
        }
        // Even if the start of the stream has expired, include the original
        // id so that the caller can recover the complete result with GET.
        let mut response = if previous.delayed() {
            journal_delayed().into_response()
        } else if previous.stream {
            self.reader()
                .and_then(|reader| previous.subscribe(0, reader, None, None))
                .unwrap_or_else(IntoResponse::into_response)
        } else {
            send_json(previous.snapshot())
        };
        response
            .headers_mut()
            .insert("x-request-id", request_id_header(&prior.request_id));
        response
            .headers_mut()
            .insert("x-response-id", request_id_header(&previous.pin.id));
        Some(response)
    }

    // Check before loading any previous_response_id or advancing round robin.
    // The second check in register closes the concurrent admission window.
    pub(super) async fn retry(
        &self,
        client: &str,
        headers: &HeaderMap,
        body: &Value,
        request_id: &str,
    ) -> Result<std::ops::ControlFlow<Response, Option<Retry>>, ApiError> {
        use std::ops::ControlFlow::{Break, Continue};
        let Some(journal) = &self.disk else {
            return Ok(Continue(None));
        };
        let Some(attempt) = Retry::new(headers, body, request_id)? else {
            return Ok(Continue(None));
        };
        if let Some(response) = self.duplicate(&self.jobs.lock().unwrap(), client, &attempt) {
            return Ok(Break(response));
        }
        match journal.reserved(client, &attempt).await {
            Ok(true) => {
                if let Some(response) = self.duplicate(&self.jobs.lock().unwrap(), client, &attempt)
                {
                    return Ok(Break(response));
                }
                return Ok(Break(conflict(
                    "The original task is not available. It will not be resubmitted",
                )));
            }
            Err(_) => return Ok(Break(journal_delayed().into_response())),
            Ok(false) => {}
        }
        Ok(Continue((body["background"] == true).then_some(attempt)))
    }

    pub(super) fn register(
        &self,
        client: String,
        request: &mut crate::protocol::Request,
        candidate: &Candidate,
        parent: Option<Parent>,
        flight: &InFlight,
        shutdown: CancellationToken,
        retry: Option<Retry>,
    ) -> Result<Admission, ApiError> {
        if Operation::Inference.may_generate_images(request) {
            return Err(bad(
                "Background and stored ChatGPT responses do not support image generation",
            ));
        }
        let payload = &mut request.payload;
        let background = payload["background"] == true;
        let durable = background && self.disk.is_some();
        if durable
            && payload["tools"].as_array().is_some_and(|tools| {
                tools.iter().any(|t| {
                    t["type"] == "mcp" && (!t["authorization"].is_null() || !t["headers"].is_null())
                })
            })
        {
            return Err(bad("Background tasks cannot retain MCP credentials"));
        }
        let stored = payload["store"] == true;
        let remember = stored || (background && payload["store"].is_null());
        if !payload["previous_response_id"].is_null() {
            return Err(ws::missing());
        }
        if !payload["background_options"].is_null() {
            let options = payload["background_options"]
                .as_object()
                .ok_or_else(|| bad("Invalid background_options"))?;
            if !background
                || options.keys().any(|k| k != "completion_window")
                || options
                    .get("completion_window")
                    .is_some_and(|w| w != "soonest")
            {
                return Err(bad(
                    "This channel only supports the soonest background completion window",
                ));
            }
        }
        if !payload["conversation"].is_null() || !payload["stream_id"].is_null() {
            return Err(bad(
                "Stored responses require a single conversation with previous_response_id",
            ));
        }
        if !payload["instructions"].is_null() && !payload["instructions"].is_string() {
            return Err(bad("Expected text instructions"));
        }
        let input = input_items(payload["input"].take())?;
        if input.len() > 16384 {
            return Err(bad("Too many input items"));
        }
        payload["input"] = Value::Array(input);
        let map = payload.as_object_mut().unwrap();
        map.remove("background");
        map.remove("background_options");
        map.remove("previous_response_id");
        map.insert("store".into(), false.into());
        if remember {
            if payload["include"].is_null() {
                payload["include"] = json!([]);
            }
            let include = payload["include"]
                .as_array_mut()
                .ok_or_else(|| bad("Expected an include array"))?;
            if !include.iter().any(|x| x == "reasoning.encrypted_content") {
                include.push("reasoning.encrypted_content".into());
            }
        }
        let id = format!(
            "{PREFIX}{}",
            crate::config::random_id(16).map_err(|_| unavailable())?
        );
        let pin = Parent {
            id: id.clone(),
            route: candidate.route.id.clone(),
            account: candidate
                .provider
                .oauth_account
                .clone()
                .ok_or_else(unavailable)?,
            upstream: candidate.route.upstream_model.clone(),
        };
        let history_size = if remember {
            json_size(&payload["input"], MAX_RESPONSE)
                .ok_or_else(|| bad("Stored input is too large"))?
        } else {
            0
        };
        // Reserve a complete result and (only for streaming) a bounded
        // journal before starting a billable request. No per-frame contest
        // with another producer for its terminal result.
        let reserve = MAX_RESPONSE * (1 + usize::from(request.stream));
        let mut jobs = self.jobs.lock().unwrap();
        if shutdown.is_cancelled()
            || self.workers.is_closed()
            || jobs.contains_key(&id)
            || (durable && self.restore_pending.lock().unwrap().len() >= MAX_ENTRIES)
        {
            return Err(busy());
        }
        jobs.retain(|_, j| !j.expired());
        if let Some(attempt) = &retry
            && let Some(response) = self.duplicate(&jobs, &client, attempt)
        {
            return Ok(Admission::Existing(response));
        }
        let reader = if request.stream {
            Some(self.reader()?)
        } else {
            None
        };
        // Do not evict even one completed job if we still couldn't fit
        // this request after evicting every eligible result.
        let mut evicted = Vec::new();
        let needed = reserve + history_size + 256;
        if jobs.len() >= MAX_ENTRIES || self.memory.available_permits() < needed {
            let mut choices = jobs
                .iter()
                .filter(|(_, j)| {
                    Arc::strong_count(j) == 1 && (durable || !j.background || self.disk.is_none())
                })
                .filter_map(|(id, j)| {
                    let s = j.state.lock().unwrap();
                    s.expires.map(|e| {
                        (
                            e,
                            id.clone(),
                            s.budget.num_permits() + j.input.as_ref().map_or(0, |x| x.len() + 96),
                        )
                    })
                })
                .collect::<Vec<_>>();
            choices.sort_unstable();
            let mut free = self.memory.available_permits();
            let mut count = 0;
            while jobs.len() - count >= MAX_ENTRIES || free < needed {
                let (_, _, size) = choices.get(count).ok_or_else(busy)?;
                free += *size;
                count += 1;
            }
            for (_, id, _) in choices.into_iter().take(count) {
                if jobs.remove(&id).is_some_and(|j| j.background) && durable {
                    evicted.push(id);
                }
            }
        }
        let input = if remember {
            let mut data = Vec::with_capacity(history_size);
            serde_json::to_writer(&mut data, &payload["input"]).map_err(|_| unavailable())?;
            Some(retain(&self.memory, data)?)
        } else {
            None
        };
        let mut initial = json!({"id":id,"object":"response","model":request.model,"created_at":flight.started_at(),
            "background":background,"store":stored,"status":if background{"queued"}else{"in_progress"},
            "previous_response_id":parent.as_ref().map(|p| &p.id),"output":[],"usage":null,
            "error":null,"incomplete_details":null});
        let budget = self
            .memory
            .clone()
            .try_acquire_many_owned(reserve as u32)
            .map_err(|_| busy())?;
        let state = StateData {
            budget,
            pending: None,
            snapshot: Bytes::from(initial.to_string()),
            delayed: false,
            expires: None,
            reusable: false,
            events: VecDeque::new(),
            first: 0,
            next: 0,
            bytes: 0,
        };
        let (changed, _) = watch::channel(());
        let job = Arc::new(Job {
            retry,
            admitted: std::sync::atomic::AtomicBool::new(!durable),
            owner: client,
            model: request.model.clone(),
            pin,
            background,
            stream: request.stream,
            stored,
            input,
            fields: initial.take(),
            state: Mutex::new(state),
            changed,
            cancel: CancellationToken::new(),
            shutdown,
        });
        let token = self.workers.token();
        jobs.insert(id, job.clone());
        Ok(Admission::New(Launch {
            job,
            reader,
            token,
            evicted,
        }))
    }
}

fn input_items(input: Value) -> Result<Vec<Value>, ApiError> {
    match input {
        Value::String(s) if !s.is_empty() => Ok(vec![
            json!({"type":"message","role":"user","content":[{"type":"input_text","text":s}]}),
        ]),
        Value::Array(items) if !items.is_empty() => Ok(items),
        _ => Err(bad("Expected new input items")),
    }
}

struct StateData {
    snapshot: Bytes,
    delayed: bool,
    budget: OwnedSemaphorePermit,
    pending: Option<(Bytes, Option<Bytes>)>,
    expires: Option<Instant>,
    reusable: bool,
    events: VecDeque<Bytes>,
    first: u64,
    next: u64,
    bytes: usize,
}
impl StateData {
    fn release_unused(&mut self) {
        let spare = self
            .budget
            .num_permits()
            .saturating_sub(self.bytes + self.snapshot.len());
        drop(self.budget.split(spare));
    }
    fn append(&mut self, wire: Bytes) {
        self.bytes += wire.len() + 96;
        self.events.push_back(wire);
        self.next += 1;
        while self.events.len() > MAX_EVENTS || self.bytes > MAX_RESPONSE {
            if let Some(old) = self.events.pop_front() {
                self.first += 1;
                self.bytes -= old.len() + 96;
            } else {
                break;
            }
        }
    }
}

pub(super) struct Job {
    retry: Option<Retry>,
    admitted: std::sync::atomic::AtomicBool,
    owner: String,
    model: String,
    pin: Parent,
    background: bool,
    stream: bool,
    stored: bool,
    input: Option<Bytes>,
    fields: Value,
    state: Mutex<StateData>,
    changed: watch::Sender<()>,
    cancel: CancellationToken,
    shutdown: CancellationToken,
}
// A slow JSON reader may outlive a DELETE or expiry. Retain the
// reservation along with the bytes until hyper releases the last copy.
struct Snapshot {
    bytes: Bytes,
    _job: Arc<Job>,
}
impl AsRef<[u8]> for Snapshot {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}
impl Job {
    pub(super) fn is_background(&self) -> bool {
        self.background
    }
    fn expired(&self) -> bool {
        self.state
            .lock()
            .unwrap()
            .expires
            .is_some_and(|e| e <= Instant::now())
    }
    fn delayed(&self) -> bool {
        let s = self.state.lock().unwrap();
        s.delayed && s.expires.is_none()
    }
    fn snapshot(self: &Arc<Self>) -> Bytes {
        Bytes::from_owner(Snapshot {
            bytes: self.state.lock().unwrap().snapshot.clone(),
            _job: self.clone(),
        })
    }
    fn ttl(&self) -> Instant {
        Instant::now()
            + if self.stored {
                PERSISTENT_WINDOW
            } else {
                SHORT
            }
    }
    fn envelope(&self, r: &mut Value) -> Result<(), ApiError> {
        if !r.is_object() {
            return Err(unavailable());
        }
        for k in [
            "id",
            "object",
            "model",
            "created_at",
            "background",
            "store",
            "previous_response_id",
        ] {
            r[k] = self.fields[k].clone();
        }
        if let Some(tools) = r["tools"].as_array_mut() {
            for tool in tools.iter_mut().filter(|t| t["type"] == "mcp") {
                if let Some(m) = tool.as_object_mut() {
                    m.remove("authorization");
                    m.remove("headers");
                }
            }
        }
        if let Some(items) = r["output"].as_array_mut() {
            for item in items {
                if let Some(m) = item.as_object_mut() {
                    m.remove("internal_chat_message_metadata_passthrough");
                }
            }
        }
        Ok(())
    }
    fn encode_event(event: &Value) -> Result<Bytes, ApiError> {
        let kind = event["type"]
            .as_str()
            .filter(|s| {
                !s.is_empty()
                    && s.len() <= 128
                    && s.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
            })
            .ok_or_else(unavailable)?;
        if !fits_json_limit(event, MAX_RESPONSE - 512) {
            return Err(ApiError::response_limit(P));
        }
        Ok(Bytes::from(format!("event: {kind}\ndata: {event}\n\n")))
    }
    fn publish(&self, event: &mut Value, final_response: Option<Bytes>) -> Result<(), ApiError> {
        // Only subscribers see the job's numbering and ID. Restore the producer's
        // fields even if encoding fails, without cloning the whole response.
        let fields = event.as_object_mut().ok_or_else(unavailable)?;
        let seq = self.state.lock().unwrap().next;
        let old_seq = fields.insert("sequence_number".into(), seq.into());
        let old_id = fields
            .get_mut("response_id")
            .map(|id| std::mem::replace(id, self.fields["id"].clone()));
        let encoded = Self::encode_event(event);
        if let Some(original) = old_seq {
            event["sequence_number"] = original;
        } else if let Some(fields) = event.as_object_mut() {
            fields.remove("sequence_number");
        }
        if let Some(original) = old_id {
            event["response_id"] = original;
        }
        let wire = encoded?;
        let mut state = self.state.lock().unwrap();
        if state.expires.is_some() {
            return Err(unavailable());
        }
        if let Some(bytes) = final_response {
            state.pending = Some((bytes, Some(wire)));
            return Ok(());
        }
        state.append(wire);
        drop(state);
        self.changed.send_replace(());
        Ok(())
    }
    fn begin(&self) -> Result<(), ApiError> {
        if self.stream {
            self.publish(
                &mut json!({"type":"response.created","response":self.fields}),
                None,
            )?;
        }
        let mut response = self.fields.clone();
        response["status"] = "in_progress".into();
        self.state.lock().unwrap().snapshot = Bytes::from(response.to_string());
        if self.stream {
            self.publish(
                &mut json!({"type":"response.in_progress","response":response}),
                None,
            )?;
        }
        Ok(())
    }
    pub(super) fn complete(&self, response: &mut Value) -> Result<Bytes, ApiError> {
        if !sse::response_finished(response) {
            return Err(unavailable());
        }
        self.envelope(response)?;
        let n = json_size(response, MAX_RESPONSE).ok_or_else(|| ApiError::response_limit(P))?;
        let mut data = Vec::with_capacity(n);
        serde_json::to_writer(&mut data, response).map_err(|_| unavailable())?;
        let bytes = Bytes::from(data);
        if !self.stream {
            self.state.lock().unwrap().pending = Some((bytes.clone(), None));
        }
        Ok(bytes)
    }
    fn commit(&self) -> Result<(), ApiError> {
        let mut state = self.state.lock().unwrap();
        let (snapshot, wire) = state.pending.take().ok_or_else(unavailable)?;
        if let Some(wire) = wire {
            state.append(wire);
        }
        state.snapshot = snapshot;
        state.reusable = self.input.is_some();
        state.expires = Some(self.ttl());
        state.release_unused();
        drop(state);
        self.changed.send_replace(());
        Ok(())
    }

    // Failure and cancellation must remain deliverable even if the cache is
    // full. Only a small, constant-size diagnostic is kept, never a raw error.
    fn stop(&self, cancelled: bool, status: u16) -> Bytes {
        let mut state = self.state.lock().unwrap();
        if state.expires.is_some() {
            return Bytes::new();
        }
        let mut r = self.fields.clone();
        let kind = if cancelled {
            r["status"] = "cancelled".into();
            "response.cancelled"
        } else {
            r["status"] = "failed".into();
            let code = match status {
                400 | 413 | 422 => "invalid_request_error",
                429 => "rate_limit_exceeded",
                504 => "timeout",
                _ => "server_error",
            };
            r["error"] = if status == 0 {
                json!({"code":"upstream_result_unknown","message":"Upstream execution was interrupted. This task will not be resubmitted."})
            } else {
                json!({"code":code,"message":"Response generation failed"})
            };
            "response.failed"
        };
        state.snapshot = Bytes::from(r.to_string());
        let event = json!({"type":kind,"sequence_number":state.next,"response":r});
        let wire = Bytes::from(format!("event: {kind}\ndata: {event}\n\n"));
        if self.stream {
            state.append(wire.clone());
        }
        state.expires = Some(self.ttl());
        state.pending = None;
        state.release_unused();
        drop(state);
        self.changed.send_replace(());
        wire
    }

    async fn cancel(self: &Arc<Self>) -> Result<Bytes, ApiError> {
        if !self.background {
            return Err(bad("Only background responses can be cancelled"));
        }
        let mut changed = self.changed.subscribe();
        self.cancel.cancel();
        loop {
            if self.state.lock().unwrap().expires.is_some() {
                return Ok(self.snapshot());
            }
            if self.delayed() {
                return Err(journal_delayed());
            }
            tokio::select! {
                _=self.shutdown.cancelled()=>return Err(unavailable()),
                result=changed.changed()=>result.map_err(|_|unavailable())?,
            }
        }
    }

    fn subscribe(
        self: &Arc<Self>,
        start: u64,
        reader: OwnedSemaphorePermit,
        active: Option<transport::Active>,
        guard: Option<Foreground>,
    ) -> Result<Response, ApiError> {
        if self.delayed() {
            return Err(journal_delayed());
        }
        if !self.stream {
            return Err(bad("Response was not created with stream:true"));
        }
        {
            let s = self.state.lock().unwrap();
            if start < s.first {
                return Err(ApiError::new(
                    P,
                    410,
                    "cursor_expired",
                    "Replay cursor expired. Retrieve the response as JSON",
                ));
            }
            if start > s.next {
                return Err(bad("starting_after is ahead of the response stream"));
            }
        }
        let mut changed = self.changed.subscribe();
        let job = self.clone();
        let body = async_stream::stream! {
            let (_reader,_active,_guard)=(reader,active,guard);
            let mut pos=start;
            loop {
                let (frame,done,gone)={
                    let s=job.state.lock().unwrap();
                    (pos.checked_sub(s.first).and_then(|i|s.events.get(i as usize)).cloned(),s.expires.is_some(),pos<s.first)
                };
                if gone {
                    let v=json!({"type":"error","code":"cursor_expired","response_id":job.pin.id,"message":"Replay cursor expired. Retrieve the response as JSON"});
                    yield Ok::<Bytes,Infallible>(Bytes::from(format!("event: error\ndata: {v}\n\n")));
                    break;
                }
                if let Some(bytes)=frame {
                    pos+=1;
                    yield Ok(bytes);
                    continue;
                }
                if done {break;}
                if job.delayed() {
                    let v=json!({"type":"error","code":"response_storage_unavailable","response_id":job.pin.id,"message":"Retry with the same response ID and cursor"});
                    yield Ok(Bytes::from(format!("event: error\ndata: {v}\n\n")));
                    break;
                }
                tokio::select! {
                    _=job.shutdown.cancelled()=>break,
                    result=timeout(Duration::from_secs(20),changed.changed())=>match result {
                        Ok(Ok(()))=>(),
                        Ok(Err(_))=>break,
                        Err(_)=>yield Ok(Bytes::from_static(b": keep-alive\n\n")),
                    }
                }
            }
        };
        Ok(sse_response(Body::from_stream(body)))
    }
}

// Wrap native frames before the gateway commits success. This is the same
// Reader that meters the original upstream events, including clock steps.
pub(super) struct Capture {
    job: Arc<Job>,
    items: ws::Items,
}
impl Capture {
    pub(super) fn new(job: Arc<Job>) -> Self {
        Self {
            job,
            items: Default::default(),
        }
    }
    pub(super) fn observe(&mut self, event: &mut sse::Event) -> Result<(), ApiError> {
        if event.error_status.is_some() {
            return Ok(());
        }
        let Some(v) = event.value.as_mut() else {
            return Ok(());
        };
        if self.job.background
            && matches!(
                v["type"].as_str(),
                Some("response.created" | "response.queued" | "response.in_progress")
            )
        {
            // These were already emitted at admission. This frame is only
            // consumed by the internal producer, not replayed to subscribers.
            return Ok(());
        }
        let final_response = if event.terminal {
            std::mem::take(&mut self.items)
                .finish(v)
                .ok_or_else(unavailable)?;
            Some(self.job.complete(&mut v["response"])?)
        } else {
            if let Some(response) = v.get_mut("response").filter(|r| r.is_object()) {
                self.job.envelope(response)?;
            }
            if let Some(item) = v.get_mut("item").and_then(Value::as_object_mut) {
                item.remove("internal_chat_message_metadata_passthrough");
            }
            if v["type"] == "response.output_item.done" {
                self.items.record_ref(v);
            }
            None
        };
        self.job.publish(v, final_response)
    }
}

// Cancelling the submitting foreground request should stop execution. By
// contrast, dropping a background subscription only releases a reader.
struct Foreground(CancellationToken);
impl Drop for Foreground {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

pub(super) struct Launch {
    pub job: Arc<Job>,
    reader: Option<OwnedSemaphorePermit>,
    token: tokio_util::task::task_tracker::TaskTrackerToken,
    evicted: Vec<String>,
}
impl Launch {
    pub(super) async fn run(
        self,
        work: impl std::future::Future<Output = Response> + Send + 'static,
        request_id: String,
        active: Option<transport::Active>,
    ) -> Response {
        let Self {
            job, reader, token, ..
        } = self;
        let guard = (!job.background).then(|| Foreground(job.cancel.clone()));
        let producer = job.clone();
        let (ready, wait) = tokio::sync::oneshot::channel::<Result<(), Response>>();
        let initial = job.snapshot();
        tokio::spawn(async move {
            let _token = token;
            let job = producer;
            let mut ready = Some(ready);
            let result = {
                let produce = async {
                    if job.background {
                        job.begin()?;
                    }
                    let response = work.await;
                    if !response.status().is_success() {
                        let status = response.status().as_u16();
                        if !job.background
                            && let Some(tx) = ready.take()
                        {
                            let _ = tx.send(Err(response));
                        }
                        return Err(upstream_error(P, status));
                    }
                    if !job.background
                        && job.stream
                        && let Some(tx) = ready.take()
                    {
                        let _ = tx.send(Ok(()));
                    }
                    // Pull the existing body through to completion. Capture
                    // has already journaled its events. Drop InFlight before
                    // publishing the terminal snapshot to polling clients.
                    let mut body = response.into_body().into_data_stream();
                    while let Some(chunk) = body.next().await {
                        chunk.map_err(|_| unavailable())?;
                    }
                    drop(body);
                    job.commit()
                };
                tokio::select! {
                    biased;
                    _=job.shutdown.cancelled()=>None,
                    _=job.cancel.cancelled()=>None,
                    result=produce=>Some(result),
                }
            };
            match result {
                Some(Ok(())) => (),
                Some(Err(e)) => {
                    job.stop(false, e.status.as_u16());
                }
                None => {
                    job.stop(true, 0);
                }
            }
            if let Some(tx) = ready {
                let _ = tx.send(Ok(()));
            }
        });
        if !job.background {
            match wait.await {
                Ok(Ok(())) => (),
                Ok(Err(response)) => return response,
                Err(_) => return unavailable().into_response(),
            }
        }
        let mut response = if let Some(reader) = reader {
            job.subscribe(0, reader, active, guard)
                .unwrap_or_else(IntoResponse::into_response)
        } else if job.background {
            send_json(initial)
        } else {
            send_json(job.snapshot())
        };
        response
            .headers_mut()
            .insert("x-request-id", request_id_header(&request_id));
        response
            .headers_mut()
            .insert("x-response-id", request_id_header(&job.pin.id));
        response
    }
}
#[derive(Default, serde::Deserialize)]
struct Retrieve {
    #[serde(default)]
    stream: bool,
    starting_after: Option<i64>,
}

pub(super) async fn control(
    State(gateway): State<Arc<Gateway>>,
    Path(id): Path<String>,
    request: Request,
) -> Result<Response, ApiError> {
    let service = request.extensions().get::<Arc<Service>>().map(Arc::as_ref);
    let client = gateway.authorize(request.headers(), P, service).await?;
    let registry = &gateway.responses;
    let job = registry.find(&client, &id).ok_or_else(missing)?;
    let active = request
        .extensions()
        .get::<axum::extract::ConnectInfo<transport::Activity>>()
        .map(|a| a.0.enter());
    let method = request.method();
    if method == axum::http::Method::POST {
        return timeout(Duration::from_secs(10), async {
            if job.background
                && let Some(disk) = registry.journal()
            {
                disk.cancel(&id).await?;
            }
            Ok(send_json(job.cancel().await?))
        })
        .await
        .map_err(|_| journal_delayed())?;
    }
    if job.delayed() {
        return Err(journal_delayed());
    }
    if method == axum::http::Method::DELETE {
        if job.state.lock().unwrap().expires.is_none() {
            return Err(ApiError::new(
                P,
                409,
                "response_in_progress",
                "Cancel a running background response before deleting it",
            ));
        }
        if job.background
            && let Some(disk) = registry.journal()
        {
            disk.delete(&id).await?;
        }
        if registry.jobs.lock().unwrap().remove(&id).is_none() {
            return Err(missing());
        }
        return Ok(no_cache(
            Json(json!({"id":id,"object":"response.deleted","deleted":true})).into_response(),
        ));
    }
    let query = Query::<Retrieve>::try_from_uri(request.uri())
        .map_err(|_| bad("Invalid response query"))?
        .0;
    if query.stream {
        let start = match query.starting_after {
            None | Some(-1) => 0,
            Some(n) if n >= 0 => (n as u64) + 1,
            _ => return Err(bad("Invalid starting_after")),
        };
        job.subscribe(start, registry.reader()?, active, None)
    } else {
        if query.starting_after.is_some() {
            return Err(bad("starting_after requires stream:true"));
        }
        Ok(send_json(job.snapshot()))
    }
}
