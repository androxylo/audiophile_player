// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Production [`ControlBackend`] implementation backing `/api/v1/settings` (`ap.settings/2`)
//! and `/api/v1/engine/restart` (`ap-10` Step 1).

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use audiophile_player_control::server::{fs_volume_key, run_fs_op_bounded_for_key};
use audiophile_player_control::state::{BackendError, ControlBackend, RestartWhen};
use audiophile_player_core::config::{
    ALLOWED_OPT_LEVELS, OutputTransport, PlayerConfig, config_revision, is_valid_dac_bits,
    is_valid_shaper_name, resolve_writable_config_path, validate_music_dir_syntax_str,
    write_config_keys,
};
use audiophile_player_core::format::is_valid_max_rate;
use audiophile_player_core::json::JsonValue;
use audiophile_player_core::user_filters::{KNOWN_FILTER_NAMES, is_known_filter_name};
use audiophile_player_output_win::wasapi_exclusive::enumerate_wasapi_render_devices;
use audiophile_player_output_win::wdm_ks::enumerate_wdm_ks_render_devices;
use audiophile_player_source::library::{default_user_music_dir, is_symlink_or_mount_point};

/// Maximum FLAC files counted during a dry-run/apply `music_dir` validation walk.
pub const FLAC_COUNT_CAP: usize = 10_000;
const MUSIC_DIR_CHECK_TIMEOUT: Duration = Duration::from_secs(3);
const MUSIC_DIR_WALK_BUDGET: Duration = Duration::from_millis(2500);
const MAX_WALK_DEPTH: usize = 16;

/// Canonical UI field -> `(toml_config_key, is_nullable)` mapping for TOML-backed Settings fields.
const SETTINGS_FIELDS: &[&str] = &[
    "music_dir",
    "device",
    "output",
    "ultimate",
    "max_rate",
    "filter",
    "shaper",
    "dac_bits",
    "opt",
    "upnp_enabled",
    "upnp_name",
    "capture_enabled",
    "autostart",
    "update_check",
];

const UI_SHAPER_CHOICES: &[&str] = &[
    "auto",
    "bypass",
    "tpdf",
    "ns-gentle-2",
    "ns-sharp-5",
    "ns-smooth-15",
    "ns-wide-9",
];

fn field_config_key(field: &str) -> Option<&'static str> {
    match field {
        "music_dir" => Some("player.music_dir"),
        "device" => Some("player.device"),
        "output" => Some("player.output"),
        "ultimate" => Some("ultimate.enabled"),
        "max_rate" => Some("player.max_rate"),
        "filter" => Some("player.filter"),
        "shaper" => Some("quantizer.shaper"),
        "dac_bits" => Some("quantizer.dac_bits"),
        "opt" => Some("player.opt"),
        "upnp_enabled" => Some("upnp.enabled"),
        "upnp_name" => Some("upnp.friendly_name"),
        "capture_enabled" => Some("capture.enabled"),
        "update_check" => Some("updates.check"),
        "autostart" => None,
        _ => None,
    }
}

fn field_apply_kind(field: &str) -> &'static str {
    match field_config_key(field) {
        Some(key) => crate::cli_spec::config_key_apply_kind(key),
        None => "instant",
    }
}

fn filter_friendly_label(name: &str) -> &'static str {
    match name {
        "auto" => "Automatic (recommended)",
        "null" => "Bypass (no upsampling)",
        "simple-test" => "Simple test filter",
        "gauss-long-lp" => "Gaussian long, linear phase",
        "gauss-hires-lp" => "Gaussian hi-res, linear phase",
        "gauss-hires-mp" => "Gaussian hi-res, minimum phase",
        "gauss-hires-ip" => "Gaussian hi-res, intermediate phase",
        "gauss-apod-4m" => "Gaussian apodizing (4M taps)",
        "sinc-steep-4m" => "Sinc steep (4M taps)",
        "ext-sharp-lp" => "Extended sharp, linear phase",
        "minphase-long" => "Minimum phase, long",
        "intermediate-long" => "Intermediate phase, long",
        "short-lp" => "Short, linear phase",
        "short-mp" => "Short, minimum phase",
        _ => "Custom filter",
    }
}

/// Flags explicitly supplied on the command line of the running process.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CliLockedFields {
    pub music_dir: bool,
    pub device: bool,
    pub output: bool,
    pub ultimate: bool,
    pub max_rate: bool,
    pub filter: bool,
    pub shaper: bool,
    pub dac_bits: bool,
    pub opt: bool,
    pub upnp_enabled: bool,
    pub upnp_name: bool,
    pub capture_enabled: bool,
}

impl CliLockedFields {
    pub fn is_locked(&self, field: &str) -> bool {
        match field {
            "music_dir" => self.music_dir,
            "device" => self.device,
            "output" => self.output,
            "ultimate" => self.ultimate,
            "max_rate" => self.max_rate,
            "filter" => self.filter,
            "shaper" => self.shaper,
            "dac_bits" => self.dac_bits,
            "opt" => self.opt,
            "upnp_enabled" => self.upnp_enabled,
            "upnp_name" => self.upnp_name,
            "capture_enabled" => self.capture_enabled,
            _ => false,
        }
    }
}

/// Effective CLI values reported for any field marked locked by [`CliLockedFields`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CliEffectiveSnapshot {
    pub music_dir: Option<String>,
    pub device: Option<String>,
    pub output: Option<String>,
    pub ultimate: Option<bool>,
    pub max_rate: Option<u32>,
    pub filter: Option<String>,
    pub shaper: Option<String>,
    pub dac_bits: Option<u8>,
    pub opt: Option<String>,
    pub upnp_enabled: Option<bool>,
    pub upnp_name: Option<String>,
    pub capture_enabled: Option<bool>,
}

