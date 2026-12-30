use anyhow::{Context, Result, bail, ensure};
use axum::{
    Router,
    extract::{Query, State},
    http::StatusCode,
    routing::get,
};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{net::TcpListener, sync::oneshot, task::JoinHandle};
use tokio_util::sync::CancellationToken;

struct CallbackState {
    expected: String,
    sender: Mutex<Option<oneshot::Sender<Result<Code>>>>,
}

pub(crate) struct Code {
    pub value: String,
    pub client_id: Option<String>,
}

pub struct PendingLogin {
    pub(crate) url: String,
    pub(crate) redirect_uri: String,
    pub(crate) verifier: String,
    pub(crate) nonce: String,
    pub(crate) previous_id: Option<String>,
    pub(crate) kind: super::AccountKind,
    pub(crate) client_id: String,
    cancel: CancellationToken,
    shutdown: CancellationToken,
    receiver: Option<oneshot::Receiver<Result<Code>>>,
    task: JoinHandle<()>,
}

impl PendingLogin {
    pub fn authorization_url(&self) -> &str {
        &self.url
    }
    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    pub(crate) async fn listen(
        kind: super::AccountKind,
        cancel: CancellationToken,
    ) -> Result<(Self, String)> {
        let ip = crate::config::listen_address()?;
        let port = match kind {
            super::AccountKind::Chatgpt => 1455,
            super::AccountKind::Antigravity if ip.is_loopback() => 0,
            // A container has to publish the port before the login starts.
            super::AccountKind::Antigravity => 1456,
        };
        let listener = TcpListener::bind((ip, port))
            .await
            .with_context(|| {
                if kind == super::AccountKind::Chatgpt {
                    "ChatGPT 登录回调端口 1455 已占用，请关闭其他正在登录的程序后重试"
                } else {
                    "无法打开本机登录回调端口"
                }
            })?;
        let path = match kind {
            super::AccountKind::Antigravity => "/oauth-callback",
            super::AccountKind::Chatgpt => "/auth/callback",
        };
        let redirect_uri = if kind == super::AccountKind::Chatgpt {
            super::chatgpt::REDIRECT_URI.into()
        } else {
            format!("http://127.0.0.1:{}{path}", listener.local_addr()?.port())
        };
        let state = crate::config::random_id(32)?;
        let (sender, receiver) = oneshot::channel();
        let shared = Arc::new(CallbackState {
            expected: state.clone(),
            sender: Mutex::new(Some(sender)),
        });
        let router = Router::new().route(path, get(callback)).with_state(shared);
        let shutdown = CancellationToken::new();
        let stop = shutdown.clone();
        let abort = cancel.clone();
        let task = tokio::spawn(async move {
            let expiry = tokio::time::sleep(Duration::from_secs(300));
            let _ = axum::serve(listener, router).with_graceful_shutdown(async move {
                tokio::select! { _ = stop.cancelled() => {}, _ = abort.cancelled() => {}, _ = expiry => {} }
            }).await;
        });
        Ok((
            Self {
                url: String::new(),
                redirect_uri,
                verifier: crate::config::random_id(32)?,
                nonce: crate::config::random_id(32)?,
                previous_id: None,
                kind,
                client_id: String::new(),
                cancel,
                shutdown,
                receiver: Some(receiver),
                task,
            },
            state,
        ))
    }

    pub(crate) async fn code(&mut self) -> Result<Code> {
        let receiver = self.receiver.take().context("登录回调已使用")?;
        let code = tokio::select! {
            _ = self.cancel.cancelled() => bail!("登录已取消"),
            response = tokio::time::timeout(Duration::from_secs(300), receiver) => response.context("登录已超时，请重试")?.context("登录回调已关闭")??,
        };
        self.shutdown.cancel();
        Ok(code)
    }
}

impl Drop for PendingLogin {
    fn drop(&mut self) {
        self.cancel.cancel();
        self.task.abort();
    }
}

async fn callback(
    State(state): State<Arc<CallbackState>>,
    Query(query): Query<HashMap<String, String>>,
) -> (StatusCode, &'static str) {
    if query
        .get("state")
        .is_none_or(|s| !super::equal(s.as_bytes(), state.expected.as_bytes()))
    {
        return (
            StatusCode::BAD_REQUEST,
            "登录校验失败。请返回 Kurouter 重新发起登录。",
        );
    }
    let result = (|| {
        ensure!(!query.contains_key("error"), "你没有完成授权，可以重新登录");
        let code = query
            .get("code")
            .filter(|s| !s.is_empty() && s.len() <= 8192)
            .context("授权页面没有返回登录码")?;
        let client_id = query
            .get("client_id")
            .filter(|s| !s.is_empty() && s.len() <= 512)
            .cloned();
        Ok(Code {
            value: code.clone(),
            client_id,
        })
    })();
    if let Some(sender) = state.sender.lock().expect("callback lock").take() {
        let _ = sender.send(result);
        (
            StatusCode::OK,
            "授权已返回。请回到 Kurouter，程序将验证并保存账号。",
        )
    } else {
        (StatusCode::GONE, "这次登录已经处理。请回到 Kurouter。")
    }
}
