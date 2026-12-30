//! The non-chat operations use the same admission, deadline, routing,
//! authentication, failover and usage accounting as ordinary requests.
use crate::{
    Protocol, Provider, Route,
    protocol::{ApiError, Request},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use bytes::Bytes;
use serde_json::{Value, json};

/// Agents send several requests at once. Let a short burst queue for the
/// blocking work, within the deadline of the request.
async fn slot(
    limit: &'static tokio::sync::Semaphore,
    deadline: tokio::time::Instant,
) -> Option<tokio::sync::SemaphorePermit<'static>> {
    let until = deadline.min(tokio::time::Instant::now() + std::time::Duration::from_secs(5));
    tokio::time::timeout_at(until, limit.acquire()).await.ok()?.ok()
}

/// Decode the same content encodings used by Codex. Limit both the HTTP
/// body and its decoded size. A short frame cannot claim an unbounded window.
pub(crate) async fn decode_body(
    raw: Bytes,
    headers: &axum::http::HeaderMap,
    limit: usize,
    p: Protocol,
    deadline: tokio::time::Instant,
) -> Result<Bytes, ApiError> {
    let mut values = headers.get_all("content-encoding").iter();
    let Some(value) = values.next() else {
        return Ok(raw);
    };
    let encoding = value.to_str().unwrap_or("").trim().to_ascii_lowercase();
    if values.next().is_some() || !matches!(encoding.as_str(), "identity" | "gzip" | "zstd") {
        return Err(ApiError::new(
            p,
            415,
            "invalid_request_error",
            "Unsupported Content-Encoding",
        ));
    }
    if encoding == "identity" {
        return Ok(raw);
    }
    // Detached blocking work can outlive a disconnected client. Bound the
    // number of decoder windows independently of HTTP admission.
    static DECODERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
    let slot = slot(&DECODERS, deadline)
        .await
        .ok_or_else(|| ApiError::new(p, 503, "overloaded_error", "Request decoders are busy"))?;
    tokio::task::spawn_blocking(move || {
        let _slot = slot;
        use std::io::Read;
        let bad = || {
            ApiError::new(
                p,
                400,
                "invalid_request_error",
                "Malformed compressed request",
            )
        };
        let mut bytes = Vec::with_capacity(raw.len().min(128 * 1024));
        let reader: Box<dyn Read + '_> = if encoding == "gzip" {
            Box::new(flate2::read::MultiGzDecoder::new(&raw[..]))
        } else {
            let mut stream = zstd::stream::read::Decoder::new(&raw[..]).map_err(|_| bad())?;
            stream.window_log_max(26).map_err(|_| bad())?;
            Box::new(stream)
        };
        reader
            .take(limit as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| bad())?;
        if bytes.len() > limit {
            return Err(ApiError::new(
                p,
                413,
                "invalid_request_error",
                "Decoded request exceeds the configured limit",
            ));
        }
        Ok(Bytes::from(bytes))
    })
    .await
    .map_err(|_| ApiError::new(p, 503, "api_error", "Cannot decode the request"))?
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Default)]
pub(crate) enum Operation {
    #[default]
    Inference,
    Compact,
    Count,
    Generate,
    Edit,
}
impl Operation {
    pub fn from_path(path: &str) -> Self {
        if path.ends_with("/responses/compact") {
            Self::Compact
        } else if path.ends_with("/messages/count_tokens") {
            Self::Count
        } else if path.ends_with("/images/generations") {
            Self::Generate
        } else if path.ends_with("/images/edits") {
            Self::Edit
        } else {
            Self::Inference
        }
    }
    pub fn suffix(self) -> &'static str {
        match self {
            Self::Compact => "responses/compact",
            Self::Count => "messages/count_tokens",
            Self::Generate => "images/generations",
            Self::Edit => "images/edits",
            Self::Inference => "",
        }
    }
    pub fn image(self) -> bool {
        matches!(self, Self::Generate | Self::Edit)
    }
    pub fn may_generate_images(self, request: &Request) -> bool {
        self.image()
            || (self == Self::Inference
                && request.protocol == Protocol::Responses
                && (request.payload["tool_choice"]["type"] == "image_generation"
                    || request.payload["tools"].as_array().is_some_and(|tools| {
                        tools.iter().any(|t| t["type"] == "image_generation")
                    })))
    }
    pub fn accepts(self, p: &Provider, r: &Route, image_route: bool) -> bool {
        // A CPA supplier's image flag is additive. Only dedicated model
        // families are excluded from text operations, including prefixed aliases.
        let dedicated = |name: &str| {
            let base = name.rsplit('/').next().unwrap_or(name).to_ascii_lowercase();
            base.starts_with("gpt-image-")
                || matches!(
                    base.as_str(),
                    "grok-imagine-image" | "grok-imagine-image-quality" | "grok-imagine-image-2.0"
                )
        };
        let dedicated_upstream = dedicated(&r.upstream_model);
        let image_only = dedicated_upstream || dedicated(&r.public_model);
        let img = image_route || dedicated_upstream;
        match self {
            Self::Inference | Self::Count => !image_only,
            Self::Compact => {
                !image_only
                    && !crate::plugins::is_plugin(p)
                    && p.supports_protocol(Protocol::Responses)
            }
            Self::Generate | Self::Edit => {
                !crate::plugins::is_plugin(p)
                    && if p.oauth_account.is_some() {
                        p.protocol == Protocol::Responses && img
                    } else {
                        p.supports_protocol(Protocol::Openai) && img
                    }
            }
        }
    }
    pub fn valid(self, v: &Value) -> bool {
        match self {
            Self::Compact => v["output"].is_array(),
            Self::Count => v["input_tokens"].is_u64(),
            Self::Generate | Self::Edit => v["data"].as_array().is_some_and(|a| !a.is_empty()),
            Self::Inference => false,
        }
    }
    pub fn parse(self, p: Protocol, mut v: Value) -> Result<Request, ApiError> {
        let bad = |msg| ApiError::new(p, 400, "invalid_request_error", msg);
        if self == Self::Inference {
            return Request::parse(p, v);
        }
        if !v.is_object() {
            return Err(bad("Expected a JSON object"));
        }
        if self.image() {
            if v.get("model").is_none() {
                v["model"] = "gpt-image-2".into()
            }
            if v.get("n")
                .is_some_and(|n| !matches!(n.as_u64(), Some(1..=10)))
            {
                return Err(bad("Expected an image count from 1 to 10"));
            }
            if !v["prompt"].as_str().is_some_and(|s| !s.trim().is_empty()) {
                return Err(bad("An image prompt is required"));
            }
            if self == Self::Edit
                && v["images"]
                    .as_array()
                    .is_none_or(|a| a.is_empty() || a.len() > 16)
            {
                return Err(bad("Provide 1 to 16 images"));
            }
            let model = v["model"]
                .as_str()
                .filter(|s| !s.is_empty() && s.len() <= 256)
                .ok_or_else(|| bad("Invalid image model"))?
                .to_string();
            let stream = match v.get("stream") {
                None => false,
                Some(Value::Bool(b)) => *b,
                _ => return Err(bad("Expected a boolean stream option")),
            };
            if !stream {
                v.as_object_mut().unwrap().remove("stream");
            }
            return Ok(Request {
                protocol: p,
                model,
                stream,
                tools: false,
                thinking: false,
                vision: self == Self::Edit,
                payload: v,
            });
        }
        if v.get("stream").is_some_and(|s| s != false) {
            return Err(bad("This endpoint does not stream"));
        }
        v.as_object_mut().unwrap().remove("stream");
        if self == Self::Count {
            v["max_tokens"] = 1.into()
        }
        let mut req = Request::parse(p, v)?;
        if self == Self::Count {
            req.payload.as_object_mut().unwrap().remove("max_tokens");
        }
        Ok(req)
    }

    pub async fn body(
        self,
        raw: Bytes,
        content_type: &str,
        p: Protocol,
    ) -> Result<Value, ApiError> {
        let bad = || {
            ApiError::new(
                p,
                400,
                "invalid_request_error",
                "Invalid image form or JSON payload",
            )
        };
        if self != Self::Edit
            || !content_type
                .to_ascii_lowercase()
                .starts_with("multipart/form-data")
        {
            return serde_json::from_slice(&raw).map_err(|_| bad());
        }
        let boundary = multer::parse_boundary(content_type).map_err(|_| bad())?;
        let mut form = multer::Multipart::new(
            futures_util::stream::once(async move { Ok::<_, std::io::Error>(raw) }),
            boundary,
        );
        let mut body = json!({});
        let mut images = vec![];
        let mut fields = 0;
        while let Some(field) = form.next_field().await.map_err(|_| bad())? {
            fields += 1;
            if fields > 64 {
                return Err(bad());
            }
            let key = field.name().ok_or_else(bad)?.to_owned();
            if matches!(key.as_str(), "image" | "image[]" | "mask") {
                let mime = field
                    .content_type()
                    .map(|m| m.essence_str())
                    .unwrap_or("")
                    .to_owned();
                let data = field.bytes().await.map_err(|_| bad())?;
                if data.is_empty() {
                    return Err(bad());
                }
                let mime = match mime.as_str() {
                    s @ ("image/jpeg" | "image/png" | "image/webp") => s,
                    "application/octet-stream" | "" if data.starts_with(b"\x89PNG\r\n\x1a\n") => {
                        "image/png"
                    }
                    "application/octet-stream" | "" if data.starts_with(b"\xff\xd8\xff") => {
                        "image/jpeg"
                    }
                    "application/octet-stream" | ""
                        if data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WEBP") =>
                    {
                        "image/webp"
                    }
                    _ => return Err(bad()),
                };
                let mut url = String::with_capacity(32 + data.len().div_ceil(3) * 4);
                url.push_str("data:");
                url.push_str(mime);
                url.push_str(";base64,");
                STANDARD.encode_string(data, &mut url);
                let mut encoded = json!({});
                encoded["image_url"] = Value::String(url);
                if key == "mask" {
                    if !body["mask"].is_null() {
                        return Err(bad());
                    }
                    body["mask"] = encoded
                } else {
                    images.push(encoded);
                }
            } else {
                if field.file_name().is_some() || key.len() > 128 || body.get(&key).is_some() {
                    return Err(bad());
                }
                let value = field.text().await.map_err(|_| bad())?;
                if matches!(key.as_str(), "mask[file_id]" | "mask[image_url]") {
                    if !body["mask"].is_null() || value.is_empty() {
                        return Err(bad());
                    }
                    body["mask"] = if key == "mask[file_id]" {
                        json!({"file_id":value})
                    } else {
                        json!({"image_url":value})
                    };
                    continue;
                }
                body[key.as_str()] = match key.as_str() {
                    "n" | "output_compression" | "partial_images" => {
                        value.parse::<u64>().map_err(|_| bad())?.into()
                    }
                    "stream" => value.parse::<bool>().map_err(|_| bad())?.into(),
                    _ => value.into(),
                };
            }
        }
        body["images"] = images.into();
        Ok(body)
    }
}

