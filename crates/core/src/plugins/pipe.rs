//! Bounded, bidirectional RPC on inherited pipes. Only a single reader parses
//! frames on each side. Long native calls can call back into the host while
//! unrelated requests (including stream cancellation) remain in flight.
use super::local;
use super::{Callbacks, MAX_RPC};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    ffi::CStr,
    io::{self, Read, Write},
    path::Path,
    process::{Child, Stdio},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

type Reply = mpsc::SyncSender<Vec<u8>>;
/// How long a call may go on after nobody wants its answer any more.
const GRACE: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 30 });
/// So many calls without an answer, and the next one gets a new process.
const STUCK: usize = 8;
type Handler = dyn Fn(&[u8], &mut [u8]) -> Vec<u8> + Send + Sync;
const OVERLOAD_HOST: &[u8] =
    br#"{"ok":false,"error":{"code":"overloaded","http_status":503,"retry_after_seconds":1,"message":"Too many channel operations"}}"#;
pub(super) const OVERLOAD_WORKER: &[u8] =
    b"\x01{\"ok\":false,\"error\":{\"code\":\"overloaded\",\"http_status\":503,\"retry_after_seconds\":1,\"message\":\"Too many channel operations\"}}";
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RequestError {
    Invalid,
    Overloaded,
    Timeout,
    Broken,
}

struct WriteGuard<'a> {
    deadline: &'a Mutex<Option<Instant>>,
    ready: &'a Condvar,
}
impl Drop for WriteGuard<'_> {
    fn drop(&mut self) {
        *self.deadline.lock().unwrap() = None;
        self.ready.notify_all();
    }
}

