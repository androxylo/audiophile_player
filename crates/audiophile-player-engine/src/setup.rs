// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Lone-executable self-setup, cleanup, and embedded license notices:
//! - `audiophile-player setup [--shortcut[=yes|no]] [--autostart[=on|off]] [--firewall[=yes|no]] [--yes] [--json]`
//! - `audiophile-player doctor --fix [--config <PATH>] [--json]`
//! - `audiophile-player uninstall [--purge] [--keep-exe] [--yes] [--json]`
//! - `audiophile-player licenses [--json]`
//!
//! All steps are idempotent and per-user; only the Windows Firewall step requests UAC elevation
//! via `ShellExecuteExW("runas")` so users keep full control and declining UAC changes nothing.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use audiophile_player_core::json::JsonValue;

use crate::diag::resolve_final_path;
use crate::exit_codes::{CliError, EXIT_ELEVATION_DECLINED};
use crate::update::{InstallKind, detect_install_kind};

/// Embedded third-party Rust crate license texts for single-exe distribution compliance.
pub const THIRD_PARTY_LICENSES: &str = include_str!("../THIRD-PARTY-LICENSES.txt");

/// Windows Firewall rule grouping managed by Audiophile Player `setup` / `uninstall`.
pub const FIREWALL_RULE_GROUP: &str = "Audiophile Player";

/// Persisted record of per-user artifacts created by `audiophile-player setup`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SetupState {
    pub created_shortcuts: Vec<String>,
    pub firewall_rule_name: Option<String>,
    pub exe: Option<String>,
}

impl SetupState {
    pub fn to_json(&self) -> JsonValue {
        JsonValue::obj(vec![
            (
                "created_shortcuts",
                JsonValue::Array(
                    self.created_shortcuts
                        .iter()
                        .map(|s| JsonValue::from(s.as_str()))
                        .collect(),
                ),
            ),
            (
                "firewall_rule_name",
                JsonValue::opt_str(self.firewall_rule_name.as_deref()),
            ),
            ("exe", JsonValue::opt_str(self.exe.as_deref())),
        ])
    }

    pub fn from_json_str(text: &str) -> Option<Self> {
        let val = JsonValue::parse(text).ok()?;
        let created_shortcuts = val
            .get("created_shortcuts")
            .and_then(JsonValue::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(JsonValue::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let firewall_rule_name = val
            .get("firewall_rule_name")
            .and_then(JsonValue::as_str)
            .map(str::to_string);
        let exe = val
            .get("exe")
            .and_then(JsonValue::as_str)
            .map(str::to_string);
        Some(Self {
            created_shortcuts,
            firewall_rule_name,
            exe,
        })
    }
}

/// Options parsed for `audiophile-player setup`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SetupOptions {
    pub shortcut: Option<bool>,
    pub autostart: Option<bool>,
    pub firewall: Option<bool>,
    pub yes: bool,
    pub as_json: bool,
}

/// Options parsed for `audiophile-player uninstall`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UninstallOptions {
    pub purge: bool,
    pub keep_exe: bool,
    pub yes: bool,
    pub as_json: bool,
}

/// Compute default setup actions based on install kind and whether UPnP is enabled.
pub fn default_setup_plan(
    kind: InstallKind,
    upnp_enabled: bool,
    opts: &SetupOptions,
) -> (bool, Option<bool>, bool) {
    // MSIX / Microsoft Store packages declare Start Menu tile, AppExecutionAlias, StartupTask,
    // and Private-only FirewallRules in AppxManifest.xml; never create shortcuts, HKCU Run keys,
    // or elevate for firewall rules.
    if kind == InstallKind::Msix {
        return (false, None, false);
    }
    let want_shortcut = opts.shortcut.unwrap_or(match kind {
        InstallKind::Msix | InstallKind::Setup | InstallKind::Scoop => false,
        InstallKind::Portable
        | InstallKind::Bootstrap
        | InstallKind::Winget
        | InstallKind::Chocolatey
        | InstallKind::Cargo => true,
    });
    let want_autostart = opts.autostart;
    let want_firewall = opts.firewall.unwrap_or(upnp_enabled);
    (want_shortcut, want_autostart, want_firewall)
}

