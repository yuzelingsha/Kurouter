use super::{process, read_limited};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
    time::timeout,
};

#[derive(Clone)]
pub struct Installed {
    pub path: PathBuf,
    pub version: String,
}

fn filename() -> &'static str {
    if cfg!(windows) {
        "cloudflared.exe"
    } else {
        "cloudflared"
    }
}

pub async fn detect(directory: &Path, custom: Option<PathBuf>) -> Result<Option<Installed>> {
    let managed = directory.join("bin").join(filename());
    let path = tokio::task::spawn_blocking(move || -> Result<_> {
        if let Some(custom) = custom {
            ensure!(custom.is_file(), "指定的 cloudflared 文件不存在");
            return Ok(Some(custom));
        }
        if managed.is_file() {
            return Ok(Some(managed));
        }
        Ok(std::env::var_os("PATH").and_then(|paths| {
            std::env::split_paths(&paths)
                .map(|p| p.join(filename()))
                .find(|p| p.is_file())
        }))
    })
    .await??;
    let Some(path) = path else {
        return Ok(None);
    };
    let version = version(&path).await?;
    Ok(Some(Installed { path, version }))
}

async fn version(path: &Path) -> Result<String> {
    let mut command = Command::new(path);
    command
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    process::prepare(&mut command);
    let mut child = command.spawn().context("无法执行 cloudflared --version")?;
    let _guard = process::attach(&child)?;
    let output = child.stdout.take().context("无法读取 cloudflared 版本")?;
    let result = timeout(Duration::from_secs(5), async {
        let mut bytes = Vec::new();
        output.take(512).read_to_end(&mut bytes).await?;
        ensure!(child.wait().await?.success(), "cloudflared 版本检测失败");
        let text = std::str::from_utf8(&bytes)
            .context("cloudflared 版本输出无效")?
            .trim();
        ensure!(
            text.starts_with("cloudflared version ")
                && text.len() <= 256
                && !text.chars().any(char::is_control),
            "此文件不是可识别的 cloudflared"
        );
        Ok::<_, anyhow::Error>(text.to_owned())
    })
    .await;
    match result {
        Ok(result) => result,
        Err(_) => {
            let _ = child.kill().await;
            anyhow::bail!("cloudflared 版本检测超时");
        }
    }
}

/// Invoked only by the explicitly confirmed GUI/CLI install action.
pub async fn install(directory: &Path) -> Result<Installed> {
    let arch = match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        _ => anyhow::bail!("当前 CPU 不支持自动安装，请手动指定 cloudflared"),
    };
    let asset_name = if cfg!(windows) {
        format!("cloudflared-windows-{arch}.exe")
    } else {
        format!("cloudflared-linux-{arch}")
    };
    let client = reqwest::Client::builder()
        .user_agent("Kurouter/0.1")
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(180))
        .https_only(true)
        .redirect(reqwest::redirect::Policy::limited(5))
        .build()?;
    #[derive(Deserialize)]
    struct Release {
        assets: Vec<Asset>,
    }
    #[derive(Deserialize)]
    struct Asset {
        name: String,
        browser_download_url: String,
        digest: Option<String>,
    }
    let release = client
        .get("https://api.github.com/repos/cloudflare/cloudflared/releases/latest")
        .send()
        .await
        .context("无法获取 cloudflared 官方版本")?;
    let release: Release = serde_json::from_slice(&read_limited(release, 2 * 1024 * 1024).await?)
        .context("官方版本信息格式不正确")?;
    let asset = release
        .assets
        .into_iter()
        .find(|a| a.name == asset_name)
        .context("官方版本没有适合此平台的二进制文件")?;
    ensure!(
        asset
            .browser_download_url
            .starts_with("https://github.com/cloudflare/cloudflared/releases/download/"),
        "下载地址不属于官方 cloudflared 发布"
    );
    let expected = asset
        .digest
        .and_then(|d| d.strip_prefix("sha256:").map(str::to_owned))
        .context("官方发布缺少 SHA-256 校验值，请手动安装 cloudflared")?;
    ensure!(
        expected.len() == 64 && expected.bytes().all(|b| b.is_ascii_hexdigit()),
        "官方校验值格式不正确"
    );
    let bin = directory.join("bin");
    tokio::fs::create_dir_all(&bin).await?;
    let temporary = bin.join(format!(
        "cloudflared-{}.download",
        crate::config::random_id(8)?
    ));
    let result = async {
        let mut options = tokio::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o700);
        let mut file = options
            .open(&temporary)
            .await
            .context("无法创建 cloudflared 下载文件")?;
        let mut response = client
            .get(&asset.browser_download_url)
            .send()
            .await
            .context("无法下载 cloudflared")?;
        ensure!(
            response.status().is_success(),
            "下载失败，HTTP {}",
            response.status().as_u16()
        );
        let mut total = 0usize;
        let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
        while let Some(chunk) = response.chunk().await.context("cloudflared 下载中断")? {
            total += chunk.len();
            ensure!(total <= 128 * 1024 * 1024, "下载文件超过 128 MiB");
            hash.update(&chunk);
            file.write_all(&chunk).await?;
        }
        file.sync_all().await?;
        drop(file);
        let actual: String = hash
            .finish()
            .as_ref()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        ensure!(
            actual.eq_ignore_ascii_case(&expected),
            "cloudflared 文件校验失败，未安装"
        );
        let version = version(&temporary).await?;
        let path = bin.join(filename());
        tokio::fs::rename(&temporary, &path)
            .await
            .context("无法安装 cloudflared，请先停止使用它的隧道")?;
        Ok::<_, anyhow::Error>(Installed { path, version })
    }
    .await;
    if result.is_err() {
        match tokio::fs::remove_file(&temporary).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => anyhow::bail!("cloudflared 安装失败，临时下载文件需手动清理"),
        }
    }
    result
}
