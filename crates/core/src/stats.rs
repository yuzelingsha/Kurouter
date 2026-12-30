use crate::{
    Protocol,
    pricing::{CostTotals, ModelPrice, ModelPrices, RequestCost},
    protocol::ApiError,
};
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
    },
    time::{Instant, SystemTime, UNIX_EPOCH},
};
use tokio_util::sync::CancellationToken;

pub const RECENT_LIMIT: usize = 64;

#[derive(Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Success,
    Failed,
    Interrupted,
    Cancelled,
    Stopped,
}
impl Outcome {
    pub fn label(self) -> &'static str {
        match self {
            Self::Success => "成功",
            Self::Failed => "失败",
            Self::Interrupted => "流式中断",
            Self::Cancelled => "客户端取消",
            Self::Stopped => "服务停止",
        }
    }
}

/// A code chosen by this program, never upstream text.
pub type Label = &'static str;

// The history is written by this program. The set of codes is small, so
// keeping each distinct one avoids turning every live record into owned text.
fn label<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Label, D::Error> {
    use serde::Deserialize;
    static KNOWN: Mutex<std::collections::BTreeSet<Label>> = Mutex::new(std::collections::BTreeSet::new());
    let text = std::borrow::Cow::<str>::deserialize(d)?;
    let mut known = KNOWN.lock().expect("label lock");
    if let Some(label) = known.get(text.as_ref()) {
        return Ok(label);
    }
    if known.len() >= 256 || text.len() > 64 {
        return Ok("unknown");
    }
    let label: Label = Box::leak(text.into_owned().into_boxed_str());
    known.insert(label);
    Ok(label)
}

#[derive(Clone, Serialize, serde::Deserialize)]
pub struct Failure {
    #[serde(deserialize_with = "label")]
    pub kind: Label,
    pub status: u16,
    pub upstream_status: Option<u16>,
}
impl Failure {
    pub fn label(&self) -> &'static str {
        match self.kind {
            "insufficient_quota" => return "上游账号额度不足",
            "clock_limit" => return "单次响应的时钟调用次数已达上限",
            "upstream_access_denied" => return "上游网站拦截访问",
            "upstream_region_denied" => return "上游不支持当前地区",
            "upstream_model_denied" => return "上游未开放该模型权限",
            "upstream_key_denied" => return "上游拒绝 API 密钥",
            "upstream_ip_denied" => return "上游限制访问地址",
            "upstream_client_denied" => return "上游限制客户端类型",
            "upstream_forbidden" => return "上游拒绝访问，原因未明确",
            _ => {}
        }
        match self.upstream_status {
            Some(401 | 403) => "上游授权被拒绝",
            Some(429) => "上游请求过多",
            Some(404) => "上游模型或地址不可用",
            Some(408 | 504) => "上游超时",
            Some(400 | 422) => "上游不接受请求参数",
            Some(500..=599) => "上游服务故障",
            _ => match (self.status, self.kind) {
                (_, "account_unavailable_error") => "官方账号暂不可用",
                (400, _) => "参数或协议不兼容",
                (404, _) => "没有渠道提供这个模型",
                (408 | 504, _) => "请求超时",
                (413, _) => "请求体过大",
                (429, _) => "请求过多",
                (503, "overloaded_error") => "没有可用上游",
                _ => "连接或上游响应异常",
            },
        }
    }
}

#[derive(Clone, Serialize, serde::Deserialize)]
pub struct Attempt {
    pub provider_id: String,
    pub route_id: String,
    pub failure: Option<Failure>,
}

#[derive(Clone, Copy, Default, Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct TokenUsage {
    pub input: Option<u64>,
    pub output: Option<u64>,
    pub cache_read: Option<u64>,
    pub cache_write: Option<u64>,
}
impl TokenUsage {
    fn combine(self, other: Self, complete: bool) -> Self {
        let sum = |a: Option<u64>, b: Option<u64>| match (a, b) {
            (Some(a), Some(b)) => a.checked_add(b),
            _ if complete => None,
            _ => a.or(b),
        };
        Self {
            input: sum(self.input, other.input),
            output: sum(self.output, other.output),
            cache_read: sum(self.cache_read, other.cache_read),
            cache_write: sum(self.cache_write, other.cache_write),
        }
    }
    pub fn cache_hit_rate(&self) -> Option<f64> {
        let (read, input) = (self.cache_read?, self.input?);
        (input > 0 && read <= input).then(|| read as f64 / input as f64)
    }
}