/// Re-encode a validated edit for a multipart-only Chat supplier. Codex
/// uses the same image references as JSON on its separate backend endpoint.
pub(crate) fn image_form(v: &Value, p: Protocol) -> Result<reqwest::multipart::Form, ApiError> {
    use reqwest::multipart::{Form, Part};
    let bad = || {
        ApiError::new(
            p,
            400,
            "invalid_request_error",
            "Unsupported multipart image part",
        )
    };
    let image = |v: &Value| -> Result<Part, ApiError> {
        let (mime, data) = v["image_url"]
            .as_str()
            .and_then(|s| s.strip_prefix("data:"))
            .and_then(|s| s.split_once(";base64,"))
            .ok_or_else(bad)?;
        let ext = match mime {
            "image/png" => "png",
            "image/jpeg" => "jpg",
            "image/webp" => "webp",
            _ => return Err(bad()),
        };
        Part::bytes(STANDARD.decode(data).map_err(|_| bad())?)
            .file_name(format!("image.{ext}"))
            .mime_str(mime)
            .map_err(|_| bad())
    };
    let mut form = Form::new();
    let images = v["images"].as_array().ok_or_else(bad)?;
    for item in images {
        form = form.part(
            if images.len() == 1 {
                "image"
            } else {
                "image[]"
            },
            image(item)?,
        );
    }
    for (k, x) in v.as_object().ok_or_else(bad)? {
        if k == "images" {
            continue;
        }
        if k == "mask" {
            if let Some(id) = x["file_id"].as_str() {
                form = form.text("mask[file_id]", id.to_owned());
            } else if let Some(url) = x["image_url"].as_str().filter(|s| !s.starts_with("data:")) {
                form = form.text("mask[image_url]", url.to_owned());
            } else {
                form = form.part("mask", image(x)?)
            }
        } else {
            form = form.text(
                k.clone(),
                x.as_str()
                    .map(String::from)
                    .unwrap_or_else(|| x.to_string()),
            );
        }
    }
    Ok(form)
}