/// Hooks connecting [`EngineControlBackend`] to the live in-process engine supervisor.
pub trait EngineSupervisorHooks: Send + Sync {
    /// Request an in-process engine restart. Returns the effective timing (`Now` when idle/paused).
    fn request_engine_restart(&self, when: RestartWhen) -> RestartWhen;
    /// Restart only the UPnP MediaRenderer using `cfg` without interrupting local playback.
    fn restart_network_services(&self, cfg: &PlayerConfig) -> Result<(), String>;
}

/// Backend implementing `/api/v1/settings` and `/api/v1/engine/restart`.
pub struct EngineControlBackend {
    config_path: Option<PathBuf>,
    locked: CliLockedFields,
    cli_effective: CliEffectiveSnapshot,
    supervisor: Arc<dyn EngineSupervisorHooks>,
    write_lock: Mutex<()>,
    #[cfg(test)]
    test_autostart: Mutex<bool>,
    #[cfg(test)]
    test_use_fake_autostart: bool,
    #[cfg(test)]
    test_devices: Option<Vec<String>>,
}

impl EngineControlBackend {
    pub fn new(
        config_path: Option<PathBuf>,
        locked: CliLockedFields,
        cli_effective: CliEffectiveSnapshot,
        supervisor: Arc<dyn EngineSupervisorHooks>,
    ) -> Self {
        Self {
            config_path,
            locked,
            cli_effective,
            supervisor,
            write_lock: Mutex::new(()),
            #[cfg(test)]
            test_autostart: Mutex::new(false),
            #[cfg(test)]
            test_use_fake_autostart: false,
            #[cfg(test)]
            test_devices: None,
        }
    }

    #[cfg(test)]
    fn with_test_hooks(
        config_path: PathBuf,
        locked: CliLockedFields,
        cli_effective: CliEffectiveSnapshot,
        supervisor: Arc<dyn EngineSupervisorHooks>,
        devices: Vec<String>,
    ) -> Self {
        Self {
            config_path: Some(config_path),
            locked,
            cli_effective,
            supervisor,
            write_lock: Mutex::new(()),
            test_autostart: Mutex::new(false),
            test_use_fake_autostart: true,
            test_devices: Some(devices),
        }
    }

    fn read_autostart(&self) -> bool {
        #[cfg(test)]
        if self.test_use_fake_autostart {
            return *self
                .test_autostart
                .lock()
                .unwrap_or_else(|e| e.into_inner());
        }
        crate::tray::is_autostart_enabled()
    }

    fn write_autostart(&self, enabled: bool) -> Result<(), BackendError> {
        #[cfg(test)]
        if self.test_use_fake_autostart {
            *self
                .test_autostart
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = enabled;
            return Ok(());
        }
        crate::tray::set_autostart_enabled(enabled).map_err(|e| BackendError::internal(e.message))
    }

    fn list_device_names(&self, transport: OutputTransport) -> Vec<String> {
        #[cfg(test)]
        if let Some(ref devs) = self.test_devices {
            return devs.clone();
        }
        match transport {
            OutputTransport::WdmKs => enumerate_wdm_ks_render_devices()
                .map(|list| list.into_iter().map(|d| d.friendly_name).collect())
                .unwrap_or_default(),
            OutputTransport::WasapiExclusive | OutputTransport::WasapiPush => {
                enumerate_wasapi_render_devices()
                    .map(|list| list.into_iter().map(|d| d.friendly_name).collect())
                    .unwrap_or_default()
            }
        }
    }

    fn resolved_config_path(&self) -> Result<PathBuf, BackendError> {
        resolve_writable_config_path(self.config_path.as_deref()).map_err(BackendError::internal)
    }

    fn load_config_and_revision(&self) -> Result<(PathBuf, PlayerConfig, String), BackendError> {
        let cfg_path = self.resolved_config_path()?;
        let (bytes, cfg) = if cfg_path.is_file() {
            let raw = fs::read(&cfg_path).map_err(|e| {
                BackendError::internal(format!("failed reading '{}': {e}", cfg_path.display()))
            })?;
            let text = String::from_utf8(raw.clone()).map_err(|e| {
                BackendError::internal(format!(
                    "config file '{}' is not valid UTF-8: {e}",
                    cfg_path.display()
                ))
            })?;
            let parsed = PlayerConfig::from_toml_str(&text).map_err(BackendError::internal)?;
            (raw, parsed)
        } else if self.config_path.is_some() {
            (Vec::new(), PlayerConfig::default())
        } else {
            let loaded = PlayerConfig::discover_and_load(None).map_err(BackendError::internal)?;
            let raw = match loaded.source_path {
                Some(ref src) if src.is_file() => fs::read(src).unwrap_or_default(),
                _ => Vec::new(),
            };
            (raw, loaded.config)
        };
        Ok((cfg_path, cfg, config_revision(&bytes)))
    }

