// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Diagnostics, DAC enumeration, config editor, and version JSON commands
//! (`QUICK_START_AI_DESIGN.md` §§2.4, 4.3, 4.4):
//! - `audiophile-player devices [--json]`
//! - `audiophile-player doctor [--config <PATH>] [--json]`
//! - `audiophile-player config <show|set|unset> ...`
//! - `audiophile-player --version --json`

use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;

use audiophile_player_control::server::{DEFAULT_PORT_END, DEFAULT_PORT_START};
use audiophile_player_core::config::{
    ALL_KNOWN_CONFIG_KEYS, OutputTransport, PlayerConfig, canonicalize_config_key,
    format_toml_value_for_key, unset_toml_key_preserving_comments,
    upsert_toml_key_preserving_comments, write_config_with_backup,
};
use audiophile_player_core::format::DacWireFormat;
use audiophile_player_core::json::JsonValue;
use audiophile_player_output_win::sink::OutputError;
use audiophile_player_output_win::wasapi_exclusive::{
    WasapiRenderDevice, enumerate_wasapi_render_devices, probe_wasapi_device_capabilities,
    probe_wasapi_device_format, select_wasapi_device,
};
use audiophile_player_output_win::wdm_ks::{
    KsRenderDevice, enumerate_wdm_ks_render_devices, probe_ks_device_capabilities,
    probe_ks_device_format, select_wdm_ks_device,
};
use audiophile_player_source::library::{default_user_music_dir, discover_flac_files};

use crate::cli_args::ConfigCommand;
use crate::exit_codes::CliError;

/// Render `--version --json` (`schema: "ap.version/1"`).
pub fn version_json() -> JsonValue {
    let install_kind = detect_install_kind();
    let mut fields = vec![
        ("schema", JsonValue::from("ap.version/1")),
        ("version", JsonValue::from(env!("CARGO_PKG_VERSION"))),
        ("git_commit", JsonValue::from(env!("AP_GIT_COMMIT"))),
        ("build_date", JsonValue::from(env!("AP_BUILD_DATE"))),
        ("install_kind", JsonValue::from(install_kind)),
    ];
    if let Some(pfn) = crate::update::current_package_family_name() {
        fields.push(("package_family_name", JsonValue::from(pfn)));
    }
    fields.push(("license", JsonValue::from("GPL-3.0-or-later")));
    fields.push((
        "features",
        JsonValue::Array(vec![
            JsonValue::from("wasapi-exclusive"),
            JsonValue::from("wdm-ks-wavert"),
            JsonValue::from("8fs-f64-dsp"),
            JsonValue::from("rew-upols-convolution"),
            JsonValue::from("upnp-av-renderer"),
            JsonValue::from("ultimate-mode"),
            JsonValue::from("filterdb-schema-2"),
            JsonValue::from("stdio-mcp"),
        ]),
    ));
    JsonValue::obj(fields)
}

/// Strip Windows extended-length prefix (`\\?\`) so canonical paths match Win32 firewall strings.
pub(crate) fn strip_verbatim_prefix(p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        p.to_path_buf()
    }
}

/// Resolve symlinks/junctions (e.g. Scoop `current`, winget `Links`) for accurate WFP path checks.
pub(crate) fn resolve_final_path(p: &Path) -> PathBuf {
    fs::canonicalize(p)
        .map(|cp| strip_verbatim_prefix(&cp))
        .unwrap_or_else(|_| strip_verbatim_prefix(p))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FirewallRule {
    enabled: bool,
    direction: String,
    action: String,
    profile: String,
    program: String,
}

fn detect_install_kind() -> &'static str {
    crate::update::detect_install_kind().as_str()
}

fn normalize_win_path_key(p: &Path) -> String {
    strip_verbatim_prefix(p)
        .to_string_lossy()
        .trim()
        .trim_matches('"')
        .replace('/', "\\")
        .to_ascii_lowercase()
}

fn evaluate_network_profiles(profiles: &[String]) -> DoctorCheck {
    let cleaned: Vec<String> = profiles
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if cleaned.is_empty() {
        return DoctorCheck::pass(
            "network_profile",
            "no active network profile reported (or query unavailable)",
        );
    }
    let has_public = cleaned.iter().any(|p| p.eq_ignore_ascii_case("Public"));
    let joined = cleaned.join(", ");
    if has_public {
        DoctorCheck::fail(
            "network_profile",
            "warn",
            format!("active profile(s): {joined}"),
            "Windows reports a Public network profile; the Private-only firewall rule intentionally blocks UPnP on Public networks",
            "Switch your trusted home network to Private in Windows Settings -> Network & internet (Public/remote access is intentionally disallowed)",
        )
    } else {
        DoctorCheck::pass("network_profile", format!("active profile(s): {joined}"))
    }
}

pub(crate) fn public_network_warning_from_profiles(profiles: &[String]) -> Option<String> {
    let check = evaluate_network_profiles(profiles);
    if !check.ok {
        Some(
            "Windows reports this network as Public, so phone UPnP apps (such as BubbleUPnP) can't discover the player. Switch your trusted home network to Private in Windows Settings -> Network & internet.".to_string(),
        )
    } else {
        None
    }
}

#[cfg(windows)]
pub(crate) fn detect_public_network_warning() -> Option<String> {
    // Microsoft Store (MSIX) builds avoid spawning powershell.exe at runtime.
    if crate::update::detect_install_kind() == crate::update::InstallKind::Msix {
        return None;
    }
    let mut cmd = Command::new("powershell");
    cmd.args([
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        "Get-NetConnectionProfile -ErrorAction SilentlyContinue | ForEach-Object { $_.NetworkCategory }; exit 0",
    ]);
    let Ok(Some(stdout)) =
        run_command_stdout_with_timeout(&mut cmd, std::time::Duration::from_secs(5))
    else {
        return None;
    };
    if stdout.is_empty() {
        return None;
    }
    let text = String::from_utf8_lossy(&stdout);
    let profiles: Vec<String> = text
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    public_network_warning_from_profiles(&profiles)
}

#[cfg(not(windows))]
pub(crate) fn detect_public_network_warning() -> Option<String> {
    None
}

