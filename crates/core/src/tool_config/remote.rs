use super::*;
use crate::wsl::Helper;
use std::io::{BufRead, Write};

/// The home path is interpreted by the selected OS, never by Windows for WSL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolTarget {
    pub distribution: Option<String>,
    pub home: PathBuf,
}

impl ToolTarget {
    pub async fn inspect(&self, store: &std::sync::Arc<Store>) -> Result<ToolOverview> {
        if let Some(distribution) = &self.distribution {
            let mut helper = Helper::start(distribution, "--internal-tools", None).await?;
            helper
                .send(&Request::Inspect {
                    home: self.home.clone(),
                })
                .await?;
            let Reply::Overview(mut overview) = helper.receive::<Reply>().await?.checked()? else {
                bail!("WSL 工具检测返回格式不正确");
            };
            helper.finish().await?;
            let scope = scope(distribution, &overview.home)?;
            let store = store.clone();
            overview.backups =
                tokio::task::spawn_blocking(move || store.tool_backups(&scope)).await??;
            Ok(overview)
        } else {
            let store = store.clone();
            let home = self.home.clone();
            tokio::task::spawn_blocking(move || inspect(&store, &home)).await?
        }
    }

    pub async fn apply(
        &self,
        store: &std::sync::Arc<Store>,
        kind: ToolKind,
        profile: ToolProfile,
    ) -> Result<Option<String>> {
        let Some(distribution) = &self.distribution else {
            let store = store.clone();
            let home = self.home.clone();
            return tokio::task::spawn_blocking(move || apply(&store, &home, kind, &profile))
                .await?;
        };
        let mut helper = Helper::start(distribution, "--internal-tools", None).await?;
        helper
            .send(&Request::Apply {
                home: self.home.clone(),
                kind,
                profile,
            })
            .await?;
        match helper.receive::<Reply>().await?.checked()? {
            Reply::Unchanged => {
                helper.finish().await?;
                Ok(None)
            }
            Reply::Prepared(mut backup) => {
                backup.home = scope(distribution, &backup.home)?;
                let id = backup.id.clone();
                let store_copy = store.clone();
                tokio::task::spawn_blocking(move || store_copy.save_tool_backup(&backup)).await??;
                helper.send(&Request::Commit).await?;
                let Reply::Done = helper.receive::<Reply>().await?.checked()? else {
                    bail!("WSL 配置写入未确认；可在配置备份中恢复");
                };
                helper.finish().await?;
                let store = store.clone();
                let saved_id = id.clone();
                tokio::task::spawn_blocking(move || {
                    store.set_tool_backup_status(&saved_id, "applied")
                })
                .await??;
                Ok(Some(id))
            }
            _ => bail!("WSL 配置切换返回格式不正确"),
        }
    }

    pub async fn restore(&self, store: &std::sync::Arc<Store>, id: &str) -> Result<()> {
        ensure!(
            id.len() == 24 && id.bytes().all(|b| b.is_ascii_hexdigit()),
            "备份编号不正确"
        );
        let Some(distribution) = &self.distribution else {
            let store = store.clone();
            let home = self.home.clone();
            let id = id.to_owned();
            return tokio::task::spawn_blocking(move || restore(&store, &home, &id)).await?;
        };
        let overview = self.inspect(store).await?;
        let expected_scope = scope(distribution, &overview.home)?;
        let store_copy = store.clone();
        let saved_id = id.to_owned();
        let mut backup =
            tokio::task::spawn_blocking(move || store_copy.load_tool_backup(&saved_id)).await??;
        ensure!(
            backup.home == expected_scope,
            "此备份不属于当前 WSL 发行版和用户目录"
        );
        backup.home = overview.home;
        let mut helper = Helper::start(distribution, "--internal-tools", None).await?;
        helper.send(&Request::Restore { backup }).await?;
        let Reply::Done = helper.receive::<Reply>().await?.checked()? else {
            bail!("WSL 配置恢复未确认，请重新检测");
        };
        helper.finish().await?;
        let store = store.clone();
        let id = id.to_owned();
        tokio::task::spawn_blocking(move || store.set_tool_backup_status(&id, "restored")).await?
    }
}

