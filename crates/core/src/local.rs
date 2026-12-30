//! Signed requests from another program on this machine to the running
//! management service. The administrator key signs the call and never travels.
use crate::{Store, config::random_id, oauth::unix_time};
use anyhow::{Result, ensure};
use ring::hmac;
use serde::Serialize;
use serde_json::{Value, json};
use std::{path::PathBuf, time::Duration};

/// The service received the call and declined it, in its own words.
#[derive(Debug)]
pub struct Refused(String);
impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Refused {}

pub struct Client {
    http: reqwest::Client,
    port: u16,
    directory: PathBuf,
    limit: usize,
}

impl Client {
    pub fn new(directory: PathBuf, port: u16, timeout: Duration, limit: usize) -> Result<Self> {
        Ok(Self {
            directory,
            port,
            limit,
            http: reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(timeout)
                .build()?,
        })
    }

    pub async fn invoke(&self, call: &impl Serialize) -> Result<Value> {
        let path = self.directory.clone();
        let key = tokio::task::spawn_blocking(move || -> Result<_> {
            ensure!(crate::config::database(&path).is_file(), "未初始化");
            Store::existing_admin_key(&path)
        })
        .await??;
        let body = serde_json::to_vec(&json!({
            "time": unix_time(),
            "nonce": random_id(16)?,
            "call": call,
        }))?;
        let tag = hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, key.as_bytes()), &body);
        let proof: String = tag.as_ref().iter().map(|b| format!("{b:02x}")).collect();
        let mut response = self
            .http
            .post(format!("http://127.0.0.1:{}/internal/tool", self.port))
            .header("x-kurouter-proof", proof)
            .body(body)
            .send()
            .await?;
        // The service explains what it refused, everything else is a transport fault.
        let refused = response.status() == reqwest::StatusCode::CONFLICT;
        if !refused {
            response = response.error_for_status()?;
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            ensure!(bytes.len() + chunk.len() <= self.limit, "管理结果过大");
            bytes.extend_from_slice(&chunk);
        }
        if refused {
            let value: Value = serde_json::from_slice(&bytes).unwrap_or_default();
            return Err(Refused(value["error"].as_str().unwrap_or("操作未完成").into()).into());
        }
        Ok(serde_json::from_slice(&bytes)?)
    }
}
