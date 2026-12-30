use super::*;
use crate::web::OAuthStatus;
use kurouter_core::plugins::{AccountInfo, ChannelRole as Role, Field, Info, Tone};
use std::collections::BTreeSet;

fn participation(filter: &Filter, id: &str) -> Filter {
    Filter {
        account_focus: id.to_owned(),
        request_scope: format!("attempt:{id}"),
        request_client: filter.request_client.clone(),
        ..filter.clear_requests()
    }
}

/// Name, state, what can be done and the on/off switch of one supplier or
/// account. An opened form takes the full width below.
fn card_top(name: Markup, state: Markup, note: Markup, actions: Markup) -> Markup {
    html! {
        div.entry-top {
            div.entry-name {
                div{strong{(name)} (state)}
                @if !note.0.is_empty() {small{(note)}}
            }
            (actions)
        }
    }
}

fn records_link(filter: &Filter, id: Option<&str>) -> Markup {
    html! {@if let Some(id)=id {
        a.button.mini href={(participation(filter,id).overview_url()) "#usage"} {"调用记录"}
    }}
}

// A paused route explains itself on the model page.
fn state_link(health: Health, label: &str, id: Option<&str>, states: &RouteStates<'_>) -> Markup {
    let held = id.filter(|id| states.counts([*id]).held > 0);
    html! {
        @if let Some(id)=held {a href=(availability::routes(id,"cooling")) title="查看暂停的线路" {(dot(health,label))}}
        @else {(dot(health,label))}
    }
}

/// Submits the opposite of the current state.
pub(super) fn power(on: bool, what: &str, action: &str, hidden: Markup) -> Markup {
    html! {
        form.inline.power method="post" action=(action) {
            (hidden)
            button.switch-button role="switch" aria-checked=(if on {"true"} else {"false"}) name="enabled" value=(if on {"no"} else {"yes"})
                title={(if on {"停用"} else {"启用"}) (what)} aria-label={(what) (if on {"，已启用"} else {"，已停用"})} {span{}}
        }
    }
}

fn field_hidden(name: &str, value: &str) -> Markup {
    html! {input type="hidden" name=(name) value=(value);}
}

fn models_head(on: usize, total: usize, note: &str, tools: Markup) -> Markup {
    html! {
        div.models-head {
            strong{"模型"}
            @if total>0 {small{(on) " / " (total) " 已启用" @if !note.is_empty() {" · " (note)}}}
            (tools)
        }
    }
}

// Long lists stay closed until asked for, or until one of them was changed.
fn model_switches(count: usize, open: bool, rows: Markup) -> Markup {
    html! {
        @if count>12 {
            details.models-more open[open] {
                summary{(count) " 个模型" (icon("down"))}
                div.switch-list{(rows)}
            }
        } @else if count>0 {div.switch-list{(rows)}}
    }
}

/// Models of a source whose routes are edited one by one.
fn source_models(saved: &Snapshot, id: &str, states: &RouteStates<'_>, filter: &Filter, tools: Markup) -> Markup {
    let mut routes: Vec<_> = saved.config.routes.iter().filter(|r| r.provider_id == id).collect();
    routes.sort_by_key(|r| r.public_model.to_lowercase());
    let hidden = || html! {(revision(saved.revision)) (field_hidden("from","access"))};
    html! {
        div.card-models {
            (models_head(routes.iter().filter(|r|r.enabled).count(),routes.len(),"",html!{
                (tools)
                details.row-form {
                    summary.button.mini{(icon("plus")) "添加模型"}
                    div {form.add-model method="post" action="/manage/update/supplier-models" {
                        (hidden()) (field_hidden("id",id))
                        input name="model" maxlength="256" required aria-label="模型名" placeholder="渠道里的模型名";
                        button.primary{"添加"}
                    }}
                }
            }))
            @if routes.is_empty() {p.hint{"还没有模型，添加后应用才能调用。"}}
            (model_switches(routes.len(),filter.account_focus==id,html!{
                @for r in &routes {
                    div.switch-row.off[!r.enabled] {
                        a.model-name href={(Filter{q:r.public_model.clone(),expand:r.public_model.clone(),..Default::default()}.route_url(0,Some(&r.id),false)) "#route-editor"}
                            title="改名称、顺序和支持的功能" {
                            (model_image(&r.public_model))
                            span{(r.public_model)
                                @if r.upstream_model!=r.public_model {small{"渠道内叫 " (r.upstream_model)}}
                                @if let RouteState::Held(why,_)=states.state(r) {small.warning{(why)}}
                            }
                        }
                        button.drop type="button" popovertarget={"drop-" (r.id)} title="删除" aria-label={"删除 " (r.public_model)} {(icon("close"))}
                        (confirm_dialog(&format!("drop-{}",r.id),"删除",html!{"从这个渠道移除 " (r.public_model) "？"},
                            "只移除这个渠道的，其他渠道不受影响。","/manage/update/route-delete",&r.id,hidden()))
                        (power(r.enabled,&r.public_model,"/manage/update/route-state",html!{(hidden()) (field_hidden("id",&r.id))}))
                    }
                }
            }))
        }
    }
}

