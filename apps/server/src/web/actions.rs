use super::*;
use anyhow::{bail, ensure};
use kurouter_core::{
    AppConfig, Capabilities, Protocol, Provider, Route, Snapshot,
    oauth::{AccountKind, antigravity_model_presets},
    plugins::ChannelRole,
};

pub(super) type Fields = BTreeMap<String, String>;

pub(super) fn required<'a>(form: &'a Fields, field: &str) -> Result<&'a str> {
    form.get(field)
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .context("请填写所有必填项")
}

fn number<T: std::str::FromStr>(form: &Fields, field: &str) -> Result<T> {
    required(form, field)?
        .parse()
        .ok()
        .context("请输入有效的数字")
}

fn kind(form: &Fields) -> Result<AccountKind> {
    match required(form, "kind")? {
        "antigravity" => Ok(AccountKind::Antigravity),
        "chatgpt" => Ok(AccountKind::Chatgpt),
        _ => bail!("请选择官方账号类型"),
    }
}

pub(super) async fn gateway(State(web): State<Arc<Web>>, Path(action): Path<String>) -> WebResult {
    let warning = web.switch(&action).await?;
    Ok(Redirect::to(if warning {
        "/manage/overview?done=wsl"
    } else {
        OVERVIEW
    })
    .into_response())
}

pub(super) async fn edit(
    axum::Extension(public): axum::Extension<browser::Public>,
    State(web): State<Arc<Web>>,
    Path(action): Path<String>,
    Query(filter): Query<Filter>,
    Form(form): Form<Fields>,
) -> WebResult {
    if public.0
        && action == "supplier"
        && form
            .get("key")
            .is_some_and(|k| k.trim().starts_with("env:"))
    {
        return Err(Problem(
            StatusCode::FORBIDDEN,
            "环境变量引用只能在本机管理端设置".into(),
        ));
    }
    let destination = web.edit(action, form).await?;
    if destination == "/manage/models?done=saved" {
        return Ok(Redirect::to(&filter.route_url(filter.page, None, true)).into_response());
    }
    Ok(Redirect::to(&destination).into_response())
}

