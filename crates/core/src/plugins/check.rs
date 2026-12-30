//! Use the normal registration, account and executor paths against a throwaway store.
use super::*;
use std::time::Duration;

const INPUT: &str = "ping";

#[derive(Clone)]
pub(super) struct Check {
    pub dir: PathBuf,
    /// Pass on everything the plug-in prints, for its author.
    pub trace: bool,
    /// A real account and the real network instead of the offline sample.
    pub online: bool,
    pub report: fn(&str),
    /// The owner agreed to use up the refresh token of the account.
    pub renew: Arc<AtomicBool>,
    /// Why a renewed grant could not be written down.
    pub lost: Arc<Mutex<Option<String>>>,
    /// Where a renewed grant goes. The old one may be worthless by then.
    pub save: Option<Save>,
    /// Threads which still pass on what a plug-in said.
    pub notes: Arc<Mutex<Vec<std::thread::JoinHandle<()>>>>,
}
pub type Save = Arc<dyn Fn(&Value) -> Result<()> + Send + Sync>;
pub(super) const RENEW: &str = "账号已过期。加 --refresh 续期后再检查，新授权会写回账号文件";
pub(super) fn note(text: &str) {
    println!("提示 {text}");
}
impl Check {
    /// A renewed grant is written down before anything else can fail.
    pub fn keep(&self, vault: &Vault) {
        if let (Some(save), Some(account)) = (&self.save, vault.accounts.first())
            && let Err(e) = save(&account.storage)
        {
            *self.lost.lock().unwrap() = Some(format!("新授权没有写回账号文件：{e:#}"));
        }
    }
    pub fn wait(&self) -> u64 {
        if self.online { 90 } else { 8 }
    }
}
/// What `plugin check` was asked for.
#[derive(Clone, Default)]
pub struct CheckOptions {
    pub model: Option<String>,
    pub account: Option<Value>,
    /// Renew the account once. Without it a check never does.
    pub refresh: bool,
    /// Sign in first, at this site if the plug-in has several.
    pub login: bool,
    pub site: Option<String>,
    /// A button to press.
    pub action: Option<String>,
    pub save: Option<Save>,
    pub trace: bool,
    /// Use the network without an account.
    pub online: bool,
}

// Only the reserved example endpoint exists during offline checks. Keep the HTTP
// operation registry, request builder, stream reader and cancellation path live.
pub(super) fn offline_response(
    request: reqwest::Request,
    stream: bool,
) -> Option<reqwest::Response> {
    if request.method() != reqwest::Method::POST
        || request.url().as_str() != "https://echo.invalid/v1/chat/completions"
        || !request.headers().contains_key("authorization")
    {
        return None;
    }
    let data: Value = serde_json::from_slice(request.body()?.as_bytes()?).ok()?;
    if data["messages"][0]["content"] != INPUT || data["stream"] != stream {
        return None;
    }
    let body = if stream {
        format!(
            "data: {}\n\ndata: [DONE]\n\n",
            json!({"choices":[{"index":0,"delta":{"content":INPUT},"finish_reason":"stop"}]})
        )
    } else {
        json!({"choices":[{"index":0,"message":{"role":"assistant","content":INPUT},"finish_reason":"stop"}]}).to_string()
    };
    Some(Response::new(reqwest::Body::from(body)).into())
}

