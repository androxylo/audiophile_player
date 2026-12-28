// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Windows system-tray host mode (`--tray`, `docs/design/WINDOWS_INSTALLER_PLAN.md` §3).
//!
//! Pure helpers (tooltip formatting, menu-state derivation, auto-tray detection, startup error
//! advice, autostart command/path parsing, and log rotation) compile and run unit tests on all
//! platforms. The Win32 tray icon, hidden top-level window, popup menu, rotating stdio redirect,
//! `MessageBoxW` error dialog, and `HKCU\...\Run` autostart integration live under
//! `#[cfg(windows)]` using raw `extern "system"` FFI (zero extra dependencies).

use std::path::{Path, PathBuf};

use audiophile_player_control::state::{ControlSnapshot, EngineStatusInfo};

use crate::exit_codes::{
    CliError, EXIT_CONFIG_ERROR, EXIT_DEVICE_ERROR, EXIT_INSTANCE_STATE, EXIT_USAGE_ERROR,
};

/// Windows `HKCU` Run key storing the optional per-user autostart entry.
pub const AUTOSTART_REG_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
/// Value name under [`AUTOSTART_REG_SUBKEY`].
pub const AUTOSTART_REG_VALUE_NAME: &str = "AudiophilePlayer";
/// Environment variable set by detached/programmatic spawns (`restart`, MCP `player_start`)
/// so a zero-arg detached child stays in CLI mode instead of auto-entering tray mode.
pub const NO_AUTO_TRAY_ENV: &str = "AP_NO_AUTO_TRAY";
/// Maximum tooltip length supported by `NOTIFYICONDATAW.szTip` (excluding null terminator).
pub const MAX_TRAY_TOOLTIP_UTF16: usize = 127;
/// Rotate `player.log` once it reaches 1 MiB.
pub const LOG_ROTATE_MAX_BYTES: u64 = 1024 * 1024;
/// Total log files retained (`player.log`, `player.log.1`, `player.log.2`).
pub const LOG_MAX_FILES: usize = 3;

/// One-shot tray balloon notification descriptor keyed per state transition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayBalloon {
    pub key: String,
    pub title: String,
    pub body: String,
}

/// Menu item state computed directly from a [`ControlSnapshot`], optional [`EngineStatusInfo`],
/// and autostart flag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayMenuState {
    pub tooltip: String,
    pub toggle_label: &'static str,
    pub toggle_resumes: bool,
    pub autostart_checked: bool,
    pub settings_label: &'static str,
    pub settings_enabled: bool,
    pub is_waiting: bool,
    pub balloon: Option<TrayBalloon>,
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

/// Derive tray tooltip, icon state, balloon, and menu labels from a [`ControlSnapshot`] and
/// optional [`EngineStatusInfo`].
pub fn tray_menu_state_from_control(
    snap: &ControlSnapshot,
    engine: Option<&EngineStatusInfo>,
    autostart_checked: bool,
) -> TrayMenuState {
    let (toggle_label, toggle_resumes) = if snap.is_playing {
        ("Pause", false)
    } else {
        ("Resume", true)
    };
    let (tooltip, is_waiting, balloon) = match engine.map(|e| (e.state.as_str(), e)) {
        Some(("waiting_for_dac", e)) => {
            let body = e
                .detail
                .clone()
                .filter(|d| !d.trim().is_empty())
                .unwrap_or_else(|| {
                    "Switch on or plug in your DAC. Playback starts automatically when it appears."
                        .to_string()
                });
            (
                truncate_utf16_with_ellipsis(
                    "Audiophile Player: Waiting for your DAC…",
                    MAX_TRAY_TOOLTIP_UTF16,
                ),
                true,
                Some(TrayBalloon {
                    key: format!("waiting_for_dac:{}", e.since_unix_s),
                    title: "Waiting for your DAC…".to_string(),
                    body,
                }),
            )
        }
        Some(("dac_lost", e)) => (
            truncate_utf16_with_ellipsis(
                "Audiophile Player: Waiting for your DAC…",
                MAX_TRAY_TOOLTIP_UTF16,
            ),
            true,
            Some(TrayBalloon {
                key: format!("dac_lost:{}", e.since_unix_s),
                title: "Your DAC was disconnected".to_string(),
                body: "Plug your DAC back in and playback will carry on automatically.".to_string(),
            }),
        ),
        Some(("music_folder_missing", e)) => (
            truncate_utf16_with_ellipsis(
                "Audiophile Player: Music folder not found",
                MAX_TRAY_TOOLTIP_UTF16,
            ),
            true,
            Some(TrayBalloon {
                key: format!("music_folder_missing:{}", e.since_unix_s),
                title: "Music folder not found".to_string(),
                body: "Connect the drive or open Settings to choose another music folder."
                    .to_string(),
            }),
        ),
        Some(("error", e)) => (
            truncate_utf16_with_ellipsis(
                "Audiophile Player: Needs attention",
                MAX_TRAY_TOOLTIP_UTF16,
            ),
            true,
            Some(TrayBalloon {
                key: format!("error:{}", e.since_unix_s),
                title: "Audiophile Player needs attention".to_string(),
                body: e
                    .detail
                    .clone()
                    .filter(|d| !d.trim().is_empty())
                    .unwrap_or_else(|| {
                        "Open the player window or check the log folder for details.".to_string()
                    }),
            }),
        ),
        _ => (
            format_tray_tooltip(snap.current_track.as_deref()),
            false,
            None,
        ),
    };
    TrayMenuState {
        tooltip,
        toggle_label,
        toggle_resumes,
        autostart_checked,
        settings_label: "Settings…",
        settings_enabled: true,
        is_waiting,
        balloon,
    }
}

/// Derive tray tooltip and menu labels from a [`ControlSnapshot`].
pub fn tray_menu_state_from_snapshot(
    snap: &ControlSnapshot,
    autostart_checked: bool,
) -> TrayMenuState {
    tray_menu_state_from_control(snap, None, autostart_checked)
}

/// Ensure `--tray` is preserved in `run.json`'s `startup_argv` whenever tray mode was enabled
/// (explicitly or via zero-arg auto-tray) so `restart` with `AP_NO_AUTO_TRAY=1` keeps the tray
/// host alive (`ap-3` B9).
pub fn effective_startup_argv(raw_argv: &[String], is_tray_launch: bool) -> Vec<String> {
    let mut argv = raw_argv.to_vec();
    if is_tray_launch && !argv.iter().any(|a| a == "--tray") {
        argv.push("--tray".to_string());
    }
    argv
}

/// Pure rule deciding whether launching with no CLI arguments should auto-enter tray mode.
///
/// Matches the Windows 11 Build 26300 spike (`docs/design/WINDOWS_INSTALLER_PLAN.md` Item 1):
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

