//! Local model templates are independent of account discovery and permission.
use std::collections::HashMap;

const MAX_MODELS: usize = 4096;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum AccountModelSource {
    Preset,
    Configured,
    Official,
}

impl AccountModelSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::Preset => "预设 · 未核验",
            Self::Configured => "已有配置",
            Self::Official => "官方返回",
        }
    }

    fn priority(self) -> u8 {
        match self {
            Self::Preset => 0,
            Self::Configured => 1,
            Self::Official => 2,
        }
    }
}

#[derive(Clone)]
pub struct AccountModel {
    pub id: String,
    pub name: String,
    pub source: AccountModelSource,
}

pub fn antigravity_model_presets() -> Vec<AccountModel> {
    // User-selected editable templates. Never a claim about account access/quota.
    [
        ("gemini-3.8-flash-medium", "Gemini 3.8 Flash Medium"),
        ("gemini-3.8-flash-high", "Gemini 3.8 Flash High"),
        ("claude-opus-4-6-thinking", "Claude Opus 4.6 Thinking"),
        ("gpt-oss-120b", "GPT OSS 120B"),
    ]
    .into_iter()
    .map(|(id, name)| AccountModel {
        id: id.into(),
        name: name.into(),
        source: AccountModelSource::Preset,
    })
    .collect()
}

pub fn merge_account_models(existing: &mut Vec<AccountModel>, incoming: Vec<AccountModel>) {
    let mut positions = HashMap::<String, usize>::new();
    let mut merged = Vec::<AccountModel>::new();
    for model in existing.drain(..).chain(incoming) {
        if let Some(&index) = positions.get(&model.id) {
            if model.source.priority() >= merged[index].source.priority() {
                merged[index] = model;
            }
        } else if merged.len() < MAX_MODELS {
            positions.insert(model.id.clone(), merged.len());
            merged.push(model);
        }
    }
    *existing = merged;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn antigravity_catalog_keeps_presets_and_configured_models_on_refresh() {
        let mut models = antigravity_model_presets();
        assert_eq!(
            models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            vec![
                "gemini-3.8-flash-medium",
                "gemini-3.8-flash-high",
                "claude-opus-4-6-thinking",
                "gpt-oss-120b",
            ]
        );
        assert!(
            models
                .iter()
                .all(|model| model.source == AccountModelSource::Preset)
        );
        let preset_id = models[0].id.clone();
        let preset_count = models.len();
        merge_account_models(
            &mut models,
            vec![AccountModel {
                id: "custom-fixture-model".into(),
                name: "Configured fixture".into(),
                source: AccountModelSource::Configured,
            }],
        );
        merge_account_models(&mut models, Vec::new());
        assert_eq!(models.len(), preset_count + 1);
        assert!(models.iter().any(|model| model.id == "custom-fixture-model"
            && model.source == AccountModelSource::Configured));
        merge_account_models(
            &mut models,
            vec![AccountModel {
                id: preset_id.clone(),
                name: "Official fixture".into(),
                source: AccountModelSource::Official,
            }],
        );
        merge_account_models(&mut models, antigravity_model_presets());
        assert_eq!(models.len(), preset_count + 1);
        let official = models.iter().find(|model| model.id == preset_id).unwrap();
        assert!(official.source == AccountModelSource::Official);
        assert_eq!(official.name, "Official fixture");
    }
}
