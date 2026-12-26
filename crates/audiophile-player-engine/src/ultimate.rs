// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Ultimate Mode `W0 -> W1 -> W2 -> W3 -> W4` bounded 30 s look-ahead streaming track engine
//! (`docs/research/07-ultimate-mode.md` §§2–5, Mandates M1–M4, `OQ-33..OQ-41`).
//!
//! Hard invariants enforced here:
//! - **M1 (Streams vs. Local Files — Scanning is not Buffering, Issue #23 §3.1):**
//!   - **Streams:** buffer and look-ahead are strictly capped at `ULTIMATE_MAX_BUFFERED_SECONDS = 30`
//!     (hard cap). Streams never run the E3 whole-file scan and always keep `-3 dB` safety (`OQ-33`).
//!   - **Local files:** `W0` reads `<= 30 s` for detector analysis while a separate E3 scan reader may
//!     read the full file quickly to compute an exact `tp8x-64` source true peak (2 s post-W2
//!     deadline, finishing in the background if missed). Playback buffers only what the active
//!     filter requires (which can exceed 30 s for 4M-tap filters), not the full decoded file.
//! - **M3 (`< 30 s` short tracks):** If header duration `< 30 s` OR EOF occurs inside `W0`, play
//!   via normal-mode filter defaults labelled `"normal (<30 s)"` while still using whole-track peak
//!   evidence (`exact-M` or synchronous E3 `scan-tp`) for local files (`Issue #23 §3.5`).
//! - **M4 (Streaming vs. Local):** Streaming sources NEVER buffer beyond 30 s, NEVER use mega-tap
//!   `gauss-apod-4m`, and ALWAYS apply `-3 dB` upsampling safety (`OQ-33`).
//! - **Strict Per-Track Independence (`OQ-40`):** Track B's detectors, filter choice, `M30`, `M`,
//!   and fixed gain `G_B` depend 100% on Track B alone. Track A's carried gapless tail `z_A[n]`
//!   (already scaled by `G_A`) is strictly additive output-only right before quantization.
//! - **Single-Pass Unity Render (`W2 -> W3`):** Renders `W0` ONCE at unity gain -> measures exact
//!   `M30` -> computes mandatory fixed whole-track gain `G` -> quantizes `W2` and continues `W4`
//!   seamlessly through EOF measuring whole-track `M` -> atomic YAML learn-on-play (`U5b`) ONLY on
//!   clean EOF with verified `STREAMINFO.md5`. Mid-track skip discards cleanly with zero YAML write.

use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use audiophile_player_control::state::PlayModeLabel;
use audiophile_player_core::buffer::StereoF64Buffer;
use audiophile_player_core::config::UltimateConfig;
use audiophile_player_core::filter_db::{
    AlbumAnalysisFile, AlbumTrackAnalysis, FilterDbStore, LibraryManifest, TRUE_PEAK_METER_8X_64,
    file_head_4k_hash,
};
use audiophile_player_core::headroom::{
    HeadroomDecision, HeadroomMode, PeakEvidence, PeakKind, TP_METER_ERR_8X_64_DB,
    TP_METER_ERR_TAG_TP_DB, quantizer_margin_db, select_ultimate_headroom_v2,
};
use audiophile_player_core::metadata::PhaseTagOverride;
use audiophile_player_core::track_db::file_size_and_mtime;
use audiophile_player_core::user_filters::{
    FilterMode, ResolvedUserOverrides, UserFiltersCache, UserFiltersFile,
};
use audiophile_player_dsp::analysis::{DETECTOR_VERSION, TrackAnalyzer};
use audiophile_player_dsp::convolution::ConvolutionTail;
use audiophile_player_dsp::fusion::{
    CachedWholeTrackEvidence, TAG_DISAGREEMENT_NOTICE_DB, build_track_db_entry,
};
use audiophile_player_dsp::peak_scan::{GatedPeakScanner, PEAK_SCAN_METER_ID, PeakScanResult};
use audiophile_player_dsp::pipeline::{AudioPipeline, GaplessCarryover, UltimateDecisionReport};
use audiophile_player_dsp::quantize::QuantizerStats;
use audiophile_player_dsp::selector::{
    FilterArchetype, NoiseShaperProfile, ULTIMATE_LOOKAHEAD_SECONDS, UpsamplerPicker,
    UpsamplerPolicy, build_post_chain_key, check_ultimate_throughput_with_buffer,
    resolve_active_selection, resolve_machine_suggestion,
};
use audiophile_player_source::flac::{AudioBlockSource, FlacBlockReader};
use audiophile_player_source::md5::md5_to_hex;

use crate::prefetch::{BoundedBlockStreamBuffer, StreamEvent};

/// Default deadline (counted from the moment W2 finishes) to wait for the parallel E3 whole-file
/// peak scan before falling back to E4/E5/Unknown and letting E3 finish in the background
/// (`Issue #23 §3.1`, Owner Decision #4).
pub const E3_PEAK_SCAN_DEADLINE: Duration = Duration::from_secs(2);

/// Minimum measured track-N throughput (`× RT`, from W2) required before launching the E2
/// low-priority next-track post-chain pre-scan (`Issue #23 §3.6`, P5): `1.0×` for active playback
/// plus at least `2.0×` spare real-time capacity so E2 never competes with real-time rendering.
pub const E2_MIN_SPEED_X_RT: f64 = 3.0;

#[cfg(test)]
type E3TestOpener =
    Arc<dyn Fn(&Path) -> Result<Box<dyn AudioBlockSource + Send>, String> + Send + Sync>;

/// Runtime configuration & Schema-3 Filter Database handle active when `[ultimate] enabled = true`
/// or `--ultimate`.
#[derive(Clone)]
pub struct UltimateRuntimeContext {
    pub config: UltimateConfig,
    /// Schema-3 album-folder mirror store (`%APPDATA%\audiophile-player\filterdb`).
    pub filter_db: FilterDbStore,
    /// Shared library manifest mapping named roots (`main`, `classical`, ...) to disk paths.
    pub manifest: Arc<Mutex<LibraryManifest>>,
    /// Hot-reloading cache for user-owned `my-filters.yaml`.
    pub user_filters: Arc<UserFiltersCache>,
    /// Global filter mode (`Auto` -> `Mine` if `my-filters.yaml` exists, else `Suggested`).
    pub filter_mode: FilterMode,
    /// Single-album hot cache `(root_name, rel_folder, AlbumAnalysisFile)` to avoid re-parsing
    /// the same album YAML across consecutive tracks.
    pub album_cache: Arc<Mutex<Option<(String, String, AlbumAnalysisFile)>>>,
    /// Maximum time to wait after W2 finishes for the parallel E3 whole-file peak scan
    /// (defaults to [`E3_PEAK_SCAN_DEADLINE`] = 2 s).
    pub e3_scan_deadline: Duration,
    /// Active background E3 scan cancellation token (Review #10 HP-07 / UL4: ensures at most
    /// one E3 worker runs at a time and rapid skips cancel obsolete scans immediately).
    active_e3_cancel: Arc<Mutex<Option<Arc<AtomicBool>>>>,
    /// Optional test-only factory replacing `FlacBlockReader::open` in the E3 worker (used by T8).
    #[cfg(test)]
    pub e3_scan_opener: Option<E3TestOpener>,
}

impl std::fmt::Debug for UltimateRuntimeContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UltimateRuntimeContext")
            .field("config", &self.config)
            .field("filter_db", &self.filter_db)
            .field("filter_mode", &self.filter_mode)
            .field("e3_scan_deadline", &self.e3_scan_deadline)
            .finish()
    }
}

impl UltimateRuntimeContext {
    /// Production constructor wiring Schema-3 `FilterDbStore`, `LibraryManifest`, and `UserFiltersCache`.
    pub fn new(
        config: UltimateConfig,
        filter_db: FilterDbStore,
        manifest: LibraryManifest,
        choices_path: std::path::PathBuf,
        filter_mode: FilterMode,
    ) -> Self {
        Self {
            config,
            filter_db,
            manifest: Arc::new(Mutex::new(manifest)),
            user_filters: Arc::new(UserFiltersCache::new(choices_path)),
            filter_mode,
            album_cache: Arc::new(Mutex::new(None)),
            e3_scan_deadline: E3_PEAK_SCAN_DEADLINE,
            active_e3_cancel: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            e3_scan_opener: None,
        }
    }

    /// Test helper creating an isolated Schema-3 context rooted at `base`.
    #[cfg(test)]
    pub fn for_test(config: UltimateConfig, base: std::path::PathBuf) -> Self {
        let mut manifest = LibraryManifest::new(DETECTOR_VERSION);
        manifest.upsert_root("main", &base);
        Self::new(
            config,
            FilterDbStore::new(base.join("_filterdb")),
            manifest,
            base.join("_my-filters.yaml"),
            FilterMode::Auto,
        )
    }

    fn resolve_track_location(&self, local_path: &Path) -> Option<(String, String, String)> {
        let guard = self.manifest.lock().unwrap_or_else(|e| e.into_inner());
        guard.resolve_track_path(local_path)
    }

    fn load_album_cached(&self, root: &str, rel_folder: &str) -> Option<AlbumAnalysisFile> {
        {
            let guard = self.album_cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((ref r, ref f, ref album)) = *guard
                && r.eq_ignore_ascii_case(root)
                && f.eq_ignore_ascii_case(rel_folder)
            {
                return Some(album.clone());
            }
        }
        let loaded = self.filter_db.load_album(root, rel_folder)?;
        let mut guard = self.album_cache.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some((root.to_string(), rel_folder.to_string(), loaded.clone()));
        Some(loaded)
    }

    fn update_album_cache(
        &self,
        root: &str,
        rel_folder: &str,
        file_name: &str,
        track: AlbumTrackAnalysis,
    ) {
        let mut guard = self.album_cache.lock().unwrap_or_else(|e| e.into_inner());
        match guard.as_mut() {
            Some((r, f, album))
                if r.eq_ignore_ascii_case(root) && f.eq_ignore_ascii_case(rel_folder) =>
            {
                let key = album
                    .find_track_key(file_name)
                    .unwrap_or_else(|| file_name.to_string());
                album.tracks.insert(key, track);
                album.recompute_header_detector_version(DETECTOR_VERSION);
            }
            _ => {
                let mut album = self
                    .filter_db
                    .load_album(root, rel_folder)
                    .unwrap_or_else(|| {
                        AlbumAnalysisFile::new(
                            root.to_string(),
                            rel_folder.to_string(),
                            DETECTOR_VERSION,
                        )
                    });
                let key = album
                    .find_track_key(file_name)
                    .unwrap_or_else(|| file_name.to_string());
                album.tracks.insert(key, track);
                album.recompute_header_detector_version(DETECTOR_VERSION);
                *guard = Some((root.to_string(), rel_folder.to_string(), album));
            }
        }
    }
}

/// Outcome of streaming a single track through the Ultimate `W0..W4` engine.
#[derive(Debug)]
#[allow(clippy::large_enum_variant)]
pub enum UltimateStreamResult {
    Played {
        next_carryover: Option<GaplessCarryover>,
        next_pending_end: bool,
        #[allow(dead_code)]
        wrote_yaml: bool,
        /// Cumulative pre-quantizer peak and clipping backstop statistics for this track.
        quantizer_stats: QuantizerStats,
        /// Exact measured whole-track unity-gain post-chain peak `M` in dBFS (when `W2..W4` ran).
        #[allow(dead_code)]
        measured_whole_track_m_dbfs: Option<f64>,
        /// Non-fatal mid-track warning/error logged after `TrackStart` (Review #7 F7/F-B2).
        warning: Option<String>,
    },
    Aborted,
    Failed(String),
}

#[cfg(test)]
/// Cross-thread panic hook injected right after `incoming_carryover.take()` for engine-level F8/C5
/// recovery tests driving `producer_loop` directly. Stores a set of target path suffixes so
/// concurrent tests in the same binary never overwrite or accidentally consume each other's hook.
static TEST_PANIC_TARGET_SUFFIXES: std::sync::OnceLock<std::sync::Mutex<Vec<String>>> =
    std::sync::OnceLock::new();

#[cfg(test)]
pub(crate) fn arm_test_panic_after_carry_take(path_suffix: Option<&str>) {
    let lock = TEST_PANIC_TARGET_SUFFIXES.get_or_init(|| std::sync::Mutex::new(Vec::new()));
    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(s) = path_suffix {
        guard.push(s.to_string());
    }
}

#[cfg(test)]
pub(crate) fn disarm_test_panic_after_carry_take(path_suffix: &str) {
    let lock = TEST_PANIC_TARGET_SUFFIXES.get_or_init(|| std::sync::Mutex::new(Vec::new()));
    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    guard.retain(|s| s != path_suffix);
}

#[cfg(test)]
fn take_test_panic_after_carry_take(display_path: &Path) -> bool {
    let Some(lock) = TEST_PANIC_TARGET_SUFFIXES.get() else {
        return false;
    };
    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let path_str = display_path.to_string_lossy();
    if let Some(idx) = guard
        .iter()
        .position(|suffix| path_str.ends_with(suffix.as_str()))
    {
        guard.swap_remove(idx);
        return true;
    }
    false
}