/// Return the managed firewall rule name for a given install kind.
pub fn firewall_rule_name_for(kind: InstallKind) -> String {
    format!("Audiophile Player ({})", kind.as_str())
}

/// Build the manual elevated `netsh` command shown when UAC is declined or on non-Windows.
pub fn manual_firewall_netsh(exe: &Path, rule_name: &str) -> String {
    let resolved = resolve_final_path(exe);
    format!(
        "netsh advfirewall firewall add rule name=\"{rule_name}\" dir=in action=allow program=\"{}\" profile=private enable=yes",
        resolved.display()
    )
}

/// Return the Start Menu shortcut path (`%APPDATA%\Microsoft\Windows\Start Menu\Programs\Audiophile Player.lnk`).
pub fn start_menu_shortcut_path() -> Option<PathBuf> {
    let appdata = std::env::var_os("APPDATA")?;
    Some(
        PathBuf::from(appdata)
            .join("Microsoft")
            .join("Windows")
            .join("Start Menu")
            .join("Programs")
            .join("Audiophile Player.lnk"),
    )
}

/// Return `%LOCALAPPDATA%\audiophile-player\setup.json`.
pub fn setup_state_path() -> Option<PathBuf> {
    let lad = std::env::var_os("LOCALAPPDATA")?;
    Some(
        PathBuf::from(lad)
            .join("audiophile-player")
            .join("setup.json"),
    )
}

pub fn load_setup_state() -> SetupState {
    setup_state_path()
        .and_then(|p| fs::read_to_string(p).ok())
        .and_then(|t| SetupState::from_json_str(&t))
        .unwrap_or_default()
}

pub fn save_setup_state(state: &SetupState) -> Result<(), CliError> {
    let Some(path) = setup_state_path() else {
        return Ok(());
    };
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| {
            CliError::general(format!("failed to create {}: {e}", parent.display()))
        })?;
    }
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, state.to_json().to_pretty_string())
        .map_err(|e| CliError::general(format!("failed to write {}: {e}", tmp.display())))?;
    fs::rename(&tmp, &path)
        .map_err(|e| CliError::general(format!("failed to save {}: {e}", path.display())))?;
    Ok(())
}

/// Print embedded license notices (`audiophile-player licenses [--json]`).
pub fn run_licenses_cli(as_json: bool) -> Result<(), CliError> {
    if as_json {
        let out = JsonValue::obj(vec![
            ("schema", JsonValue::from("ap.licenses/1")),
            ("license", JsonValue::from("GPL-3.0-or-later")),
            ("third_party_text", JsonValue::from(THIRD_PARTY_LICENSES)),
        ]);
        println!("{}", out.to_pretty_string());
    } else {
        print!("{THIRD_PARTY_LICENSES}");
    }
    Ok(())
}