pub(super) struct Peer {
    writer: Mutex<Box<dyn Write + Send>>,
    write_deadline: Mutex<Option<Instant>>,
    write_ready: Condvar,
    serial: AtomicU64,
    waiting: Mutex<HashMap<u64, Reply>>,
    /// Calls given up on which the other side still works at.
    stuck: Mutex<HashSet<u64>>,
    broken: AtomicBool,
    busy: AtomicUsize,
    pub touched: Mutex<Instant>,
}
impl Peer {
    pub fn new(writer: impl Write + Send + 'static) -> Arc<Self> {
        Arc::new(Self {
            writer: Mutex::new(Box::new(writer)),
            write_deadline: Mutex::new(None),
            write_ready: Condvar::new(),
            serial: AtomicU64::new(1),
            waiting: Default::default(),
            stuck: Default::default(),
            broken: Default::default(),
            busy: Default::default(),
            touched: Mutex::new(Instant::now()),
        })
    }
    pub fn dead(&self) -> bool {
        self.broken.load(Ordering::Acquire)
    }
    pub fn write_stalled(&self) -> bool {
        self.write_deadline
            .lock()
            .unwrap()
            .is_some_and(|d| d <= Instant::now())
    }
    fn disconnect(&self) {
        self.broken.store(true, Ordering::Release);
        self.waiting.lock().unwrap().clear();
    }
    fn send_with_timeout(
        &self,
        id: u64,
        method: &[u8],
        data: &[u8],
        deadline: Option<Instant>,
        wanted: &dyn Fn() -> bool,
    ) -> io::Result<()> {
        if self.dead() || method.len() > 256 || data.len() > MAX_RPC {
            return Err(io::ErrorKind::InvalidData.into());
        }
        // Reserve the only writer before taking its lock. A queued call
        // can expire without writing a header or breaking anyone else's RPC.
        let mut active = self.write_deadline.lock().unwrap();
        while active.is_some() {
            if let Some(until) = deadline {
                let left = until.checked_duration_since(Instant::now())
                    .ok_or(io::ErrorKind::WouldBlock)?;
                active = self.write_ready.wait_timeout(active, left).unwrap().0;
            } else {
                active = self.write_ready.wait(active).unwrap();
            }
        }
        if self.dead() {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        let now = Instant::now();
        // Nobody may be left to read the answer of a call that had to queue.
        if deadline.is_some_and(|until| until <= now) || !wanted() {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        *active = Some(now + Duration::from_secs(20));
        drop(active);
        let _guard = WriteGuard {
            deadline: &self.write_deadline,
            ready: &self.write_ready,
        };
        let mut out = self.writer.lock().unwrap();
        let mut header = [0u8; 14];
        header[..8].copy_from_slice(&id.to_be_bytes());
        header[8..10].copy_from_slice(&(method.len() as u16).to_be_bytes());
        header[10..].copy_from_slice(&(data.len() as u32).to_be_bytes());
        let result = out.write_all(&header)
            .and_then(|_| out.write_all(method))
            .and_then(|_| out.write_all(data))
            .and_then(|_| out.flush());
        if result.is_err() {
            self.disconnect();
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        Ok(())
    }
    fn send(&self, id: u64, method: &[u8], data: &[u8]) -> io::Result<()> {
        self.send_with_timeout(id, method, data, None, &|| true)
    }
    /// `wanted` says whether anyone still waits for the answer.
    pub fn request(
        &self,
        method: &[u8],
        data: impl AsRef<[u8]>,
        wait: Duration,
        wanted: &dyn Fn() -> bool,
    ) -> std::result::Result<Vec<u8>, RequestError> {
        if method.is_empty() || method.len() > 256 || data.as_ref().len() > MAX_RPC {
            return Err(RequestError::Invalid);
        }
        let deadline = Instant::now() + wait;
        let (tx, rx) = mpsc::sync_channel(1);
        let id = self.serial.fetch_add(1, Ordering::Relaxed);
        {
            let mut map = self.waiting.lock().unwrap();
            if self.dead() {
                return Err(RequestError::Broken);
            }
            if map.len() >= 128 {
                return Err(RequestError::Overloaded);
            }
            map.insert(id, tx);
        }
        // Only the active writer can stall the shared pipe. A slow reply
        // belongs to this id alone and may arrive after its waiter is gone.
        let sent = self.send_with_timeout(id, method, data.as_ref(), Some(deadline), wanted);
        drop(data);
        if let Err(e) = sent {
            if e.kind() == io::ErrorKind::WouldBlock {
                self.waiting.lock().unwrap().remove(&id);
                return Err(RequestError::Overloaded);
            }
            self.disconnect();
            return Err(RequestError::Broken);
        }
        let mut deadline = deadline;
        let mut left = false;
        let result = loop {
            if !left && !wanted() {
                left = true;
                deadline = deadline.min(Instant::now() + GRACE);
            }
            let rest = deadline.saturating_duration_since(Instant::now());
            match rx.recv_timeout(rest.min(Duration::from_secs(1))) {
                Ok(reply) => break Ok(reply),
                Err(mpsc::RecvTimeoutError::Disconnected) => break Err(RequestError::Broken),
                Err(mpsc::RecvTimeoutError::Timeout) if Instant::now() >= deadline => {
                    // Under the same lock as a reply, which may have come just now.
                    let mut waiting = self.waiting.lock().unwrap();
                    if waiting.remove(&id).is_some() {
                        self.stuck.lock().unwrap().insert(id);
                    }
                    break Err(RequestError::Timeout);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        };
        *self.touched.lock().unwrap() = Instant::now();
        result
    }
    fn pump(
        self: &Arc<Self>,
        reader: &mut dyn Read,
        handler: Arc<Handler>,
        runtime: Option<tokio::runtime::Handle>,
        overload: &[u8],
    ) -> Result<()> {
        loop {
            let mut header = [0u8; 14];
            reader.read_exact(&mut header)?;
            let id = u64::from_be_bytes(header[..8].try_into()?);
            let m = u16::from_be_bytes(header[8..10].try_into()?) as usize;
            let n = u32::from_be_bytes(header[10..].try_into()?) as usize;
            ensure!(m <= 256 && n <= MAX_RPC, "Invalid channel packet");
            let mut name = vec![0; m];
            let mut body = vec![0; n];
            reader.read_exact(&mut name)?;
            reader.read_exact(&mut body)?;
            if m == 0 {
                let target = self.waiting.lock().unwrap().remove(&id);
                if let Some(tx) = target {
                    let _ = tx.send(body);
                } else {
                    self.stuck.lock().unwrap().remove(&id);
                }
                continue;
            }
            if self.busy.fetch_add(1, Ordering::AcqRel) >= 128 {
                self.busy.fetch_sub(1, Ordering::AcqRel);
                self.send(id, &[], overload)?;
                continue;
            }
            let peer = self.clone();
            let f = handler.clone();
            let work = move || {
                let value = f(&name, &mut body);
                drop(body);
                if peer.send(id, &[], &value).is_err() {
                    peer.disconnect()
                }
                if name.starts_with(b"host.stream.") {
                    *peer.touched.lock().unwrap() = Instant::now();
                }
                peer.busy.fetch_sub(1, Ordering::AcqRel);
            };
            if let Some(rt) = &runtime {
                rt.spawn_blocking(work);
            } else if thread::Builder::new().spawn(work).is_err() {
                self.busy.fetch_sub(1, Ordering::AcqRel);
                self.send(id, &[], overload)?;
            }
        }
    }
}
pub(super) fn child_pipes() -> Result<(Box<dyn Read>, Arc<Peer>)> {
    #[cfg(target_os = "linux")]
    {
        use std::fs::File;
        use std::os::fd::{AsFd, AsRawFd};
        let input = File::from(io::stdin().as_fd().try_clone_to_owned()?);
        let output = File::from(io::stdout().as_fd().try_clone_to_owned()?);
        let null = File::options().read(true).write(true).open("/dev/null")?;
        // SAFETY: single-threaded child, before any third-party code runs.
        // Only the duplicated, close-on-exec fds carry RPC. Never allow
        // stdout logging or an exec'ed helper to inherit the private pipes.
        unsafe {
            ensure!(
                libc::dup2(null.as_raw_fd(), 0) >= 0 && libc::dup2(null.as_raw_fd(), 1) >= 0,
                "Cannot isolate plug-in pipes"
            );
        }
        Ok((Box::new(input), Peer::new(output)))
    }
    #[cfg(not(target_os = "linux"))]
    {
        Ok((Box::new(io::stdin()), Peer::new(io::stdout())))
    }
}
pub(super) fn serve(
    mut input: Box<dyn Read>,
    peer: Arc<Peer>,
    handler: Arc<Handler>,
    overload: &[u8],
) {
    let _ = peer.pump(&mut input, handler, None, overload);
    peer.disconnect();
}
/// Tells the author what a plug-in under test complained about. Its own words
/// can contain values, so only marked hints and the place of a crash go on.
fn explain(stderr: impl Read) {
    let mut reader = io::BufReader::new(stderr);
    let (mut place, mut kind) = (None, None);
    let mut line = Vec::new();
    loop {
        line.clear();
        match io::BufRead::read_until(&mut (&mut reader).take(65536), b'\n', &mut line) {
            Ok(n) if n > 0 => {}
            _ => break,
        }
        let text = String::from_utf8_lossy(&line);
        let text = text.trim_end();
        if let Some(hint) = text.strip_prefix("kurouter-hint: ") {
            super::check::note(&hint.chars().filter(|c| !c.is_control()).take(300).collect::<String>());
        } else if let Some(rest) = text.trim_start().strip_prefix("File \"") {
            let mut parts = rest.split("\", line ");
            let file = parts.next().and_then(|p| p.rsplit(['/', '\\']).next());
            let number = parts.next().map(|n| n.chars().take_while(char::is_ascii_digit).collect::<String>());
            if let (Some(file), Some(number)) = (file, number)
                && file != "kurouter_plugin.py" && !file.starts_with('<') {
                place = Some(format!("{file} 第 {number} 行"));
            }
        } else if let Some((_, at)) = text.split_once("' panicked at ").or_else(|| text.split_once(") panicked at ")) {
            (kind, place) = (Some("panic".to_owned()), Some(at.trim_end_matches(':').to_owned()));
        } else if place.is_some() {
            let name = text.split(':').next().unwrap_or_default();
            if !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || "._".contains(c))
                && (name.ends_with("Error") || name.ends_with("Exception") || name.ends_with("Exit")) {
                kind = Some(name.to_owned());
            }
        }
    }
    if let Some(kind) = kind {
        super::check::note(&format!("插件中止 {kind}（{}）", place.as_deref().unwrap_or("位置不明")));
    }
}
pub(crate) struct Process {
    child: Mutex<Child>,
    /// Seconds to wait for each reply while a plug-in is being checked.
    checking: Option<u64>,
    pub(super) wire: Arc<Peer>,
    streams: Arc<Mutex<HashSet<String>>>,
}
impl Process {
    pub(super) fn spawn(
        program: &Path,
        args: &[&std::ffi::OsStr],
        cb: Option<Arc<Callbacks>>,
    ) -> Result<Arc<Self>> {
        Self::spawn_with(program, args, cb, None)
    }
    pub(super) fn spawn_with(
        program: &Path,
        args: &[&std::ffi::OsStr],
        cb: Option<Arc<Callbacks>>,
        check: Option<&super::Check>,
    ) -> Result<Arc<Self>> {
        let check = check.or_else(|| cb.as_ref().and_then(|cb| cb.check.as_ref()));
        let mut cmd = super::python::command(program)?;
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        // Do not export gateway keys, admin environment or connector tokens.
        cmd.env_clear();
        for name in [
            "HOME",
            "USER",
            "LANG",
            "PATH",
            "TMPDIR",
            "TMP",
            "TEMP",
            "SystemRoot",
            "USERPROFILE",
            "LOCALAPPDATA",
            "APPDATA",
            "SSL_CERT_FILE",
            "SSL_CERT_DIR",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
        ]
        .iter()
        .chain(local::environment())
        {
            if let Some(v) = std::env::var_os(name) {
                cmd.env(name, v);
            }
        }
        if let Some(check) = check {
            for key in [
                "HOME",
                "TMPDIR",
                "TEMP",
                "TMP",
                "XDG_CONFIG_HOME",
                "XDG_DATA_HOME",
                "USERPROFILE",
                "APPDATA",
                "LOCALAPPDATA",
            ] {
                cmd.env(key, &check.dir);
            }
            cmd.current_dir(&check.dir);
            for key in local::environment() {
                cmd.env(key, check.dir.join(format!("{}.json", key.to_ascii_lowercase())));
            }
            cmd.env("KUROUTER_PLUGIN_CHECK", "1").stderr(Stdio::piped());
            if check.trace {
                cmd.env("KUROUTER_PLUGIN_TRACE", "1").stderr(Stdio::inherit());
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x08000000);
        }
        let mut child = cmd.spawn().context("无法启动渠道进程")?;
        let stderr = child.stderr.take();
        let mut output = child.stdout.take().unwrap();
        let peer = Peer::new(child.stdin.take().unwrap());
        let worker = Arc::new(Self {
            child: Mutex::new(child),
            checking: check.map(super::Check::wait),
            wire: peer.clone(),
            streams: Default::default(),
        });
        if let (Some(stderr), Some(check)) = (stderr, check) {
            check.notes.lock().unwrap().push(
                thread::Builder::new().name("channel-diagnostics".into()).spawn(move || explain(stderr))?,
            );
        }
        let streams = worker.streams.clone();
        let callbacks = cb.clone();
        let handler = move |name: &[u8], body: &mut [u8]| {
            let answer = callbacks.as_ref().and_then(|cb| {
                serde_json::from_slice(body)
                    .ok()
                    .and_then(|v| cb.receive(name, v))
            });
            #[derive(serde::Serialize)]
            struct Reply {
                ok: bool,
                result: Value,
            }
            answer.and_then(|result|serde_json::to_vec(&Reply{ok:true,result}).ok())
             .filter(|r|r.len()<=MAX_RPC)
             .unwrap_or_else(||br#"{"ok":false,"error":{"code":"unavailable","message":"Host declined operation"}}"#.to_vec())
        };
        let rt = tokio::runtime::Handle::try_current().ok();
        thread::Builder::new()
            .name("channel-reader".into())
            .spawn(move || {
                let _ = peer.pump(&mut output, Arc::new(handler), rt.clone(), OVERLOAD_HOST);
                peer.disconnect();
                if let Some(cb) = cb {
                    let ids = std::mem::take(&mut *streams.lock().unwrap());
                    for id in ids {
                        if let Some(stream) = cb.finish(&id) {
                            let fail = move || stream.fail(super::native::Failure::invalid());
                            if let Some(rt) = &rt {
                                rt.spawn_blocking(fail);
                            } else {
                                fail()
                            }
                        }
                    }
                }
            })?;
        // An unresponsive program may never drain a full stdin pipe. This
        // watchdog is independent of the blocked writer and holds no lease.
        let weak = Arc::downgrade(&worker);
        thread::Builder::new()
            .name("channel-timeout".into())
            .spawn(move || {
                loop {
                    thread::sleep(Duration::from_millis(500));
                    let Some(p) = weak.upgrade() else { return };
                    if p.wire.dead() || p.wire.write_stalled() {
                        p.terminate();
                        return;
                    }
                }
            })?;
        Ok(worker)
    }
    pub fn register(&self, id: &str, cb: &Callbacks) {
        let mut ids = self.streams.lock().unwrap();
        let live = cb.streams.lock().unwrap();
        ids.retain(|key| live.contains_key(key));
        ids.insert(id.into());
    }
    pub fn alive(&self) -> bool {
        !self.wire.dead()
            && self
                .child
                .lock()
                .unwrap()
                .try_wait()
                .is_ok_and(|s| s.is_none())
    }
    /// Too much of it hangs. What it still does properly may finish.
    pub fn worn(&self) -> bool {
        self.wire.stuck.lock().unwrap().len() >= STUCK
    }
    pub fn pid(&self) -> u32 {
        self.child.lock().unwrap().id()
    }
    pub fn idle(&self) -> u64 {
        self.wire.touched.lock().unwrap().elapsed().as_secs()
    }
    pub fn idle_for(&self, secs: u64) -> bool {
        self.wire.busy.load(Ordering::Acquire) == 0
            && self.wire.waiting.lock().unwrap().is_empty()
            && self.idle() >= secs
    }
    pub fn request(
        &self,
        method: &CStr,
        data: impl AsRef<[u8]>,
        timeout: u64,
        wanted: &dyn Fn() -> bool,
    ) -> std::result::Result<Vec<u8>, RequestError> {
        let Some(wait) = self.checking else {
            return self
                .wire
                .request(method.to_bytes(), data, Duration::from_secs(timeout), wanted);
        };
        let wait = Duration::from_secs(wait);
        let start = Instant::now();
        let reply = self.wire.request(method.to_bytes(), data, wait, wanted);
        if matches!(reply, Err(RequestError::Timeout)) && start.elapsed() >= wait {
            eprintln!(
                "FAIL {} 管道等待超时（{} 秒），请检查帧长度、flush 和回调读循环",
                method.to_string_lossy(),
                wait.as_secs()
            );
        }
        reply
    }
    pub fn terminate(&self) {
        let mut child = self.child.lock().unwrap();
        if child.try_wait().ok().flatten().is_none() {
            let _ = child.kill();
        }
        let _ = child.wait();
        self.wire.disconnect()
    }
    pub fn stop(&self) {
        // Quiescence has a deadline even if the native runtime is stuck.
        if self.alive() {
            let peer = self.wire.clone();
            let _ = thread::Builder::new().spawn(move || {
                let _ = peer.request(b"__close", b"{}", Duration::from_secs(2), &|| true);
            });
            let start = Instant::now();
            while start.elapsed() < Duration::from_secs(2) && self.alive() {
                thread::sleep(Duration::from_millis(10));
            }
        }
        self.terminate()
    }
}
impl Drop for Process {
    fn drop(&mut self) {
        self.terminate()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hanging_call_is_given_up_once_nobody_waits() {
        let peer = Peer::new(io::sink());
        let long = Duration::from_secs(60);
        let start = Instant::now();
        // Nothing is sent for a client which has already left.
        assert_eq!(peer.request(b"x", b"", long, &|| false), Err(RequestError::Overloaded));
        assert!(peer.waiting.lock().unwrap().is_empty() && peer.stuck.lock().unwrap().is_empty());
        let asked = std::cell::Cell::new(0);
        let leaves = || asked.replace(asked.get() + 1) == 0;
        assert_eq!(peer.request(b"x", b"", long, &leaves), Err(RequestError::Timeout));
        assert!((GRACE..GRACE * 5).contains(&start.elapsed()));
        assert!(peer.waiting.lock().unwrap().is_empty());
        assert_eq!(peer.stuck.lock().unwrap().len(), 1);
        // A late answer settles it and reaches nobody else.
        let mut frame = 2u64.to_be_bytes().to_vec();
        frame.extend([0, 0, 0, 0, 0, 2]);
        frame.extend(b"{}");
        let _ = peer.pump(&mut &frame[..], Arc::new(|_, _| vec![]), None, b"");
        assert!(peer.stuck.lock().unwrap().is_empty());
        // Someone waits, so it takes as long as it was given.
        let start = Instant::now();
        assert_eq!(peer.request(b"x", b"", GRACE * 2, &|| true), Err(RequestError::Timeout));
        assert!(start.elapsed() >= GRACE * 2);
    }
}
