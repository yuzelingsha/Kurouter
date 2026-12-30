//! Puts a newer release in place of this program. Only when the user asks:
//! nothing here runs on its own.
//!
//! A release has `SHA256SUMS.txt` and a signature of it. The names in that list
//! carry the version, so neither a changed nor an older package gets through.
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use std::{
    ffi::OsStr,
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    time::Duration,
};

const HOME: &str = "https://github.com/yuzelingsha/Kurouter/releases";
/// The Ed25519 key which signs the releases.
const SIGNER: &str = "nmlOGgMah4q28/Qfj3JtIDaRvZycRoTskydEnTcVrko=";
const LARGEST: u64 = 256 << 20;
/// Beside the program: the package on its way in, and the files it replaced.
const FRESH: &str = ".update";
const PREVIOUS: &str = "previous";
/// In the data directory: its copy from before, and why an update was undone.
const BEFORE: &str = "before-update";
const UNDONE: &str = "update.undone";

#[derive(Clone, Default, PartialEq)]
pub enum State {
    #[default]
    Idle,
    Checking,
    Latest,
    Found(String),
    Loading { version: String, done: u64, size: u64 },
    Restarting(String),
    Failed(String),
}

#[derive(Default)]
pub struct Updates {
    state: Mutex<State>,
}

/// The files of a new version are in place, the old program still runs.
pub struct Ready {
    /// Where this program was started from. The system may name the moved file by now.
    pub program: PathBuf,
    pub version: String,
    folder: PathBuf,
    /// Relative names, and whether there was such a file before.
    moved: Vec<(PathBuf, bool)>,
}
static READY: Mutex<Option<Ready>> = Mutex::new(None);

/// Asked by whoever runs the service, once it has ended.
pub fn ready() -> Option<Ready> {
    READY.lock().unwrap().take()
}

/// `0.2.0` is published as `v0.2`.
pub fn current() -> String {
    let full = env!("CARGO_PKG_VERSION");
    format!("v{}", full.strip_suffix(".0").unwrap_or(full))
}
fn numbers(version: &str) -> Option<[u32; 3]> {
    let mut parts = version.strip_prefix('v')?.split('.');
    let mut out = [0; 3];
    out[0] = parts.next()?.parse().ok()?;
    for slot in &mut out[1..] {
        let Some(part) = parts.next() else { break };
        *slot = part.parse().ok()?;
    }
    parts.next().is_none().then_some(out)
}
fn newer(version: &str) -> bool {
    numbers(version) > numbers(&current())
}

/// Another place to load from, for trying a release before it is published.
/// Its signature is checked all the same.
fn home() -> String {
    kurouter_core::config::env("RELEASES").and_then(|v| v.into_string().ok()).unwrap_or_else(|| HOME.into())
}
pub fn notes(version: &str) -> String {
    format!("{HOME}/tag/{version}")
}
fn client(redirects: usize) -> Result<reqwest::Client> {
    use reqwest::redirect::Policy;
    Ok(reqwest::Client::builder()
        .user_agent("Kurouter")
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(30))
        .https_only(home() == HOME)
        .redirect(if redirects == 0 { Policy::none() } else { Policy::limited(redirects) })
        .build()?)
}

impl Updates {
    pub fn new(data: &Path) -> Self {
        let file = data.join(UNDONE);
        let state = fs::read_to_string(&file).map_or(State::Idle, State::Failed);
        let _ = fs::remove_file(file);
        Self { state: Mutex::new(state) }
    }
    pub fn state(&self) -> State {
        self.state.lock().unwrap().clone()
    }
    fn set(&self, state: State) {
        *self.state.lock().unwrap() = state;
    }
    /// Moves on unless something is under way already.
    fn begin(&self, next: State) -> bool {
        let mut state = self.state.lock().unwrap();
        let busy = matches!(*state, State::Checking | State::Loading { .. } | State::Restarting(_));
        if !busy {
            *state = next;
        }
        !busy
    }