/// Execute `audiophile-player setup`.
pub fn run_setup_cli(opts: SetupOptions, config_path: Option<&Path>) -> Result<(), CliError> {
    let kind = detect_install_kind();
    if kind == InstallKind::Msix {
        let note = "Start Menu tile, audiophile-player CLI alias, Startup task, and Private-only UPnP firewall rules are managed automatically by the Microsoft Store package (no elevation needed). Manage Start with Windows in Settings > Apps > Startup.";
        let actions = vec![JsonValue::obj(vec![
            ("step", JsonValue::from("msix")),
            ("ok", JsonValue::from(true)),
            ("detail", JsonValue::from(note)),
        ])];
        if opts.as_json {
            let out = JsonValue::obj(vec![
                ("schema", JsonValue::from("ap.setup/1")),
                ("ok", JsonValue::from(true)),
                ("install_kind", JsonValue::from(kind.as_str())),
                ("actions", JsonValue::Array(actions)),
            ]);
            println!("{}", out.to_pretty_string());
        } else {
            println!("Audiophile Player setup (msix):");
            println!("  [OK  ] msix       {note}");
        }
        return Ok(());
    }
    let exe = std::env::current_exe()
        .map_err(|e| CliError::general(format!("failed to locate current exe: {e}")))?;
    let resolved_exe = resolve_final_path(&exe);
    let upnp_enabled = audiophile_player_core::config::PlayerConfig::discover_and_load(config_path)
        .map(|loaded| loaded.config.upnp.enabled)
        .unwrap_or(true);
    let (want_shortcut, want_autostart, want_firewall) =
        default_setup_plan(kind, upnp_enabled, &opts);

    let mut state = load_setup_state();
    state.exe = Some(resolved_exe.display().to_string());
    let mut actions: Vec<JsonValue> = Vec::new();
    let mut declined = false;

    if want_shortcut {
        #[cfg(windows)]
        {
            match create_start_menu_shortcut(&resolved_exe) {
                Ok(lnk) => {
                    let s = lnk.display().to_string();
                    if !state.created_shortcuts.contains(&s) {
                        state.created_shortcuts.push(s.clone());
                    }
                    actions.push(JsonValue::obj(vec![
                        ("step", JsonValue::from("shortcut")),
                        ("ok", JsonValue::from(true)),
                        ("detail", JsonValue::from(format!("created {s}"))),
                    ]));
                }
                Err(e) => {
                    actions.push(JsonValue::obj(vec![
                        ("step", JsonValue::from("shortcut")),
                        ("ok", JsonValue::from(false)),
                        ("detail", JsonValue::from(e)),
                    ]));
                }
            }
        }
        #[cfg(not(windows))]
        {
            actions.push(JsonValue::obj(vec![
                ("step", JsonValue::from("shortcut")),
                ("ok", JsonValue::from(false)),
                (
                    "detail",
                    JsonValue::from("Start Menu shortcuts are Windows-only"),
                ),
            ]));
        }
    }

    if let Some(enable) = want_autostart {
        match crate::tray::set_autostart_enabled(enable) {
            Ok(()) => {
                actions.push(JsonValue::obj(vec![
                    ("step", JsonValue::from("autostart")),
                    ("ok", JsonValue::from(true)),
                    (
                        "detail",
                        JsonValue::from(if enable {
                            "enabled Start with Windows"
                        } else {
                            "disabled Start with Windows"
                        }),
                    ),
                ]));
            }
            Err(e) => {
                actions.push(JsonValue::obj(vec![
                    ("step", JsonValue::from("autostart")),
                    ("ok", JsonValue::from(false)),
                    ("detail", JsonValue::from(e.message)),
                ]));
            }
        }
    }

    if want_firewall {
        let rule_name = firewall_rule_name_for(kind);
        #[cfg(windows)]
        {
            match apply_firewall_rule_elevated(&exe, &resolved_exe, &rule_name, false) {
                Ok(()) => {
                    state.firewall_rule_name = Some(rule_name.clone());
                    actions.push(JsonValue::obj(vec![
                        ("step", JsonValue::from("firewall")),
                        ("ok", JsonValue::from(true)),
                        (
                            "detail",
                            JsonValue::from(format!(
                                "added Private-only inbound Allow rule '{rule_name}'"
                            )),
                        ),
                    ]));
                }
                Err(FirewallApplyError::Declined) => {
                    declined = true;
                    let manual = manual_firewall_netsh(&resolved_exe, &rule_name);
                    actions.push(JsonValue::obj(vec![
                        ("step", JsonValue::from("firewall")),
                        ("ok", JsonValue::from(false)),
                        (
                            "detail",
                            JsonValue::from(format!(
                                "UAC declined; run in admin PowerShell: {manual}"
                            )),
                        ),
                    ]));
                }
                Err(FirewallApplyError::Failed(msg)) => {
                    actions.push(JsonValue::obj(vec![
                        ("step", JsonValue::from("firewall")),
                        ("ok", JsonValue::from(false)),
                        ("detail", JsonValue::from(msg)),
                    ]));
                }
            }
        }
        #[cfg(not(windows))]
        {
            let manual = manual_firewall_netsh(&resolved_exe, &rule_name);
            actions.push(JsonValue::obj(vec![
                ("step", JsonValue::from("firewall")),
                ("ok", JsonValue::from(false)),
                (
                    "detail",
                    JsonValue::from(format!(
                        "Windows Firewall rules are Windows-only ({manual})"
                    )),
                ),
            ]));
        }
    }

    let _ = save_setup_state(&state);
    let all_ok = actions
        .iter()
        .all(|a| a.get("ok").and_then(JsonValue::as_bool).unwrap_or(false));

    if opts.as_json {
        let out = JsonValue::obj(vec![
            ("schema", JsonValue::from("ap.setup/1")),
            ("ok", JsonValue::from(all_ok)),
            ("install_kind", JsonValue::from(kind.as_str())),
            ("actions", JsonValue::Array(actions)),
        ]);
        println!("{}", out.to_pretty_string());
    } else {
        println!("Audiophile Player setup ({}):", kind.as_str());
        if actions.is_empty() {
            println!("  Nothing to change (install kind defaults require no extra steps).");
        }
        for a in &actions {
            let step = a.get("step").and_then(JsonValue::as_str).unwrap_or("?");
            let ok = a.get("ok").and_then(JsonValue::as_bool).unwrap_or(false);
            let detail = a.get("detail").and_then(JsonValue::as_str).unwrap_or("");
            println!(
                "  [{}] {step:<10} {detail}",
                if ok { "OK  " } else { "SKIP" }
            );
        }
    }

    if declined {
        return Err(CliError {
            code: EXIT_ELEVATION_DECLINED,
            message: "Windows administrator permission (UAC) was declined for the firewall rule"
                .to_string(),
            hint: Some(manual_firewall_netsh(
                &resolved_exe,
                &firewall_rule_name_for(kind),
            )),
        });
    }
    Ok(())
}