fn evaluate_firewall_rules(
    rules: &[FirewallRule],
    current_exe: &Path,
    install_kind: &str,
    upnp_enabled: bool,
) -> DoctorCheck {
    let inbound: Vec<&FirewallRule> = rules
        .iter()
        .filter(|r| r.direction.eq_ignore_ascii_case("Inbound"))
        .collect();
    if inbound.is_empty() {
        if install_kind == "setup" {
            return DoctorCheck::fail(
                "firewall_rule",
                "warn",
                "rule 'Audiophile Player' not found",
                "Expected Private-only inbound firewall rule is missing for this Setup install",
                "Re-run Audiophile Player Setup (or `audiophile-player setup --firewall=yes`) to restore the Private-only firewall rule",
            );
        }
        if upnp_enabled {
            return DoctorCheck::fail(
                "firewall_rule",
                "warn",
                format!(
                    "no Private-only inbound firewall rule for {install_kind} copy (UPnP enabled)"
                ),
                "Portable, Scoop, winget, and Cargo copies do not add a Windows Firewall rule automatically, so phone UPnP apps may not discover the player",
                format!(
                    "Run `audiophile-player setup --firewall=yes` (elevates once), or in an elevated PowerShell: netsh advfirewall firewall add rule name=\"Audiophile Player\" dir=in action=allow program=\"{}\" profile=private enable=yes",
                    resolve_final_path(current_exe).display()
                ),
            );
        }
        return DoctorCheck::pass(
            "firewall_rule",
            "rule 'Audiophile Player' not installed (UPnP disabled)",
        );
    }
    let cur_key = normalize_win_path_key(&resolve_final_path(current_exe));
    let mut matches_exe = false;
    let mut block_rule: Option<String> = None;
    let mut public_profile: Option<String> = None;
    let mut first_prog = String::new();
    let mut first_profile = String::new();
    for rule in inbound {
        let prog_resolved = resolve_final_path(Path::new(&rule.program));
        let prog_key = normalize_win_path_key(&prog_resolved);
        let is_block = rule.action.eq_ignore_ascii_case("Block");
        let is_allow = rule.action.eq_ignore_ascii_case("Allow");
        if first_prog.is_empty() {
            first_prog = rule.program.clone();
            first_profile = rule.profile.clone();
        }
        if rule.enabled && is_block && prog_key == cur_key && block_rule.is_none() {
            block_rule = Some(rule.profile.clone());
        }
        if rule.enabled && is_allow && prog_key == cur_key {
            matches_exe = true;
            first_prog = rule.program.clone();
            first_profile = rule.profile.clone();
        }
        let lower_prof = rule.profile.to_ascii_lowercase();
        if rule.enabled
            && is_allow
            && (lower_prof.contains("public") || lower_prof.contains("any"))
            && public_profile.is_none()
        {
            public_profile = Some(rule.profile.clone());
        }
    }
    if let Some(block_prof) = block_rule {
        return DoctorCheck::fail(
            "firewall_rule",
            "warn",
            format!("inbound Block rule overrides Allow (profile: '{block_prof}')"),
            "An enabled Windows Firewall Block rule for this executable overrides Allow rules and blocks UPnP discovery",
            "Run `audiophile-player setup --firewall=yes` to clean up blocking rules for this executable, or remove the Block rule in Windows Defender Firewall",
        );
    }
    if let Some(offending_profile) = public_profile {
        return DoctorCheck::fail(
            "firewall_rule",
            "warn",
            format!("rule 'Audiophile Player' allows profile '{offending_profile}'"),
            "Firewall rule unexpectedly allows Public/Any network profile",
            if install_kind == "setup" {
                "Re-run Audiophile Player Setup (or `audiophile-player setup --firewall=yes`) to reset the firewall rule to Private only"
            } else {
                "Restrict the 'Audiophile Player' firewall rule to Profile=Private"
            },
        );
    }
    if !matches_exe {
        return DoctorCheck::fail(
            "firewall_rule",
            "warn",
            format!(
                "rule 'Audiophile Player' targets '{first_prog}' (current exe: '{}')",
                resolve_final_path(current_exe).display()
            ),
            "Firewall Allow rule does not match the resolved path of the currently running executable (or is disabled)",
            if install_kind == "setup" {
                "Re-run Audiophile Player Setup (or `audiophile-player setup --firewall=yes`) to update the firewall rule path"
            } else {
                "Run `audiophile-player setup --firewall=yes` to create a Private-only Allow rule for this executable"
            },
        );
    }
    DoctorCheck::pass(
        "firewall_rule",
        format!("enabled inbound Allow ({first_profile}) -> {first_prog}"),
    )
}

fn evaluate_autostart_status(
    entry: Option<&str>,
    current_exe: Option<&Path>,
    exe_exists: impl Fn(&Path) -> bool,
) -> DoctorCheck {
    let Some(raw) = entry.map(str::trim).filter(|s| !s.is_empty()) else {
        return DoctorCheck::pass("tray_autostart", "disabled (Start with Windows is off)");
    };
    let Some(target) = crate::tray::parse_autostart_exe_path(raw) else {
        return DoctorCheck::fail(
            "tray_autostart",
            "warn",
            format!("unparseable Run entry: {raw}"),
            "Start with Windows registry value could not be parsed",
            "Run `audiophile-player --tray-autostart off` to clear it",
        );
    };
    if !exe_exists(&target) {
        return DoctorCheck::fail(
            "tray_autostart",
            "warn",
            format!("stale -> {} (missing)", target.display()),
            "Start with Windows points to an executable that no longer exists",
            "Run `audiophile-player --tray-autostart off` (or toggle Start with Windows in the tray menu)",
        );
    }
    if let Some(cur) = current_exe
        && normalize_win_path_key(&target) != normalize_win_path_key(cur)
    {
        return DoctorCheck::fail(
            "tray_autostart",
            "warn",
            format!("enabled -> {} (differs from current exe)", target.display()),
            "Start with Windows points to a different copy of audiophile-player.exe",
            "Toggle Start with Windows in the tray menu or run `audiophile-player --tray-autostart on` from the copy you want to use",
        );
    }
    DoctorCheck::pass("tray_autostart", format!("enabled -> {}", target.display()))
}

#[cfg(windows)]
enum WindowsNetQuery {
    Ok {
        profiles: Vec<String>,
        rules: Vec<FirewallRule>,
    },
    TimedOut,
}

#[cfg(windows)]
const DOCTOR_POWERSHELL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

