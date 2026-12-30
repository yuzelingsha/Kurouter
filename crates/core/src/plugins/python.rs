//! A plug-in written as one `.py` file runs as it is: no execute bit, no
//! wrapper program, on Windows as on Linux.
use anyhow::{Context, Result};
use std::{
    fs::File,
    io::Read,
    path::{Path, PathBuf},
    process::Command,
};

pub(super) fn is_script(program: &Path) -> bool {
    program.extension().is_some_and(|e| e.eq_ignore_ascii_case("py"))
}

/// How to start `program`. A usable first line decides, as it does in a shell,
/// so a plug-in can name the interpreter of its own virtual environment.
pub(super) fn command(program: &Path) -> Result<Command> {
    if !is_script(program) {
        return Ok(Command::new(program));
    }
    let mut start = Vec::new();
    File::open(program)?.take(1024).read_to_end(&mut start)?;
    let line = start.split(|b| *b == b'\n').next().unwrap_or_default();
    let line = String::from_utf8_lossy(line);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // A file saved on Windows ends the line with a return the kernel takes as part of the name.
        if line.starts_with("#!") && !line.ends_with('\r') && program.metadata()?.permissions().mode() & 0o111 != 0 {
            return Ok(Command::new(program));
        }
    }
    let named = line.trim_start_matches('\u{feff}').strip_prefix("#!").map(|v| PathBuf::from(v.trim().trim_matches('"')));
    let (python, args) = match named.filter(|p| p.is_absolute() && is_python(p) && p.is_file()) {
        Some(path) => (path, &[][..]),
        None => find().context("没有找到 Python 3，请先安装并加入 PATH，或把首行写成 #! 加解释器的完整路径")?,
    };
    let mut cmd = Command::new(python);
    // Sources and files are UTF-8 whatever the system's code page is.
    cmd.args(args).args(["-X", "utf8"]).arg(program);
    Ok(cmd)
}

fn is_python(path: &Path) -> bool {
    path.file_stem().is_some_and(|n| n.to_string_lossy().to_ascii_lowercase().starts_with("python"))
}

fn find() -> Option<(PathBuf, &'static [&'static str])> {
    let path = std::env::var_os("PATH")?;
    let dirs: Vec<_> = std::env::split_paths(&path).filter(|d| d.is_absolute()).collect();
    let first = |name: &str| dirs.iter().map(|d| d.join(name)).find(|p| p.is_file());
    #[cfg(not(windows))]
    return first("python3").or_else(|| first("python")).map(|p| (p, &[][..]));
    #[cfg(windows)]
    {
        // Without Python the store leaves a python.exe that only opens the store, but no launcher.
        let store = |d: &&PathBuf| d.file_name().is_some_and(|n| n.eq_ignore_ascii_case("WindowsApps"));
        first("py.exe").map(|p| (p, &["-3"][..])).or_else(|| {
            dirs.iter().filter(|d| !store(d)).map(|d| d.join("python.exe")).find(|p| p.is_file()).map(|p| (p, &[][..]))
        }).or_else(|| {
            dirs.iter().filter(store).flat_map(|d| (9..30).rev().map(move |n| d.join(format!("python3.{n}.exe"))))
                .find(|p| p.symlink_metadata().is_ok()).map(|p| (p, &[][..]))
        })
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn scripts_start_without_an_execute_bit() {
        let dir = std::env::temp_dir().join(format!("kurouter-script-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("plugin.py");
        let run = |text: &str, mode: u32| {
            std::fs::write(&file, text).unwrap();
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode)).unwrap();
            let cmd = command(&file).unwrap();
            cmd.get_program() == file.as_os_str()
        };
        assert!(run("#!/usr/bin/env python3\nprint()\n", 0o755));
        assert!(!run("#!/usr/bin/env python3\nprint()\n", 0o644));
        assert!(!run("#!/usr/bin/env python3\r\nprint()\r\n", 0o755));
        assert!(!run("print()\n", 0o755));
        assert_eq!(command(Path::new("/opt/channel")).unwrap().get_program(), "/opt/channel");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