/// Run the elevated firewall helper (`setup --firewall-helper ...` or `--firewall-remove-helper`).
pub fn run_firewall_helper(exe: &Path, rule_name: &str, remove_only: bool, handoff: &Path) -> i32 {
    if detect_install_kind() == InstallKind::Msix {
        return 1;
    }
    let res = apply_firewall_rule_direct(exe, rule_name, remove_only);
    let body = match &res {
        Ok(()) => JsonValue::obj(vec![("ok", JsonValue::from(true))]),
        Err(msg) => JsonValue::obj(vec![
            ("ok", JsonValue::from(false)),
            ("error", JsonValue::from(msg.as_str())),
        ]),
    };
    let _ = fs::write(handoff, body.to_pretty_string());
    if res.is_ok() { 0 } else { 1 }
}

/// Execute `audiophile-player doctor --fix`: apply safe fixes for failing check ids.
pub fn run_doctor_fix(config_path: Option<&Path>, as_json: bool) -> Result<(), CliError> {
    let (report, _ok) = crate::diag::doctor_report_json(config_path);
    let fw_needs_fix = report
        .get("checks")
        .and_then(JsonValue::as_array)
        .is_some_and(|arr| {
            arr.iter().any(|c| {
                c.get("id").and_then(JsonValue::as_str) == Some("firewall_rule")
                    && !c.get("ok").and_then(JsonValue::as_bool).unwrap_or(true)
            })
        });
    let kind = detect_install_kind();
    let missing_shortcut = matches!(
        kind,
        InstallKind::Portable | InstallKind::Bootstrap | InstallKind::Winget | InstallKind::Cargo
    ) && start_menu_shortcut_path().is_some_and(|p| !p.is_file());

    let opts = SetupOptions {
        shortcut: Some(missing_shortcut),
        autostart: None,
        firewall: Some(fw_needs_fix),
        yes: true,
        as_json,
    };
    run_setup_cli(opts, config_path)
}