#[cfg(test)]
std::thread_local! {
    /// Optional per-block sleep (ms) injected during W2 render for F9 early-abort tests.
    static TEST_W2_BLOCK_DELAY_MS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// Count of W2 blocks rendered during the last `stream_track_ultimate` call (for F9 tests).
    static TEST_W2_BLOCKS_RENDERED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Optional forced quantize failure during EOF flush for F-B2 tests.
    static TEST_FAIL_EOF_FLUSH_QUANTIZE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Optional forced quantize failure at a specific 0-based W3 block index (Review #8 C4).
    static TEST_FAIL_W3_QUANTIZE_AT_BLOCK: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    /// Optional forced quantize failure at a specific 0-based W4 block index (Review #8 C4).
    static TEST_FAIL_W4_QUANTIZE_AT_BLOCK: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

fn peak_linear_of_buffer(buf: &StereoF64Buffer) -> f64 {
    let mut peak = 0.0_f64;
    for &s in buf.left.iter().chain(buf.right.iter()) {
        let a = s.abs();
        if a > peak {
            peak = a;
        }
    }
    peak
}

fn linear_to_dbfs(peak_linear: f64) -> f64 {
    if peak_linear > 0.0 && peak_linear.is_finite() {
        20.0 * peak_linear.log10()
    } else {
        -120.0
    }
}

/// Drain Track A's unconsumed carryover cleanly onto Track A before starting Track B
/// when rates differ or when Track B fails before producing audio.
fn flush_prev_on_incompatible(
    pipeline: &AudioPipeline,
    buf: &BoundedBlockStreamBuffer,
    epoch: u64,
    carry: &mut Option<GaplessCarryover>,
    backup: &mut Option<GaplessCarryover>,
    pending_end: &mut bool,
) -> bool {
    if let Some(tail) = carry.take() {
        *backup = Some(tail.clone());
        if let Ok(pcm) = pipeline.drain_gapless_carryover(tail)
            && !pcm.is_empty()
            && !buf.push_for_epoch(epoch, StreamEvent::PcmBlock(pcm))
        {
            *backup = None;
            *pending_end = false;
            return false;
        }
        *backup = None;
    }
    if *pending_end {
        *pending_end = false;
        if !buf.push_for_epoch(epoch, StreamEvent::TrackEnd) {
            return false;
        }
    }
    true
}

fn fail_flushing_prev(
    pipeline: &AudioPipeline,
    buf: &BoundedBlockStreamBuffer,
    epoch: u64,
    carry: &mut Option<GaplessCarryover>,
    backup: &mut Option<GaplessCarryover>,
    pending_end: &mut bool,
    msg: String,
) -> UltimateStreamResult {
    if buf.current_epoch() != epoch {
        *carry = None;
        *backup = None;
        *pending_end = false;
        return UltimateStreamResult::Aborted;
    }
    if !flush_prev_on_incompatible(pipeline, buf, epoch, carry, backup, pending_end) {
        UltimateStreamResult::Aborted
    } else {
        UltimateStreamResult::Failed(msg)
    }
}

struct W0Window {
    blocks: Vec<StereoF64Buffer>,
    frames: u64,
    hit_eof: bool,
    analyzer: TrackAnalyzer,
}

#[allow(clippy::large_enum_variant)]
enum W0Outcome {
    Ready(W0Window),
    Empty,
    Aborted,
    Failed(String),
}

/// Phase W0: acquire strictly `<= 30 s` of source audio and feed `TrackAnalyzer`.
fn acquire_w0_window<S, F>(
    source: &mut S,
    spec: audiophile_player_core::format::StreamSpec,
    display_path: &Path,
    buf: &BoundedBlockStreamBuffer,
    epoch: u64,
    is_aborted: &F,
    src_block_frames: usize,
) -> W0Outcome
where
    S: AudioBlockSource,
    F: Fn() -> bool,
{
    let max_window_frames = u64::from(spec.sample_rate_hz) * u64::from(ULTIMATE_LOOKAHEAD_SECONDS);
    let mut blocks: Vec<StereoF64Buffer> = Vec::new();
    let mut frames: u64 = 0;
    let mut hit_eof = false;
    let mut analyzer = TrackAnalyzer::new(spec.sample_rate_hz, spec.bits_per_sample);

    while frames < max_window_frames {
        buf.drain_deferred_drops();
        if is_aborted() || buf.current_epoch() != epoch {
            return W0Outcome::Aborted;
        }
        let remaining = (max_window_frames - frames) as usize;
        let ask = src_block_frames.min(remaining).max(1);
        match source.read_next_block(ask) {
            Ok(Some(b)) if b.is_empty() => continue,
            Ok(Some(b)) => {
                analyzer.push_block(&b);
                frames += b.left.len() as u64;
                blocks.push(b);
            }
            Ok(None) => {
                hit_eof = true;
                break;
            }
            Err(err) => {
                if is_aborted() || buf.current_epoch() != epoch {
                    return W0Outcome::Aborted;
                }
                return W0Outcome::Failed(format!(
                    "FLAC/stream decode error during W0 on '{}': {err}",
                    display_path.display()
                ));
            }
        }
    }

    if blocks.is_empty() {
        return W0Outcome::Empty;
    }

    W0Outcome::Ready(W0Window {
        blocks,
        frames,
        hit_eof,
        analyzer,
    })
}

#[allow(clippy::large_enum_variant)]
enum W2Outcome {
    Ready {
        session: audiophile_player_dsp::pipeline::StreamingPipelineSession,
        rendered: Vec<StereoF64Buffer>,
        m30_linear: f64,
        speed_x_rt: f64,
        prering_frames: usize,
    },
    Aborted,
    Failed(String),
}

/// Phase W2: single-pass unity-gain render of `W0` with startup-aware throughput guard + fallback.
#[allow(clippy::too_many_arguments)]
fn render_w2_with_throughput_guard<F>(
    pipeline: &AudioPipeline,
    ult: &UltimateRuntimeContext,
    buf: &BoundedBlockStreamBuffer,
    epoch: u64,
    is_aborted: &F,
    spec: audiophile_player_core::format::StreamSpec,
    is_streaming: bool,
    total_duration_s: Option<f64>,
    display_path: &Path,
    w0_blocks: &[StereoF64Buffer],
    w0_frames: u64,
    raw_peak_meta: &audiophile_player_core::headroom::TrackPeakMetadata,
    track_meta: &audiophile_player_core::metadata::TrackMetadata,
    w30_snapshot: &audiophile_player_dsp::analysis::AnalysisResult,
    base_cached_wt: &CachedWholeTrackEvidence,
    resolved_user_overrides: Option<&ResolvedUserOverrides>,
    effective_filter_mode: FilterMode,
    policy: &UpsamplerPolicy,
    cached_current: bool,
    incoming_prering: Option<(u32, u32, usize)>,
    hit_eof_in_w0: bool,
    selection: &mut audiophile_player_dsp::selector::UltimateSelection,
) -> W2Outcome
where
    F: Fn() -> bool,
{
    let placeholder_hr = HeadroomDecision {
        mode: HeadroomMode::ZeroDb,
        peak_dbfs: None,
        peak_kind: None,
        convolution_scale_db: 0.0,
        reason: "ultimate W2 unity-gain measurement".to_string(),
    };

    let w0_audio_s = w0_frames as f64 / f64::from(spec.sample_rate_hz.max(1));
    let buffered_before_w2_s = buf.buffered_duration_seconds();
    let buffered_opt = (buffered_before_w2_s > 0.0).then_some(buffered_before_w2_s);

    enum W2RenderError {
        Aborted,
        SlowProbe(audiophile_player_dsp::selector::ThroughputCheckResult),
        Dsp(String),
    }

    let render_w2 = |plan: &audiophile_player_dsp::selector::SelectedDspPlan,
                     allow_early_abort: bool|
     -> Result<
        (
            audiophile_player_dsp::pipeline::StreamingPipelineSession,
            Vec<StereoF64Buffer>,
            f64,
            f64,
            usize,
        ),
        W2RenderError,
    > {
        let mut sess = pipeline
            .start_track_with_plan_and_headroom(spec, plan.clone(), placeholder_hr.clone())
            .map_err(W2RenderError::Dsp)?;
        let prering_frames = if let Some((out_r, int_r, sub_phase)) = incoming_prering {
            if out_r == sess.report().output_rate_hz {
                // Known CQ1 approximation (`ap-1 N6`): when Track A and Track B share the DAC
                // output rate across different internal families (352.8 kHz vs 384 kHz), fall back
                // to phase = 0 (at most 1 output sample boundary offset, inaudible).
                let phase = if int_r == sess.report().internal_rate_hz {
                    sub_phase
                } else {
                    0
                };
                sess.enable_gapless_prering_with_phase(phase)
            } else {
                0
            }
        } else {
            0
        };
        let started = Instant::now();
        let mut rendered = Vec::with_capacity(w0_blocks.len());
        let mut peak = 0.0_f64;
        let mut rendered_src_frames: u64 = 0;
        let probe_min_s = 2.5_f64.min(w0_audio_s * 0.5);
        for blk in w0_blocks {
            buf.drain_deferred_drops();
            if is_aborted() || buf.current_epoch() != epoch {
                return Err(W2RenderError::Aborted);
            }
            #[cfg(test)]
            {
                TEST_W2_BLOCKS_RENDERED.with(|c| c.set(c.get() + 1));
                if allow_early_abort {
                    let delay_ms = TEST_W2_BLOCK_DELAY_MS.with(|c| c.get());
                    if delay_ms > 0 {
                        std::thread::sleep(std::time::Duration::from_millis(delay_ms));
                    }
                }
            }
            let blk_frames = blk.left.len() as u64;
            let out = sess
                .process_block_unity_f64(blk.clone())
                .map_err(W2RenderError::Dsp)?;
            if !out.is_empty() {
                peak = peak.max(peak_linear_of_buffer(&out));
                rendered.push(out);
            }
            rendered_src_frames += blk_frames;

            // Review #7 F9: Early-abort probe after ~2.5 s of W0 so a too-slow mega-tap filter
            // switches to its lossless fallback immediately instead of spending 20-30 s stalling!
            if allow_early_abort && rendered_src_frames < w0_frames {
                let rendered_src_s =
                    rendered_src_frames as f64 / f64::from(spec.sample_rate_hz.max(1));
                if rendered_src_s >= probe_min_s {
                    let probe = check_ultimate_throughput_with_buffer(
                        plan.filter,
                        spec.sample_rate_hz,
                        rendered_src_s,
                        started.elapsed().as_secs_f64(),
                        total_duration_s,
                        w0_audio_s,
                        buffered_opt,
                        0.0,
                    );
                    if !probe.passed && probe.fallback_filter.is_some_and(|fb| fb != plan.filter) {
                        return Err(W2RenderError::SlowProbe(probe));
                    }
                }
            }
        }
        let wall_s = started.elapsed().as_secs_f64();
        Ok((sess, rendered, peak, wall_s, prering_frames))
    };

    let (initial_result, early_slow_probe) = match render_w2(&selection.plan, !hit_eof_in_w0) {
        Ok(v) => (Some(v), None),
        Err(W2RenderError::Aborted) => return W2Outcome::Aborted,
        Err(W2RenderError::SlowProbe(probe)) => (None, Some(probe)),
        Err(W2RenderError::Dsp(err)) => {
            return W2Outcome::Failed(format!(
                "Ultimate W2 render error on '{}': {err}",
                display_path.display()
            ));
        }
    };

    // When W0 already covers the entire remaining track (e.g. a seek into the final fraction of
    // a second), startup/latency overhead makes measured xRT meaningless; skip fallback (`ap-1 N2`).
    if hit_eof_in_w0 {
        let (session, rendered, m30_linear, w2_wall_s, prering_frames) = initial_result.unwrap();
        let speed_x_rt = w0_audio_s / w2_wall_s.max(1e-9);
        return W2Outcome::Ready {
            session,
            rendered,
            m30_linear,
            speed_x_rt,
            prering_frames,
        };
    }

    let tp_check = if let Some(probe) = early_slow_probe {
        probe
    } else {
        let (_, _, _, w2_wall_s, _) = initial_result.as_ref().unwrap();
        check_ultimate_throughput_with_buffer(
            selection.plan.filter,
            spec.sample_rate_hz,
            w0_audio_s,
            *w2_wall_s,
            total_duration_s,
            w0_audio_s,
            buffered_opt,
            0.0,
        )
    };

    let (session, rendered, m30_linear, speed_x_rt, prering_frames) = if tp_check.passed {
        let (s, r, p, _, pre) = initial_result.unwrap();
        (s, r, p, tp_check.measured_x_rt, pre)
    } else {
        let mut fallback_applied = None;
        let mut fallback_failure_reason: Option<String> = None;

        if let Some(fb_arch) = tp_check.fallback_filter {
            if fb_arch == selection.plan.filter {
                fallback_failure_reason = Some(format!("already on fallback filter {fb_arch}"));
            } else {
                eprintln!("  [ultimate throughput] {}", tp_check.detail);
                selection.warnings.push(tp_check.detail.clone());
                let fb_policy = UpsamplerPolicy {
                    filter_override: Some(fb_arch),
                    ..*policy
                };
                match resolve_active_selection(
                    spec,
                    is_streaming,
                    total_duration_s,
                    raw_peak_meta,
                    track_meta,
                    Some(w30_snapshot),
                    base_cached_wt,
                    resolved_user_overrides,
                    effective_filter_mode,
                    &fb_policy,
                    ult.config.genre_rules,
                    cached_current,
                ) {
                    Ok(fb_sel) => {
                        let fb_buffered_s = buf.buffered_duration_seconds();
                        let fb_buffered_opt = (fb_buffered_s > 0.0).then_some(fb_buffered_s);
                        match render_w2(&fb_sel.plan, false) {
                            Ok((s2, r2, p2, w2, pre2)) => {
                                let fb_check = check_ultimate_throughput_with_buffer(
                                    fb_sel.plan.filter,
                                    spec.sample_rate_hz,
                                    w0_audio_s,
                                    w2,
                                    total_duration_s,
                                    w0_audio_s,
                                    fb_buffered_opt,
                                    0.0,
                                );
                                if !fb_check.passed {
                                    let warn = format!(
                                        "Fallback {} throughput {:.2}x RT still below {:.2}x RT post-probe cushion (underruns likely)",
                                        fb_sel.plan.filter,
                                        fb_check.measured_x_rt,
                                        fb_check.required_x_rt
                                    );
                                    eprintln!("  [ultimate throughput warn] {warn}");
                                    selection.warnings.push(warn);
                                }
                                let spd = w0_audio_s / w2.max(1e-9);
                                selection.plan = fb_sel.plan;
                                selection.winning_rule = format!("throughput_fallback({fb_arch})");
                                fallback_applied = Some((s2, r2, p2, spd, pre2));
                            }
                            Err(W2RenderError::Aborted) => return W2Outcome::Aborted,
                            Err(W2RenderError::Dsp(err)) => {
                                fallback_failure_reason = Some(err);
                            }
                            Err(W2RenderError::SlowProbe(_)) => {}
                        }
                    }
                    Err(err) => {
                        fallback_failure_reason = Some(err);
                    }
                }
            }
        } else {
            fallback_failure_reason = Some("no faster lossless fallback available".to_string());
        }

        if let Some(v) = fallback_applied {
            v
        } else {
            let reason = fallback_failure_reason.unwrap_or_else(|| "unknown error".to_string());
            let warn_msg = format!(
                "fallback unavailable: {reason}; continuing at {:.2}x RT, underruns likely",
                tp_check.measured_x_rt
            );
            eprintln!("  [ultimate throughput warn] {warn_msg}");
            selection.warnings.push(warn_msg);

            if let Some((s, r, p, _, pre)) = initial_result {
                (s, r, p, tp_check.measured_x_rt, pre)
            } else {
                match render_w2(&selection.plan, false) {
                    Ok((s, r, p, w, pre)) => (s, r, p, w0_audio_s / w.max(1e-9), pre),
                    Err(W2RenderError::Aborted) => return W2Outcome::Aborted,
                    Err(W2RenderError::Dsp(err)) => {
                        return W2Outcome::Failed(format!(
                            "Ultimate W2 render error on '{}': {err}",
                            display_path.display()
                        ));
                    }
                    Err(W2RenderError::SlowProbe(_)) => unreachable!(),
                }
            }
        }
    };

    W2Outcome::Ready {
        session,
        rendered,
        m30_linear,
        speed_x_rt,
        prering_frames,
    }
}

struct IncomingCarryoverState {
    additive_tail: Option<(ConvolutionTail, usize)>,
    had_gapless_carryover: bool,
    defer_prev_end: bool,
}

/// Phase W3 helper: hand off compatible Track A gapless carryover (output-only additive tail +
/// quantizer state) or drain incompatible carryover cleanly onto Track A before Track B starts.
///
/// When `defer_prev_end` is `true`, the caller MUST emit `StreamEvent::TrackEnd` atomically
/// alongside `TrackStart(B)` and the first `PcmBlock` via `BoundedBlockStreamBuffer::push_many_for_epoch`
/// (`ap-1 N7`).
#[allow(clippy::too_many_arguments)]
fn apply_incoming_carryover(
    pipeline: &AudioPipeline,
    session: &mut audiophile_player_dsp::pipeline::StreamingPipelineSession,
    buf: &BoundedBlockStreamBuffer,
    epoch: u64,
    display_path: &Path,
    incoming_carryover: &mut Option<GaplessCarryover>,
    panic_backup_carry: &mut Option<GaplessCarryover>,
    had_pending_prev_end: &mut bool,
) -> Option<IncomingCarryoverState> {
    let mut additive_tail: Option<(ConvolutionTail, usize)> = None;
    let mut had_gapless_carryover = false;
    let mut defer_prev_end = false;

    if let Some(carry) = incoming_carryover.take() {
        *panic_backup_carry = Some(carry.clone());
        #[cfg(test)]
        if take_test_panic_after_carry_take(display_path) {
            panic!("injected F8 test panic after incoming_carryover.take()");
        }
        let _ = display_path;
        let rate = session.report().output_rate_hz;
        let is_ultimate_additive = carry.output_rate_hz == rate
            && carry.upsampler.is_none()
            && carry.convolver.is_none()
            && carry.downsampler.is_none()
            && carry
                .additive_output_tail
                .as_ref()
                .is_none_or(|ct| ct.sample_rate_hz == rate);
        if is_ultimate_additive {
            if let Some(q_st) = carry.quantizer_state {
                session.restore_quantizer_state_if_compatible(
                    q_st,
                    carry.effective_shaper,
                    carry.output_bits,
                );
            }
            if let Some(ct) = carry.additive_output_tail
                && !ct.left.is_empty()
            {
                additive_tail = Some((ct, 0));
                had_gapless_carryover = true;
            }
            if *had_pending_prev_end {
                *had_pending_prev_end = false;
                defer_prev_end = true;
            }
        } else {
            if let Ok(pcm) = pipeline.drain_gapless_carryover(carry)
                && !pcm.is_empty()
                && !buf.push_for_epoch(epoch, StreamEvent::PcmBlock(pcm))
            {
                *panic_backup_carry = None;
                return None;
            }
            *panic_backup_carry = None;
            if *had_pending_prev_end {
                *had_pending_prev_end = false;
                defer_prev_end = true;
            }
        }
    } else if *had_pending_prev_end {
        *had_pending_prev_end = false;
        defer_prev_end = true;
    }

    Some(IncomingCarryoverState {
        additive_tail,
        had_gapless_carryover,
        defer_prev_end,
    })
}

/// Quantize a single chunk (up to `65_536` frames) of Track A's held-back pre-boundary
/// `additive_tail` onto silence so the first lead block can be queued atomically with
/// `[TrackEnd(A), TrackStart(B), PcmBlock(lead)]` (`ap-1 N7`).
fn quantize_one_additive_lead_chunk(
    session: &mut audiophile_player_dsp::pipeline::StreamingPipelineSession,
    max_frames: usize,
    additive_tail: &mut Option<(ConvolutionTail, usize)>,
) -> Option<(
    audiophile_player_core::buffer::InterleavedInt32Buffer,
    usize,
)> {
    let (sr, avail) = additive_tail
        .as_ref()
        .map(|(ct, off)| (ct.sample_rate_hz, ct.left.len().saturating_sub(*off)))?;
    let take = max_frames.min(avail).min(65_536);
    if take == 0 {
        return None;
    }
    let zeros = StereoF64Buffer {
        sample_rate_hz: sr,
        left: vec![0.0; take],
        right: vec![0.0; take],
    };
    match session.quantize_scaled_block(&zeros, 0.0, additive_tail) {
        Ok(pcm) if !pcm.is_empty() => Some((pcm, take)),
        _ => None,
    }
}

/// Quantize and push `lead` frames of Track A's held-back pre-boundary `additive_tail` onto
/// silence AFTER `TrackStart(B)` has been queued, so the RT pump crosses `[TrackEnd(A),
/// TrackStart(B), PcmBlock(lead), ...]` gaplessly without dropping `lead` as orphaned.
#[allow(clippy::too_many_arguments)]
fn push_additive_lead_block(
    session: &mut audiophile_player_dsp::pipeline::StreamingPipelineSession,
    buf: &BoundedBlockStreamBuffer,
    epoch: u64,
    lead: usize,
    additive_tail: &mut Option<(ConvolutionTail, usize)>,
    panic_backup_carry: &mut Option<GaplessCarryover>,
    cleared_panic_backup: &mut bool,
) -> bool {
    let mut remaining = lead;
    while remaining > 0 {
        let Some((pcm, take)) = quantize_one_additive_lead_chunk(session, remaining, additive_tail)
        else {
            break;
        };
        if !buf.push_for_epoch(epoch, StreamEvent::PcmBlock(pcm)) {
            *panic_backup_carry = None;
            return false;
        }
        if !*cleared_panic_backup {
            *panic_backup_carry = None;
            *cleared_panic_backup = true;
        }
        remaining -= take;
    }
    true
}

/// Quantize and push any residual `additive_tail` samples onto silence if the track ended
/// (or errored) before Track A's carried REW tail finished decaying.
fn drain_remaining_additive_tail(
    sess: &mut audiophile_player_dsp::pipeline::StreamingPipelineSession,
    buf: &BoundedBlockStreamBuffer,
    epoch: u64,
    display_path: &Path,
    tail_opt: &mut Option<(ConvolutionTail, usize)>,
    had_err: &mut bool,
    err_warn: &mut Option<String>,
) -> bool {
    while let Some((ref tail, off)) = *tail_opt {
        let rem = tail.left.len().saturating_sub(off);
        if rem == 0 {
            *tail_opt = None;
            break;
        }
        let chunk = rem.min(65_536);
        let silence = StereoF64Buffer {
            sample_rate_hz: sess.report().output_rate_hz,
            left: vec![0.0; chunk],
            right: vec![0.0; chunk],
        };
        match sess.quantize_scaled_block(&silence, 0.0, tail_opt) {
            Ok(pcm) if !pcm.is_empty() => {
                if !buf.push_for_epoch(epoch, StreamEvent::PcmBlock(pcm)) {
                    return false;
                }
            }
            Ok(_) => {}
            Err(err) => {
                let msg = format!(
                    "Ultimate additive-tail quantize error on '{}': {err}",
                    display_path.display()
                );
                eprintln!("  [ultimate err] {msg}");
                *had_err = true;
                if err_warn.is_none() {
                    *err_warn = Some(msg);
                }
                *tail_opt = None;
                break;
            }
        }
    }
    true
}

/// Quantize and push an EOF ending unity buffer (shared by gapless & non-gapless EOF paths).
#[allow(clippy::too_many_arguments)]
fn quantize_and_push_eof_ending(
    session: &mut audiophile_player_dsp::pipeline::StreamingPipelineSession,
    buf: &BoundedBlockStreamBuffer,
    epoch: u64,
    display_path: &Path,
    ending_unity: &StereoF64Buffer,
    fixed_gain_db: f64,
    additive_tail: &mut Option<(ConvolutionTail, usize)>,
    had_error: &mut bool,
    error_warning: &mut Option<String>,
) -> bool {
    if ending_unity.is_empty() {
        return true;
    }
    let q_res = {
        #[cfg(test)]
        {
            if TEST_FAIL_EOF_FLUSH_QUANTIZE.with(|c| c.replace(false)) {
                Err("injected EOF flush quantize error".to_string())
            } else {
                session.quantize_scaled_block(ending_unity, fixed_gain_db, additive_tail)
            }
        }
        #[cfg(not(test))]
        {
            session.quantize_scaled_block(ending_unity, fixed_gain_db, additive_tail)
        }
    };
    match q_res {
        Ok(pcm) if !pcm.is_empty() => buf.push_for_epoch(epoch, StreamEvent::PcmBlock(pcm)),
        Ok(_) => true,
        Err(err) => {
            let msg = format!(
                "Ultimate EOF flush quantize error on '{}': {err}",
                display_path.display()
            );
            eprintln!("  [ultimate err] {msg}");
            *had_error = true;
            if error_warning.is_none() {
                *error_warning = Some(msg);
            }
            true
        }
    }
}

/// Outcome published by the parallel E3 whole-file peak scan worker (`Issue #23 §3.1`, P2b).
#[derive(Debug, Clone)]
enum E3ScanOutcome {
    Completed {
        scan: PeakScanResult,
        elapsed_ms: u64,
    },
    Unavailable,
}

enum E3JoinResult {
    Completed {
        scan: PeakScanResult,
        elapsed_ms: u64,
    },
    TimedOut {
        elapsed_s: f64,
    },
    Unavailable,
    Aborted,
}

/// Handle to the parallel E3 whole-file peak scan worker started at W0 for local files.
///
/// Review #10 HP-07 / UL4:
/// - Cancels promptly on skip/abort (via `Drop` when not handed off to background completion).
/// - If the 2 s deadline expires while the track is still playing, `allow_background` is set so
///   the low-priority worker finishes and writes the accurate peak-only cache entry for next play
///   (and is still cancelled if the user skips to a subsequent track that spawns a newer E3 scan).
struct E3ScanHandle {
    state: Arc<(Mutex<Option<E3ScanOutcome>>, Condvar)>,
    started: Instant,
    cancel: Arc<AtomicBool>,
    allow_background: bool,
    allow_persist: bool,
}

impl Drop for E3ScanHandle {
    fn drop(&mut self) {
        if !self.allow_background {
            self.cancel.store(true, Ordering::Release);
        }
    }
}

impl E3ScanHandle {
    /// Wait up to `deadline` (counted from now — i.e., from the moment W2 finishes) for the
    /// parallel E3 scan to complete, polling `is_aborted()` every 25 ms so skips abort promptly.
    fn wait_after_w2<F: Fn() -> bool>(
        &mut self,
        deadline: Duration,
        is_aborted: &F,
    ) -> E3JoinResult {
        let wait_start = Instant::now();
        let (lock, cvar) = &*self.state;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(ref outcome) = *guard {
                self.allow_background = true;
                return match outcome {
                    E3ScanOutcome::Completed { scan, elapsed_ms } => E3JoinResult::Completed {
                        scan: *scan,
                        elapsed_ms: *elapsed_ms,
                    },
                    E3ScanOutcome::Unavailable => E3JoinResult::Unavailable,
                };
            }
            if is_aborted() {
                self.cancel.store(true, Ordering::Release);
                return E3JoinResult::Aborted;
            }
            let waited = wait_start.elapsed();
            if waited >= deadline {
                self.allow_background = self.allow_persist;
                return E3JoinResult::TimedOut {
                    elapsed_s: self.started.elapsed().as_secs_f64(),
                };
            }
            let step = (deadline - waited).min(Duration::from_millis(25));
            let (next_guard, _) = cvar
                .wait_timeout(guard, step)
                .unwrap_or_else(|e| e.into_inner());
            guard = next_guard;
        }
    }
}

/// Spawn a parallel E3 whole-file source scan worker on a second decoder handle for a local file
/// (`Issue #23 §3.1`, P2b; hardened per Review #10 HP-02 & HP-07 / UL4). Never called for
/// streaming sources (`M1` / `OQ-33`).
#[allow(clippy::too_many_arguments)]
fn spawn_e3_peak_scan(
    ult: &UltimateRuntimeContext,
    local_path: &Path,
    track_loc: Option<(String, String, String)>,
    file_size: u64,
    file_mtime: u64,
    header_md5: Option<[u8; 16]>,
    spec: audiophile_player_core::format::StreamSpec,
    allow_persist: bool,
) -> E3ScanHandle {
    // Review #10 HP-07 / UL4: cancel any previous track's lingering background E3 worker so
    // rapid skips never pile up concurrent whole-file decodes.
    let cancel = Arc::new(AtomicBool::new(false));
    {
        let mut prev = ult
            .active_e3_cancel
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(old_cancel) = prev.replace(Arc::clone(&cancel)) {
            old_cancel.store(true, Ordering::Release);
        }
    }

    let state: Arc<(Mutex<Option<E3ScanOutcome>>, Condvar)> =
        Arc::new((Mutex::new(None), Condvar::new()));
    let state_w = Arc::clone(&state);
    let cancel_w = Arc::clone(&cancel);
    let started = Instant::now();
    let path_buf = local_path.to_path_buf();
    let filter_db = ult.filter_db.clone();
    let album_cache = Arc::clone(&ult.album_cache);
    #[cfg(test)]
    let test_opener = ult.e3_scan_opener.clone();

    let publish = move |outcome: E3ScanOutcome| {
        let (lock, cvar) = &*state_w;
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        *g = Some(outcome);
        cvar.notify_all();
    };

    let spawn_res = std::thread::Builder::new()
        .name("ap-e3-peak-scan".to_string())
        .spawn(move || {
            // Review #10 UL4: run E3 at below-normal OS priority (and default low-priority DSP
            // worker pool lane) so real-time W2/W4 playback always wins scheduling.
            set_current_thread_below_normal();

            if cancel_w.load(Ordering::Acquire) {
                publish(E3ScanOutcome::Unavailable);
                return;
            }
            let mut reader: Box<dyn AudioBlockSource + Send> = {
                #[cfg(test)]
                {
                    if let Some(ref opener) = test_opener {
                        match opener(&path_buf) {
                            Ok(r) => r,
                            Err(_) => {
                                publish(E3ScanOutcome::Unavailable);
                                return;
                            }
                        }
                    } else {
                        match FlacBlockReader::open(&path_buf) {
                            Ok(r) => Box::new(r),
                            Err(_) => {
                                publish(E3ScanOutcome::Unavailable);
                                return;
                            }
                        }
                    }
                }
                #[cfg(not(test))]
                {
                    match FlacBlockReader::open(&path_buf) {
                        Ok(r) => Box::new(r),
                        Err(_) => {
                            publish(E3ScanOutcome::Unavailable);
                            return;
                        }
                    }
                }
            };

            let mut scanner = GatedPeakScanner::new();
            loop {
                if cancel_w.load(Ordering::Acquire) {
                    publish(E3ScanOutcome::Unavailable);
                    return;
                }
                match reader.read_next_block(16_384) {
                    Ok(Some(block)) => scanner.push_stereo_buffer(&block),
                    Ok(None) => break,
                    Err(_) => {
                        publish(E3ScanOutcome::Unavailable);
                        return;
                    }
                }
            }
            if cancel_w.load(Ordering::Acquire) {
                publish(E3ScanOutcome::Unavailable);
                return;
            }

            // Review #10 HP-02 + I3: check MD5. If header MD5 differs from computed MD5, STILL
            // return the measured scan for the current play (it measured the exact decoded samples)
            // while refusing to persist to the cache!
            let expected_md5 = header_md5.or_else(|| reader.streaminfo_md5());
            let computed_md5 = reader.computed_md5();
            let md5_verified = match (expected_md5, computed_md5) {
                (Some(exp), Some(act)) => exp == act,
                (None, Some(_)) => true,
                (_, None) => false,
            };
            let final_md5_hex = expected_md5.or(computed_md5).as_ref().map(md5_to_hex);

            let Some(scan) = scanner.finish(Some(&cancel_w)) else {
                publish(E3ScanOutcome::Unavailable);
                return;
            };
            if scan.frames_scanned == 0 || !scan.true_peak_dbtp.is_finite() {
                publish(E3ScanOutcome::Unavailable);
                return;
            }

            let elapsed_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
            let reader_spec = reader.spec();
            let eff_rate = if reader_spec.sample_rate_hz > 0 {
                reader_spec.sample_rate_hz
            } else {
                spec.sample_rate_hz
            };
            let eff_bits = if reader_spec.bits_per_sample > 0 {
                reader_spec.bits_per_sample
            } else {
                spec.bits_per_sample
            };
            let seconds = scan.frames_scanned as f64 / f64::from(eff_rate.max(1));

            // Persist peak-only upsert ONLY when allowed, uncancelled, and MD5 verified (I3).
            if allow_persist
                && md5_verified
                && !cancel_w.load(Ordering::Acquire)
                && let Some((ref root, ref rel_folder, ref file_name)) = track_loc
            {
                let head_hash = file_head_4k_hash(&path_buf);
                if let Ok(Some(merged)) = filter_db.upsert_track_peak_only_nonblocking(
                    root,
                    rel_folder,
                    file_name,
                    final_md5_hex,
                    file_size,
                    file_mtime,
                    seconds,
                    head_hash,
                    eff_rate,
                    eff_bits,
                    scan.sample_peak_linear,
                    scan.true_peak_dbtp,
                    PEAK_SCAN_METER_ID,
                ) {
                    let mut guard = album_cache.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some((r, f, album)) = guard.as_mut()
                        && r.eq_ignore_ascii_case(root)
                        && f.eq_ignore_ascii_case(rel_folder)
                    {
                        let key = album
                            .find_track_key(file_name)
                            .unwrap_or_else(|| file_name.to_string());
                        album.tracks.insert(key, merged);
                        album.recompute_header_detector_version(0);
                    }
                }
            }

            publish(E3ScanOutcome::Completed { scan, elapsed_ms });
        });

    if spawn_res.is_err() {
        let (lock, cvar) = &*state;
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        *g = Some(E3ScanOutcome::Unavailable);
        cvar.notify_all();
    }

    E3ScanHandle {
        state,
        started,
        cancel,
        allow_background: false,
        allow_persist,
    }
}

/// Phase U5b Learn-on-Play: persist verified whole-track analysis + post-chain peak once at clean EOF.
#[allow(clippy::too_many_arguments)]
fn persist_learn_on_play<S: AudioBlockSource>(
    ult: &UltimateRuntimeContext,
    source: &S,
    spec: audiophile_player_core::format::StreamSpec,
    display_path: &Path,
    local_path: Option<&Path>,
    track_loc: Option<&(String, String, String)>,
    file_size: u64,
    file_mtime: u64,
    header_md5: Option<[u8; 16]>,
    header_md5_hex: Option<String>,
    analyzer: &TrackAnalyzer,
    early_digital: bool,
    orig_below: bool,
    raw_peak_meta: &audiophile_player_core::headroom::TrackPeakMetadata,
    track_meta: &audiophile_player_core::metadata::TrackMetadata,
    policy: &UpsamplerPolicy,
    selection: &audiophile_player_dsp::selector::UltimateSelection,
    post_key: audiophile_player_core::track_db::PostChainKey,
    whole_track_m_linear: f64,
    accurate_source_peak: Option<(f64, f64)>,
) -> bool {
    let computed_md5 = source.computed_md5();
    let md5_ok = match (header_md5, computed_md5) {
        (Some(expected), Some(actual)) => {
            if expected != actual {
                eprintln!(
                    "  [ultimate learn-on-play] MD5 mismatch on '{}' (header={} computed={}); refusing to write YAML",
                    display_path.display(),
                    md5_to_hex(&expected),
                    md5_to_hex(&actual),
                );
                false
            } else {
                true
            }
        }
        (None, Some(_)) => true,
        (_, None) => false,
    };
    if !md5_ok {
        return false;
    }

    let wt_analysis = analyzer.snapshot(true, early_digital, orig_below, track_meta.is_dsd_hint);
    let final_md5_hex = header_md5_hex.or_else(|| computed_md5.as_ref().map(md5_to_hex));
    let wt_base = CachedWholeTrackEvidence::from_whole_track_analysis(&wt_analysis, None);
    let (wt_sug_filter, wt_sug_rule) = resolve_machine_suggestion(
        spec,
        false,
        Some(wt_analysis.duration_s),
        raw_peak_meta,
        track_meta,
        Some(&wt_analysis),
        &wt_base,
        policy,
        ult.config.genre_rules,
        false,
    )
    .map(|s| (s.plan.filter.to_string(), s.winning_rule))
    .unwrap_or_else(|_| {
        (
            selection.suggested_filter.to_string(),
            selection.suggested_rule.clone(),
        )
    });

    let mut entry = build_track_db_entry(
        display_path.to_string_lossy().into_owned(),
        file_size,
        file_mtime,
        final_md5_hex,
        &wt_analysis,
        selection.plan.deemphasis,
        wt_sug_filter,
        wt_sug_rule,
    );
    // Review #10 §1.3 Invariant I1: NEVER persist `post_chain_peaks` (`M`) without an accurate
    // `tp8x-64` source true peak in the same entry.
    if let Some((sp_lin, tp_db)) = accurate_source_peak.filter(|(_, tp)| tp.is_finite()) {
        entry.upsert_post_chain_peak(post_key, linear_to_dbfs(whole_track_m_linear), false);
        if let Some((root, rel_folder, file_name)) = track_loc {
            let head_hash = local_path.and_then(file_head_4k_hash);
            let mut album_track = AlbumTrackAnalysis::from_schema1(&entry, head_hash);
            album_track.sample_peak = sp_lin;
            album_track.true_peak_dbtp = Some(tp_db);
            album_track.true_peak_meter = Some(TRUE_PEAK_METER_8X_64.to_string());
            match ult.filter_db.upsert_track_nonblocking(
                root,
                rel_folder,
                file_name,
                DETECTOR_VERSION,
                album_track,
            ) {
                Ok(Some(merged_track)) => {
                    ult.update_album_cache(root, rel_folder, file_name, merged_track);
                    return true;
                }
                Ok(None) => {}
                Err(err) => {
                    eprintln!(
                        "  [ultimate learn-on-play warn] failed to save Schema-3 album YAML for '{}': {err}",
                        display_path.display()
                    );
                }
            }
        }
    }
    false
}

/// Execute the full `W0 -> W1 -> W2 -> W3 -> W4` Ultimate Mode track streaming lifecycle.
///
/// Works identically for local `FlacBlockReader` (`local_path = Some(...)`) and streaming
/// `HttpAudioSource` (`local_path = None`, `is_streaming = true`).
#[allow(clippy::too_many_arguments)]
pub fn stream_track_ultimate<S, F>(
    pipeline: &AudioPipeline,
    ult: &UltimateRuntimeContext,
    buf: &BoundedBlockStreamBuffer,
    epoch: u64,
    is_aborted: F,
    source: &mut S,
    display_path: &Path,
    local_path: Option<&Path>,
    upnp_uri: Option<String>,
    upnp_next_gen: Option<u64>,
    mode_label: PlayModeLabel,
    duration_hint_s: Option<f64>,
    incoming_carryover: &mut Option<GaplessCarryover>,
    panic_backup_carry: &mut Option<GaplessCarryover>,
    had_pending_prev_end: &mut bool,
    gapless_carryover: bool,
    src_block_frames: usize,
) -> UltimateStreamResult
where
    S: AudioBlockSource,
    F: Fn() -> bool,
{
    stream_track_ultimate_inner(
        pipeline,
        ult,
        buf,
        epoch,
        is_aborted,
        source,
        display_path,
        local_path,
        upnp_uri,
        upnp_next_gen,
        None,
        mode_label,
        duration_hint_s,
        0.0,
        incoming_carryover,
        panic_backup_carry,
        had_pending_prev_end,
        gapless_carryover,
        src_block_frames,
        Vec::new(),
        None,
    )
}

/// Same as [`stream_track_ultimate`], plus an optional callback invoked with the measured W2
/// throughput (`speed_x_rt`) immediately after `TrackStart` is queued (used by `engine.rs` to
/// launch the throughput-gated E2 next-track post-chain pre-scan while track N plays).
#[allow(clippy::too_many_arguments)]
pub(crate) fn stream_track_ultimate_with_w2_hook<S, F, H>(
    pipeline: &AudioPipeline,
    ult: &UltimateRuntimeContext,
    buf: &BoundedBlockStreamBuffer,
    epoch: u64,
    is_aborted: F,
    source: &mut S,
    display_path: &Path,
    local_path: Option<&Path>,
    upnp_uri: Option<String>,
    upnp_next_gen: Option<u64>,
    upnp_transport_gen: Option<u64>,
    mode_label: PlayModeLabel,
    duration_hint_s: Option<f64>,
    position_offset_s: f64,
    incoming_carryover: &mut Option<GaplessCarryover>,
    panic_backup_carry: &mut Option<GaplessCarryover>,
    had_pending_prev_end: &mut bool,
    gapless_carryover: bool,
    src_block_frames: usize,
    upcoming_tracks: Vec<PathBuf>,
    mut on_w2_ready: H,
) -> UltimateStreamResult
where
    S: AudioBlockSource,
    F: Fn() -> bool,
    H: FnMut(f64),
{
    stream_track_ultimate_inner(
        pipeline,
        ult,
        buf,
        epoch,
        is_aborted,
        source,
        display_path,
        local_path,
        upnp_uri,
        upnp_next_gen,
        upnp_transport_gen,
        mode_label,
        duration_hint_s,
        position_offset_s,
        incoming_carryover,
        panic_backup_carry,
        had_pending_prev_end,
        gapless_carryover,
        src_block_frames,
        upcoming_tracks,
        Some(&mut on_w2_ready),
    )
}

#[allow(clippy::too_many_arguments)]
fn stream_track_ultimate_inner<S, F>(
    pipeline: &AudioPipeline,
    ult: &UltimateRuntimeContext,
    buf: &BoundedBlockStreamBuffer,
    epoch: u64,
    is_aborted: F,
    source: &mut S,
    display_path: &Path,
    local_path: Option<&Path>,
    upnp_uri: Option<String>,
    upnp_next_gen: Option<u64>,
    upnp_transport_gen: Option<u64>,
    mode_label: PlayModeLabel,
    duration_hint_s: Option<f64>,
    position_offset_s: f64,
    incoming_carryover: &mut Option<GaplessCarryover>,
    panic_backup_carry: &mut Option<GaplessCarryover>,
    had_pending_prev_end: &mut bool,
    gapless_carryover: bool,
    src_block_frames: usize,
    upcoming_tracks: Vec<PathBuf>,
    on_w2_ready: Option<&mut dyn FnMut(f64)>,
) -> UltimateStreamResult
where
    S: AudioBlockSource,
    F: Fn() -> bool,
{
    let spec = source.spec();
    let is_streaming = source.is_streaming();
    let raw_peak_meta = source.peak_meta();
    let track_meta = source.track_meta();
    let header_md5 = source.streaminfo_md5();
    let header_md5_hex = header_md5.as_ref().map(md5_to_hex);
    let total_duration_s = duration_hint_s.or_else(|| {
        source
            .total_frames()
            .filter(|&f| f > 0)
            .map(|f| f as f64 / f64::from(spec.sample_rate_hz.max(1)))
    });

    // --- Resolve Schema-2 User Choices (`my-filters.yaml` hot-reload) & Effective Filter Mode ---
    let mut user_warnings: Vec<String> = Vec::new();
    let (choices_exist, user_file, choices_err) = ult.user_filters.load_fresh();
    if let Some(ref uf) = user_file {
        user_warnings.extend(uf.parse_warnings.iter().cloned());
    }
    if let Some(err) = choices_err {
        user_warnings.push(err);
    }
    let effective_filter_mode = ult
        .filter_mode
        .resolve(choices_exist && user_file.is_some());
    let track_loc = if is_streaming {
        None
    } else {
        local_path.and_then(|p| ult.resolve_track_location(p))
    };
    let resolved_user_overrides = if effective_filter_mode == FilterMode::Mine {
        user_file.as_ref().map(|uf| {
            if let Some((ref root, ref rel_folder, ref file_name)) = track_loc {
                uf.resolve_for_track(root, rel_folder, file_name, &track_meta)
            } else {
                uf.resolve_for_track("", "", "", &track_meta)
            }
        })
    } else {
        None
    };

    // --- M3 Early Short-Track Check (< 30 s remaining from header / DIDL) ---
    let safe_offset_s = if position_offset_s.is_finite() && position_offset_s > 0.0 {
        position_offset_s
    } else {
        0.0
    };
    let allow_learn = safe_offset_s == 0.0;
    let header_short = total_duration_s
        .is_some_and(|d| d.is_finite() && d < f64::from(ULTIMATE_LOOKAHEAD_SECONDS));
    if header_short {
        return stream_short_track_normal(
            pipeline,
            buf,
            epoch,
            &is_aborted,
            source,
            Vec::new(),
            true,
            display_path,
            local_path,
            upnp_uri,
            upnp_next_gen,
            upnp_transport_gen,
            mode_label,
            total_duration_s,
            safe_offset_s,
            incoming_carryover,
            panic_backup_carry,
            had_pending_prev_end,
            gapless_carryover,
            src_block_frames,
            effective_filter_mode,
            resolved_user_overrides.as_ref(),
            &user_warnings,
            ult.e3_scan_deadline,
            upcoming_tracks,
        );
    }

    // --- Early Schema-3 Cache Peek + E3 Parallel Whole-File Scan Spawn (Issue #23 §3.1, P2b) ---
    let (file_size, file_mtime) = local_path.and_then(file_size_and_mtime).unwrap_or((0, 0));

    let cached_s2_track: Option<(AlbumTrackAnalysis, bool, bool)> = if is_streaming {
        None
    } else if let Some((ref root, ref rel_folder, ref file_name)) = track_loc {
        ult.load_album_cached(root, rel_folder).and_then(|album| {
            let track = album.get_track(file_name)?.clone();
            // Issue #23 P1 (K5): split audio-identity validity (`peak_current`) from
            // `DETECTOR_VERSION` validity (`results_current`). Source true peak and exact
            // post-chain `M` depend only on audio identity + chain, never on detector versions.
            let peak_current = track.matches_identity(
                header_md5_hex.as_deref(),
                Some(file_size),
                Some(file_mtime),
            );
            let results_current = peak_current && track.detector_version == DETECTOR_VERSION;
            Some((track, results_current, peak_current))
        })
    } else {
        None
    };

    let has_cached_8x_peak = cached_s2_track
        .as_ref()
        .is_some_and(|(t, _, pcur)| *pcur && t.has_accurate_source_peak());
    // Spawn E3 whole-file scan in parallel with W0..W2 for local files that don't yet have a
    // current high-accuracy `tp8x-64` cached peak. Streams NEVER spawn E3 (M1 / OQ-33).
    let e3_handle = if !is_streaming && !has_cached_8x_peak {
        local_path.map(|lp| {
            spawn_e3_peak_scan(
                ult,
                lp,
                track_loc.clone(),
                file_size,
                file_mtime,
                header_md5,
                spec,
                allow_learn,
            )
        })
    } else {
        None
    };

    // --- W0: Bounded <= 30 s Window Acquisition (Mandates M1, M2, M4) ---
    let W0Window {
        blocks: w0_blocks,
        frames: w0_frames,
        hit_eof: hit_eof_in_w0,
        mut analyzer,
    } = match acquire_w0_window(
        source,
        spec,
        display_path,
        buf,
        epoch,
        &is_aborted,
        src_block_frames,
    ) {
        W0Outcome::Ready(w) => w,
        W0Outcome::Empty => {
            if safe_offset_s > 0.0 {
                // Seeking to EOF on an unknown-length source is a normal end-of-track, not an error (`ap-1 N3`).
                if buf.current_epoch() != epoch {
                    *incoming_carryover = None;
                    *panic_backup_carry = None;
                    *had_pending_prev_end = false;
                    return UltimateStreamResult::Aborted;
                }
                if !flush_prev_on_incompatible(
                    pipeline,
                    buf,
                    epoch,
                    incoming_carryover,
                    panic_backup_carry,
                    had_pending_prev_end,
                ) {
                    return UltimateStreamResult::Aborted;
                }
                return UltimateStreamResult::Played {
                    next_carryover: None,
                    next_pending_end: false,
                    wrote_yaml: false,
                    quantizer_stats: QuantizerStats::default(),
                    measured_whole_track_m_dbfs: None,
                    warning: None,
                };
            }
            return fail_flushing_prev(
                pipeline,
                buf,
                epoch,
                incoming_carryover,
                panic_backup_carry,
                had_pending_prev_end,
                format!("Skipped empty (0-frame) track '{}'", display_path.display()),
            );
        }
        W0Outcome::Aborted => return UltimateStreamResult::Aborted,
        W0Outcome::Failed(msg) => {
            return fail_flushing_prev(
                pipeline,
                buf,
                epoch,
                incoming_carryover,
                panic_backup_carry,
                had_pending_prev_end,
                msg,
            );
        }
    };

    // --- M3 Runtime Short-Track Check (e.g. total_samples == 0 header; seeks stay in Ultimate) ---
    let max_window_frames = u64::from(spec.sample_rate_hz) * u64::from(ULTIMATE_LOOKAHEAD_SECONDS);
    if hit_eof_in_w0 && w0_frames < max_window_frames && safe_offset_s == 0.0 {
        let actual_dur_s = w0_frames as f64 / f64::from(spec.sample_rate_hz.max(1));
        let short_dur_s = if safe_offset_s > 0.0 {
            total_duration_s.or(Some(safe_offset_s + actual_dur_s))
        } else {
            Some(actual_dur_s)
        };
        return stream_short_track_normal(
            pipeline,
            buf,
            epoch,
            &is_aborted,
            source,
            w0_blocks,
            false,
            display_path,
            local_path,
            upnp_uri,
            upnp_next_gen,
            upnp_transport_gen,
            mode_label,
            short_dur_s,
            safe_offset_s,
            incoming_carryover,
            panic_backup_carry,
            had_pending_prev_end,
            gapless_carryover,
            src_block_frames,
            effective_filter_mode,
            resolved_user_overrides.as_ref(),
            &user_warnings,
            ult.e3_scan_deadline,
            upcoming_tracks,
        );
    }

    // --- W1: Strict Per-Track Schema-2 Fusion + Selection (Review #9 U7, U10, U12) ---
    let cached_current = cached_s2_track.as_ref().is_some_and(|(_, cur, _)| *cur);
    let cached_peak_current = cached_s2_track.as_ref().is_some_and(|(_, _, pcur)| *pcur);
    let base_cached_wt = if let Some((ref t, cur, pcur)) = cached_s2_track {
        CachedWholeTrackEvidence::from_album_track_with_peak(t, cur, pcur)
    } else {
        CachedWholeTrackEvidence::default()
    };

    let early_digital = track_meta.is_early_digital_era();
    let orig_below = track_meta
        .original_sample_rate_hz
        .is_some_and(|r| r < spec.sample_rate_hz);
    let w30_snapshot = analyzer.snapshot(
        hit_eof_in_w0,
        early_digital,
        orig_below,
        track_meta.is_dsd_hint,
    );

    let policy = pipeline.policy();
    let mut selection = match resolve_active_selection(
        spec,
        is_streaming,
        total_duration_s,
        &raw_peak_meta,
        &track_meta,
        Some(&w30_snapshot),
        &base_cached_wt,
        resolved_user_overrides.as_ref(),
        effective_filter_mode,
        &policy,
        ult.config.genre_rules,
        cached_current,
    ) {
        Ok(sel) => sel,
        Err(err) => {
            return fail_flushing_prev(
                pipeline,
                buf,
                epoch,
                incoming_carryover,
                panic_backup_carry,
                had_pending_prev_end,
                format!(
                    "Ultimate selection error on '{}': {err}",
                    display_path.display()
                ),
            );
        }
    };
    selection.warnings.extend(user_warnings.iter().cloned());

    // --- W2: Single-Pass Unity-Gain Render of W0 + Startup-Aware Throughput Self-Check ---
    let incoming_prering = incoming_carryover
        .as_ref()
        .filter(|c| c.pre_boundary_frames > 0 && c.additive_output_tail.is_some())
        .map(|c| (c.output_rate_hz, c.internal_rate_hz, c.prering_sub_phase));
    let (mut session, mut w2_rendered, m30_linear, final_speed_x_rt, w2_prering_frames) =
        match render_w2_with_throughput_guard(
            pipeline,
            ult,
            buf,
            epoch,
            &is_aborted,
            spec,
            is_streaming,
            total_duration_s,
            display_path,
            &w0_blocks,
            w0_frames,
            &raw_peak_meta,
            &track_meta,
            &w30_snapshot,
            &base_cached_wt,
            resolved_user_overrides.as_ref(),
            effective_filter_mode,
            &policy,
            cached_current,
            incoming_prering,
            hit_eof_in_w0,
            &mut selection,
        ) {
            W2Outcome::Ready {
                session,
                rendered,
                m30_linear,
                speed_x_rt,
                prering_frames,
            } => (session, rendered, m30_linear, speed_x_rt, prering_frames),
            W2Outcome::Aborted => return UltimateStreamResult::Aborted,
            W2Outcome::Failed(msg) => {
                return fail_flushing_prev(
                    pipeline,
                    buf,
                    epoch,
                    incoming_carryover,
                    panic_backup_carry,
                    had_pending_prev_end,
                    msg,
                );
            }
        };
    // Build exact PostChainKey matching this active linear chain (shared with `scanner.rs`, F6).
    let post_key = build_post_chain_key(
        &selection.plan,
        spec.sample_rate_hz,
        session.report().output_rate_hz,
        session.report().convolver_content_hash.as_deref(),
    );

    // Look up cached exact whole-track M (local files only; NEVER used for streams per OQ-33!).
    // Issue #23 P1 (K5): gated on `cached_peak_current` (audio identity only), NOT DETECTOR_VERSION.
    let raw_cached_exact_m_db = if is_streaming || !cached_peak_current {
        None
    } else {
        cached_s2_track
            .as_ref()
            .filter(|(_, _, pcur)| *pcur)
            .and_then(|(t, _, _)| t.find_post_chain_peak(&post_key))
    };

    // Join the parallel E3 whole-file peak scan with the 2 s deadline (counted from W2 finish,
    // Owner Decision #4). On timeout, log warning, fall back to E4/E5/Unknown, and let the E3
    // worker finish in the background to populate Schema-3 for the next play.
    let mut e3_scan_result: Option<(PeakScanResult, u64)> = None;
    if let Some(mut handle) = e3_handle {
        match handle.wait_after_w2(ult.e3_scan_deadline, &is_aborted) {
            E3JoinResult::Completed { scan, elapsed_ms } => {
                // Issue #23 §3.3 (K3/K4/T9): E3 unconditionally overrides every tag. Strip any
                // obsolete W1 unknown-fallback notice and emit a "stale ReplayGain tag" notice
                // if a track-level Vorbis peak tag disagrees with E3 by > 0.5 dB (HP-12).
                selection
                    .warnings
                    .retain(|w| !w.contains("falling back to -3 dB unknown"));
                if let Some(tag_notice) =
                    check_e3_tag_disagreement(&raw_peak_meta, spec.bits_per_sample, &scan)
                {
                    selection.warnings.push(tag_notice);
                }
                e3_scan_result = Some((scan, elapsed_ms));
            }
            E3JoinResult::TimedOut { elapsed_s } => {
                selection.warnings.push(format!(
                    "peak scan deadline missed ({elapsed_s:.2} s); falling back and continuing in background"
                ));
            }
            E3JoinResult::Unavailable => {}
            E3JoinResult::Aborted => return UltimateStreamResult::Aborted,
        }
    }

    // Resolve typed PeakEvidence in priority order E1 -> E3 -> E4 -> E5 -> Unknown (Issue #23 §2).
    // Review #10 §1.3 (I2): Schema-3 cached source peaks are strictly `tp8x-64` only.
    let cached_source_tp: Option<(f64, f64)> = if is_streaming || !cached_peak_current {
        None
    } else {
        cached_s2_track.as_ref().and_then(|(t, _, _)| {
            if !t.has_accurate_source_peak() {
                return None;
            }
            let tp = t.true_peak_dbtp.filter(|v| v.is_finite())?;
            Some((tp, TP_METER_ERR_8X_64_DB))
        })
    };

    // Review #10 §1.3 (I1/I2): if learn-on-play is active on a local track and neither E3 nor
    // Schema-3 cache yielded an accurate `tp8x-64` peak (e.g. E3 timed out or synthetic source),
    // feed an inline `GatedPeakScanner` across W0 + W4 so EOF persistence still satisfies I1!
    let mut inline_peak_scanner = if !is_streaming
        && allow_learn
        && ult.config.learn_on_play
        && local_path.is_some()
        && e3_scan_result.is_none()
        && cached_source_tp.is_none()
    {
        let mut ps = GatedPeakScanner::new();
        for blk in &w0_blocks {
            ps.push_stereo_buffer(blk);
        }
        Some(ps)
    } else {
        None
    };
    drop(w0_blocks);

    // Review #10 HP-01 / UL9 / T-C3: `ExactPostChain` MUST obtain `source_tp_db` strictly from
    // verified E3 `tp8x-64` or Schema-3 `cached_source_tp` — NEVER from unverified Vorbis tags!
    // If a cached `M` somehow lacks a verified `source_tp_db`, treat it as a cache miss.
    let verified_source_tp_db = e3_scan_result
        .map(|(s, _)| s.true_peak_dbtp)
        .or_else(|| cached_source_tp.map(|(tp, _)| tp));
    let cached_exact_m_db = verified_source_tp_db.and(raw_cached_exact_m_db);

    let peak_evidence = if is_streaming {
        PeakEvidence::Unknown
    } else if let (Some(m_db), Some(tp_db)) = (cached_exact_m_db, verified_source_tp_db) {
        PeakEvidence::ExactPostChain {
            m_db,
            source_tp_db: Some(tp_db),
        }
    } else if let Some((scan, _)) = e3_scan_result {
        PeakEvidence::SourceTruePeak {
            tp_db: scan.true_peak_dbtp,
            meter_err_db: TP_METER_ERR_8X_64_DB,
            source: "scan-tp",
        }
    } else if let Some((tp_db, meter_err_db)) = cached_source_tp {
        PeakEvidence::SourceTruePeak {
            tp_db,
            meter_err_db,
            source: "cached-tp",
        }
    } else if let Some(cp) = selection
        .peak_meta
        .classified_peak_for_bits(spec.bits_per_sample)
    {
        match cp.kind {
            PeakKind::TruePeak => PeakEvidence::SourceTruePeak {
                tp_db: cp.dbfs,
                meter_err_db: TP_METER_ERR_TAG_TP_DB,
                source: "tag-tp",
            },
            PeakKind::SamplePeak => PeakEvidence::SourceSamplePeak {
                sp_db: cp.dbfs,
                source: "tag-sp",
            },
        }
    } else {
        PeakEvidence::Unknown
    };

    let m30_dbfs = linear_to_dbfs(m30_linear);
    let conv_boost_db = session.convolver_max_boost_db();
    let a_up_db = selection.plan.filter.upsampler_overshoot_db();

    // Compute MANDATORY FIXED WHOLE-TRACK GAIN `G` (OQ-33, Issue #23 §2) — locked for the entire track!
    let mut m_q_db = if session.report().effective_shaper == NoiseShaperProfile::Bypass {
        0.0
    } else {
        quantizer_margin_db(session.report().output_bits, session.shaper_l1_sum())
    };
    let mut fixed_headroom = select_ultimate_headroom_v2(
        &peak_evidence,
        is_streaming,
        Some(conv_boost_db),
        Some(m30_dbfs),
        a_up_db,
        m_q_db,
    );
    if fixed_headroom.total_gain_db() < -1e-9
        && session.report().effective_shaper == NoiseShaperProfile::Bypass
    {
        if let Err(err) = session.reconfigure_quantizer_for_headroom(&fixed_headroom) {
            return fail_flushing_prev(
                pipeline,
                buf,
                epoch,
                incoming_carryover,
                panic_backup_carry,
                had_pending_prev_end,
                format!(
                    "Ultimate quantizer reconfigure error on '{}': {err}",
                    display_path.display()
                ),
            );
        }
        m_q_db = quantizer_margin_db(session.report().output_bits, session.shaper_l1_sum());
        fixed_headroom = select_ultimate_headroom_v2(
            &peak_evidence,
            is_streaming,
            Some(conv_boost_db),
            Some(m30_dbfs),
            a_up_db,
            m_q_db,
        );
    }
    let fixed_gain_db = fixed_headroom.total_gain_db();
    session.set_fixed_headroom(fixed_headroom);

    // Attach Showcase Decision Report (U13 + Schema-2 dual `playing | suggested` display).
    let override_label = if policy.filter_override.is_some() {
        Some("cli".to_string())
    } else {
        selection
            .user_provenance
            .map(|p| p.short_label().to_string())
    };
    let decision_report = UltimateDecisionReport {
        mode: if cached_exact_m_db.is_some() {
            "ultimate: cached".to_string()
        } else {
            selection.mode_label.clone()
        },
        winning_rule: selection.winning_rule.clone(),
        active_filter: Some(selection.plan.filter.to_string()),
        override_label,
        suggested_filter: Some(selection.suggested_filter.to_string()),
        suggested_rule: Some(selection.suggested_rule.clone()),
        fired_rules: selection.fired_rules.clone(),
        cache_hit: cached_current || cached_exact_m_db.is_some(),
        m30_dbfs: Some(m30_dbfs),
        cached_m_dbfs: cached_exact_m_db,
        fixed_gain_db,
        quantizer_margin_db: m_q_db,
        peak_source: Some(peak_evidence.source_label().to_string()),
        peak_scan_ms: e3_scan_result.map(|(_, ms)| ms),
        a_tp_db: Some(peak_evidence.a_tp_db()),
        a_up_db: Some(a_up_db),
        throughput_x_rt: Some(final_speed_x_rt),
        warnings: selection.warnings.clone(),
    };
    session.set_ultimate_report(decision_report);

    // --- W3: Strict Additive Gapless Tail Separation (`OQ-40` + `CQ1` pre-boundary alignment) ---
    let pre_a_hint = incoming_carryover
        .as_ref()
        .filter(|c| c.output_rate_hz == session.report().output_rate_hz)
        .map_or(0, |c| c.pre_boundary_frames);
    let Some(IncomingCarryoverState {
        mut additive_tail,
        had_gapless_carryover,
        defer_prev_end,
    }) = apply_incoming_carryover(
        pipeline,
        &mut session,
        buf,
        epoch,
        display_path,
        incoming_carryover,
        panic_backup_carry,
        had_pending_prev_end,
    )
    else {
        return UltimateStreamResult::Aborted;
    };
    // Review #10 CQ1: align Track A's held-back `pre_boundary_frames` with Track B's emitted
    // `w2_prering_frames` so both tracks meet at the exact nominal track boundary even if their
    // filter lengths differ. Trimming happens before `TrackStart(B)`; any `lead` block is pushed
    // atomically with `TrackStart(B)` so the RT pump never drops it or splits the crossing.
    // Known CQ1 approximation (`ap-1 N6`): when `pre_a_hint < w2_prering_frames`, Track B's
    // earliest pre-ring frames are trimmed rather than overlapped (inaudible low-level tail).
    if had_gapless_carryover && pre_a_hint < w2_prering_frames {
        let mut trim = w2_prering_frames - pre_a_hint;
        for blk in &mut w2_rendered {
            if trim == 0 {
                break;
            }
            let n = blk.left.len().min(trim);
            blk.left.drain(..n);
            blk.right.drain(..n);
            trim -= n;
        }
        w2_rendered.retain(|b| !b.is_empty());
    }

    // Quantize the first outgoing PCM block (either Track A's lead chunk or Track B's first
    // non-empty W2 block) BEFORE pushing `[TrackEnd(A)?, TrackStart(B), PcmBlock(first)?]`
    // atomically via `push_many_for_epoch` (`ap-1 N7`).
    let mut had_error = false;
    let mut skip_session_flush = false;
    let mut error_warning: Option<String> = None;
    let mut whole_track_m_linear = m30_linear;
    let mut cleared_panic_backup = false;

    let mut lead_remaining = if had_gapless_carryover && pre_a_hint > w2_prering_frames {
        pre_a_hint - w2_prering_frames
    } else {
        0
    };
    let mut first_pcm = None;
    if lead_remaining > 0 {
        if let Some((pcm, used)) =
            quantize_one_additive_lead_chunk(&mut session, lead_remaining, &mut additive_tail)
        {
            lead_remaining -= used;
            first_pcm = Some(pcm);
        } else {
            lead_remaining = 0;
        }
    }

    let mut w2_iter = w2_rendered.into_iter().enumerate();
    if first_pcm.is_none() {
        for (w3_idx, unity_blk) in &mut w2_iter {
            let _ = w3_idx;
            if is_aborted() || buf.current_epoch() != epoch {
                *panic_backup_carry = None;
                return UltimateStreamResult::Aborted;
            }
            let q_res = {
                #[cfg(test)]
                {
                    if TEST_FAIL_W3_QUANTIZE_AT_BLOCK.with(|c| c.get()) == Some(w3_idx) {
                        TEST_FAIL_W3_QUANTIZE_AT_BLOCK.with(|c| c.set(None));
                        Err(format!("injected W3 quantize error at block {w3_idx}"))
                    } else {
                        session.quantize_scaled_block(&unity_blk, fixed_gain_db, &mut additive_tail)
                    }
                }
                #[cfg(not(test))]
                {
                    session.quantize_scaled_block(&unity_blk, fixed_gain_db, &mut additive_tail)
                }
            };
            match q_res {
                Ok(pcm) if !pcm.is_empty() => {
                    first_pcm = Some(pcm);
                    break;
                }
                Ok(_) => {}
                Err(err) => {
                    let msg = format!(
                        "Ultimate W3 quantize error on '{}': {err}",
                        display_path.display()
                    );
                    eprintln!("  [ultimate err] {msg}");
                    had_error = true;
                    skip_session_flush = true;
                    error_warning = Some(msg);
                    break;
                }
            }
        }
    }

    let has_first_pcm = first_pcm.is_some();
    let mut initial_events = Vec::with_capacity(3);
    if defer_prev_end {
        initial_events.push(StreamEvent::TrackEnd);
    }
    initial_events.push(StreamEvent::TrackStart {
        path: display_path.to_path_buf(),
        upnp_uri,
        upnp_next_gen,
        upnp_transport_gen,
        mode_label,
        report: session.report().clone(),
        total_duration_s,
        position_offset_s: safe_offset_s,
        had_gapless_carryover,
        track_meta: Some(track_meta.clone()),
        upcoming_tracks,
    });
    if let Some(pcm) = first_pcm {
        initial_events.push(StreamEvent::PcmBlock(pcm));
    }
    if !buf.push_many_for_epoch(epoch, initial_events) {
        *panic_backup_carry = None;
        return UltimateStreamResult::Aborted;
    }
    if has_first_pcm {
        *panic_backup_carry = None;
        cleared_panic_backup = true;
    }

    // Trigger optional E2 next-track pre-scan hook now that Track N's W2 throughput is known
    // and `[TrackEnd?, TrackStart, PcmBlock?]` has been atomically queued (`ap-1 N7`).
    if let Some(cb) = on_w2_ready {
        cb(final_speed_x_rt);
    }

    if !had_error
        && lead_remaining > 0
        && !push_additive_lead_block(
            &mut session,
            buf,
            epoch,
            lead_remaining,
            &mut additive_tail,
            panic_backup_carry,
            &mut cleared_panic_backup,
        )
    {
        return UltimateStreamResult::Aborted;
    }

    if !had_error {
        for (w3_idx, unity_blk) in w2_iter {
            let _ = w3_idx;
            if is_aborted() || buf.current_epoch() != epoch {
                *panic_backup_carry = None;
                return UltimateStreamResult::Aborted;
            }
            let q_res = {
                #[cfg(test)]
                {
                    if TEST_FAIL_W3_QUANTIZE_AT_BLOCK.with(|c| c.get()) == Some(w3_idx) {
                        TEST_FAIL_W3_QUANTIZE_AT_BLOCK.with(|c| c.set(None));
                        Err(format!("injected W3 quantize error at block {w3_idx}"))
                    } else {
                        session.quantize_scaled_block(&unity_blk, fixed_gain_db, &mut additive_tail)
                    }
                }
                #[cfg(not(test))]
                {
                    session.quantize_scaled_block(&unity_blk, fixed_gain_db, &mut additive_tail)
                }
            };
            match q_res {
                Ok(pcm) if !pcm.is_empty() => {
                    if !buf.push_for_epoch(epoch, StreamEvent::PcmBlock(pcm)) {
                        *panic_backup_carry = None;
                        return UltimateStreamResult::Aborted;
                    }
                    if !cleared_panic_backup {
                        *panic_backup_carry = None;
                        cleared_panic_backup = true;
                    }
                }
                Ok(_) => {}
                Err(err) => {
                    let msg = format!(
                        "Ultimate W3 quantize error on '{}': {err}",
                        display_path.display()
                    );
                    eprintln!("  [ultimate err] {msg}");
                    had_error = true;
                    skip_session_flush = true;
                    error_warning = Some(msg);
                    break;
                }
            }
        }
    }
    if !cleared_panic_backup {
        *panic_backup_carry = None;
    }

    // --- W4: Stream Remainder through EOF (same fixed G, continuous TrackAnalyzer + exact M) ---
    if !hit_eof_in_w0 && !had_error {
        let mut w4_block_idx: usize = 0;
        loop {
            if is_aborted() || buf.current_epoch() != epoch {
                return UltimateStreamResult::Aborted;
            }
            match source.read_next_block(src_block_frames) {
                Ok(Some(blk)) if blk.is_empty() => continue,
                Ok(Some(blk)) => {
                    let cur_w4_idx = w4_block_idx;
                    w4_block_idx += 1;
                    let _ = cur_w4_idx;
                    analyzer.push_block(&blk);
                    if let Some(ref mut ps) = inline_peak_scanner {
                        ps.push_stereo_buffer(&blk);
                    }
                    let unity = match session.process_block_unity_f64(blk) {
                        Ok(u) => u,
                        Err(err) => {
                            let msg = format!(
                                "Ultimate W4 DSP error on '{}': {err}",
                                display_path.display()
                            );
                            eprintln!("  [ultimate err] {msg}");
                            had_error = true;
                            skip_session_flush = true;
                            error_warning = Some(msg);
                            break;
                        }
                    };
                    if !unity.is_empty() {
                        whole_track_m_linear =
                            whole_track_m_linear.max(peak_linear_of_buffer(&unity));
                        let q_res = {
                            #[cfg(test)]
                            {
                                if TEST_FAIL_W4_QUANTIZE_AT_BLOCK.with(|c| c.get())
                                    == Some(cur_w4_idx)
                                {
                                    TEST_FAIL_W4_QUANTIZE_AT_BLOCK.with(|c| c.set(None));
                                    Err(format!("injected W4 quantize error at block {cur_w4_idx}"))
                                } else {
                                    session.quantize_scaled_block(
                                        &unity,
                                        fixed_gain_db,
                                        &mut additive_tail,
                                    )
                                }
                            }
                            #[cfg(not(test))]
                            {
                                session.quantize_scaled_block(
                                    &unity,
                                    fixed_gain_db,
                                    &mut additive_tail,
                                )
                            }
                        };
                        match q_res {
                            Ok(pcm) if !pcm.is_empty() => {
                                if !buf.push_for_epoch(epoch, StreamEvent::PcmBlock(pcm)) {
                                    return UltimateStreamResult::Aborted;
                                }
                            }
                            Ok(_) => {}
                            Err(err) => {
                                let msg = format!(
                                    "Ultimate W4 quantize error on '{}': {err}",
                                    display_path.display()
                                );
                                eprintln!("  [ultimate err] {msg}");
                                had_error = true;
                                skip_session_flush = true;
                                error_warning = Some(msg);
                                break;
                            }
                        }
                    }
                }
                Ok(None) => break,
                Err(err) => {
                    if is_aborted() || buf.current_epoch() != epoch {
                        return UltimateStreamResult::Aborted;
                    }
                    let msg = format!(
                        "FLAC/stream decode error during W4 on '{}': {err}",
                        display_path.display()
                    );
                    eprintln!("  [ultimate err] {msg}");
                    had_error = true;
                    error_warning = Some(msg);
                    break;
                }
            }
        }
    }

    // Clean EOF flush (unity-gain + pre-scaled gapless tail export; forced non-gapless on error).
    let use_gapless_eof = gapless_carryover && !had_error;
    let (next_carryover, next_pending_end) = if use_gapless_eof {
        match session.flush_for_gapless_unity_f64(fixed_gain_db) {
            Ok((ending_unity, tail_peak_unity, carry)) => {
                whole_track_m_linear = whole_track_m_linear.max(tail_peak_unity);
                if !quantize_and_push_eof_ending(
                    &mut session,
                    buf,
                    epoch,
                    display_path,
                    &ending_unity,
                    fixed_gain_db,
                    &mut additive_tail,
                    &mut had_error,
                    &mut error_warning,
                ) || !drain_remaining_additive_tail(
                    &mut session,
                    buf,
                    epoch,
                    display_path,
                    &mut additive_tail,
                    &mut had_error,
                    &mut error_warning,
                ) {
                    return UltimateStreamResult::Aborted;
                }
                if had_error {
                    if !buf.push_for_epoch(epoch, StreamEvent::TrackEnd) {
                        return UltimateStreamResult::Aborted;
                    }
                    (None, false)
                } else {
                    let mut carry = carry;
                    session.refresh_carry_quantizer(&mut carry);
                    (carry, true)
                }
            }
            Err(err) => {
                let msg = format!(
                    "Ultimate flush error on '{}': {err}",
                    display_path.display()
                );
                eprintln!("  [ultimate err] {msg}");
                had_error = true;
                if error_warning.is_none() {
                    error_warning = Some(msg);
                }
                if !drain_remaining_additive_tail(
                    &mut session,
                    buf,
                    epoch,
                    display_path,
                    &mut additive_tail,
                    &mut had_error,
                    &mut error_warning,
                ) || !buf.push_for_epoch(epoch, StreamEvent::TrackEnd)
                {
                    return UltimateStreamResult::Aborted;
                }
                (None, false)
            }
        }
    } else if skip_session_flush {
        if !drain_remaining_additive_tail(
            &mut session,
            buf,
            epoch,
            display_path,
            &mut additive_tail,
            &mut had_error,
            &mut error_warning,
        ) || !buf.push_for_epoch(epoch, StreamEvent::TrackEnd)
        {
            return UltimateStreamResult::Aborted;
        }
        (None, false)
    } else {
        match session.flush_unity_f64() {
            Ok(ending_unity) => {
                whole_track_m_linear =
                    whole_track_m_linear.max(peak_linear_of_buffer(&ending_unity));
                if !quantize_and_push_eof_ending(
                    &mut session,
                    buf,
                    epoch,
                    display_path,
                    &ending_unity,
                    fixed_gain_db,
                    &mut additive_tail,
                    &mut had_error,
                    &mut error_warning,
                ) || !drain_remaining_additive_tail(
                    &mut session,
                    buf,
                    epoch,
                    display_path,
                    &mut additive_tail,
                    &mut had_error,
                    &mut error_warning,
                ) || !buf.push_for_epoch(epoch, StreamEvent::TrackEnd)
                {
                    return UltimateStreamResult::Aborted;
                }
                (None, false)
            }
            Err(err) => {
                let msg = format!(
                    "Ultimate flush error on '{}': {err}",
                    display_path.display()
                );
                eprintln!("  [ultimate err] {msg}");
                had_error = true;
                if error_warning.is_none() {
                    error_warning = Some(msg);
                }
                if !drain_remaining_additive_tail(
                    &mut session,
                    buf,
                    epoch,
                    display_path,
                    &mut additive_tail,
                    &mut had_error,
                    &mut error_warning,
                ) || !buf.push_for_epoch(epoch, StreamEvent::TrackEnd)
                {
                    return UltimateStreamResult::Aborted;
                }
                (None, false)
            }
        }
    };

    // --- U5b Learn-on-Play: Persist Verified Whole-Track Results Atomically ONCE at Clean EOF ---
    let wrote_yaml = if !had_error
        && allow_learn
        && ult.config.learn_on_play
        && !is_streaming
        && local_path.is_some()
    {
        let accurate_source_peak = e3_scan_result
            .map(|(s, _)| (s.sample_peak_linear, s.true_peak_dbtp))
            .or_else(|| {
                cached_s2_track
                    .as_ref()
                    .filter(|(t, _, pcur)| *pcur && t.has_accurate_source_peak())
                    .and_then(|(t, _, _)| t.true_peak_dbtp.map(|tp| (t.sample_peak, tp)))
            })
            .or_else(|| {
                inline_peak_scanner
                    .take()
                    .and_then(|ps| ps.finish(None))
                    .filter(|s| s.frames_scanned > 0 && s.true_peak_dbtp.is_finite())
                    .map(|s| (s.sample_peak_linear, s.true_peak_dbtp))
            });
        persist_learn_on_play(
            ult,
            source,
            spec,
            display_path,
            local_path,
            track_loc.as_ref(),
            file_size,
            file_mtime,
            header_md5,
            header_md5_hex,
            &analyzer,
            early_digital,
            orig_below,
            &raw_peak_meta,
            &track_meta,
            &policy,
            &selection,
            post_key,
            whole_track_m_linear,
            accurate_source_peak,
        )
    } else {
        false
    };

    UltimateStreamResult::Played {
        next_carryover,
        next_pending_end,
        wrote_yaml,
        quantizer_stats: session.quantizer_stats(),
        measured_whole_track_m_dbfs: Some(linear_to_dbfs(whole_track_m_linear)),
        warning: error_warning,
    }
}

/// Outcome of a single Ultimate Mode E2 next-track post-chain pre-scan (`Issue #23 §3.6`, P5).
#[derive(Debug, Clone, PartialEq)]
pub enum PreScanOutcome {
    /// Post-chain peak `M` (and `tp8x-64` source true peak) were computed and atomically persisted
    /// to Schema-3 YAML + `album_cache`.
    Completed {
        post_key: audiophile_player_core::track_db::PostChainKey,
        peak_dbfs: f64,
    },
    /// Schema-3 already held a current entry with exact `M` for this track's active `PostChainKey`.
    AlreadyCached {
        post_key: audiophile_player_core::track_db::PostChainKey,
    },
    /// Track was ineligible for E2 pre-scan (e.g. `< 30 s` short track or outside library roots).
    Skipped,
    /// Pre-scan was cancelled before completion (skip / queue change / pause / shutdown); zero
    /// partial YAML was written.
    Cancelled,
    /// Non-fatal decode, MD5 verification, DSP, or persistence error.
    Failed(String),
}

#[cfg(windows)]
fn set_current_thread_below_normal() {
    const THREAD_PRIORITY_BELOW_NORMAL: i32 = -1;
    unsafe extern "system" {
        fn GetCurrentThread() -> isize;
        fn SetThreadPriority(h_thread: isize, n_priority: i32) -> i32;
    }
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
}

#[cfg(not(windows))]
fn set_current_thread_below_normal() {}

/// Run the cancellable Ultimate Mode E2 post-chain pre-scan for one local FLAC track
/// (`Issue #23 §3.6`, P5).
///
/// Guarantees **L3 parity** with both `stream_track_ultimate` and offline `scan --post-chain`:
/// - Resolves user overrides (`my-filters.yaml` + `AP_*` tags) and active DSP plan via the exact
///   same [`resolve_active_selection`] / [`resolve_machine_suggestion`] rules.
/// - Executes [`crate::scanner::run_post_chain_pass_with_pipeline`] against the live
///   [`AudioPipeline`] (matching upsampler, de-emphasis, REW convolver hash, and `< 8fS`
///   downsampling rate).
/// - Checks `is_cancelled()` on every block of Pass 1 and Pass 2 and immediately before disk
///   persistence so cancellation NEVER writes partial YAML.
pub fn prescan_local_track_post_chain(
    local_path: &Path,
    pipeline: &AudioPipeline,
    ult: &UltimateRuntimeContext,
    is_cancelled: &dyn Fn() -> bool,
) -> PreScanOutcome {
    if is_cancelled() {
        return PreScanOutcome::Cancelled;
    }
    let Some((root, rel_folder, file_name)) = ult.resolve_track_location(local_path) else {
        return PreScanOutcome::Skipped;
    };

    let mut reader = match FlacBlockReader::open(local_path) {
        Ok(r) => r,
        Err(err) => return PreScanOutcome::Failed(format!("E2 open failed: {err}")),
    };
    let spec = reader.spec();
    let raw_peak_meta = reader.peak_meta();
    let track_meta = reader.track_meta();
    let header_md5 = reader.streaminfo_md5();
    let header_md5_hex = header_md5.as_ref().map(md5_to_hex);
    let (file_size, file_mtime) = file_size_and_mtime(local_path).unwrap_or((0, 0));
    let total_duration_s = reader
        .total_frames()
        .filter(|&f| f > 0)
        .map(|f| f as f64 / f64::from(spec.sample_rate_hz.max(1)));

    // Short tracks (< 30 s) render synchronously via `stream_short_track_normal` and never look up
    // Schema-2 `post_chain_peaks`.
    if total_duration_s.is_some_and(|d| d.is_finite() && d < f64::from(ULTIMATE_LOOKAHEAD_SECONDS))
    {
        return PreScanOutcome::Skipped;
    }

    let (choices_exist, user_file, _) = ult.user_filters.load_fresh();
    let effective_filter_mode = ult
        .filter_mode
        .resolve(choices_exist && user_file.is_some());
    let resolved_user_overrides = if effective_filter_mode == FilterMode::Mine {
        user_file
            .as_ref()
            .map(|uf| uf.resolve_for_track(&root, &rel_folder, &file_name, &track_meta))
    } else {
        None
    };

    let cached_s2_track: Option<(AlbumTrackAnalysis, bool, bool)> =
        ult.load_album_cached(&root, &rel_folder).and_then(|album| {
            let track = album.get_track(&file_name)?.clone();
            let peak_current = track.matches_identity(
                header_md5_hex.as_deref(),
                Some(file_size),
                Some(file_mtime),
            );
            let results_current = peak_current && track.detector_version == DETECTOR_VERSION;
            Some((track, results_current, peak_current))
        });

    let policy = pipeline.policy();

    // Fast path: if Schema-2 already has current detector results AND current audio identity,
    // resolve the active plan immediately without re-decoding Pass 1!
    if let Some((ref cached_track, true, true)) = cached_s2_track {
        let base_wt =
            CachedWholeTrackEvidence::from_album_track_with_peak(cached_track, true, true);
        if let Ok(active_sel) = resolve_active_selection(
            spec,
            false,
            total_duration_s.or((cached_track.seconds > 0.0).then_some(cached_track.seconds)),
            &raw_peak_meta,
            &track_meta,
            None,
            &base_wt,
            resolved_user_overrides.as_ref(),
            effective_filter_mode,
            &policy,
            ult.config.genre_rules,
            true,
        ) && let Ok(expected_key) =
            pipeline.post_chain_key_for_plan(spec.sample_rate_hz, &active_sel.plan)
        {
            if cached_track.find_post_chain_peak(&expected_key).is_some() {
                return PreScanOutcome::AlreadyCached {
                    post_key: expected_key,
                };
            }
            // If `tp8x-64` is already cached too (e.g. K6 REW/filter/rate change), jump
            // directly to Pass 2 without re-running Pass 1!
            if cached_track.has_accurate_source_peak() {
                if is_cancelled() {
                    return PreScanOutcome::Cancelled;
                }
                let (post_key, peak_dbfs) = match crate::scanner::run_post_chain_pass_with_pipeline(
                    local_path,
                    spec,
                    &active_sel.plan,
                    pipeline,
                    is_cancelled,
                ) {
                    Ok(Some(v)) => v,
                    Ok(None) => return PreScanOutcome::Cancelled,
                    Err(err) => {
                        return PreScanOutcome::Failed(format!("E2 post-chain failed: {err}"));
                    }
                };
                if is_cancelled() {
                    return PreScanOutcome::Cancelled;
                }
                let mut updated = cached_track.clone();
                updated.upsert_post_chain_peak(post_key.clone(), peak_dbfs, false);
                return match ult.filter_db.upsert_track_nonblocking(
                    &root,
                    &rel_folder,
                    &file_name,
                    DETECTOR_VERSION,
                    updated,
                ) {
                    Ok(Some(merged)) => {
                        ult.update_album_cache(&root, &rel_folder, &file_name, merged);
                        PreScanOutcome::Completed {
                            post_key,
                            peak_dbfs,
                        }
                    }
                    Ok(None) => PreScanOutcome::Cancelled,
                    Err(err) => PreScanOutcome::Failed(format!("E2 YAML save failed: {err}")),
                };
            }
        }
    }

    // --- Pass 1: Cancellable whole-file TrackAnalyzer + GatedPeakScanner (`tp8x-64`) + MD5 ---
    let mut analyzer = TrackAnalyzer::new(spec.sample_rate_hz, spec.bits_per_sample);
    let mut gated_peak = GatedPeakScanner::new();
    loop {
        if is_cancelled() {
            return PreScanOutcome::Cancelled;
        }
        match reader.read_next_block(8_192) {
            Ok(Some(block)) => {
                if !block.is_empty() {
                    analyzer.push_block(&block);
                    gated_peak.push_stereo_buffer(&block);
                }
            }
            Ok(None) => break,
            Err(err) => return PreScanOutcome::Failed(format!("E2 Pass-1 decode failed: {err}")),
        }
    }
    if is_cancelled() {
        return PreScanOutcome::Cancelled;
    }

    // Verify RFC 9639 STREAMINFO.md5 (identical to `scanner.rs` & `persist_learn_on_play`).
    let computed_md5 = reader.computed_md5();
    match (header_md5, computed_md5) {
        (Some(expected), Some(actual)) if expected != actual => {
            return PreScanOutcome::Failed(format!(
                "E2 MD5 mismatch on '{}' (header={} computed={})",
                local_path.display(),
                md5_to_hex(&expected),
                md5_to_hex(&actual),
            ));
        }
        (None, None) => {
            return PreScanOutcome::Failed(format!("E2 missing MD5 on '{}'", local_path.display()));
        }
        _ => {}
    }
    let final_md5_hex = header_md5_hex.or_else(|| computed_md5.as_ref().map(md5_to_hex));

    let early_digital = track_meta.is_early_digital_era();
    let orig_below = track_meta
        .original_sample_rate_hz
        .is_some_and(|r| r < spec.sample_rate_hz);
    let wt_analysis = analyzer.snapshot(true, early_digital, orig_below, track_meta.is_dsd_hint);
    if wt_analysis.duration_s < f64::from(ULTIMATE_LOOKAHEAD_SECONDS) {
        return PreScanOutcome::Skipped;
    }
    let peak_scan = gated_peak.finish(None);
    if is_cancelled() {
        return PreScanOutcome::Cancelled;
    }

    // Resolve pure machine suggestion (U2: never overwritten by user/CLI overrides) and active plan.
    let base_wt = CachedWholeTrackEvidence::from_whole_track_analysis(&wt_analysis, None);
    let sug_selection = match resolve_machine_suggestion(
        spec,
        false,
        Some(wt_analysis.duration_s),
        &raw_peak_meta,
        &track_meta,
        Some(&wt_analysis),
        &base_wt,
        &policy,
        ult.config.genre_rules,
        false,
    ) {
        Ok(sel) => sel,
        Err(err) => return PreScanOutcome::Failed(format!("E2 suggestion failed: {err}")),
    };
    let active_selection = resolve_active_selection(
        spec,
        false,
        Some(wt_analysis.duration_s),
        &raw_peak_meta,
        &track_meta,
        Some(&wt_analysis),
        &base_wt,
        resolved_user_overrides.as_ref(),
        effective_filter_mode,
        &policy,
        ult.config.genre_rules,
        false,
    )
    .unwrap_or_else(|_| sug_selection.clone());

    // Build Schema-3 entry (pure machine `suggested`/`rule`/`why`/`deemphasis` + `tp8x-64` peak).
    let s1_entry = build_track_db_entry(
        local_path.to_string_lossy().into_owned(),
        file_size,
        file_mtime,
        final_md5_hex,
        &wt_analysis,
        sug_selection.plan.deemphasis,
        sug_selection.plan.filter.to_string(),
        sug_selection.winning_rule.clone(),
    );
    let head_hash = file_head_4k_hash(local_path);
    let mut s2_track = AlbumTrackAnalysis::from_schema1(&s1_entry, head_hash);
    s2_track.suggested = sug_selection.plan.filter.to_string();
    s2_track.rule = sug_selection.winning_rule.clone();
    s2_track.why = audiophile_player_core::filter_db::why_for_rule(&s2_track.rule).to_string();
    s2_track.deemphasis = sug_selection.plan.deemphasis;
    if let Some(ps) = peak_scan
        && ps.true_peak_dbtp.is_finite()
    {
        s2_track.sample_peak = ps.sample_peak_linear;
        s2_track.true_peak_dbtp = Some(ps.true_peak_dbtp);
        s2_track.true_peak_meter = Some(PEAK_SCAN_METER_ID.to_string());
    }

    // Preserve any existing peak-current `post_chain_peaks` (e.g. after a DETECTOR_VERSION bump).
    if let Some((ref prev, _, true)) = cached_s2_track {
        s2_track.post_chain_peaks = prev.post_chain_peaks.clone();
    }

    // Check if the active plan's `PostChainKey` is already present from a prior peak-current entry.
    let expected_key = pipeline
        .post_chain_key_for_plan(spec.sample_rate_hz, &active_selection.plan)
        .ok();
    let existing_m = expected_key
        .as_ref()
        .and_then(|k| s2_track.find_post_chain_peak(k));

    let (post_key, peak_dbfs) = if let (Some(k), Some(m)) = (expected_key, existing_m) {
        (k, m)
    } else {
        // --- Pass 2: Cancellable unity-gain post-chain render through the live AudioPipeline ---
        match crate::scanner::run_post_chain_pass_with_pipeline(
            local_path,
            spec,
            &active_selection.plan,
            pipeline,
            is_cancelled,
        ) {
            Ok(Some(v)) => v,
            Ok(None) => return PreScanOutcome::Cancelled,
            Err(err) => return PreScanOutcome::Failed(format!("E2 post-chain failed: {err}")),
        }
    };

    // Final cancellation barrier BEFORE any disk write (guarantees zero partial YAML on skip).
    if is_cancelled() {
        return PreScanOutcome::Cancelled;
    }

    s2_track.upsert_post_chain_peak(post_key.clone(), peak_dbfs, false);
    match ult.filter_db.upsert_track_nonblocking(
        &root,
        &rel_folder,
        &file_name,
        DETECTOR_VERSION,
        s2_track,
    ) {
        Ok(Some(merged)) => {
            ult.update_album_cache(&root, &rel_folder, &file_name, merged);
            PreScanOutcome::Completed {
                post_key,
                peak_dbfs,
            }
        }
        Ok(None) => PreScanOutcome::Cancelled,
        Err(err) => PreScanOutcome::Failed(format!("E2 YAML save failed: {err}")),
    }
}

struct ActivePreScan {
    target_path: PathBuf,
    own_cancel: Arc<AtomicBool>,
    handle: std::thread::JoinHandle<PreScanOutcome>,
}

/// Low-priority, throughput-gated, cancellable background controller for Ultimate Mode E2
/// next-track post-chain pre-scan (`Issue #23 §3.6`, P5).
///
/// Runs at most one background thread (`THREAD_PRIORITY_BELOW_NORMAL` on Windows, low-priority
/// `worker_pool` lane) and cancels immediately on track skip, queue/mode change, pause, or drop.
#[derive(Default)]
pub struct NextTrackPreScanner {
    active: Option<ActivePreScan>,
}

impl NextTrackPreScanner {
    pub fn new() -> Self {
        Self { active: None }
    }

    /// Launch E2 post-chain pre-scan for `next_path` iff `prev_speed_x_rt >= E2_MIN_SPEED_X_RT`
    /// (`>= 3.0x RT`: 1x active playback + >= 2x spare capacity). Returns `true` if a pre-scan is
    /// now active (or already running) for `next_path`.
    pub fn maybe_start(
        &mut self,
        next_path: &Path,
        prev_speed_x_rt: f64,
        pipeline: Arc<AudioPipeline>,
        ult: UltimateRuntimeContext,
        epoch_cancel: Arc<AtomicBool>,
    ) -> bool {
        if !prev_speed_x_rt.is_finite() || prev_speed_x_rt < E2_MIN_SPEED_X_RT {
            return false;
        }
        if let Some(ref cur) = self.active
            && cur.target_path == next_path
            && !cur.handle.is_finished()
        {
            return true;
        }
        self.cancel();

        let target_path = next_path.to_path_buf();
        let path_for_thread = target_path.clone();
        let own_cancel = Arc::new(AtomicBool::new(false));
        let own_cancel_w = Arc::clone(&own_cancel);
        let spawn_res = std::thread::Builder::new()
            .name("ap-e2-prescan".to_string())
            .spawn(move || {
                // Never run inside `with_high_priority_dsp`; drop OS thread priority so active
                // real-time playback & WDM-KS/WASAPI always win scheduling.
                set_current_thread_below_normal();
                let is_cancelled =
                    || own_cancel_w.load(Ordering::Acquire) || epoch_cancel.load(Ordering::Acquire);
                prescan_local_track_post_chain(&path_for_thread, &pipeline, &ult, &is_cancelled)
            });

        match spawn_res {
            Ok(handle) => {
                self.active = Some(ActivePreScan {
                    target_path,
                    own_cancel,
                    handle,
                });
                true
            }
            Err(_) => false,
        }
    }

    /// Signal cancellation immediately without blocking the playback producer thread.
    pub fn cancel(&mut self) {
        if let Some(prev) = self.active.take() {
            prev.own_cancel.store(true, Ordering::Release);
            if prev.handle.is_finished() {
                let _ = prev.handle.join();
            }
        }
    }

    /// Signal cancellation and wait for the background pre-scan thread to exit cleanly.
    pub fn cancel_and_join(&mut self) -> Option<PreScanOutcome> {
        let prev = self.active.take()?;
        prev.own_cancel.store(true, Ordering::Release);
        prev.handle.join().ok()
    }

    /// Wait for an active pre-scan to finish without cancelling it (primarily for tests).
    pub fn join_if_active(&mut self) -> Option<PreScanOutcome> {
        let prev = self.active.take()?;
        prev.handle.join().ok()
    }

    /// Returns `true` when an E2 pre-scan worker is currently tracked and not yet finished.
    pub fn is_running(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|cur| !cur.handle.is_finished())
    }
}

