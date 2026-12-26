// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Safe application of verified updates for `setup` (elevated Inno silent install via helper)
//! and writable `portable` (atomic swap + `.old` health-check watchdog + rollback), plus
//! owner-only session handoff across restarts.

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use audiophile_player_core::json::JsonValue;
use audiophile_player_core::track_db::now_unix_secs;

use super::{UpdateError, Version};

/// Exit code returned by `--apply-update` helper when the user declines the UAC prompt.
pub const HELPER_EXIT_UAC_DECLINED: i32 = 10;
/// Exit code returned by `--apply-update` helper when Inno Setup returns a non-zero exit code.
pub const HELPER_EXIT_INSTALLER_FAILED: i32 = 11;
/// TTL of an ACL'd `session-handoff.json` file (seconds).
pub const SESSION_HANDOFF_TTL_SECS: u64 = 60;
/// Maximum uncompressed bytes extracted from a portable update archive.
const MAX_PORTABLE_EXTRACT_BYTES: u64 = 250 * 1024 * 1024;
/// How long the `.old` portable watchdog waits for the new binary to publish `run.json`.
pub const PORTABLE_HEALTH_TIMEOUT: Duration = Duration::from_secs(20);

/// Owner-only temporary payload handed to the updated process so open browser tabs reconnect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionHandoff {
    pub port: u16,
    pub cookie_hashes: Vec<String>,
    pub expires_unix_s: u64,
}

impl SessionHandoff {
    pub fn write_secure(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let payload = JsonValue::obj(vec![
            ("port", JsonValue::from(u32::from(self.port))),
            (
                "cookie_hashes",
                JsonValue::Array(
                    self.cookie_hashes
                        .iter()
                        .cloned()
                        .map(JsonValue::from)
                        .collect(),
                ),
            ),
            ("expires_unix_s", JsonValue::from(self.expires_unix_s)),
        ])
        .to_compact_string();

        // Write to a sibling temp file, apply owner-only DACL BEFORE writing secret hashes,
        // then atomically rename into place.
        let tmp = path.with_extension("json.tmp");
        let _ = fs::remove_file(&tmp);
        {
            let _ = File::create(&tmp)?;
        }
        crate::lifecycle::restrict_file_acl_to_current_user(&tmp);
        fs::write(&tmp, payload.as_bytes())?;
        if let Err(e) = fs::rename(&tmp, path) {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        crate::lifecycle::restrict_file_acl_to_current_user(path);
        Ok(())
    }

    pub fn read_and_delete(path: &Path, now_s: u64) -> Option<Self> {
        let meta = fs::metadata(path).ok()?;
        if meta.len() > 16 * 1024 {
            let _ = fs::remove_file(path);
            return None;
        }
        let raw = fs::read_to_string(path).ok()?;
        let _ = fs::remove_file(path);
        let val = JsonValue::parse(&raw).ok()?;
        let port = u16::try_from(val.get("port")?.as_u64()?).ok()?;
        if port == 0 {
            return None;
        }
        let expires_unix_s = val.get("expires_unix_s")?.as_u64()?;
        if now_s > expires_unix_s {
            return None;
        }
        let cookie_hashes = val
            .get("cookie_hashes")
            .and_then(JsonValue::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(JsonValue::as_str)
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
                    .take(16)
                    .collect()
            })
            .unwrap_or_default();
        Some(Self {
            port,
            cookie_hashes,
            expires_unix_s,
        })
    }
}

/// Probe whether `dir` is writable by creating and deleting a tiny temporary probe file.
pub fn is_dir_writable(dir: &Path) -> bool {
    let probe = dir.join(format!(".ap-write-probe-{}", std::process::id()));
    let res = File::create(&probe);
    if res.is_ok() {
        drop(res);
        let _ = fs::remove_file(&probe);
        true
    } else {
        false
    }
}

