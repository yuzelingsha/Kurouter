use super::{FileEdit, MAX_FILE_BYTES, ToolKind, home_dir};
use anyhow::{Context, Result, bail, ensure};
use fs2::FileExt;
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
};

pub(super) fn home(path: &Path) -> Result<PathBuf> {
    ensure!(
        path.is_absolute() && path.is_dir(),
        "用户目录必须是已存在的绝对路径"
    );
    fs::canonicalize(path).context("无法访问用户目录")
}

pub(super) fn locations(home: &Path, kind: ToolKind) -> Result<Vec<PathBuf>> {
    let current = home == home_dir();
    let override_dir = |name: &str, fallback: PathBuf| {
        if current {
            std::env::var_os(name)
                .map(PathBuf::from)
                .unwrap_or(fallback)
        } else {
            fallback
        }
    };
    Ok(match kind {
        ToolKind::Claude => {
            vec![override_dir("CLAUDE_CONFIG_DIR", home.join(".claude")).join("settings.json")]
        }
        ToolKind::Codex => {
            vec![override_dir("CODEX_HOME", home.join(".codex")).join("config.toml")]
        }
    })
}

pub(super) fn command_found(name: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|paths| {
        std::env::split_paths(&paths).any(|dir| {
            if dir.join(name).is_file() {
                return true;
            }
            #[cfg(windows)]
            for extension in [".exe", ".cmd", ".bat", ".com"] {
                if dir.join(format!("{name}{extension}")).is_file() {
                    return true;
                }
            }
            false
        })
    })
}

pub(super) fn resolved_path(path: &Path) -> Result<PathBuf> {
    ensure!(path.is_absolute(), "配置路径必须是绝对路径");
    if path.is_symlink() {
        fs::canonicalize(path).context("配置文件链接无效")
    } else {
        Ok(path.into())
    }
}

pub(super) fn read(path: &Path) -> Result<Option<String>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => bail!("无法读取配置文件：{}", path.display()),
    };
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .context("读取配置失败")?;
    ensure!(bytes.len() <= MAX_FILE_BYTES, "配置文件超过 1 MiB，未修改");
    Ok(Some(
        String::from_utf8(bytes).map_err(|_| anyhow::anyhow!("配置文件必须使用 UTF-8"))?,
    ))
}

pub(super) fn lock(home: &Path) -> Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).read(true).write(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options
        .open(home.join(".kurouter-tool-config.lock"))
        .context("无法锁定工具配置")?;
    file.try_lock_exclusive()
        .map_err(|_| anyhow::anyhow!("另一个 Kurouter 正在修改工具配置，请稍后重试"))?;
    Ok(file)
}

pub(super) fn replace_batch(edits: &[FileEdit], restore: bool) -> Result<()> {
    // Check the whole batch before touching files. A pending backup may have only
    // some files applied; already-original files are safely skipped on recovery.
    let mut planned = Vec::new();
    for edit in edits {
        let current = read(&edit.path)?;
        let (expected, desired) = if restore {
            (&edit.after, &edit.before)
        } else {
            (&edit.before, &edit.after)
        };
        if &current == desired {
            continue;
        }
        ensure!(
            &current == expected,
            "配置已被其他程序修改，保留现有文件：{}",
            edit.path.display()
        );
        planned.push((edit, current));
    }
    let mut written: Vec<(&FileEdit, Option<String>)> = Vec::new();
    for (edit, previous) in planned {
        let desired = if restore { &edit.before } else { &edit.after };
        let result = (|| {
            ensure!(read(&edit.path)? == previous, "配置在写入前发生变化");
            write(&edit.path, desired.as_deref())
        })();
        if let Err(error) = result {
            let mut rollback_failed = false;
            for (done, original) in written.iter().rev() {
                let applied = if restore { &done.before } else { &done.after };
                match read(&done.path) {
                    Ok(current) if &current == applied => {
                        if write(&done.path, original.as_deref()).is_err() {
                            rollback_failed = true;
                        }
                    }
                    _ => rollback_failed = true,
                }
            }
            if rollback_failed {
                bail!("{error}；部分文件需从备份恢复");
            }
            return Err(error);
        }
        written.push((edit, previous));
    }
    Ok(())
}

fn write(path: &Path, content: Option<&str>) -> Result<()> {
    let Some(content) = content else {
        return match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(_) => bail!("无法恢复原先不存在的配置文件"),
        };
    };
    let parent = path.parent().context("配置路径无效")?;
    fs::create_dir_all(parent).context("无法创建工具配置目录")?;
    let temp = parent.join(format!(".kurouter-{}.tmp", crate::config::random_id(8)?));
    let result = (|| {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temp).context("无法创建配置临时文件")?;
        file.write_all(content.as_bytes()).context("配置写入失败")?;
        file.sync_all().context("配置同步失败")?;
        drop(file);
        rename(&temp, path)?;
        #[cfg(unix)]
        File::open(parent)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

#[cfg(not(windows))]
fn rename(source: &Path, target: &Path) -> Result<()> {
    fs::rename(source, target).context("无法替换配置文件")
}

#[cfg(windows)]
fn rename(source: &Path, target: &Path) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };
    let source: Vec<u16> = source.as_os_str().encode_wide().chain(Some(0)).collect();
    let target: Vec<u16> = target.as_os_str().encode_wide().chain(Some(0)).collect();
    // Both are NUL-terminated owned paths; the call does not retain the pointers.
    ensure!(
        unsafe {
            MoveFileExW(
                source.as_ptr(),
                target.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        } != 0,
        "无法替换配置文件，请关闭占用此文件的工具后重试"
    );
    Ok(())
}
