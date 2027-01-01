//! One editor per page. Never duplicate the model catalog in every key row.
use super::{channel, html, icon, model_image, plugin_label, AppConfig, Markup};
use crate::web::actions::Fields;
use anyhow::{Result, bail, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use kurouter_core::{
    access::{ClientInfo, ClientScope, hourly::channel_key},
    plugins::Plugins,
};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Default)]
pub(in crate::web) struct Choices {
    channels: BTreeMap<String, String>,
    models: BTreeMap<String, BTreeSet<String>>,
}

// Keep submissions bounded even for 1024 long, URL-encoded model names.
// Resolve each handle against the catalog again, never against a row number.
fn field(prefix: &str, value: &str) -> String {
    let hash = ring::digest::digest(&ring::digest::SHA256, value.as_bytes());
    format!("{prefix}{}", URL_SAFE_NO_PAD.encode(&hash.as_ref()[..16]))
}

fn suffix(id: &str) -> &str {
    id.get(id.len().saturating_sub(8)..).unwrap_or(id)
}

fn selected<'a>(
    form: &Fields,
    name: &str,
    prefix: &str,
    choices: impl Iterator<Item = &'a String>,
) -> Result<BTreeSet<String>> {
    match form.get(name).map(String::as_str) {
        Some("all") => return Ok(BTreeSet::new()),
        Some("pick") => {}
        _ => bail!("请刷新页面，重新选择 API Key 的可用范围"),
    }
    let selected: BTreeSet<_> = choices
        .filter(|v| form.contains_key(&field(prefix, v)))
        .cloned()
        .collect();
    ensure!(
        selected.len() == form.keys().filter(|k| k.starts_with(prefix)).count(),
        "渠道或模型列表已变化，请刷新后重新选择"
    );
    ensure!(
        !selected.is_empty(),
        "请至少勾选一个{}，或选择「不限」",
        if name == "channels" { "渠道" } else { "模型" }
    );
    Ok(selected)
}

impl Choices {
    pub(in crate::web) fn new(cfg: &AppConfig, registry: &Plugins) -> Self {
        let mut choices = Self::default();
        let labels = registry.channels();
        for p in &cfg.providers {
            let id = channel_key(p);
            choices.channels.entry(id.clone()).or_insert_with(|| channel(p).title(&labels, &p.name));
            for r in cfg.routes.iter().filter(|r| r.provider_id == p.id) {
                choices.models.entry(r.public_model.clone()).or_default().insert(id.clone());
            }
        }
        // The saved configuration has no runtime plug-in providers when stopped.
        if !cfg.providers.iter().any(|p| p.base_url.starts_with("plugin://")) {
            for plugin in registry.catalogs() {
                let id = format!("plugin:{}", plugin.channel);
                choices.channels.insert(id.clone(), plugin_label(&plugin.channel, &labels));
                for name in plugin.models {
                    if choices.models.len() >= 1024 && !choices.models.contains_key(&name) {
                        continue;
                    }
                    choices.models.entry(name).or_default().insert(id.clone());
                }
            }
        }
        let mut seen = BTreeMap::<String, usize>::new();
        for label in choices.channels.values() {
            *seen.entry(label.clone()).or_default() += 1;
        }
        for (id, label) in &mut choices.channels {
            if seen[label.as_str()] > 1 {
                *label = format!("{label} · {}", suffix(id));
            }
        }
        choices
    }

    // A removed channel or renamed model must stay selected until explicitly
    // cleared, including when just renaming a key or changing its value.
    fn include_previous(&mut self, scope: &ClientScope) {
        for id in &scope.channels {
            self.channels.entry(id.clone()).or_default();
        }
        for name in &scope.models {
            self.models.entry(name.clone()).or_default();
        }
    }

    pub(in crate::web) fn parse(mut self, form: &Fields, previous: &ClientScope) -> Result<ClientScope> {
        self.include_previous(previous);
        Ok(ClientScope {
            channels: selected(form, "channels", "ch-", self.channels.keys())?,
            models: selected(form, "models", "md-", self.models.keys())?,
        })
    }

    pub(super) fn summary(&self, scope: &ClientScope) -> Markup {
        if scope.unrestricted() {
            return html! {};
        }
        let channels = match scope.channels.len() {
            0 => "全部渠道".into(),
            1 => self.channels.get(scope.channels.first().unwrap()).cloned().unwrap_or("渠道已移除".into()),
            n => format!("{n} 个渠道"),
        };
        let models = match scope.models.len() {
            0 => "全部模型".into(),
            1 => scope.models.first().unwrap().clone(),
            n => format!("{n} 个模型"),
        };
        let matched = self.models.iter().any(|(name, ids)| {
            (scope.models.is_empty() || scope.models.contains(name))
                && (scope.channels.is_empty() || !ids.is_disjoint(&scope.channels))
        });
        html! {
            small.key-scope { (channels) " · " (models) }
            @if !matched { small.error { "当前没有匹配的线路" } }
        }
    }