fn run_command_stdout_with_timeout(
    cmd: &mut Command,
    timeout: std::time::Duration,
) -> std::io::Result<Option<Vec<u8>>> {
    use std::io::Read;
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd.spawn()?;
    let stdout_handle = child.stdout.take().map(|mut pipe| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = pipe.read_to_end(&mut buf);
            buf
        })
    });

    let deadline = Instant::now() + timeout;
    loop {
        if child.try_wait()?.is_some() {
            let bytes = stdout_handle
                .and_then(|h| h.join().ok())
                .unwrap_or_default();
            return Ok(Some(bytes));
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            // Do NOT join `stdout_handle` here: if a grandchild process inherited the pipe
            // write handle, joining would block past the timeout until the grandchild exits.
            drop(stdout_handle);
            return Ok(None);
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[cfg(windows)]
fn query_windows_network_and_firewall() -> WindowsNetQuery {
    let script = concat!(
        "Get-NetConnectionProfile -ErrorAction SilentlyContinue | ForEach-Object { 'PROF|' + $_.NetworkCategory }; ",
        "Get-NetFirewallRule -Direction Inbound -ErrorAction SilentlyContinue | ",
        "Where-Object { $_.DisplayName -like 'Audiophile Player*' } | ForEach-Object { ",
        "$p = ($_ | Get-NetFirewallApplicationFilter -ErrorAction SilentlyContinue).Program; ",
        "'FW|' + $_.Enabled + '|' + $_.Direction + '|' + $_.Action + '|' + $_.Profile + '|' + $p }; exit 0"
    );
    let mut profiles = Vec::new();
    let mut rules = Vec::new();
    let mut cmd = Command::new("powershell");
    cmd.args(["-NoProfile", "-NonInteractive", "-Command", script]);
    match run_command_stdout_with_timeout(&mut cmd, DOCTOR_POWERSHELL_TIMEOUT) {
        Ok(None) => return WindowsNetQuery::TimedOut,
        Ok(Some(stdout)) if !stdout.is_empty() => {
            let text = String::from_utf8_lossy(&stdout);
            for line in text.lines() {
                if let Some(prof) = line.trim().strip_prefix("PROF|") {
                    profiles.push(prof.to_string());
                } else if let Some(rest) = line.trim().strip_prefix("FW|") {
                    let mut parts = rest.splitn(5, '|');
                    if let (Some(en), Some(dir), Some(act), Some(prof), Some(prog)) = (
                        parts.next(),
                        parts.next(),
                        parts.next(),
                        parts.next(),
                        parts.next(),
                    ) {
                        rules.push(FirewallRule {
                            enabled: en.eq_ignore_ascii_case("True"),
                            direction: dir.to_string(),
                            action: act.to_string(),
                            profile: prof.to_string(),
                            program: prog.to_string(),
                        });
                    }
                }
            }
        }
        _ => {}
    }
    WindowsNetQuery::Ok { profiles, rules }
}

#[derive(Debug, Clone)]
pub struct ProbedDeviceInfo {
    pub friendly_name: String,
    pub device_path: String,
    pub render_pin_id: u32,
    pub supports_looped_wavert: bool,
    pub rate_352800: String,
    pub rate_384000: String,
    pub supports_8fs: bool,
    pub max_rate_44k: Option<u32>,
    pub wire_format_44k: Option<&'static str>,
    pub max_rate_48k: Option<u32>,
    pub wire_format_48k: Option<&'static str>,
    pub supports_any_rate: bool,
    pub downsampling_needed: bool,
    pub auto_selected: bool,
}

fn probe_rate_status(dev: &KsRenderDevice, rate_hz: u32) -> String {
    match probe_ks_device_format(dev, rate_hz, DacWireFormat::Int32) {
        Ok(()) => "supported".to_string(),
        Err(OutputError::DeviceBusy { .. }) => "busy".to_string(),
        Err(OutputError::UnsupportedFormat { .. }) => "unsupported".to_string(),
        Err(err) => format!("error: {err}"),
    }
}

pub fn probe_all_render_devices() -> Result<Vec<ProbedDeviceInfo>, String> {
    let devices = enumerate_wdm_ks_render_devices().map_err(|e| e.to_string())?;
    let auto_pick_path = select_wdm_ks_device(&devices, None)
        .ok()
        .map(|d| d.device_path.clone());

    let mut out = Vec::with_capacity(devices.len());
    for dev in devices {
        let r352 = probe_rate_status(&dev, 352_800);
        let r384 = probe_rate_status(&dev, 384_000);
        // If device is busy (e.g. player itself is holding it), treat 8fS as busy rather than unsupported.
        let busy_8fs = r352 == "busy" && r384 == "busy";
        let supports_8fs = (r352 == "supported" && r384 == "supported") || busy_8fs;

        let (max_rate_44k, wire_format_44k, max_rate_48k, wire_format_48k) = if supports_8fs {
            (
                Some(352_800),
                Some(DacWireFormat::Int32.label()),
                Some(384_000),
                Some(DacWireFormat::Int32.label()),
            )
        } else {
            match probe_ks_device_capabilities(&dev, None) {
                Ok(caps) => (
                    caps.target_for_352800.map(|t| t.sample_rate_hz),
                    caps.target_for_352800.map(|t| t.wire_format.label()),
                    caps.target_for_384000.map(|t| t.sample_rate_hz),
                    caps.target_for_384000.map(|t| t.wire_format.label()),
                ),
                Err(OutputError::DeviceBusy { .. }) => (None, None, None, None),
                Err(_) => (None, None, None, None),
            }
        };

        let supports_any_rate = supports_8fs || max_rate_44k.is_some() || max_rate_48k.is_some();
        let downsampling_needed = supports_any_rate && !supports_8fs;
        let auto_selected = auto_pick_path
            .as_deref()
            .is_some_and(|p| p == dev.device_path);
        out.push(ProbedDeviceInfo {
            friendly_name: dev.friendly_name,
            device_path: dev.device_path,
            render_pin_id: dev.render_pin_id,
            supports_looped_wavert: dev.supports_looped_wavert,
            rate_352800: r352,
            rate_384000: r384,
            supports_8fs,
            max_rate_44k,
            wire_format_44k,
            max_rate_48k,
            wire_format_48k,
            supports_any_rate,
            downsampling_needed,
            auto_selected,
        });
    }
    Ok(out)
}

fn probe_wasapi_rate_status(dev: &WasapiRenderDevice, rate_hz: u32) -> String {
    match probe_wasapi_device_format(dev, rate_hz, DacWireFormat::Int32) {
        Ok(()) => "supported".to_string(),
        Err(OutputError::DeviceBusy { .. }) => "busy".to_string(),
        Err(OutputError::UnsupportedFormat { .. }) => "unsupported".to_string(),
        Err(err) => format!("error: {err}"),
    }
}

pub fn probe_all_wasapi_render_devices() -> Result<Vec<ProbedDeviceInfo>, String> {
    let devices = enumerate_wasapi_render_devices().map_err(|e| e.to_string())?;
    let auto_pick_id = select_wasapi_device(&devices, None)
        .ok()
        .map(|d| d.endpoint_id.clone());

    let mut out = Vec::with_capacity(devices.len());
    for dev in devices {
        let r352 = probe_wasapi_rate_status(&dev, 352_800);
        let r384 = probe_wasapi_rate_status(&dev, 384_000);
        let busy_8fs = r352 == "busy" && r384 == "busy";
        let supports_8fs = (r352 == "supported" && r384 == "supported") || busy_8fs;

        let (max_rate_44k, wire_format_44k, max_rate_48k, wire_format_48k) = if supports_8fs {
            (
                Some(352_800),
                Some(DacWireFormat::Int32.label()),
                Some(384_000),
                Some(DacWireFormat::Int32.label()),
            )
        } else {
            match probe_wasapi_device_capabilities(&dev, None) {
                Ok(caps) => (
                    caps.target_for_352800.map(|t| t.sample_rate_hz),
                    caps.target_for_352800.map(|t| t.wire_format.label()),
                    caps.target_for_384000.map(|t| t.sample_rate_hz),
                    caps.target_for_384000.map(|t| t.wire_format.label()),
                ),
                Err(_) => (None, None, None, None),
            }
        };

        let supports_any_rate = supports_8fs || max_rate_44k.is_some() || max_rate_48k.is_some();
        let downsampling_needed = supports_any_rate && !supports_8fs;
        let auto_selected = auto_pick_id
            .as_deref()
            .is_some_and(|p| p == dev.endpoint_id);
        out.push(ProbedDeviceInfo {
            friendly_name: dev.friendly_name,
            device_path: dev.endpoint_id,
            render_pin_id: 0,
            supports_looped_wavert: true,
            rate_352800: r352,
            rate_384000: r384,
            supports_8fs,
            max_rate_44k,
            wire_format_44k,
            max_rate_48k,
            wire_format_48k,
            supports_any_rate,
            downsampling_needed,
            auto_selected,
        });
    }
    Ok(out)
}

/// Build `devices --json` payload (`schema: "ap.devices/1"`) for the default backend (WASAPI Exclusive).
pub fn devices_report_json() -> Result<JsonValue, CliError> {
    devices_report_json_for(OutputTransport::default())
}

/// Build `devices --json` payload (`schema: "ap.devices/1"`) for a specific zero-mixer backend.
pub fn devices_report_json_for(transport: OutputTransport) -> Result<JsonValue, CliError> {
    let probed = match transport {
        OutputTransport::WdmKs => probe_all_render_devices().map_err(CliError::device)?,
        OutputTransport::WasapiExclusive | OutputTransport::WasapiPush => {
            probe_all_wasapi_render_devices().map_err(CliError::device)?
        }
    };
    let arr: Vec<JsonValue> = probed
        .iter()
        .map(|d| {
            JsonValue::obj(vec![
                ("friendly_name", JsonValue::from(d.friendly_name.clone())),
                ("device_path", JsonValue::from(d.device_path.clone())),
                ("render_pin_id", JsonValue::from(d.render_pin_id)),
                (
                    "supports_looped_wavert",
                    JsonValue::from(d.supports_looped_wavert),
                ),
                ("rate_352800", JsonValue::from(d.rate_352800.clone())),
                ("rate_384000", JsonValue::from(d.rate_384000.clone())),
                ("supports_8fs", JsonValue::from(d.supports_8fs)),
                (
                    "max_rate_44k",
                    d.max_rate_44k
                        .map(JsonValue::from)
                        .unwrap_or(JsonValue::Null),
                ),
                ("wire_format_44k", JsonValue::opt_str(d.wire_format_44k)),
                (
                    "max_rate_48k",
                    d.max_rate_48k
                        .map(JsonValue::from)
                        .unwrap_or(JsonValue::Null),
                ),
                ("wire_format_48k", JsonValue::opt_str(d.wire_format_48k)),
                ("supports_any_rate", JsonValue::from(d.supports_any_rate)),
                (
                    "downsampling_needed",
                    JsonValue::from(d.downsampling_needed),
                ),
                ("auto_selected", JsonValue::from(d.auto_selected)),
            ])
        })
        .collect();
    Ok(JsonValue::obj(vec![
        ("schema", JsonValue::from("ap.devices/1")),
        ("backend", JsonValue::from(transport.as_str())),
        ("count", JsonValue::from(probed.len())),
        ("devices", JsonValue::Array(arr)),
    ]))
}

/// Format probed devices JSON as one friendly name per line for installer wizards, prefixing
/// the auto-selected device with `* `.
pub fn format_devices_names(json: &JsonValue) -> String {
    let Some(devs) = json.get("devices").and_then(JsonValue::as_array) else {
        return String::new();
    };
    let mut out = String::new();
    for d in devs {
        let Some(name) = d.get("friendly_name").and_then(JsonValue::as_str) else {
            continue;
        };
        let auto = d
            .get("auto_selected")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false);
        if auto {
            out.push_str("* ");
        }
        out.push_str(name);
        out.push('\n');
    }
    out
}

pub fn run_devices_cli(
    output_transport: Option<OutputTransport>,
    as_json: bool,
    names_only: bool,
) -> Result<(), CliError> {
    let transport = match output_transport {
        Some(t) => t,
        None => PlayerConfig::discover_and_load(None)
            .ok()
            .and_then(|c| c.config.player.output)
            .and_then(|s| OutputTransport::parse(&s).ok())
            .unwrap_or_default(),
    };
    let json = devices_report_json_for(transport)?;
    if as_json {
        println!("{}", json.to_pretty_string());
        return Ok(());
    }
    if names_only {
        print!("{}", format_devices_names(&json));
        return Ok(());
    }
    let Some(devs) = json.get("devices").and_then(JsonValue::as_array) else {
        return Ok(());
    };
    let label = transport.display_label();
    if devs.is_empty() {
        println!("No {label} audio render devices found.");
        return Ok(());
    }
    println!("{label} Audio Render Devices ({}):", devs.len());
    for d in devs {
        let name = d
            .get("friendly_name")
            .and_then(JsonValue::as_str)
            .unwrap_or("?");
        let r352 = d
            .get("rate_352800")
            .and_then(JsonValue::as_str)
            .unwrap_or("?");
        let r384 = d
            .get("rate_384000")
            .and_then(JsonValue::as_str)
            .unwrap_or("?");
        let auto = d
            .get("auto_selected")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false);
        let ds_needed = d
            .get("downsampling_needed")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false);
        let mark = if auto { " [AUTO-SELECTED]" } else { "" };
        println!("  - {name}{mark}");
        println!("      352.8 kHz Int32: {r352}  |  384 kHz Int32: {r384}");
        if ds_needed {
            let m44 = d
                .get("max_rate_44k")
                .and_then(JsonValue::as_u64)
                .map(|r| format!("{r} Hz"))
                .unwrap_or_else(|| "none".to_string());
            let w44 = d
                .get("wire_format_44k")
                .and_then(JsonValue::as_str)
                .unwrap_or("-");
            let m48 = d
                .get("max_rate_48k")
                .and_then(JsonValue::as_u64)
                .map(|r| format!("{r} Hz"))
                .unwrap_or_else(|| "none".to_string());
            let w48 = d
                .get("wire_format_48k")
                .and_then(JsonValue::as_str)
                .unwrap_or("-");
            println!(
                "      Last-stage f64 downsample ceiling: 44.1k family -> {m44} ({w44})  |  48k family -> {m48} ({w48})"
            );
        }
    }
    Ok(())
}