/// A plug-in decides which models exist. The owner only switches them.
fn plugin_models(saved: &Snapshot, p: &Info) -> Markup {
    let off = |m: &str| saved.config.settings.disabled_plugin_models.contains(&format!("{}/{m}", p.channel));
    let note = if p.accounts.len() > 1 { "对这里所有账号生效" } else { "" };
    html! {
        @if !p.models.is_empty() {
            section.panel.card-models id="models" {
                (models_head(p.models.iter().filter(|m|!off(m)).count(),p.models.len(),note,html!{}))
                (model_switches(p.models.len(),p.models.iter().any(|m|off(m)),html!{
                    @for m in &p.models {
                        div.switch-row.off[off(m)] {
                            a.model-name href={"/manage/models?" (Filter{q:m.clone(),expand:m.clone(),..Default::default()}.route_url(0,None,false).split_once('?').map_or("",|v|v.1))} title="在模型管理里查看" {
                                (model_image(m)) span{(m)}
                            }
                            (power(!off(m),m,"/manage/update/plugin-model",html!{
                                (revision(saved.revision)) (field_hidden("channel",&p.channel)) (field_hidden("model",m))
                            }))
                        }
                    }
                }))
            }
        }
    }
}

fn pane_title(mark: &str, name: &str, note: Markup, actions: Markup) -> Markup {
    html! {
        header.pane-title {
            (symbol(mark))
            div{h2{(name)} small{(note)}}
            div.actions{(actions)}
        }
    }
}

/// One labelled value of an account card. The note is optional context.
pub(super) fn field(label: &str, value: Markup, note: Markup) -> Markup {
    let note = (!note.0.is_empty()).then_some(note);
    html! {div.card-field{span{(label)} div{(value)} @if let Some(note)=note {small{(note)}}}}
}

// Account switches and observed requests are independent. A successful retry on
// another source must not turn the earlier failed attempt into a success.
fn latest(recent: &[&RequestRecord], ids: &[String], filter: &Filter) -> Markup {
    last_attempt(recent, ids, Some(filter))
}

pub(super) fn last_attempt(recent: &[&RequestRecord], ids: &[String], filter: Option<&Filter>) -> Markup {
    for r in recent {
        for (i, a) in r.attempts.iter().enumerate().rev() {
            if !ids.contains(&a.provider_id) {
                continue;
            }
            let final_attempt = i + 1 == r.attempts.len();
            let time = started(kurouter_core::oauth::unix_time().saturating_sub(r.started_at));
            return html! {
                span.lastcall {
                    @if final_attempt {(result(r))}
                    @else if let Some(f)=&a.failure {(bad_code(failure_code(f),f.label()))}
                    @else {span.result{"已重试"}}
                    @if let Some(filter)=filter {
                        a.last-request href={(Filter{q:r.id.clone(),request_client:String::new(),..participation(filter,&a.provider_id)}.overview_url()) "#usage"}
                            title="按请求编号查看各次尝试" aria-label={(time) "开始的请求，查看各次尝试"} {
                            (time) (icon("chevron"))
                        }
                    } @else {small{(time)}}
                }
            };
        }
    }
    html! {small.nodata {"暂无"}}
}

pub(super) fn symbol(id: &str) -> Markup {
    html! {span.source-icon{(picture(if id == "chatgpt" {"openai"} else {id}))}}
}

fn email(value: &str) -> Markup {
    // Keep the identifier readable with Cloudflare email protection and a script-free CSP.
    html! {bdi dir="ltr"{@if let Some((user,domain))=value.rsplit_once('@') {span{(user)} span{"@"} span{(domain)}}@else{(value)}}}
}
/// One value the plug-in reports about an account, with its buttons.
fn reported(p: &Info, a: &AccountInfo, f: &Field, first: bool) -> Markup {
    let now = kurouter_core::oauth::unix_time();
    html! {
        div.card-field id=[first.then(||format!("account-{}",a.id))] title=[(!f.hint.is_empty()).then_some(&f.hint)] {
            span{(f.label)}
            div.warning[f.tone==Tone::Warn].live[f.tone==Tone::Good] {
                (f.value) @if !f.unit.is_empty() {small{" " (f.unit)}}
                @for action in &f.actions {
                    form.inline.field-act method="post" action="/manage/plugin/act" {
                        (field_hidden("id",&p.id)) (field_hidden("account",&a.id))
                        button.mini name="action" value=(action.id) {(action.label)}
                    }
                }
            }
            @if let Some(part)=f.ratio {
                svg.quota-bar viewBox="0 0 100 4" preserveAspectRatio="none" aria-hidden="true" {
                    rect width=(100.0*part.clamp(0.0,1.0)) height="4" {}
                }
            }
            @for note in &f.notes {small{(note)}}
            @if let Some(at)=f.checked_at {
                small title=[(at>0).then(||request_time(at))] {
                    @if at==0 {"查询时间未知"} @else {(started(now.saturating_sub(at))) "查询"}
                }
            }
        }
    }
}

