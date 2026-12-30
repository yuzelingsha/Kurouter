use anyhow::{Context, Result, bail, ensure};
use kurouter_core::{
    config::random_id,
    plugins::{ChannelKind, ChannelSpec, CheckOptions, PACKAGE, validate_channels},
};
use ring::digest::{Context as Digest, SHA256};
use serde_json::json;
use std::{
    ffi::{OsStr, OsString},
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
};

const SDK: &str = "kurouter_plugin.py";
const PROXY: &str = include_str!("../../../plugins/sdk/examples/proxy.py");
const EXAMPLE: &str = include_str!("../../../plugins/sdk/examples/echo.py");
const RUST_EXAMPLE: &str = include_str!("../../../plugins/sdk/examples/echo.rs");
const PYTHON: &str = include_str!("../../../plugins/sdk/python/kurouter_plugin.py");
const RUST: &str = include_str!("../../../plugins/sdk/rust/src/lib.rs");
const RUST_MANIFEST: &str = include_str!("../../../plugins/sdk/rust/Cargo.toml");

pub fn run(args: &[OsString]) -> Result<()> {
    let args = args
        .iter()
        .map(|s| s.to_str().context("参数需要 UTF-8 编码"))
        .collect::<Result<Vec<_>>>()?;
    let result = match args.as_slice() {
        [] | ["--help" | "-h" | "help"] => {
            println!("{}", super::HELP);
            Ok(())
        }
        ["new", lang, id, rest @ ..] if rest.len() <= 1 => {
            scaffold(lang, id, rest.first().copied().unwrap_or(id))
        }
        ["check", file, options @ ..] => source_spec(file).and_then(|s| check(&s, options)),
        ["install", file, options @ ..] => install(file, options),
        ["list", "--channel-dir", path] => list(path),
        ["remove", id, "--channel-dir", path] => remove(id, path),
        _ => bail!("请运行 plugin --help 核对命令和必需参数"),
    };
    result.map_err(|e| anyhow::anyhow!("FAIL {e:#}"))
}

fn pass(step: &str) {
    println!("PASS {step}");
}

struct Temp(PathBuf);
impl Temp {
    fn create(path: PathBuf) -> Result<Self> {
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&path)?;
        Ok(Self(path))
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        if !self.0.as_os_str().is_empty() && fs::remove_dir_all(&self.0).is_err() {
            eprintln!("无法清理临时目录 {}", self.0.display());
        }
    }
}