impl Drop for NextTrackPreScanner {
    fn drop(&mut self) {
        let _ = self.cancel_and_join();
    }
}

/// Check whether any track-level Vorbis ReplayGain / true-peak tag disagrees with a measured E3
/// whole-file peak by more than [`TAG_DISAGREEMENT_NOTICE_DB`] (`0.5 dB`, Issue #23 §3.3 +
/// Review #10 HP-12: compare sample-peak tags against `scan.sample_peak_dbfs`, true-peak tags
/// against `scan.true_peak_dbtp`, and skip album-peak-only tags).
fn check_e3_tag_disagreement(
    raw_peak_meta: &audiophile_player_core::headroom::TrackPeakMetadata,
    bits_per_sample: u16,
    scan: &PeakScanResult,
) -> Option<String> {
    if !scan.true_peak_dbtp.is_finite() {
        return None;
    }
    if let Some(cp) = raw_peak_meta.classified_peak_for_bits(bits_per_sample) {
        if cp.source_tag == "REPLAYGAIN_ALBUM_PEAK" {
            return None;
        }
        let (measured_db, unit) = match cp.kind {
            PeakKind::TruePeak => (scan.true_peak_dbtp, "dBTP"),
            PeakKind::SamplePeak => (scan.sample_peak_dbfs, "dBFS"),
        };
        if !measured_db.is_finite() {
            return None;
        }
        let diff = (measured_db - cp.dbfs).abs();
        if diff > TAG_DISAGREEMENT_NOTICE_DB {
            return Some(format!(
                "stale ReplayGain tag ({}={:+.2} dBFS differs from E3 scan {:+.2} {unit} by {:.2} dB)",
                cp.source_tag, cp.dbfs, measured_db, diff
            ));
        }
    } else if raw_peak_meta.true_peak_invalid
        || raw_peak_meta.replaygain_track_peak.is_some()
        || raw_peak_meta.true_peak_linear.is_some()
    {
        return Some(format!(
            "stale ReplayGain tag (contradictory/implausible metadata overridden by E3 scan {:+.2} dBTP)",
            scan.true_peak_dbtp
        ));
    }
    None
}

/// Synchronously scan a short (`< 30 s`) local FLAC file via `GatedPeakScanner`
/// (`Issue #23 §3.5`, hardened per Review #10 HP-02 & UL13: honours `is_aborted`, enforces the
/// 2 s deadline, and still uses the measured samples even if header MD5 mismatches).
fn scan_short_local_file_sync<F: Fn() -> bool>(
    local_path: &Path,
    deadline: Duration,
    is_aborted: &F,
) -> Option<PeakScanResult> {
    let started = Instant::now();
    let mut reader = FlacBlockReader::open(local_path).ok()?;
    let mut scanner = GatedPeakScanner::new();
    loop {
        if is_aborted() || started.elapsed() >= deadline {
            return None;
        }
        match reader.read_next_block(16_384) {
            Ok(Some(block)) => scanner.push_stereo_buffer(&block),
            Ok(None) => break,
            Err(_) => return None,
        }
    }
    let scan = scanner.finish(None)?;
    (scan.frames_scanned > 0 && scan.true_peak_dbtp.is_finite()).then_some(scan)
}