fn grant_field(a: &AccountInfo) -> Markup {
    let now = kurouter_core::oauth::unix_time();
    let owner = if a.following { "由原 CPA 续期" }
        else if a.renewable && a.managed_here { "由 Kurouter 续期" } else { "" };
    if a.expires_at.is_none() && owner.is_empty() {
        return html! {};
    }
    field("登录授权", html! {
        @match a.expires_at {
            Some(end) if end<=now => span.warning{"已过期"},
            Some(end) if end-now>=86400 => {"剩 " ((end-now)/86400) " 天 " ((end-now)/3600%24) " 小时"},
            Some(end) => {"剩 " ((end-now)/3600) " 小时 " ((end-now)/60%60) " 分钟"},
            None => "有效",
        }
    }, html! {(owner)})
}

fn sign_in(p: &Info, label: &str, account: Option<&str>) -> Markup {
    html! {
        form.actions method="post" action="/manage/plugin/login"{
            (field_hidden("id",&p.id)) (field_hidden("site",&p.channel))
            @if let Some(id)=account{(field_hidden("account",id))}
            button.mini name="action" value="start"{(icon("access")) (label)}
        }
    }
}
/// The inputs a plug-in asks for, or its whole grant as one text.
fn grant_inputs(p: &Info) -> Markup {
    html! {
        @if p.form.is_empty() {
            label{"账号授权信息（JSON）" input type="password" name="auth" required autocomplete="off" maxlength="65536"; }
        }
        @for f in &p.form {
            label{(f.label) input type=(if f.secret {"password"} else {"text"}) name={"grant." (f.id)} required autocomplete="off" maxlength="65536";}
        }
    }
}
fn plugin_details(
    saved: &Snapshot,
    p: &Info,
    recent: &[&RequestRecord],
    observe: bool,
    states: &RouteStates<'_>,
    filter: &Filter,
    program: Option<&ChannelInfo>,
) -> Markup {
    let site = program.and_then(|c| c.sites.iter().find(|s| s.id == p.channel));
    let stray = program.is_some_and(|c| c.stray.as_deref() == Some(p.channel.as_str()));
    html! {
        div.plugin-body id={"channel-" (p.channel)} {
            @if !p.needs_auth {
                @let provider=format!("plugin:{}:static",p.id);
                @let ids=std::slice::from_ref(&provider);
                @let (state,label)=health(states,recent,ids);
                article.panel.entry-card id=[(filter.account_focus==provider).then_some("selected-account")] {
                    (card_top(html!{"不需要账号"},state_link(state,&label,Some(&provider),states),html!{},records_link(filter,Some(&provider))))
                    div.card-fields {(field("最近一次请求",latest(recent,ids,filter),html!{}))}
                }
            }
            @if p.observation_blocked {p.notice.warn{"这个插件暂停中，以免影响原账号的授权。"}}
            @else if p.needs_auth {
                @if p.pending_save {p.notice.warn{"授权已更新，正在重新保存。"}}
                @for (i,a) in p.accounts.iter().enumerate(){
                    @let provider=format!("plugin:{}:{}",p.id,a.id);
                    article.panel.entry-card id=[(filter.account_focus==provider).then_some("selected-account")] {
                        @let ids=std::slice::from_ref(&provider);
                        @let now=kurouter_core::oauth::unix_time();
                        @let (state,label)=if !a.enabled {(Health::Off,"已停用".to_owned())}
                            else if a.needs_attention || a.catalog_pending {(Health::Warn,"需要处理".to_owned())}
                            else {health(states,recent,ids)};
                        (card_top(html!{"账号 " (i+1)},state_link(state,&label,Some(&provider),states),html!{
                            @if a.needs_attention && a.following {"暂时没有可用授权或模型，恢复同步后会自动重试。"}
                            @else if a.needs_attention {"先点“刷新模型”，还不行就更新授权。"}
                        },html!{
                            (records_link(filter,Some(&provider)))
                            @if a.enabled {form.inline method="post" action="/manage/plugin/refresh" {
                                input type="hidden" name="account" value=(a.id);
                                button.mini name="id" value=(p.id){"刷新模型"}
                            }}
                            @if !a.following {
                                details.row-form open[a.needs_attention] {
                                    summary.button.mini{"更新授权" (icon("down"))}
                                    div {
                                        @if p.login {(sign_in(p,"重新登录",Some(&a.id)))}
                                        form.edit method="post" action="/manage/plugin/import"{
                                            input type="hidden" name="account" value=(a.id);
                                            input type="hidden" name="id" value=(p.id);
                                            @if site.is_some() {(field_hidden("site",&p.channel))}
                                            (grant_inputs(p))
                                            button.primary{"验证并更换"}
                                        }
                                    }
                                }
                            }
                            (power(a.enabled,&format!("账号 {}",i+1),"/manage/plugin/state",html!{(field_hidden("account",&a.id)) (field_hidden("id",&p.id))}))
                        }))
                        div.card-fields {
                            (field("最近一次请求",latest(recent,ids,filter),html!{}))
                            (field("模型",html!{(a.models) " 个"},html!{
                                @if a.catalog_pending {"等待重新获取"}
                                @else if a.catalog_checked_at>0 {(started(now.saturating_sub(a.catalog_checked_at))) "更新"}
                            }))
                            (grant_field(a))
                            @for (i,f) in a.fields.iter().enumerate() {(reported(p,a,f,i==0))}
                        }
                    }
                }
                @if !stray {
                details.editor.add-account open[p.accounts.is_empty()] { summary.button{ (icon("plus")) "添加账号" }
                    @if p.login {
                        (sign_in(p,site.map_or("网页登录",|s|s.login.as_str()),None))
                        @if observe {small{"仅添加独立账号。请勿在这里登录原 CPA 正在使用的账号。"}}
                    }
                    form.edit method="post" action="/manage/plugin/import" {
                        input type="hidden" name="id" value=(p.id);
                        (grant_inputs(p))
                        @if site.is_some() {(field_hidden("site",&p.channel))}
                        button.primary{"导入并刷新模型"}
                    }
                }
                }
            }
            (plugin_models(saved,p))
        }
    }
}
// The latest attempt decides the health mark. A paused route or an account
// that needs a login is reported separately and takes precedence.
fn last_failed(recent: &[&RequestRecord], ids: &[String]) -> Option<bool> {
    recent.iter().find_map(|r| {
        let (i, _) = r.attempts.iter().enumerate().rev().find(|(_, a)| ids.contains(&a.provider_id))?;
        Some(if i + 1 == r.attempts.len() {
            matches!(r.outcome, Outcome::Failed | Outcome::Interrupted)
        } else {
            true
        })
    })
}

