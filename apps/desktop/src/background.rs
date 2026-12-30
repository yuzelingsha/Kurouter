//! On Windows the service runs in a process of its own with an icon in the
//! notification area. Windows show its pages and can be closed at any time.
//! Linux has systemd for this.
use anyhow::{Context, Result, bail};
use kurouter_core::Store;
use kurouter_server::Host;
use std::{
    cell::RefCell,
    ffi::{OsStr, OsString, c_void},
    io::{BufRead, BufReader, Write},
    os::windows::{ffi::OsStrExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    ptr::{null, null_mut},
};
use windows_sys::{
    Win32::{
        Foundation::*,
        System::{Console::*, LibraryLoader::GetModuleHandleW, Registry::*, Threading::*},
        UI::{HiDpi::*, Shell::*, WindowsAndMessaging::*},
    },
    core::BOOL, w,
};

/// Enter on the icon. The headers have it as NINF_KEY.
const NIN_KEYSELECT: u32 = NIN_SELECT | 1;
/// Marks a window with the port of the service it shows.
const PORT: *const u16 = w!("Kurouter.Port");
const READY: &str = "ready ";
const FAILED: &str = "failed ";
/// Messages of the icon and the timer of the hidden window.
const ICON: u32 = WM_APP + 1;
const CHECK: usize = 1;
const OPEN: usize = 1;
const LOGIN: usize = 2;
const QUIT: usize = 3;

fn wide(text: impl AsRef<OsStr>) -> Vec<u16> {
    text.as_ref().encode_wide().chain([0]).collect()
}
fn program(directory: &Path) -> Result<Command> {
    let mut command = Command::new(std::env::current_exe()?);
    command.arg("--data-dir").arg(std::path::absolute(directory)?);
    command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    Ok(command)
}

/// Starts the service in the background and returns its management port.
pub fn start(directory: &Path) -> Result<u16> {
    let mut child = program(directory)?
        .arg("--background")
        .stdout(Stdio::piped())
        .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP)
        .spawn()
        .context("后台服务没有启动")?;
    let mut problem = "后台服务启动后马上退出了".to_owned();
    for line in BufReader::new(child.stdout.take().context("no output")?).lines() {
        let line = line?;
        if let Some(port) = line.strip_prefix(READY) {
            return Ok(port.parse()?);
        }
        if let Some(why) = line.strip_prefix(FAILED) {
            problem = why.to_owned();
        }
    }
    // Another one may have been faster.
    match Store::is_managed(directory).then(|| Store::manager_port(directory)).flatten() {
        Some(port) => Ok(port),
        None => bail!(problem),
    }
}

/// Calls `each` for the windows which show the service on this port.
fn windows(port: u16, mut each: impl FnMut(HWND)) {
    struct Search<'a> {
        port: u16,
        each: &'a mut dyn FnMut(HWND),
    }
    unsafe extern "system" fn look(window: HWND, search: LPARAM) -> BOOL {
        // SAFETY: EnumWindows hands back the pointer from below, which outlives the call.
        unsafe {
            let search = &mut *(search as *mut Search);
            if GetPropW(window, PORT) as usize == usize::from(search.port) {
                (search.each)(window);
            }
        }
        1
    }
    let mut search = Search { port, each: &mut each };
    // SAFETY: `look` uses the pointer only during this call.
    unsafe { EnumWindows(Some(look), &raw mut search as LPARAM) };
}

/// Marks a window of this process, see [`show`].
pub fn mark(window: *mut c_void, port: u16) {
    // SAFETY: The window belongs to the calling thread.
    unsafe { SetPropW(window, PORT, usize::from(port) as HANDLE) };
}

/// Brings an open window to the front.
pub fn show(port: u16) -> bool {
    let mut found = false;
    windows(port, |window| {
        if !found {
            found = true;
            // SAFETY: Both accept windows of other processes, also closed ones.
            unsafe {
                if IsIconic(window) != 0 {
                    ShowWindow(window, SW_RESTORE);
                }
                SetForegroundWindow(window);
            }
        }
    });
    found
}

/// Tells the process which started this one. Nobody reads the output later, a
/// closed pipe must not stop the service.
fn tell(word: &str, text: impl std::fmt::Display) {
    let mut out = std::io::stdout();
    let _ = writeln!(out, "{word}{text}").and_then(|()| out.flush());
    // SAFETY: Without a handle the standard library drops the output. The old
    // handle is this process's own end of the pipe and nothing else uses it.
    unsafe {
        let old = GetStdHandle(STD_OUTPUT_HANDLE);
        SetStdHandle(STD_OUTPUT_HANDLE, null_mut());
        if !old.is_null() && old != INVALID_HANDLE_VALUE {
            CloseHandle(old);
        }
    }
}