/// True when `AP_NO_AUTO_TRAY` explicitly suppresses zero-arg auto-tray detection.
pub fn env_disables_auto_tray(val: Option<&str>) -> bool {
    val.map(str::trim)
        .filter(|s| !s.is_empty())
        .is_some_and(|s| !s.eq_ignore_ascii_case("0") && !s.eq_ignore_ascii_case("false"))
}

/// Full pure auto-tray rule including the [`NO_AUTO_TRAY_ENV`] opt-out used by detached spawns.
pub fn should_auto_enable_tray_with_env(
    raw_arg_count: usize,
    console_procs: u32,
    stdio_is_redirected: bool,
    no_auto_tray_env: Option<&str>,
) -> bool {
    if env_disables_auto_tray(no_auto_tray_env) {
        return false;
    }
    should_auto_enable_tray(raw_arg_count, console_procs, stdio_is_redirected)
}

/// Pure debounce rule preventing a double-click on the tray icon (UP -> DBLCLK -> UP) from
/// opening multiple browser tabs.
pub fn should_debounce_tray_open(
    last_open: Option<std::time::Instant>,
    now: std::time::Instant,
    window: std::time::Duration,
) -> bool {
    last_open.is_some_and(|prev| now.saturating_duration_since(prev) < window)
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
    pub on_drive_arrival: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
}

/// Notify handle allowing the engine worker thread to wake the tray message loop on exit
/// and letting `WM_ENDSESSION` wait on real engine teardown completion.
#[derive(Clone, Default)]
pub struct TrayWindowNotifier {
    #[cfg(windows)]
    hwnd_raw: std::sync::Arc<std::sync::atomic::AtomicIsize>,
    engine_done: std::sync::Arc<std::sync::atomic::AtomicBool>,
    engine_done_signal: std::sync::Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
}

impl TrayWindowNotifier {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_engine_done(&self) -> bool {
        self.engine_done.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Wait up to `timeout` for the engine worker thread to exit and run `notify_engine_done`.
    pub fn wait_for_engine_done(&self, timeout: std::time::Duration) -> bool {
        let (lock, cv) = &*self.engine_done_signal;
        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if *guard {
            return true;
        }
        let (guard, _) = cv
            .wait_timeout_while(guard, timeout, |done| !*done)
            .unwrap_or_else(|e| e.into_inner());
        *guard
    }

    #[cfg(windows)]
    pub(crate) fn set_hwnd(&self, hwnd: *mut std::ffi::c_void) {
        self.hwnd_raw
            .store(hwnd as isize, std::sync::atomic::Ordering::SeqCst);
        // Close the race where the engine thread exited after sending TrayInit but before the
        // main thread finished CreateWindowExW and published the HWND.
        if !hwnd.is_null() && self.is_engine_done() {
            unsafe {
                win32::PostMessageW(hwnd, win32::WM_APP_ENGINE_DONE, 0, 0);
            }
        }
    }

    pub fn notify_engine_done(&self) {
        self.engine_done
            .store(true, std::sync::atomic::Ordering::SeqCst);
        {
            let (lock, cv) = &*self.engine_done_signal;
            let mut done = lock.lock().unwrap_or_else(|e| e.into_inner());
            *done = true;
            cv.notify_all();
        }
        #[cfg(windows)]
        {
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
    }
}

/// Drop guard guaranteeing `notify_engine_done()` runs even if the engine thread unwinds.
struct EngineDoneGuard(TrayWindowNotifier);

impl Drop for EngineDoneGuard {
    fn drop(&mut self) {
        self.0.notify_engine_done();
    }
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
    if crate::update::detect_install_kind() == crate::update::InstallKind::Msix {
        return None;
    }
    win32::reg_read_autostart()
}

#[cfg(not(windows))]
pub fn read_autostart_entry() -> Option<String> {
    None
}

/// Query whether the per-user Windows autostart entry (`HKCU\...\Run\AudiophilePlayer`) is set.
#[cfg(windows)]
pub fn is_autostart_enabled() -> bool {
    read_autostart_entry().is_some()
}

#[cfg(not(windows))]
pub fn is_autostart_enabled() -> bool {
    false
}

/// Enable or disable the per-user Windows autostart entry pointing to the current executable.
#[cfg(windows)]
pub fn set_autostart_enabled(enabled: bool) -> Result<(), CliError> {
    if crate::update::detect_install_kind() == crate::update::InstallKind::Msix {
        return Err(CliError::general(
            "In the Microsoft Store build, manage Start with Windows in Windows Settings -> Apps -> Startup (Audiophile Player).",
        ));
    }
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
    let no_auto = std::env::var(NO_AUTO_TRAY_ENV).ok();
    let (console_procs, redirected) = win32::probe_console_launch();
    should_auto_enable_tray_with_env(raw_arg_count, console_procs, redirected, no_auto.as_deref())
}

#[cfg(not(windows))]
pub fn should_auto_enable_tray_now(_raw_arg_count: usize) -> bool {
    false
}

/// Run the full Windows tray host: detach any orphan console (Win 10 / <24H2), redirect stdout
/// and stderr to `player.log` (rotating only after single-instance ownership is confirmed),
/// spawn the playback engine on a worker thread, open the Web UI once ready, and drive the Win32
/// notification icon loop on the main thread.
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
    // Append without rotating before SingleInstanceGuard is acquired so a second tray launch
    // (which only opens the running Web UI and exits) never renames the live instance's log.
    let log_manager = log_path
        .as_deref()
        .and_then(win32::StdioLogManager::open_append)
        .map(|m| std::sync::Arc::new(std::sync::Mutex::new(m)));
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
            let _done_guard = EngineDoneGuard(notifier_bg.clone());
            engine_entry(ready_tx, notifier_bg)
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

    // SingleInstanceGuard is now held by the engine thread; safe to rotate if player.log >= 1 MiB.
    if let Some(ref mgr) = log_manager
        && let Ok(mut guard) = mgr.lock()
    {
        guard.rotate_if_needed();
    }

    // Run Win32 tray icon + hidden window message loop until Quit, stop, or session end.
    let loop_res = win32::run_message_loop(
        init,
        controller,
        notifier.clone(),
        log_path.clone(),
        log_manager.clone(),
    );
    if let Err(ref err) = loop_res {
        if let Some(ref lp) = log_path {
            let _ = win32::append_log_line(lp, &format!("[tray error] {}", err.message));
        }
        controller.trigger(crate::signals::ShutdownSignal::ApiShutdown);
    } else if !notifier.is_engine_done() {
        // Defense-in-depth: if the message loop exited for any reason while the engine is still
        // alive, trigger graceful shutdown so we never leave a headless process holding the DAC.
        controller.trigger(crate::signals::ShutdownSignal::ApiShutdown);
    }