impl ChannelSpec {
    pub async fn check(
        &self,
        dir: PathBuf,
        options: CheckOptions,
        report: fn(&str),
    ) -> Result<()> {
        let notes = Arc::<Mutex<Vec<_>>>::default();
        let result = self.examine(dir, options, report, notes.clone()).await;
        // The reason may still be on its way while the process ends.
        let until = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < until && notes.lock().unwrap().iter().any(|t| !t.is_finished()) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        result
    }
    async fn examine(
        &self,
        dir: PathBuf,
        options: CheckOptions,
        report: fn(&str),
        notes: Arc<Mutex<Vec<std::thread::JoinHandle<()>>>>,
    ) -> Result<()> {
        let check = Check {
            dir,
            trace: options.trace,
            online: options.online || options.account.is_some() || options.login,
            report,
            save: options.save.clone(),
            renew: Arc::new(options.refresh.into()),
            lost: Arc::default(),
            notes,
        };
        let wait = check.wait();
        let model = options.model.as_deref();
        if !self.kind.is_plugin() {
            ensure!(model.is_none() && !check.online, "--call、--account、--login 和 --online 仅适用于 native 和 process 插件");
            let mut catalog = Plugins(Default::default(), Default::default());
            catalog.1.root = Some(check.dir.clone());
            catalog.1.specs.insert(self.id.clone(), self.clone());
            catalog.apply_packages(&mut AppConfig::fresh()?)?;
            if let Some(path) = &self.path {
                let mut adapter = adapter::Adapter::new(path, &self.id, &self.config)?;
                adapter.check = Some(check);
                let req = message("check", false, Protocol::Openai)?;
                Arc::new(adapter)
                    .adapt(
                        &req,
                        crate::endpoint::Operation::Inference,
                        "check",
                        None,
                        "check",
                        None,
                        MAX_RPC,
                    )
                    .await
                    .map_err(|_| {
                        anyhow::anyhow!("adapt 失败，请检查适配程序 v1 帧和 payload 对象")
                    })?;
                report("adapt 请求转换");
            } else {
                report("直接转发配置");
            }
            return Ok(());
        }
        let spec = self.clone();
        let call = model.is_some();
        let wanted = options.clone();
        let plugins = tokio::task::spawn_blocking(move || -> Result<_> {
            let store = Arc::new(Store::open(&check.dir)?);
            let plugins = Plugins::load_with(
                store,
                vec![spec.path.clone().context("缺少 path")?],
                false,
                false,
                Some(&spec),
                true,
                Some(check),
            )?;
            let plugin = &plugins.0[&spec.id];
            let online = wanted.login || wanted.account.is_some();
            ensure!(wanted.action.is_none() || online, "--action 要和 --account 或 --login 一起用");
            ensure!(!wanted.online || !plugin.needs_auth, "这个插件要有账号才能联网检查，请用 --account 或 --login");
            ensure!(
                plugin.needs_auth || (wanted.account.is_none() && !wanted.login),
                "这个插件不需要账号，请去掉 --account 和 --login"
            );
            let given = if wanted.login { Some(sign_in(&plugins, plugin, &wanted)?) } else { wanted.account.clone() };
            if let Some(grant) = given.as_ref().filter(|_| !wanted.login) {
                for entry in plugin.features.form.iter().filter(|e| grant[&e.id].is_null()) {
                    note(&format!("fields 里的 {} 在账号文件里没有，网页上添加的账号会带着它", entry.id));
                }
            }
            // Models which only exist per account cannot be asked for offline.
            if given.is_some() || (plugin.needs_auth && (call || plugin.declares_static_models())) {
                let mut account = Credential::import(
                    given.unwrap_or_else(|| json!({"type":spec.id,"sub":"plugin-check","access_token":"offline-check"})),
                    vec![],
                    Default::default(),
                    false,
                )?;
                let name = account.name.clone();
                if online {
                    // Disabled means that only its identity is read, an expired grant can do no more.
                    account.disabled = true;
                    plugin.discover(&mut account, None).context("auth.parse 未通过")?;
                    account.disabled = false;
                }
                if wanted.refresh {
                    let mut generation = account.generation;
                    plugin.native.callbacks.auth.write().unwrap().add(account.clone())?;
                    let before = account.storage.clone();
                    // Better to learn now than with the only copy of a new token in hand.
                    if let Some(save) = &wanted.save {
                        save(&before).context("账号文件写不了，没有续期")?;
                    }
                    plugin.rotate_and_save(&mut account, &mut generation).context("auth.refresh 未通过")?;
                    let check = plugin.native.callbacks.check.as_ref();
                    if let Some(why) = check.and_then(|c| c.lost.lock().unwrap().take()) {
                        anyhow::bail!(why);
                    }
                    ensure!(account.storage != before, "auth.refresh 没有返回新的 StorageJSON，账号文件里仍是旧授权");
                    report("续期，新授权已写回账号文件");
                }
                ensure!(!online || wanted.refresh || !(account.expired() || account.due()), "{RENEW}");
                plugin.discover(&mut account, None).with_context(|| if online {
                    "用这个账号取不到模型"
                } else {
                    "离线样例账号不能用。请让 auth.parse 和 model.for_auth 支持它，或用 --account 账号.json 真实调用"
                })?;
                ensure!(
                    !account.disabled && !account.models.is_empty(),
                    "账号没有可用模型"
                );
                {
                    let mut auth = plugin.native.callbacks.auth.write().unwrap();
                    auth.accounts.clear();
                    auth.add(account)?;
                }
                report(if online { "账号解析与模型发现" } else { "离线账号解析与模型发现" });
                let mut steps = Vec::new();
                if online && plugin.features.status {
                    steps.push((STATUS, "账号状态".to_owned(), "account.status 未通过"));
                }
                if let Some(id) = &wanted.action {
                    let action = plugin.features.actions.iter().find(|a| a.id == *id);
                    let label = &action.with_context(|| format!("actions 里没有 {id}"))?.label;
                    steps.push((id, format!("按钮 {label}"), "account.action 未通过"));
                }
                for (action, label, problem) in steps {
                    plugin.act(&name, action).context(problem)?;
                    let auth = plugin.native.callbacks.auth.read().unwrap();
                    for f in plugin.fields(&auth.accounts[0], &auth.accounts) {
                        report(&format!("{label} {} {} {}", f.label, f.value, f.unit));
                    }
                }
            }
            if plugin.needs_auth {
                let mut left = Vec::new();
                if !online {
                    left.push("真实账号（--account 账号.json）".to_owned());
                }
                if plugin.features.login && !wanted.login {
                    left.push("网页登录（--login --account 新文件.json）".into());
                }
                if online && !wanted.refresh && plugin.native.callbacks.auth.read().unwrap().accounts[0].renewable() {
                    left.push("续期（--refresh）".into());
                }
                for a in plugin.features.actions.iter().filter(|a| wanted.action.as_ref() != Some(&a.id)) {
                    left.push(format!("按钮 {}（--action {}）", a.label, a.id));
                }
                if !call {
                    left.push("对话（--call 模型名）".into());
                }
                if !left.is_empty() {
                    note(&format!("还没检查 {}", left.join("、")));
                }
            }
            Ok(plugins)
        })
        .await
        .context("插件检查线程中断")??;
        let models = &plugins.list()[0].models;
        if models.is_empty() && !call && plugins.0[&self.id].needs_auth {
            report("模型由账号决定，登录后才能取到");
            return Ok(());
        }
        ensure!(!models.is_empty(), "模型列表为空，请返回至少一个模型 ID");
        report(&format!(
            "模型列表（{} 个） {}",
            models.len(),
            models.join(", ")
        ));
        if let Some(model) = model {
            let mut config = AppConfig::fresh()?;
            plugins.attach(&mut config, None)?;
            let route = config
                .routes
                .iter()
                .find(|r| r.public_model == model)
                .context("--call 请使用上面列出的模型名")?;
            let provider = config
                .providers
                .iter()
                .find(|p| p.id == route.provider_id)
                .context("未找到测试模型的来源")?;
            for stream in [false, true] {
                let step = if stream {
                    "流式 executor.execute_stream"
                } else {
                    "非流式 executor.execute"
                };
                let req = message(&route.upstream_model, stream, provider.protocol)?;
                let echo = tokio::time::timeout(
                    Duration::from_secs(wait + 1),
                    check_call(&plugins, provider, &req, wait),
                )
                .await
                .with_context(|| format!("{step} 超时，请检查回调和 host.stream.close"))?
                .with_context(|| format!("{step} 未通过"))?;
                if echo {
                    report(&format!("{step} 回显 ping"));
                } else {
                    report(step);
                }
            }
        }
        Ok(())
    }
}