/// Safely extract `audiophile-player.exe` from a verified portable `.zip` archive into `dest_dir`.
///
/// Rejects path-traversal entries (`enclosed_name()`), symlinks, and archives exceeding the
/// uncompressed size cap.
pub fn extract_portable_exe(zip_path: &Path, dest_dir: &Path) -> Result<PathBuf, UpdateError> {
    fs::create_dir_all(dest_dir)
        .map_err(|e| UpdateError::DownloadFailed(format!("create extract dir failed: {e}")))?;
    let file = File::open(zip_path)
        .map_err(|e| UpdateError::DownloadFailed(format!("open zip failed: {e}")))?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|e| UpdateError::DownloadFailed(format!("invalid zip archive: {e}")))?;
    let mut total_uncompressed = 0u64;
    let mut found_exe: Option<PathBuf> = None;

    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .map_err(|e| UpdateError::DownloadFailed(format!("read zip entry failed: {e}")))?;
        let Some(rel) = entry.enclosed_name() else {
            return Err(UpdateError::SignatureInvalid(
                "zip archive contains unsafe path traversal entry".to_string(),
            ));
        };
        if entry.is_dir() || entry.is_symlink() {
            continue;
        }
        let is_target_exe = rel
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case("audiophile-player.exe"));
        if !is_target_exe {
            continue;
        }
        total_uncompressed = total_uncompressed.saturating_add(entry.size());
        if total_uncompressed > MAX_PORTABLE_EXTRACT_BYTES {
            return Err(UpdateError::DownloadFailed(
                "portable zip executable exceeds maximum allowed size".to_string(),
            ));
        }
        let out_path = dest_dir.join("audiophile-player.exe");
        let mut out_file = File::create(&out_path).map_err(|e| {
            UpdateError::DownloadFailed(format!("create extracted exe failed: {e}"))
        })?;
        let copied = io::copy(&mut entry, &mut out_file)
            .map_err(|e| UpdateError::DownloadFailed(format!("extract exe failed: {e}")))?;
        if copied > MAX_PORTABLE_EXTRACT_BYTES {
            let _ = fs::remove_file(&out_path);
            return Err(UpdateError::DownloadFailed(
                "extracted executable exceeded size limit".to_string(),
            ));
        }
        found_exe = Some(out_path);
        break;
    }

    found_exe.ok_or_else(|| {
        UpdateError::DownloadFailed("portable zip missing audiophile-player.exe".to_string())
    })
}

/// Swap `current_exe` -> `<exe>.old` and move `new_exe` -> `current_exe` with automatic rollback
/// if moving the new executable into place fails.
pub fn swap_portable_binary(
    current_exe: &Path,
    new_exe: &Path,
    old_exe: &Path,
) -> Result<(), String> {
    let _ = fs::remove_file(old_exe);
    fs::rename(current_exe, old_exe)
        .map_err(|e| format!("failed renaming running exe to .old: {e}"))?;
    if let Err(move_err) = fs::rename(new_exe, current_exe) {
        // Cross-volume fallback: copy then remove; if copy fails, roll back immediately.
        if let Err(copy_err) = fs::copy(new_exe, current_exe) {
            let _ = fs::rename(old_exe, current_exe);
            return Err(format!(
                "failed installing new exe (rename: {move_err}; copy: {copy_err}); rolled back"
            ));
        }
        let _ = fs::remove_file(new_exe);
    }
    Ok(())
}

/// Restore `old_exe` back to `target_exe` after a failed portable update health check.
pub fn rollback_portable_binary(old_exe: &Path, target_exe: &Path) -> Result<(), String> {
    if !old_exe.is_file() {
        return Err("backup .old binary not found for rollback".to_string());
    }
    let broken = target_exe.with_extension("exe.failed");
    let _ = fs::remove_file(&broken);
    if target_exe.exists() {
        let _ = fs::rename(target_exe, &broken);
    }
    if let Err(err) = fs::rename(old_exe, target_exe) {
        fs::copy(old_exe, target_exe)
            .map_err(|c| format!("rollback failed (rename: {err}; copy: {c})"))?;
    }
    let _ = fs::remove_file(&broken);
    Ok(())
}