impl Web {
    pub(super) async fn edit(&self, action: String, form: Fields) -> Result<String> {
        let _change = self.changes.lock().await;
        let store = self.store.clone();
        let web_port = self.port;
        let remote_port = self.remote.configured_port().await;
        let (saved, destination) = tokio::task::spawn_blocking(move || -> Result<_> {
            let mut saved = store.load()?;
            let revision: i64 = number(&form, "revision")?;
            ensure!(
                saved.revision == revision,
                "配置已在其他窗口中修改，请刷新后重试"
            );
            let config = &mut saved.config;
            let destination = match action.as_str() {
                "supplier" => {
                    save_supplier(config, &form)?;
                    "/manage/access?account_tab=suppliers&done=saved".to_owned()
                }
                "supplier-state" => {
                    let id = required(&form, "id")?;
                    let provider = config
                        .providers
                        .iter_mut()
                        .find(|p| p.id == id && p.oauth_account.is_none())
                        .context("找不到供应商")?;
                    provider.enabled = required(&form, "enabled")? == "yes";
                    "/manage/access?account_tab=suppliers&done=saved".to_owned()
                }
                "route" => {
                    save_route(config, &form)?;
                    "/manage/models?done=saved".to_owned()
                }
                "supplier-delete" => {
                    let id = required(&form, "id")?;
                    let before = config.providers.len();
                    config.providers.retain(|p| p.id != id || p.oauth_account.is_some());
                    ensure!(config.providers.len() < before, "找不到供应商");
                    config.routes.retain(|r| r.provider_id != id);
                    drop_stale_image_routes(config);
                    "/manage/access?account_tab=suppliers&done=saved".to_owned()
                }
                "supplier-models" => {
                    let added = import_models(config, &form)?;
                    ensure!(added > 0, "请填写或勾选一个还没添加的模型");
                    source_url(required(&form, "id")?)
                }
                "route-delete" => {
                    let id = required(&form, "id")?;
                    let route = config.routes.iter().find(|r| r.id == id).context("找不到路由")?;
                    ensure!(editable(config, &route.provider_id), "请在渠道管理中调整官方账号的模型");
                    let source = route.provider_id.clone();
                    config.routes.retain(|r| r.id != id);
                    drop_stale_image_routes(config);
                    after_route(&form, &source)
                }
                "route-state" => {
                    let id = required(&form, "id")?;
                    let enabled = required(&form, "enabled")? == "yes";
                    let route = config
                        .routes
                        .iter_mut()
                        .find(|r| r.id == id)
                        .context("找不到路由")?;
                    route.enabled = enabled;
                    if form.contains_key("priority") {
                        route.priority = number(&form, "priority")?;
                    }
                    let (id, source) = (route.id.clone(), route.provider_id.clone());
                    config.sync_official_models()?;
                    ensure!(
                        !enabled || config.routes.iter().any(|r| r.id == id && r.enabled),
                        "请先在渠道管理的官方账号里启用这个模型"
                    );
                    after_route(&form, &source)
                }
                "plugin-model" => {
                    let channel = required(&form, "channel")?;
                    ensure!(
                        channel.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-:".contains(&b)),
                        "渠道标识有误"
                    );
                    let key = format!("{channel}/{}", required(&form, "model")?);
                    let off = &mut config.settings.disabled_plugin_models;
                    if required(&form, "enabled")? == "yes" { off.remove(&key); } else { off.insert(key); }
                    format!("/manage/access?account_tab=plugin-{channel}&done=saved#models")
                }
                "official-model" => {
                    let kind = kind(&form)?;
                    let model = required(&form, "upstream")?;
                    if kind == AccountKind::Antigravity {
                        ensure!(
                            antigravity_model_presets().iter().any(|m| m.id == model)
                                || config
                                    .shared_official_models()
                                    .iter()
                                    .any(|m| m.kind == kind && m.upstream_model == model),
                            "请选择已有的 Antigravity 模型"
                        );
                    }
                    let accounts = store.account_summaries()?;
                    ensure!(
                        shared_account_kinds(config, &accounts).contains(&kind),
                        "没有使用此共享模型列表的账号，请刷新后重试"
                    );
                    for account in accounts.into_iter().filter(|a| a.kind == kind) {
                        config.attach_official_account(&account)?;
                    }
                    config.set_official_model(kind, model, required(&form, "enabled")? == "yes")?;
                    format!("/manage/access?account_tab={}&done=saved#models", views::kind_value(kind))
                }
                "settings" => {
                    let s = &mut config.settings;
                    s.port = number(&form, "port")?;
                    ensure!(s.port != web_port, "网关与 Web 管理端需要使用不同端口");
                    ensure!(
                        Some(s.port) != remote_port,
                        "网关与远程 MCP 需要使用不同端口"
                    );
                    s.max_concurrent = number(&form, "max_concurrent")?;
                    s.max_request_mib = number(&form, "max_request_mib")?;
                    s.max_attempts = number(&form, "max_attempts")?;
                    s.request_timeout_secs = number(&form, "request_timeout_secs")?;
                    s.idle_timeout_secs = number(&form, "idle_timeout_secs")?;
                    s.cooldown_secs = number(&form, "cooldown_secs")?;
                    "/manage/api?done=saved#gateway".to_owned()
                }
                _ => bail!("操作不存在"),
            };
            config.validate()?;
            Ok((saved, destination))
        })
        .await
        .context("配置操作未完成")??;
        self.apply(saved, true).await?;
        Ok(destination)
    }
}

