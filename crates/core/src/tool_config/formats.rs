use super::{ClaudeModels, ToolCurrent, ToolKind, ToolProfile};
use anyhow::{Context, Result, ensure};
use jsonc_parser::{
    ParseOptions,
    cst::{CstInputValue, CstObject, CstRootNode},
};
use std::{collections::BTreeSet, path::Path};
use toml_edit::{DocumentMut, Item, Table, value};

pub(super) fn edit(
    kind: ToolKind,
    _path: &Path,
    source: &str,
    profile: &ToolProfile,
) -> Result<String> {
    let (bom, source) = if let Some(text) = source.strip_prefix('\u{feff}') {
        ("\u{feff}", text)
    } else {
        ("", source)
    };
    let output = match kind {
        ToolKind::Codex => codex(source, profile)?,
        _ => {
            if !source.trim().is_empty() {
                serde_json::from_str::<serde_json::Value>(source)
                    .map_err(|_| anyhow::anyhow!("原有 JSON 配置格式不正确，未修改"))?;
            }
            let root = CstRootNode::parse(source, &ParseOptions::default())
                .map_err(|_| anyhow::anyhow!("原有 JSON/JSONC 配置格式不正确，未修改"))?;
            let obj = root
                .object_value_or_create()
                .context("配置根节点必须是对象")?;
            unique(&obj)?;
            match kind {
                ToolKind::Claude => claude(&obj, profile)?,
                ToolKind::Codex => unreachable!(),
            }
            root.to_string()
        }
    };
    Ok(format!("{bom}{output}"))
}

fn unique(object: &CstObject) -> Result<()> {
    let mut names = BTreeSet::new();
    for prop in object.properties() {
        let name = prop
            .name()
            .and_then(|n| n.as_string_lit())
            .context("配置属性名不正确")?
            .decoded_value()
            .map_err(|_| anyhow::anyhow!("配置属性名不正确"))?;
        ensure!(names.insert(name), "配置存在重复字段，未修改");
    }
    Ok(())
}

fn object(parent: &CstObject, key: &str) -> Result<CstObject> {
    let object = parent
        .object_value_or_create(key)
        .with_context(|| format!("配置字段 {key} 必须是对象"))?;
    unique(&object)?;
    Ok(object)
}

fn set(object: &CstObject, key: &str, text: &str) {
    let value = CstInputValue::String(text.into());
    if let Some(property) = object.get(key) {
        property.set_value(value);
    } else {
        object.append(key, value);
    }
}

fn claude(root: &CstObject, profile: &ToolProfile) -> Result<()> {
    let env = object(root, "env")?;
    set(&env, "ANTHROPIC_BASE_URL", &profile.base_url);
    set(
        &env,
        "ANTHROPIC_API_KEY",
        if profile.bearer_auth {
            ""
        } else {
            &profile.key
        },
    );
    set(
        &env,
        "ANTHROPIC_AUTH_TOKEN",
        if profile.bearer_auth {
            &profile.key
        } else {
            ""
        },
    );
    set(&env, "ANTHROPIC_MODEL", &profile.model);
    set(root, "model", &profile.model);
    for key in [
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_VERTEX",
        "CLAUDE_CODE_USE_FOUNDRY",
    ] {
        set(&env, key, "0");
    }
    for (key, model) in [
        (
            "ANTHROPIC_DEFAULT_SONNET_MODEL",
            &profile.claude_models.sonnet,
        ),
        ("ANTHROPIC_DEFAULT_OPUS_MODEL", &profile.claude_models.opus),
        (
            "ANTHROPIC_DEFAULT_HAIKU_MODEL",
            &profile.claude_models.haiku,
        ),
        (
            "CLAUDE_CODE_SUBAGENT_MODEL",
            &profile.claude_models.subagent,
        ),
    ] {
        if !model.is_empty() {
            set(&env, key, model);
        } else if profile.claude_subtasks {
            set(&env, key, &profile.model);
        }
    }
    Ok(())
}

