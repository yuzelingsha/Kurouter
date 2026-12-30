// MIT License
//
// Copyright (c) 2026 Kurouter contributors
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all
// copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
// SOFTWARE.

//! Standalone Kurouter process plugin. Only the reader thread owns stdin.
//! Handlers can call the host synchronously, including while emitting a stream.
use base64::{Engine, engine::general_purpose::STANDARD};
pub use serde_json::{Value, json};
use std::{
    collections::HashMap,
    io::{self, Read, Write},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU64, AtomicUsize, Ordering},
        mpsc,
    },
    time::Duration,
};

const MAX_RPC: usize = 96 * 1024 * 1024;
const LIMIT: usize = 128;

#[derive(Clone, Copy, Debug)]
pub struct Error {
    pub code: &'static str,
    pub status: u16,
    pub retry_after: Option<u64>,
}
pub type Result<T> = std::result::Result<T, Error>;
impl Error {
    pub const fn new(code: &'static str, status: u16) -> Self {
        Self {
            code,
            status,
            retry_after: None,
        }
    }
    /// Pass seconds only if the service named them, nothing is sent until they are over.
    pub fn rate_limit(seconds: impl Into<Option<u64>>) -> Self {
        Self {
            retry_after: seconds.into(),
            ..Self::new("rate_limit", 429)
        }
    }
    pub fn quota(seconds: u64) -> Self {
        Self {
            retry_after: Some(seconds),
            ..Self::new("insufficient_quota", 429)
        }
    }
    pub fn unauthorized() -> Self {
        Self::new("unauthorized", 401)
    }
}
const FAILED: Error = Error::new("request_scoped", 502);
const UNSUPPORTED: Error = Error::new("unsupported", 400);

pub fn encode(value: &Value) -> String {
    STANDARD.encode(value.to_string())
}
pub fn decode(value: &Value) -> Result<Vec<u8>> {
    STANDARD
        .decode(value.as_str().ok_or(FAILED)?)
        .map_err(|_| FAILED)
}
fn unpack(value: &Value) -> Result<Value> {
    serde_json::from_slice(&decode(value)?).map_err(|_| FAILED)
}
pub fn auth(storage: &Value, identity: &str) -> Value {
    json!({"ID":identity,"StorageJSON":encode(storage)})
}
pub fn model_list(names: Vec<String>) -> Value {
    json!({"Models":names.into_iter().map(|id| json!({"ID":id})).collect::<Vec<_>>()})
}

/// One value of an account card.
pub fn field(label: &str, value: &str, unit: &str) -> Value {
    json!({"label":label,"value":value,"unit":unit})
}

pub trait Plugin: Send + Sync + 'static {
    fn id(&self) -> &str;
    fn models(&self, ctx: &Context) -> Result<Vec<String>>;
    fn execute(&self, ctx: &Context) -> Result<Value>;
    fn stream(&self, ctx: &Context) -> Result<()>;
    fn formats(&self) -> &[&str] {
        &["openai"]
    }
    /// Some("static"), Some("account") or Some("both") enables account handling.
    fn account_scope(&self) -> Option<&str> {
        None
    }
    fn models_for_auth(&self, ctx: &Context) -> Result<Value> {
        self.models(ctx).map(model_list)
    }
    fn parse(&self, _ctx: &Context) -> Result<Value> {
        Err(UNSUPPORTED)
    }
    fn refresh(&self, _ctx: &Context) -> Result<Value> {
        Err(UNSUPPORTED)
    }
    fn login_start(&self, _ctx: &Context) -> Result<Value> {
        Err(UNSUPPORTED)
    }
    fn login_poll(&self, _ctx: &Context) -> Result<Value> {
        Err(UNSUPPORTED)
    }
    /// Declarations for the manager, merged into the capabilities, such as
    /// `{"auth_login":true,"account_status":true,"account_actions":[…]}`.
    fn features(&self) -> Value {
        json!({})
    }
    /// Returns `{"Fields":[…]}`, see `field`.
    fn account_status(&self, _ctx: &Context) -> Result<Value> {
        Err(UNSUPPORTED)
    }
    /// `action` is one of the declared account_actions.
    fn account_action(&self, _ctx: &Context, _action: &str) -> Result<Value> {
        Err(UNSUPPORTED)
    }
    fn close(&self) {}
}

