//! Durable hand-off between the managed gateway and a short-lived producer.
//! Only an unclaimed row may start inference. A running producer owns the
//! upstream stream through gateway restarts. Completion is a durable receipt,
//! settled by the manager before its terminal event is visible to clients.
use super::*;
use crate::{Store, access::Access, stats::JobMeter};
use anyhow::ensure;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior::Immediate, params};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::PathBuf};

mod worker;
pub use worker::run_response_worker;

const QUEUED: i64 = 0;
const RUNNING: i64 = 1;
const FINISHED: i64 = 2;
const SETTLED: i64 = 3;
fn now() -> u64 {
    crate::oauth::unix_time()
}

#[derive(Clone)]
struct Disk {
    store: Arc<Store>,
    connection: Arc<Mutex<Connection>>,
}
impl Disk {
    fn open(store: Arc<Store>) -> Result<Self> {
        let conn = store.connect()?;
        conn.execute_batch("PRAGMA synchronous=FULL;")?;
        Ok(Self {
            store,
            connection: Arc::new(Mutex::new(conn)),
        })
    }
    async fn run<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Store, &mut Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let disk = self.clone();
        tokio::task::spawn_blocking(move || {
            let mut db = disk.connection.lock().unwrap();
            f(&disk.store, &mut db)
        })
        .await?
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Options {
    channels: Option<PathBuf>,
    observer: Option<PathBuf>,
    #[serde(default)]
    client_source: Option<PathBuf>,
    no_refresh: bool,
}

pub(super) struct Producer {
    disk: Disk,
    owner: String,
    account: String,
    id: String,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    observer: Option<PathBuf>,
    client_source: Option<PathBuf>,
}

impl Disk {
    // Retry only read-only authorization work and local idempotent writes,
    // never a model request, OAuth exchange or an ambiguous task claim.
    async fn confirm<T: Send + 'static, F>(&self, f: F) -> Result<T>
    where
        F: Fn(&Store, &mut Connection) -> Result<T> + Clone + Send + 'static,
    {
        // Source RPCs must not own the lock used for event checkpoints
        // and cancellation. Use an independent connection for these
        // infrequent checks and the FULL-synchronous pre-send barrier.
        let run = |f: F| {
            let store = self.store.clone();
            tokio::task::spawn_blocking(move || -> Result<T> {
                let mut db = store.connect()?;
                db.execute_batch("PRAGMA synchronous=FULL;")?;
                f(&store, &mut db)
            })
        };
        let until = Instant::now() + Duration::from_secs(8);
        for delay in [150, 450, 1000, 2000] {
            match run(f.clone()).await? {
                Ok(value) => return Ok(value),
                Err(e) if Instant::now() >= until => return Err(e),
                Err(_) => tokio::time::sleep(Duration::from_millis(delay)).await,
            }
        }
        run(f).await?
    }
}

impl Registry {
    pub(in crate::gateway) async fn refresh_grants(
        &self,
        gateway: &Gateway,
    ) -> Result<(), ApiError> {
        #[cfg(target_os = "linux")]
        if let Some(run) = &self.producer
            && let Some(path) = run.observer.clone()
        {
            let accounts = gateway.accounts.clone().ok_or_else(unavailable)?;
            let plugins = gateway.plugins.clone().ok_or_else(unavailable)?;
            run.disk
                .confirm(move |_, _| {
                    crate::cpa::observe::follow(&path, &accounts, &plugins)?;
                    Ok(())
                })
                .await
                .map_err(|_| unavailable())?;
        }
        #[cfg(not(target_os = "linux"))]
        let _ = gateway;
        Ok(())
    }