// The o200k vocabulary is large. Share it during bursts, but leave no
// permanent strong reference in a process that rarely counts tokens.
struct Estimator {
    bpe: tiktoken_rs::CoreBPE,
    used: std::sync::Mutex<std::time::Instant>,
}
impl Estimator {
    fn get() -> Option<std::sync::Arc<Self>> {
        use std::sync::{Arc, Mutex, Weak};
        use std::time::{Duration, Instant};
        const IDLE: Duration = Duration::from_secs(60);
        static CACHE: Mutex<Weak<Estimator>> = Mutex::new(Weak::new());
        let mut cache = CACHE.lock().unwrap();
        if let Some(active) = cache.upgrade() {
            *active.used.lock().unwrap() = Instant::now();
            return Some(active);
        }
        let active = Arc::new(Self {
            bpe: tiktoken_rs::o200k_base().ok()?,
            used: Mutex::new(Instant::now()),
        });
        *cache = Arc::downgrade(&active);
        let keep = active.clone();
        tokio::spawn(async move {
            loop {
                let idle = keep.used.lock().unwrap().elapsed();
                if idle >= IDLE {
                    // Releasing the vocabulary can involve hundreds of
                    // thousands of allocations. Keep that off async workers.
                    tokio::task::spawn_blocking(move || {
                        drop(keep);
                        #[cfg(all(target_os = "linux", target_env = "gnu"))]
                        // SAFETY: glibc's thread-safe allocator accepts any pad.
                        unsafe {
                            libc::malloc_trim(0);
                        }
                    });
                    break;
                }
                tokio::time::sleep(IDLE - idle).await;
            }
        });
        Some(active)
    }
}