fn source_spec(file: &str) -> Result<ChannelSpec> {
    ChannelSpec::read(Path::new(file), true).context("清单校验失败")
}
/// The old file stays until the new grant is complete on disk.
fn keep(file: &Path, grant: &serde_json::Value) -> Result<()> {
    let mut name = file.file_name().context("账号文件名有误")?.to_owned();
    name.push(format!(".{}", random_id(6)?));
    let fresh = file.with_file_name(name);
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut out = options.open(&fresh)?;
    let written = out.write_all(&serde_json::to_vec(grant)?).and_then(|()| out.sync_all());
    drop(out);
    if let Err(e) = written {
        let _ = fs::remove_file(&fresh);
        return Err(e.into());
    }
    // It may be the only copy by now.
    fs::rename(&fresh, file).with_context(|| format!("新授权留在 {}", fresh.display()))
}
fn check(spec: &ChannelSpec, options: &[&str]) -> Result<()> {
    let mut wanted = CheckOptions::default();
    let mut account = None;
    let mut reserved = None;
    let mut options = options.iter().copied();
    while let Some(option) = options.next() {
        match option {
            "--call" if wanted.model.is_none() => {
                wanted.model = Some(options.next().context("--call 后面要写模型名")?.to_owned());
            }
            "--account" if account.is_none() => {
                account = Some(PathBuf::from(options.next().context("--account 后面要写账号 JSON 文件")?));
            }
            "--site" => wanted.site = Some(options.next().context("--site 后面要写站点")?.to_owned()),
            "--action" => wanted.action = Some(options.next().context("--action 后面要写按钮的 id")?.to_owned()),
            "--login" => wanted.login = true,
            "--refresh" => wanted.refresh = true,
            "--trace" => wanted.trace = true,
            "--online" => wanted.online = true,
            _ => bail!(
                "用法 plugin check 清单.json [--call 模型名] [--account 账号.json [--refresh] [--action 按钮]]
     [--login [--site 站点] --account 新文件.json] [--online] [--trace]"
            ),
        }
    }
    if let Some(file) = account {
        let file = std::path::absolute(file)?;
        if wanted.login {
            ensure!(!wanted.refresh, "--login 和 --refresh 不能一起用");
            // Taken now, so that nobody else's file is replaced after the sign-in.
            write_new(&file, b"", false).with_context(|| format!("{} 已经存在或不能写，登录得到的账号请存到新文件", file.display()))?;
            reserved = Some(file.clone());
        } else {
            let mut text = String::new();
            read_file(&file).context("打不开账号文件")?.take(128 * 1024).read_to_string(&mut text)?;
            let value = serde_json::from_str::<serde_json::Value>(&text).ok().filter(|v| v.is_object());
            wanted.account = Some(value.context("账号文件应是一个 JSON 对象，不超过 128 KiB")?);
        }
        wanted.save = Some(std::sync::Arc::new(move |grant| keep(&file, grant)));
    }
    ensure!(wanted.action.is_none() || wanted.save.is_some(), "--action 要和 --account 或 --login 一起用");
    ensure!(!wanted.login || wanted.save.is_some(), "--login 要和 --account 新文件.json 一起用，登录得到的账号存到那里");
    ensure!(!wanted.refresh || wanted.account.is_some(), "--refresh 要和 --account 一起用");
    pass("清单和程序路径");
    let tmp =
        Temp::create(std::env::current_dir()?.join(format!(".plugin-check-{}", random_id(12)?)))?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let result = runtime.block_on(spec.check(tmp.0.clone(), wanted, pass));
    if let Some(file) = reserved.filter(|f| f.metadata().is_ok_and(|m| m.len() == 0)) {
        let _ = fs::remove_file(file);
    }
    result
}

// Pin each component while descending. A replaced ancestor cannot redirect a
// later create, rename or cleanup into a symlink target.
struct Directory {
    path: PathBuf,
    #[cfg(target_os = "linux")]
    fd: File,
}
impl Directory {
    fn open(path: &Path, create: bool) -> Result<Self> {
        let mut dir: Option<Self> = None;
        let mut absolute = PathBuf::new();
        for component in std::path::absolute(path)?.components() {
            match component {
                Component::CurDir => continue,
                Component::ParentDir => bail!("目标目录请使用不含 .. 的路径"),
                Component::Prefix(prefix) => {
                    absolute.push(prefix.as_os_str());
                    continue;
                }
                _ => absolute.push(component.as_os_str()),
            }
            let here = dir
                .as_ref()
                .map_or_else(|| absolute.clone(), |d| d.entry(component.as_os_str()));
            if create
                && here
                    .symlink_metadata()
                    .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
            {
                match fs::create_dir(&here) {
                    Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e.into()),
                    _ => {}
                }
            }
            ensure!(
                here.symlink_metadata()?.is_dir(),
                "目标路径包含符号链接或非目录，请使用真实目录"
            );
            #[cfg(target_os = "linux")]
            let fd = {
                use std::os::unix::fs::OpenOptionsExt;
                OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_PATH | libc::O_NOFOLLOW | libc::O_DIRECTORY)
                    .open(here)?
            };
            dir = Some(Self {
                path: absolute.clone(),
                #[cfg(target_os = "linux")]
                fd,
            });
        }
        dir.context("请指定有效目录")
    }
    fn entry(&self, name: impl AsRef<OsStr>) -> PathBuf {
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            PathBuf::from(format!("/proc/self/fd/{}", self.fd.as_raw_fd())).join(name.as_ref())
        }
        #[cfg(not(target_os = "linux"))]
        self.path.join(name.as_ref())
    }
    fn verify(&self) -> Result<()> {
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::MetadataExt;
            let current = Self::open(&self.path, false)?.fd.metadata()?;
            let pinned = self.fd.metadata()?;
            ensure!(
                (current.dev(), current.ino()) == (pinned.dev(), pinned.ino()),
                "目标目录已被替换，请重新执行"
            );
        }
        Ok(())
    }
    fn sibling(&self, name: &str) -> Result<PathBuf> {
        Ok(self
            .path
            .parent()
            .context("不能将根目录用作渠道目录")?
            .join(name))
    }
}