    pub(in crate::gateway) async fn before_send(
        &self,
        gateway: &Gateway,
        meter: Option<JobMeter>,
    ) -> Result<(), ApiError> {
        let Some(run) = &self.producer else {
            return Ok(());
        };
        let meter = meter.ok_or_else(unavailable)?;
        let id = run.id.clone();
        let owner = run.owner.clone();
        let source = run.client_source.clone();
        let account = run.account.clone();
        // execution_gateway keeps exactly the pinned official provider and route.
        let [provider] = gateway.config.providers.as_slice() else { return Err(unavailable()) };
        let [route] = gateway.config.routes.as_slice() else { return Err(unavailable()) };
        let provider = provider.clone();
        let model = route.public_model.clone();
        let accounts = gateway.accounts.clone().ok_or_else(unavailable)?;
        let plugins = gateway.plugins.clone().ok_or_else(unavailable)?;
        let allowed = run.disk.confirm(move |store, db| {
            if !store.job_owner_enabled(&owner, source.as_deref())? {
                return Ok(false);
            }
            // One durable write is the point of no automatic resubmission.
            // Include the prior round's final counters and the next unknown
            // round, even if the process dies before it gets HTTP headers.
            let sealed = store.seal_payload(&meter, &aad(&id, "meter"))?;
            let tx = db.transaction_with_behavior(Immediate)?;
            if !accounts.response_enabled(&tx, &account)? || !plugins.response_enabled(store, &tx)?
                || !store.job_scope(&tx, &owner)?.is_some_and(|scope| scope.allows(&provider, &model)) {
                return Ok(false);
            }
            let active = tx.execute(
                "UPDATE response_jobs SET work=NULL,meter=?1 WHERE id=?2 AND phase=1 AND cancelled=0",
                params![sealed, id],
            )? == 1;
            tx.commit()?;
            Ok(active)
        }).await.map_err(|_| unavailable())?;
        allowed.then_some(()).ok_or_else(unavailable)
    }
}

#[derive(Serialize, Deserialize)]
struct Head {
    retry: Option<Retry>,
    owner: String,
    pin: Parent,
    provider: String,
    request: String,
    stream: bool,
    fields: Value,
    // Keep input for previous_response_id only under the original policy.
    input: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Work {
    options: Options,
    payload: Value,
    session: Option<String>,
    // Only the existing Codex turn allowlist. This is never the caller's
    // header map, the downstream authentication or an OAuth grant.
    turn: BTreeMap<String, Vec<u8>>,
}

fn aad(id: &str, purpose: &str) -> Vec<u8> {
    format!("apirouter-response-v1/{id}/{purpose}").into_bytes()
}

impl Retry {
    // Opaque index for admission. The API key, retry header and request
    // fingerprint are never written in cleartext to the index.
    fn tag(&self, owner: &str) -> [u8; 32] {
        let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
        digest.update(owner.as_bytes());
        digest.update(&self.key);
        digest.finish().as_ref().try_into().unwrap()
    }
}

pub(in crate::gateway) struct Journal {
    disk: Disk,
    access: Arc<Access>,
    options: Options,
}
impl Journal {
    pub(in crate::gateway) fn open(
        store: Arc<Store>,
        access: Arc<Access>,
        channels: Option<PathBuf>,
        observer: Option<PathBuf>,
        no_refresh: bool,
    ) -> Result<Self> {
        let disk = Disk::open(store)?;
        let mut connection = disk.connection.lock().unwrap();
        let schema = connection.transaction_with_behavior(Immediate)?;
        schema.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS response_jobs(
                id TEXT PRIMARY KEY, phase INTEGER NOT NULL CHECK(phase BETWEEN 0 AND 3),
                cancelled INTEGER NOT NULL DEFAULT 0, expires INTEGER NOT NULL DEFAULT 0,
                launches INTEGER NOT NULL DEFAULT 0, retry_ready INTEGER NOT NULL DEFAULT 0,
                head BLOB NOT NULL, work BLOB, result BLOB, meter BLOB,
                first_seq INTEGER NOT NULL DEFAULT 0, next_seq INTEGER NOT NULL DEFAULT 0
            ) WITHOUT ROWID;
            CREATE TABLE IF NOT EXISTS response_events(
                job TEXT NOT NULL, seq INTEGER NOT NULL, end_seq INTEGER NOT NULL,
                batch BLOB NOT NULL, PRIMARY KEY(job,seq)
            ) WITHOUT ROWID;
            CREATE INDEX IF NOT EXISTS response_events_end ON response_events(job,end_seq);
            CREATE TABLE IF NOT EXISTS response_inputs(
                job TEXT PRIMARY KEY, payload BLOB NOT NULL
            ) WITHOUT ROWID;
            CREATE TRIGGER IF NOT EXISTS response_input_delete AFTER DELETE ON response_jobs
                BEGIN DELETE FROM response_inputs WHERE job=OLD.id; END;
            CREATE TABLE IF NOT EXISTS response_retries(
                tag BLOB PRIMARY KEY, job TEXT NOT NULL UNIQUE, expires INTEGER
            ) WITHOUT ROWID;
            CREATE INDEX IF NOT EXISTS response_retries_expiry ON response_retries(expires)
                WHERE expires IS NOT NULL;
            CREATE TRIGGER IF NOT EXISTS response_retry_delete AFTER DELETE ON response_jobs
                BEGIN DELETE FROM response_retries WHERE job=OLD.id AND expires IS NULL; END;
            CREATE TRIGGER IF NOT EXISTS response_jobs_delete AFTER DELETE ON response_jobs
                BEGIN DELETE FROM response_events WHERE job=OLD.id; END;
        ",
        )?;
        // Old managers may have stored the retry identity only in the
        // encrypted head. Keep new keyed admissions fail-closed until all
        // such rows have been indexed or expired, including after a crash.
        let has_column = |name: &str| -> rusqlite::Result<bool> {
            schema.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('response_jobs') WHERE name=?1)",
                [name],
                |r| r.get(0),
            )
        };
        if !has_column("launches")? {
            schema.execute_batch(
                "ALTER TABLE response_jobs ADD COLUMN launches INTEGER NOT NULL DEFAULT 0;
                UPDATE response_jobs SET launches=1 WHERE phase=1;",
            )?;
        }
        if !has_column("retry_ready")? {
            schema.execute_batch(
                "ALTER TABLE response_jobs ADD COLUMN retry_ready INTEGER NOT NULL DEFAULT 0;",
            )?;
        }
        schema.execute_batch("CREATE INDEX IF NOT EXISTS response_retry_unindexed ON response_jobs(id) WHERE retry_ready=0;")?;
        schema.commit()?;
        drop(connection);
        let client_source = access.job_client_source();
        Ok(Self {
            disk,
            access,
            options: Options {
                channels,
                observer,
                client_source,
                no_refresh,
            },
        })
    }
    pub(super) async fn reserved(&self, owner: &str, retry: &Retry) -> Result<bool> {
        let tag = retry.tag(owner);
        self.disk.run(move |_, db| {
            // A settled row can have expired since the last periodic purge.
            let reserved: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM response_retries r LEFT JOIN response_jobs j ON j.id=r.job
                 WHERE r.tag=?1 AND CASE WHEN r.expires IS NOT NULL THEN r.expires>?2
                 ELSE j.phase IS NULL OR j.phase<>3 OR j.expires>?2 END)",
                params![tag.as_slice(),now()], |r|r.get(0))?;
            if !reserved {
                ensure!(db.query_row("SELECT NOT EXISTS(SELECT 1 FROM response_jobs WHERE retry_ready=0)", [], |r|r.get::<_,bool>(0))?, "Retry history is still being recovered");
            }
            Ok(reserved)
        }).await
    }
    pub(super) async fn purge(&self) {
        if self
            .disk
            .run(|_, db| {
                db.execute(
                    "DELETE FROM response_jobs WHERE phase=3 AND expires<=?1",
                    [now()],
                )?;
                db.execute("DELETE FROM response_retries WHERE expires<=?1", [now()])?;
                Ok(())
            })
            .await
            .is_err()
        {
            tracing::warn!("Response journal expiry deferred");
        }
    }
    pub(super) async fn cancel(&self, id: &str) -> Result<(), ApiError> {
        let id = id.to_owned();
        self.disk
            .run(move |_, db| {
                db.execute(
                    "UPDATE response_jobs SET cancelled=1 WHERE id=?1 AND phase<2 AND cancelled=0",
                    [id],
                )?;
                Ok(())
            })
            .await
            .map_err(|_| journal_delayed())
    }
    pub(super) async fn delete(&self, id: &str) -> Result<(), ApiError> {
        let id = id.to_owned();
        let count = self
            .disk
            .run(move |_, db| {
                Ok(db.execute("DELETE FROM response_jobs WHERE id=?1 AND phase=3", [id])?)
            })
            .await
            .map_err(|_| unavailable())?;
        if count == 0 {
            return Err(missing());
        }
        Ok(())
    }
    async fn enqueue(
        &self,
        mut head: Head,
        work: Work,
        evicted: Vec<String>,
    ) -> Result<Option<Head>> {
        self.disk
            .run(move |store, db| {
                let id = &head.pin.id;
                // The immutable, potentially multi-MiB history must not be
                // rewritten in the hot cursor/usage row on every update.
                let history = head.input.take().map(|input| {
                    store.seal_payload(&input, &aad(id, "input"))
                }).transpose()?;
                let envelope = store.seal_payload(&head, &aad(id, "head"))?;
                let task = store.seal_payload(&work, &aad(id, "work"))?;
                let tx = db.transaction_with_behavior(Immediate)?;
                tx.execute(
                    "DELETE FROM response_jobs WHERE phase=3 AND expires<=?1",
                    [now()],
                )?;
                tx.execute("DELETE FROM response_retries WHERE expires<=?1", [now()])?;
                if let Some(retry) = &head.retry {
                    // The on-disk constraint remains authoritative if the manager
                    // did not restore a row or another admission just raced us.
                    if tx.execute(
                        "INSERT OR IGNORE INTO response_retries(tag,job) VALUES(?1,?2)",
                        params![retry.tag(&head.owner).as_slice(), id],
                    )? != 1
                    {
                        return Ok(None);
                    }
                    let keys: usize =
                        tx.query_row("SELECT count(*) FROM response_retries", [], |r| r.get(0))?;
                    ensure!(keys <= 65536, "Response retry index full");
                }
                for victim in evicted {
                    // Eviction removes a large result, not the protection
                    // against resubmitting it in its original lifetime.
                    evict(&tx, &victim)?;
                }
                let count: usize =
                    tx.query_row("SELECT count(*) FROM response_jobs", [], |r| r.get(0))?;
                ensure!(count < MAX_ENTRIES, "Response limit reached");
                tx.execute(
                    "INSERT INTO response_jobs(id,phase,head,work,retry_ready) VALUES (?1,0,?2,?3,1)",
                    params![id, envelope, task],
                )?;
                if let Some(history) = history {
                    tx.execute("INSERT INTO response_inputs(job,payload) VALUES(?1,?2)", params![id, history])?;
                }
                tx.commit()?;
                Ok(Some(head))
            })
            .await
    }
}

