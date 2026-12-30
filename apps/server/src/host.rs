//! The same service inside another program, for a desktop without a service.
use crate::web;
use anyhow::{Context, Result};
use kurouter_core::Store;
use std::{path::PathBuf, sync::Arc, thread::JoinHandle};
use tokio_util::sync::CancellationToken;

/// A new channel directory starts with everything the gateway does by itself.
/// Without these the accounts and suppliers saved before would be left out.
fn prepare(channels: &std::path::Path) -> Result<()> {
    if channels.exists() {
        return Ok(());
    }
    let fresh = channels.with_extension(kurouter_core::config::random_id(6)?);
    std::fs::create_dir_all(&fresh)?;
    for (id, label) in [("api", "API 供应商"), ("chatgpt", "ChatGPT"), ("antigravity", "Antigravity")] {
        let manifest = serde_json::json!({"id": id, "label": label, "kind": id});
        std::fs::write(fresh.join(format!("{id}.json")), manifest.to_string())?;
    }
    std::fs::rename(&fresh, channels).context("无法建立渠道目录")
}

pub struct Host {
    pub port: u16,
    quit: CancellationToken,
    thread: Option<JoinHandle<Result<()>>>,
}

impl Host {
    /// Starts gateway and manager on their own thread and waits until the
    /// manager listens. Plug-ins are read from `channels` in the data directory.
    pub fn start(directory: PathBuf) -> Result<Self> {
        let channels = std::path::absolute(directory.join("channels"))?;
        #[cfg(not(windows))]
        let data = directory.clone();
        let quit = CancellationToken::new();
        let stop = quit.clone();
        let (ready, port) = std::sync::mpsc::sync_channel(1);
        let thread = std::thread::Builder::new().name("service".into()).spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
            let result = runtime.block_on(async {
                let store = tokio::task::spawn_blocking(move || -> Result<_> {
                    let store = Store::open(&directory)?;
                    // Renewing them here would take the accounts away from their owner.
                    anyhow::ensure!(
                        !store.following()?,
                        "这份数据里的账号由原 CPA 续期，桌面不能单独使用。请先启动跟随它的 Kurouter 服务，再打开桌面"
                    );
                    prepare(&channels)?;
                    Ok((store, channels))
                });
                let (store, channels) = store.await??;
                web::serve(web::Launch {
                    store: Arc::new(store),
                    port: 8318,
                    other_port: true,
                    request_logging: false,
                    auto: true,
                    plugins: Vec::new(),
                    channel_dir: Some(channels),
                    sync_keys: None,
                    no_refresh: false,
                    follow: false,
                    ready: Some(ready),
                    quit: stop,
                })
                .await
            });
            runtime.shutdown_timeout(std::time::Duration::from_secs(3));
            // On Windows the process with the tray icon goes on from here.
            #[cfg(not(windows))]
            if result.is_ok()
                && let Some(ready) = crate::update::ready()
            {
                return ready.replace(&data);
            }
            result
        })?;
        match port.recv() {
            Ok(port) => Ok(Self { port, quit, thread: Some(thread) }),
            // The service ended before it listened. It knows why.
            Err(_) => Err(match thread.join() {
                Ok(Err(error)) => error,
                _ => anyhow::anyhow!("管理服务没有启动"),
            }),
        }
    }

    /// Whether the service has ended by itself.
    pub fn ended(&self) -> bool {
        self.thread.as_ref().is_none_or(JoinHandle::is_finished)
    }

    /// Ends running requests and saves what is still in memory.
    pub fn stop(mut self) -> Result<()> {
        self.quit.cancel();
        self.thread.take().context("already stopped")?.join().map_err(|_| anyhow::anyhow!("管理服务异常结束"))?
    }
}