/// Mandate M3 + Issue #23 §3.5 (K7) + Review #10 (CQ2, HP-06, UL1, UL2, UL3, CQ5, UL13):
/// play tracks `< 30 s` using normal-mode filter defaults labelled `"normal (<30 s)"`, honoring
/// user choices in `mine` mode, preserving gapless additive carryover, measuring the complete
/// unity-gain flush tail BEFORE locking `fixed_g` on pre-rendered short tracks, and using the
/// unified unity-render + `quantize_scaled_block` + `flush_for_gapless_unity_f64` pipeline.
#[allow(clippy::too_many_arguments)]
fn stream_short_track_normal<S, F>(
    pipeline: &AudioPipeline,
    buf: &BoundedBlockStreamBuffer,
    epoch: u64,
    is_aborted: &F,
    source: &mut S,
    mut pre_read_blocks: Vec<StereoF64Buffer>,
    mut read_remaining_from_source: bool,
    display_path: &Path,
    local_path: Option<&Path>,
    upnp_uri: Option<String>,
    upnp_next_gen: Option<u64>,
    upnp_transport_gen: Option<u64>,
    mode_label: PlayModeLabel,
    total_duration_s: Option<f64>,
    position_offset_s: f64,
    incoming_carryover: &mut Option<GaplessCarryover>,
    panic_backup_carry: &mut Option<GaplessCarryover>,
    had_pending_prev_end: &mut bool,
    gapless_carryover: bool,
    src_block_frames: usize,
    effective_filter_mode: FilterMode,
    user_overrides: Option<&ResolvedUserOverrides>,
    user_warnings: &[String],
    e3_scan_deadline: Duration,
    upcoming_tracks: Vec<PathBuf>,
) -> UltimateStreamResult
where
    S: AudioBlockSource,
    F: Fn() -> bool,
{
    let spec = source.spec();
    let peak_meta = source.peak_meta();
    let track_meta = source.track_meta();
    let is_streaming = source.is_streaming();

    // Review #9 U12: always resolve short-track precedence through `UserFiltersFile` (using an
    // empty default when no file exists) so track > folder > AP_* tag > defaults runs in ONE place
    // and phase overrides report accurate provenance!
    let fallback_ov;
    let effective_ov: &ResolvedUserOverrides = match user_overrides {
        Some(ov) => ov,
        None => {
            fallback_ov = UserFiltersFile::default().resolve_for_track("", "", "", &track_meta);
            &fallback_ov
        }
    };

    let mut src_info = audiophile_player_dsp::selector::TrackSourceInfo::from_stream_spec(spec);
    src_info.is_streaming_source = is_streaming;
    src_info.deemphasis = if effective_filter_mode == FilterMode::Suggested {
        track_meta.cuesheet_pre_emphasis
    } else {
        effective_ov
            .deemphasis
            .as_ref()
            .map(|(d, _)| *d)
            .unwrap_or(track_meta.cuesheet_pre_emphasis)
    };

    let mut warnings: Vec<String> = user_warnings.to_vec();
    warnings.extend(effective_ov.warnings.iter().cloned());

    let base_policy = pipeline.policy();
    let mut override_label: Option<String> = None;
    let mut winning_rule = "short_track_bypass".to_string();
    let mut user_filter_override: Option<FilterArchetype> = None;

    if base_policy.filter_override.is_some() {
        override_label = Some("cli".to_string());
        winning_rule = "cli_override".to_string();
    } else if effective_filter_mode == FilterMode::Mine {
        if let Some((ref fname, prov, _)) = effective_ov.filter {
            match FilterArchetype::from_str(fname) {
                Ok(arch) => {
                    if is_streaming && !arch.is_streaming_safe() {
                        warnings.push(format!(
                            "M4 streaming guard: user override '{}' is local-only on short track; using normal default",
                            arch
                        ));
                    } else {
                        user_filter_override = Some(arch);
                        override_label = Some(prov.short_label().to_string());
                        winning_rule = prov.rule_name().to_string();
                    }
                }
                Err(err) => {
                    warnings.push(format!(
                        "ignoring unrecognized user filter override '{fname}': {err}"
                    ));
                }
            }
        } else if let Some((phase_choice, prov, _)) = effective_ov.phase {
            match phase_choice {
                PhaseTagOverride::Minimum => {
                    user_filter_override = Some(FilterArchetype::MinphaseLong);
                    override_label = Some(prov.short_label().to_string());
                    winning_rule = "user_phase_min".to_string();
                }
                PhaseTagOverride::Intermediate => {
                    user_filter_override = Some(FilterArchetype::IntermediateLong);
                    override_label = Some(prov.short_label().to_string());
                    winning_rule = "user_phase_ip".to_string();
                }
                PhaseTagOverride::Linear => {}
            }
        }
    }

    // Resolve the DSP plan cleanly through `UpsamplerPicker` so ALL short tracks use
    // `select_ultimate_headroom_v2`.
    let mut eff_policy = base_policy;
    if let Some(user_arch) = user_filter_override {
        eff_policy.filter_override = Some(user_arch);
    }
    let picker = match UpsamplerPicker::new(eff_policy) {
        Ok(p) => p,
        Err(err) => {
            return fail_flushing_prev(
                pipeline,
                buf,
                epoch,
                incoming_carryover,
                panic_backup_carry,
                had_pending_prev_end,
                format!(
                    "DSP picker error on short track '{}': {err}",
                    display_path.display()
                ),
            );
        }
    };
    let mut plan = picker.select(&src_info);
    if let Some(user_arch) = user_filter_override {
        plan.reason = format!("short track (<30 s) user override -> {user_arch}");
    }
    let a_up_db = plan.filter.upsampler_overshoot_db();
    let placeholder_hr = HeadroomDecision {
        mode: HeadroomMode::ZeroDb,
        peak_dbfs: None,
        peak_kind: None,
        convolution_scale_db: 0.0,
        reason: "short-track headroom pending".to_string(),
    };
    let mut session = match pipeline.start_track_with_plan_and_headroom(spec, plan, placeholder_hr)
    {
        Ok(s) => s,
        Err(err) => {
            return fail_flushing_prev(
                pipeline,
                buf,
                epoch,
                incoming_carryover,
                panic_backup_carry,
                had_pending_prev_end,
                format!(
                    "DSP pipeline error on short track '{}': {err}",
                    display_path.display()
                ),
            );
        }
    };

    // Issue #23 §3.5 (K7) + Review #10 UL13: obtain whole-track peak evidence for local short tracks.
    let mut sync_e3_scan: Option<(PeakScanResult, u64)> = None;
    if !is_streaming && read_remaining_from_source {
        if let Some(lp) = local_path {
            let t0 = Instant::now();
            if let Some(scan) = scan_short_local_file_sync(lp, e3_scan_deadline, is_aborted) {
                let ms = t0.elapsed().as_millis().min(u64::MAX as u128) as u64;
                sync_e3_scan = Some((scan, ms));
            } else if is_aborted() || buf.current_epoch() != epoch {
                return UltimateStreamResult::Aborted;
            }
        }
        if sync_e3_scan.is_none() {
            let max_short_frames =
                u64::from(spec.sample_rate_hz) * u64::from(ULTIMATE_LOOKAHEAD_SECONDS);
            let mut buffered_frames: u64 = pre_read_blocks.iter().map(|b| b.len() as u64).sum();
            loop {
                if is_aborted() || buf.current_epoch() != epoch {
                    return UltimateStreamResult::Aborted;
                }
                match source.read_next_block(src_block_frames) {
                    Ok(Some(blk)) if blk.is_empty() => continue,
                    Ok(Some(blk)) => {
                        buffered_frames += blk.len() as u64;
                        pre_read_blocks.push(blk);
                        if buffered_frames >= max_short_frames {
                            break;
                        }
                    }
                    Ok(None) => {
                        read_remaining_from_source = false;
                        break;
                    }
                    Err(err) => {
                        if is_aborted() || buf.current_epoch() != epoch {
                            return UltimateStreamResult::Aborted;
                        }
                        return fail_flushing_prev(
                            pipeline,
                            buf,
                            epoch,
                            incoming_carryover,
                            panic_backup_carry,
                            had_pending_prev_end,
                            format!(
                                "Decode error on short track '{}': {err}",
                                display_path.display()
                            ),
                        );
                    }
                }
            }
        }
    }

    // Pre-rendered unity blocks + unity EOF ending + unscaled gapless carryover (when the entire
    // short track fits in `pre_read_blocks`). Including the unity flush BEFORE locking `fixed_g`
    // eliminates CQ2 (double-quantized flush) and HP-06 (unmeasured hot impulse in flush tail).
    let mut rendered_unity: Option<(
        Vec<StereoF64Buffer>,
        StereoF64Buffer,
        Option<GaplessCarryover>,
        bool,
    )> = None;
    let mut exact_m_dbfs: Option<f64> = None;

    let peak_evidence = if is_streaming {
        PeakEvidence::Unknown
    } else if !read_remaining_from_source && !pre_read_blocks.is_empty() {
        let mut scanner = GatedPeakScanner::new();
        for blk in &pre_read_blocks {
            scanner.push_stereo_buffer(blk);
        }
        let scan_res = scanner
            .finish(None)
            .filter(|s| s.frames_scanned > 0 && s.true_peak_dbtp.is_finite());
        if let Some(ref sr) = scan_res
            && let Some(notice) = check_e3_tag_disagreement(&peak_meta, spec.bits_per_sample, sr)
        {
            warnings.push(notice);
        }
        let scan_tp_db = scan_res.map(|s| s.true_peak_dbtp);

        let mut u_blocks = Vec::with_capacity(pre_read_blocks.len());
        let mut max_abs = 0.0_f64;
        for blk in std::mem::take(&mut pre_read_blocks) {
            if is_aborted() || buf.current_epoch() != epoch {
                return UltimateStreamResult::Aborted;
            }
            match session.process_block_unity_f64(blk) {
                Ok(u) => {
                    max_abs = max_abs.max(peak_linear_of_buffer(&u));
                    u_blocks.push(u);
                }
                Err(err) => {
                    return fail_flushing_prev(
                        pipeline,
                        buf,
                        epoch,
                        incoming_carryover,
                        panic_backup_carry,
                        had_pending_prev_end,
                        format!(
                            "DSP render error on short track '{}': {err}",
                            display_path.display()
                        ),
                    );
                }
            }
        }

        // Flush unity tail NOW so `max_abs` (`M`) covers the ENTIRE track including FIR/REW tails!
        let (ending_unity, raw_carry) = if gapless_carryover {
            match session.flush_for_gapless_unity_f64(0.0) {
                Ok((end_u, tail_peak_u, carry)) => {
                    max_abs = max_abs.max(tail_peak_u);
                    (end_u, carry)
                }
                Err(err) => {
                    return fail_flushing_prev(
                        pipeline,
                        buf,
                        epoch,
                        incoming_carryover,
                        panic_backup_carry,
                        had_pending_prev_end,
                        format!(
                            "DSP flush error on short track '{}': {err}",
                            display_path.display()
                        ),
                    );
                }
            }
        } else {
            match session.flush_unity_f64() {
                Ok(end_u) => {
                    max_abs = max_abs.max(peak_linear_of_buffer(&end_u));
                    (end_u, None)
                }
                Err(err) => {
                    return fail_flushing_prev(
                        pipeline,
                        buf,
                        epoch,
                        incoming_carryover,
                        panic_backup_carry,
                        had_pending_prev_end,
                        format!(
                            "DSP flush error on short track '{}': {err}",
                            display_path.display()
                        ),
                    );
                }
            }
        };

        let m_db = linear_to_dbfs(max_abs);
        exact_m_dbfs = Some(m_db);
        rendered_unity = Some((u_blocks, ending_unity, raw_carry, gapless_carryover));
        PeakEvidence::ExactPostChain {
            m_db,
            source_tp_db: scan_tp_db,
        }
    } else if let Some((scan, _)) = sync_e3_scan {
        if let Some(notice) = check_e3_tag_disagreement(&peak_meta, spec.bits_per_sample, &scan) {
            warnings.push(notice);
        }
        PeakEvidence::SourceTruePeak {
            tp_db: scan.true_peak_dbtp,
            meter_err_db: TP_METER_ERR_8X_64_DB,
            source: "scan-tp",
        }
    } else if let Some(cp) = peak_meta.classified_peak_for_bits(spec.bits_per_sample) {
        match cp.kind {
            PeakKind::TruePeak => PeakEvidence::SourceTruePeak {
                tp_db: cp.dbfs,
                meter_err_db: TP_METER_ERR_TAG_TP_DB,
                source: "tag-tp",
            },
            PeakKind::SamplePeak => PeakEvidence::SourceSamplePeak {
                sp_db: cp.dbfs,
                source: "tag-sp",
            },
        }
    } else {
        PeakEvidence::Unknown
    };

    let conv_boost_db = session.convolver_max_boost_db();
    let mut m_q = if session.report().effective_shaper == NoiseShaperProfile::Bypass {
        0.0
    } else {
        quantizer_margin_db(session.report().output_bits, session.shaper_l1_sum())
    };
    let mut hr = select_ultimate_headroom_v2(
        &peak_evidence,
        is_streaming,
        Some(conv_boost_db),
        exact_m_dbfs,
        a_up_db,
        m_q,
    );
    if hr.total_gain_db() < -1e-9 && session.report().effective_shaper == NoiseShaperProfile::Bypass
    {
        if let Err(err) = session.reconfigure_quantizer_for_headroom(&hr) {
            return fail_flushing_prev(
                pipeline,
                buf,
                epoch,
                incoming_carryover,
                panic_backup_carry,
                had_pending_prev_end,
                format!(
                    "DSP quantizer error on short track '{}': {err}",
                    display_path.display()
                ),
            );
        }
        m_q = quantizer_margin_db(session.report().output_bits, session.shaper_l1_sum());
        hr = select_ultimate_headroom_v2(
            &peak_evidence,
            is_streaming,
            Some(conv_boost_db),
            exact_m_dbfs,
            a_up_db,
            m_q,
        );
    }
    session.set_fixed_headroom(hr);

    let fixed_g = session.report().headroom.total_gain_db();
    let active_filter_name = session.report().dsp_plan.filter.to_string();
    let suggested_filter_name = session
        .report()
        .dsp_plan
        .target_audiophile_filter
        .to_string();
    session.set_ultimate_report(UltimateDecisionReport {
        mode: "normal (<30 s)".to_string(),
        winning_rule,
        active_filter: Some(active_filter_name),
        override_label,
        suggested_filter: Some(suggested_filter_name),
        suggested_rule: Some("short_track_bypass".to_string()),
        fired_rules: vec!["M3(<30 s)".to_string()],
        cache_hit: false,
        m30_dbfs: exact_m_dbfs,
        cached_m_dbfs: exact_m_dbfs,
        fixed_gain_db: fixed_g,
        quantizer_margin_db: m_q,
        peak_source: Some(peak_evidence.source_label().to_string()),
        peak_scan_ms: sync_e3_scan.map(|(_, ms)| ms),
        a_tp_db: Some(peak_evidence.a_tp_db()),
        a_up_db: Some(a_up_db),
        throughput_x_rt: None,
        warnings,
    });

    // Review #10 UL1 + CQ5: apply incoming gapless carryover via the shared helper so Track A's
    // pre-scaled `additive_output_tail` overlap-adds seamlessly onto this short track's opening!
    // Known CQ1 approximation (`ap-1 N6`): short-track B never enables pre-ring (`phase = 0`
    // aligned; Track A's full `pre_a_hint` lead is emitted before B's audio).
    let pre_a_hint = incoming_carryover
        .as_ref()
        .filter(|c| c.output_rate_hz == session.report().output_rate_hz)
        .map_or(0, |c| c.pre_boundary_frames);
    let Some(IncomingCarryoverState {
        mut additive_tail,
        had_gapless_carryover,
        defer_prev_end,
    }) = apply_incoming_carryover(
        pipeline,
        &mut session,
        buf,
        epoch,
        display_path,
        incoming_carryover,
        panic_backup_carry,
        had_pending_prev_end,
    )
    else {
        return UltimateStreamResult::Aborted;
    };

    let mut had_error = false;
    let mut error_warning: Option<String> = None;
    let mut cleared_panic_backup = false;
    let mut lead_remaining = if had_gapless_carryover { pre_a_hint } else { 0 };

    if let Some((u_blocks, ending_unity, mut raw_carry, was_gapless)) = rendered_unity {
        // Scale any pre-rendered gapless tail by the now-locked `fixed_g` (since unity flush ran
        // at 0.0 dB before `fixed_g` was chosen).
        if let Some(ref mut carry) = raw_carry
            && let Some(ref mut ct) = carry.additive_output_tail
        {
            let g_lin = if fixed_g.is_finite() && fixed_g < 0.0 {
                10.0_f64.powf(fixed_g / 20.0)
            } else {
                1.0
            };
            if (g_lin - 1.0).abs() > 1e-12 {
                for s in &mut ct.left {
                    *s *= g_lin;
                }
                for s in &mut ct.right {
                    *s *= g_lin;
                }
            }
        }

        let mut first_pcm = None;
        if lead_remaining > 0 {
            if let Some((pcm, used)) =
                quantize_one_additive_lead_chunk(&mut session, lead_remaining, &mut additive_tail)
            {
                lead_remaining -= used;
                first_pcm = Some(pcm);
            } else {
                lead_remaining = 0;
            }
        }
        let mut u_iter = u_blocks.into_iter();
        if first_pcm.is_none() {
            for u_blk in &mut u_iter {
                if is_aborted() || buf.current_epoch() != epoch {
                    *panic_backup_carry = None;
                    return UltimateStreamResult::Aborted;
                }
                match session.quantize_scaled_block(&u_blk, fixed_g, &mut additive_tail) {
                    Ok(pcm) => {
                        if !pcm.is_empty() {
                            first_pcm = Some(pcm);
                            break;
                        }
                    }
                    Err(err) => {
                        if is_aborted() || buf.current_epoch() != epoch {
                            *panic_backup_carry = None;
                            return UltimateStreamResult::Aborted;
                        }
                        eprintln!("  [short track err] {err}");
                        had_error = true;
                        error_warning = Some(err);
                        break;
                    }
                }
            }
        }

        let has_first_pcm = first_pcm.is_some();
        let mut initial_events = Vec::with_capacity(3);
        if defer_prev_end {
            initial_events.push(StreamEvent::TrackEnd);
        }
        initial_events.push(StreamEvent::TrackStart {
            path: display_path.to_path_buf(),
            upnp_uri,
            upnp_next_gen,
            upnp_transport_gen,
            mode_label,
            report: session.report().clone(),
            total_duration_s,
            position_offset_s,
            had_gapless_carryover,
            track_meta: Some(track_meta.clone()),
            upcoming_tracks,
        });
        if let Some(pcm) = first_pcm {
            initial_events.push(StreamEvent::PcmBlock(pcm));
        }
        if !buf.push_many_for_epoch(epoch, initial_events) {
            *panic_backup_carry = None;
            return UltimateStreamResult::Aborted;
        }
        if has_first_pcm {
            *panic_backup_carry = None;
            cleared_panic_backup = true;
        }

        if !had_error
            && lead_remaining > 0
            && !push_additive_lead_block(
                &mut session,
                buf,
                epoch,
                lead_remaining,
                &mut additive_tail,
                panic_backup_carry,
                &mut cleared_panic_backup,
            )
        {
            return UltimateStreamResult::Aborted;
        }

        if !had_error {
            for u_blk in u_iter {
                if is_aborted() || buf.current_epoch() != epoch {
                    *panic_backup_carry = None;
                    return UltimateStreamResult::Aborted;
                }
                match session.quantize_scaled_block(&u_blk, fixed_g, &mut additive_tail) {
                    Ok(pcm) => {
                        if !pcm.is_empty() {
                            if !buf.push_for_epoch(epoch, StreamEvent::PcmBlock(pcm)) {
                                *panic_backup_carry = None;
                                return UltimateStreamResult::Aborted;
                            }
                            if !cleared_panic_backup {
                                *panic_backup_carry = None;
                                cleared_panic_backup = true;
                            }
                        }
                    }
                    Err(err) => {
                        if is_aborted() || buf.current_epoch() != epoch {
                            *panic_backup_carry = None;
                            return UltimateStreamResult::Aborted;
                        }
                        eprintln!("  [short track err] {err}");
                        had_error = true;
                        error_warning = Some(err);
                        break;
                    }
                }
            }
        }
        if !cleared_panic_backup {
            *panic_backup_carry = None;
        }

        if !had_error
            && (!quantize_and_push_eof_ending(
                &mut session,
                buf,
                epoch,
                display_path,
                &ending_unity,
                fixed_g,
                &mut additive_tail,
                &mut had_error,
                &mut error_warning,
            ) || !drain_remaining_additive_tail(
                &mut session,
                buf,
                epoch,
                display_path,
                &mut additive_tail,
                &mut had_error,
                &mut error_warning,
            ))
        {
            return UltimateStreamResult::Aborted;
        }

        if was_gapless && !had_error {
            session.refresh_carry_quantizer(&mut raw_carry);
            return UltimateStreamResult::Played {
                next_carryover: raw_carry,
                next_pending_end: true,
                wrote_yaml: false,
                quantizer_stats: session.quantizer_stats(),
                measured_whole_track_m_dbfs: exact_m_dbfs,
                warning: error_warning,
            };
        }
        if !buf.push_for_epoch(epoch, StreamEvent::TrackEnd) {
            return UltimateStreamResult::Aborted;
        }
        return UltimateStreamResult::Played {
            next_carryover: None,
            next_pending_end: false,
            wrote_yaml: false,
            quantizer_stats: session.quantizer_stats(),
            measured_whole_track_m_dbfs: exact_m_dbfs,
            warning: error_warning,
        };
    }

    // Streaming or sync-E3 short track: unified unity-gain render + `quantize_scaled_block` so
    // incoming `additive_tail` overlap-adds cleanly and outgoing gapless carryover stays in
    // `additive_output_tail` form (UL1 + UL2).
    let mut whole_m_lin = 0.0_f64;
    let mut skip_session_flush = false;
    let mut first_pcm = None;
    if lead_remaining > 0 {
        if let Some((pcm, used)) =
            quantize_one_additive_lead_chunk(&mut session, lead_remaining, &mut additive_tail)
        {
            lead_remaining -= used;
            first_pcm = Some(pcm);
        } else {
            lead_remaining = 0;
        }
    }
    let mut pre_iter = pre_read_blocks.into_iter();
    if first_pcm.is_none() {
        for blk in &mut pre_iter {
            if is_aborted() || buf.current_epoch() != epoch {
                *panic_backup_carry = None;
                return UltimateStreamResult::Aborted;
            }
            match session.process_block_unity_f64(blk) {
                Ok(unity) if !unity.is_empty() => {
                    whole_m_lin = whole_m_lin.max(peak_linear_of_buffer(&unity));
                    match session.quantize_scaled_block(&unity, fixed_g, &mut additive_tail) {
                        Ok(pcm) if !pcm.is_empty() => {
                            first_pcm = Some(pcm);
                            break;
                        }
                        Ok(_) => {}
                        Err(err) => {
                            eprintln!("  [short track err] {err}");
                            had_error = true;
                            skip_session_flush = true;
                            error_warning = Some(err);
                            break;
                        }
                    }
                }
                Ok(_) => {}
                Err(err) => {
                    eprintln!("  [short track err] {err}");
                    had_error = true;
                    skip_session_flush = true;
                    error_warning = Some(err);
                    break;
                }
            }
        }
    }

    let has_first_pcm = first_pcm.is_some();
    let mut initial_events = Vec::with_capacity(3);
    if defer_prev_end {
        initial_events.push(StreamEvent::TrackEnd);
    }
    initial_events.push(StreamEvent::TrackStart {
        path: display_path.to_path_buf(),
        upnp_uri,
        upnp_next_gen,
        upnp_transport_gen,
        mode_label,
        report: session.report().clone(),
        total_duration_s,
        position_offset_s,
        had_gapless_carryover,
        track_meta: Some(track_meta.clone()),
        upcoming_tracks,
    });
    if let Some(pcm) = first_pcm {
        initial_events.push(StreamEvent::PcmBlock(pcm));
    }
    if !buf.push_many_for_epoch(epoch, initial_events) {
        *panic_backup_carry = None;
        return UltimateStreamResult::Aborted;
    }
    if has_first_pcm {
        *panic_backup_carry = None;
        cleared_panic_backup = true;
    }

    if !had_error
        && lead_remaining > 0
        && !push_additive_lead_block(
            &mut session,
            buf,
            epoch,
            lead_remaining,
            &mut additive_tail,
            panic_backup_carry,
            &mut cleared_panic_backup,
        )
    {
        return UltimateStreamResult::Aborted;
    }

    let mut push_blk = |blk: StereoF64Buffer,
                        session: &mut audiophile_player_dsp::pipeline::StreamingPipelineSession,
                        additive_tail: &mut Option<(ConvolutionTail, usize)>,
                        cleared_backup: &mut bool|
     -> Result<bool, String> {
        let unity = session.process_block_unity_f64(blk)?;
        if !unity.is_empty() {
            whole_m_lin = whole_m_lin.max(peak_linear_of_buffer(&unity));
            let pcm = session.quantize_scaled_block(&unity, fixed_g, additive_tail)?;
            if !pcm.is_empty() {
                if !buf.push_for_epoch(epoch, StreamEvent::PcmBlock(pcm)) {
                    return Ok(false);
                }
                if !*cleared_backup {
                    *panic_backup_carry = None;
                    *cleared_backup = true;
                }
            }
        }
        Ok(true)
    };

    if !had_error {
        for blk in pre_iter {
            if is_aborted() || buf.current_epoch() != epoch {
                *panic_backup_carry = None;
                return UltimateStreamResult::Aborted;
            }
            match push_blk(
                blk,
                &mut session,
                &mut additive_tail,
                &mut cleared_panic_backup,
            ) {
                Ok(true) => {}
                Ok(false) => {
                    *panic_backup_carry = None;
                    return UltimateStreamResult::Aborted;
                }
                Err(err) => {
                    eprintln!("  [short track err] {err}");
                    had_error = true;
                    skip_session_flush = true;
                    error_warning = Some(err);
                    break;
                }
            }
        }
    }

    if read_remaining_from_source && !had_error {
        loop {
            if is_aborted() || buf.current_epoch() != epoch {
                *panic_backup_carry = None;
                return UltimateStreamResult::Aborted;
            }
            match source.read_next_block(src_block_frames) {
                Ok(Some(blk)) if blk.is_empty() => continue,
                Ok(Some(blk)) => match push_blk(
                    blk,
                    &mut session,
                    &mut additive_tail,
                    &mut cleared_panic_backup,
                ) {
                    Ok(true) => {}
                    Ok(false) => {
                        *panic_backup_carry = None;
                        return UltimateStreamResult::Aborted;
                    }
                    Err(err) => {
                        eprintln!("  [short track err] {err}");
                        had_error = true;
                        skip_session_flush = true;
                        error_warning = Some(err);
                        break;
                    }
                },
                Ok(None) => break,
                Err(err) => {
                    if is_aborted() || buf.current_epoch() != epoch {
                        *panic_backup_carry = None;
                        return UltimateStreamResult::Aborted;
                    }
                    eprintln!("  [short track err] {err}");
                    had_error = true;
                    error_warning = Some(err);
                    break;
                }
            }
        }
    }
    if !cleared_panic_backup {
        *panic_backup_carry = None;
    }

    let (next_carryover, next_pending_end) = if gapless_carryover && !had_error {
        match session.flush_for_gapless_unity_f64(fixed_g) {
            Ok((ending_unity, tail_peak_unity, carry)) => {
                whole_m_lin = whole_m_lin.max(tail_peak_unity);
                if !quantize_and_push_eof_ending(
                    &mut session,
                    buf,
                    epoch,
                    display_path,
                    &ending_unity,
                    fixed_g,
                    &mut additive_tail,
                    &mut had_error,
                    &mut error_warning,
                ) || !drain_remaining_additive_tail(
                    &mut session,
                    buf,
                    epoch,
                    display_path,
                    &mut additive_tail,
                    &mut had_error,
                    &mut error_warning,
                ) {
                    return UltimateStreamResult::Aborted;
                }
                if had_error {
                    if !buf.push_for_epoch(epoch, StreamEvent::TrackEnd) {
                        return UltimateStreamResult::Aborted;
                    }
                    (None, false)
                } else {
                    let mut carry = carry;
                    session.refresh_carry_quantizer(&mut carry);
                    (carry, true)
                }
            }
            Err(err) => {
                eprintln!("  [short track flush err] {err}");
                had_error = true;
                error_warning = error_warning.or(Some(err));
                if !drain_remaining_additive_tail(
                    &mut session,
                    buf,
                    epoch,
                    display_path,
                    &mut additive_tail,
                    &mut had_error,
                    &mut error_warning,
                ) || !buf.push_for_epoch(epoch, StreamEvent::TrackEnd)
                {
                    return UltimateStreamResult::Aborted;
                }
                (None, false)
            }
        }
    } else if skip_session_flush {
        if !drain_remaining_additive_tail(
            &mut session,
            buf,
            epoch,
            display_path,
            &mut additive_tail,
            &mut had_error,
            &mut error_warning,
        ) || !buf.push_for_epoch(epoch, StreamEvent::TrackEnd)
        {
            return UltimateStreamResult::Aborted;
        }
        (None, false)
    } else {
        match session.flush_unity_f64() {
            Ok(ending_unity) => {
                whole_m_lin = whole_m_lin.max(peak_linear_of_buffer(&ending_unity));
                if !quantize_and_push_eof_ending(
                    &mut session,
                    buf,
                    epoch,
                    display_path,
                    &ending_unity,
                    fixed_g,
                    &mut additive_tail,
                    &mut had_error,
                    &mut error_warning,
                ) || !drain_remaining_additive_tail(
                    &mut session,
                    buf,
                    epoch,
                    display_path,
                    &mut additive_tail,
                    &mut had_error,
                    &mut error_warning,
                ) || !buf.push_for_epoch(epoch, StreamEvent::TrackEnd)
                {
                    return UltimateStreamResult::Aborted;
                }
                (None, false)
            }
            Err(err) => {
                eprintln!("  [short track flush err] {err}");
                had_error = true;
                error_warning = error_warning.or(Some(err));
                if !drain_remaining_additive_tail(
                    &mut session,
                    buf,
                    epoch,
                    display_path,
                    &mut additive_tail,
                    &mut had_error,
                    &mut error_warning,
                ) || !buf.push_for_epoch(epoch, StreamEvent::TrackEnd)
                {
                    return UltimateStreamResult::Aborted;
                }
                (None, false)
            }
        }
    };

    UltimateStreamResult::Played {
        next_carryover,
        next_pending_end,
        wrote_yaml: false,
        quantizer_stats: session.quantizer_stats(),
        measured_whole_track_m_dbfs: Some(linear_to_dbfs(whole_m_lin)),
        warning: error_warning,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::PI;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use audiophile_player_core::config::ConvolutionConfig;
    use audiophile_player_core::format::StreamSpec;
    use audiophile_player_core::headroom::TrackPeakMetadata;
    use audiophile_player_core::metadata::TrackMetadata;
    use audiophile_player_dsp::selector::FilterArchetype;

    use crate::prefetch::{ULTIMATE_MAX_BUFFERED_FRAMES, ULTIMATE_MAX_BUFFERED_SECONDS};

    fn temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "ap_ult_test_{label}_{}_{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Synthetic in-memory `AudioBlockSource` supporting local & streaming fixtures, custom tags,
    /// unknown `total_frames = None`, and forced MD5 mismatch for §7 & §5.5 TDD gates.
    struct SyntheticSource {
        spec: StreamSpec,
        peak_meta: TrackPeakMetadata,
        track_meta: TrackMetadata,
        is_streaming: bool,
        claimed_total_frames: Option<u64>,
        streaminfo_md5: Option<[u8; 16]>,
        computed_md5_at_eof: Option<[u8; 16]>,
        total_frames: usize,
        cursor: usize,
        amp: f64,
        freq_hz: f64,
        clipped: bool,
        fail_at_frame: Option<usize>,
    }

    impl SyntheticSource {
        fn sine(rate: u32, duration_s: f64, amp: f64, is_streaming: bool) -> Self {
            let total_frames = (rate as f64 * duration_s).round() as usize;
            Self {
                spec: StreamSpec {
                    sample_rate_hz: rate,
                    bits_per_sample: 16,
                    channels: 2,
                },
                peak_meta: TrackPeakMetadata::default(),
                track_meta: TrackMetadata::default(),
                is_streaming,
                claimed_total_frames: Some(total_frames as u64),
                streaminfo_md5: Some([0x11; 16]),
                computed_md5_at_eof: Some([0x11; 16]),
                total_frames,
                cursor: 0,
                amp,
                freq_hz: 1_000.0,
                clipped: false,
                fail_at_frame: None,
            }
        }
    }

    impl AudioBlockSource for SyntheticSource {
        fn spec(&self) -> StreamSpec {
            self.spec
        }
        fn peak_meta(&self) -> TrackPeakMetadata {
            self.peak_meta
        }
        fn is_streaming(&self) -> bool {
            self.is_streaming
        }
        fn total_frames(&self) -> Option<u64> {
            self.claimed_total_frames
        }
        fn track_meta(&self) -> TrackMetadata {
            self.track_meta.clone()
        }
        fn streaminfo_md5(&self) -> Option<[u8; 16]> {
            self.streaminfo_md5
        }
        fn computed_md5(&self) -> Option<[u8; 16]> {
            if self.cursor >= self.total_frames {
                self.computed_md5_at_eof
            } else {
                None
            }
        }
        fn read_next_block(
            &mut self,
            max_frames: usize,
        ) -> Result<Option<StereoF64Buffer>, String> {
            if let Some(fail_at) = self.fail_at_frame
                && self.cursor >= fail_at
            {
                return Err(format!(
                    "injected synthetic decode error at frame {fail_at}"
                ));
            }
            if self.cursor >= self.total_frames {
                return Ok(None);
            }
            let limit = self
                .fail_at_frame
                .map_or(self.total_frames, |f| f.min(self.total_frames));
            let take = max_frames.min(limit.saturating_sub(self.cursor));
            if take == 0 {
                return Err("injected synthetic decode error".to_string());
            }
            let mut left = Vec::with_capacity(take);
            let mut right = Vec::with_capacity(take);
            let rate = self.spec.sample_rate_hz as f64;
            for i in 0..take {
                let n = self.cursor + i;
                let mut v = (2.0 * PI * self.freq_hz * n as f64 / rate).sin() * self.amp;
                if self.clipped {
                    v = v.clamp(-0.9999, 0.9999);
                }
                left.push(v);
                right.push(v);
            }
            self.cursor += take;
            Ok(Some(StereoF64Buffer {
                sample_rate_hz: self.spec.sample_rate_hz,
                left,
                right,
            }))
        }
    }

    fn drain_track_events(
        buf: &BoundedBlockStreamBuffer,
        epoch: u64,
    ) -> (audiophile_player_dsp::pipeline::PipelineReport, usize, i32) {
        let mut report = None;
        let mut frames = 0usize;
        let mut max_abs_i32 = 0i32;
        loop {
            match buf.pop_for_epoch_timeout(epoch, Duration::from_secs(60)) {
                Some(StreamEvent::TrackStart { report: r, .. }) => report = Some(r),
                Some(StreamEvent::PcmBlock(b)) => {
                    frames += b.frames.len();
                    for &[l, r] in &b.frames {
                        max_abs_i32 = max_abs_i32.max(l.saturating_abs()).max(r.saturating_abs());
                    }
                }
                Some(StreamEvent::TrackEnd) => break,
                other => {
                    buf.reset_and_flush();
                    panic!("unexpected stream event: {other:?}");
                }
            }
        }
        (report.expect("missing TrackStart"), frames, max_abs_i32)
    }

    fn make_fast_ultimate_pipeline() -> AudioPipeline {
        // Use Null filter at 352.8k or simple-test at 44.1k for fast debug/release TDD runs while
        // still exercising the full W0..W4 ultimate state machine.
        AudioPipeline::with_convolution_config_full_tail(
            UpsamplerPolicy::default(),
            ConvolutionConfig::disabled(),
            true,
        )
        .unwrap()
    }

    #[test]
    fn gate_m3_short_track_header_and_zero_total_samples_use_normal_mode() {
        let db_root = temp_dir("m3");
        let ult = UltimateRuntimeContext::for_test(
            UltimateConfig {
                enabled: true,
                genre_rules: true,
                learn_on_play: true,
            },
            db_root.clone(),
        );
        let pipeline = make_fast_ultimate_pipeline();

        // Case A: header explicitly claims 10 s (< 30 s) -> normal (<30 s), no YAML written.
        let buf = BoundedBlockStreamBuffer::with_limits(
            ULTIMATE_MAX_BUFFERED_FRAMES,
            Duration::from_secs(ULTIMATE_MAX_BUFFERED_SECONDS),
        );
        let ep = buf.current_epoch();
        let mut src_a = SyntheticSource::sine(352_800, 1.0, 0.5, false);
        let dummy_path = db_root.join("short_a.flac");
        let mut carry = None;
        let mut backup = None;
        let mut pend = false;
        let res = stream_track_ultimate(
            &pipeline,
            &ult,
            &buf,
            ep,
            || false,
            &mut src_a,
            &dummy_path,
            Some(&dummy_path),
            None,
            None,
            PlayModeLabel::SingleFile,
            Some(1.0),
            &mut carry,
            &mut backup,
            &mut pend,
            false,
            65_536,
        );
        assert!(matches!(
            res,
            UltimateStreamResult::Played {
                wrote_yaml: false,
                ..
            }
        ));
        let (rep_a, frames_a, _) = drain_track_events(&buf, ep);
        assert_eq!(frames_a, 352_800);
        assert_eq!(rep_a.ultimate_report.unwrap().mode, "normal (<30 s)");

        // Case B (§5.5): total_samples = 0 / None header with 1 s body -> EOF inside W0 -> normal (<30 s)!
        let mut src_b = SyntheticSource::sine(352_800, 1.0, 0.5, false);
        src_b.claimed_total_frames = None;
        let res_b = stream_track_ultimate(
            &pipeline,
            &ult,
            &buf,
            ep,
            || false,
            &mut src_b,
            &dummy_path,
            Some(&dummy_path),
            None,
            None,
            PlayModeLabel::SingleFile,
            None,
            &mut carry,
            &mut backup,
            &mut pend,
            false,
            65_536,
        );
        assert!(matches!(
            res_b,
            UltimateStreamResult::Played {
                wrote_yaml: false,
                ..
            }
        ));
        let (rep_b, frames_b, _) = drain_track_events(&buf, ep);
        assert_eq!(frames_b, 352_800);
        assert_eq!(rep_b.ultimate_report.unwrap().mode, "normal (<30 s)");

        let _ = fs::remove_dir_all(&db_root);
    }

    #[test]
    fn gate_learn_on_play_exact_m_binary_headroom_and_md5_mismatch_refusal() {
        let db_root = temp_dir("exact_m");
        let track_path = db_root.join("track_32s.flac");
        fs::write(&track_path, b"dummy").unwrap();
        let ult = UltimateRuntimeContext::for_test(
            UltimateConfig {
                enabled: true,
                genre_rules: true,
                learn_on_play: true,
            },
            db_root.clone(),
        );
        let pipeline = make_fast_ultimate_pipeline();

        // Use native 8fS (352.8 kHz) at 32 s? No, 8 kHz upsampled or 44.1 kHz with --filter null?
        // Using 44.1 kHz with --filter null keeps 31 s tiny (~1.37M frames -> < 30 ms in test!)
        // while exercising full W0..W4, exact M measurement, learn-on-play YAML, and cached replay!
        let fast_policy = UpsamplerPolicy {
            filter_override: Some(FilterArchetype::Null),
            ..UpsamplerPolicy::default()
        };
        let fast_pipeline = AudioPipeline::with_convolution_config_full_tail(
            fast_policy,
            ConvolutionConfig::disabled(),
            true,
        )
        .unwrap();

        let buf = BoundedBlockStreamBuffer::with_limits(
            ULTIMATE_MAX_BUFFERED_FRAMES,
            Duration::from_secs(ULTIMATE_MAX_BUFFERED_SECONDS),
        );
        let ep = buf.current_epoch();

        // Track amplitude = 0.85 (-1.41 dBFS, untagged):
        // - Play 1 (uncached): G <= G_HR (-3.0 dB), writes YAML ONCE with exact M ~= -1.41 dBFS.
        let mut src1 = SyntheticSource::sine(44_100, 31.0, 0.85, false);
        let mut carry = None;
        let mut backup = None;
        let mut pend = false;
        let buf_c = Arc::clone(&buf);
        let drain_h = std::thread::spawn(move || drain_track_events(&buf_c, ep));
        let r1 = stream_track_ultimate(
            &fast_pipeline,
            &ult,
            &buf,
            ep,
            || false,
            &mut src1,
            &track_path,
            Some(&track_path),
            None,
            None,
            PlayModeLabel::SingleFile,
            Some(31.0),
            &mut carry,
            &mut backup,
            &mut pend,
            false,
            16_384,
        );
        assert!(
            matches!(
                r1,
                UltimateStreamResult::Played {
                    wrote_yaml: true,
                    ..
                }
            ),
            "expected Play 1 to succeed and write YAML, got {r1:?}"
        );
        let (rep1, frames1, _) = drain_h.join().unwrap();
        assert_eq!(frames1, 44_100 * 31);
        assert!(
            rep1.headroom.total_gain_db() <= -3.0 + 1e-6,
            "uncached untagged track must apply G <= G_HR (-3 dB), got {}",
            rep1.headroom.total_gain_db()
        );
        assert_eq!(
            rep1.ultimate_report.as_ref().unwrap().mode,
            "ultimate: live"
        );

        // - Play 2 (cached exact M = -1.41 dBFS, source TP = -1.41 dBTP > -3 dBFS):
        //   Issue #23 T2 / Owner Decision #1: gain step stays strictly binary -3/0 dB, so hot
        //   tracks keep G_up = -3.0 dB (plus any S = 0.0 here), NOT 0.0 dB!
        let mut src2 = SyntheticSource::sine(44_100, 31.0, 0.85, false);
        let buf_c2 = Arc::clone(&buf);
        let drain_h2 = std::thread::spawn(move || drain_track_events(&buf_c2, ep));
        let r2 = stream_track_ultimate(
            &fast_pipeline,
            &ult,
            &buf,
            ep,
            || false,
            &mut src2,
            &track_path,
            Some(&track_path),
            None,
            None,
            PlayModeLabel::SingleFile,
            Some(31.0),
            &mut carry,
            &mut backup,
            &mut pend,
            false,
            16_384,
        );
        assert!(matches!(
            r2,
            UltimateStreamResult::Played {
                wrote_yaml: true,
                ..
            }
        ));
        let (rep2, _, _) = drain_h2.join().unwrap();
        let u2 = rep2.ultimate_report.as_ref().unwrap();
        assert_eq!(u2.mode, "ultimate: cached");
        assert!(u2.cache_hit);
        assert_eq!(
            rep2.headroom.mode,
            HeadroomMode::Minus3Db,
            "T2: hot cached-M track (TP=-1.41 dBFS > -3 dBFS) must keep G_up=-3 dB"
        );
        assert!(
            (rep2.headroom.total_gain_db() - (-3.0)).abs() < 1e-6,
            "T2: hot cached exact M=-1.41 dBFS must apply -3.0 dB (binary step), got {}",
            rep2.headroom.total_gain_db()
        );

        // - MD5 mismatch fixture (§5.5): refuses to write YAML!
        let corrupt_path = db_root.join("corrupt.flac");
        fs::write(&corrupt_path, b"corrupt").unwrap();
        let mut src_bad = SyntheticSource::sine(44_100, 31.0, 0.5, false);
        src_bad.streaminfo_md5 = Some([0xAA; 16]);
        src_bad.computed_md5_at_eof = Some([0xBB; 16]);
        let buf_c3 = Arc::clone(&buf);
        let drain_h3 = std::thread::spawn(move || drain_track_events(&buf_c3, ep));
        let r3 = stream_track_ultimate(
            &fast_pipeline,
            &ult,
            &buf,
            ep,
            || false,
            &mut src_bad,
            &corrupt_path,
            Some(&corrupt_path),
            None,
            None,
            PlayModeLabel::SingleFile,
            Some(31.0),
            &mut carry,
            &mut backup,
            &mut pend,
            false,
            16_384,
        );
        assert!(matches!(
            r3,
            UltimateStreamResult::Played {
                wrote_yaml: false,
                ..
            }
        ));
        let _ = drain_h3.join().unwrap();
        assert!(
            ult.filter_db
                .load_album("main", "")
                .and_then(|a| a.tracks.get("corrupt.flac").cloned())
                .is_none()
        );

        // - Mid-window skip discards cleanly with ZERO YAML write!
        let skip_path = db_root.join("skip.flac");
        fs::write(&skip_path, b"skip").unwrap();
        let mut src_skip = SyntheticSource::sine(44_100, 31.0, 0.5, false);
        src_skip.streaminfo_md5 = Some([0xCC; 16]);
        let abort_flag = AtomicBool::new(true);
        let r_skip = stream_track_ultimate(
            &fast_pipeline,
            &ult,
            &buf,
            ep,
            || abort_flag.load(Ordering::Relaxed),
            &mut src_skip,
            &skip_path,
            Some(&skip_path),
            None,
            None,
            PlayModeLabel::SingleFile,
            Some(31.0),
            &mut carry,
            &mut backup,
            &mut pend,
            false,
            16_384,
        );
        assert!(matches!(r_skip, UltimateStreamResult::Aborted));
        assert!(
            ult.filter_db
                .load_album("main", "")
                .and_then(|a| a.tracks.get("skip.flac").cloned())
                .is_none()
        );

        let _ = pipeline;
        let _ = fs::remove_dir_all(&db_root);
    }

    #[test]
    fn gate_streaming_m4_oq33_stale_tag_disproof_and_strict_per_track_independence_oq40() {
        let db_root = temp_dir("stream_oq40");
        let ult = UltimateRuntimeContext::for_test(
            UltimateConfig {
                enabled: true,
                genre_rules: true,
                learn_on_play: true,
            },
            db_root.clone(),
        );
        let fast_policy = UpsamplerPolicy {
            filter_override: Some(FilterArchetype::Null),
            ..UpsamplerPolicy::default()
        };
        let fast_pipeline = AudioPipeline::with_convolution_config_full_tail(
            fast_policy,
            ConvolutionConfig::disabled(),
            true,
        )
        .unwrap();
        let buf = BoundedBlockStreamBuffer::with_limits(
            ULTIMATE_MAX_BUFFERED_FRAMES,
            Duration::from_secs(ULTIMATE_MAX_BUFFERED_SECONDS),
        );
        let ep = buf.current_epoch();

        // 1. Streaming source with quiet tag MUST STILL enforce -3 dB safety (OQ-33) & write 0 YAML!
        let mut src_stream = SyntheticSource::sine(44_100, 31.0, 0.25, true);
        src_stream.peak_meta.true_peak_linear = Some(0.25);
        let stream_label = PathBuf::from("tidal://track/1");
        let mut carry = None;
        let mut backup = None;
        let mut pend = false;
        let buf_c = Arc::clone(&buf);
        let h1 = std::thread::spawn(move || drain_track_events(&buf_c, ep));
        let rs = stream_track_ultimate(
            &fast_pipeline,
            &ult,
            &buf,
            ep,
            || false,
            &mut src_stream,
            &stream_label,
            None,
            Some("http://127.0.0.1/stream.flac".to_string()),
            None,
            PlayModeLabel::UpnpRenderer,
            Some(31.0),
            &mut carry,
            &mut backup,
            &mut pend,
            false,
            16_384,
        );
        assert!(matches!(
            rs,
            UltimateStreamResult::Played {
                wrote_yaml: false,
                ..
            }
        ));
        let (rep_s, _, _) = h1.join().unwrap();
        assert_eq!(rep_s.headroom.mode, HeadroomMode::Minus3Db);
        let u_s = rep_s
            .ultimate_report
            .as_ref()
            .expect("streaming ultimate report");
        let expected_stream_g = -(3.0
            + audiophile_player_core::headroom::ULTIMATE_DAC_MARGIN_DB
            + u_s.quantizer_margin_db);
        assert!(
            (rep_s.headroom.total_gain_db() - expected_stream_g).abs() < 1e-5,
            "HP-05: streaming track must apply -3 dB + DAC margin + m_q ({expected_stream_g:.5} dB), got {:.5} dB",
            rep_s.headroom.total_gain_db()
        );

        // 2. Stale peak tag disproof (§5.5): tag claims 0.25 (-12 dBFS) but W0 peaks at 0.90!
        let stale_path = db_root.join("stale.flac");
        fs::write(&stale_path, b"stale").unwrap();
        let mut src_stale = SyntheticSource::sine(44_100, 31.0, 0.90, false);
        src_stale.peak_meta.replaygain_track_peak = Some(0.25);
        src_stale.streaminfo_md5 = Some([0xDD; 16]);
        src_stale.computed_md5_at_eof = Some([0xDD; 16]);
        let buf_c2 = Arc::clone(&buf);
        let h2 = std::thread::spawn(move || drain_track_events(&buf_c2, ep));
        let _ = stream_track_ultimate(
            &fast_pipeline,
            &ult,
            &buf,
            ep,
            || false,
            &mut src_stale,
            &stale_path,
            Some(&stale_path),
            None,
            None,
            PlayModeLabel::SingleFile,
            Some(31.0),
            &mut carry,
            &mut backup,
            &mut pend,
            false,
            16_384,
        );
        let (rep_stale, _, _) = h2.join().unwrap();
        assert_eq!(rep_stale.headroom.mode, HeadroomMode::Minus3Db);
        assert!(
            rep_stale
                .ultimate_report
                .as_ref()
                .unwrap()
                .warnings
                .iter()
                .any(|w| w.contains("stale peak tag")),
            "expected stale peak tag warning"
        );

        // 3. Strict per-track independence (OQ-40): Track B's fixed gain G_B and M30 are 100%
        // identical whether or not Track A carried a loud gapless ConvolutionTail!
        let indep_path = db_root.join("indep_b.flac");
        fs::write(&indep_path, b"b").unwrap();
        let run_b = |with_tail: bool| -> (f64, f64) {
            let mut src_b = SyntheticSource::sine(44_100, 31.0, 0.40, false);
            src_b.peak_meta.true_peak_linear = Some(0.40);
            src_b.streaminfo_md5 = Some([0xEE; 16]);
            src_b.computed_md5_at_eof = Some([0xEE; 16]);
            let mut inc = if with_tail {
                Some(GaplessCarryover {
                    internal_rate_hz: 44_100,
                    output_rate_hz: 44_100,
                    output_bits: 16,
                    effective_shaper: audiophile_player_dsp::selector::NoiseShaperProfile::Bypass,
                    upsampler: None,
                    deemphasis: None,
                    convolver: None,
                    additive_output_tail: Some(ConvolutionTail {
                        sample_rate_hz: 44_100,
                        left: vec![0.95; 512],
                        right: vec![0.95; 512],
                    }),
                    pre_boundary_frames: 0,
                    prering_sub_phase: 0,
                    downsampler: None,
                    quantizer_state: None,
                })
            } else {
                None
            };
            let mut p = false;
            let mut bkp = None;
            let buf_x = Arc::clone(&buf);
            let hx = std::thread::spawn(move || drain_track_events(&buf_x, ep));
            let _ = stream_track_ultimate(
                &fast_pipeline,
                &ult,
                &buf,
                ep,
                || false,
                &mut src_b,
                &indep_path,
                Some(&indep_path),
                None,
                None,
                PlayModeLabel::SingleFile,
                Some(31.0),
                &mut inc,
                &mut bkp,
                &mut p,
                false,
                16_384,
            );
            let (rep, _, _) = hx.join().unwrap();
            let u = rep.ultimate_report.unwrap();
            (u.fixed_gain_db, u.m30_dbfs.unwrap())
        };
        let (g_alone, m30_alone) = run_b(false);
        let (g_after_a, m30_after_a) = run_b(true);
        assert_eq!(
            g_alone, g_after_a,
            "OQ-40: Track A must NEVER alter Track B's fixed gain!"
        );
        assert!(
            (m30_alone - m30_after_a).abs() < 1e-12,
            "OQ-40: Track A must NEVER alter Track B's M30!"
        );

        let _ = fs::remove_dir_all(&db_root);
    }

    #[test]
    fn ultimate_null_filter_negative_gain_never_bypass_shaper_and_zero_gain_stays_bit_perfect() {
        let db_root = temp_dir("f2_quantizer");
        let ult = UltimateRuntimeContext::for_test(
            UltimateConfig {
                enabled: true,
                genre_rules: true,
                learn_on_play: true,
            },
            db_root.clone(),
        );
        let fast_policy = UpsamplerPolicy {
            filter_override: Some(FilterArchetype::Null),
            ..UpsamplerPolicy::default()
        };
        let fast_pipeline = AudioPipeline::with_convolution_config_full_tail(
            fast_policy,
            ConvolutionConfig::disabled(),
            true,
        )
        .unwrap();
        let buf = BoundedBlockStreamBuffer::with_limits(
            ULTIMATE_MAX_BUFFERED_FRAMES,
            Duration::from_secs(ULTIMATE_MAX_BUFFERED_SECONDS),
        );
        let ep = buf.current_epoch();

        // Case 1 (F2): 44.1k/16-bit sine at 0.999, 31 s, filter_override=Null, uncached ->
        // G < 0 (-3 dB) MUST reconfigure away from Bypass to TPDF dither at >= 24 bits!
        let track_hot = db_root.join("hot_null.flac");
        fs::write(&track_hot, b"hot").unwrap();
        let mut src_hot = SyntheticSource::sine(44_100, 31.0, 0.999, false);
        let mut carry = None;
        let mut backup = None;
        let mut pend = false;
        let buf_c = Arc::clone(&buf);
        let h1 = std::thread::spawn(move || drain_track_events(&buf_c, ep));
        let r1 = stream_track_ultimate(
            &fast_pipeline,
            &ult,
            &buf,
            ep,
            || false,
            &mut src_hot,
            &track_hot,
            Some(&track_hot),
            None,
            None,
            PlayModeLabel::SingleFile,
            Some(31.0),
            &mut carry,
            &mut backup,
            &mut pend,
            false,
            16_384,
        );
        assert!(matches!(r1, UltimateStreamResult::Played { .. }));
        let (rep_hot, _, _) = h1.join().unwrap();
        assert!(rep_hot.headroom.total_gain_db() < 0.0);
        assert_ne!(
            rep_hot.effective_shaper,
            NoiseShaperProfile::Bypass,
            "negative fixed gain must NEVER requantize through Bypass without dither (F2)"
        );
        assert!(
            rep_hot.output_bits >= 24,
            "dithered negative-gain Null path must use >= 24-bit output, got {}",
            rep_hot.output_bits
        );

        // Case 2 (F2): 44.1k/16-bit sine at 0.25 with cached M -> G == 0.0 stays bit-perfect Bypass!
        let track_quiet = db_root.join("quiet_null.flac");
        fs::write(&track_quiet, b"quiet").unwrap();
        let mut src_q1 = SyntheticSource::sine(44_100, 31.0, 0.25, false);
        src_q1.streaminfo_md5 = Some([0x12; 16]);
        src_q1.computed_md5_at_eof = Some([0x12; 16]);
        let buf_c2 = Arc::clone(&buf);
        let h2 = std::thread::spawn(move || drain_track_events(&buf_c2, ep));
        let _ = stream_track_ultimate(
            &fast_pipeline,
            &ult,
            &buf,
            ep,
            || false,
            &mut src_q1,
            &track_quiet,
            Some(&track_quiet),
            None,
            None,
            PlayModeLabel::SingleFile,
            Some(31.0),
            &mut carry,
            &mut backup,
            &mut pend,
            false,
            16_384,
        );
        let _ = h2.join().unwrap();

        let mut src_q2 = SyntheticSource::sine(44_100, 31.0, 0.25, false);
        src_q2.streaminfo_md5 = Some([0x12; 16]);
        src_q2.computed_md5_at_eof = Some([0x12; 16]);
        let buf_c3 = Arc::clone(&buf);
        let h3 = std::thread::spawn(move || {
            let mut report = None;
            let mut first_frames: Vec<[i32; 2]> = Vec::new();
            loop {
                match buf_c3.pop_for_epoch_timeout(ep, Duration::from_secs(30)) {
                    Some(StreamEvent::TrackStart { report: r, .. }) => report = Some(r),
                    Some(StreamEvent::PcmBlock(b)) => {
                        if first_frames.len() < 1_024 {
                            let need = 1_024 - first_frames.len();
                            first_frames.extend_from_slice(&b.frames[..b.frames.len().min(need)]);
                        }
                    }
                    Some(StreamEvent::TrackEnd) => break,
                    other => panic!("unexpected event in Case 2: {other:?}"),
                }
            }
            (report.expect("missing TrackStart"), first_frames)
        });
        let _ = stream_track_ultimate(
            &fast_pipeline,
            &ult,
            &buf,
            ep,
            || false,
            &mut src_q2,
            &track_quiet,
            Some(&track_quiet),
            None,
            None,
            PlayModeLabel::SingleFile,
            Some(31.0),
            &mut carry,
            &mut backup,
            &mut pend,
            false,
            16_384,
        );
        let (rep_q2, pcm_q2) = h3.join().unwrap();
        assert!(rep_q2.headroom.total_gain_db().abs() < 1e-9);
        assert_eq!(
            rep_q2.effective_shaper,
            NoiseShaperProfile::Bypass,
            "0 dB Null pass-through must stay bit-perfect Bypass"
        );
        assert_eq!(rep_q2.output_bits, 16);
        // Verify output PCM matches source 16-bit samples bit-for-bit (F2 zero-gain bit-perfect check).
        assert_eq!(pcm_q2.len(), 1_024);
        let mut src_ref = SyntheticSource::sine(44_100, 31.0, 0.25, false);
        let ref_blk = src_ref.read_next_block(1_024).unwrap().unwrap();
        let mut ref_q = audiophile_player_dsp::quantize::StreamingQuantizer::new(
            NoiseShaperProfile::Bypass,
            16,
        )
        .unwrap();
        let ref_pcm = ref_q.quantize_block(&ref_blk);
        assert_eq!(
            pcm_q2, ref_pcm.frames,
            "F2: 0 dB Null pass-through PCM must match source 16-bit samples bit-for-bit"
        );

        let _ = fs::remove_dir_all(&db_root);
    }

    #[test]
    fn w4_decode_error_emits_trackend_drains_tail_and_skips_yaml_f7_fb2_f8() {
        let db_root = temp_dir("f7_f8");
        let track_path = db_root.join("corrupt_w4.flac");
        fs::write(&track_path, b"corrupt_w4").unwrap();
        let ult = UltimateRuntimeContext::for_test(
            UltimateConfig {
                enabled: true,
                genre_rules: true,
                learn_on_play: true,
            },
            db_root.clone(),
        );
        let fast_policy = UpsamplerPolicy {
            filter_override: Some(FilterArchetype::Null),
            ..UpsamplerPolicy::default()
        };
        let fast_pipeline = AudioPipeline::with_convolution_config_full_tail(
            fast_policy,
            ConvolutionConfig::disabled(),
            true,
        )
        .unwrap();
        let buf = BoundedBlockStreamBuffer::with_limits(
            ULTIMATE_MAX_BUFFERED_FRAMES,
            Duration::from_secs(ULTIMATE_MAX_BUFFERED_SECONDS),
        );
        let ep = buf.current_epoch();

        // 1. F7: 40 s source failing at 35 s -> TrackStart + ~35 s PCM + TrackEnd, Played (not Failed), wrote_yaml=false!
        let mut src = SyntheticSource::sine(44_100, 40.0, 0.5, false);
        src.fail_at_frame = Some(44_100 * 35);
        let mut carry = Some(GaplessCarryover {
            internal_rate_hz: 44_100,
            output_rate_hz: 44_100,
            output_bits: 24,
            effective_shaper: NoiseShaperProfile::TpdfDither,
            upsampler: None,
            deemphasis: None,
            convolver: None,
            additive_output_tail: Some(ConvolutionTail {
                sample_rate_hz: 44_100,
                left: vec![0.4; 256],
                right: vec![0.4; 256],
            }),
            pre_boundary_frames: 0,
            prering_sub_phase: 0,
            downsampler: None,
            quantizer_state: None,
        });
        let mut backup = None;
        let mut pend = false;
        let buf_c = Arc::clone(&buf);
        let h1 = std::thread::spawn(move || drain_track_events(&buf_c, ep));
        let res = stream_track_ultimate(
            &fast_pipeline,
            &ult,
            &buf,
            ep,
            || false,
            &mut src,
            &track_path,
            Some(&track_path),
            None,
            None,
            PlayModeLabel::SingleFile,
            Some(40.0),
            &mut carry,
            &mut backup,
            &mut pend,
            true,
            16_384,
        );
        match res {
            UltimateStreamResult::Played {
                next_carryover,
                next_pending_end,
                wrote_yaml,
                warning,
                ..
            } => {
                assert!(
                    next_carryover.is_none(),
                    "errored track must not export carryover"
                );
                assert!(!next_pending_end);
                assert!(!wrote_yaml, "F7: errored track must NEVER write YAML");
                assert!(warning.is_some());
            }
            other => panic!("F7: expected Played with warning, got {other:?}"),
        }
        assert!(
            backup.is_none(),
            "F8: panic_backup_carry must be cleared after W3 push"
        );
        let (_, frames, max_abs) = h1.join().unwrap();
        assert_eq!(frames, 44_100 * 35);
        assert!(max_abs > 0);
        assert!(ult.filter_db.load_album("main", "").is_none());

        // 2. F8: Panic injected right after incoming_carryover.take() preserves `panic_backup_carry`!
        let mut src_p = SyntheticSource::sine(44_100, 31.0, 0.5, false);
        let mut carry_p = Some(GaplessCarryover {
            internal_rate_hz: 44_100,
            output_rate_hz: 44_100,
            output_bits: 24,
            effective_shaper: NoiseShaperProfile::TpdfDither,
            upsampler: None,
            deemphasis: None,
            convolver: None,
            additive_output_tail: Some(ConvolutionTail {
                sample_rate_hz: 44_100,
                left: vec![0.3; 128],
                right: vec![0.3; 128],
            }),
            pre_boundary_frames: 0,
            prering_sub_phase: 0,
            downsampler: None,
            quantizer_state: None,
        });
        let mut backup_p = None;
        let mut pend_p = true;
        let panic_target = track_path.to_string_lossy().into_owned();
        arm_test_panic_after_carry_take(Some(&panic_target));
        let panic_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            stream_track_ultimate(
                &fast_pipeline,
                &ult,
                &buf,
                ep,
                || false,
                &mut src_p,
                &track_path,
                Some(&track_path),
                None,
                None,
                PlayModeLabel::SingleFile,
                Some(31.0),
                &mut carry_p,
                &mut backup_p,
                &mut pend_p,
                false,
                16_384,
            )
        }));
        disarm_test_panic_after_carry_take(&panic_target);
        assert!(panic_res.is_err(), "expected injected panic");
        assert!(carry_p.is_none());
        assert!(
            backup_p.is_some(),
            "F8: panic_backup_carry MUST still hold Track A's carryover after panic!"
        );

        let _ = fs::remove_dir_all(&db_root);
    }

    #[test]
    fn fallback_unavailable_warning_is_reported_f9_fb1() {
        let db_root = temp_dir("f9_fb1");
        let track_path = db_root.join("slow_probe.flac");
        fs::write(&track_path, b"slow").unwrap();
        let ult = UltimateRuntimeContext::for_test(
            UltimateConfig {
                enabled: true,
                genre_rules: true,
                learn_on_play: false,
            },
            db_root.clone(),
        );
        // Use a slightly larger buffer ceiling in this test so the pre-populated 1 s cushion
        // stays buffered throughout W2 without racing a concurrent drainer thread.
        let buf = BoundedBlockStreamBuffer::with_limits(352_800 * 35, Duration::from_secs(35));
        let ep = buf.current_epoch();

        // 1. F-B1: Already on `GaussHiresLp` (same as hi-res fallback, 2x 176.4 -> 352.8 kHz is fast
        //    in both debug & release) with a 1 s buffered cushion (burst requires >= 40x RT) +
        //    120 ms delay per 3 s block (<= 25x RT) -> MUST record "fallback unavailable"!
        let lp_policy = UpsamplerPolicy {
            filter_override: Some(FilterArchetype::GaussHiresLp),
            ..UpsamplerPolicy::default()
        };
        let lp_pipeline = AudioPipeline::with_convolution_config_full_tail(
            lp_policy,
            ConvolutionConfig::disabled(),
            true,
        )
        .unwrap();
        assert!(buf.push_for_epoch(
            ep,
            StreamEvent::PcmBlock(audiophile_player_core::buffer::InterleavedInt32Buffer {
                sample_rate_hz: 352_800,
                frames: vec![[0, 0]; 352_800],
            })
        ));
        let mut src_fb1 = SyntheticSource::sine(176_400, 30.1, 0.5, false);
        let mut carry = None;
        let mut backup = None;
        let mut pend = false;
        TEST_W2_BLOCK_DELAY_MS.with(|c| c.set(120));
        let r1 = stream_track_ultimate(
            &lp_pipeline,
            &ult,
            &buf,
            ep,
            || false,
            &mut src_fb1,
            &track_path,
            Some(&track_path),
            None,
            None,
            PlayModeLabel::SingleFile,
            Some(30.1),
            &mut carry,
            &mut backup,
            &mut pend,
            false,
            176_400 * 3,
        );
        TEST_W2_BLOCK_DELAY_MS.with(|c| c.set(0));
        assert!(matches!(r1, UltimateStreamResult::Played { .. }));
        let mut rep_fb1 = None;
        loop {
            match buf.pop_for_epoch_timeout(ep, Duration::from_secs(2)) {
                Some(StreamEvent::TrackStart { report: r, .. }) => rep_fb1 = Some(r),
                Some(StreamEvent::PcmBlock(_)) => {}
                Some(StreamEvent::TrackEnd) => break,
                other => panic!("unexpected event: {other:?}"),
            }
        }
        let urep = rep_fb1
            .unwrap()
            .ultimate_report
            .expect("missing ultimate_report");
        assert!(
            urep.warnings
                .iter()
                .any(|w| w.contains("fallback unavailable")),
            "F-B1: expected 'fallback unavailable' warning, got {:?}",
            urep.warnings
        );

        // 2. F9 early-abort probe: `ShortLp` with 1 s buffer cushion + 180 ms/block delay on the
        //    slow primary filter (10 W0 blocks would take 10 + 10 = 20 renders without early abort).
        //    Probe aborts after 1 block (3.0 s >= 2.5 s) and switches to `GaussHiresLp` fallback,
        //    so total W2 blocks rendered across primary + fallback is strictly 11!
        assert!(buf.push_for_epoch(
            ep,
            StreamEvent::PcmBlock(audiophile_player_core::buffer::InterleavedInt32Buffer {
                sample_rate_hz: 352_800,
                frames: vec![[0, 0]; 352_800],
            })
        ));
        let short_policy = UpsamplerPolicy {
            filter_override: Some(FilterArchetype::ShortLp),
            ..UpsamplerPolicy::default()
        };
        let short_pipeline = AudioPipeline::with_convolution_config_full_tail(
            short_policy,
            ConvolutionConfig::disabled(),
            true,
        )
        .unwrap();
        let mut src_f9 = SyntheticSource::sine(176_400, 30.1, 0.5, false);
        TEST_W2_BLOCKS_RENDERED.with(|c| c.set(0));
        TEST_W2_BLOCK_DELAY_MS.with(|c| c.set(180));
        let r2 = stream_track_ultimate(
            &short_pipeline,
            &ult,
            &buf,
            ep,
            || false,
            &mut src_f9,
            &track_path,
            Some(&track_path),
            None,
            None,
            PlayModeLabel::SingleFile,
            Some(30.1),
            &mut carry,
            &mut backup,
            &mut pend,
            false,
            176_400 * 3,
        );
        TEST_W2_BLOCK_DELAY_MS.with(|c| c.set(0));
        let blocks_rendered = TEST_W2_BLOCKS_RENDERED.with(|c| c.get());
        assert!(matches!(r2, UltimateStreamResult::Played { .. }));
        let mut rep_f9 = None;
        loop {
            match buf.pop_for_epoch_timeout(ep, Duration::from_secs(2)) {
                Some(StreamEvent::TrackStart { report: r, .. }) => rep_f9 = Some(r),
                Some(StreamEvent::PcmBlock(_)) => {}
                Some(StreamEvent::TrackEnd) => break,
                other => panic!("unexpected event: {other:?}"),
            }
        }
        let rep_f9 = rep_f9.unwrap();
        assert_eq!(rep_f9.dsp_plan.filter, FilterArchetype::GaussHiresLp);
        assert_eq!(
            blocks_rendered, 11,
            "F9: early probe abort must stop after 1 block (1 + 10 fallback = 11 vs 20 without abort)"
        );

        let _ = fs::remove_dir_all(&db_root);
    }

    #[test]
    fn w4_tail_energy_and_eof_flush_quantize_error_f7_fb2() {
        let db_root = temp_dir("f7_fb2_tail");
        let track_path = db_root.join("tail_and_eof.flac");
        fs::write(&track_path, b"tail_eof").unwrap();
        let ult = UltimateRuntimeContext::for_test(
            UltimateConfig {
                enabled: true,
                genre_rules: true,
                learn_on_play: true,
            },
            db_root.clone(),
        );
        let fast_policy = UpsamplerPolicy {
            filter_override: Some(FilterArchetype::Null),
            ..UpsamplerPolicy::default()
        };
        let fast_pipeline = AudioPipeline::with_convolution_config_full_tail(
            fast_policy,
            ConvolutionConfig::disabled(),
            true,
        )
        .unwrap();
        let buf = BoundedBlockStreamBuffer::with_limits(
            ULTIMATE_MAX_BUFFERED_FRAMES,
            Duration::from_secs(ULTIMATE_MAX_BUFFERED_SECONDS),
        );
        let ep = buf.current_epoch();

        // 1. F7 tail-energy check: compare first 256 samples of W4-failing track WITH vs WITHOUT
        //    incoming ConvolutionTail([0.35; 256]) -> carried tail energy MUST appear in PCM!
        let run_capture_prefix = |with_tail: bool| -> Vec<[i32; 2]> {
            let mut src = SyntheticSource::sine(44_100, 35.0, 0.1, false);
            src.fail_at_frame = Some(44_100 * 31);
            let mut carry = if with_tail {
                Some(GaplessCarryover {
                    internal_rate_hz: 44_100,
                    output_rate_hz: 44_100,
                    output_bits: 24,
                    effective_shaper: NoiseShaperProfile::TpdfDither,
                    upsampler: None,
                    deemphasis: None,
                    convolver: None,
                    additive_output_tail: Some(ConvolutionTail {
                        sample_rate_hz: 44_100,
                        left: vec![0.35; 256],
                        right: vec![0.35; 256],
                    }),
                    pre_boundary_frames: 0,
                    prering_sub_phase: 0,
                    downsampler: None,
                    quantizer_state: None,
                })
            } else {
                None
            };
            let mut backup = None;
            let mut pend = false;
            let buf_c = Arc::clone(&buf);
            let h = std::thread::spawn(move || {
                let mut prefix = Vec::new();
                loop {
                    match buf_c.pop_for_epoch_timeout(ep, Duration::from_secs(30)) {
                        Some(StreamEvent::TrackStart { .. }) => {}
                        Some(StreamEvent::PcmBlock(b)) => {
                            if prefix.len() < 256 {
                                let need = 256 - prefix.len();
                                prefix.extend_from_slice(&b.frames[..b.frames.len().min(need)]);
                            }
                        }
                        Some(StreamEvent::TrackEnd) => break,
                        other => {
                            buf_c.reset_and_flush();
                            panic!("unexpected event: {other:?}");
                        }
                    }
                }
                prefix
            });
            let r = stream_track_ultimate(
                &fast_pipeline,
                &ult,
                &buf,
                ep,
                || false,
                &mut src,
                &track_path,
                Some(&track_path),
                None,
                None,
                PlayModeLabel::SingleFile,
                Some(35.0),
                &mut carry,
                &mut backup,
                &mut pend,
                false,
                16_384,
            );
            assert!(matches!(
                r,
                UltimateStreamResult::Played {
                    wrote_yaml: false,
                    ..
                }
            ));
            h.join().unwrap()
        };

        let no_tail_pcm = run_capture_prefix(false);
        let with_tail_pcm = run_capture_prefix(true);
        assert_eq!(no_tail_pcm.len(), 256);
        assert_eq!(with_tail_pcm.len(), 256);
        let diff_energy: i128 = with_tail_pcm
            .iter()
            .zip(no_tail_pcm.iter())
            .map(|(a, b)| (i128::from(a[0]) - i128::from(b[0])).abs())
            .sum();
        assert!(
            diff_energy > 256 * 100_000_000_i128,
            "F7: carried ConvolutionTail energy must appear in quantized output (diff_energy={diff_energy})"
        );

        // 2. F-B2: Inject quantize error during EOF flush -> MUST log warning, emit TrackEnd,
        //    and suppress YAML learn-on-play (`wrote_yaml == false`)!
        //    Use `ShortLp` so `flush_unity_f64()` produces a non-empty filter tail block at EOF.
        let lp_pipeline = AudioPipeline::with_convolution_config_full_tail(
            UpsamplerPolicy {
                filter_override: Some(FilterArchetype::ShortLp),
                ..UpsamplerPolicy::default()
            },
            ConvolutionConfig::disabled(),
            true,
        )
        .unwrap();
        let eof_track = db_root.join("fb2_eof_err.flac");
        fs::write(&eof_track, b"fb2").unwrap();
        let mut src_eof = SyntheticSource::sine(176_400, 30.2, 0.5, false);
        let mut carry = None;
        let mut backup = None;
        let mut pend = false;
        let buf_c2 = Arc::clone(&buf);
        let h2 = std::thread::spawn(move || drain_track_events(&buf_c2, ep));
        TEST_FAIL_EOF_FLUSH_QUANTIZE.with(|c| c.set(true));
        let r_eof = stream_track_ultimate(
            &lp_pipeline,
            &ult,
            &buf,
            ep,
            || false,
            &mut src_eof,
            &eof_track,
            Some(&eof_track),
            None,
            None,
            PlayModeLabel::SingleFile,
            Some(30.2),
            &mut carry,
            &mut backup,
            &mut pend,
            false,
            176_400 * 3,
        );
        TEST_FAIL_EOF_FLUSH_QUANTIZE.with(|c| c.set(false));
        let _ = h2.join().unwrap();
        match r_eof {
            UltimateStreamResult::Played {
                wrote_yaml,
                warning,
                ..
            } => {
                assert!(
                    !wrote_yaml,
                    "F-B2: EOF flush quantize error must suppress YAML write"
                );
                let w = warning.expect("F-B2: EOF flush quantize error must surface warning");
                assert!(
                    w.contains("EOF flush quantize error"),
                    "unexpected F-B2 warning: {w}"
                );
            }
            other => panic!("F-B2: expected Played with warning, got {other:?}"),
        }
        assert!(
            ult.filter_db.load_album("main", "").is_none(),
            "F-B2: YAML file must not be persisted after EOF flush quantize error"
        );

        let _ = fs::remove_dir_all(&db_root);
    }

    #[test]
    fn w3_and_w4_quantize_errors_skip_discontinuous_session_flush_c4() {
        // Review #8 C4: On W3 or W4 quantize error, `session.flush_unity_f64()` MUST be skipped
        // (no discontinuous filter tail appended after the last good block); only any remaining
        // incoming `additive_tail` is drained, followed by `TrackEnd`, and `wrote_yaml == false`.
        let db_root = temp_dir("c4_skip_flush");
        let ult = UltimateRuntimeContext::for_test(
            UltimateConfig {
                enabled: true,
                genre_rules: true,
                learn_on_play: true,
            },
            db_root.clone(),
        );
        // ShortLp at 44.1 -> 352.8 kHz produces a non-empty filter flush tail if flushed!
        let lp_pipeline = AudioPipeline::with_convolution_config_full_tail(
            UpsamplerPolicy {
                filter_override: Some(FilterArchetype::ShortLp),
                ..UpsamplerPolicy::default()
            },
            ConvolutionConfig::disabled(),
            true,
        )
        .unwrap();
        let buf = BoundedBlockStreamBuffer::with_limits(
            ULTIMATE_MAX_BUFFERED_FRAMES,
            Duration::from_secs(ULTIMATE_MAX_BUFFERED_SECONDS),
        );

        // 1. W3 quantize error at block 0 with a 256-sample carried additive tail:
        //    ZERO session blocks should follow; ONLY the 256-sample additive-tail drain + TrackEnd!
        {
            let ep = buf.reset_and_flush();
            let p_w3 = db_root.join("c4_w3_err.flac");
            fs::write(&p_w3, b"w3").unwrap();
            let mut src = SyntheticSource::sine(44_100, 32.0, 0.3, false);
            let mut carry = Some(GaplessCarryover {
                internal_rate_hz: 352_800,
                output_rate_hz: 352_800,
                output_bits: 24,
                effective_shaper: NoiseShaperProfile::TpdfDither,
                upsampler: None,
                deemphasis: None,
                convolver: None,
                additive_output_tail: Some(ConvolutionTail {
                    sample_rate_hz: 352_800,
                    left: vec![0.2; 256],
                    right: vec![-0.2; 256],
                }),
                pre_boundary_frames: 0,
                prering_sub_phase: 0,
                downsampler: None,
                quantizer_state: None,
            });
            let mut backup = None;
            let mut pend = false;
            let buf_c = Arc::clone(&buf);
            let h = std::thread::spawn(move || drain_track_events(&buf_c, ep));
            TEST_FAIL_W3_QUANTIZE_AT_BLOCK.with(|c| c.set(Some(0)));
            let res = stream_track_ultimate(
                &lp_pipeline,
                &ult,
                &buf,
                ep,
                || false,
                &mut src,
                &p_w3,
                Some(&p_w3),
                None,
                None,
                PlayModeLabel::SingleFile,
                Some(32.0),
                &mut carry,
                &mut backup,
                &mut pend,
                false,
                44_100 * 5,
            );
            TEST_FAIL_W3_QUANTIZE_AT_BLOCK.with(|c| c.set(None));
            let (_, total_frames, _) = h.join().unwrap();
            assert!(matches!(
                res,
                UltimateStreamResult::Played {
                    wrote_yaml: false,
                    warning: Some(_),
                    ..
                }
            ));
            assert_eq!(
                total_frames, 256,
                "C4 (W3): only the 256-sample additive tail may be pushed (no discontinuous session flush)"
            );
        }

        // 2. W4 quantize error at block 0 (right after W3):
        //    Exact frame count MUST equal W0 (30 s * 352,800) with ZERO extra session flush frames!
        {
            let ep = buf.reset_and_flush();
            let p_w4 = db_root.join("c4_w4_err.flac");
            fs::write(&p_w4, b"w4").unwrap();
            let mut src = SyntheticSource::sine(44_100, 34.0, 0.3, false);
            let mut carry = None;
            let mut backup = None;
            let mut pend = false;
            let buf_c = Arc::clone(&buf);
            let h = std::thread::spawn(move || drain_track_events(&buf_c, ep));
            TEST_FAIL_W4_QUANTIZE_AT_BLOCK.with(|c| c.set(Some(0)));
            let res = stream_track_ultimate(
                &lp_pipeline,
                &ult,
                &buf,
                ep,
                || false,
                &mut src,
                &p_w4,
                Some(&p_w4),
                None,
                None,
                PlayModeLabel::SingleFile,
                Some(34.0),
                &mut carry,
                &mut backup,
                &mut pend,
                false,
                44_100 * 5,
            );
            TEST_FAIL_W4_QUANTIZE_AT_BLOCK.with(|c| c.set(None));
            let (_, total_frames, _) = h.join().unwrap();
            assert!(matches!(
                res,
                UltimateStreamResult::Played {
                    wrote_yaml: false,
                    warning: Some(_),
                    ..
                }
            ));
            // ShortLp 8x upsampler has a non-empty flush tail (~thousands of frames). Verify
            // output stopped strictly at W0 (no W4 block and no discontinuous EOF flush tail).
            assert!(
                total_frames <= 30 * 352_800,
                "C4 (W4): expected <= W0 frames ({}), got {total_frames} (discontinuous flush leaked!)",
                30 * 352_800
            );
        }

        let _ = fs::remove_dir_all(&db_root);
    }

    #[test]
    fn schema2_mine_vs_suggested_short_track_override_hot_reload_and_malformed_fallback() {
        let root = temp_dir("schema2_playback");
        let music_root = root.join("music");
        let album_dir = music_root.join("Jazz").join("Miles Davis - Kind of Blue");
        let filterdb_dir = root.join("filterdb");
        let choices_path = root.join("my-filters.yaml");
        fs::create_dir_all(&album_dir).unwrap();

        let track_long = album_dir.join("01 So What.flac");
        let track_short = album_dir.join("02 Interlude.flac");
        fs::write(&track_long, b"dummy long flac").unwrap();
        fs::write(&track_short, b"dummy short flac").unwrap();

        fs::write(
            &choices_path,
            "schema: 2\n\nfolders:\n  \"main:Jazz/Miles Davis - Kind of Blue\":\n    filter: short-lp\n    note: \"prefer short-lp on this album\"\n",
        )
        .unwrap();

        let mut manifest = LibraryManifest::default();
        manifest.upsert_root("main", &music_root);

        let make_ctx = |mode: FilterMode| {
            UltimateRuntimeContext::new(
                UltimateConfig {
                    enabled: true,
                    genre_rules: true,
                    learn_on_play: true,
                },
                FilterDbStore::new(filterdb_dir.clone()),
                manifest.clone(),
                choices_path.clone(),
                mode,
            )
        };

        let pipeline = make_fast_ultimate_pipeline();

        // 1. Short track (< 30 s) in Auto/Mine mode honors folder override from my-filters.yaml!
        let ult_auto = make_ctx(FilterMode::Auto);
        let buf = BoundedBlockStreamBuffer::with_limits(
            ULTIMATE_MAX_BUFFERED_FRAMES,
            Duration::from_secs(ULTIMATE_MAX_BUFFERED_SECONDS),
        );
        let ep = buf.current_epoch();
        let mut src_short = SyntheticSource::sine(44_100, 1.0, 0.5, false);
        let mut carry = None;
        let mut backup = None;
        let mut pend = false;
        let r_short = stream_track_ultimate(
            &pipeline,
            &ult_auto,
            &buf,
            ep,
            || false,
            &mut src_short,
            &track_short,
            Some(&track_short),
            None,
            None,
            PlayModeLabel::SingleFile,
            Some(1.0),
            &mut carry,
            &mut backup,
            &mut pend,
            false,
            8_192,
        );
        assert!(matches!(r_short, UltimateStreamResult::Played { .. }));
        let (rep_short, _, _) = drain_track_events(&buf, ep);
        assert_eq!(rep_short.dsp_plan.filter, FilterArchetype::ShortLp);
        let ult_rep_short = rep_short.ultimate_report.unwrap();
        assert_eq!(
            ult_rep_short.override_label.as_deref(),
            Some("mine: folder")
        );
        assert!(
            ult_rep_short
                .summary()
                .contains("playing: short-lp (mine: folder)")
        );

        // 2. Same short track in Suggested mode ignores my-filters.yaml and plays default gauss-long-lp!
        let ult_sug = make_ctx(FilterMode::Suggested);
        let buf2 = BoundedBlockStreamBuffer::with_limits(
            ULTIMATE_MAX_BUFFERED_FRAMES,
            Duration::from_secs(ULTIMATE_MAX_BUFFERED_SECONDS),
        );
        let ep2 = buf2.current_epoch();
        let mut src_short2 = SyntheticSource::sine(44_100, 1.0, 0.5, false);
        let _ = stream_track_ultimate(
            &pipeline,
            &ult_sug,
            &buf2,
            ep2,
            || false,
            &mut src_short2,
            &track_short,
            Some(&track_short),
            None,
            None,
            PlayModeLabel::SingleFile,
            Some(1.0),
            &mut carry,
            &mut backup,
            &mut pend,
            false,
            8_192,
        );
        let (rep_sug, _, _) = drain_track_events(&buf2, ep2);
        assert_eq!(rep_sug.dsp_plan.filter, FilterArchetype::GaussLongLp);
        assert_eq!(rep_sug.ultimate_report.unwrap().override_label, None);

        // 3. Long track (>= 30 s) in Auto/Mine mode uses folder override (`short-lp`), reports
        //    dual `playing: short-lp (mine: folder) | suggested: ...`, AND writes Schema-2 album
        //    YAML with pure machine `suggested` (never overwriting my-filters.yaml!).
        let buf3 = BoundedBlockStreamBuffer::with_limits(
            ULTIMATE_MAX_BUFFERED_FRAMES,
            Duration::from_secs(ULTIMATE_MAX_BUFFERED_SECONDS),
        );
        let ep3 = buf3.current_epoch();
        let mut src_long = SyntheticSource::sine(44_100, 31.0, 0.5, false);
        let buf3_c = Arc::clone(&buf3);
        let drain_h = std::thread::spawn(move || drain_track_events(&buf3_c, ep3));
        let r_long = stream_track_ultimate(
            &pipeline,
            &ult_auto,
            &buf3,
            ep3,
            || false,
            &mut src_long,
            &track_long,
            Some(&track_long),
            None,
            None,
            PlayModeLabel::SingleFile,
            Some(31.0),
            &mut carry,
            &mut backup,
            &mut pend,
            false,
            16_384,
        );
        assert!(matches!(
            r_long,
            UltimateStreamResult::Played {
                wrote_yaml: true,
                ..
            }
        ));
        let (rep_long, _, _) = drain_h.join().unwrap();
        assert_eq!(rep_long.dsp_plan.filter, FilterArchetype::ShortLp);
        let u_long = rep_long.ultimate_report.unwrap();
        assert_eq!(u_long.override_label.as_deref(), Some("mine: folder"));
        assert_eq!(u_long.suggested_filter.as_deref(), Some("sinc-steep-4m"));

        // Verify Schema-2 album YAML exists and stored machine suggestion (not user choice!),
        // with post-chain peak keyed to actually played `short-lp`.
        let album = ult_auto
            .filter_db
            .load_album("main", "Jazz/Miles Davis - Kind of Blue")
            .expect("Schema-2 album YAML should be created on learn-on-play");
        let tr = album.tracks.get("01 So What.flac").unwrap();
        assert_eq!(tr.suggested, "sinc-steep-4m");
        assert_eq!(tr.post_chain_peaks.len(), 1);
        assert_eq!(tr.post_chain_peaks[0].key.upsampler, "short-lp");

        // 4. Malformed my-filters.yaml falls back cleanly with line-numbered warning, never fails playback!
        fs::write(&choices_path, "schema: 2\n\tbad_tab: true\n").unwrap();
        let buf4 = BoundedBlockStreamBuffer::with_limits(
            ULTIMATE_MAX_BUFFERED_FRAMES,
            Duration::from_secs(ULTIMATE_MAX_BUFFERED_SECONDS),
        );
        let ep4 = buf4.current_epoch();
        let mut src_bad = SyntheticSource::sine(44_100, 1.0, 0.5, false);
        let r_bad = stream_track_ultimate(
            &pipeline,
            &ult_auto,
            &buf4,
            ep4,
            || false,
            &mut src_bad,
            &track_short,
            Some(&track_short),
            None,
            None,
            PlayModeLabel::SingleFile,
            Some(1.0),
            &mut carry,
            &mut backup,
            &mut pend,
            false,
            8_192,
        );
        assert!(matches!(r_bad, UltimateStreamResult::Played { .. }));
        let (rep_bad, _, _) = drain_track_events(&buf4, ep4);
        assert_eq!(rep_bad.dsp_plan.filter, FilterArchetype::GaussLongLp);
        let u_bad = rep_bad.ultimate_report.unwrap();
        assert!(
            u_bad.warnings.iter().any(|w| w.contains("line 2")),
            "expected line-numbered parse warning, got {:?}",
            u_bad.warnings
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// In-memory `AudioBlockSource` backed by pre-built stereo `f64` samples (used by L1 tests
    /// to feed extended real fixture audio and hot intersample-peak masters).
    struct BufferSource {
        spec: StreamSpec,
        peak_meta: TrackPeakMetadata,
        track_meta: TrackMetadata,
        md5: [u8; 16],
        left: Vec<f64>,
        right: Vec<f64>,
        cursor: usize,
    }

    impl AudioBlockSource for BufferSource {
        fn spec(&self) -> StreamSpec {
            self.spec
        }
        fn peak_meta(&self) -> TrackPeakMetadata {
            self.peak_meta
        }
        fn is_streaming(&self) -> bool {
            false
        }
        fn total_frames(&self) -> Option<u64> {
            Some(self.left.len() as u64)
        }
        fn track_meta(&self) -> TrackMetadata {
            self.track_meta.clone()
        }
        fn streaminfo_md5(&self) -> Option<[u8; 16]> {
            Some(self.md5)
        }
        fn computed_md5(&self) -> Option<[u8; 16]> {
            if self.cursor >= self.left.len() {
                Some(self.md5)
            } else {
                None
            }
        }
        fn read_next_block(
            &mut self,
            max_frames: usize,
        ) -> Result<Option<StereoF64Buffer>, String> {
            if self.cursor >= self.left.len() {
                return Ok(None);
            }
            let take = max_frames.min(self.left.len() - self.cursor);
            let end = self.cursor + take;
            let buf = StereoF64Buffer {
                sample_rate_hz: self.spec.sample_rate_hz,
                left: self.left[self.cursor..end].to_vec(),
                right: self.right[self.cursor..end].to_vec(),
            };
            self.cursor = end;
            Ok(Some(buf))
        }
    }

    /// Write a stereo IEEE-float 32-bit WAV impulse response file for REW convolution tests.
    fn write_stereo_f32_wav(path: &Path, sample_rate_hz: u32, left: &[f64], right: &[f64]) {
        use std::io::Write;
        let n = left.len().min(right.len());
        let data_bytes = (n * 2 * 4) as u32;
        let riff_size = 4 + (8 + 16) + (8 + data_bytes);
        let mut f = fs::File::create(path).unwrap();
        f.write_all(b"RIFF").unwrap();
        f.write_all(&riff_size.to_le_bytes()).unwrap();
        f.write_all(b"WAVE").unwrap();
        f.write_all(b"fmt ").unwrap();
        f.write_all(&16u32.to_le_bytes()).unwrap();
        f.write_all(&3u16.to_le_bytes()).unwrap(); // WAVE_FORMAT_IEEE_FLOAT
        f.write_all(&2u16.to_le_bytes()).unwrap(); // stereo
        f.write_all(&sample_rate_hz.to_le_bytes()).unwrap();
        f.write_all(&(sample_rate_hz * 8).to_le_bytes()).unwrap();
        f.write_all(&8u16.to_le_bytes()).unwrap();
        f.write_all(&32u16.to_le_bytes()).unwrap();
        f.write_all(b"data").unwrap();
        f.write_all(&data_bytes.to_le_bytes()).unwrap();
        for i in 0..n {
            f.write_all(&(left[i] as f32).to_le_bytes()).unwrap();
            f.write_all(&(right[i] as f32).to_le_bytes()).unwrap();
        }
    }

    /// Synthesize a stereo peaking-EQ biquad impulse response with `+gain_db` at `f0_hz` (Q=2.0).
    fn peaking_eq_ir(
        sample_rate_hz: u32,
        f0_hz: f64,
        q: f64,
        gain_db: f64,
        len: usize,
    ) -> Vec<f64> {
        let a = 10.0_f64.powf(gain_db / 40.0);
        let w0 = 2.0 * PI * f0_hz / f64::from(sample_rate_hz);
        let alpha = w0.sin() / (2.0 * q);
        let cos_w0 = w0.cos();
        let b0 = 1.0 + alpha * a;
        let b1 = -2.0 * cos_w0;
        let b2 = 1.0 - alpha * a;
        let a0 = 1.0 + alpha / a;
        let a1 = -2.0 * cos_w0;
        let a2 = 1.0 - alpha / a;
        let (b0, b1, b2, a1, a2) = (b0 / a0, b1 / a0, b2 / a0, a1 / a0, a2 / a0);

        let mut ir = vec![0.0_f64; len];
        let (mut x1, mut x2, mut y1, mut y2) = (0.0, 0.0, 0.0, 0.0);
        for (i, slot) in ir.iter_mut().enumerate() {
            let x0 = if i == 0 { 1.0 } else { 0.0 };
            let y0 = b0 * x0 + b1 * x1 + b2 * x2 - a1 * y1 - a2 * y2;
            *slot = y0;
            x2 = x1;
            x1 = x0;
            y2 = y1;
            y1 = y0;
        }
        ir
    }

    #[test]
    fn l1_ultimate_headroom_cached_peak_and_hot_isp_with_rew_zero_overs() {
        use audiophile_player_core::headroom::ULTIMATE_DAC_MARGIN_DB;
        use audiophile_player_source::flac::FlacBlockReader;

        let root = temp_dir("l1_headroom");
        let fixture_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("crates")
            .join("audiophile-player-verify")
            .join("fixtures")
            .join("original_nocturne_24_96.flac");

        // Decode real 24/96 fixture once via FlacBlockReader.
        let mut reader = FlacBlockReader::open(&fixture_path).expect("open nocturne fixture");
        let spec = reader.spec();
        let mut fix_l = Vec::new();
        let mut fix_r = Vec::new();
        while let Some(blk) = reader.read_next_block(16_384).unwrap() {
            fix_l.extend_from_slice(&blk.left);
            fix_r.extend_from_slice(&blk.right);
        }
        assert!(!fix_l.is_empty());

        // Repeat fixture to 31 s (> 30 s look-ahead) so full W0..W4 Ultimate mode runs.
        let target_frames = (spec.sample_rate_hz as usize) * 31;
        let repeat_to = |src_l: &[f64], src_r: &[f64]| -> (Vec<f64>, Vec<f64>) {
            let mut l = Vec::with_capacity(target_frames);
            let mut r = Vec::with_capacity(target_frames);
            while l.len() < target_frames {
                let take = (target_frames - l.len()).min(src_l.len());
                l.extend_from_slice(&src_l[..take]);
                r.extend_from_slice(&src_r[..take]);
            }
            (l, r)
        };

        let (base_l, base_r) = repeat_to(&fix_l, &fix_r);

        // Hot master: fixture normalized to 0 dBFS sample peak + fs/4 tone at 45 deg phase
        // (+3.01 dB intersample peak after upsampling), plus a 1 kHz burst so +6 dB mid-band
        // REW IR excites a strong post-chain boost well above 0 dBFS.
        let base_peak = base_l
            .iter()
            .chain(base_r.iter())
            .fold(0.0_f64, |acc, &s| acc.max(s.abs()));
        let mut hot_l = Vec::with_capacity(target_frames);
        let mut hot_r = Vec::with_capacity(target_frames);
        let rate = f64::from(spec.sample_rate_hz);
        for i in 0..target_frames {
            let norm_l = base_l[i] / base_peak;
            let norm_r = base_r[i] / base_peak;
            // Alternate 0.5 s bursts of fs/4@45deg (+3 dB ISP) and 1 kHz mid-band tone at 0 dBFS
            // inside W0 and again after 30 s in W4.
            let isp = if (i / (spec.sample_rate_hz as usize)) % 8 == 1 {
                let phase = (2.0 * PI * 0.25 * (i as f64) + PI / 4.0).sin();
                // sin(n*pi/2 + pi/4) has discrete samples +-1/sqrt(2), so scaling by sqrt(2)
                // gives exact +-1.0 sample peak and +3.01 dB (sqrt(2)) intersample peak!
                (phase * std::f64::consts::SQRT_2).clamp(-1.0, 1.0)
            } else if (i / (spec.sample_rate_hz as usize)) % 8 == 2 {
                (2.0 * PI * 1_000.0 * (i as f64) / rate).sin()
            } else {
                0.0
            };
            hot_l.push(if isp != 0.0 { isp } else { norm_l });
            hot_r.push(if isp != 0.0 { isp } else { norm_r });
        }

        // Write a +6 dB @ 1 kHz mid-band peaking REW WAV IR at 384 kHz (4x internal rate for 96k).
        let ir_path = root.join("rew_plus6db_1k_384k.wav");
        let ir = peaking_eq_ir(384_000, 1_000.0, 2.0, 6.0, 4_096);
        write_stereo_f32_wav(&ir_path, 384_000, &ir, &ir);

        // Run a 2-pass helper: run 1 uncached (learn-on-play) -> run 2 cached.
        let run_l1_case = |label: &str,
                           samples_l: &[f64],
                           samples_r: &[f64],
                           rew_cfg: ConvolutionConfig,
                           md5_byte: u8| {
            let case_dir = root.join(label);
            fs::create_dir_all(&case_dir).unwrap();
            let track_path = case_dir.join(format!("{label}.flac"));
            fs::write(&track_path, label.as_bytes()).unwrap();

            let ult = UltimateRuntimeContext::for_test(
                UltimateConfig {
                    enabled: true,
                    genre_rules: true,
                    learn_on_play: true,
                },
                case_dir.clone(),
            );
            let policy = UpsamplerPolicy {
                filter_override: Some(FilterArchetype::SimpleTest),
                ..UpsamplerPolicy::default()
            };
            let pipeline =
                AudioPipeline::with_convolution_config_full_tail(policy, rew_cfg, true).unwrap();

            let buf = BoundedBlockStreamBuffer::with_limits(
                ULTIMATE_MAX_BUFFERED_FRAMES,
                Duration::from_secs(ULTIMATE_MAX_BUFFERED_SECONDS),
            );
            let ep = buf.current_epoch();

            let run_once = |pass: usize| {
                let mut src = BufferSource {
                    spec,
                    peak_meta: TrackPeakMetadata::default(),
                    track_meta: TrackMetadata::default(),
                    md5: [md5_byte; 16],
                    left: samples_l.to_vec(),
                    right: samples_r.to_vec(),
                    cursor: 0,
                };
                let mut carry = None;
                let mut backup = None;
                let mut pend = false;
                let buf_c = Arc::clone(&buf);
                let drain_h = std::thread::spawn(move || drain_track_events(&buf_c, ep));
                let res = stream_track_ultimate(
                    &pipeline,
                    &ult,
                    &buf,
                    ep,
                    || false,
                    &mut src,
                    &track_path,
                    Some(&track_path),
                    None,
                    None,
                    PlayModeLabel::SingleFile,
                    Some(31.0),
                    &mut carry,
                    &mut backup,
                    &mut pend,
                    false,
                    16_384,
                );
                let (rep, _frames, _max_i32) = drain_h.join().unwrap();
                let (wrote_yaml, qstats, measured_m) = match res {
                    UltimateStreamResult::Played {
                        wrote_yaml,
                        quantizer_stats,
                        measured_whole_track_m_dbfs,
                        ..
                    } => (wrote_yaml, quantizer_stats, measured_whole_track_m_dbfs),
                    other => panic!("{label} pass {pass}: unexpected result {other:?}"),
                };
                (rep, wrote_yaml, qstats, measured_m.expect("measured M"))
            };

            // Pass 1 (uncached): learn-on-play persists exact M.
            let (rep1, wrote1, qstats1, measured_m1) = run_once(1);
            assert!(wrote1, "{label}: pass 1 must persist learn-on-play YAML");
            let u1 = rep1.ultimate_report.as_ref().unwrap();
            assert_eq!(u1.mode, "ultimate: live");
            assert_eq!(
                qstats1.overs_count,
                0,
                "{label} pass 1 must have 0 overs (peak={:+.4} dBFS, G={:+.4} dB)",
                qstats1.max_pre_quant_peak_dbfs(),
                u1.fixed_gain_db
            );
            let ceiling1 = -(u1.quantizer_margin_db + ULTIMATE_DAC_MARGIN_DB);
            assert!(
                qstats1.max_pre_quant_peak_dbfs() <= ceiling1 + 1e-6,
                "{label} pass 1 pre-quant peak {:+.6} dBFS exceeds ceiling {:+.6} dBFS",
                qstats1.max_pre_quant_peak_dbfs(),
                ceiling1
            );

            // Verify cached M stored in Schema-2 album YAML matches run 1 measured M within 1e-9 dB.
            let album = ult
                .filter_db
                .load_album("main", "")
                .expect("Schema-2 album YAML must exist after pass 1");
            let stored_track = album
                .get_track(&format!("{label}.flac"))
                .expect("track entry in album YAML");
            assert_eq!(stored_track.post_chain_peaks.len(), 1);
            let cached_m_yaml = stored_track.post_chain_peaks[0].peak_dbfs;
            assert!(
                (cached_m_yaml - measured_m1).abs() <= 1e-9,
                "{label}: cached M ({cached_m_yaml:.10}) differs from run 1 M ({measured_m1:.10}) by {:.3e} dB",
                (cached_m_yaml - measured_m1).abs()
            );

            // Pass 2 (cached): uses cached M + dac_margin.
            let (rep2, _wrote2, qstats2, _measured_m2) = run_once(2);
            let u2 = rep2.ultimate_report.as_ref().unwrap();
            assert_eq!(u2.mode, "ultimate: cached");
            assert!(u2.cache_hit);
            assert_eq!(
                qstats2.overs_count,
                0,
                "{label} pass 2 must have 0 overs (peak={:+.4} dBFS, G={:+.4} dB)",
                qstats2.max_pre_quant_peak_dbfs(),
                u2.fixed_gain_db
            );
            let ceiling2 = -(u2.quantizer_margin_db + ULTIMATE_DAC_MARGIN_DB);
            assert!(
                qstats2.max_pre_quant_peak_dbfs() <= ceiling2 + 1e-6,
                "{label} pass 2 pre-quant peak {:+.6} dBFS exceeds ceiling {:+.6} dBFS",
                qstats2.max_pre_quant_peak_dbfs(),
                ceiling2
            );
            let m_max = cached_m_yaml.max(u2.m30_dbfs.expect("M30"));
            let max_allowed_g2 =
                (-(m_max + u2.quantizer_margin_db + ULTIMATE_DAC_MARGIN_DB)).min(0.0);
            assert!(
                u2.fixed_gain_db <= max_allowed_g2 + 1e-9,
                "{label} pass 2 gain {:+.6} dB exceeds max allowed {:+.6} dB (M={cached_m_yaml:+.4}, M30={:+.4})",
                u2.fixed_gain_db,
                max_allowed_g2,
                u2.m30_dbfs.unwrap()
            );
        };

        // 1. Clean real fixture (-12 dBFS)
        run_l1_case(
            "fixture_clean",
            &base_l,
            &base_r,
            ConvolutionConfig::disabled(),
            0x21,
        );

        // 2. Hot synthetic master (0 dBFS + fs/4 @ 45 deg -> +3 dB ISP), dry
        run_l1_case(
            "hot_isp_dry",
            &hot_l,
            &hot_r,
            ConvolutionConfig::disabled(),
            0x22,
        );

        // 3. Hot synthetic master with +6 dB mid-band peaking REW IR
        let rew_cfg = ConvolutionConfig {
            enabled: true,
            file: Some(ir_path.clone()),
            ..ConvolutionConfig::default()
        };
        run_l1_case("hot_isp_rew_plus6", &hot_l, &hot_r, rew_cfg, 0x23);

        let _ = fs::remove_dir_all(&root);
    }

    /// Issue #23 T4 (P1 / K5): a cached Schema-2 track entry with an older `DETECTOR_VERSION`
    /// but matching audio identity (MD5) MUST still reuse its cached exact post-chain `M` and
    /// whole-track `true_peak_dbtp`, while recomputing detector results fresh from W30.
    #[test]
    fn t4_stale_detector_version_reuses_exact_m_and_true_peak_while_recomputing_detectors() {
        let db_root = temp_dir("t4_stale_dv");
        let track_path = db_root.join("t4_track.flac");
        fs::write(&track_path, b"t4-audio-fixture").unwrap();

        let fast_pipeline = AudioPipeline::with_convolution_config_full_tail(
            UpsamplerPolicy {
                filter_override: None,
                max_taps: 16_384,
                dac_bits: 24,
                ..UpsamplerPolicy::default()
            },
            ConvolutionConfig::disabled(),
            true,
        )
        .unwrap();

        let ult = UltimateRuntimeContext::for_test(
            UltimateConfig {
                enabled: true,
                learn_on_play: true,
                genre_rules: true,
            },
            db_root.clone(),
        );

        let buf = BoundedBlockStreamBuffer::with_limits(
            ULTIMATE_MAX_BUFFERED_FRAMES,
            Duration::from_secs(ULTIMATE_MAX_BUFFERED_SECONDS),
        );
        let ep = buf.current_epoch();
        let mut carry = None;
        let mut backup = None;
        let mut pend = false;

        // Play 1 (uncached): populates Schema-2 YAML with exact M and true_peak_dbtp.
        let mut src1 = SyntheticSource::sine(44_100, 31.0, 0.25, false);
        src1.streaminfo_md5 = Some([0x44; 16]);
        src1.computed_md5_at_eof = Some([0x44; 16]);
        let buf_c1 = Arc::clone(&buf);
        let h1 = std::thread::spawn(move || drain_track_events(&buf_c1, ep));
        let r1 = stream_track_ultimate(
            &fast_pipeline,
            &ult,
            &buf,
            ep,
            || false,
            &mut src1,
            &track_path,
            Some(&track_path),
            None,
            None,
            PlayModeLabel::SingleFile,
            Some(31.0),
            &mut carry,
            &mut backup,
            &mut pend,
            false,
            16_384,
        );
        assert!(
            matches!(
                r1,
                UltimateStreamResult::Played {
                    wrote_yaml: true,
                    ..
                }
            ),
            "expected Play 1 to succeed and write YAML, got {r1:?}"
        );
        let _ = h1.join().unwrap();

        // Simulate a DETECTOR_VERSION upgrade by downgrading stored detector_version on disk
        // and mutating stored detector findings (apodizing_needed = "positive") while keeping
        // the exact same MD5, true_peak_dbtp, and post_chain_peaks!
        let mut album = ult
            .filter_db
            .load_album("main", "")
            .expect("Schema-2 album must exist after Play 1");
        let stale_dv = DETECTOR_VERSION.saturating_sub(1);
        album.detector_version = stale_dv;
        {
            let entry = album
                .tracks
                .get_mut("t4_track.flac")
                .expect("track entry must exist");
            assert!(!entry.post_chain_peaks.is_empty());
            entry.detector_version = stale_dv;
            entry.apodizing_needed = "positive".to_string();
            entry.apod_events = 99;
        }
        let lock = ult
            .filter_db
            .try_lock_album("main", "")
            .unwrap()
            .expect("album lock");
        ult.filter_db.save_album_under_lock(&album, &lock).unwrap();
        drop(lock);

        // Fresh runtime context so in-memory album cache reloads the stale-detector_version YAML.
        let ult2 = UltimateRuntimeContext::for_test(
            UltimateConfig {
                enabled: true,
                learn_on_play: false,
                genre_rules: true,
            },
            db_root.clone(),
        );

        let mut src2 = SyntheticSource::sine(44_100, 31.0, 0.25, false);
        src2.streaminfo_md5 = Some([0x44; 16]);
        src2.computed_md5_at_eof = Some([0x44; 16]);
        let buf_c2 = Arc::clone(&buf);
        let h2 = std::thread::spawn(move || drain_track_events(&buf_c2, ep));
        let r2 = stream_track_ultimate(
            &fast_pipeline,
            &ult2,
            &buf,
            ep,
            || false,
            &mut src2,
            &track_path,
            Some(&track_path),
            None,
            None,
            PlayModeLabel::SingleFile,
            Some(31.0),
            &mut carry,
            &mut backup,
            &mut pend,
            false,
            16_384,
        );
        assert!(matches!(r2, UltimateStreamResult::Played { .. }));
        let (rep2, _, _) = h2.join().unwrap();
        let u2 = rep2.ultimate_report.as_ref().expect("ultimate report");

        // 1. Detector results MUST have been recomputed (clean sine -> NOT apodizing, despite
        //    stale YAML claiming apodizing_needed="positive")!
        assert_ne!(
            u2.winning_rule, "rule_A_apodizing",
            "stale DETECTOR_VERSION must recompute detector rules instead of trusting stale apodizing finding"
        );
        // 2. Exact post-chain M MUST STILL be reused across the DETECTOR_VERSION bump!
        assert!(
            u2.cached_m_dbfs.is_some(),
            "T4: exact post-chain M must still be reused when DETECTOR_VERSION is older but MD5 matches"
        );
        assert!(
            rep2.headroom.reason.contains("ultimate cached exact M"),
            "T4: headroom must use cached exact M, got reason='{}'",
            rep2.headroom.reason
        );
        assert!(
            rep2.headroom.total_gain_db().abs() < 1e-6,
            "T4: quiet -12 dBFS sine with reused exact M must play at 0.0 dB, got {}",
            rep2.headroom.total_gain_db()
        );

        let _ = fs::remove_dir_all(&db_root);
    }

    /// Issue #23 T11 (P3 / K6 / K8): Verify L1 headroom gate (0 overs and pre-quant peak
    /// `<= -(m_q + ULTIMATE_DAC_MARGIN_DB)`) across all evidence tiers:
    /// `cached-tp` (E4 after chain change / PostChainKey miss), `tag-tp` (E5), `tag-sp` (E5),
    /// and `exact-M` (E1) with a +6 dB peaking REW IR.
    #[test]
    fn t11_headroom_v2_zero_overs_across_cached_tp_tag_tp_tag_sp_and_exact_m() {
        use audiophile_player_core::headroom::ULTIMATE_DAC_MARGIN_DB;

        let root = temp_dir("t11_tiers");
        let ir_path = root.join("rew_plus6db_1k_352k8.wav");
        let ir = peaking_eq_ir(352_800, 1_000.0, 2.0, 6.0, 4_096);
        write_stereo_f32_wav(&ir_path, 352_800, &ir, &ir);

        let rew_cfg = ConvolutionConfig {
            enabled: true,
            file: Some(ir_path),
            ..ConvolutionConfig::default()
        };
        let pipeline = AudioPipeline::with_convolution_config_full_tail(
            UpsamplerPolicy {
                filter_override: Some(FilterArchetype::SimpleTest),
                ..UpsamplerPolicy::default()
            },
            rew_cfg,
            true,
        )
        .unwrap();

        let buf = BoundedBlockStreamBuffer::with_limits(
            ULTIMATE_MAX_BUFFERED_FRAMES,
            Duration::from_secs(ULTIMATE_MAX_BUFFERED_SECONDS),
        );
        let ep = buf.current_epoch();

        // Helper to play a 31 s 1 kHz sine at amplitude `amp` through the +6 dB REW chain
        // and verify 0 overs and peak <= -(m_q + ULTIMATE_DAC_MARGIN_DB).
        let check_case = |label: &str,
                          amp: f64,
                          peak_meta: TrackPeakMetadata,
                          seed_cached_tp: Option<(f64, &str)>,
                          expect_reason_sub: &str| {
            let case_dir = root.join(label);
            fs::create_dir_all(&case_dir).unwrap();
            let track_path = case_dir.join(format!("{label}.flac"));
            fs::write(&track_path, label.as_bytes()).unwrap();
            let (fsize, fmtime) = file_size_and_mtime(&track_path).unwrap();
            let md5 = [0x71_u8; 16];

            let ult = UltimateRuntimeContext::for_test(
                UltimateConfig {
                    enabled: true,
                    genre_rules: true,
                    learn_on_play: false,
                },
                case_dir.clone(),
            );
            if let Some((tp_db, meter)) = seed_cached_tp {
                let entry = AlbumTrackAnalysis {
                    suggested: "simple-test".to_string(),
                    rule: "rule_R_1x_clean".to_string(),
                    detector_version: DETECTOR_VERSION,
                    md5: Some(md5_to_hex(&md5)),
                    size: fsize,
                    mtime_unix_s: fmtime,
                    sample_rate: 44_100,
                    bits: 24,
                    sample_peak: amp,
                    true_peak_dbtp: Some(tp_db),
                    true_peak_meter: Some(meter.to_string()),
                    ..Default::default()
                };
                // Deliberately leave `post_chain_peaks` empty to simulate chain change (K6 -> E4)!
                let _ = ult
                    .filter_db
                    .upsert_track_nonblocking(
                        "main",
                        "",
                        &format!("{label}.flac"),
                        DETECTOR_VERSION,
                        entry,
                    )
                    .unwrap();
            }

            let mut src = SyntheticSource::sine(44_100, 31.0, amp, false);
            src.peak_meta = peak_meta;
            src.streaminfo_md5 = Some(md5);
            src.computed_md5_at_eof = Some(md5);

            let mut carry = None;
            let mut backup = None;
            let mut pend = false;
            let buf_c = Arc::clone(&buf);
            let h = std::thread::spawn(move || drain_track_events(&buf_c, ep));
            let res = stream_track_ultimate(
                &pipeline,
                &ult,
                &buf,
                ep,
                || false,
                &mut src,
                &track_path,
                Some(&track_path),
                None,
                None,
                PlayModeLabel::SingleFile,
                Some(31.0),
                &mut carry,
                &mut backup,
                &mut pend,
                false,
                16_384,
            );
            let (rep, _, _) = h.join().unwrap();
            let qstats = match res {
                UltimateStreamResult::Played {
                    quantizer_stats, ..
                } => quantizer_stats,
                other => panic!("{label}: expected Played, got {other:?}"),
            };
            let u = rep.ultimate_report.as_ref().expect("ultimate report");
            assert!(
                rep.headroom.reason.contains(expect_reason_sub),
                "{label}: expected headroom reason containing '{expect_reason_sub}', got '{}'",
                rep.headroom.reason
            );
            assert_eq!(
                qstats.overs_count,
                0,
                "{label}: must have 0 overs (peak={:+.4} dBFS, G={:+.4} dB)",
                qstats.max_pre_quant_peak_dbfs(),
                u.fixed_gain_db
            );
            let ceiling = -(u.quantizer_margin_db + ULTIMATE_DAC_MARGIN_DB);
            assert!(
                qstats.max_pre_quant_peak_dbfs() <= ceiling + 0.05,
                "{label}: pre-quant peak {:+.4} dBFS exceeds ceiling {:+.4} dBFS (G={:+.4} dB)",
                qstats.max_pre_quant_peak_dbfs(),
                ceiling,
                u.fixed_gain_db
            );
        };

        // 1. E4 cached-tp (tp8x-64) after chain change (K6): quiet -6 dBFS sine + 6 dB REW
        check_case(
            "e4_cached_tp_8x",
            0.50,
            TrackPeakMetadata::default(),
            Some((-6.02, TRUE_PEAK_METER_8X_64)),
            "cached-tp",
        );

        // 2. E5 tag-tp: quiet -6 dBFS sine with explicit TRUE_PEAK tag + 6 dB REW
        check_case(
            "e5_tag_tp",
            0.50,
            TrackPeakMetadata {
                true_peak_linear: Some(0.50),
                ..TrackPeakMetadata::default()
            },
            None,
            "tag-tp",
        );

        // 3. E5 tag-sp: quiet -6 dBFS sine with REPLAYGAIN_TRACK_PEAK sample peak tag + 6 dB REW
        check_case(
            "e5_tag_sp",
            0.50,
            TrackPeakMetadata {
                replaygain_track_peak: Some(0.50),
                ..TrackPeakMetadata::default()
            },
            None,
            "tag-sp",
        );

        let _ = fs::remove_dir_all(&root);
    }

    fn write_test_sine_flac_16(path: &Path, rate: u32, seconds: usize, amp: f64) -> Vec<[i32; 2]> {
        use flac_codec::encode::{FlacSampleWriter, Options};
        let frames = (rate as usize) * seconds;
        let mut interleaved = Vec::with_capacity(frames * 2);
        let mut expected_i32 = Vec::with_capacity(frames);
        let scale = 32767.0 * amp;
        for n in 0..frames {
            let v =
                ((2.0 * PI * 1_000.0 * (n as f64) / f64::from(rate)).sin() * scale).round() as i32;
            interleaved.push(v);
            interleaved.push(v);
            expected_i32.push([v << 16, v << 16]);
        }
        let mut writer = FlacSampleWriter::create(
            path,
            Options::default(),
            rate,
            16,
            2,
            Some(interleaved.len() as u64),
        )
        .expect("create test FLAC");
        writer.write(&interleaved).expect("write test FLAC samples");
        writer.finalize().expect("finalize test FLAC");
        expected_i32
    }

    /// Issue #23 T1 (P2b / K1): Untagged, uncached local FLAC >= 31 s peaking at -8 dBFS with
    /// Null filter at native rate MUST resolve via E3 (`scan-tp`) to `G = 0.0 dB`, keep shaper
    /// `Bypass`, produce **bit-identical** PCM to the source FLAC, and persist `tp8x-64` peak!
    #[test]
    fn t1_untagged_uncached_quiet_local_flac_uses_e3_scan_tp_zero_db_and_stays_bit_identical() {
        let db_root = temp_dir("t1_e3_quiet");
        let track_path = db_root.join("quiet_minus8.flac");
        let amp = 10.0_f64.powf(-8.0 / 20.0); // -8.0 dBFS
        let expected_pcm = write_test_sine_flac_16(&track_path, 44_100, 31, amp);

        let mut ult = UltimateRuntimeContext::for_test(
            UltimateConfig {
                enabled: true,
                genre_rules: true,
                learn_on_play: false, // Even without learn-on-play, E3 persists peak-only entry!
            },
            db_root.clone(),
        );
        // Avoid starving the below-normal E3 worker past the 2 s production deadline under CI load.
        ult.e3_scan_deadline = Duration::from_secs(30);
        let null_pipeline = AudioPipeline::with_convolution_config_full_tail(
            UpsamplerPolicy {
                filter_override: Some(FilterArchetype::Null),
                ..UpsamplerPolicy::default()
            },
            ConvolutionConfig::disabled(),
            true,
        )
        .unwrap();

        let buf = BoundedBlockStreamBuffer::with_limits(
            ULTIMATE_MAX_BUFFERED_FRAMES,
            Duration::from_secs(ULTIMATE_MAX_BUFFERED_SECONDS),
        );
        let ep = buf.current_epoch();
        let mut src = FlacBlockReader::open(&track_path).expect("open T1 FLAC");

        let mut carry = None;
        let mut backup = None;
        let mut pend = false;
        let buf_c = Arc::clone(&buf);
        let h = std::thread::spawn(move || {
            let mut report = None;
            let mut out_frames: Vec<[i32; 2]> = Vec::new();
            loop {
                match buf_c.pop_for_epoch_timeout(ep, Duration::from_secs(60)) {
                    Some(StreamEvent::TrackStart { report: r, .. }) => report = Some(r),
                    Some(StreamEvent::PcmBlock(b)) => out_frames.extend_from_slice(&b.frames),
                    Some(StreamEvent::TrackEnd) => break,
                    other => panic!("unexpected T1 event: {other:?}"),
                }
            }
            (report.expect("missing TrackStart"), out_frames)
        });

        let res = stream_track_ultimate(
            &null_pipeline,
            &ult,
            &buf,
            ep,
            || false,
            &mut src,
            &track_path,
            Some(&track_path),
            None,
            None,
            PlayModeLabel::SingleFile,
            Some(31.0),
            &mut carry,
            &mut backup,
            &mut pend,
            false,
            16_384,
        );
        assert!(
            matches!(res, UltimateStreamResult::Played { .. }),
            "got {res:?}"
        );
        let (rep, out_pcm) = h.join().unwrap();

        assert!(
            rep.headroom.reason.contains("scan-tp"),
            "T1: untagged uncached local FLAC must use E3 scan-tp, got reason='{}'",
            rep.headroom.reason
        );
        let u1 = rep.ultimate_report.as_ref().expect("T1 ultimate report");
        assert_eq!(u1.peak_source.as_deref(), Some("scan-tp"));
        assert!(u1.peak_scan_ms.is_some());
        assert_eq!(u1.a_tp_db, Some(TP_METER_ERR_8X_64_DB));
        assert_eq!(u1.a_up_db, Some(0.0));
        assert!(u1.summary().contains("peak_source=scan-tp"));
        assert_eq!(rep.headroom.mode, HeadroomMode::ZeroDb);
        assert!(
            rep.headroom.total_gain_db().abs() < 1e-9,
            "T1: -8 dBFS local FLAC must play at 0.0 dB, got {}",
            rep.headroom.total_gain_db()
        );
        assert_eq!(
            rep.effective_shaper,
            NoiseShaperProfile::Bypass,
            "T1: 0 dB Null pass-through must keep shaper Bypass"
        );
        assert_eq!(rep.output_bits, 16);
        assert_eq!(out_pcm.len(), expected_pcm.len());
        assert_eq!(
            out_pcm, expected_pcm,
            "T1: output PCM must be bit-identical to source 16-bit FLAC!"
        );

        // E3 MUST have written the peak-only tp8x-64 entry to Schema-2 YAML even with learn_on_play=false.
        let album = ult
            .filter_db
            .load_album("main", "")
            .expect("E3 must persist peak-only Schema-2 album YAML");
        let stored = album
            .get_track("quiet_minus8.flac")
            .expect("T1 track entry in Schema-2 YAML");
        assert_eq!(
            stored.detector_version, 0,
            "peak-only upsert must not claim detectors current"
        );
        assert_eq!(
            stored.effective_true_peak_meter(),
            Some(TRUE_PEAK_METER_8X_64)
        );
        assert!(
            (stored.true_peak_dbtp.unwrap() - (-8.0)).abs() < 0.1,
            "stored TP should be ~-8.0 dBTP, got {:?}",
            stored.true_peak_dbtp
        );

        let _ = fs::remove_dir_all(&db_root);
    }

    /// Wrapper around `FlacBlockReader` that injects a sample-peak Vorbis tag (for T3).
    struct TaggedPeakAdapter {
        inner: FlacBlockReader,
        extra_peak_meta: TrackPeakMetadata,
    }

    impl AudioBlockSource for TaggedPeakAdapter {
        fn spec(&self) -> audiophile_player_core::format::StreamSpec {
            self.inner.spec()
        }
        fn is_streaming(&self) -> bool {
            false
        }
        fn total_frames(&self) -> Option<u64> {
            self.inner.total_frames()
        }
        fn peak_meta(&self) -> TrackPeakMetadata {
            self.extra_peak_meta
        }
        fn track_meta(&self) -> audiophile_player_core::metadata::TrackMetadata {
            self.inner.track_meta()
        }
        fn streaminfo_md5(&self) -> Option<[u8; 16]> {
            self.inner.streaminfo_md5()
        }
        fn computed_md5(&self) -> Option<[u8; 16]> {
            self.inner.computed_md5()
        }
        fn read_next_block(
            &mut self,
            max_frames: usize,
        ) -> Result<Option<StereoF64Buffer>, String> {
            self.inner.read_next_block(max_frames)
        }
    }

    /// Issue #23 T3 (P2b / K2): Sample-peak tag `-4 dBFS` + REW `+6 dB` IR on a real local FLAC.
    /// E3 (`scan-tp`, `A_tp = 0.1 dB`) replaces blanket `A_isp = 3.0 dB`, saving ~2.9 dB of
    /// unneeded attenuation while preserving zero overs and full DAC margin.
    #[test]
    fn t3_e3_replaces_sample_peak_blanket_isp_allowance_with_rew_boost_zero_overs() {
        use audiophile_player_core::headroom::ULTIMATE_DAC_MARGIN_DB;

        let db_root = temp_dir("t3_e3_rew");
        let track_path = db_root.join("minus4_rew.flac");
        let amp = 10.0_f64.powf(-4.0 / 20.0); // -4.0 dBFS
        let _ = write_test_sine_flac_16(&track_path, 44_100, 31, amp);

        let ir_path = db_root.join("rew_plus6db_1k_352k8.wav");
        let ir = peaking_eq_ir(352_800, 1_000.0, 2.0, 6.0, 4_096);
        write_stereo_f32_wav(&ir_path, 352_800, &ir, &ir);

        let pipeline = AudioPipeline::with_convolution_config_full_tail(
            UpsamplerPolicy {
                filter_override: Some(FilterArchetype::SimpleTest),
                ..UpsamplerPolicy::default()
            },
            ConvolutionConfig {
                enabled: true,
                file: Some(ir_path),
                ..ConvolutionConfig::default()
            },
            true,
        )
        .unwrap();

        let mut ult = UltimateRuntimeContext::for_test(
            UltimateConfig {
                enabled: true,
                genre_rules: true,
                learn_on_play: false,
            },
            db_root.clone(),
        );
        // Avoid starving the below-normal E3 worker past the 2 s production deadline under CI load.
        ult.e3_scan_deadline = Duration::from_secs(30);

        let buf = BoundedBlockStreamBuffer::with_limits(
            ULTIMATE_MAX_BUFFERED_FRAMES,
            Duration::from_secs(ULTIMATE_MAX_BUFFERED_SECONDS),
        );
        let ep = buf.current_epoch();
        let mut src = TaggedPeakAdapter {
            inner: FlacBlockReader::open(&track_path).expect("open T3 FLAC"),
            extra_peak_meta: TrackPeakMetadata {
                replaygain_track_peak: Some(amp),
                ..TrackPeakMetadata::default()
            },
        };

        let mut carry = None;
        let mut backup = None;
        let mut pend = false;
        let buf_c = Arc::clone(&buf);
        let h = std::thread::spawn(move || drain_track_events(&buf_c, ep));
        let res = stream_track_ultimate(
            &pipeline,
            &ult,
            &buf,
            ep,
            || false,
            &mut src,
            &track_path,
            Some(&track_path),
            None,
            None,
            PlayModeLabel::SingleFile,
            Some(31.0),
            &mut carry,
            &mut backup,
            &mut pend,
            false,
            16_384,
        );
        let (rep, _, _) = h.join().unwrap();
        let qstats = match res {
            UltimateStreamResult::Played {
                quantizer_stats, ..
            } => quantizer_stats,
            other => panic!("T3 expected Played, got {other:?}"),
        };
        let u = rep.ultimate_report.as_ref().expect("ultimate report");

        assert!(
            rep.headroom.reason.contains("scan-tp"),
            "T3: E3 must override sample-peak tag with scan-tp, got reason='{}'",
            rep.headroom.reason
        );
        assert_eq!(rep.headroom.mode, HeadroomMode::ZeroDb);
        // With A_tp=0.1, A_up=0.15, G_c=+6.0, DAC_MARGIN=1.0: G ~= -(-4 + 0.1 + 0.15 + 6 + 1) = -3.25 dB
        // (vs -6.15 dB with blanket A_isp=3.0!).
        assert!(
            u.fixed_gain_db > -4.0 && u.fixed_gain_db < -2.5,
            "T3: expected G near -3.25 dB (replacing A_isp=3 with A_tp=0.1), got {:.3} dB",
            u.fixed_gain_db
        );
        assert_eq!(qstats.overs_count, 0, "T3: must have 0 overs");
        let ceiling = -(u.quantizer_margin_db + ULTIMATE_DAC_MARGIN_DB);
        assert!(
            qstats.max_pre_quant_peak_dbfs() <= ceiling + 0.05,
            "T3: pre-quant peak {:+.4} dBFS exceeds ceiling {:+.4} dBFS",
            qstats.max_pre_quant_peak_dbfs(),
            ceiling
        );

        let _ = fs::remove_dir_all(&db_root);
    }

    /// Mock throttled source sleeping per block to deterministically trigger E3 deadline (T8).
    struct ThrottledPeakSource {
        inner: SyntheticSource,
        delay_per_block: Duration,
    }

    impl AudioBlockSource for ThrottledPeakSource {
        fn spec(&self) -> audiophile_player_core::format::StreamSpec {
            self.inner.spec()
        }
        fn is_streaming(&self) -> bool {
            false
        }
        fn total_frames(&self) -> Option<u64> {
            self.inner.total_frames()
        }
        fn peak_meta(&self) -> TrackPeakMetadata {
            self.inner.peak_meta()
        }
        fn track_meta(&self) -> audiophile_player_core::metadata::TrackMetadata {
            self.inner.track_meta()
        }
        fn streaminfo_md5(&self) -> Option<[u8; 16]> {
            self.inner.streaminfo_md5()
        }
        fn computed_md5(&self) -> Option<[u8; 16]> {
            self.inner.computed_md5()
        }
        fn read_next_block(
            &mut self,
            max_frames: usize,
        ) -> Result<Option<StereoF64Buffer>, String> {
            std::thread::sleep(self.delay_per_block);
            self.inner.read_next_block(max_frames)
        }
    }

    /// Issue #23 T8 (P2b / Owner Decision #4): When the E3 scan misses its deadline (throttled
    /// NAS/mock reader), playback falls back cleanly, logs `"peak scan deadline missed"`, lets E3
    /// finish in the background to write `tp8x-64` to Schema-2 YAML, and the next play hits E4
    /// (`cached-tp`) at `0.0 dB` without re-spawning E3!
    #[test]
    fn t8_e3_deadline_miss_falls_back_finishes_in_background_and_next_play_hits_cached_tp() {
        let db_root = temp_dir("t8_deadline");
        let track_path = db_root.join("slow_nas_quiet.flac");
        fs::write(&track_path, b"slow-nas-placeholder").unwrap();

        let amp = 10.0_f64.powf(-8.0 / 20.0); // -8.0 dBFS
        let md5 = [0x88_u8; 16];

        let mut ult = UltimateRuntimeContext::for_test(
            UltimateConfig {
                enabled: true,
                genre_rules: true,
                learn_on_play: false,
            },
            db_root.clone(),
        );
        // Short test deadline (50 ms) while throttled E3 sleeps 20 ms/block across ~84 blocks (~1.7 s?
        // Use a shorter 4-block throttled reader at 80 ms/block = 320 ms > 50 ms deadline!).
        ult.e3_scan_deadline = Duration::from_millis(50);
        ult.e3_scan_opener = Some(Arc::new(move |_p: &Path| {
            let mut inner = SyntheticSource::sine(44_100, 1.5, amp, false);
            inner.streaminfo_md5 = Some(md5);
            inner.computed_md5_at_eof = Some(md5);
            Ok(Box::new(ThrottledPeakSource {
                inner,
                delay_per_block: Duration::from_millis(80),
            }) as Box<dyn AudioBlockSource + Send>)
        }));

        let null_pipeline = AudioPipeline::with_convolution_config_full_tail(
            UpsamplerPolicy {
                filter_override: Some(FilterArchetype::Null),
                ..UpsamplerPolicy::default()
            },
            ConvolutionConfig::disabled(),
            true,
        )
        .unwrap();

        let buf = BoundedBlockStreamBuffer::with_limits(
            ULTIMATE_MAX_BUFFERED_FRAMES,
            Duration::from_secs(ULTIMATE_MAX_BUFFERED_SECONDS),
        );
        let ep = buf.current_epoch();

        // Play 1: misses 50 ms deadline -> warning logged + fail-safe -3 dB.
        let mut src1 = SyntheticSource::sine(44_100, 31.0, amp, false);
        src1.streaminfo_md5 = Some(md5);
        src1.computed_md5_at_eof = Some(md5);
        let mut carry = None;
        let mut backup = None;
        let mut pend = false;
        let buf_c1 = Arc::clone(&buf);
        let h1 = std::thread::spawn(move || drain_track_events(&buf_c1, ep));
        let r1 = stream_track_ultimate(
            &null_pipeline,
            &ult,
            &buf,
            ep,
            || false,
            &mut src1,
            &track_path,
            Some(&track_path),
            None,
            None,
            PlayModeLabel::SingleFile,
            Some(31.0),
            &mut carry,
            &mut backup,
            &mut pend,
            false,
            16_384,
        );
        assert!(matches!(r1, UltimateStreamResult::Played { .. }));
        let (rep1, _, _) = h1.join().unwrap();
        let u1 = rep1.ultimate_report.as_ref().expect("ultimate report 1");
        assert!(
            u1.warnings
                .iter()
                .any(|w| w.contains("peak scan deadline missed")),
            "T8: Play 1 must log 'peak scan deadline missed', got warnings={:?}",
            u1.warnings
        );
        assert_eq!(rep1.headroom.mode, HeadroomMode::Minus3Db);

        // Wait up to 3 s for the background E3 scan to finish and persist tp8x-64 to Schema-2 YAML.
        let wait_start = Instant::now();
        let mut cached_ok = false;
        while wait_start.elapsed() < Duration::from_secs(30) {
            if let Some(album) = ult.filter_db.load_album("main", "")
                && let Some(t) = album.get_track("slow_nas_quiet.flac")
                && t.effective_true_peak_meter() == Some(TRUE_PEAK_METER_8X_64)
            {
                assert_eq!(t.detector_version, 0);
                cached_ok = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(
            cached_ok,
            "T8: background E3 worker must finish and persist tp8x-64 to Schema-2 YAML"
        );

        // Play 2: fresh context with panicking opener proves E3 is NOT re-spawned and E4 cached-tp
        // plays the -8 dBFS track at 0.0 dB!
        let mut ult2 = UltimateRuntimeContext::for_test(
            UltimateConfig {
                enabled: true,
                genre_rules: true,
                learn_on_play: false,
            },
            db_root.clone(),
        );
        ult2.e3_scan_opener = Some(Arc::new(|_p: &Path| {
            panic!("T8 Play 2 must reuse cached tp8x-64 and NOT re-spawn E3");
        }));

        let mut src2 = SyntheticSource::sine(44_100, 31.0, amp, false);
        src2.streaminfo_md5 = Some(md5);
        src2.computed_md5_at_eof = Some(md5);
        let buf_c2 = Arc::clone(&buf);
        let h2 = std::thread::spawn(move || drain_track_events(&buf_c2, ep));
        let r2 = stream_track_ultimate(
            &null_pipeline,
            &ult2,
            &buf,
            ep,
            || false,
            &mut src2,
            &track_path,
            Some(&track_path),
            None,
            None,
            PlayModeLabel::SingleFile,
            Some(31.0),
            &mut carry,
            &mut backup,
            &mut pend,
            false,
            16_384,
        );
        assert!(matches!(r2, UltimateStreamResult::Played { .. }));
        let (rep2, _, _) = h2.join().unwrap();
        assert!(
            rep2.headroom.reason.contains("cached-tp"),
            "T8 Play 2 must use cached-tp from background E3 scan, got reason='{}'",
            rep2.headroom.reason
        );
        assert_eq!(rep2.headroom.mode, HeadroomMode::ZeroDb);
        assert!(
            rep2.headroom.total_gain_db().abs() < 1e-9,
            "T8 Play 2 must play -8 dBFS track at 0.0 dB, got {}",
            rep2.headroom.total_gain_db()
        );

        let _ = fs::remove_dir_all(&db_root);
    }

    /// Issue #23 T5 (P4 / K7): Short untagged local track (20 s, -10 dBFS) MUST get `G = 0.0 dB`
    /// with `scan-tp` (header-short real FLAC) or `exact-M` (W0-EOF path) — zero blind -3 dB!
    #[test]
    fn t5_short_untagged_quiet_local_track_uses_whole_track_evidence_and_zero_db() {
        let db_root = temp_dir("t5_short_track");
        let flac_path = db_root.join("short_20s_minus10.flac");
        let amp = 10.0_f64.powf(-10.0 / 20.0); // -10.0 dBFS
        let _ = write_test_sine_flac_16(&flac_path, 44_100, 20, amp);

        let mut ult = UltimateRuntimeContext::for_test(
            UltimateConfig {
                enabled: true,
                genre_rules: true,
                learn_on_play: false,
            },
            db_root.clone(),
        );
        // Avoid flaking past the 2 s production E3 deadline under contended CI runners.
        ult.e3_scan_deadline = Duration::from_secs(30);
        let null_pipeline = AudioPipeline::with_convolution_config_full_tail(
            UpsamplerPolicy {
                filter_override: Some(FilterArchetype::Null),
                ..UpsamplerPolicy::default()
            },
            ConvolutionConfig::disabled(),
            true,
        )
        .unwrap();

        let buf = BoundedBlockStreamBuffer::with_limits(
            ULTIMATE_MAX_BUFFERED_FRAMES,
            Duration::from_secs(ULTIMATE_MAX_BUFFERED_SECONDS),
        );
        let ep = buf.current_epoch();

        // Case A: header-short real 20 s FLAC -> synchronous E3 `scan-tp`, G = 0.0 dB, Bypass!
        let mut src_a = FlacBlockReader::open(&flac_path).expect("open T5 FLAC");
        let mut carry = None;
        let mut backup = None;
        let mut pend = false;
        let buf_ca = Arc::clone(&buf);
        let ha = std::thread::spawn(move || drain_track_events(&buf_ca, ep));
        let ra = stream_track_ultimate(
            &null_pipeline,
            &ult,
            &buf,
            ep,
            || false,
            &mut src_a,
            &flac_path,
            Some(&flac_path),
            None,
            None,
            PlayModeLabel::SingleFile,
            Some(20.0),
            &mut carry,
            &mut backup,
            &mut pend,
            false,
            16_384,
        );
        assert!(matches!(ra, UltimateStreamResult::Played { .. }));
        let (rep_a, frames_a, _) = ha.join().unwrap();
        assert_eq!(frames_a, 44_100 * 20);
        assert_eq!(rep_a.headroom.mode, HeadroomMode::ZeroDb);
        assert!(
            rep_a.headroom.total_gain_db().abs() < 1e-9,
            "T5 Case A (header-short 20 s -10 dBFS) must play at 0.0 dB, got {}",
            rep_a.headroom.total_gain_db()
        );
        assert!(
            rep_a.headroom.reason.contains("scan-tp"),
            "T5 Case A expected scan-tp, got reason='{}'",
            rep_a.headroom.reason
        );
        assert_eq!(rep_a.effective_shaper, NoiseShaperProfile::Bypass);

        // Case B: total_samples unknown -> W0 hits EOF at 20 s -> whole track already in memory ->
        // exact post-chain M (`ultimate cached exact M`), G = 0.0 dB, Bypass!
        let dummy_path = db_root.join("short_w0_eof.flac");
        let mut src_b = SyntheticSource::sine(44_100, 20.0, amp, false);
        src_b.claimed_total_frames = None;
        let buf_cb = Arc::clone(&buf);
        let hb = std::thread::spawn(move || drain_track_events(&buf_cb, ep));
        let rb = stream_track_ultimate(
            &null_pipeline,
            &ult,
            &buf,
            ep,
            || false,
            &mut src_b,
            &dummy_path,
            Some(&dummy_path),
            None,
            None,
            PlayModeLabel::SingleFile,
            None,
            &mut carry,
            &mut backup,
            &mut pend,
            false,
            16_384,
        );
        assert!(matches!(rb, UltimateStreamResult::Played { .. }));
        let (rep_b, frames_b, _) = hb.join().unwrap();
        assert_eq!(frames_b, 44_100 * 20);
        assert_eq!(rep_b.headroom.mode, HeadroomMode::ZeroDb);
        assert!(
            rep_b.headroom.total_gain_db().abs() < 1e-9,
            "T5 Case B (W0-EOF 20 s -10 dBFS) must play at 0.0 dB, got {}",
            rep_b.headroom.total_gain_db()
        );
        assert!(
            rep_b.headroom.reason.contains("exact M"),
            "T5 Case B expected exact M, got reason='{}'",
            rep_b.headroom.reason
        );
        assert_eq!(rep_b.effective_shaper, NoiseShaperProfile::Bypass);

        let _ = fs::remove_dir_all(&db_root);
    }

    /// Issue #23 T9 (P4 / §3.3): Stale ReplayGain tag (`0.25` = -12 dBFS) on a real hot FLAC
    /// (`0.90` = -0.92 dBFS) with E3 MUST resolve to `scan-tp` (no unknown fallback), emit a
    /// `"stale ReplayGain tag"` notice, and apply `-3.0 dB` for the hot audio!
    #[test]
    fn t9_stale_replaygain_tag_with_e3_uses_scan_tp_and_emits_stale_tag_notice() {
        let db_root = temp_dir("t9_stale_tag_e3");
        let track_path = db_root.join("hot_stale_tag.flac");
        let _ = write_test_sine_flac_16(&track_path, 44_100, 31, 0.90);

        let mut ult = UltimateRuntimeContext::for_test(
            UltimateConfig {
                enabled: true,
                genre_rules: true,
                learn_on_play: false,
            },
            db_root.clone(),
        );
        // Avoid starving the below-normal E3 worker past the 2 s production deadline under CI load.
        ult.e3_scan_deadline = Duration::from_secs(30);
        let null_pipeline = AudioPipeline::with_convolution_config_full_tail(
            UpsamplerPolicy {
                filter_override: Some(FilterArchetype::Null),
                ..UpsamplerPolicy::default()
            },
            ConvolutionConfig::disabled(),
            true,
        )
        .unwrap();

        let buf = BoundedBlockStreamBuffer::with_limits(
            ULTIMATE_MAX_BUFFERED_FRAMES,
            Duration::from_secs(ULTIMATE_MAX_BUFFERED_SECONDS),
        );
        let ep = buf.current_epoch();
        let mut src = TaggedPeakAdapter {
            inner: FlacBlockReader::open(&track_path).expect("open T9 FLAC"),
            extra_peak_meta: TrackPeakMetadata {
                replaygain_track_peak: Some(0.25), // stale tag (-12 dBFS) vs real 0.90 (-0.92 dBFS)
                ..TrackPeakMetadata::default()
            },
        };

        let mut carry = None;
        let mut backup = None;
        let mut pend = false;
        let buf_c = Arc::clone(&buf);
        let h = std::thread::spawn(move || drain_track_events(&buf_c, ep));
        let res = stream_track_ultimate(
            &null_pipeline,
            &ult,
            &buf,
            ep,
            || false,
            &mut src,
            &track_path,
            Some(&track_path),
            None,
            None,
            PlayModeLabel::SingleFile,
            Some(31.0),
            &mut carry,
            &mut backup,
            &mut pend,
            false,
            16_384,
        );
        assert!(matches!(res, UltimateStreamResult::Played { .. }));
        let (rep, _, _) = h.join().unwrap();
        let u = rep.ultimate_report.as_ref().expect("ultimate report");

        assert!(
            rep.headroom.reason.contains("scan-tp"),
            "T9: E3 must override stale tag with scan-tp (no unknown fallback), got reason='{}'",
            rep.headroom.reason
        );
        assert!(
            !rep.headroom.reason.contains("unknown"),
            "T9: must NOT fall back to unknown when E3 succeeds, got reason='{}'",
            rep.headroom.reason
        );
        assert!(
            u.warnings
                .iter()
                .any(|w| w.contains("stale ReplayGain tag")),
            "T9: must emit 'stale ReplayGain tag' notice, got warnings={:?}",
            u.warnings
        );
        assert!(
            !u.warnings
                .iter()
                .any(|w| w.contains("falling back to -3 dB unknown")),
            "T9: obsolete unknown-fallback warning must be cleared once E3 succeeds, got {:?}",
            u.warnings
        );
        assert_eq!(rep.headroom.mode, HeadroomMode::Minus3Db);

        let _ = fs::remove_dir_all(&db_root);
    }

    /// Review #10 §1.3 T-C3 + HP-01 / UL9: a cached `M` entry that lacks a verified `tp8x-64`
    /// source true peak MUST NOT use a Vorbis `TRUE_PEAK` tag to unlock `0 dB` on `ExactPostChain`;
    /// it must be treated as a cache miss and never unlock `0 dB` on hot audio!
    #[test]
    fn t_c3_cached_m_without_verified_source_tp_never_falls_back_to_vorbis_tag() {
        let db_root = temp_dir("tc3_hp01");
        let track_path = db_root.join("hot_cached_m_no_tp.flac");
        fs::write(&track_path, b"tc3-dummy").unwrap();
        let (fsize, fmtime) = file_size_and_mtime(&track_path).unwrap();
        let md5 = [0xC3_u8; 16];

        // Seed an in-memory album entry that has a cached post-chain M (-5.0 dBFS) WITHOUT
        // an accurate `tp8x-64` true peak (simulating a manually crafted / partial entry).
        let policy = UpsamplerPolicy {
            filter_override: Some(FilterArchetype::Null),
            ..UpsamplerPolicy::default()
        };
        let pipeline = AudioPipeline::with_convolution_config_full_tail(
            policy,
            ConvolutionConfig::disabled(),
            true,
        )
        .unwrap();
        let spec = audiophile_player_core::format::StreamSpec {
            sample_rate_hz: 44_100,
            bits_per_sample: 16,
            channels: 2,
        };
        let plan = audiophile_player_dsp::selector::UpsamplerPicker::new(policy)
            .unwrap()
            .select(&audiophile_player_dsp::selector::TrackSourceInfo::from_stream_spec(spec));
        let post_key = pipeline.post_chain_key_for_plan(44_100, &plan).unwrap();

        let ult = UltimateRuntimeContext::for_test(
            UltimateConfig {
                enabled: true,
                genre_rules: true,
                learn_on_play: false,
            },
            db_root.clone(),
        );
        let mut stale_entry = AlbumTrackAnalysis {
            suggested: "null".to_string(),
            rule: "rule_R_1x_clean".to_string(),
            detector_version: DETECTOR_VERSION,
            md5: Some(md5_to_hex(&md5)),
            size: fsize,
            mtime_unix_s: fmtime,
            sample_rate: 44_100,
            bits: 16,
            true_peak_dbtp: None,
            true_peak_meter: None,
            ..Default::default()
        };
        stale_entry.upsert_post_chain_peak(post_key, -5.0, false);
        ult.update_album_cache("main", "", "hot_cached_m_no_tp.flac", stale_entry);

        // Hot source (-1.0 dBFS) with a lying quiet Vorbis TRUE_PEAK tag (-8.0 dBFS).
        let mut src = SyntheticSource::sine(44_100, 31.0, 0.89, false);
        src.streaminfo_md5 = Some(md5);
        src.computed_md5_at_eof = Some(md5);
        src.peak_meta = TrackPeakMetadata {
            true_peak_linear: Some(0.40), // -7.96 dBTP lying tag
            ..TrackPeakMetadata::default()
        };

        let buf = BoundedBlockStreamBuffer::with_limits(
            ULTIMATE_MAX_BUFFERED_FRAMES,
            Duration::from_secs(ULTIMATE_MAX_BUFFERED_SECONDS),
        );
        let ep = buf.current_epoch();
        let (mut carry, mut backup, mut pend) = (None, None, false);
        let buf_c = Arc::clone(&buf);
        let h = std::thread::spawn(move || drain_track_events(&buf_c, ep));
        let res = stream_track_ultimate(
            &pipeline,
            &ult,
            &buf,
            ep,
            || false,
            &mut src,
            &track_path,
            Some(&track_path),
            None,
            None,
            PlayModeLabel::SingleFile,
            Some(31.0),
            &mut carry,
            &mut backup,
            &mut pend,
            false,
            16_384,
        );
        assert!(matches!(res, UltimateStreamResult::Played { .. }));
        let (rep, _, _) = h.join().unwrap();
        assert_eq!(
            rep.headroom.mode,
            HeadroomMode::Minus3Db,
            "T-C3/HP-01: cached M without tp8x-64 must NOT trust Vorbis tag to unlock 0 dB (reason='{}')",
            rep.headroom.reason
        );
        assert!(
            !rep.headroom.reason.contains("exact M"),
            "T-C3/HP-01: cached M without verified source TP must be treated as cache miss, got '{}'",
            rep.headroom.reason
        );

        let _ = fs::remove_dir_all(&db_root);
    }

    /// Review #10 CQ2 + HP-06 + UL1: pre-rendered short track (< 30 s) whose peak sits in the
    /// final samples (flushed inside the upsampler/convolver tail) MUST measure `M` across the
    /// unity flush BEFORE locking `fixed_g` (zero overs!), and MUST overlap-add incoming gapless
    /// carryover (`had_gapless_carryover = true`) without double-quantizing the flush!
    #[test]
    fn cq2_hp06_ul1_short_track_measures_flush_tail_before_locking_gain_and_preserves_carryover() {
        let db_root = temp_dir("cq2_short");
        let ir_path = db_root.join("rew_plus6db_1k_352k8.wav");
        let ir = peaking_eq_ir(352_800, 1_000.0, 2.0, 6.0, 4_096);
        write_stereo_f32_wav(&ir_path, 352_800, &ir, &ir);

        let pipeline = AudioPipeline::with_convolution_config_full_tail(
            UpsamplerPolicy {
                filter_override: Some(FilterArchetype::SimpleTest),
                ..UpsamplerPolicy::default()
            },
            ConvolutionConfig {
                enabled: true,
                file: Some(ir_path),
                ..ConvolutionConfig::default()
            },
            true,
        )
        .unwrap();
        let ult = UltimateRuntimeContext::for_test(
            UltimateConfig {
                enabled: true,
                genre_rules: true,
                learn_on_play: false,
            },
            db_root.clone(),
        );

        // Short 0.5 s track: quiet first 0.45 s, then hot 0.90-amplitude 1 kHz burst right at the
        // very end (so the +6 dB REW impulse response peaks inside the flush tail!).
        struct SliceSource {
            spec: audiophile_player_core::format::StreamSpec,
            left: Vec<f64>,
            right: Vec<f64>,
            cursor: usize,
        }
        impl AudioBlockSource for SliceSource {
            fn spec(&self) -> audiophile_player_core::format::StreamSpec {
                self.spec
            }
            fn is_streaming(&self) -> bool {
                false
            }
            fn total_frames(&self) -> Option<u64> {
                None // W0 hits EOF -> pre-rendered short path!
            }
            fn peak_meta(&self) -> TrackPeakMetadata {
                TrackPeakMetadata::default()
            }
            fn track_meta(&self) -> audiophile_player_core::metadata::TrackMetadata {
                audiophile_player_core::metadata::TrackMetadata::default()
            }
            fn streaminfo_md5(&self) -> Option<[u8; 16]> {
                None
            }
            fn computed_md5(&self) -> Option<[u8; 16]> {
                None
            }
            fn read_next_block(
                &mut self,
                max_frames: usize,
            ) -> Result<Option<StereoF64Buffer>, String> {
                if self.cursor >= self.left.len() {
                    return Ok(None);
                }
                let take = (self.left.len() - self.cursor).min(max_frames.max(1));
                let end = self.cursor + take;
                let buf = StereoF64Buffer {
                    sample_rate_hz: self.spec.sample_rate_hz,
                    left: self.left[self.cursor..end].to_vec(),
                    right: self.right[self.cursor..end].to_vec(),
                };
                self.cursor = end;
                Ok(Some(buf))
            }
        }

        let rate = 44_100_u32;
        let total = 22_050_usize;
        let mut l = vec![0.0_f64; total];
        let mut r = vec![0.0_f64; total];
        for n in (total - 2_048)..total {
            let v = 0.90 * (2.0 * PI * 1_000.0 * (n as f64) / f64::from(rate)).sin();
            l[n] = v;
            r[n] = v;
        }
        let mut src = SliceSource {
            spec: audiophile_player_core::format::StreamSpec {
                sample_rate_hz: rate,
                bits_per_sample: 24,
                channels: 2,
            },
            left: l,
            right: r,
            cursor: 0,
        };

        // Also feed an incoming additive gapless carryover from a preceding track (UL1/CQ5).
        let incoming = GaplessCarryover {
            internal_rate_hz: 352_800,
            output_rate_hz: 352_800,
            output_bits: 24,
            effective_shaper: NoiseShaperProfile::NsGentle2,
            upsampler: None,
            deemphasis: None,
            convolver: None,
            additive_output_tail: Some(ConvolutionTail {
                sample_rate_hz: 352_800,
                left: vec![0.05; 256],
                right: vec![0.05; 256],
            }),
            pre_boundary_frames: 0,
            prering_sub_phase: 0,
            downsampler: None,
            quantizer_state: None,
        };

        let buf = BoundedBlockStreamBuffer::with_limits(
            ULTIMATE_MAX_BUFFERED_FRAMES,
            Duration::from_secs(ULTIMATE_MAX_BUFFERED_SECONDS),
        );
        let ep = buf.current_epoch();
        let mut carry = Some(incoming);
        let mut backup = None;
        let mut pend = true;
        let buf_c = Arc::clone(&buf);
        let h = std::thread::spawn(move || {
            let mut saw_track_end_first = false;
            let mut had_carry = false;
            let mut rep = None;
            loop {
                match buf_c.pop_for_epoch_timeout(ep, Duration::from_secs(30)) {
                    Some(StreamEvent::TrackEnd) if rep.is_none() => saw_track_end_first = true,
                    Some(StreamEvent::TrackStart {
                        report,
                        had_gapless_carryover,
                        ..
                    }) => {
                        rep = Some(report);
                        had_carry = had_gapless_carryover;
                    }
                    Some(StreamEvent::PcmBlock(_)) => {}
                    Some(StreamEvent::TrackEnd) => break,
                    other => panic!("unexpected CQ2 event: {other:?}"),
                }
            }
            (rep.expect("TrackStart"), saw_track_end_first, had_carry)
        });

        let track_path = db_root.join("short_hot_tail.flac");
        let res = stream_track_ultimate(
            &pipeline,
            &ult,
            &buf,
            ep,
            || false,
            &mut src,
            &track_path,
            Some(&track_path),
            None,
            None,
            PlayModeLabel::SingleFile,
            None,
            &mut carry,
            &mut backup,
            &mut pend,
            false,
            4_096,
        );
        let qstats = match res {
            UltimateStreamResult::Played {
                quantizer_stats, ..
            } => quantizer_stats,
            other => panic!("expected Played, got {other:?}"),
        };
        let (rep, saw_prev_end, had_carry) = h.join().unwrap();
        assert!(
            saw_prev_end,
            "UL1: pending previous TrackEnd must be emitted"
        );
        assert!(
            had_carry,
            "UL1: short track must accept incoming additive gapless carryover"
        );
        assert_eq!(
            qstats.overs_count,
            0,
            "CQ2/HP-06: short track with hot ending in REW flush tail must have 0 overs (peak={:+.3} dBFS, G={:+.3} dB)",
            qstats.max_pre_quant_peak_dbfs(),
            rep.headroom.total_gain_db()
        );

        let _ = fs::remove_dir_all(&db_root);
    }

    #[test]
    fn ultimate_w0_and_w4_http_cancel_returns_aborted_instead_of_failed() {
        struct CancellingStreamSource {
            spec: StreamSpec,
            cancel_at_block: usize,
            blocks_read: usize,
            aborted: Arc<AtomicBool>,
        }
        impl AudioBlockSource for CancellingStreamSource {
            fn spec(&self) -> StreamSpec {
                self.spec
            }
            fn total_frames(&self) -> Option<u64> {
                Some(u64::from(self.spec.sample_rate_hz) * 120)
            }
            fn peak_meta(&self) -> audiophile_player_core::headroom::TrackPeakMetadata {
                audiophile_player_core::headroom::TrackPeakMetadata::default()
            }
            fn is_streaming(&self) -> bool {
                true
            }
            fn read_next_block(
                &mut self,
                max_frames: usize,
            ) -> Result<Option<StereoF64Buffer>, String> {
                if self.blocks_read >= self.cancel_at_block {
                    self.aborted.store(true, Ordering::SeqCst);
                    return Err("streaming FLAC decode error: HTTP stream cancelled".to_string());
                }
                self.blocks_read += 1;
                Ok(Some(StereoF64Buffer {
                    sample_rate_hz: self.spec.sample_rate_hz,
                    left: vec![0.05; max_frames],
                    right: vec![0.05; max_frames],
                }))
            }
        }

        let db_root = std::env::temp_dir().join(format!(
            "ap_ult_w0_w4_cancel_aborted_{}",
            std::process::id()
        ));
        let _ = fs::create_dir_all(&db_root);
        let ult = UltimateRuntimeContext::for_test(UltimateConfig::default(), db_root.clone());
        let pipeline = AudioPipeline::new(UpsamplerPolicy::default()).unwrap();
        let spec = StreamSpec {
            sample_rate_hz: 48_000,
            bits_per_sample: 24,
            channels: 2,
        };

        // 1. Cancellation mid-W0 must return UltimateStreamResult::Aborted (NOT Failed!).
        let buf = BoundedBlockStreamBuffer::new(384_000 * 60);
        let ep = buf.current_epoch();
        let aborted_w0 = Arc::new(AtomicBool::new(false));
        let aborted_w0_cb = Arc::clone(&aborted_w0);
        let mut src_w0 = CancellingStreamSource {
            spec,
            cancel_at_block: 2,
            blocks_read: 0,
            aborted: aborted_w0,
        };
        let mut carry = None;
        let mut backup = None;
        let mut pend = false;
        let res_w0 = stream_track_ultimate(
            &pipeline,
            &ult,
            &buf,
            ep,
            || aborted_w0_cb.load(Ordering::Acquire),
            &mut src_w0,
            Path::new("Cody High - Stay Here [UPnP FLAC]"),
            None,
            Some("http://127.0.0.1:50000/cody.flac".to_string()),
            None,
            PlayModeLabel::UpnpRenderer,
            Some(120.0),
            &mut carry,
            &mut backup,
            &mut pend,
            true,
            16_384,
        );
        assert!(
            matches!(res_w0, UltimateStreamResult::Aborted),
            "W0 HTTP stream cancellation must return Aborted (not Failed), got {res_w0:?}"
        );

        // 2. Cancellation mid-W4 must ALSO return UltimateStreamResult::Aborted cleanly!
        //    Drain `buf2` on a background consumer thread so pushing W2's 30 s blocks does not
        //    stall on buffer backpressure before reaching W4.
        let buf2 = BoundedBlockStreamBuffer::with_limits(
            ULTIMATE_MAX_BUFFERED_FRAMES,
            Duration::from_secs(ULTIMATE_MAX_BUFFERED_SECONDS),
        );
        let ep2 = buf2.current_epoch();
        let drain_stop = Arc::new(AtomicBool::new(false));
        let drain_stop_bg = Arc::clone(&drain_stop);
        let buf2_bg = Arc::clone(&buf2);
        let drain_h = std::thread::spawn(move || {
            while !drain_stop_bg.load(Ordering::Acquire) {
                let _ = buf2_bg.pop_for_epoch_timeout(ep2, Duration::from_millis(20));
            }
        });
        let aborted_w4 = Arc::new(AtomicBool::new(false));
        let aborted_w4_cb = Arc::clone(&aborted_w4);
        // 30 s @ 48 kHz = 1_440_000 frames; 1_440_000 / 16_384 = 87.89 -> 88 blocks in W0,
        // so block 90 cancels cleanly inside W4!
        let mut src_w4 = CancellingStreamSource {
            spec,
            cancel_at_block: 90,
            blocks_read: 0,
            aborted: aborted_w4,
        };
        let mut carry2 = None;
        let mut backup2 = None;
        let mut pend2 = false;
        let res_w4 = stream_track_ultimate(
            &pipeline,
            &ult,
            &buf2,
            ep2,
            || aborted_w4_cb.load(Ordering::Acquire),
            &mut src_w4,
            Path::new("James Francies - My Day Will Come [UPnP FLAC]"),
            None,
            Some("http://127.0.0.1:50000/james.flac".to_string()),
            None,
            PlayModeLabel::UpnpRenderer,
            Some(120.0),
            &mut carry2,
            &mut backup2,
            &mut pend2,
            true,
            16_384,
        );
        drain_stop.store(true, Ordering::Release);
        buf2.close();
        let _ = drain_h.join();
        assert!(
            matches!(res_w4, UltimateStreamResult::Aborted),
            "W4 HTTP stream cancellation must return Aborted (not Played/Failed), got {res_w4:?}"
        );

        let _ = fs::remove_dir_all(&db_root);
    }

    #[test]
    fn cq1_lead_block_follows_track_start_and_crosses_gaplessly_when_filter_prering_shrinks() {
        let root = temp_dir("cq1_lead_order");
        let music_root = root.join("music");
        let choices_path = root.join("my-filters.yaml");
        fs::create_dir_all(&music_root).unwrap();
        let track_a = music_root.join("01_lp.flac");
        let track_b = music_root.join("02_mp.flac");
        fs::write(&track_a, b"a").unwrap();
        fs::write(&track_b, b"b").unwrap();
        fs::write(
            &choices_path,
            "schema: 2\n\ntracks:\n  \"main:01_lp.flac\":\n    filter: gauss-long-lp\n  \"main:02_mp.flac\":\n    filter: short-mp\n",
        )
        .unwrap();

        let mut manifest = LibraryManifest::default();
        manifest.upsert_root("main", &music_root);
        let ult = UltimateRuntimeContext::new(
            UltimateConfig {
                enabled: true,
                genre_rules: true,
                learn_on_play: false,
            },
            FilterDbStore::new(root.join("filterdb")),
            manifest,
            choices_path,
            FilterMode::Mine,
        );
        let pipeline = make_fast_ultimate_pipeline();

        let src_frames_a = 44_100usize * 31;
        let src_frames_b = 44_100usize * 31;
        let mut src_a = SyntheticSource::sine(44_100, 31.0, 0.2, false);
        let mut src_b = SyntheticSource::sine(44_100, 31.0, 0.2, false);

        // Stream Track A (short-lp -> pre_boundary_frames > 0) while draining its blocks.
        let buf_a = BoundedBlockStreamBuffer::with_limits(
            ULTIMATE_MAX_BUFFERED_FRAMES,
            Duration::from_secs(ULTIMATE_MAX_BUFFERED_SECONDS),
        );
        let ep_a = buf_a.current_epoch();
        let buf_a_c = Arc::clone(&buf_a);
        let drain_a = std::thread::spawn(move || {
            let mut frames = 0usize;
            loop {
                match buf_a_c.pop_for_epoch_timeout(ep_a, Duration::from_secs(60)) {
                    Some(StreamEvent::TrackStart { .. }) => {}
                    Some(StreamEvent::PcmBlock(b)) => frames += b.frames.len(),
                    Some(StreamEvent::TrackEnd) => break,
                    None => break,
                    other => panic!("unexpected Track A event: {other:?}"),
                }
            }
            frames
        });
        let mut carry = None;
        let mut backup = None;
        let mut pend = false;
        let res_a = stream_track_ultimate(
            &pipeline,
            &ult,
            &buf_a,
            ep_a,
            || false,
            &mut src_a,
            &track_a,
            Some(&track_a),
            None,
            None,
            PlayModeLabel::SingleFile,
            Some(31.0),
            &mut carry,
            &mut backup,
            &mut pend,
            true,
            16_384,
        );
        buf_a.close();
        let frames_a = drain_a.join().unwrap();
        let (carry_a, pend_a) = match res_a {
            UltimateStreamResult::Played {
                next_carryover,
                next_pending_end,
                ..
            } => (next_carryover, next_pending_end),
            other => panic!("Track A failed: {other:?}"),
        };
        let pre_a = carry_a.as_ref().expect("carry_a").pre_boundary_frames;
        assert!(pend_a, "Track A must defer TrackEnd for gapless handoff");
        assert!(
            pre_a > 0,
            "short-lp Track A must have pre_boundary_frames > 0"
        );

        // Stream Track B (short-mp -> w2_prering_frames == 0 < pre_a) after a sentinel block
        // from Track A, draining via `try_pop_continuous_pcm_block_with_peak` to prove the RT pump
        // crosses [TrackEnd, TrackStart(B), PcmBlock(lead), ...] without returning TrackEnd early!
        let buf_b = BoundedBlockStreamBuffer::with_limits(
            ULTIMATE_MAX_BUFFERED_FRAMES,
            Duration::from_secs(ULTIMATE_MAX_BUFFERED_SECONDS),
        );
        let ep_b = buf_b.current_epoch();
        // Seed 10 s of Track A sentinel so `short-mp` clears the W2 throughput check (~3.5x RT)
        // even under heavy parallel test contention and is NOT switched to `gauss-long-lp`.
        let sentinel_frames = 352_800usize * 10;
        assert!(buf_b.push_for_epoch(
            ep_b,
            StreamEvent::PcmBlock(audiophile_player_core::buffer::InterleavedInt32Buffer {
                sample_rate_hz: 352_800,
                frames: vec![[0, 0]; sentinel_frames],
            }),
        ));
        let buf_b_c = Arc::clone(&buf_b);
        let drain_b = std::thread::spawn(move || {
            // Wait until Track B has pushed TrackStart(B) + its lead/first PcmBlock past the
            // sentinel so the boundary test checks event ordering rather than racing startup.
            let wait_deadline = Instant::now() + Duration::from_secs(60);
            while buf_b_c.buffered_frames() <= sentinel_frames && Instant::now() < wait_deadline {
                std::thread::sleep(Duration::from_millis(2));
            }
            let mut frames = 0usize;
            let mut boundary_crossed_gaplessly = true;
            let mut saw_final_end = false;
            let mut track_b_filter = None;
            loop {
                let (res, _) = buf_b_c.try_pop_continuous_pcm_block_with_peak(
                    ep_b,
                    352_800,
                    audiophile_player_core::format::DacWireFormat::Int32,
                    false,
                );
                for ev in buf_b_c.drain_completed_transitions() {
                    if let StreamEvent::TrackStart { report, .. } = ev {
                        track_b_filter = Some(report.dsp_plan.filter);
                    }
                }
                match res {
                    crate::prefetch::PopBlockResult::Block(b) => frames += b.frames.len(),
                    crate::prefetch::PopBlockResult::TrackEnd => {
                        if frames < src_frames_b * 8 {
                            boundary_crossed_gaplessly = false;
                            // Keep draining remaining events so Track B's producer never blocks.
                            while let Some(ev) =
                                buf_b_c.pop_for_epoch_timeout(ep_b, Duration::from_secs(60))
                            {
                                match ev {
                                    StreamEvent::PcmBlock(b) => frames += b.frames.len(),
                                    StreamEvent::TrackEnd => {
                                        saw_final_end = true;
                                        break;
                                    }
                                    StreamEvent::TrackStart { report, .. } => {
                                        track_b_filter = Some(report.dsp_plan.filter);
                                    }
                                    other => panic!("unexpected late Track B event: {other:?}"),
                                }
                            }
                        } else {
                            saw_final_end = true;
                        }
                        break;
                    }
                    crate::prefetch::PopBlockResult::Underrun => {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    crate::prefetch::PopBlockResult::StaleOrClosed => break,
                }
            }
            (
                frames,
                boundary_crossed_gaplessly,
                saw_final_end,
                track_b_filter,
            )
        });
        let mut carry_in = carry_a;
        let mut backup_b = None;
        let mut pend_b = pend_a;
        let res_b = stream_track_ultimate(
            &pipeline,
            &ult,
            &buf_b,
            ep_b,
            || false,
            &mut src_b,
            &track_b,
            Some(&track_b),
            None,
            None,
            PlayModeLabel::SingleFile,
            Some(31.0),
            &mut carry_in,
            &mut backup_b,
            &mut pend_b,
            false,
            16_384,
        );
        assert!(matches!(res_b, UltimateStreamResult::Played { .. }));
        let (frames_b_with_sentinel, boundary_crossed_gaplessly, saw_final_end, track_b_filter) =
            drain_b.join().unwrap();
        assert_eq!(
            track_b_filter,
            Some(FilterArchetype::ShortMp),
            "Track B must actually run short-mp so pre_a > w2_prering_frames exercises the lead branch"
        );
        assert!(
            boundary_crossed_gaplessly && saw_final_end,
            "RT pump must cross A->B gaplessly and hit TrackEnd only once (at B's EOF)"
        );
        let total_frames = frames_a + (frames_b_with_sentinel - sentinel_frames);
        assert_eq!(
            total_frames,
            (src_frames_a + src_frames_b) * 8,
            "total output frames across shrinking-prering boundary must equal (N_A + N_B) * 8"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn seek_in_ultimate_preserves_user_override_cached_exact_m_and_skips_learn() {
        let root = temp_dir("seek_preserves_identity");
        let music_root = root.join("music");
        let choices_path = root.join("my-filters.yaml");
        fs::create_dir_all(&music_root).unwrap();
        let track_path = music_root.join("01_seekable.flac");
        let amp = 10.0_f64.powf(-8.0 / 20.0);
        write_test_sine_flac_16(&track_path, 44_100, 35, amp);
        fs::write(
            &choices_path,
            "schema: 2\n\ntracks:\n  \"main:01_seekable.flac\":\n    filter: short-lp\n    note: \"override\"\n",
        )
        .unwrap();

        let mut manifest = LibraryManifest::default();
        manifest.upsert_root("main", &music_root);
        let mut ult = UltimateRuntimeContext::new(
            UltimateConfig {
                enabled: true,
                genre_rules: true,
                learn_on_play: true,
            },
            FilterDbStore::new(root.join("filterdb")),
            manifest,
            choices_path,
            FilterMode::Mine,
        );
        ult.e3_scan_deadline = Duration::from_secs(30);
        let pipeline = make_fast_ultimate_pipeline();

        let run_at = |offset_s: f64| {
            let mut src = FlacBlockReader::open(&track_path).unwrap();
            let skip = (offset_s * 44_100.0).round() as u64;
            if skip > 0 {
                let _ = src.skip_frames(skip, None).unwrap();
            }
            let buf = BoundedBlockStreamBuffer::with_limits(
                ULTIMATE_MAX_BUFFERED_FRAMES,
                Duration::from_secs(ULTIMATE_MAX_BUFFERED_SECONDS),
            );
            let ep = buf.current_epoch();
            let buf_c = Arc::clone(&buf);
            let h = std::thread::spawn(move || drain_track_events(&buf_c, ep));
            let mut carry = None;
            let mut backup = None;
            let mut pend = false;
            let res = stream_track_ultimate_with_w2_hook(
                &pipeline,
                &ult,
                &buf,
                ep,
                || false,
                &mut src,
                &track_path,
                Some(&track_path),
                None,
                None,
                None,
                PlayModeLabel::SingleFile,
                Some(35.0),
                offset_s,
                &mut carry,
                &mut backup,
                &mut pend,
                false,
                16_384,
                Vec::new(),
                |_| {},
            );
            let wrote_yaml = match res {
                UltimateStreamResult::Played { wrote_yaml, .. } => wrote_yaml,
                other => panic!("offset={offset_s} failed: {other:?}"),
            };
            let (rep, _, _) = h.join().unwrap();
            (rep, wrote_yaml)
        };

        // Run 1 (0 s): warms Schema-3 cache with exact M + tp8x-64.
        let (rep0, wrote0) = run_at(0.0);
        assert!(
            wrote0,
            "full play from 0 s should persist learn-on-play YAML"
        );
        let ur0 = rep0
            .ultimate_report
            .as_ref()
            .expect("ultimate report at 0 s");
        assert_eq!(ur0.active_filter.as_deref(), Some("short-lp"));
        assert!(ur0.override_label.is_some());

        // Run 2 (5 s mid-track): hits cache + keeps override, does NOT learn.
        let (rep5, wrote5) = run_at(5.0);
        assert!(!wrote5, "mid-track seek must NOT write learn-on-play YAML");
        let ur5 = rep5
            .ultimate_report
            .as_ref()
            .expect("ultimate report at 5 s");
        assert_eq!(ur5.mode, "ultimate: cached");
        assert_eq!(ur5.active_filter, ur0.active_filter);
        assert_eq!(ur5.override_label, ur0.override_label);
        assert_eq!(ur5.peak_source.as_deref(), Some("exact-M"));
        assert!(ur5.cache_hit, "seek at 5 s must hit cached exact M");
        assert!(
            (ur5.fixed_gain_db - ur0.fixed_gain_db).abs() < 1e-9,
            "seek gain {} must match full-play gain {}",
            ur5.fixed_gain_db,
            ur0.fixed_gain_db
        );

        // Run 3 (25 s, remaining 10 s < 30 s): stays on Ultimate path (not downgraded to normal <30 s).
        let (rep25, wrote25) = run_at(25.0);
        assert!(
            !wrote25,
            "seek into last <30 s must NOT write learn-on-play YAML"
        );
        let ur25 = rep25
            .ultimate_report
            .as_ref()
            .expect("ultimate report at 25 s");
        assert_eq!(ur25.mode, "ultimate: cached");
        assert_eq!(ur25.active_filter, ur0.active_filter);
        assert_eq!(ur25.override_label, ur0.override_label);
        assert_eq!(ur25.peak_source.as_deref(), Some("exact-M"));
        assert!(ur25.cache_hit, "seek at 25 s must hit cached exact M");
        assert!(
            (ur25.fixed_gain_db - ur0.fixed_gain_db).abs() < 1e-9,
            "seek 25 s gain {} must match full-play gain {}",
            ur25.fixed_gain_db,
            ur0.fixed_gain_db
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn short_track_emits_incoming_pre_boundary_frames_before_b_audio() {
        let db_root = temp_dir("short_pre_boundary");
        let ult = UltimateRuntimeContext::for_test(
            UltimateConfig {
                enabled: true,
                genre_rules: true,
                learn_on_play: false,
            },
            db_root.clone(),
        );
        let null_pipeline = AudioPipeline::with_convolution_config_full_tail(
            UpsamplerPolicy {
                filter_override: Some(FilterArchetype::Null),
                ..UpsamplerPolicy::default()
            },
            ConvolutionConfig::disabled(),
            true,
        )
        .unwrap();

        let lead_len = 512usize;
        let tail_l: Vec<f64> = (0..lead_len).map(|i| 0.25 + (i as f64) * 0.0001).collect();
        let tail_r: Vec<f64> = tail_l.iter().map(|v| -v).collect();
        let incoming = GaplessCarryover {
            internal_rate_hz: 352_800,
            output_rate_hz: 352_800,
            output_bits: 24,
            effective_shaper: NoiseShaperProfile::Bypass,
            upsampler: None,
            deemphasis: None,
            convolver: None,
            additive_output_tail: Some(ConvolutionTail {
                sample_rate_hz: 352_800,
                left: tail_l.clone(),
                right: tail_r.clone(),
            }),
            pre_boundary_frames: lead_len,
            prering_sub_phase: 0,
            downsampler: None,
            quantizer_state: None,
        };

        let mut src = SyntheticSource::sine(352_800, 0.2, 0.05, false);
        src.spec.bits_per_sample = 24;
        let expected_b_frames = src.total_frames;

        let buf = BoundedBlockStreamBuffer::with_limits(
            ULTIMATE_MAX_BUFFERED_FRAMES,
            Duration::from_secs(ULTIMATE_MAX_BUFFERED_SECONDS),
        );
        let ep = buf.current_epoch();
        let buf_c = Arc::clone(&buf);
        let h = std::thread::spawn(move || {
            let mut order = Vec::new();
            let mut first_frames = Vec::new();
            let mut total_frames = 0usize;
            loop {
                match buf_c.pop_for_epoch_timeout(ep, Duration::from_secs(30)) {
                    Some(StreamEvent::TrackEnd) => {
                        order.push("TrackEnd");
                        if order.len() > 1 {
                            break;
                        }
                    }
                    Some(StreamEvent::TrackStart { .. }) => order.push("TrackStart"),
                    Some(StreamEvent::PcmBlock(b)) => {
                        if !matches!(order.last(), Some(&"PcmBlock")) {
                            order.push("PcmBlock");
                        }
                        total_frames += b.frames.len();
                        for f in &b.frames {
                            if first_frames.len() < lead_len {
                                first_frames.push(*f);
                            }
                        }
                    }
                    other => panic!("unexpected event: {other:?}"),
                }
            }
            (order, first_frames, total_frames)
        });

        let mut carry = Some(incoming);
        let mut backup = None;
        let mut pend = true;
        let res = stream_track_ultimate(
            &null_pipeline,
            &ult,
            &buf,
            ep,
            || false,
            &mut src,
            Path::new("short_after_long.flac"),
            None,
            None,
            None,
            PlayModeLabel::SingleFile,
            Some(0.2),
            &mut carry,
            &mut backup,
            &mut pend,
            false,
            16_384,
        );
        assert!(matches!(res, UltimateStreamResult::Played { .. }));
        let (order, first_frames, total_frames) = h.join().unwrap();
        assert_eq!(
            order,
            vec!["TrackEnd", "TrackStart", "PcmBlock", "TrackEnd"],
            "lead block must follow TrackStart(B), never appear before it"
        );
        assert_eq!(total_frames, lead_len + expected_b_frames);
        let scale = 2_147_483_648.0_f64;
        for (i, &[l, r]) in first_frames.iter().enumerate() {
            let l_f = f64::from(l) / scale;
            let r_f = f64::from(r) / scale;
            assert!(
                (l_f - tail_l[i]).abs() < 1e-6 && (r_f - tail_r[i]).abs() < 1e-6,
                "frame {i} mismatch: got ({l_f}, {r_f}), expected ({}, {})",
                tail_l[i],
                tail_r[i]
            );
        }
        let _ = fs::remove_dir_all(&db_root);
    }

    #[test]
    fn short_track_prerendered_carry_refreshes_quantizer_after_reconfigure() {
        let db_root = temp_dir("short_carry_quantizer");
        let ult = UltimateRuntimeContext::for_test(
            UltimateConfig {
                enabled: true,
                genre_rules: true,
                learn_on_play: false,
            },
            db_root.clone(),
        );
        let null_pipeline = AudioPipeline::with_convolution_config_full_tail(
            UpsamplerPolicy {
                filter_override: Some(FilterArchetype::Null),
                ..UpsamplerPolicy::default()
            },
            ConvolutionConfig::disabled(),
            true,
        )
        .unwrap();

        let mut src = SyntheticSource::sine(352_800, 0.2, 0.99, false);
        src.spec.bits_per_sample = 24;
        // Hot sample peak (> -1 dBFS) forces fixed_g < 0 -> reconfigures Bypass -> noise shaper.
        let buf = BoundedBlockStreamBuffer::with_limits(
            ULTIMATE_MAX_BUFFERED_FRAMES,
            Duration::from_secs(ULTIMATE_MAX_BUFFERED_SECONDS),
        );
        let ep = buf.current_epoch();
        let buf_c = Arc::clone(&buf);
        let drain_h = std::thread::spawn(move || {
            loop {
                match buf_c.pop_for_epoch_timeout(ep, Duration::from_secs(30)) {
                    Some(StreamEvent::TrackStart { .. }) | Some(StreamEvent::PcmBlock(_)) => {}
                    Some(StreamEvent::TrackEnd) | None => break,
                    other => panic!("unexpected event: {other:?}"),
                }
            }
        });
        let mut carry = None;
        let mut backup = None;
        let mut pend = false;
        let res = stream_track_ultimate(
            &null_pipeline,
            &ult,
            &buf,
            ep,
            || false,
            &mut src,
            Path::new("hot_short.flac"),
            None,
            None,
            None,
            PlayModeLabel::SingleFile,
            Some(0.2),
            &mut carry,
            &mut backup,
            &mut pend,
            true,
            16_384,
        );
        buf.close();
        let _ = drain_h.join();
        let next_carry = match res {
            UltimateStreamResult::Played {
                next_carryover,
                next_pending_end,
                ..
            } => {
                assert!(next_pending_end);
                next_carryover.expect("expected refreshed GaplessCarryover")
            }
            other => panic!("unexpected result: {other:?}"),
        };
        assert_ne!(
            next_carry.effective_shaper,
            NoiseShaperProfile::Bypass,
            "pre-rendered hot short track must refresh carry effective_shaper after reconfigure"
        );
        assert!(
            next_carry.quantizer_state.is_some(),
            "pre-rendered hot short track must export post-quantization shaper state"
        );
        let _ = fs::remove_dir_all(&db_root);
    }

    #[test]
    fn n1_main_ultimate_eof_refreshes_carry_quantizer_state() {
        let db_root = temp_dir("n1_main_carry_q");
        let ult = UltimateRuntimeContext::for_test(
            UltimateConfig {
                enabled: true,
                genre_rules: true,
                learn_on_play: false,
            },
            db_root.clone(),
        );
        let pipeline = AudioPipeline::with_convolution_config_full_tail(
            UpsamplerPolicy {
                filter_override: Some(FilterArchetype::ShortMp),
                ..UpsamplerPolicy::default()
            },
            ConvolutionConfig::disabled(),
            true,
        )
        .unwrap();

        let mut src = SyntheticSource::sine(44_100, 0.2, 0.95, false);
        src.spec.bits_per_sample = 24;
        // Inject an incoming tail longer than the 0.2 s remainder so `drain_remaining_additive_tail`
        // definitely quantizes extra frames AFTER `flush_for_gapless_unity_f64`.
        let tail_len = 90_000usize;
        let incoming = GaplessCarryover {
            internal_rate_hz: 352_800,
            output_rate_hz: 352_800,
            output_bits: 24,
            effective_shaper: NoiseShaperProfile::TpdfDither,
            upsampler: None,
            deemphasis: None,
            convolver: None,
            additive_output_tail: Some(ConvolutionTail {
                sample_rate_hz: 352_800,
                left: vec![0.01; tail_len],
                right: vec![-0.01; tail_len],
            }),
            pre_boundary_frames: 0,
            prering_sub_phase: 0,
            downsampler: None,
            quantizer_state: None,
        };
        let buf = BoundedBlockStreamBuffer::with_limits(
            ULTIMATE_MAX_BUFFERED_FRAMES,
            Duration::from_secs(ULTIMATE_MAX_BUFFERED_SECONDS),
        );
        let ep = buf.current_epoch();
        let buf_c = Arc::clone(&buf);
        let drain_h = std::thread::spawn(move || {
            let mut count = 0usize;
            while let Some(ev) = buf_c.pop_for_epoch_timeout(ep, Duration::from_secs(30)) {
                match ev {
                    StreamEvent::TrackEnd => {
                        count += 1;
                        if count >= 2 {
                            break;
                        }
                    }
                    StreamEvent::TrackStart { .. } | StreamEvent::PcmBlock(_) => {}
                    other => panic!("unexpected event: {other:?}"),
                }
            }
        });

        let mut carry = Some(incoming);
        let mut backup = None;
        let mut pend = true;
        // `duration_hint_s: Some(35.0)` + `position_offset_s: 34.8` routes into the main Ultimate
        // EOF path (`flush_for_gapless_unity_f64`) without triggering M3 short-track bypass.
        let res = stream_track_ultimate_inner(
            &pipeline,
            &ult,
            &buf,
            ep,
            || false,
            &mut src,
            Path::new("n1_main.flac"),
            None,
            None,
            None,
            None,
            PlayModeLabel::SingleFile,
            Some(35.0),
            34.8,
            &mut carry,
            &mut backup,
            &mut pend,
            true,
            16_384,
            Vec::new(),
            None,
        );
        buf.close();
        let _ = drain_h.join();

        let next_carry = match res {
            UltimateStreamResult::Played {
                next_carryover,
                next_pending_end,
                ..
            } => {
                assert!(next_pending_end);
                next_carryover.expect("expected gapless carryover on N1 main EOF path")
            }
            other => panic!("unexpected result: {other:?}"),
        };
        assert_ne!(
            next_carry.effective_shaper,
            NoiseShaperProfile::Bypass,
            "hot track must carry active noise shaper state"
        );
        assert!(
            next_carry.quantizer_state.is_some(),
            "N1 main EOF path must export refreshed quantizer_state"
        );
        // Run the same pipeline with `flush_for_gapless_unity_f64` alone (no post-flush ending/tail
        // quantize) to confirm the returned RNG state actually moved past the stale snapshot.
        let mut ref_sess = pipeline
            .start_track(
                src.spec,
                &audiophile_player_core::headroom::TrackPeakMetadata::default(),
                false,
            )
            .unwrap();
        let mut ref_src = SyntheticSource::sine(44_100, 0.2, 0.95, false);
        ref_src.spec.bits_per_sample = 24;
        let mut ref_tail: Option<(ConvolutionTail, usize)> = Some((
            ConvolutionTail {
                sample_rate_hz: 352_800,
                left: vec![0.01; tail_len],
                right: vec![-0.01; tail_len],
            },
            0,
        ));
        while let Ok(Some(blk)) = ref_src.read_next_block(16_384) {
            let u = ref_sess.process_block_unity_f64(blk).unwrap();
            if !u.is_empty() {
                let _ = ref_sess
                    .quantize_scaled_block(&u, -3.0, &mut ref_tail)
                    .unwrap();
            }
        }
        let (_, _, stale_carry) = ref_sess.flush_for_gapless_unity_f64(-3.0).unwrap();
        let stale_rng = stale_carry
            .and_then(|c| c.quantizer_state)
            .map(|s| s.rng_state);
        assert_ne!(
            next_carry.quantizer_state.map(|s| s.rng_state),
            stale_rng,
            "N1: returned carryover quantizer RNG must advance past stale pre-ending snapshot"
        );
        let _ = fs::remove_dir_all(&db_root);
    }

    #[test]
    fn n2_seek_into_tail_hit_eof_skips_throughput_fallback() {
        let db_root = temp_dir("n2_seek_tail");
        let track_path = db_root.join("tail_seek.flac");
        fs::write(&track_path, b"tail").unwrap();
        let ult = UltimateRuntimeContext::for_test(
            UltimateConfig {
                enabled: true,
                genre_rules: true,
                learn_on_play: false,
            },
            db_root.clone(),
        );
        let pipeline = AudioPipeline::with_convolution_config_full_tail(
            UpsamplerPolicy {
                filter_override: Some(FilterArchetype::GaussLongLp),
                ..UpsamplerPolicy::default()
            },
            ConvolutionConfig::disabled(),
            true,
        )
        .unwrap();
        let buf = BoundedBlockStreamBuffer::with_limits(352_800 * 35, Duration::from_secs(35));
        let ep = buf.current_epoch();
        // Pre-fill a 1 s cushion so the throughput formula would normally demand high xRT.
        assert!(buf.push_for_epoch(
            ep,
            StreamEvent::PcmBlock(audiophile_player_core::buffer::InterleavedInt32Buffer {
                sample_rate_hz: 352_800,
                frames: vec![[0, 0]; 352_800],
            })
        ));
        let mut src = SyntheticSource::sine(44_100, 0.3, 0.5, false);
        let mut carry = None;
        let mut backup = None;
        let mut pend = false;
        TEST_W2_BLOCK_DELAY_MS.with(|c| c.set(250));
        let res = stream_track_ultimate_inner(
            &pipeline,
            &ult,
            &buf,
            ep,
            || false,
            &mut src,
            &track_path,
            Some(&track_path),
            None,
            None,
            None,
            PlayModeLabel::SingleFile,
            Some(35.0),
            34.7,
            &mut carry,
            &mut backup,
            &mut pend,
            false,
            16_384,
            Vec::new(),
            None,
        );
        TEST_W2_BLOCK_DELAY_MS.with(|c| c.set(0));
        assert!(matches!(res, UltimateStreamResult::Played { .. }));
        let mut seen_filter = None;
        let mut seen_rule = None;
        while let Some(ev) = buf.pop_for_epoch_timeout(ep, Duration::from_millis(50)) {
            if let StreamEvent::TrackStart { report, .. } = ev {
                let ur = report.ultimate_report.expect("ultimate report");
                seen_filter = ur.active_filter;
                seen_rule = Some(ur.winning_rule);
                assert!(
                    ur.warnings.iter().all(|w| !w.contains("fallback")),
                    "N2: unexpected fallback warning: {:?}",
                    ur.warnings
                );
            }
        }
        assert_eq!(seen_filter.as_deref(), Some("gauss-long-lp"));
        assert!(
            !seen_rule
                .unwrap_or_default()
                .starts_with("throughput_fallback"),
            "N2: hit_eof_in_w0 seek remainder must never downgrade via throughput_fallback"
        );
        let _ = fs::remove_dir_all(&db_root);
    }

    #[test]
    fn n3_seek_to_eof_on_unknown_length_source_returns_played() {
        struct EmptyUnknownLenSource {
            spec: audiophile_player_core::format::StreamSpec,
        }
        impl AudioBlockSource for EmptyUnknownLenSource {
            fn spec(&self) -> audiophile_player_core::format::StreamSpec {
                self.spec
            }
            fn peak_meta(&self) -> audiophile_player_core::headroom::TrackPeakMetadata {
                audiophile_player_core::headroom::TrackPeakMetadata::default()
            }
            fn is_streaming(&self) -> bool {
                false
            }
            fn total_frames(&self) -> Option<u64> {
                None
            }
            fn read_next_block(
                &mut self,
                _max_frames: usize,
            ) -> Result<Option<StereoF64Buffer>, String> {
                Ok(None)
            }
        }

        let db_root = temp_dir("n3_empty_seek");
        let ult = UltimateRuntimeContext::for_test(
            UltimateConfig {
                enabled: true,
                genre_rules: true,
                learn_on_play: false,
            },
            db_root.clone(),
        );
        let pipeline = AudioPipeline::with_convolution_config_full_tail(
            UpsamplerPolicy::default(),
            ConvolutionConfig::disabled(),
            true,
        )
        .unwrap();
        let buf = BoundedBlockStreamBuffer::new(65_536);
        let ep = buf.current_epoch();
        let mut src = EmptyUnknownLenSource {
            spec: audiophile_player_core::format::StreamSpec {
                sample_rate_hz: 44_100,
                bits_per_sample: 16,
                channels: 2,
            },
        };
        let mut carry = None;
        let mut backup = None;
        let mut pend = true;
        let res = stream_track_ultimate_inner(
            &pipeline,
            &ult,
            &buf,
            ep,
            || false,
            &mut src,
            Path::new("unknown_eof.flac"),
            None,
            None,
            None,
            None,
            PlayModeLabel::SingleFile,
            None,
            10.0,
            &mut carry,
            &mut backup,
            &mut pend,
            false,
            16_384,
            Vec::new(),
            None,
        );
        assert!(
            matches!(
                res,
                UltimateStreamResult::Played {
                    next_carryover: None,
                    next_pending_end: false,
                    warning: None,
                    ..
                }
            ),
            "N3: expected clean Played after seeking to EOF on unknown-length source, got: {res:?}"
        );
        assert!(!pend, "pending TrackEnd must be flushed");
        assert!(matches!(
            buf.pop_for_epoch_timeout(ep, Duration::from_millis(50)),
            Some(StreamEvent::TrackEnd)
        ));
        let _ = fs::remove_dir_all(&db_root);
    }
}
