use super::*;

pub(super) struct Fail(pub &'static str);
pub(super) type Answer<T> = Result<T, Fail>;
impl IntoResponse for Fail {
    fn into_response(self) -> Response {
        let status = match self.0 {
            "server_error" => StatusCode::INTERNAL_SERVER_ERROR,
            "temporarily_unavailable" => StatusCode::SERVICE_UNAVAILABLE,
            "invalid_client" => StatusCode::UNAUTHORIZED,
            _ => StatusCode::BAD_REQUEST,
        };
        let mut r = (status, Json(json!({"error":self.0}))).into_response();
        if status == StatusCode::UNAUTHORIZED {
            r.headers_mut().insert(
                header::WWW_AUTHENTICATE,
                HeaderValue::from_static("Basic realm=\"Kurouter MCP\""),
            );
        }
        r
    }
}
fn random(n: usize) -> Answer<String> {
    random_id(n).map_err(|_| Fail("server_error"))
}
pub(super) async fn resource(State(e): State<Arc<Endpoint>>) -> Json<Value> {
    Json(
        json!({"resource":e.config.resource(),"resource_name":"Kurouter",
        "authorization_servers":[e.config.origin()],"scopes_supported":e.config.scopes(),"bearer_methods_supported":["header"]}),
    )
}
pub(super) async fn metadata(State(e): State<Arc<Endpoint>>) -> Json<Value> {
    let issuer = e.config.origin();
    Json(
        json!({"issuer":issuer,"authorization_endpoint":format!("{issuer}/oauth/authorize"),
        "token_endpoint":format!("{issuer}/oauth/token"),"registration_endpoint":format!("{issuer}/oauth/register"),
        "revocation_endpoint":format!("{issuer}/oauth/revoke"),"response_types_supported":["code"],
        "authorization_response_iss_parameter_supported":true,
        "grant_types_supported":["authorization_code","refresh_token"],"code_challenge_methods_supported":["S256"],
        "token_endpoint_auth_methods_supported":["none","client_secret_post","client_secret_basic"],
        "revocation_endpoint_auth_methods_supported":["none","client_secret_post","client_secret_basic"],
        "scopes_supported":e.config.scopes()}),
    )
}

#[derive(Deserialize)]
struct Registration {
    client_name: Option<String>,
    redirect_uris: Vec<String>,
    token_endpoint_auth_method: Option<String>,
    grant_types: Option<Vec<String>>,
    response_types: Option<Vec<String>>,
}
fn valid_redirect(raw: &str) -> bool {
    let Ok(u) = Url::parse(raw) else { return false };
    raw.len() <= 1024
        && raw.is_ascii()
        && !raw.contains(['\\', ' '])
        && !raw.bytes().any(|b| b.is_ascii_control())
        && u.username().is_empty()
        && u.password().is_none()
        && u.fragment().is_none()
        && u.host_str().is_some()
        && !u
            .query_pairs()
            .any(|(k, _)| matches!(k.as_ref(), "code" | "iss" | "state" | "error"))
        && (u.scheme() == "https"
            || (u.scheme() == "http"
                && matches!(u.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))))
}
pub(super) async fn register(
    State(e): State<Arc<Endpoint>>,
    headers: HeaderMap,
    body: Bytes,
) -> Answer<Response> {
    if !header_str(&headers, "content-type")
        .is_some_and(|v| v.split(';').next() == Some("application/json"))
        || body.len() > 16 * 1024
    {
        return Err(Fail("invalid_client_metadata"));
    }
    let r: Registration =
        serde_json::from_slice(&body).map_err(|_| Fail("invalid_client_metadata"))?;
    if !(1..=8).contains(&r.redirect_uris.len())
        || !r.redirect_uris.iter().all(|v| valid_redirect(v))
    {
        return Err(Fail("invalid_redirect_uri"));
    }
    let name = r.client_name.unwrap_or_else(|| "MCP 客户端".to_owned());
    let method = r
        .token_endpoint_auth_method
        .unwrap_or_else(|| "client_secret_basic".to_owned());
    if name.trim().is_empty()
        || name.len() > 128
        || name.chars().any(char::is_control)
        || !matches!(
            method.as_str(),
            "none" | "client_secret_post" | "client_secret_basic"
        )
        || r.grant_types.as_ref().is_some_and(|g| {
            !g.iter().any(|v| v == "authorization_code")
                || g.iter()
                    .any(|v| !matches!(v.as_str(), "authorization_code" | "refresh_token"))
        })
        || r.response_types
            .as_ref()
            .is_some_and(|g| g.len() != 1 || g[0] != "code")
    {
        return Err(Fail("invalid_client_metadata"));
    }
    let id = random(20)?;
    let refresh = r
        .grant_types
        .as_ref()
        .is_none_or(|g| g.iter().any(|v| v == "refresh_token"));
    let mut data = json!({"client_id":id,"client_id_issued_at":unix_time(),"client_name":name,
        "redirect_uris":r.redirect_uris,"token_endpoint_auth_method":method,
        "grant_types":["authorization_code","refresh_token"],"response_types":["code"]});
    if !refresh {
        data["grant_types"] = json!(["authorization_code"]);
    }
    let secret_hash = if method != "none" {
        let secret = random(32)?;
        data["client_secret"] = json!(secret);
        data["client_secret_expires_at"] = json!(0);
        Some(hash(&secret))
    } else {
        None
    };
    let client = Client {
        name,
        method,
        secret_hash,
        refresh,
        redirects: r.redirect_uris,
    };
    let mut b = e.book().await?;
    if b.new_clients.len() >= 256 {
        return Err(Fail("temporarily_unavailable"));
    }
    // Anonymous registrations never write to disk. Persist only after approval and PKCE.
    b.new_clients.insert(id, (unix_time() + 900, client));
    Ok((StatusCode::CREATED, Json(data)).into_response())
}