#[derive(Clone, Serialize, serde::Deserialize)]
pub struct RequestRecord {
    /// Opaque client ID only, never a token or its fingerprint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    pub id: String,
    pub started_at: u64,
    pub protocol: Protocol,
    #[serde(deserialize_with = "label")]
    pub operation: Label,
    #[serde(deserialize_with = "label")]
    pub transport: Label,
    pub local_estimate: bool,
    pub first_event_ms: Option<u64>,
    // Only a configured public alias, never a raw unrecognized request model.
    pub model: Option<String>,
    pub stream: Option<bool>,
    pub committed: bool,
    pub http_status: Option<u16>,
    pub outcome: Outcome,
    pub elapsed_ms: u64,
    pub usage: TokenUsage,
    pub average_tps: Option<f64>,
    pub cost: RequestCost,
    // Internal continuations are neither retries nor extra client requests.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub clock_rounds: Vec<TokenUsage>,
    pub attempts: Vec<Attempt>,
    pub failure: Option<Failure>,
}

impl RequestRecord {
    fn clock_total(&self, complete: bool) -> Option<TokenUsage> {
        self.clock_rounds
            .iter()
            .copied()
            .reduce(|a, b| a.combine(b, complete))
    }
    // Preserve measured work on interruption even when the last step
    // didn't report usage. Rates and cost still require complete counters.
    pub(crate) fn known_usage(&self) -> TokenUsage {
        self.clock_total(false).unwrap_or(self.usage)
    }
}

/// The overview and request filters use the same bounded history and formulas.
#[derive(Default)]
pub struct UsageSummary {
    pub input: Option<u64>,
    pub output: Option<u64>,
    timed_output: u64,
    timed_ms: u64,
    // Counters include every reported part. The ratio needs a matched
    // input and read counter from the same complete sample.
    pub cache_read: Option<u64>,
    pub cache_write: Option<u64>,
    cache_hits: u64,
    cache_input: u64,
    pub cache_samples: usize,
    pub costs: CostTotals,
}

impl UsageSummary {
    pub fn from_records<'a>(records: impl IntoIterator<Item = &'a RequestRecord>) -> Self {
        let mut summary = Self::default();
        for record in records {
            summary.add(record);
        }
        summary
    }

    pub fn add(&mut self, record: &RequestRecord) {
        self.costs.add(record.cost);
        let known = record.known_usage();
        sum_known(&mut self.input, known.input);
        sum_known(&mut self.output, known.output);
        sum_known(&mut self.cache_read, known.cache_read);
        sum_known(&mut self.cache_write, known.cache_write);
        if let (Some(output), Some(_)) = (record.usage.output, record.average_tps) {
            self.timed_output = self.timed_output.saturating_add(output);
            self.timed_ms = self.timed_ms.saturating_add(record.elapsed_ms);
        }
        if record.usage.cache_hit_rate().is_some() {
            self.cache_hits = self
                .cache_hits
                .saturating_add(record.usage.cache_read.unwrap());
            self.cache_input = self.cache_input.saturating_add(record.usage.input.unwrap());
            self.cache_samples += 1;
        }
    }

    pub fn average_tps(&self) -> Option<f64> {
        (self.timed_ms > 0).then(|| self.timed_output as f64 * 1000.0 / self.timed_ms as f64)
    }

    pub fn cache_hit_rate(&self) -> Option<f64> {
        (self.cache_input > 0).then(|| self.cache_hits as f64 / self.cache_input as f64)
    }
}

fn sum_known(total: &mut Option<u64>, value: Option<u64>) {
    if let Some(value) = value {
        *total = Some(total.unwrap_or(0).saturating_add(value));
    }
}
use tokio::sync::OwnedSemaphorePermit;

#[derive(Default)]
pub struct Stats {
    recent: Mutex<Arc<VecDeque<Arc<RequestRecord>>>>,
    upstream: Mutex<std::collections::BTreeMap<String, SupplierUsage>>,
    prices: Mutex<ModelPrices>,
    costs: Mutex<CostTotals>,
    request_logging: AtomicBool,
    pub requests: AtomicU64,
    pub local_estimates: AtomicU64,
    pub succeeded: AtomicU64,
    pub failed: AtomicU64,
    pub cancelled: AtomicU64,
    pub active: AtomicU64,
    pub retries: AtomicU64,
    pub input_tokens: AtomicU64,
    pub output_tokens: AtomicU64,
}

