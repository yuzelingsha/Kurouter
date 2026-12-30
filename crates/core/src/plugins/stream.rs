use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

/// One sequential decoder per executor stream. Both bare JSON chunks and
/// arbitrarily split SSE frames are legal. Never let a later close mask damage.
pub(super) struct Stream {
    tx: mpsc::Sender<Bytes>,
    decoder: Mutex<Decoder>,
    closed: AtomicBool,
    // Keep the slot until the executor has actually finished.
    _slot: Arc<tokio::sync::OwnedSemaphorePermit>,
}

struct Decoder {
    protocol: Protocol,
    pending: Vec<u8>,
    done: bool,
    seen: bool,
    choices: BTreeMap<u64, Choice>,
}

#[derive(Default)]
struct Choice {
    ended: bool,
    tools: bool,
}

impl Decoder {
    /// Closes what the service only ended with [DONE]. Other protocols need the reason.
    fn finish(&mut self) -> Option<Bytes> {
        let rows: Vec<_> = self.choices.iter().filter(|(_, c)| !c.ended).map(|(index, c)| {
            json!({"index":index,"delta":{},"finish_reason":if c.tools {"tool_calls"} else {"stop"}})
        }).collect();
        (!rows.is_empty()).then(|| Bytes::from(format!("data: {}\n\n", json!({"choices":rows}))))
    }
    fn event(&mut self, line: &[u8]) -> Option<Bytes> {
        let text = std::str::from_utf8(line).ok()?.trim();
        let data = if text.starts_with('{') {
            text.to_owned()
        } else {
            text.lines()
                .filter_map(|l| {
                    l.trim_end_matches('\r')
                        .strip_prefix("data:")
                        .map(str::trim_start)
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        if data.is_empty() {
            if !text.is_empty()
                && !text.lines().all(|l| {
                    l.is_empty()
                        || l.starts_with(':')
                        || l.starts_with("id:")
                        || l.starts_with("event:")
                        || l.starts_with("retry:")
                })
            {
                return None;
            }
            return Some(Bytes::new());
        }
        if data.trim() == "[DONE]" {
            self.done = true;
            return Some(Bytes::new());
        }
        if self.done {
            return None;
        }
        let chunk: Value = serde_json::from_str(&data).ok()?;
        if !chunk.is_object() {
            return None;
        }
        let kind = chunk["type"].as_str().unwrap_or("");
        if !chunk["error"].is_null() || matches!(kind, "error" | "response.failed") {
            let status = crate::sse::error_status(&chunk);
            self.done = true;
            self.seen = true;
            let mut used = crate::sse::Usage::default();
            used.observe(self.protocol, &chunk);
            let t = &used.tokens;
            let ran = [t.input, t.output, t.cache_read, t.cache_write].iter().flatten().any(|n| *n > 0);
            let usage = ["/usage", "/message/usage", "/response/usage"].iter().find_map(|k| chunk.pointer(k));
            // Some only tell the total.
            let ran = ran || usage.and_then(|u| u["total_tokens"].as_u64()).is_some_and(|n| n > 0);
            return Some(failure_event(Failure {
                busy: false,
                status,
                quota: chunk["error"]["code"] == "insufficient_quota",
                message: None,
                said: chunk["error"]["message"].as_str().map(|s| s.chars().take(1000).collect()),
                reason: None,
                retry: None,
                // Tokens were counted, so it did run. Asking again would be charged again.
                submitted: ran,
            }, usage));
        }
        let tag = match self.protocol {
            Protocol::Openai => {
                if !chunk["choices"].is_array() && !chunk["usage"].is_object() {
                    return None;
                }
                for part in chunk["choices"].as_array().into_iter().flatten() {
                    self.seen = true;
                    let index = part["index"].as_u64().unwrap_or_default();
                    if self.choices.len() >= 128 && !self.choices.contains_key(&index) {
                        return None;
                    }
                    // A usage block may follow and repeat the index without a reason.
                    let choice = self.choices.entry(index).or_default();
                    choice.ended |= part["finish_reason"].as_str().is_some_and(|r| !r.is_empty());
                    choice.tools |= part["delta"]["tool_calls"].as_array().is_some_and(|a| !a.is_empty());
                }
                String::new()
            }
            Protocol::Claude | Protocol::Responses => {
                if kind.is_empty()
                    || kind.len() > 128
                    || !kind
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                {
                    return None;
                }
                self.seen |= matches!(
                    kind,
                    "message_start"
                        | "content_block_start"
                        | "response.created"
                        | "response.completed"
                        | "response.incomplete"
                );
                self.done = match self.protocol {
                    Protocol::Claude => kind == "message_stop",
                    _ => matches!(kind, "response.completed" | "response.incomplete"),
                };
                format!("event: {kind}\n")
            }
            Protocol::Gemini => {
                self.seen |=
                    chunk["candidates"].is_array() || chunk["response"]["candidates"].is_array();
                String::new()
            }
        };
        let wire = Bytes::from(format!("{tag}data: {chunk}\n\n"));
        (wire.len() <= MAX_FRAME).then_some(wire)
    }
    fn push(&mut self, raw: &[u8], end: bool) -> Option<Vec<Bytes>> {
        if raw.len() > 16 * 1024 * 1024 {
            return None;
        }
        if self.pending.is_empty() && raw.iter().find(|c| !c.is_ascii_whitespace()) == Some(&b'{') {
            return Some(vec![self.event(raw)?]);
        }
        if raw == b"[DONE]" && self.pending.is_empty() {
            self.done = true;
            return Some(vec![]);
        }
        // Only a trailing LF or LF-CR can begin a separator across chunks.
        // Do not copy or rescan a large unfinished event on each callback.
        let mut buf = std::mem::take(&mut self.pending);
        let mut scan = buf.len().saturating_sub(2);
        buf.extend_from_slice(raw);
        let mut out = Vec::new();
        let mut start = 0;
        while let Some(n) = crate::sse::event_end(&buf[scan..]) {
            let end = scan + n;
            let frame = &buf[start..end];
            let separator = if frame.ends_with(b"\n\r\n") { 2 } else { 1 };
            if frame.len() - separator > MAX_FRAME {
                return None;
            }
            let event = self.event(&frame[..frame.len() - separator])?;
            if !event.is_empty() {
                out.push(event);
            }
            start = end;
            scan = end;
        }
        if buf.len().saturating_sub(start) > MAX_FRAME {
            return None;
        }
        if start < buf.len() {
            if end {
                let frame = self.event(&buf[start..])?;
                if !frame.is_empty() {
                    out.push(frame)
                }
            } else {
                if buf.capacity() > 64 * 1024 && buf.len() - start < buf.capacity() / 4 {
                    self.pending = buf[start..].to_vec();
                } else {
                    if start > 0 {
                        buf.drain(..start);
                    }
                    self.pending = buf;
                }
            }
        } else if !end && buf.capacity() <= 64 * 1024 {
            buf.clear();
            self.pending = buf;
        }
        Some(out)
    }
}

impl Stream {
    pub fn new(
        tx: mpsc::Sender<Bytes>,
        slot: Arc<tokio::sync::OwnedSemaphorePermit>,
        protocol: Protocol,
    ) -> Self {
        Self {
            tx,
            decoder: Mutex::new(Decoder {
                protocol,
                pending: vec![],
                done: false,
                seen: false,
                choices: BTreeMap::new(),
            }),
            closed: AtomicBool::new(false),
            _slot: slot,
        }
    }
    pub fn fail(&self, err: Failure) {
        if !self.closed.swap(true, Ordering::AcqRel) {
            let _ = self.tx.blocking_send(failure_event(err, None));
        }
    }
    pub fn emit(&self, body: &Value, end: bool, plugin: Option<&str>) -> bool {
        if self.closed.load(Ordering::Acquire) {
            return false;
        }
        if body["error_detail"].is_object()
            || body["error"].as_str().is_some_and(|s| !s.is_empty())
            || !body["Err"].is_null()
        {
            self.fail(Failure::read(&body["error_detail"], plugin));
            return end;
        }
        let raw = match body["payload"]
            .as_str()
            .or_else(|| body["Payload"].as_str())
        {
            Some(payload) => STANDARD.decode(payload).ok(),
            None if end => Some(vec![]),
            None => None,
        };
        let mut d = self.decoder.lock().unwrap();
        let Some(frames) = raw.and_then(|b| d.push(&b, end)) else {
            self.fail(Failure::invalid());
            return false;
        };
        for wire in frames {
            if self.tx.blocking_send(wire).is_err() {
                return false;
            }
        }
        if end {
            if !d.seen {
                self.fail(Failure::because("流里没有任何内容"));
                return false;
            }
            // Libraries written for another host may leave this out. The SDK never does.
            if plugin.is_none() && let Some(close) = d.finish() {
                if !d.done {
                    self.fail(Failure::because("流没有正常结束。最后一块要有 finish_reason，或由上游发 [DONE]"));
                    return false;
                }
                if self.tx.blocking_send(close).is_err() {
                    return false;
                }
            }
            if !self.closed.swap(true, Ordering::AcqRel) && d.protocol == Protocol::Openai {
                return self
                    .tx
                    .blocking_send(Bytes::from_static(b"data: [DONE]\n\n"))
                    .is_ok();
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decoder(events: &[Value]) -> (Decoder, bool) {
        let mut d = Decoder { protocol: Protocol::Openai, pending: vec![], done: false, seen: false, choices: BTreeMap::new() };
        let fine = events.iter().all(|e| d.push(e.to_string().as_bytes(), false).is_some());
        (d, fine)
    }
    fn part(index: u64, delta: Value, reason: Value) -> Value {
        json!({"choices":[{"index":index,"delta":delta,"finish_reason":reason}]})
    }

    #[test]
    fn a_failure_after_work_keeps_its_usage_and_is_not_repeated() {
        let failed = |usage: Value| {
            let mut d = Decoder { protocol: Protocol::Responses, pending: vec![], done: false, seen: false, choices: BTreeMap::new() };
            let e = json!({"type":"response.failed","response":{"usage":usage,"error":{"code":"rate_limit_exceeded"}}});
            let wire = d.push(e.to_string().as_bytes(), false).unwrap().concat();
            let line = String::from_utf8(wire).unwrap();
            serde_json::from_str::<Value>(line.trim().strip_prefix("data: ").unwrap()).unwrap()
        };
        let ran = failed(json!({"input_tokens":5,"output_tokens":0}));
        assert!(ran["error"]["submitted"] == true && ran["usage"]["input_tokens"] == 5);
        assert_eq!(failed(json!({"total_tokens":9}))["error"]["submitted"], true);
        assert_eq!(failed(Value::Null)["error"]["submitted"], false);
    }

    #[test]
    fn a_chat_stream_says_how_it_ended() {
        let text = json!({"content":"hi"});
        assert!(decoder(&[part(0, text.clone(), json!("stop"))]).0.finish().is_none());
        // Counts repeat the index without a reason.
        assert!(decoder(&[part(0, json!({}), json!("stop")), part(0, json!({}), Value::Null)]).0.finish().is_none());
        let open = |d: Value| String::from_utf8(decoder(&[part(0, d, json!(""))]).0.finish().unwrap().to_vec()).unwrap();
        assert!(open(text.clone()).contains("\"stop\""));
        assert!(open(json!({"tool_calls":[{"index":0}]})).contains("\"tool_calls\""));
        let many: Vec<_> = (0..200).map(|i| part(i, text.clone(), Value::Null)).collect();
        assert!(!decoder(&many).1);
    }
}
