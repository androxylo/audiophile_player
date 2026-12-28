// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Minisign-verified update checking, downloading, and one-click upgrades (`ap-10` Step 5).

pub mod apply;
pub mod check;
pub mod keys;
pub mod verify;

#[cfg(test)]
mod tests;

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use audiophile_player_control::state::{BackendError, SharedControl};
use audiophile_player_core::json::JsonValue;
use audiophile_player_core::track_db::now_unix_secs;

use self::check::{CheckOutcome, LatestReleaseInfo};
use self::keys::UPDATE_PUBKEYS;

pub const REPO_OWNER: &str = "androxylo";
pub const REPO_NAME: &str = "audiophile_player";
pub const RELEASES_URL: &str = "https://github.com/androxylo/audiophile_player/releases";
pub const MAX_METADATA_BYTES: usize = 64 * 1024;
pub const MAX_ASSET_BYTES: u64 = 200 * 1024 * 1024;
pub const MAX_NOTES_LINES: usize = 20;
const FIRST_CHECK_DELAY_BASE_S: u64 = 120;
const FIRST_CHECK_JITTER_MAX_S: u64 = 600;
const CHECK_INTERVAL_S: u64 = 86_400;

/// Strict `major.minor.patch` version used for anti-rollback comparisons.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version {
    pub major: u16,
    pub minor: u16,
    pub patch: u16,
}

impl Version {
    /// Parse `"0.7.0"` or `"v0.7.0"`. Rejects pre-releases, build metadata, or extra segments.
    pub fn parse(raw: &str) -> Option<Self> {
        let s = raw.trim().strip_prefix('v').unwrap_or(raw.trim());
        let mut parts = s.split('.');
        let major_s = parts.next()?;
        let minor_s = parts.next()?;
        let patch_s = parts.next()?;
        if parts.next().is_some() {
            return None;
        }
        if [major_s, minor_s, patch_s]
            .iter()
            .any(|p| p.is_empty() || p.len() > 4 || !p.bytes().all(|b| b.is_ascii_digit()))
        {
            return None;
        }
        Some(Self {
            major: major_s.parse().ok()?,
            minor: minor_s.parse().ok()?,
            patch: patch_s.parse().ok()?,
        })
    }

    pub fn current() -> Self {
        Self::parse(env!("CARGO_PKG_VERSION")).unwrap_or(Self {
            major: 0,
            minor: 0,
            patch: 0,
        })
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// Distribution install kind governing whether one-click in-place upgrades are allowed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallKind {
    Msix,
    Setup,
    Portable,
    Bootstrap,
    Scoop,
    Winget,
    Chocolatey,
    Cargo,
}

impl InstallKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Msix => "msix",
            Self::Setup => "setup",
            Self::Portable => "portable",
            Self::Bootstrap => "bootstrap",
            Self::Scoop => "scoop",
            Self::Winget => "winget",
            Self::Chocolatey => "chocolatey",
            Self::Cargo => "cargo",
        }
    }

    pub const fn update_command(self) -> Option<&'static str> {
        match self {
            Self::Msix => Some("Microsoft Store > Library > Get updates"),
            Self::Scoop => Some("scoop update audiophile-player"),
            Self::Winget => Some("winget upgrade --id androxylo.AudiophilePlayer --exact"),
            Self::Chocolatey => Some("choco upgrade audiophile-player"),
            Self::Bootstrap => Some("powershell -ExecutionPolicy Bypass -File bootstrap.ps1"),
            Self::Cargo => Some("cargo binstall audiophile-player"),
            Self::Setup | Self::Portable => None,
        }
    }

    pub const fn is_package_manager(self) -> bool {
        self.update_command().is_some()
    }
}

/// Pure testable MSIX-first install-kind detector.
pub fn detect_install_kind_with_msix(
    is_msix: bool,
    exe: Option<&Path>,
    setup_install_location: Option<&Path>,
    local_app_data: Option<&Path>,
    user_profile: Option<&Path>,
    chocolatey_install: Option<&Path>,
    is_file: impl Fn(&Path) -> bool,
) -> InstallKind {
    if is_msix {
        return InstallKind::Msix;
    }
    detect_install_kind_with_markers(
        exe,
        setup_install_location,
        local_app_data,
        user_profile,
        chocolatey_install,
        is_file,
    )
}

/// Returns `true` when the current process is running inside an MSIX / Microsoft Store package.
#[cfg(windows)]
pub fn is_packaged_msix() -> bool {
    const ERROR_SUCCESS: i32 = 0;
    const ERROR_INSUFFICIENT_BUFFER: i32 = 122;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentPackageFullName(
            package_full_name_length: *mut u32,
            package_full_name: *mut u16,
        ) -> i32;
    }
    let mut len: u32 = 0;
    let rc = unsafe { GetCurrentPackageFullName(&mut len, std::ptr::null_mut()) };
    rc == ERROR_SUCCESS || rc == ERROR_INSUFFICIENT_BUFFER
}

#[cfg(not(windows))]
pub fn is_packaged_msix() -> bool {
    false
}

/// Returns the MSIX Package Family Name (PFN) when packaged (e.g. `Androxylo.AudiophilePlayer_...`),
/// or `None` for unpackaged builds.
#[cfg(windows)]
pub fn current_package_family_name() -> Option<String> {
    const ERROR_SUCCESS: i32 = 0;
    const ERROR_INSUFFICIENT_BUFFER: i32 = 122;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentPackageFamilyName(
            package_family_name_length: *mut u32,
            package_family_name: *mut u16,
        ) -> i32;
    }
    let mut len: u32 = 0;
    let rc = unsafe { GetCurrentPackageFamilyName(&mut len, std::ptr::null_mut()) };
    if rc != ERROR_INSUFFICIENT_BUFFER || len == 0 {
        return None;
    }
    let mut buf = vec![0u16; len as usize];
    let rc2 = unsafe { GetCurrentPackageFamilyName(&mut len, buf.as_mut_ptr()) };
    if rc2 != ERROR_SUCCESS {
        return None;
    }
    while buf.last() == Some(&0) {
        buf.pop();
    }
    let pfn = String::from_utf16_lossy(&buf);
    if pfn.is_empty() { None } else { Some(pfn) }
}

#[cfg(not(windows))]
pub fn current_package_family_name() -> Option<String> {
    None
}

/// Pure testable install-kind detector matching `ap-10 §5a` and Deep Review 3 `ap-distribution`.
pub fn detect_install_kind_for(
    exe: Option<&Path>,
    setup_install_location: Option<&Path>,
    local_app_data: Option<&Path>,
    user_profile: Option<&Path>,
) -> InstallKind {
    detect_install_kind_with_markers(
        exe,
        setup_install_location,
        local_app_data,
        user_profile,
        None,
        |_| false,
    )
}

