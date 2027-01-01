//! Single-job execution in the same server binary, with no listener, API key
//! or parallel manager. On systemd, the transient unit outlives the manager
//! cgroup and is collected on exit. A durable claim is never released for
//! retry, even if a process dies between sending and receiving headers.
use super::*;
use crate::{
    oauth::Accounts,
    plugins::Plugins,
    stats::{MeterSlot, Outcome},
};
use std::{
    fs::{File, OpenOptions},
    process::Stdio,
};

fn valid_id(id: &str) -> bool {
    id.strip_prefix(PREFIX)
        .is_some_and(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()))
}

pub(super) async fn launch(store: &Store, id: &str) -> Result<()> {
    ensure!(valid_id(id), "Invalid response id");
    let executable = std::env::current_exe()?;
    let directory = std::path::absolute(store.data_path())?;
    let supervised = cfg!(target_os = "linux") && std::env::var_os("INVOCATION_ID").is_some();
    let mut command = if supervised {
        let mut c = tokio::process::Command::new("/usr/bin/systemd-run");
        c.args([
            "--user",
            "--quiet",
            "--collect",
            "--service-type=exec",
            "--property=NoNewPrivileges=yes",
            "--property=UMask=0077",
            "--property=LimitCORE=0",
            "--property=RuntimeMaxSec=26h",
            "--property=StandardOutput=null",
            "--property=StandardError=null",
        ])
        .arg(format!("--unit=kurouter-job-{id}.service"))
        .arg("--")
        .arg(executable);
        c
    } else {
        let c = tokio::process::Command::new(executable);
        #[cfg(windows)]
        let c = {
            let mut c = c;
            c.creation_flags(0x08000000);
            c
        };
        c
    };
    // The only arguments are the trusted installation path and a random ID.
    // A detached worker opens the same encrypted store and resolves the
    // pinned grant through the normal account and channel ownership checks.
    let mut child = command
        .arg("--internal-response-worker")
        .arg(directory)
        .arg(id)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(false)
        .spawn()?;
    if supervised {
        ensure!(
            timeout(Duration::from_secs(8), child.wait())
                .await??
                .success(),
            "Background launch unavailable"
        );
    } else {
        tokio::spawn(async move {
            let _ = child.wait().await;
        });
    }
    Ok(())
}

fn path(store: &Store, id: &str) -> Result<PathBuf> {
    ensure!(valid_id(id), "Invalid response id");
    Ok(store.data_path().join(format!(".{id}.lock")))
}

fn lock(store: &Store, id: &str) -> Result<Option<File>> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path(store, id)?)?;
    match fs2::FileExt::try_lock_exclusive(&file) {
        Ok(()) => Ok(Some(file)),
        Err(e)
            if e.kind() == std::io::ErrorKind::WouldBlock
                || e.raw_os_error() == fs2::lock_contended_error().raw_os_error() =>
        {
            Ok(None)
        }
        Err(e) => Err(e.into()),
    }
}

impl Disk {
    async fn try_owner_lock(&self, id: &str) -> Result<Option<File>> {
        let store = self.store.clone();
        let name = id.to_owned();
        tokio::task::spawn_blocking(move || lock(&store, &name)).await?
    }
    pub(super) async fn check_owner(&self, id: &str) -> Result<()> {
        if let Some(held) = self.try_owner_lock(id).await? {
            // Recheck phase while holding the producer's lock. A producer
            // that finished since our poll has already written its receipt.
            let key = id.to_owned();
            let reset=self.run(move|_,db|Ok(db.execute(
                "UPDATE response_jobs SET phase=0 WHERE id=?1 AND phase=1 AND work IS NOT NULL AND cancelled=0 AND launches<3",[key])?)).await?;
            if reset == 0 {
                self.abandon(id, RUNNING, false).await?;
            }
            // A retriable row must keep this inode across hand-offs. An
            // unlink after unlock could split the new owner's file lock.
            drop(held);
        }
        Ok(())
    }
    async fn cancelled(&self, id: &str) -> Result<bool> {
        let id = id.to_owned();
        self.run(move |_, db| {
            Ok(db
                .query_row(
                    "SELECT cancelled FROM response_jobs WHERE id=?1 AND phase=1",
                    [&id],
                    |r| r.get::<_, bool>(0),
                )
                .optional()?
                .unwrap_or(true))
        })
        .await
    }
    async fn claim(&self, id: &str) -> Result<Option<Work>> {
        let id = id.to_owned();
        self.run(move |store, db| {
            let body = db
                .query_row(
                    "SELECT work FROM response_jobs WHERE id=?1 AND phase=0 AND cancelled=0",
                    [&id],
                    |r| r.get::<_, Vec<u8>>(0),
                )
                .optional()?;
            let Some(body) = body else { return Ok(None) };
            // Decode the immutable envelope without owning the writer
            // lock. The conditional UPDATE is the sole authority to run.
            let work: Work = store.open_payload(body, &aad(&id, "work"))?;
            let claimed = db.execute(
                "UPDATE response_jobs SET phase=1,launches=launches+1
                WHERE id=?1 AND phase=0 AND cancelled=0 AND launches<3",
                [&id],
            )?;
            Ok((claimed == 1).then_some(work))
        })
        .await
    }
}