#[derive(Clone, Copy, PartialEq)]
enum Health { Good, Bad, Warn, Off }

struct Entry {
    key: String,
    name: String,
    mark: String,
    count: String,
    health: Health,
    label: String,
}

fn health(states: &RouteStates<'_>, recent: &[&RequestRecord], ids: &[String]) -> (Health, String) {
    let counts = states.counts(ids.iter().map(String::as_str));
    if counts.held > 0 {
        return (Health::Warn, format!("{} 条线路暂停", counts.held));
    }
    match last_failed(recent, ids) {
        Some(true) => (Health::Bad, "最近一次失败".into()),
        _ if counts.total == 0 => (Health::Off, "没有模型".into()),
        _ if states.offline.is_some() => (Health::Off, "网关未运行".into()),
        Some(false) => (Health::Good, "正常".into()),
        None => (Health::Good, "已启用".into()),
    }
}

fn dot(health: Health, label: &str) -> Markup {
    html! {span.status.live[health==Health::Good].bad[health==Health::Bad].warning[health==Health::Warn] {(label)}}
}

fn account_action(action: &str, a: &AccountSummary, label: &str, class: &str, extra: Markup) -> Markup {
    html! {
        form.inline method="post" action={"/manage/account/" (action)} {
            input type="hidden" name="id" value=(a.id);
            input type="hidden" name="kind" value=(kind_value(a.kind));
            (extra)
            button class={"mini " (class)} {(label)}
        }
    }
}