#[derive(Debug, Clone)]
struct DoctorCheck {
    id: &'static str,
    ok: bool,
    severity: &'static str, // "error" | "warn" | "info"
    detail: String,
    problem: Option<String>,
    fix: Option<String>,
}

impl DoctorCheck {
    fn pass(id: &'static str, detail: impl Into<String>) -> Self {
        Self {
            id,
            ok: true,
            severity: "info",
            detail: detail.into(),
            problem: None,
            fix: None,
        }
    }

    fn fail(
        id: &'static str,
        severity: &'static str,
        detail: impl Into<String>,
        problem: impl Into<String>,
        fix: impl Into<String>,
    ) -> Self {
        Self {
            id,
            ok: false,
            severity,
            detail: detail.into(),
            problem: Some(problem.into()),
            fix: Some(fix.into()),
        }
    }

    fn to_json(&self) -> JsonValue {
        JsonValue::obj(vec![
            ("id", JsonValue::from(self.id)),
            ("ok", JsonValue::from(self.ok)),
            ("severity", JsonValue::from(self.severity)),
            ("detail", JsonValue::from(self.detail.clone())),
            ("problem", JsonValue::opt_str(self.problem.as_deref())),
            ("fix", JsonValue::opt_str(self.fix.as_deref())),
        ])
    }
}

