use crate::{
    config::{AppConfig, Protocol, Provider, Route},
    protocol::{ApiError, Request},
};
use serde::Serialize;
use std::{
    collections::{HashMap, hash_map::DefaultHasher},
    hash::{Hash, Hasher},
    time::{Duration, Instant},
};

/// Static entry points for the management UI. This never selects a candidate,
/// checks credentials, or predicts acceptance of protocol-specific fields.
#[derive(Default)]
pub struct RouteEndpoints {
    pub native: Vec<Protocol>,
    pub converted: Vec<Protocol>,
    pub image_generation: bool,
    pub image_edit: bool,
}

impl RouteEndpoints {
    pub fn is_empty(&self) -> bool {
        self.native.is_empty() && self.converted.is_empty() && !self.image_generation && !self.image_edit
    }
}

pub fn route_endpoints(config: &AppConfig, provider: &Provider, route: &Route) -> RouteEndpoints {
    use crate::{bridge, endpoint::Operation};
    let image_route = config.settings.image_routes.contains(&route.id);
    let accepts = |op: Operation| op.accepts(provider, route, image_route);
    let mut entries = RouteEndpoints {
        image_generation: accepts(Operation::Generate),
        image_edit: accepts(Operation::Edit) && route.capabilities.vision,
        ..RouteEndpoints::default()
    };
    if accepts(Operation::Inference) {
        for protocol in [Protocol::Openai, Protocol::Claude, Protocol::Responses, Protocol::Gemini] {
            if bridge::native(protocol, provider) {
                entries.native.push(protocol);
            } else if bridge::routable(protocol, provider) {
                entries.converted.push(protocol);
            }
        }
    }
    entries
}

#[derive(Clone)]
pub struct Candidate {
    pub provider: Provider,
    pub route: Route,
}

impl From<(&Provider, &Route)> for Candidate {
    fn from((provider, route): (&Provider, &Route)) -> Self {
        Self {
            provider: provider.clone(),
            route: route.clone(),
        }
    }
}

/// What the gateway concludes itself. It ranks routes and ends with a success.
/// Delays which an upstream names are kept apart, see `Router::stated`.
#[derive(Clone, Default)]
struct Health {
    failures: u32,
    /// Failures in a row that say the upstream itself is unwell. A rate limit
    /// is an answer, so it ends the row.
    faults: u32,
    /// Requests which fail together tell no more than one of them.
    counted: Option<Instant>,
    until: Option<Instant>,
    /// When a route that is limited or unwell and has no substitute may be tried
    /// again.
    probe: Option<Instant>,
    status: u16,
    reason: &'static str,
}
impl Health {
    /// Turned requests away a moment ago. The next one shows whether that is
    /// over, before all who wait come at once.
    fn wary(&self, now: Instant) -> bool {
        (matches!(self.status, 429 | 503 | 529) || self.unwell())
            && self.until.is_some_and(|t| t + PROBE * 10 > now)
    }
    fn unwell(&self) -> bool {
        self.faults >= 3 && !matches!(self.status, 401 | 403 | 404 | 429)
    }
    /// Each attempt at an upstream that hangs takes long and occupies a place.
    fn pace(&self) -> Duration {
        if matches!(self.status, 408 | 504) { PROBE * 10 } else { PROBE }
    }
}

#[derive(Clone)]
struct Sticky {
    route: String,
    expires: Instant,
}

