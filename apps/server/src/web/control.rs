//! One lifecycle and one revision-checked edit path for web forms and local MCP.
use super::*;
use crate::mcp::{Call, Envelope};
use anyhow::{bail, ensure};
use kurouter_core::{Gateway, Snapshot, oauth::unix_time};
use axum::{Json, body::Bytes, http::HeaderMap};
use serde_json::{Value, json};

impl Run {
    pub(super) fn refresh(&mut self, revision: i64, plugins: &Plugins) {
        let running = self.gateway.as_ref().unwrap();
        let config = &running.gateway.config;
        let mut labels: BTreeMap<_, _> = config
            .providers
            .iter()
            .map(|p| (p.id.clone(), views::provider_label(config, p)))
            .collect();
        let channels = plugins.channels();
        // Match the stable account order used by the access page, even when
        // an earlier account is disabled and has no routes of its own.
        for plugin in plugins.catalogs() {
            let label = views::plugin_label(&plugin.channel, &channels);
            if !plugin.needs_auth
                && let Some(name) = labels.get_mut(&format!("plugin:{}:static", plugin.id))
            {
                *name = label.to_owned();
            }
            for (index, account) in plugin.accounts.iter().enumerate() {
                let id = format!("plugin:{}:{}", plugin.id, account.id);
                if let Some(name) = labels.get_mut(&id) {
                    *name = if plugin.accounts.len() > 1 {
                        format!("{label} · 账号 {}", index + 1)
                    } else {
                        label.to_owned()
                    };
                }
            }
        }
        // Reload keeps the recent history. Preserve only labels still referenced
        // by those records, and never turn them into active routing candidates.
        let recent = running.gateway.stats.recent_snapshot();
        for attempt in recent.iter().flat_map(|r| &r.attempts) {
            let id = &attempt.provider_id;
            if !labels.contains_key(id)
                && let Some(old) = self.providers.get(id)
            {
                labels.insert(
                    id.clone(),
                    format!("{}（已下线）", old.trim_end_matches("（已下线）")),
                );
            }
        }
        self.providers = Arc::new(labels);
        self.stats = Some(running.gateway.stats.clone());
        self.revision = revision;
    }
}

impl Web {
    pub(super) async fn sync_grants(&self) {
        if !self.follow {
            return;
        }
        #[cfg(target_os = "linux")]
        if let Some(path) = self.sync_keys.clone() {
            let accounts = self.accounts.clone();
            let service = self.service.clone();
            let snapshot = tokio::task::spawn_blocking(move || {
                kurouter_core::cpa::observe::follow(&path, &accounts, &service.plugins())
            })
            .await;
            let status = match snapshot {
                Ok(Ok(s)) => json!(s),
                _ => json!({"unavailable":true}),
            };
            *self.projection.lock().unwrap() = Some(status);
        }
    }