/// Build `doctor --json` report (`schema: "ap.doctor/1"`).
pub fn doctor_report_json(config_path: Option<&Path>) -> (JsonValue, bool) {
    let mut checks: Vec<DoctorCheck> = Vec::new();

    // 1. OS & architecture
    let os_ok = cfg!(target_os = "windows") && cfg!(target_arch = "x86_64");
    if os_ok {
        checks.push(DoctorCheck::pass(
            "os",
            format!("{} ({})", std::env::consts::OS, std::env::consts::ARCH),
        ));
    } else {
        checks.push(DoctorCheck::fail(
            "os",
            "error",
            format!("{} ({})", std::env::consts::OS, std::env::consts::ARCH),
            "Audiophile Player requires Windows 10/11 64-bit (x86_64)",
            "Run on a 64-bit Windows 10 or Windows 11 PC",
        ));
    }

    // 2. Toolchain checks (only when running inside a source checkout with Cargo.toml)
    let in_source_tree = Path::new("Cargo.toml").is_file() && Path::new("crates").is_dir();
    if in_source_tree {
        for (id, bin, args, fix) in [
            (
                "toolchain.git",
                "git",
                &["--version"][..],
                "Install Git via `winget configure -f .config\\configuration.winget`",
            ),
            (
                "toolchain.cargo",
                "cargo",
                &["--version"][..],
                "Install Rust via `winget configure -f .config\\configuration.winget` and ensure %USERPROFILE%\\.cargo\\bin is in PATH",
            ),
            (
                "toolchain.rustc",
                "rustc",
                &["--version"][..],
                "Run `rustup default stable-x86_64-pc-windows-msvc`",
            ),
        ] {
            match Command::new(bin).args(args).output() {
                Ok(out) if out.status.success() => {
                    let ver = String::from_utf8_lossy(&out.stdout).trim().to_string();
                    checks.push(DoctorCheck::pass(id, ver));
                }
                _ => {
                    checks.push(DoctorCheck::fail(
                        id,
                        "warn",
                        format!("{bin} not found in PATH"),
                        format!("Required source-build tool '{bin}' is missing from PATH"),
                        fix,
                    ));
                }
            }
        }
    }

    // 3. Configuration file parsing & convolution path validation
    let loaded_cfg = PlayerConfig::discover_and_load(config_path);
    let active_cfg = match &loaded_cfg {
        Ok(loaded) => {
            let src = loaded
                .source_path
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "built-in defaults (no config.toml yet)".to_string());
            match loaded.config.convolution.validate_paths() {
                Ok(()) => checks.push(DoctorCheck::pass("config", format!("valid ({src})"))),
                Err(err) => checks.push(DoctorCheck::fail(
                    "config",
                    "error",
                    src,
                    err,
                    "Fix [convolution] paths in config.toml or run `audiophile-player config set convolution.enabled false`",
                )),
            }
            Some(loaded.config.clone())
        }
        Err(err) => {
            checks.push(DoctorCheck::fail(
                "config",
                "error",
                "config.toml failed to parse",
                err.clone(),
                "Fix the syntax error in config.toml or run `audiophile-player config show`",
            ));
            None
        }
    };

    // 4. Music folder readable + FLAC presence
    let music_dir = active_cfg
        .as_ref()
        .and_then(|c| c.player.music_dir.clone())
        .or_else(default_user_music_dir);
    match music_dir {
        Some(ref dir) if dir.is_dir() => match discover_flac_files(dir) {
            Ok(files) if !files.is_empty() => {
                checks.push(DoctorCheck::pass(
                    "music_dir",
                    format!("{} ({} FLAC file(s))", dir.display(), files.len()),
                ));
            }
            Ok(_) => {
                checks.push(DoctorCheck::fail(
                    "music_dir",
                    "warn",
                    format!("{} (0 FLAC files found)", dir.display()),
                    "Music directory exists but contains no .flac files",
                    "Set your FLAC folder with `audiophile-player config set music_dir \"D:\\Music\"`",
                ));
            }
            Err(err) => {
                checks.push(DoctorCheck::fail(
                    "music_dir",
                    "error",
                    dir.display().to_string(),
                    format!("Could not read music folder: {err}"),
                    "Check folder permissions or run `audiophile-player config set music_dir \"<PATH>\"`",
                ));
            }
        },
        Some(ref dir) => {
            checks.push(DoctorCheck::fail(
                "music_dir",
                "error",
                dir.display().to_string(),
                format!("Music folder '{}' does not exist", dir.display()),
                "Set an existing folder with `audiophile-player config set music_dir \"<PATH>\"`",
            ));
        }
        None => {
            checks.push(DoctorCheck::fail(
                "music_dir",
                "error",
                "unset",
                "Could not resolve default ~/Music folder",
                "Run `audiophile-player config set music_dir \"<PATH>\"`",
            ));
        }
    }

    // 5. DAC enumeration & capability check using the active output backend (WASAPI Exclusive
    //    default, or WDM-KS when configured in `[player] output = "wdm-ks"`).
    let doctor_transport = active_cfg
        .as_ref()
        .and_then(|c| c.player.output.as_deref())
        .and_then(|s| OutputTransport::parse(s).ok())
        .unwrap_or_default();
    let backend_label = doctor_transport.display_label();
    let probed_res = match doctor_transport {
        OutputTransport::WdmKs => probe_all_render_devices(),
        OutputTransport::WasapiExclusive | OutputTransport::WasapiPush => {
            probe_all_wasapi_render_devices()
        }
    };
    match probed_res {
        Ok(devs) if devs.is_empty() => {
            checks.push(DoctorCheck::fail(
                "dac",
                "error",
                format!("0 {backend_label} render devices found"),
                format!("No {backend_label} audio DAC detected"),
                "Connect a USB DAC (352.8/384 kHz native preferred; 44.1..192 kHz supported via last-stage f64 downsampling) and run `audiophile-player devices`",
            ));
        }
        Ok(devs) => {
            let cap_any: Vec<&ProbedDeviceInfo> =
                devs.iter().filter(|d| d.supports_any_rate).collect();
            if let Some(chosen) = devs
                .iter()
                .find(|d| d.auto_selected)
                .or_else(|| cap_any.first().copied())
            {
                if chosen.supports_8fs {
                    let note = if chosen.rate_352800 == "busy" {
                        " (currently open/busy by an exclusive player)"
                    } else {
                        " (352.8 & 384 kHz Int32 supported)"
                    };
                    checks.push(DoctorCheck::pass(
                        "dac",
                        format!("'{}' [{backend_label}]{note}", chosen.friendly_name),
                    ));
                } else if chosen.supports_any_rate {
                    let r44 = chosen
                        .max_rate_44k
                        .map(|r| format!("{r} Hz"))
                        .unwrap_or_else(|| "none".to_string());
                    let r48 = chosen
                        .max_rate_48k
                        .map(|r| format!("{r} Hz"))
                        .unwrap_or_else(|| "none".to_string());
                    let wf = chosen
                        .wire_format_48k
                        .or(chosen.wire_format_44k)
                        .unwrap_or("Int32");
                    checks.push(DoctorCheck::pass(
                        "dac",
                        format!(
                            "'{}' [{backend_label}] (max 44.1k={r44}, 48k={r48}, {wf}; last-stage f64 downsampling from locked 8fS)",
                            chosen.friendly_name
                        ),
                    ));
                } else {
                    checks.push(DoctorCheck::fail(
                        "dac",
                        "error",
                        format!(
                            "'{}' (352.8k={}, 384k={}, no usable {backend_label} PCM rate found)",
                            chosen.friendly_name, chosen.rate_352800, chosen.rate_384000
                        ),
                        format!("Auto-selected DAC did not accept any standard {backend_label} PCM rate (44.1..=384 kHz)"),
                        "Run `audiophile-player devices` and select a working DAC with `audiophile-player config set device \"<NAME>\"`",
                    ));
                }
            } else {
                checks.push(DoctorCheck::fail(
                    "dac",
                    "error",
                    format!("{} device(s), none usable", devs.len()),
                    format!("No {backend_label} DAC accepting standard PCM rates was found"),
                    "Run `audiophile-player devices` to inspect device capabilities",
                ));
            }
        }
        Err(err) => {
            checks.push(DoctorCheck::fail(
                "dac",
                "error",
                format!("{backend_label} enumeration error"),
                err,
                "Check Windows audio drivers and run `audiophile-player devices`",
            ));
        }
    }

    // 6. Localhost HTTP control port availability (8085..=8199)
    let free_port = (DEFAULT_PORT_START..=DEFAULT_PORT_END)
        .find(|&p| TcpListener::bind(("127.0.0.1", p)).is_ok());
    match free_port {
        Some(p) => checks.push(DoctorCheck::pass(
            "http_port",
            format!(
                "localhost port {p} available (range {DEFAULT_PORT_START}..={DEFAULT_PORT_END})"
            ),
        )),
        None => checks.push(DoctorCheck::fail(
            "http_port",
            "error",
            format!("all ports {DEFAULT_PORT_START}..={DEFAULT_PORT_END} busy"),
            "No free localhost TCP port in default range",
            "Pass `--port <PORT>` or set `[player] port = <PORT>` in config.toml",
        )),
    }

    // 7. Opt-in ACX driver status (strictly read-only diagnostic!)
    let acx_present = is_capture_driver_present();
    checks.push(DoctorCheck::pass(
        "capture_driver",
        if acx_present {
            "opt-in ACX virtual driver (\\\\.\\ApExclusiveAudio) detected (ready for Tidal Exclusive)"
        } else {
            "opt-in ACX virtual driver not installed (not required for local FLAC / UPnP)"
        },
    ));

    // 8. Windows network profile, Private-only firewall rule, and tray autostart (read-only).
    let install_kind = detect_install_kind();
    let package_family_name = crate::update::current_package_family_name();
    let cur_exe = std::env::current_exe().ok();
    if install_kind == "msix" {
        // Store / MSIX builds declare Private-only UPnP firewall rules and StartupTask in
        // AppxManifest.xml and never spawn powershell.exe.
        checks.push(DoctorCheck::pass(
            "network_profile",
            "managed by Windows (MSIX package; set your home network to Private in Windows Settings -> Network & internet for phone UPnP discovery)",
        ));
        checks.push(DoctorCheck::pass(
            "firewall_rule",
            "managed by MSIX manifest (Private-only inbound TCP 49152-49250 and UDP 1900; no manual rule needed)",
        ));
        checks.push(DoctorCheck::pass(
            "tray_autostart",
            "managed by Windows Settings -> Apps -> Startup (MSIX StartupTask: AudiophilePlayerTray)",
        ));
    } else {
        #[cfg(windows)]
        {
            let upnp_enabled = loaded_cfg
                .as_ref()
                .ok()
                .is_none_or(|c| c.config.upnp.enabled);
            match query_windows_network_and_firewall() {
                WindowsNetQuery::Ok { profiles, rules } => {
                    checks.push(evaluate_network_profiles(&profiles));
                    if let Some(ref exe) = cur_exe {
                        checks.push(evaluate_firewall_rules(
                            &rules,
                            exe,
                            install_kind,
                            upnp_enabled,
                        ));
                    }
                }
                WindowsNetQuery::TimedOut => {
                    checks.push(DoctorCheck::fail(
                        "network_profile",
                        "warn",
                        format!(
                            "query timed out after {} s",
                            DOCTOR_POWERSHELL_TIMEOUT.as_secs()
                        ),
                        "Windows network profile query (PowerShell/WMI) timed out",
                        "Check Windows Management Instrumentation (Winmgmt) health and retry `audiophile-player doctor`",
                    ));
                    checks.push(DoctorCheck::fail(
                        "firewall_rule",
                        "warn",
                        format!(
                            "query timed out after {} s",
                            DOCTOR_POWERSHELL_TIMEOUT.as_secs()
                        ),
                        "Windows firewall rule query (PowerShell/WMI) timed out",
                        "Check Windows Firewall / WMI health and retry `audiophile-player doctor`",
                    ));
                }
            }
        }
        let autostart_entry = crate::tray::read_autostart_entry();
        checks.push(evaluate_autostart_status(
            autostart_entry.as_deref(),
            cur_exe.as_deref(),
            |p| p.is_file(),
        ));
    }

    let has_errors = checks.iter().any(|c| !c.ok && c.severity == "error");
    let mut report_fields = vec![
        ("schema", JsonValue::from("ap.doctor/1")),
        ("ok", JsonValue::from(!has_errors)),
        ("version", JsonValue::from(env!("CARGO_PKG_VERSION"))),
        ("install_kind", JsonValue::from(install_kind)),
    ];
    if let Some(pfn) = package_family_name {
        report_fields.push(("package_family_name", JsonValue::from(pfn)));
    }
    report_fields.push((
        "checks",
        JsonValue::Array(checks.iter().map(DoctorCheck::to_json).collect()),
    ));
    let report = JsonValue::obj(report_fields);
    (report, !has_errors)
}