/// Best-effort deletion of a leftover `audiophile-player.exe.old` on a clean startup.
pub fn cleanup_stale_old_exe() {
    if let Ok(exe) = std::env::current_exe() {
        let old = old_exe_path_for(&exe);
        if old.is_file() {
            let _ = fs::remove_file(old);
        }
    }
}

pub fn old_exe_path_for(exe: &Path) -> PathBuf {
    let mut name = exe
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(".old");
    exe.with_file_name(name)
}

/// Map an Inno Setup exit code to our helper exit code.
pub const fn map_setup_exit_code(exit_code: u32) -> i32 {
    if exit_code == 0 {
        0
    } else {
        HELPER_EXIT_INSTALLER_FAILED
    }
}

/// Run the detached `--apply-update` helper process for Inno Setup upgrades.
///
/// Elevates via `ShellExecuteExW` (`runas`) **before** Inno's `PrepareToInstall` stops the old
/// running player, so declining UAC leaves the running player untouched.
#[cfg(windows)]
pub fn run_setup_helper(
    setup_exe: &Path,
    log_path: &Path,
    handoff_path: &Path,
    old_exe: &Path,
    old_version: &str,
    tray: bool,
) -> i32 {
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_CANCELLED, GetLastError};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, INFINITE, WaitForSingleObject,
    };
    use windows_sys::Win32::UI::Shell::{
        SEE_MASK_FLAG_NO_UI, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
    };

    if !setup_exe.is_file() {
        return HELPER_EXIT_INSTALLER_FAILED;
    }

    let verb: Vec<u16> = "runas\0".encode_utf16().collect();
    let file_w: Vec<u16> = format!("{}\0", setup_exe.display())
        .encode_utf16()
        .collect();
    let params_str = format!(
        "/VERYSILENT /SUPPRESSMSGBOXES /NORESTART /NOCANCEL /SP- /CLOSEAPPLICATIONS /NORELAUNCH /LOG=\"{}\"",
        log_path.display()
    );
    let params_w: Vec<u16> = format!("{params_str}\0").encode_utf16().collect();

    let mut sei: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    sei.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
    sei.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_FLAG_NO_UI;
    sei.lpVerb = verb.as_ptr();
    sei.lpFile = file_w.as_ptr();
    sei.lpParameters = params_w.as_ptr();
    sei.nShow = 1; // SW_SHOWNORMAL

    let ok = unsafe { ShellExecuteExW(&mut sei) };
    if ok == 0 {
        let err = unsafe { GetLastError() };
        if err == ERROR_CANCELLED {
            return HELPER_EXIT_UAC_DECLINED;
        }
        relaunch_exe(old_exe, tray, None, Some("installer_failed"), None);
        return HELPER_EXIT_INSTALLER_FAILED;
    }

    let mut exit_code: u32 = 1;
    if !sei.hProcess.is_null() {
        unsafe {
            WaitForSingleObject(sei.hProcess, INFINITE);
            let _ = GetExitCodeProcess(sei.hProcess, &mut exit_code);
            let _ = CloseHandle(sei.hProcess);
        }
    }

    let mapped = map_setup_exit_code(exit_code);
    if mapped == 0 {
        relaunch_exe(old_exe, tray, Some(old_version), None, Some(handoff_path));
    } else {
        let _ = fs::remove_file(handoff_path);
        relaunch_exe(old_exe, tray, None, Some("installer_failed"), None);
    }
    mapped
}

#[cfg(not(windows))]
pub fn run_setup_helper(
    _setup_exe: &Path,
    _log_path: &Path,
    _handoff_path: &Path,
    _old_exe: &Path,
    _old_version: &str,
    _tray: bool,
) -> i32 {
    HELPER_EXIT_INSTALLER_FAILED
}

