use super::{
    rules::{from, valid_name},
    *,
};
use anyhow::bail;
use ring::digest::{SHA256, digest};
use std::io::Read;

pub(super) fn read(path: &Path, cap: usize) -> Result<Vec<u8>> {
    let meta = path
        .symlink_metadata()
        .ok()
        .context("无法访问 CPA 源文件")?;
    ensure!(
        meta.is_file() && meta.len() <= cap as u64,
        "只支持容量限制内的常规文件，不能使用符号链接"
    );
    let mut buf = Vec::new();
    std::fs::File::open(path)
        .context("无法打开 CPA 源文件")?
        .take((cap + 1) as u64)
        .read_to_end(&mut buf)
        .context("无法读取 CPA 源文件")?;
    ensure!(buf.len() <= cap, "CPA 源文件过大");
    Ok(buf)
}

pub(super) fn config(path: &Path) -> Result<Value> {
    let raw = read(path, 2 * 1024 * 1024)?;
    let cfg: Value = serde_yaml::from_slice(&raw)
        .map_err(|_| anyhow::anyhow!("配置 YAML 无效，请检查格式和重复字段"))?;
    ensure!(
        cfg.is_object()
            && [
                "access",
                "api-keys",
                "oauth",
                "auth-dir",
                "openai-compatibility",
                "codex-api-key",
                "claude-api-key",
                "plugins"
            ]
            .iter()
            .any(|k| cfg.get(k).is_some()),
        "未识别为 CPA 配置"
    );
    Ok(cfg)
}

pub(super) fn clients(cfg: &Value, required: bool) -> Result<BTreeSet<Vec<u8>>> {
    Ok(client_values(cfg, required)?.into_keys().collect())
}

// Reuse the exact mirror parser for a single explicitly requested client.
// Values borrow the parsed document and never enter the mirror or its cache.
pub(super) fn client_values(cfg: &Value, required: bool) -> Result<BTreeMap<Vec<u8>, &str>> {
    let values = cfg["access"]
        .get("api-keys")
        .or_else(|| cfg.get("api-keys").filter(|v| v.is_array()));
    if values.is_none() && !required {
        return Ok(Default::default());
    }
    let values = values
        .and_then(Value::as_array)
        .filter(|v| v.len() <= 128)
        .context("需要明确的 CPA 客户端列表，最多 128 个")?;
    let mut keys = BTreeMap::new();
    for item in values {
        let key = item
            .as_str()
            .map(str::trim)
            .filter(|s| {
                !s.is_empty()
                    && s.len() <= 8192
                    && !s.chars().any(char::is_control)
                    && !s.starts_with("env:")
            })
            .context("CPA 客户端密钥格式错误")?;
        keys.insert(digest(&SHA256, key.as_bytes()).as_ref().to_vec(), key);
    }
    Ok(keys)
}

fn auth_dir(cfg: &Value, options: &Options) -> Result<Option<PathBuf>> {
    let root = options.path.parent().context("配置路径缺少父目录")?;
    let value = options.auth_dir.clone().or_else(|| {
        cfg["oauth"]
            .get("auth-dir")
            .unwrap_or(&cfg["auth-dir"])
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
    });
    let path = match value {
        Some(path) if path.starts_with("~") => {
            PathBuf::from(std::env::var_os("HOME").context("无法展开 CPA 授权目录")?)
                .join(path.strip_prefix("~")?)
        }
        Some(path) if options.auth_dir.is_none() && !path.is_absolute() => root.join(path),
        Some(path) => path,
        None => {
            let path = root.join("auths");
            if !path.is_dir() {
                return Ok(None);
            }
            path
        }
    };
    ensure!(
        path.symlink_metadata().is_ok_and(|m| m.is_dir()),
        "授权目录不可读或是符号链接，使用 --auth-dir 指定真实目录"
    );
    Ok(Some(path))
}

