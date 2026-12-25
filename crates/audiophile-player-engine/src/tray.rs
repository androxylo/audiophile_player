// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Windows system-tray host mode (`--tray`, `docs/WINDOWS_INSTALLER_PLAN.md` §3).
//!
//! Pure helpers (tooltip formatting, menu-state derivation, auto-tray detection, startup error
//! advice, autostart command/path parsing, and log rotation) compile and run unit tests on all
//! platforms. The Win32 tray icon, hidden top-level window, popup menu, rotating stdio redirect,
//! `MessageBoxW` error dialog, and `HKCU\...\Run` autostart integration live under
//! `#[cfg(windows)]` using raw `extern "system"` FFI (zero extra dependencies).

use std::path::{Path, PathBuf};

use audiophile_player_control::state::ControlSnapshot;

use crate::exit_codes::{
    CliError, EXIT_CONFIG_ERROR, EXIT_DEVICE_ERROR, EXIT_INSTANCE_STATE, EXIT_USAGE_ERROR,
};

/// Windows `HKCU` Run key storing the optional per-user autostart entry.
pub const AUTOSTART_REG_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
/// Value name under [`AUTOSTART_REG_SUBKEY`].
pub const AUTOSTART_REG_VALUE_NAME: &str = "AudiophilePlayer";
/// Maximum tooltip length supported by `NOTIFYICONDATAW.szTip` (excluding null terminator).
pub const MAX_TRAY_TOOLTIP_UTF16: usize = 127;
/// Rotate `player.log` once it reaches 1 MiB.
pub const LOG_ROTATE_MAX_BYTES: u64 = 1024 * 1024;
/// Total log files retained (`player.log`, `player.log.1`, `player.log.2`).
pub const LOG_MAX_FILES: usize = 3;

/// Menu item state computed directly from a [`ControlSnapshot`] and autostart flag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayMenuState {
    pub tooltip: String,
    pub toggle_label: &'static str,
    pub toggle_resumes: bool,
    pub autostart_checked: bool,
}

/// Format the tray icon tooltip, safely bounded to 127 UTF-16 code units.
pub fn format_tray_tooltip(current_track: Option<&str>) -> String {
    let base = match current_track.map(str::trim).filter(|s| !s.is_empty()) {
        Some(title) => format!("Audiophile Player: {title}"),
        None => "Audiophile Player: idle".to_string(),
    };
    truncate_utf16_with_ellipsis(&base, MAX_TRAY_TOOLTIP_UTF16)
}

fn truncate_utf16_with_ellipsis(text: &str, max_units: usize) -> String {
    let total_units: usize = text.chars().map(char::len_utf16).sum();
    if total_units <= max_units {
        return text.to_string();
    }
    if max_units == 0 {
        return String::new();
    }
    let budget = max_units - 1; // reserve 1 UTF-16 unit for '…' (U+2026)
    let mut out = String::new();
    let mut used = 0usize;
    for ch in text.chars() {
        let len = ch.len_utf16();
        if used + len > budget {
            break;
        }
        out.push(ch);
        used += len;
    }
    out.push('…');
    out
}

/// Derive tray tooltip and menu labels from a [`ControlSnapshot`].
pub fn tray_menu_state_from_snapshot(
    snap: &ControlSnapshot,
    autostart_checked: bool,
) -> TrayMenuState {
    let (toggle_label, toggle_resumes) = if snap.is_playing {
        ("Pause", false)
    } else {
        ("Resume", true)
    };
    TrayMenuState {
        tooltip: format_tray_tooltip(snap.current_track.as_deref()),
        toggle_label,
        toggle_resumes,
        autostart_checked,
    }
}

/// Pure rule deciding whether launching with no CLI arguments should auto-enter tray mode.
///
/// Matches the Windows 11 Build 26300 spike (`docs/WINDOWS_INSTALLER_PLAN.md` Item 1):
/// - `console_procs == 0`: Win 11 24H2+ Explorer/shortcut launch under `consoleAllocationPolicy=detached`.
/// - `console_procs == 1 && !stdio_is_redirected`: Win 10 / Win 11 < 24H2 Explorer launch (caller frees console).
/// - `console_procs >= 2` or redirected stdio (pipes/files): terminal, script, or MCP launch stays in CLI mode.
pub fn should_auto_enable_tray(
    raw_arg_count: usize,
    console_procs: u32,
    stdio_is_redirected: bool,
) -> bool {
    if raw_arg_count != 0 {
        return false;
    }
    console_procs == 0 || (console_procs == 1 && !stdio_is_redirected)
}

/// Build the `HKCU\...\Run` command line for `--tray` autostart.
pub fn autostart_command_for_exe(exe: &Path) -> String {
    format!("\"{}\" --tray", exe.display())
}

/// Parse the executable path from a stored `HKCU\...\Run` command string (e.g. `"C:\...\audiophile-player.exe" --tray`).
pub fn parse_autostart_exe_path(cmd: &str) -> Option<PathBuf> {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return None;
    }
    let path_str = if let Some(rest) = trimmed.strip_prefix('"') {
        let end = rest.find('"')?;
        &rest[..end]
    } else {
        trimmed.split_whitespace().next()?
    };
    if path_str.is_empty() {
        None
    } else {
        Some(PathBuf::from(path_str))
    }
}

/// Actionable single-line advice appended to tray startup error dialogs.
pub fn tray_error_advice(err: &CliError) -> &'static str {
    let lower = err.message.to_ascii_lowercase();
    match err.code {
        EXIT_DEVICE_ERROR => "Plug in and switch on your DAC, then start Audiophile Player again.",
        EXIT_CONFIG_ERROR if lower.contains("music directory") => {
            "Run the installer again to choose a valid music folder."
        }
        EXIT_CONFIG_ERROR => {
            "Run the installer again or check %APPDATA%\\audiophile-player\\config.toml."
        }
        EXIT_INSTANCE_STATE => {
            "Audiophile Player may still be starting or exiting; wait a moment and try again."
        }
        EXIT_USAGE_ERROR => "Check the shortcut arguments and try starting again.",
        _ if lower.contains("port")
            || lower.contains("bind")
            || lower.contains("address in use") =>
        {
            "Another program is using the player's local port. Close it or adjust port in config.toml."
        }
        _ => "Check the log file for details, then try starting Audiophile Player again.",
    }
}

/// Format the full body text shown in `MessageBoxW` when tray startup fails.
pub fn format_tray_error_dialog(err: &CliError, log_path: Option<&Path>) -> String {
    let mut body = format!("{}\n\n{}", err.message, tray_error_advice(err));
    if let Some(path) = log_path {
        body.push_str(&format!("\n\nLog file:\n{}", path.display()));
    }
    body
}