/// Execute `audiophile-player uninstall [--purge] [--keep-exe] [--yes] [--json]`.
pub fn run_uninstall_cli(opts: UninstallOptions) -> Result<(), CliError> {
    let kind = detect_install_kind();
    let exe = std::env::current_exe()
        .map_err(|e| CliError::general(format!("failed to locate current exe: {e}")))?;
    let resolved_exe = resolve_final_path(&exe);
    let mut actions: Vec<JsonValue> = Vec::new();

    // 1. Stop any running instance cleanly.
    let stop_ok = crate::lifecycle::run_stop_cli(false, false).is_ok();
    actions.push(JsonValue::obj(vec![
        ("step", JsonValue::from("stop")),
        ("ok", JsonValue::from(true)),
        (
            "detail",
            JsonValue::from(if stop_ok {
                "stopped running player"
            } else {
                "no running player stopped"
            }),
        ),
    ]));

    if kind == InstallKind::Msix {
        actions.push(JsonValue::obj(vec![
            ("step", JsonValue::from("exe")),
            ("ok", JsonValue::from(true)),
            (
                "detail",
                JsonValue::from(
                    "Uninstall via Windows Settings > Apps > Installed apps > Audiophile Player > Uninstall (note: uninstalling the Store app also removes its packaged settings).",
                ),
            ),
        ]));
        if opts.as_json {
            let out = JsonValue::obj(vec![
                ("schema", JsonValue::from("ap.uninstall/1")),
                ("ok", JsonValue::from(true)),
                ("install_kind", JsonValue::from(kind.as_str())),
                ("purged", JsonValue::from(false)),
                ("actions", JsonValue::Array(actions)),
            ]);
            println!("{}", out.to_pretty_string());
        } else {
            println!("Audiophile Player uninstall (msix):");
            for a in &actions {
                let step = a.get("step").and_then(JsonValue::as_str).unwrap_or("?");
                let detail = a.get("detail").and_then(JsonValue::as_str).unwrap_or("");
                println!("  [OK  ] {step:<11} {detail}");
            }
        }
        return Ok(());
    }

    // 2. If Inno Setup install and not --keep-exe, delegate to unins000.exe.
    if kind == InstallKind::Setup
        && !opts.keep_exe
        && let Some(unins) = exe
            .parent()
            .map(|d| d.join("unins000.exe"))
            .filter(|p| p.is_file())
    {
        #[cfg(windows)]
        {
            let mut cmd = Command::new(&unins);
            if opts.yes {
                cmd.args(["/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART"]);
            }
            let status = cmd.status().map_err(|e| {
                CliError::general(format!("failed to run {}: {e}", unins.display()))
            })?;
            actions.push(JsonValue::obj(vec![
                ("step", JsonValue::from("uninstaller")),
                ("ok", JsonValue::from(status.success())),
                ("detail", JsonValue::from(unins.display().to_string())),
            ]));
        }
    }

    // 3. Remove HKCU Run entry only if it points at this executable.
    if let Some(entry) = crate::tray::read_autostart_entry()
        && let Some(target) = crate::tray::parse_autostart_exe_path(&entry)
        && resolve_final_path(&target)
            .to_string_lossy()
            .eq_ignore_ascii_case(&resolved_exe.to_string_lossy())
    {
        let ok = crate::tray::set_autostart_enabled(false).is_ok();
        actions.push(JsonValue::obj(vec![
            ("step", JsonValue::from("autostart")),
            ("ok", JsonValue::from(ok)),
            (
                "detail",
                JsonValue::from("removed Start with Windows entry"),
            ),
        ]));
    }

    // 4. Remove shortcuts and firewall rule recorded in setup.json.
    let state = load_setup_state();
    for lnk in &state.created_shortcuts {
        let p = Path::new(lnk);
        if p.is_file() {
            let ok = fs::remove_file(p).is_ok();
            actions.push(JsonValue::obj(vec![
                ("step", JsonValue::from("shortcut")),
                ("ok", JsonValue::from(ok)),
                ("detail", JsonValue::from(format!("removed {lnk}"))),
            ]));
        }
    }
    if let Some(rule_name) = state.firewall_rule_name.as_deref() {
        #[cfg(windows)]
        {
            match apply_firewall_rule_elevated(&exe, &resolved_exe, rule_name, true) {
                Ok(()) => actions.push(JsonValue::obj(vec![
                    ("step", JsonValue::from("firewall")),
                    ("ok", JsonValue::from(true)),
                    ("detail", JsonValue::from(format!("removed rule '{rule_name}'"))),
                ])),
                Err(FirewallApplyError::Declined) => actions.push(JsonValue::obj(vec![
                    ("step", JsonValue::from("firewall")),
                    ("ok", JsonValue::from(false)),
                    (
                        "detail",
                        JsonValue::from(
                            "UAC declined; remove manually: Get-NetFirewallRule -DisplayName 'Audiophile Player*' | Remove-NetFirewallRule",
                        ),
                    ),
                ])),
                Err(FirewallApplyError::Failed(msg)) => actions.push(JsonValue::obj(vec![
                    ("step", JsonValue::from("firewall")),
                    ("ok", JsonValue::from(false)),
                    ("detail", JsonValue::from(msg)),
                ])),
            }
        }
    }

    // 5. Optional --purge of %APPDATA% and %LOCALAPPDATA% data directories.
    if opts.purge {
        for var in ["APPDATA", "LOCALAPPDATA"] {
            if let Some(root) = std::env::var_os(var) {
                let dir = PathBuf::from(root).join("audiophile-player");
                if dir.exists() {
                    let ok = fs::remove_dir_all(&dir).is_ok();
                    actions.push(JsonValue::obj(vec![
                        ("step", JsonValue::from("purge")),
                        ("ok", JsonValue::from(ok)),
                        ("detail", JsonValue::from(dir.display().to_string())),
                    ]));
                }
            }
        }
    } else if let Some(sp) = setup_state_path() {
        let _ = fs::remove_file(sp);
    }

    // 6. Executable removal or package-manager hint.
    let pm_hint = match kind {
        InstallKind::Msix => {
            Some("Settings > Apps > Installed apps > Audiophile Player > Uninstall")
        }
        InstallKind::Scoop => Some("scoop uninstall audiophile-player"),
        InstallKind::Winget => Some("winget uninstall --id androxylo.AudiophilePlayer -e"),
        InstallKind::Chocolatey => Some("choco uninstall audiophile-player"),
        InstallKind::Cargo => Some("cargo uninstall audiophile-player"),
        InstallKind::Bootstrap => Some("bootstrap.ps1 -Uninstall"),
        InstallKind::Setup | InstallKind::Portable => None,
    };
    if let Some(hint) = pm_hint {
        actions.push(JsonValue::obj(vec![
            ("step", JsonValue::from("exe")),
            ("ok", JsonValue::from(true)),
            (
                "detail",
                JsonValue::from(format!("run `{hint}` to remove the binary")),
            ),
        ]));
    } else if kind == InstallKind::Portable && !opts.keep_exe {
        #[cfg(windows)]
        {
            let del_cmd = format!("ping -n 3 127.0.0.1 >nul & del /f /q \"{}\"", exe.display());
            let spawned = Command::new("cmd").args(["/C", &del_cmd]).spawn().is_ok();
            actions.push(JsonValue::obj(vec![
                ("step", JsonValue::from("exe")),
                ("ok", JsonValue::from(spawned)),
                (
                    "detail",
                    JsonValue::from("scheduled self-delete after exit"),
                ),
            ]));
        }
    }

    if opts.as_json {
        let out = JsonValue::obj(vec![
            ("schema", JsonValue::from("ap.uninstall/1")),
            ("ok", JsonValue::from(true)),
            ("install_kind", JsonValue::from(kind.as_str())),
            ("purged", JsonValue::from(opts.purge)),
            ("actions", JsonValue::Array(actions)),
        ]);
        println!("{}", out.to_pretty_string());
    } else {
        println!("Audiophile Player uninstall ({}):", kind.as_str());
        for a in &actions {
            let step = a.get("step").and_then(JsonValue::as_str).unwrap_or("?");
            let ok = a.get("ok").and_then(JsonValue::as_bool).unwrap_or(false);
            let detail = a.get("detail").and_then(JsonValue::as_str).unwrap_or("");
            println!(
                "  [{}] {step:<11} {detail}",
                if ok { "OK  " } else { "WARN" }
            );
        }
    }
    Ok(())
}