#[cfg(windows)]
fn is_capture_driver_present() -> bool {
    use std::ffi::{OsStr, c_void};
    use std::os::windows::ffi::OsStrExt;

    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;
    const OPEN_EXISTING: u32 = 3;
    const ERROR_ACCESS_DENIED: u32 = 5;
    const ERROR_SHARING_VIOLATION: u32 = 32;
    let invalid_handle: *mut c_void = (-1isize) as *mut c_void;

    unsafe extern "system" {
        fn CreateFileW(
            lp_file_name: *const u16,
            dw_desired_access: u32,
            dw_share_mode: u32,
            lp_security_attributes: *mut c_void,
            dw_creation_disposition: u32,
            dw_flags_and_attributes: u32,
            h_template_file: *mut c_void,
        ) -> *mut c_void;
        fn CloseHandle(h_object: *mut c_void) -> i32;
        fn GetLastError() -> u32;
    }

    let wide: Vec<u16> = OsStr::new(r"\\.\ApExclusiveAudio")
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: `wide` is NUL-terminated UTF-16 and desired_access=0 probes device existence only.
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null_mut(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        )
    };
    if handle != invalid_handle && !handle.is_null() {
        // SAFETY: `handle` is a valid Win32 handle returned by `CreateFileW`.
        unsafe {
            CloseHandle(handle);
        }
        true
    } else {
        let err = unsafe { GetLastError() };
        err == ERROR_ACCESS_DENIED || err == ERROR_SHARING_VIOLATION
    }
}

#[cfg(not(windows))]
fn is_capture_driver_present() -> bool {
    false
}

pub fn run_doctor_cli(config_path: Option<&Path>, as_json: bool) -> Result<(), CliError> {
    let (report, all_ok) = doctor_report_json(config_path);
    if as_json {
        println!("{}", report.to_pretty_string());
    } else if let Some(checks) = report.get("checks").and_then(JsonValue::as_array) {
        if let Some(pfn) = report
            .get("package_family_name")
            .and_then(JsonValue::as_str)
        {
            println!(
                "Audiophile Player Doctor v{} ({}, {}):",
                env!("CARGO_PKG_VERSION"),
                detect_install_kind(),
                pfn
            );
        } else {
            println!(
                "Audiophile Player Doctor v{} ({}):",
                env!("CARGO_PKG_VERSION"),
                detect_install_kind()
            );
        }
        for c in checks {
            let id = c.get("id").and_then(JsonValue::as_str).unwrap_or("?");
            let ok = c.get("ok").and_then(JsonValue::as_bool).unwrap_or(false);
            let sev = c
                .get("severity")
                .and_then(JsonValue::as_str)
                .unwrap_or("info");
            let detail = c.get("detail").and_then(JsonValue::as_str).unwrap_or("");
            let tag = if ok {
                "OK  "
            } else if sev == "warn" {
                "WARN"
            } else {
                "FAIL"
            };
            println!("  [{tag}] {id:<18} {detail}");
            if let Some(prob) = c.get("problem").and_then(JsonValue::as_str) {
                println!("         problem: {prob}");
            }
            if let Some(fix) = c.get("fix").and_then(JsonValue::as_str) {
                println!("         fix:     {fix}");
            }
        }
    }
    if all_ok {
        Ok(())
    } else {
        Err(CliError::general(
            "doctor reported one or more blocking problems",
        ))
    }
}

/// Resolve the target config file path for `config set` / `config unset`:
/// explicit `--config` > `<exe dir>\audiophile-player.toml` (if exists) > `%APPDATA%\audiophile-player\config.toml`.
pub fn resolve_writable_config_path(explicit: Option<&Path>) -> Result<PathBuf, CliError> {
    audiophile_player_core::config::resolve_writable_config_path(explicit).map_err(CliError::config)
}

/// Build `config show` JSON payload (`schema: "ap.config/1"`).
pub fn config_show_json(
    config_path: Option<&Path>,
    include_defaults: bool,
) -> Result<JsonValue, CliError> {
    let loaded = PlayerConfig::discover_and_load(config_path).map_err(CliError::config)?;
    let defaults = PlayerConfig::default();
    let source_label = loaded
        .source_path
        .as_ref()
        .map(|p| format!("file:{}", p.display()))
        .unwrap_or_else(|| "default".to_string());

    let mut entries = Vec::new();
    for &key in ALL_KNOWN_CONFIG_KEYS {
        let cur = loaded.config.get_value_str(key);
        let def = defaults.get_value_str(key);
        let from_file = loaded.source_path.is_some() && cur != def;
        if !include_defaults && !from_file {
            continue;
        }
        entries.push(JsonValue::obj(vec![
            ("key", JsonValue::from(key)),
            ("value", JsonValue::opt_str(cur.as_deref())),
            ("default", JsonValue::opt_str(def.as_deref())),
            (
                "source",
                JsonValue::from(if from_file {
                    source_label.as_str()
                } else {
                    "default"
                }),
            ),
            (
                "restart_required",
                JsonValue::from(crate::cli_spec::config_key_requires_restart(key)),
            ),
        ]));
    }

    Ok(JsonValue::obj(vec![
        ("schema", JsonValue::from("ap.config/1")),
        (
            "config_file",
            JsonValue::opt_str(
                loaded
                    .source_path
                    .as_ref()
                    .map(|p| p.to_string_lossy())
                    .as_deref(),
            ),
        ),
        ("entries", JsonValue::Array(entries)),
    ]))
}

