use anyhow::{Result, bail, ensure};
use kurouter_core::{
    AppConfig, Store, memory,
    tunnel::{self, Mode, RunningTunnel, Settings},
};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

#[derive(Default)]
pub struct Args {
    pub mode: Option<Mode>,
    pub public_url: Option<String>,
    pub executable: Option<PathBuf>,
    pub token_env: Option<String>,
    pub clear_token: bool,
    pub confirm_install: bool,
}
impl Args {
    pub fn apply(&self, mut settings: Settings) -> Result<Settings> {
        if let Some(mode) = self.mode {
            settings.mode = mode;
        }
        if let Some(url) = &self.public_url {
            settings.public_url = url.clone();
        }
        if let Some(path) = &self.executable {
            settings.executable = Some(path.clone());
        }
        ensure!(
            !(self.token_env.is_some() && self.clear_token),
            "不能同时设置和清除 Token"
        );
        if let Some(name) = &self.token_env {
            settings.token =
                std::env::var(name).map_err(|_| anyhow::anyhow!("指定的 Token 环境变量未设置"))?;
        }
        if self.clear_token {
            settings.token.clear();
        }
        settings.validate()?;
        Ok(settings)
    }
}

pub async fn settings(store: Arc<Store>, args: &Args) -> Result<Settings> {
    let settings = tokio::task::spawn_blocking(move || store.load_tunnel()).await??;
    args.apply(settings)
}

pub async fn command(
    name: &str,
    store: Arc<Store>,
    directory: &Path,
    config: Option<AppConfig>,
    args: Args,
) -> Result<()> {
    if name == "tunnel-restore" {
        tokio::task::spawn_blocking(move || store.restore_tunnel()).await??;
        println!("Previous tunnel settings restored. Public access remains disabled.");
        return Ok(());
    }
    if name == "tunnel-install" {
        ensure!(
            args.confirm_install,
            "安装需要明确确认：请使用 tunnel-install --yes"
        );
        let installed = tunnel::install(directory).await?;
        println!(
            "Installed {} at {}. Public access remains disabled.",
            installed.version,
            installed.path.display()
        );
        return Ok(());
    }
    let settings = settings(store.clone(), &args).await?;
    match name {
        "tunnel-config" => {
            tokio::task::spawn_blocking(move || store.save_tunnel(&settings)).await??;
            println!("Tunnel settings saved encrypted. Public access remains disabled.");
        }
        "tunnel-info" => {
            println!(
                "Mode: {}. No tunnel is started by this command.",
                if settings.mode == Mode::Named {
                    "named"
                } else {
                    "quick (no SSE)"
                }
            );
            if !settings.public_url.is_empty() {
                println!("Configured URL: {}", settings.public_url);
            }
            println!("Token configured: {}", !settings.token.is_empty());
            if let Some(installed) = tunnel::detect(directory, settings.executable).await? {
                println!("{}\n{}", installed.version, installed.path.display());
            } else {
                println!("cloudflared not found. Use tunnel-install --yes or --cloudflared PATH.");
            }
        }
        "tunnel-run" => {
            let config = match config {
                Some(config) => config,
                None => {
                    tokio::task::spawn_blocking(move || store.load())
                        .await??
                        .config
                }
            };
            let running =
                RunningTunnel::start(settings, directory.into(), config.settings.port).await?;
            let result = tokio::select! {result=super::shutdown_signal()=>result,result=watch(&running)=>result};
            let stopped = running.stop().await;
            result?;
            stopped?;
        }
        _ => bail!("Unknown tunnel command"),
    }
    Ok(())
}

pub async fn watch(running: &RunningTunnel) -> Result<()> {
    let mut last = None;
    let mut interval = tokio::time::interval(Duration::from_secs(2));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        interval.tick().await;
        let status = running.status();
        let key = (
            status.phase,
            status.public_url.clone(),
            status.process_id,
            status.restarts,
        );
        if last.as_ref() != Some(&key) {
            let parent = memory::process_bytes();
            println!(
                "Tunnel: {} | URL={} | pid={:?} | restarts={} | Kurouter={} MiB | cloudflared={} MiB | total={} MiB",
                status.phase.label(),
                status.public_url.as_deref().unwrap_or("pending"),
                status.process_id,
                status.restarts,
                mib(parent),
                mib(status.process_bytes),
                mib(parent.zip(status.process_bytes).map(|(a, b)| a + b))
            );
            last = Some(key);
        }
        if running.is_finished() {
            bail!("{}", status.detail);
        }
    }
}
fn mib(bytes: Option<u64>) -> String {
    bytes
        .map(|n| format!("{:.1}", n as f64 / 1048576.0))
        .unwrap_or_else(|| "unavailable".into())
}