/// Resolve `%LOCALAPPDATA%\audiophile-player\logs\player.log` (or Unix equivalent for tests).
pub fn tray_log_file_path() -> Option<PathBuf> {
    crate::lifecycle::run_state_file_path()
        .and_then(|p| p.parent().map(|d| d.join("logs").join("player.log")))
}

/// Rotate `log_path` when its size is at least `max_bytes`, keeping at most `max_files` total
/// (`player.log`, `player.log.1`, ..., `player.log.<max_files-1>`).
pub fn rotate_log_if_needed(log_path: &Path, max_bytes: u64, max_files: usize) {
    if max_files == 0 {
        return;
    }
    let Ok(meta) = std::fs::metadata(log_path) else {
        return;
    };
    if meta.len() < max_bytes {
        return;
    }
    if max_files == 1 {
        let _ = std::fs::remove_file(log_path);
        return;
    }
    let oldest = rotated_log_path(log_path, max_files - 1);
    let _ = std::fs::remove_file(&oldest);
    for idx in (1..max_files - 1).rev() {
        let src = rotated_log_path(log_path, idx);
        let dst = rotated_log_path(log_path, idx + 1);
        if src.exists() {
            let _ = std::fs::rename(&src, &dst);
        }
    }
    let first = rotated_log_path(log_path, 1);
    let _ = std::fs::rename(log_path, &first);
}

fn rotated_log_path(base: &Path, idx: usize) -> PathBuf {
    let mut name = base.as_os_str().to_os_string();
    name.push(format!(".{idx}"));
    PathBuf::from(name)
}

/// Startup handle sent from the engine worker thread to the main-thread tray loop once the
/// HTTP control server is ready.
pub struct TrayInit {
    pub shared: std::sync::Arc<audiophile_player_control::state::SharedControl>,
    pub url: String,
}

/// Notify handle allowing the engine worker thread to wake the tray message loop on exit.
#[derive(Clone, Default)]
pub struct TrayWindowNotifier {
    #[cfg(windows)]
    hwnd_raw: std::sync::Arc<std::sync::atomic::AtomicIsize>,
}

impl TrayWindowNotifier {
    pub fn new() -> Self {
        Self::default()
    }

    #[cfg(windows)]
    pub(crate) fn set_hwnd(&self, hwnd: *mut std::ffi::c_void) {
        self.hwnd_raw
            .store(hwnd as isize, std::sync::atomic::Ordering::SeqCst);
    }

    #[cfg(windows)]
    pub fn notify_engine_done(&self) {
        let raw = self.hwnd_raw.load(std::sync::atomic::Ordering::SeqCst);
        if raw != 0 {
            unsafe {
                win32::PostMessageW(
                    raw as *mut std::ffi::c_void,
                    win32::WM_APP_ENGINE_DONE,
                    0,
                    0,
                );
            }
        }
    }

    #[cfg(not(windows))]
    pub fn notify_engine_done(&self) {}
}

/// Handle `audiophile-player --tray-autostart on|off`.
pub fn run_tray_autostart_cli(enable: bool) -> Result<(), CliError> {
    set_autostart_enabled(enable)?;
    if enable {
        let exe = std::env::current_exe()
            .map_err(|e| CliError::general(format!("could not determine exe path: {e}")))?;
        println!(
            "Enabled Start with Windows: {}",
            autostart_command_for_exe(&exe)
        );
    } else {
        println!("Disabled Start with Windows.");
    }
    Ok(())
}

/// Read the raw command string from `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\AudiophilePlayer`.
#[cfg(windows)]
pub fn read_autostart_entry() -> Option<String> {
    win32::reg_read_autostart()
}

#[cfg(not(windows))]
pub fn read_autostart_entry() -> Option<String> {
    None
}

/// Enable or disable the per-user Windows autostart entry pointing to the current executable.
#[cfg(windows)]
pub fn set_autostart_enabled(enabled: bool) -> Result<(), CliError> {
    if enabled {
        let exe = std::env::current_exe()
            .map_err(|e| CliError::general(format!("could not determine exe path: {e}")))?;
        let cmd = autostart_command_for_exe(&exe);
        win32::reg_write_autostart(&cmd)
    } else {
        win32::reg_delete_autostart()
    }
}

#[cfg(not(windows))]
pub fn set_autostart_enabled(_enabled: bool) -> Result<(), CliError> {
    Err(CliError::general(
        "--tray-autostart is only supported on Windows",
    ))
}

/// Detect whether launching with zero CLI args should auto-enter tray mode.
#[cfg(windows)]
pub fn should_auto_enable_tray_now(raw_arg_count: usize) -> bool {
    let (console_procs, redirected) = win32::probe_console_launch();
    should_auto_enable_tray(raw_arg_count, console_procs, redirected)
}

#[cfg(not(windows))]
pub fn should_auto_enable_tray_now(_raw_arg_count: usize) -> bool {
    false
}

/// Run the full Windows tray host: detach any orphan console (Win 10 / <24H2), redirect stdout
/// and stderr to rotating `player.log`, spawn the playback engine on a worker thread, open the
/// Web UI once ready, and drive the Win32 notification icon loop on the main thread.
#[cfg(windows)]
pub fn run_tray_host(
    controller: &'static crate::signals::ShutdownController,
    engine_entry: impl FnOnce(
        std::sync::mpsc::SyncSender<TrayInit>,
        TrayWindowNotifier,
    ) -> Result<(), CliError>
    + Send
    + 'static,
) -> Result<(), CliError> {
    win32::detach_orphan_console_if_owned();
    let log_path = tray_log_file_path();
    let _log_guard = log_path.as_deref().and_then(win32::redirect_stdio_to_log);
    if let Some(ref lp) = log_path {
        let _ = win32::append_log_line(
            lp,
            &format!(
                "[tray] starting audiophile-player v{} (PID {})",
                env!("CARGO_PKG_VERSION"),
                std::process::id()
            ),
        );
    }

    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<TrayInit>(1);
    let notifier = TrayWindowNotifier::new();
    let notifier_bg = notifier.clone();
    let engine_handle = std::thread::Builder::new()
        .name("ap-engine-main".to_string())
        .spawn(move || {
            let res = engine_entry(ready_tx, notifier_bg.clone());
            notifier_bg.notify_engine_done();
            res
        })
        .map_err(|e| {
            let err = CliError::general(format!("failed spawning engine thread: {e}"));
            if let Some(ref lp) = log_path {
                let _ = win32::append_log_line(lp, &format!("[tray error] {}", err.message));
            }
            win32::show_error_dialog(&err, log_path.as_deref());
            err
        })?;

    // Wait for engine HTTP server startup (or early exit/error/second-launch handoff).
    let init = match ready_rx.recv() {
        Ok(init) => init,
        Err(_) => {
            let res = match engine_handle.join() {
                Ok(r) => r,
                Err(_) => Err(CliError::general("engine thread panicked during startup")),
            };
            if let Err(ref err) = res {
                if let Some(ref lp) = log_path {
                    let _ = win32::append_log_line(lp, &format!("[tray error] {}", err.message));
                }
                win32::show_error_dialog(err, log_path.as_deref());
            }
            return res;
        }
    };

    // Run Win32 tray icon + hidden window message loop until Quit, stop, or session end.
    let loop_res = win32::run_message_loop(init, controller, notifier, log_path.clone());
    if let Err(ref err) = loop_res {
        if let Some(ref lp) = log_path {
            let _ = win32::append_log_line(lp, &format!("[tray error] {}", err.message));
        }
        controller.trigger(crate::signals::ShutdownSignal::ApiShutdown);
    }

    let engine_res = match engine_handle.join() {
        Ok(r) => r,
        Err(_) => Err(CliError::general("engine thread panicked")),
    };
    if let Err(ref err) = engine_res {
        if let Some(ref lp) = log_path {
            let _ = win32::append_log_line(lp, &format!("[tray error] {}", err.message));
        }
        win32::show_error_dialog(err, log_path.as_deref());
    }
    loop_res.and(engine_res)
}