/// Perform validated, comment-preserving `config set <key> <value>` with `.bak` backup.
pub fn config_set_value(
    config_path: Option<&Path>,
    raw_key: &str,
    raw_value: &str,
) -> Result<JsonValue, CliError> {
    let canonical = canonicalize_config_key(raw_key).ok_or_else(|| {
        CliError::usage(
            format!("unknown config key '{raw_key}'"),
            "run `audiophile-player config show --effective` or `audiophile-player help --json`",
        )
    })?;
    let toml_val = format_toml_value_for_key(canonical, raw_value)
        .map_err(|e| CliError::usage(e, "run `audiophile-player help` to inspect valid values"))?;
    let path = resolve_writable_config_path(config_path)?;
    let existing =
        if path.is_file() {
            Some(fs::read_to_string(&path).map_err(|e| {
                CliError::config(format!("failed to read '{}': {e}", path.display()))
            })?)
        } else {
            None
        };
    let updated = upsert_toml_key_preserving_comments(existing.as_deref(), canonical, &toml_val)
        .map_err(CliError::config)?;
    write_config_with_backup(&path, &updated).map_err(CliError::config)?;

    Ok(JsonValue::obj(vec![
        ("schema", JsonValue::from("ap.config_set/1")),
        ("ok", JsonValue::from(true)),
        ("key", JsonValue::from(canonical)),
        ("value", JsonValue::from(raw_value.trim())),
        (
            "config_file",
            JsonValue::from(path.to_string_lossy().into_owned()),
        ),
        (
            "restart_required",
            JsonValue::from(crate::cli_spec::config_key_requires_restart(canonical)),
        ),
    ]))
}

/// Perform comment-preserving `config unset <key>` with `.bak` backup.
pub fn config_unset_value(
    config_path: Option<&Path>,
    raw_key: &str,
) -> Result<JsonValue, CliError> {
    let canonical = canonicalize_config_key(raw_key).ok_or_else(|| {
        CliError::usage(
            format!("unknown config key '{raw_key}'"),
            "run `audiophile-player config show --effective`",
        )
    })?;
    let path = resolve_writable_config_path(config_path)?;
    if !path.is_file() {
        return Ok(JsonValue::obj(vec![
            ("schema", JsonValue::from("ap.config_unset/1")),
            ("ok", JsonValue::from(true)),
            ("key", JsonValue::from(canonical)),
            ("removed", JsonValue::from(false)),
            (
                "config_file",
                JsonValue::from(path.to_string_lossy().into_owned()),
            ),
            ("restart_required", JsonValue::from(false)),
        ]));
    }
    let existing = fs::read_to_string(&path)
        .map_err(|e| CliError::config(format!("failed to read '{}': {e}", path.display())))?;
    let (updated, removed) =
        unset_toml_key_preserving_comments(&existing, canonical).map_err(CliError::config)?;
    if removed {
        write_config_with_backup(&path, &updated).map_err(CliError::config)?;
    }
    Ok(JsonValue::obj(vec![
        ("schema", JsonValue::from("ap.config_unset/1")),
        ("ok", JsonValue::from(true)),
        ("key", JsonValue::from(canonical)),
        ("removed", JsonValue::from(removed)),
        (
            "config_file",
            JsonValue::from(path.to_string_lossy().into_owned()),
        ),
        (
            "restart_required",
            JsonValue::from(removed && crate::cli_spec::config_key_requires_restart(canonical)),
        ),
    ]))
}