fn codex(source: &str, profile: &ToolProfile) -> Result<String> {
    let mut doc: DocumentMut = source
        .parse()
        .map_err(|_| anyhow::anyhow!("原有 Codex TOML 格式不正确，未修改"))?;
    ensure!(
        doc.get("profile").is_none(),
        "Codex 当前启用了 profile；此切换只管理默认配置，请先退出 profile"
    );
    put(doc.as_table_mut(), "model", value(&profile.model));
    put(doc.as_table_mut(), "model_provider", value("kurouter"));
    let providers = table(doc.as_table_mut(), "model_providers")?;
    let provider = table(providers, "kurouter")?;
    for name in ["auth", "env_key", "env_key_instructions"] {
        provider.remove(name);
    }
    for name in ["http_headers", "env_http_headers"] {
        if let Some(headers) = provider.get_mut(name) {
            let headers = headers
                .as_table_like_mut()
                .context("Codex 认证请求头配置格式不正确")?;
            let keys: Vec<_> = headers
                .iter()
                .filter(|(key, _)| key.eq_ignore_ascii_case("authorization"))
                .map(|(key, _)| key.to_owned())
                .collect();
            for key in keys {
                headers.remove(&key);
            }
        }
    }
    put(provider, "name", value("Kurouter"));
    put(provider, "base_url", value(&profile.base_url));
    put(provider, "wire_api", value("responses"));
    put(provider, "requires_openai_auth", value(false));
    put(provider, "experimental_bearer_token", value(&profile.key));
    put(provider, "supports_websockets", value(false));
    Ok(doc.to_string())
}

fn table<'a>(parent: &'a mut Table, key: &str) -> Result<&'a mut Table> {
    parent
        .entry(key)
        .or_insert(Item::Table(Table::new()))
        .as_table_mut()
        .with_context(|| format!("Codex 字段 {key} 必须使用 TOML 表"))
}

fn put(table: &mut Table, key: &str, mut item: Item) {
    if let (Some(old), Some(new)) = (table.get(key).and_then(Item::as_value), item.as_value_mut()) {
        *new.decor_mut() = old.decor().clone();
    }
    if let Some(existing) = table.get_mut(key) {
        *existing = item;
    } else {
        table.insert(key, item);
    }
}

// Return only connection/model metadata; authentication fields never leave the parser.
pub(super) fn current(kind: ToolKind, source: &str) -> Result<Option<ToolCurrent>> {
    let source = source.strip_prefix('\u{feff}').unwrap_or(source);
    if source.trim().is_empty() {
        return Ok(None);
    }
    let selection = match kind {
        ToolKind::Claude => {
            let root: serde_json::Value = serde_json::from_str(source)
                .map_err(|_| anyhow::anyhow!("现有 Claude Code 配置格式不正确"))?;
            let env = &root["env"];
            let model = env["ANTHROPIC_MODEL"]
                .as_str()
                .filter(|m| !m.is_empty())
                .or_else(|| root["model"].as_str());
            let (Some(model), Some(base)) = (model, env["ANTHROPIC_BASE_URL"].as_str()) else {
                return Ok(None);
            };
            let field = |name: &str| env[name].as_str().unwrap_or_default().to_owned();
            ToolCurrent {
                base_url: base.into(),
                model: model.into(),
                claude_models: ClaudeModels {
                    sonnet: field("ANTHROPIC_DEFAULT_SONNET_MODEL"),
                    opus: field("ANTHROPIC_DEFAULT_OPUS_MODEL"),
                    haiku: field("ANTHROPIC_DEFAULT_HAIKU_MODEL"),
                    subagent: field("CLAUDE_CODE_SUBAGENT_MODEL"),
                },
            }
        }
        ToolKind::Codex => {
            let doc: DocumentMut = source
                .parse()
                .map_err(|_| anyhow::anyhow!("现有 Codex 配置格式不正确"))?;
            if doc.get("profile").is_some() {
                return Ok(None);
            }
            let (Some(model), Some(provider)) = (
                doc.get("model").and_then(Item::as_str),
                doc.get("model_provider").and_then(Item::as_str),
            ) else {
                return Ok(None);
            };
            let Some(base) = doc
                .get("model_providers")
                .and_then(|item| item.get(provider))
                .and_then(|item| item.get("base_url"))
                .and_then(Item::as_str)
            else {
                return Ok(None);
            };
            ToolCurrent {
                base_url: base.into(),
                model: model.into(),
                claude_models: ClaudeModels::default(),
            }
        }
    };
    ensure!(
        selection.model.len() <= 256
            && !selection.model.chars().any(char::is_control)
            && selection
                .claude_models
                .overrides()
                .all(|m| m.len() <= 256 && !m.chars().any(char::is_control)),
        "现有模型名称格式不正确"
    );
    // Ignore unrelated official-account and non-HTTP configuration modes.
    let Ok(base_url) = super::endpoint(kind, &selection.base_url, kind.protocols()[0]) else {
        return Ok(None);
    };
    Ok(Some(ToolCurrent {
        base_url,
        ..selection
    }))
}