pub(in crate::web) fn access(
    saved: &Snapshot,
    effective: &AppConfig,
    states: &RouteStates<'_>,
    stats: Option<&Stats>,
    accounts: &[AccountSummary],
    authority: &kurouter_core::oauth::Accounts,
    oauth: &OAuthStatus,
    filter: &Filter,
    plugins: &[Info],
    channels: &[ChannelInfo],
    migration: Option<&crate::web::catalog::Report>,
    observe: bool,
    sync: Option<bool>,
    follow: Option<serde_json::Value>,
    today: &BTreeMap<String, (u64, u64)>,
) -> Markup {
    use kurouter_core::oauth::AccountKind;
    let entries = stats.map(Stats::recent_snapshot).unwrap_or_default();
    let recent: Vec<_> = entries
        .iter()
        .map(AsRef::as_ref)
        .filter(|r: &&RequestRecord| r.operation == "inference")
        .collect();
    let suppliers: Vec<_> = saved.config.providers.iter()
        .filter(|p| p.oauth_account.is_none()).collect();
    let bindings = |a: &AccountSummary| effective.providers.iter()
        .filter(|p| p.oauth_account.as_deref() == Some(a.id.as_str()))
        .map(|p| p.id.clone()).collect::<Vec<_>>();
    let plugin_ids = |p: &Info| if p.needs_auth {
        p.accounts.iter().map(|a| format!("plugin:{}:{}", p.id, a.id)).collect::<Vec<_>>()
    } else {
        vec![format!("plugin:{}:static", p.id)]
    };
    let used = |key: String| usage_today(today.get(&key).copied());
    let needs = |a: &AccountSummary| a.needs_login || (a.login_upgrade_required && !a.can_infer);

    // Left column: custom suppliers, the two official accounts, then plugins.
    let mut custom = {
        let ids: Vec<_> = suppliers.iter().filter(|p| p.enabled).map(|p| p.id.clone()).collect();
        let (state, label) = if suppliers.is_empty() { (Health::Off, "未添加".to_owned()) }
            else if ids.is_empty() { (Health::Off, "已停用".to_owned()) }
            else { health(states, &recent, &ids) };
        Entry { key: "suppliers".into(), name: "自定义".into(), mark: "api".into(),
            count: format!("{} 个供应商", suppliers.len()), health: state, label }
    };
    if suppliers.is_empty() { custom.count = "填地址和密钥接入".into(); }
    let official: Vec<_> = [AccountKind::Chatgpt, AccountKind::Antigravity].into_iter().map(|kind| {
        let own: Vec<_> = accounts.iter().filter(|a| a.kind == kind).collect();
        let on: Vec<_> = own.iter().filter(|a| a.enabled).copied().collect();
        let ids: Vec<_> = on.iter().flat_map(|a| bindings(a)).collect();
        let (state, label) = if own.is_empty() { (Health::Off, "未登录".to_owned()) }
            else if on.is_empty() { (Health::Off, "已停用".to_owned()) }
            else if on.iter().any(|a| needs(a) || authority.ownership_blocked(&a.id)) { (Health::Warn, "需要处理".to_owned()) }
            else { health(states, &recent, &ids) };
        (kind, Entry { key: kind_value(kind).into(), name: kind.label().into(), mark: kind_value(kind).into(),
            count: if own.is_empty() { "官方账号登录".into() } else { format!("{} 个账号", own.len()) },
            health: state, label })
    }).collect();
    let mut extensions: Vec<_> = plugins.iter().map(|p| {
        let on: Vec<_> = p.accounts.iter().filter(|a| a.enabled).collect();
        let (state, label) = if p.observation_blocked { (Health::Warn, "已暂停".to_owned()) }
            else if p.needs_auth && p.accounts.is_empty() { (Health::Off, "未登录".to_owned()) }
            else if p.pending_save || on.iter().any(|a| a.needs_attention || a.catalog_pending) { (Health::Warn, "需要处理".to_owned()) }
            else if p.needs_auth && on.is_empty() { (Health::Off, "已停用".to_owned()) }
            else { health(states, &recent, &plugin_ids(p)) };
        (Some(p), Entry { key: format!("plugin-{}", p.channel), name: plugin_label(&p.channel, channels), mark: plugin_mark(&p.channel, channels),
            count: if p.needs_auth && !p.accounts.is_empty() { format!("{} 个账号 · {} 个模型", p.accounts.len(), p.models.len()) }
                else if p.needs_auth { "插件".into() } else { format!("{} 个模型", p.models.len()) },
            health: state, label })
    }).collect();
    // A disabled plugin leaves the catalog but must stay reachable to turn it back on.
    for c in channels.iter().filter(|c| c.role == Role::Plugin && !plugins.iter().any(|p| p.id == c.id)) {
        extensions.push((None, Entry { key: format!("plugin-{}", c.id), name: plugin_label(&c.id, channels),
            mark: plugin_mark(&c.id, channels), count: "已停用".into(), health: if c.enabled { Health::Bad } else { Health::Off },
            label: if c.enabled { "没有加载成功".into() } else { "已停用".into() } }));
    }
    extensions.sort_by_key(|(p, e)| (p.is_none_or(|p| p.accounts.is_empty() && p.models.is_empty()), e.name.clone()));

    let focus = filter.account_focus.as_str();
    let editing = suppliers.iter().find(|p| p.id == filter.edit).copied();
    let known = |key: &str| key == "suppliers" || (key == "compare" && migration.is_some())
        || official.iter().any(|(_, e)| e.key == key) || extensions.iter().any(|(_, e)| e.key == key);
    let owner = || {
        if focus.is_empty() { return None; }
        if suppliers.iter().any(|p| p.id == focus) { return Some("suppliers".to_owned()); }
        if let Some(p) = plugins.iter().find(|p| plugin_ids(p).iter().any(|id| id == focus)) {
            return Some(format!("plugin-{}", p.channel));
        }
        accounts.iter().find(|a| bindings(a).iter().any(|id| id == focus)).map(|a| kind_value(a.kind).to_owned())
    };
    // Explicit choice, then the provider named by another page, then old bookmarks.
    let found = owner();
    let pane = Some(filter.account_tab.clone()).filter(|k| known(k))
        .or_else(|| found.clone())
        .or_else(|| editing.map(|_| "suppliers".to_owned()))
        .or_else(|| Some(format!("plugin-{}", filter.edit)).filter(|k| known(k)))
        .or_else(|| (filter.mode == "compare").then(|| "compare".to_owned()).filter(|k| known(k)))
        .unwrap_or_else(|| "suppliers".to_owned());
    let pane_url = |key: &str| Filter {
        account_tab: key.to_owned(), account_focus: String::new(), ..filter.clone()
    }.access_url();
    let link = |e: &Entry| html! {
        a.channel-link title=(e.label) href=(pane_url(&e.key)) aria-current=[(pane==e.key).then_some("page")] {
            (symbol(&e.mark))
            span.channel-text {strong{(e.name)}
                @if matches!(e.health,Health::Bad|Health::Warn) {small.problem{(e.label)}} @else {small{(e.count)}}
            }
            (dot(e.health,&e.label))
        }
    };
    html! {
        section.channel-page {
            aside.panel.channel-nav aria-label="渠道" {
                small.nav-title{"自己的 API"}
                (link(&custom))
                small.nav-title{"官方账号"}
                @for (_,e) in &official {(link(e))}
                @if !extensions.is_empty() {
                    small.nav-title{"插件"}
                    @for (_,e) in &extensions {(link(e))}
                }
                @if migration.is_some() {
                    a.compare-link href=(pane_url("compare")) aria-current=[(pane=="compare").then_some("page")] {"与旧 CPA 对比模型"}
                }
            }
            div.channel-pane {
                @if filter.has_request_filters() {
                    div.pane-return {
                        a.button.mini href=(filter.request_url()) {@if filter.request_focus.is_empty() {"返回调用记录"} @else {"返回原请求"}}
                        @if !focus.is_empty() && found.is_none() {span.warning{"原来的渠道或账号已移除。"}}
                    }
                }
                @if let Some(reason)=states.offline {p.notice.warn{(reason) "，暂时看不到线路是否可用。"}}
                @if pane=="suppliers" {
                    (supplier_pane(saved,&suppliers,editing,filter,states,&recent,today,channels))
                }
                @for (kind,e) in official.iter().filter(|(_,e)|e.key==pane) {
                    @let own:Vec<_>=accounts.iter().filter(|a|a.kind==*kind).collect();
                    @let shared=crate::web::shared_account_kinds(&saved.config,accounts).contains(kind);
                    @let program=channels.iter().find(|c|c.role==Role::Official && c.id==e.key);
                        (pane_title(&e.mark,kind.label(),html!{"用官方账号授权登录，不需要 API Key。" (used(format!("oauth:{}",e.key)))},html!{
                            @if oauth.pending.is_none() {
                                form.inline method="post" action="/manage/account/login" {
                                    button.primary[own.is_empty()] name="kind" value=(kind_value(*kind)) {(icon("plus")) @if own.is_empty() {"登录账号"} @else {"再登录一个"}}
                                }
                            }
                            @if let Some(c)=program {(channel_switch(c,kind.label()))}
                        }))
                        @if program.is_some_and(|c|!c.enabled) {p.notice.warn{"这个渠道已停用，下面的账号暂时都不能调用。"}}
                        @if !oauth.message.is_empty() || oauth.pending.is_some() {
                            div.notice role="status" {(oauth.message)
                                div.actions {
                                    a.button.mini href=(refresh_url(&pane_url(&e.key),"")) {(icon("refresh")) "刷新"}
                                    @if oauth.pending.is_some() {form.inline method="post" action="/manage/account/cancel"{button.mini name="kind" value=(kind_value(*kind)){"取消本次登录"}}}
                                }
                            }
                        }
                        @if own.is_empty() {p.panel.empty{"还没有登录 " (kind.label()) " 账号。"}}
                        @for a in &own {
                            @let ids=bindings(a);
                            @let blocked=authority.ownership_blocked(&a.id);
                            @let following=authority.following(&a.id);
                            @let (state,label)=if !a.enabled {(Health::Off,"已停用".to_owned())}
                                else if blocked {(Health::Warn,"交接待确认".to_owned())}
                                else if needs(a) && following {(Health::Warn,"等待原服务授权".to_owned())}
                                else if needs(a) {(Health::Warn,"需要重新登录".to_owned())}
                                else {health(states,&recent,&ids)};
                            article.panel.entry-card id=[ids.iter().any(|id|id==focus).then_some("selected-account")] {
                                (card_top(html!{@if a.email.is_empty() {(kind.label()) " 账号"} @else {(email(&a.email))}},
                                    state_link(state,&label,ids.first().map(String::as_str),states),html!{(a.name)},html!{
                                    (records_link(filter,ids.first().map(String::as_str)))
                                    @if a.enabled && !a.needs_login {(account_action("quota",a,"查看额度","",html!{}))}
                                    @if !blocked && !following && (a.needs_login || a.login_upgrade_required) {(account_action("login",a,"重新登录",if a.needs_login {"primary"} else {""},html!{}))}
                                    (power(a.enabled,"账号","/manage/account/state",html!{(field_hidden("id",&a.id)) (field_hidden("kind",kind_value(a.kind)))}))
                                }))
                                div.card-fields {
                                    (field("最近一次请求",latest(&recent,&ids,filter),html!{}))
                                    (field("登录授权",html!{
                                        @if blocked {span.warning{"续期已暂停"}} @else if needs(a) {span.warning{"已失效"}} @else {"有效"}
                                    },html!{
                                        @if blocked {"暂时无法确认原 CPA 已移除该账号"}
                                        @else if following {"由原 CPA 续期"}
                                        @else if !needs(a) && a.login_upgrade_required && !observe {"可重新登录以更新授权"}
                                        @else {"由 Kurouter 续期"}
                                    }))
                                }
                                @if !shared {
                                    @for id in ids.iter().filter(|id|saved.config.providers.iter().any(|p|p.id==**id)) {(source_models(saved,id,states,filter,html!{}))}
                                }
                            }
                        }
                    @if shared {(shared_models(saved,*kind))}
                }
                @for (p,e) in extensions.iter().filter(|(_,e)|e.key==pane) {
                    @let process=plugin_of(e.key.strip_prefix("plugin-").unwrap_or(&e.key),channels);
                    (pane_title(&e.mark,&e.name,html!{"插件渠道" @if let Some(p)=p {" · " (p.formats.iter().map(|f|f.label()).collect::<Vec<_>>().join("、")) (used(format!("plugin:{}",p.channel)))}},
                        html!{@if let Some(c)=process {(channel_switch(c,&e.name))}}))
                    @if let Some(p)=p {(plugin_details(saved,p,&recent,observe,states,filter,process))}
                    @else {p.panel.empty{@if process.is_some_and(|c|c.enabled) {"插件没有加载成功。" @if let Some(why)=process.and_then(|c|c.problem.as_ref()) {(why)}} @else {"插件已停用，打开右上角的开关后可以登录账号。"}}}
                }
                @if pane=="compare" && let Some(report)=migration {
                    (compare_pane(report,accounts,authority,plugins,channels,observe,sync,follow.as_ref()))
                }
            }
        }
    }
}