pub struct Context<'a> {
    peer: &'a Peer,
    pub fields: Value,
    pub config: &'a Value,
    pub auth: Value,
    pub payload: Value,
}
impl Context<'_> {
    pub fn model(&self) -> &str {
        self.fields["Model"].as_str().unwrap_or_default()
    }
    pub fn original(&self) -> Result<Value> {
        unpack(&self.fields["OriginalRequest"])
    }
    pub fn call(&self, method: &str, mut params: Value) -> Result<Value> {
        if let Some(owner) = self.fields.get("host_callback_id") {
            params["host_callback_id"] = owner.clone();
        }
        self.peer.call(method, params)
    }
    pub fn emit(&self, value: &Value) -> Result<()> {
        self.emit_bytes(value.to_string().as_bytes())
    }
    pub fn emit_bytes(&self, data: &[u8]) -> Result<()> {
        self.call(
            "host.stream.emit",
            json!({"stream_id":self.fields["stream_id"],
            "payload":STANDARD.encode(data)}),
        )
        .map(|_| ())
    }
    pub fn http(
        &self,
        method: &str,
        url: &str,
        headers: Value,
        body: &[u8],
    ) -> Result<(u16, Value, Vec<u8>)> {
        let mut reply = self.call(
            "host.http.do",
            json!({"request":{"Method":method,"URL":url,
            "Headers":headers,"Body":STANDARD.encode(body)}}),
        )?;
        Ok((
            reply["StatusCode"].as_u64().ok_or(FAILED)? as u16,
            reply["Headers"].take(),
            decode(&reply["Body"])?,
        ))
    }
    pub fn http_stream(
        &self,
        method: &str,
        url: &str,
        headers: Value,
        body: &[u8],
    ) -> Result<HttpStream<'_>> {
        let mut r = self.call(
            "host.http.do_stream",
            json!({"request":{"Method":method,"URL":url,
            "Headers":headers,"Body":STANDARD.encode(body)}}),
        )?;
        Ok(HttpStream {
            status: r["status_code"].as_u64().ok_or(FAILED)? as u16,
            headers: r["headers"].take(),
            peer: self.peer,
            id: Some(r["stream_id"].as_str().ok_or(FAILED)?.into()),
        })
    }
}

pub struct HttpStream<'a> {
    pub status: u16,
    pub headers: Value,
    peer: &'a Peer,
    id: Option<String>,
}
impl Iterator for HttpStream<'_> {
    type Item = Result<Vec<u8>>;
    fn next(&mut self) -> Option<Self::Item> {
        let id = self.id.as_ref()?;
        match self
            .peer
            .call("host.http.stream_read", json!({"stream_id":id}))
        {
            Ok(r) if r["done"] == true => {
                self.id = None;
                (!r["error"].is_null()).then_some(Err(Error::new("stream_truncated", 502)))
            }
            Ok(r) => Some(decode(&r["payload"])),
            Err(e) => {
                self.id = None;
                Some(Err(e))
            }
        }
    }
}
impl Drop for HttpStream<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            let _ = self
                .peer
                .call("host.http.stream_close", json!({"stream_id":id}));
        }
    }
}

