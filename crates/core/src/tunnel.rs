//! Explicitly started Cloudflare connectors. No service installation or autostart.
mod install;
mod process;
pub mod system;
pub use install::{Installed, detect, install};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::AsyncReadExt,
    process::{Child, Command},
    sync::watch,
    task::JoinHandle,
    time::{Instant, timeout},
};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    #[default]
    Named,
    Quick,
}

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    pub mode: Mode,
    pub public_url: String,
    pub token: String,
    pub executable: Option<PathBuf>,
}

impl Settings {
    pub fn validate(&self) -> Result<()> {
        if self.mode == Mode::Named {
            ensure!(
                self.token.len() <= 8192 && !self.token.chars().any(char::is_control),
                "Tunnel Token 格式不正确"
            );
            if !self.public_url.is_empty() {
                public_url(&self.public_url)?;
            }
        }
        if let Some(path) = &self.executable {
            ensure!(path.is_absolute(), "cloudflared 路径必须是绝对路径");
        }
        Ok(())
    }
}

pub fn public_url(value: &str) -> Result<String> {
    let url =
        reqwest::Url::parse(value).map_err(|_| anyhow::anyhow!("公网地址应为 https://你的域名"))?;
    ensure!(
        url.scheme() == "https"
            && url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && url.path() == "/"
            && url.port().is_none(),
        "公网地址应为不含路径、端口或凭据的 HTTPS 域名"
    );
    Ok(url.to_string().trim_end_matches('/').into())
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Starting,
    Connected,
    Reconnecting,
    Failed,
    Stopped,
}
impl Phase {
    pub fn label(self) -> &'static str {
        match self {
            Self::Starting => "正在连接",
            Self::Connected => "已连接",
            Self::Reconnecting => "正在重连",
            Self::Failed => "连接失败",
            Self::Stopped => "已停止",
        }
    }
}

#[derive(Clone)]
pub struct Status {
    pub phase: Phase,
    pub public_url: Option<String>,
    pub process_id: Option<u32>,
    pub process_bytes: Option<u64>,
    pub restarts: u32,
    pub detail: String,
}

pub struct RunningTunnel {
    cancel: CancellationToken,
    status: watch::Receiver<Status>,
    task: Option<JoinHandle<()>>,
}