    pub async fn check(&self) {
        if self.begin(State::Checking) {
            self.set(match latest().await {
                Ok(version) if newer(&version) => State::Found(version),
                Ok(_) => State::Latest,
                Err(error) => State::Failed(format!("没有查到新版：{error}")),
            });
        }
    }

    /// Loads and installs the version found before, then calls `restart`.
    pub fn install(self: &Arc<Self>, restart: impl FnOnce() + Send + 'static) {
        let State::Found(version) = self.state() else { return };
        if !self.begin(State::Loading { version: version.clone(), done: 0, size: 0 }) {
            return;
        }
        let this = self.clone();
        tokio::spawn(async move {
            match this.load(&version).await {
                Ok(ready) => {
                    *READY.lock().unwrap() = Some(ready);
                    this.set(State::Restarting(version));
                    // The page can still say so.
                    tokio::time::sleep(Duration::from_secs(3)).await;
                    restart();
                }
                Err(error) => this.set(State::Failed(format!("没有更新，还是原来的版本。{error:#}"))),
            }
        });
    }

    async fn load(&self, version: &str) -> Result<Ready> {
        let program = std::env::current_exe()?;
        let folder = replaceable(&program)?;
        let name = package(version)?;
        let client = client(5)?;
        let from = format!("{}/download/{version}", home());
        let list = small(&client, &format!("{from}/SHA256SUMS.txt")).await?;
        let sign = small(&client, &format!("{from}/SHA256SUMS.txt.sig")).await?;
        let expected = listed(&list, &sign, &name, SIGNER)?;

        let fresh = folder.join(FRESH);
        clear(&fresh)?;
        fs::create_dir(&fresh).context("程序所在的文件夹不能写入")?;
        let result = async {
            let archive = fresh.join(&name);
            self.fetch(&client, &format!("{from}/{name}"), &archive, version, &expected).await?;
            let (version, fresh) = (version.to_owned(), fresh.clone());
            tokio::task::spawn_blocking(move || {
                let root = unpack(&archive, &fresh, &name)?;
                try_out(&root, &version)?;
                let moved = swap(&root, &folder)?;
                Ok::<_, anyhow::Error>(Ready { program, version, folder, moved })
            })
            .await?
        }
        .await;
        let _ = clear(&fresh);
        result
    }

    async fn fetch(&self, client: &reqwest::Client, url: &str, to: &Path, version: &str, expected: &str) -> Result<()> {
        let mut reply = client.get(url).send().await.and_then(|r| r.error_for_status()).context("下载不了安装包")?;
        let size = reply.content_length().unwrap_or(0);
        let mut file = fs::File::create_new(to)?;
        let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
        let mut done = 0;
        while let Some(part) = reply.chunk().await.context("下载中断")? {
            done += part.len() as u64;
            ensure!(done <= LARGEST, "安装包太大");
            hash.update(&part);
            file.write_all(&part).context("写不进磁盘")?;
            self.set(State::Loading { version: version.into(), done, size });
        }
        file.sync_all()?;
        let actual: String = hash.finish().as_ref().iter().map(|b| format!("{b:02x}")).collect();
        ensure!(actual == expected, "安装包校验没有通过");
        Ok(())
    }
}

async fn latest() -> Result<String> {
    // Answers with a redirect to the page of the newest release.
    let reply = client(0)?.get(format!("{}/latest", home())).timeout(Duration::from_secs(15)).send().await.map_err(|_| anyhow::anyhow!("连不上 GitHub，请检查网络或代理"))?;
    let place = reply.headers().get("location").and_then(|v| v.to_str().ok()).unwrap_or("");
    let version = place.rsplit_once("/tag/").map_or("", |p| p.1);
    ensure!(numbers(version).is_some(), "GitHub 的回答看不懂（{}）", reply.status().as_u16());
    Ok(version.into())
}

