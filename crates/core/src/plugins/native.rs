//! The gateway never loads the native runtime into its address space.
use super::local;
use super::{Callbacks, MAX_RPC, pipe::{Process, RequestError}};
use anyhow::{Result, ensure};
use ring::digest::{Context as Digest, SHA256};
use serde_json::Value;
use std::{
    ffi::CStr,
    io::Read,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
#[derive(Debug)]
pub(super) struct Failure {
    pub status: u16,
    pub retry: Option<u64>,
    pub submitted: bool,
    pub busy: bool,
    pub quota: bool,
    /// Written by the plug-in for the owner, about a sign-in or an account.
    pub message: Option<String>,
    /// Why the service behind the plug-in did not take the request.
    pub said: Option<String>,
    /// What this host found wrong, for the author.
    pub reason: Option<&'static str>,
}
impl Failure {
    /// The plug-in's own words when it has some.
    pub fn told(self, otherwise: &str) -> anyhow::Error {
        match self.message {
            Some(text) => anyhow::anyhow!("{text}"),
            None => anyhow::anyhow!("{otherwise}"),
        }
    }
    fn overloaded() -> Self {
        Self {
            status: 503,
            retry: Some(1),
            submitted: false,
            busy: true,
            quota: false,
            message: None,
            said: None,
            reason: None,
        }
    }
    pub fn invalid() -> Self {
        Self {
            status: 502,
            busy: false,
            submitted: true,
            quota: false,
            message: None,
            said: None,
            reason: None,
            retry: None,
        }
    }
    pub fn because(reason: &'static str) -> Self {
        Self { reason: Some(reason), ..Self::invalid() }
    }
    pub fn read(e: &Value, plugin: Option<&str>) -> Self {
        let quota = matches!(
            e["code"].as_str(),
            Some("insufficient_quota" | "usage_limit_reached" | "credential_quota")
        ) || local::quota(plugin, e);
        Self {
            message: (e["code"] == "message")
                .then(|| e["message"].as_str())
                .flatten()
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
                .map(|s| s.chars().take(200).collect()),
            // Libraries only have the general field for it.
            said: (e["code"] != "message")
                .then(|| e["upstream_message"].as_str().or(e["message"].as_str()))
                .flatten()
                .map(|s| s.chars().take(1000).collect()),
            reason: None,
            quota,
            busy: false,
            submitted: matches!(
                e["code"].as_str(),
                Some("request_scoped" | "stream_truncated")
            ) || !e.is_object(),
            status: e["http_status"]
                .as_u64()
                .filter(|n| (400..600).contains(n))
                .unwrap_or(502) as u16,
            retry: e["retry_after_seconds"].as_u64().map(|n| n.clamp(1, 3600)),
        }
    }
}

pub(super) fn fingerprint(path: &Path) -> Result<Vec<u8>> {
    let mut file = std::fs::File::open(path)?;
    ensure!(file.metadata()?.len() <= 512 * 1024 * 1024, "插件文件过大");
    let mut buf = [0u8; 32768];
    let mut hash = Digest::new(&SHA256);
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    Ok(hash.finish().as_ref().into())
}

#[derive(serde::Serialize, serde::Deserialize, Default)]
struct Catalog {
    identity: Vec<u8>,
    rows: Vec<(String, Value)>,
}
struct State {
    process: Option<Arc<Process>>,
    catalog: Catalog,
    replay: Vec<(&'static CStr, Vec<u8>)>,
    starts: u64,
}
pub(super) struct Native {
    pub callbacks: Arc<Callbacks>,
    path: PathBuf,
    file: Vec<u8>,
    slot: String,
    state: Mutex<State>,
}
impl Native {
    pub fn load(path: &Path, callbacks: Callbacks) -> Result<Self> {
        let slot = format!(
            "channel_descriptor_{:?}",
            ring::digest::digest(&SHA256, path.as_os_str().as_encoded_bytes())
        );
        let catalog = crate::cpa::read_slot(&callbacks.store, &callbacks.store.connect()?, &slot)?;
        Ok(Self {
            path: path.into(),
            file: fingerprint(path)?,
            slot,
            callbacks: Arc::new(callbacks),
            state: Mutex::new(State {
                process: None,
                catalog,
                replay: vec![],
                starts: 0,
            }),
        })
    }
    fn exchange(
        &self,
        worker: &Process,
        method: &CStr,
        body: impl AsRef<[u8]>,
        timeout: u64,
        wanted: &dyn Fn() -> bool,
    ) -> std::result::Result<Value, Failure> {
        let packet = match worker.request(method, body, timeout, wanted) {
            Ok(packet) => packet,
            Err(RequestError::Overloaded) => return Err(Failure::overloaded()),
            Err(RequestError::Timeout) => {
                return Err(Failure {
                    status: 504,
                    busy: false,
                    retry: None,
                    submitted: true,
                    quota: false,
                    message: None,
                    said: None,
                    reason: None,
                });
            }
            Err(RequestError::Invalid) => return Err(Failure::invalid()),
            Err(RequestError::Broken) => {
                worker.terminate();
                return Err(Failure::invalid());
            }
        };
        if packet == super::pipe::OVERLOAD_WORKER {
            return Err(Failure::overloaded());
        }
        let (status, bytes) = packet.split_first().ok_or_else(Failure::invalid)?;
        let mut reply: Value = serde_json::from_slice(bytes).map_err(|_| Failure::invalid())?;
        if *status != 0 || reply["ok"] != true || !reply.is_object() {
            return Err(Failure::read(&reply["error"], self.callbacks.library_id()));
        }
        Ok(reply["result"].take())
    }
    fn acquire(&self, s: &mut State) -> Result<Arc<Process>> {
        if let Some(p) = &s.process
            && p.alive()
            && !p.worn()
        {
            return Ok(p.clone());
        }
        if let Some(p) = s.process.take() {
            if p.alive() {
                // Requests which still go well hold on to it and end it.
                tracing::warn!("Plug-in stopped answering, starting it again");
            } else {
                p.terminate()
            }
        }
        ensure!(
            fingerprint(&self.path)? == self.file,
            "插件文件已更换，等待重新装载"
        );
        let worker = if self.callbacks.process {
            Process::spawn(&self.path, &[], Some(self.callbacks.clone()))?
        } else {
            let program = std::env::current_exe()?;
            Process::spawn(
                &program,
                &["--internal-native-worker".as_ref(), self.path.as_os_str()],
                Some(self.callbacks.clone()),
            )?
        };
        for (idx, (method, bytes)) in s.replay.iter().enumerate() {
            let reply = self
                .exchange(&worker, method, bytes, 40, &|| true)
                .map_err(|_| anyhow::anyhow!("插件初始化失败"))?;
            let expected = &s.catalog.rows[idx].1;
            if method.to_bytes() == b"plugin.register" {
                if self.callbacks.process {
                    super::check_version(&reply)?;
                }
                ensure!(
                    reply["capabilities"] == expected["capabilities"]
                        && reply["schema_version"] == expected["schema_version"],
                    "插件能力发生变化"
                );
            } else if method.to_bytes() == b"executor.identifier" {
                ensure!(
                    reply["identifier"] == expected["identifier"],
                    "插件身份发生变化"
                );
            }
        }
        s.starts += 1;
        s.process = Some(worker.clone());
        Ok(worker)
    }
    // A login can outlive the channel idle timeout.
    pub(super) fn pin(&self) -> Result<Arc<Process>> {
        self.acquire(&mut self.state.lock().unwrap())
    }
    /// Asks this worker, which alone knows the login it began.
    pub(super) fn ask(&self, worker: &Process, method: &CStr, value: &Value) -> std::result::Result<Value, Failure> {
        let bytes = serde_json::to_vec(value).map_err(|_| Failure::invalid())?;
        self.exchange(worker, method, bytes, 90, &|| true)
    }
    pub fn snapshot(&self) -> (Option<u32>, u64, u64) {
        let Ok(s) = self.state.try_lock() else {
            return (None, 0, 0);
        };
        if let Some(p) = s.process.as_ref().filter(|p| p.alive()) {
            (Some(p.pid()), p.idle(), s.starts)
        } else {
            (None, 0, s.starts)
        }
    }
    pub fn reap(&self, seconds: u64) {
        let Ok(mut s) = self.state.try_lock() else {
            return;
        };
        if let Some(p) = s.process.as_ref() {
            if !p.alive() {
                s.process.take();
                return;
            }
            if Arc::strong_count(p) > 1
                || !p.idle_for(seconds)
                || !self.callbacks.streams.lock().unwrap().is_empty()
            {
                return;
            }
            if let Some(p) = s.process.take() {
                p.stop()
            }
        }
    }
    pub fn call(&self, method: &'static CStr, value: Value) -> std::result::Result<Value, Failure> {
        if !matches!(
            method.to_bytes(),
            b"plugin.register" | b"executor.identifier" | b"model.static" | b"model.register"
        ) {
            return self.call_sized(method, value, 128, None, false);
        }
        let bytes = serde_json::to_vec(&value).map_err(|_| Failure::invalid())?;
        let mut state = self.state.lock().unwrap();
        if state.replay.is_empty() {
            let mut d = Digest::new(&SHA256);
            d.update(&self.file);
            d.update(&bytes);
            let identity = d.finish().as_ref().to_vec();
            if state.catalog.identity != identity {
                state.catalog = Catalog {
                    identity,
                    rows: vec![],
                };
            }
        }
        let i = state.replay.len();
        let reply = if let Some((name, v)) = state
            .catalog
            .rows
            .get(i)
            .filter(|(n, _)| n.as_bytes() == method.to_bytes())
        {
            let _ = name;
            v.clone()
        } else {
            state.catalog.rows.truncate(i);
            let p = self.acquire(&mut state).map_err(|_| Failure::invalid())?;
            let v = self.exchange(&p, method, &bytes, 40, &|| true)?;
            state
                .catalog
                .rows
                .push((method.to_string_lossy().into_owned(), v.clone()));
            let store = &self.callbacks.store;
            if crate::gateway::json_size(&state.catalog, 4 * 1024 * 1024).is_some() {
                store
                    .connect()
                    .and_then(|db| crate::cpa::write_slot(store, &db, &self.slot, &state.catalog))
                    .map_err(|_| Failure::invalid())?;
            }
            v
        };
        state.replay.push((method, bytes));
        Ok(reply)
    }
    pub fn call_sized(
        &self,
        method: &CStr,
        value: impl serde::Serialize,
        capacity: usize,
        // The operation this belongs to. Its end means that the client has left.
        owner: Option<&str>,
        stream: bool,
    ) -> std::result::Result<Value, Failure> {
        let mut bytes = Vec::with_capacity(capacity.min(MAX_RPC));
        serde_json::to_writer(&mut bytes, &value).map_err(|_| Failure::invalid())?;
        drop(value);
        if bytes.len() > MAX_RPC {
            return Err(Failure {
                status: 413,
                busy: false,
                quota: false,
                message: None,
                said: None,
                reason: None,
                submitted: false,
                retry: None,
            });
        }
        let worker = self
            .acquire(&mut self.state.lock().unwrap())
            .inspect_err(|e| {
                if self.callbacks.check.is_some() {
                    super::check::note(&format!("插件没有启动：{e:#}"));
                }
            })
            .map_err(|_| Failure {
                status: 503,
                busy: false,
                quota: false,
                message: None,
                said: None,
                reason: None,
                submitted: false,
                retry: Some(2),
            })?;
        if let Some(id) = owner.filter(|_| stream) {
            worker.register(id, &self.callbacks);
        }
        self.exchange(
            &worker,
            method,
            bytes,
            if method.to_bytes().starts_with(b"executor.") {
                3610
            } else {
                90
            },
            &|| owner.is_none_or(|id| self.callbacks.http.active(id)),
        )
    }
}
impl Drop for Native {
    fn drop(&mut self) {
        if let Some(p) = self.state.get_mut().unwrap().process.take() {
            p.stop();
        }
    }
}
