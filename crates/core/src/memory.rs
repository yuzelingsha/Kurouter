/// Linux RSS and Windows Private Bytes. This measures this process only.
pub fn process_bytes() -> Option<u64> {
    process_bytes_for(std::process::id())
}

/// Current and high-water resident memory belong to this process only.
#[derive(serde::Serialize)]
pub struct ProcessMemory {
    pub kind: &'static str,
    pub bytes: Option<u64>,
    pub peak_bytes: Option<u64>,
}

#[cfg(target_os = "linux")]
fn linux_bytes(status: &str, field: &str) -> Option<u64> {
    let value = status.lines().find_map(|line| line.strip_prefix(field))?;
    value
        .split_whitespace()
        .next()?
        .parse::<u64>()
        .ok()?
        .checked_mul(1024)
}

pub fn process_memory() -> ProcessMemory {
    #[cfg(target_os = "linux")]
    {
        let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
        ProcessMemory {
            kind: "rss",
            bytes: linux_bytes(&status, "VmRSS:"),
            peak_bytes: linux_bytes(&status, "VmHWM:"),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        ProcessMemory {
            kind: if cfg!(windows) {
                "private_bytes"
            } else {
                "unknown"
            },
            bytes: process_bytes(),
            peak_bytes: None,
        }
    }
}

/// A managed child's Linux RSS / Windows Private Bytes, independently of its parent.
pub fn process_bytes_for(pid: u32) -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let text = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
        linux_bytes(&text, "VmRSS:")
    }
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::{
            ProcessStatus::{
                GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
            },
            Threading::{OpenProcess, PROCESS_QUERY_INFORMATION, PROCESS_VM_READ},
        };
        let process = OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, 0, pid);
        if process.is_null() {
            return None;
        }
        let mut info: PROCESS_MEMORY_COUNTERS_EX = std::mem::zeroed();
        let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
        let result = GetProcessMemoryInfo(
            process,
            &mut info as *mut _ as *mut PROCESS_MEMORY_COUNTERS,
            size,
        );
        CloseHandle(process);
        if result == 0 {
            None
        } else {
            Some(info.PrivateUsage as u64)
        }
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        None
    }
}