#[cfg(not(windows))]
pub fn run_tray_host(
    _controller: &'static crate::signals::ShutdownController,
    _engine_entry: impl FnOnce(
        std::sync::mpsc::SyncSender<TrayInit>,
        TrayWindowNotifier,
    ) -> Result<(), CliError>
    + Send
    + 'static,
) -> Result<(), CliError> {
    Err(CliError::general("--tray is only supported on Windows"))
}

#[cfg(windows)]
mod win32 {
    use std::ffi::c_void;
    use std::fs::{self, OpenOptions};
    use std::io::Write;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::IntoRawHandle;
    use std::path::{Path, PathBuf};
    use std::ptr;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use audiophile_player_control::state::{ControlCommand, SharedControl};

    use super::{
        AUTOSTART_REG_SUBKEY, AUTOSTART_REG_VALUE_NAME, LOG_MAX_FILES, LOG_ROTATE_MAX_BYTES,
        TrayInit, TrayWindowNotifier, format_tray_error_dialog, rotate_log_if_needed,
        tray_menu_state_from_snapshot,
    };
    use crate::exit_codes::CliError;
    use crate::signals::{ShutdownController, ShutdownSignal};

    pub const WM_NULL: u32 = 0x0000;
    pub const WM_DESTROY: u32 = 0x0002;
    pub const WM_CLOSE: u32 = 0x0010;
    pub const WM_QUERYENDSESSION: u32 = 0x0011;
    pub const WM_ENDSESSION: u32 = 0x0016;
    pub const WM_TIMER: u32 = 0x0113;
    pub const WM_LBUTTONUP: u32 = 0x0202;
    pub const WM_LBUTTONDBLCLK: u32 = 0x0203;
    pub const WM_RBUTTONUP: u32 = 0x0205;
    pub const WM_CONTEXTMENU: u32 = 0x007B;
    pub const WM_APP: u32 = 0x8000;
    pub const WM_APP_TRAY_CALLBACK: u32 = WM_APP + 1;
    pub const WM_APP_ENGINE_DONE: u32 = WM_APP + 2;

    const WS_POPUP: u32 = 0x8000_0000;
    const NIM_ADD: u32 = 0x0000_0000;
    const NIM_MODIFY: u32 = 0x0000_0001;
    const NIM_DELETE: u32 = 0x0000_0002;
    const NIF_MESSAGE: u32 = 0x0000_0001;
    const NIF_ICON: u32 = 0x0000_0002;
    const NIF_TIP: u32 = 0x0000_0004;
    const TRAY_ICON_ID: u32 = 1;

    const MF_STRING: u32 = 0x0000;
    const MF_GRAYED: u32 = 0x0001;
    const MF_DISABLED: u32 = 0x0002;
    const MF_CHECKED: u32 = 0x0008;
    const MF_UNCHECKED: u32 = 0x0000;
    const MF_SEPARATOR: u32 = 0x0800;
    const MIIM_STRING: u32 = 0x0040;
    const TPM_RIGHTBUTTON: u32 = 0x0002;
    const TPM_RETURNCMD: u32 = 0x0100;
    const TPM_NONOTIFY: u32 = 0x0080;

    const IDM_OPEN: usize = 1001;
    const IDM_TOGGLE_PLAY: usize = 1002;
    const IDM_NEXT: usize = 1003;
    const IDM_AUTOSTART: usize = 1004;
    const IDM_SETTINGS: usize = 1005;
    const IDM_OPEN_LOGS: usize = 1006;
    const IDM_QUIT: usize = 1007;

    const TIMER_TOOLTIP_ID: usize = 1;
    const TIMER_MENU_ID: usize = 2;
    const TOOLTIP_POLL_MS: u32 = 5_000;
    const MENU_POLL_MS: u32 = 1_000;

    const IDI_APPLICATION: *const u16 = 32512 as *const u16;
    const MB_OK: u32 = 0x0000_0000;
    const MB_ICONERROR: u32 = 0x0000_0010;
    const MB_SETFOREGROUND: u32 = 0x0001_0000;
    const GWLP_USERDATA: i32 = -21;

    const STD_INPUT_HANDLE: u32 = (-10i32) as u32;
    const STD_OUTPUT_HANDLE: u32 = (-11i32) as u32;
    const STD_ERROR_HANDLE: u32 = (-12i32) as u32;
    const FILE_TYPE_DISK: u32 = 1;
    const FILE_TYPE_PIPE: u32 = 3;

    const HKEY_CURRENT_USER: isize = -2147483647;
    const KEY_READ: u32 = 0x20019;
    const KEY_SET_VALUE: u32 = 0x0002;
    const REG_SZ: u32 = 1;
    const ERROR_SUCCESS: u32 = 0;
    const ERROR_FILE_NOT_FOUND: u32 = 2;

    #[repr(C)]
    pub(super) struct NOTIFYICONDATAW {
        cb_size: u32,
        h_wnd: *mut c_void,
        u_id: u32,
        u_flags: u32,
        u_callback_message: u32,
        h_icon: *mut c_void,
        sz_tip: [u16; 128],
        dw_state: u32,
        dw_state_mask: u32,
        sz_info: [u16; 256],
        u_timeout_or_version: u32,
        sz_info_title: [u16; 64],
        dw_info_flags: u32,
        guid_item: [u8; 16],
        h_balloon_icon: *mut c_void,
    }

