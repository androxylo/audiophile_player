// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Shared control state bridging the low-priority HTTP server thread and the audio engine.
//!
//! Pause and Stop are intentionally a single unified action ([`ControlCommand::Pause`]):
//! pausing stops playback cleanly and releases the WDM-KS driver pin immediately so
//! other exclusive players (such as Audirvana) can use the DAC while paused.

use std::collections::VecDeque;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};

use audiophile_player_core::json::JsonValue;

use crate::log::ActionLog;
use crate::security::normalize_allowed_root;

/// Maximum number of queued relative commands (`Next`, `Previous`) before additional clicks are dropped.
const MAX_QUEUED_COMMANDS: usize = 16;
/// Maximum number of unconsumed single-use `/login?nonce=...` tokens retained in memory.
const MAX_ACTIVE_LOGIN_NONCES: usize = 16;
/// Lifetime of a single-use `/login?nonce=...` token before automatic expiry (WEBUI_REVIEW P2-1).
const LOGIN_NONCE_TTL: Duration = Duration::from_secs(60);
/// Maximum number of active `ap_session` cookies retained in memory (ephemeral per run).
const MAX_ACTIVE_SESSIONS: usize = 16;

/// Metadata accompanying a UPnP `AVTransport::Play` / `SetAVTransportURI` / `Seek` stream request.
#[derive(Debug, Clone, PartialEq)]
pub struct UpnpPlayRequest {
    pub uri: String,
    pub display_name: String,
    pub protocol_info: Option<String>,
    pub sample_rate_hz: Option<u32>,
    pub channels: Option<u16>,
    pub bits_per_sample: Option<u16>,
    pub duration_s: Option<f64>,
    /// Optional start offset in seconds (used for `AVTransport::Seek` and Pause/Resume).
    pub seek_offset_s: Option<f64>,
    /// Monotonic generation token set ONLY when this request originated from a gapless
    /// `SetNextAVTransportURI` prefetch (`None` for explicit `Play`/`Seek`/`SetAVTransportURI`
    /// restarts of `CurrentURI`, Review #6 Findings #8 & #17).
    pub prefetched_next_gen: Option<u64>,
    /// Monotonic UPnP transport session generation stamped by `UpnpRendererState` so stale
    /// engine callbacks (`TrackStart`, `EndOfQueue`, `FatalError`) from a stopped/superseded
    /// stream can never clobber a newer `SetAVTransportURI` / `Play` / `Stop` transition.
    pub transport_gen: Option<u64>,
    /// When set (remote LAN UPnP control point), blocks connecting to this local host interface
    /// IP at stream-open/redirect time so remote peers cannot SSRF local `0.0.0.0`-bound services.
    pub blocked_self_ip: Option<IpAddr>,
}

impl Eq for UpnpPlayRequest {}

/// Metadata accompanying a live exclusive-mode kernel capture stream (e.g. Tidal Desktop
/// playing into Audiophile Player's ACX 1.1 virtual render driver, zero Windows mixer).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamCaptureRequest {
    pub generation: u32,
    pub sample_rate_hz: u32,
    pub channels: u16,
    pub bits_per_sample: u16,
    pub valid_bits_per_sample: u16,
    pub caller_name: String,
    pub caller_pid: u32,
}

/// Unified control commands issued by the HTTP UI, UPnP MediaRenderer, or Exclusive Stream Capture
/// (no volume control).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlCommand {
    /// Play random FLAC files from the selected folder tree (`O(depth)` walk).
    PlayRandom(PathBuf),
    /// Play FLAC files sequentially from the selected folder tree (sorted lazy walk).
    PlaySequential(PathBuf),
    /// Play a specific selected FLAC file.
    PlayFile(PathBuf),
    /// Play random FLAC files from `dir`, starting with `start_file` as the first track.
    PlayRandomFrom { dir: PathBuf, start_file: PathBuf },
    /// Play FLAC files sequentially from `dir`, starting at `start_file`.
    PlaySequentialFrom { dir: PathBuf, start_file: PathBuf },
    /// Play a network lossless audio stream pushed by a UPnP control point (e.g. foobar2000).
    PlayUpnp(UpnpPlayRequest),
    /// Play a verified zero-mixer exclusive stream captured from the local ACX virtual endpoint
    /// (e.g. vanilla Tidal Desktop app in Exclusive Mode).
    PlayStreamCapture(StreamCaptureRequest),
    /// Skip immediately (with smooth fade-out) to the next track in the active playback mode.
    Next,
    /// Skip immediately (with smooth fade-out) to the previous track in history, or restart the
    /// current track when history is empty.
    Previous,
    /// Seek playback within the current track to the given offset in milliseconds.
    SeekMs(u64),
    /// Unified Pause/Stop from local Web UI / CLI: fade out cleanly, preempt any active UPnP
    /// playback, and release the WDM-KS DAC pin immediately.
    Pause,
    /// UPnP-initiated Pause/Stop (`AVTransport::Stop`, `Pause`, or empty `SetAVTransportURI`):
    /// stops playback and releases the DAC pin WITHOUT calling `engine_mark_preempted()`, so a
    /// pipelined `Stop -> SetAVTransportURI -> Play` sequence can never clobber the new track's
    /// `Transitioning` state back to `Stopped`.
    PauseUpnp,
    /// Resume playback after Pause / EndOfQueue in the last active mode (no-op if already playing).
    Resume,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlayModeLabel {
    Random,
    Sequential,
    SingleFile,
    UpnpRenderer,
    StreamCapture,
    Paused,
}

impl PlayModeLabel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Random => "Play Random",
            Self::Sequential => "Play Sequential",
            Self::SingleFile => "Play File",
            Self::UpnpRenderer => "UPnP Renderer",
            Self::StreamCapture => "Exclusive Stream (Tidal / Live)",
            Self::Paused => "Paused (DAC released)",
        }
    }
}

/// Immutable status snapshot rendered by `/api/v1/status`.
#[derive(Debug, Clone)]
pub struct ControlSnapshot {
    pub is_playing: bool,
    pub mode: PlayModeLabel,
    pub dac_name: String,
    pub output_backend: String,
    pub active_folder: PathBuf,
    pub current_track: Option<String>,
    pub current_format: Option<String>,
    /// Optional Ultimate Mode showcase decision report summary (`U13`).
    pub current_decision: Option<String>,
    /// Current track maximum peak summary when known (metadata/cached whole-track peak and/or
    /// dynamically updated live DAC output max peak). `None` when paused or silent/unknown.
    pub current_peak: Option<String>,
    /// Provenance of the peak evidence governing Ultimate Mode headroom (`exact-M`, `scan-tp`,
    /// `cached-tp`, `tag-tp`, `tag-sp`, `unknown`). `None` outside Ultimate Mode or when paused.
    pub peak_source: Option<String>,
    /// Live elapsed playback position in seconds while playing (`None` when paused/idle).
    pub position_s: Option<f64>,
    /// Total track duration in seconds while playing when known (`None` when paused or unknown).
    pub duration_s: Option<f64>,
    pub recent_actions: Vec<String>,
}

/// Structured display metadata for the current or paused track (`status.current_meta`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CurrentTrackMeta {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub track_no: Option<u32>,
    pub year: Option<u16>,
}

impl CurrentTrackMeta {
    pub fn is_empty(&self) -> bool {
        self.title.is_none()
            && self.artist.is_none()
            && self.album.is_none()
            && self.track_no.is_none()
            && self.year.is_none()
    }

    pub fn to_json(&self) -> JsonValue {
        JsonValue::obj(vec![
            ("title", JsonValue::opt_str(self.title.as_deref())),
            ("artist", JsonValue::opt_str(self.artist.as_deref())),
            ("album", JsonValue::opt_str(self.album.as_deref())),
            (
                "track_no",
                self.track_no.map_or(JsonValue::Null, JsonValue::from),
            ),
            (
                "year",
                self.year
                    .map_or(JsonValue::Null, |y| JsonValue::from(u32::from(y))),
            ),
        ])
    }
}

/// Structured numeric audio format info for the active track (`status.format`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CurrentFormatInfo {
    pub src_bits: u16,
    pub src_rate: u32,
    pub internal_rate: u32,
    pub out_rate: u32,
    pub out_bits: u8,
    pub output: String,
    pub exclusive: bool,
    pub filter: Option<String>,
    pub wire: Option<String>,
}

impl CurrentFormatInfo {
    pub fn to_json(&self) -> JsonValue {
        JsonValue::obj(vec![
            ("src_bits", JsonValue::from(u32::from(self.src_bits))),
            ("src_rate", JsonValue::from(self.src_rate)),
            ("internal_rate", JsonValue::from(self.internal_rate)),
            ("out_rate", JsonValue::from(self.out_rate)),
            ("out_bits", JsonValue::from(u32::from(self.out_bits))),
            ("output", JsonValue::from(self.output.as_str())),
            ("exclusive", JsonValue::from(self.exclusive)),
            ("filter", JsonValue::opt_str(self.filter.as_deref())),
            ("wire", JsonValue::opt_str(self.wire.as_deref())),
        ])
    }
}

/// Structured filter design metrics exposed inside [`DspChainInfo`] (`status.dsp.filter_metrics`).
#[derive(Debug, Clone, PartialEq)]
pub struct DspFilterMetrics {
    pub phase: String,
    pub num_taps: usize,
    pub taps_per_phase: usize,
    pub length_ms: f64,
    pub group_delay_ms: f64,
    pub passband_edge_hz: f64,
    pub level_at_20khz_db: Option<f64>,
    pub stopband_edge_hz: f64,
    pub stopband_db: f64,
    pub l1_norm: f64,
    pub l1_norm_db: f64,
}