    fn build_choices_json() -> JsonValue {
        let mut filter_choices = Vec::with_capacity(KNOWN_FILTER_NAMES.len() + 1);
        filter_choices.push(JsonValue::obj(vec![
            ("value", JsonValue::from("auto")),
            ("label", JsonValue::from(filter_friendly_label("auto"))),
        ]));
        for &name in KNOWN_FILTER_NAMES {
            filter_choices.push(JsonValue::obj(vec![
                ("value", JsonValue::from(name)),
                ("label", JsonValue::from(filter_friendly_label(name))),
            ]));
        }

        let output_choices = vec![
            JsonValue::obj(vec![
                ("value", JsonValue::from("wasapi")),
                ("label", JsonValue::from("WASAPI Exclusive (recommended)")),
            ]),
            JsonValue::obj(vec![
                ("value", JsonValue::from("wasapi-push")),
                ("label", JsonValue::from("WASAPI Exclusive (Push)")),
            ]),
            JsonValue::obj(vec![
                ("value", JsonValue::from("wdm-ks")),
                ("label", JsonValue::from("WDM-KS WaveRT (advanced)")),
            ]),
        ];

        JsonValue::obj(vec![
            (
                "max_rate",
                JsonValue::Array(vec![
                    JsonValue::Null,
                    JsonValue::from(384_000u32),
                    JsonValue::from(352_800u32),
                    JsonValue::from(192_000u32),
                    JsonValue::from(176_400u32),
                    JsonValue::from(96_000u32),
                    JsonValue::from(88_200u32),
                    JsonValue::from(48_000u32),
                    JsonValue::from(44_100u32),
                ]),
            ),
            ("filter", JsonValue::Array(filter_choices)),
            (
                "shaper",
                JsonValue::Array(
                    UI_SHAPER_CHOICES
                        .iter()
                        .copied()
                        .map(JsonValue::from)
                        .collect(),
                ),
            ),
            (
                "dac_bits",
                JsonValue::Array(vec![
                    JsonValue::from(24u32),
                    JsonValue::from(20u32),
                    JsonValue::from(18u32),
                    JsonValue::from(16u32),
                ]),
            ),
            (
                "opt",
                JsonValue::Array(vec![
                    JsonValue::Null,
                    JsonValue::from("normal"),
                    JsonValue::from("high"),
                    JsonValue::from("extreme"),
                ]),
            ),
            ("output", JsonValue::Array(output_choices)),
        ])
    }

    fn build_values_json(&self, cfg: &PlayerConfig) -> JsonValue {
        let music_dir = if self.locked.music_dir {
            self.cli_effective.music_dir.clone()
        } else {
            cfg.player
                .music_dir
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned())
                .or_else(|| default_user_music_dir().map(|p| p.to_string_lossy().into_owned()))
        };
        let device = if self.locked.device {
            self.cli_effective.device.clone()
        } else {
            cfg.player.device.clone()
        };
        let output = if self.locked.output {
            self.cli_effective
                .output
                .clone()
                .unwrap_or_else(|| OutputTransport::default().as_str().to_string())
        } else {
            cfg.player
                .output
                .clone()
                .unwrap_or_else(|| OutputTransport::default().as_str().to_string())
        };
        let ultimate = if self.locked.ultimate {
            self.cli_effective.ultimate.unwrap_or(cfg.ultimate.enabled)
        } else {
            cfg.ultimate.enabled
        };
        let max_rate = if self.locked.max_rate {
            self.cli_effective.max_rate
        } else {
            cfg.player.max_rate
        };
        let filter = if self.locked.filter {
            self.cli_effective
                .filter
                .clone()
                .unwrap_or_else(|| "auto".to_string())
        } else {
            cfg.player
                .filter
                .clone()
                .unwrap_or_else(|| "auto".to_string())
        };
        let shaper = if self.locked.shaper {
            self.cli_effective
                .shaper
                .clone()
                .unwrap_or_else(|| "auto".to_string())
        } else {
            cfg.quantizer
                .shaper
                .clone()
                .unwrap_or_else(|| "auto".to_string())
        };
        let dac_bits = if self.locked.dac_bits {
            self.cli_effective
                .dac_bits
                .unwrap_or(cfg.quantizer.dac_bits)
        } else {
            cfg.quantizer.dac_bits
        };
        let opt = if self.locked.opt {
            self.cli_effective.opt.clone()
        } else {
            cfg.player.opt.clone()
        };
        let upnp_enabled = if self.locked.upnp_enabled {
            self.cli_effective.upnp_enabled.unwrap_or(cfg.upnp.enabled)
        } else {
            cfg.upnp.enabled
        };
        let upnp_name = if self.locked.upnp_name {
            self.cli_effective
                .upnp_name
                .clone()
                .unwrap_or_else(|| cfg.upnp.friendly_name.clone())
        } else {
            cfg.upnp.friendly_name.clone()
        };
        let capture_enabled = if self.locked.capture_enabled {
            self.cli_effective
                .capture_enabled
                .unwrap_or(cfg.capture.enabled)
        } else {
            cfg.capture.enabled
        };

        JsonValue::obj(vec![
            ("music_dir", JsonValue::opt_str(music_dir.as_deref())),
            ("device", JsonValue::opt_str(device.as_deref())),
            ("output", JsonValue::from(output)),
            ("ultimate", JsonValue::from(ultimate)),
            (
                "max_rate",
                max_rate.map_or(JsonValue::Null, JsonValue::from),
            ),
            ("filter", JsonValue::from(filter)),
            ("shaper", JsonValue::from(shaper)),
            ("dac_bits", JsonValue::from(u32::from(dac_bits))),
            ("opt", JsonValue::opt_str(opt.as_deref())),
            ("upnp_enabled", JsonValue::from(upnp_enabled)),
            ("upnp_name", JsonValue::from(upnp_name)),
            ("capture_enabled", JsonValue::from(capture_enabled)),
            ("autostart", JsonValue::from(self.read_autostart())),
            ("update_check", JsonValue::from(cfg.updates.check)),
        ])
    }

    fn build_fields_meta(&self) -> JsonValue {
        let entries = SETTINGS_FIELDS
            .iter()
            .map(|&field| {
                let locked_by = if self.locked.is_locked(field) {
                    JsonValue::from("command_line")
                } else {
                    JsonValue::Null
                };
                (
                    field,
                    JsonValue::obj(vec![
                        ("apply", JsonValue::from(field_apply_kind(field))),
                        ("locked_by", locked_by),
                    ]),
                )
            })
            .collect();
        JsonValue::obj(entries)
    }
}