#[derive(Default)]
pub struct Router {
    pub(crate) successor: Option<crate::gateway::Successor>,
    observed: HashMap<(String, &'static str), Instant>,
    /// Another model of the same account was limited.
    pools: HashMap<(String, &'static str), Instant>,
    /// The allowance of all models of an account is used up.
    spent: HashMap<(String, &'static str), Instant>,
    /// Delays named by the upstream, by provider and its own model name. Other
    /// aliases of the model share them and nothing shortens them.
    stated: HashMap<(String, String), Instant>,
    health: HashMap<String, Health>,
    // A denial is scoped to the provider. An actual credential change can
    // clear it sooner than the next probe, mere enablement cannot.
    auth_blocked: HashMap<String, (Instant, Option<[u8; 32]>)>,
    sessions: HashMap<u64, Sticky>,
    rotation: HashMap<(String, Protocol, crate::endpoint::Operation), u64>,
}

#[derive(Serialize)]
pub struct HealthSnapshot {
    pub route_id: String,
    pub cooldown_secs: u64,
    pub blocked: bool,
    /// Not asked at all for now. Otherwise a pause only puts other routes first.
    pub refused: bool,
    pub failures: u32,
    pub reason: String,
}

/// Pace of single attempts at an upstream that has no substitute.
const PROBE: Duration = Duration::from_secs(1);

/// The same service with the same access, however it is labelled.
fn same_upstream(a: &Provider, b: &Provider) -> bool {
    let bare = |p: &Provider| Provider { name: String::new(), enabled: true, ..p.clone() };
    bare(a) == bare(b)
}

// An official account can expose more than one alias for the same allowance.
fn pool(p: &Provider, r: &Route) -> Option<(String, &'static str)> {
    if crate::plugins::is_plugin(p) {
        return Some((p.id.clone(), "Plugin"));
    }
    let id = p.oauth_account.as_ref()?;
    let model = r.upstream_model.to_ascii_lowercase();
    let name = match p.protocol {
        Protocol::Responses => "Codex",
        Protocol::Gemini if model.starts_with("gemini") => "Gemini",
        Protocol::Gemini if model.starts_with("claude") || model.starts_with("gpt") => {
            "Claude / GPT"
        }
        _ => return None,
    };
    Some((id.clone(), name))
}
impl Router {
    pub(crate) fn for_reload(&self, old: &AppConfig, new: &AppConfig) -> Self {
        let unchanged: std::collections::HashSet<_> = new
            .providers
            .iter()
            .filter(|p| old.providers.iter().any(|o| same_upstream(p, o)))
            .map(|p| &p.id)
            .collect();
        let kept: std::collections::HashSet<_> = new
            .routes
            .iter()
            .filter(|r| {
                unchanged.contains(&r.provider_id)
                    && old.routes.iter().any(|o| {
                        o.id == r.id
                            && o.provider_id == r.provider_id
                            && o.upstream_model == r.upstream_model
                            && o.public_model == r.public_model
                    })
            })
            .map(|r| &r.id)
            .collect();
        Self {
            successor: None,
            observed: self
                .observed
                .iter()
                .filter(|(_, t)| **t > Instant::now())
                .map(|(k, v)| (k.clone(), *v))
                .collect(),
            pools: Self::live_pools(&self.pools, new),
            spent: Self::live_pools(&self.spent, new),
            stated: self
                .stated
                .iter()
                .filter(|((id, _), until)| **until > Instant::now() && unchanged.contains(id))
                .map(|(k, v)| (k.clone(), *v))
                .collect(),
            health: self
                .health
                .iter()
                .filter(|(id, _)| kept.contains(*id))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            auth_blocked: self
                .auth_blocked
                .iter()
                .filter(|(id, _)| unchanged.contains(*id))
                .map(|(k, v)| (k.clone(), *v))
                .collect(),
            sessions: self
                .sessions
                .iter()
                .filter(|(_, s)| kept.contains(&s.route))
                .map(|(k, v)| (*k, v.clone()))
                .collect(),
            rotation: self
                .rotation
                .iter()
                .filter(|((model, _, _), _)| new.routes.iter().any(|r| &r.public_model == model))
                .map(|(k, n)| (k.clone(), *n))
                .collect(),
        }
    }
    fn live_pools(
        pools: &HashMap<(String, &'static str), Instant>,
        config: &AppConfig,
    ) -> HashMap<(String, &'static str), Instant> {
        pools
            .iter()
            .filter(|((id, _), until)| {
                **until > Instant::now()
                    && config.providers.iter().any(|p| {
                        p.oauth_account.as_ref() == Some(id)
                            || (crate::plugins::is_plugin(p) && &p.id == id)
                    })
            })
            .map(|(k, v)| (k.clone(), *v))
            .collect()
    }
    fn until(&self, p: &Provider, r: &Route) -> Option<Instant> {
        let key = pool(p, r);
        let shared = |m: &HashMap<_, Instant>| key.as_ref().and_then(|k| m.get(k)).copied();
        self.health
            .get(&r.id)
            .and_then(|h| h.until)
            .max(self.auth_blocked.get(&p.id).map(|v| v.0))
            .max(self.stated.get(&(p.id.clone(), r.upstream_model.clone())).copied())
            .max(shared(&self.pools))
            .max(shared(&self.spent))
            .max(shared(&self.observed))
    }
    /// Whether asking this upstream now is pointless, rather than merely worse
    /// than asking another one. A pause the gateway guessed only ranks routes:
    /// without an alternative it would turn one failure into many.
    pub(crate) fn refused(&self, p: &Provider, r: &Route) -> bool {
        let now = Instant::now();
        let key = pool(p, r);
        let shared = |m: &HashMap<_, Instant>| {
            key.as_ref().and_then(|k| m.get(k)).is_some_and(|t| *t > now)
        };
        self.auth_blocked.get(&p.id).is_some_and(|v| v.0 > now)
            || self.stated.get(&(p.id.clone(), r.upstream_model.clone())).is_some_and(|t| *t > now)
            || self.health.get(&r.id).is_some_and(|h| {
                h.until.is_some_and(|t| t > now)
                    && matches!(h.status, 401 | 403 | 404)
            })
            || shared(&self.spent)
            || shared(&self.observed)
    }
    /// How long asking this upstream stays pointless.
    pub(crate) fn refusal(&self, c: &Candidate) -> Option<Duration> {
        let until = self.until(&c.provider, &c.route).filter(|_| self.refused(&c.provider, &c.route))?;
        Some(until.saturating_duration_since(Instant::now()).max(Duration::from_millis(1)))
    }
    /// Asks for one more attempt at an upstream that just failed. Those who are
    /// told to wait take turns.
    pub(crate) fn turn(&mut self, c: &Candidate) -> Result<(), Duration> {
        let now = Instant::now();
        if let Some(wait) = self.refusal(c) {
            return Err(wait);
        }
        if let Some(h) = self.health.get_mut(&c.route.id).filter(|h| h.wary(now)) {
            if let Some(t) = h.probe.filter(|t| *t > now) {
                return Err(t.duration_since(now));
            }
            h.probe = Some(now + h.pace());
        }
        Ok(())
    }
    pub fn apply_quota(&mut self, id: &str, quota: &crate::oauth::AccountQuota) {
        let now = Instant::now();
        for name in ["Gemini", "Claude / GPT", "Codex"] {
            let empty = quota
                .metrics
                .iter()
                .filter(|m| m.name == name && m.remaining == Some(0.0));
            // Never block indefinitely based on an old observation.
            let seconds = empty
                .map(|m| {
                    let Some(reset) = m.resets_at.as_deref() else {
                        return 60;
                    };
                    let epoch = httpdate::parse_http_date(reset)
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_secs())
                        .or_else(|| {
                            time::OffsetDateTime::parse(
                                reset,
                                &time::format_description::well_known::Rfc3339,
                            )
                            .ok()
                            .map(|t| t.unix_timestamp().max(0) as u64)
                        });
                    epoch
                        .map(|v| v.saturating_sub(crate::oauth::unix_time()).min(300))
                        .unwrap_or(60)
                })
                .max();
            let key = (id.to_owned(), name);
            if let Some(n) = seconds.filter(|n| *n > 0) {
                self.observed.insert(key, now + Duration::from_secs(n));
            } else if quota
                .metrics
                .iter()
                .any(|m| m.name == name && m.remaining.is_some())
            {
                // Fresh quota can clear an observation, never a server Retry-After.
                self.observed.remove(&key);
            }
        }
    }
    pub fn available(&self, candidate: &Candidate) -> bool {
        self.until(&candidate.provider, &candidate.route)
            .is_none_or(|t| t <= Instant::now())
    }

    pub(crate) fn published(&self, p: &Provider, r: &Route) -> bool {
        let now = Instant::now();
        !self.auth_blocked.get(&p.id).is_some_and(|v| v.0 > now)
            && !self.health.get(&r.id).is_some_and(|h| {
                matches!(h.status, 401 | 403 | 404) && h.until.is_some_and(|t| t > now)
            })
    }

    pub fn plan(
        &mut self,
        config: &AppConfig,
        request: &Request,
        session: Option<&str>,
        eligible: impl Fn(&Provider) -> bool,
    ) -> Result<Vec<Candidate>, ApiError> {
        Ok(self
            .plan_for(config, request, session, eligible, Default::default(), &Default::default())?
            .into_iter()
            .take(config.settings.max_attempts)
            .map(Candidate::from)
            .collect())
    }
    // Keep the full ordering as borrowed references. A 429 can cool several
    // routes after planning; discarded candidates must not consume attempts.
    pub(crate) fn plan_for<'cfg>(
        &mut self,
        config: &'cfg AppConfig,
        request: &Request,
        session: Option<&str>,
        eligible: impl Fn(&Provider) -> bool,
        op: crate::endpoint::Operation,
        scope: &crate::access::ClientScope,
    ) -> Result<Vec<(&'cfg Provider, &'cfg Route)>, ApiError> {
        let protocol = request.protocol;
        let known: Vec<_> = config
            .routes
            .iter()
            .filter(|r| r.enabled && r.public_model == request.model)
            .filter_map(|r| {
                config
                    .providers
                    .iter()
                    .find(|p| p.id == r.provider_id && p.enabled)
                    .filter(|p| scope.allows(p, &r.public_model))
                    .map(|p| (p, r))
            })
            .collect();
        if known.is_empty() {
            return Err(ApiError::new(
                protocol,
                404,
                "model_not_found",
                "No enabled route for this model",
            ));
        }
        let compatible: Vec<_> = known
            .into_iter()
            .filter(|(p, r)| {
                op.accepts(p, r, config.settings.image_routes.contains(&r.id))
                    && (op.image()
                        || crate::bridge::routable(protocol, p))
                    && (!request.tools || r.capabilities.tools)
                    && (!request.thinking || r.capabilities.thinking)
                    && (!request.vision || r.capabilities.vision)
            })
            .collect();
        if compatible.is_empty() {
            return Err(ApiError::new(
                protocol,
                400,
                "invalid_request_error",
                "No route supports this protocol and the requested tools, thinking or vision features",
            ));
        }
        let now = Instant::now();
        // Paused routes stay behind the others: those may still turn out not to
        // accept this request, or not to belong to its conversation.
        let paused: std::collections::HashSet<&str> = compatible
            .iter()
            .filter(|(p, r)| self.until(p, r).is_some_and(|t| t > now))
            .map(|(_, r)| r.id.as_str())
            .collect();
        let mut candidates: Vec<_> = compatible
            .iter()
            .filter(|(p, r)| {
                eligible(p) && (!paused.contains(r.id.as_str()) || !self.refused(p, r))
            })
            .copied()
            .collect();
        // Asking one that keeps failing only costs time while there are others.
        let unwell = |r: &Route| {
            paused.contains(r.id.as_str()) && self.health.get(&r.id).is_some_and(Health::unwell)
        };
        if !candidates.iter().all(|(_, r)| unwell(r)) {
            candidates.retain(|(_, r)| !unwell(r));
        }
        // A burst must not run into a limit all at once when nothing else is
        // left. An upstream that was unwell is found to be back within a second.
        let wary = |r: &Route| self.health.get(&r.id).is_some_and(|h| h.wary(now));
        if !candidates.is_empty()
            && candidates.iter().all(|(_, r)| paused.contains(r.id.as_str()) || wary(r))
        {
            let next = |r: &Route| {
                self.health
                    .get(&r.id)
                    .filter(|h| h.wary(now))
                    .and_then(|h| h.probe)
                    .filter(|t| *t > now)
            };
            let soonest = candidates.iter().filter_map(|(_, r)| next(r)).min();
            let limited =
                candidates.iter().any(|(_, r)| self.health.get(&r.id).is_some_and(|h| h.status == 429));
            candidates.retain(|(_, r)| next(r).is_none());
            if candidates.is_empty() {
                let mut error = if limited {
                    ApiError::new(
                        protocol,
                        429,
                        "rate_limit_error",
                        "Upstream rate limit reached, other requests are already waiting for it",
                    )
                } else {
                    ApiError::new(
                        protocol,
                        503,
                        "overloaded_error",
                        "The upstream keeps failing, another request is already trying it",
                    )
                };
                error.retry_after = Some(1);
                error.hold = soonest.map(|t| t.duration_since(now));
                return Err(error);
            }
            for (_, r) in &candidates {
                if let Some(h) = self.health.get_mut(&r.id).filter(|h| h.wary(now)) {
                    h.probe = Some(now + h.pace());
                }
            }
        }
        if candidates.is_empty() {
            let wait = compatible
                .iter()
                .filter(|(p, _)| eligible(p))
                .filter_map(|(p, r)| self.until(p, r).filter(|t| *t > now))
                .map(|t| t.duration_since(now))
                .min();
            let mut error = ApiError::new(
                protocol,
                503,
                "overloaded_error",
                "All matching upstreams are cooling down, unavailable or require updated credentials",
            );
            error.retry_after = wait.map(|d| d.as_secs() + u64::from(d.subsec_nanos() != 0));
            // A short delay is waited out here.
            error.hold = wait;
            return Err(error);
        }
        let session_key = session.map(|s| session_key(protocol, &request.model, s));
        // Only known models can reach this point. Unrelated requests and
        // sticky sessions must not advance another model's round robin.
        let seed = if let Some(key) = session_key {
            key
        } else if candidates.len() > 1 {
            let seq = self
                .rotation
                .entry((request.model.clone(), protocol, op))
                .or_default();
            *seq = seq.wrapping_add(1);
            *seq
        } else {
            1
        };
        candidates.sort_by_cached_key(|(p, route)| {
            (
                paused.contains(route.id.as_str()),
                op == crate::endpoint::Operation::Count
                    && (crate::plugins::is_plugin(p) || !crate::bridge::native(protocol, p)),
                route.priority,
                !crate::bridge::native(protocol, p),
                if session.is_some() {
                    score(seed, &route.id)
                } else {
                    0
                },
            )
        });
        // Without a session, rotate each equal-priority tier in stable order.
        // A random hash per request can repeatedly pick the same credential.
        if session.is_none() {
            for group in candidates.chunk_by_mut(|(a, r), (b, s)| {
                r.priority == s.priority
                    && paused.contains(r.id.as_str()) == paused.contains(s.id.as_str())
                    && (op != crate::endpoint::Operation::Count
                        || crate::plugins::is_plugin(a) == crate::plugins::is_plugin(b))
                    && crate::bridge::native(protocol, a) == crate::bridge::native(protocol, b)
            }) {
                let offset = seed.wrapping_sub(1) as usize % group.len();
                group.rotate_left(offset);
            }
        }
        if let Some(key) = session_key {
            if let Some(sticky) = self.sessions.get(&key).filter(|s| s.expires > now) {
                if let Some(index) = candidates
                    .iter()
                    .position(|(_, route)| route.id == sticky.route)
                    .filter(|_| {
                        !paused.contains(sticky.route.as_str())
                            || candidates.iter().all(|(_, r)| paused.contains(r.id.as_str()))
                    })
                {
                    let candidate = candidates.remove(index);
                    candidates.insert(0, candidate);
                }
            }
        }
        Ok(candidates)
    }

    pub(crate) fn observe_accounts(
        &mut self,
        config: &AppConfig,
        accounts: &crate::storage::AvailableAccounts,
    ) {
        if self.auth_blocked.is_empty() {
            return;
        }
        for p in &config.providers {
            if let Some((_, Some(rejected))) = self.auth_blocked.get(&p.id)
                && p.oauth_account
                    .as_ref()
                    .and_then(|id| accounts.get(id))
                    .is_some_and(|g| g != rejected)
            {
                self.reauthorized(config, &p.id);
            }
        }
    }
    pub fn reauthorized(&mut self, config: &AppConfig, provider_id: &str) {
        if self.auth_blocked.remove(provider_id).is_some() {
            for route in config
                .routes
                .iter()
                .filter(|r| r.provider_id == provider_id)
            {
                if self.health.get(&route.id).is_some_and(|h| h.status == 401) {
                    self.health.remove(&route.id);
                }
            }
        }
    }

    pub fn success(
        &mut self,
        c: &Candidate,
        protocol: Protocol,
        model: &str,
        session: Option<&str>,
    ) {
        if let Some(next) = &self.successor {
            next.record(c, |r| r.success(c, protocol, model, session));
        }
        // An answer refutes a guess. It may stem from before a stated delay.
        self.health.remove(&c.route.id);
        if let Some(key) = pool(&c.provider, &c.route) {
            self.pools.remove(&key);
        }
        if let Some(session) = session {
            let now = Instant::now();
            self.sessions.retain(|_, v| v.expires > now);
            if self.sessions.len() >= 1024 {
                if let Some(key) = self
                    .sessions
                    .iter()
                    .min_by_key(|(_, s)| s.expires)
                    .map(|(k, _)| *k)
                {
                    self.sessions.remove(&key);
                }
            }
            self.sessions.insert(
                session_key(protocol, model, session),
                Sticky {
                    route: c.route.id.clone(),
                    expires: now + Duration::from_secs(1800),
                },
            );
        }
    }

    pub fn failure(
        &mut self,
        c: &Candidate,
        status: u16,
        retry_after: Option<u64>,
        cooldown_secs: u64,
    ) {
        self.failure_for(c, status, retry_after, cooldown_secs, None, false);
    }
    /// Lets the next failure count as a later one.
    #[cfg(test)]
    pub(crate) fn a_moment_later(&mut self) {
        self.health.values_mut().for_each(|h| h.counted = None);
    }
    pub(crate) fn failure_for(
        &mut self,
        c: &Candidate,
        status: u16,
        retry_after: Option<u64>,
        cooldown_secs: u64,
        generation: Option<[u8; 32]>,
        // The account has nothing left, as opposed to being asked too often.
        spent: bool,
    ) {
        if let Some(next) = &self.successor {
            next.record(c, |r| {
                r.failure_for(c, status, retry_after, cooldown_secs, generation, spent)
            });
        }
        let h = self.health.entry(c.route.id.clone()).or_default();
        h.failures = h.failures.saturating_add(1);
        if status == 429 {
            h.faults = 0;
        } else if h.counted.is_none_or(|t| t.elapsed() >= PROBE) {
            h.faults = h.faults.saturating_add(1);
            h.counted = Some(Instant::now());
        }
        h.reason = match status {
            429 => "rate limited",
            401 | 403 => "authorization rejected",
            404 => "model unavailable",
            408 | 504 => "timeout",
            _ => "upstream failure",
        };
        h.status = status;
        // Keep denials finite. A transient 404 should not require a restart.
        let delay = retry_after.unwrap_or(if matches!(status, 401 | 403 | 404 | 429) {
            cooldown_secs
        } else if h.faults >= 3 {
            cooldown_secs.saturating_mul(2_u64.pow((h.faults - 3).min(4)))
        } else {
            1
        });
        let until = Instant::now() + Duration::from_secs(delay.clamp(1, 3600));
        h.until = h.until.max(Some(until));
        let extend = |slot: &mut Instant| *slot = (*slot).max(until);
        if retry_after.is_some() || spent {
            let key = (c.provider.id.clone(), c.route.upstream_model.clone());
            extend(self.stated.entry(key).or_insert(until));
        }
        if status == 401 {
            self.auth_blocked
                .insert(c.provider.id.clone(), (until, generation));
        }
        if status == 429
            && let Some(key) = pool(&c.provider, &c.route)
        {
            // Whether the models of a plug-in share an allowance is unknown
            // here. Free ones may still work once the paid ones are used up.
            let shared = (spent || retry_after.is_some()) && !crate::plugins::is_plugin(&c.provider);
            let map = if shared { &mut self.spent } else { &mut self.pools };
            extend(map.entry(key).or_insert(until));
        }
    }

    pub fn snapshot(&self, config: &AppConfig) -> Vec<HealthSnapshot> {
        let now = Instant::now();
        config
            .routes
            .iter()
            .map(|r| {
                let h = self.health.get(&r.id);
                let auth = self
                    .auth_blocked
                    .get(&r.provider_id)
                    .is_some_and(|v| v.0 > now);
                let provider = config.providers.iter().find(|p| p.id == r.provider_id);
                let until = provider.and_then(|p| self.until(p, r));
                HealthSnapshot {
                    route_id: r.id.clone(),
                    cooldown_secs: until
                        .map(|t| {
                            let remaining = t.saturating_duration_since(now);
                            remaining.as_secs() + u64::from(remaining.subsec_nanos() != 0)
                        })
                        .unwrap_or(0),
                    blocked: auth
                        || h.is_some_and(|h| {
                            matches!(h.status, 403 | 404) && h.until.is_some_and(|t| t > now)
                        }),
                    refused: provider.is_some_and(|p| self.refused(p, r)),
                    failures: h.map(|h| h.failures).unwrap_or(0),
                    reason: if auth {
                        "authorization rejected".into()
                    } else if self
                        .stated
                        .get(&(r.provider_id.clone(), r.upstream_model.clone()))
                        .is_some_and(|t| *t > now)
                        && !h.is_some_and(|h| h.until.is_some_and(|t| t > now))
                    {
                        "rate limited".into()
                    } else if until.is_some_and(|t| t > now)
                        && !h.is_some_and(|h| h.until.is_some_and(|t| t > now))
                    {
                        "shared quota".into()
                    } else {
                        h.filter(|h| h.until.is_some_and(|t| t > now))
                            .map(|h| h.reason)
                            .unwrap_or("ready")
                            .into()
                    },
                }
            })
            .collect()
    }
}

fn score(seed: u64, route: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    seed.hash(&mut hasher);
    route.hash(&mut hasher);
    hasher.finish()
}
fn session_key(protocol: Protocol, model: &str, session: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    protocol.hash(&mut hasher);
    model.hash(&mut hasher);
    session.hash(&mut hasher);
    hasher.finish()
}
