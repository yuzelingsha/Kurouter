use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum AccountKind {
    Antigravity,
    Chatgpt,
}

impl AccountKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Antigravity => "Antigravity",
            Self::Chatgpt => "ChatGPT",
        }
    }
}

// Deliberately no Debug: credentials must never reach diagnostics.
#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Account {
    pub id: String,
    pub kind: AccountKind,
    pub subject: String,
    pub email: String,
    pub name: String,
    pub client_id: String,
    pub project_id: Option<String>,
    pub enabled: bool,
    pub needs_login: bool,
    pub scope: String,
    pub access_token: String,
    pub refresh_token: String,
    pub id_token: String,
    pub expires_at: u64,
    pub earliest_refresh_at: u64,
    pub revision: i64,
}

#[derive(Clone)]
pub struct AccountSummary {
    pub id: String,
    pub kind: AccountKind,
    pub email: String,
    pub name: String,
    pub enabled: bool,
    pub needs_login: bool,
    pub login_upgrade_required: bool,
    // Locally available inference prerequisites, not an upstream permission verdict.
    pub can_infer: bool,
    pub expires_at: u64,
}

impl Account {
    pub fn summary(&self) -> AccountSummary {
        AccountSummary {
            id: self.id.clone(),
            kind: self.kind,
            email: self.email.clone(),
            name: self.name.clone(),
            enabled: self.enabled,
            needs_login: self.needs_login,
            login_upgrade_required: self.kind == AccountKind::Chatgpt
                && self.client_id != super::chatgpt::CLIENT_ID,
            can_infer: match self.kind {
                AccountKind::Antigravity => self.project_id.is_some(),
                AccountKind::Chatgpt => {
                    self.client_id == super::chatgpt::CLIENT_ID
                        || self
                            .scope
                            .split_whitespace()
                            .any(|s| s == "chatgpt.tokens.use.direct")
                }
            },
            expires_at: self.expires_at,
        }
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.id.len() <= 128 && !self.id.is_empty(),
            "Invalid account ID"
        );
        ensure!(
            self.subject.len() <= 512 && !self.subject.is_empty(),
            "Invalid account identity"
        );
        ensure!(
            self.email.len() <= 512 && self.name.len() <= 512,
            "Account label is too long"
        );
        ensure!(
            self.client_id.len() <= 512 && !self.client_id.is_empty(),
            "Invalid OAuth client ID"
        );
        for token in [&self.access_token, &self.refresh_token, &self.id_token] {
            ensure!(
                token.len() <= 32768 && !token.chars().any(char::is_control),
                "Invalid OAuth credential format"
            );
        }
        ensure!(self.scope.len() <= 4096, "Invalid OAuth scope");
        Ok(())
    }
}

pub fn unix_time() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