async fn small(client: &reqwest::Client, url: &str) -> Result<Vec<u8>> {
    let mut reply = client.get(url).send().await.and_then(|r| r.error_for_status()).context("下载不了校验文件")?;
    let mut bytes = Vec::new();
    while let Some(part) = reply.chunk().await? {
        bytes.extend(part);
        ensure!(bytes.len() <= 64 << 10, "校验文件太大");
    }
    Ok(bytes)
}

/// The hash of a package from the signed list.
fn listed(list: &[u8], sign: &[u8], name: &str, signer: &str) -> Result<String> {
    let sign = STANDARD.decode(sign.trim_ascii()).context("签名格式不对")?;
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, STANDARD.decode(signer)?)
        .verify(list, &sign)
        .map_err(|_| anyhow::anyhow!("签名不对，这不是 Kurouter 发布的安装包"))?;
    let hash = std::str::from_utf8(list)?.lines().find_map(|l| l.split_once("  ").filter(|l| l.1 == name)).context("这个版本没有适合这台电脑的安装包")?.0;
    ensure!(hash.len() == 64, "校验值格式不对");
    Ok(hash.into())
}

fn package(version: &str) -> Result<String> {
    ensure!(cfg!(target_arch = "x86_64") && cfg!(any(windows, target_os = "linux")), "这台电脑没有现成的安装包");
    let system = if cfg!(windows) { "windows-x64.zip" } else { "linux-x64.tar.gz" };
    Ok(format!("Kurouter-{version}-{system}"))
}

/// The folder of the program when it came as a package. Anything else is
/// managed in another way and must not be overwritten.
fn replaceable(program: &Path) -> Result<PathBuf> {
    let folder = program.parent().context("找不到程序所在的文件夹")?;
    let packed = folder.join("README.txt").is_file() && folder.join("licenses/THIRD-PARTY.txt").is_file();
    let named = matches!(program.file_stem().and_then(OsStr::to_str), Some("kurouter" | "kurouter-desktop"));
    ensure!(packed && named && kurouter_core::plugins::PUBLISHED, "这不是从发布页下载的安装包（自己编译或在 Docker 里运行），请用原来的方式更新");
    Ok(folder.into())
}
/// Whether the button can work here.
pub fn supported() -> Result<()> {
    package("v0")?;
    replaceable(&std::env::current_exe()?).map(drop)
}

fn clear(folder: &Path) -> Result<()> {
    match fs::remove_dir_all(folder) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error).with_context(|| format!("清不掉 {}", folder.display())),
        _ => Ok(()),
    }
}

fn unpack(archive: &Path, to: &Path, name: &str) -> Result<PathBuf> {
    if name.ends_with(".zip") {
        zip::ZipArchive::new(fs::File::open(archive)?)?.extract(to).context("安装包解不开")?;
    } else {
        let done = Command::new("tar").arg("-xzf").arg(archive).arg("-C").arg(to).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
        ensure!(done.context("系统里没有 tar")?.success(), "安装包解不开");
    }
    let root = to.join(name.trim_end_matches(".zip").trim_end_matches(".tar.gz"));
    ensure!(root.is_dir(), "安装包的内容不对");
    Ok(root)
}

/// The new program has to run on this system and be what it claims to be.
fn try_out(root: &Path, version: &str) -> Result<()> {
    let output = quiet(&root.join(if cfg!(windows) { "kurouter.exe" } else { "kurouter" })).arg("--version").output().context("新版在这台电脑上运行不了")?;
    let text = String::from_utf8_lossy(&output.stdout);
    let said = text.trim().strip_prefix("Kurouter ").map(|v| format!("v{v}"));
    ensure!(output.status.success() && said.as_deref().and_then(numbers) == numbers(version), "新版在这台电脑上运行不了");
    Ok(())
}
fn quiet(program: &Path) -> Command {
    let mut command = Command::new(program);
    command.stdin(Stdio::null());
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut command, 0x0800_0000); // CREATE_NO_WINDOW
    command
}

