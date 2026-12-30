//! Read-only projection on a private, systemd-owned Unix socket. The source
//! never accepts paths, writes data, loads plugins or contacts an upstream.
use super::*;
use crate::{oauth::GrantSource, plugins::local};
use ring::digest::{SHA256, digest};
use std::io::{Read, Write};
use std::os::unix::{
    fs::{FileTypeExt, MetadataExt},
    net::{UnixListener, UnixStream},
};
use std::time::Duration;

#[derive(Serialize, Deserialize)]
struct Codex {
    identity: Vec<u8>,
    access: String,
    expires: u64,
    enabled: bool,
}

#[derive(Serialize, Deserialize, Default)]
struct Grants {
    #[serde(default)]
    codex_absent: BTreeSet<Vec<u8>>,
    codex: Vec<Codex>,
    #[serde(flatten)]
    extra: local::Grants,
}

pub(crate) fn identity(account: &Account) -> Vec<u8> {
    let binding = serde_json::json!([
        account.subject,
        account.client_id,
        crate::oauth::workspace(account)
    ]);
    digest(&SHA256, binding.to_string().as_bytes())
        .as_ref()
        .into()
}
#[derive(Serialize, Deserialize)]
struct Scope {
    codex: BTreeSet<Vec<u8>>,
    #[serde(flatten)]
    extra: local::Scope,
}
pub(crate) fn imported(store: &Store) -> Result<BTreeMap<String, Account>> {
    let cfg = store.load()?.config;
    let mut rows = BTreeMap::new();
    for p in cfg
        .providers
        .iter()
        .filter(|p| cfg.settings.independent_catalogs.contains(&p.id))
    {
        if let Some(id) = &p.oauth_account {
            let a = store.account(id)?;
            if a.kind == AccountKind::Chatgpt {
                rows.insert(id.clone(), a);
            }
        }
    }
    // The route list can change independently of a live transfer. It must
    // not orphan the grant or prevent an offline return to its original owner.
    for id in store.transfers(&store.connect()?)?.into_keys() {
        if !rows.contains_key(&id) {
            rows.insert(id.clone(), store.account(&id)?);
        }
    }
    Ok(rows)
}
/// Run only as the destination owner. Install the output as a root-owned
/// allowlist readable by the observer, never as a writable service state file.
pub fn write_scope(directory: &Path) -> Result<()> {
    let store = Store::open_mode(directory, false)?;
    let scope = Scope {
        codex: imported(&store)?.values().map(identity).collect(),
        extra: local::Scope::read(&store)?,
    };
    serde_json::to_writer(std::io::stdout().lock(), &scope)?;
    Ok(())
}
pub fn bind(accounts: &crate::oauth::Accounts) -> Result<()> {
    ensure!(accounts.no_refresh, "Only valid in observation mode");
    let bindings = accounts.store.transfers(&accounts.store.connect()?)?;
    let mut sources = accounts.followed.write().unwrap();
    for (id, _) in imported(&accounts.store)? {
        let source = match bindings.get(&id) {
            Some(binding) if binding.owned => GrantSource::Local {
                identity: binding.identity.clone(),
                confirmed: false,
            },
            _ => GrantSource::Original(None),
        };
        sources.insert(id, source);
    }
    Ok(())
}
fn grants(opts: &Options, scope: &Scope) -> Result<Grants> {
    let mut out = Grants {
        codex_absent: scope.codex.clone(),
        extra: local::Grants::begin(&scope.extra),
        ..Default::default()
    };
    let dir = opts.auth_dir.as_ref().context("Missing auth directory")?;
    ensure!(dir.symlink_metadata()?.is_dir(), "Invalid auth directory");
    for entry in std::fs::read_dir(dir)? {
        let file = entry?.path();
        let name = file.file_name().unwrap_or_default().as_encoded_bytes();
        let lower = name.to_ascii_lowercase();
        if !lower.ends_with(b".json") {
            continue;
        }
        let known_name = local::Grants::named(&lower) || lower.starts_with(b"codex");
        if !known_name && !out.extra.pending() && out.codex_absent.is_empty() {
            continue;
        }
        let marker = digest(&SHA256, name);
        out.extra.present(marker.as_ref());
        let Some(v) = source::read(&file, 128 * 1024)
            .ok()
            .and_then(|raw| serde_json::from_slice::<Value>(&raw).ok())
        else {
            // A partial write cannot prove that a transferred principal is absent.
            out.extra.uncertain();
            out.codex_absent.clear();
            continue;
        };
        out.extra.offer(&scope.extra, marker.as_ref(), known_name, &v);
        if lower.starts_with(b"codex") && v["type"] != "codex" {
            out.codex_absent.clear();
        }
        match v["type"].as_str() {
            Some("codex") => {
                let Ok(a) = crate::oauth::cpa_account(AccountKind::Chatgpt, &v) else {
                    out.codex_absent.clear();
                    continue;
                };
                let principal = identity(&a);
                // Even disabled, expired or renamed entries can still be rotated by CPA.
                out.codex_absent.remove(&principal);
                if !known_name || !scope.codex.contains(&principal) {
                    continue;
                }
                out.codex.push(Codex {
                    identity: identity(&a),
                    access: a.access_token,
                    expires: a.expires_at,
                    enabled: a.enabled,
                });
            }
            _ => {}
        }
        ensure!(
            out.codex.len() + out.extra.len() <= 128,
            "Too many grants"
        );
    }
    Ok(out)
}

