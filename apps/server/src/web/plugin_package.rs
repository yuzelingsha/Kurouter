//! Plug-in folders added or removed from the management page. The page never
//! names a server path: a package lands in the channel directory under its id.
use super::*;
use kurouter_core::plugins::{ChannelRole, ChannelSpec, PACKAGE};
use anyhow::{bail, ensure};
use axum::{Extension, extract::Multipart};
use std::{
    fs,
    io::{Read, Write},
    path::{Component, Path as FsPath, PathBuf},
    time::Duration,
};

pub(super) const LIMIT: usize = 64 << 20;
const UNPACKED: u64 = 256 << 20;
const FILES: usize = 2000;
const DONE: &str = "/manage/plugins?done=saved";

// Deleted on every path out of the handler, including a dropped connection.
struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        if fs::remove_dir_all(&self.0).is_err() {
            tracing::warn!("Plug-in import left a temporary folder behind");
        }
    }
}

fn channel_dir(web: &Web) -> Result<PathBuf> {
    web.service.plugins().directory().map(FsPath::to_owned).context("这台网关没有启用插件目录")
}

pub(super) async fn import(
    State(web): State<Arc<Web>>,
    Extension(browser::Public(public)): Extension<browser::Public>,
    mut form: Multipart,
) -> WebResult {
    let (root, scratch) = scratch(&web)?;
    // A package is code. A stolen browser session must not be enough to run it.
    let mut allowed = !public;
    let mut received = 0;
    while let Some(mut field) = form.next_field().await.map_err(|_| anyhow::anyhow!("上传中断，请重试"))? {
        match field.name() {
            Some("key") => {
                let key = field.text().await.map_err(|_| anyhow::anyhow!("上传中断，请重试"))?;
                allowed |= web.service.access.admin(key.trim());
            }
            Some("package") => {
                if !allowed {
                    return Err(Problem(StatusCode::FORBIDDEN, "管理密钥不正确，插件没有导入。".into()));
                }
                let mut file = fs::File::create(scratch.0.join("package.zip")).context("无法写入插件目录")?;
                while let Some(part) = field.chunk().await
                    .map_err(|_| anyhow::anyhow!("上传中断，或压缩包超过 {} MB", LIMIT >> 20))? {
                    received += part.len();
                    file.write_all(&part).context("无法写入插件目录")?;
                }
            }
            _ => {}
        }
    }
    if received == 0 {
        return Err(Problem(StatusCode::BAD_REQUEST, "请选择插件的 ZIP 压缩包。".into()));
    }
    install(web, root, scratch).await?;
    Ok(Redirect::to(DONE).into_response())
}

fn scratch(web: &Web) -> Result<(PathBuf, Scratch)> {
    let root = channel_dir(web)?;
    // Same file system as the target, and a dot name is never scanned.
    let dir = root.join(format!(".import-{}", random_id(12)?));
    fs::create_dir(&dir).context("无法写入插件目录")?;
    Ok((root, Scratch(dir)))
}

async fn install(web: Arc<Web>, root: PathBuf, scratch: Scratch) -> Result<()> {
    // Finish even if the caller goes away between the swap and the reload.
    tokio::spawn(async move { publish(web, root, scratch).await })
        .await
        .context("插件导入中断")?
}

async fn publish(web: Arc<Web>, root: PathBuf, scratch: Scratch) -> Result<()> {
    let (scratch, folder, spec) = tokio::task::spawn_blocking(move || -> Result<_> {
        let out = scratch.0.join("files");
        unpack(&scratch.0.join("package.zip"), &out)?;
        let folder = locate(&out)?;
        let spec = prepare(&folder)?;
        Ok((scratch, folder, spec))
    })
    .await
    .context("解压中断")??;
    check(&folder, &scratch.0).await?;

    let channels = web.service.plugins().channels();
    let current = channels.iter().find(|c| c.id == spec.id);
    let target = root.join(&spec.id);
    if let Some(c) = current {
        ensure!(c.role == ChannelRole::Plugin, "标识 {} 是内置渠道在用的", spec.id);
    }
    // Replacing means the old folder moves aside and can be put back.
    let old = if current.is_some() || target.exists() {
        let (id, root) = (spec.id.clone(), root.clone());
        Some(tokio::task::spawn_blocking(move || crate::plugin_cli::archive(&id, &root)).await?
            .context("同名插件换不下来，请先移除它再导入")?)
    } else {
        None
    };
    let swap = fs::rename(&folder, &target).context("无法写入插件目录");
    let result = match swap {
        Ok(()) => web.channels_edit(None).await,
        Err(e) => Err(e),
    };
    let problem = match &result {
        Ok(()) => web.service.plugins().channels().into_iter()
            .find(|c| c.id == spec.id).and_then(|c| c.problem),
        Err(e) => Some(e.to_string()),
    };
    let Some(problem) = problem else { return Ok(()) };
    let _ = fs::rename(&target, scratch.0.join("rejected"));
    if let Some(old) = old {
        let name = if old.is_dir() { spec.id.clone() } else { format!("{}.json", spec.id) };
        fs::rename(&old, root.join(name)).context("新插件没有加载成功，旧版本也没能放回，它在 removed 目录里")?;
    }
    let _ = web.channels_edit(None).await;
    bail!("插件没有加载成功，已恢复原样。{problem}")
}