fn files(folder: &Path, below: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(folder.join(below))? {
        let entry = entry?;
        let name = below.join(entry.file_name());
        if entry.file_type()?.is_dir() { files(folder, &name, out)? } else { out.push(name) }
    }
    Ok(())
}
fn rename(from: &Path, to: &Path) -> Result<()> {
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent)?;
    }
    // A scanner may hold a new file for a moment.
    let mut tries = 0;
    while let Err(error) = fs::rename(from, to) {
        tries += 1;
        if tries == 10 {
            return Err(error).with_context(|| format!("替换不了 {}", from.display()));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Ok(())
}

/// Exchanges the files one by one. Running programs can be renamed, also on
/// Windows. All or nothing: a failure puts back what was moved.
fn swap(root: &Path, folder: &Path) -> Result<Vec<(PathBuf, bool)>> {
    let previous = folder.join(PREVIOUS);
    clear(&previous)?;
    let mut names = Vec::new();
    files(root, Path::new(""), &mut names)?;
    let mut moved = Vec::new();
    for name in names {
        let had = folder.join(&name).exists();
        let done = if had { rename(&folder.join(&name), &previous.join(&name)) } else { Ok(()) };
        let done = done.and_then(|()| {
            moved.push((name.clone(), had));
            rename(&root.join(&name), &folder.join(&name))
        });
        if let Err(error) = done {
            put_back(folder, &moved);
            return Err(error);
        }
    }
    Ok(moved)
}
fn put_back(folder: &Path, moved: &[(PathBuf, bool)]) {
    // The new files go away first, a running one can only be renamed.
    let aside = folder.join(FRESH).join("undone");
    for (name, had) in moved.iter().rev() {
        if folder.join(name).exists() {
            let _ = rename(&folder.join(name), &aside.join(name));
        }
        if *had && let Err(error) = rename(&folder.join(PREVIOUS).join(name), &folder.join(name)) {
            tracing::error!("The old version is not complete: {error:#}");
        }
    }
    let _ = clear(&folder.join(FRESH));
}

/// The database with its journal.
fn copy_data(from: &Path, to: &Path) -> Result<()> {
    fs::create_dir_all(to)?;
    for name in ["kurouter.db", "kurouter.db-wal", "kurouter.db-shm"] {
        let _ = fs::remove_file(to.join(name));
        if from.join(name).exists() {
            fs::copy(from.join(name), to.join(name)).context("备份不了数据")?;
        }
    }
    Ok(())
}

impl Ready {
    /// Starts the new version with the service of the old one stopped. When it
    /// does not come up, the old files and the old data return and start again.
    pub fn start<T>(self, data: &Path, start: impl Fn() -> Result<T>) -> Result<T> {
        let kept = data.join(BEFORE);
        let result = copy_data(data, &kept).and_then(|()| start());
        let Err(error) = result else { return result };
        put_back(&self.folder, &self.moved);
        copy_data(&kept, data)?;
        let _ = fs::write(data.join(UNDONE), format!("{} 启动不了，已经换回原来的版本。{error:#}", self.version));
        start()
    }

    /// Continues as the new program, with the same arguments.
    pub fn replace(self, data: &Path) -> Result<()> {
        let program = self.program.clone();
        let service = program.with_file_name(if cfg!(windows) { "kurouter.exe" } else { "kurouter" });
        self.start(data, || {
            let done = quiet(&service).arg("check").arg("--data-dir").arg(data).stdout(Stdio::null()).output()?;
            if !done.status.success() {
                bail!("{}", String::from_utf8_lossy(&done.stderr).lines().next().unwrap_or(""));
            }
            Ok(())
        })?;
        let mut command = Command::new(program);
        command.args(std::env::args_os().skip(1));
        #[cfg(unix)]
        return Err(std::os::unix::process::CommandExt::exec(&mut command).into());
        // This one stays as the parent, so the console keeps waiting.
        #[cfg(not(unix))]
        std::process::exit(command.status()?.code().unwrap_or(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::{Ed25519KeyPair, KeyPair};

    #[test]
    fn versions_are_compared_as_numbers() {
        assert!(numbers("v0.10") > numbers("v0.9.4"));
        assert_eq!(numbers("v1"), numbers("v1.0.0"));
        for wrong in ["", "0.2", "v", "v1.2.3.4", "v1.x", "v1.2-beta", "v0.2/../.."] {
            assert_eq!(numbers(wrong), None, "{wrong}");
        }
        assert!(!newer(&current()) && newer("v999.0"));
    }

    #[test]
    fn only_a_signed_list_names_a_package() {
        let key = Ed25519KeyPair::from_seed_unchecked(&[7; 32]).unwrap();
        let signer = STANDARD.encode(key.public_key());
        let list = format!("{}  Kurouter-v0.2-linux-x64.tar.gz\n", "ab".repeat(32));
        let sign = STANDARD.encode(key.sign(list.as_bytes())) + "\n";
        let ask = |list: &str, sign: &str, name: &str, signer: &str| listed(list.as_bytes(), sign.as_bytes(), name, signer);
        assert_eq!(ask(&list, &sign, "Kurouter-v0.2-linux-x64.tar.gz", &signer).unwrap(), "ab".repeat(32));
        assert!(ask(&list, &sign, "Kurouter-v0.3-linux-x64.tar.gz", &signer).is_err());
        assert!(ask(&list.replace("ab", "cd"), &sign, "Kurouter-v0.2-linux-x64.tar.gz", &signer).is_err());
        assert!(ask(&list, &sign, "Kurouter-v0.2-linux-x64.tar.gz", SIGNER).is_err());
        assert!(ask(&list, "", "Kurouter-v0.2-linux-x64.tar.gz", &signer).is_err());
    }

    #[test]
    fn files_and_data_return_when_the_new_version_does_not_start() {
        let base = std::env::temp_dir().join(kurouter_core::config::random_id(8).unwrap());
        let (root, folder, data) = (base.join("new"), base.join("app"), base.join("data"));
        for (path, text) in [(root.join("kurouter"), "new"), (root.join("docs/added.md"), "new"), (folder.join("kurouter"), "old"), (folder.join("mine.txt"), "mine"), (data.join("kurouter.db"), "old data")] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        let read = |path: PathBuf| fs::read_to_string(path).unwrap_or_default();
        let moved = swap(&root, &folder).unwrap();
        assert_eq!((read(folder.join("kurouter")), read(folder.join("docs/added.md")), read(folder.join("mine.txt"))), ("new".into(), "new".into(), "mine".into()));
        assert_eq!(read(folder.join("previous/kurouter")), "old");
        let ready = Ready { program: folder.join("kurouter"), version: "v9".into(), folder: folder.clone(), moved };
        let ran = ready.start(&data, || {
            let found = read(folder.join("kurouter"));
            if found == "new" {
                fs::write(data.join("kurouter.db"), "changed")?;
                fs::write(data.join("kurouter.db-wal"), "left over")?;
                bail!("broken");
            }
            Ok(found)
        });
        assert_eq!(ran.unwrap(), "old");
        assert_eq!((read(data.join("kurouter.db")), data.join("kurouter.db-wal").exists()), ("old data".into(), false));
        assert_eq!((read(folder.join("mine.txt")), folder.join("docs/added.md").exists(), folder.join(FRESH).exists()), ("mine".into(), false, false));
        assert!(matches!(Updates::new(&data).state(), State::Failed(why) if why.contains("v9") && why.contains("broken")));
        assert!(Updates::new(&data).state() == State::Idle);
        fs::remove_dir_all(base).unwrap();
    }
}