fn evict(db: &Connection, id: &str) -> Result<()> {
    db.execute("UPDATE response_retries SET expires=(SELECT expires FROM response_jobs WHERE id=?1 AND phase=3) WHERE job=?1 AND expires IS NULL", [id])?;
    db.execute("DELETE FROM response_jobs WHERE id=?1 AND phase=3", [id])?;
    Ok(())
}

// One coherent database snapshot for a cursor, its tail and its terminal
// receipt. Event batches are encrypted separately so a token delta doesn't
// rewrite an ever-growing transcript. Only the visible suffix is hydrated.
struct Update {
    phase: i64,
    cancel: bool,
    expires: u64,
    first: u64,
    next: u64,
    frames: Vec<Bytes>,
    result: Option<Bytes>,
    meter: Option<JobMeter>,
}

impl Disk {
    async fn read(&self, id: &str, after: u64) -> Result<Update> {
        let id = id.to_owned();
        self.run(move |store,db|{
            let tx=db.transaction()?;
            let (phase,cancel,expires,first,next):(i64,bool,u64,u64,u64)=tx.query_row(
                "SELECT phase,cancelled,expires,first_seq,next_seq FROM response_jobs WHERE id=?1",[&id],
                |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?)))?;
            ensure!(next>=first && next-first<=MAX_EVENTS as u64 && after<=next,"Invalid response cursor");
            let replay=(|| ->Result<Vec<Bytes>> {
            let mut frames=Vec::new();
            let mut cursor=after.max(first);
            if cursor<next {
                let mut q=tx.prepare("SELECT seq,end_seq,batch FROM response_events WHERE job=?1 AND end_seq>?2 ORDER BY end_seq")?;
                let mut rows=q.query(params![id,cursor])?;
                let mut size=0usize;
                while let Some(row)=rows.next()? {
                    let start:u64=row.get(0)?;
                    let end:u64=row.get(1)?;
                    ensure!(start<=cursor && cursor<end && end<=next,"Missing response events");
                    let events:Vec<String>=store.open_payload(row.get(2)?,&aad(&id,&format!("events-{start}-{end}")))?;
                    ensure!(events.len() as u64==end-start,"Invalid response batch");
                    for event in events.into_iter().skip((cursor-start) as usize) {
                        size+=event.len()+96;
                        ensure!(size<=MAX_RESPONSE,"Response journal too large");
                        frames.push(Bytes::from(event));
                    }
                    cursor=end;
                }
            }
            ensure!(cursor==next,"Incomplete response journal");
            Ok(frames)
            })();
            let (first,frames)=match replay{
                Ok(frames)=>(first,frames),
                Err(e) if e.is::<rusqlite::Error>() => return Err(e),
                Err(_) => {
                    // Loss of an optional replay suffix must not block a
                    // valid JSON result or settlement of the usage receipt.
                    tracing::warn!("Response replay unavailable, retrieve as JSON");
                    (next,vec![])
                }
            };
            let (result,meter)=if phase>=FINISHED {
                let (r,m):(Vec<u8>,Option<Vec<u8>>)=tx.query_row("SELECT result,meter FROM response_jobs WHERE id=?1",[&id],|r|Ok((r.get(0)?,r.get(1)?)))?;
                let snapshot=match store.open_payload::<String>(r,&aad(&id,"result")){
                    Ok(s) if s.len()<=MAX_RESPONSE=>s,
                    _=>{
                        tracing::warn!("Stored response unavailable");
                        let b=tx.query_row("SELECT head FROM response_jobs WHERE id=?1",[&id],|r|r.get(0))?;
                        let mut meta=store.open_payload::<Head>(b,&aad(&id,"head"))?.fields;
                        meta["status"]="failed".into();
                        meta["error"]=json!({"code":"storage_error","message":"Stored response is unavailable"});
                        meta.to_string()
                    }
                };
                (Some(Bytes::from(snapshot)),m.map(|b|store.open_payload(b,&aad(&id,"meter"))).transpose()?)
            }else{(None,None)};
            Ok(Update {phase,cancel,expires,first,next,frames,result,meter})
        }).await
    }
    async fn history(&self, head: &mut Head) -> Result<()> {
        // Legacy rows kept this field in their encrypted head. Only the
        // manager needs the input, never the detached producer or reaper.
        if head.input.is_some() {
            return Ok(());
        }
        let id = head.pin.id.clone();
        head.input = self
            .run(move |store, db| {
                let blob = db
                    .query_row(
                        "SELECT payload FROM response_inputs WHERE job=?1",
                        [&id],
                        |r| r.get::<_, Vec<u8>>(0),
                    )
                    .optional()?;
                let Some(blob) = blob else { return Ok(None) };
                match store.open_payload::<String>(blob, &aad(&id, "input")) {
                    Ok(input) if input.len() <= MAX_RESPONSE => Ok(Some(input)),
                    _ => {
                        // Optional history cannot prevent a receipt being
                        // settled or a complete response being retrieved.
                        tracing::warn!("Stored response history unavailable");
                        Ok(None)
                    }
                }
            })
            .await?;
        Ok(())
    }

    async fn head(&self, id: &str) -> Result<Head> {
        let id = id.to_owned();
        self.run(move |store, db| {
            let row = db.query_row("SELECT head FROM response_jobs WHERE id=?1", [&id], |r| {
                r.get(0)
            })?;
            let head: Head = store.open_payload(row, &aad(&id, "head"))?;
            ensure!(
                head.pin.id == id && head.fields["id"] == id,
                "Invalid job identity"
            );
            Ok(head)
        })
        .await
    }
}