pub(super) fn credentials(cfg: &Value, options: &Options) -> Result<Vec<(String, Raw)>> {
    let Some(root) = auth_dir(cfg, options)? else {
        return Ok(vec![]);
    };
    let mut list = Vec::new();
    for item in std::fs::read_dir(&root).context("无法读取 CPA 授权目录")? {
        let path = item?.path();
        if !path
            .extension()
            .is_some_and(|x| x.eq_ignore_ascii_case("json"))
        {
            continue;
        }
        ensure!(list.len() < 128, "CPA 授权文件超过 128 个");
        list.push(path);
    }
    list.sort();
    let mut out = Vec::new();
    for (i, path) in list.into_iter().enumerate() {
        let raw = read(&path, 128 * 1024)?;
        let item: Value = serde_json::from_slice(&raw)
            .map_err(|_| anyhow::anyhow!("第 {} 个 CPA 授权文件不是有效 JSON", i + 1))?;
        let kind = item["type"]
            .as_str()
            .filter(|s| valid_id(s))
            .with_context(|| format!("第 {} 个授权文件缺少可识别的类型", i + 1))?
            .to_ascii_lowercase();
        // The private marker identifies the source file across OAuth rotations.
        // It is never used as a public identifier or provider label.
        let marker = digest(&SHA256, path.file_name().unwrap().as_encoded_bytes());
        out.push((
            kind,
            Raw {
                marker: marker.as_ref().to_vec(),
                data: item,
            },
        ));
    }
    Ok(out)
}

pub(super) fn valid_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 96
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

fn protocol(kind: &str) -> Option<(Protocol, &'static str)> {
    match kind {
        "claude" => Some((Protocol::Claude, "https://api.anthropic.com/v1")),
        "openai-compatibility" => Some((Protocol::Openai, "")),
        "codex" => Some((Protocol::Responses, crate::oauth::CHATGPT_BASE)),
        "xai" => Some((Protocol::Openai, "https://api.x.ai/v1")),
        _ => None,
    }
}