    pub(super) async fn manage_channels(self: Arc<Self>) {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(3));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {_=self.shutdown.cancelled()=>return,_=tick.tick()=>{}}
            let p = self.service.plugins();
            self.logins.expire();
            let _ = tokio::task::spawn_blocking(move || p.reap_idle()).await;
            if self.channels_edit(None).await.is_err() {
                tracing::warn!("Channel package update deferred; keeping the last active catalog");
            }
        }
    }
    pub(super) async fn channels_edit(&self, edit: Option<(String, bool)>) -> Result<()> {
        let _changes = self.changes.lock().await;
        let old = self.service.plugins();
        let save = edit.is_some();
        let result = tokio::task::spawn_blocking(move || old.rescan(edit)).await??;
        let Some(next) = result.map(Arc::new) else {
            return Ok(());
        };
        let saved = self.snapshot().await?;
        let mut run = self.run.lock().await;
        let candidate = if let Some(g) = &run.gateway {
            Some(
                g.prepare_channels(saved.config, &self.service, &next)
                    .await?,
            )
        } else {
            None
        };
        if save {
            let snapshot = next.clone();
            tokio::task::spawn_blocking(move || snapshot.save_switches()).await??;
        }
        self.accounts.channels(&next);
        self.service.replace_channels(next.clone());
        let live = run.live.clone();
        if let (Some(g), Some(live), Some(config)) = (&mut run.gateway, live, candidate) {
            g.publish_channels(&live, config, Some(next.clone()));
            run.plugin_revision = next.revision();
            run.refresh(saved.revision, &next);
        }
        Ok(())
    }
    /// Scheduled work of the plug-ins, one account at a time.
    pub(super) async fn plugin_work(self: Arc<Self>) {
        if self.observe && !self.follow {
            return;
        }
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(60));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {_=self.shutdown.cancelled()=>return,_=tick.tick()=>{}}
            if !self.run.lock().await.desired {
                continue;
            }
            for (id, name) in self.service.plugins().due_work() {
                if self.shutdown.is_cancelled() {
                    return;
                }
                if !self.run.lock().await.desired {
                    break;
                }
                let service = self.service.clone();
                if !matches!(
                    tokio::task::spawn_blocking(move || service.plugins().run_work(&id, &name))
                        .await,
                    Ok(Ok(()))
                ) {
                    tracing::warn!("Scheduled plug-in work deferred");
                }
            }
        }
    }
    pub(super) async fn maintain_accounts(self: Arc<Self>) {
        let mut retries = BTreeMap::new();
        let mut renewals = BTreeMap::new();
        let started = unix_time();
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(15));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {_ = self.shutdown.cancelled()=>return,_ = tick.tick()=>{}}
            if !self.run.lock().await.desired {
                continue;
            }
            let due = self.service.plugins().recovery_candidates(started);
            retries.retain(|key, _| due.contains(key));
            let mut n = 0;
            for key in due {
                if self.shutdown.is_cancelled() {
                    return;
                }
                let now = unix_time();
                let state = retries.entry(key.clone()).or_insert((0u64, 15u64));
                if state.0 > now {
                    continue;
                }
                let svc = self.service.clone();
                let prepared = tokio::task::spawn_blocking(move || {
                    svc.plugins().prepare(&key.0, Some(&key.1), None, None, None)
                })
                .await;
                let ok = match prepared {
                    Ok(Ok(pending)) => actions::publish_plugin(self.clone(), pending).await.is_ok(),
                    _ => false,
                };
                state.1 = if ok { 30 } else { (state.1 * 2).min(600) };
                state.0 = unix_time() + state.1;
                n += 1;
                if n == 4 {
                    break;
                }
            }
            let active = self.run.lock().await.desired;
            if active
                && (!self.observe || self.follow)
                && self
                    .accounts
                    .maintain_chatgpt(&mut renewals, &self.shutdown)
                    .await
                    .is_err()
            {
                tracing::warn!("Official account maintenance deferred");
            }
        }
    }

    async fn snapshot(&self) -> Result<Snapshot> {
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || store.load()).await?
    }

    pub(super) async fn flush(&self) -> Result<()> {
        let service = self.service.clone();
        tokio::task::spawn_blocking(move || {
            service.access.flush()?;
            service.plugins().flush()
        })
        .await?
    }

    pub(super) async fn switch(&self, action: &str) -> Result<bool> {
        let _change = self.changes.lock().await;
        self.transition(action).await
    }

    pub(super) async fn recover(&self) -> Result<()> {
        let _change = self.changes.lock().await;
        let retry = {
            let run = self.run.lock().await;
            run.desired && run.gateway.as_ref().is_none_or(|g| g.is_finished())
        };
        if retry {
            self.transition("start").await?;
        }
        Ok(())
    }

    async fn transition(&self, action: &str) -> Result<bool> {
        let mut run = self.run.lock().await;
        match action {
            "stop" => {
                run.desired = false;
                run.stop_tunnel().await;
                run.live = None;
                if let Some(g) = run.gateway.take() {
                    g.stop().await?
                }
                self.flush().await?;
                Ok(false)
            }
            "start" => {
                run.desired = true;
                if run.gateway.as_ref().is_some_and(|g| !g.is_finished()) {
                    return Ok(false);
                }
                run.live = None;
                run.stop_tunnel().await;
                if let Some(old) = run.gateway.take() {
                    let _ = old.stop().await;
                }
                let saved = self.snapshot().await?;
                ensure!(
                    saved.config.settings.port != self.port,
                    "管理与推理端口不能相同"
                );
                ensure!(
                    Some(saved.config.settings.port) != self.remote.configured_port().await,
                    "网关与远程 MCP 端口冲突"
                );
                let plugin_revision = self.service.plugins().revision();
                let (g, live) = Gateway::start_managed(
                    saved.config,
                    self.accounts.clone(),
                    Some(self.service.clone()),
                )
                .await?;
                if self.request_logging {
                    g.gateway.stats.enable_request_logging();
                }
                let warnings = g.wsl.start_registered(&self.store, g.address.port()).await;
                run.gateway = Some(g);
                run.live = Some(live);
                run.plugin_revision = plugin_revision;
                run.refresh(saved.revision, &self.service.plugins());
                Ok(!warnings.is_empty())
            }
            _ => bail!("不支持的网关操作"),
        }
    }

    /// Caller holds changes. Validate before writing, leaving the live listener
    /// and its streams untouched on either a validation error or a stale save.
    pub(super) async fn apply(&self, saved: Snapshot, save: bool) -> Result<()> {
        let mut run = self.run.lock().await;
        let next = if let Some(running) = run.gateway.as_ref() {
            Some(
                running
                    .prepare_reload(saved.config.clone(), &self.service)
                    .await?,
            )
        } else {
            None
        };
        let store = self.store.clone();
        let revision = if save {
            tokio::task::spawn_blocking(move || store.save(&saved.config, saved.revision)).await??
        } else {
            ensure!(
                tokio::task::spawn_blocking(move || store.revision()).await?? == saved.revision,
                "配置刚刚变更，请重试"
            );
            saved.revision
        };
        if let Some(next) = next {
            let live = run.live.clone().context("网关已停止")?;
            run.gateway.as_mut().unwrap().publish(&live, next);
            run.refresh(revision, &self.service.plugins());
        }
        Ok(())
    }

    pub(super) async fn reload(&self, force: bool) -> Result<()> {
        let _change = self.changes.lock().await;
        let plugin_revision = self.service.plugins().revision();
        let (current, previous_plugins) = {
            let run = self.run.lock().await;
            if run.gateway.is_none() {
                return Ok(());
            }
            (run.revision, run.plugin_revision)
        };
        if !force && plugin_revision == previous_plugins {
            let store = self.store.clone();
            if tokio::task::spawn_blocking(move || store.revision()).await?? == current {
                return Ok(());
            }
        }
        self.apply(self.snapshot().await?, false).await?;
        self.run.lock().await.plugin_revision = plugin_revision;
        Ok(())
    }

    pub(super) async fn quota(&self, id: &str) -> Result<kurouter_core::oauth::AccountQuota> {
        let q = self.accounts.quota(id).await?;
        if let Some(g) = self.run.lock().await.gateway.as_ref() {
            g.gateway.apply_quota(id, &q)
        }
        Ok(q)
    }

    pub(super) async fn tool(self: &Arc<Self>, call: Call) -> Result<Value> {
        match call {
            Call::Session { .. } => anyhow::bail!("Not a tool"),
            Call::Status {} => {
                let saved = self.snapshot().await?;
                let memory =
                    tokio::task::spawn_blocking(kurouter_core::memory::process_memory).await?;
                let gateway = self
                    .run
                    .lock()
                    .await
                    .gateway
                    .as_ref()
                    .filter(|g| !g.is_finished())
                    .map(|g| g.gateway.clone());
                let plugins = self.service.plugins().list();
                let channels = self.service.plugins().channels();
                let channel_bytes = channels
                    .iter()
                    .filter(|c| c.pid.is_some())
                    .map(|c| c.resident_bytes)
                    .sum::<Option<u64>>();
                let total_bytes = memory.bytes.zip(channel_bytes).map(|(m, c)| m + c);
                let (report, external) = tokio::join!(
                    self.comparison(gateway.as_deref(), &plugins, false),
                    self.system_tunnel()
                );
                let migration = report.map(|r| r.data());
                let run = self.run.lock().await;
                let active = run.gateway.as_ref().filter(|g| !g.is_finished());
                Ok(
                    json!({"running":active.is_some(),"retrying":run.desired&&active.is_none(),"port":active.map(|g|g.address.port()),
                "tailscale_listen":active.and_then(|g| self.service.tailscale_address(g.address.port())),
                "configured_port":saved.config.settings.port,"revision":saved.revision,"memory":memory,
                "active_revision":active.map(|_|run.revision),"stats":run.stats.as_ref().map(|s|s.snapshot()),
                "grant_sync":self.projection.lock().unwrap().clone(),"sync_cpa_keys":self.sync_keys.is_some(),"client_source_available":self.service.access.cpa_available(),
                "channels":channels,"channel_bytes":channel_bytes,"total_bytes":total_bytes,"plugins":plugins,"observation":self.observe,"cpa":migration,"system_tunnel":external}),
                )
            }
            Call::Usage { days, offset } => {
                let mut data = json!({"clients":self.service.access.clients(),"revoked_usage":self.service.access.revoked_usage()});
                if let Some(g) = self
                    .run
                    .lock()
                    .await
                    .gateway
                    .as_ref()
                    .filter(|g| !g.is_finished())
                {
                    data["supplier_usage"] =
                        g.gateway.stats.supplier_usage(&g.gateway.config.providers);
                }
                if let Some(days) = days {
                    let access = self.service.access.clone();
                    let offset = offset.unwrap_or(0);
                    let mut rows =
                        tokio::task::spawn_blocking(move || access.ledger(days, offset, 101))
                            .await??;
                    data["has_more"] = (rows.len() > 100).into();
                    rows.truncate(100);
                    data["daily"] = json!(rows);
                }
                Ok(data)
            }
            Call::Routes { offset } => {
                let saved = self.snapshot().await?;
                let run = self.run.lock().await;
                let current = run.gateway.as_ref().map(|g| &g.gateway);
                let health = current.map(|g| g.health()).unwrap_or_default();
                let config = current.map_or(&saved.config, |g| &g.config);
                let offset = offset.unwrap_or_default();
                let routes:Vec<_>=config.routes.iter().skip(offset).take(48).map(|r|{
                    let p=config.providers.iter().find(|p|p.id==r.provider_id);
                    json!({"route":r,"channel":run.providers.get(&r.provider_id),"protocols":p.map(|p|p.protocol_labels()),"provider_enabled":p.map(|p|p.enabled),
                    "account_id":p.and_then(|p|p.oauth_account.as_ref()),"health":health.iter().find(|h|h.route_id==r.id),
                    "editable":saved.config.routes.iter().any(|s|s.id==r.id)&&current.is_none_or(|_|saved.revision==run.revision)})
                }).collect();
                Ok(
                    json!({"revision":saved.revision,"active_revision":current.map(|_|run.revision),
                    "saved_suppliers":saved.config.providers.iter().filter(|p|p.oauth_account.is_none()).map(|p|json!({"id":p.id,"enabled":p.enabled,"protocols":p.protocols})).collect::<Vec<_>>(),
                    "total":config.routes.len(),"offset":offset,"routes":routes}),
                )
            }
            Call::RenewAccount { kind, id } => {
                ensure!(
                    !self.observe
                        || (self.follow
                            && (kind != "chatgpt" || self.accounts.managed_here(&id))),
                    "观察模式不允许主动轮换账号"
                );
                let (before, after) = match kind.as_str() {
                    "chatgpt" => self.accounts.renew_chatgpt(&id).await?,
                    _ => {
                        let plugins = self.service.plugins();
                        tokio::task::spawn_blocking(move || plugins.renew(&kind, &id)).await??
                    }
                };
                Ok(json!({"renewed":true,"saved":true,"previous_expiry":before,"expires_at":after}))
            }
            Call::PluginStatus { plugin, id } => {
                let plugins = self.service.plugins();
                let fields = tokio::task::spawn_blocking(move || {
                    plugins.act(&plugin, &id, kurouter_core::plugins::STATUS)?;
                    plugins
                        .list()
                        .into_iter()
                        .filter(|p| p.id == plugin)
                        .flat_map(|p| p.accounts)
                        .find(|a| a.id == id)
                        .map(|a| a.fields)
                        .context("账号已变更")
                })
                .await??;
                Ok(json!({"fields":fields}))
            }
            Call::Accounts {} => {
                let accounts:Vec<_>=self.accounts.list().await?.into_iter().map(|a|json!({"id":a.id,"kind":a.kind,"enabled":a.enabled,"managed_here":self.accounts.managed_here(&a.id),"following":self.accounts.following(&a.id),"ownership_blocked":self.accounts.ownership_blocked(&a.id),"needs_login":a.needs_login,"can_infer":a.can_infer,"upgrade":a.login_upgrade_required,"expires_at":a.expires_at})).collect();
                let plugins:Vec<_>=self.service.plugins().list().into_iter().map(|p|json!({"plugin":p.id,"accounts":p.accounts,"pending_save":p.pending_save})).collect();
                Ok(json!({"accounts":accounts,"plugins":plugins}))
            }
            Call::PluginAccount { plugin, id, action } => {
                let enabled = match action.as_str() {
                    "enable" => Some(true),
                    "disable" => Some(false),
                    "refresh" => None,
                    _ => bail!("未知操作"),
                };
                let service = self.service.clone();
                let pending = tokio::task::spawn_blocking(move || {
                    service.plugins().prepare(&plugin, Some(&id), None, None, enabled)
                })
                .await??;
                actions::publish_plugin(self.clone(), pending).await?;
                Ok(json!({"updated":true}))
            }
            Call::Recent { limit, offset, errors_only } => {
                let (limit, offset) = (limit.unwrap_or(10), offset.unwrap_or(0));
                ensure!((1..=32).contains(&limit), "limit 请填写 1 到 32");
                let access = self.service.access.clone();
                let failures = errors_only.unwrap_or(false);
                let saved =
                    tokio::task::spawn_blocking(move || access.recall(failures, offset, limit))
                        .await??;
                Ok(json!({"requests":saved.records,"has_more":saved.truncated,
                    "total":saved.total,"failed":saved.failed}))
            }
            Call::Quota { id } => {
                let q = self.quota(&id).await?;
                Ok(json!({"id":id,"metrics":q.metrics}))
            }
            Call::SetAccount { id, enabled } => {
                self.accounts.enable(&id, enabled).await?;
                Ok(json!({"id":id,"enabled":enabled}))
            }
            Call::SetRoute {
                id,
                revision,
                enabled,
                priority,
            } => {
                let mut fields = std::collections::BTreeMap::from([
                    ("revision".into(), revision.to_string()),
                    ("id".into(), id.clone()),
                    ("enabled".into(), if enabled { "yes" } else { "no" }.into()),
                ]);
                if let Some(p) = priority {
                    fields.insert("priority".into(), p.to_string());
                }
                self.edit("route-state".into(), fields).await?;
                Ok(json!({"id":id,"enabled":enabled,"revision":revision+1}))
            }
            Call::SetSupplier {
                id,
                revision,
                enabled,
            } => {
                self.edit(
                    "supplier-state".into(),
                    BTreeMap::from([
                        ("revision".into(), revision.to_string()),
                        ("id".into(), id.clone()),
                        ("enabled".into(), if enabled { "yes" } else { "no" }.into()),
                    ]),
                )
                .await?;
                Ok(json!({"id":id,"enabled":enabled,"revision":revision+1}))
            }
            Call::Gateway { action } => {
                let warnings = if action == "reload" {
                    self.reload(true).await?;
                    false
                } else {
                    self.switch(&action).await?
                };
                let run = self.run.lock().await;
                Ok(
                    json!({"running":run.gateway.as_ref().is_some_and(|g|!g.is_finished()),"wsl_warning":warnings,"revision":run.gateway.as_ref().map(|_|run.revision)}),
                )
            }
        }
    }
}