fn limited(stream: &UnixStream) -> Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    Ok(())
}
const MAX: usize = 4 * 1024 * 1024;
fn reply(opts: &Options, scope: &Scope, mut stream: UnixStream, uid: u32) -> Result<()> {
    use std::os::fd::AsRawFd;
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of_val(&cred) as libc::socklen_t;
    // SAFETY: cred has the platform SO_PEERCRED layout and len is its size.
    ensure!(
        unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut cred as *mut libc::ucred).cast(),
                &mut len,
            )
        } == 0
            && cred.uid == uid,
        "Unauthorized peer"
    );
    limited(&stream)?;
    let mut kind = [0u8];
    stream.read_exact(&mut kind)?;
    let payload = match kind[0] {
        b'K' => serde_json::to_vec(&source::clients(&source::config(&opts.path)?, true)?)?,
        // Opt in on the source host. K remains digest-only and the client
        // can never supply a config path, a field name or a list of IDs.
        b'V' if crate::config::env("ALLOW_CLIENT_COPY").is_some_and(|v| v == "1") => {
            let mut hash = [0u8; 32];
            stream.read_exact(&mut hash)?;
            serde_json::to_vec(&super::read_client_value(&opts.path, &hash)?)?
        }
        b'G' => serde_json::to_vec(&grants(opts, scope)?)?,
        b'M' => {
            let rules = source::metadata(&source::config(&opts.path)?)?;
            serde_json::to_vec(
                &serde_json::json!({"excluded-models":rules.excluded,"model-alias":rules.aliases}),
            )?
        }
        _ => return Ok(()),
    };
    ensure!(payload.len() <= MAX, "Oversized projection");
    stream.write_all(&payload)?;
    Ok(())
}

pub fn serve(opts: Options, file: &Path) -> Result<()> {
    let scope: Scope = serde_json::from_slice(&source::read(file, 65536)?)?;
    ensure!(
        scope.extra.len() + scope.codex.len() <= 128 && scope.extra.valid(),
        "Too many bindings"
    );
    use std::os::fd::FromRawFd;
    ensure!(
        std::env::var("LISTEN_PID")
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
            == Some(std::process::id())
            && std::env::var("LISTEN_FDS").as_deref() == Ok("1"),
        "Expected one systemd AF_UNIX listener"
    );
    // SAFETY: called before Tokio initialization, with sole ownership of fd 3.
    let fd = unsafe { UnixListener::from_raw_fd(3) };
    let addr = fd.local_addr()?;
    let path = addr
        .as_pathname()
        .context("Expected systemd filesystem socket")?;
    let meta = path.symlink_metadata()?;
    ensure!(
        meta.file_type().is_socket() && meta.mode() & 0o077 == 0,
        "Expected private Unix socket"
    );
    for stream in fd.incoming() {
        let Ok(stream) = stream else { break };
        let _ = reply(&opts, &scope, stream, meta.uid());
    }
    Ok(())
}

fn request<T: serde::de::DeserializeOwned>(path: &Path, kind: u8) -> Result<T> {
    query(path, &[kind])
}

pub(crate) fn client_value(path: &Path, hash: &[u8]) -> Result<String> {
    ensure!(hash.len() == 32, "Invalid client digest");
    let mut message = [b'V'; 33];
    message[1..].copy_from_slice(hash);
    query(path, &message)
}