/// Runs the sign-in of the plug-in, as the manager would do it.
fn sign_in(plugins: &Plugins, plugin: &Plugin, wanted: &CheckOptions) -> Result<Value> {
    let save = wanted.save.as_ref().context("--login 要和 --account 新文件.json 一起用，登录得到的账号存到那里")?;
    let sites = &plugin.features.sites;
    let site = match &wanted.site {
        _ if sites.is_empty() => plugin.id.clone(),
        Some(key) => sites.iter().find(|s| s.key == *key).map(|s| s.id.clone()).with_context(|| format!("没有 {key} 这个站点"))?,
        None => anyhow::bail!("请用 --site 选择站点 {}", sites.iter().map(|s| s.key.as_str()).collect::<Vec<_>>().join("、")),
    };
    let login = plugins.login(&plugin.id, site, None).context("login 未通过")?;
    println!("请在浏览器打开并登录\n{}", login.url());
    while login.valid() {
        if let Some(done) = plugins.poll_login(&login).context("finish 未通过")? {
            let grant = done.data.accounts.last().context("登录没有返回账号")?.storage.clone();
            save(&grant)?;
            (plugin.native.callbacks.check.as_ref().unwrap().report)("网页登录，账号已保存");
            return Ok(grant);
        }
        std::thread::sleep(Duration::from_secs(2));
    }
    anyhow::bail!("五分钟内没有完成登录")
}