enum ValidatedValue {
    MusicDir(String),
    Device(Option<String>),
    Output(OutputTransport),
    Bool(bool),
    MaxRate(Option<u32>),
    Filter(String),
    Shaper(String),
    DacBits(u8),
    Opt(Option<String>),
    UpnpName(String),
}

struct MusicDirCheck {
    flac_count: usize,
    capped: bool,
}

fn check_and_count_music_dir(dir: &Path) -> Result<Result<MusicDirCheck, String>, ()> {
    let owned = dir.to_path_buf();
    let key = fs_volume_key(&owned);
    run_fs_op_bounded_for_key(&key, MUSIC_DIR_CHECK_TIMEOUT, move || {
        if !owned.exists() {
            return Err("This folder doesn't exist.".to_string());
        }
        if !owned.is_dir() {
            return Err("This path is not a folder.".to_string());
        }
        if fs::read_dir(&owned).is_err() {
            return Err("Windows didn't allow the player to open this folder.".to_string());
        }
        let deadline = Instant::now() + MUSIC_DIR_WALK_BUDGET;
        let mut count = 0usize;
        let mut capped = false;
        let mut visited_links: HashSet<PathBuf> = HashSet::new();
        let mut stack: Vec<(PathBuf, usize)> = vec![(owned, 0)];
        while let Some((cur, depth)) = stack.pop() {
            if Instant::now() >= deadline {
                capped = true;
                break;
            }
            let Ok(rd) = fs::read_dir(&cur) else {
                continue;
            };
            for entry in rd.flatten() {
                if Instant::now() >= deadline {
                    capped = true;
                    break;
                }
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                if name_str.starts_with('.')
                    || name_str.eq_ignore_ascii_case("$RECYCLE.BIN")
                    || name_str.eq_ignore_ascii_case("System Volume Information")
                {
                    continue;
                }
                let path = entry.path();
                let Ok(meta) = fs::symlink_metadata(&path) else {
                    continue;
                };
                if is_symlink_or_mount_point(&meta) {
                    if depth < MAX_WALK_DEPTH
                        && let Ok(real) = fs::canonicalize(&path)
                        && real.is_dir()
                        && visited_links.insert(real.clone())
                    {
                        stack.push((real, depth + 1));
                    }
                    continue;
                }
                if meta.is_dir() {
                    if depth < MAX_WALK_DEPTH {
                        stack.push((path, depth + 1));
                    }
                } else if meta.is_file()
                    && path
                        .extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("flac"))
                {
                    count += 1;
                    if count >= FLAC_COUNT_CAP {
                        capped = true;
                        break;
                    }
                }
            }
            if capped {
                break;
            }
        }
        Ok(MusicDirCheck {
            flac_count: count,
            capped,
        })
    })
}

fn device_matches_any(requested: &str, available: &[String]) -> bool {
    let needle = requested.to_ascii_lowercase();
    available.iter().any(|name| {
        let lower = name.to_ascii_lowercase();
        lower == needle || lower.contains(&needle)
    })
}

fn parse_apply_when(body: &JsonValue) -> Result<RestartWhen, BackendError> {
    let Some(raw) = body.get("apply") else {
        return Ok(RestartWhen::Now);
    };
    let Some(s) = raw.as_str() else {
        if matches!(raw, JsonValue::Null) {
            return Ok(RestartWhen::Now);
        }
        return Err(BackendError::bad_request(
            "invalid 'apply' field: expected 'now' or 'after_track'",
        ));
    };
    match s.trim().to_ascii_lowercase().as_str() {
        "" | "now" => Ok(RestartWhen::Now),
        "after_track" | "after-track" => Ok(RestartWhen::AfterTrack),
        _ => Err(BackendError::bad_request(format!(
            "invalid 'apply' value '{s}'; expected 'now' or 'after_track'"
        ))),
    }
}

impl ControlBackend for EngineControlBackend {
    fn settings_get(&self) -> Result<JsonValue, BackendError> {
        let (cfg_path, cfg, revision) = self.load_config_and_revision()?;
        Ok(JsonValue::obj(vec![
            ("schema", JsonValue::from("ap.settings/2")),
            ("revision", JsonValue::from(revision)),
            (
                "config_file",
                JsonValue::from(cfg_path.to_string_lossy().into_owned()),
            ),
            (
                "install_kind",
                JsonValue::from(crate::diag::detect_install_kind()),
            ),
            ("values", self.build_values_json(&cfg)),
            ("choices", Self::build_choices_json()),
            ("fields", self.build_fields_meta()),
        ]))
    }