fn query<T: serde::de::DeserializeOwned>(path: &Path, message: &[u8]) -> Result<T> {
    let meta = path.symlink_metadata()?;
    ensure!(
        meta.file_type().is_socket()
            && meta.mode() & 0o077 == 0
            && meta.uid() == unsafe { libc::geteuid() },
        "Invalid projection socket"
    );
    // Bound connect too: a full listen queue can block before the old
    // per-read timeout was installed. A trickle must not renew the budget.
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    let socket = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None)?;
    socket.connect_timeout(&socket2::SockAddr::unix(path)?, Duration::from_secs(2))?;
    let mut stream = UnixStream::from(socket);
    let remaining = || -> Result<Duration> {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        ensure!(!left.is_zero(), "Projection timed out");
        Ok(left)
    };
    stream.set_write_timeout(Some(remaining()?))?;
    stream.write_all(message)?;
    let mut data = Vec::new();
    let mut chunk = [0u8; 16384];
    loop {
        stream.set_read_timeout(Some(remaining()?))?;
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        ensure!(data.len() + n <= MAX, "Oversized projection");
        data.extend_from_slice(&chunk[..n]);
    }
    serde_json::from_slice(&data).map_err(|_| anyhow::anyhow!("Projection unavailable"))
}

pub fn model_rules(path: &Path) -> Result<Value> {
    request(path, b'M')
}
pub(crate) fn clients(path: &Path) -> Result<BTreeSet<Vec<u8>>> {
    let hashes: BTreeSet<Vec<u8>> = request(path, b'K')?;
    ensure!(
        hashes.len() <= 128 && hashes.iter().all(|v| v.len() == 32),
        "Invalid downstream list"
    );
    Ok(hashes)
}

#[derive(Default, Clone, Copy, Serialize)]
pub struct FollowStatus {
    pub codex: usize,
    /// Plug-in accounts with a usable grant from the source.
    pub plugins: usize,
    pub updated: usize,
    pub checked_at: u64,
}

pub fn follow(
    path: &Path,
    accounts: &crate::oauth::Accounts,
    plugins: &crate::plugins::Plugins,
) -> Result<FollowStatus> {
    ensure!(accounts.no_refresh, "Only valid in observation mode");
    let run = || -> Result<FollowStatus> {
        let data: Grants = request(path, b'G')?;
        let mut status = FollowStatus::default();
        let mut projected = accounts.followed.read().unwrap().clone();
        for (id, source) in &mut projected {
            let previous = match source {
                GrantSource::Local {
                    identity: bound,
                    confirmed,
                } => {
                    let a = accounts.store.account(id)?;
                    let next = data.codex_absent.contains(bound.as_slice())
                        && !data.codex.iter().any(|g| g.identity == *bound)
                        && (identity(&a) == *bound || accounts.store.pending_grant(id)?.is_some());
                    if *confirmed && !next {
                        tracing::error!(
                            "ChatGPT ownership could not be confirmed; local grant paused"
                        );
                    }
                    status.updated += usize::from(next != *confirmed);
                    *confirmed = next;
                    continue;
                }
                GrantSource::Original(previous) => previous,
            };
            if !accounts.channel_enabled(AccountKind::Chatgpt)
                || accounts.store.pending_grant(id)?.is_some()
            {
                *previous = None;
                continue;
            }
            let a = accounts.store.account(id)?;
            let marker = identity(&a);
            let mut candidates = data.codex.iter().filter(|c| c.identity == marker);
            let grant = candidates.next();
            ensure!(candidates.next().is_none(), "Ambiguous imported identity");
            let active = grant.filter(|g| {
                g.enabled && g.expires > crate::oauth::unix_time() && !g.access.is_empty()
            });
            status.codex += usize::from(active.is_some());
            let next = active.map(|g| (a.revision, g.access.clone(), g.expires));
            status.updated += usize::from(next != *previous);
            *previous = next;
        }
        let (valid, updates) = plugins.follow(data.extra)?;
        *accounts.followed.write().unwrap() = projected;
        status.plugins = valid;
        status.updated += updates;
        status.checked_at = crate::oauth::unix_time();
        Ok(status)
    };
    let result = run();
    if result.is_err() {
        for grant in accounts.followed.write().unwrap().values_mut() {
            grant.pause();
        }
        plugins.follow(Default::default())?;
    }
    result
}