impl DspFilterMetrics {
    pub fn to_json(&self) -> JsonValue {
        JsonValue::obj(vec![
            ("phase", JsonValue::from(self.phase.as_str())),
            ("num_taps", JsonValue::from(self.num_taps as u64)),
            (
                "taps_per_phase",
                JsonValue::from(self.taps_per_phase as u64),
            ),
            ("length_ms", opt_rounded_2(Some(self.length_ms))),
            ("group_delay_ms", opt_rounded_2(Some(self.group_delay_ms))),
            (
                "passband_edge_hz",
                opt_rounded_1(Some(self.passband_edge_hz)),
            ),
            ("level_at_20khz_db", opt_rounded_4(self.level_at_20khz_db)),
            (
                "stopband_edge_hz",
                opt_rounded_1(Some(self.stopband_edge_hz)),
            ),
            ("stopband_db", opt_rounded_1(Some(self.stopband_db))),
            ("l1_norm", opt_rounded_3(Some(self.l1_norm))),
            ("l1_norm_db", opt_rounded_2(Some(self.l1_norm_db))),
        ])
    }
}

/// Structured Ultimate Mode decision summary exposed inside [`DspChainInfo`] (`status.dsp.ultimate`).
#[derive(Debug, Clone, PartialEq)]
pub struct DspUltimateInfo {
    pub mode: String,
    pub winning_rule: String,
    pub override_label: Option<String>,
    pub suggested_filter: Option<String>,
    pub suggested_rule: Option<String>,
    pub fired_rules: Vec<String>,
    pub cache_hit: bool,
    pub m30_dbfs: Option<f64>,
    pub cached_m_dbfs: Option<f64>,
    pub fixed_gain_db: f64,
    pub quantizer_margin_db: f64,
    pub peak_source: Option<String>,
    pub peak_scan_ms: Option<u64>,
    pub a_tp_db: Option<f64>,
    pub a_up_db: Option<f64>,
    pub throughput_x_rt: Option<f64>,
    pub warnings: Vec<String>,
}

impl DspUltimateInfo {
    pub fn to_json(&self) -> JsonValue {
        JsonValue::obj(vec![
            ("mode", JsonValue::from(self.mode.as_str())),
            ("winning_rule", JsonValue::from(self.winning_rule.as_str())),
            (
                "override_label",
                JsonValue::opt_str(self.override_label.as_deref()),
            ),
            (
                "suggested_filter",
                JsonValue::opt_str(self.suggested_filter.as_deref()),
            ),
            (
                "suggested_rule",
                JsonValue::opt_str(self.suggested_rule.as_deref()),
            ),
            (
                "fired_rules",
                JsonValue::Array(
                    self.fired_rules
                        .iter()
                        .map(|s| JsonValue::from(s.as_str()))
                        .collect(),
                ),
            ),
            ("cache_hit", JsonValue::from(self.cache_hit)),
            ("m30_dbfs", opt_rounded_db(self.m30_dbfs)),
            ("cached_m_dbfs", opt_rounded_db(self.cached_m_dbfs)),
            ("fixed_gain_db", opt_rounded_3(Some(self.fixed_gain_db))),
            (
                "quantizer_margin_db",
                opt_rounded_5(Some(self.quantizer_margin_db)),
            ),
            (
                "peak_source",
                JsonValue::opt_str(self.peak_source.as_deref()),
            ),
            (
                "peak_scan_ms",
                self.peak_scan_ms.map_or(JsonValue::Null, JsonValue::from),
            ),
            ("a_tp_db", opt_rounded_db(self.a_tp_db)),
            ("a_up_db", opt_rounded_db(self.a_up_db)),
            ("throughput_x_rt", opt_rounded_1(self.throughput_x_rt)),
            (
                "warnings",
                JsonValue::Array(
                    self.warnings
                        .iter()
                        .map(|s| JsonValue::from(s.as_str()))
                        .collect(),
                ),
            ),
        ])
    }
}

/// Complete active DSP chain telemetry exposed as `status.dsp` for audiophile display.
#[derive(Debug, Clone, PartialEq)]
pub struct DspChainInfo {
    pub ratio: String,
    pub filter: String,
    pub filter_reason: String,
    pub filter_overridden: bool,
    pub effective_nyquist_hz: Option<u32>,
    pub hf_noise_filter: bool,
    pub filter_metrics: Option<DspFilterMetrics>,
    pub deemphasis: bool,
    pub deemphasis_name: String,
    pub convolver: String,
    pub convolver_active: bool,
    pub delay: String,
    pub downsampler: String,
    pub requested_shaper: String,
    pub effective_shaper: String,
    pub shaper_overridden: bool,
    pub output_bits: u8,
    pub wire_format: String,
    pub headroom_mode: String,
    pub headroom_gain_db: f64,
    pub conv_scale_db: f64,
    pub total_gain_db: f64,
    pub headroom_reason: String,
    pub ultimate: Option<DspUltimateInfo>,
}

impl DspChainInfo {
    pub fn to_json(&self) -> JsonValue {
        JsonValue::obj(vec![
            ("ratio", JsonValue::from(self.ratio.as_str())),
            ("filter", JsonValue::from(self.filter.as_str())),
            (
                "filter_reason",
                JsonValue::from(self.filter_reason.as_str()),
            ),
            ("filter_overridden", JsonValue::from(self.filter_overridden)),
            (
                "effective_nyquist_hz",
                self.effective_nyquist_hz
                    .map_or(JsonValue::Null, JsonValue::from),
            ),
            ("hf_noise_filter", JsonValue::from(self.hf_noise_filter)),
            (
                "filter_metrics",
                self.filter_metrics
                    .as_ref()
                    .map_or(JsonValue::Null, DspFilterMetrics::to_json),
            ),
            ("deemphasis", JsonValue::from(self.deemphasis)),
            (
                "deemphasis_name",
                JsonValue::from(self.deemphasis_name.as_str()),
            ),
            ("convolver", JsonValue::from(self.convolver.as_str())),
            ("convolver_active", JsonValue::from(self.convolver_active)),
            ("delay", JsonValue::from(self.delay.as_str())),
            ("downsampler", JsonValue::from(self.downsampler.as_str())),
            (
                "requested_shaper",
                JsonValue::from(self.requested_shaper.as_str()),
            ),
            (
                "effective_shaper",
                JsonValue::from(self.effective_shaper.as_str()),
            ),
            ("shaper_overridden", JsonValue::from(self.shaper_overridden)),
            ("output_bits", JsonValue::from(u32::from(self.output_bits))),
            ("wire_format", JsonValue::from(self.wire_format.as_str())),
            (
                "headroom_mode",
                JsonValue::from(self.headroom_mode.as_str()),
            ),
            (
                "headroom_gain_db",
                opt_rounded_2(Some(self.headroom_gain_db)),
            ),
            ("conv_scale_db", opt_rounded_2(Some(self.conv_scale_db))),
            ("total_gain_db", opt_rounded_2(Some(self.total_gain_db))),
            (
                "headroom_reason",
                JsonValue::from(self.headroom_reason.as_str()),
            ),
            (
                "ultimate",
                self.ultimate
                    .as_ref()
                    .map_or(JsonValue::Null, DspUltimateInfo::to_json),
            ),
        ])
    }
}

/// Snapshot of the active track and upcoming local queue exposed by `GET /api/v1/queue`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QueueSnapshot {
    pub order: String,
    pub folder: PathBuf,
    pub current_index: i64,
    pub paths: Vec<PathBuf>,
    pub current_meta: Option<CurrentTrackMeta>,
}

/// Requested timing for an in-process engine restart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestartWhen {
    Now,
    AfterTrack,
}

impl RestartWhen {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Now => "now",
            Self::AfterTrack => "after_track",
        }
    }
}

/// Structured engine lifecycle status exposed as `status.engine` (`ap-10` Step 1c).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineStatusInfo {
    pub state: String,
    pub detail: Option<String>,
    pub wanted_dac: Option<String>,
    pub retry_in_s: Option<u64>,
    pub attempts: u32,
    pub since_unix_s: u64,
}

impl EngineStatusInfo {
    fn now(state: &str) -> Self {
        Self {
            state: state.to_string(),
            detail: None,
            wanted_dac: None,
            retry_in_s: None,
            attempts: 0,
            since_unix_s: audiophile_player_core::track_db::now_unix_secs(),
        }
    }

    pub fn starting() -> Self {
        Self::now("starting")
    }

    pub fn running() -> Self {
        Self::now("running")
    }

    pub fn restarting() -> Self {
        Self::now("restarting")
    }

    pub fn error(detail: impl Into<String>) -> Self {
        let mut s = Self::now("error");
        s.detail = Some(detail.into());
        s
    }

    pub fn waiting_for_dac(
        wanted_dac: Option<String>,
        retry_in_s: Option<u64>,
        attempts: u32,
        detail: Option<String>,
        since_unix_s: Option<u64>,
    ) -> Self {
        Self {
            state: "waiting_for_dac".to_string(),
            detail,
            wanted_dac,
            retry_in_s,
            attempts,
            since_unix_s: since_unix_s
                .unwrap_or_else(audiophile_player_core::track_db::now_unix_secs),
        }
    }

    pub fn dac_lost(
        wanted_dac: Option<String>,
        retry_in_s: Option<u64>,
        attempts: u32,
        detail: Option<String>,
        since_unix_s: Option<u64>,
    ) -> Self {
        Self {
            state: "dac_lost".to_string(),
            detail,
            wanted_dac,
            retry_in_s,
            attempts,
            since_unix_s: since_unix_s
                .unwrap_or_else(audiophile_player_core::track_db::now_unix_secs),
        }
    }

    pub fn music_folder_missing(
        detail: impl Into<String>,
        retry_in_s: Option<u64>,
        attempts: u32,
        since_unix_s: Option<u64>,
    ) -> Self {
        Self {
            state: "music_folder_missing".to_string(),
            detail: Some(detail.into()),
            wanted_dac: None,
            retry_in_s,
            attempts,
            since_unix_s: since_unix_s
                .unwrap_or_else(audiophile_player_core::track_db::now_unix_secs),
        }
    }