    #[repr(C)]
    pub(super) struct WNDCLASSEXW {
        cb_size: u32,
        style: u32,
        lpfn_wnd_proc: Option<unsafe extern "system" fn(*mut c_void, u32, usize, isize) -> isize>,
        cb_cls_extra: i32,
        cb_wnd_extra: i32,
        h_instance: *mut c_void,
        h_icon: *mut c_void,
        h_cursor: *mut c_void,
        h_br_background: *mut c_void,
        lpsz_menu_name: *const u16,
        lpsz_class_name: *const u16,
        h_icon_sm: *mut c_void,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct POINT {
        x: i32,
        y: i32,
    }

    #[repr(C)]
    struct MSG {
        h_wnd: *mut c_void,
        message: u32,
        w_param: usize,
        l_param: isize,
        time: u32,
        pt: POINT,
    }

    #[repr(C)]
    pub(super) struct MENUITEMINFOW {
        cb_size: u32,
        f_mask: u32,
        f_type: u32,
        f_state: u32,
        w_id: u32,
        h_sub_menu: *mut c_void,
        hbmp_checked: *mut c_void,
        hbmp_unchecked: *mut c_void,
        dw_item_data: usize,
        dw_type_data: *mut u16,
        cch: u32,
        hbmp_item: *mut c_void,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetConsoleProcessList(list: *mut u32, count: u32) -> u32;
        fn FreeConsole() -> i32;
        fn GetStdHandle(which: u32) -> *mut c_void;
        fn SetStdHandle(which: u32, handle: *mut c_void) -> i32;
        fn GetFileType(handle: *mut c_void) -> u32;
        fn GetModuleHandleW(lp_module_name: *const u16) -> *mut c_void;
        fn CloseHandle(h: *mut c_void) -> i32;
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn RegisterClassExW(lpwcx: *const WNDCLASSEXW) -> u16;
        fn CreateWindowExW(
            dw_ex_style: u32,
            lp_class_name: *const u16,
            lp_window_name: *const u16,
            dw_style: u32,
            x: i32,
            y: i32,
            n_width: i32,
            n_height: i32,
            h_wnd_parent: *mut c_void,
            h_menu: *mut c_void,
            h_instance: *mut c_void,
            lp_param: *mut c_void,
        ) -> *mut c_void;
        fn DestroyWindow(h_wnd: *mut c_void) -> i32;
        fn DefWindowProcW(h_wnd: *mut c_void, msg: u32, w_param: usize, l_param: isize) -> isize;
        fn GetMessageW(
            lp_msg: *mut MSG,
            h_wnd: *mut c_void,
            w_msg_filter_min: u32,
            w_msg_filter_max: u32,
        ) -> i32;
        fn TranslateMessage(lp_msg: *const MSG) -> i32;
        fn DispatchMessageW(lp_msg: *const MSG) -> isize;
        pub(super) fn PostMessageW(
            h_wnd: *mut c_void,
            msg: u32,
            w_param: usize,
            l_param: isize,
        ) -> i32;
        fn PostQuitMessage(n_exit_code: i32);
        fn SetWindowLongPtrW(h_wnd: *mut c_void, n_index: i32, dw_new_long: isize) -> isize;
        fn GetWindowLongPtrW(h_wnd: *mut c_void, n_index: i32) -> isize;
        fn RegisterWindowMessageW(lp_string: *const u16) -> u32;
        fn LoadIconW(h_instance: *mut c_void, lp_icon_name: *const u16) -> *mut c_void;
        fn CreatePopupMenu() -> *mut c_void;
        fn DestroyMenu(h_menu: *mut c_void) -> i32;
        fn AppendMenuW(
            h_menu: *mut c_void,
            u_flags: u32,
            u_id_new_item: usize,
            lp_new_item: *const u16,
        ) -> i32;
        fn SetMenuDefaultItem(h_menu: *mut c_void, u_item: u32, f_by_pos: u32) -> i32;
        fn SetMenuItemInfoW(
            h_menu: *mut c_void,
            item: u32,
            f_by_position: i32,
            lpmii: *const MENUITEMINFOW,
        ) -> i32;
        fn TrackPopupMenu(
            h_menu: *mut c_void,
            u_flags: u32,
            x: i32,
            y: i32,
            n_reserved: i32,
            h_wnd: *mut c_void,
            prc_rect: *const c_void,
        ) -> i32;
        fn GetCursorPos(lp_point: *mut POINT) -> i32;
        fn SetForegroundWindow(h_wnd: *mut c_void) -> i32;
        fn SetTimer(
            h_wnd: *mut c_void,
            n_id_event: usize,
            u_elapse: u32,
            lp_timer_func: Option<unsafe extern "system" fn(*mut c_void, u32, usize, u32)>,
        ) -> usize;
        fn KillTimer(h_wnd: *mut c_void, u_id_event: usize) -> i32;
        fn MessageBoxW(
            h_wnd: *mut c_void,
            lp_text: *const u16,
            lp_caption: *const u16,
            u_type: u32,
        ) -> i32;
    }

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn Shell_NotifyIconW(dw_message: u32, lp_data: *const NOTIFYICONDATAW) -> i32;
        fn ShellExecuteW(
            hwnd: *mut c_void,
            lp_operation: *const u16,
            lp_file: *const u16,
            lp_parameters: *const u16,
            lp_directory: *const u16,
            n_show_cmd: i32,
        ) -> isize;
    }

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegCreateKeyExW(
            h_key: isize,
            lp_sub_key: *const u16,
            reserved: u32,
            lp_class: *const u16,
            dw_options: u32,
            sam_desired: u32,
            lp_security_attributes: *const c_void,
            phk_result: *mut isize,
            lpdw_disposition: *mut u32,
        ) -> u32;
        fn RegOpenKeyExW(
            h_key: isize,
            lp_sub_key: *const u16,
            ul_options: u32,
            sam_desired: u32,
            phk_result: *mut isize,
        ) -> u32;
        fn RegSetValueExW(
            h_key: isize,
            lp_value_name: *const u16,
            reserved: u32,
            dw_type: u32,
            lp_data: *const u8,
            cb_data: u32,
        ) -> u32;
        fn RegQueryValueExW(
            h_key: isize,
            lp_value_name: *const u16,
            lp_reserved: *mut u32,
            lp_type: *mut u32,
            lp_data: *mut u8,
            lpcb_data: *mut u32,
        ) -> u32;
        fn RegDeleteValueW(h_key: isize, lp_value_name: *const u16) -> u32;
        fn RegCloseKey(h_key: isize) -> u32;
    }

    fn wide_z(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn wide_path_z(p: &Path) -> Vec<u16> {
        p.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    fn copy_wide_tip(dst: &mut [u16; 128], text: &str) {
        dst.fill(0);
        let mut idx = 0usize;
        for unit in text.encode_utf16() {
            if idx >= 127 {
                break;
            }
            dst[idx] = unit;
            idx += 1;
        }
    }

    pub fn probe_console_launch() -> (u32, bool) {
        unsafe {
            let mut pids = [0u32; 4];
            let count = GetConsoleProcessList(pids.as_mut_ptr(), 4);
            let h_in = GetStdHandle(STD_INPUT_HANDLE);
            let h_out = GetStdHandle(STD_OUTPUT_HANDLE);
            let is_redir = |h: *mut c_void| {
                if h.is_null() {
                    return false;
                }
                let t = GetFileType(h);
                t == FILE_TYPE_PIPE || t == FILE_TYPE_DISK
            };
            (count, is_redir(h_in) || is_redir(h_out))
        }
    }

    pub fn detach_orphan_console_if_owned() {
        let (count, redirected) = probe_console_launch();
        if count == 1 && !redirected {
            unsafe {
                let _ = FreeConsole();
            }
        }
    }

    pub struct StdioLogGuard {
        handle: *mut c_void,
    }

    impl Drop for StdioLogGuard {
        fn drop(&mut self) {
            unsafe {
                if !self.handle.is_null() {
                    CloseHandle(self.handle);
                    self.handle = ptr::null_mut();
                }
            }
        }
    }

    pub fn redirect_stdio_to_log(log_path: &Path) -> Option<StdioLogGuard> {
        if let Some(parent) = log_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        rotate_log_if_needed(log_path, LOG_ROTATE_MAX_BYTES, LOG_MAX_FILES);
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_path)
            .ok()?;
        let raw = file.into_raw_handle();
        unsafe {
            let _ = SetStdHandle(STD_OUTPUT_HANDLE, raw);
            let _ = SetStdHandle(STD_ERROR_HANDLE, raw);
        }
        Some(StdioLogGuard { handle: raw })
    }

    pub fn append_log_line(log_path: &Path, line: &str) -> std::io::Result<()> {
        if let Some(parent) = log_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_path)?;
        writeln!(f, "[{secs}] {line}")
    }

    pub fn show_error_dialog(err: &CliError, log_path: Option<&Path>) {
        let body = wide_z(&format_tray_error_dialog(err, log_path));
        let title = wide_z("Audiophile Player");
        unsafe {
            let _ = MessageBoxW(
                ptr::null_mut(),
                body.as_ptr(),
                title.as_ptr(),
                MB_OK | MB_ICONERROR | MB_SETFOREGROUND,
            );
        }
    }

    pub fn reg_read_autostart() -> Option<String> {
        let subkey = wide_z(AUTOSTART_REG_SUBKEY);
        let value_name = wide_z(AUTOSTART_REG_VALUE_NAME);
        let mut hkey: isize = 0;
        let rc =
            unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_READ, &mut hkey) };
        if rc != ERROR_SUCCESS {
            return None;
        }
        let mut reg_type: u32 = 0;
        let mut size: u32 = 0;
        let rc1 = unsafe {
            RegQueryValueExW(
                hkey,
                value_name.as_ptr(),
                ptr::null_mut(),
                &mut reg_type,
                ptr::null_mut(),
                &mut size,
            )
        };
        if rc1 != ERROR_SUCCESS || reg_type != REG_SZ || size == 0 {
            unsafe {
                let _ = RegCloseKey(hkey);
            }
            return None;
        }
        let mut buf = vec![0u16; (size as usize).div_ceil(2)];
        let rc2 = unsafe {
            RegQueryValueExW(
                hkey,
                value_name.as_ptr(),
                ptr::null_mut(),
                &mut reg_type,
                buf.as_mut_ptr() as *mut u8,
                &mut size,
            )
        };
        unsafe {
            let _ = RegCloseKey(hkey);
        }
        if rc2 != ERROR_SUCCESS {
            return None;
        }
        let len_u16 = (size as usize) / 2;
        buf.truncate(len_u16);
        while buf.last() == Some(&0) {
            buf.pop();
        }
        Some(String::from_utf16_lossy(&buf))
    }

    pub fn reg_write_autostart(cmd: &str) -> Result<(), CliError> {
        let subkey = wide_z(AUTOSTART_REG_SUBKEY);
        let value_name = wide_z(AUTOSTART_REG_VALUE_NAME);
        let data = wide_z(cmd);
        let mut hkey: isize = 0;
        let rc = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                subkey.as_ptr(),
                0,
                ptr::null(),
                0,
                KEY_SET_VALUE,
                ptr::null(),
                &mut hkey,
                ptr::null_mut(),
            )
        };
        if rc != ERROR_SUCCESS {
            return Err(CliError::general(format!(
                "failed opening HKCU Run key (Win32 error {rc})"
            )));
        }
        let rc_set = unsafe {
            RegSetValueExW(
                hkey,
                value_name.as_ptr(),
                0,
                REG_SZ,
                data.as_ptr() as *const u8,
                (data.len() * 2) as u32,
            )
        };
        unsafe {
            let _ = RegCloseKey(hkey);
        }
        if rc_set != ERROR_SUCCESS {
            return Err(CliError::general(format!(
                "failed writing HKCU Run autostart value (Win32 error {rc_set})"
            )));
        }
        Ok(())
    }

    pub fn reg_delete_autostart() -> Result<(), CliError> {
        let subkey = wide_z(AUTOSTART_REG_SUBKEY);
        let value_name = wide_z(AUTOSTART_REG_VALUE_NAME);
        let mut hkey: isize = 0;
        let rc = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                subkey.as_ptr(),
                0,
                KEY_SET_VALUE,
                &mut hkey,
            )
        };
        if rc == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        if rc != ERROR_SUCCESS {
            return Err(CliError::general(format!(
                "failed opening HKCU Run key (Win32 error {rc})"
            )));
        }
        let rc_del = unsafe { RegDeleteValueW(hkey, value_name.as_ptr()) };
        unsafe {
            let _ = RegCloseKey(hkey);
        }
        if rc_del != ERROR_SUCCESS && rc_del != ERROR_FILE_NOT_FOUND {
            return Err(CliError::general(format!(
                "failed deleting HKCU Run autostart value (Win32 error {rc_del})"
            )));
        }
        Ok(())
    }

    fn open_folder_in_explorer(dir: &Path) {
        let op = wide_z("open");
        let target = wide_path_z(dir);
        unsafe {
            let _ = ShellExecuteW(
                ptr::null_mut(),
                op.as_ptr(),
                target.as_ptr(),
                ptr::null(),
                ptr::null(),
                1,
            );
        }
    }

    fn open_ui_in_process(shared: &SharedControl, base_url: &str, log_path: Option<&Path>) {
        match shared.issue_login_nonce() {
            Ok(nonce) => {
                let ui_url = format!("{}/login?nonce={nonce}", base_url.trim_end_matches('/'));
                if let Err(err) = crate::lifecycle::open_url_in_browser(&ui_url) {
                    if let Some(lp) = log_path {
                        let _ = append_log_line(lp, &format!("[tray error] {}", err.message));
                    }
                }
            }
            Err(err) => {
                if let Some(lp) = log_path {
                    let _ = append_log_line(lp, &format!("[tray error] nonce mint failed: {err}"));
                }
            }
        }
    }

    struct TrayContext {
        shared: Arc<SharedControl>,
        url: String,
        controller: &'static ShutdownController,
        log_path: Option<PathBuf>,
        h_icon: *mut c_void,
        taskbar_created_msg: u32,
        active_menu: *mut c_void,
        quit_requested: AtomicBool,
        last_tooltip: String,
    }

    impl TrayContext {
        fn notify_data(&self, hwnd: *mut c_void, flags: u32, tip: &str) -> NOTIFYICONDATAW {
            let mut nid = NOTIFYICONDATAW {
                cb_size: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                h_wnd: hwnd,
                u_id: TRAY_ICON_ID,
                u_flags: flags,
                u_callback_message: WM_APP_TRAY_CALLBACK,
                h_icon: self.h_icon,
                sz_tip: [0; 128],
                dw_state: 0,
                dw_state_mask: 0,
                sz_info: [0; 256],
                u_timeout_or_version: 0,
                sz_info_title: [0; 64],
                dw_info_flags: 0,
                guid_item: [0; 16],
                h_balloon_icon: ptr::null_mut(),
            };
            copy_wide_tip(&mut nid.sz_tip, tip);
            nid
        }

        fn add_icon(&mut self, hwnd: *mut c_void) {
            let snap = self.shared.snapshot();
            let state = tray_menu_state_from_snapshot(&snap, reg_read_autostart().is_some());
            let nid = self.notify_data(hwnd, NIF_MESSAGE | NIF_ICON | NIF_TIP, &state.tooltip);
            self.last_tooltip = state.tooltip;
            unsafe {
                let _ = Shell_NotifyIconW(NIM_ADD, &nid);
            }
        }

        fn update_tooltip(&mut self, hwnd: *mut c_void) {
            let snap = self.shared.snapshot();
            let state = tray_menu_state_from_snapshot(&snap, reg_read_autostart().is_some());
            if state.tooltip != self.last_tooltip {
                let nid = self.notify_data(hwnd, NIF_TIP, &state.tooltip);
                self.last_tooltip = state.tooltip;
                unsafe {
                    let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
                }
            }
            if !self.active_menu.is_null() {
                let mut label = wide_z(state.toggle_label);
                let info = MENUITEMINFOW {
                    cb_size: std::mem::size_of::<MENUITEMINFOW>() as u32,
                    f_mask: MIIM_STRING,
                    f_type: 0,
                    f_state: 0,
                    w_id: IDM_TOGGLE_PLAY as u32,
                    h_sub_menu: ptr::null_mut(),
                    hbmp_checked: ptr::null_mut(),
                    hbmp_unchecked: ptr::null_mut(),
                    dw_item_data: 0,
                    dw_type_data: label.as_mut_ptr(),
                    cch: (label.len().saturating_sub(1)) as u32,
                    hbmp_item: ptr::null_mut(),
                };
                unsafe {
                    let _ = SetMenuItemInfoW(self.active_menu, IDM_TOGGLE_PLAY as u32, 0, &info);
                }
            }
        }

        fn remove_icon(&self, hwnd: *mut c_void) {
            let nid = self.notify_data(hwnd, 0, "");
            unsafe {
                let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
            }
        }

        fn show_context_menu(&mut self, hwnd: *mut c_void) {
            let snap = self.shared.snapshot();
            let autostart_on = reg_read_autostart().is_some();
            let state = tray_menu_state_from_snapshot(&snap, autostart_on);
            self.update_tooltip(hwnd);

            let menu = unsafe { CreatePopupMenu() };
            if menu.is_null() {
                return;
            }
            let l_open = wide_z("Open player");
            let l_toggle = wide_z(state.toggle_label);
            let l_next = wide_z("Next track");
            let l_auto = wide_z("Start with Windows");
            let l_settings = wide_z("Settings… (coming soon)");
            let l_logs = wide_z("Show log folder");
            let l_quit = wide_z("Quit");
            unsafe {
                let _ = AppendMenuW(menu, MF_STRING, IDM_OPEN, l_open.as_ptr());
                let _ = SetMenuDefaultItem(menu, IDM_OPEN as u32, 0);
                let _ = AppendMenuW(menu, MF_STRING, IDM_TOGGLE_PLAY, l_toggle.as_ptr());
                let _ = AppendMenuW(menu, MF_STRING, IDM_NEXT, l_next.as_ptr());
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());
                let auto_flag = MF_STRING
                    | if autostart_on {
                        MF_CHECKED
                    } else {
                        MF_UNCHECKED
                    };
                let _ = AppendMenuW(menu, auto_flag, IDM_AUTOSTART, l_auto.as_ptr());
                let _ = AppendMenuW(
                    menu,
                    MF_STRING | MF_GRAYED | MF_DISABLED,
                    IDM_SETTINGS,
                    l_settings.as_ptr(),
                );
                let _ = AppendMenuW(menu, MF_STRING, IDM_OPEN_LOGS, l_logs.as_ptr());
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());
                let _ = AppendMenuW(menu, MF_STRING, IDM_QUIT, l_quit.as_ptr());
            }

            let mut pt = POINT { x: 0, y: 0 };
            unsafe {
                let _ = GetCursorPos(&mut pt);
                let _ = SetForegroundWindow(hwnd);
                self.active_menu = menu;
                let _ = SetTimer(hwnd, TIMER_MENU_ID, MENU_POLL_MS, None);
            }
            let cmd = unsafe {
                TrackPopupMenu(
                    menu,
                    TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY,
                    pt.x,
                    pt.y,
                    0,
                    hwnd,
                    ptr::null(),
                ) as usize
            };
            unsafe {
                let _ = KillTimer(hwnd, TIMER_MENU_ID);
                self.active_menu = ptr::null_mut();
                let _ = PostMessageW(hwnd, WM_NULL, 0, 0);
                let _ = DestroyMenu(menu);
            }

            match cmd {
                IDM_OPEN => open_ui_in_process(&self.shared, &self.url, self.log_path.as_deref()),
                IDM_TOGGLE_PLAY => {
                    let latest = self.shared.snapshot();
                    let next_cmd = if latest.is_playing {
                        ControlCommand::Pause
                    } else {
                        ControlCommand::Resume
                    };
                    self.shared.submit_command(next_cmd);
                }
                IDM_NEXT => self.shared.submit_command(ControlCommand::Next),
                IDM_AUTOSTART => {
                    let enable = reg_read_autostart().is_none();
                    if let Err(err) = super::set_autostart_enabled(enable) {
                        if let Some(ref lp) = self.log_path {
                            let _ = append_log_line(lp, &format!("[tray error] {}", err.message));
                        }
                        show_error_dialog(&err, self.log_path.as_deref());
                    }
                }
                IDM_OPEN_LOGS => {
                    if let Some(ref lp) = self.log_path {
                        if let Some(dir) = lp.parent() {
                            let _ = fs::create_dir_all(dir);
                            open_folder_in_explorer(dir);
                        }
                    }
                }
                IDM_QUIT => {
                    self.quit_requested.store(true, Ordering::SeqCst);
                    self.controller.trigger(ShutdownSignal::ApiShutdown);
                    unsafe {
                        let _ = DestroyWindow(hwnd);
                    }
                }
                _ => {}
            }
        }
    }

    unsafe extern "system" fn tray_wnd_proc(
        hwnd: *mut c_void,
        msg: u32,
        w_param: usize,
        l_param: isize,
    ) -> isize {
        let ctx_ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut TrayContext };
        if let Some(ctx) = unsafe { ctx_ptr.as_mut() } {
            if msg == ctx.taskbar_created_msg && ctx.taskbar_created_msg != 0 {
                ctx.add_icon(hwnd);
                return 0;
            }
            match msg {
                WM_APP_TRAY_CALLBACK => {
                    let event = (l_param & 0xffff) as u32;
                    match event {
                        WM_LBUTTONUP | WM_LBUTTONDBLCLK => {
                            open_ui_in_process(&ctx.shared, &ctx.url, ctx.log_path.as_deref());
                        }
                        WM_RBUTTONUP | WM_CONTEXTMENU => {
                            ctx.show_context_menu(hwnd);
                        }
                        _ => {}
                    }
                    return 0;
                }
                WM_TIMER if w_param == TIMER_TOOLTIP_ID || w_param == TIMER_MENU_ID => {
                    ctx.update_tooltip(hwnd);
                    return 0;
                }
                WM_APP_ENGINE_DONE | WM_CLOSE => {
                    unsafe {
                        let _ = DestroyWindow(hwnd);
                    }
                    return 0;
                }
                WM_QUERYENDSESSION => {
                    ctx.quit_requested.store(true, Ordering::SeqCst);
                    ctx.controller.trigger(ShutdownSignal::Shutdown);
                    return 1;
                }
                WM_ENDSESSION => {
                    if w_param != 0 {
                        ctx.controller.trigger(ShutdownSignal::Shutdown);
                        let _ = ctx
                            .controller
                            .wait_for_cleanup_complete(Duration::from_secs(4));
                        ctx.remove_icon(hwnd);
                    }
                    return 0;
                }
                WM_DESTROY => {
                    let _ = unsafe { KillTimer(hwnd, TIMER_TOOLTIP_ID) };
                    ctx.remove_icon(hwnd);
                    unsafe {
                        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                        PostQuitMessage(0);
                    }
                    return 0;
                }
                _ => {}
            }
        }
        unsafe { DefWindowProcW(hwnd, msg, w_param, l_param) }
    }

    pub fn run_message_loop(
        init: TrayInit,
        controller: &'static ShutdownController,
        notifier: TrayWindowNotifier,
        log_path: Option<PathBuf>,
    ) -> Result<(), CliError> {
        let h_inst = unsafe { GetModuleHandleW(ptr::null()) };
        let class_name = wide_z("AudiophilePlayerTrayWindow");
        let wc = WNDCLASSEXW {
            cb_size: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: 0,
            lpfn_wnd_proc: Some(tray_wnd_proc),
            cb_cls_extra: 0,
            cb_wnd_extra: 0,
            h_instance: h_inst,
            h_icon: ptr::null_mut(),
            h_cursor: ptr::null_mut(),
            h_br_background: ptr::null_mut(),
            lpsz_menu_name: ptr::null(),
            lpsz_class_name: class_name.as_ptr(),
            h_icon_sm: ptr::null_mut(),
        };
        // Ignore re-registration error if called twice in the same process.
        let _ = unsafe { RegisterClassExW(&wc) };

        let window_title = wide_z("Audiophile Player");
        // Hidden top-level WS_POPUP window (NOT HWND_MESSAGE) so we receive TaskbarCreated
        // and WM_QUERYENDSESSION / WM_ENDSESSION broadcasts from Explorer and Windows.
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                class_name.as_ptr(),
                window_title.as_ptr(),
                WS_POPUP,
                0,
                0,
                0,
                0,
                ptr::null_mut(),
                ptr::null_mut(),
                h_inst,
                ptr::null_mut(),
            )
        };
        if hwnd.is_null() {
            return Err(CliError::general("failed creating hidden tray window"));
        }

        let embedded_icon = unsafe { LoadIconW(h_inst, 1usize as *const u16) };
        let h_icon = if !embedded_icon.is_null() {
            embedded_icon
        } else {
            unsafe { LoadIconW(ptr::null_mut(), IDI_APPLICATION) }
        };
        let taskbar_created_msg =
            unsafe { RegisterWindowMessageW(wide_z("TaskbarCreated").as_ptr()) };

        let mut ctx = Box::new(TrayContext {
            shared: init.shared,
            url: init.url,
            controller,
            log_path,
            h_icon,
            taskbar_created_msg,
            active_menu: ptr::null_mut(),
            quit_requested: AtomicBool::new(false),
            last_tooltip: String::new(),
        });

        unsafe {
            SetWindowLongPtrW(
                hwnd,
                GWLP_USERDATA,
                (&mut *ctx as *mut TrayContext) as isize,
            );
        }
        notifier.set_hwnd(hwnd);
        ctx.add_icon(hwnd);
        unsafe {
            let _ = SetTimer(hwnd, TIMER_TOOLTIP_ID, TOOLTIP_POLL_MS, None);
        }

        // Open the authenticated Web UI on initial tray launch.
        open_ui_in_process(&ctx.shared, &ctx.url, ctx.log_path.as_deref());

        let mut msg = MSG {
            h_wnd: ptr::null_mut(),
            message: 0,
            w_param: 0,
            l_param: 0,
            time: 0,
            pt: POINT { x: 0, y: 0 },
        };
        loop {
            let ret = unsafe { GetMessageW(&mut msg, ptr::null_mut(), 0, 0) };
            if ret <= 0 {
                break;
            }
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }

        notifier.set_hwnd(ptr::null_mut());
        Ok(())
    }

    #[cfg(all(test, target_arch = "x86_64"))]
    mod abi_tests {
        use super::{MENUITEMINFOW, NOTIFYICONDATAW, WNDCLASSEXW};

        #[test]
        fn win32_struct_sizes_match_sdk_x64() {
            assert_eq!(std::mem::size_of::<NOTIFYICONDATAW>(), 976);
            assert_eq!(std::mem::size_of::<WNDCLASSEXW>(), 80);
            assert_eq!(std::mem::size_of::<MENUITEMINFOW>(), 80);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use audiophile_player_control::state::PlayModeLabel;

    fn sample_snapshot(is_playing: bool, track: Option<&str>) -> ControlSnapshot {
        ControlSnapshot {
            is_playing,
            mode: if is_playing {
                PlayModeLabel::Random
            } else {
                PlayModeLabel::Paused
            },
            dac_name: "Test DAC".to_string(),
            output_backend: "WASAPI Exclusive".to_string(),
            active_folder: PathBuf::from(r"C:\Music"),
            current_track: track.map(str::to_string),
            current_format: None,
            current_decision: None,
            current_peak: None,
            peak_source: None,
            position_s: None,
            duration_s: None,
            recent_actions: Vec::new(),
        }
    }

    #[test]
    fn tooltip_formats_idle_and_truncates_utf16_at_127() {
        assert_eq!(format_tray_tooltip(None), "Audiophile Player: idle");
        assert_eq!(format_tray_tooltip(Some("   ")), "Audiophile Player: idle");
        assert_eq!(
            format_tray_tooltip(Some("Kind of Blue")),
            "Audiophile Player: Kind of Blue"
        );
        let long_ascii = "A".repeat(200);
        let tip = format_tray_tooltip(Some(&long_ascii));
        assert_eq!(tip.encode_utf16().count(), MAX_TRAY_TOOLTIP_UTF16);
        assert!(tip.ends_with('…'));

        // Surrogate-pair emoji (2 UTF-16 code units each) must never exceed 127 units.
        let long_emoji = "🎵".repeat(100);
        let tip_u = format_tray_tooltip(Some(&long_emoji));
        assert!(tip_u.encode_utf16().count() <= MAX_TRAY_TOOLTIP_UTF16);
        assert!(tip_u.ends_with('…'));
    }

    #[test]
    fn menu_state_tracks_playback_and_autostart() {
        let playing = tray_menu_state_from_snapshot(&sample_snapshot(true, Some("Track 1")), true);
        assert_eq!(playing.toggle_label, "Pause");
        assert!(!playing.toggle_resumes);
        assert!(playing.autostart_checked);
        assert_eq!(playing.tooltip, "Audiophile Player: Track 1");

        let paused = tray_menu_state_from_snapshot(&sample_snapshot(false, None), false);
        assert_eq!(paused.toggle_label, "Resume");
        assert!(paused.toggle_resumes);
        assert!(!paused.autostart_checked);
        assert_eq!(paused.tooltip, "Audiophile Player: idle");
    }

    #[test]
    fn auto_tray_rule_matches_spike() {
        assert!(should_auto_enable_tray(0, 0, false));
        assert!(should_auto_enable_tray(0, 0, true));
        assert!(should_auto_enable_tray(0, 1, false));
        assert!(!should_auto_enable_tray(0, 1, true));
        assert!(!should_auto_enable_tray(0, 2, false));
        assert!(!should_auto_enable_tray(1, 0, false));
        assert!(!should_auto_enable_tray(1, 1, false));
    }

    #[test]
    fn autostart_command_and_parser_handle_spaces() {
        let p = PathBuf::from(r"C:\Program Files\Audiophile Player\audiophile-player.exe");
        let cmd = autostart_command_for_exe(&p);
        assert_eq!(
            cmd,
            r#""C:\Program Files\Audiophile Player\audiophile-player.exe" --tray"#
        );
        assert_eq!(parse_autostart_exe_path(&cmd), Some(p));
        assert_eq!(
            parse_autostart_exe_path(r"C:\tools\audiophile-player.exe --tray"),
            Some(PathBuf::from(r"C:\tools\audiophile-player.exe"))
        );
        assert_eq!(parse_autostart_exe_path(""), None);
    }

    #[test]
    fn tray_error_advice_covers_common_failures() {
        assert!(tray_error_advice(&CliError::device("no DAC")).contains("DAC"));
        assert!(
            tray_error_advice(&CliError::config("music directory does not exist"))
                .contains("music folder")
        );
        assert!(tray_error_advice(&CliError::general("port 8085 already in use")).contains("port"));
        let dialog = format_tray_error_dialog(
            &CliError::device("no DAC"),
            Some(Path::new(r"C:\Logs\player.log")),
        );
        assert!(dialog.contains("no DAC"));
        assert!(dialog.contains(r"C:\Logs\player.log"));
    }

    #[test]
    fn rotate_log_keeps_three_files() {
        let dir = std::env::temp_dir().join(format!(
            "ap_tray_log_rotate_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::create_dir_all(&dir);
        let log = dir.join("player.log");
        std::fs::write(&log, b"0123456789abcdef").unwrap();
        rotate_log_if_needed(&log, 8, 3);
        assert!(!log.exists());
        assert_eq!(
            std::fs::read(dir.join("player.log.1")).unwrap(),
            b"0123456789abcdef"
        );
        std::fs::write(&log, b"second_generation").unwrap();
        rotate_log_if_needed(&log, 8, 3);
        assert_eq!(
            std::fs::read(dir.join("player.log.1")).unwrap(),
            b"second_generation"
        );
        assert_eq!(
            std::fs::read(dir.join("player.log.2")).unwrap(),
            b"0123456789abcdef"
        );
        std::fs::write(&log, b"third_generation").unwrap();
        rotate_log_if_needed(&log, 8, 3);
        assert!(!dir.join("player.log.3").exists());
        assert_eq!(
            std::fs::read(dir.join("player.log.1")).unwrap(),
            b"third_generation"
        );
        assert_eq!(
            std::fs::read(dir.join("player.log.2")).unwrap(),
            b"second_generation"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