fn existing(path: &Path) -> Result<bool> {
    match path.symlink_metadata() {
        Ok(meta) => {
            ensure!(meta.is_file(), "目标必须是常规文件，拒绝符号链接");
            Ok(true)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

fn read_file(path: &Path) -> Result<File> {
    ensure!(existing(path)?, "找不到程序或清单");
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    Ok(options.open(path)?)
}

fn inventory(dir: &Directory) -> Result<Vec<(OsString, ChannelSpec)>> {
    let mut all = Vec::new();
    for item in fs::read_dir(dir.entry("."))? {
        let item = item?;
        let mut path = item.path();
        if item.file_type()?.is_dir() {
            // A plug-in folder. Unfinished copies are not channels yet.
            path = path.join(PACKAGE);
            if item.file_name().as_encoded_bytes().starts_with(b".") || !path.is_file() {
                continue;
            }
        } else if path.extension().is_none_or(|e| e != "json") {
            continue;
        }
        ensure!(all.len() < 64, "目录已超过 64 个渠道");
        let mut bytes = vec![];
        read_file(&path)?
            .take(128 * 1024 + 1)
            .read_to_end(&mut bytes)?;
        all.push((item.file_name(), ChannelSpec::decode(&bytes)?));
    }
    all.sort_by(|a, b| a.1.id.cmp(&b.1.id));
    Ok(all)
}

fn list(path: &str) -> Result<()> {
    let dir = Directory::open(Path::new(path), false)?;
    println!("ID\t名称\t版本\t类型\t程序");
    for (_, s) in inventory(&dir)? {
        let name = s
            .path
            .as_deref()
            .and_then(Path::file_name)
            .and_then(OsStr::to_str)
            .unwrap_or("-");
        let clean = |s: &str| s.replace(char::is_control, " ");
        println!(
            "{}\t{}\t{}\t{}\t{}",
            clean(&s.id),
            clean(&s.label),
            clean(&s.version),
            json!(s.kind).as_str().unwrap(),
            clean(name)
        );
    }
    Ok(())
}

fn remove(id: &str, path: &str) -> Result<()> {
    println!("已移至 {}", archive(id, Path::new(path))?.display());
    Ok(())
}

/// Moves the manifest or the whole plug-in folder out of the channel
/// directory. Accounts and settings stay.
pub fn archive(id: &str, path: &Path) -> Result<PathBuf> {
    let dir = Directory::open(path, false)?;
    let (name, _) = inventory(&dir)?
        .into_iter()
        .find(|(_, s)| s.id == id)
        .context("没有找到该渠道 id")?;
    let out = Directory::open(&dir.sibling("removed")?, true)?;
    ensure!(out.path != dir.path, "渠道目录不能与 removed 重合");
    let suffix = if dir.entry(&name).is_dir() { "" } else { ".json" };
    let file = format!("{}-{}{suffix}", component(id)?, random_id(8)?);
    dir.verify()?;
    out.verify()?;
    fs::rename(dir.entry(name), out.entry(&file))?;
    Ok(out.path.join(file))
}

fn component(value: &str) -> Result<&str> {
    ensure!(
        !matches!(value, "" | "." | "..")
            && value.len() <= 96
            && value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)),
        "安装目录的 id 和版本请使用字母、数字、点、下划线或连字符，不能是 . 或 .."
    );
    Ok(value)
}

fn digest(path: &Path) -> Result<Vec<u8>> {
    let mut f = read_file(path)?;
    ensure!(f.metadata()?.len() <= 512 * 1024 * 1024, "程序文件过大");
    let mut hash = Digest::new(&SHA256);
    let mut chunk = [0; 32768];
    loop {
        let n = f.read(&mut chunk)?;
        if n == 0 {
            return Ok(hash.finish().as_ref().into());
        }
        hash.update(&chunk[..n]);
    }
}

fn write_new(path: &Path, data: &[u8], executable: bool) -> Result<()> {
    let mut options = OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(if executable { 0o755 } else { 0o644 });
    }
    #[cfg(not(unix))]
    let _ = executable;
    let mut file = options.open(path)?;
    file.write_all(data)?;
    file.sync_all()?;
    Ok(())
}

