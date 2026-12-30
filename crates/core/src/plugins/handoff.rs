//! Transfer one detached grant under the exclusive manager lock. Neither the
//! original file contents nor any account identifiers go to diagnostics.
use super::*;
use ring::digest::{SHA256, digest};
use std::{
    fs,
    io::{Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
};

fn read_private(path: &Path) -> Result<Value> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let m = file.metadata()?;
    ensure!(
        m.is_file()
            && m.uid() == unsafe { libc::geteuid() }
            && m.nlink() == 1
            && m.mode() & 0o077 == 0
            && m.len() <= 131072,
        "需要独占的私有授权文件"
    );
    let mut buf = Vec::new();
    file.take(131073).read_to_end(&mut buf)?;
    ensure!(buf.len() <= 131072, "授权文件过大");
    let data: Value = serde_json::from_slice(&buf)
        .ok()
        .context("未识别授权格式")?;
    ensure!(
        (data["type"] == "codex"
            || crate::plugins::local::complete(&data))
            && ["refresh_token", "access_token"]
                .iter()
                .all(|k| data[k].as_str().is_some_and(|v| !v.is_empty())),
        "授权不完整，或不支持这种账号"
    );
    Ok(data)
}

pub(super) fn return_latest(dir: &Path, path: &Path, data: &Value) -> Result<()> {
    let stage = dir.join(format!(".handoff-{}", random_id(12)?));
    let mut f = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&stage)?;
    let save = (|| -> Result<()> {
        f.write_all(&serde_json::to_vec(data)?)?;
        f.sync_all()?;
        ensure!(read_private(&stage)? == *data, "回退文件复核失败");
        fs::rename(&stage, path)?;
        fs::File::open(dir)?.sync_all()?;
        Ok(())
    })();
    if save.is_err() {
        let _ = fs::remove_file(&stage);
    }
    save
}

pub fn account_handoff(kind: &str, action: &str, directory: &Path, private: &Path) -> Result<()> {
    ensure!(
        matches!(action, "inspect" | "take" | "return"),
        "仅支持 inspect、take、return"
    );
    let m = private.symlink_metadata()?;
    ensure!(
        m.is_dir() && m.mode() & 0o077 == 0 && m.uid() == unsafe { libc::geteuid() },
        "需要当前用户独占的交接目录"
    );
    let mut entries = fs::read_dir(private)?;
    let entry = entries.next().context("交接目录为空")??;
    ensure!(
        entries.next().is_none() && entry.path().extension().is_some_and(|s| s == "json"),
        "交接目录只能放一个授权文件"
    );
    let marker = digest(&SHA256, entry.file_name().as_encoded_bytes());
    let store = Store::open_mode(directory, false)?;
    let _lock = if action == "inspect" {
        None
    } else {
        Some(store.service_lock()?)
    };
    let source = read_private(&entry.path())?;
    let mut db = store.connect()?;
    let tx = db.transaction_with_behavior(if action == "inspect" {
        rusqlite::TransactionBehavior::Deferred
    } else {
        rusqlite::TransactionBehavior::Immediate
    })?;
    if kind == "chatgpt-handoff" {
        ensure!(
            source["type"] == "codex"
                && entry
                    .file_name()
                    .as_encoded_bytes()
                    .to_ascii_lowercase()
                    .starts_with(b"codex"),
            "需要原 Codex 文件"
        );
        chatgpt(&store, &tx, action, marker.as_ref(), &entry.path(), &source)?;
        tx.commit()?;
        if action != "inspect" {
            println!("site=chatgpt owned={} saved=true", action == "take");
        }
        return Ok(());
    }
    if let Some(done) = crate::plugins::local::handoff(kind, action, &store, &tx, marker.as_ref(), &entry.path(), source)? {
        tx.commit().context(if action == "return" {
            "授权文件已经更新，但归属还记在本机。先不要交还，用 inspect 核对后再执行一次 return"
        } else {
            "没有保存，归属未变"
        })?;
        println!("{done}");
    }
    Ok(())
}

// Keep the original CPA schema (including optional time units) on return.
// A pre-rotation round trip leaves the issuer's own timestamps intact.
fn utc(epoch: u64) -> Result<String> {
    let d = time::OffsetDateTime::from_unix_timestamp(epoch.try_into()?)?;
    Ok(format!(
        "{}T{:02}:{:02}:{:02}Z",
        d.date(),
        d.hour(),
        d.minute(),
        d.second()
    ))
}
fn time_like(old: &Value, epoch: u64) -> Result<Value> {
    let number = old.as_u64().or_else(|| old.as_str()?.parse().ok());
    let Some(n) = number else {
        return Ok(json!(utc(epoch)?));
    };
    let v = if n > 100_000_000_000 {
        epoch.saturating_mul(1000)
    } else {
        epoch
    };
    Ok(if old.is_string() {
        json!(v.to_string())
    } else {
        json!(v)
    })
}