pub(crate) async fn estimate(
    payload: Value,
    deadline: tokio::time::Instant,
) -> Result<usize, ApiError> {
    // Limit CPU work even if the client disconnects. The wire response
    // distinguishes this estimate from a native Anthropic token count.
    static LIMIT: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
    let busy = || {
        ApiError::new(
            Protocol::Claude,
            503,
            "overloaded_error",
            "Local token estimator unavailable",
        )
    };
    let slot = slot(&LIMIT, deadline).await.ok_or_else(busy)?;
    tokio::task::spawn_blocking(move || {
        let _slot = slot;
        let size = crate::gateway::json_size(&payload, 4 * 1024 * 1024).ok_or_else(|| {
            ApiError::new(
                Protocol::Claude,
                413,
                "invalid_request_error",
                "Input too large for local estimation",
            )
        })?;
        let mut bytes = Vec::with_capacity(size);
        serde_json::to_writer(&mut bytes, &payload).map_err(|_| busy())?;
        drop(payload);
        let tokenizer = Estimator::get().ok_or_else(busy)?;
        let mut tail = std::str::from_utf8(&bytes).map_err(|_| busy())?;
        let mut tokens = 0;
        while !tail.is_empty() {
            let mut n = tail.len().min(4096);
            while !tail.is_char_boundary(n) {
                n -= 1
            }
            tokens += tokenizer.bpe.count_ordinary(&tail[..n]);
            tail = &tail[n..];
        }
        Ok(tokens)
    })
    .await
    .map_err(|_| busy())?
}