/// Marker-aware install-kind detector supporting Scoop (`install.json` + `manifest.json`),
/// Cargo (`.crates2.json`), Bootstrap (`install-receipt.yaml`), and Chocolatey (`.nupkg`).
pub fn detect_install_kind_with_markers(
    exe: Option<&Path>,
    setup_install_location: Option<&Path>,
    local_app_data: Option<&Path>,
    user_profile: Option<&Path>,
    chocolatey_install: Option<&Path>,
    is_file: impl Fn(&Path) -> bool,
) -> InstallKind {
    let Some(exe) = exe else {
        return InstallKind::Portable;
    };
    let norm = |p: &Path| {
        p.to_string_lossy()
            .trim()
            .trim_matches('"')
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_ascii_lowercase()
    };
    let exe_dir_path = exe.parent();
    let exe_dir = exe_dir_path.map(norm).unwrap_or_default();
    let exe_lower = norm(exe);

    // Chocolatey installs the Inno Setup exe into Program Files, so check its nupkg marker
    // before Setup to keep Chocolatey's version record authoritative.
    if let Some(choco_root) = chocolatey_install
        && is_file(
            &choco_root
                .join("lib")
                .join("audiophile-player")
                .join("audiophile-player.nupkg"),
        )
        && setup_install_location.is_some_and(|loc| {
            let loc_norm = norm(loc);
            !loc_norm.is_empty() && exe_dir == loc_norm
        })
    {
        return InstallKind::Chocolatey;
    }

    if let Some(loc) = setup_install_location {
        let loc_norm = norm(loc);
        if !loc_norm.is_empty() && exe_dir == loc_norm {
            return InstallKind::Setup;
        }
    }
    if exe_dir_path.is_some_and(|d| is_file(&d.join("unins000.exe"))) {
        return InstallKind::Setup;
    }
    if exe_lower.contains("\\scoop\\apps\\audiophile-player\\")
        || exe_dir_path
            .is_some_and(|d| is_file(&d.join("install.json")) && is_file(&d.join("manifest.json")))
    {
        return InstallKind::Scoop;
    }
    if let Some(lad) = local_app_data {
        let winget_pkgs = format!("{}\\microsoft\\winget\\packages\\", norm(lad));
        let winget_links = format!("{}\\microsoft\\winget\\links\\", norm(lad));
        if exe_lower.starts_with(&winget_pkgs) || exe_lower.starts_with(&winget_links) {
            return InstallKind::Winget;
        }
    }
    if exe_lower.contains("\\winget\\packages\\") || exe_lower.contains("\\winget\\links\\") {
        return InstallKind::Winget;
    }
    if let Some(up) = user_profile {
        let cargo_bin = format!("{}\\.cargo\\bin", norm(up));
        if exe_dir == cargo_bin {
            return InstallKind::Cargo;
        }
    }
    if exe_lower.contains("\\.cargo\\bin\\")
        || exe_dir_path
            .and_then(Path::parent)
            .is_some_and(|r| is_file(&r.join(".crates2.json")))
    {
        return InstallKind::Cargo;
    }
    for dir in [
        exe_dir_path,
        exe_dir_path.and_then(Path::parent),
        exe_dir_path.and_then(Path::parent).and_then(Path::parent),
    ]
    .into_iter()
    .flatten()
    {
        if is_file(&dir.join("install-receipt.yaml")) {
            return InstallKind::Bootstrap;
        }
    }
    InstallKind::Portable
}

/// Detect the running executable's [`InstallKind`].
pub fn detect_install_kind() -> InstallKind {
    if is_packaged_msix() {
        return InstallKind::Msix;
    }
    let exe = std::env::current_exe().ok();
    let setup_loc = read_hklm_setup_install_location();
    let local_app_data = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    let user_profile = std::env::var_os("USERPROFILE").map(PathBuf::from);
    let choco = std::env::var_os("ChocolateyInstall").map(PathBuf::from);
    detect_install_kind_with_markers(
        exe.as_deref(),
        setup_loc.as_deref(),
        local_app_data.as_deref(),
        user_profile.as_deref(),
        choco.as_deref(),
        |p| p.is_file(),
    )
}

#[cfg(windows)]
fn read_hklm_setup_install_location() -> Option<PathBuf> {
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_32KEY, KEY_WOW64_64KEY, REG_EXPAND_SZ,
        REG_SZ, RegCloseKey, RegOpenKeyExW, RegQueryValueExW,
    };
    const SUBKEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\{D2873042-3D63-4A0B-B004-76820367986C}_is1";
    let sub_w: Vec<u16> = format!("{SUBKEY}\0").encode_utf16().collect();
    let val_w: Vec<u16> = "InstallLocation\0".encode_utf16().collect();

    for view in [KEY_WOW64_64KEY, KEY_WOW64_32KEY] {
        let mut hkey: HKEY = std::ptr::null_mut();
        let rc = unsafe {
            RegOpenKeyExW(
                HKEY_LOCAL_MACHINE,
                sub_w.as_ptr(),
                0,
                KEY_READ | view,
                &mut hkey,
            )
        };
        if rc != 0 || hkey.is_null() {
            continue;
        }
        let mut ty: u32 = 0;
        let mut cb: u32 = 0;
        let q1 = unsafe {
            RegQueryValueExW(
                hkey,
                val_w.as_ptr(),
                std::ptr::null(),
                &mut ty,
                std::ptr::null_mut(),
                &mut cb,
            )
        };
        if q1 == 0 && (ty == REG_SZ || ty == REG_EXPAND_SZ) && cb > 0 && cb <= 8192 {
            let mut buf = vec![0u16; (cb as usize).div_ceil(2)];
            let q2 = unsafe {
                RegQueryValueExW(
                    hkey,
                    val_w.as_ptr(),
                    std::ptr::null(),
                    &mut ty,
                    buf.as_mut_ptr() as *mut u8,
                    &mut cb,
                )
            };
            unsafe {
                let _ = RegCloseKey(hkey);
            }
            if q2 == 0 {
                let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
                let s = String::from_utf16_lossy(&buf[..end]).trim().to_string();
                if !s.is_empty() {
                    return Some(PathBuf::from(s));
                }
            }
        } else {
            unsafe {
                let _ = RegCloseKey(hkey);
            }
        }
    }
    None
}

#[cfg(not(windows))]
fn read_hklm_setup_install_location() -> Option<PathBuf> {
    None
}

/// Stable error codes exposed in `ap.update/1` (`error_code`).
#[derive(Debug, Clone)]
pub enum UpdateError {
    Network(String),
    DownloadFailed(String),
    SignatureInvalid(String),
    ChecksumMismatch(String),
    DiskFull(String),
    NotWritable(String),
    Cancelled,
}

impl UpdateError {
    pub const fn code(&self) -> Option<&'static str> {
        match self {
            Self::Network(_) => Some("network"),
            Self::DownloadFailed(_) => Some("download_failed"),
            Self::SignatureInvalid(_) => Some("signature_invalid"),
            Self::ChecksumMismatch(_) => Some("checksum_mismatch"),
            Self::DiskFull(_) => Some("disk_full"),
            Self::NotWritable(_) => Some("not_writable"),
            Self::Cancelled => None,
        }
    }
}

impl fmt::Display for UpdateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Network(m)
            | Self::DownloadFailed(m)
            | Self::SignatureInvalid(m)
            | Self::ChecksumMismatch(m)
            | Self::DiskFull(m)
            | Self::NotWritable(m) => f.write_str(m),
            Self::Cancelled => f.write_str("update cancelled"),
        }
    }
}