fn install(file: &str, mut options: &[&str]) -> Result<()> {
    let mut root = None;
    let mut programs = None;
    while !options.is_empty() {
        match options {
            ["--channel-dir", path, tail @ ..] if root.is_none() => {
                root = Some(Path::new(path));
                options = tail;
            }
            ["--program-dir" | "--programs-dir", path, tail @ ..] if programs.is_none() => {
                programs = Some(Path::new(path));
                options = tail;
            }
            _ => bail!("用法 plugin install 清单.json --channel-dir 目录 [--program-dir 目录]"),
        }
    }
    let root = root.context("请指定 --channel-dir 目录")?;
    let mut spec = source_spec(file)?;
    let mut sources = Vec::new();
    if let Some(source) = &spec.path {
        let filename = source.file_name().context("程序名无效")?.to_owned();
        ensure!(filename != ".manifest", "请更换程序文件名");
        if spec.kind == ChannelKind::Process
            && source.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("py"))
            && filename != SDK
        {
            let sdk = source.with_file_name(SDK);
            if sdk.try_exists()? {
                let sdk = sdk.canonicalize()?;
                sources.push((sdk.clone(), OsString::from(SDK), digest(&sdk)?));
            }
        }
        if let Some(icon) = &spec.icon {
            let icon = std::path::absolute(file)?.parent().context("无法确定清单目录")?.join(icon);
            let name = icon.file_name().context("图标文件名无效")?.to_owned();
            ensure!(name != ".manifest" && name != filename && name != SDK, "请更换图标文件名");
            sources.push((icon.clone(), name, digest(&icon)?));
        }
        sources.push((source.clone(), filename, digest(source)?));
    } else {
        ensure!(spec.icon.as_ref().is_none_or(|i| i.is_absolute()), "没有 path 的清单，icon 要写绝对路径");
    }
    check(&spec, &[])?;
    let dir = Directory::open(root, true)?;
    let all = inventory(&dir)?;
    validate_channels(all.iter().map(|(_, s)| s))?;
    let previous = all.iter().find(|(_, old)| old.id == spec.id);
    ensure!(
        previous.is_none_or(|(name, _)| !dir.entry(name).is_dir()),
        "这个插件放在自己的文件夹里，请直接替换文件夹，或先移除"
    );
    validate_channels(
        all.iter()
            .map(|(_, s)| s)
            .filter(|s| s.id != spec.id)
            .chain([&spec]),
    )?;
    let name = previous
        .map(|(name, _)| name.clone())
        .unwrap_or_else(|| format!("{}.json", spec.id).into());
    let target = dir.entry(name);
    ensure!(
        previous.is_some() || !existing(&target)?,
        "清单文件名已被其他渠道占用"
    );
    let default_dir = dir.sibling("programs")?;
    let base = programs.unwrap_or(&default_dir);
    let parent = Directory::open(&base.join(component(&spec.id)?), true)?;
    let version = if spec.version.is_empty() {
        "@default"
    } else {
        component(&spec.version)?
    };
    let destination = parent.path.join(version);
    if let Some((_, filename, _)) = sources.last() {
        spec.path = Some(destination.join(filename));
        if let Some(name) = spec.icon.as_deref().and_then(Path::file_name) {
            spec.icon = Some(destination.join(name));
        }
    }
    let manifest = serde_json::to_vec_pretty(&spec)?;
    ensure!(manifest.len() <= 128 * 1024, "安装后的清单超过 128 KiB");
    let conflict = "同一 id 和版本已有不同内容，请提高 version 后再安装";
    if let Some((_, old)) = previous
        && old.version == spec.version
    {
        ensure!(serde_json::to_vec_pretty(old)? == manifest, "{conflict}");
    }
    match parent.entry(version).symlink_metadata() {
        Ok(meta) => {
            ensure!(meta.is_dir(), "版本目录不能是符号链接或文件");
            let installed = Directory::open(&destination, false)?;
            let mut record = vec![];
            read_file(&installed.entry(".manifest"))
                .context(conflict)?
                .take(128 * 1024 + 1)
                .read_to_end(&mut record)?;
            ensure!(record == manifest, "{conflict}");
            for (_, name, expected) in &sources {
                ensure!(
                    *expected == digest(&installed.entry(name)).context(conflict)?,
                    "{conflict}"
                );
            }
            if spec
                .path
                .as_ref()
                .is_some_and(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("py")))
            {
                ensure!(
                    existing(&installed.entry(SDK))? == sources.iter().any(|(_, n, _)| n == SDK),
                    "{conflict}"
                );
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let stage_name = format!(".stage-{}", random_id(12)?);
            let mut stage = Temp::create(parent.entry(&stage_name))?;
            let staging = Directory::open(&parent.path.join(stage_name), false)?;
            for (source, name, expected) in &sources {
                let out = staging.entry(name);
                let mut input = read_file(source)?;
                let mut output = File::create_new(&out)?;
                let bytes = io::copy(&mut (&mut input).take(512 * 1024 * 1024 + 1), &mut output)?;
                ensure!(bytes <= 512 * 1024 * 1024, "程序过大");
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    output.set_permissions(fs::Permissions::from_mode(
                        input.metadata()?.permissions().mode() & 0o755,
                    ))?;
                }
                output.sync_all()?;
                ensure!(
                    digest(&out)? == *expected,
                    "程序在检查期间发生变化，请重新安装"
                );
            }
            write_new(&staging.entry(".manifest"), &manifest, false)?;
            staging.verify()?;
            parent.verify()?;
            fs::rename(&stage.0, parent.entry(version))?;
            stage.0.clear();
        }
        Err(e) => return Err(e.into()),
    }
    dir.verify()?;
    parent.verify()?;
    Directory::open(&destination, false)?;
    let tmp = dir.entry(format!(".publish-{}", random_id(12)?));
    if let Err(e) = write_new(&tmp, &manifest, false).and_then(|()| {
        ChannelSpec::read(&tmp, false)?;
        Ok(fs::rename(&tmp, &target)?)
    }) {
        let _ = fs::remove_file(&tmp);
        return Err(e.into());
    }
    println!("已安装 {} {}", spec.id, spec.version);
    Ok(())
}

