#[cfg(windows)]
use anyhow::Context;
use anyhow::Result;
use tokio::process::{Child, Command};

pub(super) fn prepare(command: &mut Command) {
    #[cfg(windows)]
    {
        command.creation_flags(0x08000000);
    }
    #[cfg(target_os = "linux")]
    {
        let parent = std::process::id();
        // Runs after fork, before exec. Only async-signal-safe libc calls are made.
        unsafe {
            command.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::getppid() as u32 != parent {
                    return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
                }
                Ok(())
            });
        }
    }
}

#[cfg(not(windows))]
pub(super) struct Guard;
#[cfg(not(windows))]
pub(super) fn attach(_child: &Child) -> Result<Guard> {
    Ok(Guard)
}

#[cfg(windows)]
pub(super) struct Guard(isize);
#[cfg(windows)]
impl Drop for Guard {
    fn drop(&mut self) {
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(self.0 as _);
        }
    }
}
#[cfg(windows)]
pub(super) fn attach(child: &Child) -> Result<Guard> {
    use windows_sys::Win32::{
        Foundation::CloseHandle,
        System::{JobObjects::*, Threading::*},
    };
    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        anyhow::ensure!(!job.is_null(), "无法创建隧道进程组");
        let guard = Guard(job as isize);
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        anyhow::ensure!(
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &info as *const _ as _,
                std::mem::size_of_val(&info) as u32
            ) != 0,
            "无法设置隧道进程退出规则"
        );
        let process = OpenProcess(
            PROCESS_SET_QUOTA | PROCESS_TERMINATE,
            false as i32,
            child.id().context("隧道进程已退出")?,
        );
        anyhow::ensure!(!process.is_null(), "无法访问隧道子进程");
        let assigned = AssignProcessToJobObject(job, process);
        CloseHandle(process);
        anyhow::ensure!(assigned != 0, "无法绑定隧道进程组");
        Ok(guard)
    }
}