impl Head {
    fn started(&self) -> u64 {
        self.fields["created_at"].as_u64().unwrap_or(0)
    }
    fn hydrate(
        &mut self,
        registry: &Registry,
        shutdown: CancellationToken,
        update: Option<&Update>,
    ) -> Result<Arc<Job>> {
        let finalized = update.filter(|d| d.phase >= FINISHED);
        let reserve = if let Some(u) = finalized {
            u.frames.iter().map(|b| b.len() + 96).sum::<usize>()
                + u.result.as_ref().context("Missing job result")?.len()
        } else {
            MAX_RESPONSE * (1 + usize::from(self.stream))
        };
        let input = self
            .input
            .take()
            .map(|x| {
                retain(&registry.memory, x.into_bytes())
                    .map_err(|_| anyhow::anyhow!("Response history limit"))
            })
            .transpose()?;
        let budget = registry
            .memory
            .clone()
            .try_acquire_many_owned(reserve.try_into()?)?;
        let (changed, _) = watch::channel(());
        let state = StateData {
            snapshot: Bytes::from(self.fields.to_string()),
            delayed: false,
            budget,
            pending: None,
            expires: None,
            reusable: false,
            events: VecDeque::new(),
            first: 0,
            next: 0,
            bytes: 0,
        };
        Ok(Arc::new(Job {
            retry: self.retry.clone(),
            admitted: std::sync::atomic::AtomicBool::new(true),
            owner: self.owner.clone(),
            pin: self.pin.clone(),
            model: self.fields["model"]
                .as_str()
                .context("Missing job model")?
                .to_owned(),
            background: true,
            stream: self.stream,
            stored: self.fields["store"] == true,
            input,
            fields: self.fields.clone(),
            state: Mutex::new(state),
            changed,
            cancel: CancellationToken::new(),
            shutdown,
        }))
    }
}