impl RunningTunnel {
    pub async fn start(settings: Settings, directory: PathBuf, port: u16) -> Result<Self> {
        settings.validate()?;
        ensure!(port != 0, "网关端口不正确");
        let token = if settings.mode == Mode::Named {
            ensure!(
                !settings.public_url.is_empty(),
                "请填写 Named Tunnel 的固定 HTTPS 域名"
            );
            let token = crate::config::resolve_secret(&settings.token)?;
            ensure!(!token.is_empty(), "请填写 Tunnel Token");
            Some(token)
        } else {
            None
        };
        let installed = detect(&directory, settings.executable.clone())
            .await?
            .context("未找到 cloudflared，请先安装或设置路径")?;
        let client = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(1))
            .timeout(Duration::from_secs(2))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let health = client
            .get(format!("http://127.0.0.1:{port}/healthz"))
            .send()
            .await;
        ensure!(
            health.is_ok_and(|r| r.status().is_success()),
            "请先启动本地网关"
        );
        let dir = directory.clone();
        let (lock, config) = tokio::task::spawn_blocking(move || -> Result<_> {
            use fs2::FileExt;
            let lock = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(dir.join("tunnel.lock"))
                .context("无法打开隧道锁")?;
            lock.try_lock_exclusive()
                .map_err(|_| anyhow::anyhow!("此配置的隧道已在另一个 Kurouter 中运行"))?;
            let config = dir.join("tunnel-runtime.yml");
            // An explicit empty local config prevents importing ~/.cloudflared ingress.
            std::fs::write(&config, "{}\n").context("无法写入隧道运行配置")?;
            Ok((lock, config))
        })
        .await??;
        let initial = Status {
            phase: Phase::Starting,
            public_url: if settings.mode == Mode::Named {
                Some(public_url(&settings.public_url)?)
            } else {
                None
            },
            process_id: None,
            process_bytes: None,
            restarts: 0,
            detail: String::new(),
        };
        let (sender, status) = watch::channel(initial);
        let cancel = CancellationToken::new();
        let stop = cancel.clone();
        let task = tokio::spawn(async move {
            let _lease = lock;
            let result = supervise(
                installed.path,
                config.clone(),
                port,
                token,
                client,
                &stop,
                &sender,
            )
            .await;
            sender.send_modify(|s| {
                s.process_id = None;
                s.process_bytes = None;
                s.phase = if stop.is_cancelled() {
                    Phase::Stopped
                } else {
                    Phase::Failed
                };
                if let Err(error) = result {
                    s.detail = error.to_string();
                }
            });
            if let Err(error) = tokio::fs::remove_file(config).await {
                if error.kind() != std::io::ErrorKind::NotFound {
                    sender.send_modify(|s| s.detail.push_str("；运行配置清理失败"));
                }
            }
        });
        Ok(Self {
            cancel,
            status,
            task: Some(task),
        })
    }
    pub fn status(&self) -> Status {
        self.status.borrow().clone()
    }
    pub fn is_finished(&self) -> bool {
        self.task.as_ref().is_none_or(JoinHandle::is_finished)
    }
    pub async fn stop(mut self) -> Result<()> {
        self.cancel.cancel();
        if let Some(mut task) = self.task.take() {
            match timeout(Duration::from_secs(4), &mut task).await {
                Ok(result) => result.context("隧道管理任务中断")?,
                Err(_) => {
                    task.abort();
                    let _ = task.await;
                    bail!("隧道停止超时，已终止子进程任务");
                }
            }
        }
        Ok(())
    }
}
impl Drop for RunningTunnel {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

async fn supervise(
    path: PathBuf,
    config: PathBuf,
    port: u16,
    token: Option<String>,
    client: reqwest::Client,
    cancel: &CancellationToken,
    sender: &watch::Sender<Status>,
) -> Result<()> {
    for attempt in 0..=5 {
        if cancel.is_cancelled() {
            return Ok(());
        }
        sender.send_modify(|s| {
            s.restarts = attempt;
            s.phase = if attempt == 0 {
                Phase::Starting
            } else {
                Phase::Reconnecting
            };
            s.process_id = None;
            s.process_bytes = None;
            if token.is_none() {
                s.public_url = None;
            }
        });
        let result = run_once(
            &path,
            &config,
            port,
            token.as_deref(),
            &client,
            cancel,
            sender,
        )
        .await;
        if cancel.is_cancelled() {
            return Ok(());
        }
        let detail = match result {
            Ok(()) => "cloudflared 已退出".into(),
            Err(error) => error.to_string(),
        };
        sender.send_modify(|s| {
            s.detail = detail;
            s.process_id = None;
            s.process_bytes = None;
            s.phase = Phase::Reconnecting;
        });
        if attempt == 5 {
            bail!(
                "{}；已达到 5 次重启上限，{}",
                sender.borrow().detail,
                if token.is_some() {
                    "请检查 Token 和网络后重试"
                } else {
                    "请检查网络后重试"
                }
            );
        }
        tokio::select! {_ = cancel.cancelled()=>return Ok(()), _ = tokio::time::sleep(Duration::from_secs(1<<attempt))=>{}}
    }
    unreachable!()
}

async fn run_once(
    path: &Path,
    config: &Path,
    port: u16,
    token: Option<&str>,
    client: &reqwest::Client,
    cancel: &CancellationToken,
    sender: &watch::Sender<Status>,
) -> Result<()> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").context("无法分配隧道状态端口")?;
    let address = listener.local_addr()?;
    drop(listener);
    let mut command = Command::new(path);
    command
        .args(["tunnel", "--config"])
        .arg(config)
        .args([
            "--no-autoupdate",
            "--metrics",
            &address.to_string(),
            "--loglevel",
            "info",
            "--retries",
            "5",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for name in [
        "TUNNEL_TOKEN",
        "TUNNEL_TOKEN_FILE",
        "TUNNEL_LOGFILE",
        "TUNNEL_TRANSPORT_LOGLEVEL",
        "TUNNEL_LOGLEVEL",
        "TUNNEL_CONFIG",
        "TUNNEL_URL",
        "TUNNEL_HOSTNAME",
        "TUNNEL_NAME",
        "TUNNEL_ORIGIN_CERT",
        "TUNNEL_CRED_FILE",
        "TUNNEL_TRANSPORT_PROTOCOL",
    ] {
        command.env_remove(name);
    }
    if let Some(token) = token {
        command.arg("run").env("TUNNEL_TOKEN", token);
    } else {
        // Quick Tunnel otherwise forces QUIC; TCP also works on networks blocking UDP.
        command.args([
            "--protocol",
            "http2",
            "--url",
            &format!("http://127.0.0.1:{port}"),
        ]);
    }
    process::prepare(&mut command);
    let mut child = command.spawn().context("无法启动 cloudflared")?;
    let _guard = match process::attach(&child) {
        Ok(guard) => guard,
        Err(error) => {
            let _ = child.kill().await;
            return Err(error);
        }
    };
    let pid = child.id();
    sender.send_modify(|s| s.process_id = pid);
    let result = monitor(&mut child, address, token.is_none(), client, cancel, sender).await;
    if child.try_wait()?.is_none() {
        child.kill().await.context("无法终止 cloudflared")?;
    }
    child.wait().await.context("无法回收 cloudflared")?;
    result
}

async fn monitor(
    child: &mut Child,
    address: std::net::SocketAddr,
    quick: bool,
    client: &reqwest::Client,
    cancel: &CancellationToken,
    sender: &watch::Sender<Status>,
) -> Result<()> {
    let mut unavailable = Instant::now();
    let mut ticker = tokio::time::interval(Duration::from_secs(2));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut stderr = child.stderr.take().context("无法读取连接器状态")?;
    let mut log_closed = false;
    let mut buffer = [0u8; 4096];
    let mut carry = 0;
    let mut log_error = None;
    loop {
        tokio::select! {
            biased;
            _=cancel.cancelled()=>return Ok(()),
            _=ticker.tick()=>{},
            read=stderr.read(&mut buffer[carry..]), if !log_closed => {
                let count = match read {
                    Ok(0) | Err(_) => { log_closed = true; continue; }
                    Ok(count) => count,
                };
                let length = carry + count;
                if let Some(hint) = connector_error(&buffer[..length], quick) {
                    log_error = Some(hint);
                    sender.send_modify(|s| {
                        if s.phase != Phase::Connected { s.detail = hint.into(); }
                    });
                }
                let keep = length.min(256);
                buffer.copy_within(length - keep..length, 0);
                carry = keep;
                continue;
            }
            result=child.wait()=>{
                let status = result.context("无法监视 cloudflared")?;
                bail!("{}（退出代码 {}）", log_error.unwrap_or("Cloudflare 连接器已退出"), status.code().map_or_else(|| "未知".into(), |n| n.to_string()));
            },
        }
        let ready = tokio::select! {
            _=cancel.cancelled()=>return Ok(()),
            response=client.get(format!("http://{address}/ready")).send()=>response.is_ok_and(|r|r.status().is_success())
        };
        let mut url_failed = false;
        let url = if quick && sender.borrow().public_url.is_none() {
            tokio::select! {
                _=cancel.cancelled()=>return Ok(()),
                response=quick_url(client,address)=>match response {
                    Ok(url)=>Some(url),
                    Err(_)=>{url_failed=true;None}
                }
            }
        } else {
            None
        };
        let pid = child.id();
        let bytes =
            tokio::task::spawn_blocking(move || pid.and_then(crate::memory::process_bytes_for))
                .await?;
        let mut usable = false;
        sender.send_modify(|s| {
            if let Some(url) = url {
                s.public_url = Some(url);
            }
            usable = ready && (!quick || s.public_url.is_some());
            s.phase = if usable {
                Phase::Connected
            } else if s.restarts == 0 {
                Phase::Starting
            } else {
                Phase::Reconnecting
            };
            s.process_bytes = bytes;
            if ready && url_failed {
                s.detail = "连接已建立，正在获取临时地址…".into();
            } else if usable {
                s.detail.clear();
            }
        });
        if usable {
            unavailable = Instant::now();
            log_error = None;
        }
        ensure!(
            unavailable.elapsed() < Duration::from_secs(60),
            "{}",
            log_error.unwrap_or(if quick && ready {
                "临时公网地址读取超时，准备重新启动"
            } else {
                "隧道连续 60 秒未连接，准备重新启动"
            })
        );
    }
}

// Inspect at most one fixed-size output window. Only static classifications leave it;
// raw child output, tokens and connection URLs are never retained or logged.
fn connector_error(bytes: &[u8], quick: bool) -> Option<&'static str> {
    let text = String::from_utf8_lossy(bytes).to_ascii_lowercase();
    if text.contains("no such host") || (text.contains("lookup ") && text.contains("timeout")) {
        Some("Cloudflare 域名解析失败，请检查本机 DNS 和网络。")
    } else if text.contains("failed to request quick tunnel") {
        Some("无法申请临时公网地址，请检查 Cloudflare 网络连接。")
    } else if text.contains("failed to unmarshal quick tunnel")
        || text.contains("failed to parse quick tunnel")
    {
        Some("临时地址服务返回异常，请稍后重试。")
    } else if text.contains("x509:") || text.contains("certificate signed by unknown authority") {
        Some("Cloudflare 证书校验失败，请检查系统时间与网络。")
    } else if !quick
        && (text.contains("unauthorized")
            || text.contains("invalid token")
            || text.contains("provided tunnel token is not valid")
            || text.contains("invalid tunnel secret"))
    {
        Some("Cloudflare 隧道授权无效，请检查或更新 Tunnel Token。")
    } else if text.contains("address already in use")
        || text.contains("only one usage of each socket")
    {
        Some("连接器的本地状态端口被占用，请重试。")
    } else if text.contains("flag provided but not defined") || text.contains("incorrect usage") {
        Some("cloudflared 版本不支持所需参数，请更新连接器。")
    } else if text.contains("tls handshake timeout")
        || text.contains("unable to establish connection with cloudflare edge")
        || text.contains("failed to dial")
        || text.contains("network is unreachable")
    {
        Some("无法连接 Cloudflare，请检查网络是否允许隧道连接。")
    } else if text.contains("429 too many requests") || text.contains("status code: 429") {
        Some("Cloudflare 临时服务请求过于频繁，请稍后重试。")
    } else {
        None
    }
}

async fn quick_url(client: &reqwest::Client, address: std::net::SocketAddr) -> Result<String> {
    #[derive(Deserialize)]
    struct Quick {
        hostname: String,
    }
    let response = client
        .get(format!("http://{address}/quicktunnel"))
        .send()
        .await?;
    let quick: Quick = serde_json::from_slice(&read_limited(response, 1024).await?)?;
    let hostname = quick
        .hostname
        .strip_prefix("https://")
        .unwrap_or(&quick.hostname);
    ensure!(
        hostname.ends_with(".trycloudflare.com"),
        "Quick Tunnel 返回了未知域名"
    );
    public_url(&format!("https://{hostname}"))
}

async fn read_limited(mut response: reqwest::Response, limit: usize) -> Result<Vec<u8>> {
    ensure!(
        response.status().is_success(),
        "远程服务返回 HTTP {}",
        response.status().as_u16()
    );
    let mut data = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(data.len() + chunk.len() <= limit, "远程响应超过大小限制");
        data.extend_from_slice(&chunk);
    }
    Ok(data)
}
