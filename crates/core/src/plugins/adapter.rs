//! An HTTP adapter owns request mapping. The host owns addresses, headers,
//! credentials, streaming, metering, retries and error disclosure.
use super::{
    MAX_RPC,
    native::fingerprint,
    pipe::{self, Process},
};
use crate::{
    Protocol,
    endpoint::Operation,
    oauth::{self, AccountKind},
    protocol::{ApiError, Request},
};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

#[derive(Serialize, Deserialize)]
struct Input {
    version: u8,
    channel: String,
    config: Value,
    protocol: Protocol,
    operation: String,
    upstream_model: String,
    stream: bool,
    account: Option<AccountKind>,
    codex: bool,
    project: Option<String>,
    session: Option<String>,
    request_id: String,
    payload: Value,
}
pub(crate) struct Adapter {
    path: PathBuf,
    hash: Vec<u8>,
    pub(super) check: Option<super::Check>,
    id: String,
    config: Value,
    state: Mutex<(Option<Arc<Process>>, u64)>,
}

impl Adapter {
    pub(super) fn new(path: &Path, id: &str, config: &Value) -> Result<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            ensure!(
                super::python::is_script(path) || path.metadata()?.permissions().mode() & 0o111 != 0,
                "渠道程序不可执行"
            );
        }
        Ok(Self {
            path: path.into(),
            hash: fingerprint(path)?,
            check: None,
            id: id.into(),
            config: config.clone(),
            state: Default::default(),
        })
    }
    fn acquire(&self) -> Result<Arc<Process>> {
        let mut state = self.state.lock().unwrap();
        if let Some(p) = &state.0
            && p.alive()
            && !p.worn()
        {
            return Ok(p.clone());
        }
        state.0.take();
        ensure!(fingerprint(&self.path)? == self.hash, "渠道程序已更换");
        let p = Process::spawn_with(&self.path, &[], None, self.check.as_ref())?;
        state.0 = Some(p.clone());
        state.1 += 1;
        Ok(p)
    }
    pub(super) fn snapshot(&self) -> (Option<u32>, u64, u64) {
        let Ok(state) = self.state.try_lock() else {
            return (None, 0, 0);
        };
        if let Some(p) = state.0.as_ref().filter(|p| p.alive()) {
            (Some(p.pid()), p.idle(), state.1)
        } else {
            (None, 0, state.1)
        }
    }
    pub(super) fn reap(&self, seconds: u64) {
        let Ok(mut state) = self.state.try_lock() else {
            return;
        };
        if let Some(p) = state.0.as_ref()
            && (!p.alive() || Arc::strong_count(p) == 1 && p.idle_for(seconds))
        {
            if let Some(p) = state.0.take() {
                p.stop()
            }
        }
    }
    pub(crate) async fn adapt(
        self: Arc<Self>,
        req: &Request,
        operation: Operation,
        upstream: &str,
        credential: Option<&oauth::Credential>,
        request_id: &str,
        session: Option<&str>,
        limit: usize,
    ) -> Result<Value, ApiError> {
        let protocol = req.protocol;
        let input = Input {
            version: 1,
            channel: self.id.clone(),
            config: self.config.clone(),
            protocol,
            operation: if operation == Operation::Inference {
                "inference"
            } else {
                operation.suffix()
            }
            .into(),
            upstream_model: upstream.into(),
            stream: req.stream,
            account: credential.map(|c| c.kind),
            codex: credential.is_some_and(|c| c.chatgpt_codex),
            project: credential.and_then(|c| c.project_id.clone()),
            session: session.map(str::to_owned),
            request_id: request_id.into(),
            payload: req.payload.clone(),
        };
        let failed = || ApiError::new(protocol, 502, "api_error", "Channel adapter unavailable");
        let work = tokio::task::spawn_blocking(move || -> Option<Value> {
            let data = serde_json::to_vec(&input).ok()?;
            drop(input);
            if data.len() > MAX_RPC {
                return None;
            }
            let child = self.acquire().ok()?;
            let out = match child.request(c"adapt", data, 15, &|| true) {
                Ok(out) => out,
                Err(pipe::RequestError::Broken) => {
                    child.terminate();
                    return None;
                }
                Err(pipe::RequestError::Overloaded) => return Some(json!({"error":"overloaded"})),
                Err(pipe::RequestError::Timeout) => return Some(json!({"error":"timeout"})),
                Err(pipe::RequestError::Invalid) => return None,
            };
            if out.len() > limit.saturating_add(4096) {
                return None;
            }
            serde_json::from_slice(&out).ok()
        });
        let mut response = work.await.ok().flatten().ok_or_else(failed)?;
        if response["error"] == "overloaded" {
            return Err(ApiError::new(protocol, 503, "api_error", "Channel adapter busy"));
        }
        if response["error"] == "timeout" {
            return Err(ApiError::new(protocol, 504, "api_error", "Channel adapter timed out"));
        }
        if response["error"] == "invalid_request" {
            return Err(ApiError::new(
                protocol,
                400,
                "invalid_request_error",
                "Unsupported request for this channel",
            ));
        }
        if !response.is_object() {
            return Err(failed());
        }
        let body = response["payload"].take();
        if !body.is_object() || crate::gateway::json_size(&body, limit).is_none() {
            return Err(failed());
        }
        Ok(body)
    }
}

fn map_request(mut r: Input) -> Result<Value, String> {
    if r.version != 1 || !r.payload.is_object() {
        return Err("Invalid packet".into());
    }
    r.payload["model"] = r.upstream_model.clone().into();
    if let Some(kind) = r.account {
        if r.operation == "inference" {
            oauth::inference::prepare_body(
                kind,
                r.codex,
                r.project.as_deref(),
                r.stream,
                &r.request_id,
                r.session.as_deref(),
                r.payload,
            )
        } else {
            Ok(oauth::inference::operation_body(
                r.payload,
                &r.upstream_model,
                r.operation == "responses/compact",
            ))
        }
    } else {
        if let Some(fields) = r.config["defaults"].as_object() {
            for (key, value) in fields {
                if !matches!(key.as_str(), "model" | "stream") && r.payload.get(key).is_none() {
                    r.payload[key] = value.clone();
                }
            }
        }
        Ok(r.payload)
    }
}

pub fn worker() -> Result<()> {
    let (reader, peer) = pipe::child_pipes()?;
    pipe::serve(
        reader,
        peer,
        Arc::new(|method, body| {
            if method == b"__close" {
                std::process::exit(0)
            }
            if method != b"adapt" {
                return vec![];
            }
            match serde_json::from_slice(body)
                .ok()
                .and_then(|r| map_request(r).ok())
            {
                Some(payload) => {
                    #[derive(Serialize)]
                    struct Output {
                        payload: Value,
                    }
                    serde_json::to_vec(&Output { payload })
                        .ok()
                        .filter(|v| v.len() <= MAX_RPC)
                        .unwrap_or_default()
                }
                None => json!({"error":"invalid_request"}).to_string().into_bytes(),
            }
        }),
        br#"{"error":"overloaded"}"#,
    );
    Ok(())
}