impl Job {
    fn apply(&self, update: Update) {
        let mut s = self.state.lock().unwrap();
        if s.expires.is_some() {
            return;
        }
        let mut notify = false;
        if s.next < update.first {
            s.events.clear();
            s.bytes = 0;
            s.next = update.first;
            s.first = update.first;
            notify = true;
        }
        while s.first < update.first {
            if let Some(b) = s.events.pop_front() {
                s.bytes -= b.len() + 96;
            }
            s.first += 1;
            notify = true;
        }
        for wire in update.frames {
            s.append(wire);
            notify = true;
        }
        debug_assert_eq!(s.next, update.next);
        if let Some(result) = update.result {
            s.reusable = self.input.is_some()
                && serde_json::from_slice::<Value>(&result).is_ok_and(|r| {
                    matches!(r["status"].as_str(), Some("completed" | "incomplete"))
                });
            s.snapshot = result;
            s.expires = Some(
                Instant::now()
                    + Duration::from_secs(
                        update
                            .expires
                            .saturating_sub(now())
                            .min(PERSISTENT_WINDOW.as_secs()),
                    ),
            );
            s.release_unused();
            notify = true;
        } else if update.phase == RUNNING
            && s.snapshot.as_ref().windows(8).any(|w| w == b"\"queued\"")
        {
            let mut r = self.fields.clone();
            r["status"] = "in_progress".into();
            s.snapshot = Bytes::from(r.to_string());
            notify = true;
        }
        drop(s);
        if notify {
            self.changed.send_replace(());
        }
    }
}

impl Registry {
    pub(in crate::gateway) async fn recover(
        self: &Arc<Self>,
        gateway: &Arc<Gateway>,
        startup: bool,
    ) -> Result<()> {
        let Some(journal) = self.journal() else {
            return Ok(());
        };
        // Never clear the repair list on a failed index read. A snapshot
        // also keeps new failed admissions for the next pass.
        let retry = self.restore_pending.lock().unwrap().clone();
        let ids = journal
            .disk
            .run(|_, db| {
                db.execute(
                    "DELETE FROM response_jobs WHERE phase=3 AND expires<=?1",
                    [now()],
                )?;
                let mut q = db.prepare(
                    "SELECT id,retry_ready FROM response_jobs ORDER BY phase,expires DESC LIMIT 257",
                )?;
                let ids = q
                    .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_,bool>(1)?)))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                ensure!(ids.len() <= MAX_ENTRIES, "Response limit reached");
                Ok(ids)
            })
            .await?;
        self.restore_pending
            .lock()
            .unwrap()
            .retain(|id| !retry.contains(id));
        let mut active = Vec::new();
        for (id, retry_ready) in ids {
            if (!startup && !retry.contains(&id)) || self.jobs.lock().unwrap().contains_key(&id) {
                continue;
            }
            if gateway.shutdown.is_cancelled() {
                break;
            }
            let loaded = async {
                let mut head = journal.disk.head(&id).await?;
                if !retry_ready {
                    let tag = head.retry.as_ref().map(|r| r.tag(&head.owner));
                    let name = id.clone();
                    journal.disk.run(move |_, db| {
                        let tx = db.transaction_with_behavior(Immediate)?;
                        if let Some(tag) = tag {
                            tx.execute("INSERT OR IGNORE INTO response_retries(tag,job) VALUES(?1,?2)",
                                params![tag.as_slice(), name])?;
                            ensure!(tx.query_row(
                                "SELECT EXISTS(SELECT 1 FROM response_retries WHERE tag=?1 AND job=?2)",
                                params![tag.as_slice(), name], |r| r.get::<_,bool>(0))?,
                                "Conflicting stored retry identity");
                        }
                        tx.execute("UPDATE response_jobs SET retry_ready=1 WHERE id=?1", [name])?;
                        tx.commit()?;
                        Ok(())
                    }).await?;
                }
                let mut update = journal.disk.read(&id, 0).await?;
                let phase = update.phase;
                let mut observer = None;
                if phase != SETTLED {
                    // Re-reserve before accepting new traffic. The global pool is
                    // 256, including active requests that predate a limit change.
                    let permit = gateway.permits.clone().try_acquire_owned()?;
                    let mut flight = InFlight::new(
                        gateway.stats.clone(),
                        permit,
                        P,
                        head.request.clone(),
                        gateway.shutdown.clone(),
                    );
                    flight.observe_job(head.started(), &head.owner);
                    flight.metadata(
                        head.fields["model"].as_str().context("Invalid model")?,
                        head.stream,
                    );
                    if phase == FINISHED {
                        journal.settle(&head, &mut flight, &mut update).await?;
                        drop(flight);
                        journal.save_history().await;
                    } else {
                        observer = Some(flight);
                    }
                }
                if phase >= FINISHED && update.expires <= now() {
                    journal.delete(&id).await.ok();
                    return Ok::<_, anyhow::Error>(());
                }
                journal.disk.history(&mut head).await?;
                let restored = {
                    let mut jobs = self.jobs.lock().unwrap();
                    ensure!(jobs.len() < MAX_ENTRIES && !self.workers.is_closed(), "No recovery slot");
                    head.hydrate(self, gateway.shutdown.clone(), Some(&update)).map(|job| {
                        job.apply(update);
                        jobs.insert(id.clone(), job.clone());
                        job
                    })
                };
                let job = match restored {
                    Ok(job) => job,
                    Err(_) if phase >= FINISHED => {
                        // Active producers were reserved first. When recovering
                        // a full cache, discard only already-settled old results.
                        let name = id.clone();
                        journal
                            .disk
                            .run(move |_, db| {
                                let tx = db.transaction_with_behavior(Immediate)?;
                                evict(&tx, &name)?;
                                tx.commit()?;
                                Ok(())
                            })
                            .await?;
                        return Ok(());
                    }
                    Err(e) => return Err(e),
                };
                if let Some(flight) = observer {
                    active.push((head, job.clone(), flight));
                }
                Ok(())
            }
            .await;
            if loaded.is_err() {
                // Isolate a damaged record. Never infer that the original
                // request was unsent from a missing or unreadable payload.
                if startup {
                    tracing::warn!("Stored background response recovery deferred");
                }
                self.restore_pending.lock().unwrap().insert(id);
            }
        }
        for (head, job, flight) in active {
            self.workers
                .spawn(journal.clone().observe(head, job, flight));
        }
        Ok(())
    }
}

