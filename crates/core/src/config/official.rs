use super::{AppConfig, Capabilities, Protocol, Provider, Route, random_id, validate_label};
use crate::oauth::AccountKind;
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

/// One model definition per official account pool. Account routes retain their own health.
#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct OfficialModel {
    pub kind: AccountKind,
    pub public_model: String,
    pub upstream_model: String,
    pub priority: u32,
    pub enabled: bool,
    pub capabilities: Capabilities,
}

pub fn official_kind(provider: &Provider) -> Option<AccountKind> {
    provider.oauth_account.as_ref()?;
    match provider.protocol {
        Protocol::Gemini => Some(AccountKind::Antigravity),
        Protocol::Responses => Some(AccountKind::Chatgpt),
        _ => None,
    }
}

impl AppConfig {
    pub fn attach_official_account(
        &mut self,
        account: &crate::oauth::AccountSummary,
    ) -> Result<String> {
        if let Some(id) = self
            .providers
            .iter()
            .find(|provider| provider.oauth_account.as_deref() == Some(&account.id))
            .map(|provider| provider.id.clone())
        {
            self.sync_official_models()?;
            return Ok(id);
        }
        ensure!(
            self.providers.len() < 128,
            "供应商已达到 128 个，请先移除不再使用的项"
        );
        let id = random_id(8)?;
        let (protocol, base) = match account.kind {
            AccountKind::Antigravity => (Protocol::Gemini, crate::oauth::ANTIGRAVITY_BASE),
            AccountKind::Chatgpt => (Protocol::Responses, crate::oauth::CHATGPT_BASE),
        };
        self.providers.push(Provider {
            id: id.clone(),
            name: format!(
                "{} · {}",
                account.kind.label(),
                account.email.chars().take(56).collect::<String>()
            ),
            protocol,
            protocols: vec![],
            base_url: base.into(),
            api_key: String::new(),
            enabled: true,
            bearer_auth: true,
            oauth_account: Some(account.id.clone()),
        });
        if let Err(error) = self.sync_official_models() {
            self.providers.pop();
            return Err(error);
        }
        Ok(id)
    }

    /// A presentation-only view also understands existing account-specific configurations.
    pub fn shared_official_models(&self) -> Vec<OfficialModel> {
        let mut models = self.official_models.clone();
        let stored = models.len();
        let providers: HashMap<_, _> = self
            .providers
            .iter()
            .filter(|p| !self.settings.independent_catalogs.contains(&p.id))
            .filter_map(|provider| Some((provider.id.as_str(), official_kind(provider)?)))
            .collect();
        let mut indices = HashMap::with_capacity(stored);
        for (index, model) in self.official_models.iter().enumerate() {
            indices
                .entry((
                    model.kind,
                    model.public_model.as_str(),
                    model.upstream_model.as_str(),
                ))
                .or_insert(index);
        }
        for route in &self.routes {
            let Some(&kind) = providers.get(route.provider_id.as_str()) else {
                continue;
            };
            let key = (
                kind,
                route.public_model.as_str(),
                route.upstream_model.as_str(),
            );
            if let Some(&index) = indices.get(&key) {
                if index >= stored {
                    models[index].enabled |= route.enabled;
                }
                continue;
            }
            indices.insert(key, models.len());
            models.push(OfficialModel {
                kind,
                public_model: route.public_model.clone(),
                upstream_model: route.upstream_model.clone(),
                priority: route.priority,
                enabled: route.enabled,
                capabilities: route.capabilities,
            });
        }
        models
    }

    pub(super) fn validate_official_models(&self) -> Result<()> {
        ensure!(
            self.official_models.len() <= 1024,
            "官方模型配置最多 1024 项"
        );
        let mut names = HashSet::new();
        for model in &self.official_models {
            validate_label(&model.public_model)?;
            validate_label(&model.upstream_model)?;
            ensure!(
                names.insert((model.kind, &model.public_model, &model.upstream_model)),
                "重复的官方模型配置"
            );
        }
        Ok(())
    }

    /// Materialize the shared definitions only on an explicit configuration operation/start.
    /// Existing account exceptions, aliases, priorities and capabilities remain intact.
    pub fn sync_official_models(&mut self) -> Result<()> {
        self.settings.independent_catalogs.retain(|id| {
            self.providers
                .iter()
                .any(|p| &p.id == id && p.oauth_account.is_some())
        });
        let models = self.shared_official_models();
        let mut additions = Vec::new();
        for provider in &self.providers {
            if self.settings.independent_catalogs.contains(&provider.id) {
                continue;
            }
            let Some(kind) = official_kind(provider) else {
                continue;
            };
            for model in models.iter().filter(|model| model.kind == kind) {
                if self.routes.iter().any(|route| {
                    route.provider_id == provider.id
                        && route.public_model == model.public_model
                        && route.upstream_model == model.upstream_model
                }) {
                    continue;
                }
                ensure!(
                    self.routes.len() + additions.len() < 1024,
                    "共用模型配置超过路由上限，请减少模型或账号"
                );
                additions.push(Route {
                    id: random_id(8)?,
                    public_model: model.public_model.clone(),
                    upstream_model: model.upstream_model.clone(),
                    provider_id: provider.id.clone(),
                    priority: model.priority,
                    enabled: model.enabled,
                    capabilities: model.capabilities,
                });
            }
        }
        ensure!(
            self.routes.len() + additions.len() <= 1024,
            "共用模型配置超过路由上限，请减少模型或账号"
        );
        for route in &mut self.routes {
            if self
                .settings
                .independent_catalogs
                .contains(&route.provider_id)
            {
                continue;
            }
            let kind = self
                .providers
                .iter()
                .find(|provider| provider.id == route.provider_id)
                .and_then(official_kind);
            if models.iter().any(|model| {
                Some(model.kind) == kind
                    && !model.enabled
                    && model.public_model == route.public_model
                    && model.upstream_model == route.upstream_model
            }) {
                route.enabled = false;
            }
        }
        self.official_models = models;
        self.routes.extend(additions);
        Ok(())
    }