#[cfg(windows)]
enum FirewallApplyError {
    Declined,
    Failed(String),
}

#[cfg(windows)]
fn create_start_menu_shortcut(exe: &Path) -> Result<PathBuf, String> {
    let lnk = start_menu_shortcut_path()
        .ok_or_else(|| "APPDATA is unavailable; cannot locate Start Menu folder".to_string())?;
    if let Some(parent) = lnk.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("failed to create Start Menu dir: {e}"))?;
    }
    let work_dir = exe
        .parent()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    let esc = |s: &str| s.replace('\'', "''");
    let script = format!(
        "$ws = New-Object -ComObject WScript.Shell; \
         $s = $ws.CreateShortcut('{}'); \
         $s.TargetPath = '{}'; \
         $s.Arguments = '--tray'; \
         $s.WorkingDirectory = '{}'; \
         $s.IconLocation = '{},0'; \
         $s.Description = 'Audiophile Player'; \
         $s.Save()",
        esc(&lnk.display().to_string()),
        esc(&exe.display().to_string()),
        esc(&work_dir),
        esc(&exe.display().to_string()),
    );
    let status = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .status()
        .map_err(|e| format!("failed to run PowerShell shortcut helper: {e}"))?;
    if !status.success() {
        return Err(format!(
            "shortcut creation failed (exit {:?})",
            status.code()
        ));
    }
    Ok(lnk)
}