impl Launch {
    pub(in crate::gateway) async fn persist(
        self,
        registry: Arc<Registry>,
        journal: Arc<Journal>,
        dispatch: Dispatch,
        candidate: Candidate,
        active: Option<transport::Active>,
    ) -> Response {
        let Self {
            job,
            reader,
            token,
            evicted,
        } = self;
        let Dispatch {
            inference,
            session,
            headers,
            mut in_flight,
            request_id,
            ..
        } = dispatch;
        let head = Head {
            retry: job.retry.clone(),
            pin: job.pin.clone(),
            fields: job.fields.clone(),
            owner: job.owner.clone(),
            provider: candidate.provider.id,
            stream: job.stream,
            request: request_id.clone(),
            input: job
                .input
                .as_ref()
                .map(|x| std::str::from_utf8(x).unwrap().to_owned()),
        };
        let work = Work {
            options: journal.options.clone(),
            payload: inference.payload,
            session,
            turn: clock::forwarded(&headers)
                .iter()
                .map(|(k, v)| (k.to_string(), v.as_bytes().to_vec()))
                .collect(),
        };
        let (send, wait) = tokio::sync::oneshot::channel();
        let initial = job.snapshot();
        let task = job.clone();
        // Complete the admission even if the client disappears during the
        // SQLite commit. No accepted response id precedes durable storage.
        tokio::spawn(async move {
            let _token = token;
            match journal.enqueue(head, work, evicted.clone()).await {
                Ok(Some(head)) => {
                    drop(evicted);
                    in_flight.observe_job(head.started(), &head.owner);
                    task.admitted
                        .store(true, std::sync::atomic::Ordering::Release);
                    let _ = send.send(Ok(()));
                    journal.observe(head, task, in_flight).await;
                }
                Ok(None) => {
                    registry.jobs.lock().unwrap().remove(&task.pin.id);
                    registry.restore_pending.lock().unwrap().extend(evicted);
                    in_flight.ignore_replay();
                    let _ = send.send(Err(conflict("This Idempotency-Key is already reserved")));
                }
                Err(_) => {
                    registry.jobs.lock().unwrap().remove(&task.pin.id);
                    // The old results still occupy SQLite if the transaction
                    // rolled back. Reconcile the new ID as well if commit
                    // acknowledgement was lost. Never infer delivery here.
                    let mut pending = registry.restore_pending.lock().unwrap();
                    pending.extend(evicted);
                    pending.insert(task.pin.id.clone());
                    drop(pending);
                    // Only a committed receipt may enter the ledger if
                    // acknowledgement of the enqueue itself was ambiguous.
                    in_flight.ignore_replay();
                    let _ = send.send(Err(journal_delayed().into_response()));
                }
            }
        });
        match wait.await {
            Ok(Ok(())) => (),
            Ok(Err(e)) => return e,
            Err(_) => return unavailable().into_response(),
        }
        let mut response = if let Some(reader) = reader {
            job.subscribe(0, reader, active, None)
                .unwrap_or_else(IntoResponse::into_response)
        } else {
            send_json(initial)
        };
        response
            .headers_mut()
            .insert("x-request-id", request_id_header(&request_id));
        response
            .headers_mut()
            .insert("x-response-id", request_id_header(&job.pin.id));
        response
    }
}