// One record per HTTP API supplier, separate from downstream API Key totals.
// Count each actual attempt once, including failures hidden by a later retry.
#[derive(Default, Clone, Copy)]
struct Bucket {
    slot: u64,
    success: u64,
    failed: u64,
}
#[derive(Default, Clone)]
struct SupplierUsage {
    latest: u64,
    success: u64,
    failed: u64,
    buckets: [Bucket; 20],
}
impl Stats {
    fn upstream_result(&self, id: &str, success: bool) {
        let slot = crate::oauth::unix_time() / 600;
        let mut map = self.upstream.lock().unwrap();
        if map.len() >= 256
            && !map.contains_key(id)
            && let Some(old) = map
                .iter()
                .min_by_key(|(_, e)| e.latest)
                .map(|(k, _)| k.clone())
        {
            map.remove(&old);
        }
        let e = map.entry(id.to_owned()).or_default();
        e.latest = slot;
        let b = &mut e.buckets[(slot % 20) as usize];
        if b.slot != slot {
            *b = Bucket {
                slot,
                ..Default::default()
            };
        }
        if success {
            b.success += 1;
            e.success += 1;
        } else {
            b.failed += 1;
            e.failed += 1;
        }
    }
    pub fn supplier_usage(&self, providers: &[crate::Provider]) -> serde_json::Value {
        use serde_json::json;
        let current = crate::oauth::unix_time() / 600;
        let clock = |slot: u64| {
            let m = (slot * 10 + 480) % 1440;
            format!("{:02}:{:02}", m / 60, m % 60)
        };
        let labels: Vec<_> = (0..20u64)
            .rev()
            .map(|delta| {
                let slot = current.saturating_sub(delta);
                (slot, format!("{}-{}", clock(slot), clock(slot + 1)))
            })
            .collect();
        let mut result = json!({});
        let data = self.upstream.lock().unwrap().clone();
        for p in providers
            .iter()
            .filter(|p| p.oauth_account.is_none() && !crate::plugins::is_plugin(p))
        {
            let e = data.get(&p.id).cloned().unwrap_or_default();
            let recent: Vec<_> = labels
                .iter()
                .map(|&(slot, ref time)| {
                    let b = e.buckets[(slot % 20) as usize];
                    let (success, failed) = if b.slot == slot {
                        (b.success, b.failed)
                    } else {
                        (0, 0)
                    };
                    json!({"time":time,"success":success,"failed":failed})
                })
                .collect();
            // CPA uses the URL and the plaintext credential as a map key.
            // This endpoint only ever publishes the stable provider identifier.
            let name = p.name.trim().to_lowercase();
            result[if name.is_empty() { "unknown" } else { &name }][&p.id] =
                json!({"success":e.success,"failed":e.failed,"recent_requests":recent});
        }
        result
    }
}

#[derive(Default, Serialize)]
pub struct StatsSnapshot {
    pub requests: u64,
    pub local_estimates: u64,
    pub succeeded: u64,
    pub failed: u64,
    pub cancelled: u64,
    pub active: u64,
    pub retries: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub costs: CostTotals,
}

impl Stats {
    pub fn set_model_prices(&self, prices: ModelPrices) {
        *self.prices.lock().expect("model prices lock") = prices;
    }

    pub fn enable_request_logging(&self) {
        self.request_logging.store(true, Relaxed);
    }
    pub fn recent(&self) -> Vec<RequestRecord> {
        self.recent_snapshot()
            .iter()
            .map(|record| record.as_ref().clone())
            .collect()
    }
    /// Newest first. A reader holds neither the writer lock nor a copy of the request metadata.
    pub fn recent_snapshot(&self) -> Arc<VecDeque<Arc<RequestRecord>>> {
        Arc::clone(&self.recent.lock().expect("recent request lock"))
    }
    /// Continue from the saved history after a restart. Counters stay at zero,
    /// they describe this run only.
    pub(crate) fn restore_recent(&self, records: Vec<RequestRecord>) {
        let mut recent = self.recent.lock().expect("recent request lock");
        if recent.is_empty() {
            *recent = Arc::new(records.into_iter().take(RECENT_LIMIT).map(Arc::new).collect());
        }
    }
    pub fn clear_recent(&self) {
        *self.recent.lock().expect("recent request lock") = Arc::default();
    }
    pub fn snapshot(&self) -> StatsSnapshot {
        StatsSnapshot {
            requests: self.requests.load(Relaxed),
            local_estimates: self.local_estimates.load(Relaxed),
            succeeded: self.succeeded.load(Relaxed),
            failed: self.failed.load(Relaxed),
            cancelled: self.cancelled.load(Relaxed),
            active: self.active.load(Relaxed),
            retries: self.retries.load(Relaxed),
            input_tokens: self.input_tokens.load(Relaxed),
            output_tokens: self.output_tokens.load(Relaxed),
            costs: *self.costs.lock().expect("request costs lock"),
        }
    }
}

