//! Read-only v8 views for operators. Served only on the manager's loopback
//! listener with an explicit admin credential, never browser session auth.
use super::*;
use axum::Json;
use serde_json::{Value, json};

#[derive(Default, Deserialize)]
#[serde(default)]
pub(super) struct List {
    name: String,
    auth_index: String,
    page: usize,
    page_size: usize,
}

pub(super) async fn read(
    State(web): State<Arc<Web>>,
    Path(endpoint): Path<String>,
    Query(query): Query<List>,
) -> WebResult {
    let unknown = || Problem(StatusCode::NOT_FOUND, "未提供此管理操作".into());
    let gateway = web
        .run
        .lock()
        .await
        .gateway
        .as_ref()
        .map(|g| g.gateway.clone());
    let cfg = &gateway
        .as_ref()
        .ok_or_else(|| Problem(StatusCode::SERVICE_UNAVAILABLE, "网关未运行".into()))?
        .config;
    if endpoint == "observability/usage/api-keys" {
        let stats = &gateway.as_ref().expect("active gateway").stats;
        return Ok(Json(stats.supplier_usage(&cfg.providers)).into_response());
    }
    let service = &web.service;
    if endpoint == "config" || endpoint.starts_with("config/oauth/") {
        let inventory = &service.inventory;
        let mut oauth =
            json!({"excluded-models":inventory.excluded,"model-alias":inventory.aliases});
        #[cfg(target_os = "linux")]
        if web.follow
            && let Some(path) = web.sync_keys.clone()
        {
            oauth = tokio::task::spawn_blocking(move || {
                kurouter_core::cpa::observe::model_rules(&path)
            })
            .await
            .context("读取模型规则失败")??;
        }
        let s = &cfg.settings;
        let data = match endpoint.as_str() {
            "config" => {
                json!({"server":{"port":s.port,"max-request-body-bytes":s.max_request_mib*1024*1024},
                "routing":{"strategy":"round-robin","retry":{"request-retry":s.max_attempts.saturating_sub(1)}},
                "oauth":oauth,"plugins":{"enabled":!service.plugins().list().is_empty()}})
            }
            "config/oauth/excluded-models" => oauth["excluded-models"].take(),
            "config/oauth/model-alias" => oauth["model-alias"].take(),
            _ => return Err(unknown()),
        };
        return Ok(Json(data).into_response());
    }
    let plugins = service.plugins().list();
    if endpoint == "plugins" {
        let rows:Vec<_>=plugins.iter().map(|p|json!({"id":p.id,"configured":true,"registered":true,"enabled":true,"effective_enabled":!p.observation_blocked,"model_count":p.models.len()})).collect();
        return Ok(
            Json(json!({"plugins_enabled":!rows.is_empty(),"plugins":rows})).into_response(),
        );
    }
    let mut files = Vec::<Value>::new();
    let mut models = BTreeMap::<String, Vec<Value>>::new();
    let mut by_channel = BTreeMap::<String, BTreeMap<String, Value>>::new();
    let mut add = |id: &str, kind: &str, enabled: bool, blocked: bool, provider: Option<&str>| {
        let status = if !enabled {
            "disabled"
        } else if blocked {
            "error"
        } else {
            "active"
        };
        files.push(json!({"id":id,"auth_index":id,"name":id,"type":kind,"provider":kind,"status":status,"disabled":!enabled,"unavailable":blocked||!enabled}));
        let target = models.entry(id.to_owned()).or_default();
        let definitions = by_channel.entry(kind.into()).or_default();
        for r in cfg
            .routes
            .iter()
            .filter(|r| Some(r.provider_id.as_str()) == provider && r.enabled)
        {
            let item = json!({"id":r.public_model,"display_name":r.public_model,"type":kind,"owned_by":kind});
            target.push(item.clone());
            definitions.insert(r.public_model.clone(), item);
        }
    };
    for a in web.accounts.list().await? {
        let kind = match a.kind {
            kurouter_core::oauth::AccountKind::Chatgpt => "codex",
            _ => "antigravity",
        };
        let provider = cfg
            .providers
            .iter()
            .find(|p| p.enabled && p.oauth_account.as_ref() == Some(&a.id))
            .map(|p| p.id.as_str());
        add(
            &a.id,
            kind,
            a.enabled,
            provider.is_none()
                || !a.can_infer
                || a.needs_login
                || (web.observe && a.expires_at <= kurouter_core::oauth::unix_time()),
            provider,
        );
    }
    for p in plugins {
        for a in p.accounts {
            add(
                &a.id,
                &a.channel,
                a.enabled,
                p.observation_blocked || a.needs_attention,
                Some(&format!("plugin:{}:{}", p.id, a.id)),
            );
        }
    }
    let data = match endpoint.as_str() {
        "credentials" => {
            files.retain(|r| {
                (query.name.is_empty() || r["name"] == query.name)
                    && (query.auth_index.is_empty() || r["auth_index"] == query.auth_index)
            });
            let total = files.len();
            let size = if query.page_size == 0 {
                total.max(1)
            } else {
                query.page_size.min(128)
            };
            let page = query.page.max(1);
            let start = (page - 1).saturating_mul(size);
            let files = files.into_iter().skip(start).take(size).collect::<Vec<_>>();
            json!({"files":files,"observed_at":kurouter_core::oauth::unix_time(),"total":total,"page":page,"page_size":size,"has_more":start.saturating_add(size)<total})
        }
        "credentials/models" => json!({"models":models.get(&query.name).ok_or_else(unknown)?}),
        path if path.starts_with("routing/model-definitions/") => {
            let kind = path.trim_start_matches("routing/model-definitions/");
            let rows = by_channel
                .remove(kind)
                .ok_or_else(unknown)?
                .into_values()
                .collect::<Vec<_>>();
            json!({"channel":kind,"models":rows})
        }
        _ => return Err(unknown()),
    };
    Ok(Json(data).into_response())
}
