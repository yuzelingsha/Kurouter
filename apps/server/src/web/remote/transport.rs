//! Stateless Streamable HTTP, JSON responses only. Authorize every message.
use super::*;
use crate::mcp::{self, Reply};

fn challenge(e: &Endpoint, denied: bool, invalid: bool) -> Response {
    let (status, err) = if denied {
        (StatusCode::FORBIDDEN, ", error=\"insufficient_scope\"")
    } else if invalid {
        (StatusCode::UNAUTHORIZED, ", error=\"invalid_token\"")
    } else {
        (StatusCode::UNAUTHORIZED, "")
    };
    let challenge = format!(
        "Bearer resource_metadata=\"{}/.well-known/oauth-protected-resource/mcp\", scope=\"{}\"{err}",
        e.config.origin(),
        scope(denied || e.config.write)
    );
    (status, [(header::WWW_AUTHENTICATE, challenge)]).into_response()
}
async fn permission(e: &Endpoint, h: &HeaderMap) -> Result<bool, Response> {
    let value = header_str(h, "authorization")
        .and_then(|v| v.split_once(' '))
        .filter(|(k, t)| k.eq_ignore_ascii_case("bearer") && t.len() == 64)
        .ok_or_else(|| challenge(e, false, h.contains_key(header::AUTHORIZATION)))?
        .1;
    let proof = hash(value);
    let b = e.book().await.map_err(IntoResponse::into_response)?;
    b.saved
        .grants
        .values()
        .find(|g| g.access_until > unix_time() && same(&g.access, &proof))
        .map(|g| g.write && e.config.write)
        .ok_or_else(|| challenge(e, false, true))
}

pub(super) async fn get_mcp(State(e): State<Arc<Endpoint>>, h: HeaderMap) -> Response {
    match permission(&e, &h).await {
        Ok(_) => (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "POST")]).into_response(),
        Err(r) => r,
    }
}
pub(super) async fn call(State(e): State<Arc<Endpoint>>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let h = &parts.headers;
    let write = match permission(&e, h).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    if !header_str(h, "content-type")
        .is_some_and(|s| s.split(';').next() == Some("application/json"))
    {
        return StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response();
    }
    let Ok(bytes) = tokio::time::timeout(
        Duration::from_secs(10),
        axum::body::to_bytes(body, mcp::LIMIT),
    )
    .await
    else {
        return StatusCode::REQUEST_TIMEOUT.into_response();
    };
    let Ok(bytes) = bytes else {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    };
    let Ok(msg) = serde_json::from_slice::<Value>(&bytes) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(mcp::error(&Value::Null, -32700, "Parse error")),
        )
            .into_response();
    };
    let id = &msg["id"];
    let method = msg["method"].as_str();
    let name = msg["params"]["name"].as_str();
    let version = header_str(h, "mcp-protocol-version");
    let meta = msg["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"].as_str();
    if let Some(v) = version
        && !mcp::versions().contains(&v)
    {
        let mut err = mcp::error(id, -32022, "Unsupported protocol version");
        err["error"]["data"] = json!({"supported":mcp::versions(),"requested":v});
        return (StatusCode::BAD_REQUEST, Json(err)).into_response();
    }
    let modern =
        meta.is_some() || version == Some(mcp::CURRENT) || method == Some("server/discover");
    if (h.contains_key("mcp-protocol-version") && version.is_none())
        || (modern
            && (meta.is_none()
                || version != meta
                || method.is_none()
                || header_str(h, "mcp-method") != method
                || (method == Some("tools/call")
                    && (name.is_none() || header_str(h, "mcp-name") != name))))
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(mcp::error(id, -32020, "HeaderMismatch")),
        )
            .into_response();
    }
    // A scoped catalog is also the dispatch allowlist. Never rely on the UI hiding tools.
    let catalog = mcp::tools(!write);
    if !write
        && method == Some("tools/call")
        && name.is_some()
        && !catalog.iter().any(|t| t["name"].as_str() == name)
        && mcp::tools(false).iter().any(|t| t["name"].as_str() == name)
    {
        return challenge(&e, true, false);
    }
    // Stateful legacy clients still get initialize negotiation. No HTTP session ID
    // is issued, so no client's handshake changes another client's permissions.
    let mut ready = true;
    match mcp::dispatch(&msg, &mut ready, &catalog) {
        Reply::Ignore => StatusCode::ACCEPTED.into_response(),
        Reply::Now(v) => {
            let status = match v["error"]["code"].as_i64() {
                Some(-32601) if modern => StatusCode::NOT_FOUND,
                Some(-32600 | -32022) => StatusCode::BAD_REQUEST,
                _ => StatusCode::OK,
            };
            (status, Json(v)).into_response()
        }
        Reply::Invoke(call, modern) => {
            // The token may have been revoked while a slow request body arrived.
            match permission(&e, h).await {
                Ok(still_write) if !write || still_write => {}
                Ok(_) => return challenge(&e, true, false),
                Err(r) => return r,
            }
            let data = match e.web.tool(call).await {
                Ok(v) if serde_json::to_vec(&v).is_ok_and(|bytes| bytes.len() <= 512 * 1024) => {
                    json!({"content":[{"type":"text","text":v.to_string()}],"structuredContent":v,"isError":false})
                }
                _ => {
                    json!({"content":[{"type":"text","text":"操作未完成，请检查账号、路由版本和服务状态。"}],"isError":true})
                }
            };
            Json(mcp::result(id, data, modern)).into_response()
        }
    }
}