    fn settings_apply(&self, body: &JsonValue) -> Result<JsonValue, BackendError> {
        let _guard = self.write_lock.lock().unwrap_or_else(|e| e.into_inner());
        let Some(values_obj) = body.get("values").and_then(JsonValue::as_object) else {
            return Err(BackendError::bad_request(
                "missing or invalid 'values' object",
            ));
        };
        let apply_when = parse_apply_when(body)?;
        let dry_run = match body.get("dry_run") {
            None | Some(JsonValue::Null) => false,
            Some(JsonValue::Bool(b)) => *b,
            Some(_) => {
                return Err(BackendError::bad_request(
                    "invalid 'dry_run' field: expected boolean",
                ));
            }
        };
        let base_revision = match body.get("base_revision") {
            None | Some(JsonValue::Null) => None,
            Some(JsonValue::Str(s)) if !s.trim().is_empty() => Some(s.trim()),
            Some(JsonValue::Str(_)) => None,
            Some(_) => {
                return Err(BackendError::bad_request(
                    "invalid 'base_revision' field: expected string",
                ));
            }
        };

        let (cfg_path, cfg, current_revision) = self.load_config_and_revision()?;
        if let Some(expected) = base_revision
            && expected != current_revision
        {
            return Err(BackendError::conflict(
                "Settings were changed elsewhere (CLI or another tab). Reload to see them.",
            ));
        }

        let mut fields_err: Vec<(String, String)> = Vec::new();
        let mut parsed: Vec<(String, ValidatedValue)> = Vec::new();
        let mut requested_output: Option<OutputTransport> = None;

        for (key, val) in values_obj {
            match key.as_str() {
                "music_dir" => match val.as_str() {
                    Some(raw) => {
                        let trimmed = raw.trim();
                        if let Err(msg) = validate_music_dir_syntax_str(trimmed) {
                            fields_err.push((key.clone(), msg));
                        } else {
                            let mut probe = cfg.clone();
                            probe.player.music_dir = Some(PathBuf::from(trimmed));
                            if let Err(msg) = probe.validate_writable_db_paths() {
                                fields_err.push((key.clone(), msg));
                            } else {
                                parsed.push((
                                    key.clone(),
                                    ValidatedValue::MusicDir(trimmed.to_string()),
                                ));
                            }
                        }
                    }
                    None => fields_err.push((
                        key.clone(),
                        "Choose the folder that holds your music.".to_string(),
                    )),
                },
                "device" => match val {
                    JsonValue::Null => parsed.push((key.clone(), ValidatedValue::Device(None))),
                    JsonValue::Str(s) => {
                        let trimmed = s.trim();
                        if trimmed.is_empty() {
                            parsed.push((key.clone(), ValidatedValue::Device(None)));
                        } else if trimmed.chars().count() > 256 {
                            fields_err.push((key.clone(), "Device name is too long.".to_string()));
                        } else if trimmed.chars().any(char::is_control) {
                            fields_err.push((
                                key.clone(),
                                "Device name can't contain control characters.".to_string(),
                            ));
                        } else {
                            parsed.push((
                                key.clone(),
                                ValidatedValue::Device(Some(trimmed.to_string())),
                            ));
                        }
                    }
                    _ => fields_err.push((
                        key.clone(),
                        "Expected a device name or null for Automatic.".to_string(),
                    )),
                },
                "output" => match val.as_str() {
                    Some(s) => match OutputTransport::parse(s) {
                        Ok(t) => {
                            requested_output = Some(t);
                            parsed.push((key.clone(), ValidatedValue::Output(t)));
                        }
                        Err(e) => fields_err.push((key.clone(), e)),
                    },
                    None => fields_err.push((
                        key.clone(),
                        "Expected 'wasapi', 'wasapi-push', or 'wdm-ks'.".to_string(),
                    )),
                },
                "ultimate" | "upnp_enabled" | "capture_enabled" | "autostart" | "update_check" => {
                    match val.as_bool() {
                        Some(b) => parsed.push((key.clone(), ValidatedValue::Bool(b))),
                        None => {
                            fields_err.push((key.clone(), "Expected true or false.".to_string()))
                        }
                    }
                }
                "max_rate" => match val {
                    JsonValue::Null => parsed.push((key.clone(), ValidatedValue::MaxRate(None))),
                    JsonValue::Int(n) => {
                        if let Ok(rate) = u32::try_from(*n)
                            && is_valid_max_rate(rate)
                        {
                            parsed.push((key.clone(), ValidatedValue::MaxRate(Some(rate))));
                        } else {
                            fields_err.push((
                                key.clone(),
                                "Choose a supported sample rate or Automatic.".to_string(),
                            ));
                        }
                    }
                    _ => fields_err.push((
                        key.clone(),
                        "Choose a supported sample rate or Automatic.".to_string(),
                    )),
                },
                "filter" => match val.as_str() {
                    Some(s) => {
                        let lower = s.trim().to_ascii_lowercase();
                        if lower.is_empty() || lower == "auto" {
                            parsed.push((key.clone(), ValidatedValue::Filter("auto".to_string())));
                        } else if is_known_filter_name(&lower) {
                            parsed.push((key.clone(), ValidatedValue::Filter(lower)));
                        } else {
                            fields_err.push((
                                key.clone(),
                                "Choose a supported upsampling filter.".to_string(),
                            ));
                        }
                    }
                    None => fields_err.push((
                        key.clone(),
                        "Choose a supported upsampling filter.".to_string(),
                    )),
                },
                "shaper" => match val.as_str() {
                    Some(s) if is_valid_shaper_name(s) => parsed.push((
                        key.clone(),
                        ValidatedValue::Shaper(s.trim().to_ascii_lowercase()),
                    )),
                    _ => fields_err
                        .push((key.clone(), "Choose a supported noise shaper.".to_string())),
                },
                "dac_bits" => match val.as_i64() {
                    Some(n) => {
                        if let Ok(bits) = u8::try_from(n)
                            && is_valid_dac_bits(bits)
                        {
                            parsed.push((key.clone(), ValidatedValue::DacBits(bits)));
                        } else {
                            fields_err
                                .push((key.clone(), "Choose 16, 18, 20, or 24 bits.".to_string()));
                        }
                    }
                    None => {
                        fields_err.push((key.clone(), "Choose 16, 18, 20, or 24 bits.".to_string()))
                    }
                },
                "opt" => match val {
                    JsonValue::Null => parsed.push((key.clone(), ValidatedValue::Opt(None))),
                    JsonValue::Str(s) => {
                        let lower = s.trim().to_ascii_lowercase();
                        if lower.is_empty() {
                            parsed.push((key.clone(), ValidatedValue::Opt(None)));
                        } else if ALLOWED_OPT_LEVELS.contains(&lower.as_str()) {
                            parsed.push((key.clone(), ValidatedValue::Opt(Some(lower))));
                        } else {
                            fields_err.push((
                                key.clone(),
                                "Choose Automatic, normal, high, or extreme.".to_string(),
                            ));
                        }
                    }
                    _ => fields_err.push((
                        key.clone(),
                        "Choose Automatic, normal, high, or extreme.".to_string(),
                    )),
                },
                "upnp_name" => match val.as_str() {
                    Some(s) => {
                        let trimmed = s.trim();
                        if trimmed.is_empty() {
                            fields_err.push((
                                key.clone(),
                                "Give the player a name, for example “Living room”.".to_string(),
                            ));
                        } else if trimmed.chars().count() > 64 {
                            fields_err
                                .push((key.clone(), "Use at most 64 characters.".to_string()));
                        } else if trimmed.chars().any(char::is_control) {
                            fields_err.push((
                                key.clone(),
                                "The name can't contain control characters.".to_string(),
                            ));
                        } else {
                            parsed
                                .push((key.clone(), ValidatedValue::UpnpName(trimmed.to_string())));
                        }
                    }
                    None => fields_err.push((
                        key.clone(),
                        "Give the player a name, for example “Living room”.".to_string(),
                    )),
                },
                _ => {
                    fields_err.push((key.clone(), "Unknown setting.".to_string()));
                }
            }
        }

        let mut checks_entries: Vec<(String, JsonValue)> = Vec::new();
        let mut warnings_entries: Vec<(String, JsonValue)> = Vec::new();
        let mut timed_out = false;

        let effective_transport = requested_output.unwrap_or_else(|| {
            cfg.player
                .output
                .as_deref()
                .and_then(|s| OutputTransport::parse(s).ok())
                .unwrap_or_default()
        });

        for (key, val) in &parsed {
            match (key.as_str(), val) {
                ("music_dir", ValidatedValue::MusicDir(dir_str)) => {
                    match check_and_count_music_dir(Path::new(dir_str)) {
                        Ok(Ok(info)) => {
                            let mut obj = vec![
                                ("flac_count", JsonValue::from(info.flac_count)),
                                ("flac_count_cap", JsonValue::from(FLAC_COUNT_CAP)),
                                ("flac_count_capped", JsonValue::from(info.capped)),
                            ];
                            if info.flac_count == 0 {
                                obj.push((
                                    "warning",
                                    JsonValue::from(
                                        "This folder doesn't contain any FLAC files yet.",
                                    ),
                                ));
                                warnings_entries.push((
                                    "music_dir".to_string(),
                                    JsonValue::from("no_flac_files"),
                                ));
                            }
                            checks_entries.push(("music_dir".to_string(), JsonValue::obj(obj)));
                        }
                        Ok(Err(msg)) => fields_err.push(("music_dir".to_string(), msg)),
                        Err(()) => timed_out = true,
                    }
                }
                ("device", ValidatedValue::Device(Some(dev_name))) => {
                    let available = self.list_device_names(effective_transport);
                    if !device_matches_any(dev_name, &available) {
                        warnings_entries
                            .push(("device".to_string(), JsonValue::from("device_absent")));
                    }
                }
                _ => {}
            }
        }

        if !fields_err.is_empty() {
            return Err(BackendError::invalid_settings(
                "Some settings need fixing.",
                fields_err,
            ));
        }
        if timed_out {
            return Err(BackendError::busy(
                "Storage timed out while checking the music folder.",
            ));
        }

        if dry_run {
            return Ok(JsonValue::obj(vec![
                ("schema", JsonValue::from("ap.settings_result/1")),
                ("ok", JsonValue::from(true)),
                ("dry_run", JsonValue::from(true)),
                ("checks", JsonValue::Object(checks_entries)),
                ("warnings", JsonValue::Object(warnings_entries)),
            ]));
        }

        let mut toml_updates: Vec<(&'static str, Option<String>)> = Vec::new();
        let mut saved: Vec<String> = Vec::new();
        let mut hot_applied: Vec<String> = Vec::new();
        let mut autostart_update: Option<bool> = None;
        let mut needs_restart = false;
        let mut needs_network = false;

        for (key, val) in &parsed {
            saved.push(key.clone());
            if !self.locked.is_locked(key) {
                match field_apply_kind(key) {
                    "restart" => needs_restart = true,
                    "network" => needs_network = true,
                    _ => {}
                }
            }
            if key == "autostart"
                && let ValidatedValue::Bool(b) = val
            {
                autostart_update = Some(*b);
                continue;
            }
            if key == "update_check" {
                hot_applied.push(key.clone());
            }
            let Some(cfg_key) = field_config_key(key) else {
                continue;
            };
            let encoded = match val {
                ValidatedValue::MusicDir(s)
                | ValidatedValue::Filter(s)
                | ValidatedValue::Shaper(s)
                | ValidatedValue::UpnpName(s) => Some(s.clone()),
                ValidatedValue::Device(opt) | ValidatedValue::Opt(opt) => opt.clone(),
                ValidatedValue::Output(t) => Some(t.as_str().to_string()),
                ValidatedValue::Bool(b) => Some(b.to_string()),
                ValidatedValue::MaxRate(opt) => opt.map(|r| r.to_string()),
                ValidatedValue::DacBits(b) => Some(b.to_string()),
            };
            toml_updates.push((cfg_key, encoded));
        }

        let new_revision = if !toml_updates.is_empty() {
            let borrowed: Vec<(&str, Option<&str>)> = toml_updates
                .iter()
                .map(|(k, v)| (*k, v.as_deref()))
                .collect();
            write_config_keys(&cfg_path, &borrowed).map_err(BackendError::internal)?
        } else {
            current_revision
        };

        if let Some(enabled) = autostart_update {
            self.write_autostart(enabled)?;
            hot_applied.push("autostart".to_string());
        }

        let restart_label = if needs_restart {
            self.supervisor.request_engine_restart(apply_when).as_str()
        } else if needs_network {
            let (_, reloaded_cfg, _) = self.load_config_and_revision()?;
            self.supervisor
                .restart_network_services(&reloaded_cfg)
                .map_err(BackendError::internal)?;
            "network"
        } else {
            "none"
        };

        Ok(JsonValue::obj(vec![
            ("schema", JsonValue::from("ap.settings_result/1")),
            ("ok", JsonValue::from(true)),
            (
                "saved",
                JsonValue::Array(saved.into_iter().map(JsonValue::from).collect()),
            ),
            (
                "hot_applied",
                JsonValue::Array(hot_applied.into_iter().map(JsonValue::from).collect()),
            ),
            ("restart", JsonValue::from(restart_label)),
            ("revision", JsonValue::from(new_revision)),
            ("checks", JsonValue::Object(checks_entries)),
            ("warnings", JsonValue::Object(warnings_entries)),
        ]))
    }

    fn restart_engine(&self, when: RestartWhen) -> Result<JsonValue, BackendError> {
        let effective = self.supervisor.request_engine_restart(when);
        Ok(JsonValue::obj(vec![
            ("schema", JsonValue::from("ap.action/1")),
            ("ok", JsonValue::from(true)),
            ("action", JsonValue::from("restart")),
            ("when", JsonValue::from(effective.as_str())),
        ]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct MockSupervisor {
        restarts: Mutex<Vec<RestartWhen>>,
        network_restarts: Mutex<usize>,
        force_now: bool,
    }

    impl MockSupervisor {
        fn new(force_now: bool) -> Arc<Self> {
            Arc::new(Self {
                restarts: Mutex::new(Vec::new()),
                network_restarts: Mutex::new(0),
                force_now,
            })
        }
    }

    impl EngineSupervisorHooks for MockSupervisor {
        fn request_engine_restart(&self, when: RestartWhen) -> RestartWhen {
            let eff = if self.force_now {
                RestartWhen::Now
            } else {
                when
            };
            self.restarts.lock().unwrap().push(eff);
            eff
        }

        fn restart_network_services(&self, _cfg: &PlayerConfig) -> Result<(), String> {
            *self.network_restarts.lock().unwrap() += 1;
            Ok(())
        }
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let d = std::env::temp_dir().join(format!(
            "ap_ctrl_backend_{tag}_{}_{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn settings_get_dry_run_apply_conflict_validation_and_locks() {
        let root = temp_dir("roundtrip");
        let music = root.join("Music");
        let empty = root.join("Empty");
        fs::create_dir_all(&music).unwrap();
        fs::create_dir_all(&empty).unwrap();
        fs::write(music.join("01.flac"), b"").unwrap();
        fs::write(music.join("02.flac"), b"").unwrap();

        let cfg_path = root.join("config.toml");
        fs::write(
            &cfg_path,
            "# keep comment\n[player]\ndevice = 'Old DAC'\n[upnp]\nfriendly_name = 'Studio'\n",
        )
        .unwrap();

        let sup = MockSupervisor::new(false);
        let backend = EngineControlBackend::with_test_hooks(
            cfg_path.clone(),
            CliLockedFields {
                ultimate: true,
                ..Default::default()
            },
            CliEffectiveSnapshot {
                ultimate: Some(true),
                ..Default::default()
            },
            Arc::clone(&sup) as Arc<dyn EngineSupervisorHooks>,
            vec!["Gungnir 2 Unison 384".to_string()],
        );

        let initial = backend.settings_get().unwrap();
        assert_eq!(
            initial.get("schema").and_then(JsonValue::as_str),
            Some("ap.settings/2")
        );
        let rev0 = initial
            .get("revision")
            .and_then(JsonValue::as_str)
            .unwrap()
            .to_string();
        assert_eq!(
            initial
                .get("values")
                .and_then(|v| v.get("ultimate"))
                .and_then(JsonValue::as_bool),
            Some(true)
        );
        assert_eq!(
            initial
                .get("fields")
                .and_then(|f| f.get("ultimate"))
                .and_then(|u| u.get("locked_by"))
                .and_then(JsonValue::as_str),
            Some("command_line")
        );
        assert_eq!(
            initial
                .get("fields")
                .and_then(|f| f.get("upnp_name"))
                .and_then(|u| u.get("apply"))
                .and_then(JsonValue::as_str),
            Some("network")
        );
        assert_eq!(
            initial
                .get("values")
                .and_then(|v| v.get("update_check"))
                .and_then(JsonValue::as_bool),
            Some(true)
        );

        // Dry run on populated folder returns flac_count, cap, and capped flag.
        let dry_ok = backend
            .settings_apply(&JsonValue::obj(vec![
                (
                    "values",
                    JsonValue::obj(vec![(
                        "music_dir",
                        JsonValue::from(music.to_string_lossy().into_owned()),
                    )]),
                ),
                ("dry_run", JsonValue::from(true)),
                ("base_revision", JsonValue::from(rev0.as_str())),
            ]))
            .unwrap();
        assert_eq!(
            dry_ok.get("dry_run").and_then(JsonValue::as_bool),
            Some(true)
        );
        let md_check = dry_ok
            .get("checks")
            .and_then(|c| c.get("music_dir"))
            .unwrap();
        assert_eq!(
            md_check.get("flac_count").and_then(JsonValue::as_u64),
            Some(2)
        );
        assert_eq!(
            md_check.get("flac_count_cap").and_then(JsonValue::as_u64),
            Some(FLAC_COUNT_CAP as u64)
        );
        assert_eq!(
            md_check
                .get("flac_count_capped")
                .and_then(JsonValue::as_bool),
            Some(false)
        );

        // Empty folder succeeds with warning (not error).
        let dry_empty = backend
            .settings_apply(&JsonValue::obj(vec![
                (
                    "values",
                    JsonValue::obj(vec![(
                        "music_dir",
                        JsonValue::from(empty.to_string_lossy().into_owned()),
                    )]),
                ),
                ("dry_run", JsonValue::from(true)),
            ]))
            .unwrap();
        assert_eq!(
            dry_empty
                .get("warnings")
                .and_then(|w| w.get("music_dir"))
                .and_then(JsonValue::as_str),
            Some("no_flac_files")
        );

        // Validation rejects unknown key, 65-char upnp_name, and control char in upnp_name.
        let long_name = "a".repeat(65);
        let bad = backend
            .settings_apply(&JsonValue::obj(vec![(
                "values",
                JsonValue::obj(vec![
                    ("bogus", JsonValue::from(1i64)),
                    ("upnp_name", JsonValue::from(long_name.as_str())),
                    ("music_dir", JsonValue::from("relative/path")),
                ]),
            )]))
            .unwrap_err();
        assert_eq!(bad.code, "invalid_settings");
        assert!(bad.fields.iter().any(|(k, _)| k == "bogus"));
        assert!(bad.fields.iter().any(|(k, _)| k == "upnp_name"));
        assert!(bad.fields.iter().any(|(k, _)| k == "music_dir"));

        let ctrl_err = backend
            .settings_apply(&JsonValue::obj(vec![(
                "values",
                JsonValue::obj(vec![("upnp_name", JsonValue::from("Bad\x07Name"))]),
            )]))
            .unwrap_err();
        assert_eq!(ctrl_err.code, "invalid_settings");
        assert!(ctrl_err.fields.iter().any(|(k, _)| k == "upnp_name"));

        // Instant apply (autostart + update_check) does NOT trigger engine or network restart.
        let inst = backend
            .settings_apply(&JsonValue::obj(vec![
                (
                    "values",
                    JsonValue::obj(vec![
                        ("autostart", JsonValue::from(true)),
                        ("update_check", JsonValue::from(false)),
                    ]),
                ),
                ("base_revision", JsonValue::from(rev0.as_str())),
            ]))
            .unwrap();
        assert_eq!(
            inst.get("restart").and_then(JsonValue::as_str),
            Some("none")
        );
        assert!(sup.restarts.lock().unwrap().is_empty());
        assert_eq!(*sup.network_restarts.lock().unwrap(), 0);
        let rev1 = inst
            .get("revision")
            .and_then(JsonValue::as_str)
            .unwrap()
            .to_string();
        assert_ne!(rev1, rev0);

        // Stale base_revision returns 409 conflict.
        let conflict = backend
            .settings_apply(&JsonValue::obj(vec![
                (
                    "values",
                    JsonValue::obj(vec![("upnp_name", JsonValue::from("Living room"))]),
                ),
                ("base_revision", JsonValue::from(rev0.as_str())),
            ]))
            .unwrap_err();
        assert_eq!(conflict.code, "conflict");
        assert_eq!(conflict.status, "409 Conflict");

        // Network-only change restarts only network services.
        let net = backend
            .settings_apply(&JsonValue::obj(vec![
                (
                    "values",
                    JsonValue::obj(vec![("upnp_name", JsonValue::from("Living room"))]),
                ),
                ("base_revision", JsonValue::from(rev1.as_str())),
            ]))
            .unwrap();
        assert_eq!(
            net.get("restart").and_then(JsonValue::as_str),
            Some("network")
        );
        assert_eq!(*sup.network_restarts.lock().unwrap(), 1);
        assert!(sup.restarts.lock().unwrap().is_empty());
        let rev2 = net
            .get("revision")
            .and_then(JsonValue::as_str)
            .unwrap()
            .to_string();

        // Absent device is accepted with warning `device_absent` and triggers engine restart.
        let rst = backend
            .settings_apply(&JsonValue::obj(vec![
                (
                    "values",
                    JsonValue::obj(vec![("device", JsonValue::from("Chord Mojo 2"))]),
                ),
                ("apply", JsonValue::from("after_track")),
                ("base_revision", JsonValue::from(rev2.as_str())),
            ]))
            .unwrap();
        assert_eq!(
            rst.get("restart").and_then(JsonValue::as_str),
            Some("after_track")
        );
        assert_eq!(
            rst.get("warnings")
                .and_then(|w| w.get("device"))
                .and_then(JsonValue::as_str),
            Some("device_absent")
        );
        assert_eq!(*sup.restarts.lock().unwrap(), vec![RestartWhen::AfterTrack]);

        // Comments remain intact in config.toml.
        let on_disk = fs::read_to_string(&cfg_path).unwrap();
        assert!(on_disk.contains("# keep comment"));
        assert!(on_disk.contains("friendly_name = 'Living room'"));
        assert!(on_disk.contains("check = false"));

        let _ = fs::remove_dir_all(&root);
    }
}