pub fn run_config_cli(cmd: ConfigCommand) -> Result<(), CliError> {
    match cmd {
        ConfigCommand::Show {
            config_path,
            effective,
            as_json,
        } => {
            let json = config_show_json(config_path.as_deref(), effective)?;
            if as_json {
                println!("{}", json.to_pretty_string());
                return Ok(());
            }
            let file = json
                .get("config_file")
                .and_then(JsonValue::as_str)
                .unwrap_or("(none — using built-in defaults)");
            println!("Config file: {file}");
            if let Some(entries) = json.get("entries").and_then(JsonValue::as_array) {
                for e in entries {
                    let k = e.get("key").and_then(JsonValue::as_str).unwrap_or("?");
                    let v = e
                        .get("value")
                        .and_then(JsonValue::as_str)
                        .unwrap_or("(unset)");
                    let src = e.get("source").and_then(JsonValue::as_str).unwrap_or("?");
                    println!("  {k:<26} = {v:<24} [{src}]");
                }
            }
            Ok(())
        }
        ConfigCommand::Set {
            key,
            value,
            config_path,
            as_json,
        } => {
            let res = config_set_value(config_path.as_deref(), &key, &value)?;
            if as_json {
                println!("{}", res.to_pretty_string());
            } else {
                let ck = res.get("key").and_then(JsonValue::as_str).unwrap_or(&key);
                let cf = res
                    .get("config_file")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("");
                println!(
                    "Set {ck} = {} in {cf} (backup saved as .bak).",
                    value.trim()
                );
                if res
                    .get("restart_required")
                    .and_then(JsonValue::as_bool)
                    .unwrap_or(true)
                {
                    println!(
                        "Note: run `audiophile-player restart` for the running player to pick up this change."
                    );
                }
            }
            Ok(())
        }
        ConfigCommand::Unset {
            key,
            config_path,
            as_json,
        } => {
            let res = config_unset_value(config_path.as_deref(), &key)?;
            if as_json {
                println!("{}", res.to_pretty_string());
            } else {
                let ck = res.get("key").and_then(JsonValue::as_str).unwrap_or(&key);
                let removed = res
                    .get("removed")
                    .and_then(JsonValue::as_bool)
                    .unwrap_or(false);
                if removed {
                    println!("Removed {ck} from config.toml (backup saved as .bak).");
                } else {
                    println!("{ck} was not set in config.toml.");
                }
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_devices_names_marks_only_auto_selected() {
        let json = JsonValue::obj(vec![(
            "devices",
            JsonValue::Array(vec![
                JsonValue::obj(vec![
                    ("friendly_name", JsonValue::from("Built-in Speakers")),
                    ("auto_selected", JsonValue::from(false)),
                ]),
                JsonValue::obj(vec![
                    (
                        "friendly_name",
                        JsonValue::from("Speakers (3- Gungnir 2 Unison 384)"),
                    ),
                    ("auto_selected", JsonValue::from(true)),
                ]),
            ]),
        )]);
        assert_eq!(
            format_devices_names(&json),
            "Built-in Speakers\n* Speakers (3- Gungnir 2 Unison 384)\n"
        );
    }

    #[test]
    fn config_set_creates_missing_file_and_quotes_paths_with_spaces() {
        let dir = std::env::temp_dir().join(format!(
            "ap_diag_cfg_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let cfg_path = dir.join("nested").join("config.toml");
        assert!(!cfg_path.exists());

        // Unset on missing file succeeds as a no-op without creating the file.
        let unset_missing = config_unset_value(Some(&cfg_path), "device").unwrap();
        assert_eq!(
            unset_missing.get("removed").and_then(JsonValue::as_bool),
            Some(false)
        );
        assert!(!cfg_path.exists());

        // Set music_dir & device with spaces creates parent dirs + valid quoted TOML.
        let music = r"D:\My Music\FLAC Library";
        let dev = "Speakers (3- Gungnir 2 Unison 384)";
        config_set_value(Some(&cfg_path), "music_dir", music).unwrap();
        config_set_value(Some(&cfg_path), "device", dev).unwrap();
        let loaded = PlayerConfig::discover_and_load(Some(&cfg_path)).unwrap();
        assert_eq!(
            loaded.config.player.music_dir.as_deref(),
            Some(Path::new(music))
        );
        assert_eq!(loaded.config.player.device.as_deref(), Some(dev));

        // Unset device removes it cleanly.
        let unset_ok = config_unset_value(Some(&cfg_path), "device").unwrap();
        assert_eq!(
            unset_ok.get("removed").and_then(JsonValue::as_bool),
            Some(true)
        );
        let reloaded = PlayerConfig::discover_and_load(Some(&cfg_path)).unwrap();
        assert_eq!(reloaded.config.player.device, None);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn doctor_evaluates_network_profiles_firewall_and_autostart() {
        let priv_ok = evaluate_network_profiles(&["Private".to_string()]);
        assert!(priv_ok.ok);
        let pub_warn = evaluate_network_profiles(&["Public".to_string()]);
        assert!(!pub_warn.ok);
        assert_eq!(pub_warn.severity, "warn");
        assert!(public_network_warning_from_profiles(&["Private".to_string()]).is_none());
        assert!(public_network_warning_from_profiles(&[]).is_none());
        assert!(public_network_warning_from_profiles(&["Public".to_string()]).is_some());
        assert!(
            public_network_warning_from_profiles(&["Private".to_string(), "Public".to_string()])
                .is_some()
        );

        let fw = |enabled: bool, direction: &str, action: &str, profile: &str, program: &str| {
            FirewallRule {
                enabled,
                direction: direction.to_string(),
                action: action.to_string(),
                profile: profile.to_string(),
                program: program.to_string(),
            }
        };
        let exe = Path::new(r"C:\Program Files\Audiophile Player\audiophile-player.exe");
        let missing_setup = evaluate_firewall_rules(&[], exe, "setup", true);
        assert!(!missing_setup.ok);
        assert_eq!(missing_setup.severity, "warn");
        let missing_portable_upnp = evaluate_firewall_rules(&[], exe, "portable", true);
        assert!(!missing_portable_upnp.ok);
        assert_eq!(missing_portable_upnp.severity, "warn");
        assert!(
            missing_portable_upnp
                .fix
                .as_deref()
                .is_some_and(|h| h.contains("netsh advfirewall") && h.contains("profile=private"))
        );
        let missing_src = evaluate_firewall_rules(&[], exe, "source", false);
        assert!(missing_src.ok);
        let match_priv = evaluate_firewall_rules(
            &[fw(
                true,
                "Inbound",
                "Allow",
                "Private",
                &exe.display().to_string(),
            )],
            exe,
            "setup",
            true,
        );
        assert!(match_priv.ok);
        // Outbound rule does not satisfy inbound check.
        let outbound_only = evaluate_firewall_rules(
            &[fw(
                true,
                "Outbound",
                "Allow",
                "Private",
                &exe.display().to_string(),
            )],
            exe,
            "setup",
            true,
        );
        assert!(!outbound_only.ok);
        // Inbound Block rule overrides Allow even when an Allow rule matches.
        let block_override = evaluate_firewall_rules(
            &[
                fw(
                    true,
                    "Inbound",
                    "Allow",
                    "Private",
                    &exe.display().to_string(),
                ),
                fw(
                    true,
                    "Inbound",
                    "Block",
                    "Private",
                    &exe.display().to_string(),
                ),
            ],
            exe,
            "portable",
            true,
        );
        assert!(!block_override.ok);
        assert!(block_override.detail.contains("Block"));
        let mismatch = evaluate_firewall_rules(
            &[fw(
                true,
                "Inbound",
                "Allow",
                "Private",
                r"C:\Old\audiophile-player.exe",
            )],
            exe,
            "setup",
            true,
        );
        assert!(!mismatch.ok);
        let public_fw = evaluate_firewall_rules(
            &[fw(
                true,
                "Inbound",
                "Allow",
                "Private, Public",
                &exe.display().to_string(),
            )],
            exe,
            "setup",
            true,
        );
        assert!(!public_fw.ok);

        // Disabled matching rule must warn (does not count as enabled match).
        let disabled_match = evaluate_firewall_rules(
            &[fw(
                false,
                "Inbound",
                "Allow",
                "Private",
                &exe.display().to_string(),
            )],
            exe,
            "setup",
            true,
        );
        assert!(!disabled_match.ok);
        assert_eq!(disabled_match.severity, "warn");

        // Profile "Any" must warn as public/unrestricted exposure.
        let any_fw = evaluate_firewall_rules(
            &[fw(
                true,
                "Inbound",
                "Allow",
                "Any",
                &exe.display().to_string(),
            )],
            exe,
            "setup",
            true,
        );
        assert!(!any_fw.ok);
        assert!(any_fw.detail.contains("Any"));

        // Multiple rules: one disabled old rule + one enabled matching Private rule passes;
        // adding an enabled Public rule fails even when another Private rule matches.
        let multi_ok = evaluate_firewall_rules(
            &[
                fw(
                    false,
                    "Inbound",
                    "Allow",
                    "Public",
                    r"C:\Old\audiophile-player.exe",
                ),
                fw(
                    true,
                    "Inbound",
                    "Allow",
                    "Private",
                    &exe.display().to_string(),
                ),
            ],
            exe,
            "setup",
            true,
        );
        assert!(multi_ok.ok);
        let multi_bad = evaluate_firewall_rules(
            &[
                fw(
                    true,
                    "Inbound",
                    "Allow",
                    "Private",
                    &exe.display().to_string(),
                ),
                fw(
                    true,
                    "Inbound",
                    "Allow",
                    "Public",
                    r"C:\Old\audiophile-player.exe",
                ),
            ],
            exe,
            "setup",
            true,
        );
        assert!(!multi_bad.ok);

        assert!(evaluate_autostart_status(None, Some(exe), |_| true).ok);
        let ok_auto = evaluate_autostart_status(
            Some(r#""C:\Program Files\Audiophile Player\audiophile-player.exe" --tray"#),
            Some(exe),
            |_| true,
        );
        assert!(ok_auto.ok);
        let stale_auto = evaluate_autostart_status(
            Some(r#""C:\Gone\audiophile-player.exe" --tray"#),
            Some(exe),
            |_| false,
        );
        assert!(!stale_auto.ok);
        assert_eq!(stale_auto.severity, "warn");
        assert!(stale_auto.detail.contains("stale"));
    }

    #[test]
    fn run_command_stdout_with_timeout_kills_slow_child() {
        #[cfg(windows)]
        let mut slow_cmd = {
            let mut c = Command::new("ping");
            // Wait ~5 seconds; timeout below must kill it promptly.
            c.args(["-n", "6", "127.0.0.1"]);
            c
        };
        #[cfg(not(windows))]
        let mut slow_cmd = {
            let mut c = Command::new("sleep");
            c.arg("5");
            c
        };

        let t0 = std::time::Instant::now();
        let res =
            run_command_stdout_with_timeout(&mut slow_cmd, std::time::Duration::from_millis(150))
                .expect("spawn must succeed");
        assert!(res.is_none(), "slow command must time out and be killed");
        assert!(
            t0.elapsed() < std::time::Duration::from_secs(2),
            "timeout must not wait for full 5s child"
        );
    }
}