struct Tray {
    directory: PathBuf,
    host: Option<Host>,
    port: u16,
    icon: HICON,
    shown: bool,
    /// A window was open when the icon went away.
    watched: bool,
    /// The message by which a new taskbar asks for the icons again.
    renewed: u32,
}
thread_local! {
    static TRAY: RefCell<Option<Tray>> = const { RefCell::new(None) };
}

/// Runs the service until the user quits it from the icon.
pub fn run(directory: PathBuf) -> Result<()> {
    let host = match Host::start(directory.clone()) {
        Ok(host) => host,
        Err(error) => {
            tell(FAILED, format!("{error:#}").replace('\n', " "));
            return Err(error);
        }
    };
    let port = host.port;
    tell(READY, port);
    // SAFETY: Plain window calls with static strings, on the thread which owns the window.
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let module = GetModuleHandleW(null());
        let size = GetSystemMetricsForDpi(SM_CXSMICON, GetDpiForSystem());
        let icon = LoadImageW(module, 1 as *const u16, IMAGE_ICON, size, size, 0);
        let tray = Tray { directory, host: Some(host), port, icon, shown: false, watched: false, renewed: RegisterWindowMessageW(w!("TaskbarCreated")) };
        TRAY.set(Some(tray));
        let class = WNDCLASSW { lpfnWndProc: Some(hear), hInstance: module, lpszClassName: w!("Kurouter.Tray"), ..std::mem::zeroed() };
        RegisterClassW(&class);
        // A top-level window which never shows. Message-only windows do not
        // hear about a new taskbar or the end of the session.
        let window = CreateWindowExW(0, class.lpszClassName, w!("Kurouter"), 0, 0, 0, 0, 0, null_mut(), null_mut(), module, null());
        if window.is_null() {
            stop();
            bail!("无法建立托盘图标");
        }
        place(window);
        SetTimer(window, CHECK, 1000, None);
        let mut message = std::mem::zeroed();
        while GetMessageW(&mut message, null_mut(), 0, 0) > 0 {
            TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
    stop();
    let tray = TRAY.take();
    if let (Some(ready), Some(tray)) = (kurouter_server::update::ready(), tray) {
        // The new files lie where this program was started from.
        ready.start(&tray.directory, || start(&tray.directory))?;
        if tray.watched {
            program(&tray.directory)?.spawn()?;
        }
    }
    Ok(())
}

fn stop() {
    // Taken out first, stopping can take seconds and messages still arrive.
    let host = TRAY.with_borrow_mut(|tray| tray.as_mut().and_then(|t| t.host.take()));
    if let Some(Err(error)) = host.map(Host::stop) {
        tracing::warn!("The service did not stop cleanly: {error:#}");
    }
}

fn data(window: HWND) -> NOTIFYICONDATAW {
    // SAFETY: Zero is valid for every field.
    let mut data: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    data.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
    data.hWnd = window;
    data.uID = 1;
    data
}
fn copy(to: &mut [u16], text: &str) {
    let last = to.len() - 1;
    for (to, unit) in to[..last].iter_mut().zip(text.encode_utf16()) {
        *to = unit;
    }
}

/// Puts the icon there. Right after signing in the taskbar may not exist yet,
/// the timer tries again.
fn place(window: HWND) {
    TRAY.with_borrow_mut(|tray| {
        let Some(tray) = tray else { return };
        let mut data = data(window);
        data.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP | NIF_SHOWTIP;
        data.uCallbackMessage = ICON;
        data.hIcon = tray.icon;
        copy(&mut data.szTip, "Kurouter 正在运行");
        // SAFETY: `data` is complete and lives through the calls.
        unsafe {
            tray.shown = Shell_NotifyIconW(NIM_ADD, &data) != 0;
            data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
            Shell_NotifyIconW(NIM_SETVERSION, &data);
        }
        // Said once. Closing the window used to stop everything.
        let noted = tray.directory.join("tray.noted");
        if tray.shown && !noted.exists() {
            data.uFlags = NIF_INFO;
            data.dwInfoFlags = NIIF_USER;
            copy(&mut data.szInfoTitle, "Kurouter 在后台运行");
            copy(&mut data.szInfo, "关掉窗口后网关继续工作。要停下来，右键点这个图标，选「退出」。");
            // SAFETY: As above.
            unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) };
            let _ = std::fs::write(noted, []);
        }
    });
}