fn today_text(requests: u64, failed: u64) -> Markup {
    html! {"今天 " (requests) " 次请求" @if failed>0 {" · " span.error{"失败 " (failed)}}}
}

fn usage_today(day: Option<(u64, u64)>) -> Markup {
    html! {@if let Some((n,bad))=day {" · " (today_text(n,bad))}}
}

// Turning a channel off keeps its accounts and settings. The process behind
// it starts and stops by itself, details are on the plugin page.
fn channel_switch(c: &ChannelInfo, name: &str) -> Markup {
    html! {
        @if c.managed {
            label.power-label title=(if c.sites.len()>1 {"这个插件的几个站点一起停用或启用。账号和设置保留。"} else {"停用后这个渠道不再接请求。账号和设置保留。"}) {
                (if c.enabled {"已启用"} else {"已停用"})
                (power(c.enabled,name,if c.enabled {"/manage/channel/disable"} else {"/manage/channel/enable"},field_hidden("id",&c.id)))
            }
        }
    }
}

fn supplier_pane(
    saved: &Snapshot,
    suppliers: &[&Provider],
    editing: Option<&Provider>,
    filter: &Filter,
    states: &RouteStates<'_>,
    recent: &[&RequestRecord],
    today: &BTreeMap<String, (u64, u64)>,
    channels: &[ChannelInfo],
) -> Markup {
    let adding = filter.mode == "new" || (suppliers.is_empty() && editing.is_none());
    html! {
        (pane_title("api","自定义",html!{"填地址和 API Key，接入任何兼容 OpenAI 或 Claude 接口的服务。"},html!{
            @if !adding && editing.is_none() {
                a.button.primary href="/manage/access?account_tab=suppliers&mode=new#supplier-editor" {(icon("plus")) "添加供应商"}
            }
        }))
        @for c in channels.iter().filter(|c|c.role==Role::Supplier && !c.enabled) {
            p.notice.warn{(c.label) " 已停用，走它的供应商不能调用。" a.button.mini href="/manage/plugins" {"去启用"}}
        }
        @if adding {section.panel id="supplier-editor" {(supplier_form(saved.revision,None))}}
        @for p in suppliers {
            @let ids=[p.id.clone()];
            @let count=saved.config.routes.iter().filter(|r|r.provider_id==p.id).count();
            @let (state,label)=if p.enabled {health(states,recent,&ids)} else {(Health::Off,"已停用".to_owned())};
            @let day=today.get(&kurouter_core::access::hourly::supplier_key(&p.id));
            article.panel.entry-card id=[(filter.account_focus==p.id).then_some("selected-account")] {
                (card_top(html!{(p.name)},state_link(state,&label,Some(&p.id),states),html!{bdi dir="ltr"{(p.base_url)}},html!{
                    (records_link(filter,Some(&p.id)))
                    a.button.mini href={"/manage/access?account_tab=suppliers&edit=" (p.id) "#supplier-editor"} {"编辑"}
                    (confirm(&format!("drop-{}",p.id),"删除",html!{"删除供应商 " (p.name) "？"},
                        &if count>0 {format!("它的密钥和 {count} 个模型会一起删除，不能恢复。只想临时停用，请用旁边的开关。")} else {"保存的密钥会一起删除，不能恢复。".to_owned()},
                        "/manage/update/supplier-delete",&p.id,saved.revision))
                    (power(p.enabled,&p.name,"/manage/update/supplier-state",html!{(revision(saved.revision)) (field_hidden("id",&p.id))}))
                }))
                @if editing.is_some_and(|e|e.id==p.id) {
                    div.inline-editor id="supplier-editor" {(supplier_form(saved.revision,Some(p)))}
                }
                div.card-fields {
                    (field("最近一次请求",latest(recent,&ids,filter),html!{}))
                    (field("今天",html!{
                        @if let Some((n,_))=day {(n) " 次请求"} @else {"没有请求"}
                        @if let Some((_,bad))=day.filter(|d|d.1>0) {small.error{" 失败 " (bad)}}
                    },html!{}))
                    (field("接口",html!{(p.protocol_labels())},html!{}))
                }
                (source_models(saved,&p.id,states,filter,html!{
                    form.inline method="post" action="/manage/supplier/models" {
                        button.mini.primary[count==0] name="id" value=(p.id) {"从渠道获取"}
                    }
                }))
            }
        }
    }
}