fn message(model: &str, stream: bool, protocol: Protocol) -> Result<Request> {
    let mut payload = match protocol {
        Protocol::Responses => json!({"input":INPUT}),
        Protocol::Gemini => json!({"contents":[{"role":"user","parts":[{"text":INPUT}]}]}),
        _ => json!({"messages":[{"role":"user","content":INPUT}],"max_tokens":32}),
    };
    payload["model"] = model.into();
    payload["stream"] = stream.into();
    Request::parse(protocol, payload).map_err(|_| anyhow::anyhow!("模型名不适用于该协议"))
}

async fn check_call(plugins: &Plugins, provider: &Provider, req: &Request, wait: u64) -> Result<bool> {
    let mut response = plugins
        .execute(provider, req, &req.payload, None, Default::default())
        .await?;
    ensure!(
        response.status().is_success(),
        "返回 {}，原因见上面的提示，或加 --trace",
        response.status().as_u16()
    );
    const LIMIT: usize = 16 * 1024 * 1024;
    if req.stream {
        let wait = Duration::from_secs(wait + 1);
        let mut reader = crate::sse::Reader::new(
            response,
            req.protocol,
            tokio::time::Instant::now() + wait,
            wait,
            tokio_util::sync::CancellationToken::new(),
        );
        let mut size = 0;
        let mut done = false;
        let mut text = String::new();
        while let Some(event) = reader
            .next()
            .await
            .map_err(|_| anyhow::anyhow!("请检查 SSE 格式和结束标记"))?
        {
            size += event.raw.len();
            ensure!(size <= LIMIT, "检查响应超过 16 MiB");
            if let Some(status) = event.error_status {
                let reason = event.value.as_ref().and_then(|v| v["error"]["reason"].as_str());
                anyhow::bail!("返回 {status}，{}", reason.unwrap_or("原因见上面的提示，或加 --trace"));
            }
            ensure!(!done, "结束标记后仍有流式事件");
            done = event.terminal;
            if let Some(v) = event.value
                && let Some(s) = v["choices"][0]["delta"]["content"].as_str()
            {
                text.push_str(s);
            }
        }
        ensure!(reader.produced && done, "流式响应缺少有效事件或结束标记");
        return Ok(text == INPUT);
    }
    let mut data = Vec::new();
    while let Some(chunk) = response.chunk().await.context("读取插件响应失败")? {
        ensure!(data.len() + chunk.len() <= LIMIT, "检查响应超过 16 MiB");
        data.extend_from_slice(&chunk);
    }
    let v: Value =
        serde_json::from_slice(&data).map_err(|_| anyhow::anyhow!("响应不是有效 JSON"))?;
    let valid = match req.protocol {
        Protocol::Openai => v["choices"][0]["message"].is_object(),
        Protocol::Claude => v["type"] == "message" && v["content"].is_array(),
        Protocol::Responses => v["object"] == "response" && crate::sse::response_finished(&v),
        Protocol::Gemini => v["candidates"].is_array() || v["response"]["candidates"].is_array(),
    };
    ensure!(
        valid && v["error"].is_null(),
        "请按所声明的协议返回完整响应"
    );
    let told = [v.pointer("/choices/0/message/content"), v.pointer("/output/0/content/0/text"), v.pointer("/content/0/text")];
    Ok(told.into_iter().flatten().any(|text| text == INPUT))
}