fn save_supplier(config: &mut AppConfig, form: &Fields) -> Result<()> {
    let protocols: Vec<_> = [
        ("openai", Protocol::Openai),
        ("claude", Protocol::Claude),
        ("responses", Protocol::Responses),
    ]
    .into_iter()
    .filter(|(field, _)| form.contains_key(*field))
    .map(|(_, p)| p)
    .collect();
    let protocol = *protocols.first().context("请至少选择一种协议")?;
    let name = required(form, "name")?.to_owned();
    let base_url = required(form, "base_url")?.to_owned();
    let key = form.get("key").map(String::as_str).unwrap_or("").trim();
    let bearer_auth = form.contains_key("bearer");
    if let Some(id) = form.get("id") {
        let p = config
            .providers
            .iter_mut()
            .find(|p| &p.id == id && p.oauth_account.is_none())
            .context("找不到供应商")?;
        if key.is_empty() && p.base_url != base_url {
            let from = reqwest::Url::parse(&p.base_url)
                .context("原供应商地址无效，请重新填写供应商 API Key")?;
            let to = reqwest::Url::parse(&base_url).context("供应商地址无效")?;
            ensure!(
                from.origin() == to.origin(),
                "更换供应商域名、协议或端口时，请重新填写供应商 API Key"
            );
        }
        p.name = name;
        p.base_url = base_url;
        p.protocol = protocol;
        p.protocols = protocols;
        p.bearer_auth = bearer_auth;
        if !key.is_empty() {
            p.api_key = key.to_owned();
        }
    } else {
        ensure!(!key.is_empty(), "请填写供应商 API Key 或环境变量引用");
        config.providers.push(Provider {
            id: random_id(8)?,
            name,
            base_url,
            protocol,
            protocols,
            api_key: key.into(),
            enabled: true,
            bearer_auth,
            oauth_account: None,
        });
    }
    Ok(())
}

// Shared official models are switched per account kind, not per route.
fn editable(config: &AppConfig, provider_id: &str) -> bool {
    config.providers.iter().any(|p| p.id == provider_id
        && (p.oauth_account.is_none() || config.settings.independent_catalogs.contains(&p.id)))
}

/// The channel page with this supplier or account in view.
fn source_url(id: &str) -> String {
    let url = Filter::local_query("/manage/access", vec![("account_focus", id.to_owned()), ("done", "saved".into())]);
    url + "#selected-account"
}

// The same switch appears on both the model list and the channel page.
fn after_route(form: &Fields, source: &str) -> String {
    if form.get("from").is_some_and(|v| v == "access") { source_url(source) } else { "/manage/models?done=saved".to_owned() }
}

fn last_priority(config: &AppConfig, public_model: &str) -> u32 {
    config.routes.iter().filter(|r| r.public_model == public_model)
        .map(|r| r.priority.saturating_add(1)).max().unwrap_or(100)
}

fn drop_stale_image_routes(config: &mut AppConfig) {
    let routes = &config.routes;
    config.settings.image_routes.retain(|id| routes.iter().any(|r| &r.id == id));
}

pub(super) const PICK: &str = "model:";
fn import_models(config: &mut AppConfig, form: &Fields) -> Result<usize> {
    let id = required(form, "id")?.to_owned();
    ensure!(editable(config, &id), "找不到供应商");
    let mut added = 0;
    let typed = form.get("model").map(|m| m.trim()).filter(|m| !m.is_empty());
    for model in form.keys().filter_map(|k| k.strip_prefix(PICK)).chain(typed) {
        if config.routes.iter().any(|r| r.provider_id == id && r.upstream_model == model) {
            continue;
        }
        config.routes.push(Route {
            id: random_id(8)?,
            public_model: model.to_owned(),
            provider_id: id.clone(),
            upstream_model: model.to_owned(),
            priority: last_priority(config, model),
            enabled: true,
            capabilities: Capabilities { tools: true, thinking: true, vision: true },
        });
        added += 1;
    }
    Ok(added)
}