/// One-shot launch arguments passed by the update helper or `.old` watchdog.
/// Stripped before `run.json` `argv` is recorded so restarts never replay them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UpdateLaunchArgs {
    pub after_update: Option<String>,
    pub update_failed: Option<String>,
    pub session_handoff: Option<PathBuf>,
}

/// Persisted state file `%LOCALAPPDATA%\audiophile-player\update.json`.
#[derive(Debug, Clone, Default)]
pub struct UpdateStateFile {
    pub last_check_unix_s: Option<u64>,
    pub etag: Option<String>,
    pub latest: Option<LatestReleaseInfo>,
    pub dismissed: Option<String>,
}

impl UpdateStateFile {
    pub fn load(path: &Path) -> Self {
        let Ok(raw) = fs::read_to_string(path) else {
            return Self::default();
        };
        let Ok(val) = JsonValue::parse(&raw) else {
            return Self::default();
        };
        Self {
            last_check_unix_s: val.get("last_check_unix_s").and_then(JsonValue::as_u64),
            etag: val
                .get("etag")
                .and_then(JsonValue::as_str)
                .map(str::to_string),
            latest: val.get("latest").and_then(LatestReleaseInfo::from_json),
            dismissed: val
                .get("dismissed")
                .and_then(JsonValue::as_str)
                .and_then(|s| Version::parse(s).map(|v| v.to_string())),
        }
    }

    pub fn save(&self, path: &Path) {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let body = JsonValue::obj(vec![
            (
                "last_check_unix_s",
                self.last_check_unix_s
                    .map_or(JsonValue::Null, JsonValue::from),
            ),
            ("etag", JsonValue::opt_str(self.etag.as_deref())),
            (
                "latest",
                self.latest
                    .as_ref()
                    .map_or(JsonValue::Null, LatestReleaseInfo::to_json),
            ),
            ("dismissed", JsonValue::opt_str(self.dismissed.as_deref())),
        ])
        .to_pretty_string();
        let tmp = path.with_extension("json.tmp");
        if fs::write(&tmp, body.as_bytes()).is_ok() {
            let _ = fs::rename(&tmp, path);
        }
    }
}

pub fn update_state_file_path() -> Option<PathBuf> {
    crate::lifecycle::run_state_file_path().and_then(|p| p.parent().map(|d| d.join("update.json")))
}

pub fn updates_work_dir() -> Option<PathBuf> {
    crate::lifecycle::run_state_file_path().and_then(|p| p.parent().map(|d| d.join("updates")))
}

pub fn is_env_disabled() -> bool {
    std::env::var("AP_NO_UPDATE_CHECK")
        .is_ok_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes" | "YES"))
}

struct UpdateInner {
    state: String,
    current: Version,
    install_kind: InstallKind,
    check_enabled: bool,
    env_disabled: bool,
    progress: Option<f64>,
    error_code: Option<String>,
    persisted: UpdateStateFile,
    logged_version: Option<String>,
    worker_busy: bool,
}

impl UpdateInner {
    fn recompute_idle_state(&mut self) {
        if self.worker_busy {
            return;
        }
        if !self.check_enabled || self.env_disabled {
            self.state = "disabled".to_string();
            return;
        }
        if let Some(ref latest) = self.persisted.latest
            && let Some(lv) = Version::parse(&latest.version)
            && lv > self.current
        {
            if self.persisted.dismissed.as_deref() == Some(latest.version.as_str()) {
                self.state = "dismissed".to_string();
            } else {
                self.state = "available".to_string();
            }
            return;
        }
        if self.persisted.last_check_unix_s.is_some() {
            self.state = "up_to_date".to_string();
        } else {
            self.state = "idle".to_string();
        }
    }

    fn status_json(&self) -> JsonValue {
        let latest_ver = self
            .persisted
            .latest
            .as_ref()
            .filter(|l| Version::parse(&l.version).is_some_and(|lv| lv > self.current))
            .map(|l| l.version.as_str());
        let release_url = self
            .persisted
            .latest
            .as_ref()
            .filter(|_| latest_ver.is_some())
            .map(|l| l.release_url.as_str());
        JsonValue::obj(vec![
            ("state", JsonValue::from(self.state.as_str())),
            ("current", JsonValue::from(self.current.to_string())),
            ("latest", JsonValue::opt_str(latest_ver)),
            ("install_kind", JsonValue::from(self.install_kind.as_str())),
            ("release_url", JsonValue::opt_str(release_url)),
            (
                "progress",
                self.progress.map_or(JsonValue::Null, |p| {
                    JsonValue::Float((p * 1000.0).round() / 1000.0)
                }),
            ),
            ("error_code", JsonValue::opt_str(self.error_code.as_deref())),
            (
                "last_check_unix_s",
                self.persisted
                    .last_check_unix_s
                    .map_or(JsonValue::Null, JsonValue::from),
            ),
            (
                "dismissed",
                JsonValue::opt_str(self.persisted.dismissed.as_deref()),
            ),
            (
                "command",
                JsonValue::opt_str(self.install_kind.update_command()),
            ),
            (
                "check_enabled",
                JsonValue::from(self.check_enabled && !self.env_disabled),
            ),
        ])
    }

    /// Full `GET /api/v1/update` (`ap.update/1`) payload.
    /// `latest` is `{ version, notes }` matching `app.js`'s `openReleaseNotes()`.
    fn api_json(&self) -> JsonValue {
        let latest_obj = self
            .persisted
            .latest
            .as_ref()
            .filter(|l| Version::parse(&l.version).is_some_and(|lv| lv > self.current))
            .map(|l| {
                JsonValue::obj(vec![
                    ("version", JsonValue::from(l.version.as_str())),
                    (
                        "notes",
                        JsonValue::Array(l.notes.iter().cloned().map(JsonValue::from).collect()),
                    ),
                ])
            })
            .unwrap_or(JsonValue::Null);
        let release_url = self
            .persisted
            .latest
            .as_ref()
            .filter(|l| Version::parse(&l.version).is_some_and(|lv| lv > self.current))
            .map(|l| l.release_url.as_str());
        JsonValue::obj(vec![
            ("schema", JsonValue::from("ap.update/1")),
            ("state", JsonValue::from(self.state.as_str())),
            ("current", JsonValue::from(self.current.to_string())),
            ("latest", latest_obj),
            ("install_kind", JsonValue::from(self.install_kind.as_str())),
            ("release_url", JsonValue::opt_str(release_url)),
            ("releases_url", JsonValue::from(RELEASES_URL)),
            (
                "progress",
                self.progress.map_or(JsonValue::Null, |p| {
                    JsonValue::Float((p * 1000.0).round() / 1000.0)
                }),
            ),
            ("error_code", JsonValue::opt_str(self.error_code.as_deref())),
            (
                "last_check_unix_s",
                self.persisted
                    .last_check_unix_s
                    .map_or(JsonValue::Null, JsonValue::from),
            ),
            (
                "dismissed",
                JsonValue::opt_str(self.persisted.dismissed.as_deref()),
            ),
            (
                "command",
                JsonValue::opt_str(self.install_kind.update_command()),
            ),
            (
                "check_enabled",
                JsonValue::from(self.check_enabled && !self.env_disabled),
            ),
        ])
    }
}