unsafe extern "system" fn hear(window: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // SAFETY: Called by the system on the thread of the window with the
    // arguments belonging to each message.
    unsafe {
        match message {
            ICON => match l as u32 & 0xffff {
                NIN_SELECT | NIN_KEYSELECT => open(),
                WM_CONTEXTMENU => menu(window, w as i16 as i32, (w >> 16) as i16 as i32),
                _ => {}
            },
            WM_COMMAND => match w & 0xffff {
                OPEN => open(),
                LOGIN => {
                    if let Some(command) = own_command() {
                        set_login((login().as_ref() != Some(&command)).then_some(command));
                    }
                }
                QUIT => {
                    DestroyWindow(window);
                }
                _ => {}
            },
            WM_TIMER => {
                let (shown, ended) = TRAY.with_borrow(|t| t.as_ref().map_or((true, true), |t| (t.shown, t.host.as_ref().is_none_or(Host::ended))));
                if ended {
                    DestroyWindow(window);
                } else if !shown {
                    place(window);
                }
            }
            // The process ends when this returns.
            WM_ENDSESSION if w != 0 => stop(),
            WM_DESTROY => {
                Shell_NotifyIconW(NIM_DELETE, &data(window));
                if let Some(port) = TRAY.with_borrow(|t| t.as_ref().map(|t| t.port)) {
                    let mut watched = false;
                    windows(port, |window| {
                        watched = true;
                        PostMessageW(window, WM_CLOSE, 0, 0);
                    });
                    TRAY.with_borrow_mut(|t| t.as_mut().map(|t| t.watched = watched));
                }
                PostQuitMessage(0);
            }
            _ => {
                if TRAY.with_borrow(|t| t.as_ref().is_some_and(|t| message == t.renewed)) {
                    place(window);
                }
                return DefWindowProcW(window, message, w, l);
            }
        }
    }
    0
}

fn open() {
    let Some((directory, port)) = TRAY.with_borrow(|t| t.as_ref().map(|t| (t.directory.clone(), t.port))) else { return };
    if show(port) {
        return;
    }
    if let Err(error) = program(&directory).and_then(|mut p| Ok(p.spawn()?)) {
        tracing::warn!("The window did not open: {error:#}");
        return;
    }
    // SAFETY: Lets the new window come to the front, the click belongs to this process.
    unsafe { AllowSetForegroundWindow(ASFW_ANY) };
}

unsafe fn menu(window: HWND, x: i32, y: i32) {
    // SAFETY: The menu is local and the window belongs to this thread.
    unsafe {
        let menu = CreatePopupMenu();
        AppendMenuW(menu, MF_STRING, OPEN, w!("打开"));
        let on = own_command().is_some_and(|c| login() == Some(c));
        AppendMenuW(menu, if on { MF_CHECKED } else { MF_STRING }, LOGIN, w!("开机启动"));
        AppendMenuW(menu, MF_SEPARATOR, 0, null());
        AppendMenuW(menu, MF_STRING, QUIT, w!("退出"));
        SetMenuDefaultItem(menu, OPEN as u32, 0);
        // Otherwise the menu stays when the user clicks somewhere else.
        SetForegroundWindow(window);
        TrackPopupMenuEx(menu, TPM_RIGHTBUTTON | TPM_BOTTOMALIGN, x, y, window, null());
        PostMessageW(window, WM_NULL, 0, 0);
        DestroyMenu(menu);
    }
}

const RUN: *const u16 = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const NAME: *const u16 = w!("Kurouter");

/// What Windows runs after signing in.
fn own_command() -> Option<Vec<u16>> {
    let directory = TRAY.with_borrow(|t| t.as_ref().map(|t| t.directory.clone()))?;
    let mut line = OsString::from("\"");
    line.push(std::env::current_exe().ok()?);
    line.push("\" --background --data-dir \"");
    // Without a separator at the end, it would escape the quote.
    line.push(std::path::absolute(directory).ok()?.components().collect::<PathBuf>());
    line.push("\"");
    Some(wide(line))
}
fn login() -> Option<Vec<u16>> {
    let mut value = vec![0u16; 2048];
    let mut size = (value.len() * 2) as u32;
    // SAFETY: `size` is the length of the buffer in bytes, the result ends with a zero.
    let state = unsafe { RegGetValueW(HKEY_CURRENT_USER, RUN, NAME, RRF_RT_REG_SZ, null_mut(), value.as_mut_ptr().cast(), &mut size) };
    value.truncate(size as usize / 2);
    (state == ERROR_SUCCESS).then_some(value)
}
fn set_login(command: Option<Vec<u16>>) {
    // SAFETY: The value ends with a zero and its length is given in bytes.
    let state = unsafe {
        match command {
            Some(line) => RegSetKeyValueW(HKEY_CURRENT_USER, RUN, NAME, REG_SZ, line.as_ptr().cast(), (line.len() * 2) as u32),
            None => RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN, NAME),
        }
    };
    if state != ERROR_SUCCESS {
        tracing::warn!("The start after signing in was not changed: {state}");
    }
}