    pub fn to_json(&self) -> JsonValue {
        JsonValue::obj(vec![
            ("state", JsonValue::from(self.state.as_str())),
            ("detail", JsonValue::opt_str(self.detail.as_deref())),
            ("wanted_dac", JsonValue::opt_str(self.wanted_dac.as_deref())),
            (
                "retry_in_s",
                self.retry_in_s.map_or(JsonValue::Null, JsonValue::from),
            ),
            ("attempts", JsonValue::from(self.attempts)),
            ("since_unix_s", JsonValue::from(self.since_unix_s)),
        ])
    }
}

/// Structured error returned by [`ControlBackend`] methods.
#[derive(Debug, Clone)]
pub struct BackendError {
    pub status: &'static str,
    pub code: String,
    pub message: String,
    pub fields: Vec<(String, String)>,
}

impl BackendError {
    pub fn bad_request(message: impl Into<String>) -> Self {
        Self {
            status: "400 Bad Request",
            code: "bad_request".to_string(),
            message: message.into(),
            fields: Vec::new(),
        }
    }

    pub fn conflict(message: impl Into<String>) -> Self {
        Self::conflict_code("conflict", message)
    }

    pub fn conflict_code(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            status: "409 Conflict",
            code: code.into(),
            message: message.into(),
            fields: Vec::new(),
        }
    }

    pub fn invalid_settings(message: impl Into<String>, fields: Vec<(String, String)>) -> Self {
        Self {
            status: "422 Unprocessable Entity",
            code: "invalid_settings".to_string(),
            message: message.into(),
            fields,
        }
    }

    pub fn busy(message: impl Into<String>) -> Self {
        Self {
            status: "504 Gateway Timeout",
            code: "busy".to_string(),
            message: message.into(),
            fields: Vec::new(),
        }
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self {
            status: "500 Internal Server Error",
            code: "internal_error".to_string(),
            message: message.into(),
            fields: Vec::new(),
        }
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self {
            status: "404 Not Found",
            code: "not_found".to_string(),
            message: message.into(),
            fields: Vec::new(),
        }
    }

    pub fn forbidden(message: impl Into<String>) -> Self {
        Self {
            status: "403 Forbidden",
            code: "forbidden".to_string(),
            message: message.into(),
            fields: Vec::new(),
        }
    }
}

/// Narrow backend trait keeping `audiophile-player-control` decoupled from `audiophile-player-engine`.
pub trait ControlBackend: Send + Sync {
    fn settings_get(&self) -> Result<JsonValue, BackendError>;
    fn settings_apply(&self, body: &JsonValue) -> Result<JsonValue, BackendError>;
    fn restart_engine(&self, when: RestartWhen) -> Result<JsonValue, BackendError>;
    fn engine_retry(&self) -> Result<JsonValue, BackendError>;
    fn devices_get(&self) -> Result<JsonValue, BackendError>;
    fn folders_list(&self, path: Option<&str>) -> Result<JsonValue, BackendError>;
    fn update_get(&self) -> Result<JsonValue, BackendError>;
    fn update_check(&self) -> Result<JsonValue, BackendError>;
    fn update_install(&self, body: &JsonValue) -> Result<JsonValue, BackendError>;
    fn update_cancel(&self) -> Result<JsonValue, BackendError>;
    fn update_dismiss(&self, body: &JsonValue) -> Result<JsonValue, BackendError>;
}

struct InnerState {
    is_playing: bool,
    mode: PlayModeLabel,
    dac_name: String,
    output_backend: String,
    active_folder: PathBuf,
    current_track: Option<String>,
    current_track_path: Option<PathBuf>,
    current_meta: Option<CurrentTrackMeta>,
    current_format: Option<String>,
    current_format_info: Option<CurrentFormatInfo>,
    current_dsp: Option<DspChainInfo>,
    current_decision: Option<String>,
    known_peak: Option<String>,
    known_peak_dbfs: Option<f64>,
    peak_source: Option<String>,
    paused_track: Option<String>,
    resume_position_s: Option<f64>,
    queue: QueueSnapshot,
    track_started_at: Option<Instant>,
    track_position_offset_s: f64,
    track_duration_s: Option<f64>,
    pending_commands: VecDeque<ControlCommand>,
    log: ActionLog,
    sink_stop_flag: Option<Arc<AtomicBool>>,
    shutdown: bool,
    shutdown_after_track: bool,
    restart_pending: bool,
    engine_status: Option<EngineStatusInfo>,
    network_warning: Option<String>,
    update_status: Option<JsonValue>,
    updated_from: Option<String>,
    shutdown_callback: Option<Arc<dyn Fn() + Send + Sync>>,
    api_token: Option<String>,
    login_nonces: VecDeque<(String, Instant)>,
    session_tokens: VecDeque<String>,
    session_token_hashes: VecDeque<String>,
    effective_options: JsonValue,
    last_playback_stats: Option<JsonValue>,
    started_unix_s: u64,
    version: String,
    state_seq: u64,
}

/// Thread-safe control hub decoupled from real-time audio pumping.
pub struct SharedControl {
    inner: Mutex<InnerState>,
    allowed_root: RwLock<PathBuf>,
    backend: RwLock<Option<Arc<dyn ControlBackend>>>,
    cv: Condvar,
    /// Separate condition variable notified on status-visible state transitions (SSE streams)
    /// so listener wakeups never contend with the audio engine's command waiter.
    state_cv: Condvar,
    /// Lock-free running maximum absolute 32-bit DAC sample observed for the currently audible
    /// track/stream (`0` = no non-zero audio observed yet; `2^31` = `0.00 dBFS`).
    live_output_peak_u32: Arc<AtomicU32>,
}

impl SharedControl {
    pub fn new(initial_folder: PathBuf, dac_name: impl Into<String>) -> Arc<Self> {
        let allowed_root = normalize_allowed_root(&initial_folder);
        let mut log = ActionLog::default();
        log.push(format!(
            "Initialized control interface (folder: {})",
            allowed_root.display()
        ));
        Arc::new(Self {
            inner: Mutex::new(InnerState {
                is_playing: false,
                mode: PlayModeLabel::Paused,
                dac_name: dac_name.into(),
                output_backend: "WASAPI Exclusive".to_string(),
                active_folder: allowed_root.clone(),
                current_track: None,
                current_track_path: None,
                current_meta: None,
                current_format: None,
                current_format_info: None,
                current_dsp: None,
                current_decision: None,
                known_peak: None,
                known_peak_dbfs: None,
                peak_source: None,
                paused_track: None,
                resume_position_s: None,
                queue: QueueSnapshot::default(),
                track_started_at: None,
                track_position_offset_s: 0.0,
                track_duration_s: None,
                pending_commands: VecDeque::new(),
                log,
                sink_stop_flag: None,
                shutdown: false,
                shutdown_after_track: false,
                restart_pending: false,
                engine_status: None,
                network_warning: None,
                update_status: None,
                updated_from: None,
                shutdown_callback: None,
                api_token: None,
                login_nonces: VecDeque::new(),
                session_tokens: VecDeque::new(),
                session_token_hashes: VecDeque::new(),
                effective_options: JsonValue::Object(Vec::new()),
                last_playback_stats: None,
                started_unix_s: audiophile_player_core::track_db::now_unix_secs(),
                version: env!("CARGO_PKG_VERSION").to_string(),
                state_seq: 0,
            }),
            allowed_root: RwLock::new(allowed_root),
            backend: RwLock::new(None),
            cv: Condvar::new(),
            state_cv: Condvar::new(),
            live_output_peak_u32: Arc::new(AtomicU32::new(0)),
        })
    }

    /// Attach the optional settings / supervisor backend for `/api/v1/settings` and `/api/v1/engine/restart`.
    pub fn attach_backend(&self, backend: Arc<dyn ControlBackend>) {
        *self.backend.write().unwrap_or_else(|e| e.into_inner()) = Some(backend);
    }