// Contacts the supplier only on an explicit request. Nothing is saved until
// the operator picks models on the resulting page.
pub(super) async fn supplier(
    State(web): State<Arc<Web>>,
    Path(action): Path<String>,
    Form(form): Form<Fields>,
) -> WebResult {
    if action != "models" {
        return Err(Problem(StatusCode::NOT_FOUND, "操作不存在".into()));
    }
    let (saved, provider, models) = discover(&web, &form).await?;
    Ok(Html(views::pick_models(&saved, &provider, &models, PICK).into_string()).into_response())
}

pub(super) async fn discover(web: &Web, form: &Fields) -> Result<(Snapshot, Provider, Vec<String>), Problem> {
    let id = required(form, "id")?.to_owned();
    let store = web.store.clone();
    let saved = tokio::task::spawn_blocking(move || store.load())
        .await
        .context("无法读取配置")??;
    let provider = saved.config.providers.iter()
        .find(|p| p.id == id && p.oauth_account.is_none())
        .context("找不到供应商")?
        .clone();
    let mut models = kurouter_core::gateway::discover_models(provider.clone()).await.map_err(|e| {
        let text = e.to_string();
        let why = match text.rsplit_once("HTTP ") {
            Some((_, "401" | "403")) => "供应商拒绝了这个 API Key。".to_owned(),
            Some((_, "404")) => "供应商没有提供模型列表接口，请手动添加模型。".to_owned(),
            Some((_, code)) => format!("供应商返回 HTTP {code}。"),
            None if text.starts_with("Cannot connect") => "连不上供应商，请检查 Base URL 和网络。".to_owned(),
            None => "返回的内容不是可识别的模型列表，请手动添加模型。".to_owned(),
        };
        Problem(StatusCode::BAD_GATEWAY, format!("没有取得「{}」的模型列表。{why}", provider.name))
    })?;
    models.sort_by_key(|m| m.to_lowercase());
    models.dedup();
    Ok((saved, provider, models))
}

fn save_route(config: &mut AppConfig, form: &Fields) -> Result<()> {
    let provider_id = required(form, "provider")?;
    ensure!(
        editable(config, provider_id),
        "请选择 API 供应商或单独配置模型列表的官方账号"
    );
    let public = required(form, "model")?;
    // An empty priority keeps the order, or puts a new channel last.
    let priority = if form.get("priority").is_some_and(|v| !v.trim().is_empty()) {
        number(form, "priority")?
    } else if let Some(r) = form.get("id").and_then(|id| config.routes.iter().find(|r| &r.id == id)) {
        r.priority
    } else {
        last_priority(config, public)
    };
    let mut route = Route {
        id: String::new(),
        public_model: public.into(),
        provider_id: provider_id.into(),
        upstream_model: required(form, "upstream")?.into(),
        priority,
        enabled: true,
        capabilities: Capabilities {
            tools: form.contains_key("tools"),
            thinking: form.contains_key("thinking"),
            vision: form.contains_key("vision"),
        },
    };
    if let Some(id) = form.get("id") {
        let previous = config
            .routes
            .iter_mut()
            .find(|r| &r.id == id)
            .context("找不到路由")?;
        ensure!(
            config.providers.iter().any(|p| p.id == previous.provider_id
                && (p.oauth_account.is_none()
                    || config.settings.independent_catalogs.contains(&p.id))),
            "请在渠道管理的官方账号里更改这个模型"
        );
        route.id = id.clone();
        route.enabled = previous.enabled;
        *previous = route;
    } else {
        route.id = random_id(8)?;
        config.routes.push(route);
    }
    Ok(())
}

fn official_page(form: &Fields) -> &'static str {
    match form.get("kind").map(String::as_str) {
        Some("antigravity") => "/manage/access?account_tab=antigravity",
        _ => "/manage/access?account_tab=chatgpt",
    }
}