/// Official models of one account kind, and known ones which can be added.
pub(super) fn shared_rows(saved: &Snapshot, kind: kurouter_core::oauth::AccountKind) -> (BTreeMap<String, (bool, BTreeSet<String>)>, Vec<String>) {
    // One switch per upstream model. Aliases of the same model move together.
    let mut rows: BTreeMap<String, (bool, BTreeSet<String>)> = BTreeMap::new();
    for m in saved.config.shared_official_models().into_iter().filter(|m| m.kind == kind) {
        let row = rows.entry(m.upstream_model.clone()).or_default();
        row.0 |= m.enabled;
        if m.public_model != m.upstream_model { row.1.insert(m.public_model.clone()); }
    }
    let extra: Vec<_> = if kind == kurouter_core::oauth::AccountKind::Antigravity {
        antigravity_model_presets().iter().filter(|m| !rows.contains_key(&*m.id)).map(|m| m.id.to_string()).collect()
    } else { Vec::new() };
    (rows, extra)
}

fn shared_models(saved: &Snapshot, kind: kurouter_core::oauth::AccountKind) -> Markup {
    let (rows, extra) = shared_rows(saved, kind);
    html! {
        section.panel.card-models id="models" {
            (models_head(rows.values().filter(|r|r.0).count(),rows.len(),"对所有账号生效",html!{}))
            @if rows.is_empty() {p.hint{"还没有模型。"}}
            (model_switches(rows.len(),true,html!{
                @for (id,(on,aliases)) in &rows {
                    div.switch-row.off[!on] {
                        span.model-name{(model_image(id)) span{(id) @if !aliases.is_empty() {small{"也叫 " (aliases.iter().map(String::as_str).collect::<Vec<_>>().join("、"))}}}}
                        (power(*on,id,"/manage/update/official-model",html!{
                            (revision(saved.revision)) (field_hidden("kind",kind_value(kind))) (field_hidden("upstream",id))
                        }))
                    }
                }
            }))
            @if !extra.is_empty() || kind==kurouter_core::oauth::AccountKind::Chatgpt {
                form.add-model method="post" action="/manage/update/official-model" {
                    (revision(saved.revision)) input type="hidden" name="kind" value=(kind_value(kind)); input type="hidden" name="enabled" value="yes";
                    @if extra.is_empty() {input name="upstream" maxlength="256" required aria-label="模型名" placeholder="列表里没有的模型名";}
                    @else {select name="upstream" aria-label="选择模型" {@for id in &extra {option value=(id) {(id)}}}}
                    button{(icon("plus")) "启用这个模型"}
                }
            }
        }
    }
}