pub(super) fn api(
    config: &Value,
    ctx: &ContextData,
    summary: &mut Report,
) -> Result<Vec<Supplier>> {
    let mut out = Vec::new();
    let legacy = [
        ("openai-compatibility", "openai-compatibility"),
        ("claude-api-key", "claude"),
        ("codex-api-key", "codex"),
        ("gemini-api-key", "gemini"),
        ("vertex-api-key", "vertex"),
    ];
    let mut groups: Vec<(&str, &Value)> = legacy
        .iter()
        .filter_map(|(name, k)| config.get(*name).map(|v| (*k, v)))
        .collect();
    if let Some(apis) = config["api-keys"].as_object() {
        groups.extend(apis.iter().map(|(k, v)| (k.as_str(), v)));
    }
    for (kind, values) in groups {
        if values.is_null() {
            continue;
        }
        let Some((proto, base)) = protocol(kind) else {
            if !values.as_array().is_some_and(Vec::is_empty) {
                summary.skip("存在暂不支持的 API 上游类型")
            };
            continue;
        };
        for group in values.as_array().context("API 供应商需要使用列表")? {
            let entries = from(group, "api-key-entries", "keys");
            let keys = if entries.is_null() {
                std::slice::from_ref(group)
            } else {
                entries
                    .as_array()
                    .context("上游密钥需要使用列表")?
                    .as_slice()
            };
            if keys.is_empty() {
                summary.skip("缺少上游密钥");
                continue;
            }
            for entry in keys {
                ensure!(out.len() < 128, "CPA 供应商超过 128 个");
                // CPA group endpoints cannot be overridden by a key entry.
                // Never use an unexpected nested URL as the credential's destination.
                if !entries.is_null()
                    && entry
                        .get("base-url")
                        .is_some_and(|url| !url.is_null() && url != &group["base-url"])
                {
                    summary.skip("单个密钥的 base-url 与供应商组冲突，已跳过该项");
                    continue;
                }
                let mut merged = group.clone();
                for (field, v) in entry.as_object().context("上游密钥项目格式错误")? {
                    if !v.is_null() {
                        merged
                            .as_object_mut()
                            .context("供应商格式错误")?
                            .insert(field.clone(), v.clone());
                    }
                }
                let key = merged["api-key"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && !s.starts_with("env:"))
                    .context("供应商需要直接配置的上游密钥")?;
                let name = group["name"]
                    .as_str()
                    .filter(|s| valid_name(s))
                    .unwrap_or(kind);
                let mut url = group["base-url"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(base)
                    .trim_end_matches('/')
                    .to_owned();
                ensure!(!url.is_empty(), "OpenAI 兼容供应商缺少 base-url");
                if proto == Protocol::Claude
                    && reqwest::Url::parse(&url).is_ok_and(|u| u.path() == "/")
                {
                    url.push_str("/v1")
                }
                if merged["headers"]
                    .as_object()
                    .is_some_and(|map| !map.is_empty())
                    || !compatible_proxy(&merged, ctx)
                {
                    summary.skip("供应商有独立代理或额外请求头，已跳过以免请求发错");
                    continue;
                }
                if merged["weight"].as_f64().is_some_and(|n| n != 1.0) {
                    summary.warn("供应商权重暂按同优先级轮询处理")
                }
                let mut rules = Rules::new(config, "", &merged)?;
                let mut models = BTreeSet::new();
                let mut aliases = Vec::new();
                let mut images = BTreeSet::new();
                for item in merged["models"].as_array().into_iter().flatten() {
                    let id = item
                        .as_str()
                        .or_else(|| item["name"].as_str())
                        .filter(|s| valid_name(s))
                        .context("供应商存在无效的模型名")?;
                    ensure!(models.len() < 1024, "供应商模型过多");
                    models.insert(id.to_owned());
                    if item["image"] == true {
                        images.insert(id.to_owned());
                    }
                    let alias = item
                        .get("alias")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(id);
                    ensure!(valid_name(alias), "供应商存在无效别名");
                    aliases.push(rules::Alias {
                        name: id.into(),
                        alias: alias.into(),
                        fork: false,
                    });
                }
                rules.aliases = aliases;
                let routes = rules.expand(models)?;
                if routes.is_empty() {
                    summary.warn("部分供应商没有声明可用模型，需要另行添加路由")
                }
                let provider = Provider {
                    id: random_id(8)?,
                    name: name.to_owned(),
                    protocol: proto,
                    protocols: vec![proto],
                    base_url: url,
                    api_key: key.into(),
                    enabled: group["disabled"] != true && entry["disabled"] != true,
                    bearer_auth: proto != Protocol::Claude,
                    oauth_account: None,
                };
                if out.iter().any(|s: &Supplier| {
                    s.provider.name == provider.name
                        && same_supplier(&s.provider, &provider)
                        && s.provider.enabled != provider.enabled
                }) {
                    summary.skip("同名供应商的同一密钥启停状态冲突，请拆成不同名称的组");
                    continue;
                }
                out.push(Supplier {
                    provider,
                    routes,
                    images,
                    priority: rules.order(),
                });
            }
        }
    }
    Ok(out)
}
pub(super) fn compatible_proxy(entry: &Value, ctx: &ContextData) -> bool {
    from(entry, "proxy-url", "proxy_url")
        .as_str()
        .is_none_or(|p| p.is_empty() || p == ctx.proxy)
}
pub(super) fn metadata(cfg: &Value) -> Result<ContextData> {
    let mut ctx = ContextData::default();
    let known = crate::plugins::local::kinds();
    for kind in ["codex", "antigravity"].into_iter().chain(known.iter().copied()) {
        if let Ok(rules) = Rules::new(cfg, kind, &Value::Null) {
            if !rules.excluded.is_empty() {
                ctx.excluded.insert(kind.into(), rules.excluded);
            }
            if !rules.aliases.is_empty() {
                ctx.aliases.insert(kind.into(), rules.aliases);
            }
        }
    }
    if let Some(url) = cfg["requests"]
        .get("proxy-url")
        .unwrap_or(&cfg["proxy-url"])
        .as_str()
        .filter(|s| !s.is_empty())
    {
        let parsed = reqwest::Url::parse(url).ok().context("CPA 代理地址无效")?;
        if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
            bail!("仅支持 HTTP 或 HTTPS 代理")
        }
        ctx.proxy = url.into();
    }
    if cfg["plugins"]["enabled"] == true {
        for (id, plugin) in cfg["plugins"]["configs"].as_object().into_iter().flatten() {
            if plugin["enabled"] != true {
                continue;
            }
            ensure!(
                valid_id(id) && ctx.plugins.len() < 16,
                "插件名称无效或已超过 16 个"
            );
            let mut data = plugin.clone();
            if let Some(map) = data.as_object_mut() {
                map.remove("store");
            }
            ctx.plugins.insert(id.clone(), data);
        }
    }
    ctx.force = cfg["routing"]["force-model-prefix"]
        .as_bool()
        .unwrap_or(false);
    Ok(ctx)
}