    pub(super) fn editor(mut self, client: Option<&ClientInfo>) -> Markup {
        let empty = ClientScope::default();
        let scope = client.map_or(&empty, |c| c.scope.as_ref());
        self.include_previous(scope);
        let action = if client.is_some() { "/manage/client/edit" } else { "/manage/client/issue" };
        let mut channels: Vec<_> = self.channels.iter().collect();
        channels.sort_by_key(|(_, label)| *label);
        html! {
            section.panel.client-dialog {
                h2 { @if client.is_some() {"编辑 API Key"} @else {"创建 API Key"} }
                form method="post" action=(action) {
                    @if let Some(c)=client {
                        input type="hidden" name="id" value=(c.id);
                        input type="hidden" name="previous_scope" value=(scope.stamp());
                    }
                    div.client-columns {
                        div.key-details {
                            label for="client-name" {"名称"}
                            input id="client-name" name="name" value=(client.map_or("", |c| c.name.as_str())) placeholder="例如 Codex" maxlength="64" autocomplete="off" required;
                            @if !client.is_some_and(|c|c.missing) {
                                label for="client-value" {@if client.is_some() {"新密钥值"} @else {"密钥值"} span.muted{"（可选）"}}
                                input id="client-value" name="value" type="password" dir="ltr" autocomplete="new-password" spellcheck="false" autocapitalize="none" minlength="24" maxlength="8192" pattern="[!-~]{24,8192}" aria-describedby="client-hint" placeholder=(if client.is_some() {"留空保持原值"}else{"留空自动生成"});
                                small.key-hint id="client-hint" {
                                    "24–8192 个英文字母、数字或半角符号，不含空格。"
                                    @if let Some(c)=client {
                                        @if c.cpa {"换值后由 Kurouter 单独管理，原发钥服务不会同步新值。"}
                                        @else if c.id=="local" {"更换后，请更新使用默认密钥的工具。"}
                                        "旧值会立即失效。"
                                    }
                                }
                            }
                            label for="client-note" {"备注" span.muted{"（可选）"}}
                            textarea id="client-note" name="note" rows="3" maxlength="256" autocomplete="off" placeholder="设备、用途或使用人" {(client.map_or("", |c| c.note.as_str()))}
                        }
                        div.key-limits {
                            p.muted {"同时指定时，只能通过选中的渠道调用选中的模型。备用线路也受此限制。"}
                            div.key-range {
                                (switch("channels", "可用渠道", !scope.channels.is_empty()))
                                div.key-choices {
                                    @if channels.is_empty() { p.muted {"还没有渠道，请先到「渠道管理」添加。"} }
                                    @else {
                                        div.pick-list {
                                            @for (id, label) in channels {
                                                label.pick {
                                                    input type="checkbox" name=(field("ch-", id)) checked[scope.channels.contains(id)];
                                                    @if label.is_empty() {span {"已移除的渠道 · " (suffix(id))}}
                                                    @else {span {(label)}}
                                                    small {(self.models.values().filter(|ids| ids.contains(id)).count()) " 个模型"}
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            div.key-range {
                                (switch("models", "可用模型", !scope.models.is_empty()))
                                div.key-choices {
                                    @if self.models.is_empty() { p.muted {"还没有模型，请先到「模型管理」添加。"} }
                                    @else {
                                        div.pick-tools {
                                            label.find.js-only {(icon("search")) input type="search" data-find aria-label="查找模型或渠道" placeholder="查找模型或渠道";}
                                            label.check.js-only {input type="checkbox" data-all; "全选"}
                                            small.js-only {"已选 " span data-count {(scope.models.len())}}
                                        }
                                        div.pick-list {
                                            @for (name, ids) in &self.models {
                                                label.pick {
                                                    input type="checkbox" data-pick name=(field("md-", name)) checked[scope.models.contains(name)];
                                                    (model_image(name))
                                                    span {(name)}
                                                    @if ids.is_empty() {small {"已移除"}}
                                                    @else {small {(ids.iter().map(|id| self.channels[id].as_str()).collect::<Vec<_>>().join("、"))}}
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    div.dialog-buttons {
                        a.button href="/manage/api#clients" {"取消"}
                        button.primary { @if client.is_some() {"保存"} @else {"创建 API Key"} }
                    }
                }
            }
        }
    }
}

fn switch(name: &str, title: &str, limited: bool) -> Markup {
    html! {
        input.choice type="radio" name=(name) id={(name) "-all"} value="all" checked[!limited];
        input.choice type="radio" name=(name) id={(name) "-pick"} value="pick" checked[limited];
        div.rowhead {
            strong {(title)}
            div.tabs role="group" aria-label=(title) {
                label for={(name) "-all"} {"不限"}
                label for={(name) "-pick"} {"指定"}
            }
        }
    }
}