#[derive(Default)]
struct Peer {
    config: OnceLock<Value>,
    waiting: Mutex<HashMap<u64, mpsc::SyncSender<Vec<u8>>>>,
    serial: AtomicU64,
    busy: AtomicUsize,
}
impl Peer {
    fn send(id: u64, method: &[u8], data: &[u8]) -> io::Result<()> {
        if data.len() > MAX_RPC || method.len() > 256 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut out = io::stdout().lock();
        out.write_all(&id.to_be_bytes())?;
        out.write_all(&(method.len() as u16).to_be_bytes())?;
        out.write_all(&(data.len() as u32).to_be_bytes())?;
        out.write_all(method)?;
        out.write_all(data)?;
        out.flush()
    }
    fn call(&self, method: &str, params: Value) -> Result<Value> {
        let key = self.serial.fetch_add(1, Ordering::Relaxed) + 1;
        let (tx, rx) = mpsc::sync_channel(1);
        {
            let mut map = self.waiting.lock().unwrap();
            if map.len() >= LIMIT || method.is_empty() {
                return Err(FAILED);
            }
            map.insert(key, tx);
        }
        let reply = Self::send(key, method.as_bytes(), params.to_string().as_bytes())
            .ok()
            .and_then(|()| rx.recv_timeout(Duration::from_secs(3610)).ok());
        self.waiting.lock().unwrap().remove(&key);
        let mut v: Value = serde_json::from_slice(&reply.ok_or(FAILED)?).map_err(|_| FAILED)?;
        if v["ok"] != true {
            return Err(FAILED);
        }
        Ok(v["result"].take())
    }
    fn dispatch(&self, plugin: &dyn Plugin, method: &[u8], body: &[u8]) -> Result<Value> {
        let fields: Value = serde_json::from_slice(body).map_err(|_| FAILED)?;
        if method == b"plugin.register" {
            if fields["protocol_version"] != 1 || fields["schema_version"] != 10 {
                return Err(Error::new("incompatible_version", 400));
            }
            self.config
                .set(unpack(&fields["config_yaml"])?)
                .map_err(|_| FAILED)?;
            let mut capabilities = json!({"executor":true,"model_provider":true,
                "auth_provider":plugin.account_scope().is_some(),"executor_model_scope":plugin.account_scope(),
                "executor_input_formats":plugin.formats(),"executor_output_formats":plugin.formats()});
            for (name, value) in plugin.features().as_object().into_iter().flatten() {
                capabilities[name] = value.clone();
            }
            return Ok(json!({"protocol_version":1,"schema_version":10,"metadata":{},"capabilities":capabilities}));
        }
        let ctx = Context {
            peer: self,
            config: self.config.get().ok_or(FAILED)?,
            auth: fields
                .get("StorageJSON")
                .or_else(|| fields.get("RawJSON"))
                .filter(|v| *v != "")
                .map(unpack)
                .transpose()?
                .unwrap_or_default(),
            payload: fields
                .get("Payload")
                .map(unpack)
                .transpose()?
                .unwrap_or_default(),
            fields,
        };
        match method {
            b"executor.identifier" => Ok(json!({"identifier":plugin.id()})),
            b"model.static" | b"model.register" => plugin.models(&ctx).map(model_list),
            b"model.for_auth" => plugin.models_for_auth(&ctx),
            b"auth.parse" => plugin.parse(&ctx),
            b"auth.refresh" => plugin.refresh(&ctx),
            b"auth.login.start" => plugin.login_start(&ctx),
            b"auth.login.poll" => plugin.login_poll(&ctx),
            b"account.status" => plugin.account_status(&ctx),
            b"account.action" => plugin.account_action(&ctx, ctx.fields["Action"].as_str().unwrap_or_default()),
            b"executor.execute" => Ok(json!({"Payload":encode(&plugin.execute(&ctx)?)})),
            b"executor.execute_stream" => {
                plugin.stream(&ctx)?;
                ctx.call(
                    "host.stream.close",
                    json!({"stream_id":ctx.fields["stream_id"]}),
                )?;
                Ok(json!({}))
            }
            _ => Err(UNSUPPORTED),
        }
    }
}

fn packet(result: Result<Value>) -> Vec<u8> {
    let (status, reply) = match result {
        Ok(v) => (0, json!({"ok":true,"result":v})),
        Err(e) => (
            1,
            json!({"ok":false,"error":{"code":e.code,"http_status":e.status,
            "retry_after_seconds":e.retry_after}}),
        ),
    };
    let mut buf = vec![status];
    serde_json::to_writer(&mut buf, &reply).expect("JSON value");
    if buf.len() > MAX_RPC {
        return packet(Err(Error::new("request_scoped", 413)));
    }
    buf
}

pub fn run(plugin: impl Plugin) -> io::Result<()> {
    std::panic::set_hook(Box::new(|_| eprintln!("panicked")));
    let peer = Arc::new(Peer::default());
    let plugin = Arc::new(plugin);
    let mut input = io::stdin().lock();
    let mut header = [0; 14];
    while input.read_exact(&mut header).is_ok() {
        let id = u64::from_be_bytes(header[..8].try_into().unwrap());
        let m = u16::from_be_bytes(header[8..10].try_into().unwrap()) as usize;
        let n = u32::from_be_bytes(header[10..].try_into().unwrap()) as usize;
        if m > 256 || n > MAX_RPC {
            break;
        }
        let mut name = vec![0; m];
        let mut data = vec![0; n];
        if input.read_exact(&mut name).is_err()
            || input.read_exact(&mut data).is_err()
            || name == b"__close"
        {
            break;
        }
        if m == 0 {
            if let Some(tx) = peer.waiting.lock().unwrap().remove(&id) {
                let _ = tx.send(data);
            }
            continue;
        }
        if peer.busy.fetch_add(1, Ordering::AcqRel) >= LIMIT {
            break;
        }
        let rpc = peer.clone();
        let handler = plugin.clone();
        std::thread::Builder::new().spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                rpc.dispatch(handler.as_ref(), &name, &data)
            }))
            .unwrap_or(Err(FAILED));
            let _ = Peer::send(id, &[], &packet(result));
            rpc.busy.fetch_sub(1, Ordering::AcqRel);
        })?;
    }
    peer.waiting.lock().unwrap().clear();
    plugin.close();
    Ok(())
}
