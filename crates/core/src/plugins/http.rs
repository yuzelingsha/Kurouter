//! CPA host HTTP callbacks are available only while the matching registered
//! operation is live. Never relay a downstream credential or reflect errors.
use super::*;
use reqwest::{Method, Url};
use std::{collections::BTreeMap, time::Duration};
use tokio_util::sync::CancellationToken;

struct Operation {
    owner: String,
    cancel: CancellationToken,
    claimed: bool,
    response: Option<Arc<tokio::sync::Mutex<Reader>>>,
}
struct Reader {
    response: reqwest::Response,
    chunk: Bytes,
}
#[derive(Default)]
struct Registry {
    owners: HashSet<String>,
    fallbacks: HashSet<String>,
    operations: HashMap<String, Operation>,
}
pub(super) struct Http {
    rt: tokio::runtime::Handle,
    client: reqwest::Client,
    offline: bool,
    registry: Mutex<Registry>,
}
pub(super) struct Scope<'a> {
    http: &'a Http,
    pub id: String,
}
impl Drop for Scope<'_> {
    fn drop(&mut self) {
        self.http.end(&self.id)
    }
}
impl Http {
    pub fn new(proxy: &str, offline: bool) -> Result<Self> {
        Ok(Self {
            rt: tokio::runtime::Handle::try_current()?,
            client: crate::gateway::http_client_for(proxy)?,
            offline,
            registry: Default::default(),
        })
    }
    pub fn active(&self, id: &str) -> bool {
        self.registry.lock().unwrap().owners.contains(id)
    }
    pub fn begin(&self, id: &str) {
        self.registry.lock().unwrap().owners.insert(id.into());
    }
    pub fn scope(&self) -> Result<Scope<'_>> {
        let id = random_id(16)?;
        self.begin(&id);
        Ok(Scope { http: self, id })
    }
    pub fn fallback(&self, id: &str) {
        let mut r = self.registry.lock().unwrap();
        if r.owners.contains(id) {
            r.fallbacks.insert(id.to_owned());
        }
    }
    pub fn used_fallback(&self, id: &str) -> bool {
        self.registry.lock().unwrap().fallbacks.contains(id)
    }
    pub fn end(&self, id: &str) {
        let mut reg = self.registry.lock().unwrap();
        reg.owners.remove(id);
        reg.fallbacks.remove(id);
        reg.operations.retain(|_, op| {
            if op.owner == id {
                op.cancel.cancel();
                false
            } else {
                true
            }
        });
    }
    fn close(&self, id: &str, owner: Option<&str>) {
        let mut reg = self.registry.lock().unwrap();
        if reg
            .operations
            .get(id)
            .is_some_and(|op| owner.is_none_or(|o| op.owner == o))
        {
            if let Some(op) = reg.operations.remove(id) {
                op.cancel.cancel()
            }
        }
    }
    fn open(&self, owner: &str) -> Option<String> {
        let mut reg = self.registry.lock().unwrap();
        if !reg.owners.contains(owner) || reg.operations.len() >= 64 {
            return None;
        }
        let id = random_id(16).ok()?;
        reg.operations.insert(
            id.clone(),
            Operation {
                owner: owner.into(),
                cancel: CancellationToken::new(),
                claimed: false,
                response: None,
            },
        );
        Some(id)
    }
    pub fn receive(&self, method: &[u8], v: &Value) -> Option<Value> {
        let owner = v["host_callback_id"].as_str().unwrap_or_default();
        match method {
            b"host.http.operation_open" => Some(json!({"operation_id":self.open(owner)?})),
            b"host.http.cancel" => {
                self.close(v["operation_id"].as_str()?, Some(owner));
                Some(json!({}))
            }
            b"host.http.stream_close" => {
                self.close(v["stream_id"].as_str()?, None);
                Some(json!({}))
            }
            b"host.http.stream_read" => self.read(v["stream_id"].as_str()?),
            b"host.http.do" | b"host.http.do_stream" => {
                let id = match v["operation_id"].as_str().filter(|s| !s.is_empty()) {
                    Some(id) => id.to_owned(),
                    None => self.open(owner)?,
                };
                let cancel = {
                    let mut reg = self.registry.lock().unwrap();
                    let op = reg.operations.get_mut(&id)?;
                    if op.owner != owner || op.claimed {
                        return None;
                    }
                    op.claimed = true;
                    op.cancel.clone()
                };
                let stream = method == b"host.http.do_stream";
                let response = self.rt.block_on(async {
                    tokio::select! {
                        _=cancel.cancelled()=>None,
                        r=self.send(v,&id,stream)=>r
                    }
                });
                if !stream || response.is_none() {
                    self.close(&id, None)
                }
                response
            }
            _ => None,
        }
    }
    fn read(&self, id: &str) -> Option<Value> {
        let (reader, cancel) = {
            let reg = self.registry.lock().unwrap();
            let op = reg.operations.get(id)?;
            (op.response.clone()?, op.cancel.clone())
        };
        let chunk=self.rt.block_on(async{
            let mut reader=reader.lock().await;
            while reader.chunk.is_empty(){
                match tokio::select!{_=cancel.cancelled()=>return Err(()),r=reader.response.chunk()=>r} {
                    Ok(Some(next))=>reader.chunk=next,
                    Ok(None)=>return Ok(None),
                    Err(_)=>return Err(())
                }
            }
            let n=reader.chunk.len().min(32768);
            Ok(Some(reader.chunk.split_to(n)))
        });
        if !matches!(chunk, Ok(Some(_))) {
            self.close(id, None)
        }
        Some(match chunk {
            Ok(Some(data)) => json!({"payload":STANDARD.encode(data)}),
            Ok(None) => json!({"done":true}),
            Err(()) => json!({"done":true,"error":"upstream read failed"}),
        })
    }
    async fn send(&self, v: &Value, id: &str, stream: bool) -> Option<Value> {
        let req = v.get("request").filter(|q| q.is_object()).unwrap_or(v);
        let field = |name: &str, lower: &str| req.get(name).unwrap_or(&req[lower]);
        let url = Url::parse(field("URL", "url").as_str()?).ok()?;
        if !matches!(url.scheme(), "https" | "http")
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return None;
        }
        let method = field("Method", "method")
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or("GET")
            .parse::<Method>()
            .ok()?;
        let mut request = self
            .client
            .request(method, url)
            .timeout(Duration::from_secs(if stream { 1200 } else { 120 }));
        if req["wire_profile"]["http1_only"] == true || v["wire_profile"]["http1_only"] == true {
            request = request.version(reqwest::Version::HTTP_11);
        }
        if let Some(h) = field("Headers", "headers").as_object() {
            for (name, values) in h {
                if matches!(
                    name.to_ascii_lowercase().as_str(),
                    "host"
                        | "content-length"
                        | "transfer-encoding"
                        | "connection"
                        | "proxy-authorization"
                ) {
                    continue;
                }
                for value in values.as_array()? {
                    request = request.header(name.as_str(), value.as_str()?);
                }
            }
        }
        if let Some(body) = field("Body", "body").as_str() {
            request = request.body(STANDARD.decode(body).ok()?);
        }
        let mut response = if self.offline {
            super::check::offline_response(request.build().ok()?, stream)?
        } else {
            request.send().await.ok()?
        };
        let status = response.status().as_u16();
        let mut headers = BTreeMap::<String, Vec<String>>::new();
        for (name, value) in response.headers() {
            let name = name
                .as_str()
                .split('-')
                .map(|s| {
                    let mut c = s.chars();
                    c.next()
                        .map(|v| v.to_ascii_uppercase().to_string() + c.as_str())
                        .unwrap_or_default()
                })
                .collect::<Vec<_>>()
                .join("-");
            headers
                .entry(name)
                .or_default()
                .push(value.to_str().ok()?.into());
        }
        if stream {
            let mut reg = self.registry.lock().unwrap();
            let op = reg.operations.get_mut(id)?;
            op.response = Some(Arc::new(tokio::sync::Mutex::new(Reader {
                response,
                chunk: Bytes::new(),
            })));
            return Some(json!({"status_code":status,"headers":headers,"stream_id":id}));
        }
        let mut data = vec![];
        while let Some(chunk) = response.chunk().await.ok()? {
            if data.len() + chunk.len() > 16 * 1024 * 1024 {
                return None;
            }
            data.extend_from_slice(&chunk);
        }
        Some(json!({"StatusCode":status,"Headers":headers,"Body":STANDARD.encode(data)}))
    }
}