fn scaffold(lang: &str, id: &str, path: &str) -> Result<()> {
    component(id)?;
    ensure!(matches!(lang, "proxy" | "python" | "rust"), "请选择 proxy、python 或 rust");
    let dir = Directory::open(Path::new(path), true)?;
    ensure!(
        fs::read_dir(dir.entry("."))?.next().is_none(),
        "请指定空目录，保留已有文件"
    );
    let program = if lang != "rust" {
        write_new(&dir.entry(SDK), PYTHON.as_bytes(), false)?;
        write_new(
            &dir.entry("plugin.py"),
            if lang == "proxy" { PROXY.replace("proxy-echo", id) } else { EXAMPLE.replace("python-echo", id) }.as_bytes(),
            true,
        )?;
        "plugin.py"
    } else {
        let sdk = Directory::open(&dir.path.join("sdk/src"), true)?;
        write_new(&sdk.entry("lib.rs"), RUST.as_bytes(), false)?;
        let manifest = RUST_MANIFEST.split("[[example]]").next().unwrap();
        let package = Directory::open(&dir.path.join("sdk"), false)?;
        write_new(&package.entry("Cargo.toml"), manifest.as_bytes(), false)?;
        write_new(
            &dir.entry("Cargo.toml"),
            br#"[workspace]

[package]
name = "channel"
version = "0.1.0"
edition = "2024"

[dependencies]
kurouter-plugin = { path = "sdk" }
"#,
            false,
        )?;
        let src = Directory::open(&dir.path.join("src"), true)?;
        write_new(
            &src.entry("main.rs"),
            RUST_EXAMPLE.replace("rust-echo", id).as_bytes(),
            false,
        )?;
        if cfg!(windows) {
            "target/debug/channel.exe"
        } else {
            "target/debug/channel"
        }
    };
    let manifest = json!({"id":id,"label":id,"version":"1","kind":"process","path":program});
    write_new(
        &dir.entry("channel.json"),
        &serde_json::to_vec_pretty(&manifest)?,
        false,
    )?;
    println!("已生成 {}", dir.path.display());
    Ok(())
}
