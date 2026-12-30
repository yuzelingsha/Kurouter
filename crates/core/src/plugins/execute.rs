use super::*;
use serde::ser::SerializeMap;

// The CPA ABI requires both fields even for a native request. Encode directly
// into the RPC buffer, sharing the source when no conversion was necessary.
struct Encoded<'a>(&'a [u8]);
impl Serialize for Encoded<'_> {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        serializer.collect_str(&base64::display::Base64Display::new(self.0, &STANDARD))
    }
}
struct Invocation {
    fields: Value,
    payload: Vec<u8>,
    original: Option<Vec<u8>>,
    used: Arc<std::sync::OnceLock<u64>>,
}
impl Serialize for Invocation {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        let fields = self.fields.as_object().expect("executor fields");
        let mut map = serializer.serialize_map(Some(fields.len() + 2))?;
        for (key, value) in fields {
            map.serialize_entry(key, value)?;
        }
        map.serialize_entry("Payload", &Encoded(&self.payload))?;
        map.serialize_entry(
            "OriginalRequest",
            &Encoded(self.original.as_deref().unwrap_or(&self.payload)),
        )?;
        map.end()
    }
}

static RPC_BYTES: Semaphore = Semaphore::const_new(2 * MAX_RPC);

impl Plugin {
    fn credential<T>(&self, name: &str, read: impl FnOnce(&Credential) -> T) -> Result<Option<T>> {
        if name == "static" && !self.needs_auth && !self.models.is_empty() {
            return Ok(None);
        }
        self.native
            .callbacks
            .auth
            .read()
            .unwrap()
            .accounts
            .iter()
            .find(|a| {
                a.name == name && !a.disabled && !a.blocked && a.overlay["source_missing"] != true
            })
            .map(read)
            .map(Some)
            .context("插件账号已变更")
    }
    fn payload(&self, data: &mut Value, name: &str) -> Result<Option<u64>> {
        let Some(auth) = self.credential(name, |c| c.for_plugin(self.no_refresh))? else {
            return Ok(None);
        };
        ensure!(!auth.expired(), "插件访问授权已过期");
        data["AuthID"] = auth.identity().into();
        data["StorageJSON"] = auth.encoded().into();
        data["AuthMetadata"] = auth.meta().clone();
        data["AuthAttributes"] = auth.attrs();
        // A busy account must eventually learn about catalog changes even if
        // the upstream does not rotate its grant. Never wake an idle worker.
        if self.features.refresh_models
            && !auth.catalog_pending
            && (auth.overlay["discover_on_use"] == true
                || crate::oauth::unix_time().saturating_sub(auth.catalog_checked_at) >= 1800)
        {
            let mut vault = self.native.callbacks.auth.write().unwrap();
            if let Some(c) = vault
                .accounts
                .iter_mut()
                .find(|a| a.name == name && a.generation == auth.generation)
            {
                c.catalog_pending = true;
                c.overlay["discover_on_use"] = false.into();
            }
        }
        Ok(Some(auth.generation))
    }
    fn invoke(
        &self,
        mut data: Invocation,
        name: &str,
        budget: tokio::sync::SemaphorePermit<'static>,
        stream: bool,
    ) -> std::result::Result<Value, Failure> {
        let cb = &self.native.callbacks;
        let io = || Failure {
            busy: false,
            status: 503,
            quota: false,
            message: None,
            said: None,
            reason: None,
            retry: None,
            submitted: false,
        };
        let owner = data.fields["host_callback_id"]
            .as_str()
            .ok_or_else(io)?
            .to_owned();
        if !cb.http.active(&owner) {
            return Err(io());
        }
        {
            if let Some((true, generation)) = self
                .credential(name, |c| {
                    (
                        !c.observing(self.no_refresh) && (c.due() || c.catalog_pending),
                        c.generation,
                    )
                })
                .map_err(|_| io())?
                && self.refresh_credential(name, generation, false).is_err()
            {
                // A refresh may be early. A still-valid grant may continue to
                // work, while an actual 401 below gets one recovery attempt.
                tracing::warn!(plugin=%self.id,"Plugin preemptive refresh unavailable");
            }
        }
        let method = if stream {
            c"executor.execute_stream"
        } else {
            c"executor.execute"
        };
        if let Some(generation) = self.payload(&mut data.fields, name).map_err(|_| io())? {
            let _ = data.used.set(generation);
        }
        if !cb.http.active(&owner) {
            return Err(io());
        }
        let size = crate::gateway::json_size(&data.fields, MAX_RPC).unwrap_or(0)
            + budget.num_permits()
            + 40;
        let reply = self
            .native
            .call_sized(method, data, size, Some(owner.as_str()), stream)?;
        drop(budget);
        if stream {
            let stream_id = owner;
            if let Some(chunks) = reply["chunks"].as_array().filter(|a| !a.is_empty()) {
                if let Some(s) = cb.finish(&stream_id) {
                    for chunk in chunks {
                        if !s.emit(chunk, false, cb.library_id()) {
                            return Ok(Value::Null);
                        }
                    }
                    s.emit(&json!({}), true, cb.library_id());
                }
            }
        }
        Ok(reply)
    }
}

