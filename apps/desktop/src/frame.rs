//! What the system draws around the page. The pages are light only, so the
//! title bar must not follow a dark system.
#[cfg(windows)]
use crate::theme::{BG_CARD, BORDER_CONTROL, TEXT_HEADING};

/// The icon for systems which take it from the running window.
pub fn icon() -> Option<egui::IconData> {
    if cfg!(windows) {
        return None;
    }
    let image = crate::page::drawing(include_str!("../../../assets/app.svg"), 128, 128)?;
    let rgba = image.pixels.iter().flat_map(|p| p.to_srgba_unmultiplied()).collect();
    Some(egui::IconData { rgba, width: 128, height: 128 })
}

pub fn settle(ctx: &egui::Context, _port: u16) {
    ctx.send_viewport_cmd(egui::ViewportCommand::SetTheme(egui::SystemTheme::Light));
    #[cfg(windows)]
    windows::settle(_port);
}

#[cfg(windows)]
mod windows {
    use super::*;
    use std::ffi::c_void;

    type Handle = *mut c_void;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn EnumThreadWindows(thread: u32, each: extern "system" fn(Handle, isize) -> i32, data: isize) -> i32;
        fn IsWindowVisible(window: Handle) -> i32;
        fn GetDpiForWindow(window: Handle) -> u32;
        fn GetSystemMetricsForDpi(which: i32, dpi: u32) -> i32;
        fn LoadImageW(module: Handle, name: *const u16, kind: u32, x: i32, y: i32, flags: u32) -> Handle;
        fn SendMessageW(window: Handle, message: u32, w: usize, l: isize) -> isize;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentThreadId() -> u32;
        fn GetModuleHandleW(name: *const u16) -> Handle;
    }
    #[link(name = "dwmapi")]
    unsafe extern "system" {
        fn DwmSetWindowAttribute(window: Handle, attribute: u32, value: *const c_void, size: u32) -> i32;
    }

    pub fn settle(port: u16) {
        // SAFETY: Both calls only look at the windows of this thread.
        unsafe { EnumThreadWindows(GetCurrentThreadId(), dress, port as isize) };
    }

    extern "system" fn dress(window: Handle, port: isize) -> i32 {
        const IMMERSIVE_DARK: u32 = 20;
        const BORDER: u32 = 34;
        const CAPTION: u32 = 35;
        const TEXT: u32 = 36;
        let bgr = |c: egui::Color32| u32::from_le_bytes([c.r(), c.g(), c.b(), 0]);
        // SAFETY: The window belongs to this thread and every value is four bytes long.
        unsafe {
            if IsWindowVisible(window) == 0 {
                return 1;
            }
            crate::background::mark(window, port as u16);
            // Windows 10 knows the first one only, it refuses the others.
            for (name, value) in [(IMMERSIVE_DARK, 0), (CAPTION, bgr(BG_CARD)), (TEXT, bgr(TEXT_HEADING)), (BORDER, bgr(BORDER_CONTROL))] {
                DwmSetWindowAttribute(window, name, (&raw const value).cast(), 4);
            }
            let dpi = GetDpiForWindow(window).max(96);
            // Small for the title bar, large for the taskbar.
            for (which, metric) in [(0, 49), (1, 11)] {
                let size = GetSystemMetricsForDpi(metric, dpi);
                let icon = LoadImageW(GetModuleHandleW(std::ptr::null()), 1 as *const u16, 1, size, size, 0);
                if !icon.is_null() {
                    SendMessageW(window, 0x80, which, icon as isize);
                }
            }
        }
        1
    }
}