fn scope(distribution: &str, home: &Path) -> Result<PathBuf> {
    crate::wsl::validate_distribution(distribution)?;
    let text = home.to_str().context("WSL 用户目录编码不正确")?;
    ensure!(
        text.starts_with('/') && !text.chars().any(char::is_control),
        "WSL 用户目录不正确"
    );
    Ok(PathBuf::from(format!("wsl://{distribution}{text}")))
}

#[derive(Serialize, Deserialize)]
enum Request {
    Inspect {
        home: PathBuf,
    },
    Apply {
        home: PathBuf,
        kind: ToolKind,
        profile: ToolProfile,
    },
    Commit,
    Restore {
        backup: BackupData,
    },
}

#[derive(Serialize, Deserialize)]
enum Reply {
    Overview(ToolOverview),
    Prepared(BackupData),
    Unchanged,
    Done,
    Error(String),
}

impl Reply {
    fn checked(self) -> Result<Self> {
        match self {
            Self::Error(error) => bail!("{error}"),
            reply => Ok(reply),
        }
    }
}

// Private, inherited stdio only. The Windows controller saves the encrypted backup
// before acknowledging a write. Linux holds its own file lock for the entire edit.
pub fn helper_main() -> Result<()> {
    ensure!(cfg!(target_os = "linux"), "工具助手必须在 WSL Linux 中运行");
    let stdin = std::io::stdin();
    let mut input = stdin.lock();
    let stdout = std::io::stdout();
    let mut output = stdout.lock();
    let result = (|| {
        match read_request(&mut input)? {
            Request::Inspect { home } => {
                let home = effective_home(home);
                write_reply(&mut output, &Reply::Overview(inspect_files(&home)?))?;
            }
            Request::Apply {
                home,
                kind,
                profile,
            } => {
                let result = apply_with(&effective_home(home), kind, &profile, |backup| {
                    write_reply(&mut output, &Reply::Prepared(backup.clone()))?;
                    ensure!(
                        matches!(read_request(&mut input)?, Request::Commit),
                        "未确认备份，未修改配置"
                    );
                    Ok(())
                })?;
                write_reply(
                    &mut output,
                    &if result.is_some() {
                        Reply::Done
                    } else {
                        Reply::Unchanged
                    },
                )?;
            }
            Request::Restore { backup } => {
                let home = files::home(&backup.home)?;
                ensure!(home == backup.home, "备份用户目录发生变化");
                let _lock = files::lock(&home)?;
                files::replace_batch(&backup.files, true)?;
                write_reply(&mut output, &Reply::Done)?;
            }
            Request::Commit => bail!("缺少配置切换请求"),
        }
        Ok(())
    })();
    if let Err(error) = result {
        write_reply(&mut output, &Reply::Error(error.to_string()))?;
    }
    Ok(())
}

fn effective_home(home: PathBuf) -> PathBuf {
    if home.as_os_str().is_empty() {
        home_dir()
    } else {
        home
    }
}

fn read_request(input: &mut impl BufRead) -> Result<Request> {
    let mut line = Vec::new();
    std::io::Read::take(&mut *input, crate::wsl::MAX_CONTROL_BYTES as u64 + 1)
        .read_until(b'\n', &mut line)?;
    ensure!(
        !line.is_empty() && line.len() <= crate::wsl::MAX_CONTROL_BYTES,
        "WSL 配置指令为空或过大"
    );
    serde_json::from_slice(&line).context("WSL 配置指令格式不正确")
}

fn write_reply(output: &mut impl Write, reply: &Reply) -> Result<()> {
    serde_json::to_writer(&mut *output, reply)?;
    output.write_all(b"\n")?;
    output.flush()?;
    Ok(())
}