    let engine_res = match engine_handle.join() {
        Ok(r) => r,
        Err(_) => Err(CliError::general("engine thread panicked")),
    };
    // Drop log_manager only after engine_handle.join() so retired stdio handles are never closed
    // while the engine thread might still be writing.
    drop(log_manager);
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
    use std::cell::{Cell, RefCell};
    use std::ffi::c_void;
    use std::fs::{self, OpenOptions};
    use std::io::Write;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::IntoRawHandle;
    use std::path::{Path, PathBuf};
    use std::ptr;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use audiophile_player_control::state::{ControlCommand, SharedControl};

    use super::{
        AUTOSTART_REG_SUBKEY, AUTOSTART_REG_VALUE_NAME, LOG_MAX_FILES, LOG_ROTATE_MAX_BYTES,
        TrayInit, TrayWindowNotifier, format_tray_error_dialog, rotate_log_if_needed,
        should_debounce_tray_open, tray_menu_state_from_control,
    };
    use crate::exit_codes::CliError;
    use crate::signals::{ShutdownController, ShutdownSignal};

    pub const WM_NULL: u32 = 0x0000;
    pub const WM_DESTROY: u32 = 0x0002;
    pub const WM_CLOSE: u32 = 0x0010;
    pub const WM_QUERYENDSESSION: u32 = 0x0011;
    pub const WM_ENDSESSION: u32 = 0x0016;
    pub const WM_TIMER: u32 = 0x0113;
    pub const WM_DEVICECHANGE: u32 = 0x0219;
    pub const WM_LBUTTONUP: u32 = 0x0202;
    pub const WM_LBUTTONDBLCLK: u32 = 0x0203;
    pub const WM_RBUTTONUP: u32 = 0x0205;
    pub const WM_CONTEXTMENU: u32 = 0x007B;
    pub const WM_APP: u32 = 0x8000;
    pub const WM_APP_TRAY_CALLBACK: u32 = WM_APP + 1;
    pub const WM_APP_ENGINE_DONE: u32 = WM_APP + 2;

    const DBT_DEVICEARRIVAL: usize = 0x8000;
    const DBT_DEVTYP_VOLUME: u32 = 0x0000_0002;

    const WS_POPUP: u32 = 0x8000_0000;
    const NIM_ADD: u32 = 0x0000_0000;
    const NIM_MODIFY: u32 = 0x0000_0001;
    const NIM_DELETE: u32 = 0x0000_0002;
    const NIF_MESSAGE: u32 = 0x0000_0001;
    const NIF_ICON: u32 = 0x0000_0002;
    const NIF_TIP: u32 = 0x0000_0004;
    const NIF_INFO: u32 = 0x0000_0010;
    const NIIF_WARNING: u32 = 0x0000_0002;
    const NIIF_NOSOUND: u32 = 0x0000_0010;
    const TRAY_ICON_ID: u32 = 1;
    const BI_RGB: u32 = 0;
    const DIB_RGB_COLORS: u32 = 0;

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
    const TOOLTIP_POLL_MS: u32 = 2_000;
    const MENU_POLL_MS: u32 = 1_000;
    const LOG_ROTATE_CHECK_EVERY_TICKS: u32 = 30; // ~60 s at 2 s tooltip poll

    const IDI_APPLICATION: *const u16 = 32512 as *const u16;
    const IMAGE_ICON: u32 = 1;
    const LR_DEFAULTCOLOR: u32 = 0x0000_0000;
    const SM_CXSMICON: i32 = 49;
    const SM_CYSMICON: i32 = 50;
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
    #[allow(clippy::upper_case_acronyms)]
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
    #[allow(clippy::upper_case_acronyms)]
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
    #[allow(clippy::upper_case_acronyms)]
    struct POINT {
        x: i32,
        y: i32,
    }

    #[repr(C)]
    #[allow(clippy::upper_case_acronyms)]
    struct MSG {
        h_wnd: *mut c_void,
        message: u32,
        w_param: usize,
        l_param: isize,
        time: u32,
        pt: POINT,
    }

    #[repr(C)]
    #[allow(clippy::upper_case_acronyms)]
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

    #[repr(C)]
    #[allow(clippy::upper_case_acronyms)]
    pub(super) struct DevBroadcastHdr {
        dbch_size: u32,
        dbch_devicetype: u32,
        dbch_reserved: u32,
    }

    #[repr(C)]
    #[allow(clippy::upper_case_acronyms)]
    pub(super) struct ICONINFO {
        f_icon: i32,
        x_hotspot: u32,
        y_hotspot: u32,
        hbm_mask: *mut c_void,
        hbm_color: *mut c_void,
    }

    #[repr(C)]
    #[allow(clippy::upper_case_acronyms)]
    pub(super) struct BITMAP {
        bm_type: i32,
        bm_width: i32,
        bm_height: i32,
        bm_width_bytes: i32,
        bm_planes: u16,
        bm_bits_pixel: u16,
        bm_bits: *mut c_void,
    }

    #[repr(C)]
    #[allow(clippy::upper_case_acronyms)]
    pub(super) struct BITMAPINFOHEADER {
        bi_size: u32,
        bi_width: i32,
        bi_height: i32,
        bi_planes: u16,
        bi_bit_count: u16,
        bi_compression: u32,
        bi_size_image: u32,
        bi_x_pels_per_meter: i32,
        bi_y_pels_per_meter: i32,
        bi_clr_used: u32,
        bi_clr_important: u32,
    }

