//! One transformation for native, OAuth and plugin catalogs. Apply exclusion
//! before aliasing, then expand the optional prefix exactly once.
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;

#[derive(Default, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub(crate) struct Rules {
    pub prefix: String,
    pub force: bool,
    pub excluded: Vec<String>,
    pub aliases: Vec<Alias>,
    pub priority: Option<i32>,
}
#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub(crate) struct Alias {
    pub name: String,
    pub alias: String,
    #[serde(default)]
    pub fork: bool,
}

pub(super) fn valid_name(s: &str) -> bool {
    !s.trim().is_empty() && s.len() <= 256 && !s.chars().any(char::is_control)
}
fn list(v: &Value) -> Result<&[Value]> {
    if v.is_null() {
        return Ok(&[]);
    }
    let a = v.as_array().filter(|a| a.len() <= 1024);
    ensure!(a.is_some(), "模型规则必须为不超过 1024 项的列表");
    Ok(a.unwrap())
}
fn exclusions(v: &Value) -> Result<Vec<String>> {
    list(v)?
        .iter()
        .map(|m| {
            m.as_str()
                .filter(|s| valid_name(s))
                .map(|s| s.trim().to_lowercase())
                .ok_or_else(|| anyhow::anyhow!("存在无效的模型排除规则"))
        })
        .collect()
}
fn aliases(v: &Value) -> Result<Vec<Alias>> {
    list(v)?
        .iter()
        .map(|m| {
            let a: Alias = serde_json::from_value(m.clone())
                .map_err(|_| anyhow::anyhow!("模型别名需要 name 和 alias"))?;
            ensure!(
                valid_name(&a.name) && valid_name(&a.alias),
                "存在无效的模型别名"
            );
            Ok(a)
        })
        .collect()
}
pub(super) fn from<'a>(v: &'a Value, legacy: &str, current: &str) -> &'a Value {
    v.get(current)
        .filter(|v| !v.is_null())
        .unwrap_or(&v[legacy])
}
fn matches(pattern: &str, value: &str) -> bool {
    let mut pieces = pattern.split('*');
    let first = pieces.next().unwrap_or("");
    let Some(mut tail) = value.strip_prefix(first) else {
        return false;
    };
    let mut pieces = pieces.peekable();
    if pieces.peek().is_none() {
        return tail.is_empty();
    }
    while let Some(piece) = pieces.next() {
        if pieces.peek().is_none() {
            return tail.ends_with(piece);
        }
        if let Some((_, rest)) = tail.split_once(piece) {
            tail = rest
        } else {
            return false;
        }
    }
    true
}

impl Rules {
    pub fn new(cfg: &Value, kind: &str, entry: &Value) -> Result<Self> {
        let oauth = &cfg["oauth"];
        let mut rules = Self {
            force: cfg["routing"]["force-model-prefix"]
                .as_bool()
                .or_else(|| cfg["force-model-prefix"].as_bool())
                .unwrap_or(false),
            prefix: entry["prefix"]
                .as_str()
                .unwrap_or_default()
                .trim()
                .trim_matches('/')
                .into(),
            priority: entry["priority"]
                .as_i64()
                .or_else(|| entry["priority"].as_str()?.parse().ok())
                .map(|n| n.clamp(-1000000, 1000000) as i32),
            ..Default::default()
        };
        ensure!(
            rules.prefix.is_empty() || (valid_name(&rules.prefix) && !rules.prefix.contains('/')),
            "不支持多层模型前缀"
        );
        rules.excluded = exclusions(from(entry, "excluded-models", "excluded_models"))?;
        if !kind.is_empty() {
            if rules.excluded.is_empty() {
                let global = oauth
                    .get("excluded-models")
                    .unwrap_or(&cfg["oauth-excluded-models"]);
                rules.excluded = exclusions(&global[kind])?;
            }
            let global = oauth
                .get("model-alias")
                .unwrap_or(&cfg["oauth-model-alias"]);
            let local = aliases(from(entry, "model-aliases", "model_aliases"))?;
            rules.aliases = aliases(&global[kind])?
                .into_iter()
                .filter(|a| !local.iter().any(|m| m.alias.eq_ignore_ascii_case(&a.alias)))
                .collect();
            rules.aliases.extend(local);
        }
        Ok(rules)
    }
    pub fn order(&self) -> u32 {
        // CPA higher priority wins. Preserve the relative
        // ordering of both negative and large positive priority values.
        let priority = self.priority.unwrap_or_default();
        (1_000_000i64 - i64::from(priority)).clamp(0, 2_000_000) as u32
    }
    pub fn expand(
        &self,
        models: impl IntoIterator<Item = String>,
    ) -> Result<Vec<(String, String)>> {
        let mut pairs = BTreeSet::new();
        for model in models {
            ensure!(valid_name(&model), "模型名称无效");
            let lower = model.to_lowercase();
            if self.excluded.iter().any(|p| matches(p, &lower)) {
                continue;
            }
            let aliases: Vec<_> = self
                .aliases
                .iter()
                .filter(|a| a.name.eq_ignore_ascii_case(&model))
                .collect();
            let mut names: Vec<&str> = aliases.iter().map(|a| a.alias.as_str()).collect();
            if names.is_empty() || aliases.iter().any(|a| a.fork) {
                names.push(&model)
            }
            for name in names {
                if self.prefix.is_empty() || !self.force || name == self.prefix {
                    pairs.insert((name.to_owned(), model.clone()));
                }
                if !self.prefix.is_empty() && name != self.prefix {
                    let full = format!("{}/{name}", self.prefix);
                    ensure!(valid_name(&full), "模型前缀过长");
                    pairs.insert((full, model.clone()));
                }
                ensure!(pairs.len() <= 1024, "展开后路由超过 1024 条");
            }
        }
        Ok(pairs.into_iter().collect())
    }
}