#[derive(Deserialize)]
pub(super) struct Authorization {
    client_id: String,
    redirect_uri: String,
    response_type: String,
    resource: String,
    state: Option<String>,
    scope: Option<String>,
    code_challenge: String,
    code_challenge_method: String,
}
fn parse_scope(value: Option<&str>, allow_write: bool) -> Answer<bool> {
    let mut read = false;
    let mut write = false;
    for word in value.unwrap_or("mcp:read").split_ascii_whitespace() {
        match word {
            "mcp:read" => read = true,
            "mcp:write" if allow_write => write = true,
            _ => return Err(Fail("invalid_scope")),
        }
    }
    if !read {
        return Err(Fail("invalid_scope"));
    }
    Ok(write)
}
pub(super) async fn authorize(
    State(e): State<Arc<Endpoint>>,
    Query(a): Query<Authorization>,
) -> Answer<Response> {
    let mut b = e.book().await?;
    let client = b
        .client(&a.client_id)
        .filter(|c| c.redirects.contains(&a.redirect_uri))
        .ok_or(Fail("invalid_request"))?
        .clone();
    if a.response_type != "code" {
        return Err(Fail("unsupported_response_type"));
    }
    if a.resource != e.config.resource() {
        return Err(Fail("invalid_target"));
    }
    if a.code_challenge_method != "S256"
        || a.code_challenge.len() != 43
        || URL_SAFE_NO_PAD.decode(&a.code_challenge).is_err()
        || a.state
            .as_ref()
            .is_some_and(|s| s.len() > 1024 || s.chars().any(char::is_control))
    {
        return Err(Fail("invalid_request"));
    }
    let write = parse_scope(a.scope.as_deref(), e.config.write)?;
    if b.pending.len() >= 128 {
        return Err(Fail("temporarily_unavailable"));
    }
    let pair = random(6)?.to_uppercase();
    if b.pending.contains_key(&pair) {
        return Err(Fail("temporarily_unavailable"));
    }
    let browser = random(32)?;
    let request = RequestInfo {
        client: a.client_id,
        registration: client,
        redirect: a.redirect_uri,
        challenge: a.code_challenge,
        state: a.state,
        write,
        expires: unix_time() + 300,
    };
    let page = consent(&e, &pair, &browser, &request, false);
    b.pending.insert(
        pair,
        Pending {
            request,
            browser: hash(&browser),
            decision: None,
        },
    );
    Ok(page)
}
fn consent(e: &Endpoint, pair: &str, browser: &str, req: &RequestInfo, waiting: bool) -> Response {
    let same_site = e.web.browser.origin.as_deref() == Some(e.config.issuer.as_str());
    Html(html!{(maud::DOCTYPE) html lang="zh-CN" {
        head {meta charset="utf-8";meta name="viewport" content="width=device-width, initial-scale=1";title{"授权连接 · Kurouter"}link rel="stylesheet" href="/style.css?v=17";}
        body {main.entry {section.login {
            h1{"连接 Kurouter MCP"}
            strong {bdi{(req.registration.name)} " · " (if req.write{"请求读写权限"}else{"请求只读权限"})}
            p{"回调地址 " code dir="ltr"{(req.redirect)}}
            @if same_site {
                p{"仅批准自己发起的连接。在新页面核对客户端和回调地址，批准后回到这里完成授权。"}
                form.actions method="post" target="_blank" rel="noopener" action="/manage/mcp/review" {
                    input type="hidden" name="pair" value=(pair);
                    button.primary{"在管理端查看申请"}
                }
                small{"如果需要登录，登录后回到此页再点击「在管理端查看申请」。也可在「远程访问 → 远程 MCP」输入下方 MCP 配对码。"}
            } @else {
                p{"只批准你自己发起的连接。在管理端「远程访问 → 远程 MCP」输入 MCP 配对码，核对地址并批准，然后回到此页继续。"}
            }
            code.pair-code{(pair)}
            small{"5 分钟有效。不要转发此页面或配对码。"}
            @if waiting {p.warning{"还未收到管理员确认，请批准后再继续。"}}
            form.actions method="post" action="/oauth/authorize"{
                input type="hidden" name="pair" value=(pair);
                input type="hidden" name="browser" value=(browser);
                button.primary name="action" value="continue"{"完成授权"}
                button name="action" value="deny"{"取消"}
            }
        }}}
    }}.into_string()).into_response()
}
#[derive(Deserialize)]
pub(super) struct Finish {
    pair: String,
    browser: String,
    action: String,
}
pub(super) async fn finish(
    State(e): State<Arc<Endpoint>>,
    Form(f): Form<Finish>,
) -> Answer<Response> {
    let mut b = e.book().await?;
    let p = b
        .pending
        .get(&f.pair)
        .filter(|p| same(&p.browser, &hash(&f.browser)))
        .ok_or(Fail("invalid_request"))?;
    let decision = match f.action.as_str() {
        "deny" => Decision::Denied,
        "continue" => match p.decision {
            None => return Ok(consent(&e, &f.pair, &f.browser, &p.request, true)),
            Some(d) => d,
        },
        _ => return Err(Fail("invalid_request")),
    };
    let mut r = p.request.clone();
    let mut url = Url::parse(&r.redirect).map_err(|_| Fail("invalid_request"))?;
    if let Some(state) = r.state.take() {
        url.query_pairs_mut().append_pair("state", &state);
    }
    url.query_pairs_mut().append_pair("iss", &e.config.origin());
    match decision {
        Decision::Denied => {
            url.query_pairs_mut().append_pair("error", "access_denied");
        }
        Decision::Allow(write) => {
            if b.codes.len() >= 128 {
                return Err(Fail("temporarily_unavailable"));
            }
            let code = random(32)?;
            url.query_pairs_mut().append_pair("code", &code);
            r.write = write;
            r.expires = unix_time() + 60;
            b.codes.insert(hash(&code), r);
        }
    }
    b.pending.remove(&f.pair);
    Ok(Redirect::to(url.as_str()).into_response())
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub(super) struct Exchange {
    client_id: Option<String>,
    client_secret: Option<String>,
    grant_type: String,
    code: String,
    redirect_uri: String,
    code_verifier: String,
    resource: String,
    refresh_token: String,
    scope: Option<String>,
    token: String,
}
impl Exchange {
    fn authenticate(&self, h: &HeaderMap, b: &Book) -> Answer<String> {
        let (id, secret, kind) = if h.contains_key(header::AUTHORIZATION) {
            if self.client_secret.is_some() {
                return Err(Fail("invalid_request"));
            }
            let raw = header_str(h, "authorization")
                .and_then(|v| v.split_once(' '))
                .filter(|(k, _)| k.eq_ignore_ascii_case("basic"))
                .ok_or(Fail("invalid_client"))?
                .1;
            let bytes = STANDARD.decode(raw).map_err(|_| Fail("invalid_client"))?;
            let txt = std::str::from_utf8(&bytes).map_err(|_| Fail("invalid_client"))?;
            let (id, secret) = txt.split_once(':').ok_or(Fail("invalid_client"))?;
            // Some OAuth clients repeat the public identifier alongside HTTP Basic.
            if self.client_id.as_deref().is_some_and(|posted| posted != id) {
                return Err(Fail("invalid_client"));
            }
            (
                id.to_owned(),
                Some(secret.to_owned()),
                "client_secret_basic",
            )
        } else {
            (
                self.client_id.clone().ok_or(Fail("invalid_client"))?,
                self.client_secret.clone(),
                if self.client_secret.is_some() {
                    "client_secret_post"
                } else {
                    "none"
                },
            )
        };
        let client = b.client(&id).ok_or(Fail("invalid_client"))?;
        if client.method != kind
            || !match (&client.secret_hash, secret) {
                (Some(expected), Some(secret)) => same(expected, &hash(&secret)),
                (None, None) => true,
                _ => false,
            }
        {
            return Err(Fail("invalid_client"));
        }
        Ok(id)
    }
}

pub(super) async fn token(
    State(e): State<Arc<Endpoint>>,
    h: HeaderMap,
    Form(f): Form<Exchange>,
) -> Answer<Response> {
    let b = e.book().await?;
    let client = f.authenticate(&h, &b)?;
    if f.resource != e.config.resource() {
        return Err(Fail("invalid_target"));
    }
    let remote = &e.web.remote;
    let now = unix_time();
    let refreshable = b.client(&client).is_some_and(|c| c.refresh);
    let mut consumed = None;
    let (mut saved, id, mut g) = match f.grant_type.as_str() {
        "authorization_code" => {
            let key = hash(&f.code);
            let r = b.codes.get(&key).cloned().ok_or(Fail("invalid_grant"))?;
            consumed = Some(key);
            if r.client != client
                || r.redirect != f.redirect_uri
                || !(43..=128).contains(&f.code_verifier.len())
                || !f
                    .code_verifier
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-._~".contains(&c))
                || !same(&r.challenge, &hash(&f.code_verifier))
            {
                return Err(Fail("invalid_grant"));
            }
            let mut saved = b.saved.clone();
            if saved.grants.len() >= 64 {
                return Err(Fail("temporarily_unavailable"));
            }
            if saved.clients.len() >= 128 {
                saved
                    .clients
                    .retain(|key, _| saved.grants.values().any(|v| &v.client == key));
            }
            saved.clients.insert(client.clone(), r.registration);
            (
                saved,
                random(16)?,
                Grant {
                    client,
                    redirect: r.redirect,
                    write: r.write,
                    access: String::new(),
                    access_until: 0,
                    refresh: String::new(),
                    until: now + if refreshable { 30 * 86400 } else { 3600 },
                    used: Vec::new(),
                },
            )
        }
        "refresh_token" if refreshable => {
            let (id, _) = f
                .refresh_token
                .split_once('.')
                .ok_or(Fail("invalid_grant"))?;
            let grant = b
                .saved
                .grants
                .get(id)
                .filter(|g| g.client == client)
                .ok_or(Fail("invalid_grant"))?;
            let proof = hash(&f.refresh_token);
            if !same(&grant.refresh, &proof) {
                if grant.used.contains(&proof) {
                    let mut saved = b.saved.clone();
                    saved.grants.remove(id);
                    remote
                        .commit(b, saved)
                        .await
                        .map_err(|_| Fail("server_error"))?;
                }
                return Err(Fail("invalid_grant"));
            }
            let mut saved = b.saved.clone();
            let mut grant = saved.grants.remove(id).ok_or(Fail("invalid_grant"))?;
            if let Some(s) = &f.scope {
                grant.write = parse_scope(Some(s), grant.write)?;
            }
            if grant.used.len() >= 2048 {
                return Err(Fail("invalid_grant"));
            }
            grant.used.push(proof);
            (saved, id.to_owned(), grant)
        }
        _ => return Err(Fail("unsupported_grant_type")),
    };
    let access = random(32)?;
    let refresh = format!("{}.{}", id, random(32)?);
    g.access = hash(&access);
    g.access_until = (now + 3600).min(g.until);
    if refreshable {
        g.refresh = hash(&refresh);
    }
    let mut data = json!({"token_type":"Bearer","access_token":access,"expires_in":g.access_until-now,"refresh_token":refresh,"scope":scope(g.write)});
    if !refreshable {
        data.as_object_mut().unwrap().remove("refresh_token");
    }
    saved.grants.insert(id, g);
    remote
        .commit_exchange(b, saved, consumed)
        .await
        .map_err(|_| Fail("server_error"))?;
    Ok(Json(data).into_response())
}

pub(super) async fn revoke(
    State(e): State<Arc<Endpoint>>,
    h: HeaderMap,
    Form(f): Form<Exchange>,
) -> Answer<StatusCode> {
    let b = e.book().await?;
    let client = f.authenticate(&h, &b)?;
    if f.token.is_empty() {
        return Err(Fail("invalid_request"));
    }
    let value = hash(&f.token);
    let mut saved = b.saved.clone();
    saved.grants.retain(|_, g| {
        g.client != client
            || (!same(&g.access, &value) && !same(&g.refresh, &value) && !g.used.contains(&value))
    });
    if saved.grants.len() != b.saved.grants.len() {
        e.web
            .remote
            .commit(b, saved)
            .await
            .map_err(|_| Fail("server_error"))?;
    }
    Ok(StatusCode::OK)
}