pub(super) async fn account(
    State(web): State<Arc<Web>>,
    Path(action): Path<String>,
    Form(form): Form<Fields>,
) -> WebResult {
    if action == "quota" {
        let quota = web.quota(required(&form, "id")?).await.map_err(|e| {
            Problem(StatusCode::BAD_REQUEST, format!("{} · 此次额度刷新失败。{e}",
                views::request_time(kurouter_core::oauth::unix_time())))
        })?;
        return Ok(Html(views::quotas(&quota).into_string()).into_response());
    }
    if action == "state" {
        web.accounts
            .enable(required(&form, "id")?, required(&form, "enabled")? == "yes")
            .await?;
        return Ok(Redirect::to(official_page(&form)).into_response());
    }
    let status = web.oauth.lock().await;
    if action == "cancel" {
        if let Some(cancel) = &status.pending {
            cancel.cancel();
        }
        return Ok(Redirect::to(official_page(&form)).into_response());
    }
    drop(status);
    if action != "login" {
        return Err(Problem(StatusCode::NOT_FOUND, "操作不存在".into()));
    }
    let url = begin_login(web, &form).await?;
    Ok(Html(views::authorize(&url, official_page(&form)).into_string()).into_response())
}

/// Returns the official address to open. The account is saved in the
/// background once the authorization comes back.
pub(super) async fn begin_login(web: Arc<Web>, form: &Fields) -> Result<String, Problem> {
    let mut status = web.oauth.lock().await;
    if status.pending.is_some() {
        return Err(Problem(
            StatusCode::CONFLICT,
            "请先完成或取消上一次登录".into(),
        ));
    }
    let cancel = web.shutdown.child_token();
    let login = web
        .accounts
        .begin(kind(form)?, form.get("id").cloned(), cancel.clone())
        .await?;
    let url = login.authorization_url().to_owned();
    status.pending = Some(cancel.clone());
    status.message = "请在浏览器中完成授权";
    drop(status);
    tokio::spawn(async move {
        let result = tokio::select! {
            _ = cancel.cancelled() => Err(anyhow::anyhow!("cancelled")),
            result = web.accounts.finish(login) => result,
        };
        let message = if let Ok(account) = result {
            let store = web.store.clone();
            let repair = web.follow && web.accounts.managed_here(&account.id);
            let attached = tokio::task::spawn_blocking(move || -> Result<()> {
                if repair {
                    return Ok(());
                }
                let mut saved = store.load()?;
                saved.config.attach_official_account(&account)?;
                store.save(&saved.config, saved.revision)?;
                Ok(())
            })
            .await;
            if matches!(attached, Ok(Ok(()))) && web.reload(true).await.is_ok() {
                "账号已登录"
            } else {
                "账号已登录，但模型配置未能保存或生效。请到模型管理核对。"
            }
        } else {
            "登录未完成，账号未变更"
        };
        let mut status = web.oauth.lock().await;
        status.pending = None;
        status.message = message;
    });
    Ok(url)
}

// In addition to the browser guard (session + exact POST Origin), require
// an explicit same-origin fetch. Never redirect, echo input or return HTML.
pub(super) async fn client_value(
    State(web): State<Arc<Web>>,
    headers: axum::http::HeaderMap,
    Form(form): Form<Fields>,
) -> Response {
    if remote::header_str(&headers, "x-kurouter-key") != Some("read") {
        return StatusCode::FORBIDDEN.into_response();
    }
    let access = web.service.access.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<_> {
        let value = access.client_value(required(&form, "id")?)?;
        Ok(serde_json::to_string(&value)?)
    })
    .await;
    match result {
        Ok(Ok(json)) => ([(header::CONTENT_TYPE, "application/json")], json).into_response(),
        _ => StatusCode::CONFLICT.into_response(),
    }
}

