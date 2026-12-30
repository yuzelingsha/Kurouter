//! Public installed-client OAuth parameters used by CPA's Codex login adapter.
//! OAuth grants stay bound to their original client and transport.
use reqwest::{RequestBuilder, header};

pub(super) const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
pub(super) const AUTH_URL: &str = "https://auth.openai.com/oauth/authorize";
pub(super) const TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
pub(super) const REDIRECT_URI: &str = "http://localhost:1455/auth/callback";
pub(super) const SCOPES: &str = "openid email profile offline_access";
pub(super) const VERSION: &str = "0.149.1";
pub(super) const USER_AGENT: &str = if cfg!(target_os = "windows") {
    "codex-tui/0.149.1 (Windows; x86_64) Kurouter"
} else {
    "codex-tui/0.149.1 (Linux; x86_64) Kurouter"
};

pub(super) fn headers(request: RequestBuilder, account: Option<&str>) -> RequestBuilder {
    let mut request = request
        .header(header::USER_AGENT, USER_AGENT)
        .header("originator", "codex_cli_rs");
    if let Some(account) =
        account.filter(|id| !id.is_empty() && id.len() <= 256 && !id.chars().any(char::is_control))
    {
        request = request.header("Chatgpt-Account-Id", account);
    }
    request
}