impl Journal {
    /// The receipt is gone once a job is settled, so its record must not wait
    /// for the next regular checkpoint.
    async fn save_history(&self) {
        let access = self.access.clone();
        let _ = tokio::task::spawn_blocking(move || access.flush()).await;
    }
    async fn settle(&self, head: &Head, flight: &mut InFlight, update: &mut Update) -> Result<()> {
        let meter = update
            .meter
            .as_ref()
            .context("Missing durable usage receipt")?;
        let record = flight.job_record(meter, &head.provider, &head.pin.route);
        let access = self.access.clone();
        let id = head.pin.id.clone();
        // A producer can finish with the gateway down. Give its first
        // publication a retrieval window even if the producer's TTL elapsed.
        // Only a transition from FINISHED can extend this deadline.
        let expires = update.expires.max(now().saturating_add(SHORT.as_secs()));
        let (claimed, record) = tokio::task::spawn_blocking(move || -> Result<_> {
            Ok((access.settle_job(&id, &record, expires)?, record))
        })
        .await??;
        // Cleanup also covers producers that died just after commit.
        worker::remove_lock(&self.disk.store, &head.pin.id);
        if claimed {
            update.expires = expires;
            flight.publish_job(self.access.clone(), record);
        }
        Ok(())
    }

    async fn observe(self: Arc<Self>, head: Head, job: Arc<Job>, mut flight: InFlight) {
        let id = &head.pin.id;
        let mut started: Option<Instant> = None;
        let mut launches = 0;
        let mut check = Instant::now();
        let mut failed_since: Option<Instant> = None;
        loop {
            if job.shutdown.is_cancelled() {
                return;
            }
            let cursor = job.state.lock().unwrap().next;
            let step = async {
                let mut update = self.disk.read(id, cursor).await?;
                if update.phase == FINISHED {
                    self.settle(&head, &mut flight, &mut update).await?;
                }
                let done = update.phase >= FINISHED;
                let phase = update.phase;
                let cancelled = update.cancel;
                // Never race a user cancellation with a fresh submission.
                job.apply(update);
                if done {
                    return Ok::<_, anyhow::Error>(true);
                }
                let allowed = self.access.job_allowed(&head.owner);
                if !allowed && !cancelled {
                    self.cancel(id)
                        .await
                        .map_err(|_| anyhow::anyhow!("Couldn't halt revoked job"))?;
                }
                if phase == QUEUED {
                    if cancelled
                        || !allowed
                        || now() > head.started().saturating_add(PERSISTENT_WINDOW.as_secs())
                    {
                        self.disk.abandon(id, QUEUED, cancelled || !allowed).await?;
                    } else if started.is_none_or(|t| t.elapsed() > Duration::from_secs(6))
                        && launches < 3
                    {
                        launches += 1;
                        started = Some(Instant::now());
                        if worker::launch(&self.disk.store, id).await.is_err() {
                            // The prior invocation may already own the unit.
                            // The DB claim, not process creation, is decisive.
                            tracing::warn!("Background producer start not confirmed");
                        }
                    } else if launches >= 3
                        && started.is_some_and(|t| t.elapsed() > Duration::from_secs(8))
                    {
                        self.disk.abandon(id, QUEUED, false).await?;
                    }
                } else if Instant::now() >= check {
                    started = None;
                    launches = 0;
                    check = Instant::now() + Duration::from_secs(1);
                    // A live producer holds this lock throughout its upstream
                    // exchange, including while the gateway is being replaced.
                    self.disk.check_owner(id).await?;
                }
                Ok(false)
            }
            .await;
            match step {
                Ok(true) => {
                    drop(flight);
                    return self.save_history().await;
                }
                Ok(false) => {
                    if failed_since.take().is_some() {
                        job.state.lock().unwrap().delayed = false;
                        job.changed.send_replace(());
                        tracing::info!("Durable response synchronization restored");
                    }
                }
                Err(_) => {
                    if failed_since.is_none() {
                        tracing::warn!("Durable response synchronization deferred");
                    }
                    if failed_since.get_or_insert_with(Instant::now).elapsed()
                        >= Duration::from_secs(10)
                        && !job.delayed()
                    {
                        job.state.lock().unwrap().delayed = true;
                        job.changed.send_replace(());
                    }
                }
            }
            let delay = if job.delayed() {
                2000
            } else if failed_since.is_some() {
                500
            } else if job.stream && job.changed.receiver_count() > 0 {
                45
            } else {
                200
            };
            tokio::select! {
                _=job.shutdown.cancelled()=>return,
                _=tokio::time::sleep(Duration::from_millis(delay))=>(),
            }
        }
    }
}

// The producer is the sole writer of events. Commit the cursor, metering
// checkpoint and any terminal result atomically. A gateway that only sees
// an older cursor waits for the commit, never reissues an inference.
struct Batch {
    id: String,
    seq: u64,
    first: u64,
    next: u64,
    frames: Vec<Bytes>,
    result: Option<Bytes>,
    expires: u64,
    meter: Option<JobMeter>,
}

impl Job {
    fn batch(&self, cursor: u64, meter: Option<JobMeter>) -> Batch {
        let s = self.state.lock().unwrap();
        let seq = cursor.max(s.first);
        Batch {
            id: self.pin.id.clone(),
            seq,
            first: s.first,
            next: s.next,
            frames: s
                .events
                .iter()
                .skip((seq - s.first) as usize)
                .cloned()
                .collect(),
            result: s.expires.map(|_| s.snapshot.clone()),
            expires: s.expires.map_or(0, |t| {
                now() + t.saturating_duration_since(Instant::now()).as_secs() + 1
            }),
            meter,
        }
    }
}