impl Plugins {
    pub(crate) async fn recover_rejected(&self, p: &Provider, generation: u64) -> bool {
        let Some(id) = p.base_url.strip_prefix(PLUGIN) else {
            return false;
        };
        let Some(name) =
            p.id.strip_prefix(&format!("plugin:{id}:"))
                .map(String::from)
        else {
            return false;
        };
        let Some(plugin) = self.0.get(id).cloned() else {
            return false;
        };
        if plugin.features.exclusive || (plugin.no_refresh && !plugin.features.follows) {
            return false;
        }
        matches!(
            tokio::task::spawn_blocking(move || plugin.refresh_credential(&name, generation, true))
                .await,
            Ok(Ok(()))
        )
    }
    pub(crate) async fn execute(
        &self,
        p: &Provider,
        req: &Request,
        original: &Value,
        session: Option<&str>,
        used: Arc<std::sync::OnceLock<u64>>,
    ) -> Result<reqwest::Response> {
        self.execute_tracked(p, req, original, session, used, || {}).await
    }

    pub(crate) async fn execute_tracked(
        &self,
        p: &Provider,
        req: &Request,
        original: &Value,
        session: Option<&str>,
        used: Arc<std::sync::OnceLock<u64>>,
        on_dispatch: impl FnOnce() + Send,
    ) -> Result<reqwest::Response> {
        let id = p.base_url.strip_prefix(PLUGIN).context("插件标识无效")?;
        let plugin = self.0.get(id).cloned().context("插件未载入")?;
        let Ok(permit) = plugin.slots.clone().try_acquire_owned() else {
            return Ok(busy());
        };
        let name =
            p.id.strip_prefix(&format!("plugin:{id}:"))
                .context("插件账号无效")?
                .to_owned();
        let protocol = req.protocol;
        let format = &plugin
            .formats
            .iter()
            .find(|(p, _)| *p == protocol)
            .context("插件协议不可用")?
            .1;
        let same = protocol != Protocol::Gemini && std::ptr::eq(&req.payload, original);
        let payload = if protocol == Protocol::Gemini {
            let fields: BTreeMap<_, _> = req
                .payload
                .as_object()
                .context("缺少请求字段")?
                .iter()
                .filter(|(k, _)| !matches!(k.as_str(), "model" | "stream"))
                .collect();
            serde_json::to_vec(&fields)?
        } else {
            serde_json::to_vec(&req.payload)?
        };
        let original = if same {
            None
        } else {
            Some(serde_json::to_vec(original)?)
        };
        let encoded = (payload.len().div_ceil(3)
            + original.as_ref().unwrap_or(&payload).len().div_ceil(3))
            * 4;
        if encoded > MAX_RPC {
            return Ok(rejected(413, None));
        }
        let Ok(budget) = RPC_BYTES.try_acquire_many(encoded as u32) else {
            return Ok(busy());
        };
        let headers = session
            .map(|s| json!({"X-Session-Id":[s]}))
            .unwrap_or_else(|| json!({}));
        let fields = json!({"AuthID":name,"AuthProvider":id,"StorageJSON":"","AuthMetadata":{},"AuthAttributes":{},
            "Model":req.model,"Format":format,"SourceFormat":format,
            "Stream":req.stream,"Metadata":{},"Headers":headers,"Query":{}});
        let mut data = Invocation {
            used,
            fields,
            payload,
            original,
        };
        if !req.stream {
            // The waiter owns the callback lifetime. Dropping a JoinHandle
            // cannot stop native code, but it must close its host HTTP work.
            let scope = plugin.native.callbacks.http.scope()?;
            data.fields["host_callback_id"] = scope.id.clone().into();
            let worker = plugin.clone();
            on_dispatch();
            let result = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                worker.invoke(data, &name, budget, false)
            })
            .await?;
            drop(scope);
            let reply = match result {
                Ok(r) => r,
                Err(e) if e.busy => return Ok(busy()),
                Err(e) => {
                    let mut r = answer(e.status, e.retry, json!({"error": {"message": e.said}}));
                    if e.quota {
                        r.headers_mut()
                            .insert("x-kurouter-insufficient-quota", "1".parse().unwrap());
                    }
                    if e.submitted {
                        r.headers_mut()
                            .insert("x-kurouter-submitted", "1".parse().unwrap());
                    }
                    return Ok(r);
                }
            };
            let body = reply["Payload"]
                .as_str()
                .and_then(|s| STANDARD.decode(s).ok());
            let Some(body) = body else {
                let mut r = rejected(502, None);
                r.headers_mut()
                    .insert("x-kurouter-submitted", "1".parse().unwrap());
                return Ok(r);
            };
            return Ok(Response::builder()
                .header("content-type", "application/json")
                .body(reqwest::Body::from(body))?
                .into());
        }
        let stream_id = random_id(16)?;
        data.fields["stream_id"] = stream_id.clone().into();
        data.fields["host_callback_id"] = stream_id.clone().into();
        let (tx, mut rx) = mpsc::channel(4);
        let cb = &plugin.native.callbacks;
        cb.http.begin(&stream_id);
        let slot = Arc::new(permit);
        cb.streams.lock().unwrap().insert(
            stream_id.clone(),
            Arc::new(Stream::new(tx, slot.clone(), protocol)),
        );
        let guard = StreamGuard {
            plugin: plugin.clone(),
            id: stream_id.clone(),
        };
        on_dispatch();
        tokio::task::spawn_blocking(move || {
            let _slot = slot;
            if let Err(error) = plugin.invoke(data, &name, budget, true) {
                if let Some(s) = plugin.native.callbacks.finish(&stream_id) {
                    s.fail(error);
                }
            }
        });
        let body = reqwest::Body::wrap_stream(async_stream::stream! {
            let _guard=guard;
            while let Some(frame)=rx.recv().await{yield Ok::<Bytes,std::io::Error>(frame)}
        });
        Ok(Response::builder()
            .header("content-type", "text/event-stream")
            .body(body)?
            .into())
    }
}
struct StreamGuard {
    plugin: Arc<Plugin>,
    id: String,
}
impl Drop for StreamGuard {
    fn drop(&mut self) {
        // Stop host HTTP work and release the sender even if the plugin never closes.
        self.plugin.native.callbacks.finish(&self.id);
    }
}
fn busy() -> reqwest::Response {
    let mut response = rejected(503, Some(1));
    response
        .headers_mut()
        .insert("x-kurouter-busy", "1".parse().unwrap());
    response
}
fn rejected(status: u16, retry: Option<u64>) -> reqwest::Response {
    answer(status, retry, Value::Null)
}
fn answer(status: u16, retry: Option<u64>, body: Value) -> reqwest::Response {
    let mut builder = Response::builder().status(status);
    if let Some(n) = retry {
        builder = builder.header("retry-after", n)
    }
    builder
        .body(reqwest::Body::from(body.to_string()))
        .unwrap()
        .into()
}