// Only metering and bounded diagnostics cross the process boundary. No
// untrusted model, input, provider address, or credential enters this record.
#[derive(Clone, Serialize, serde::Deserialize)]
pub(crate) struct JobMeter {
    pub outcome: Outcome,
    pub usage: TokenUsage,
    pub rounds: Vec<TokenUsage>,
    pub status: Option<u16>,
    pub first_event_ms: Option<u64>,
    pub elapsed_ms: u64,
    pub attempts: u16,
    pub upstream_status: Option<u16>,
}

impl Default for JobMeter {
    fn default() -> Self {
        Self {
            outcome: Outcome::Interrupted,
            usage: TokenUsage::default(),
            rounds: vec![],
            status: None,
            first_event_ms: None,
            elapsed_ms: 0,
            attempts: 0,
            upstream_status: None,
        }
    }
}
pub(crate) type MeterSlot = Arc<Mutex<Option<JobMeter>>>;

pub(crate) struct InFlight {
    // A gateway observing a durable producer only reports its committed
    // receipt. Dropping this observer on shutdown is not a cancellation.
    observing: bool,
    meter: Option<MeterSlot>,
    stats: Arc<Stats>,
    access: Option<Arc<crate::access::Access>>,
    history: Option<Arc<crate::access::Access>>,
    permit: Option<OwnedSemaphorePermit>,
    completed: bool,
    supplier: Option<String>,
    usage_channel: Option<String>,
    record: RequestRecord,
    since: Instant,
    usage: crate::sse::Usage,
    price: Option<ModelPrice>,
    usage_protocol: Option<Protocol>,
    shutdown: CancellationToken,
}