impl Batch {
    fn cancel(&mut self, head: Head) -> Result<()> {
        let mut r = head.fields;
        r["status"] = "cancelled".into();
        self.result = Some(Bytes::from(r.to_string()));
        if head.stream {
            let seq = self.next.checked_sub(1).context("Missing terminal event")?;
            let event = json!({"type":"response.cancelled","sequence_number":seq,"response":r});
            *self.frames.last_mut().context("Missing terminal frame")? =
                Bytes::from(format!("event: response.cancelled\ndata: {event}\n\n"));
        }
        let meter = self
            .meter
            .as_mut()
            .context("Missing cancellation receipt")?;
        meter.outcome = crate::stats::Outcome::Cancelled;
        meter.status = meter.status.filter(|s| *s == 200);
        Ok(())
    }

    fn seal_events(&self, store: &Store) -> Result<Vec<(u64, u64, Vec<u8>)>> {
        let mut batches = Vec::new();
        let mut index = 0usize;
        while index < self.frames.len() {
            let mut frames = Vec::new();
            let mut len = 0;
            let start = self.seq + index as u64;
            while index < self.frames.len() && len < 128 * 1024 {
                let frame = &self.frames[index];
                len += frame.len() + 96;
                frames.push(std::str::from_utf8(frame)?);
                index += 1;
            }
            let end = self.seq + index as u64;
            let context = aad(&self.id, &format!("events-{start}-{end}"));
            batches.push((start, end, store.seal_payload(&frames, &context)?));
        }
        Ok(batches)
    }
}

impl Disk {
    async fn write(&self, phase: i64, mut batch: Batch) -> Result<()> {
        self.run(move |store, db| {
            let mut cancelled = false;
            loop {
                // Serialize and seal outside the SQLite writer lock. New
                // cancellations and other producers can still make progress.
                let id = &batch.id;
                let result = batch.result.as_ref().map(|v| {
                    store.seal_payload(&std::str::from_utf8(v)?, &aad(id, "result"))
                }).transpose()?;
                let meter = batch.meter.as_ref().map(|m| store.seal_payload(m, &aad(id, "meter"))).transpose()?;
                let state = if result.is_some() {
                    ensure!(meter.is_some(), "Missing terminal meter");
                    FINISHED
                } else { RUNNING };
                let batches = batch.seal_events(store)?;
                let tx = db.transaction_with_behavior(Immediate)?;
                let prior = tx.query_row(
                    "SELECT cancelled,first_seq,next_seq FROM response_jobs WHERE id=?1 AND phase=?2",
                    params![id, phase], |r| Ok((r.get::<_, bool>(0)?,r.get::<_,u64>(1)?,r.get::<_,u64>(2)?)),
                ).optional()?;
                let Some((stopped, first, next)) = prior else {
                    // A claim can beat an attempt to abandon a queued row.
                    return Ok(());
                };
                ensure!(next <= batch.seq && first <= batch.first, "Response cursor moved backwards");
                if stopped && state == FINISHED && !cancelled {
                    let cipher = tx.query_row("SELECT head FROM response_jobs WHERE id=?1", [id],
                        |r| r.get::<_, Vec<u8>>(0))?;
                    drop(tx);
                    // This bit cannot be cleared. Rebuild just the terminal
                    // decision and recheck the phase before committing.
                    let head = store.open_payload(cipher, &aad(id, "head"))?;
                    batch.cancel(head)?;
                    cancelled = true;
                    continue;
                }
                tx.execute(
                    "UPDATE response_jobs SET phase=?1, first_seq=?2,next_seq=?3,result=?4,
                     meter=coalesce(?5,meter),expires=?6,work=CASE WHEN ?1=2 THEN NULL ELSE work END
                     WHERE id=?7 AND phase=?8",
                    params![state,batch.first,batch.next,result,meter,batch.expires,id,phase],
                )?;
                if batch.first > first {
                    tx.execute("DELETE FROM response_events WHERE job=?1 AND end_seq<=?2",params![id,batch.first])?;
                }
                for (start,end,cipher) in batches {
                    tx.execute("INSERT INTO response_events VALUES(?1,?2,?3,?4)",params![id,start,end,cipher])?;
                }
                tx.commit()?;
                return Ok(());
            }
        }).await
    }

    async fn abandon(&self, id: &str, phase: i64, cancelled: bool) -> Result<()> {
        let mut head = self.head(id).await?;
        let u = self.read(id, 0).await?;
        if u.phase != phase {
            return Ok(());
        }
        let cursor = u.next;
        let cancelled = cancelled || u.cancel;
        let registry = Registry::default();
        let job = head.hydrate(&registry, CancellationToken::new(), None)?;
        job.apply(u);
        let name = id.to_owned();
        let mut meter = self
            .run(move |store, db| {
                let blob = db.query_row(
                    "SELECT meter FROM response_jobs WHERE id=?1",
                    [&name],
                    |r| r.get::<_, Option<Vec<u8>>>(0),
                )?;
                Ok(blob
                    .map(|b| store.open_payload::<JobMeter>(b, &aad(&name, "meter")))
                    .transpose()?
                    .unwrap_or_default())
            })
            .await?;
        meter.outcome = if cancelled {
            crate::stats::Outcome::Cancelled
        } else if phase == QUEUED {
            crate::stats::Outcome::Failed
        } else {
            crate::stats::Outcome::Interrupted
        };
        if meter.status.is_none() && !cancelled {
            meter.status = Some(503)
        }
        // Unknown delivery cannot be inferred from an absent usage count.
        // Never send this request to a second producer.
        job.stop(cancelled, if phase == QUEUED { 503 } else { 0 });
        self.write(phase, job.batch(cursor, Some(meter))).await
    }
}