    #[link(name = "gdi32")]
    unsafe extern "system" {
        fn CreateCompatibleDC(hdc: *mut c_void) -> *mut c_void;
        fn DeleteDC(hdc: *mut c_void) -> i32;
        fn DeleteObject(ho: *mut c_void) -> i32;
        fn GetObjectW(h: *mut c_void, c: i32, pv: *mut c_void) -> i32;
        fn GetDIBits(
            hdc: *mut c_void,
            hbm: *mut c_void,
            start: u32,
            c_lines: u32,
            lpv_bits: *mut c_void,
            lpbmi: *mut BITMAPINFOHEADER,
            usage: u32,
        ) -> i32;
        fn CreateDIBSection(
            hdc: *mut c_void,
            pbmi: *const BITMAPINFOHEADER,
            usage: u32,
            ppv_bits: *mut *mut c_void,
            h_section: *mut c_void,
            offset: u32,
        ) -> *mut c_void;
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
        fn LoadImageW(
            h_inst: *mut c_void,
            name: *const u16,
            img_type: u32,
            cx: i32,
            cy: i32,
            fu_load: u32,
        ) -> *mut c_void;
        fn DestroyIcon(h_icon: *mut c_void) -> i32;
        fn GetIconInfo(h_icon: *mut c_void, piconinfo: *mut ICONINFO) -> i32;
        fn CreateIconIndirect(piconinfo: *const ICONINFO) -> *mut c_void;
        fn GetSystemMetrics(n_index: i32) -> i32;
        fn GetDoubleClickTime() -> u32;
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

    fn copy_wide_fixed<const N: usize>(dst: &mut [u16; N], text: &str) {
        dst.fill(0);
        for (idx, unit) in text.encode_utf16().take(N.saturating_sub(1)).enumerate() {
            dst[idx] = unit;
        }
    }

    fn copy_wide_tip(dst: &mut [u16; 128], text: &str) {
        copy_wide_fixed(dst, text);
    }

    fn create_waiting_icon(src_icon: *mut c_void) -> Option<*mut c_void> {
        if src_icon.is_null() {
            return None;
        }
        let mut ii = ICONINFO {
            f_icon: 0,
            x_hotspot: 0,
            y_hotspot: 0,
            hbm_mask: ptr::null_mut(),
            hbm_color: ptr::null_mut(),
        };
        if unsafe { GetIconInfo(src_icon, &mut ii) } == 0 {
            return None;
        }
        let mut out_icon: *mut c_void = ptr::null_mut();
        if !ii.hbm_color.is_null() {
            let mut bm = BITMAP {
                bm_type: 0,
                bm_width: 0,
                bm_height: 0,
                bm_width_bytes: 0,
                bm_planes: 0,
                bm_bits_pixel: 0,
                bm_bits: ptr::null_mut(),
            };
            let obj_ok = unsafe {
                GetObjectW(
                    ii.hbm_color,
                    std::mem::size_of::<BITMAP>() as i32,
                    (&mut bm as *mut BITMAP).cast::<c_void>(),
                )
            };
            if obj_ok != 0 && bm.bm_width > 0 && bm.bm_height > 0 {
                let width = bm.bm_width;
                let height = bm.bm_height;
                let byte_len = (width as usize)
                    .saturating_mul(height as usize)
                    .saturating_mul(4);
                let mut pixels = vec![0u8; byte_len];
                let mut bmi = BITMAPINFOHEADER {
                    bi_size: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    bi_width: width,
                    bi_height: -height,
                    bi_planes: 1,
                    bi_bit_count: 32,
                    bi_compression: BI_RGB,
                    bi_size_image: byte_len as u32,
                    bi_x_pels_per_meter: 0,
                    bi_y_pels_per_meter: 0,
                    bi_clr_used: 0,
                    bi_clr_important: 0,
                };
                let hdc = unsafe { CreateCompatibleDC(ptr::null_mut()) };
                if !hdc.is_null() {
                    let lines = unsafe {
                        GetDIBits(
                            hdc,
                            ii.hbm_color,
                            0,
                            height as u32,
                            pixels.as_mut_ptr().cast::<c_void>(),
                            &mut bmi,
                            DIB_RGB_COLORS,
                        )
                    };
                    if lines > 0 {
                        for px in pixels.as_chunks_mut::<4>().0 {
                            let b = u32::from(px[0]);
                            let g = u32::from(px[1]);
                            let r = u32::from(px[2]);
                            let lum =
                                ((r * 299 + g * 587 + b * 114) / 1000 * 70 / 100).min(255) as u8;
                            px[0] = lum;
                            px[1] = lum;
                            px[2] = lum;
                        }
                        let mut dib_bits: *mut c_void = ptr::null_mut();
                        let new_color = unsafe {
                            CreateDIBSection(
                                hdc,
                                &bmi,
                                DIB_RGB_COLORS,
                                &mut dib_bits,
                                ptr::null_mut(),
                                0,
                            )
                        };
                        if !new_color.is_null() && !dib_bits.is_null() {
                            unsafe {
                                ptr::copy_nonoverlapping(
                                    pixels.as_ptr(),
                                    dib_bits.cast::<u8>(),
                                    byte_len,
                                );
                            }
                            let new_ii = ICONINFO {
                                f_icon: 1,
                                x_hotspot: 0,
                                y_hotspot: 0,
                                hbm_mask: ii.hbm_mask,
                                hbm_color: new_color,
                            };
                            out_icon = unsafe { CreateIconIndirect(&new_ii) };
                        }
                        if !new_color.is_null() {
                            unsafe {
                                let _ = DeleteObject(new_color);
                            }
                        }
                    }
                    unsafe {
                        let _ = DeleteDC(hdc);
                    }
                }
            }
        }
        unsafe {
            if !ii.hbm_color.is_null() {
                let _ = DeleteObject(ii.hbm_color);
            }
            if !ii.hbm_mask.is_null() {
                let _ = DeleteObject(ii.hbm_mask);
            }
        }
        if out_icon.is_null() {
            None
        } else {
            Some(out_icon)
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

    pub struct StdioLogManager {
        path: PathBuf,
        current_handle: *mut c_void,
        retired_handles: Vec<*mut c_void>,
    }

    // Handles are only mutated behind Mutex and closed after the engine thread joins.
    unsafe impl Send for StdioLogManager {}

    impl Drop for StdioLogManager {
        fn drop(&mut self) {
            unsafe {
                if !self.current_handle.is_null() {
                    CloseHandle(self.current_handle);
                    self.current_handle = ptr::null_mut();
                }
                for h in self.retired_handles.drain(..) {
                    if !h.is_null() {
                        CloseHandle(h);
                    }
                }
            }
        }
    }

    impl StdioLogManager {
        /// Open `log_path` in append mode without rotating and bind stdout/stderr to it.
        pub fn open_append(log_path: &Path) -> Option<Self> {
            if let Some(parent) = log_path.parent() {
                let _ = fs::create_dir_all(parent);
            }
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
            Some(Self {
                path: log_path.to_path_buf(),
                current_handle: raw,
                retired_handles: Vec::new(),
            })
        }

        /// Rotate `player.log` if it has reached `LOG_ROTATE_MAX_BYTES`, reopen a fresh log file
        /// for stdout/stderr, and retire the previous handle safely until shutdown.
        pub fn rotate_if_needed(&mut self) {
            let Ok(meta) = fs::metadata(&self.path) else {
                return;
            };
            if meta.len() < LOG_ROTATE_MAX_BYTES {
                return;
            }
            rotate_log_if_needed(&self.path, LOG_ROTATE_MAX_BYTES, LOG_MAX_FILES);
            if let Ok(file) = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)
            {
                let new_raw = file.into_raw_handle();
                unsafe {
                    let _ = SetStdHandle(STD_OUTPUT_HANDLE, new_raw);
                    let _ = SetStdHandle(STD_ERROR_HANDLE, new_raw);
                }
                if !self.current_handle.is_null() {
                    self.retired_handles.push(self.current_handle);
                }
                self.current_handle = new_raw;
            }
        }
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

    fn open_uri_in_shell(uri: &str) {
        let op = wide_z("open");
        let target = wide_z(uri);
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

    fn open_ui_in_process(
        shared: &SharedControl,
        base_url: &str,
        view: Option<&str>,
        log_path: Option<&Path>,
    ) {
        match shared.issue_login_nonce() {
            Ok(nonce) => {
                let mut ui_url = format!("{}/login?nonce={nonce}", base_url.trim_end_matches('/'));
                if let Some(v) = view {
                    ui_url.push_str(&format!("&view={v}"));
                }
                if let Err(err) = crate::lifecycle::open_url_in_browser(&ui_url)
                    && let Some(lp) = log_path
                {
                    let _ = append_log_line(lp, &format!("[tray error] {}", err.message));
                }
            }
            Err(err) => {
                if let Some(lp) = log_path {
                    let _ = append_log_line(lp, &format!("[tray error] nonce mint failed: {err}"));
                }
            }
        }
    }

    struct TrayContext<'a> {
        shared: Arc<SharedControl>,
        url: String,
        controller: &'a ShutdownController,
        notifier: TrayWindowNotifier,
        on_drive_arrival: Option<Arc<dyn Fn() + Send + Sync>>,
        log_path: Option<PathBuf>,
        log_manager: Option<Arc<Mutex<StdioLogManager>>>,
        h_icon: *mut c_void,
        owns_icon: bool,
        h_icon_waiting: *mut c_void,
        owns_waiting_icon: bool,
        taskbar_created_msg: u32,
        headless_test: bool,
        active_menu: Cell<*mut c_void>,
        last_tooltip: RefCell<String>,
        last_waiting_icon: Cell<bool>,
        last_balloon_key: RefCell<Option<String>>,
        shown_network_balloon: Cell<bool>,
        last_open_at: Cell<Option<Instant>>,
        log_check_ticks: Cell<u32>,
    }

    impl Drop for TrayContext<'_> {
        fn drop(&mut self) {
            if self.owns_waiting_icon && !self.h_icon_waiting.is_null() {
                unsafe {
                    let _ = DestroyIcon(self.h_icon_waiting);
                }
                self.h_icon_waiting = ptr::null_mut();
            }
            if self.owns_icon && !self.h_icon.is_null() {
                unsafe {
                    let _ = DestroyIcon(self.h_icon);
                }
                self.h_icon = ptr::null_mut();
            }
        }
    }

    impl TrayContext<'_> {
        fn notify_data_with_icon(
            &self,
            hwnd: *mut c_void,
            flags: u32,
            tip: &str,
            h_icon: *mut c_void,
        ) -> NOTIFYICONDATAW {
            let mut nid = NOTIFYICONDATAW {
                cb_size: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                h_wnd: hwnd,
                u_id: TRAY_ICON_ID,
                u_flags: flags,
                u_callback_message: WM_APP_TRAY_CALLBACK,
                h_icon,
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

        fn notify_data(&self, hwnd: *mut c_void, flags: u32, tip: &str) -> NOTIFYICONDATAW {
            let icon = if self.last_waiting_icon.get() && !self.h_icon_waiting.is_null() {
                self.h_icon_waiting
            } else {
                self.h_icon
            };
            self.notify_data_with_icon(hwnd, flags, tip, icon)
        }

        fn show_balloon(&self, hwnd: *mut c_void, title: &str, body: &str) {
            if self.headless_test {
                return;
            }
            let tip = self.last_tooltip.borrow().clone();
            let mut nid = self.notify_data(hwnd, NIF_INFO, &tip);
            copy_wide_fixed(&mut nid.sz_info_title, title);
            copy_wide_fixed(&mut nid.sz_info, body);
            nid.dw_info_flags = NIIF_WARNING | NIIF_NOSOUND;
            unsafe {
                let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
            }
        }

        fn add_icon(&self, hwnd: *mut c_void) {
            if self.headless_test {
                return;
            }
            let snap = self.shared.snapshot();
            let eng = self.shared.engine_status();
            let state =
                tray_menu_state_from_control(&snap, eng.as_ref(), reg_read_autostart().is_some());
            self.last_waiting_icon.set(state.is_waiting);
            let nid = self.notify_data(hwnd, NIF_MESSAGE | NIF_ICON | NIF_TIP, &state.tooltip);
            *self.last_tooltip.borrow_mut() = state.tooltip;
            unsafe {
                let _ = Shell_NotifyIconW(NIM_ADD, &nid);
            }
            if let Some(ref b) = state.balloon {
                *self.last_balloon_key.borrow_mut() = Some(b.key.clone());
                self.show_balloon(hwnd, &b.title, &b.body);
            } else {
                *self.last_balloon_key.borrow_mut() = None;
            }
            if !self.shown_network_balloon.get()
                && let Some(nw) = self.shared.network_warning()
            {
                self.shown_network_balloon.set(true);
                self.show_balloon(hwnd, "Network is set to Public", &nw);
            }
        }

        fn update_tooltip(&self, hwnd: *mut c_void) {
            if self.headless_test {
                return;
            }
            let snap = self.shared.snapshot();
            let eng = self.shared.engine_status();
            let state =
                tray_menu_state_from_control(&snap, eng.as_ref(), reg_read_autostart().is_some());
            let tip_changed = self.last_tooltip.borrow().as_str() != state.tooltip.as_str();
            let icon_changed = self.last_waiting_icon.get() != state.is_waiting;
            if tip_changed || icon_changed {
                let mut flags = 0u32;
                if tip_changed {
                    flags |= NIF_TIP;
                }
                if icon_changed {
                    self.last_waiting_icon.set(state.is_waiting);
                    flags |= NIF_ICON;
                }
                let nid = self.notify_data(hwnd, flags, &state.tooltip);
                *self.last_tooltip.borrow_mut() = state.tooltip;
                unsafe {
                    let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
                }
            }
            match state.balloon {
                Some(ref b) => {
                    let is_new = self.last_balloon_key.borrow().as_deref() != Some(b.key.as_str());
                    if is_new {
                        *self.last_balloon_key.borrow_mut() = Some(b.key.clone());
                        self.show_balloon(hwnd, &b.title, &b.body);
                    }
                }
                None => {
                    *self.last_balloon_key.borrow_mut() = None;
                }
            }
            if !self.shown_network_balloon.get()
                && let Some(nw) = self.shared.network_warning()
            {
                self.shown_network_balloon.set(true);
                self.show_balloon(hwnd, "Network is set to Public", &nw);
            }
            let active_menu = self.active_menu.get();
            if !active_menu.is_null() {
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
                    let _ = SetMenuItemInfoW(active_menu, IDM_TOGGLE_PLAY as u32, 0, &info);
                }
            }
        }

        fn maybe_rotate_log(&self) {
            let ticks = self.log_check_ticks.get().wrapping_add(1);
            if ticks >= LOG_ROTATE_CHECK_EVERY_TICKS {
                self.log_check_ticks.set(0);
                if let Some(ref mgr) = self.log_manager
                    && let Ok(mut guard) = mgr.try_lock()
                {
                    guard.rotate_if_needed();
                }
            } else {
                self.log_check_ticks.set(ticks);
            }
        }

        fn open_ui_debounced(&self) {
            if self.headless_test {
                return;
            }
            let now = Instant::now();
            let dbl_ms = unsafe { GetDoubleClickTime() }.clamp(300, 1500);
            let window = Duration::from_millis(u64::from(dbl_ms));
            if should_debounce_tray_open(self.last_open_at.get(), now, window) {
                return;
            }
            self.last_open_at.set(Some(now));
            open_ui_in_process(&self.shared, &self.url, None, self.log_path.as_deref());
        }

        fn remove_icon(&self, hwnd: *mut c_void) {
            if self.headless_test {
                return;
            }
            let nid = self.notify_data(hwnd, 0, "");
            unsafe {
                let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
            }
        }

        fn show_context_menu(&self, hwnd: *mut c_void) {
            let snap = self.shared.snapshot();
            let is_msix = crate::update::detect_install_kind() == crate::update::InstallKind::Msix;
            let autostart_on = !is_msix && reg_read_autostart().is_some();
            let eng = self.shared.engine_status();
            let state = tray_menu_state_from_control(&snap, eng.as_ref(), autostart_on);
            self.update_tooltip(hwnd);

            let menu = unsafe { CreatePopupMenu() };
            if menu.is_null() {
                return;
            }
            let l_open = wide_z("Open player");
            let l_toggle = wide_z(state.toggle_label);
            let l_next = wide_z("Next track");
            let l_auto = wide_z(if is_msix {
                "Startup settings..."
            } else {
                "Start with Windows"
            });
            let l_settings = wide_z(state.settings_label);
            let l_logs = wide_z("Show log folder");
            let l_quit = wide_z("Quit");
            unsafe {
                let _ = AppendMenuW(menu, MF_STRING, IDM_OPEN, l_open.as_ptr());
                let _ = SetMenuDefaultItem(menu, IDM_OPEN as u32, 0);
                let _ = AppendMenuW(menu, MF_STRING, IDM_TOGGLE_PLAY, l_toggle.as_ptr());
                let _ = AppendMenuW(menu, MF_STRING, IDM_NEXT, l_next.as_ptr());
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());
                let auto_flag = if is_msix {
                    MF_STRING
                } else if autostart_on {
                    MF_STRING | MF_CHECKED
                } else {
                    MF_STRING | MF_UNCHECKED
                };
                let _ = AppendMenuW(menu, auto_flag, IDM_AUTOSTART, l_auto.as_ptr());
                let settings_flag = if state.settings_enabled {
                    MF_STRING
                } else {
                    MF_STRING | MF_GRAYED | MF_DISABLED
                };
                let _ = AppendMenuW(menu, settings_flag, IDM_SETTINGS, l_settings.as_ptr());
                let _ = AppendMenuW(menu, MF_STRING, IDM_OPEN_LOGS, l_logs.as_ptr());
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());
                let _ = AppendMenuW(menu, MF_STRING, IDM_QUIT, l_quit.as_ptr());
            }

            let mut pt = POINT { x: 0, y: 0 };
            unsafe {
                let _ = GetCursorPos(&mut pt);
                let _ = SetForegroundWindow(hwnd);
                self.active_menu.set(menu);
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
                self.active_menu.set(ptr::null_mut());
                let _ = PostMessageW(hwnd, WM_NULL, 0, 0);
                let _ = DestroyMenu(menu);
            }

            match cmd {
                IDM_OPEN => {
                    self.last_open_at.set(Some(Instant::now()));
                    open_ui_in_process(&self.shared, &self.url, None, self.log_path.as_deref());
                }
                IDM_SETTINGS => {
                    self.last_open_at.set(Some(Instant::now()));
                    open_ui_in_process(
                        &self.shared,
                        &self.url,
                        Some("settings"),
                        self.log_path.as_deref(),
                    );
                }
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
                    if is_msix {
                        open_uri_in_shell("ms-settings:startupapps");
                    } else {
                        let enable = reg_read_autostart().is_none();
                        if let Err(err) = super::set_autostart_enabled(enable) {
                            if let Some(ref lp) = self.log_path {
                                let _ =
                                    append_log_line(lp, &format!("[tray error] {}", err.message));
                            }
                            show_error_dialog(&err, self.log_path.as_deref());
                        }
                    }
                }
                IDM_OPEN_LOGS => {
                    if let Some(ref lp) = self.log_path
                        && let Some(dir) = lp.parent()
                    {
                        let _ = fs::create_dir_all(dir);
                        open_folder_in_explorer(dir);
                    }
                }
                IDM_QUIT => {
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
        // Shared immutable reference avoids aliasing UB if TrackPopupMenu pumps WM_TIMER
        // re-entrantly while show_context_menu is on the stack.
        let ctx_ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const TrayContext<'_> };
        if let Some(ctx) = unsafe { ctx_ptr.as_ref() } {
            if msg == ctx.taskbar_created_msg && ctx.taskbar_created_msg != 0 {
                ctx.add_icon(hwnd);
                return 0;
            }
            match msg {
                WM_APP_TRAY_CALLBACK => {
                    let event = (l_param & 0xffff) as u32;
                    match event {
                        WM_LBUTTONUP | WM_LBUTTONDBLCLK => {
                            ctx.open_ui_debounced();
                        }
                        WM_RBUTTONUP | WM_CONTEXTMENU => {
                            ctx.show_context_menu(hwnd);
                        }
                        _ => {}
                    }
                    return 0;
                }
                WM_TIMER if w_param == TIMER_TOOLTIP_ID => {
                    ctx.update_tooltip(hwnd);
                    ctx.maybe_rotate_log();
                    return 0;
                }
                WM_TIMER if w_param == TIMER_MENU_ID => {
                    ctx.update_tooltip(hwnd);
                    return 0;
                }
                WM_DEVICECHANGE if w_param == DBT_DEVICEARRIVAL => {
                    let is_volume = if l_param == 0 {
                        true
                    } else {
                        let hdr = unsafe { &*(l_param as *const DevBroadcastHdr) };
                        hdr.dbch_size >= std::mem::size_of::<DevBroadcastHdr>() as u32
                            && hdr.dbch_devicetype == DBT_DEVTYP_VOLUME
                    };
                    if is_volume && let Some(ref cb) = ctx.on_drive_arrival {
                        cb();
                    }
                    return 0;
                }
                WM_APP_ENGINE_DONE => {
                    unsafe {
                        let _ = DestroyWindow(hwnd);
                    }
                    return 0;
                }
                WM_CLOSE => {
                    ctx.controller.trigger(ShutdownSignal::ApiShutdown);
                    unsafe {
                        let _ = DestroyWindow(hwnd);
                    }
                    return 0;
                }
                WM_QUERYENDSESSION => {
                    // Allow logoff/shutdown without stopping playback yet; another app may cancel
                    // the session end. Actual stop + teardown wait happen in WM_ENDSESSION.
                    return 1;
                }
                WM_ENDSESSION => {
                    if w_param != 0 {
                        ctx.controller.trigger(ShutdownSignal::Shutdown);
                        let _ = ctx.notifier.wait_for_engine_done(Duration::from_secs(4));
                        ctx.remove_icon(hwnd);
                        unsafe {
                            let _ = DestroyWindow(hwnd);
                        }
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
        controller: &ShutdownController,
        notifier: TrayWindowNotifier,
        log_path: Option<PathBuf>,
        log_manager: Option<Arc<Mutex<StdioLogManager>>>,
    ) -> Result<(), CliError> {
        run_message_loop_inner(
            init,
            controller,
            notifier,
            log_path,
            log_manager,
            false,
            None,
        )
    }

    fn run_message_loop_inner(
        init: TrayInit,
        controller: &ShutdownController,
        notifier: TrayWindowNotifier,
        log_path: Option<PathBuf>,
        log_manager: Option<Arc<Mutex<StdioLogManager>>>,
        headless_test: bool,
        on_hwnd_ready: Option<Box<dyn FnOnce(*mut c_void)>>,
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

        let (h_icon, owns_icon) = if headless_test {
            (ptr::null_mut(), false)
        } else {
            let cx = unsafe { GetSystemMetrics(SM_CXSMICON) }.max(16);
            let cy = unsafe { GetSystemMetrics(SM_CYSMICON) }.max(16);
            let small_icon = unsafe {
                LoadImageW(
                    h_inst,
                    std::ptr::dangling::<u16>(),
                    IMAGE_ICON,
                    cx,
                    cy,
                    LR_DEFAULTCOLOR,
                )
            };
            if !small_icon.is_null() {
                (small_icon, true)
            } else {
                let fallback = unsafe { LoadIconW(ptr::null_mut(), IDI_APPLICATION) };
                (fallback, false)
            }
        };
        let (h_icon_waiting, owns_waiting_icon) = if headless_test {
            (ptr::null_mut(), false)
        } else {
            match create_waiting_icon(h_icon) {
                Some(gray) => (gray, true),
                None => (h_icon, false),
            }
        };
        let taskbar_created_msg =
            unsafe { RegisterWindowMessageW(wide_z("TaskbarCreated").as_ptr()) };

        let ctx = Box::new(TrayContext {
            shared: init.shared,
            url: init.url,
            controller,
            notifier: notifier.clone(),
            on_drive_arrival: init.on_drive_arrival,
            log_path,
            log_manager,
            h_icon,
            owns_icon,
            h_icon_waiting,
            owns_waiting_icon,
            taskbar_created_msg,
            headless_test,
            active_menu: Cell::new(ptr::null_mut()),
            last_tooltip: RefCell::new(String::new()),
            last_waiting_icon: Cell::new(false),
            last_balloon_key: RefCell::new(None),
            shown_network_balloon: Cell::new(false),
            last_open_at: Cell::new(None),
            log_check_ticks: Cell::new(0),
        });

        unsafe {
            SetWindowLongPtrW(
                hwnd,
                GWLP_USERDATA,
                (&*ctx as *const TrayContext<'_>) as isize,
            );
        }
        notifier.set_hwnd(hwnd);
        ctx.add_icon(hwnd);
        if !headless_test {
            unsafe {
                let _ = SetTimer(hwnd, TIMER_TOOLTIP_ID, TOOLTIP_POLL_MS, None);
            }
            // Open the authenticated Web UI on initial tray launch.
            ctx.last_open_at.set(Some(Instant::now()));
            open_ui_in_process(&ctx.shared, &ctx.url, None, ctx.log_path.as_deref());
        }
        if let Some(cb) = on_hwnd_ready {
            cb(hwnd);
        }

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

    #[cfg(test)]
    mod win32_lifecycle_tests {
        use super::*;

        fn dummy_init() -> TrayInit {
            TrayInit {
                shared: SharedControl::new(PathBuf::from(r"C:\Music"), "Test DAC".to_string()),
                url: "http://127.0.0.1:8085".to_string(),
                on_drive_arrival: None,
            }
        }

        #[test]
        fn wm_devicechange_dbt_devicearrival_fires_drive_callback() {
            use std::sync::atomic::{AtomicBool, Ordering};
            unsafe extern "system" {
                fn SendMessageW(
                    h_wnd: *mut c_void,
                    msg: u32,
                    w_param: usize,
                    l_param: isize,
                ) -> isize;
            }
            let controller = ShutdownController::new();
            let notifier = TrayWindowNotifier::new();
            let called = Arc::new(AtomicBool::new(false));
            let called_cb = Arc::clone(&called);
            let mut init = dummy_init();
            init.on_drive_arrival = Some(Arc::new(move || {
                called_cb.store(true, Ordering::SeqCst);
            }));
            let res = run_message_loop_inner(
                init,
                &controller,
                notifier,
                None,
                None,
                true,
                Some(Box::new(|hwnd| unsafe {
                    let hdr = DevBroadcastHdr {
                        dbch_size: std::mem::size_of::<DevBroadcastHdr>() as u32,
                        dbch_devicetype: DBT_DEVTYP_VOLUME,
                        dbch_reserved: 0,
                    };
                    let _ = SendMessageW(
                        hwnd,
                        WM_DEVICECHANGE,
                        DBT_DEVICEARRIVAL,
                        (&hdr as *const DevBroadcastHdr) as isize,
                    );
                    let _ = PostMessageW(hwnd, WM_CLOSE, 0, 0);
                })),
            );
            assert!(res.is_ok());
            assert!(
                called.load(Ordering::SeqCst),
                "WM_DEVICECHANGE(DBT_DEVICEARRIVAL) must invoke on_drive_arrival"
            );
        }

        #[test]
        fn engine_exit_before_set_hwnd_exits_loop_immediately() {
            let controller = ShutdownController::new();
            let notifier = TrayWindowNotifier::new();
            // Simulate engine thread returning error right after sending TrayInit, BEFORE
            // run_message_loop calls CreateWindowExW / set_hwnd.
            notifier.notify_engine_done();
            let t0 = Instant::now();
            let res =
                run_message_loop_inner(dummy_init(), &controller, notifier, None, None, true, None);
            assert!(res.is_ok());
            assert!(
                t0.elapsed() < Duration::from_secs(2),
                "message loop must exit immediately when engine already finished"
            );
        }

        #[test]
        fn wm_close_triggers_shutdown_and_exits_loop() {
            let controller = ShutdownController::new();
            let notifier = TrayWindowNotifier::new();
            let res = run_message_loop_inner(
                dummy_init(),
                &controller,
                notifier,
                None,
                None,
                true,
                Some(Box::new(|hwnd| unsafe {
                    let _ = PostMessageW(hwnd, WM_CLOSE, 0, 0);
                })),
            );
            assert!(res.is_ok());
            assert_eq!(
                controller.current_signal(),
                Some(ShutdownSignal::ApiShutdown),
                "WM_CLOSE must trigger graceful engine shutdown"
            );
        }

        #[test]
        fn wm_queryendsession_does_not_stop_and_wm_endsession_waits_on_engine_done() {
            let controller = ShutdownController::new();
            let notifier = TrayWindowNotifier::new();
            let notifier_bg = notifier.clone();
            let t0 = Instant::now();
            let res = run_message_loop_inner(
                dummy_init(),
                &controller,
                notifier,
                None,
                None,
                true,
                Some(Box::new(move |hwnd| {
                    // Post WM_QUERYENDSESSION first (should NOT trigger shutdown), then
                    // WM_ENDSESSION(wParam=1) and signal engine_done after 80 ms on a thread.
                    unsafe {
                        let _ = PostMessageW(hwnd, WM_QUERYENDSESSION, 0, 0);
                        let _ = PostMessageW(hwnd, WM_ENDSESSION, 1, 0);
                    }
                    std::thread::spawn(move || {
                        std::thread::sleep(Duration::from_millis(80));
                        notifier_bg.notify_engine_done();
                    });
                })),
            );
            let elapsed = t0.elapsed();
            assert!(res.is_ok());
            assert_eq!(
                controller.current_signal(),
                Some(ShutdownSignal::Shutdown),
                "WM_ENDSESSION(wParam=1) must trigger ShutdownSignal::Shutdown"
            );
            assert!(
                elapsed < Duration::from_secs(2),
                "WM_ENDSESSION must return as soon as engine finishes instead of stalling 4s (took {elapsed:?})"
            );
        }
    }

    #[cfg(all(test, target_arch = "x86_64"))]
    mod abi_tests {
        use super::{
            BITMAP, BITMAPINFOHEADER, DevBroadcastHdr, ICONINFO, MENUITEMINFOW, NOTIFYICONDATAW,
            WNDCLASSEXW,
        };

        #[test]
        fn win32_struct_sizes_match_sdk_x64() {
            assert_eq!(std::mem::size_of::<NOTIFYICONDATAW>(), 976);
            assert_eq!(std::mem::size_of::<WNDCLASSEXW>(), 80);
            assert_eq!(std::mem::size_of::<MENUITEMINFOW>(), 80);
            assert_eq!(std::mem::size_of::<DevBroadcastHdr>(), 12);
            assert_eq!(std::mem::size_of::<ICONINFO>(), 32);
            assert_eq!(std::mem::size_of::<BITMAP>(), 32);
            assert_eq!(std::mem::size_of::<BITMAPINFOHEADER>(), 40);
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
        assert!(playing.settings_enabled);
        assert_eq!(playing.settings_label, "Settings…");
        assert_eq!(playing.tooltip, "Audiophile Player: Track 1");

        let paused = tray_menu_state_from_snapshot(&sample_snapshot(false, None), false);
        assert_eq!(paused.toggle_label, "Resume");
        assert!(paused.toggle_resumes);
        assert!(!paused.autostart_checked);
        assert!(paused.settings_enabled);
        assert_eq!(paused.settings_label, "Settings…");
        assert_eq!(paused.tooltip, "Audiophile Player: idle");
        assert!(!paused.is_waiting);
        assert!(paused.balloon.is_none());
    }

    #[test]
    fn menu_state_reflects_waiting_error_and_balloon_keys() {
        let snap = sample_snapshot(false, None);

        let w_dac = tray_menu_state_from_control(
            &snap,
            Some(&EngineStatusInfo::waiting_for_dac(
                Some("Mojo 2".to_string()),
                Some(2),
                1,
                None,
                Some(100),
            )),
            false,
        );
        assert!(w_dac.is_waiting);
        assert_eq!(w_dac.tooltip, "Audiophile Player: Waiting for your DAC…");
        let b1 = w_dac.balloon.expect("balloon expected");
        assert_eq!(b1.key, "waiting_for_dac:100");
        assert_eq!(b1.title, "Waiting for your DAC…");

        let lost = tray_menu_state_from_control(
            &snap,
            Some(&EngineStatusInfo::dac_lost(
                Some("Mojo 2".to_string()),
                Some(5),
                2,
                None,
                Some(200),
            )),
            false,
        );
        assert!(lost.is_waiting);
        assert_eq!(lost.tooltip, "Audiophile Player: Waiting for your DAC…");
        assert_eq!(lost.balloon.unwrap().key, "dac_lost:200");

        let missing = tray_menu_state_from_control(
            &snap,
            Some(&EngineStatusInfo::music_folder_missing(
                r"Z:\Music",
                Some(30),
                1,
                Some(300),
            )),
            false,
        );
        assert!(missing.is_waiting);
        assert_eq!(missing.tooltip, "Audiophile Player: Music folder not found");
        assert_eq!(missing.balloon.unwrap().key, "music_folder_missing:300");

        let err = tray_menu_state_from_control(
            &snap,
            Some(&EngineStatusInfo::error("bad config")),
            false,
        );
        assert!(err.is_waiting);
        assert_eq!(err.tooltip, "Audiophile Player: Needs attention");
        assert_eq!(err.balloon.unwrap().body, "bad config");

        let running =
            tray_menu_state_from_control(&snap, Some(&EngineStatusInfo::running()), false);
        assert!(!running.is_waiting);
        assert!(running.balloon.is_none());
    }

    #[test]
    fn effective_startup_argv_preserves_tray_flag() {
        assert_eq!(
            effective_startup_argv(&[], true),
            vec!["--tray".to_string()]
        );
        assert_eq!(
            effective_startup_argv(&["--tray".to_string()], true),
            vec!["--tray".to_string()]
        );
        assert_eq!(
            effective_startup_argv(&["--port".to_string(), "8086".to_string()], true),
            vec![
                "--port".to_string(),
                "8086".to_string(),
                "--tray".to_string()
            ]
        );
        assert!(effective_startup_argv(&[], false).is_empty());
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

        // Detached/programmatic spawns set AP_NO_AUTO_TRAY=1 and must stay in CLI mode even
        // when argv is empty and console_procs == 0.
        assert!(!should_auto_enable_tray_with_env(0, 0, false, Some("1")));
        assert!(!should_auto_enable_tray_with_env(0, 1, false, Some("true")));
        assert!(should_auto_enable_tray_with_env(0, 0, false, None));
        assert!(should_auto_enable_tray_with_env(0, 0, false, Some("0")));
        assert!(should_auto_enable_tray_with_env(0, 0, false, Some("false")));
    }

    #[test]
    fn tray_open_debounce_suppresses_double_click_burst() {
        let t0 = std::time::Instant::now();
        let window = std::time::Duration::from_millis(500);
        assert!(!should_debounce_tray_open(None, t0, window));
        assert!(should_debounce_tray_open(
            Some(t0),
            t0 + std::time::Duration::from_millis(120),
            window
        ));
        assert!(should_debounce_tray_open(
            Some(t0),
            t0 + std::time::Duration::from_millis(499),
            window
        ));
        assert!(!should_debounce_tray_open(
            Some(t0),
            t0 + std::time::Duration::from_millis(500),
            window
        ));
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