/// Process-wide coordinator for update checks, signature verification, and one-click upgrades.
pub struct UpdateManager {
    inner: Mutex<UpdateInner>,
    shared: Arc<SharedControl>,
    state_path: Option<PathBuf>,
    work_dir: Option<PathBuf>,
    cancel_flag: Arc<AtomicBool>,
    shutdown_flag: Arc<AtomicBool>,
    wake_cv: Condvar,
    http_port: u16,
    tray_mode: bool,
    on_portable_ready_to_exit: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl UpdateManager {
    pub fn new(
        shared: Arc<SharedControl>,
        check_enabled: bool,
        http_port: u16,
        tray_mode: bool,
        initial_error_code: Option<String>,
    ) -> Arc<Self> {
        let state_path = update_state_file_path();
        let work_dir = updates_work_dir();
        let persisted = state_path
            .as_deref()
            .map(UpdateStateFile::load)
            .unwrap_or_default();
        let install_kind = detect_install_kind();
        let env_disabled = is_env_disabled() || install_kind == InstallKind::Msix;
        let mut inner = UpdateInner {
            state: "idle".to_string(),
            current: Version::current(),
            install_kind,
            check_enabled,
            env_disabled,
            progress: None,
            error_code: initial_error_code.clone(),
            persisted,
            logged_version: None,
            worker_busy: false,
        };
        if initial_error_code.is_some() {
            inner.state = "failed".to_string();
        } else {
            inner.recompute_idle_state();
        }
        let status_json = inner.status_json();
        shared.set_update_status(Some(status_json));
        Arc::new(Self {
            inner: Mutex::new(inner),
            shared,
            state_path,
            work_dir,
            cancel_flag: Arc::new(AtomicBool::new(false)),
            shutdown_flag: Arc::new(AtomicBool::new(false)),
            wake_cv: Condvar::new(),
            http_port,
            tray_mode,
            on_portable_ready_to_exit: Mutex::new(None),
        })
    }

    /// Attach callback invoked once the portable `.old` watchdog is spawned so the old process
    /// exits cleanly and releases the single-instance mutex.
    pub fn set_portable_exit_hook(&self, hook: Arc<dyn Fn() + Send + Sync>) {
        *self
            .on_portable_ready_to_exit
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(hook);
    }

    /// Hot-apply `updates.check` toggled via `POST /api/v1/settings`.
    pub fn set_check_enabled(&self, enabled: bool) {
        let status = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.check_enabled = enabled;
            if !inner.worker_busy && inner.state != "failed" {
                inner.recompute_idle_state();
            }
            inner.status_json()
        };
        self.shared.set_update_status(Some(status));
        self.wake_cv.notify_all();
    }

    pub fn shutdown(&self) {
        self.shutdown_flag.store(true, Ordering::SeqCst);
        self.cancel_flag.store(true, Ordering::SeqCst);
        self.wake_cv.notify_all();
    }

    /// Start the background daily update-check thread (`2 min + 0..10 min` jitter, then `24 h`).
    pub fn spawn_background_checker(self: &Arc<Self>) {
        let mgr = Arc::clone(self);
        let _ = thread::Builder::new()
            .name("ap-update-check".to_string())
            .spawn(move || mgr.background_loop());
    }

    fn background_loop(&self) {
        // Compute 0..=600 s jitter from OS CSPRNG hex without extra deps.
        let jitter_s = audiophile_player_control::state::generate_random_hex_32()
            .ok()
            .and_then(|h| u64::from_str_radix(&h[..8], 16).ok())
            .map_or(180, |n| n % (FIRST_CHECK_JITTER_MAX_S + 1));
        let mut next_delay = Duration::from_secs(FIRST_CHECK_DELAY_BASE_S + jitter_s);

        loop {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let (new_guard, _) = self
                .wake_cv
                .wait_timeout_while(inner, next_delay, |_| {
                    !self.shutdown_flag.load(Ordering::Relaxed)
                })
                .unwrap_or_else(|e| e.into_inner());
            inner = new_guard;
            if self.shutdown_flag.load(Ordering::Relaxed) {
                return;
            }
            let should_check = inner.check_enabled
                && !inner.env_disabled
                && !inner.worker_busy
                && inner
                    .persisted
                    .last_check_unix_s
                    .is_none_or(|ts| now_unix_secs().saturating_sub(ts) >= CHECK_INTERVAL_S);
            drop(inner);

            if should_check {
                self.run_check_sync();
            }
            next_delay = Duration::from_secs(CHECK_INTERVAL_S);
        }
    }

    pub fn api_get(&self) -> JsonValue {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .api_json()
    }