// Poll permissions concurrently with inference. A slow projection
// cannot stall the SSE reader, its durable checkpoints or a cancellation.
async fn watch_owner(store: Arc<Store>, owner: String, source: Option<PathBuf>) -> Result<()> {
    let mut failed = None;
    loop {
        let disk = store.clone();
        let id = owner.clone();
        let path = source.clone();
        match tokio::task::spawn_blocking(move || disk.job_owner_enabled(&id, path.as_deref()))
            .await?
        {
            Ok(true) => failed = None,
            Ok(false) => return Ok(()),
            Err(e) => {
                if failed.get_or_insert_with(Instant::now).elapsed() > Duration::from_secs(30) {
                    return Err(e);
                }
            }
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

pub async fn run_response_worker(directory: PathBuf, id: &str) -> Result<()> {
    ensure!(valid_id(id), "Invalid job id");
    let disk = tokio::task::spawn_blocking(move || {
        Disk::open(Arc::new(Store::open_mode(&directory, false)?))
    })
    .await??;
    let Some(held) = disk.try_owner_lock(id).await? else {
        return Ok(());
    };
    let mut active = None;
    let result = drive(&disk, id, &mut active).await;
    // Cancellation drops the inference future, not an OAuth exchange
    // already in flight. Persist its outcome before this runtime exits.
    if let Some(gateway) = active
        && let Some(accounts) = &gateway.accounts
    {
        accounts.drain_rotations().await;
    }
    drop(held);
    // Only a terminal row (or a deleted one) can safely lose its lock path.
    let name = id.to_owned();
    if matches!(
        disk.run(move |_, db| {
            Ok(db.query_row(
                "SELECT NOT EXISTS(SELECT 1 FROM response_jobs WHERE id=?1 AND phase<2)",
                [name],
                |r| r.get::<_, bool>(0),
            )?)
        })
        .await,
        Ok(true)
    ) {
        remove_lock(&disk.store, id);
    }
    result
}

pub(super) fn remove_lock(store: &Store, id: &str) {
    if let Ok(file) = path(store, id) {
        let _ = std::fs::remove_file(file);
    }
}

async fn drive(disk: &Disk, id: &str, active: &mut Option<Arc<Gateway>>) -> Result<()> {
    let Some(work) = disk.claim(id).await? else {
        return Ok(());
    };
    let mut head = disk.head(id).await?;
    let job = head.hydrate(&Registry::default(), CancellationToken::new(), None)?;
    let meter = MeterSlot::default();
    let mut last = JobMeter::default();
    let initial = disk.read(id, 0).await?;
    let mut cursor = initial.next;
    job.apply(initial);
    let owner = head.owner.clone();
    let source = work
        .options
        .client_source
        .clone()
        .or_else(|| work.options.observer.clone());
    let authorization = watch_owner(disk.store.clone(), owner, source);
    tokio::pin!(authorization);
    let mut io_error = None;
    let mut next_poll = Instant::now();
    let result = {
        let execution = execute(
            disk.clone(),
            &head,
            job.clone(),
            work,
            meter.clone(),
            active,
        );
        tokio::pin!(execution);
        let mut tick = tokio::time::interval(Duration::from_millis(45));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                verified = &mut authorization => break verified.err().map(|_| Err(unavailable())),
                out=&mut execution=>break Some(out),
                _=tick.tick()=>{
                    if Instant::now() < next_poll
                        && job.state.lock().unwrap().next == cursor
                        && meter.lock().unwrap().is_none() {
                        continue;
                    }
                    match disk.cancelled(id).await {
                        Ok(true) => break None,
                        Ok(false) => (),
                        Err(_) => {
                            if io_error.get_or_insert_with(Instant::now).elapsed() > Duration::from_secs(30) {
                                break Some(Err(unavailable()));
                            }
                            next_poll = Instant::now() + Duration::from_millis(250);
                            continue;
                        }
                    }
                    let current = meter.lock().unwrap().take();
                    if let Some(m) = &current { last = m.clone(); }
                    let batch = job.batch(cursor, current);
                    if batch.next > cursor || batch.meter.is_some() {
                        let until = batch.next;
                        let retry_meter = batch.meter.clone();
                        if disk.write(RUNNING,batch).await.is_ok() {
                            cursor = until;
                            io_error = None;
                        } else {
                            if io_error.get_or_insert_with(Instant::now).elapsed() > Duration::from_secs(30) {
                                break Some(Err(unavailable()));
                            }
                            *meter.lock().unwrap() = retry_meter;
                        }
                        next_poll = Instant::now();
                    } else {
                        io_error = None;
                        next_poll = Instant::now() + Duration::from_millis(250);
                    }
                }
            }
        }
    };
    // The execution future and its InFlight have been dropped. No final
    // counter can arrive after this point, including on explicit cancel.
    if let Some(m) = meter.lock().unwrap().take() {
        last = m;
    }
    match result {
        Some(Ok(())) => {
            last.outcome = Outcome::Success;
        }
        Some(Err(_)) if job.cancel.is_cancelled() => {
            job.stop(true, 0);
            last.outcome = Outcome::Cancelled;
        }
        Some(Err(e)) => {
            job.stop(false, e.status.as_u16());
            last.outcome = if job.stream {
                Outcome::Interrupted
            } else {
                Outcome::Failed
            };
            last.status.get_or_insert(e.status.as_u16());
        }
        None => {
            job.stop(true, 0);
            last.outcome = Outcome::Cancelled;
        }
    }
    // Retry only the local commit. Never execute the model twice.
    for attempt in 0..36 {
        let batch = job.batch(cursor, Some(last.clone()));
        if disk.write(RUNNING, batch).await.is_ok() {
            return Ok(());
        }
        // A large result can fail to fit while the usage receipt still
        // fits. Preserve the last known counters even under disk pressure.
        let fallback = last.clone();
        let key = id.to_owned();
        let _ = disk
            .run(move |store, db| {
                let meter = store.seal_payload(&fallback, &aad(&key, "meter"))?;
                db.execute(
                    "UPDATE response_jobs SET meter=?1 WHERE id=?2 AND phase=1",
                    params![meter, key],
                )?;
                Ok(())
            })
            .await;
        tokio::time::sleep(Duration::from_millis(100 << attempt.min(5))).await;
    }
    anyhow::bail!("Could not commit response")
}

// Recreate only the ChatGPT side of the selected route. No parallel gateway,
// client manager, plugin vault, native scheduler or alternate supplier.
async fn execution_gateway(
    disk: &Disk,
    head: &Head,
    opts: Options,
) -> Result<(Arc<Gateway>, Arc<crate::access::ClientScope>)> {
    let owner = head.owner.clone();
    let observer = opts.observer.clone();
    let client_source = opts.client_source.clone().or_else(|| observer.clone());
    let source = client_source.clone();
    let account_store = disk.store.clone();
    let (accounts, plugins, config, scope) = disk
        .confirm(move |store, db| {
            ensure!(
                store.job_owner_enabled(&owner, source.as_deref())?,
                "Background client unavailable"
            );
            let scope = store.job_scope(db, &owner)?.context("Background client unavailable")?;
            let config = store.load()?.config;
            let plugins = Arc::new(Plugins::for_response(store, opts.channels.clone())?);
            let accounts = Accounts::managed(account_store.clone(), opts.no_refresh)?;
            accounts.channels(&plugins);
            #[cfg(target_os = "linux")]
            if let Some(path) = opts.observer.as_ref() {
                crate::cpa::observe::bind(&accounts)?;
                crate::cpa::observe::follow(path, &accounts, &plugins)?;
            }
            Ok((accounts, plugins, config, scope))
        })
        .await?;
    let mut config = Gateway::attach(config, &accounts).await?;
    config.providers.retain(|p| {
        p.enabled
            && p.id == head.provider
            && p.protocol == P
            && p.oauth_account.as_ref() == Some(&head.pin.account)
    });
    config.routes.retain(|r| {
        r.enabled
            && r.id == head.pin.route
            && r.provider_id == head.provider
            && r.upstream_model == head.pin.upstream
            && head.fields["model"] == r.public_model
    });
    ensure!(
        config.providers.len() == 1 && config.routes.len() == 1,
        "Background channel no longer available"
    );
    config.gateway_key.clear();
    let gateway = Arc::new(Gateway {
        responses: Arc::new(Registry {
            producer: Some(Producer {
                id: head.pin.id.clone(),
                owner: head.owner.clone(),
                account: head.pin.account.clone(),
                disk: disk.clone(),
                observer,
                client_source,
            }),
            ..Default::default()
        }),
        plugins: Some(plugins),
        config,
        stats: Default::default(),
        client: accounts.client.clone(),
        router: Mutex::new(ModelRouter::default()),
        permits: Arc::new(Semaphore::new(1)),
        shutdown: CancellationToken::new(),
        accounts: Some(accounts),
    });
    Ok((gateway, scope))
}

async fn execute(
    disk: Disk,
    head: &Head,
    job: Arc<Job>,
    work: Work,
    meter: MeterSlot,
    active: &mut Option<Arc<Gateway>>,
) -> Result<(), ApiError> {
    if job.state.lock().unwrap().next == 0 {
        job.begin()?;
    }
    let (gateway, scope) = execution_gateway(&disk, head, work.options)
        .await
        .map_err(|_| unavailable())?;
    *active = Some(gateway.clone());
    let mut live = gateway.available_accounts(P, Some(&job.model)).await?;
    if !live.contains_key(&head.pin.account)
        && let Some(accounts) = &gateway.accounts
    {
        accounts
            .wait_for_verification(&head.pin.account)
            .await
            .map_err(|_| unavailable())?;
        live = gateway.available_accounts(P, Some(&job.model)).await?;
    }
    let inference = crate::protocol::Request::parse(P, work.payload)?;
    if !fits_json_limit(
        &inference.payload,
        gateway.config.settings.max_request_mib * 1024 * 1024,
    ) {
        return Err(bad("Background request exceeds the configured limit"));
    }
    let candidate = {
        let mut router = gateway.router.lock().unwrap();
        router.observe_accounts(&gateway.config, &live);
        let options = router.plan_for(
            &gateway.config,
            &inference,
            work.session.as_deref(),
            |p| {
                p.oauth_account
                    .as_ref()
                    .is_some_and(|id| live.contains_key(id))
            },
            Operation::Inference,
            &scope,
        )?;
        let (p, r) = options
            .into_iter()
            .find(|(p, r)| head.pin.matches(p, r))
            .ok_or_else(unavailable)?;
        Candidate::from((p, r))
    };
    let mut headers = HeaderMap::new();
    for (k, v) in work.turn {
        let k = axum::http::HeaderName::from_bytes(k.as_bytes()).map_err(|_| unavailable())?;
        let v = axum::http::HeaderValue::from_bytes(&v).map_err(|_| unavailable())?;
        headers.insert(k, v);
    }
    let permit = gateway.admit(P, None)?;
    let mut flight = InFlight::new(
        gateway.stats.clone(),
        permit,
        P,
        head.request.clone(),
        gateway.shutdown.clone(),
    );
    flight.metadata(&job.model, head.stream);
    flight.meter_job(head.started(), meter);
    let deadline =
        Instant::now() + Duration::from_secs(gateway.config.settings.request_timeout_secs);
    let dispatch = Dispatch {
        job: Some(job.clone()),
        inference,
        operation: Operation::Inference,
        session: work.session,
        headers: clock::forwarded(&headers),
        active: None,
        deadline,
        in_flight: flight,
        request_id: head.request.clone(),
    };
    // The durable send transaction already checks cancellation together
    // with authorization. Avoid an unprotected extra read before it.
    let response = gateway.execute(dispatch, std::iter::once(candidate)).await;
    if !response.status().is_success() {
        return Err(upstream_error(P, response.status().as_u16()));
    }
    let mut body = response.into_body().into_data_stream();
    while let Some(chunk) = body.next().await {
        chunk.map_err(|_| unavailable())?;
    }
    drop(body);
    job.commit()
}