// Only import an explicitly selected public Codex model list. Never synthesize
// system instructions or borrow a different model's capabilities.
pub(super) fn codex_catalog(path: &Path) -> Result<Vec<Value>> {
    let mut src: Value = serde_json::from_slice(&read(path, 16 * 1024 * 1024)?)
        .ok()
        .context("Codex 目录必须是 /v1/models?client_version=… 的 JSON")?;
    let rows = src["models"]
        .as_array_mut()
        .filter(|r| r.len() <= 1024)
        .context("Codex 模型目录需要 models 数组，最多 1024 条")?;
    let mut seen = BTreeSet::new();
    for row in rows.iter_mut() {
        let slug = row["slug"]
            .as_str()
            .filter(|s| valid_name(s))
            .context("无效的 Codex 模型名称")?;
        ensure!(seen.insert(slug.to_owned()), "Codex 目录含有重复模型");
        ensure!(
            row["display_name"].is_string()
                && row["supported_reasoning_levels"].is_array()
                && row["shell_type"].is_string()
                && row["visibility"].is_string()
                && row["supported_in_api"].is_boolean()
                && row["priority"].is_i64()
                && row["support_verbosity"].is_boolean()
                && row["truncation_policy"].is_object()
                && row["experimental_supported_tools"].is_array()
                && (row["base_instructions"].is_string()
                    || row["model_messages"]["instructions_template"].is_string()),
            "Codex 模型元数据不完整，请使用可信来源的完整客户端目录"
        );
        // Do not forward arbitrary extensions from an unrelated export.
        row.as_object_mut().unwrap().retain(|k, _| {
            matches!(
                k.as_str(),
                "slug"
                    | "display_name"
                    | "description"
                    | "base_instructions"
                    | "model_messages"
                    | "default_reasoning_level"
                    | "supported_reasoning_levels"
                    | "priority"
                    | "visibility"
                    | "supported_in_api"
                    | "availability_nux"
                    | "upgrade"
                    | "shell_type"
                    | "truncation_policy"
                    | "support_verbosity"
                    | "default_verbosity"
                    | "supports_reasoning_summaries"
                    | "supports_reasoning_summary_parameter"
                    | "default_reasoning_summary"
                    | "supports_parallel_tool_calls"
                    | "supports_image_detail_original"
                    | "experimental_supported_tools"
                    | "context_window"
                    | "max_context_window"
                    | "max_tokens"
                    | "multi_agent_version"
                    | "multi_agent_reasoning_effort"
                    | "guardian"
                    | "auto_review_model_override"
                    | "multi_agent_tools_in_code_mode"
                    | "code_mode_all_tools_schema"
                    | "node_repl_auto_review_required"
                    | "node_repl_disabled"
                    | "requires_sandboxed_review"
                    | "allow_only_chatgpt_workspace_executor"
                    | "allow_only_codex_cloud_agent_orchestrator"
                    | "available_access_programs"
                    | "tool_mode"
                    | "supports_experimental_context"
                    | "deferred_message_user_tools"
                    | "web_search_provider"
                    | "comp_hash"
                    | "use_responses_lite"
                    | "effective_context_window_percent"
                    | "auto_compact_token_limit"
                    | "input_modalities"
                    | "minimal_client_version"
                    | "apply_patch_tool_type"
                    | "additional_speed_tiers"
                    | "service_tiers"
                    | "default_service_tier"
                    | "supports_search_tool"
                    | "web_search_tool_type"
                    | "supports_reasoning_effort_updates"
                    | "available_in_plans"
                    | "model_specialty"
                    | "include_skills_usage_instructions"
                    | "include_plugin_usage_instructions"
                    | "include_apps_usage_instructions"
            )
        });
        // The gateway accepts ordinary HTTP Responses. Do not ask clients
        // to use a transport that is unavailable on this listener.
        row["prefer_websockets"] = false.into();
        if let Some(lite) = row.get_mut("use_responses_lite") {
            *lite = false.into();
        }
    }
    Ok(std::mem::take(rows))
}
