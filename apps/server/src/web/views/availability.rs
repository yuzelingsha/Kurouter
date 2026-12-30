// Read only the running router's snapshot. Looking at a channel must never
// refresh an account, plan a request or advance round-robin selection.
use super::*;
use kurouter_core::{Gateway, oauth::Accounts, plugins::Info};

#[derive(Clone, Copy)]
pub(super) enum State {
    Off(&'static str),
    Held(&'static str, u64),
    Unknown(&'static str),
    Try,
    Retry,
}

impl State {
    pub(super) fn cell(self) -> Markup {
        html! {
            @match self {
                State::Off(reason) => {span.status {(reason)}}
                State::Unknown(reason) => {span.status {"状态未知"} small {(reason)}}
                State::Held(reason, seconds) => {
                    span.status.warning {(reason)}
                    small {@if seconds>0 {"约 " (seconds) " 秒后再试"} @else {"暂时跳过"}}
                }
                State::Try => {span.status.live {"可用"}}
                State::Retry => {span.status.live {"可用"} small {"上次请求失败，会照常再试"}}
            }
        }
    }
}

#[derive(Default)]
pub(super) struct Counts {
    pub total: usize,
    pub held: usize,
}

impl Counts {
    fn add(&mut self, state: State) {
        self.total += 1;
        if matches!(state, State::Held(..)) {
            self.held += 1;
        }
    }
}

pub(in crate::web) struct RouteStates<'a> {
    by_route: BTreeMap<&'a str, State>,
    by_source: BTreeMap<&'a str, Vec<State>>,
    pub(super) all: Counts,
    pub(super) offline: Option<&'static str>,
    pub(super) plugins_current: bool,
}

impl<'a> RouteStates<'a> {
    pub(in crate::web) fn new(
        cfg: &'a AppConfig,
        active: Option<&Gateway>,
        running: bool,
        accounts: &[AccountSummary],
        authority: &Accounts,
        plugins: &[Info],
        plugins_current: bool,
    ) -> Self {
        let offline = if active.is_some() { None }
            else if running { Some("保存的配置尚未生效") }
            else { Some("网关未运行") };
        let health = active.map(Gateway::health).unwrap_or_default();
        let health: BTreeMap<_,_> = health.iter().map(|h| (h.route_id.as_str(),h)).collect();
        let unavailable = unavailable_sources(cfg, accounts, authority);
        let mut plugins_by_id = BTreeMap::new();
        for p in plugins {
            if !p.needs_auth {
                plugins_by_id.insert(format!("plugin:{}:static",p.id), (p, None));
            }
            for a in &p.accounts {
                plugins_by_id.insert(format!("plugin:{}:{}",p.id,a.id), (p, Some(a)));
            }
        }
        let sources: BTreeMap<_,_> = cfg.providers.iter().map(|p| (p.id.as_str(),p)).collect();
        let classify = |r: &Route| {
            if !r.enabled { return State::Off("路由已停用"); }
            let Some(p) = sources.get(r.provider_id.as_str()) else {
                return State::Unknown("找不到原渠道");
            };
            if let Some(reason) = unavailable.get(p.id.as_str()) { return State::Off(reason); }
            if let Some(reason) = offline { return State::Unknown(reason); }
            if let Channel::Plugin(site) = channel(p) {
                let Some((plugin,account)) = plugins_by_id.get(&p.id) else {
                    return State::Unknown("插件目录未匹配");
                };
                if !plugins_current || plugin.channel != site {
                    return State::Unknown("插件目录待同步");
                }
                if plugin.observation_blocked { return State::Off("渠道已暂停"); }
                if let Some(a) = account {
                    if !a.enabled { return State::Off("账号已停用"); }
                    if a.needs_attention { return State::Off("授权或模型待处理"); }
                }
            }
            if kurouter_core::routing::route_endpoints(cfg, p, r).is_empty() {
                return State::Off("无匹配入口");
            }
            let Some(h) = health.get(r.id.as_str()) else {
                return State::Unknown("缺少运行快照");
            };
            // Without another route a model stays callable during such a pause.
            let passed_over = || cfg.routes.iter().any(|o| o.id != r.id && o.enabled && o.public_model == r.public_model
                && cfg.providers.iter().any(|p| p.id == o.provider_id && p.enabled)
                && health.get(o.id.as_str()).is_some_and(|h| h.cooldown_secs == 0));
            if h.blocked || h.refused || (h.cooldown_secs>0 && passed_over()) {
                let why = match h.reason.as_str() {
                    "authorization rejected" => "授权被拒",
                    "rate limited" => "请求限流",
                    "model unavailable" => "模型不可用",
                    "shared quota" => "共享额度受限",
                    "timeout" => "渠道超时",
                    _ => "渠道出错",
                };
                State::Held(why, h.cooldown_secs)
            } else if h.failures>0 { State::Retry } else { State::Try }
        };
        let mut view = Self {
            by_route: BTreeMap::new(), by_source: BTreeMap::new(),
            all: Counts::default(), offline, plugins_current,
        };
        for r in &cfg.routes {
            let state = classify(r);
            view.by_route.insert(&r.id, state);
            view.by_source.entry(&r.provider_id).or_default().push(state);
            view.all.add(state);
        }
        view
    }

    pub(super) fn state(&self, r: &Route) -> State {
        self.by_route.get(r.id.as_str()).copied().unwrap_or(State::Unknown("缺少运行快照"))
    }

    pub(super) fn counts<'s>(&self, ids: impl IntoIterator<Item=&'s str>) -> Counts {
        let mut counts = Counts::default();
        for id in ids {
            if let Some(routes) = self.by_source.get(id) {
                for &state in routes { counts.add(state); }
            }
        }
        counts
    }
}

pub(super) fn routes(id: &str, mode: &str) -> String {
    Filter { source: id.into(), mode: mode.into(), ..Default::default() }.route_url(0,None,false)
}