    pub fn set_official_model(
        &mut self,
        kind: AccountKind,
        upstream: &str,
        enabled: bool,
    ) -> Result<()> {
        validate_label(upstream)?;
        let mut draft = self.clone();
        draft.official_models = self.shared_official_models();
        if !draft
            .official_models
            .iter()
            .any(|model| model.kind == kind && model.upstream_model == upstream)
        {
            draft.official_models.push(OfficialModel {
                kind,
                public_model: upstream.into(),
                upstream_model: upstream.into(),
                priority: 100,
                enabled,
                capabilities: Capabilities::default(),
            });
        }
        for model in &mut draft.official_models {
            if model.kind == kind && model.upstream_model == upstream {
                model.enabled = enabled;
            }
        }
        for route in &mut draft.routes {
            if !draft
                .settings
                .independent_catalogs
                .contains(&route.provider_id)
                && route.upstream_model == upstream
                && draft.providers.iter().any(|provider| {
                    provider.id == route.provider_id && official_kind(provider) == Some(kind)
                })
            {
                route.enabled = enabled;
            }
        }
        draft.sync_official_models()?;
        draft.validate_official_models()?;
        *self = draft;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn account(id: &str, kind: AccountKind) -> crate::oauth::AccountSummary {
        crate::oauth::AccountSummary {
            id: id.into(),
            kind,
            email: format!("{id}@example.invalid"),
            name: id.into(),
            enabled: true,
            needs_login: false,
            login_upgrade_required: false,
            can_infer: true,
            expires_at: u64::MAX,
        }
    }

    #[test]
    fn shared_models_survive_empty_pools_and_new_accounts_inherit() {
        let mut config = AppConfig::fresh().unwrap();
        config
            .set_official_model(AccountKind::Antigravity, "gemini-3.8-flash-medium", true)
            .unwrap();
        assert!(config.routes.is_empty());
        let a = config
            .attach_official_account(&account("a", AccountKind::Antigravity))
            .unwrap();
        let b = config
            .attach_official_account(&account("b", AccountKind::Antigravity))
            .unwrap();
        config
            .attach_official_account(&account("c", AccountKind::Chatgpt))
            .unwrap();
        assert_eq!(config.routes.len(), 2);
        assert!(
            config
                .routes
                .iter()
                .all(|route| route.provider_id == a || route.provider_id == b)
        );
        config.providers.clear();
        config.routes.clear();
        let encoded = serde_json::to_vec(&config).unwrap();
        let mut decoded: AppConfig = serde_json::from_slice(&encoded).unwrap();
        decoded
            .attach_official_account(&account("d", AccountKind::Antigravity))
            .unwrap();
        assert_eq!(decoded.routes.len(), 1);
        decoded.validate().unwrap();
    }

    #[test]
    fn shared_migration_preserves_alias_priority_capability_and_disabled_override() {
        let mut config = AppConfig::fresh().unwrap();
        let a = config
            .attach_official_account(&account("a", AccountKind::Chatgpt))
            .unwrap();
        let b = config
            .attach_official_account(&account("b", AccountKind::Chatgpt))
            .unwrap();
        config.routes.push(Route {
            id: "legacy".into(),
            public_model: "my-coding-model".into(),
            provider_id: a.clone(),
            upstream_model: "fixture-model".into(),
            priority: 7,
            enabled: false,
            capabilities: Capabilities {
                tools: true,
                thinking: false,
                vision: false,
            },
        });
        config.routes.push(Route {
            id: "enabled".into(),
            provider_id: b.clone(),
            enabled: true,
            ..config.routes[0].clone()
        });
        let before = config.routes.clone();
        config.sync_official_models().unwrap();
        assert!(config.routes == before);
        assert!(config.official_models[0].enabled);
        let c = config
            .attach_official_account(&account("c", AccountKind::Chatgpt))
            .unwrap();
        let route = config
            .routes
            .iter()
            .find(|route| route.provider_id == c)
            .unwrap();
        assert_eq!(route.public_model, "my-coding-model");
        assert_eq!(route.priority, 7);
        assert!(!route.capabilities.thinking);
        let stable = config.clone();
        config.sync_official_models().unwrap();
        assert!(config == stable);
        config
            .set_official_model(AccountKind::Chatgpt, "fixture-model", false)
            .unwrap();
        assert!(config.routes.iter().all(|route| !route.enabled));
        assert_eq!(config.providers[0].base_url, crate::oauth::CHATGPT_BASE);
        config.validate().unwrap();
    }

    #[test]
    fn shared_model_expansion_is_bounded_and_atomic() {
        let mut config = AppConfig::fresh().unwrap();
        config
            .attach_official_account(&account("a", AccountKind::Antigravity))
            .unwrap();
        for index in 0..1024 {
            config.routes.push(Route {
                id: format!("r{index}"),
                public_model: format!("alias-{index}"),
                upstream_model: format!("model-{index}"),
                provider_id: config.providers[0].id.clone(),
                priority: 100,
                enabled: true,
                capabilities: Capabilities::default(),
            });
        }
        let before = config.clone();
        assert!(
            config
                .set_official_model(AccountKind::Antigravity, "one-too-many", true)
                .is_err()
        );
        assert!(config == before);
    }
}