// Browser sessions never authorize this endpoint. A one-use proof authenticates
// exactly one bounded operation, without passing an admin key through MCP.
pub(super) async fn rpc(State(web): State<Arc<Web>>, headers: HeaderMap, body: Bytes) -> Response {
    let denied = || StatusCode::UNAUTHORIZED.into_response();
    let Some(raw) = headers
        .get("x-kurouter-proof")
        .and_then(|v| v.to_str().ok())
        .filter(|s| s.len() == 64 && s.is_ascii())
    else {
        return denied();
    };
    let mut proof = [0u8; 32];
    for (i, dst) in proof.iter_mut().enumerate() {
        let Ok(byte) = u8::from_str_radix(&raw[2 * i..2 * i + 2], 16) else {
            return denied();
        };
        *dst = byte;
    }
    if !web.service.access.verify_rpc(&body, &proof) {
        return denied();
    }
    let Ok(envelope) = serde_json::from_slice::<Envelope>(&body) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let now = unix_time();
    if now.abs_diff(envelope.time) > 30 {
        return denied();
    }
    {
        let mut used = web.proofs.lock().unwrap();
        used.retain(|_, expires| *expires >= now);
        if used.len() >= 4096 || used.insert(envelope.nonce, envelope.time + 30).is_some() {
            return denied();
        }
    }
    if let Call::Session { port } = envelope.call {
        return match Some(()).filter(|()| port == web.port).and_then(|()| web.browser.open_local()) {
            Some(cookie) => Json(json!({"cookie": cookie})).into_response(),
            None => denied(),
        };
    }
    match web.tool(envelope.call).await {
        Ok(result) => Json(result).into_response(),
        Err(e) => (StatusCode::CONFLICT, Json(json!({"error": e.to_string()}))).into_response(),
    }
}