pub(super) async fn client(
    State(web): State<Arc<Web>>,
    Path(action): Path<String>,
    Form(form): Form<Fields>,
) -> WebResult {
    let access = web.service.access.clone();
    let changing = action == "edit" && form.get("value").is_some_and(|v| !v.is_empty());
    let update_gateway = changing && form.get("id").is_some_and(|v| v == "local");
    if (action == "issue" || changing)
        && let Some(key) = form.get("value").filter(|k| !k.is_empty())
    {
        let run = web.run.lock().await;
        if let Some(active) = &run.gateway {
            if active.gateway.config.accepts_gateway_key(key)? {
                return Err(Problem(
                    StatusCode::BAD_REQUEST,
                    "这个 API Key 已使用、已撤销或不可用，请更换密钥值".into(),
                ));
            }
        }
    }
    let done = match action.as_str() {
        "issue" => "created",
        "edit" if changing => "rotated",
        "edit" => "edited",
        "pause" => "paused",
        "resume" => "resumed",
        "revoke" => "revoked",
        _ => "",
    };
    let store = web.store.clone();
    let plugins = web.service.plugins();
    let live = {
        let run = web.run.lock().await;
        run.gateway.as_ref().filter(|g| !g.is_finished()).map(|g| (run.revision, g.gateway.clone()))
    };
    tokio::task::spawn_blocking(move || -> Result<()> {
        match action.as_str() {
            "issue" | "edit" => {
                let saved = store.load()?;
                let cfg = live.as_ref()
                    .filter(|(revision, _)| *revision == saved.revision)
                    .map_or(&saved.config, |(_, g)| &g.config);
                let choices = views::keys::Choices::new(cfg, &plugins);
                let name = required(&form, "name")?;
                let note = form.get("note").context("缺少备注字段")?;
                let value = form.get("value").map_or("", String::as_str);
                if action == "issue" {
                    let scope = choices.parse(&form, &Default::default())?;
                    access.issue(name, note, value, scope)
                } else {
                    let id = required(&form, "id")?;
                    let client = access.clients().into_iter().find(|c| c.id == id)
                        .context("找不到这个 API Key")?;
                    let scope = choices.parse(&form, &client.scope)?;
                    access.edit_client(id, name, note, value, scope, number(&form, "previous_scope")?)
                }
            }
            "pause" | "resume" => access.set_paused(required(&form, "id")?, action == "pause"),
            "revoke" => access.revoke(required(&form, "id")?),
            _ => bail!("不支持的 API Key 操作"),
        }
    })
    .await
    .context("无法更新 API Key")??;
    if update_gateway {
        web.reload(true)
            .await
            .context("新密钥已保存，旧值已停用，网关将重试加载")?;
    }
    Ok(Redirect::to(&format!("/manage/api?done={done}#clients")).into_response())
}

pub(super) async fn channel(
    State(web): State<Arc<Web>>,
    Path(action): Path<String>,
    Form(form): Form<Fields>,
) -> WebResult {
    let enabled = match action.as_str() {
        "enable" => true,
        "disable" => false,
        _ => return Err(Problem(StatusCode::NOT_FOUND, "操作不存在".into())),
    };
    let id = required(&form, "id")?.to_owned();
    let role = web.service.plugins().channels().iter().find(|c| c.id == id).map(|c| c.role);
    let pane = match role {
        Some(ChannelRole::Official) => id.clone(),
        Some(ChannelRole::Supplier) => "suppliers".to_owned(),
        _ => format!("plugin-{id}"),
    };
    let next = if form.get("from").is_some_and(|v| v == "plugins") {
        "/manage/plugins?done=saved".to_owned()
    } else {
        format!("/manage/access?account_tab={pane}&done=saved")
    };
    tokio::spawn(async move { web.channels_edit(Some((id, enabled))).await })
        .await
        .context("渠道切换失败")??;
    Ok(Redirect::to(&next).into_response())
}