fn compare_pane(
    report: &crate::web::catalog::Report,
    accounts: &[AccountSummary],
    authority: &kurouter_core::oauth::Accounts,
    plugins: &[Info],
    channels: &[ChannelInfo],
    observe: bool,
    sync: Option<bool>,
    follow: Option<&serde_json::Value>,
) -> Markup {
    let m = &report.counts;
    let live = report.sampled_at.is_some();
    let differs = !report.unavailable && m.published.is_some() && (m.missing_count + m.extra_count) > 0;
    html! {
        section.panel.compare id="compare" {
            div.rowhead.pane-head {
                div{h2{"与旧 CPA 对比模型"} small{@if let Some(at)=report.sampled_at {(checked_at(at))} @else {"使用导入时保存的列表"}}}
                a.button.mini href=(refresh_url("/manage/access?account_tab=compare","compare")){(icon("refresh")) "重新对比"}
            }
            div.stat-tiles.pair {
                div.stat{span{"Kurouter"} strong{@if let Some(n)=m.published{(n)}@else{"—"}}}
                div.stat{span{@if live {"CPA"} @else {"导入时"}} strong{@if report.unavailable||m.expected==0{"—"}@else{(m.expected)}}}
            }
            @if report.unavailable{p.warning{"没有取到 CPA 当前的模型列表，请检查来源服务和网络。"}}
            @else if m.published.is_none(){p.warning{"网关未运行，无法对比。"}}
            @else if !differs && m.expected>0 {p.live{"两边一致。"}}
            @else if !live && m.expected==0 {p{"导入时没有提供模型列表。"}}
            @if differs {
                @for (side,items,n) in [("只有 CPA 有",&m.missing,m.missing_count),("只有 Kurouter 有",&m.extra,m.extra_count)] {
                    @if n>0 {
                        div.catalog-diff {
                            strong{(side) " · " (n)}
                            div{
                                @for item in items {
                                    div{code{(item)} @if let Some(p)=plugins.iter().find(|p|p.models.contains(item)) {small{(plugin_label(&p.channel,channels))}}}
                                }
                                @if n>items.len(){small{"显示前 " (items.len()) " 个"}}
                            }
                        }
                    }
                }
            }
            p.muted{
                @if observe && (accounts.iter().any(|a|authority.managed_here(&a.id)) || plugins.iter().any(|p|p.accounts.iter().any(|a|a.managed_here && a.renewable))){"已接管的账号由 Kurouter 续期。"}
                @else if observe {"账号授权由原服务续期。"} @else {"账号授权由 Kurouter 续期。"}
                @match sync {Some(true)=>{"API Key 同步正常。"},Some(false)=>{span.warning{"暂时读不到来源，导入的 API Key 不可用，会自动重试。"}},None=>{}}
                @if let Some(s)=follow {
                    @if s["unavailable"]==true {span.warning{"无法同步账号授权，请检查原服务。"}}
                    @else {" 跟随 CPA 的账号：ChatGPT " (s["codex"].as_u64().unwrap_or(0)) " 个" @if let Some(n)=s["plugins"].as_u64().filter(|n|*n>0) {"，插件账号 " (n) " 个"} "。"}
                }
            }
            @if !m.unloaded.is_empty(){p.warning{"未加载 " (m.unloaded.join("、"))}}
        }
    }
}