/// Run the `.old` watchdog helper for portable upgrades:
/// waits for `old_pid` to exit, launches the swapped `target_exe`, verifies `run.json` reports
/// `expected_version` within `PORTABLE_HEALTH_TIMEOUT`, and rolls back `.old` on any failure.
pub fn run_portable_watchdog(
    old_exe: &Path,
    target_exe: &Path,
    expected_version: &str,
    old_version: &str,
    old_pid: u32,
    handoff_path: &Path,
    tray: bool,
) -> i32 {
    let wait_deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < wait_deadline && crate::lifecycle::is_pid_alive(old_pid) {
        std::thread::sleep(Duration::from_millis(100));
    }

    let mut child = match spawn_exe_child(
        target_exe,
        tray,
        Some(old_version),
        None,
        Some(handoff_path),
    ) {
        Ok(c) => c,
        Err(_) => {
            let _ = rollback_portable_binary(old_exe, target_exe);
            let _ = fs::remove_file(handoff_path);
            relaunch_exe(target_exe, tray, None, Some("installer_failed"), None);
            return HELPER_EXIT_INSTALLER_FAILED;
        }
    };

    let healthy = wait_for_run_json_version(
        crate::lifecycle::run_state_file_path().as_deref(),
        expected_version,
        old_pid,
        PORTABLE_HEALTH_TIMEOUT,
        &mut child,
    );
    if healthy {
        0
    } else {
        let _ = child.kill();
        let _ = child.wait();
        let _ = fs::remove_file(handoff_path);
        let _ = rollback_portable_binary(old_exe, target_exe);
        relaunch_exe(target_exe, tray, None, Some("installer_failed"), None);
        HELPER_EXIT_INSTALLER_FAILED
    }
}

/// Poll `run.json` until it reports `expected_version` from a PID other than `old_pid`, or fail
/// early if `child` exits before becoming healthy.
pub fn wait_for_run_json_version(
    run_json_path: Option<&Path>,
    expected_version: &str,
    old_pid: u32,
    timeout: Duration,
    child: &mut std::process::Child,
) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(Some(_)) = child.try_wait() {
            return false;
        }
        if let Some(path) = run_json_path
            && let Ok(raw) = fs::read_to_string(path)
            && let Ok(val) = JsonValue::parse(&raw)
            && let Ok(rs) = crate::lifecycle::RunStateFile::from_json(&val)
            && rs.pid != old_pid
            && rs.version == expected_version
        {
            return true;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    false
}

fn spawn_exe_child(
    exe: &Path,
    tray: bool,
    after_update: Option<&str>,
    update_failed: Option<&str>,
    handoff_path: Option<&Path>,
) -> io::Result<std::process::Child> {
    let mut cmd = Command::new(exe);
    if tray {
        cmd.arg("--tray");
    }
    if let Some(ver) = after_update
        && Version::parse(ver).is_some()
    {
        cmd.arg(format!("--after-update={ver}"));
    }
    if let Some(code) = update_failed {
        cmd.arg(format!("--update-failed={code}"));
    }
    if let Some(hp) = handoff_path {
        cmd.arg("--session-handoff").arg(hp);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS);
    }
    cmd.spawn()
}

fn relaunch_exe(
    exe: &Path,
    tray: bool,
    after_update: Option<&str>,
    update_failed: Option<&str>,
    handoff_path: Option<&Path>,
) {
    let _ = spawn_exe_child(exe, tray, after_update, update_failed, handoff_path);
}

/// Build and write an owner-only session handoff file with 60 s TTL.
pub fn create_session_handoff(
    handoff_path: &Path,
    port: u16,
    cookie_hashes: Vec<String>,
) -> Result<(), UpdateError> {
    let handoff = SessionHandoff {
        port,
        cookie_hashes,
        expires_unix_s: now_unix_secs().saturating_add(SESSION_HANDOFF_TTL_SECS),
    };
    handoff
        .write_secure(handoff_path)
        .map_err(|e| UpdateError::DownloadFailed(format!("failed writing session handoff: {e}")))
}
