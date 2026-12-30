//! WSL tool helper and a bounded, private stdio bridge to the Windows loopback API.
mod relay;

use anyhow::{Context, Result, ensure};
use serde::{Serialize, de::DeserializeOwned};
use std::{
    collections::BTreeMap,
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    task::JoinHandle,
    time::timeout,
};
use tokio_util::sync::CancellationToken;

pub const MAX_CONTROL_BYTES: usize = 16 * 1024 * 1024;
const WAIT: Duration = Duration::from_secs(30);

pub fn validate_distribution(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name.len() <= 128
            && !name.starts_with('-')
            && !name
                .chars()
                .any(|c| c.is_control() || matches!(c, '/' | '\\' | ':')),
        "WSL 发行版名称不正确"
    );
    Ok(())
}

pub fn relay_port(gateway_port: u16, slot: u16) -> u16 {
    gateway_port
        .checked_add(slot)
        .unwrap_or_else(|| gateway_port - slot)
}

fn command() -> Result<Command> {
    ensure!(
        cfg!(windows),
        "WSL 接入需要从 Windows 版 Kurouter 使用；Linux 版直接管理本机工具"
    );
    let mut command = Command::new("wsl.exe");
    #[cfg(windows)]
    command.creation_flags(0x08000000); // CREATE_NO_WINDOW
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    Ok(command)
}