fn chatgpt(
    store: &Store,
    tx: &rusqlite::Transaction<'_>,
    action: &str,
    marker: &[u8],
    path: &Path,
    source: &Value,
) -> Result<()> {
    use crate::cpa::observe::{identity, imported};
    use crate::oauth::{AccountKind, cpa_account, unix_time, workspace};
    use crate::storage::{CodexTransfer, StoredGrant};
    let mut incoming = cpa_account(AccountKind::Chatgpt, source)?;
    let principal = identity(&incoming);
    ensure!(workspace(&incoming).is_some(), "缺少 ChatGPT 工作区");
    let rows = store.read_accounts(tx, |a| {
        (a.kind == AccountKind::Chatgpt && identity(&a) == principal).then_some(a.id)
    })?;
    let mut ids = rows.into_iter().flatten();
    let id = ids.next().context("没有匹配的 ChatGPT 账号或工作区")?;
    ensure!(
        ids.next().is_none() && imported(store)?.contains_key(&id),
        "需要唯一的已导入 ChatGPT 账号"
    );
    let (payload, rev, until): (Vec<u8>, i64, u64) = tx.query_row(
        "SELECT payload,revision,refresh_until FROM accounts WHERE id=?1",
        [&id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let mut grant: StoredGrant = store.open_payload(payload, b"apirouter-account-v1")?;
    let local = &grant.account;
    ensure!(
        local.id == id
            && grant
                .transfer
                .as_ref()
                .is_none_or(|b| b.identity == principal && b.marker == marker),
        "账号或原文件不匹配"
    );
    let owned = grant.transfer.as_ref().is_some_and(|b| b.owned);
    let exchanging = grant.transfer.as_ref().is_some_and(|b| b.exchanging);
    let pending = grant.pending_identity.is_some() || exchanging;
    let now = unix_time();
    let changed = incoming.access_token != local.access_token
        || incoming.refresh_token != local.refresh_token
        || incoming.id_token != local.id_token;
    if action == "inspect" {
        println!(
            "site=chatgpt owned={owned} enabled={} refresh_changed={} access_changed={} id_changed={} pending={} busy={} needs_login={} expires_at={} source_expires_at={} earliest_refresh_at={}",
            local.enabled,
            incoming.refresh_token != local.refresh_token,
            incoming.access_token != local.access_token,
            incoming.id_token != local.id_token,
            pending,
            until >= now,
            local.needs_login,
            local.expires_at,
            incoming.expires_at,
            local.earliest_refresh_at
        );
        return Ok(());
    }
    ensure!(
        !pending && until < now,
        "账号正在续期或等待身份核验，不能交接"
    );
    if action == "take" {
        ensure!(
            !owned && local.enabled && incoming.enabled && incoming.expires_at > now + 120,
            "账号已接管、停用或即将过期"
        );
        ensure!(!local.needs_login || changed, "当前授权需要重新登录");
        if incoming.refresh_token == local.refresh_token {
            incoming.earliest_refresh_at =
                incoming.earliest_refresh_at.max(local.earliest_refresh_at);
        }
        incoming.id = id.clone();
        incoming.name = local.name.clone();
        incoming.revision = rev + 1;
        incoming.validate()?;
        grant.account = incoming;
        grant.transfer = Some(CodexTransfer {
            identity: principal,
            marker: marker.to_vec(),
            owned: true,
            renewed_at: 0,
            exchanging: false,
        });
    } else {
        ensure!(
            owned
                && !local.needs_login
                && !local.access_token.is_empty()
                && !local.refresh_token.is_empty(),
            "未接管或最新授权尚不可用，请保留现状"
        );
        let binding = grant.transfer.as_mut().context("缺少交接标记")?;
        let mut out = source.clone();
        if changed || incoming.expires_at != local.expires_at {
            out["access_token"] = json!(local.access_token);
            out["refresh_token"] = json!(local.refresh_token);
            out["id_token"] = json!(local.id_token);
            out["scope"] = json!(local.scope);
            out["expired"] = time_like(&source["expired"], local.expires_at)?;
            if source.get("expires_at").is_some() {
                out["expires_at"] = time_like(&source["expires_at"], local.expires_at)?;
            }
            if binding.renewed_at > 0 {
                let at = binding.renewed_at;
                out["last_refresh"] = time_like(&source["last_refresh"], at)?;
                if source.get("timestamp").is_some() {
                    out["timestamp"] = time_like(&source["timestamp"], at)?;
                }
                if source.get("expires_in").is_some() {
                    out["expires_in"] = json!(local.expires_at.saturating_sub(at));
                }
            }
        }
        if incoming.earliest_refresh_at != local.earliest_refresh_at {
            if source.get("earliest_refresh_at").is_some() && local.earliest_refresh_at != 0 {
                out["earliest_refresh_at"] =
                    time_like(&source["earliest_refresh_at"], local.earliest_refresh_at)?;
            } else {
                out["earliest_refresh_at"] = json!(local.earliest_refresh_at);
            }
        }
        let check = cpa_account(AccountKind::Chatgpt, &out)?;
        ensure!(
            identity(&check) == principal
                && check.access_token == local.access_token
                && check.refresh_token == local.refresh_token
                && check.id_token == local.id_token
                && check.expires_at == local.expires_at
                && check.earliest_refresh_at == local.earliest_refresh_at,
            "回退授权校验失败"
        );
        return_latest(path.parent().context("交接目录缺失")?, path, &out)?;
        binding.owned = false;
    }
    let sealed = store.seal_payload(&grant, b"apirouter-account-v1")?;
    ensure!(
        tx.execute(
            "UPDATE accounts SET payload=?1, revision=revision+1 WHERE id=?2 AND revision=?3",
            rusqlite::params![sealed, id, rev]
        )? == 1,
        "账号已变化"
    );
    Ok(())
}