#[cfg(windows)]
fn apply_firewall_rule_elevated(
    self_exe: &Path,
    target_exe: &Path,
    rule_name: &str,
    remove_only: bool,
) -> Result<(), FirewallApplyError> {
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_CANCELLED, GetLastError};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, INFINITE, WaitForSingleObject,
    };
    use windows_sys::Win32::UI::Shell::{
        SEE_MASK_FLAG_NO_UI, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
    };

    let handoff = std::env::temp_dir().join(format!("ap-fw-handoff-{}.json", std::process::id()));
    let _ = fs::remove_file(&handoff);
    let mode_flag = if remove_only {
        "--firewall-remove-helper"
    } else {
        "--firewall-helper"
    };
    let params_str = format!(
        "setup {mode_flag} --exe \"{}\" --rule-name \"{rule_name}\" --handoff \"{}\"",
        target_exe.display(),
        handoff.display()
    );
    let verb: Vec<u16> = "runas\0".encode_utf16().collect();
    let file_w: Vec<u16> = format!("{}\0", self_exe.display()).encode_utf16().collect();
    let params_w: Vec<u16> = format!("{params_str}\0").encode_utf16().collect();

    let mut sei: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    sei.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
    sei.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_FLAG_NO_UI;
    sei.lpVerb = verb.as_ptr();
    sei.lpFile = file_w.as_ptr();
    sei.lpParameters = params_w.as_ptr();
    sei.nShow = 0; // SW_HIDE

    let ok = unsafe { ShellExecuteExW(&mut sei) };
    if ok == 0 {
        let err = unsafe { GetLastError() };
        let _ = fs::remove_file(&handoff);
        if err == ERROR_CANCELLED {
            return Err(FirewallApplyError::Declined);
        }
        return Err(FirewallApplyError::Failed(format!(
            "ShellExecuteExW failed (Win32 error {err})"
        )));
    }
    let mut exit_code: u32 = 1;
    if !sei.hProcess.is_null() {
        unsafe {
            WaitForSingleObject(sei.hProcess, INFINITE);
            let _ = GetExitCodeProcess(sei.hProcess, &mut exit_code);
            let _ = CloseHandle(sei.hProcess);
        }
    }
    let result_text = fs::read_to_string(&handoff).ok();
    let _ = fs::remove_file(&handoff);
    if exit_code == 0 {
        Ok(())
    } else {
        let detail = result_text
            .as_deref()
            .and_then(|t| JsonValue::parse(t).ok())
            .and_then(|v| {
                v.get("error")
                    .and_then(JsonValue::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_else(|| format!("firewall helper exited with code {exit_code}"));
        Err(FirewallApplyError::Failed(detail))
    }
}

fn apply_firewall_rule_direct(
    exe: &Path,
    rule_name: &str,
    remove_only: bool,
) -> Result<(), String> {
    #[cfg(not(windows))]
    {
        let _ = (exe, rule_name, remove_only);
        Err("Windows Firewall is only available on Windows".to_string())
    }
    #[cfg(windows)]
    {
        let resolved = resolve_final_path(exe);
        // Remove existing matching rules by name and any Windows-prompt rule pointing at the same exe.
        let esc = |s: &str| s.replace('\'', "''");
        let ps_del = format!(
            "Get-NetFirewallRule -Direction Inbound -ErrorAction SilentlyContinue | \
             Where-Object {{ $_.DisplayName -eq '{}' -or ($_.Group -eq '{}' -and (($_ | Get-NetFirewallApplicationFilter -ErrorAction SilentlyContinue).Program -ieq '{}')) }} | \
             Remove-NetFirewallRule -ErrorAction SilentlyContinue",
            esc(rule_name),
            esc(FIREWALL_RULE_GROUP),
            esc(&resolved.display().to_string()),
        );
        let _ = Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &ps_del])
            .status();
        if remove_only {
            return Ok(());
        }
        let status = Command::new("netsh")
            .args([
                "advfirewall",
                "firewall",
                "add",
                "rule",
                &format!("name={rule_name}"),
                "dir=in",
                "action=allow",
                &format!("program={}", resolved.display()),
                "profile=private",
                "enable=yes",
            ])
            .status()
            .map_err(|e| format!("failed to run netsh: {e}"))?;
        if !status.success() {
            return Err(format!("netsh failed with exit {:?}", status.code()));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_setup_plan_respects_install_kind_and_flags() {
        let opts = SetupOptions::default();
        assert_eq!(
            default_setup_plan(InstallKind::Setup, true, &opts),
            (false, None, true)
        );
        assert_eq!(
            default_setup_plan(InstallKind::Scoop, false, &opts),
            (false, None, false)
        );
        assert_eq!(
            default_setup_plan(InstallKind::Portable, true, &opts),
            (true, None, true)
        );
        assert_eq!(
            default_setup_plan(InstallKind::Cargo, true, &opts),
            (true, None, true)
        );
        let explicit = SetupOptions {
            shortcut: Some(false),
            autostart: Some(true),
            firewall: Some(false),
            yes: true,
            as_json: false,
        };
        assert_eq!(
            default_setup_plan(InstallKind::Portable, true, &explicit),
            (false, Some(true), false)
        );
        assert_eq!(
            default_setup_plan(InstallKind::Msix, true, &explicit),
            (false, None, false)
        );
        assert_eq!(
            default_setup_plan(InstallKind::Msix, true, &opts),
            (false, None, false)
        );
    }

    #[test]
    fn setup_state_round_trips_json() {
        let state = SetupState {
            created_shortcuts: vec![r"C:\Users\u\Start Menu\Audiophile Player.lnk".to_string()],
            firewall_rule_name: Some("Audiophile Player (portable)".to_string()),
            exe: Some(r"D:\AP\audiophile-player.exe".to_string()),
        };
        let parsed = SetupState::from_json_str(&state.to_json().to_pretty_string())
            .expect("round-trip setup.json");
        assert_eq!(parsed, state);
    }

    #[test]
    fn embedded_third_party_licenses_is_non_empty() {
        assert!(THIRD_PARTY_LICENSES.contains("Audiophile Player"));
        assert!(THIRD_PARTY_LICENSES.len() > 10_000);
    }

    #[test]
    fn manual_firewall_netsh_includes_private_profile() {
        let cmd = manual_firewall_netsh(
            Path::new(r"C:\Tools\audiophile-player.exe"),
            "Audiophile Player (portable)",
        );
        assert!(cmd.contains("dir=in action=allow"));
        assert!(cmd.contains("profile=private"));
        assert!(cmd.contains("Audiophile Player (portable)"));
    }
}
