use super::*;
use kurouter_core::stats::Attempt;

// A provider can be one of several bindings of a single OAuth account.
// Static suppliers and removed bindings have no reliable account identity.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Account<'a> {
    Official(&'a str),
    Plugin(&'a str, &'a str),
}

pub(super) struct Bindings<'a>(BTreeMap<String, Account<'a>>);

impl<'a> Bindings<'a> {
    pub(super) fn new(
        cfg: &'a AppConfig,
        plugins: &'a [kurouter_core::plugins::Info],
        states: &RouteStates<'_>,
    ) -> Self {
        let mut map = BTreeMap::new();
        if states.offline.is_some() {
            return Self(map);
        }
        for p in &cfg.providers {
            if let Some(id) = &p.oauth_account {
                map.insert(p.id.clone(), Account::Official(id));
            }
        }
        if !states.plugins_current {
            return Self(map);
        }
        for p in plugins {
            for a in &p.accounts {
                map.insert(format!("plugin:{}:{}", p.id, a.id), Account::Plugin(&p.id, &a.id));
            }
        }
        Self(map)
    }

    fn same(&self, a: &Attempt, b: &Attempt) -> Option<bool> {
        Some(self.0.get(&a.provider_id)? == self.0.get(&b.provider_id)?)
    }

    pub(super) fn step(&self, a: &Attempt, b: &Attempt) -> &'static str {
        match self.same(a, b) {
            Some(true) => "同账号重试",
            Some(false) => "换账号",
            None if a.provider_id == b.provider_id => "同来源重试，账号未知",
            None => "换来源，账号未知",
        }
    }
}

// A shutdown can set the last attempt's diagnostic before Drop sets Stopped.
// Keep failures from preceding attempts, never infer a fault from cancellation.
pub(super) fn failed_attempt(r: &RequestRecord, index: usize) -> bool {
    r.attempts[index].failure.is_some()
        && (r.local_estimate || index + 1 < r.attempts.len()
            || !matches!(r.outcome, Outcome::Stopped | Outcome::Cancelled))
}

pub(super) fn recovered(r: &RequestRecord) -> bool {
    !r.local_estimate && r.attempts.len() > 1 && r.outcome == Outcome::Success
}

pub(super) fn failed(r: &RequestRecord) -> bool {
    matches!(r.outcome, Outcome::Failed | Outcome::Interrupted)
}