impl InFlight {
    pub fn new(
        stats: Arc<Stats>,
        permit: OwnedSemaphorePermit,
        protocol: Protocol,
        id: String,
        shutdown: CancellationToken,
    ) -> Self {
        stats.requests.fetch_add(1, Relaxed);
        stats.active.fetch_add(1, Relaxed);
        Self {
            observing: false,
            meter: None,
            stats,
            access: None,
            history: None,
            permit: Some(permit),
            completed: false,
            supplier: None,
            usage_channel: None,
            record: RequestRecord {
                client_id: None,
                id,
                protocol,
                operation: "inference",
                transport: "http",
                local_estimate: false,
                first_event_ms: None,
                started_at: SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs(),
                model: None,
                stream: None,
                committed: false,
                http_status: None,
                outcome: Outcome::Cancelled,
                elapsed_ms: 0,
                usage: TokenUsage::default(),
                average_tps: None,
                cost: RequestCost::Unpriced,
                clock_rounds: Vec::new(),
                attempts: Vec::new(),
                failure: None,
            },
            since: Instant::now(),
            usage: crate::sse::Usage::default(),
            price: None,
            usage_protocol: None,
            shutdown,
        }
    }
    pub(crate) fn ignore_replay(&mut self) {
        self.observing = true;
    }
    pub(crate) fn observe_job(&mut self, started: u64, client: &str) {
        self.access = None;
        self.observing = true;
        self.record.started_at = started;
        self.record.client_id = Some(client.to_owned());
    }
    pub(crate) fn meter_job(&mut self, started: u64, meter: MeterSlot) {
        self.record.started_at = started;
        self.meter = Some(meter);
    }
    fn job_meter(&self, finished: bool) -> JobMeter {
        let r = &self.record;
        JobMeter {
            outcome: if finished {
                r.outcome
            } else {
                Outcome::Interrupted
            },
            usage: self.clock_usage(),
            rounds: r.clock_rounds.clone(),
            status: r.http_status,
            first_event_ms: r.first_event_ms,
            elapsed_ms: self.since.elapsed().as_millis().min(u64::MAX as u128) as u64,
            attempts: r.attempts.len() as u16,
            upstream_status: r.failure.as_ref().and_then(|e| e.upstream_status),
        }
    }
    fn checkpoint_meter(&self, finished: bool) {
        if let Some(slot) = &self.meter {
            *slot.lock().unwrap() = Some(self.job_meter(finished));
        }
    }
    // The durable pre-send transaction must cover every completed round,
    // even if a previous async flush hasn't run yet. Preview the next unknown
    // step without treating an expired or rejected send as actual model work.
    pub(crate) fn sending_meter(&self, new_round: bool, new_attempt: bool) -> Option<JobMeter> {
        let slot = self.meter.as_ref()?;
        let mut meter = self.job_meter(false);
        if new_attempt {
            meter.attempts = meter.attempts.saturating_add(1);
        }
        if new_round {
            meter.rounds.push(TokenUsage::default());
            meter.usage = TokenUsage::default();
        }
        // The same worker drives both the execution future and the periodic
        // flush. An old pending snapshot must not overwrite this barrier.
        slot.lock().unwrap().take();
        Some(meter)
    }
    pub(crate) fn job_record(
        &self,
        meter: &JobMeter,
        provider: &str,
        route: &str,
    ) -> RequestRecord {
        let mut r = self.record.clone();
        r.elapsed_ms = meter.elapsed_ms;
        r.first_event_ms = meter.first_event_ms;
        r.committed = r.stream == Some(true) || meter.status == Some(200);
        r.http_status = meter.status;
        r.usage = meter.usage;
        r.clock_rounds.clone_from(&meter.rounds);
        r.outcome = meter.outcome;
        r.average_tps = r
            .usage
            .output
            .and_then(|n| (r.elapsed_ms > 0).then(|| n as f64 * 1000.0 / r.elapsed_ms as f64));
        r.failure =
            matches!(meter.outcome, Outcome::Failed | Outcome::Interrupted).then_some(Failure {
                kind: "api_error",
                status: meter.status.filter(|n| *n >= 400).unwrap_or(502),
                upstream_status: meter.upstream_status,
            });
        for i in 0..meter.attempts {
            r.attempts.push(Attempt {
                provider_id: provider.to_owned(),
                route_id: route.to_owned(),
                failure: if i + 1 < meter.attempts {
                    Some(Failure {
                        kind: "api_error",
                        status: 401,
                        upstream_status: Some(401),
                    })
                } else {
                    r.failure.clone()
                },
            });
        }
        r
    }
    pub(crate) fn publish_job(
        &mut self,
        access: Arc<crate::access::Access>,
        record: RequestRecord,
    ) {
        // The receipt already settled the ledger, only the history is missing.
        self.history = Some(access);
        debug_assert!(self.observing);
        self.observing = false;
        self.completed = true;
        self.usage_protocol = Some(Protocol::Responses);
        if let Some(a) = record.attempts.last() {
            self.price = self.stats.prices.lock().unwrap().get(&a.route_id).copied();
        }
        self.stats
            .retries
            .fetch_add(record.attempts.len().saturating_sub(1) as u64, Relaxed);
        let known = record.known_usage();
        self.stats
            .input_tokens
            .fetch_add(known.input.unwrap_or(0), Relaxed);
        self.stats
            .output_tokens
            .fetch_add(known.output.unwrap_or(0), Relaxed);
        let count = match record.outcome {
            Outcome::Success => &self.stats.succeeded,
            Outcome::Failed | Outcome::Interrupted => &self.stats.failed,
            _ => &self.stats.cancelled,
        };
        count.fetch_add(1, Relaxed);
        self.record = record;
    }
    pub(crate) fn operation(&mut self, op: crate::endpoint::Operation, websocket: bool) {
        use crate::endpoint::Operation;
        self.record.operation = match op {
            Operation::Inference => "inference",
            Operation::Compact => "compact",
            Operation::Count => "count_tokens",
            Operation::Generate => "image_generation",
            Operation::Edit => "image_edit",
        };
        if websocket {
            self.record.transport = "websocket";
        }
    }
    pub(crate) fn local_estimate(&mut self) {
        self.record.local_estimate = true;
        self.stats.local_estimates.fetch_add(1, Relaxed);
    }
    pub fn attach_client(&mut self, access: Arc<crate::access::Access>, id: String) {
        self.record.client_id = Some(id);
        self.history = Some(access.clone());
        self.access = Some(access);
    }
    pub fn metadata(&mut self, model: &str, stream: bool) {
        self.record.model = Some(model.into());
        self.record.stream = Some(stream);
    }
    pub(crate) fn sending_supplier(&mut self, id: &str) {
        self.supplier = Some(id.to_owned());
    }
    fn supplier_result(&mut self, success: bool) {
        if let Some(id) = self.supplier.take() {
            self.stats.upstream_result(&id, success);
        }
    }
    pub(crate) fn attempt_provider(&mut self, provider: &crate::Provider, route_id: &str) {
        // Capture only the final logical channel for managed usage settlement.
        // Never infer a plugin's site from an account ID after a reload.
        self.usage_channel = self.access.as_ref().map(|_| crate::access::hourly::channel_key(provider));
        self.attempt(&provider.id, route_id);
    }
    pub fn attempt(&mut self, provider_id: &str, route_id: &str) {
        self.supplier_result(false);
        self.usage = crate::sse::Usage::default();
        self.usage_protocol = None;
        self.record.clock_rounds.clear();
        self.price = self
            .stats
            .prices
            .lock()
            .expect("model prices lock")
            .get(route_id)
            .copied();
        // Only dispatched requests and their replays enter the attempt history.
        self.record.attempts.push(Attempt {
            provider_id: provider_id.into(),
            route_id: route_id.into(),
            failure: None,
        });
    }
    pub(crate) fn started_at(&self) -> i64 {
        self.record.started_at as i64
    }
    // A rejected continuation can be replayed once on the same account.
    // Keep completed clock rounds and their usage intact.
    pub(crate) fn retry_clock_round(&mut self) {
        if let Some(last) = self.record.attempts.last_mut() {
            last.failure = Some(Failure {
                kind: "api_error",
                status: 401,
                upstream_status: Some(401),
            });
            let replay = Attempt { failure: None, ..last.clone() };
            self.record.attempts.push(replay);
            self.stats.retries.fetch_add(1, Relaxed);
            self.checkpoint_meter(false);
        }
    }
    pub(crate) fn begin_clock_round(&mut self) {
        self.usage = crate::sse::Usage::default();
        self.record.clock_rounds.push(TokenUsage::default());
        self.checkpoint_meter(false);
    }
    pub(crate) fn clock_usage(&self) -> TokenUsage {
        self.record.clock_total(true).unwrap_or(self.usage.tokens)
    }
    pub fn observe_usage(&mut self, protocol: Protocol, value: &serde_json::Value) {
        self.usage_protocol = Some(protocol);
        let before = self.usage.tokens;
        self.usage.observe(protocol, value);
        let after = self.usage.tokens;
        if let Some(round) = self.record.clock_rounds.last_mut() {
            *round = after;
        }
        if before != after {
            self.checkpoint_meter(false);
        }
        self.stats.input_tokens.fetch_add(
            after
                .input
                .unwrap_or(0)
                .saturating_sub(before.input.unwrap_or(0)),
            Relaxed,
        );
        self.stats.output_tokens.fetch_add(
            after
                .output
                .unwrap_or(0)
                .saturating_sub(before.output.unwrap_or(0)),
            Relaxed,
        );
    }
    pub(crate) fn metered(&self) -> bool {
        let usage = &self.usage.tokens;
        [
            usage.input,
            usage.output,
            usage.cache_read,
            usage.cache_write,
        ]
        .into_iter()
        .flatten()
        .any(|n| n > 0)
    }
    fn record_metrics(&mut self) {
        let elapsed = self.since.elapsed();
        self.record.elapsed_ms = elapsed.as_millis().min(u64::MAX as u128) as u64;
        self.record.usage = self.clock_usage();
        // End-to-end average, including request parsing, retries and upstream waiting.
        self.record.average_tps = self.record.usage.output.and_then(|n| {
            (self.record.elapsed_ms > 0).then(|| n as f64 * 1000.0 / self.record.elapsed_ms as f64)
        });
    }
    pub fn failure(&mut self, error: &ApiError) {
        self.supplier_result(false);
        let failure = Failure {
            kind: error.kind,
            status: error.status.as_u16(),
            upstream_status: error.upstream_status,
        };
        if let Some(attempt) = self
            .record
            .attempts
            .last_mut()
            // A later local rejection must not overwrite the status of
            // the last request that actually reached an upstream.
            .filter(|attempt| !self.record.local_estimate && attempt.failure.is_none())
        {
            attempt.failure = Some(failure.clone());
        }
        self.record.failure = Some(failure);
    }
    pub fn commit(&mut self) {
        self.record.committed = true;
        self.record.first_event_ms =
            Some(self.since.elapsed().as_millis().min(u64::MAX as u128) as u64);
        self.record.http_status = Some(200);
    }
    pub fn error_response(mut self, error: ApiError) -> Response {
        self.failure(&error);
        self.record.http_status = Some(error.status.as_u16());
        if !self.shutdown.is_cancelled() {
            self.finish(false);
        }
        let mut response = error.into_response();
        response.headers_mut().insert(
            "x-request-id",
            self.record.id.parse().expect("hexadecimal request ID"),
        );
        response
    }
    // Record the completed upstream work now. Only the admission slot
    // follows an outstanding, potentially slow downstream body.
    pub(crate) fn finish_buffered(mut self) -> OwnedSemaphorePermit {
        self.finish(true);
        self.permit.take().expect("in-flight request owns its slot")
    }
    pub fn finish(&mut self, success: bool) {
        self.supplier_result(success);
        if !self.completed {
            if success {
                self.record.http_status = Some(200);
                self.record.outcome = Outcome::Success;
                self.record.failure = None;
                self.stats.succeeded.fetch_add(1, Relaxed);
            } else {
                self.record.outcome = if self.record.committed {
                    Outcome::Interrupted
                } else {
                    Outcome::Failed
                };
                self.stats.failed.fetch_add(1, Relaxed);
            }
            self.record_metrics();
            self.completed = true;
        }
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.stats.active.fetch_sub(1, Relaxed);
        if self.observing {
            self.stats.requests.fetch_sub(1, Relaxed);
            return;
        }
        if !self.completed {
            self.record.outcome = if self.shutdown.is_cancelled() {
                Outcome::Stopped
            } else {
                Outcome::Cancelled
            };
            self.stats.cancelled.fetch_add(1, Relaxed);
        }
        if !self.completed {
            self.record_metrics();
        }
        self.checkpoint_meter(true);
        self.record.cost = match self.price {
            None => RequestCost::Unpriced,
            Some(price) => match self.usage_protocol.and_then(|protocol| {
                if self.record.clock_rounds.is_empty() {
                    return price.estimate(self.record.usage, protocol);
                }
                self.record
                    .clock_rounds
                    .iter()
                    .try_fold(0u128, |sum, &usage| {
                        sum.checked_add(price.estimate(usage, protocol)?)
                    })
            }) {
                Some(amount_picos) => RequestCost::Estimated {
                    currency: price.currency,
                    amount_picos,
                },
                None => RequestCost::UnknownUsage,
            },
        };
        self.stats
            .costs
            .lock()
            .expect("request costs lock")
            .add(self.record.cost);
        if self.stats.request_logging.load(Relaxed) {
            tracing::info!(request_id=%self.record.id,protocol=self.record.protocol.label(),model=self.record.model.as_deref().unwrap_or("-"),outcome=self.record.outcome.label(),elapsed_ms=self.record.elapsed_ms,input_tokens=?self.record.usage.input,output_tokens=?self.record.usage.output,cache_read_tokens=?self.record.usage.cache_read,cache_write_tokens=?self.record.usage.cache_write,average_tps=?self.record.average_tps,attempts=self.record.attempts.len(),provider_id=self.record.attempts.last().map(|a|a.provider_id.as_str()).unwrap_or("-"),error_kind=self.record.failure.as_ref().map(|f|f.kind).unwrap_or("-"),http_status=?self.record.http_status,upstream_status=?self.record.failure.as_ref().and_then(|f|f.upstream_status),"Inference finished");
        }
        if let (Some(access), Some(id)) = (&self.access, &self.record.client_id) {
            access.record(id, &self.record, self.usage_channel.as_deref());
        }
        let record = Arc::new(self.record.clone());
        if let Some(access) = &self.history {
            access.remember(record.clone());
        }
        let mut recent = self.stats.recent.lock().expect("recent request lock");
        let recent = Arc::make_mut(&mut *recent);
        if recent.len() >= RECENT_LIMIT {
            recent.pop_back();
        }
        recent.push_front(record);
    }
}