pub async fn distributions() -> Result<Vec<String>> {
    if !cfg!(windows) {
        return Ok(Vec::new());
    }
    let mut command = command()?;
    command.args(["--list", "--quiet"]).stdin(Stdio::null());
    let mut child = command.spawn().context("无法运行 wsl.exe，请先安装 WSL")?;
    let mut bytes = Vec::new();
    let result = timeout(WAIT, async {
        child
            .stdout
            .take()
            .context("WSL 检测输出不可用")?
            .take(65537)
            .read_to_end(&mut bytes)
            .await?;
        ensure!(bytes.len() <= 65536, "WSL 检测输出过大");
        ensure!(child.wait().await?.success(), "无法列出 WSL 发行版");
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("WSL 检测超时")?;
    result?;
    let text = if bytes.contains(&0) {
        String::from_utf16(
            &bytes
                .chunks_exact(2)
                .map(|b| u16::from_le_bytes([b[0], b[1]]))
                .collect::<Vec<_>>(),
        )
        .context("WSL 发行版列表编码不正确")?
    } else {
        String::from_utf8(bytes).context("WSL 发行版列表编码不正确")?
    };
    let mut names = text
        .lines()
        .map(|s| s.trim().trim_start_matches('\u{feff}').to_owned())
        .filter(|s| validate_distribution(s).is_ok())
        .collect::<Vec<_>>();
    names.sort();
    names.dedup();
    ensure!(names.len() <= 64, "WSL 发行版过多");
    Ok(names)
}

pub(crate) struct Helper {
    pub child: Child,
    pub input: ChildStdin,
    pub output: BufReader<ChildStdout>,
}

impl Helper {
    pub async fn start(distribution: &str, mode: &str, port: Option<u16>) -> Result<Self> {
        validate_distribution(distribution)?;
        // Arguments are positional, never interpolated into shell source. A repo
        // opened through WSL UNC can locate its sibling Linux release directly.
        let exe = std::env::current_exe().context("无法定位 Kurouter")?;
        let text = exe.to_string_lossy().replace('\\', "/");
        let stripped = text
            .strip_prefix("//?/UNC/")
            .map(|s| format!("//{s}"))
            .unwrap_or(text);
        let hint = ["//wsl.localhost/", "//wsl$/"]
            .iter()
            .find_map(|prefix| {
                stripped
                    .strip_prefix(prefix)
                    .and_then(|s| s.split_once('/'))
                    .and_then(|(_, path)| {
                        let root = path
                            .split_once("/target/")
                            .or_else(|| path.split_once("/.native-build/"))?
                            .0;
                        Some(format!("/{root}/target/release/kurouter"))
                    })
            })
            .unwrap_or_default();
        let sibling = exe
            .parent()
            .context("Kurouter 路径不正确")?
            .join("kurouter-linux");
        let script = r#"set -eu
candidate="$1"
if [ -n "$candidate" ] && [ -x "$candidate" ]; then exec "$candidate" "$3" "$4"; fi
candidate=$(wslpath -u "$2" 2>/dev/null || true)
if [ -n "$candidate" ] && [ -x "$candidate" ]; then exec "$candidate" "$3" "$4"; fi
if command -v kurouter >/dev/null 2>&1; then exec kurouter "$3" "$4"; fi
candidate="$HOME/kurouter/target/release/kurouter"
if [ -x "$candidate" ]; then exec "$candidate" "$3" "$4"; fi
exit 127"#;
        let mut command = command()?;
        command.args([
            "--distribution",
            distribution,
            "--cd",
            "~",
            "--exec",
            "/bin/sh",
            "-lc",
            script,
            "kurouter",
            &hint,
        ]);
        command
            .arg(sibling)
            .arg(mode)
            .arg(port.map(|p| p.to_string()).unwrap_or_default());
        let mut child = command.spawn().context("无法启动 WSL 工具助手")?;
        let input = child.stdin.take().context("WSL 输入不可用")?;
        let output = BufReader::new(child.stdout.take().context("WSL 输出不可用")?);
        Ok(Self {
            child,
            input,
            output,
        })
    }

    pub async fn send(&mut self, value: &impl Serialize) -> Result<()> {
        let mut bytes = serde_json::to_vec(value)?;
        ensure!(bytes.len() < MAX_CONTROL_BYTES, "WSL 配置指令过大");
        bytes.push(b'\n');
        timeout(WAIT, self.input.write_all(&bytes))
            .await
            .context("WSL 配置传输超时")?
            .context("WSL 工具助手已退出；请检查 Linux kurouter 是否可执行")?;
        Ok(())
    }

    pub async fn receive<T: DeserializeOwned>(&mut self) -> Result<T> {
        let mut bytes = Vec::new();
        timeout(
            WAIT,
            (&mut self.output)
                .take(MAX_CONTROL_BYTES as u64 + 1)
                .read_until(b'\n', &mut bytes),
        )
        .await
        .context("WSL 工具操作超时")??;
        ensure!(
            !bytes.is_empty(),
            "WSL 工具助手未返回结果；请在该发行版准备 Linux kurouter"
        );
        ensure!(bytes.len() <= MAX_CONTROL_BYTES, "WSL 工具返回结果过大");
        serde_json::from_slice(&bytes)
            .context("WSL 工具助手协议不匹配，请使用相同版本的 Linux 助手")
    }

    pub async fn finish(mut self) -> Result<()> {
        drop(self.input);
        let status = timeout(Duration::from_secs(3), self.child.wait())
            .await
            .context("WSL 工具助手退出超时")??;
        ensure!(status.success(), "WSL 工具助手异常退出");
        Ok(())
    }
}

#[derive(Clone, Default)]
pub struct Links(Arc<Mutex<BTreeMap<String, Link>>>);
struct Link {
    port: u16,
    cancel: CancellationToken,
    task: JoinHandle<()>,
    error: Arc<Mutex<Option<String>>>,
}
impl Drop for Link {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

pub struct LinkStatus {
    pub distribution: String,
    pub port: u16,
    pub connected: bool,
    pub error: Option<String>,
}

impl Links {
    pub fn status(&self) -> Vec<LinkStatus> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(name, link)| LinkStatus {
                distribution: name.clone(),
                port: link.port,
                connected: !link.task.is_finished(),
                error: link.error.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            })
            .collect()
    }

    pub async fn connect(&self, distribution: &str, gateway_port: u16, slot: u16) -> Result<()> {
        validate_distribution(distribution)?;
        ensure!((1..=16).contains(&slot), "WSL 端口编号不正确");
        let port = relay_port(gateway_port, slot);
        {
            let links = self.0.lock().unwrap_or_else(|e| e.into_inner());
            if links
                .get(distribution)
                .is_some_and(|l| l.port == port && !l.task.is_finished())
            {
                return Ok(());
            }
            ensure!(
                links.contains_key(distribution) || links.len() < 16,
                "最多同时连接 16 个 WSL 发行版"
            );
        }
        let mut helper = Helper::start(distribution, "--internal-wsl-relay", Some(port)).await?;
        timeout(WAIT, relay::read_ready(&mut helper.output))
            .await
            .context("WSL 连接超时")??;
        let cancel = CancellationToken::new();
        let stop = cancel.clone();
        let error = Arc::new(Mutex::new(None));
        let failure = error.clone();
        let task = tokio::spawn(async move {
            let result = relay::host(
                helper.output,
                helper.input,
                gateway_port,
                stop.child_token(),
            )
            .await;
            if !stop.is_cancelled() {
                *failure.lock().unwrap_or_else(|e| e.into_inner()) = Some(
                    result
                        .err()
                        .map(|e| e.to_string())
                        .unwrap_or_else(|| "WSL 连接已断开".into()),
                );
            }
            let _ = helper.child.kill().await;
            let _ = helper.child.wait().await;
        });
        self.0.lock().unwrap_or_else(|e| e.into_inner()).insert(
            distribution.to_owned(),
            Link {
                port,
                cancel,
                task,
                error,
            },
        );
        Ok(())
    }

    pub async fn start_registered(&self, store: &Arc<crate::Store>, port: u16) -> Vec<String> {
        if !cfg!(windows) {
            return Vec::new();
        }
        let saved_store = store.clone();
        let names = match tokio::task::spawn_blocking(move || saved_store.wsl_distributions()).await
        {
            Ok(Ok(names)) => names,
            _ => return vec!["读取 WSL 接入设置失败".into()],
        };
        let mut errors = Vec::new();
        let mut pending: std::collections::BTreeSet<_> = names.iter().cloned().collect();
        let mut tasks = tokio::task::JoinSet::new();
        let permits = Arc::new(tokio::sync::Semaphore::new(4));
        for name in names {
            let links = self.clone();
            let store = store.clone();
            let permits = permits.clone();
            tasks.spawn(async move {
                let result = async {
                    let _permit = permits.acquire().await?;
                    let saved_store = store.clone();
                    let saved_name = name.clone();
                    let slot =
                        tokio::task::spawn_blocking(move || saved_store.enable_wsl(&saved_name))
                            .await??;
                    links.connect(&name, port, slot).await
                }
                .await;
                (name, result)
            });
        }
        let _ = timeout(WAIT, async {
            while let Some(result) = tasks.join_next().await {
                match result {
                    Ok((name, result)) => {
                        pending.remove(&name);
                        if let Err(error) = result {
                            errors.push(format!("{name}：{error}"));
                        }
                    }
                    Err(_) => errors.push("WSL 连接任务异常".into()),
                }
            }
        })
        .await;
        tasks.abort_all();
        while tasks.join_next().await.is_some() {}
        errors.extend(
            pending
                .into_iter()
                .map(|name| format!("{name}：WSL 接入超时，可在工具页重试")),
        );
        errors
    }

    pub async fn wait_disconnected(&self) -> Result<()> {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        loop {
            tick.tick().await;
            if let Some(status) = self.status().into_iter().find(|s| !s.connected) {
                return Err(anyhow::anyhow!(
                    "{}：{}",
                    status.distribution,
                    status.error.as_deref().unwrap_or("WSL 连接已断开")
                ));
            }
        }
    }

    pub async fn disconnect(&self, distribution: &str) {
        let link = self
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(distribution);
        if let Some(mut link) = link {
            link.cancel.cancel();
            let _ = timeout(Duration::from_secs(4), &mut link.task).await;
        }
    }

    pub fn cancel(&self) {
        for link in self.0.lock().unwrap_or_else(|e| e.into_inner()).values() {
            link.cancel.cancel();
        }
    }

    pub async fn stop(&self) {
        let links = std::mem::take(&mut *self.0.lock().unwrap_or_else(|e| e.into_inner()));
        for link in links.values() {
            link.cancel.cancel();
        }
        // All links stop concurrently; dropping stdin makes the Linux listeners exit.
        let mut tasks = tokio::task::JoinSet::new();
        for (_, mut link) in links {
            tasks.spawn(async move {
                let _ = (&mut link.task).await;
            });
        }
        let _ = timeout(Duration::from_secs(4), async {
            while tasks.join_next().await.is_some() {}
        })
        .await;
    }
}

pub async fn relay_helper(port: u16) -> Result<()> {
    ensure!(
        cfg!(target_os = "linux") && port > 0,
        "WSL 转发助手需要 Linux 和有效端口"
    );
    relay::guest(tokio::io::stdin(), tokio::io::stdout(), port).await
}