    /// Retrieve the attached [`ControlBackend`], if any.
    pub fn backend(&self) -> Option<Arc<dyn ControlBackend>> {
        self.backend
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Current monotonic state revision, playing flag, and raw live peak amplitude for SSE streams.
    pub fn state_event_cursor(&self) -> (u64, bool, u32) {
        let st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let peak_raw = if st.is_playing {
            self.live_output_peak_u32.load(Ordering::Relaxed)
        } else {
            0
        };
        (st.state_seq, st.is_playing, peak_raw)
    }

    /// Returns `true` if process shutdown has been requested.
    pub fn is_shutdown(&self) -> bool {
        let st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        st.shutdown
    }

    /// Wake all SSE state-change waiters (called on HTTP server shutdown after setting `stop`).
    pub fn notify_state_waiters(&self) {
        let _st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.state_cv.notify_all();
    }

    /// Wait until `state_seq != last_seq`, `shutdown`, `stop`, or `timeout` elapses.
    /// Returns `true` when the caller should terminate its SSE stream (`stop` or `shutdown`).
    pub fn wait_for_state_change(
        &self,
        last_seq: u64,
        timeout: Duration,
        stop: &AtomicBool,
    ) -> bool {
        let deadline = Instant::now() + timeout;
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if st.shutdown || stop.load(Ordering::SeqCst) {
                return true;
            }
            if st.state_seq != last_seq {
                return false;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let (next_st, _) = self
                .state_cv
                .wait_timeout(st, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            st = next_st;
        }
    }

    /// Return a lock-free `Arc<AtomicU32>` handle for updating the active track's running maximum
    /// output sample amplitude (`fetch_max`) directly from the real-time WaveRT thread.
    pub fn live_output_peak_handle(&self) -> Arc<AtomicU32> {
        Arc::clone(&self.live_output_peak_u32)
    }

    /// Configured root folder that HTTP browsing and `/api/v1/play*` paths are confined to.
    pub fn allowed_root(&self) -> PathBuf {
        self.allowed_root
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Atomically swap the allowed music root after an in-process settings change.
    pub fn set_allowed_root(&self, new_root: PathBuf) {
        let normalized = normalize_allowed_root(&new_root);
        *self.allowed_root.write().unwrap_or_else(|e| e.into_inner()) = normalized.clone();
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        st.active_folder = normalized;
        st.state_seq = st.state_seq.wrapping_add(1);
        self.state_cv.notify_all();
    }

    /// Update the active DAC friendly name shown in status.
    pub fn set_dac_name(&self, name: impl Into<String>) {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        st.dac_name = name.into();
        st.state_seq = st.state_seq.wrapping_add(1);
        self.state_cv.notify_all();
    }

    /// Update structured engine lifecycle status exposed in `status.engine`.
    pub fn set_engine_status(&self, info: EngineStatusInfo) {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        st.engine_status = Some(info);
        st.state_seq = st.state_seq.wrapping_add(1);
        self.state_cv.notify_all();
    }

    /// Current structured engine lifecycle status, if set.
    pub fn engine_status(&self) -> Option<EngineStatusInfo> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .engine_status
            .clone()
    }

    /// Set or clear an optional Public-network warning surfaced in `status.network_warning` and tray balloons.
    pub fn set_network_warning(&self, warning: Option<String>) {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        st.network_warning = warning;
        st.state_seq = st.state_seq.wrapping_add(1);
        self.state_cv.notify_all();
    }

    /// Retrieve the current Public-network warning, if any.
    pub fn network_warning(&self) -> Option<String> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .network_warning
            .clone()
    }

    /// Set whether an in-process engine restart is pending at track end.
    pub fn set_restart_pending(&self, pending: bool) {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        st.restart_pending = pending;
        st.state_seq = st.state_seq.wrapping_add(1);
        self.state_cv.notify_all();
    }

    /// True when an in-process engine restart is queued for the end of the current track.
    pub fn is_restart_pending(&self) -> bool {
        let st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        st.restart_pending
    }

    /// Wake paused engine waiters and SSE listeners (optionally tripping the active sink stop flag).
    pub fn notify_engine_waiter(&self, trip_sink_stop: bool) {
        let st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if trip_sink_stop && let Some(flag) = st.sink_stop_flag.as_ref() {
            flag.store(true, Ordering::SeqCst);
        }
        self.cv.notify_all();
        self.state_cv.notify_all();
    }

    /// Block cleanly at 0% CPU while paused until a command arrives, shutdown starts, or
    /// `should_interrupt()` returns `true` (used by in-process engine restarts).
    pub fn wait_for_command_or_interrupt(
        &self,
        should_interrupt: impl Fn() -> bool,
    ) -> Option<ControlCommand> {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if st.shutdown || should_interrupt() {
                return None;
            }
            if let Some(cmd) = st.pending_commands.pop_front() {
                return Some(cmd);
            }
            st = self.cv.wait(st).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Attach the active audio sink's `stop_handle()` so Pause / mode switch interrupts immediately.
    pub fn attach_sink_stop_flag(&self, flag: Arc<AtomicBool>) {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        st.sink_stop_flag = Some(flag);
    }

    /// Submit a command from the HTTP server. Interrupts any currently playing track cleanly
    /// (with fade-out & DAC release on Pause or mode change) and wakes a paused engine loop.
    pub fn submit_command(&self, cmd: ControlCommand) {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match &cmd {
            ControlCommand::PlayRandom(dir) => {
                st.active_folder = dir.clone();
                st.log
                    .push(format!("Command: Play Random -> {}", dir.display()));
            }
            ControlCommand::PlaySequential(dir) => {
                st.active_folder = dir.clone();
                st.log
                    .push(format!("Command: Play Sequential -> {}", dir.display()));
            }
            ControlCommand::PlayFile(file) => {
                if let Some(parent) = file.parent() {
                    st.active_folder = parent.to_path_buf();
                }
                st.log
                    .push(format!("Command: Play File -> {}", file.display()));
            }
            ControlCommand::PlayRandomFrom { dir, start_file } => {
                st.active_folder = dir.clone();
                st.log.push(format!(
                    "Command: Play Random -> {} (from {})",
                    dir.display(),
                    start_file.display()
                ));
            }
            ControlCommand::PlaySequentialFrom { dir, start_file } => {
                st.active_folder = dir.clone();
                st.log.push(format!(
                    "Command: Play Sequential -> {} (from {})",
                    dir.display(),
                    start_file.display()
                ));
            }
            ControlCommand::PlayUpnp(req) => {
                st.log.push(format!(
                    "Command: UPnP Play -> {} ({})",
                    req.display_name, req.uri
                ));
            }
            ControlCommand::PlayStreamCapture(req) => {
                st.log.push(format!(
                    "Command: Exclusive Stream -> {} (PID {}) {} Hz {}-in-{} bit PCM",
                    req.caller_name,
                    req.caller_pid,
                    req.sample_rate_hz,
                    req.valid_bits_per_sample,
                    req.bits_per_sample
                ));
            }
            ControlCommand::Next => {
                st.log.push("Command: Next track");
            }
            ControlCommand::Previous => {
                st.log.push("Command: Previous track");
            }
            ControlCommand::SeekMs(ms) => {
                st.log
                    .push(format!("Command: Seek -> {:.3} s", (*ms as f64) / 1000.0));
            }
            ControlCommand::Pause => {
                st.log
                    .push("Command: Pause (stopping playback & releasing DAC driver)");
            }
            ControlCommand::PauseUpnp => {
                st.log
                    .push("Command: UPnP Pause/Stop (stopping playback & releasing DAC driver)");
            }
            ControlCommand::Resume => {
                st.log.push("Command: Resume");
            }
        }
        let mut trip_sink_stop = !matches!(cmd, ControlCommand::Resume);
        match cmd {
            // `Next` and `Previous` are relative commands: append them behind any pending `Play*`
            // or earlier relative clicks so rapid clicks step cleanly and never drop a
            // just-clicked `PlayFile` / `PlaySequential` / `PlayRandom`. If `Pause` is already
            // queued, keep them after `Pause` so pausing then skipping behaves consistently.
            ControlCommand::Next | ControlCommand::Previous => {
                if st.pending_commands.len() < MAX_QUEUED_COMMANDS {
                    st.pending_commands.push_back(cmd);
                }
            }
            // `SeekMs` must NEVER discard a queued `Pause`/`PauseUpnp` or `Play*` transition
            // (a slider drag arriving while a pause fade-out or track switch is pending would
            // otherwise drop the pause/switch). Replace only earlier `SeekMs` commands.
            ControlCommand::SeekMs(ms) => {
                let has_pause_or_play = st.pending_commands.iter().any(|c| {
                    matches!(
                        c,
                        ControlCommand::Pause
                            | ControlCommand::PauseUpnp
                            | ControlCommand::PlayFile(_)
                            | ControlCommand::PlaySequential(_)
                            | ControlCommand::PlayRandom(_)
                            | ControlCommand::PlayRandomFrom { .. }
                            | ControlCommand::PlaySequentialFrom { .. }
                            | ControlCommand::PlayUpnp(_)
                            | ControlCommand::PlayStreamCapture(_)
                    )
                });
                if has_pause_or_play {
                    trip_sink_stop = false;
                } else {
                    st.pending_commands
                        .retain(|c| !matches!(c, ControlCommand::SeekMs(_)));
                    st.pending_commands.push_back(ControlCommand::SeekMs(ms));
                }
            }
            // Absolute commands (`Play*`, `Pause`, `Resume`) supersede earlier unconsumed commands.
            other => {
                st.pending_commands.clear();
                st.pending_commands.push_back(other);
            }
        }
        if trip_sink_stop && let Some(flag) = st.sink_stop_flag.as_ref() {
            flag.store(true, Ordering::SeqCst);
        }
        st.state_seq = st.state_seq.wrapping_add(1);
        self.cv.notify_all();
        self.state_cv.notify_all();
    }

    /// Returns `true` if a `Pause*` or `Play*` transition is already queued for the engine.
    pub fn has_pending_pause_or_play(&self) -> bool {
        let st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        st.pending_commands.iter().any(|c| {
            matches!(
                c,
                ControlCommand::Pause
                    | ControlCommand::PauseUpnp
                    | ControlCommand::PlayFile(_)
                    | ControlCommand::PlaySequential(_)
                    | ControlCommand::PlayRandom(_)
                    | ControlCommand::PlayUpnp(_)
                    | ControlCommand::PlayStreamCapture(_)
            )
        })
    }

    /// Take the next queued command in FIFO order without blocking.
    pub fn take_pending_command(&self) -> Option<ControlCommand> {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        st.pending_commands.pop_front()
    }

    /// Returns `true` if any control command is currently queued for the engine consumer.
    pub fn has_pending_command(&self) -> bool {
        let st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        !st.pending_commands.is_empty()
    }

    /// Block cleanly at 0% CPU while paused until either a new command or process shutdown arrives.
    pub fn wait_for_command_or_shutdown(&self) -> Option<ControlCommand> {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if st.shutdown {
                return None;
            }
            if let Some(cmd) = st.pending_commands.pop_front() {
                return Some(cmd);
            }
            st = self.cv.wait(st).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Notify waiting engine threads that process shutdown was requested.
    pub fn request_shutdown(&self) {
        let cb = {
            let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let first = !st.shutdown;
            st.shutdown = true;
            if let Some(flag) = st.sink_stop_flag.as_ref() {
                flag.store(true, Ordering::SeqCst);
            }
            st.state_seq = st.state_seq.wrapping_add(1);
            self.cv.notify_all();
            self.state_cv.notify_all();
            if first {
                st.shutdown_callback.clone()
            } else {
                None
            }
        };
        if let Some(cb) = cb {
            cb();
        }
    }

    /// Attach a callback invoked when `/api/v1/shutdown` requests immediate or post-track teardown
    /// (wired to `ShutdownController::trigger_api_shutdown` in `audiophile-player`).
    pub fn attach_shutdown_callback(&self, cb: Arc<dyn Fn() + Send + Sync>) {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        st.shutdown_callback = Some(cb);
    }

    /// Configure the random 256-bit Bearer token required by `/api/v1/*` JSON endpoints.
    pub fn set_api_token(&self, token: String) {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        st.api_token = Some(token);
    }

    /// Mint a fresh single-use 256-bit login nonce for `GET /login?nonce=...`.
    /// Stored strictly in memory with a 60 s TTL so restarting or idling invalidates old nonces.
    pub fn issue_login_nonce(&self) -> Result<String, String> {
        self.issue_login_nonce_with_ttl(LOGIN_NONCE_TTL)
    }

    fn issue_login_nonce_with_ttl(&self, ttl: Duration) -> Result<String, String> {
        let nonce = generate_random_hex_32()?;
        let now = Instant::now();
        let expires_at = now.checked_add(ttl).unwrap_or(now);
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        st.login_nonces.retain(|(_, exp)| *exp > now);
        while st.login_nonces.len() >= MAX_ACTIVE_LOGIN_NONCES {
            st.login_nonces.pop_front();
        }
        st.login_nonces.push_back((nonce.clone(), expires_at));
        Ok(nonce)
    }

    /// Atomically validate and consume a non-expired single-use login nonce in constant time.
    /// On match, mints and stores a fresh ephemeral 256-bit `ap_session` token and returns it.
    pub fn consume_login_nonce_and_create_session(
        &self,
        nonce: &str,
    ) -> Result<Option<String>, String> {
        let candidate = nonce.trim().as_bytes();
        if candidate.is_empty() {
            return Ok(None);
        }
        let now = Instant::now();
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        st.login_nonces.retain(|(_, exp)| *exp > now);
        let mut matched_idx: Option<usize> = None;
        for (idx, (stored, _)) in st.login_nonces.iter().enumerate() {
            if constant_time_eq(stored.as_bytes(), candidate) {
                matched_idx = Some(idx);
            }
        }
        let Some(idx) = matched_idx else {
            return Ok(None);
        };
        st.login_nonces.remove(idx);
        let session = generate_random_hex_32()?;
        let mut evicted = false;
        while st.session_tokens.len() >= MAX_ACTIVE_SESSIONS {
            st.session_tokens.pop_front();
            evicted = true;
        }
        st.session_tokens.push_back(session.clone());
        if evicted {
            st.state_seq = st.state_seq.wrapping_add(1);
            self.state_cv.notify_all();
        }
        Ok(Some(session))
    }

    /// Verify an incoming `ap_session` cookie value in constant time against ephemeral run tokens
    /// and any SHA-256 session hashes handed off across an in-place update restart.
    pub fn verify_session_token(&self, token: &str) -> bool {
        let candidate = token.trim().as_bytes();
        if candidate.is_empty() {
            return false;
        }
        let candidate_hash = sha256_hex(candidate);
        let st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut matched = false;
        for stored in &st.session_tokens {
            if constant_time_eq(stored.as_bytes(), candidate) {
                matched = true;
            }
        }
        for stored_hash in &st.session_token_hashes {
            if constant_time_eq(stored_hash.as_bytes(), candidate_hash.as_bytes()) {
                matched = true;
            }
        }
        matched
    }

    /// Snapshot SHA-256 hex digests of all active `ap_session` tokens (raw tokens are never
    /// written to session-handoff files).
    pub fn active_session_hashes(&self) -> Vec<String> {
        let st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::with_capacity(st.session_tokens.len() + st.session_token_hashes.len());
        for tok in &st.session_tokens {
            out.push(sha256_hex(tok.as_bytes()));
        }
        for h in &st.session_token_hashes {
            if !out.contains(h) {
                out.push(h.clone());
            }
        }
        out.truncate(MAX_ACTIVE_SESSIONS);
        out
    }

    /// Restore unexpired SHA-256 `ap_session` digests from an owner-only session-handoff file
    /// after an in-place update restart so open browser tabs reconnect seamlessly.
    pub fn seed_session_hashes(&self, hashes: Vec<String>) {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        for h in hashes {
            let norm = h.trim().to_ascii_lowercase();
            if norm.len() == 64 && norm.bytes().all(|b| b.is_ascii_hexdigit()) {
                while st.session_token_hashes.len() >= MAX_ACTIVE_SESSIONS {
                    st.session_token_hashes.pop_front();
                }
                if !st.session_token_hashes.contains(&norm) {
                    st.session_token_hashes.push_back(norm);
                }
            }
        }
    }

    /// Publish the lightweight `status.update` snapshot (without `notes`) for `/api/v1/status`.
    pub fn set_update_status(&self, status: Option<JsonValue>) {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if st.update_status != status {
            st.update_status = status;
            st.state_seq = st.state_seq.wrapping_add(1);
            self.state_cv.notify_all();
        }
    }

    /// Record the previous version once after an update restart (`status.updated_from`).
    pub fn set_updated_from(&self, from: Option<String>) {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if st.updated_from != from {
            st.updated_from = from;
            st.state_seq = st.state_seq.wrapping_add(1);
            self.state_cv.notify_all();
        }
    }

    /// Record effective startup options JSON exposed in `GET /api/v1/status`.
    pub fn set_effective_options(&self, opts: JsonValue) {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        st.effective_options = opts;
        st.state_seq = st.state_seq.wrapping_add(1);
        self.state_cv.notify_all();
    }

    /// Record the most recent completed playback sink timing/observability stats JSON
    /// exposed in `GET /api/v1/status` (`last_playback_stats`).
    pub fn set_last_playback_stats(&self, stats: JsonValue) {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        st.last_playback_stats = Some(stats);
        st.state_seq = st.state_seq.wrapping_add(1);
        self.state_cv.notify_all();
    }

    /// Verify an incoming `Authorization: Bearer <token>` header in constant time.
    pub fn verify_bearer_token(&self, auth_header: Option<&str>) -> bool {
        let expected = {
            let st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            st.api_token.clone()
        };
        let Some(expected) = expected else {
            return false;
        };
        let Some(raw) = auth_header else {
            return false;
        };
        let Some(provided) = raw
            .strip_prefix("Bearer ")
            .or_else(|| raw.strip_prefix("bearer "))
        else {
            return false;
        };
        constant_time_eq(expected.as_bytes(), provided.trim().as_bytes())
    }

    /// Arm graceful shutdown after the current track finishes (or immediately if currently paused).
    /// Returns `true` if shutdown was triggered immediately, `false` if deferred until track end.
    pub fn request_shutdown_after_track(&self) -> bool {
        let should_stop_now = {
            let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            st.shutdown_after_track = true;
            st.log
                .push("Command: Graceful shutdown armed (after current track)");
            st.state_seq = st.state_seq.wrapping_add(1);
            self.state_cv.notify_all();
            !st.is_playing
        };
        if should_stop_now {
            self.request_shutdown();
            true
        } else {
            false
        }
    }

    /// Returns `true` when `/api/v1/shutdown?when=after_track` is armed.
    pub fn is_shutdown_after_track(&self) -> bool {
        let st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        st.shutdown_after_track
    }

    /// Current local FLAC path for `/api/v1/art/current` (retained while paused for reload UX).
    pub fn current_art_path(&self) -> Option<PathBuf> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .current_track_path
            .clone()
    }

    /// Current structured display metadata (retained while paused).
    pub fn current_meta(&self) -> Option<CurrentTrackMeta> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .current_meta
            .clone()
    }

    /// Publish the active track and upcoming local queue snapshot for `GET /api/v1/queue`.
    pub fn set_queue(&self, queue: QueueSnapshot) {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        st.queue = queue;
        st.state_seq = st.state_seq.wrapping_add(1);
        self.state_cv.notify_all();
    }

    /// Read a clone of the latest queue snapshot.
    pub fn queue_state(&self) -> QueueSnapshot {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .queue
            .clone()
    }

    /// Build the structured `/api/v1/status` JSON payload (`schema: "ap.status/1"`).
    pub fn api_v1_status_json(&self) -> JsonValue {
        let snap = self.snapshot();
        let (
            effective_options,
            last_playback_stats,
            restart_pending,
            engine_status,
            network_warning,
            update_status,
            updated_from,
            started_unix_s,
            version,
            current_meta,
            current_format_info,
            current_dsp,
            known_peak_dbfs,
            paused_track,
            resume_position_s,
            live_peak_dbfs,
        ) = {
            let st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let live_peak = if st.is_playing {
                let raw = self.live_output_peak_u32.load(Ordering::Relaxed);
                if raw > 0 {
                    Some(20.0 * ((raw as f64) / 2_147_483_648.0).log10())
                } else {
                    None
                }
            } else {
                None
            };
            (
                st.effective_options.clone(),
                st.last_playback_stats.clone(),
                st.shutdown_after_track || st.restart_pending,
                st.engine_status.clone(),
                st.network_warning.clone(),
                st.update_status.clone(),
                st.updated_from.clone(),
                st.started_unix_s,
                st.version.clone(),
                st.current_meta.clone(),
                st.current_format_info.clone(),
                st.current_dsp.clone(),
                st.known_peak_dbfs,
                st.paused_track.clone(),
                st.resume_position_s,
                live_peak,
            )
        };
        let peak_json = if known_peak_dbfs.is_some() || live_peak_dbfs.is_some() {
            JsonValue::obj(vec![
                ("dbfs", opt_rounded_db(known_peak_dbfs.or(live_peak_dbfs))),
                ("live_dbfs", opt_rounded_db(live_peak_dbfs)),
                ("source", JsonValue::opt_str(snap.peak_source.as_deref())),
            ])
        } else {
            JsonValue::Null
        };
        let mut fields = vec![
            ("schema", JsonValue::from("ap.status/1")),
            ("running", JsonValue::from(true)),
            ("pid", JsonValue::from(std::process::id())),
            ("version", JsonValue::from(version)),
            ("started_unix_s", JsonValue::from(started_unix_s)),
            ("is_playing", JsonValue::from(snap.is_playing)),
            ("dac_claimed", JsonValue::from(snap.is_playing)),
            ("mode", JsonValue::from(snap.mode.as_str())),
            ("dac", JsonValue::from(snap.dac_name)),
            ("output_backend", JsonValue::from(snap.output_backend)),
            (
                "active_folder",
                JsonValue::from(snap.active_folder.to_string_lossy().into_owned()),
            ),
            (
                "current_track",
                JsonValue::opt_str(snap.current_track.as_deref()),
            ),
            (
                "current_meta",
                current_meta
                    .as_ref()
                    .map_or(JsonValue::Null, CurrentTrackMeta::to_json),
            ),
            (
                "current_format",
                JsonValue::opt_str(snap.current_format.as_deref()),
            ),
            (
                "format",
                current_format_info
                    .as_ref()
                    .map_or(JsonValue::Null, CurrentFormatInfo::to_json),
            ),
            (
                "dsp",
                current_dsp
                    .as_ref()
                    .map_or(JsonValue::Null, DspChainInfo::to_json),
            ),
            (
                "current_decision",
                JsonValue::opt_str(snap.current_decision.as_deref()),
            ),
            (
                "current_peak",
                JsonValue::opt_str(snap.current_peak.as_deref()),
            ),
            ("peak", peak_json),
            (
                "peak_source",
                JsonValue::opt_str(snap.peak_source.as_deref()),
            ),
            ("paused_track", JsonValue::opt_str(paused_track.as_deref())),
            ("resume_position_s", opt_rounded_secs(resume_position_s)),
            ("position_s", opt_rounded_secs(snap.position_s)),
            ("duration_s", opt_rounded_secs(snap.duration_s)),
            ("restart_pending", JsonValue::from(restart_pending)),
            ("effective_options", effective_options),
            (
                "last_playback_stats",
                last_playback_stats.unwrap_or(JsonValue::Null),
            ),
            (
                "recent_actions",
                JsonValue::Array(
                    snap.recent_actions
                        .into_iter()
                        .map(JsonValue::from)
                        .collect(),
                ),
            ),
        ];
        if let Some(ref eng) = engine_status {
            fields.push(("engine", eng.to_json()));
        }
        if let Some(ref nw) = network_warning {
            fields.push(("network_warning", JsonValue::from(nw.as_str())));
        }
        if let Some(upd) = update_status {
            fields.push(("update", upd));
        }
        if let Some(ref from) = updated_from {
            fields.push(("updated_from", JsonValue::from(from.as_str())));
        }
        JsonValue::obj(fields)
    }

    pub fn set_playing(&self, mode: PlayModeLabel, track: String, format: String) {
        self.set_playing_with_decision_and_peak(mode, track, format, None, None);
    }

    pub fn set_playing_with_decision(
        &self,
        mode: PlayModeLabel,
        track: String,
        format: String,
        decision: Option<String>,
    ) {
        self.set_playing_with_decision_and_peak(mode, track, format, decision, None);
    }

    pub fn set_playing_with_decision_and_peak(
        &self,
        mode: PlayModeLabel,
        track: String,
        format: String,
        decision: Option<String>,
        known_peak: Option<String>,
    ) {
        self.set_playing_with_decision_peak_and_source(
            mode, track, format, decision, known_peak, None,
        );
    }

    pub fn set_playing_with_decision_peak_and_source(
        &self,
        mode: PlayModeLabel,
        track: String,
        format: String,
        decision: Option<String>,
        known_peak: Option<String>,
        peak_source: Option<String>,
    ) {
        self.set_playing_with_timing(
            mode,
            track,
            format,
            decision,
            known_peak,
            peak_source,
            0.0,
            None,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn set_playing_with_timing(
        &self,
        mode: PlayModeLabel,
        track: String,
        format: String,
        decision: Option<String>,
        known_peak: Option<String>,
        peak_source: Option<String>,
        position_offset_s: f64,
        duration_s: Option<f64>,
    ) {
        self.set_playing_rich(
            mode,
            track,
            None,
            None,
            format,
            None,
            decision,
            known_peak,
            None,
            peak_source,
            position_offset_s,
            duration_s,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn set_playing_rich(
        &self,
        mode: PlayModeLabel,
        track: String,
        track_path: Option<PathBuf>,
        meta: Option<CurrentTrackMeta>,
        format: String,
        format_info: Option<CurrentFormatInfo>,
        decision: Option<String>,
        known_peak: Option<String>,
        known_peak_dbfs: Option<f64>,
        peak_source: Option<String>,
        position_offset_s: f64,
        duration_s: Option<f64>,
    ) {
        self.set_playing_rich_with_dsp(
            mode,
            track,
            track_path,
            meta,
            format,
            format_info,
            None,
            decision,
            known_peak,
            known_peak_dbfs,
            peak_source,
            position_offset_s,
            duration_s,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn set_playing_rich_with_dsp(
        &self,
        mode: PlayModeLabel,
        track: String,
        track_path: Option<PathBuf>,
        meta: Option<CurrentTrackMeta>,
        format: String,
        format_info: Option<CurrentFormatInfo>,
        dsp_info: Option<DspChainInfo>,
        decision: Option<String>,
        known_peak: Option<String>,
        known_peak_dbfs: Option<f64>,
        peak_source: Option<String>,
        position_offset_s: f64,
        duration_s: Option<f64>,
    ) {
        let dur = duration_s.filter(|d| d.is_finite() && *d >= 0.0);
        let mut offset = if position_offset_s.is_finite() && position_offset_s > 0.0 {
            position_offset_s
        } else {
            0.0
        };
        if let Some(d) = dur
            && d > 0.0
            && offset > d
        {
            offset = d;
        }
        let peak_db = known_peak_dbfs.filter(|v| v.is_finite());
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.live_output_peak_u32.store(0, Ordering::Relaxed);
        st.is_playing = true;
        st.mode = mode;
        st.log.push(format!("Playing: {track} ({format})"));
        st.current_track = Some(track);
        st.current_track_path = track_path;
        st.current_meta = meta;
        st.current_format = Some(format);
        st.current_format_info = format_info;
        st.current_dsp = dsp_info;
        st.current_decision = decision;
        st.known_peak = known_peak;
        st.known_peak_dbfs = peak_db;
        st.peak_source = peak_source;
        st.paused_track = None;
        st.resume_position_s = None;
        st.track_started_at = Some(Instant::now());
        st.track_position_offset_s = offset;
        st.track_duration_s = dur;
        st.state_seq = st.state_seq.wrapping_add(1);
        self.state_cv.notify_all();
    }

    /// Lock-free, wait-free update of the current audible track's running maximum output sample
    /// amplitude (`0..=2_147_483_648`). Safe to call from the real-time WaveRT audio thread.
    pub fn observe_output_peak_u32(&self, block_max_abs: u32) {
        if block_max_abs > 0 {
            self.live_output_peak_u32
                .fetch_max(block_max_abs, Ordering::Relaxed);
        }
    }

    pub fn set_paused(&self, reason: impl AsRef<str>) {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.live_output_peak_u32.store(0, Ordering::Relaxed);
        st.is_playing = false;
        st.mode = PlayModeLabel::Paused;
        st.current_track = None;
        st.current_track_path = None;
        st.current_meta = None;
        st.current_format = None;
        st.current_format_info = None;
        st.current_dsp = None;
        st.current_decision = None;
        st.known_peak = None;
        st.known_peak_dbfs = None;
        st.peak_source = None;
        st.paused_track = None;
        st.resume_position_s = None;
        st.queue = QueueSnapshot::default();
        st.track_started_at = None;
        st.track_position_offset_s = 0.0;
        st.track_duration_s = None;
        st.log.push(reason.as_ref());
        st.state_seq = st.state_seq.wrapping_add(1);
        self.state_cv.notify_all();
    }

    /// Pause playback and release the DAC while retaining display metadata, art path, queue, and
    /// resume position so a browser reload still shows the paused track and resume timestamp.
    pub fn set_paused_with_resume(
        &self,
        reason: impl AsRef<str>,
        paused_track: Option<String>,
        paused_path: Option<PathBuf>,
        paused_meta: Option<CurrentTrackMeta>,
        resume_position_s: Option<f64>,
    ) {
        let clean_pos = resume_position_s.filter(|s| s.is_finite() && *s >= 0.0);
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.live_output_peak_u32.store(0, Ordering::Relaxed);
        st.is_playing = false;
        st.mode = PlayModeLabel::Paused;
        st.current_track = None;
        st.current_track_path = paused_path;
        st.current_meta = paused_meta;
        st.current_format = None;
        st.current_format_info = None;
        st.current_dsp = None;
        st.current_decision = None;
        st.known_peak = None;
        st.known_peak_dbfs = None;
        st.peak_source = None;
        st.paused_track = paused_track;
        st.resume_position_s = clean_pos;
        st.track_started_at = None;
        st.track_position_offset_s = 0.0;
        st.track_duration_s = None;
        st.log.push(reason.as_ref());
        st.state_seq = st.state_seq.wrapping_add(1);
        self.state_cv.notify_all();
    }

    pub fn record_action(&self, msg: impl AsRef<str>) {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        st.log.push(msg.as_ref());
        st.state_seq = st.state_seq.wrapping_add(1);
        self.state_cv.notify_all();
    }

    /// Record the active zero-mixer output backend label (`WASAPI Exclusive`, `WASAPI Exclusive (Push)`,
    /// or `WDM-KS WaveRT`) for the web UI header and status messages.
    pub fn set_output_backend(&self, label: impl Into<String>) {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        st.output_backend = label.into();
        st.state_seq = st.state_seq.wrapping_add(1);
        self.state_cv.notify_all();
    }

    pub fn output_backend(&self) -> String {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .output_backend
            .clone()
    }

    pub fn snapshot(&self) -> ControlSnapshot {
        let st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let live_peak_dbfs = if st.is_playing {
            let raw = self.live_output_peak_u32.load(Ordering::Relaxed);
            if raw > 0 {
                Some(20.0 * ((raw as f64) / 2_147_483_648.0).log10())
            } else {
                None
            }
        } else {
            None
        };
        let current_peak = match (st.known_peak.as_deref(), live_peak_dbfs) {
            (Some(known), Some(live)) => Some(format!("{known} · Live DAC: {live:+.2} dBFS")),
            (Some(known), None) => Some(known.to_string()),
            (None, Some(live)) => Some(format!("{live:+.2} dBFS (live DAC)")),
            (None, None) => None,
        };
        let (position_s, duration_s) = if st.is_playing {
            let dur = st.track_duration_s.filter(|d| d.is_finite() && *d >= 0.0);
            let mut elapsed = st.track_position_offset_s;
            if let Some(started) = st.track_started_at {
                elapsed += started.elapsed().as_secs_f64();
            }
            if let Some(d) = dur
                && d > 0.0
                && elapsed > d
            {
                elapsed = d;
            }
            if !elapsed.is_finite() || elapsed < 0.0 {
                elapsed = 0.0;
            }
            (Some(elapsed), dur)
        } else {
            (None, None)
        };
        ControlSnapshot {
            is_playing: st.is_playing,
            mode: st.mode,
            dac_name: st.dac_name.clone(),
            output_backend: st.output_backend.clone(),
            active_folder: st.active_folder.clone(),
            current_track: st.current_track.clone(),
            current_format: st.current_format.clone(),
            current_decision: st.current_decision.clone(),
            current_peak,
            peak_source: st.peak_source.clone(),
            position_s,
            duration_s,
            recent_actions: st.log.snapshot(),
        }
    }
}

fn opt_rounded_secs(v: Option<f64>) -> JsonValue {
    match v {
        Some(secs) if secs.is_finite() && secs >= 0.0 => {
            JsonValue::Float((secs * 1000.0).round() / 1000.0)
        }
        _ => JsonValue::Null,
    }
}

fn opt_rounded_db(v: Option<f64>) -> JsonValue {
    opt_rounded_2(v)
}

fn opt_rounded_1(v: Option<f64>) -> JsonValue {
    match v {
        Some(x) if x.is_finite() => JsonValue::Float((x * 10.0).round() / 10.0),
        _ => JsonValue::Null,
    }
}

fn opt_rounded_2(v: Option<f64>) -> JsonValue {
    match v {
        Some(x) if x.is_finite() => JsonValue::Float((x * 100.0).round() / 100.0),
        _ => JsonValue::Null,
    }
}

fn opt_rounded_3(v: Option<f64>) -> JsonValue {
    match v {
        Some(x) if x.is_finite() => JsonValue::Float((x * 1000.0).round() / 1000.0),
        _ => JsonValue::Null,
    }
}

fn opt_rounded_4(v: Option<f64>) -> JsonValue {
    match v {
        Some(x) if x.is_finite() => JsonValue::Float((x * 10_000.0).round() / 10_000.0),
        _ => JsonValue::Null,
    }
}

fn opt_rounded_5(v: Option<f64>) -> JsonValue {
    match v {
        Some(x) if x.is_finite() => JsonValue::Float((x * 100_000.0).round() / 100_000.0),
        _ => JsonValue::Null,
    }
}

/// Generate a cryptographically random 256-bit (64-lowercase-hex-char) secret token.
/// Fails closed if the OS CSPRNG is unavailable.
pub fn generate_random_hex_32() -> Result<String, String> {
    let mut bytes = [0u8; 32];
    fill_random_bytes(&mut bytes)?;
    let mut hex = String::with_capacity(64);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    Ok(hex)
}

#[cfg(windows)]
fn fill_random_bytes(dst: &mut [u8]) -> Result<(), String> {
    #[link(name = "bcrypt")]
    unsafe extern "system" {
        fn BCryptGenRandom(
            h_algorithm: *mut std::ffi::c_void,
            pb_buffer: *mut u8,
            cb_buffer: u32,
            dw_flags: u32,
        ) -> i32;
    }
    const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 0x0000_0002;
    let status = unsafe {
        BCryptGenRandom(
            std::ptr::null_mut(),
            dst.as_mut_ptr(),
            dst.len() as u32,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    if status != 0 {
        return Err(format!(
            "OS CSPRNG (BCryptGenRandom) failed with NTSTATUS 0x{:08x}",
            status as u32
        ));
    }
    Ok(())
}

#[cfg(not(windows))]
fn fill_random_bytes(dst: &mut [u8]) -> Result<(), String> {
    use std::io::Read as _;
    let mut f = std::fs::File::open("/dev/urandom")
        .map_err(|e| format!("failed to open /dev/urandom: {e}"))?;
    f.read_exact(dst)
        .map_err(|e| format!("failed reading /dev/urandom: {e}"))?;
    Ok(())
}

pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Compute lowercase hex SHA-256 (FIPS 180-4, zero external dependencies).
///
/// Used to hash `ap_session` cookies before writing owner-only session-handoff files so raw
/// session secrets never touch disk across an in-place update restart.
pub fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a_2f98,
        0x7137_4491,
        0xb5c0_fbcf,
        0xe9b5_dba5,
        0x3956_c25b,
        0x59f1_11f1,
        0x923f_82a4,
        0xab1c_5ed5,
        0xd807_aa98,
        0x1283_5b01,
        0x2431_85be,
        0x550c_7dc3,
        0x72be_5d74,
        0x80de_b1fe,
        0x9bdc_06a7,
        0xc19b_f174,
        0xe49b_69c1,
        0xefbe_4786,
        0x0fc1_9dc6,
        0x240c_a1cc,
        0x2de9_2c6f,
        0x4a74_84aa,
        0x5cb0_a9dc,
        0x76f9_88da,
        0x983e_5152,
        0xa831_c66d,
        0xb003_27c8,
        0xbf59_7fc7,
        0xc6e0_0bf3,
        0xd5a7_9147,
        0x06ca_6351,
        0x1429_2967,
        0x27b7_0a85,
        0x2e1b_2138,
        0x4d2c_6dfc,
        0x5338_0d13,
        0x650a_7354,
        0x766a_0abb,
        0x81c2_c92e,
        0x9272_2c85,
        0xa2bf_e8a1,
        0xa81a_664b,
        0xc24b_8b70,
        0xc76c_51a3,
        0xd192_e819,
        0xd699_0624,
        0xf40e_3585,
        0x106a_a070,
        0x19a4_c116,
        0x1e37_6c08,
        0x2748_774c,
        0x34b0_bcb5,
        0x391c_0cb3,
        0x4ed8_aa4a,
        0x5b9c_ca4f,
        0x682e_6ff3,
        0x748f_82ee,
        0x78a5_636f,
        0x84c8_7814,
        0x8cc7_0208,
        0x90be_fffa,
        0xa450_6ceb,
        0xbef9_a3f7,
        0xc671_78f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut buf = Vec::with_capacity((data.len() + 9).div_ceil(64) * 64);
    buf.extend_from_slice(data);
    buf.push(0x80);
    while buf.len() % 64 != 56 {
        buf.push(0);
    }
    buf.extend_from_slice(&bit_len.to_be_bytes());

    let mut w = [0u32; 64];
    let (chunks, _) = buf.as_chunks::<64>();
    for chunk in chunks {
        for (i, slot) in w.iter_mut().take(16).enumerate() {
            *slot = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut hex = String::with_capacity(64);
    for word in h {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{word:08x}");
    }
    hex
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rapid_next_clicks_queue_without_overwriting_play_commands() {
        let ctrl = SharedControl::new(PathBuf::from(r"C:\Music"), "Test DAC");

        // PlayFile followed immediately by two Next clicks preserves all three in order.
        ctrl.submit_command(ControlCommand::PlayFile(PathBuf::from(r"C:\Music\01.flac")));
        ctrl.submit_command(ControlCommand::Next);
        ctrl.submit_command(ControlCommand::Next);

        assert_eq!(
            ctrl.take_pending_command(),
            Some(ControlCommand::PlayFile(PathBuf::from(r"C:\Music\01.flac")))
        );
        assert_eq!(ctrl.take_pending_command(), Some(ControlCommand::Next));
        assert_eq!(ctrl.take_pending_command(), Some(ControlCommand::Next));
        assert_eq!(ctrl.take_pending_command(), None);
    }

    #[test]
    fn absolute_command_supersedes_pending_next_clicks() {
        let ctrl = SharedControl::new(PathBuf::from(r"C:\Music"), "Test DAC");
        ctrl.submit_command(ControlCommand::Next);
        ctrl.submit_command(ControlCommand::Next);
        ctrl.submit_command(ControlCommand::Pause);

        assert_eq!(ctrl.take_pending_command(), Some(ControlCommand::Pause));
        assert_eq!(ctrl.take_pending_command(), None);
    }

    #[test]
    fn next_queue_is_bounded() {
        let ctrl = SharedControl::new(PathBuf::from(r"C:\Music"), "Test DAC");
        for _ in 0..(MAX_QUEUED_COMMANDS + 10) {
            ctrl.submit_command(ControlCommand::Next);
        }
        let mut count = 0;
        while ctrl.take_pending_command().is_some() {
            count += 1;
        }
        assert_eq!(count, MAX_QUEUED_COMMANDS);
    }

    #[test]
    fn track_peak_combines_known_and_dynamic_live_peak_and_resets_cleanly() {
        let ctrl = SharedControl::new(PathBuf::from(r"C:\Music"), "Test DAC");
        assert_eq!(ctrl.snapshot().current_peak, None);

        // Live stream with unknown up-front peak: None until non-zero audio arrives, then monotonic max.
        ctrl.set_playing(
            PlayModeLabel::StreamCapture,
            "TIDALPlayer.ex".to_string(),
            "44.1 kHz -> 352.8 kHz".to_string(),
        );
        assert_eq!(ctrl.snapshot().current_peak, None);

        // ~-6.02 dBFS (0.5 FS)
        ctrl.observe_output_peak_u32(1 << 30);
        assert_eq!(
            ctrl.snapshot().current_peak.as_deref(),
            Some("-6.02 dBFS (live DAC)")
        );
        // Quieter block does not lower the track maximum peak
        ctrl.observe_output_peak_u32(1 << 28);
        assert_eq!(
            ctrl.snapshot().current_peak.as_deref(),
            Some("-6.02 dBFS (live DAC)")
        );
        // Louder block (-0.00 dBFS = 2^31) raises it dynamically
        ctrl.observe_output_peak_u32(1 << 31);
        assert_eq!(
            ctrl.snapshot().current_peak.as_deref(),
            Some("+0.00 dBFS (live DAC)")
        );

        // New track resets live peak and shows known peak immediately
        ctrl.set_playing_with_decision_and_peak(
            PlayModeLabel::Random,
            "song.flac".to_string(),
            "24/96 -> 384".to_string(),
            None,
            Some("-0.85 dBFS (whole-track)".to_string()),
        );
        assert_eq!(
            ctrl.snapshot().current_peak.as_deref(),
            Some("-0.85 dBFS (whole-track)")
        );
        ctrl.observe_output_peak_u32(1 << 30);
        assert_eq!(
            ctrl.snapshot().current_peak.as_deref(),
            Some("-0.85 dBFS (whole-track) · Live DAC: -6.02 dBFS")
        );

        ctrl.set_paused("Paused");
        assert_eq!(ctrl.snapshot().current_peak, None);
    }

    #[test]
    fn login_nonces_expire_and_nonces_and_sessions_evict_at_16() {
        let ctrl = SharedControl::new(PathBuf::from(r"C:\Music"), "Test DAC");

        // Expired nonce must be rejected immediately.
        let expired = ctrl.issue_login_nonce_with_ttl(Duration::ZERO).unwrap();
        assert_eq!(
            ctrl.consume_login_nonce_and_create_session(&expired)
                .unwrap(),
            None
        );

        // Issuing 17 valid nonces evicts the 1st.
        let mut nonces = Vec::new();
        for _ in 0..(MAX_ACTIVE_LOGIN_NONCES + 1) {
            nonces.push(ctrl.issue_login_nonce().unwrap());
        }
        assert_eq!(
            ctrl.consume_login_nonce_and_create_session(&nonces[0])
                .unwrap(),
            None,
            "oldest nonce must be evicted once cap of 16 is exceeded"
        );
        assert!(
            ctrl.consume_login_nonce_and_create_session(&nonces[1])
                .unwrap()
                .is_some()
        );

        // Creating 17 sessions evicts the 1st.
        let mut sessions = Vec::new();
        for _ in 0..(MAX_ACTIVE_SESSIONS + 1) {
            let n = ctrl.issue_login_nonce().unwrap();
            sessions.push(
                ctrl.consume_login_nonce_and_create_session(&n)
                    .unwrap()
                    .unwrap(),
            );
        }
        assert!(
            !ctrl.verify_session_token(&sessions[0]),
            "oldest session must be evicted once cap of 16 is exceeded"
        );
        assert!(ctrl.verify_session_token(&sessions[MAX_ACTIVE_SESSIONS]));
    }

    #[test]
    fn track_position_and_duration_advance_clamp_sanitize_and_reset() {
        let ctrl = SharedControl::new(PathBuf::from(r"C:\Music"), "Test DAC");
        let idle = ctrl.snapshot();
        assert_eq!(idle.position_s, None);
        assert_eq!(idle.duration_s, None);
        let idle_json = ctrl.api_v1_status_json();
        assert_eq!(idle_json.get("position_s"), Some(&JsonValue::Null));
        assert_eq!(idle_json.get("duration_s"), Some(&JsonValue::Null));

        // Known duration with non-zero seek offset clamps at duration_s.
        ctrl.set_playing_with_timing(
            PlayModeLabel::UpnpRenderer,
            "seeked.flac".to_string(),
            "24/96".to_string(),
            None,
            None,
            None,
            0.02,
            Some(0.05),
        );
        let snap1 = ctrl.snapshot();
        assert_eq!(snap1.duration_s, Some(0.05));
        let p1 = snap1
            .position_s
            .expect("position_s must be Some while playing");
        assert!(
            (0.02..=0.05).contains(&p1),
            "unexpected initial position {p1}"
        );

        std::thread::sleep(Duration::from_millis(60));
        let snap2 = ctrl.snapshot();
        assert_eq!(
            snap2.position_s,
            Some(0.05),
            "position must clamp at duration_s"
        );

        // JSON rounds cleanly to millisecond precision.
        let status = ctrl.api_v1_status_json();
        assert_eq!(
            status.get("position_s").and_then(JsonValue::as_f64),
            Some(0.05)
        );
        assert_eq!(
            status.get("duration_s").and_then(JsonValue::as_f64),
            Some(0.05)
        );

        // Negative / NaN / infinite inputs sanitize cleanly; unknown duration stays None.
        ctrl.set_playing_with_timing(
            PlayModeLabel::StreamCapture,
            "live".to_string(),
            "16/44.1".to_string(),
            None,
            None,
            None,
            f64::NAN,
            Some(-1.0),
        );
        let live = ctrl.snapshot();
        assert_eq!(live.duration_s, None);
        assert!(live.position_s.is_some_and(|p| p >= 0.0 && p.is_finite()));

        ctrl.set_playing_with_timing(
            PlayModeLabel::Random,
            "inf.flac".to_string(),
            "16/44.1".to_string(),
            None,
            None,
            None,
            f64::INFINITY,
            Some(f64::INFINITY),
        );
        let inf = ctrl.snapshot();
        assert_eq!(inf.duration_s, None);
        assert!(inf.position_s.is_some_and(|p| p >= 0.0 && p.is_finite()));

        ctrl.set_paused("Paused");
        let paused = ctrl.snapshot();
        assert_eq!(paused.position_s, None);
        assert_eq!(paused.duration_s, None);
    }

    #[test]
    fn rich_status_fields_pause_resume_and_signed_peak_dbfs() {
        let ctrl = SharedControl::new(PathBuf::from(r"C:\Music"), "Test DAC");
        let meta = CurrentTrackMeta {
            title: Some("So What".to_string()),
            artist: Some("Miles Davis".to_string()),
            album: Some("Kind of Blue".to_string()),
            track_no: Some(1),
            year: Some(1959),
        };
        let fmt = CurrentFormatInfo {
            src_bits: 24,
            src_rate: 192_000,
            internal_rate: 384_000,
            out_rate: 384_000,
            out_bits: 24,
            output: "WASAPI Exclusive".to_string(),
            exclusive: true,
            filter: Some("sinc-mp-long".to_string()),
            wire: Some("Int32".to_string()),
        };
        let track_path = PathBuf::from(r"C:\Music\01.flac");
        ctrl.set_playing_rich(
            PlayModeLabel::Sequential,
            track_path.display().to_string(),
            Some(track_path.clone()),
            Some(meta.clone()),
            "24/192000 Hz -> 384000 Hz f64".to_string(),
            Some(fmt),
            None,
            Some("-1.25 dBFS (exact-M)".to_string()),
            Some(-1.254),
            Some("exact-M".to_string()),
            12.345,
            Some(300.0),
        );
        ctrl.set_queue(QueueSnapshot {
            order: "sequential".to_string(),
            folder: PathBuf::from(r"C:\Music"),
            current_index: 0,
            paths: vec![track_path.clone()],
            current_meta: Some(meta.clone()),
        });

        let st = ctrl.api_v1_status_json();
        assert_eq!(
            st.get("current_meta")
                .and_then(|m| m.get("title"))
                .and_then(JsonValue::as_str),
            Some("So What")
        );
        assert_eq!(
            st.get("current_meta")
                .and_then(|m| m.get("year"))
                .and_then(JsonValue::as_u64),
            Some(1959)
        );
        assert_eq!(
            st.get("format")
                .and_then(|f| f.get("src_rate"))
                .and_then(JsonValue::as_u64),
            Some(192_000)
        );
        assert_eq!(
            st.get("format")
                .and_then(|f| f.get("exclusive"))
                .and_then(JsonValue::as_bool),
            Some(true)
        );
        assert_eq!(
            st.get("peak")
                .and_then(|p| p.get("dbfs"))
                .and_then(JsonValue::as_f64),
            Some(-1.25)
        );
        assert_eq!(
            st.get("peak")
                .and_then(|p| p.get("source"))
                .and_then(JsonValue::as_str),
            Some("exact-M")
        );
        assert_eq!(st.get("paused_track"), Some(&JsonValue::Null));
        assert_eq!(st.get("resume_position_s"), Some(&JsonValue::Null));

        // Pause with resume preserves paused_track, resume_position_s, meta, art path, and queue.
        ctrl.set_paused_with_resume(
            "Paused",
            Some(track_path.display().to_string()),
            Some(track_path.clone()),
            Some(meta),
            Some(42.5),
        );
        let pst = ctrl.api_v1_status_json();
        assert_eq!(pst.get("current_track"), Some(&JsonValue::Null));
        assert_eq!(pst.get("format"), Some(&JsonValue::Null));
        assert_eq!(pst.get("peak"), Some(&JsonValue::Null));
        assert_eq!(
            pst.get("paused_track").and_then(JsonValue::as_str),
            Some(r"C:\Music\01.flac")
        );
        assert_eq!(
            pst.get("resume_position_s").and_then(JsonValue::as_f64),
            Some(42.5)
        );
        assert_eq!(ctrl.current_art_path(), Some(track_path));
        assert_eq!(ctrl.queue_state().paths.len(), 1);

        // Plain set_paused clears all retained fields and queue.
        ctrl.set_paused("Stopped");
        let cst = ctrl.api_v1_status_json();
        assert_eq!(cst.get("paused_track"), Some(&JsonValue::Null));
        assert_eq!(cst.get("resume_position_s"), Some(&JsonValue::Null));
        assert_eq!(cst.get("current_meta"), Some(&JsonValue::Null));
        assert_eq!(ctrl.current_art_path(), None);
        assert!(ctrl.queue_state().paths.is_empty());
    }
}