fn unpack(archive: &FsPath, out: &FsPath) -> Result<()> {
    let mut zip = zip::ZipArchive::new(fs::File::open(archive)?).ok().context("这不是能打开的 ZIP 压缩包")?;
    ensure!(zip.len() <= FILES, "压缩包里的文件超过 {FILES} 个");
    fs::create_dir(out)?;
    let mut left = UNPACKED;
    for i in 0..zip.len() {
        let entry = zip.by_index(i).ok().context("压缩包已损坏，或加了密码")?;
        let name = entry.enclosed_name().context("压缩包里有指向外部的路径")?;
        ensure!(!entry.is_symlink(), "压缩包里不能有符号链接");
        if name.starts_with("__MACOSX") {
            continue;
        }
        let path = out.join(name);
        if entry.is_dir() {
            fs::create_dir_all(&path)?;
            continue;
        }
        fs::create_dir_all(path.parent().context("压缩包里的文件名有误")?)?;
        let executable = entry.unix_mode().is_some_and(|m| m & 0o111 != 0);
        let mut file = fs::File::create_new(&path).context("压缩包里有重复的文件")?;
        let copied = std::io::copy(&mut entry.take(left + 1), &mut file).ok().context("压缩包已损坏")?;
        ensure!(copied <= left, "解压后超过 {} MB", UNPACKED >> 20);
        left -= copied;
        if executable {
            make_executable(&path)?;
        }
    }
    Ok(())
}

fn make_executable(path: &FsPath) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// The manifest is at the top, or inside the one folder that was compressed.
fn locate(out: &FsPath) -> Result<PathBuf> {
    if out.join(PACKAGE).is_file() {
        return Ok(out.to_owned());
    }
    let mut inside = fs::read_dir(out)?.filter_map(|e| e.ok().map(|e| e.path())).filter(|p| p.join(PACKAGE).is_file());
    match (inside.next(), inside.next()) {
        (Some(dir), None) => Ok(dir),
        (Some(_), Some(_)) => bail!("压缩包里有多个插件，请一个一个导入"),
        _ => bail!("压缩包里没有 {PACKAGE}"),
    }
}

fn prepare(folder: &FsPath) -> Result<ChannelSpec> {
    let manifest = folder.join(PACKAGE);
    let mut bytes = Vec::new();
    fs::File::open(&manifest)?.take(128 * 1024 + 1).read_to_end(&mut bytes)?;
    let spec = ChannelSpec::decode(&bytes)?;
    ensure!(spec.kind.is_plugin(), "只能导入 process 或 native 插件");
    ensure!(!spec.id.starts_with('.'), "插件标识不能以点开头");
    let program = spec.path.as_deref().context("清单缺少 path")?;
    let inside = |p: &FsPath| p.components().all(|c| matches!(c, Component::Normal(_) | Component::CurDir));
    ensure!(
        inside(program),
        "清单里的 path 要用压缩包内的相对路径"
    );
    ensure!(spec.icon.as_deref().is_none_or(inside), "清单里的 icon 要用压缩包内的相对路径");
    // Archives made on Windows carry no execute bit.
    let program = folder.join(program);
    ensure!(program.is_file(), "压缩包里没有清单 path 指向的程序");
    make_executable(&program)?;
    ChannelSpec::read(&manifest, true)
}

// The same check as the command line, in its own process and with a deadline.
async fn check(folder: &FsPath, scratch: &FsPath) -> Result<()> {
    let run = tokio::process::Command::new(std::env::current_exe()?)
        .args(["plugin", "check"])
        .arg(folder.join(PACKAGE))
        .current_dir(scratch)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    let out = tokio::time::timeout(Duration::from_secs(60), run).await
        .ok().context("插件检查超过 60 秒，没有导入")?.context("无法检查插件")?;
    if out.status.success() {
        return Ok(());
    }
    let text = String::from_utf8_lossy(&out.stderr).into_owned() + &String::from_utf8_lossy(&out.stdout);
    let why = text.lines().rev().find_map(|l| l.split_once("FAIL ").map(|v| v.1)).unwrap_or("程序没有正常响应");
    bail!("插件没有通过检查。{}", why.chars().take(400).collect::<String>())
}

pub(super) async fn remove(State(web): State<Arc<Web>>, Form(form): Form<BTreeMap<String, String>>) -> WebResult {
    let id = form.get("id").context("缺少插件标识")?.clone();
    let root = channel_dir(&web)?;
    let known = web.service.plugins().channels().into_iter()
        .any(|c| c.id == id && c.managed && c.role == ChannelRole::Plugin);
    if !known {
        return Err(Problem(StatusCode::BAD_REQUEST, "找不到这个插件，请刷新页面。".into()));
    }
    tokio::spawn(async move {
        tokio::task::spawn_blocking(move || crate::plugin_cli::archive(&id, &root)).await??;
        web.channels_edit(None).await
    })
    .await
    .context("移除中断")??;
    Ok(Redirect::to(DONE).into_response())
}