pub(super) async fn history_limit(
    State(web): State<Arc<Web>>,
    Form(form): Form<Fields>,
) -> WebResult {
    let limit = number(&form, "limit")?;
    let access = web.service.access.clone();
    tokio::task::spawn_blocking(move || access.set_history_limit(limit))
        .await
        .context("无法保存保留条数")??;
    Ok(Redirect::to("/manage/requests?done=saved").into_response())
}

pub(super) async fn plugin(
    State(web): State<Arc<Web>>,
    Path(action): Path<String>,
    Form(form): Form<Fields>,
) -> WebResult {
    if action == "act" {
        let (id, name) = (required(&form, "id")?.to_owned(), required(&form, "account")?.to_owned());
        let wanted = required(&form, "action")?.to_owned();
        let service = web.service.clone();
        let account = name.clone();
        let channel = tokio::task::spawn_blocking(move || service.plugins().act(&id, &account, &wanted))
            .await
            .context("插件操作中断，请查询状态")?
            .map_err(|e| Problem(StatusCode::BAD_REQUEST, format!("{} · 这次操作没有完成。{e}",
                views::request_time(kurouter_core::oauth::unix_time()))))?;
        return Ok(
            Redirect::to(&format!("/manage/access?account_tab=plugin-{channel}#account-{name}")).into_response(),
        );
    }
    if !matches!(action.as_str(), "import" | "refresh" | "state") {
        return Err(Problem(StatusCode::NOT_FOUND, "操作不存在".into()));
    }
    let service = web.service.clone();
    let id = required(&form, "id")?.to_owned();
    let account = form.get("account").cloned();
    let site = form.get("site").cloned();
    let pending = tokio::task::spawn_blocking(move || {
        let data = if action == "import" {
            Some(match form.get("auth") {
                Some(raw) => raw.clone(),
                None => service.plugins().compose(
                    required(&form, "id")?,
                    form.get("site").map(String::as_str),
                    |id| form.get(&format!("grant.{id}")).cloned(),
                )?,
            })
        } else {
            None
        };
        let enabled = if action == "state" {
            Some(required(&form, "enabled")? == "yes")
        } else {
            None
        };
        service.plugins().prepare(
            required(&form, "id")?,
            form.get("account").map(String::as_str),
            form.get("site").map(String::as_str),
            data.as_deref(),
            enabled,
        )
    })
    .await
    .context("插件无法读取账号信息或获取模型列表")??;
    publish_plugin(web.clone(), pending).await?;
    let channel = web.service.plugins().catalogs().into_iter().find(|p| {
        p.id == id
            && account
                .as_ref()
                .is_none_or(|name| p.accounts.iter().any(|a| a.id == *name))
            && site.as_ref().is_none_or(|site| p.channel == *site)
    });
    let next = channel.map_or_else(
        || format!("/manage/access?account_tab=plugin-{id}&done=saved"),
        |p| format!("/manage/access?account_tab=plugin-{}&done=saved", p.channel),
    );
    Ok(Redirect::to(&next).into_response())
}
pub(super) async fn publish_plugin(
    web: Arc<Web>,
    pending: kurouter_core::plugins::Pending,
) -> Result<()> {
    // Once acquired, commit and publication continue even if the browser navigates away.
    tokio::spawn(async move {
        let _change = web.changes.lock().await;
        let store = web.store.clone();
        let saved = tokio::task::spawn_blocking(move || store.load()).await??;
        let mut next = kurouter_core::Gateway::prepare_plugin(
            saved.config,
            &web.accounts,
            &web.service,
            &pending,
        )
        .await?;
        let service = web.service.clone();
        let mut run = web.run.lock().await;
        tokio::task::spawn_blocking(move || service.plugins().commit(pending, saved.revision))
            .await??;
        let live = run.live.clone();
        if let (Some(g), Some(live)) = (&mut run.gateway, live) {
            next.settings.port = g.address.port();
            g.publish(&live, next);
            run.refresh(saved.revision, &web.service.plugins());
        }
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("插件更新未完成")?
}