    pub fn start_check(self: &Arc<Self>) -> JsonValue {
        let (started, payload) = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if inner.worker_busy || inner.env_disabled {
                (false, inner.api_json())
            } else {
                inner.worker_busy = true;
                inner.state = "checking".to_string();
                inner.error_code = None;
                inner.progress = None;
                self.shared.set_update_status(Some(inner.status_json()));
                (true, inner.api_json())
            }
        };
        if started {
            let mgr = Arc::clone(self);
            let _ = thread::Builder::new()
                .name("ap-update-now".to_string())
                .spawn(move || mgr.run_check_sync_inner(true));
        }
        payload
    }

    pub fn run_check_sync(&self) {
        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if inner.worker_busy {
                return;
            }
            inner.worker_busy = true;
            inner.state = "checking".to_string();
            inner.error_code = None;
            self.shared.set_update_status(Some(inner.status_json()));
        }
        self.run_check_sync_inner(false);
    }

    fn run_check_sync_inner(&self, manual: bool) {
        let etag = self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .persisted
            .etag
            .clone();
        let outcome = check::fetch_latest_release(etag.as_deref());
        let mut notify_line: Option<String> = None;
        let status = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.worker_busy = false;
            match outcome {
                Ok(CheckOutcome::NotModified { etag }) => {
                    inner.persisted.last_check_unix_s = Some(now_unix_secs());
                    inner.persisted.etag = etag;
                    inner.recompute_idle_state();
                    if let Some(ref p) = self.state_path {
                        inner.persisted.save(p);
                    }
                }
                Ok(CheckOutcome::Release { info, etag }) => {
                    let is_newer =
                        Version::parse(&info.version).is_some_and(|lv| lv > inner.current);
                    inner.persisted.last_check_unix_s = Some(now_unix_secs());
                    inner.persisted.etag = etag;
                    inner.persisted.latest = Some(info.clone());
                    inner.recompute_idle_state();
                    if let Some(ref p) = self.state_path {
                        inner.persisted.save(p);
                    }
                    if is_newer && inner.logged_version.as_deref() != Some(info.version.as_str()) {
                        inner.logged_version = Some(info.version.clone());
                        notify_line = Some(match inner.install_kind.update_command() {
                            Some(cmd) => {
                                format!("update available: {} (run '{cmd}')", info.version)
                            }
                            None => format!("update available: {}", info.version),
                        });
                    }
                }
                Err(err) => {
                    if manual {
                        inner.state = "check_failed".to_string();
                        inner.error_code = err.code().map(str::to_string);
                    } else {
                        inner.recompute_idle_state();
                    }
                    inner.persisted.last_check_unix_s = Some(now_unix_secs());
                    if let Some(ref p) = self.state_path {
                        inner.persisted.save(p);
                    }
                    eprintln!("  [update check] {err}");
                }
            }
            inner.status_json()
        };
        if let Some(line) = notify_line {
            if !self.tray_mode {
                eprintln!("  [{line}]");
            }
            self.shared.record_action(line);
        }
        self.shared.set_update_status(Some(status));
    }

    pub fn dismiss(&self, body: &JsonValue) -> Result<JsonValue, BackendError> {
        let req_ver = body.get("version").and_then(JsonValue::as_str);
        let (status, api) = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let target = req_ver
                .map(str::to_string)
                .or_else(|| inner.persisted.latest.as_ref().map(|l| l.version.clone()));
            if let Some(v) = target {
                if Version::parse(&v).is_none() {
                    return Err(BackendError::bad_request(format!("invalid version '{v}'")));
                }
                inner.persisted.dismissed = Some(v);
                if !inner.worker_busy {
                    inner.state = "dismissed".to_string();
                }
                if let Some(ref p) = self.state_path {
                    inner.persisted.save(p);
                }
            }
            (inner.status_json(), inner.api_json())
        };
        self.shared.set_update_status(Some(status));
        Ok(api)
    }

    pub fn cancel(&self) -> JsonValue {
        self.cancel_flag.store(true, Ordering::SeqCst);
        self.api_get()
    }

    pub fn start_install(self: &Arc<Self>, body: &JsonValue) -> Result<JsonValue, BackendError> {
        let requested_ver = body
            .get("version")
            .and_then(JsonValue::as_str)
            .map(str::trim)
            .unwrap_or("");
        let when_str = body
            .get("when")
            .and_then(JsonValue::as_str)
            .map(str::trim)
            .unwrap_or("now");
        let after_track = match when_str.to_ascii_lowercase().as_str() {
            "" | "now" => false,
            "after_track" | "after-track" => true,
            other => {
                return Err(BackendError::bad_request(format!(
                    "invalid 'when' value '{other}'; expected 'now' or 'after_track'"
                )));
            }
        };

        let (release, install_kind, current, payload) = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if inner.install_kind.is_package_manager() {
                let cmd = inner.install_kind.update_command().unwrap_or("");
                return Err(BackendError::conflict_code(
                    "managed_by_package_manager",
                    format!("run '{cmd}' to update"),
                ));
            }
            if inner.worker_busy {
                return Err(BackendError::conflict("an update task is already running"));
            }
            let Some(latest) = inner.persisted.latest.clone() else {
                return Err(BackendError::conflict("no update available to install"));
            };
            let Some(latest_ver) = Version::parse(&latest.version) else {
                return Err(BackendError::conflict("no valid update version available"));
            };
            if latest_ver <= inner.current {
                return Err(BackendError::conflict("already on the latest version"));
            }
            if requested_ver.is_empty() || requested_ver != latest.version {
                return Err(BackendError::conflict(format!(
                    "requested version '{requested_ver}' does not match latest '{}'",
                    latest.version
                )));
            }
            if !matches!(inner.state.as_str(), "available" | "dismissed" | "failed") {
                return Err(BackendError::conflict("no update available to install"));
            }

            if inner.install_kind == InstallKind::Portable
                && let Ok(exe) = std::env::current_exe()
                && let Some(dir) = exe.parent()
                && !apply::is_dir_writable(dir)
            {
                inner.state = "failed".to_string();
                inner.error_code = Some("not_writable".to_string());
                inner.progress = None;
                let st = inner.status_json();
                let api = inner.api_json();
                drop(inner);
                self.shared.set_update_status(Some(st));
                return Ok(api);
            }

            self.cancel_flag.store(false, Ordering::SeqCst);
            inner.worker_busy = true;
            inner.state = "downloading".to_string();
            inner.error_code = None;
            inner.progress = Some(0.0);
            self.shared.set_update_status(Some(inner.status_json()));
            (latest, inner.install_kind, inner.current, inner.api_json())
        };

        let mgr = Arc::clone(self);
        let _ = thread::Builder::new()
            .name("ap-update-install".to_string())
            .spawn(move || mgr.run_install_worker(release, install_kind, current, after_track));
        Ok(payload)
    }

    fn set_phase(&self, state: &str, progress: Option<f64>, error_code: Option<&str>, busy: bool) {
        let status = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.state = state.to_string();
            inner.progress = progress;
            inner.error_code = error_code.map(str::to_string);
            inner.worker_busy = busy;
            inner.status_json()
        };
        self.shared.set_update_status(Some(status));
    }

    fn fail_and_cleanup(&self, ver_dir: Option<&Path>, err: UpdateError) {
        if let Some(dir) = ver_dir {
            let _ = fs::remove_dir_all(dir);
        }
        if matches!(err, UpdateError::Cancelled) {
            let status = {
                let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                inner.worker_busy = false;
                inner.progress = None;
                inner.error_code = None;
                inner.recompute_idle_state();
                inner.status_json()
            };
            self.shared.set_update_status(Some(status));
            self.shared.record_action("Update cancelled");
            return;
        }
        let code = err.code().unwrap_or("download_failed");
        eprintln!("  [update] failed ({code}): {err}");
        self.shared
            .record_action(format!("Update failed ({code}): {err}"));
        self.set_phase("failed", None, Some(code), false);
    }

    fn run_install_worker(
        &self,
        release: LatestReleaseInfo,
        install_kind: InstallKind,
        current: Version,
        after_track: bool,
    ) {
        let Some(base_work) = self.work_dir.clone() else {
            self.fail_and_cleanup(
                None,
                UpdateError::DownloadFailed("LOCALAPPDATA unavailable".to_string()),
            );
            return;
        };
        let ver_dir = base_work.join(&release.version);
        if let Err(e) = fs::create_dir_all(&ver_dir) {
            self.fail_and_cleanup(
                None,
                UpdateError::DownloadFailed(format!("create updates dir failed: {e}")),
            );
            return;
        }

        // 1. Download SHA256SUMS + SHA256SUMS.minisig (<= 64 KiB each).
        let Some(sums_asset) = release.find_asset("SHA256SUMS") else {
            self.fail_and_cleanup(
                Some(&ver_dir),
                UpdateError::SignatureInvalid("release missing SHA256SUMS".to_string()),
            );
            return;
        };
        let Some(sig_asset) = release.find_asset("SHA256SUMS.minisig") else {
            self.fail_and_cleanup(
                Some(&ver_dir),
                UpdateError::SignatureInvalid("release missing SHA256SUMS.minisig".to_string()),
            );
            return;
        };

        let sums_bytes = match check::download_bytes(
            &sums_asset.download_url,
            MAX_METADATA_BYTES,
            &self.cancel_flag,
        ) {
            Ok(b) => b,
            Err(e) => {
                self.fail_and_cleanup(Some(&ver_dir), e);
                return;
            }
        };
        let sig_bytes = match check::download_bytes(
            &sig_asset.download_url,
            MAX_METADATA_BYTES,
            &self.cancel_flag,
        ) {
            Ok(b) => b,
            Err(e) => {
                self.fail_and_cleanup(Some(&ver_dir), e);
                return;
            }
        };
        let Ok(sig_text) = String::from_utf8(sig_bytes) else {
            self.fail_and_cleanup(
                Some(&ver_dir),
                UpdateError::SignatureInvalid("SHA256SUMS.minisig is not valid UTF-8".to_string()),
            );
            return;
        };

        // 2. Verify minisign signature, trusted comment, and anti-rollback BEFORE downloading binary.
        self.set_phase("verifying", None, None, true);
        if let Err(e) = verify::verify_sha256sums_signature(
            &sums_bytes,
            &sig_text,
            &release.tag_name,
            &current,
            &UPDATE_PUBKEYS,
        ) {
            self.fail_and_cleanup(Some(&ver_dir), e);
            return;
        }
        let Ok(sums_text) = std::str::from_utf8(&sums_bytes) else {
            self.fail_and_cleanup(
                Some(&ver_dir),
                UpdateError::SignatureInvalid("SHA256SUMS is not valid UTF-8".to_string()),
            );
            return;
        };

        let asset_name = match install_kind {
            InstallKind::Setup => {
                format!("audiophile-player-setup-v{}-win-x64.exe", release.version)
            }
            InstallKind::Portable => format!("audiophile-player-v{}-win-x64.zip", release.version),
            _ => {
                self.fail_and_cleanup(
                    Some(&ver_dir),
                    UpdateError::DownloadFailed("managed by package manager".to_string()),
                );
                return;
            }
        };
        let Some(expected_hash) = verify::parse_sha256sums_for_asset(sums_text, &asset_name) else {
            self.fail_and_cleanup(
                Some(&ver_dir),
                UpdateError::SignatureInvalid(format!("SHA256SUMS missing entry for {asset_name}")),
            );
            return;
        };
        let Some(bin_asset) = release.find_asset(&asset_name) else {
            self.fail_and_cleanup(
                Some(&ver_dir),
                UpdateError::DownloadFailed(format!("release missing asset {asset_name}")),
            );
            return;
        };

        // 3. Download asset (resumable, progress updates, hard 200 MiB cap).
        self.set_phase("downloading", Some(0.0), None, true);
        let asset_path = ver_dir.join(&asset_name);
        let mut last_reported = -1.0f64;
        let dl_res = check::download_file_resumable(
            &bin_asset.download_url,
            &asset_path,
            bin_asset.size,
            MAX_ASSET_BYTES,
            &self.cancel_flag,
            |p| {
                if (p - last_reported).abs() >= 0.02 || p >= 1.0 {
                    last_reported = p;
                    self.set_phase("downloading", Some(p), None, true);
                }
            },
        );
        if let Err(e) = dl_res {
            self.fail_and_cleanup(Some(&ver_dir), e);
            return;
        }

        // 4. Hash downloaded asset with BCrypt SHA-256 and match signed manifest line.
        self.set_phase("verifying", None, None, true);
        let actual_hash = match verify::sha256_file(&asset_path) {
            Ok(h) => h,
            Err(e) => {
                self.fail_and_cleanup(Some(&ver_dir), e);
                return;
            }
        };
        if !verify::constant_time_eq_32(&actual_hash, &expected_hash) {
            self.fail_and_cleanup(
                Some(&ver_dir),
                UpdateError::ChecksumMismatch(format!("SHA-256 mismatch for {asset_name}")),
            );
            return;
        }

        // 5. Optional wait for current track to finish if user chose "Update after this track".
        if after_track {
            let start_track = self.shared.snapshot().current_track;
            loop {
                if self.cancel_flag.load(Ordering::Relaxed)
                    || self.shutdown_flag.load(Ordering::Relaxed)
                {
                    self.fail_and_cleanup(Some(&ver_dir), UpdateError::Cancelled);
                    return;
                }
                let snap = self.shared.snapshot();
                if !snap.is_playing || snap.current_track != start_track {
                    break;
                }
                thread::sleep(Duration::from_millis(250));
            }
        }

        // 6. Write owner-only session handoff file (60 s TTL) so open tabs reconnect cleanly.
        self.set_phase("installing", None, None, true);
        let handoff_path = base_work.join("session-handoff.json");
        let hashes = self.shared.active_session_hashes();
        if let Err(e) = apply::create_session_handoff(&handoff_path, self.http_port, hashes) {
            self.fail_and_cleanup(Some(&ver_dir), e);
            return;
        }

        let Ok(current_exe) = std::env::current_exe() else {
            let _ = fs::remove_file(&handoff_path);
            self.fail_and_cleanup(
                Some(&ver_dir),
                UpdateError::DownloadFailed("current_exe unavailable".to_string()),
            );
            return;
        };

        match install_kind {
            InstallKind::Setup => {
                let helper_exe = base_work.join("helper.exe");
                if let Err(e) = fs::copy(&current_exe, &helper_exe) {
                    let _ = fs::remove_file(&handoff_path);
                    self.fail_and_cleanup(
                        Some(&ver_dir),
                        UpdateError::DownloadFailed(format!("copy helper.exe failed: {e}")),
                    );
                    return;
                }
                let log_path = ver_dir.join("install.log");
                let mut cmd = Command::new(&helper_exe);
                cmd.arg("--apply-update")
                    .arg(&asset_path)
                    .arg("--log")
                    .arg(&log_path)
                    .arg("--session-handoff")
                    .arg(&handoff_path)
                    .arg("--old-exe")
                    .arg(&current_exe)
                    .arg("--old-version")
                    .arg(current.to_string());
                if self.tray_mode {
                    cmd.arg("--tray");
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
                let mut child = match cmd.spawn() {
                    Ok(c) => c,
                    Err(e) => {
                        let _ = fs::remove_file(&handoff_path);
                        self.fail_and_cleanup(
                            Some(&ver_dir),
                            UpdateError::DownloadFailed(format!("spawn helper failed: {e}")),
                        );
                        return;
                    }
                };
                match child.wait() {
                    Ok(st) if st.code() == Some(apply::HELPER_EXIT_UAC_DECLINED) => {
                        let _ = fs::remove_file(&handoff_path);
                        self.set_phase("failed", None, Some("uac_declined"), false);
                        self.shared
                            .record_action("Update cancelled: Windows permission was declined");
                    }
                    Ok(st) if st.code() == Some(0) => {
                        // Helper will relaunch the updated binary.
                    }
                    _ => {
                        let _ = fs::remove_file(&handoff_path);
                        self.set_phase("failed", None, Some("installer_failed"), false);
                        self.shared
                            .record_action("Update installer failed; previous version kept");
                    }
                }
            }
            InstallKind::Portable => {
                let extract_dir = ver_dir.join("extract");
                let new_exe = match apply::extract_portable_exe(&asset_path, &extract_dir) {
                    Ok(p) => p,
                    Err(e) => {
                        let _ = fs::remove_file(&handoff_path);
                        self.fail_and_cleanup(Some(&ver_dir), e);
                        return;
                    }
                };
                let old_exe = apply::old_exe_path_for(&current_exe);
                if let Err(err) = apply::swap_portable_binary(&current_exe, &new_exe, &old_exe) {
                    let _ = fs::remove_file(&handoff_path);
                    self.fail_and_cleanup(Some(&ver_dir), UpdateError::DownloadFailed(err));
                    return;
                }
                let mut cmd = Command::new(&old_exe);
                cmd.arg("--verify-portable-update")
                    .arg("--old-exe")
                    .arg(&old_exe)
                    .arg("--target-exe")
                    .arg(&current_exe)
                    .arg("--expected-version")
                    .arg(&release.version)
                    .arg("--old-version")
                    .arg(current.to_string())
                    .arg("--old-pid")
                    .arg(std::process::id().to_string())
                    .arg("--session-handoff")
                    .arg(&handoff_path);
                if self.tray_mode {
                    cmd.arg("--tray");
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
                if let Err(e) = cmd.spawn() {
                    let _ = apply::rollback_portable_binary(&old_exe, &current_exe);
                    let _ = fs::remove_file(&handoff_path);
                    self.fail_and_cleanup(
                        Some(&ver_dir),
                        UpdateError::DownloadFailed(format!("spawn watchdog failed: {e}")),
                    );
                    return;
                }
                if let Some(hook) = self
                    .on_portable_ready_to_exit
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone()
                {
                    hook();
                }
            }
            _ => {}
        }
    }
}

/// CLI entrypoint for `audiophile-player update [--install] [--json]`.
pub fn run_update_cli(install: bool, as_json: bool) -> Result<(), crate::exit_codes::CliError> {
    use crate::exit_codes::CliError;
    use crate::lifecycle::{RunStateFile, api_v1_request, is_pid_alive};

    // Microsoft Store (MSIX) builds must never poll GitHub or self-update; the Store owns updates.
    if detect_install_kind() == InstallKind::Msix {
        let cur = Version::current();
        let cmd = InstallKind::Msix.update_command().unwrap_or_default();
        if install {
            return Err(CliError::general(format!(
                "Updates for the Microsoft Store build are managed by Microsoft Store (open {cmd})."
            )));
        }
        if as_json {
            let doc = JsonValue::obj(vec![
                ("schema", JsonValue::from("ap.update/1")),
                ("state", JsonValue::from("disabled")),
                ("current", JsonValue::from(cur.to_string())),
                ("latest", JsonValue::Null),
                ("install_kind", JsonValue::from(InstallKind::Msix.as_str())),
                ("release_url", JsonValue::Null),
                ("releases_url", JsonValue::from(RELEASES_URL)),
                ("progress", JsonValue::Null),
                ("error_code", JsonValue::Null),
                ("last_check_unix_s", JsonValue::Null),
                ("dismissed", JsonValue::Null),
                ("command", JsonValue::from(cmd)),
                ("check_enabled", JsonValue::from(false)),
            ]);
            println!("{}", doc.to_pretty_string());
        } else {
            println!(
                "Audiophile Player v{cur} (Microsoft Store): updates are managed by Microsoft Store (open {cmd})."
            );
        }
        return Ok(());
    }

    // If a player instance is running, delegate through its authenticated localhost API so
    // background state, session handoff, and graceful shutdown stay coordinated.
    if let Some(rs) = RunStateFile::read_default()
        && is_pid_alive(rs.pid)
    {
        let (_, mut doc) = api_v1_request(&rs.url, &rs.token, "POST", "/api/v1/update/check", None)
            .map_err(CliError::general)?;
        // Wait briefly for the background check to finish.
        for _ in 0..30 {
            let st = doc.get("state").and_then(JsonValue::as_str).unwrap_or("");
            if st != "checking" {
                break;
            }
            thread::sleep(Duration::from_millis(200));
            if let Ok((_, next)) = api_v1_request(&rs.url, &rs.token, "GET", "/api/v1/update", None)
            {
                doc = next;
            }
        }
        if install {
            let latest_ver = doc
                .get("latest")
                .and_then(|l| l.get("version"))
                .and_then(JsonValue::as_str);
            let Some(ver) = latest_ver else {
                if as_json {
                    println!("{}", doc.to_pretty_string());
                } else {
                    println!(
                        "Audiophile Player is already up to date (v{}).",
                        Version::current()
                    );
                }
                return Ok(());
            };
            let body = JsonValue::obj(vec![
                ("version", JsonValue::from(ver)),
                ("when", JsonValue::from("now")),
            ]);
            let (code, resp) = api_v1_request(
                &rs.url,
                &rs.token,
                "POST",
                "/api/v1/update/install",
                Some(&body),
            )
            .map_err(CliError::general)?;
            if code >= 400 {
                let msg = resp
                    .get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(JsonValue::as_str)
                    .unwrap_or("update install rejected");
                return Err(CliError::general(msg));
            }
            if as_json {
                println!("{}", resp.to_pretty_string());
            } else {
                println!("Started verified update to v{ver}. Follow progress in the Web UI.");
            }
            return Ok(());
        }
        if as_json {
            println!("{}", doc.to_pretty_string());
        } else {
            let cur = Version::current();
            let latest = doc
                .get("latest")
                .and_then(|l| l.get("version"))
                .and_then(JsonValue::as_str);
            let cmd = doc.get("command").and_then(JsonValue::as_str);
            match (latest, cmd) {
                (Some(v), Some(c)) => {
                    println!("Update available: v{v} (current v{cur}). Run '{c}'.")
                }
                (Some(v), None) => println!(
                    "Update available: v{v} (current v{cur}). Run `audiophile-player update --install`."
                ),
                (None, _) => println!("Audiophile Player is up to date (v{cur})."),
            }
        }
        return Ok(());
    }

    // Offline path: check GitHub directly without starting the audio engine.
    let state_path = update_state_file_path();
    let mut persisted = state_path
        .as_deref()
        .map(UpdateStateFile::load)
        .unwrap_or_default();
    let current = Version::current();
    let kind = detect_install_kind();
    let outcome = check::fetch_latest_release(persisted.etag.as_deref())
        .map_err(|e| CliError::general(format!("update check failed: {e}")))?;
    match outcome {
        CheckOutcome::NotModified { etag } => {
            persisted.last_check_unix_s = Some(now_unix_secs());
            persisted.etag = etag;
        }
        CheckOutcome::Release { info, etag } => {
            persisted.last_check_unix_s = Some(now_unix_secs());
            persisted.etag = etag;
            persisted.latest = Some(info);
        }
    }
    if let Some(ref p) = state_path {
        persisted.save(p);
    }

    let newer = persisted
        .latest
        .as_ref()
        .filter(|l| Version::parse(&l.version).is_some_and(|lv| lv > current));
    if install {
        let Some(latest) = newer else {
            if as_json {
                let obj = JsonValue::obj(vec![
                    ("schema", JsonValue::from("ap.update/1")),
                    ("state", JsonValue::from("up_to_date")),
                    ("current", JsonValue::from(current.to_string())),
                ]);
                println!("{}", obj.to_pretty_string());
            } else {
                println!("Audiophile Player is already up to date (v{current}).");
            }
            return Ok(());
        };
        if let Some(cmd) = kind.update_command() {
            return Err(CliError::general(format!(
                "This copy is managed by {}; run '{cmd}' to update.",
                kind.as_str()
            )));
        }
        return install_offline_verified(latest, kind, current, as_json);
    }

    let newer_ver = newer.map(|l| l.version.clone());
    let api_doc = {
        let inner = UpdateInner {
            state: if newer_ver.is_some() {
                "available".to_string()
            } else {
                "up_to_date".to_string()
            },
            current,
            install_kind: kind,
            check_enabled: true,
            env_disabled: false,
            progress: None,
            error_code: None,
            persisted,
            logged_version: None,
            worker_busy: false,
        };
        inner.api_json()
    };
    if as_json {
        println!("{}", api_doc.to_pretty_string());
    } else if let Some(v) = newer_ver.as_deref() {
        match kind.update_command() {
            Some(c) => println!("Update available: v{v} (current v{current}). Run '{c}'."),
            None => println!(
                "Update available: v{v} (current v{current}). Run `audiophile-player update --install`."
            ),
        }
    } else {
        println!("Audiophile Player is up to date (v{current}).");
    }
    Ok(())
}

fn install_offline_verified(
    release: &LatestReleaseInfo,
    kind: InstallKind,
    current: Version,
    as_json: bool,
) -> Result<(), crate::exit_codes::CliError> {
    use crate::exit_codes::CliError;

    let base_work =
        updates_work_dir().ok_or_else(|| CliError::general("LOCALAPPDATA unavailable"))?;
    let ver_dir = base_work.join(&release.version);
    fs::create_dir_all(&ver_dir).map_err(|e| CliError::general(format!("mkdir failed: {e}")))?;
    let cancel = AtomicBool::new(false);
    let sums_asset = release
        .find_asset("SHA256SUMS")
        .ok_or_else(|| CliError::general("release missing SHA256SUMS"))?;
    let sig_asset = release
        .find_asset("SHA256SUMS.minisig")
        .ok_or_else(|| CliError::general("release missing SHA256SUMS.minisig"))?;
    let sums_bytes = check::download_bytes(&sums_asset.download_url, MAX_METADATA_BYTES, &cancel)
        .map_err(|e| CliError::general(e.to_string()))?;
    let sig_bytes = check::download_bytes(&sig_asset.download_url, MAX_METADATA_BYTES, &cancel)
        .map_err(|e| CliError::general(e.to_string()))?;
    let sig_text = String::from_utf8(sig_bytes)
        .map_err(|_| CliError::general("SHA256SUMS.minisig is not valid UTF-8"))?;
    verify::verify_sha256sums_signature(
        &sums_bytes,
        &sig_text,
        &release.tag_name,
        &current,
        &UPDATE_PUBKEYS,
    )
    .map_err(|e| {
        let _ = fs::remove_dir_all(&ver_dir);
        CliError::general(format!("signature verification failed: {e}"))
    })?;
    let sums_text = std::str::from_utf8(&sums_bytes)
        .map_err(|_| CliError::general("SHA256SUMS is not valid UTF-8"))?;
    let asset_name = match kind {
        InstallKind::Setup => format!("audiophile-player-setup-v{}-win-x64.exe", release.version),
        InstallKind::Portable => format!("audiophile-player-v{}-win-x64.zip", release.version),
        _ => return Err(CliError::general("managed by package manager")),
    };
    let expected_hash = verify::parse_sha256sums_for_asset(sums_text, &asset_name)
        .ok_or_else(|| CliError::general(format!("SHA256SUMS missing {asset_name}")))?;
    let bin_asset = release
        .find_asset(&asset_name)
        .ok_or_else(|| CliError::general(format!("release missing {asset_name}")))?;
    let asset_path = ver_dir.join(&asset_name);
    check::download_file_resumable(
        &bin_asset.download_url,
        &asset_path,
        bin_asset.size,
        MAX_ASSET_BYTES,
        &cancel,
        |_| {},
    )
    .map_err(|e| {
        let _ = fs::remove_dir_all(&ver_dir);
        CliError::general(format!("download failed: {e}"))
    })?;
    let actual_hash = verify::sha256_file(&asset_path).map_err(|e| {
        let _ = fs::remove_dir_all(&ver_dir);
        CliError::general(format!("checksum failed: {e}"))
    })?;
    if !verify::constant_time_eq_32(&actual_hash, &expected_hash) {
        let _ = fs::remove_dir_all(&ver_dir);
        return Err(CliError::general("SHA-256 checksum mismatch"));
    }

    let current_exe =
        std::env::current_exe().map_err(|e| CliError::general(format!("current_exe: {e}")))?;
    let handoff_path = base_work.join("session-handoff.json");
    match kind {
        InstallKind::Setup => {
            let helper_exe = base_work.join("helper.exe");
            fs::copy(&current_exe, &helper_exe)
                .map_err(|e| CliError::general(format!("copy helper.exe: {e}")))?;
            let log_path = ver_dir.join("install.log");
            let mut cmd = Command::new(&helper_exe);
            cmd.arg("--apply-update")
                .arg(&asset_path)
                .arg("--log")
                .arg(&log_path)
                .arg("--session-handoff")
                .arg(&handoff_path)
                .arg("--old-exe")
                .arg(&current_exe)
                .arg("--old-version")
                .arg(current.to_string());
            let status = cmd
                .status()
                .map_err(|e| CliError::general(format!("helper failed: {e}")))?;
            if status.code() == Some(apply::HELPER_EXIT_UAC_DECLINED) {
                return Err(CliError::general("Windows permission was declined"));
            }
            if !status.success() {
                return Err(CliError::general("installer failed"));
            }
        }
        InstallKind::Portable => {
            let dir = current_exe
                .parent()
                .ok_or_else(|| CliError::general("invalid executable directory"))?;
            if !apply::is_dir_writable(dir) {
                return Err(CliError::general(
                    "executable directory is not writable; download the new version manually",
                ));
            }
            let new_exe = apply::extract_portable_exe(&asset_path, &ver_dir.join("extract"))
                .map_err(|e| CliError::general(e.to_string()))?;
            let old_exe = apply::old_exe_path_for(&current_exe);
            apply::swap_portable_binary(&current_exe, &new_exe, &old_exe)
                .map_err(CliError::general)?;
        }
        _ => {}
    }

    if as_json {
        let out = JsonValue::obj(vec![
            ("schema", JsonValue::from("ap.update/1")),
            ("ok", JsonValue::from(true)),
            ("updated_to", JsonValue::from(release.version.as_str())),
        ]);
        println!("{}", out.to_pretty_string());
    } else {
        println!(
            "Verified and installed Audiophile Player v{}.",
            release.version
        );
    }
    Ok(())
}
