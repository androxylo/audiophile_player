// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Headless playback coordinator wiring the bounded-memory streaming pipeline:
//!   `FlacBlockReader` (`DEFAULT_SOURCE_BLOCK_FRAMES` chunks — never loads multi-GB files)
//!   -> Tidy 5-Stage `f64` `StreamingPipelineSession` (Headroom -> Upsampler -> Convolver
//!      -> Delay -> StreamingQuantizer)
//!   -> `BoundedBlockStreamBuffer` (~12 s lead cap, 2 s prebuffer watermark — zero hiccups)
//!   -> Native Rust `WDM-KS` WaveRT `play_block_stream` (zero Windows mixer, Audirvana-friendly Pause)
//!   -> Decoupled Localhost HTTP Control UI (`audiophile-player-control`, safe port 8085+).

use std::collections::VecDeque;
use std::io::{self, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use audiophile_player_control::security::validate_playable_flac_path;
use audiophile_player_control::server::ControlServer;
use audiophile_player_control::state::{
    ControlCommand, CurrentFormatInfo, CurrentTrackMeta, DspChainInfo, DspFilterMetrics,
    DspUltimateInfo, EngineStatusInfo, PlayModeLabel, QueueSnapshot, RestartWhen, SharedControl,
    StreamCaptureRequest, UpnpPlayRequest,
};
use audiophile_player_core::buffer::DEFAULT_SOURCE_BLOCK_FRAMES;
use std::str::FromStr;

use audiophile_player_core::config::{
    ConvolutionConfig, PlayerConfig, QuantizerConfig, UltimateConfig,
};
use audiophile_player_core::format::DacWireFormat;
use audiophile_player_core::json::JsonValue;
use audiophile_player_core::track_db::now_unix_secs;
use audiophile_player_dsp::pipeline::{AudioPipeline, GaplessAttachOutcome, GaplessCarryover};
use audiophile_player_dsp::selector::{
    FilterArchetype, NoiseShaperProfile, UNSUPPORTED_SAMPLE_RATE_PREFIX, UpsamplerPolicy,
};
use audiophile_player_output_win::hygiene::OptimizationLevel;
use audiophile_player_output_win::sink::{OutputError, PlaybackStats};
use audiophile_player_output_win::wasapi_exclusive::{
    WasapiDeliveryMode, WasapiExclusiveSink, probe_wasapi_device_capabilities,
};
use audiophile_player_output_win::wdm_ks::WdmKsSink;
use audiophile_player_source::flac::{
    AudioBlockSource, FlacBlockReader, UNSUPPORTED_CHANNEL_LAYOUT_PREFIX,
};
use audiophile_player_source::http_stream::{HttpAudioSource, HttpStreamHints};
use audiophile_player_source::library::{
    SequentialFlacCursor, default_user_music_dir, pick_random_flac_walk,
};
use audiophile_player_source::stream_capture::{
    CaptureEndReason, SharedCaptureTransport, StreamCaptureMonitor, StreamCaptureSource,
    verify_status_exclusive,
};
use audiophile_player_upnp::{UpnpRendererConfig, UpnpRendererServer, UpnpRendererState};

use crate::cli_args::{QuantizerCliOverride, UltimateCliOverride, UpnpCliOverride};
use crate::exit_codes::CliError;
use crate::lifecycle::{
    RunStateFile, RunStateGuard, SingleInstanceGuard, generate_api_token_hex, run_state_file_path,
};
use crate::prefetch::{
    BoundedBlockStreamBuffer, DEFAULT_MAX_BUFFERED_FRAMES, PREBUFFER_SECONDS, PopBlockResult,
    StreamEvent, ULTIMATE_MAX_BUFFERED_FRAMES, ULTIMATE_MAX_BUFFERED_SECONDS,
};
use crate::signals::{ShutdownController, ShutdownSignal};
use crate::ultimate::{
    NextTrackPreScanner, UltimateRuntimeContext, UltimateStreamResult,
    stream_track_ultimate_with_w2_hook,
};

/// Prebuffer cushion for live HTTP/UPnP streams (`2 s` at output rate — absorbs LAN/WAN jitter
/// and heavy 4M-tap REW/upsampler bursts while starting playback rapidly).
const UPNP_PREBUFFER_SECONDS: u32 = 2;

/// Prebuffer cushion for live exclusive kernel capture (`0.75 s` at output rate — ~16 Tidal
/// WaveRT packets / ~4 UPOLS FFT partitions for zero underruns with crisp startup latency).
const STREAM_CAPTURE_PREBUFFER_MS: usize = 750;

/// Tighter engine output buffer duration cap during live exclusive capture (`3 s`) so clock drift
/// never accumulates into a 24–30 s queue (Review #8 B4).
const STREAM_CAPTURE_MAX_BUFFERED: Duration = Duration::from_secs(3);

/// Maximum number of previously played local tracks retained for `Previous`.
const MAX_TRACK_HISTORY: usize = 64;

/// Target output frames per streaming DSP chunk (`65,536` = exact 1 UPOLS FFT partition,
/// `~171 ms` @ 384 kHz / `~186 ms` @ 352.8 kHz). Eliminates multi-second monolithic DSP gulps
/// at `8x–48x` upsampling ratios and keeps end-of-pipeline buffer fill `> 99%` across all rates.
const TARGET_OUTPUT_BLOCK_FRAMES: usize = 65_536;

/// Compute source read chunk size so each `session.process_block()` produces ~1 UPOLS partition
/// (`~65,536` output frames) at upsampled rates, or `~0.25 s` on non-8fS `--filter null`.
fn source_block_frames_for_rates(source_rate_hz: u32, output_rate_hz: u32) -> usize {
    let src = u64::from(source_rate_hz.max(1));
    let dst = u64::from(output_rate_hz.max(1));
    if dst <= src {
        ((src / 4) as usize).clamp(4_096, DEFAULT_SOURCE_BLOCK_FRAMES)
    } else {
        let scaled = ((TARGET_OUTPUT_BLOCK_FRAMES as u64) * src).div_ceil(dst);
        (scaled as usize).clamp(1_024, DEFAULT_SOURCE_BLOCK_FRAMES)
    }
}

/// Run idle mode (`--idle`): print start, park at 0% CPU until signal, print graceful stop.
pub fn run_idle(controller: &ShutdownController) {
    println!(
        "audiophile-player v{} started (idle mode — waiting for interrupt signal).",
        env!("CARGO_PKG_VERSION"),
    );
    let _ = io::stdout().flush();

    let sig = controller.wait_for_shutdown();
    print_shutdown_banner(sig);
}

/// Active playback modes representable in `EngineState::last_play`.
/// Making `Paused` and `Shutdown` unrepresentable here eliminates unreachable match arms.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PlayDirective {
    Random {
        root: PathBuf,
    },
    Sequential {
        root: PathBuf,
        seq_gen: u64,
        start_after: Option<PathBuf>,
        /// When true (`SingleFile` -> `Next`), iterate only `root`'s direct `.flac` files
        /// without descending into subdirectories.
        folder_only: bool,
        /// Additional tracks to skip after `start_after` (supports rapid chained flush-`Next`
        /// clicks before the producer buffers the next `TrackStart`).
        skip_count: usize,
    },
    SingleFile {
        file: PathBuf,
    },
    UpnpStream {
        request: UpnpPlayRequest,
    },
    StreamCapture {
        request: StreamCaptureRequest,
    },
    /// Play `track` once (replaying the track paused mid-play), then continue seamlessly into `then`.
    ResumeThen {
        track: PathBuf,
        then: Box<PlayDirective>,
    },
    /// Play `track` once starting at `seek_offset_ms`, then continue into `then`.
    SeekThen {
        track: PathBuf,
        seek_offset_ms: u64,
        then: Box<PlayDirective>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ProducerDirective {
    Paused,
    Active(PlayDirective),
    Shutdown,
}

struct ProducerControl {
    state: Mutex<(u64, ProducerDirective, Arc<AtomicBool>)>,
    cv: Condvar,
    #[cfg(test)]
    before_pause_enter: Option<Arc<std::sync::Barrier>>,
    #[cfg(test)]
    before_pause_release: Option<Arc<std::sync::Barrier>>,
}

impl ProducerControl {
    fn new(initial_epoch: u64, initial: ProducerDirective) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new((initial_epoch, initial, Arc::new(AtomicBool::new(false)))),
            cv: Condvar::new(),
            #[cfg(test)]
            before_pause_enter: None,
            #[cfg(test)]
            before_pause_release: None,
        })
    }

    #[cfg(test)]
    fn new_with_pause_barriers(
        initial_epoch: u64,
        initial: ProducerDirective,
        enter: Arc<std::sync::Barrier>,
        release: Arc<std::sync::Barrier>,
    ) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new((initial_epoch, initial, Arc::new(AtomicBool::new(false)))),
            cv: Condvar::new(),
            before_pause_enter: Some(enter),
            before_pause_release: Some(release),
        })
    }

    /// Publish a new `(epoch, directive)`. `Shutdown` is sticky and can never be overwritten.
    /// Signals the previous epoch's cancellation flag so any blocked HTTP stream aborts immediately.
    fn set(&self, epoch: u64, directive: ProducerDirective) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(st.1, ProducerDirective::Shutdown) {
            return;
        }
        st.2.store(true, Ordering::SeqCst);
        let next_cancel = Arc::new(AtomicBool::new(matches!(
            directive,
            ProducerDirective::Shutdown
        )));
        *st = (epoch, directive, next_cancel);
        self.cv.notify_all();
    }

    /// Producer-side compare-and-set: transition to `Paused` ONLY if `Shutdown` has not been
    /// requested and the control epoch still equals `expected_epoch`. Prevents stale producer
    /// exits from overwriting `Shutdown` (Ctrl+C hang) or a newer `Next`/play directive.
    fn pause_if_epoch(&self, expected_epoch: u64) -> bool {
        #[cfg(test)]
        if let Some(b) = &self.before_pause_enter {
            b.wait();
        }
        #[cfg(test)]
        if let Some(b) = &self.before_pause_release {
            b.wait();
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(st.1, ProducerDirective::Shutdown) || st.0 != expected_epoch {
            return false;
        }
        st.1 = ProducerDirective::Paused;
        self.cv.notify_all();
        true
    }

    #[cfg(test)]
    fn wait_active(&self) -> Option<(u64, PlayDirective)> {
        self.wait_active_with_cancel().map(|(e, d, _)| (e, d))
    }

    fn wait_active_with_cancel(&self) -> Option<(u64, PlayDirective, Arc<AtomicBool>)> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            match &st.1 {
                ProducerDirective::Shutdown => return None,
                ProducerDirective::Paused => {
                    st = self.cv.wait(st).unwrap_or_else(|e| e.into_inner());
                }
                ProducerDirective::Active(dir) => {
                    return Some((st.0, dir.clone(), Arc::clone(&st.2)));
                }
            }
        }
    }

    fn epoch(&self) -> u64 {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).0
    }
}

/// Consolidated consumer-side playback coordinator state.
struct EngineState<'a> {
    is_paused: bool,
    active_epoch: u64,
    last_play: PlayDirective,
    /// Path from the most recent `TrackStart` started/skipped by the consumer (or the last
    /// attempted path when an error-threshold auto-pause occurred).
    last_started_track: Option<PathBuf>,
    /// Bounded stack of previously played tracks for `ControlCommand::Previous`.
    history: VecDeque<PathBuf>,
    /// Prevents the next `record_anchor` after popping `Previous` from pushing back onto history.
    suppress_next_history_push: bool,
    /// Track that was actively playing when paused manually (or on output error) so clicking
    /// `Resume` replays that track and seamlessly continues the active mode. `None` after
    /// `EndOfQueue` / `FatalError` / `ErrorThresholdPause`.
    resume_track: Option<PathBuf>,
    /// Playback position in seconds captured at Pause time (`ap-4 §2 #11`).
    resume_position_s: Option<f64>,
    /// Display metadata captured at Pause time so browser reloads show track details while paused.
    resume_meta: Option<CurrentTrackMeta>,
    /// True when paused because the queue naturally reached `EndOfQueue` (so `Resume` in
    /// `Sequential` mode restarts from track 1 instead of immediately hitting `EndOfQueue` again).
    paused_at_end_of_queue: bool,
    /// UPnP `transport_gen` observed when transitioning to paused/stopped so a subsequent local
    /// `Resume` refuses to clobber a concurrent control-point `Stop`/`Play` (AP-R3-3).
    paused_upnp_gen: Option<u64>,
    /// True after a `Next` skip until the next track actually starts playing, so rapid chained
    /// `Next` clicks advance past a pre-buffered front `TrackStart` without double-skipping on
    /// a late `Next` right after a natural track end.
    just_skipped_track: bool,
    /// Number of extra tracks to skip past `last_started_track` when consecutive flush-`Next`
    /// clicks arrive before the producer delivers the next `TrackStart`.
    pending_flush_skips: usize,
    /// True while a flush-`Next` restart is in flight and no new `TrackStart` has started yet.
    awaiting_post_skip_start: bool,
    next_seq_gen: u64,
    buf: &'a BoundedBlockStreamBuffer,
    prod_ctrl: &'a ProducerControl,
    shared: &'a SharedControl,
    upnp_state: Option<Arc<UpnpRendererState>>,
    upnp_state_handle: Option<Arc<UpnpStateHandle>>,
    capture_transport: Option<SharedCaptureTransport>,
    /// Review #9 E2: when startup DAC rate probing hits `DeviceBusy`, keep a handle to the
    /// shared `DacOutputCapabilities` + configured `max_rate_hz` so the consumer re-probes on the
    /// first free open and re-renders the current track if the DAC's real capabilities differ.
    deferred_dac_probe: Option<(
        Arc<std::sync::RwLock<audiophile_player_core::format::DacOutputCapabilities>>,
        Option<u32>,
    )>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DispatchOutcome {
    Applied,
    /// Command was rejected (e.g. TOCTOU-invalidated `PlayFile`) with zero state/epoch change.
    Rejected,
}

fn effective_valid_bits(valid_bits: u16, bits_per_sample: u16) -> u16 {
    if valid_bits > 0 {
        valid_bits
    } else {
        bits_per_sample
    }
}

impl PlayDirective {
    /// True for multi-track directives (`Random`, `Sequential`, `ResumeThen`, `SeekThen`) where a
    /// `Next` arriving before Track 1 starts should skip Track 1 rather than replaying it (E9).
    fn awaits_first_track(&self) -> bool {
        !matches!(
            self,
            PlayDirective::SingleFile { .. }
                | PlayDirective::UpnpStream { .. }
                | PlayDirective::StreamCapture { .. }
        )
    }

    fn unwrap_then(self) -> Self {
        match self {
            PlayDirective::ResumeThen { then, .. } | PlayDirective::SeekThen { then, .. } => *then,
            other => other,
        }
    }
}

impl<'a> EngineState<'a> {
    #[cfg(test)]
    fn new(
        initial_epoch: u64,
        initial_dir: PlayDirective,
        buf: &'a BoundedBlockStreamBuffer,
        prod_ctrl: &'a ProducerControl,
        shared: &'a SharedControl,
    ) -> Self {
        Self::with_upnp(initial_epoch, initial_dir, buf, prod_ctrl, shared, None)
    }

    #[cfg(test)]
    fn with_upnp(
        initial_epoch: u64,
        initial_dir: PlayDirective,
        buf: &'a BoundedBlockStreamBuffer,
        prod_ctrl: &'a ProducerControl,
        shared: &'a SharedControl,
        upnp_state: Option<Arc<UpnpRendererState>>,
    ) -> Self {
        Self::with_sources(
            initial_epoch,
            initial_dir,
            buf,
            prod_ctrl,
            shared,
            upnp_state,
            None,
        )
    }

    fn with_sources(
        initial_epoch: u64,
        initial_dir: PlayDirective,
        buf: &'a BoundedBlockStreamBuffer,
        prod_ctrl: &'a ProducerControl,
        shared: &'a SharedControl,
        upnp_state: Option<Arc<UpnpRendererState>>,
        capture_transport: Option<SharedCaptureTransport>,
    ) -> Self {
        let next_seq_gen = match &initial_dir {
            PlayDirective::Sequential { seq_gen, .. } => seq_gen.wrapping_add(1),
            _ => 1,
        };
        let awaiting_first = initial_dir.awaits_first_track();
        Self {
            is_paused: false,
            active_epoch: initial_epoch,
            last_play: initial_dir,
            last_started_track: None,
            history: VecDeque::new(),
            suppress_next_history_push: false,
            resume_track: None,
            resume_position_s: None,
            resume_meta: None,
            paused_at_end_of_queue: false,
            paused_upnp_gen: None,
            just_skipped_track: awaiting_first,
            pending_flush_skips: 0,
            awaiting_post_skip_start: awaiting_first,
            next_seq_gen,
            buf,
            prod_ctrl,
            shared,
            upnp_state,
            upnp_state_handle: None,
            capture_transport,
            deferred_dac_probe: None,
        }
    }

    fn with_upnp_handle(mut self, handle: Arc<UpnpStateHandle>) -> Self {
        self.upnp_state_handle = Some(handle);
        self
    }

    fn current_upnp_state(&self) -> Option<Arc<UpnpRendererState>> {
        if let Some(ref h) = self.upnp_state_handle {
            h.get()
        } else {
            self.upnp_state.clone()
        }
    }

    fn with_deferred_dac_probe(
        mut self,
        shared_caps: Arc<std::sync::RwLock<audiophile_player_core::format::DacOutputCapabilities>>,
        max_rate_hz: Option<u32>,
    ) -> Self {
        self.deferred_dac_probe = Some((shared_caps, max_rate_hz));
        self
    }

    /// Re-render `track` under the active directive after a deferred DAC capability probe updates
    /// the target sample rate / wire format (Review #9 E2).
    fn rerender_current_track(&mut self, track: PathBuf) {
        let base_play = self.last_play.clone().unwrap_then();
        match base_play {
            PlayDirective::Random { root } => {
                self.start_directive(
                    PlayDirective::ResumeThen {
                        track,
                        then: Box::new(PlayDirective::Random { root }),
                    },
                    false,
                );
            }
            PlayDirective::Sequential {
                root, folder_only, ..
            } => {
                self.last_started_track = Some(track.clone());
                let after = self.sequential_after_last_started(root, folder_only, 0);
                self.start_directive(
                    PlayDirective::ResumeThen {
                        track,
                        then: Box::new(after),
                    },
                    false,
                );
            }
            PlayDirective::SingleFile { file } => {
                self.start_directive(PlayDirective::SingleFile { file }, true);
            }
            PlayDirective::UpnpStream { request } => {
                self.start_directive(PlayDirective::UpnpStream { request }, true);
            }
            PlayDirective::StreamCapture { request } => {
                self.start_directive(PlayDirective::StreamCapture { request }, true);
            }
            PlayDirective::ResumeThen { .. } | PlayDirective::SeekThen { .. } => unreachable!(),
        }
    }

    fn alloc_seq_gen(&mut self) -> u64 {
        let g = self.next_seq_gen;
        self.next_seq_gen = self.next_seq_gen.wrapping_add(1);
        g
    }

    fn record_anchor(&mut self, path: PathBuf) {
        if !self.suppress_next_history_push
            && let Some(prev) = self.last_started_track.as_ref()
            && prev != &path
            && self.history.back() != Some(prev)
        {
            if self.history.len() >= MAX_TRACK_HISTORY {
                self.history.pop_front();
            }
            self.history.push_back(prev.clone());
        }
        self.suppress_next_history_push = false;
        self.last_started_track = Some(path);
        self.pending_flush_skips = 0;
        self.awaiting_post_skip_start = false;
    }

    fn start_directive(&mut self, dir: PlayDirective, reset_started_track: bool) {
        let is_capture = matches!(dir, PlayDirective::StreamCapture { .. });
        self.buf.set_epoch_duration_cap(if is_capture {
            Some(STREAM_CAPTURE_MAX_BUFFERED)
        } else {
            None
        });
        if !is_capture {
            // User explicitly switched to local/UPnP while a capture stream may be running:
            // remember its generation so the monitor retry loop does not fight the user (B5).
            if let Some(ref cap) = self.capture_transport {
                let g = cap.active_generation();
                if g != 0 {
                    cap.mark_user_paused(g);
                }
            }
        }
        let ep = self.buf.reset_and_flush();
        if reset_started_track {
            self.last_started_track = None;
            self.history.clear();
            self.suppress_next_history_push = false;
        }
        self.resume_track = None;
        self.resume_position_s = None;
        self.resume_meta = None;
        self.paused_at_end_of_queue = false;
        self.paused_upnp_gen = None;
        // Review #3 Finding #20: for PlaySequential / PlayRandom, we have not started playing the
        // first track yet, so a Next arriving before Track 1 plays should advance past Track 1
        // (dropping any buffered TrackStart(01) or restarting with skip_count=1) rather than
        // replaying Track 1. SingleFile handles Next explicitly in dispatch().
        let awaiting_first = dir.awaits_first_track();
        self.pending_flush_skips = 0;
        self.awaiting_post_skip_start = awaiting_first;
        self.last_play = dir.clone();
        self.active_epoch = ep;
        self.is_paused = false;
        self.just_skipped_track = awaiting_first;
        self.prod_ctrl.set(ep, ProducerDirective::Active(dir));
    }

    /// Re-anchor `self.last_play` to a fresh `Sequential` cursor after `last_started_track` (E9).
    fn reanchor_last_play(&mut self, skip_count: usize) -> PlayDirective {
        match self.last_play.clone().unwrap_then() {
            PlayDirective::Sequential {
                root, folder_only, ..
            } => self.sequential_after_last_started(root, folder_only, skip_count),
            other => other,
        }
    }

    /// Resume a running exclusive capture generation if one is active (shared by `Next` and `Resume`, E9).
    fn try_resume_running_capture(&mut self, base_req: &StreamCaptureRequest) -> bool {
        let Some(ref cap) = self.capture_transport else {
            return false;
        };
        let Ok(st) = cap.get_status() else {
            return false;
        };
        if st.stream_running == 0 || verify_status_exclusive(&st).is_err() {
            return false;
        }
        let mut resumed = base_req.clone();
        resumed.generation = st.stream_generation;
        resumed.sample_rate_hz = st.format.sample_rate;
        resumed.channels = st.format.channels;
        resumed.bits_per_sample = st.format.bits_per_sample;
        resumed.valid_bits_per_sample =
            effective_valid_bits(st.format.valid_bits_per_sample, st.format.bits_per_sample);
        cap.clear_user_paused();
        self.start_directive(PlayDirective::StreamCapture { request: resumed }, true);
        true
    }

    fn pause_with_message(&mut self, msg: impl Into<String>) {
        let ep = self.buf.reset_and_flush();
        self.active_epoch = ep;
        self.is_paused = true;
        self.just_skipped_track = false;
        self.pending_flush_skips = 0;
        self.awaiting_post_skip_start = false;
        self.prod_ctrl.set(ep, ProducerDirective::Paused);
        self.shared.set_paused(msg.into());
    }

    /// Rebuild a `Sequential` directive positioned strictly after `last_started_track` (if any),
    /// skipping `skip_count` additional tracks and using a fresh `seq_gen` so the producer's
    /// decode-ahead cursor can never skip an unplayed track or collapse consecutive Nexts.
    fn sequential_after_last_started(
        &mut self,
        root: PathBuf,
        folder_only: bool,
        skip_count: usize,
    ) -> PlayDirective {
        let seq_gen = self.alloc_seq_gen();
        PlayDirective::Sequential {
            root,
            seq_gen,
            start_after: self.last_started_track.clone(),
            folder_only,
            skip_count,
        }
    }

    fn notify_upnp_preempted(&self) -> Option<u64> {
        if matches!(self.last_play, PlayDirective::UpnpStream { .. })
            && let Some(upnp) = self.current_upnp_state()
        {
            return Some(upnp.engine_mark_preempted());
        }
        None
    }

    fn sync_last_play_for_upnp_transition(&mut self, uri: &str, transport_gen: Option<u64>) {
        if !matches!(self.last_play, PlayDirective::UpnpStream { .. }) {
            return;
        }
        if let Some(upnp) = self.current_upnp_state() {
            if let Some(req) = upnp.current_play_request_for_uri(uri, transport_gen) {
                self.last_play = PlayDirective::UpnpStream { request: req };
            }
        } else if let PlayDirective::UpnpStream { ref mut request } = self.last_play {
            request.uri = uri.to_string();
            request.display_name = uri.to_string();
            request.seek_offset_s = None;
            request.prefetched_next_gen = None;
            request.transport_gen = transport_gen;
        }
    }

    fn dispatch(&mut self, cmd: ControlCommand) -> DispatchOutcome {
        match cmd {
            ControlCommand::PlayRandom(root) => {
                self.notify_upnp_preempted();
                self.start_directive(PlayDirective::Random { root }, true);
                DispatchOutcome::Applied
            }
            ControlCommand::PlaySequential(root) => {
                self.notify_upnp_preempted();
                let seq_gen = self.alloc_seq_gen();
                self.start_directive(
                    PlayDirective::Sequential {
                        root,
                        seq_gen,
                        start_after: None,
                        folder_only: false,
                        skip_count: 0,
                    },
                    true,
                );
                DispatchOutcome::Applied
            }
            ControlCommand::PlayFile(file) => {
                let root = self.shared.allowed_root();
                match validate_playable_flac_path(&file, Some(&root)) {
                    Ok(valid) => {
                        // Review #5 Finding #19: only preempt UPnP after validation succeeds!
                        self.notify_upnp_preempted();
                        self.start_directive(PlayDirective::SingleFile { file: valid }, true);
                        DispatchOutcome::Applied
                    }
                    Err(reason) => {
                        let msg = format!(
                            "Rejected invalid PlayFile path '{}': {reason}",
                            file.display()
                        );
                        eprintln!("  [reject] {msg}");
                        self.shared.record_action(msg);
                        DispatchOutcome::Rejected
                    }
                }
            }
            ControlCommand::PlayRandomFrom { dir, start_file } => {
                let root = self.shared.allowed_root();
                match validate_playable_flac_path(&start_file, Some(&root)) {
                    Ok(valid) => {
                        self.notify_upnp_preempted();
                        self.history.clear();
                        self.suppress_next_history_push = false;
                        self.last_started_track = Some(valid.clone());
                        self.start_directive(
                            PlayDirective::ResumeThen {
                                track: valid,
                                then: Box::new(PlayDirective::Random { root: dir }),
                            },
                            false,
                        );
                        DispatchOutcome::Applied
                    }
                    Err(reason) => {
                        let msg = format!(
                            "Rejected invalid start_file path '{}': {reason}",
                            start_file.display()
                        );
                        eprintln!("  [reject] {msg}");
                        self.shared.record_action(msg);
                        DispatchOutcome::Rejected
                    }
                }
            }
            ControlCommand::PlaySequentialFrom { dir, start_file } => {
                let root = self.shared.allowed_root();
                match validate_playable_flac_path(&start_file, Some(&root)) {
                    Ok(valid) => {
                        self.notify_upnp_preempted();
                        self.history.clear();
                        self.suppress_next_history_push = false;
                        self.last_started_track = Some(valid.clone());
                        let after = self.sequential_after_last_started(dir, false, 0);
                        self.start_directive(
                            PlayDirective::ResumeThen {
                                track: valid,
                                then: Box::new(after),
                            },
                            false,
                        );
                        DispatchOutcome::Applied
                    }
                    Err(reason) => {
                        let msg = format!(
                            "Rejected invalid start_file path '{}': {reason}",
                            start_file.display()
                        );
                        eprintln!("  [reject] {msg}");
                        self.shared.record_action(msg);
                        DispatchOutcome::Rejected
                    }
                }
            }
            ControlCommand::PlayUpnp(request) => {
                self.start_directive(PlayDirective::UpnpStream { request }, true);
                DispatchOutcome::Applied
            }
            ControlCommand::PlayStreamCapture(request) => {
                // Review #8 B1: when already actively playing exclusive capture, DO NOT flush the
                // engine buffer or interrupt WDM-KS! The producer follows generations seamlessly
                // inside the same epoch (preserving the previous track's full REW/upsampler tail).
                if !self.is_paused && matches!(self.last_play, PlayDirective::StreamCapture { .. })
                {
                    self.last_play = PlayDirective::StreamCapture { request };
                    return DispatchOutcome::Rejected;
                }
                if let Some(ref cap) = self.capture_transport {
                    cap.clear_user_paused();
                }
                self.notify_upnp_preempted();
                self.start_directive(PlayDirective::StreamCapture { request }, true);
                DispatchOutcome::Applied
            }
            ControlCommand::Next => {
                if let PlayDirective::StreamCapture { ref request } = self.last_play.clone() {
                    if self.is_paused && self.try_resume_running_capture(request) {
                        return DispatchOutcome::Applied;
                    }
                    // While actively streaming live capture, tracks are controlled in the host app.
                    return DispatchOutcome::Rejected;
                }
                if matches!(self.last_play, PlayDirective::UpnpStream { .. }) {
                    if let Some(next_req) = self
                        .current_upnp_state()
                        .as_deref()
                        .and_then(UpnpRendererState::engine_take_next_for_gapless)
                    {
                        self.start_directive(PlayDirective::UpnpStream { request: next_req }, true);
                        return DispatchOutcome::Applied;
                    }
                    // Review #6 Finding #7: when no NextURI is queued during UPnP playback,
                    // return Rejected so the consumer's resume loop clears `stop_handle` and
                    // continues playing the active stream instead of discarding remaining PCM.
                    return DispatchOutcome::Rejected;
                }
                println!("  [next] Skipping to next track...");
                let _ = io::stdout().flush();

                // From SingleFile, advance sequentially to the next file in that folder only,
                // anchoring `last_started_track = Some(file)` so a rapid second `Next` skips
                // further forward instead of jumping back to the first file in the folder.
                if let PlayDirective::SingleFile { file } = self.last_play.clone().unwrap_then() {
                    let parent = file
                        .parent()
                        .filter(|p| !p.as_os_str().is_empty())
                        .map(Path::to_path_buf)
                        .unwrap_or_else(|| self.shared.snapshot().active_folder);
                    let seq_gen = self.alloc_seq_gen();
                    let dir = PlayDirective::Sequential {
                        root: parent,
                        seq_gen,
                        start_after: Some(file.clone()),
                        folder_only: true,
                        skip_count: 0,
                    };
                    self.start_directive(dir, false);
                    self.last_started_track = Some(file);
                    self.awaiting_post_skip_start = true;
                    self.just_skipped_track = true;
                    return DispatchOutcome::Applied;
                }

                if !self.is_paused {
                    let (reused_prebuffered, ep, skipped_front) = self
                        .buf
                        .skip_to_next_track_or_flush(self.active_epoch, self.just_skipped_track);
                    if let Some(skipped_path) = skipped_front {
                        self.record_anchor(skipped_path);
                    }
                    self.active_epoch = ep;
                    self.just_skipped_track = true;
                    if reused_prebuffered {
                        return DispatchOutcome::Applied;
                    }
                    // Non-reuse flush: if another flush-Next already ran before a new TrackStart
                    // started, increment `pending_flush_skips` so consecutive Next clicks advance
                    // k tracks instead of collapsing onto the same restart anchor.
                    if self.awaiting_post_skip_start {
                        self.pending_flush_skips = self.pending_flush_skips.saturating_add(1);
                    } else {
                        self.pending_flush_skips = 0;
                        self.awaiting_post_skip_start = true;
                    }
                    let skip_count = self.pending_flush_skips;
                    let restart_dir = self.reanchor_last_play(skip_count);
                    self.last_play = restart_dir.clone();
                    self.prod_ctrl
                        .set(ep, ProducerDirective::Active(restart_dir));
                    return DispatchOutcome::Applied;
                }

                // Paused -> Next: resume the next track in the last active mode/folder, anchored
                // at `last_started_track` for Sequential so prefetched tracks discarded on Pause
                // are played instead of skipped (and error-threshold pauses resume past bad runs).
                let resume_dir = self.reanchor_last_play(0);
                self.start_directive(resume_dir, false);
                self.awaiting_post_skip_start = true;
                self.just_skipped_track = true;
                DispatchOutcome::Applied
            }
            ControlCommand::Previous => {
                let base_play = self.last_play.clone().unwrap_then();
                if matches!(base_play, PlayDirective::StreamCapture { .. }) {
                    return DispatchOutcome::Rejected;
                }
                if let PlayDirective::UpnpStream { mut request } = base_play {
                    if let Some(upnp) = self.current_upnp_state() {
                        if let Some(restarted) = upnp.engine_seek_current(0.0) {
                            self.start_directive(
                                PlayDirective::UpnpStream { request: restarted },
                                true,
                            );
                            return DispatchOutcome::Applied;
                        }
                        return DispatchOutcome::Rejected;
                    }
                    request.seek_offset_s = None;
                    request.prefetched_next_gen = None;
                    self.start_directive(PlayDirective::UpnpStream { request }, true);
                    return DispatchOutcome::Applied;
                }
                let target = self
                    .history
                    .pop_back()
                    .or_else(|| self.last_started_track.clone())
                    .or_else(|| self.resume_track.clone())
                    .or_else(|| match &base_play {
                        PlayDirective::SingleFile { file } => Some(file.clone()),
                        _ => None,
                    });
                let Some(track) = target else {
                    return DispatchOutcome::Rejected;
                };
                println!("  [previous] Returning to '{}'...", track.display());
                let _ = io::stdout().flush();
                self.suppress_next_history_push = true;
                self.last_started_track = Some(track.clone());
                match base_play {
                    PlayDirective::Random { root } => {
                        self.start_directive(
                            PlayDirective::ResumeThen {
                                track,
                                then: Box::new(PlayDirective::Random { root }),
                            },
                            false,
                        );
                    }
                    PlayDirective::Sequential {
                        root, folder_only, ..
                    } => {
                        let after = self.sequential_after_last_started(root, folder_only, 0);
                        self.start_directive(
                            PlayDirective::ResumeThen {
                                track,
                                then: Box::new(after),
                            },
                            false,
                        );
                    }
                    PlayDirective::SingleFile { .. } => {
                        self.start_directive(PlayDirective::SingleFile { file: track }, false);
                    }
                    PlayDirective::UpnpStream { .. }
                    | PlayDirective::StreamCapture { .. }
                    | PlayDirective::ResumeThen { .. }
                    | PlayDirective::SeekThen { .. } => unreachable!(),
                }
                DispatchOutcome::Applied
            }
            ControlCommand::SeekMs(position_ms) => {
                if self.is_paused {
                    return DispatchOutcome::Rejected;
                }
                let base_play = self.last_play.clone().unwrap_then();
                if matches!(base_play, PlayDirective::StreamCapture { .. }) {
                    self.shared
                        .record_action("Seek ignored: exclusive live stream cannot be seeked");
                    return DispatchOutcome::Rejected;
                }
                let target_s = (position_ms as f64) / 1000.0;
                if let PlayDirective::UpnpStream { mut request } = base_play {
                    if let Some(upnp) = self.current_upnp_state() {
                        if let Some(seek_req) = upnp.engine_seek_current(target_s) {
                            self.start_directive(
                                PlayDirective::UpnpStream { request: seek_req },
                                true,
                            );
                            return DispatchOutcome::Applied;
                        }
                        return DispatchOutcome::Rejected;
                    }
                    request.seek_offset_s = (position_ms > 0).then_some(target_s);
                    request.prefetched_next_gen = None;
                    self.start_directive(PlayDirective::UpnpStream { request }, true);
                    return DispatchOutcome::Applied;
                }
                let Some(track) = self
                    .last_started_track
                    .clone()
                    .or_else(|| match &base_play {
                        PlayDirective::SingleFile { file } => Some(file.clone()),
                        _ => None,
                    })
                else {
                    return DispatchOutcome::Rejected;
                };
                println!(
                    "  [seek] Seeking '{}' to {:.3} s...",
                    track.display(),
                    target_s
                );
                let _ = io::stdout().flush();
                let then = match base_play {
                    PlayDirective::Random { root } => PlayDirective::Random { root },
                    PlayDirective::Sequential {
                        root, folder_only, ..
                    } => {
                        self.last_started_track = Some(track.clone());
                        self.sequential_after_last_started(root, folder_only, 0)
                    }
                    PlayDirective::SingleFile { .. } => PlayDirective::SingleFile {
                        file: track.clone(),
                    },
                    PlayDirective::UpnpStream { .. }
                    | PlayDirective::StreamCapture { .. }
                    | PlayDirective::ResumeThen { .. }
                    | PlayDirective::SeekThen { .. } => unreachable!(),
                };
                self.start_directive(
                    PlayDirective::SeekThen {
                        track,
                        seek_offset_ms: position_ms,
                        then: Box::new(then),
                    },
                    false,
                );
                DispatchOutcome::Applied
            }
            ControlCommand::Pause | ControlCommand::PauseUpnp => {
                let from_upnp = matches!(cmd, ControlCommand::PauseUpnp);
                let was_playing = !self.is_paused;
                let snap_before_pause = if was_playing {
                    Some(self.shared.snapshot())
                } else {
                    None
                };
                let saved_resume_track = if was_playing {
                    self.last_started_track.clone()
                } else {
                    self.resume_track.clone()
                };
                let saved_resume_pos = if was_playing {
                    snap_before_pause.as_ref().and_then(|s| s.position_s)
                } else {
                    self.resume_position_s
                };
                let saved_resume_meta = if was_playing {
                    self.shared.current_meta()
                } else {
                    self.resume_meta.clone()
                };
                // Record user-paused capture generation so monitor does not auto-resume over
                // an explicit AP Pause (Review #8 B5).
                if let Some(ref cap) = self.capture_transport {
                    let g = cap.active_generation();
                    if g != 0 {
                        cap.mark_user_paused(g);
                    } else if let PlayDirective::StreamCapture { ref request } = self.last_play {
                        cap.mark_user_paused(request.generation);
                    }
                }
                let paused_upnp_gen = if !from_upnp {
                    self.notify_upnp_preempted()
                } else if matches!(self.last_play, PlayDirective::UpnpStream { .. }) {
                    self.current_upnp_state()
                        .as_deref()
                        .map(|u| u.current_transport_gen())
                } else {
                    None
                };
                if was_playing {
                    let backend = self.shared.output_backend();
                    let msg =
                        format!("Paused — {backend} stream closed (DAC available to Audirvana)");
                    let paused_track_str = snap_before_pause
                        .and_then(|s| s.current_track)
                        .or_else(|| saved_resume_track.as_ref().map(|p| p.display().to_string()));
                    let ep = self.buf.reset_and_flush();
                    self.active_epoch = ep;
                    self.is_paused = true;
                    self.just_skipped_track = false;
                    self.pending_flush_skips = 0;
                    self.awaiting_post_skip_start = false;
                    self.prod_ctrl.set(ep, ProducerDirective::Paused);
                    self.shared.set_paused_with_resume(
                        msg,
                        paused_track_str,
                        saved_resume_track.clone(),
                        saved_resume_meta.clone(),
                        saved_resume_pos,
                    );
                    println!("  [paused] {backend} stream closed (DAC released).");
                    let _ = io::stdout().flush();
                }
                self.resume_track = saved_resume_track;
                self.resume_position_s = saved_resume_pos;
                self.resume_meta = saved_resume_meta;
                self.paused_at_end_of_queue = false;
                if matches!(self.last_play, PlayDirective::UpnpStream { .. }) {
                    self.paused_upnp_gen = paused_upnp_gen;
                }
                DispatchOutcome::Applied
            }
            ControlCommand::Resume => {
                if !self.is_paused {
                    return DispatchOutcome::Rejected;
                }
                let base_play = self.last_play.clone().unwrap_then();
                let saved_pos_ms = self
                    .resume_position_s
                    .take()
                    .filter(|s| s.is_finite() && *s > 0.0)
                    .map(|s| (s * 1000.0).round() as u64)
                    .filter(|&ms| ms >= 500);
                self.resume_meta = None;
                match base_play {
                    PlayDirective::StreamCapture { request } => {
                        if self.try_resume_running_capture(&request) {
                            return DispatchOutcome::Applied;
                        }
                        self.shared.record_action(
                            "Resume ignored: exclusive stream is not running (press Play in Tidal, or choose a folder)",
                        );
                        DispatchOutcome::Rejected
                    }
                    PlayDirective::UpnpStream { mut request } => {
                        if let Some(upnp) = self.current_upnp_state() {
                            let Some(resumed_req) =
                                upnp.engine_begin_local_resume_current(self.paused_upnp_gen)
                            else {
                                return DispatchOutcome::Rejected;
                            };
                            self.start_directive(
                                PlayDirective::UpnpStream {
                                    request: resumed_req,
                                },
                                true,
                            );
                            DispatchOutcome::Applied
                        } else {
                            request.prefetched_next_gen = None;
                            self.start_directive(PlayDirective::UpnpStream { request }, true);
                            DispatchOutcome::Applied
                        }
                    }
                    PlayDirective::SingleFile { file } => {
                        if let Some(ms) = saved_pos_ms {
                            self.start_directive(
                                PlayDirective::SeekThen {
                                    track: file.clone(),
                                    seek_offset_ms: ms,
                                    then: Box::new(PlayDirective::SingleFile { file }),
                                },
                                true,
                            );
                        } else {
                            self.start_directive(PlayDirective::SingleFile { file }, true);
                        }
                        DispatchOutcome::Applied
                    }
                    PlayDirective::Random { root } => {
                        if let Some(track) = self.resume_track.take() {
                            let dir = if let Some(ms) = saved_pos_ms {
                                PlayDirective::SeekThen {
                                    track,
                                    seek_offset_ms: ms,
                                    then: Box::new(PlayDirective::Random { root }),
                                }
                            } else {
                                PlayDirective::ResumeThen {
                                    track,
                                    then: Box::new(PlayDirective::Random { root }),
                                }
                            };
                            self.start_directive(dir, false);
                        } else {
                            self.start_directive(PlayDirective::Random { root }, true);
                        }
                        DispatchOutcome::Applied
                    }
                    PlayDirective::Sequential {
                        root, folder_only, ..
                    } => {
                        if let Some(track) = self.resume_track.take() {
                            self.last_started_track = Some(track.clone());
                            let after = self.sequential_after_last_started(root, folder_only, 0);
                            let dir = if let Some(ms) = saved_pos_ms {
                                PlayDirective::SeekThen {
                                    track,
                                    seek_offset_ms: ms,
                                    then: Box::new(after),
                                }
                            } else {
                                PlayDirective::ResumeThen {
                                    track,
                                    then: Box::new(after),
                                }
                            };
                            self.start_directive(dir, false);
                        } else if self.paused_at_end_of_queue {
                            let seq_gen = self.alloc_seq_gen();
                            self.start_directive(
                                PlayDirective::Sequential {
                                    root,
                                    seq_gen,
                                    start_after: None,
                                    folder_only,
                                    skip_count: 0,
                                },
                                true,
                            );
                        } else {
                            let dir = self.sequential_after_last_started(root, folder_only, 0);
                            self.start_directive(dir, false);
                        }
                        DispatchOutcome::Applied
                    }
                    PlayDirective::ResumeThen { .. } | PlayDirective::SeekThen { .. } => {
                        unreachable!()
                    }
                }
            }
        }
    }
}

/// Merge `[quantizer]` config settings with explicit CLI `--dac-bits` / `--shaper` overrides
/// (CLI always takes precedence over `config.toml`).
fn resolve_upsampler_policy(
    mut cli_policy: UpsamplerPolicy,
    cli_quant: QuantizerCliOverride,
    cfg_quant: &QuantizerConfig,
) -> Result<UpsamplerPolicy, String> {
    cli_policy.dac_bits = cli_quant.dac_bits.unwrap_or(cfg_quant.dac_bits);
    cli_policy.shaper_override = match cli_quant.shaper {
        Some(explicit) => explicit,
        None => match cfg_quant.shaper.as_deref() {
            None => None,
            Some(name) if name.eq_ignore_ascii_case("auto") => None,
            Some(name) => Some(NoiseShaperProfile::from_str(name)?),
        },
    };
    cli_policy.validate()?;
    Ok(cli_policy)
}

#[cfg(test)]
mod quantizer_policy_tests {
    use super::*;

    #[test]
    fn cli_quantizer_flags_override_toml_config_and_auto_clears_toml_shaper() {
        let cfg = QuantizerConfig {
            dac_bits: 16,
            shaper: Some("ns-sharp-5".to_string()),
        };

        // No CLI flags -> config wins.
        let p_cfg = resolve_upsampler_policy(
            UpsamplerPolicy::default(),
            QuantizerCliOverride::default(),
            &cfg,
        )
        .unwrap();
        assert_eq!(p_cfg.dac_bits, 16);
        assert_eq!(p_cfg.shaper_override, Some(NoiseShaperProfile::NsSharp5));

        // Explicit --dac-bits 20 --shaper auto overrides both TOML fields.
        let p_cli = resolve_upsampler_policy(
            UpsamplerPolicy::default(),
            QuantizerCliOverride {
                dac_bits: Some(20),
                shaper: Some(None),
                ..QuantizerCliOverride::default()
            },
            &cfg,
        )
        .unwrap();
        assert_eq!(p_cli.dac_bits, 20);
        assert_eq!(p_cli.shaper_override, None);
    }

    #[test]
    fn output_aligned_source_chunk_keeps_every_rate_near_one_upols_partition() {
        // 8fS upsampled rates align cleanly to ~65,536 output frames (exact 1 UPOLS FFT partition).
        assert_eq!(source_block_frames_for_rates(384_000, 384_000), 65_536);
        assert_eq!(source_block_frames_for_rates(192_000, 384_000), 32_768);
        assert_eq!(source_block_frames_for_rates(96_000, 384_000), 16_384);
        assert_eq!(source_block_frames_for_rates(44_100, 352_800), 8_192);
        assert_eq!(source_block_frames_for_rates(22_050, 352_800), 4_096);
        // 48x (8 kHz -> 384 kHz): ~1,366 source -> ~65,568 output (~171 ms, NOT 8.19 s!).
        let chunk_8k = source_block_frames_for_rates(8_000, 384_000);
        assert_eq!(chunk_8k, 1_366);
        assert!((chunk_8k * 48) <= 66_000);
        // Non-8fS --filter null pass-through stays responsive (~0.25 s).
        assert_eq!(source_block_frames_for_rates(44_100, 44_100), 11_025);
    }
}

/// Build the effective runtime options JSON exposed by `/api/v1/status` and `run.json` (E12).
#[allow(clippy::too_many_arguments)]
fn build_effective_options_json(
    dac_name: &str,
    output_transport: audiophile_player_core::config::OutputTransport,
    music_dir: &Path,
    optimization: OptimizationLevel,
    effective_max_rate: Option<u32>,
    dac_caps: &audiophile_player_core::format::DacOutputCapabilities,
    effective_policy: &UpsamplerPolicy,
    ultimate_enabled: bool,
    filters_mode_label: &str,
    upnp_enabled: bool,
    capture_enabled: bool,
) -> JsonValue {
    JsonValue::obj(vec![
        ("dac", JsonValue::from(dac_name)),
        ("output", JsonValue::from(output_transport.as_str())),
        (
            "music_dir",
            JsonValue::from(music_dir.to_string_lossy().into_owned()),
        ),
        (
            "opt",
            JsonValue::from(format!("{optimization:?}").to_ascii_lowercase()),
        ),
        (
            "max_rate",
            effective_max_rate
                .map(JsonValue::from)
                .unwrap_or_else(|| JsonValue::from("auto")),
        ),
        (
            "dac_rate_44k",
            dac_caps
                .target_for_352800
                .map(|t| JsonValue::from(t.sample_rate_hz))
                .unwrap_or(JsonValue::Null),
        ),
        (
            "dac_rate_48k",
            dac_caps
                .target_for_384000
                .map(|t| JsonValue::from(t.sample_rate_hz))
                .unwrap_or(JsonValue::Null),
        ),
        (
            "dac_wire_format",
            JsonValue::from(
                dac_caps
                    .target_for_384000
                    .or(dac_caps.target_for_352800)
                    .map(|t| t.wire_format.label())
                    .unwrap_or("Int32"),
            ),
        ),
        (
            "filter",
            JsonValue::from(
                effective_policy
                    .filter_override
                    .map(|f| f.to_string())
                    .unwrap_or_else(|| "auto".to_string()),
            ),
        ),
        (
            "shaper",
            JsonValue::from(
                effective_policy
                    .shaper_override
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| "auto".to_string()),
            ),
        ),
        (
            "dac_bits",
            JsonValue::from(u32::from(effective_policy.dac_bits)),
        ),
        ("max_taps", JsonValue::from(effective_policy.max_taps)),
        ("ultimate", JsonValue::from(ultimate_enabled)),
        ("filters_mode", JsonValue::from(filters_mode_label)),
        ("upnp_enabled", JsonValue::from(upnp_enabled)),
        ("capture_enabled", JsonValue::from(capture_enabled)),
    ])
}

/// Run default zero-config random FLAC playback via bounded-memory block streaming,
/// tidy `AudioPipeline`, native Windows Kernel Streaming (`WDM-KS`), localhost HTTP UI,
/// and built-in UPnP AV MediaRenderer (for foobar2000 / BubbleUPnP).
#[allow(clippy::too_many_arguments)]
pub fn run_random_music_player(
    config_path: Option<PathBuf>,
    music_dir_override: Option<PathBuf>,
    device_filter: Option<String>,
    output_transport_override: Option<audiophile_player_core::config::OutputTransport>,
    max_rate_override: Option<u32>,
    optimization: OptimizationLevel,
    optimization_explicit: bool,
    http_port: Option<u16>,
    upsampler_policy: UpsamplerPolicy,
    quantizer_override: QuantizerCliOverride,
    rew_override: Option<ConvolutionConfig>,
    upnp_override: UpnpCliOverride,
    capture_disabled: bool,
    trace_wavert: bool,
    ultimate_override: UltimateCliOverride,
    startup_argv: Vec<String>,
    controller: &'static ShutdownController,
) -> Result<(), CliError> {
    run_random_music_player_inner(
        config_path,
        music_dir_override,
        device_filter,
        output_transport_override,
        max_rate_override,
        optimization,
        optimization_explicit,
        http_port,
        upsampler_policy,
        quantizer_override,
        rew_override,
        upnp_override,
        capture_disabled,
        trace_wavert,
        ultimate_override,
        startup_argv,
        controller,
        None,
        crate::update::UpdateLaunchArgs::default(),
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_random_music_player_with_update(
    config_path: Option<PathBuf>,
    music_dir_override: Option<PathBuf>,
    device_filter: Option<String>,
    output_transport_override: Option<audiophile_player_core::config::OutputTransport>,
    max_rate_override: Option<u32>,
    optimization: OptimizationLevel,
    optimization_explicit: bool,
    http_port: Option<u16>,
    upsampler_policy: UpsamplerPolicy,
    quantizer_override: QuantizerCliOverride,
    rew_override: Option<ConvolutionConfig>,
    upnp_override: UpnpCliOverride,
    capture_disabled: bool,
    trace_wavert: bool,
    ultimate_override: UltimateCliOverride,
    startup_argv: Vec<String>,
    controller: &'static ShutdownController,
    update_launch: crate::update::UpdateLaunchArgs,
) -> Result<(), CliError> {
    run_random_music_player_inner(
        config_path,
        music_dir_override,
        device_filter,
        output_transport_override,
        max_rate_override,
        optimization,
        optimization_explicit,
        http_port,
        upsampler_policy,
        quantizer_override,
        rew_override,
        upnp_override,
        capture_disabled,
        trace_wavert,
        ultimate_override,
        startup_argv,
        controller,
        None,
        update_launch,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_random_music_player_for_tray(
    config_path: Option<PathBuf>,
    music_dir_override: Option<PathBuf>,
    device_filter: Option<String>,
    output_transport_override: Option<audiophile_player_core::config::OutputTransport>,
    max_rate_override: Option<u32>,
    optimization: OptimizationLevel,
    optimization_explicit: bool,
    http_port: Option<u16>,
    upsampler_policy: UpsamplerPolicy,
    quantizer_override: QuantizerCliOverride,
    rew_override: Option<ConvolutionConfig>,
    upnp_override: UpnpCliOverride,
    capture_disabled: bool,
    trace_wavert: bool,
    ultimate_override: UltimateCliOverride,
    startup_argv: Vec<String>,
    controller: &'static ShutdownController,
    tray_ready: std::sync::mpsc::SyncSender<crate::tray::TrayInit>,
    update_launch: crate::update::UpdateLaunchArgs,
) -> Result<(), CliError> {
    run_random_music_player_inner(
        config_path,
        music_dir_override,
        device_filter,
        output_transport_override,
        max_rate_override,
        optimization,
        optimization_explicit,
        http_port,
        upsampler_policy,
        quantizer_override,
        rew_override,
        upnp_override,
        capture_disabled,
        trace_wavert,
        ultimate_override,
        startup_argv,
        controller,
        Some(tray_ready),
        update_launch,
    )
}

struct UpnpStateHandle(std::sync::RwLock<Option<Arc<UpnpRendererState>>>);

impl UpnpStateHandle {
    fn new(initial: Option<Arc<UpnpRendererState>>) -> Arc<Self> {
        Arc::new(Self(std::sync::RwLock::new(initial)))
    }

    fn get(&self) -> Option<Arc<UpnpRendererState>> {
        self.0.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn set(&self, next: Option<Arc<UpnpRendererState>>) {
        *self.0.write().unwrap_or_else(|e| e.into_inner()) = next;
    }
}

struct StartupCliOverrides {
    config_path: Option<PathBuf>,
    music_dir_override: Option<PathBuf>,
    device_filter: Option<String>,
    output_transport_override: Option<audiophile_player_core::config::OutputTransport>,
    max_rate_override: Option<u32>,
    optimization: OptimizationLevel,
    optimization_explicit: bool,
    http_port: Option<u16>,
    upsampler_policy: UpsamplerPolicy,
    quantizer_override: QuantizerCliOverride,
    rew_override: Option<ConvolutionConfig>,
    upnp_override: UpnpCliOverride,
    capture_disabled: bool,
    trace_wavert: bool,
    ultimate_override: UltimateCliOverride,
}

impl StartupCliOverrides {
    fn locked_fields(&self) -> crate::control_backend::CliLockedFields {
        crate::control_backend::CliLockedFields {
            music_dir: self.music_dir_override.is_some(),
            device: self.device_filter.is_some(),
            output: self.output_transport_override.is_some(),
            ultimate: self.ultimate_override.enabled.is_some(),
            max_rate: self.max_rate_override.is_some(),
            filter: self.quantizer_override.filter.is_some(),
            shaper: self.quantizer_override.shaper.is_some(),
            dac_bits: self.quantizer_override.dac_bits.is_some(),
            opt: self.optimization_explicit,
            upnp_enabled: self.upnp_override.disabled,
            upnp_name: self.upnp_override.friendly_name.is_some(),
            capture_enabled: self.capture_disabled,
        }
    }

    fn cli_effective_snapshot(&self) -> crate::control_backend::CliEffectiveSnapshot {
        let opt_label = if self.optimization_explicit {
            Some(
                match self.optimization {
                    OptimizationLevel::Normal => "normal",
                    OptimizationLevel::High => "high",
                    OptimizationLevel::Extreme => "extreme",
                }
                .to_string(),
            )
        } else {
            None
        };
        crate::control_backend::CliEffectiveSnapshot {
            music_dir: self
                .music_dir_override
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned()),
            device: self.device_filter.clone(),
            output: self
                .output_transport_override
                .map(|o| o.as_str().to_string()),
            ultimate: self.ultimate_override.enabled,
            max_rate: self.max_rate_override,
            filter: self.quantizer_override.filter.map(|f| {
                f.map(|x| x.to_string())
                    .unwrap_or_else(|| "auto".to_string())
            }),
            shaper: self.quantizer_override.shaper.map(|s| {
                s.map(|x| x.to_string())
                    .unwrap_or_else(|| "auto".to_string())
            }),
            dac_bits: self.quantizer_override.dac_bits,
            opt: opt_label,
            upnp_enabled: self.upnp_override.disabled.then_some(false),
            upnp_name: self.upnp_override.friendly_name.clone(),
            capture_enabled: self.capture_disabled.then_some(false),
        }
    }
}

type UpnpConfigKey = (bool, String, Option<u16>, Option<std::net::Ipv4Addr>);

fn resolve_upnp_config(
    cfg: &PlayerConfig,
    upnp_override: &UpnpCliOverride,
) -> Result<(bool, bool, UpnpRendererConfig, UpnpConfigKey), CliError> {
    let upnp_explicit = upnp_override.port.is_some()
        || upnp_override.bind_ip.is_some()
        || cfg.upnp.port.is_some()
        || cfg.upnp.bind_ip.is_some();
    let upnp_enabled = cfg.upnp.enabled && !upnp_override.disabled;
    let cfg_bind_ip = cfg
        .upnp
        .bind_ip
        .as_deref()
        .map(|s| {
            s.parse::<std::net::Ipv4Addr>()
                .map_err(|_| CliError::config(format!("invalid [upnp] bind_ip '{s}'")))
        })
        .transpose()?;
    let friendly_name = upnp_override
        .friendly_name
        .clone()
        .unwrap_or_else(|| cfg.upnp.friendly_name.clone());
    let port = upnp_override.port.or(cfg.upnp.port);
    let bind_ip = upnp_override.bind_ip.or(cfg_bind_ip);
    let key = (upnp_enabled, friendly_name.clone(), port, bind_ip);
    Ok((
        upnp_enabled,
        upnp_explicit,
        UpnpRendererConfig {
            friendly_name,
            port,
            bind_ip,
            enable_ssdp: true,
        },
        key,
    ))
}

const AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED_U32: u32 = 0x8889_000E;
const DAC_RETRY_BACKOFF_SECS: &[u64] = &[2, 5, 10, 15];
const MUSIC_FOLDER_RETRY_SECS: u64 = 30;
const DAC_LOST_AUTO_RESUME_WINDOW: Duration = Duration::from_secs(300);

fn is_device_lost_error(err: &OutputError) -> bool {
    match err {
        OutputError::DeviceNotFound(_) => true,
        OutputError::Win32 { code, .. } => {
            matches!(*code, 1167 | 433 | 0x8889_0004 | 0x8889_0026)
        }
        _ => false,
    }
}

fn format_device_busy_detail(os_error: u32, detail: &str, for_wait_panel: bool) -> String {
    if os_error == AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED_U32
        || detail.contains("AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED")
    {
        if for_wait_panel {
            "Exclusive Mode is disabled for this device. Enable 'Allow applications to take exclusive control of this device' in Windows Sound settings.".to_string()
        } else {
            "Exclusive Mode is disabled for this device. Enable 'Allow applications to take exclusive control of this device' in Windows Sound settings, then press Resume.".to_string()
        }
    } else if for_wait_panel {
        "in use by another app (exclusive). Close other audio apps (such as foobar2000 or Tidal), then wait or click Check now.".to_string()
    } else {
        "Another app (e.g. foobar2000, Tidal) is using your DAC (exclusive). Close it, then press Resume.".to_string()
    }
}

struct WaitControlState {
    wake_seq: u64,
    in_wait_state: bool,
    check_gen: u64,
    last_check_found: bool,
}

struct SupervisorHub {
    shared: Arc<SharedControl>,
    upnp_server: Mutex<Option<UpnpRendererServer>>,
    upnp_state_handle: Arc<UpnpStateHandle>,
    upnp_override: UpnpCliOverride,
    restart_now: AtomicBool,
    restart_after_track: AtomicBool,
    ever_reached_running: AtomicBool,
    last_upnp_key: Mutex<Option<UpnpConfigKey>>,
    active_dac: std::sync::RwLock<
        Option<(
            String,
            audiophile_player_core::format::DacOutputCapabilities,
        )>,
    >,
    wait_lock: Mutex<WaitControlState>,
    wait_cv: Condvar,
    retry_done_cv: Condvar,
}

impl SupervisorHub {
    fn new(
        shared: Arc<SharedControl>,
        upnp_state_handle: Arc<UpnpStateHandle>,
        upnp_override: UpnpCliOverride,
    ) -> Arc<Self> {
        Arc::new(Self {
            shared,
            upnp_server: Mutex::new(None),
            upnp_state_handle,
            upnp_override,
            restart_now: AtomicBool::new(false),
            restart_after_track: AtomicBool::new(false),
            ever_reached_running: AtomicBool::new(false),
            last_upnp_key: Mutex::new(None),
            active_dac: std::sync::RwLock::new(None),
            wait_lock: Mutex::new(WaitControlState {
                wake_seq: 0,
                in_wait_state: false,
                check_gen: 0,
                last_check_found: false,
            }),
            wait_cv: Condvar::new(),
            retry_done_cv: Condvar::new(),
        })
    }

    fn set_active_dac(
        &self,
        name: String,
        caps: audiophile_player_core::format::DacOutputCapabilities,
    ) {
        *self.active_dac.write().unwrap_or_else(|e| e.into_inner()) = Some((name, caps));
    }

    fn clear_active_dac(&self) {
        *self.active_dac.write().unwrap_or_else(|e| e.into_inner()) = None;
    }

    fn mark_reached_running(&self) {
        self.ever_reached_running.store(true, Ordering::SeqCst);
    }

    fn has_reached_running(&self) -> bool {
        self.ever_reached_running.load(Ordering::SeqCst)
    }

    fn notify_wake(&self) {
        let mut st = self.wait_lock.lock().unwrap_or_else(|e| e.into_inner());
        st.wake_seq = st.wake_seq.wrapping_add(1);
        self.wait_cv.notify_all();
    }

    fn current_wake_seq(&self) -> u64 {
        self.wait_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .wake_seq
    }

    fn enter_wait_state(&self) {
        let mut st = self.wait_lock.lock().unwrap_or_else(|e| e.into_inner());
        st.in_wait_state = true;
    }

    fn finish_wait_attempt(&self, found: bool) {
        let mut st = self.wait_lock.lock().unwrap_or_else(|e| e.into_inner());
        st.last_check_found = found;
        st.check_gen = st.check_gen.wrapping_add(1);
        self.retry_done_cv.notify_all();
    }

    fn leave_wait_state(&self) {
        let mut st = self.wait_lock.lock().unwrap_or_else(|e| e.into_inner());
        st.in_wait_state = false;
        st.last_check_found = true;
        st.check_gen = st.check_gen.wrapping_add(1);
        self.retry_done_cv.notify_all();
    }

    fn wait_until_wake_or_timeout(
        &self,
        last_wake_seq: u64,
        timeout: Duration,
        controller: &ShutdownController,
    ) -> (u64, bool) {
        let deadline = Instant::now() + timeout;
        let mut st = self.wait_lock.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if controller.current_signal().is_some() || self.is_restart_now() {
                return (st.wake_seq, true);
            }
            if st.wake_seq != last_wake_seq {
                return (st.wake_seq, true);
            }
            let now = Instant::now();
            if now >= deadline {
                return (st.wake_seq, false);
            }
            let step = (deadline - now).min(Duration::from_millis(200));
            let (next_st, _) = self
                .wait_cv
                .wait_timeout(st, step)
                .unwrap_or_else(|e| e.into_inner());
            st = next_st;
        }
    }

    fn is_restart_now(&self) -> bool {
        self.restart_now.load(Ordering::SeqCst)
    }

    fn take_restart_now(&self) -> bool {
        self.restart_now.swap(false, Ordering::SeqCst)
    }

    fn take_restart_after_track(&self) -> bool {
        self.restart_after_track.swap(false, Ordering::SeqCst)
    }

    fn clear_restart_flags(&self) {
        self.restart_now.store(false, Ordering::SeqCst);
        self.restart_after_track.store(false, Ordering::SeqCst);
        self.shared.set_restart_pending(false);
    }

    fn start_or_reconcile_upnp(
        &self,
        cfg: &PlayerConfig,
        force_restart: bool,
    ) -> Result<(), CliError> {
        let (upnp_enabled, upnp_explicit, effective_upnp_cfg, key) =
            resolve_upnp_config(cfg, &self.upnp_override)?;
        let mut key_guard = self.last_upnp_key.lock().unwrap_or_else(|e| e.into_inner());
        if !force_restart && key_guard.as_ref() == Some(&key) {
            return Ok(());
        }
        let mut srv_guard = self.upnp_server.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(mut old) = srv_guard.take() {
            old.shutdown();
        }
        self.upnp_state_handle.set(None);
        let new_srv = if upnp_enabled {
            match UpnpRendererServer::start(Arc::clone(&self.shared), effective_upnp_cfg) {
                Ok(srv) => Some(srv),
                Err(err) if upnp_explicit => return Err(err.into()),
                Err(err) => {
                    eprintln!(
                        "  [upnp warning] could not start UPnP renderer ({err}); continuing without UPnP"
                    );
                    self.shared
                        .record_action(format!("UPnP renderer disabled after bind error: {err}"));
                    None
                }
            }
        } else {
            None
        };
        if let Some(ref srv) = new_srv {
            self.upnp_state_handle.set(Some(Arc::clone(srv.state())));
        }
        *srv_guard = new_srv;
        *key_guard = Some(key);
        Ok(())
    }

    fn log_upnp_status(&self) {
        let guard = self.upnp_server.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref upnp) = *guard {
            println!(
                "UPnP renderer: '{}' ({}, {})",
                upnp.friendly_name(),
                upnp.location_url(),
                upnp.udn()
            );
        } else {
            println!("UPnP renderer: disabled");
        }
    }

    fn shutdown_upnp(&self) {
        let mut srv_guard = self.upnp_server.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(mut old) = srv_guard.take() {
            old.shutdown();
        }
        self.upnp_state_handle.set(None);
    }
}

impl crate::control_backend::EngineSupervisorHooks for SupervisorHub {
    fn request_engine_restart(&self, when: RestartWhen) -> RestartWhen {
        let playing = self.shared.snapshot().is_playing;
        if when == RestartWhen::Now || !playing {
            self.restart_now.store(true, Ordering::SeqCst);
            self.restart_after_track.store(false, Ordering::SeqCst);
            self.shared.set_restart_pending(false);
            self.shared
                .set_engine_status(EngineStatusInfo::restarting());
            self.shared.notify_engine_waiter(true);
            self.notify_wake();
            RestartWhen::Now
        } else {
            self.restart_after_track.store(true, Ordering::SeqCst);
            self.shared.set_restart_pending(true);
            self.shared.notify_engine_waiter(false);
            RestartWhen::AfterTrack
        }
    }

    fn restart_network_services(&self, cfg: &PlayerConfig) -> Result<(), String> {
        if !self.has_reached_running() {
            return Ok(());
        }
        let was_upnp_playing = self.shared.snapshot().mode == PlayModeLabel::UpnpRenderer;
        self.start_or_reconcile_upnp(cfg, true)
            .map_err(|e| e.message)?;
        if was_upnp_playing {
            self.shared.submit_command(ControlCommand::PauseUpnp);
        }
        Ok(())
    }

    fn retry_now(&self) -> bool {
        let mut st = self.wait_lock.lock().unwrap_or_else(|e| e.into_inner());
        if !st.in_wait_state {
            return true;
        }
        let before = st.check_gen;
        st.wake_seq = st.wake_seq.wrapping_add(1);
        self.wait_cv.notify_all();
        let (next_st, _) = self
            .retry_done_cv
            .wait_timeout_while(st, Duration::from_secs(3), |s| {
                s.in_wait_state && s.check_gen == before
            })
            .unwrap_or_else(|e| e.into_inner());
        !next_st.in_wait_state || next_st.last_check_found
    }

    fn active_dac_info(
        &self,
    ) -> (
        Option<String>,
        Option<audiophile_player_core::format::DacOutputCapabilities>,
    ) {
        match self
            .active_dac
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            Some((name, caps)) => (Some(name), Some(caps)),
            None => (None, None),
        }
    }
}

struct HostStartupConfig {
    http_port: Option<u16>,
    initial_music_dir: PathBuf,
    initial_backend_label: &'static str,
    initial_wanted_dac: Option<String>,
    upnp_enabled: bool,
    update_check_enabled: bool,
}

enum PrepareError {
    MusicFolderMissing {
        path: PathBuf,
    },
    DacNotFound {
        wanted_dac: Option<String>,
        #[allow(dead_code)]
        detail: String,
    },
    DacBusy {
        wanted_dac: Option<String>,
        detail: String,
    },
    Other(CliError),
}

struct PreparedGeneration<S> {
    loaded_cfg: audiophile_player_core::config::LoadedPlayerConfig,
    effective_max_rate: Option<u32>,
    optimization: OptimizationLevel,
    music_dir: PathBuf,
    ultimate_ctx: Option<UltimateRuntimeContext>,
    sink: S,
    dac_name: String,
    stop_handle: Arc<AtomicBool>,
    backend_label: &'static str,
    deferred_probe_needed: bool,
    shared_dac_caps: Arc<std::sync::RwLock<audiophile_player_core::format::DacOutputCapabilities>>,
    pipeline: AudioPipeline,
    resolved_filters_mode: Option<audiophile_player_core::user_filters::FilterMode>,
    capture_enabled: bool,
    effective_options_json: JsonValue,
}

fn validate_host_startup_config(
    overrides: &StartupCliOverrides,
) -> Result<HostStartupConfig, CliError> {
    let loaded_cfg = PlayerConfig::discover_and_load(overrides.config_path.as_deref())
        .map_err(CliError::config)?;
    let effective_conv = overrides
        .rew_override
        .clone()
        .unwrap_or_else(|| loaded_cfg.config.convolution.clone());
    effective_conv.validate_paths().map_err(CliError::config)?;

    let mut merged_policy = overrides.upsampler_policy;
    merged_policy.filter_override = match overrides.quantizer_override.filter {
        Some(explicit) => explicit,
        None => match loaded_cfg.config.player.filter.as_deref() {
            Some(cfg_f) if !cfg_f.eq_ignore_ascii_case("auto") => {
                Some(FilterArchetype::from_str(cfg_f).map_err(CliError::config)?)
            }
            _ => None,
        },
    };
    if let Some(cli_taps) = overrides.quantizer_override.max_taps {
        merged_policy.max_taps = cli_taps;
    } else if let Some(cfg_taps) = loaded_cfg.config.player.max_taps {
        merged_policy.max_taps = cfg_taps;
    }
    let _ = resolve_upsampler_policy(
        merged_policy,
        overrides.quantizer_override,
        &loaded_cfg.config.quantizer,
    )
    .map_err(CliError::config)?;

    let effective_output = match overrides.output_transport_override {
        Some(t) => t,
        None => match loaded_cfg.config.player.output.as_deref() {
            Some(raw) => audiophile_player_core::config::OutputTransport::parse(raw)
                .map_err(CliError::config)?,
            None => audiophile_player_core::config::OutputTransport::default(),
        },
    };
    if !overrides.optimization_explicit
        && let Some(ref cfg_opt) = loaded_cfg.config.player.opt
    {
        let _ = crate::cli_args::parse_optimization_level(cfg_opt).map_err(CliError::config)?;
    }

    let initial_music_dir = overrides
        .music_dir_override
        .clone()
        .or_else(|| loaded_cfg.config.player.music_dir.clone())
        .or_else(default_user_music_dir)
        .unwrap_or_default();
    let initial_wanted_dac = overrides
        .device_filter
        .clone()
        .or_else(|| loaded_cfg.config.player.device.clone());
    let http_port = overrides.http_port.or(loaded_cfg.config.player.port);
    let upnp_enabled = loaded_cfg.config.upnp.enabled && !overrides.upnp_override.disabled;
    let update_check_enabled = loaded_cfg.config.updates.check;

    Ok(HostStartupConfig {
        http_port,
        initial_music_dir,
        initial_backend_label: effective_output.display_label(),
        initial_wanted_dac,
        upnp_enabled,
        update_check_enabled,
    })
}

fn prepare_engine_generation(
    overrides: &StartupCliOverrides,
    preferred_dac_override: Option<&str>,
) -> Result<PreparedGeneration<HardwareAudioSink>, PrepareError> {
    let loaded_cfg = PlayerConfig::discover_and_load(overrides.config_path.as_deref())
        .map_err(|e| PrepareError::Other(CliError::config(e)))?;
    let effective_conv = overrides
        .rew_override
        .clone()
        .unwrap_or_else(|| loaded_cfg.config.convolution.clone());
    effective_conv
        .validate_paths()
        .map_err(|e| PrepareError::Other(CliError::config(e)))?;

    // Merge `[player]` saved defaults with explicit CLI flags (CLI always wins, including explicit
    // `--filter auto` and `--max-taps <default>`; Review #9 E3).
    let mut merged_policy = overrides.upsampler_policy;
    merged_policy.filter_override = match overrides.quantizer_override.filter {
        Some(explicit) => explicit,
        None => match loaded_cfg.config.player.filter.as_deref() {
            Some(cfg_f) if !cfg_f.eq_ignore_ascii_case("auto") => Some(
                FilterArchetype::from_str(cfg_f)
                    .map_err(|e| PrepareError::Other(CliError::config(e)))?,
            ),
            _ => None,
        },
    };
    if let Some(cli_taps) = overrides.quantizer_override.max_taps {
        merged_policy.max_taps = cli_taps;
    } else if let Some(cfg_taps) = loaded_cfg.config.player.max_taps {
        merged_policy.max_taps = cfg_taps;
    }
    let effective_policy = resolve_upsampler_policy(
        merged_policy,
        overrides.quantizer_override,
        &loaded_cfg.config.quantizer,
    )
    .map_err(|e| PrepareError::Other(CliError::config(e)))?;

    let device_filter = preferred_dac_override
        .map(str::to_string)
        .or_else(|| overrides.device_filter.clone())
        .or_else(|| loaded_cfg.config.player.device.clone());
    let effective_output = match overrides.output_transport_override {
        Some(t) => t,
        None => match loaded_cfg.config.player.output.as_deref() {
            Some(raw) => audiophile_player_core::config::OutputTransport::parse(raw)
                .map_err(|e| PrepareError::Other(CliError::config(e)))?,
            None => audiophile_player_core::config::OutputTransport::default(),
        },
    };
    let effective_max_rate = overrides
        .max_rate_override
        .or(loaded_cfg.config.player.max_rate);
    let (optimization, optimization_explicit) = if !overrides.optimization_explicit {
        if let Some(ref cfg_opt) = loaded_cfg.config.player.opt {
            (
                crate::cli_args::parse_optimization_level(cfg_opt)
                    .map_err(|e| PrepareError::Other(CliError::config(e)))?,
                true,
            )
        } else {
            (overrides.optimization, false)
        }
    } else {
        (overrides.optimization, true)
    };

    let effective_ultimate = UltimateConfig {
        enabled: overrides
            .ultimate_override
            .enabled
            .unwrap_or(loaded_cfg.config.ultimate.enabled),
        genre_rules: overrides
            .ultimate_override
            .genre_rules
            .unwrap_or(loaded_cfg.config.ultimate.genre_rules),
        learn_on_play: overrides
            .ultimate_override
            .learn_on_play
            .unwrap_or(loaded_cfg.config.ultimate.learn_on_play),
    };
    let music_dir = match overrides
        .music_dir_override
        .clone()
        .or_else(|| loaded_cfg.config.player.music_dir.clone())
    {
        Some(dir) => dir,
        None => default_user_music_dir().ok_or_else(|| {
            PrepareError::Other(CliError::config(
                "could not resolve default ~/Music directory",
            ))
        })?,
    };
    if !music_dir.is_dir() {
        return Err(PrepareError::MusicFolderMissing { path: music_dir });
    }

    let optimization = if effective_ultimate.enabled && !optimization_explicit {
        OptimizationLevel::Extreme
    } else {
        optimization
    };
    let ultimate_ctx = if effective_ultimate.enabled {
        let mut db_env = audiophile_player_core::filter_db::DbEnv::resolve(
            &loaded_cfg.config,
            overrides.ultimate_override.filterdb_dir.as_deref(),
            overrides.ultimate_override.choices_file.as_deref(),
            overrides.ultimate_override.trackdb_dir.as_deref(),
            Some(&music_dir),
            audiophile_player_dsp::analysis::DETECTOR_VERSION,
        );
        if db_env.manifest.resolve_folder_path(&music_dir).is_none() {
            db_env.manifest.upsert_root("main", &music_dir);
        }
        db_env
            .validate_writable_paths_outside_roots()
            .map_err(|e| PrepareError::Other(CliError::config(e)))?;
        let filter_mode = overrides
            .ultimate_override
            .filter_mode
            .unwrap_or(loaded_cfg.config.filters.mode);
        Some(UltimateRuntimeContext::new(
            effective_ultimate,
            db_env.filter_db,
            db_env.manifest,
            db_env.choices_path,
            filter_mode,
        ))
    } else {
        None
    };

    let sink = HardwareAudioSink::open_best(
        effective_output,
        device_filter.as_deref(),
        optimization,
        overrides.trace_wavert,
    )
    .map_err(|e| match e {
        OutputError::DeviceNotFound(msg) => PrepareError::DacNotFound {
            wanted_dac: device_filter.clone(),
            detail: msg,
        },
        OutputError::DeviceBusy {
            os_error, detail, ..
        } => PrepareError::DacBusy {
            wanted_dac: device_filter.clone(),
            detail: format_device_busy_detail(os_error, &detail, true),
        },
        other => PrepareError::Other(CliError::device(other.to_string())),
    })?;
    let dac_name = sink.friendly_name().to_string();
    let stop_handle = sink.stop_handle();
    let backend_label = effective_output.display_label();

    let mut deferred_probe_needed = false;
    let dac_caps = match sink.probe_capabilities(effective_max_rate).unwrap() {
        Ok(caps) => {
            if !caps.has_any_supported_rate() {
                return Err(PrepareError::Other(CliError::device(format!(
                    "DAC '{dac_name}' did not accept any standard {backend_label} PCM format (44.1..=384 kHz)"
                ))));
            }
            caps
        }
        Err(OutputError::DeviceNotFound(msg)) => {
            return Err(PrepareError::DacNotFound {
                wanted_dac: device_filter,
                detail: msg,
            });
        }
        Err(OutputError::DeviceBusy { .. }) => {
            deferred_probe_needed = true;
            let fallback = audiophile_player_core::format::DacOutputCapabilities::native_8fs_capped(
                effective_max_rate,
            );
            eprintln!(
                "  [dac] '{dac_name}' is currently busy; deferring rate probe (will re-probe when free)"
            );
            fallback
        }
        Err(err) => return Err(PrepareError::Other(CliError::device(err.to_string()))),
    };
    let shared_dac_caps = Arc::new(std::sync::RwLock::new(dac_caps));

    let pipeline = AudioPipeline::with_convolution_config_full_tail(
        effective_policy,
        effective_conv,
        effective_ultimate.enabled,
    )
    .map_err(|e| PrepareError::Other(CliError::config(e)))?
    .with_shared_dac_capabilities(Arc::clone(&shared_dac_caps));

    let resolved_filters_mode = ultimate_ctx
        .as_ref()
        .map(|u| u.filter_mode.resolve(u.user_filters.path().is_file()));
    let capture_enabled = loaded_cfg.config.capture.enabled && !overrides.capture_disabled;
    let upnp_enabled = loaded_cfg.config.upnp.enabled && !overrides.upnp_override.disabled;
    let effective_options_json = build_effective_options_json(
        &dac_name,
        effective_output,
        &music_dir,
        optimization,
        effective_max_rate,
        &dac_caps,
        &effective_policy,
        effective_ultimate.enabled,
        resolved_filters_mode.map_or("off", |m| m.as_str()),
        upnp_enabled,
        capture_enabled,
    );

    Ok(PreparedGeneration {
        loaded_cfg,
        effective_max_rate,
        optimization,
        music_dir,
        ultimate_ctx,
        sink,
        dac_name,
        stop_handle,
        backend_label,
        deferred_probe_needed,
        shared_dac_caps,
        pipeline,
        resolved_filters_mode,
        capture_enabled,
        effective_options_json,
    })
}

fn spawn_capture_monitor(
    capture_enabled: bool,
    shared: &Arc<SharedControl>,
) -> Option<StreamCaptureMonitor> {
    if !capture_enabled {
        return None;
    }
    let shared_for_cap = Arc::clone(shared);
    let shared_for_blk = Arc::clone(shared);
    Some(StreamCaptureMonitor::start(
        move |ev| {
            shared_for_cap.submit_command(ControlCommand::PlayStreamCapture(
                StreamCaptureRequest {
                    generation: ev.generation,
                    sample_rate_hz: ev.sample_rate_hz,
                    channels: ev.channels,
                    bits_per_sample: ev.bits_per_sample,
                    valid_bits_per_sample: ev.valid_bits_per_sample,
                    caller_name: ev.caller_name,
                    caller_pid: ev.caller_pid,
                },
            ));
        },
        move |delta, proc_name, pid, stage| {
            let msg = format!(
                "Blocked {delta} Windows mixer (shared-mode) attempt(s) from {proc_name} (PID {pid}) at {stage}"
            );
            eprintln!("  [capture zero-mixer] {msg}");
            shared_for_blk.record_action(msg);
        },
    ))
}

struct ResumePlan {
    was_playing: bool,
    last_play: PlayDirective,
    last_started_track: Option<PathBuf>,
    position_s: f64,
    old_music_dir: PathBuf,
    after_track: bool,
}

fn build_resumed_directive(
    resume: Option<ResumePlan>,
    new_music_dir: &Path,
) -> (PlayDirective, bool) {
    let Some(plan) = resume else {
        return (
            PlayDirective::Random {
                root: new_music_dir.to_path_buf(),
            },
            false,
        );
    };
    if !plan.was_playing {
        return (
            PlayDirective::Random {
                root: new_music_dir.to_path_buf(),
            },
            true,
        );
    }
    if new_music_dir != plan.old_music_dir.as_path() {
        return (
            PlayDirective::Random {
                root: new_music_dir.to_path_buf(),
            },
            false,
        );
    }
    let track_valid = plan
        .last_started_track
        .as_deref()
        .is_some_and(|p| validate_playable_flac_path(p, Some(new_music_dir)).is_ok());

    if plan.after_track {
        return match plan.last_play {
            PlayDirective::Sequential {
                root, folder_only, ..
            } => (
                PlayDirective::Sequential {
                    root,
                    seq_gen: 1,
                    start_after: plan.last_started_track,
                    folder_only,
                    skip_count: 0,
                },
                false,
            ),
            PlayDirective::Random { root } => (PlayDirective::Random { root }, false),
            _ => (
                PlayDirective::Random {
                    root: new_music_dir.to_path_buf(),
                },
                true,
            ),
        };
    }

    if matches!(
        plan.last_play,
        PlayDirective::UpnpStream { .. } | PlayDirective::StreamCapture { .. }
    ) {
        return (
            PlayDirective::Random {
                root: new_music_dir.to_path_buf(),
            },
            true,
        );
    }

    if track_valid && let Some(track) = plan.last_started_track {
        let then = match plan.last_play {
            PlayDirective::Random { root } => PlayDirective::Random { root },
            PlayDirective::Sequential {
                root, folder_only, ..
            } => PlayDirective::Sequential {
                root,
                seq_gen: 1,
                start_after: Some(track.clone()),
                folder_only,
                skip_count: 0,
            },
            PlayDirective::SingleFile { file } => PlayDirective::SingleFile { file },
            _ => PlayDirective::Random {
                root: new_music_dir.to_path_buf(),
            },
        };
        let pos_ms = if plan.position_s.is_finite() && plan.position_s > 0.0 {
            (plan.position_s * 1000.0).round() as u64
        } else {
            0
        };
        if pos_ms >= 500 {
            return (
                PlayDirective::SeekThen {
                    track,
                    seek_offset_ms: pos_ms,
                    then: Box::new(then),
                },
                false,
            );
        }
        return (
            PlayDirective::ResumeThen {
                track,
                then: Box::new(then),
            },
            false,
        );
    }

    (
        PlayDirective::Random {
            root: new_music_dir.to_path_buf(),
        },
        false,
    )
}

struct WaitTimings {
    dac_backoff: Vec<Duration>,
    folder_retry: Duration,
    folder_retry_display_s: u64,
    dac_lost_auto_resume: Duration,
    hotplug_settle_delay: Duration,
    use_wasapi_watcher: bool,
    spawn_capture_monitor: bool,
}

impl WaitTimings {
    fn production() -> Self {
        Self {
            dac_backoff: DAC_RETRY_BACKOFF_SECS
                .iter()
                .map(|&s| Duration::from_secs(s))
                .collect(),
            folder_retry: Duration::from_secs(MUSIC_FOLDER_RETRY_SECS),
            folder_retry_display_s: MUSIC_FOLDER_RETRY_SECS,
            dac_lost_auto_resume: DAC_LOST_AUTO_RESUME_WINDOW,
            hotplug_settle_delay: Duration::from_millis(150),
            use_wasapi_watcher: true,
            spawn_capture_monitor: true,
        }
    }
}

enum WaitState {
    None,
    WaitingForDac {
        since_unix_s: u64,
        attempts: u32,
    },
    DacLost {
        wanted_dac: Option<String>,
        since_unix_s: u64,
        lost_at: Instant,
        attempts: u32,
    },
    MusicFolderMissing {
        since_unix_s: u64,
        attempts: u32,
    },
}

#[allow(clippy::too_many_arguments)]
fn run_supervisor_loop<S, FPrepare, FOnRunning>(
    shared: &Arc<SharedControl>,
    supervisor: &Arc<SupervisorHub>,
    upnp_state_handle: &Arc<UpnpStateHandle>,
    controller: &ShutdownController,
    http_url: &str,
    timings: &WaitTimings,
    mut prepare: FPrepare,
    mut on_running: FOnRunning,
) -> Result<(), CliError>
where
    S: BlockStreamAudioSink + Send + 'static,
    FPrepare: FnMut(Option<&str>) -> Result<PreparedGeneration<S>, PrepareError>,
    FOnRunning: FnMut(&PreparedGeneration<S>) -> Result<(), CliError>,
{
    let mut pending_resume: Option<ResumePlan> = None;
    let mut wait_state = WaitState::None;
    let mut hotplug_watcher: Option<
        audiophile_player_output_win::wasapi_exclusive::WasapiDeviceChangeWatcher,
    > = None;
    let mut is_first_attempt = true;

    while controller.current_signal().is_none() {
        let was_restarting = supervisor.take_restart_now();
        if was_restarting {
            if matches!(wait_state, WaitState::DacLost { .. }) {
                wait_state = WaitState::None;
                pending_resume = None;
            }
            if !is_first_attempt {
                shared.set_engine_status(EngineStatusInfo::restarting());
            }
        }
        is_first_attempt = false;

        let preferred_dac_override = match &wait_state {
            WaitState::DacLost { wanted_dac, .. } => wanted_dac.clone(),
            _ => None,
        };
        let wake_seq_before = supervisor.current_wake_seq();

        let cur_gen = match prepare(preferred_dac_override.as_deref()) {
            Ok(g) => {
                hotplug_watcher = None;
                let dac_lost_timed_out = match &wait_state {
                    WaitState::DacLost { lost_at, .. } => {
                        lost_at.elapsed() > timings.dac_lost_auto_resume
                    }
                    _ => false,
                };
                if dac_lost_timed_out && let Some(ref mut plan) = pending_resume {
                    plan.was_playing = false;
                }
                wait_state = WaitState::None;
                supervisor.clear_restart_flags();
                supervisor.leave_wait_state();
                (g, dac_lost_timed_out)
            }
            Err(err) => {
                supervisor.clear_active_dac();
                supervisor.enter_wait_state();
                let (wait_dur, start_watcher) = match err {
                    PrepareError::MusicFolderMissing { path } => {
                        let (since, attempts) = match wait_state {
                            WaitState::MusicFolderMissing {
                                since_unix_s,
                                attempts,
                            } => (since_unix_s, attempts.saturating_add(1)),
                            _ => (now_unix_secs(), 1),
                        };
                        let path_str = path.display().to_string();
                        if attempts == 1 {
                            shared.record_action(format!(
                                "Music folder not found: '{path_str}' — waiting for drive"
                            ));
                        }
                        shared.set_engine_status(EngineStatusInfo::music_folder_missing(
                            path_str,
                            Some(timings.folder_retry_display_s),
                            attempts,
                            Some(since),
                        ));
                        wait_state = WaitState::MusicFolderMissing {
                            since_unix_s: since,
                            attempts,
                        };
                        (timings.folder_retry, false)
                    }
                    PrepareError::DacNotFound { wanted_dac, .. } => {
                        let (dur, next_state, status_info, attempts) =
                            next_dac_wait_state(wait_state, wanted_dac, None, &timings.dac_backoff);
                        if attempts == 1 {
                            shared.record_action("Waiting for DAC to connect");
                        }
                        shared.set_engine_status(status_info);
                        wait_state = next_state;
                        (dur, true)
                    }
                    PrepareError::DacBusy { wanted_dac, detail } => {
                        let (dur, next_state, status_info, attempts) = next_dac_wait_state(
                            wait_state,
                            wanted_dac,
                            Some(detail.clone()),
                            &timings.dac_backoff,
                        );
                        if attempts == 1 {
                            shared.record_action(format!("DAC busy: {detail}"));
                        }
                        shared.set_engine_status(status_info);
                        wait_state = next_state;
                        (dur, true)
                    }
                    PrepareError::Other(cli_err) => {
                        eprintln!("  [engine error] {}", cli_err.message);
                        shared
                            .record_action(format!("Settings reload failed: {}", cli_err.message));
                        shared.set_engine_status(EngineStatusInfo::error(cli_err.message));
                        wait_state = WaitState::None;
                        supervisor.finish_wait_attempt(false);
                        let _ = supervisor.wait_until_wake_or_timeout(
                            wake_seq_before,
                            Duration::from_secs(3600),
                            controller,
                        );
                        continue;
                    }
                };
                if start_watcher && timings.use_wasapi_watcher && hotplug_watcher.is_none() {
                    let sup_cb = Arc::clone(supervisor);
                    hotplug_watcher =
                        audiophile_player_output_win::wasapi_exclusive::WasapiDeviceChangeWatcher::start(
                            Some(Arc::new(move || sup_cb.notify_wake())),
                        );
                }
                supervisor.finish_wait_attempt(false);
                let (wake_after, woken_early) =
                    supervisor.wait_until_wake_or_timeout(wake_seq_before, wait_dur, controller);
                if woken_early
                    && controller.current_signal().is_none()
                    && !supervisor.is_restart_now()
                    && timings.hotplug_settle_delay > Duration::ZERO
                {
                    let _ = supervisor.wait_until_wake_or_timeout(
                        wake_after,
                        timings.hotplug_settle_delay,
                        controller,
                    );
                }
                continue;
            }
        };

        let dac_lost_timed_out = cur_gen.1;
        let mut cur_gen = cur_gen.0;

        shared.set_allowed_root(cur_gen.music_dir.clone());
        shared.set_dac_name(cur_gen.dac_name.clone());
        shared.set_output_backend(cur_gen.backend_label);
        shared.set_effective_options(cur_gen.effective_options_json.clone());
        shared.attach_sink_stop_flag(cur_gen.stop_handle.clone());
        controller.attach_stop_flag(cur_gen.stop_handle.clone());

        let dac_caps = *cur_gen
            .shared_dac_caps
            .read()
            .unwrap_or_else(|e| e.into_inner());
        supervisor.set_active_dac(cur_gen.dac_name.clone(), dac_caps);

        on_running(&cur_gen)?;
        supervisor.mark_reached_running();

        let capture_monitor = if timings.spawn_capture_monitor {
            spawn_capture_monitor(cur_gen.capture_enabled, shared)
        } else {
            None
        };
        let capture_transport = capture_monitor.as_ref().map(|m| m.transport());

        println!(
            "audiophile-player v{} started ({}, streaming blocks, opt={:?}, DAC='{}', music='{}').",
            env!("CARGO_PKG_VERSION"),
            cur_gen.backend_label,
            cur_gen.optimization,
            cur_gen.dac_name,
            cur_gen.music_dir.display()
        );
        if !dac_caps.is_native_8fs()
            || dac_caps
                .target_for_352800
                .is_some_and(|t| t.wire_format != DacWireFormat::Int32)
            || dac_caps
                .target_for_384000
                .is_some_and(|t| t.wire_format != DacWireFormat::Int32)
        {
            let fmt_t = |t: Option<audiophile_player_core::format::DacRateTarget>| match t {
                Some(v) => format!("{} Hz {}", v.sample_rate_hz, v.wire_format.label()),
                None => "unsupported".to_string(),
            };
            println!(
                "DAC output ceiling (main DSP locked at 8fS f64, last-stage f64 downsample): 352.8k -> {}, 384k -> {}",
                fmt_t(dac_caps.target_for_352800),
                fmt_t(dac_caps.target_for_384000),
            );
        }
        match &cur_gen.loaded_cfg.source_path {
            Some(path) => println!("Config file: {}", path.display()),
            None => println!("Config file: none (using built-in defaults; convolution disabled)"),
        }
        println!("Web control: {http_url}");
        supervisor.log_upnp_status();
        match capture_monitor.as_ref() {
            Some(mon) if mon.is_driver_connected() => {
                println!(
                    "Exclusive capture: READY (\\\\.\\ApExclusiveAudio -> 'Line (Audiophile Player)' in Tidal Exclusive Mode; Windows mixer blocked)"
                );
            }
            Some(_) => {
                println!(
                    "Exclusive capture: waiting for opt-in ACX driver (\\\\.\\ApExclusiveAudio)"
                );
            }
            None => {
                println!("Exclusive capture: disabled");
            }
        }
        if let Some(ref ult) = cur_gen.ultimate_ctx {
            let eff_mode = cur_gen.resolved_filters_mode.map_or("off", |m| m.as_str());
            println!(
                "Ultimate mode: ENABLED ({}s look-ahead, full-tail REW, VirtualLock RAM, genre_rules={}, learn_on_play={}, filters={}, filterdb='{}')",
                ULTIMATE_MAX_BUFFERED_SECONDS,
                ult.config.genre_rules,
                ult.config.learn_on_play,
                eff_mode,
                ult.filter_db.root_dir().display()
            );
        }
        println!("Press Ctrl+C or Ctrl+Break to stop gracefully.");
        let _ = io::stdout().flush();

        let stream_buf = if cur_gen.ultimate_ctx.is_some() {
            BoundedBlockStreamBuffer::with_limits_and_pinning(
                ULTIMATE_MAX_BUFFERED_FRAMES,
                Duration::from_secs(ULTIMATE_MAX_BUFFERED_SECONDS),
                true,
            )
        } else {
            BoundedBlockStreamBuffer::new(DEFAULT_MAX_BUFFERED_FRAMES)
        };
        let initial_epoch = stream_buf.current_epoch();
        let taken_resume = pending_resume.take();
        let preserved_paused_track = if dac_lost_timed_out {
            taken_resume
                .as_ref()
                .and_then(|p| p.last_started_track.clone())
        } else {
            None
        };
        let preserved_paused_play = if dac_lost_timed_out {
            taken_resume.as_ref().map(|p| p.last_play.clone())
        } else {
            None
        };
        let preserved_paused_pos = if dac_lost_timed_out {
            taken_resume.as_ref().map(|p| p.position_s)
        } else {
            None
        };
        let (initial_dir, start_paused) = build_resumed_directive(taken_resume, &cur_gen.music_dir);
        let prod_ctrl = ProducerControl::new(
            initial_epoch,
            if start_paused {
                ProducerDirective::Paused
            } else {
                ProducerDirective::Active(initial_dir.clone())
            },
        );

        let buf_bg = Arc::clone(&stream_buf);
        let ctrl_bg = Arc::clone(&prod_ctrl);
        let shared_bg = Arc::clone(shared);
        let upnp_handle_bg = Arc::clone(upnp_state_handle);
        let capture_bg = capture_transport.clone();
        let pipeline_bg = cur_gen.pipeline;
        let ult_bg = cur_gen.ultimate_ctx;
        let producer_thread = thread::Builder::new()
            .name("ap-dsp-stream".to_string())
            .spawn(move || {
                producer_loop_with_sources_and_handle(
                    pipeline_bg,
                    ctrl_bg,
                    buf_bg,
                    shared_bg,
                    None,
                    Some(upnp_handle_bg),
                    capture_bg,
                    ult_bg,
                )
            })
            .map_err(|e| CliError::general(format!("failed spawning DSP streaming thread: {e}")))?;

        let mut state = EngineState::with_sources(
            initial_epoch,
            initial_dir,
            &stream_buf,
            &prod_ctrl,
            shared,
            None,
            capture_transport,
        )
        .with_upnp_handle(Arc::clone(upnp_state_handle));
        if start_paused {
            state.is_paused = true;
            if dac_lost_timed_out {
                state.resume_track = preserved_paused_track.clone();
                state.resume_position_s = preserved_paused_pos;
                if let Some(lp) = preserved_paused_play {
                    state.last_play = lp;
                }
                let paused_track_str = preserved_paused_track
                    .as_ref()
                    .map(|p| p.display().to_string());
                shared.set_paused_with_resume(
                    "DAC reconnected — paused because it was disconnected for more than 5 minutes",
                    paused_track_str,
                    preserved_paused_track,
                    None,
                    preserved_paused_pos,
                );
            } else {
                shared.set_paused("Paused — settings applied (DAC released)");
            }
        }
        if cur_gen.deferred_probe_needed {
            state = state.with_deferred_dac_probe(
                Arc::clone(&cur_gen.shared_dac_caps),
                cur_gen.effective_max_rate,
            );
        }

        shared.set_engine_status(EngineStatusInfo::running());

        let mut restart_after_track = false;
        let mut restart_requested = false;
        let mut dac_lost = false;
        while controller.current_signal().is_none() {
            match step_consumer_once(
                &mut state,
                &stream_buf,
                shared,
                controller,
                Some(supervisor.as_ref()),
                &cur_gen.stop_handle,
                &mut cur_gen.sink,
                || producer_thread.is_finished(),
            ) {
                ConsumerStepResult::Continue => {}
                ConsumerStepResult::RestartNow => {
                    restart_requested = true;
                    break;
                }
                ConsumerStepResult::RestartAfterTrack => {
                    restart_requested = true;
                    restart_after_track = true;
                    break;
                }
                ConsumerStepResult::DacLost { detail: _ } => {
                    dac_lost = true;
                    break;
                }
                ConsumerStepResult::Exit => break,
            }
        }

        if dac_lost && controller.current_signal().is_none() {
            let snap = shared.snapshot();
            let since_unix_s = now_unix_secs();
            let retry_s = timings
                .dac_backoff
                .first()
                .map_or(2, |d| d.as_secs().max(1));
            pending_resume = Some(ResumePlan {
                was_playing: true,
                last_play: state.last_play.clone().unwrap_then(),
                last_started_track: state.last_started_track.clone(),
                position_s: snap.position_s.unwrap_or(0.0),
                old_music_dir: cur_gen.music_dir.clone(),
                after_track: false,
            });
            shared.set_paused("Your DAC was disconnected — waiting for it to return");
            shared.set_engine_status(EngineStatusInfo::dac_lost(
                Some(cur_gen.dac_name.clone()),
                Some(retry_s),
                0,
                None,
                Some(since_unix_s),
            ));
            wait_state = WaitState::DacLost {
                wanted_dac: Some(cur_gen.dac_name.clone()),
                since_unix_s,
                lost_at: Instant::now(),
                attempts: 0,
            };
        } else if restart_requested && controller.current_signal().is_none() {
            let snap = shared.snapshot();
            pending_resume = Some(ResumePlan {
                was_playing: !state.is_paused && (snap.is_playing || restart_after_track),
                last_play: state.last_play.clone().unwrap_then(),
                last_started_track: state.last_started_track.clone(),
                position_s: snap.position_s.unwrap_or(0.0),
                old_music_dir: cur_gen.music_dir.clone(),
                after_track: restart_after_track,
            });
        }

        let active_epoch = state.active_epoch;
        drop(state);
        if let Some(mon) = capture_monitor {
            mon.stop();
        }
        stream_buf.close();
        prod_ctrl.set(active_epoch.wrapping_add(1), ProducerDirective::Shutdown);
        drop(cur_gen.sink);
        let _ = join_producer_bounded(
            producer_thread,
            controller,
            Duration::from_millis(2500),
            Duration::from_millis(1200),
        );

        if !(restart_requested || dac_lost) || controller.current_signal().is_some() {
            break;
        }
    }

    drop(hotplug_watcher);
    Ok(())
}

fn next_dac_wait_state(
    prev: WaitState,
    wanted_dac: Option<String>,
    detail: Option<String>,
    backoff: &[Duration],
) -> (Duration, WaitState, EngineStatusInfo, u32) {
    let pick_delay = |attempt_idx: u32| -> Duration {
        let idx = (attempt_idx.saturating_sub(1) as usize).min(backoff.len().saturating_sub(1));
        backoff.get(idx).copied().unwrap_or(Duration::from_secs(2))
    };
    match prev {
        WaitState::DacLost {
            wanted_dac: prev_wanted,
            since_unix_s,
            lost_at,
            attempts,
        } => {
            let next_attempts = attempts.saturating_add(1);
            let dur = pick_delay(next_attempts);
            let retry_s = dur.as_secs().max(1);
            let target = prev_wanted.or(wanted_dac);
            let info = EngineStatusInfo::dac_lost(
                target.clone(),
                Some(retry_s),
                next_attempts,
                detail,
                Some(since_unix_s),
            );
            (
                dur,
                WaitState::DacLost {
                    wanted_dac: target,
                    since_unix_s,
                    lost_at,
                    attempts: next_attempts,
                },
                info,
                next_attempts,
            )
        }
        WaitState::WaitingForDac {
            since_unix_s,
            attempts,
        } => {
            let next_attempts = attempts.saturating_add(1);
            let dur = pick_delay(next_attempts);
            let retry_s = dur.as_secs().max(1);
            let info = EngineStatusInfo::waiting_for_dac(
                wanted_dac,
                Some(retry_s),
                next_attempts,
                detail,
                Some(since_unix_s),
            );
            (
                dur,
                WaitState::WaitingForDac {
                    since_unix_s,
                    attempts: next_attempts,
                },
                info,
                next_attempts,
            )
        }
        _ => {
            let since_unix_s = now_unix_secs();
            let dur = pick_delay(1);
            let retry_s = dur.as_secs().max(1);
            let info = EngineStatusInfo::waiting_for_dac(
                wanted_dac,
                Some(retry_s),
                1,
                detail,
                Some(since_unix_s),
            );
            (
                dur,
                WaitState::WaitingForDac {
                    since_unix_s,
                    attempts: 1,
                },
                info,
                1,
            )
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_random_music_player_inner(
    config_path: Option<PathBuf>,
    music_dir_override: Option<PathBuf>,
    device_filter: Option<String>,
    output_transport_override: Option<audiophile_player_core::config::OutputTransport>,
    max_rate_override: Option<u32>,
    optimization: OptimizationLevel,
    optimization_explicit: bool,
    http_port: Option<u16>,
    upsampler_policy: UpsamplerPolicy,
    quantizer_override: QuantizerCliOverride,
    rew_override: Option<ConvolutionConfig>,
    upnp_override: UpnpCliOverride,
    capture_disabled: bool,
    trace_wavert: bool,
    ultimate_override: UltimateCliOverride,
    startup_argv: Vec<String>,
    controller: &'static ShutdownController,
    mut tray_ready: Option<std::sync::mpsc::SyncSender<crate::tray::TrayInit>>,
    update_launch: crate::update::UpdateLaunchArgs,
) -> Result<(), CliError> {
    // Enforce single running engine instance (`Local\AudiophilePlayer.Engine`, exit code 5).
    // In tray mode, a second launch opens the running Web UI and exits 0 instead.
    let _instance_guard = match SingleInstanceGuard::acquire() {
        Ok(guard) => guard,
        Err(err) if tray_ready.is_some() && err.code == crate::exit_codes::EXIT_INSTANCE_STATE => {
            return crate::lifecycle::run_open_cli(false);
        }
        Err(err) => return Err(err),
    };

    // Clean up any leftover `.old` executable from a prior portable update.
    crate::update::apply::cleanup_stale_old_exe();

    let handoff = update_launch
        .session_handoff
        .as_deref()
        .and_then(|p| crate::update::apply::SessionHandoff::read_and_delete(p, now_unix_secs()));

    let overrides = StartupCliOverrides {
        config_path,
        music_dir_override,
        device_filter,
        output_transport_override,
        max_rate_override,
        optimization,
        optimization_explicit,
        http_port,
        upsampler_policy,
        quantizer_override,
        rew_override,
        upnp_override: upnp_override.clone(),
        capture_disabled,
        trace_wavert,
        ultimate_override,
    };

    // Host-first startup: validate static config/flags, then bring up HTTP ControlServer,
    // RunStateGuard, and tray BEFORE opening any DAC or requiring music_dir to exist.
    let host_cfg = validate_host_startup_config(&overrides)?;
    let api_token = generate_api_token_hex()?;

    let shared = SharedControl::new(
        host_cfg.initial_music_dir.clone(),
        host_cfg.initial_wanted_dac.clone().unwrap_or_default(),
    );
    shared.set_output_backend(host_cfg.initial_backend_label);
    shared.set_api_token(api_token.clone());
    shared.set_engine_status(EngineStatusInfo::starting());
    if let Some(ref prev_ver) = update_launch.after_update {
        shared.set_updated_from(Some(prev_ver.clone()));
    }

    let upnp_state_handle = UpnpStateHandle::new(None);
    let supervisor = SupervisorHub::new(
        Arc::clone(&shared),
        Arc::clone(&upnp_state_handle),
        upnp_override,
    );
    let sup_for_shutdown = Arc::clone(&supervisor);
    shared.attach_shutdown_callback(Arc::new(move || {
        controller.trigger(ShutdownSignal::ApiShutdown);
        sup_for_shutdown.notify_wake();
    }));
    controller.attach_shared_control(shared.clone());
    crate::signals::spawn_named_shutdown_event_watcher(controller);

    let control_backend = Arc::new(crate::control_backend::EngineControlBackend::new(
        overrides.config_path.clone(),
        overrides.locked_fields(),
        overrides.cli_effective_snapshot(),
        Arc::clone(&supervisor) as Arc<dyn crate::control_backend::EngineSupervisorHooks>,
    ));
    shared
        .attach_backend(Arc::clone(&control_backend)
            as Arc<dyn audiophile_player_control::state::ControlBackend>);

    let (mut http_server, handoff_fell_back) = if let Some(ref hf) = handoff
        && host_cfg.http_port.is_none()
    {
        match ControlServer::start(shared.clone(), Some(hf.port)) {
            Ok(srv) => {
                shared.seed_session_hashes(hf.cookie_hashes.clone());
                (srv, false)
            }
            Err(_) => (ControlServer::start(shared.clone(), None)?, true),
        }
    } else {
        let srv = ControlServer::start(shared.clone(), host_cfg.http_port)?;
        if let Some(ref hf) = handoff
            && srv.addr().port() == hf.port
        {
            shared.seed_session_hashes(hf.cookie_hashes.clone());
        }
        (srv, false)
    };
    let http_url = http_server.url();
    if handoff_fell_back && let Ok(nonce) = shared.issue_login_nonce() {
        let _ = crate::lifecycle::open_url_in_browser(&format!("{http_url}/login?nonce={nonce}"));
    }

    let update_mgr = crate::update::UpdateManager::new(
        Arc::clone(&shared),
        host_cfg.update_check_enabled,
        http_server.addr().port(),
        tray_ready.is_some(),
        update_launch.update_failed,
    );
    let sup_for_upd = Arc::clone(&supervisor);
    update_mgr.set_portable_exit_hook(Arc::new(move || {
        controller.trigger(ShutdownSignal::ApiShutdown);
        sup_for_upd.notify_wake();
    }));
    control_backend.set_update_manager(Arc::clone(&update_mgr));
    update_mgr.spawn_background_checker();

    // Do not persist a live login nonce in run.json; `audiophile-player open` mints a fresh
    // short-lived single-use nonce via Bearer POST /api/v1/login-nonce (WEBUI_REVIEW P2-1).
    let run_state = RunStateFile {
        pid: std::process::id(),
        url: http_url.clone(),
        ui_url: None,
        token: api_token,
        argv: startup_argv,
        effective_options: JsonValue::Object(Vec::new()),
        started_unix_s: now_unix_secs(),
        version: env!("CARGO_PKG_VERSION").to_string(),
    };
    let mut run_state_guard = RunStateGuard::write(run_state_file_path(), &run_state);

    if let Some(tx) = tray_ready.take() {
        let sup_drive = Arc::clone(&supervisor);
        let _ = tx.send(crate::tray::TrayInit {
            shared: Arc::clone(&shared),
            url: http_url.clone(),
            on_drive_arrival: Some(Arc::new(move || sup_drive.notify_wake())),
        });
    }

    if host_cfg.upnp_enabled {
        let shared_net = Arc::clone(&shared);
        let _ = thread::Builder::new()
            .name("ap-net-profile".to_string())
            .spawn(move || {
                if let Some(msg) = crate::diag::detect_public_network_warning()
                    && controller.current_signal().is_none()
                {
                    shared_net.record_action(format!("Network warning: {msg}"));
                    shared_net.set_network_warning(Some(msg));
                }
            });
    }

    let sup_for_upnp = Arc::clone(&supervisor);
    let shared_for_upnp = Arc::clone(&shared);
    let mut first_upnp_start = true;
    let loop_res = run_supervisor_loop(
        &shared,
        &supervisor,
        &upnp_state_handle,
        controller,
        &http_url,
        &WaitTimings::production(),
        |preferred_dac| prepare_engine_generation(&overrides, preferred_dac),
        |cur_gen| {
            // Review #5 Finding #21: explicit UPnP port/bind failures abort cleanly on initial
            // start (and RunStateGuard removes run.json); default zero-config bind failure logs
            // a warning and continues.
            if first_upnp_start {
                sup_for_upnp.start_or_reconcile_upnp(&cur_gen.loaded_cfg.config, true)?;
                first_upnp_start = false;
            } else if let Err(err) =
                sup_for_upnp.start_or_reconcile_upnp(&cur_gen.loaded_cfg.config, false)
            {
                eprintln!("  [upnp warning] {}", err.message);
                shared_for_upnp.record_action(format!("UPnP restart error: {}", err.message));
            }
            Ok(())
        },
    );

    update_mgr.shutdown();
    run_state_guard.remove_now();
    supervisor.shutdown_upnp();
    http_server.shutdown();

    loop_res?;

    if let Some(sig) = controller.current_signal() {
        print_shutdown_banner(sig);
    } else {
        println!("audiophile-player stopped cleanly.");
        let _ = io::stdout().flush();
    }

    Ok(())
}

/// Narrow streaming-sink abstraction shared by `WdmKsSink`, `FileWireSink` (`feature = "verify"`),
/// and mock-sink consumer tests (Review #4 Finding #15).
pub trait BlockStreamAudioSink {
    fn play_block_stream<F>(
        &mut self,
        sample_rate_hz: u32,
        wire_format: DacWireFormat,
        next_block: F,
    ) -> Result<PlaybackStats, OutputError>
    where
        F: FnMut() -> audiophile_player_output_win::wdm_ks::StreamBlock;

    fn play_block_stream_with_recycler<F, R>(
        &mut self,
        sample_rate_hz: u32,
        wire_format: DacWireFormat,
        next_block: F,
        _recycle_block: R,
    ) -> Result<PlaybackStats, OutputError>
    where
        F: FnMut() -> audiophile_player_output_win::wdm_ks::StreamBlock,
        R: FnMut(audiophile_player_core::buffer::InterleavedInt32Buffer) + 'static,
    {
        self.play_block_stream(sample_rate_hz, wire_format, next_block)
    }

    /// Optional live hardware capability re-probe (used by Review #9 E2 when the DAC was busy at
    /// startup). Returns `None` for mock sinks that do not implement live probing.
    fn probe_capabilities(
        &self,
        _max_rate_hz: Option<u32>,
    ) -> Option<Result<audiophile_player_core::format::DacOutputCapabilities, OutputError>> {
        None
    }
}

impl BlockStreamAudioSink for WdmKsSink {
    fn play_block_stream<F>(
        &mut self,
        sample_rate_hz: u32,
        wire_format: DacWireFormat,
        next_block: F,
    ) -> Result<PlaybackStats, OutputError>
    where
        F: FnMut() -> audiophile_player_output_win::wdm_ks::StreamBlock,
    {
        WdmKsSink::play_block_stream(self, sample_rate_hz, wire_format, next_block)
    }

    fn play_block_stream_with_recycler<F, R>(
        &mut self,
        sample_rate_hz: u32,
        wire_format: DacWireFormat,
        next_block: F,
        recycle_block: R,
    ) -> Result<PlaybackStats, OutputError>
    where
        F: FnMut() -> audiophile_player_output_win::wdm_ks::StreamBlock,
        R: FnMut(audiophile_player_core::buffer::InterleavedInt32Buffer) + 'static,
    {
        WdmKsSink::play_block_stream_with_recycler(
            self,
            sample_rate_hz,
            wire_format,
            next_block,
            recycle_block,
        )
    }

    fn probe_capabilities(
        &self,
        max_rate_hz: Option<u32>,
    ) -> Option<Result<audiophile_player_core::format::DacOutputCapabilities, OutputError>> {
        Some(
            audiophile_player_output_win::wdm_ks::probe_ks_device_capabilities(
                self.device(),
                max_rate_hz,
            ),
        )
    }
}

impl BlockStreamAudioSink for WasapiExclusiveSink {
    fn play_block_stream<F>(
        &mut self,
        sample_rate_hz: u32,
        wire_format: DacWireFormat,
        next_block: F,
    ) -> Result<PlaybackStats, OutputError>
    where
        F: FnMut() -> audiophile_player_output_win::wdm_ks::StreamBlock,
    {
        WasapiExclusiveSink::play_block_stream(self, sample_rate_hz, wire_format, next_block)
    }

    fn play_block_stream_with_recycler<F, R>(
        &mut self,
        sample_rate_hz: u32,
        wire_format: DacWireFormat,
        next_block: F,
        recycle_block: R,
    ) -> Result<PlaybackStats, OutputError>
    where
        F: FnMut() -> audiophile_player_output_win::wdm_ks::StreamBlock,
        R: FnMut(audiophile_player_core::buffer::InterleavedInt32Buffer) + 'static,
    {
        WasapiExclusiveSink::play_block_stream_with_recycler(
            self,
            sample_rate_hz,
            wire_format,
            next_block,
            recycle_block,
        )
    }

    fn probe_capabilities(
        &self,
        max_rate_hz: Option<u32>,
    ) -> Option<Result<audiophile_player_core::format::DacOutputCapabilities, OutputError>> {
        Some(probe_wasapi_device_capabilities(self.device(), max_rate_hz))
    }
}

/// Unified zero-mixer Windows hardware audio sink (`WDM-KS WaveRT` or `WASAPI Exclusive`).
enum HardwareAudioSink {
    WdmKs(WdmKsSink),
    Wasapi(WasapiExclusiveSink),
}

impl HardwareAudioSink {
    fn open_best(
        transport: audiophile_player_core::config::OutputTransport,
        device_filter: Option<&str>,
        optimization: OptimizationLevel,
        trace_wavert: bool,
    ) -> Result<Self, OutputError> {
        match transport {
            audiophile_player_core::config::OutputTransport::WdmKs => {
                WdmKsSink::open_best(device_filter, optimization).map(|s| {
                    Self::WdmKs(if trace_wavert {
                        s.with_trace_wavert(true)
                    } else {
                        s
                    })
                })
            }
            audiophile_player_core::config::OutputTransport::WasapiExclusive => {
                WasapiExclusiveSink::open_best(device_filter, optimization).map(Self::Wasapi)
            }
            audiophile_player_core::config::OutputTransport::WasapiPush => {
                WasapiExclusiveSink::open_best(device_filter, optimization)
                    .map(|s| Self::Wasapi(s.with_delivery_mode(WasapiDeliveryMode::Push)))
            }
        }
    }

    fn friendly_name(&self) -> &str {
        match self {
            Self::WdmKs(s) => &s.device().friendly_name,
            Self::Wasapi(s) => &s.device().friendly_name,
        }
    }

    fn stop_handle(&self) -> Arc<AtomicBool> {
        match self {
            Self::WdmKs(s) => s.stop_handle(),
            Self::Wasapi(s) => s.stop_handle(),
        }
    }
}

impl BlockStreamAudioSink for HardwareAudioSink {
    fn play_block_stream<F>(
        &mut self,
        sample_rate_hz: u32,
        wire_format: DacWireFormat,
        next_block: F,
    ) -> Result<PlaybackStats, OutputError>
    where
        F: FnMut() -> audiophile_player_output_win::wdm_ks::StreamBlock,
    {
        match self {
            Self::WdmKs(s) => s.play_block_stream(sample_rate_hz, wire_format, next_block),
            Self::Wasapi(s) => s.play_block_stream(sample_rate_hz, wire_format, next_block),
        }
    }

    fn play_block_stream_with_recycler<F, R>(
        &mut self,
        sample_rate_hz: u32,
        wire_format: DacWireFormat,
        next_block: F,
        recycle_block: R,
    ) -> Result<PlaybackStats, OutputError>
    where
        F: FnMut() -> audiophile_player_output_win::wdm_ks::StreamBlock,
        R: FnMut(audiophile_player_core::buffer::InterleavedInt32Buffer) + 'static,
    {
        match self {
            Self::WdmKs(s) => s.play_block_stream_with_recycler(
                sample_rate_hz,
                wire_format,
                next_block,
                recycle_block,
            ),
            Self::Wasapi(s) => s.play_block_stream_with_recycler(
                sample_rate_hz,
                wire_format,
                next_block,
                recycle_block,
            ),
        }
    }

    fn probe_capabilities(
        &self,
        max_rate_hz: Option<u32>,
    ) -> Option<Result<audiophile_player_core::format::DacOutputCapabilities, OutputError>> {
        match self {
            Self::WdmKs(s) => s.probe_capabilities(max_rate_hz),
            Self::Wasapi(s) => s.probe_capabilities(max_rate_hz),
        }
    }
}

/// Hardware-free end-to-end engine runner driving the REAL producer (`producer_loop_with_sources`),
/// prefetch buffer (`BoundedBlockStreamBuffer`), and consumer (`step_consumer_once`) over a folder
/// in sequential order into any [`BlockStreamAudioSink`] (e.g. [`crate::file_wire_sink::FileWireSink`]).
///
/// Exposed strictly under `test` or `feature = "verify"` for L11 integration verification.
#[cfg(any(test, feature = "verify"))]
#[allow(clippy::too_many_arguments)]
pub fn run_sequential_folder_with_sink<S: BlockStreamAudioSink>(
    music_dir: PathBuf,
    pipeline: AudioPipeline,
    ultimate_ctx: Option<UltimateRuntimeContext>,
    shared: Arc<SharedControl>,
    controller: &ShutdownController,
    stop_handle: Arc<AtomicBool>,
    sink: &mut S,
    mut on_step: impl FnMut(&SharedControl, bool) -> bool,
) -> Result<(), String> {
    let stream_buf = if ultimate_ctx.is_some() {
        BoundedBlockStreamBuffer::with_limits_and_pinning(
            ULTIMATE_MAX_BUFFERED_FRAMES,
            Duration::from_secs(ULTIMATE_MAX_BUFFERED_SECONDS),
            false,
        )
    } else {
        BoundedBlockStreamBuffer::new(DEFAULT_MAX_BUFFERED_FRAMES)
    };
    let initial_epoch = stream_buf.current_epoch();
    let initial_dir = PlayDirective::Sequential {
        root: music_dir,
        seq_gen: 1,
        start_after: None,
        folder_only: false,
        skip_count: 0,
    };
    let prod_ctrl = ProducerControl::new(
        initial_epoch,
        ProducerDirective::Active(initial_dir.clone()),
    );

    let buf_bg = Arc::clone(&stream_buf);
    let ctrl_bg = Arc::clone(&prod_ctrl);
    let shared_bg = Arc::clone(&shared);
    let producer_thread = thread::Builder::new()
        .name("ap-verify-dsp-producer".to_string())
        .spawn(move || {
            producer_loop_with_sources(
                pipeline,
                ctrl_bg,
                buf_bg,
                shared_bg,
                None,
                None,
                ultimate_ctx,
            )
        })
        .map_err(|e| format!("failed spawning verify producer thread: {e}"))?;

    let mut state = EngineState::with_sources(
        initial_epoch,
        initial_dir,
        &stream_buf,
        &prod_ctrl,
        &shared,
        None,
        None,
    );

    while controller.current_signal().is_none() {
        let res = step_consumer_once(
            &mut state,
            &stream_buf,
            &shared,
            controller,
            None,
            &stop_handle,
            sink,
            || producer_thread.is_finished(),
        );
        if matches!(res, ConsumerStepResult::Exit) {
            break;
        }
        if on_step(&shared, state.paused_at_end_of_queue) {
            break;
        }
    }

    prod_ctrl.set(state.active_epoch, ProducerDirective::Shutdown);
    stream_buf.close();
    let _ = producer_thread.join();
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ConsumerStepResult {
    Continue,
    RestartNow,
    RestartAfterTrack,
    DacLost { detail: String },
    Exit,
}

fn handle_producer_died(state: &mut EngineState<'_>) {
    let msg = "DSP producer thread stopped unexpectedly — paused & DAC released";
    eprintln!("  [error] {msg}");
    state.pause_with_message(msg);
}

/// Log `[playing]`/`[pipeline]`/`[ultimate]` and update `SharedControl` + UPnP renderer state for
/// a newly-audible track (shared by initial `TrackStart` and seamlessly-crossed EN2 boundaries).
#[allow(clippy::too_many_arguments)]
fn publish_track_start_ui(
    shared: &SharedControl,
    upnp_state: Option<&UpnpRendererState>,
    path: &Path,
    upnp_uri: Option<&str>,
    upnp_next_gen: Option<u64>,
    upnp_transport_gen: Option<u64>,
    mode_label: PlayModeLabel,
    report: &audiophile_player_dsp::pipeline::PipelineReport,
    total_duration_s: Option<f64>,
    stream_position_offset_s: f64,
    track_meta: Option<&audiophile_player_core::metadata::TrackMetadata>,
    upcoming_tracks: &[PathBuf],
) {
    let backend_label = shared.output_backend();
    let fmt_str = report.format_summary_with_backend(total_duration_s, &backend_label);
    let track_str = path.display().to_string();
    let decision_str = report.ultimate_report.as_ref().map(|u| u.summary());
    let peak_source = report
        .ultimate_report
        .as_ref()
        .and_then(|u| u.peak_source.clone());
    let known_peak_dbfs = report
        .ultimate_report
        .as_ref()
        .and_then(|u| u.cached_m_dbfs)
        .or(report.headroom.peak_dbfs)
        .or_else(|| report.ultimate_report.as_ref().and_then(|u| u.m30_dbfs));
    let known_peak = report
        .ultimate_report
        .as_ref()
        .and_then(|u| {
            if let Some(m) = u.cached_m_dbfs {
                Some(format!("{m:+.2} dBFS (exact-M)"))
            } else if let (Some(src), Some(p)) =
                (u.peak_source.as_deref(), report.headroom.peak_dbfs)
            {
                let unit = match report.headroom.peak_kind {
                    Some(audiophile_player_core::headroom::PeakKind::TruePeak) => "dBTP",
                    _ => "dBFS",
                };
                Some(format!("{p:+.2} {unit} ({src})"))
            } else {
                u.m30_dbfs.map(|m| format!("{m:+.2} dBFS (30 s window)"))
            }
        })
        .or_else(|| {
            report
                .headroom
                .peak_dbfs
                .map(|p| match report.headroom.peak_kind {
                    Some(audiophile_player_core::headroom::PeakKind::TruePeak) => {
                        format!("{p:+.2} dBTP (tag)")
                    }
                    Some(audiophile_player_core::headroom::PeakKind::SamplePeak) => {
                        format!("{p:+.2} dBFS (tag)")
                    }
                    None => format!("{p:+.2} dBFS"),
                })
        });
    println!("  [playing]  {track_str} ({fmt_str})");
    println!("  [pipeline] {}", report.log_line());
    if let Some(ref ult_rep) = report.ultimate_report {
        for w in &ult_rep.warnings {
            println!("  [ultimate] {w}");
            shared.record_action(format!("Ultimate: {w}"));
        }
    }
    let _ = io::stdout().flush();
    shared.record_action(report.log_line());
    let mut position_offset_s =
        if stream_position_offset_s.is_finite() && stream_position_offset_s > 0.0 {
            stream_position_offset_s
        } else {
            0.0
        };
    if mode_label == PlayModeLabel::UpnpRenderer
        && let Some(upnp) = upnp_state
    {
        if let Some(uri) = upnp_uri {
            upnp.engine_mark_playing_with_session(
                uri,
                total_duration_s,
                upnp_next_gen,
                upnp_transport_gen,
            );
        } else {
            upnp.engine_mark_playing_current_for_session(total_duration_s, upnp_transport_gen);
        }
        if upnp_next_gen.is_none()
            && upnp_transport_gen.is_none_or(|exp| upnp.current_transport_gen() == exp)
        {
            let upnp_snap = upnp.snapshot();
            if upnp_uri.is_none_or(|u| upnp_snap.current.as_ref().is_some_and(|c| c.uri == u)) {
                position_offset_s = upnp_snap.elapsed_s;
            }
        }
    }
    let current_meta = track_meta
        .map(|m| CurrentTrackMeta {
            title: m.title.clone(),
            artist: m.artist.clone(),
            album: m.album.clone(),
            track_no: m.track_no,
            year: m.original_year,
        })
        .filter(|m| !m.is_empty());
    let format_info = CurrentFormatInfo {
        src_bits: report.source_spec.bits_per_sample,
        src_rate: report.source_spec.sample_rate_hz,
        internal_rate: report.internal_rate_hz,
        out_rate: report.output_rate_hz,
        out_bits: report.output_bits,
        output: backend_label,
        exclusive: true,
        filter: Some(report.dsp_plan.filter.to_string()),
        wire: Some(report.wire_format.label().to_string()),
    };
    let dsp_info = DspChainInfo {
        ratio: report.dsp_plan.ratio.to_string(),
        filter: report.dsp_plan.filter.to_string(),
        filter_reason: report.dsp_plan.reason.clone(),
        filter_overridden: report.dsp_plan.filter_overridden,
        effective_nyquist_hz: report.dsp_plan.effective_nyquist_hz,
        hf_noise_filter: report.dsp_plan.hf_noise_filter,
        filter_metrics: report.filter_metrics.as_ref().map(|m| DspFilterMetrics {
            phase: m.phase.to_string(),
            num_taps: m.num_taps,
            taps_per_phase: m.taps_per_phase,
            length_ms: m.length_seconds * 1_000.0,
            group_delay_ms: m.group_delay_seconds * 1_000.0,
            passband_edge_hz: m.passband_edge_001db_hz,
            level_at_20khz_db: m.level_at_20khz_db,
            stopband_edge_hz: m.stopband_edge_hz,
            stopband_db: m.stopband_attenuation_db,
            l1_norm: m.l1_norm,
            l1_norm_db: m.l1_norm_db,
        }),
        deemphasis: report.dsp_plan.deemphasis,
        deemphasis_name: report.deemphasis_name.to_string(),
        convolver: report.convolver_description.clone(),
        convolver_active: report.convolver_content_hash.is_some(),
        delay: report.delayer_name.to_string(),
        downsampler: report.downsampler_name.to_string(),
        requested_shaper: report.dsp_plan.shaper.to_string(),
        effective_shaper: report.effective_shaper.to_string(),
        shaper_overridden: report.dsp_plan.shaper_overridden,
        output_bits: report.output_bits,
        wire_format: report.wire_format.label().to_string(),
        headroom_mode: report.headroom.mode.to_string(),
        headroom_gain_db: report.headroom.mode.gain_db(),
        conv_scale_db: report.headroom.convolution_scale_db,
        total_gain_db: report.headroom.total_gain_db(),
        headroom_reason: report.headroom.reason.clone(),
        ultimate: report.ultimate_report.as_ref().map(|u| DspUltimateInfo {
            mode: u.mode.clone(),
            winning_rule: u.winning_rule.clone(),
            override_label: u.override_label.clone(),
            suggested_filter: u.suggested_filter.clone(),
            suggested_rule: u.suggested_rule.clone(),
            fired_rules: u.fired_rules.clone(),
            cache_hit: u.cache_hit,
            m30_dbfs: u.m30_dbfs,
            cached_m_dbfs: u.cached_m_dbfs,
            fixed_gain_db: u.fixed_gain_db,
            quantizer_margin_db: u.quantizer_margin_db,
            peak_source: u.peak_source.clone(),
            peak_scan_ms: u.peak_scan_ms,
            a_tp_db: u.a_tp_db,
            a_up_db: u.a_up_db,
            throughput_x_rt: u.throughput_x_rt,
            warnings: u.warnings.clone(),
        }),
    };
    let is_local = matches!(
        mode_label,
        PlayModeLabel::Random | PlayModeLabel::Sequential | PlayModeLabel::SingleFile
    );
    let local_path = is_local.then(|| path.to_path_buf());
    shared.set_playing_rich_with_dsp(
        mode_label,
        track_str,
        local_path,
        current_meta.clone(),
        fmt_str,
        Some(format_info),
        Some(dsp_info),
        decision_str,
        known_peak,
        known_peak_dbfs,
        peak_source,
        position_offset_s,
        total_duration_s,
    );
    let order = match mode_label {
        PlayModeLabel::Random => "random",
        PlayModeLabel::Sequential => "sequential",
        PlayModeLabel::SingleFile => "single",
        _ => "stream",
    };
    shared.set_queue(QueueSnapshot {
        order: order.to_string(),
        folder: shared.snapshot().active_folder,
        current_index: if upcoming_tracks.is_empty() { -1 } else { 0 },
        paths: upcoming_tracks.to_vec(),
        current_meta,
    });
}

/// Execute one iteration of the playback consumer loop (command handling, TrackStart prebuffer
/// with re-queue protection, `stop_flag` arming, streaming playback, and seamless resume on
/// rejected commands).
#[allow(clippy::too_many_arguments)]
fn step_consumer_once<S: BlockStreamAudioSink>(
    state: &mut EngineState<'_>,
    stream_buf: &Arc<BoundedBlockStreamBuffer>,
    shared: &SharedControl,
    controller: &ShutdownController,
    supervisor: Option<&SupervisorHub>,
    stop_handle: &AtomicBool,
    sink: &mut S,
    producer_finished: impl Fn() -> bool,
) -> ConsumerStepResult {
    if controller.current_signal().is_some() {
        return ConsumerStepResult::Exit;
    }
    if supervisor.is_some_and(SupervisorHub::take_restart_now) {
        return ConsumerStepResult::RestartNow;
    }

    if let Some(cmd) = shared.take_pending_command() {
        let _ = state.dispatch(cmd);
        return ConsumerStepResult::Continue;
    }

    if state.is_paused {
        // DAC WDM-KS pin is completely closed & released — Audirvana can play freely!
        return match shared.wait_for_command_or_interrupt(|| {
            supervisor.is_some_and(SupervisorHub::is_restart_now)
                || controller.current_signal().is_some()
        }) {
            Some(cmd) => {
                let _ = state.dispatch(cmd);
                ConsumerStepResult::Continue
            }
            None => {
                if supervisor.is_some_and(SupervisorHub::take_restart_now) {
                    ConsumerStepResult::RestartNow
                } else {
                    ConsumerStepResult::Exit
                }
            }
        };
    }

    let Some(event) =
        stream_buf.pop_for_epoch_timeout(state.active_epoch, Duration::from_millis(50))
    else {
        if producer_finished() && controller.current_signal().is_none() {
            handle_producer_died(state);
        }
        return ConsumerStepResult::Continue;
    };

    if controller.current_signal().is_some() {
        return ConsumerStepResult::Exit;
    }
    if supervisor.is_some_and(SupervisorHub::take_restart_now) {
        return ConsumerStepResult::RestartNow;
    }
    // If a command arrived right as `pop_for_epoch_timeout` returned, put the popped event
    // back at the front before dispatching so a late `Next` does not double-skip a TrackStart.
    if let Some(cmd) = shared.take_pending_command() {
        let _ = stream_buf.push_front_for_epoch(state.active_epoch, event);
        let _ = state.dispatch(cmd);
        return ConsumerStepResult::Continue;
    }

    match event {
        StreamEvent::EndOfQueue(msg) => {
            if let PlayDirective::UpnpStream { ref request } = state.last_play {
                let transport_gen = request.transport_gen;
                let cur_upnp = state.current_upnp_state();
                if let Some(next_req) = cur_upnp
                    .as_deref()
                    .and_then(|u| u.engine_take_next_for_gapless_for_gen(transport_gen))
                {
                    state.start_directive(PlayDirective::UpnpStream { request: next_req }, true);
                    return ConsumerStepResult::Continue;
                }
                if let Some(ref upnp) = cur_upnp {
                    upnp.engine_mark_finished_for_gen(transport_gen);
                    state.paused_upnp_gen = Some(upnp.current_transport_gen());
                }
            }
            state.pause_with_message(msg);
            state.resume_track = None;
            state.paused_at_end_of_queue = true;
        }
        StreamEvent::FatalError(msg) => {
            if let PlayDirective::UpnpStream { ref request } = state.last_play {
                let transport_gen = request.transport_gen;
                if let Some(upnp) = state.current_upnp_state() {
                    upnp.engine_mark_error_for_gen(transport_gen, &msg);
                    state.paused_upnp_gen = Some(upnp.current_transport_gen());
                }
            }
            state.pause_with_message(msg);
            state.resume_track = None;
            state.paused_at_end_of_queue = false;
        }
        StreamEvent::ErrorThresholdPause {
            message,
            last_attempted,
        } => {
            state.record_anchor(last_attempted);
            state.pause_with_message(message);
            state.resume_track = None;
            state.paused_at_end_of_queue = false;
        }
        StreamEvent::PcmBlock(_) | StreamEvent::TrackEnd => {
            // Orphaned block/marker from an interrupted track — ignore safely.
        }
        start_ev @ StreamEvent::TrackStart { .. } => {
            let (out_rate, mode_label_pre) = match &start_ev {
                StreamEvent::TrackStart {
                    report, mode_label, ..
                } => (report.output_rate_hz, *mode_label),
                _ => unreachable!(),
            };
            let watermark_frames = match mode_label_pre {
                PlayModeLabel::StreamCapture => {
                    ((out_rate as usize) * STREAM_CAPTURE_PREBUFFER_MS) / 1_000
                }
                PlayModeLabel::UpnpRenderer => {
                    (out_rate as usize) * (UPNP_PREBUFFER_SECONDS as usize)
                }
                _ => (out_rate as usize) * (PREBUFFER_SECONDS as usize),
            };

            // Wait until the prebuffer watermark (`PREBUFFER_SECONDS` = 4 s for local, 1 s for
            // UPnP, 500 ms for live capture; E13) is buffered in RAM (or TrackEnd for short clips)
            // while remaining immediately responsive to Pause / Next / Ctrl+C.
            let mut aborted_prebuffer = false;
            let mut pending_cmd: Option<ControlCommand> = None;
            loop {
                if controller.current_signal().is_some() {
                    aborted_prebuffer = true;
                    break;
                }
                if supervisor.is_some_and(SupervisorHub::is_restart_now) {
                    aborted_prebuffer = true;
                    break;
                }
                if let Some(cmd) = shared.take_pending_command() {
                    pending_cmd = Some(cmd);
                    aborted_prebuffer = true;
                    break;
                }
                match stream_buf.wait_prebuffer_watermark(
                    state.active_epoch,
                    watermark_frames,
                    Duration::from_millis(50),
                ) {
                    Some(true) => break,
                    Some(false) => {
                        if producer_finished() {
                            handle_producer_died(state);
                            aborted_prebuffer = true;
                            break;
                        }
                    }
                    None => {
                        aborted_prebuffer = true;
                        break;
                    }
                }
            }

            // Re-queue the intact `TrackStart` before dispatching (Review #9 E11).
            if let Some(cmd) = pending_cmd {
                let _ = stream_buf.push_front_for_epoch(state.active_epoch, start_ev);
                let _ = state.dispatch(cmd);
                return ConsumerStepResult::Continue;
            }

            if aborted_prebuffer || state.is_paused || controller.current_signal().is_some() {
                if supervisor.is_some_and(SupervisorHub::take_restart_now) {
                    return ConsumerStepResult::RestartNow;
                }
                return ConsumerStepResult::Continue;
            }

            // Arm `stop_flag` here BEFORE the final signal/command check (never inside
            // `wdm_ks.rs`) so any Ctrl+C, Pause, or Next arriving right before open is
            // either caught immediately below or leaves `stop_flag == true` for the sink.
            stop_handle.store(false, Ordering::SeqCst);
            if controller.current_signal().is_some() {
                return ConsumerStepResult::Exit;
            }
            if let Some(cmd) = shared.take_pending_command() {
                let _ = stream_buf.push_front_for_epoch(state.active_epoch, start_ev);
                let _ = state.dispatch(cmd);
                return ConsumerStepResult::Continue;
            }

            let StreamEvent::TrackStart {
                path,
                upnp_uri,
                upnp_next_gen,
                upnp_transport_gen,
                mode_label,
                report,
                total_duration_s,
                position_offset_s,
                had_gapless_carryover: _,
                track_meta,
                upcoming_tracks,
            } = start_ev
            else {
                unreachable!()
            };

            // Review #9 E2: if the startup DAC rate probe was deferred due to `DeviceBusy`,
            // re-probe now (before opening the pin) so `< 8fS` DACs discover their true rate and
            // wire format on the first free open instead of failing every track until restart.
            if let Some((shared_caps, max_rate_hz)) = state.deferred_dac_probe.clone()
                && let Some(Ok(probed)) = sink.probe_capabilities(max_rate_hz)
                && probed.has_any_supported_rate()
            {
                *shared_caps.write().unwrap_or_else(|e| e.into_inner()) = probed;
                state.deferred_dac_probe = None;
                if let Ok(expected) = probed.resolve_for_internal_rate(report.internal_rate_hz)
                    && (expected.sample_rate_hz != out_rate
                        || expected.wire_format != report.wire_format)
                {
                    eprintln!(
                        "  [dac] Deferred probe resolved {} Hz {} — re-rendering current track",
                        expected.sample_rate_hz,
                        expected.wire_format.label()
                    );
                    if mode_label == PlayModeLabel::UpnpRenderer
                        && let (Some(ng), Some(uri)) = (upnp_next_gen, upnp_uri.as_deref())
                        && let Some(req) = state.current_upnp_state().as_deref().and_then(|u| {
                            u.engine_play_request_for_prefetched(uri, ng, upnp_transport_gen)
                        })
                    {
                        state.last_play = PlayDirective::UpnpStream { request: req };
                    }
                    state.rerender_current_track(path);
                    return ConsumerStepResult::Continue;
                }
            }

            // Record the track actually started by the consumer (not producer decode-ahead).
            state.record_anchor(path.clone());
            state.just_skipped_track = false;
            let cur_upnp_start = state.current_upnp_state();
            publish_track_start_ui(
                shared,
                cur_upnp_start.as_deref(),
                &path,
                upnp_uri.as_deref(),
                upnp_next_gen,
                upnp_transport_gen,
                mode_label,
                &report,
                total_duration_s,
                position_offset_s,
                track_meta.as_ref(),
                &upcoming_tracks,
            );
            if mode_label == PlayModeLabel::UpnpRenderer
                && upnp_next_gen.is_some()
                && let Some(ref uri) = upnp_uri
            {
                state.sync_last_play_for_upnp_transition(uri, upnp_transport_gen);
            }

            // Review #4 Finding #20 & Review #5 Finding #19 + Review #10 EN2:
            // Keep the hardware sink open continuously across same-epoch, same-rate, same-wire-format
            // gapless track boundaries. A lightweight scoped observer thread updates UI, console
            // logs, UPnP state, and anchors immediately whenever the RT closure steps across a
            // same-format `TrackEnd -> TrackStart` boundary!
            let mut active_track_path = path;
            loop {
                let ep_for_stream = state.active_epoch;
                let buf_for_stream = Arc::clone(stream_buf);
                let buf_for_recycle = Arc::clone(stream_buf);
                let live_peak_for_rt = shared.live_output_peak_handle();
                let hit_track_end = Arc::new(AtomicBool::new(false));
                let hit_end_cb = Arc::clone(&hit_track_end);
                let stream_done = AtomicBool::new(false);
                #[allow(clippy::type_complexity)]
                let crossed_tracks: Mutex<
                    Vec<(PathBuf, Option<(String, Option<u64>)>)>,
                > = Mutex::new(Vec::new());
                let active_wire_fmt = report.wire_format;
                let cur_upnp_loop = state.current_upnp_state();
                let upnp_ref = cur_upnp_loop.as_deref();

                let play_res = thread::scope(|s| {
                    let done_ref = &stream_done;
                    let crossed_ref = &crossed_tracks;
                    let obs = s.spawn(move || {
                        loop {
                            let Some(ev) = stream_buf
                                .wait_completed_transition(done_ref, Duration::from_millis(50))
                            else {
                                if done_ref.load(Ordering::Acquire) {
                                    break;
                                }
                                continue;
                            };
                            if let StreamEvent::TrackStart {
                                path: next_path,
                                upnp_uri: next_uri,
                                upnp_next_gen: next_gen,
                                upnp_transport_gen: next_tgen,
                                mode_label: next_mode,
                                report: next_rep,
                                total_duration_s: next_dur,
                                position_offset_s: next_offset_s,
                                had_gapless_carryover: _,
                                track_meta: next_meta,
                                upcoming_tracks: next_upcoming,
                            } = ev
                            {
                                publish_track_start_ui(
                                    shared,
                                    upnp_ref,
                                    &next_path,
                                    next_uri.as_deref(),
                                    next_gen,
                                    next_tgen,
                                    next_mode,
                                    &next_rep,
                                    next_dur,
                                    next_offset_s,
                                    next_meta.as_ref(),
                                    &next_upcoming,
                                );
                                let upnp_tx = if next_mode == PlayModeLabel::UpnpRenderer
                                    && next_gen.is_some()
                                {
                                    next_uri.map(|u| (u, next_tgen))
                                } else {
                                    None
                                };
                                crossed_ref
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .push((next_path, upnp_tx));
                            }
                        }
                    });

                    let res = sink.play_block_stream_with_recycler(
                        out_rate,
                        active_wire_fmt,
                        move || {
                            let stop_after =
                                shared.is_shutdown_after_track() || shared.is_restart_pending();
                            match buf_for_stream.try_pop_continuous_pcm_block_with_peak(
                                ep_for_stream,
                                out_rate,
                                active_wire_fmt,
                                stop_after,
                            ) {
                                (PopBlockResult::Block(b), peak_u32) => {
                                    if peak_u32 > 0 {
                                        live_peak_for_rt.fetch_max(peak_u32, Ordering::Relaxed);
                                    }
                                    audiophile_player_output_win::wdm_ks::StreamBlock::Ready(b)
                                }
                                (PopBlockResult::Underrun, _) => {
                                    audiophile_player_output_win::wdm_ks::StreamBlock::Underrun
                                }
                                (PopBlockResult::TrackEnd | PopBlockResult::StaleOrClosed, _) => {
                                    hit_end_cb.store(true, Ordering::SeqCst);
                                    audiophile_player_output_win::wdm_ks::StreamBlock::EndOfTrack
                                }
                            }
                        },
                        move |consumed| buf_for_recycle.recycle_consumed_block(consumed),
                    );
                    done_ref.store(true, Ordering::Release);
                    stream_buf.notify_waiters();
                    let _ = obs.join();
                    res
                });

                // Drain any transitions recorded just as the sink returned and update anchors.
                for ev in stream_buf.drain_completed_transitions() {
                    if let StreamEvent::TrackStart {
                        path: next_path,
                        upnp_uri: next_uri,
                        upnp_next_gen: next_gen,
                        upnp_transport_gen: next_tgen,
                        mode_label: next_mode,
                        report: next_rep,
                        total_duration_s: next_dur,
                        position_offset_s: next_offset_s,
                        had_gapless_carryover: _,
                        track_meta: next_meta,
                        upcoming_tracks: next_upcoming,
                    } = ev
                    {
                        let cur_upnp_drain = state.current_upnp_state();
                        publish_track_start_ui(
                            shared,
                            cur_upnp_drain.as_deref(),
                            &next_path,
                            next_uri.as_deref(),
                            next_gen,
                            next_tgen,
                            next_mode,
                            &next_rep,
                            next_dur,
                            next_offset_s,
                            next_meta.as_ref(),
                            &next_upcoming,
                        );
                        let upnp_tx =
                            if next_mode == PlayModeLabel::UpnpRenderer && next_gen.is_some() {
                                next_uri.map(|u| (u, next_tgen))
                            } else {
                                None
                            };
                        crossed_tracks
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push((next_path, upnp_tx));
                    }
                }
                for (p, upnp_tx) in crossed_tracks
                    .into_inner()
                    .unwrap_or_else(|e| e.into_inner())
                {
                    state.record_anchor(p.clone());
                    if let Some((uri, tgen)) = upnp_tx {
                        state.sync_last_play_for_upnp_transition(&uri, tgen);
                    }
                    active_track_path = p;
                }
                stream_buf.drain_deferred_drops();
                match play_res {
                    Ok(stats) => {
                        let hist_json: Vec<JsonValue> = stats
                            .non_zero_histogram_bins()
                            .into_iter()
                            .map(|(ms, count)| {
                                JsonValue::obj(vec![
                                    ("ms", JsonValue::from(ms)),
                                    ("count", JsonValue::from(count)),
                                ])
                            })
                            .collect();
                        shared.set_last_playback_stats(JsonValue::obj(vec![
                            (
                                "track",
                                JsonValue::from(active_track_path.display().to_string()),
                            ),
                            ("device", JsonValue::from(stats.device_name.clone())),
                            ("sample_rate_hz", JsonValue::from(stats.sample_rate_hz)),
                            ("wire_format", JsonValue::from(stats.wire_format.label())),
                            ("frames_played", JsonValue::from(stats.frames_played)),
                            ("notifications", JsonValue::from(stats.notifications)),
                            ("underrun_halves", JsonValue::from(stats.underrun_halves)),
                            (
                                "partial_underrun_halves",
                                JsonValue::from(stats.partial_underrun_halves),
                            ),
                            ("coalesced_wakes", JsonValue::from(stats.coalesced_wakes)),
                            ("spurious_wakes", JsonValue::from(stats.spurious_wakes)),
                            ("rescue_writes", JsonValue::from(stats.rescue_writes)),
                            (
                                "max_wake_interval_ms",
                                JsonValue::from(
                                    ((stats.max_wake_interval_ns as f64) / 10_000.0).round()
                                        / 100.0,
                                ),
                            ),
                            ("wake_interval_histogram_ms", JsonValue::Array(hist_json)),
                        ]));
                        if stats.has_timing_anomalies() {
                            let warn_msg = format!(
                                "Output timing anomaly on '{}' ({} Hz): {}",
                                active_track_path.display(),
                                out_rate,
                                stats.timing_summary(),
                            );
                            eprintln!("  [timing warn] {warn_msg}");
                            shared.record_action(warn_msg);
                        }
                        if supervisor.is_some_and(SupervisorHub::take_restart_now) {
                            return ConsumerStepResult::RestartNow;
                        }
                        if hit_track_end.load(Ordering::SeqCst) {
                            if shared.is_shutdown_after_track() {
                                println!(
                                    "  [shutdown] Current track finished — completing deferred graceful shutdown..."
                                );
                                let _ = io::stdout().flush();
                                controller.trigger(ShutdownSignal::ApiShutdown);
                                return ConsumerStepResult::Exit;
                            }
                            if supervisor.is_some_and(SupervisorHub::take_restart_after_track) {
                                println!(
                                    "  [restart] Current track finished — restarting sound engine in-process..."
                                );
                                let _ = io::stdout().flush();
                                return ConsumerStepResult::RestartAfterTrack;
                            }
                        }
                        if !hit_track_end.load(Ordering::SeqCst)
                            && controller.current_signal().is_none()
                        {
                            let mut saw_rejected = false;
                            let mut applied_any = false;
                            while let Some(cmd) = shared.take_pending_command() {
                                if state.dispatch(cmd) == DispatchOutcome::Rejected {
                                    saw_rejected = true;
                                } else {
                                    applied_any = true;
                                    break;
                                }
                            }
                            if saw_rejected
                                && !applied_any
                                && !state.is_paused
                                && controller.current_signal().is_none()
                            {
                                stop_handle.store(false, Ordering::SeqCst);
                                // Re-check queue immediately after clearing stop_handle so a
                                // concurrent command cannot be stranded with stop_handle == false.
                                let mut applied_after = false;
                                while let Some(cmd) = shared.take_pending_command() {
                                    if state.dispatch(cmd) != DispatchOutcome::Rejected {
                                        applied_after = true;
                                        break;
                                    }
                                }
                                if !applied_after
                                    && !state.is_paused
                                    && controller.current_signal().is_none()
                                {
                                    stop_handle.store(false, Ordering::SeqCst);
                                    continue;
                                }
                            }
                        }
                        break;
                    }
                    Err(
                        ref err @ OutputError::DeviceBusy {
                            os_error,
                            ref detail,
                            ..
                        },
                    ) => {
                        let saved = state.last_started_track.clone();
                        let plain = format_device_busy_detail(os_error, detail, false);
                        eprintln!("  [busy] {err}");
                        state.pause_with_message(plain);
                        state.resume_track = saved;
                        state.paused_at_end_of_queue = false;
                        break;
                    }
                    Err(err) if is_device_lost_error(&err) => {
                        eprintln!("  [dac lost] {err}");
                        shared
                            .record_action("Your DAC was disconnected — waiting for it to return");
                        return ConsumerStepResult::DacLost {
                            detail: err.to_string(),
                        };
                    }
                    Err(err) => {
                        let saved = state.last_started_track.clone();
                        let msg = format!("Output error ({err}) — paused & DAC released");
                        eprintln!("  [error] {msg}");
                        state.pause_with_message(msg);
                        state.resume_track = saved;
                        state.paused_at_end_of_queue = false;
                        break;
                    }
                }
            }
        }
    }

    ConsumerStepResult::Continue
}

/// Ordered graceful teardown shared by `run_random_music_player` and teardown-order tests:
/// 1. Close stream buffer & signal producer `Shutdown` (unblocks producer backpressure & cancels HTTP).
/// 2. Shut down UPnP MediaRenderer (`ssdp:byebye`) & HTTP server.
/// 3. Drop the audio sink (releases WDM-KS DAC pin immediately).
/// 4. Join the producer thread with a bounded deadline (never hangs on stalled NAS / FFT).
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn teardown_player_resources_with_upnp<S>(
    stream_buf: &BoundedBlockStreamBuffer,
    prod_ctrl: &ProducerControl,
    active_epoch: u64,
    mut http_server: ControlServer,
    mut upnp_server: Option<UpnpRendererServer>,
    sink: S,
    producer_thread: thread::JoinHandle<()>,
    controller: &ShutdownController,
    normal_timeout: Duration,
    fast_timeout: Duration,
) -> bool {
    stream_buf.close();
    prod_ctrl.set(active_epoch.wrapping_add(1), ProducerDirective::Shutdown);
    if let Some(ref mut upnp) = upnp_server {
        upnp.shutdown();
    }
    http_server.shutdown();
    drop(sink);
    join_producer_bounded(producer_thread, controller, normal_timeout, fast_timeout)
}

/// Wait up to `normal_timeout` (or `fast_timeout` if a Windows console-close / logoff / shutdown
/// signal has arrived or escalates mid-wait) for the producer thread to finish, joining cleanly
/// if it exits in time and detaching cleanly if blocked in an uninterruptible OS call.
///
/// Returns `true` if the producer exited and was joined within the bounded deadline.
fn join_producer_bounded(
    producer_thread: thread::JoinHandle<()>,
    controller: &ShutdownController,
    normal_timeout: Duration,
    fast_timeout: Duration,
) -> bool {
    let started = Instant::now();
    loop {
        if producer_thread.is_finished() {
            let _ = producer_thread.join();
            return true;
        }
        let budget = if controller.fast_teardown_requested() {
            fast_timeout
        } else {
            normal_timeout
        };
        if started.elapsed() >= budget {
            return false;
        }
        thread::sleep(Duration::from_millis(15));
    }
}

/// Outcome of decoding and streaming one chosen FLAC track or stream inside `producer_loop`.
#[derive(Debug)]
enum TrackStreamOutcome {
    /// At least one non-empty PCM block was pushed and the track completed cleanly (or reached EOF).
    Played,
    /// Epoch changed or buffer closed mid-track — caller should simply re-check control state.
    Aborted,
    /// Valid FLAC whose channel layout or sample rate is unsupported; distinct from corruption.
    Unsupported(String),
    /// Source cleanly produced 0 audio/PCM frames (typed variant so capture doesn't match strings, E4).
    Empty(String),
    /// Track failed to open, failed DSP setup, or panicked.
    Failed(String),
}

#[derive(Default)]
struct GaplessState {
    carried_tail: Option<GaplessCarryover>,
    pending_track_end: bool,
}

impl GaplessState {
    fn clear(&mut self) {
        self.carried_tail = None;
        self.pending_track_end = false;
    }

    fn update(&mut self, carry: Option<GaplessCarryover>, pending_end: bool) {
        self.carried_tail = carry;
        self.pending_track_end = pending_end;
    }
}

/// Shared producer-thread handles bundled to eliminate 6-8 repeated parameters across helpers (E6).
struct ProducerCtx {
    pipeline: Arc<AudioPipeline>,
    ctrl: Arc<ProducerControl>,
    buf: Arc<BoundedBlockStreamBuffer>,
    shared: Arc<SharedControl>,
    upnp_state: Option<Arc<UpnpRendererState>>,
    upnp_state_handle: Option<Arc<UpnpStateHandle>>,
    capture_transport: Option<SharedCaptureTransport>,
    ultimate_ctx: Option<UltimateRuntimeContext>,
}

impl ProducerCtx {
    fn current_upnp_state(&self) -> Option<Arc<UpnpRendererState>> {
        if let Some(ref h) = self.upnp_state_handle {
            h.get()
        } else {
            self.upnp_state.clone()
        }
    }
    /// Drain any carried gapless tail and emit a pending `TrackEnd` for `epoch`.
    /// Returns `false` if the buffer epoch changed/closed mid-push.
    fn finalize_prev(&self, epoch: u64, gapless: &mut GaplessState) -> bool {
        if let Some(tail) = gapless.carried_tail.take()
            && let Ok((pcm, drain_stats)) = self.pipeline.drain_gapless_carryover_with_stats(tail)
        {
            if drain_stats.overs_count > 0 {
                eprintln!(
                    "  [clip warn] drained gapless tail: {} pre-quantizer sample overs (max {:.2} dBFS)",
                    drain_stats.overs_count,
                    drain_stats.max_pre_quant_peak_dbfs()
                );
            }
            if !pcm.is_empty() && !self.buf.push_for_epoch(epoch, StreamEvent::PcmBlock(pcm)) {
                gapless.pending_track_end = false;
                return false;
            }
        }
        if gapless.pending_track_end {
            gapless.pending_track_end = false;
            if !self.buf.push_for_epoch(epoch, StreamEvent::TrackEnd) {
                return false;
            }
        }
        true
    }

    /// Finalize any carried previous track, push a terminal `StreamEvent`, and pause `epoch` (E6).
    fn end_epoch(&self, epoch: u64, gapless: &mut GaplessState, event: StreamEvent) {
        let _ = self.finalize_prev(epoch, gapless);
        let _ = self.buf.push_for_epoch(epoch, event);
        self.ctrl.pause_if_epoch(epoch);
    }

    /// Run a track-streaming closure inside `catch_unwind`, restoring any backed-up Track A
    /// carryover and draining Track A's full REW tail cleanly on panic (Review #8 C5 / E6).
    fn run_guarded<R, F>(&self, epoch: u64, gapless: &mut GaplessState, f: F) -> Result<R, ()>
    where
        F: FnOnce(&mut GaplessState, &mut Option<GaplessCarryover>) -> R,
    {
        let mut panic_backup_carry: Option<GaplessCarryover> = None;
        match catch_unwind(AssertUnwindSafe(|| f(gapless, &mut panic_backup_carry))) {
            Ok(res) => Ok(res),
            Err(_) => {
                if gapless.carried_tail.is_none() {
                    gapless.carried_tail = panic_backup_carry.take();
                }
                let _ = self.finalize_prev(epoch, gapless);
                Err(())
            }
        }
    }
}

#[cfg(test)]
fn producer_loop(
    pipeline: AudioPipeline,
    ctrl: Arc<ProducerControl>,
    buf: Arc<BoundedBlockStreamBuffer>,
    shared: Arc<SharedControl>,
) {
    producer_loop_with_upnp(pipeline, ctrl, buf, shared, None, None);
}

#[cfg(test)]
fn producer_loop_with_upnp(
    pipeline: AudioPipeline,
    ctrl: Arc<ProducerControl>,
    buf: Arc<BoundedBlockStreamBuffer>,
    shared: Arc<SharedControl>,
    upnp_state: Option<Arc<UpnpRendererState>>,
    ultimate_ctx: Option<UltimateRuntimeContext>,
) {
    producer_loop_with_sources(pipeline, ctrl, buf, shared, upnp_state, None, ultimate_ctx);
}

/// Background streaming DSP Producer: reads bounded blocks from `FlacBlockReader`,
/// `HttpAudioSource` (UPnP), or `StreamCaptureSource`, processes them incrementally through
/// `StreamingPipelineSession`, and feeds `BoundedBlockStreamBuffer` with strictly bounded RAM.
#[cfg(any(test, feature = "verify"))]
fn producer_loop_with_sources(
    pipeline: AudioPipeline,
    ctrl: Arc<ProducerControl>,
    buf: Arc<BoundedBlockStreamBuffer>,
    shared: Arc<SharedControl>,
    upnp_state: Option<Arc<UpnpRendererState>>,
    capture_transport: Option<SharedCaptureTransport>,
    ultimate_ctx: Option<UltimateRuntimeContext>,
) {
    producer_loop_with_sources_and_handle(
        pipeline,
        ctrl,
        buf,
        shared,
        upnp_state,
        None,
        capture_transport,
        ultimate_ctx,
    );
}

#[allow(clippy::too_many_arguments)]
fn producer_loop_with_sources_and_handle(
    pipeline: AudioPipeline,
    ctrl: Arc<ProducerControl>,
    buf: Arc<BoundedBlockStreamBuffer>,
    shared: Arc<SharedControl>,
    upnp_state: Option<Arc<UpnpRendererState>>,
    upnp_state_handle: Option<Arc<UpnpStateHandle>>,
    capture_transport: Option<SharedCaptureTransport>,
    ultimate_ctx: Option<UltimateRuntimeContext>,
) {
    // Review #8 C9: Run the real-time playback producer on the high-priority DSP worker pool lane
    // so stereo/MAC jobs always jump ahead of any background scan/analysis work.
    let ctx = ProducerCtx {
        pipeline: Arc::new(pipeline),
        ctrl,
        buf,
        shared,
        upnp_state,
        upnp_state_handle,
        capture_transport,
        ultimate_ctx,
    };
    audiophile_player_dsp::worker_pool::with_high_priority_dsp(|| producer_loop_inner(ctx));
}

/// Handle a `PlayDirective::StreamCapture` session inside one epoch (Review #8 B1–B6, Review #9 E6).
fn run_capture_directive(
    ctx: &ProducerCtx,
    epoch: u64,
    request: StreamCaptureRequest,
    cancel_flag: &Arc<AtomicBool>,
    gapless: &mut GaplessState,
    capture_consumed_epoch: &mut Option<u64>,
) {
    if *capture_consumed_epoch == Some(epoch) {
        ctx.end_epoch(
            epoch,
            gapless,
            StreamEvent::EndOfQueue("Exclusive stream paused — DAC released".into()),
        );
        return;
    }
    let Some(ref transport) = ctx.capture_transport else {
        ctx.end_epoch(
            epoch,
            gapless,
            StreamEvent::FatalError("Exclusive capture transport not available".into()),
        );
        return;
    };

    struct ActiveGenGuard {
        transport: SharedCaptureTransport,
    }
    impl Drop for ActiveGenGuard {
        fn drop(&mut self) {
            self.transport.set_active_generation(0);
        }
    }
    let _active_guard = ActiveGenGuard {
        transport: transport.clone(),
    };

    let mut cur_gen = request.generation;
    let mut cur_caller = request.caller_name;
    let mut aborted = false;

    loop {
        if ctx.ctrl.epoch() != epoch
            || ctx.buf.current_epoch() != epoch
            || cancel_flag.load(Ordering::Acquire)
        {
            aborted = true;
            break;
        }

        let st = match transport.get_status() {
            Ok(s) => s,
            Err(err) => {
                let msg = format!("Exclusive stream status error: {err}");
                transport.mark_dispatch_failed(cur_gen);
                eprintln!("  [capture error] {msg}");
                ctx.shared.record_action(msg.clone());
                ctx.end_epoch(epoch, gapless, StreamEvent::FatalError(msg));
                aborted = true;
                break;
            }
        };

        if st.stream_generation != cur_gen {
            if st.stream_running != 0 && verify_status_exclusive(&st).is_ok() {
                cur_gen = st.stream_generation;
            } else {
                break;
            }
        }

        let valid_bits =
            effective_valid_bits(st.format.valid_bits_per_sample, st.format.bits_per_sample);
        let caller_str = if st.run_pid != 0 {
            audiophile_player_stream_protocol::proc_name_str(&st.run_proc).to_string()
        } else if !cur_caller.is_empty() {
            cur_caller.clone()
        } else {
            "Live Exclusive Stream".to_string()
        };
        cur_caller = caller_str.clone();
        let label = format!(
            "{caller_str} (Exclusive {} Hz {}-in-{}b)",
            st.format.sample_rate, valid_bits, st.format.bits_per_sample
        );

        transport.set_active_generation(cur_gen);

        let buf_fill_probe = Arc::clone(&ctx.buf);
        let fill_fn: Arc<dyn Fn() -> Duration + Send + Sync> = Arc::new(move || {
            Duration::from_secs_f64(buf_fill_probe.buffered_duration_seconds().max(0.0))
        });
        let shared_ov = Arc::clone(&ctx.shared);
        let ov_fn: Arc<dyn Fn(u64) + Send + Sync> = Arc::new(move |delta| {
            let msg = format!(
                "Kernel capture ring overrun x{delta} — audio dropped (check CPU/DSP load)"
            );
            eprintln!("  [capture warn] {msg}");
            shared_ov.record_action(msg);
        });

        let (outcome, next_carry, next_pend, end_reason) = ctx
            .run_guarded(epoch, gapless, |g, backup| {
                match StreamCaptureSource::open_generation_with_hooks(
                    transport.clone(),
                    cur_gen,
                    Arc::clone(cancel_flag),
                    Some(fill_fn),
                    Some(ov_fn),
                ) {
                    Ok(mut src) => {
                        let (out, c, p) = stream_open_audio_source(
                            ctx,
                            epoch,
                            &mut src,
                            &PathBuf::from(&label),
                            None,
                            None,
                            None,
                            PlayModeLabel::StreamCapture,
                            None,
                            0.0,
                            Vec::new(),
                            g,
                            backup,
                            true,
                        );
                        (out, c, p, src.end_reason())
                    }
                    Err(err) => (
                        TrackStreamOutcome::Failed(format!(
                            "Exclusive stream open failed for '{label}': {err}"
                        )),
                        None,
                        false,
                        CaptureEndReason::Error,
                    ),
                }
            })
            .unwrap_or_else(|()| {
                (
                    TrackStreamOutcome::Failed(format!(
                        "Internal panic while streaming exclusive capture '{label}'"
                    )),
                    None,
                    false,
                    CaptureEndReason::Error,
                )
            });

        match outcome {
            TrackStreamOutcome::Played => {
                gapless.update(next_carry, next_pend);
                if matches!(end_reason, CaptureEndReason::GenerationChanged(_)) {
                    let mut ready = false;
                    let deadline = Instant::now() + Duration::from_millis(500);
                    while Instant::now() < deadline
                        && ctx.ctrl.epoch() == epoch
                        && !cancel_flag.load(Ordering::Acquire)
                    {
                        if let Ok(nst) = transport.get_status()
                            && nst.stream_running != 0
                            && verify_status_exclusive(&nst).is_ok()
                        {
                            cur_gen = nst.stream_generation;
                            ready = true;
                            break;
                        }
                        thread::sleep(Duration::from_millis(10));
                    }
                    if ready {
                        continue;
                    }
                }
                break;
            }
            TrackStreamOutcome::Aborted => {
                gapless.clear();
                aborted = true;
                break;
            }
            TrackStreamOutcome::Empty(_) => {
                gapless.update(next_carry, next_pend);
                if let CaptureEndReason::GenerationChanged(next_gen) = end_reason {
                    cur_gen = next_gen;
                    continue;
                }
                if let Ok(nst) = transport.get_status()
                    && nst.stream_running != 0
                    && nst.stream_generation != cur_gen
                    && verify_status_exclusive(&nst).is_ok()
                {
                    cur_gen = nst.stream_generation;
                    continue;
                }
                break;
            }
            TrackStreamOutcome::Unsupported(msg) | TrackStreamOutcome::Failed(msg) => {
                gapless.update(next_carry, next_pend);
                if let CaptureEndReason::GenerationChanged(next_gen) = end_reason {
                    cur_gen = next_gen;
                    continue;
                }
                if msg.contains("generation already advanced") {
                    if let Ok(nst) = transport.get_status()
                        && nst.stream_running != 0
                        && nst.stream_generation != cur_gen
                        && verify_status_exclusive(&nst).is_ok()
                    {
                        cur_gen = nst.stream_generation;
                        continue;
                    }
                    break;
                }
                transport.mark_dispatch_failed(cur_gen);
                eprintln!("  [capture error] {msg}");
                ctx.shared.record_action(msg.clone());
                ctx.end_epoch(epoch, gapless, StreamEvent::FatalError(msg));
                aborted = true;
                break;
            }
        }
    }

    if !aborted {
        *capture_consumed_epoch = Some(epoch);
        ctx.end_epoch(
            epoch,
            gapless,
            StreamEvent::EndOfQueue("Exclusive stream paused — DAC released".into()),
        );
    }
}

/// Handle a `PlayDirective::UpnpStream` queue (chained Ogg FLAC + gapless NextURI prefetch, E6).
fn run_upnp_directive(
    ctx: &ProducerCtx,
    epoch: u64,
    request: UpnpPlayRequest,
    cancel_flag: &Arc<AtomicBool>,
    gapless: &mut GaplessState,
    upnp_consumed_epoch: &mut Option<u64>,
) {
    if *upnp_consumed_epoch == Some(epoch) {
        ctx.end_epoch(
            epoch,
            gapless,
            StreamEvent::EndOfQueue("Finished UPnP stream — DAC released".into()),
        );
        return;
    }

    let mut cur_req = request;
    let mut last_prefetched_gen: Option<u64> = cur_req.prefetched_next_gen;
    let mut aborted = false;
    loop {
        if ctx.ctrl.epoch() != epoch || ctx.buf.current_epoch() != epoch {
            aborted = true;
            break;
        }
        let (outcome, next_carry, next_pend) = ctx
            .run_guarded(epoch, gapless, |g, backup| {
                stream_upnp_request(ctx, epoch, &cur_req, cancel_flag, g, backup)
            })
            .unwrap_or_else(|()| {
                (
                    TrackStreamOutcome::Failed(format!(
                        "Internal panic while streaming UPnP '{}'",
                        cur_req.uri
                    )),
                    None,
                    false,
                )
            });

        match outcome {
            TrackStreamOutcome::Played => {
                gapless.update(next_carry, next_pend);
                if let Some(next_req) = ctx
                    .current_upnp_state()
                    .as_deref()
                    .and_then(|u| u.engine_peek_next_for_prefetch(last_prefetched_gen))
                {
                    last_prefetched_gen = next_req.prefetched_next_gen;
                    cur_req = next_req;
                    continue;
                }
                break;
            }
            TrackStreamOutcome::Aborted => {
                gapless.clear();
                aborted = true;
                break;
            }
            TrackStreamOutcome::Empty(msg)
            | TrackStreamOutcome::Unsupported(msg)
            | TrackStreamOutcome::Failed(msg) => {
                if ctx.ctrl.epoch() != epoch
                    || ctx.buf.current_epoch() != epoch
                    || cancel_flag.load(Ordering::Acquire)
                {
                    gapless.clear();
                    aborted = true;
                    break;
                }
                gapless.update(next_carry, next_pend);
                eprintln!("  [upnp error] {msg}");
                ctx.shared.record_action(msg.clone());
                ctx.end_epoch(epoch, gapless, StreamEvent::FatalError(msg));
                aborted = true;
                break;
            }
        }
    }

    if !aborted {
        *upnp_consumed_epoch = Some(epoch);
        ctx.end_epoch(
            epoch,
            gapless,
            StreamEvent::EndOfQueue("Finished UPnP stream — DAC released".into()),
        );
    }
}

fn producer_loop_inner(ctx: ProducerCtx) {
    const MAX_CONSECUTIVE_UNSUPPORTED: u32 = 50;
    const MAX_CONSECUTIVE_ERRORS: u32 = 10;

    let mut seq_cursor: Option<(u64, SequentialFlacCursor)> = None;
    let mut single_consumed_epoch: Option<u64> = None;
    let mut upnp_consumed_epoch: Option<u64> = None;
    let mut capture_consumed_epoch: Option<u64> = None;
    let mut resume_once_consumed_epoch: Option<u64> = None;
    const MAX_UPCOMING_QUEUE: usize = 10;
    let mut last_random: Option<PathBuf> = None;
    let mut upcoming_random: VecDeque<(PathBuf, PathBuf)> = VecDeque::new();
    let mut last_seen_epoch: Option<u64> = None;
    let mut consecutive_errors: u32 = 0;
    let mut consecutive_unsupported: u32 = 0;
    let mut gapless = GaplessState::default();
    let mut prescanner = NextTrackPreScanner::new();

    let pick_random_avoiding = |root: &Path, avoid: Option<&Path>| -> Result<PathBuf, String> {
        let mut picked = pick_random_flac_walk(root)?;
        if avoid.is_some_and(|a| a == picked.as_path()) {
            for _ in 0..3 {
                if let Ok(alt) = pick_random_flac_walk(root)
                    && avoid != Some(alt.as_path())
                {
                    picked = alt;
                    break;
                }
            }
        }
        Ok(picked)
    };

    let ensure_seq_cursor = |seq_cursor: &mut Option<(u64, SequentialFlacCursor)>,
                             root: &Path,
                             seq_gen: u64,
                             start_after: Option<&Path>,
                             folder_only: bool,
                             skip_count: usize|
     -> Result<(), String> {
        let needs_init = seq_cursor.as_ref().is_none_or(|(g, _)| *g != seq_gen);
        if needs_init {
            let mut c = if folder_only {
                SequentialFlacCursor::new_folder_only(root.to_path_buf(), start_after)?
            } else if let Some(after) = start_after {
                SequentialFlacCursor::new_starting_after(root.to_path_buf(), after)?
            } else {
                SequentialFlacCursor::new(root.to_path_buf())?
            };
            for _ in 0..skip_count {
                if c.next_track().is_none() {
                    break;
                }
            }
            *seq_cursor = Some((seq_gen, c));
        }
        Ok(())
    };

    while let Some((epoch, directive, cancel_flag)) = ctx.ctrl.wait_active_with_cancel() {
        if ctx.buf.current_epoch() != epoch {
            prescanner.cancel();
            thread::yield_now();
            continue;
        }
        if ctx.ctrl.epoch() != epoch {
            prescanner.cancel();
            continue;
        }
        if last_seen_epoch != Some(epoch) {
            prescanner.cancel();
            upcoming_random.clear();
            consecutive_errors = 0;
            consecutive_unsupported = 0;
            gapless.clear();
            last_seen_epoch = Some(epoch);
        }

        if let PlayDirective::StreamCapture { request } = directive {
            prescanner.cancel();
            run_capture_directive(
                &ctx,
                epoch,
                request,
                &cancel_flag,
                &mut gapless,
                &mut capture_consumed_epoch,
            );
            continue;
        }

        if let PlayDirective::UpnpStream { request } = directive {
            prescanner.cancel();
            run_upnp_directive(
                &ctx,
                epoch,
                request,
                &cancel_flag,
                &mut gapless,
                &mut upnp_consumed_epoch,
            );
            continue;
        }

        let (directive, resumed_first, seek_offset_ms) = match directive {
            PlayDirective::ResumeThen { track, then } => {
                if resume_once_consumed_epoch != Some(epoch) {
                    resume_once_consumed_epoch = Some(epoch);
                    let mode_label = match *then {
                        PlayDirective::Sequential { .. } => PlayModeLabel::Sequential,
                        PlayDirective::Random { .. } => PlayModeLabel::Random,
                        PlayDirective::SingleFile { .. } => PlayModeLabel::SingleFile,
                        _ => PlayModeLabel::Random,
                    };
                    if mode_label == PlayModeLabel::Random {
                        last_random = Some(track.clone());
                    }
                    (*then, Some((track, mode_label)), 0)
                } else {
                    (*then, None, 0)
                }
            }
            PlayDirective::SeekThen {
                track,
                seek_offset_ms,
                then,
            } => {
                if resume_once_consumed_epoch != Some(epoch) {
                    resume_once_consumed_epoch = Some(epoch);
                    let mode_label = match *then {
                        PlayDirective::Sequential { .. } => PlayModeLabel::Sequential,
                        PlayDirective::Random { .. } => PlayModeLabel::Random,
                        PlayDirective::SingleFile { .. } => PlayModeLabel::SingleFile,
                        _ => PlayModeLabel::Random,
                    };
                    if mode_label == PlayModeLabel::Random {
                        last_random = Some(track.clone());
                    }
                    if matches!(*then, PlayDirective::SingleFile { .. }) {
                        single_consumed_epoch = Some(epoch);
                    }
                    (*then, Some((track, mode_label)), seek_offset_ms)
                } else {
                    (*then, None, 0)
                }
            }
            other => (other, None, 0),
        };

        let is_single_file = matches!(directive, PlayDirective::SingleFile { .. });

        let (chosen, mode_label) = if let Some(first) = resumed_first {
            // If resuming before a Sequential directive, initialize the cursor now so E2 can peek
            // track N+1 while the resumed track plays.
            if let PlayDirective::Sequential {
                ref root,
                seq_gen,
                ref start_after,
                folder_only,
                skip_count,
            } = directive
            {
                let _ = ensure_seq_cursor(
                    &mut seq_cursor,
                    root,
                    seq_gen,
                    start_after.as_deref(),
                    folder_only,
                    skip_count,
                );
            }
            first
        } else {
            match directive {
                PlayDirective::UpnpStream { .. }
                | PlayDirective::StreamCapture { .. }
                | PlayDirective::ResumeThen { .. }
                | PlayDirective::SeekThen { .. } => unreachable!(),
                PlayDirective::Random { ref root } => {
                    let mut pre_picked: Option<PathBuf> = None;
                    while let Some((r, p)) = upcoming_random.pop_front() {
                        if r == *root && p.is_file() {
                            pre_picked = Some(p);
                            break;
                        }
                    }
                    let picked = match pre_picked {
                        Some(p) => p,
                        None => match pick_random_avoiding(root, last_random.as_deref()) {
                            Ok(p) => p,
                            Err(err) => {
                                ctx.end_epoch(epoch, &mut gapless, StreamEvent::FatalError(err));
                                continue;
                            }
                        },
                    };
                    last_random = Some(picked.clone());
                    (picked, PlayModeLabel::Random)
                }
                PlayDirective::Sequential {
                    ref root,
                    seq_gen,
                    ref start_after,
                    folder_only,
                    skip_count,
                } => {
                    if let Err(err) = ensure_seq_cursor(
                        &mut seq_cursor,
                        root,
                        seq_gen,
                        start_after.as_deref(),
                        folder_only,
                        skip_count,
                    ) {
                        ctx.end_epoch(epoch, &mut gapless, StreamEvent::FatalError(err));
                        continue;
                    }
                    let next = seq_cursor.as_mut().and_then(|(_, c)| c.next_track());
                    match next {
                        Some(p) => (p, PlayModeLabel::Sequential),
                        None => {
                            ctx.end_epoch(
                                epoch,
                                &mut gapless,
                                StreamEvent::EndOfQueue(format!(
                                    "Finished sequential playback of '{}' — DAC released",
                                    root.display()
                                )),
                            );
                            continue;
                        }
                    }
                }
                PlayDirective::SingleFile { ref file } => {
                    if single_consumed_epoch == Some(epoch) {
                        ctx.end_epoch(
                            epoch,
                            &mut gapless,
                            StreamEvent::EndOfQueue("Finished single track — DAC released".into()),
                        );
                        continue;
                    }
                    single_consumed_epoch = Some(epoch);
                    (file.clone(), PlayModeLabel::SingleFile)
                }
            }
        };

        if ctx.ctrl.epoch() != epoch || ctx.buf.current_epoch() != epoch {
            prescanner.cancel();
            continue;
        }

        // Cancel any previous E2 worker before opening the new track so it never competes with
        // this track's real-time W2 render.
        prescanner.cancel();

        // Top up look-ahead queue (`upcoming_tracks` for `GET /api/v1/queue` + E2 pre-scan).
        let upcoming_tracks: Vec<PathBuf> = match directive {
            PlayDirective::Sequential { .. } => {
                let mut v = Vec::with_capacity(MAX_UPCOMING_QUEUE);
                v.push(chosen.clone());
                if let Some((_, ref c)) = seq_cursor {
                    v.extend(c.peek_upcoming(MAX_UPCOMING_QUEUE - 1));
                }
                v
            }
            PlayDirective::Random { ref root } => {
                upcoming_random.retain(|(r, p)| r == root && p.is_file());
                let mut avoid = upcoming_random
                    .back()
                    .map(|(_, p)| p.clone())
                    .unwrap_or_else(|| chosen.clone());
                while upcoming_random.len() < MAX_UPCOMING_QUEUE - 1 {
                    match pick_random_avoiding(root, Some(&avoid)) {
                        Ok(next_p) => {
                            if next_p == avoid && upcoming_random.is_empty() {
                                // Single-track folder — don't loop infinitely repeating it.
                                break;
                            }
                            avoid = next_p.clone();
                            upcoming_random.push_back((root.clone(), next_p));
                        }
                        Err(_) => break,
                    }
                }
                let mut v = Vec::with_capacity(1 + upcoming_random.len());
                v.push(chosen.clone());
                v.extend(upcoming_random.iter().map(|(_, p)| p.clone()));
                v
            }
            PlayDirective::SingleFile { .. } => vec![chosen.clone()],
            PlayDirective::UpnpStream { .. }
            | PlayDirective::StreamCapture { .. }
            | PlayDirective::ResumeThen { .. }
            | PlayDirective::SeekThen { .. } => Vec::new(),
        };

        // Peek the queued next local track N+1 for Ultimate Mode E2 post-chain pre-scan
        // (local files only; NEVER streams).
        let next_local_track: Option<PathBuf> = if ctx.ultimate_ctx.is_some() {
            match directive {
                PlayDirective::Sequential { .. } => seq_cursor
                    .as_mut()
                    .and_then(|(_, c)| c.peek_next_track().map(Path::to_path_buf)),
                PlayDirective::Random { .. } => upcoming_random
                    .front()
                    .map(|(_, p)| p.clone())
                    .filter(|p| p != &chosen),
                PlayDirective::SingleFile { .. }
                | PlayDirective::UpnpStream { .. }
                | PlayDirective::StreamCapture { .. }
                | PlayDirective::ResumeThen { .. }
                | PlayDirective::SeekThen { .. } => None,
            }
        } else {
            None
        };

        if is_single_file {
            let _ = ctx.finalize_prev(epoch, &mut gapless);
        }

        let (outcome, next_carryover, next_pending_end) = ctx
            .run_guarded(epoch, &mut gapless, |g, backup| {
                stream_single_track(
                    &ctx,
                    epoch,
                    &chosen,
                    next_local_track.as_deref(),
                    &cancel_flag,
                    &mut prescanner,
                    mode_label,
                    (seek_offset_ms as f64) / 1000.0,
                    upcoming_tracks.clone(),
                    g,
                    backup,
                    !is_single_file,
                )
            })
            .unwrap_or_else(|()| {
                prescanner.cancel();
                (
                    TrackStreamOutcome::Failed(format!(
                        "Internal panic while decoding/processing '{}'",
                        chosen.display()
                    )),
                    None,
                    false,
                )
            });

        match outcome {
            TrackStreamOutcome::Played => {
                consecutive_errors = 0;
                consecutive_unsupported = 0;
                gapless.update(next_carryover, next_pending_end);
            }
            TrackStreamOutcome::Aborted => {
                prescanner.cancel();
                gapless.clear();
            }
            TrackStreamOutcome::Unsupported(ref msg)
            | TrackStreamOutcome::Empty(ref msg)
            | TrackStreamOutcome::Failed(ref msg) => {
                let is_unsupported = matches!(outcome, TrackStreamOutcome::Unsupported(_));
                gapless.update(next_carryover, next_pending_end);
                eprintln!("  [skip] {msg}");
                ctx.shared.record_action(msg.clone());
                if is_single_file {
                    let _ = ctx
                        .buf
                        .push_for_epoch(epoch, StreamEvent::FatalError(msg.clone()));
                    ctx.ctrl.pause_if_epoch(epoch);
                    continue;
                }
                let (counter, limit, kind_label) = if is_unsupported {
                    (
                        &mut consecutive_unsupported,
                        MAX_CONSECUTIVE_UNSUPPORTED,
                        "unsupported",
                    )
                } else {
                    (
                        &mut consecutive_errors,
                        MAX_CONSECUTIVE_ERRORS,
                        "unreadable/unplayable",
                    )
                };
                *counter += 1;
                if *counter >= limit {
                    ctx.end_epoch(
                        epoch,
                        &mut gapless,
                        StreamEvent::ErrorThresholdPause {
                            message: format!(
                                "Paused after {limit} consecutive {kind_label} FLACs — DAC released"
                            ),
                            last_attempted: chosen.clone(),
                        },
                    );
                    *counter = 0;
                }
            }
        }
    }
}

/// Shared Ultimate Mode dispatch helper used by both local FLAC and UPnP HTTP sources (Review #9 E8).
/// Uses `audiophile_player_dsp::selector::select_target_rate` so chunk sizing matches the real internal rate at
/// every sample rate (including 11,025 Hz).
#[allow(clippy::too_many_arguments)]
fn dispatch_ultimate_source<S, F>(
    ctx: &ProducerCtx,
    ult: &UltimateRuntimeContext,
    epoch: u64,
    is_aborted: F,
    source: &mut S,
    display_path: &Path,
    local_path: Option<&Path>,
    next_local_track: Option<(&Path, &Arc<AtomicBool>, &mut NextTrackPreScanner)>,
    upnp_uri: Option<String>,
    upnp_next_gen: Option<u64>,
    upnp_transport_gen: Option<u64>,
    mode_label: PlayModeLabel,
    total_duration_s: Option<f64>,
    position_offset_s: f64,
    upcoming_tracks: Vec<PathBuf>,
    gapless: &mut GaplessState,
    panic_backup_carry: &mut Option<GaplessCarryover>,
    gapless_carryover: bool,
) -> (TrackStreamOutcome, Option<GaplessCarryover>, bool)
where
    S: AudioBlockSource,
    F: Fn() -> bool,
{
    let spec = source.spec();
    let (internal_rate_hint, _) =
        audiophile_player_dsp::selector::select_target_rate(spec.sample_rate_hz);
    let internal_rate_hz = match internal_rate_hint {
        audiophile_player_core::format::TargetDspRate::Hz352800 => 352_800,
        audiophile_player_core::format::TargetDspRate::Hz384000 => 384_000,
    };
    let src_block_frames = source_block_frames_for_rates(spec.sample_rate_hz, internal_rate_hz);
    let allowed_root = ctx.shared.allowed_root();
    let mut e2_slot = next_local_track;
    match stream_track_ultimate_with_w2_hook(
        &ctx.pipeline,
        ult,
        &ctx.buf,
        epoch,
        is_aborted,
        source,
        display_path,
        local_path,
        upnp_uri,
        upnp_next_gen,
        upnp_transport_gen,
        mode_label,
        total_duration_s,
        position_offset_s,
        &mut gapless.carried_tail,
        panic_backup_carry,
        &mut gapless.pending_track_end,
        gapless_carryover,
        src_block_frames,
        upcoming_tracks,
        |speed_x_rt| {
            if let Some((next_p, epoch_cancel, prescanner)) = e2_slot.take()
                && validate_playable_flac_path(next_p, Some(&allowed_root)).is_ok()
            {
                let _ = prescanner.maybe_start(
                    next_p,
                    speed_x_rt,
                    Arc::clone(&ctx.pipeline),
                    ult.clone(),
                    Arc::clone(epoch_cancel),
                );
            }
        },
    ) {
        UltimateStreamResult::Played {
            next_carryover,
            next_pending_end,
            quantizer_stats,
            warning,
            ..
        } => {
            if quantizer_stats.overs_count > 0 {
                let warn_msg = format!(
                    "Quantizer clipped {} sample(s) on '{}' (pre-quant peak {:+.2} dBFS)",
                    quantizer_stats.overs_count,
                    display_path.display(),
                    quantizer_stats.max_pre_quant_peak_dbfs()
                );
                eprintln!("  [clip warn] {warn_msg}");
                ctx.shared.record_action(warn_msg);
            }
            if let Some(msg) = warning {
                ctx.shared.record_action(msg);
            }
            (TrackStreamOutcome::Played, next_carryover, next_pending_end)
        }
        UltimateStreamResult::Aborted => (TrackStreamOutcome::Aborted, None, false),
        UltimateStreamResult::Failed(msg) => (TrackStreamOutcome::Failed(msg), None, false),
    }
}

/// Validate and open one local FLAC file, then delegate to Ultimate Mode or unified
/// [`stream_open_audio_source`] (Review #9 E5: eliminates ~300 lines of duplicated streaming logic).
#[allow(clippy::too_many_arguments)]
fn stream_single_track(
    ctx: &ProducerCtx,
    epoch: u64,
    chosen: &Path,
    next_local_track: Option<&Path>,
    epoch_cancel: &Arc<AtomicBool>,
    prescanner: &mut NextTrackPreScanner,
    mode_label: PlayModeLabel,
    seek_offset_s: f64,
    upcoming_tracks: Vec<PathBuf>,
    gapless: &mut GaplessState,
    panic_backup_carry: &mut Option<GaplessCarryover>,
    gapless_carryover: bool,
) -> (TrackStreamOutcome, Option<GaplessCarryover>, bool) {
    let allowed_root = ctx.shared.allowed_root();
    if let Err(reason) = validate_playable_flac_path(chosen, Some(&allowed_root)) {
        if !ctx.finalize_prev(epoch, gapless) {
            return (TrackStreamOutcome::Aborted, None, false);
        }
        return (
            TrackStreamOutcome::Failed(format!(
                "Rejected non-playable path '{}': {reason}",
                chosen.display()
            )),
            None,
            false,
        );
    }

    let mut source = match FlacBlockReader::open(chosen) {
        Ok(s) => s,
        Err(err) => {
            if !ctx.finalize_prev(epoch, gapless) {
                return (TrackStreamOutcome::Aborted, None, false);
            }
            if err.starts_with(UNSUPPORTED_CHANNEL_LAYOUT_PREFIX) {
                return (
                    TrackStreamOutcome::Unsupported(format!(
                        "Skipped unsupported FLAC '{}': {err}",
                        chosen.display()
                    )),
                    None,
                    false,
                );
            }
            return (
                TrackStreamOutcome::Failed(format!(
                    "Skipped unreadable FLAC '{}': {err}",
                    chosen.display()
                )),
                None,
                false,
            );
        }
    };

    let spec = source.spec();
    let total_duration_s = source
        .total_frames()
        .map(|f| f as f64 / spec.sample_rate_hz as f64);

    let mut actual_offset_s = 0.0;
    if seek_offset_s.is_finite() && seek_offset_s > 0.0 {
        let clamped_s = match total_duration_s {
            Some(dur) if dur.is_finite() && dur > 0.0 => seek_offset_s.min(dur),
            _ => seek_offset_s,
        };
        let skip_frames = (clamped_s * f64::from(spec.sample_rate_hz))
            .round()
            .max(0.0) as u64;
        if skip_frames > 0 {
            let skipped = match source.skip_frames(skip_frames, Some(epoch_cancel)) {
                Ok(s) => s,
                Err(err) => {
                    if ctx.ctrl.epoch() != epoch || epoch_cancel.load(Ordering::Acquire) {
                        return (TrackStreamOutcome::Aborted, None, false);
                    }
                    return (
                        TrackStreamOutcome::Failed(format!(
                            "Failed seeking '{}': {err}",
                            chosen.display()
                        )),
                        None,
                        false,
                    );
                }
            };
            actual_offset_s = (skipped as f64) / f64::from(spec.sample_rate_hz.max(1));
            if source.is_eof()
                || source
                    .total_frames()
                    .is_some_and(|total| total > 0 && skipped >= total)
            {
                if !ctx.finalize_prev(epoch, gapless) {
                    return (TrackStreamOutcome::Aborted, None, false);
                }
                return (TrackStreamOutcome::Played, None, false);
            }
        }
    }

    if let Some(ref ult) = ctx.ultimate_ctx {
        // Keep passing the real path for overrides, cached peaks/M, and E3; `ultimate.rs` gates
        // persistence/learning when `actual_offset_s > 0.0`.
        return dispatch_ultimate_source(
            ctx,
            ult,
            epoch,
            || ctx.ctrl.epoch() != epoch,
            &mut source,
            chosen,
            Some(chosen),
            next_local_track.map(|p| (p, epoch_cancel, prescanner)),
            None,
            None,
            None,
            mode_label,
            total_duration_s,
            actual_offset_s,
            upcoming_tracks,
            gapless,
            panic_backup_carry,
            gapless_carryover,
        );
    }

    stream_open_audio_source(
        ctx,
        epoch,
        &mut source,
        chosen,
        None,
        None,
        None,
        mode_label,
        total_duration_s,
        actual_offset_s,
        upcoming_tracks,
        gapless,
        panic_backup_carry,
        gapless_carryover,
    )
}

/// Open and stream one UPnP HTTP audio request (including any chained Ogg FLAC segments
/// with sample-rate switches) through the pure-`f64` `AudioPipeline`.
fn stream_upnp_request(
    ctx: &ProducerCtx,
    epoch: u64,
    req: &UpnpPlayRequest,
    cancel: &Arc<AtomicBool>,
    gapless: &mut GaplessState,
    panic_backup_carry: &mut Option<GaplessCarryover>,
) -> (TrackStreamOutcome, Option<GaplessCarryover>, bool) {
    let hints = HttpStreamHints {
        protocol_info: req.protocol_info.clone(),
        sample_rate_hz: req.sample_rate_hz,
        channels: req.channels,
        bits_per_sample: req.bits_per_sample,
    };

    let stream_policy = match req.blocked_self_ip {
        Some(self_ip) => {
            audiophile_player_source::http_stream::StreamTargetPolicy::BlockLoopbackLinkLocalAndSelf(
                self_ip,
            )
        }
        None => {
            audiophile_player_source::http_stream::StreamTargetPolicy::BlockLoopbackAndLinkLocal
        }
    };
    let mut cur_source = match HttpAudioSource::open_at_offset_with_policy(
        &req.uri,
        &hints,
        req.seek_offset_s,
        stream_policy,
        Arc::clone(cancel),
    ) {
        Ok(s) => s,
        Err(err) => {
            if ctx.ctrl.epoch() != epoch || cancel.load(Ordering::Acquire) {
                return (TrackStreamOutcome::Aborted, None, false);
            }
            return (
                TrackStreamOutcome::Failed(format!(
                    "UPnP stream open failed for '{}': {}",
                    req.uri,
                    audiophile_player_source::http_stream::format_friendly_stream_error(&err)
                )),
                gapless.carried_tail.take(),
                gapless.pending_track_end,
            );
        }
    };

    let mut seg_idx = 0usize;
    loop {
        if ctx.ctrl.epoch() != epoch || cancel.load(Ordering::Acquire) {
            return (TrackStreamOutcome::Aborted, None, false);
        }
        let seg_duration = cur_source
            .total_frames()
            .map(|f| f as f64 / cur_source.spec().sample_rate_hz as f64)
            .or(if seg_idx == 0 { req.duration_s } else { None });
        let seg_label = if seg_idx == 0 {
            format!(
                "{} [UPnP {}]",
                req.display_name,
                cur_source.container_format()
            )
        } else {
            format!(
                "{} [UPnP {} seg #{}]",
                req.display_name,
                cur_source.container_format(),
                seg_idx + 1
            )
        };
        let next_gen = if seg_idx == 0 {
            req.prefetched_next_gen
        } else {
            None
        };
        let (outcome, next_carry, next_pend) = if let Some(ref ult) = ctx.ultimate_ctx {
            dispatch_ultimate_source(
                ctx,
                ult,
                epoch,
                || ctx.ctrl.epoch() != epoch || cancel.load(Ordering::Acquire),
                &mut cur_source,
                &PathBuf::from(&seg_label),
                None,
                None,
                Some(req.uri.clone()),
                next_gen,
                req.transport_gen,
                PlayModeLabel::UpnpRenderer,
                seg_duration,
                if seg_idx == 0 {
                    req.seek_offset_s.unwrap_or(0.0)
                } else {
                    0.0
                },
                Vec::new(),
                gapless,
                panic_backup_carry,
                true,
            )
        } else {
            stream_open_audio_source(
                ctx,
                epoch,
                &mut cur_source,
                &PathBuf::from(&seg_label),
                Some(&req.uri),
                next_gen,
                req.transport_gen,
                PlayModeLabel::UpnpRenderer,
                seg_duration,
                if seg_idx == 0 {
                    req.seek_offset_s.unwrap_or(0.0)
                } else {
                    0.0
                },
                Vec::new(),
                gapless,
                panic_backup_carry,
                true,
            )
        };
        match outcome {
            TrackStreamOutcome::Played => {
                gapless.update(next_carry, next_pend);
                if let Some(next_seg) = cur_source.take_next_chained_segment() {
                    cur_source = next_seg;
                    seg_idx += 1;
                    continue;
                }
                return (
                    TrackStreamOutcome::Played,
                    gapless.carried_tail.take(),
                    std::mem::take(&mut gapless.pending_track_end),
                );
            }
            other => {
                return (other, next_carry, next_pend);
            }
        }
    }
}

/// Unified streaming helper for any opened [`AudioBlockSource`] (local FLAC, UPnP HTTP/Ogg,
/// and live exclusive capture; Review #9 E4 + E5).
///
/// Defers BOTH gapless carryover handoff AND `TrackStart` emission until the track produces a
/// validated non-empty decoded block, keeps stricter first-block rate/L-R validation and checked
/// `push_for_epoch` returns across all sources, and preserves Track A's full REW tail on any
/// pre-PCM failure.
#[allow(clippy::too_many_arguments)]
fn stream_open_audio_source<S: AudioBlockSource>(
    ctx: &ProducerCtx,
    epoch: u64,
    source: &mut S,
    label_path: &Path,
    upnp_uri: Option<&str>,
    upnp_next_gen: Option<u64>,
    upnp_transport_gen: Option<u64>,
    mode_label: PlayModeLabel,
    total_duration_s: Option<f64>,
    position_offset_s: f64,
    upcoming_tracks: Vec<PathBuf>,
    gapless: &mut GaplessState,
    panic_backup_carry: &mut Option<GaplessCarryover>,
    gapless_carryover: bool,
) -> (TrackStreamOutcome, Option<GaplessCarryover>, bool) {
    let spec = source.spec();
    let peak_meta = source.peak_meta();
    let mut session = match ctx.pipeline.start_track_for_carryover(
        spec,
        &peak_meta,
        source.is_streaming(),
        gapless.carried_tail.as_ref(),
    ) {
        Ok(s) => s,
        Err(err) => {
            if !ctx.finalize_prev(epoch, gapless) {
                return (TrackStreamOutcome::Aborted, None, false);
            }
            if err.starts_with(UNSUPPORTED_SAMPLE_RATE_PREFIX) {
                return (
                    TrackStreamOutcome::Unsupported(format!(
                        "Unsupported sample rate on '{}': {err}",
                        label_path.display()
                    )),
                    None,
                    false,
                );
            }
            return (
                TrackStreamOutcome::Failed(format!(
                    "DSP pipeline error on '{}': {err}",
                    label_path.display()
                )),
                None,
                false,
            );
        }
    };

    let block_frames =
        source_block_frames_for_rates(spec.sample_rate_hz, session.report().internal_rate_hz);

    // Decode and validate the first non-empty block BEFORE touching `gapless.carried_tail` or
    // closing `TrackEnd(prev)`.
    let first_src = loop {
        if ctx.ctrl.epoch() != epoch {
            return (TrackStreamOutcome::Aborted, None, false);
        }
        match source.read_next_block(block_frames) {
            Ok(Some(b)) if b.is_empty() => continue,
            Ok(Some(b)) => break b,
            Ok(None) => {
                if !ctx.finalize_prev(epoch, gapless) {
                    return (TrackStreamOutcome::Aborted, None, false);
                }
                return (
                    TrackStreamOutcome::Empty(format!(
                        "Skipped empty (0-frame) source '{}'",
                        label_path.display()
                    )),
                    None,
                    false,
                );
            }
            Err(err) => {
                if ctx.ctrl.epoch() != epoch {
                    return (TrackStreamOutcome::Aborted, None, false);
                }
                if !ctx.finalize_prev(epoch, gapless) {
                    return (TrackStreamOutcome::Aborted, None, false);
                }
                return (
                    TrackStreamOutcome::Failed(format!(
                        "Stream decode error in '{}': {err}",
                        label_path.display()
                    )),
                    None,
                    false,
                );
            }
        }
    };
    if first_src.sample_rate_hz != spec.sample_rate_hz
        || first_src.left.len() != first_src.right.len()
    {
        if !ctx.finalize_prev(epoch, gapless) {
            return (TrackStreamOutcome::Aborted, None, false);
        }
        return (
            TrackStreamOutcome::Failed(format!(
                "Invalid first audio block in '{}'",
                label_path.display()
            )),
            None,
            false,
        );
    }

    let mut had_gapless_carryover = false;
    let mut attached_carryover_into_session = false;
    if let Some(carry) = gapless.carried_tail.take() {
        let had_active_tail = !carry.is_empty();
        *panic_backup_carry = Some(carry.clone());
        match ctx.pipeline.attach_gapless_carryover(&mut session, carry) {
            Ok(GaplessAttachOutcome::FullHandoff) => {
                had_gapless_carryover = had_active_tail;
                attached_carryover_into_session = had_active_tail;
            }
            Ok(GaplessAttachOutcome::ConvolverOnlyHandoff {
                upsampler_tail_pcm,
                attached_convolver_tail,
                upsampler_tail_stats,
            }) => {
                if upsampler_tail_stats.overs_count > 0 {
                    eprintln!(
                        "  [clip warn] previous track gapless tail: {} pre-quantizer sample overs (max {:.2} dBFS)",
                        upsampler_tail_stats.overs_count,
                        upsampler_tail_stats.max_pre_quant_peak_dbfs()
                    );
                }
                had_gapless_carryover = attached_convolver_tail;
                attached_carryover_into_session = attached_convolver_tail;
                if !upsampler_tail_pcm.is_empty()
                    && !ctx
                        .buf
                        .push_for_epoch(epoch, StreamEvent::PcmBlock(upsampler_tail_pcm))
                {
                    *panic_backup_carry = None;
                    gapless.pending_track_end = false;
                    return (TrackStreamOutcome::Aborted, None, false);
                }
            }
            Ok(GaplessAttachOutcome::IncompatibleRate(rejected)) => {
                *panic_backup_carry = None;
                gapless.carried_tail = Some(rejected);
                if !ctx.finalize_prev(epoch, gapless) {
                    return (TrackStreamOutcome::Aborted, None, false);
                }
            }
            Err(err) => {
                eprintln!(
                    "  [gapless warn] carryover attach failed on '{}': {err}; draining previous tail and continuing cleanly",
                    label_path.display()
                );
                gapless.carried_tail = panic_backup_carry.take();
                if !ctx.finalize_prev(epoch, gapless) {
                    return (TrackStreamOutcome::Aborted, None, false);
                }
            }
        }
    } else if gapless.pending_track_end {
        gapless.pending_track_end = false;
        if !ctx.buf.push_for_epoch(epoch, StreamEvent::TrackEnd) {
            return (TrackStreamOutcome::Aborted, None, false);
        }
    }

    let mut pending_start = Some(StreamEvent::TrackStart {
        path: label_path.to_path_buf(),
        upnp_uri: upnp_uri.map(str::to_string),
        upnp_next_gen,
        upnp_transport_gen,
        mode_label,
        report: session.report().clone(),
        total_duration_s,
        position_offset_s,
        had_gapless_carryover,
        track_meta: Some(source.track_meta()),
        upcoming_tracks,
    });
    let mut pushed_any_pcm = false;
    let mut source_frames_read: usize = 0;
    let mut first_block_error: Option<String> = None;
    let mut pending_first_block = Some(first_src);

    let emit_pcm = |pending_prev_end: &mut bool,
                    pending_start: &mut Option<StreamEvent>,
                    pcm: audiophile_player_core::buffer::InterleavedInt32Buffer|
     -> bool {
        if *pending_prev_end {
            *pending_prev_end = false;
            if !ctx.buf.push_for_epoch(epoch, StreamEvent::TrackEnd) {
                return false;
            }
        }
        if let Some(start_ev) = pending_start.take()
            && !ctx.buf.push_for_epoch(epoch, start_ev)
        {
            return false;
        }
        ctx.buf.push_for_epoch(epoch, StreamEvent::PcmBlock(pcm))
    };

    let drain_attached_tail_onto_prev =
        |session: &mut audiophile_player_dsp::pipeline::StreamingPipelineSession,
         pending_prev_end: &mut bool,
         attached: bool|
         -> bool {
            if attached
                && let Ok(tail_pcm) = session.flush()
                && !tail_pcm.is_empty()
                && !ctx
                    .buf
                    .push_for_epoch(epoch, StreamEvent::PcmBlock(tail_pcm))
            {
                *pending_prev_end = false;
                return false;
            }
            if *pending_prev_end {
                *pending_prev_end = false;
                if !ctx.buf.push_for_epoch(epoch, StreamEvent::TrackEnd) {
                    return false;
                }
            }
            true
        };

    loop {
        if ctx.ctrl.epoch() != epoch {
            return (TrackStreamOutcome::Aborted, None, false);
        }
        let next_src = if let Some(b) = pending_first_block.take() {
            b
        } else {
            match source.read_next_block(block_frames) {
                Ok(Some(b)) => b,
                Ok(None) => break,
                Err(err) => {
                    if ctx.ctrl.epoch() != epoch {
                        return (TrackStreamOutcome::Aborted, None, false);
                    }
                    let msg = format!("Stream error in '{}': {err}", label_path.display());
                    if !pushed_any_pcm {
                        first_block_error = Some(msg);
                    } else {
                        eprintln!("  [stream err] {msg}");
                        ctx.shared.record_action(msg);
                    }
                    break;
                }
            }
        };
        source_frames_read += next_src.len();

        let pcm_block = match session.process_block(next_src) {
            Ok(b) => b,
            Err(err) => {
                let msg = format!("DSP block error on '{}': {err}", label_path.display());
                if !pushed_any_pcm {
                    if !drain_attached_tail_onto_prev(
                        &mut session,
                        &mut gapless.pending_track_end,
                        attached_carryover_into_session,
                    ) {
                        return (TrackStreamOutcome::Aborted, None, false);
                    }
                    return (TrackStreamOutcome::Failed(msg), None, false);
                }
                eprintln!("  [dsp] {msg}");
                ctx.shared.record_action(msg);
                let _ = ctx.buf.push_for_epoch(epoch, StreamEvent::TrackEnd);
                return (TrackStreamOutcome::Played, None, false);
            }
        };

        if !pcm_block.is_empty() {
            if !emit_pcm(
                &mut gapless.pending_track_end,
                &mut pending_start,
                pcm_block,
            ) {
                return (TrackStreamOutcome::Aborted, None, false);
            }
            pushed_any_pcm = true;
            *panic_backup_carry = None;
        }
    }

    if ctx.ctrl.epoch() != epoch {
        return (TrackStreamOutcome::Aborted, None, false);
    }

    let mut next_carryover: Option<GaplessCarryover> = None;
    if first_block_error.is_none() && source_frames_read > 0 {
        let flushed = if gapless_carryover {
            session.flush_for_gapless()
        } else {
            session.flush().map(|pcm| (pcm, None))
        };
        if let Ok((tail_pcm, carry)) = flushed {
            next_carryover = carry;
            if !tail_pcm.is_empty() {
                if !emit_pcm(&mut gapless.pending_track_end, &mut pending_start, tail_pcm) {
                    return (TrackStreamOutcome::Aborted, None, false);
                }
                pushed_any_pcm = true;
            }
        }
    }

    if !pushed_any_pcm {
        // Ultra-short track (< upsampler half-window) where all samples landed in carryover:
        // flush immediately so it still plays as its own track rather than being dropped.
        if first_block_error.is_none()
            && source_frames_read > 0
            && let Some(carry) = next_carryover.take()
            && let Ok(pcm) = ctx.pipeline.drain_gapless_carryover(carry)
            && !pcm.is_empty()
        {
            if !emit_pcm(&mut gapless.pending_track_end, &mut pending_start, pcm) {
                return (TrackStreamOutcome::Aborted, None, false);
            }
            if !ctx.buf.push_for_epoch(epoch, StreamEvent::TrackEnd) {
                return (TrackStreamOutcome::Aborted, None, false);
            }
            return (TrackStreamOutcome::Played, None, false);
        }
        if !drain_attached_tail_onto_prev(
            &mut session,
            &mut gapless.pending_track_end,
            attached_carryover_into_session,
        ) {
            return (TrackStreamOutcome::Aborted, None, false);
        }
        let outcome = match first_block_error {
            Some(err) => TrackStreamOutcome::Failed(err),
            None if position_offset_s > 0.0 => TrackStreamOutcome::Played,
            None => TrackStreamOutcome::Empty(format!(
                "Source '{}' produced 0 PCM frames",
                label_path.display()
            )),
        };
        return (outcome, None, false);
    }

    let qstats = session.quantizer_stats();
    if qstats.overs_count > 0 {
        let warn_msg = format!(
            "Quantizer clipped {} sample(s) on '{}' (pre-quant peak {:+.2} dBFS)",
            qstats.overs_count,
            label_path.display(),
            qstats.max_pre_quant_peak_dbfs()
        );
        eprintln!("  [clip warn] {warn_msg}");
        ctx.shared.record_action(warn_msg);
    }

    if next_carryover.is_some() {
        return (TrackStreamOutcome::Played, next_carryover, true);
    }

    if !ctx.buf.push_for_epoch(epoch, StreamEvent::TrackEnd) {
        return (TrackStreamOutcome::Aborted, None, false);
    }
    (TrackStreamOutcome::Played, None, false)
}

fn print_shutdown_banner(sig: ShutdownSignal) {
    println!("audiophile-player received {sig}; shutting down gracefully...");
    println!("audiophile-player stopped cleanly.");
    let _ = io::stdout().flush();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shutdown_is_sticky_and_pause_if_epoch_cannot_overwrite_shutdown_or_newer_epoch() {
        let ctrl = ProducerControl::new(
            1,
            ProducerDirective::Active(PlayDirective::Random {
                root: PathBuf::from(r"C:\Music"),
            }),
        );

        // Stale epoch cannot pause a newer directive (fixes Next-button race).
        ctrl.set(
            2,
            ProducerDirective::Active(PlayDirective::Sequential {
                root: PathBuf::from(r"C:\Music"),
                seq_gen: 1,
                start_after: None,
                folder_only: false,
                skip_count: 0,
            }),
        );
        assert!(
            !ctrl.pause_if_epoch(1),
            "stale epoch 1 must not pause newer epoch 2"
        );
        assert!(matches!(
            ctrl.wait_active(),
            Some((2, PlayDirective::Sequential { .. }))
        ));

        // Matching epoch pauses cleanly.
        assert!(ctrl.pause_if_epoch(2));

        // Shutdown is sticky: neither `set` nor `pause_if_epoch` can overwrite it.
        ctrl.set(3, ProducerDirective::Shutdown);
        assert!(!ctrl.pause_if_epoch(3));
        ctrl.set(4, ProducerDirective::Paused);
        ctrl.set(
            5,
            ProducerDirective::Active(PlayDirective::Random {
                root: PathBuf::from(r"C:\Music"),
            }),
        );
        assert!(ctrl.wait_active().is_none());
    }

    #[test]
    fn producer_loop_joins_promptly_when_shutdown_races_with_end_of_queue_pause() {
        // Use deterministic barriers to pause the producer RIGHT at `pause_if_epoch(ep)`, then
        // publish `Shutdown` BEFORE releasing it into `pause_if_epoch`'s body. If `pause_if_epoch`
        // were not shutdown-sticky, the producer would overwrite `Shutdown` with `Paused` and hang
        // forever in `wait_active()`.
        let enter = Arc::new(std::sync::Barrier::new(2));
        let release = Arc::new(std::sync::Barrier::new(2));

        let buf = BoundedBlockStreamBuffer::new(DEFAULT_MAX_BUFFERED_FRAMES);
        let ep = buf.current_epoch();
        let ctrl = ProducerControl::new_with_pause_barriers(
            ep,
            ProducerDirective::Active(PlayDirective::Sequential {
                root: PathBuf::from(r"C:\__definitely_nonexistent_ap_test_dir__"),
                seq_gen: 1,
                start_after: None,
                folder_only: false,
                skip_count: 0,
            }),
            Arc::clone(&enter),
            Arc::clone(&release),
        );
        let shared = SharedControl::new(PathBuf::from(r"C:\Music"), "Test DAC");
        let pipeline = AudioPipeline::new(UpsamplerPolicy::default()).unwrap();

        let buf_bg = Arc::clone(&buf);
        let ctrl_bg = Arc::clone(&ctrl);
        let shared_bg = Arc::clone(&shared);
        let handle = thread::spawn(move || producer_loop(pipeline, ctrl_bg, buf_bg, shared_bg));

        // 1. Wait until producer has actually entered its end-of-queue/error `pause_if_epoch` path!
        enter.wait();
        // 2. Publish Shutdown on the SAME epoch while producer is poised inside `pause_if_epoch`.
        buf.close();
        ctrl.set(ep, ProducerDirective::Shutdown);
        // 3. Release producer into `pause_if_epoch(ep)` — must NOT overwrite Shutdown with Paused!
        release.wait();

        let deadline = Instant::now() + Duration::from_secs(2);
        while !handle.is_finished() {
            assert!(
                Instant::now() < deadline,
                "producer_loop hung instead of exiting on Shutdown"
            );
            thread::sleep(Duration::from_millis(5));
        }
        handle.join().unwrap();
    }

    #[test]
    fn consecutive_flush_nexts_and_single_file_double_next_skip_multiple_tracks_without_jumping_back()
     {
        let buf = BoundedBlockStreamBuffer::new(DEFAULT_MAX_BUFFERED_FRAMES);
        let ep0 = buf.current_epoch();
        let root = PathBuf::from(r"C:\Music\Album");
        let t1 = root.join("01.flac");
        let init = PlayDirective::Sequential {
            root: root.clone(),
            seq_gen: 1,
            start_after: None,
            folder_only: false,
            skip_count: 0,
        };
        let ctrl = ProducerControl::new(ep0, ProducerDirective::Active(init.clone()));
        let shared = SharedControl::new(root.clone(), "Test DAC");

        let mut state = EngineState::new(ep0, init, &buf, &ctrl, &shared);
        state.record_anchor(t1.clone());

        // Scenario (a): Mid-track 01, buffer empty (no prebuffered TrackStart). Double-click Next!
        state.dispatch(ControlCommand::Next);
        match &state.last_play {
            PlayDirective::Sequential {
                start_after,
                skip_count,
                ..
            } => {
                assert_eq!(start_after.as_ref(), Some(&t1));
                assert_eq!(*skip_count, 0, "first flush-Next plays N+1 (0 extra skips)");
            }
            other => panic!("expected Sequential, got {other:?}"),
        }
        state.dispatch(ControlCommand::Next);
        match &state.last_play {
            PlayDirective::Sequential {
                start_after,
                skip_count,
                ..
            } => {
                assert_eq!(start_after.as_ref(), Some(&t1));
                assert_eq!(
                    *skip_count, 1,
                    "second flush-Next must skip N+1 and play N+2"
                );
            }
            other => panic!("expected Sequential, got {other:?}"),
        }

        // Scenario (b): PlayFile 05.flac -> rapid double Next while 05 is still prebuffering.
        // Must anchor at 05.flac and skip forward (NEVER reset start_after to None -> 01.flac!).
        let f05 = root.join("05.flac");
        state.start_directive(PlayDirective::SingleFile { file: f05.clone() }, true);
        state.dispatch(ControlCommand::Next);
        match &state.last_play {
            PlayDirective::Sequential {
                start_after,
                folder_only,
                skip_count,
                ..
            } => {
                assert_eq!(start_after.as_ref(), Some(&f05));
                assert!(*folder_only);
                assert_eq!(*skip_count, 0);
            }
            other => panic!("expected folder-only Sequential after 05, got {other:?}"),
        }
        state.dispatch(ControlCommand::Next);
        match &state.last_play {
            PlayDirective::Sequential {
                start_after,
                folder_only,
                skip_count,
                ..
            } => {
                assert_eq!(
                    start_after.as_ref(),
                    Some(&f05),
                    "second Next after PlayFile must stay anchored at 05.flac, not None"
                );
                assert!(*folder_only);
                assert_eq!(
                    *skip_count, 1,
                    "second Next after PlayFile must advance to 07.flac"
                );
            }
            other => panic!("expected folder-only Sequential skipping 1, got {other:?}"),
        }
    }

    #[test]
    fn pause_then_next_after_error_threshold_resumes_past_bad_run() {
        use flac_codec::encode::{FlacSampleWriter, Options};
        use std::fs;

        let dir =
            std::env::temp_dir().join(format!("ap_cli_bad_run_recovery_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let write_good_flac = |path: &Path| {
            let mut w =
                FlacSampleWriter::create(path, Options::default(), 44_100, 16, 2, None).unwrap();
            let samples = vec![1000_i32; 400 * 2];
            w.write(&samples).unwrap();
            w.finalize().unwrap();
        };

        // Folder: 01.flac (good), 02..11.flac (10 corrupt files), 12.flac (good).
        let f01 = dir.join("01.flac");
        let f11 = dir.join("11.flac");
        let f12 = dir.join("12.flac");
        write_good_flac(&f01);
        for i in 2..=11 {
            fs::write(dir.join(format!("{i:02}.flac")), b"not a valid flac").unwrap();
        }
        write_good_flac(&f12);

        let pipeline = AudioPipeline::new(UpsamplerPolicy::default()).unwrap();
        let shared = SharedControl::new(dir.clone(), "Mock DAC");
        let buf = BoundedBlockStreamBuffer::new(DEFAULT_MAX_BUFFERED_FRAMES);
        let ep = buf.reset_and_flush();
        let init_dir = PlayDirective::Sequential {
            root: dir.clone(),
            seq_gen: 1,
            start_after: None,
            folder_only: false,
            skip_count: 0,
        };
        let ctrl = ProducerControl::new(ep, ProducerDirective::Active(init_dir.clone()));

        let p_ctrl = Arc::clone(&ctrl);
        let p_buf = Arc::clone(&buf);
        let p_shared = Arc::clone(&shared);
        let handle = thread::spawn(move || producer_loop(pipeline, p_ctrl, p_buf, p_shared));

        let mut state = EngineState::new(ep, init_dir, &buf, &ctrl, &shared);

        // 1. Drain 01.flac (TrackStart + PCM + TrackEnd) and then observe ErrorThresholdPause.
        let mut saw_01 = false;
        let mut saw_threshold_pause = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            match buf.pop_for_epoch_timeout(state.active_epoch, Duration::from_millis(50)) {
                Some(StreamEvent::TrackStart { path, .. }) => {
                    assert_eq!(path, f01);
                    state.record_anchor(path);
                    saw_01 = true;
                    // Drain 01.flac PCM until TrackEnd.
                    loop {
                        match buf.try_pop_track_pcm_block_with_peak(state.active_epoch).0 {
                            PopBlockResult::Block(_) => {}
                            PopBlockResult::Underrun => thread::sleep(Duration::from_millis(2)),
                            PopBlockResult::TrackEnd | PopBlockResult::StaleOrClosed => break,
                        }
                    }
                }
                Some(StreamEvent::ErrorThresholdPause {
                    message,
                    last_attempted,
                }) => {
                    assert_eq!(
                        last_attempted, f11,
                        "error-threshold pause must report the last bad file (11.flac)"
                    );
                    state.record_anchor(last_attempted);
                    state.pause_with_message(message);
                    saw_threshold_pause = true;
                    break;
                }
                _ => {}
            }
        }
        assert!(saw_01, "expected 01.flac to stream");
        assert!(
            saw_threshold_pause,
            "expected ErrorThresholdPause after 10 corrupt files"
        );
        assert!(state.is_paused);

        // 2. User clicks Next: must resume AFTER 11.flac and immediately produce 12.flac!
        state.dispatch(ControlCommand::Next);
        let mut saw_12 = false;
        let deadline2 = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline2 {
            match buf.pop_for_epoch_timeout(state.active_epoch, Duration::from_millis(50)) {
                Some(StreamEvent::TrackStart { path, .. }) => {
                    assert_eq!(path, f12, "Next after error pause must advance to 12.flac!");
                    saw_12 = true;
                    break;
                }
                Some(StreamEvent::ErrorThresholdPause { .. }) => {
                    panic!("Next replayed the corrupt run instead of advancing to 12.flac!");
                }
                _ => {}
            }
        }

        buf.close();
        ctrl.set(
            state.active_epoch.wrapping_add(1),
            ProducerDirective::Shutdown,
        );
        handle.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
        assert!(saw_12, "expected 12.flac to play after Next");
    }

    #[test]
    fn bounded_producer_join_detaches_stuck_producer_and_honors_console_close_escalation() {
        // 1. Promptly exiting producer joins immediately.
        let ctrl_ok = ShutdownController::new();
        let h_ok = thread::spawn(|| {});
        assert!(join_producer_bounded(
            h_ok,
            &ctrl_ok,
            Duration::from_millis(500),
            Duration::from_millis(100),
        ));

        // 2. Stuck producer on Ctrl+C detaches cleanly at normal_timeout instead of hanging forever.
        let ctrl_stuck = ShutdownController::new();
        ctrl_stuck.trigger(ShutdownSignal::CtrlC);
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let h_stuck = thread::spawn(move || {
            let _ = rx.recv_timeout(Duration::from_secs(5));
        });
        let t0 = Instant::now();
        let joined = join_producer_bounded(
            h_stuck,
            &ctrl_stuck,
            Duration::from_millis(120),
            Duration::from_millis(40),
        );
        let elapsed = t0.elapsed();
        let _ = tx.send(());
        assert!(!joined, "stuck producer should detach on bounded timeout");
        assert!(elapsed >= Duration::from_millis(100) && elapsed < Duration::from_millis(1500));

        // 3. Ctrl+C followed by ConsoleClose mid-wait switches dynamically to fast_timeout!
        let ctrl_esc = Arc::new(ShutdownController::new());
        ctrl_esc.trigger(ShutdownSignal::CtrlC);
        assert!(!ctrl_esc.fast_teardown_requested());
        let (tx2, rx2) = std::sync::mpsc::channel::<()>();
        let h_stuck2 = thread::spawn(move || {
            let _ = rx2.recv_timeout(Duration::from_secs(5));
        });
        let esc_bg = Arc::clone(&ctrl_esc);
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(30));
            esc_bg.trigger(ShutdownSignal::ConsoleClose);
        });
        let t1 = Instant::now();
        let joined2 = join_producer_bounded(
            h_stuck2,
            &ctrl_esc,
            Duration::from_secs(5),
            Duration::from_millis(80),
        );
        let elapsed2 = t1.elapsed();
        let _ = tx2.send(());
        assert!(!joined2);
        assert!(ctrl_esc.fast_teardown_requested());
        assert!(
            elapsed2 < Duration::from_millis(1500),
            "ConsoleClose escalation should cut 5 s normal budget down to fast timeout, took {elapsed2:?}"
        );
    }

    #[test]
    fn single_file_next_builds_folder_only_sequential_cursor_after_file() {
        let buf = BoundedBlockStreamBuffer::new(DEFAULT_MAX_BUFFERED_FRAMES);
        let ep0 = buf.current_epoch();
        let root_dir = PathBuf::from("music");
        let album_dir = root_dir.join("album");
        let file = album_dir.join("02.flac");
        let init = PlayDirective::SingleFile { file: file.clone() };
        let ctrl = ProducerControl::new(ep0, ProducerDirective::Active(init.clone()));
        let shared = SharedControl::new(root_dir, "Test DAC");

        let mut state = EngineState::new(ep0, init, &buf, &ctrl, &shared);
        state.dispatch(ControlCommand::Next);

        match &state.last_play {
            PlayDirective::Sequential {
                root,
                start_after,
                folder_only,
                ..
            } => {
                assert_eq!(root, &album_dir);
                assert_eq!(start_after.as_ref(), Some(&file));
                assert!(*folder_only);
            }
            other => panic!("expected folder-only Sequential, got {other:?}"),
        }
    }

    #[test]
    fn sequential_pause_then_next_resumes_after_last_started_track_not_decode_ahead() {
        let buf = BoundedBlockStreamBuffer::new(DEFAULT_MAX_BUFFERED_FRAMES);
        let ep0 = buf.current_epoch();
        let root = PathBuf::from(r"C:\Music\Album");
        let init = PlayDirective::Sequential {
            root: root.clone(),
            seq_gen: 1,
            start_after: None,
            folder_only: false,
            skip_count: 0,
        };
        let ctrl = ProducerControl::new(ep0, ProducerDirective::Active(init.clone()));
        let shared = SharedControl::new(root.clone(), "Test DAC");

        let mut state = EngineState::new(ep0, init, &buf, &ctrl, &shared);
        // Consumer actually started T1 (even if producer decoded ahead to T2).
        let t1 = root.join("01.flac");
        state.last_started_track = Some(t1.clone());

        state.dispatch(ControlCommand::Pause);
        assert!(state.is_paused);

        state.dispatch(ControlCommand::Next);
        assert!(!state.is_paused);
        match &state.last_play {
            PlayDirective::Sequential {
                root: r,
                seq_gen,
                start_after,
                folder_only,
                skip_count,
            } => {
                assert_eq!(r, &root);
                assert_ne!(*seq_gen, 1, "must allocate fresh seq_gen to rebuild cursor");
                assert_eq!(start_after.as_ref(), Some(&t1));
                assert!(!*folder_only);
                assert_eq!(*skip_count, 0);
            }
            other => panic!("expected Sequential resume, got {other:?}"),
        }
    }

    #[test]
    fn engine_rejects_device_unc_and_outside_root_play_file_before_opening() {
        let buf = BoundedBlockStreamBuffer::new(DEFAULT_MAX_BUFFERED_FRAMES);
        let ep0 = buf.current_epoch();
        let root = PathBuf::from(r"C:\Music");
        let init = PlayDirective::Random { root: root.clone() };
        let ctrl = ProducerControl::new(ep0, ProducerDirective::Active(init.clone()));
        let shared = SharedControl::new(root.clone(), "Test DAC");
        let pipeline = AudioPipeline::new(UpsamplerPolicy::default()).unwrap();

        let mut state = EngineState::new(ep0, init, &buf, &ctrl, &shared);
        let test_ctx = ProducerCtx {
            pipeline: Arc::new(pipeline),
            ctrl: Arc::clone(&ctrl),
            buf: Arc::clone(&buf),
            shared: Arc::clone(&shared),
            upnp_state: None,
            upnp_state_handle: None,
            capture_transport: None,
            ultimate_ctx: None,
        };

        for bad in [
            PathBuf::from("CONIN$"),
            PathBuf::from(r"\\.\pipe\ap_nonexistent_pipe"),
            PathBuf::from(r"\\attacker.example\share\track.flac"),
            PathBuf::from(r"C:\Music\CON.flac"),
            PathBuf::from(r"C:\Windows\System32\drivers\etc\hosts"),
        ] {
            state.dispatch(ControlCommand::PlayFile(bad.clone()));
            // Must NOT switch last_play to SingleFile or bump epoch.
            assert!(matches!(state.last_play, PlayDirective::Random { .. }));
            assert_eq!(state.active_epoch, ep0);

            // Direct producer-side guard must also reject without blocking on open().
            let mut gapless = GaplessState::default();
            let mut no_backup = None;
            let cancel_none = Arc::new(AtomicBool::new(false));
            let mut prescanner = NextTrackPreScanner::new();
            let (outcome, next_tail, pending_end) = stream_single_track(
                &test_ctx,
                ep0,
                &bad,
                None,
                &cancel_none,
                &mut prescanner,
                PlayModeLabel::SingleFile,
                0.0,
                Vec::new(),
                &mut gapless,
                &mut no_backup,
                false,
            );
            assert!(next_tail.is_none());
            assert!(!pending_end);
            assert!(
                matches!(outcome, TrackStreamOutcome::Failed(ref m) if m.contains("Rejected")),
                "expected rejection for {}, got {outcome:?}",
                bad.display()
            );
        }
    }

    #[test]
    fn stream_single_track_seek_to_exact_end_returns_played_not_failed() {
        use flac_codec::encode::{FlacSampleWriter, Options};
        let root = std::env::temp_dir().join(format!("ap_seek_exact_end_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let flac_path = root.join("one_sec.flac");
        let rate = 44_100u32;
        let samples = vec![1000i32; (rate as usize) * 2];
        {
            let mut w = FlacSampleWriter::create(
                &flac_path,
                Options::default(),
                rate,
                16,
                2,
                Some(samples.len() as u64),
            )
            .unwrap();
            w.write(&samples).unwrap();
            w.finalize().unwrap();
        }

        let buf = BoundedBlockStreamBuffer::new(DEFAULT_MAX_BUFFERED_FRAMES);
        let ep0 = buf.current_epoch();
        let init = PlayDirective::Random { root: root.clone() };
        let ctrl = ProducerControl::new(ep0, ProducerDirective::Active(init));
        let shared = SharedControl::new(root.clone(), "Test DAC");
        let pipeline = AudioPipeline::new(UpsamplerPolicy::default()).unwrap();
        let test_ctx = ProducerCtx {
            pipeline: Arc::new(pipeline),
            ctrl: Arc::clone(&ctrl),
            buf: Arc::clone(&buf),
            shared: Arc::clone(&shared),
            upnp_state: None,
            upnp_state_handle: None,
            capture_transport: None,
            ultimate_ctx: None,
        };

        let mut gapless = GaplessState::default();
        let mut no_backup = None;
        let cancel_none = Arc::new(AtomicBool::new(false));
        let mut prescanner = NextTrackPreScanner::new();
        let (outcome, next_tail, pending_end) = stream_single_track(
            &test_ctx,
            ep0,
            &flac_path,
            None,
            &cancel_none,
            &mut prescanner,
            PlayModeLabel::SingleFile,
            1.0,
            Vec::new(),
            &mut gapless,
            &mut no_backup,
            false,
        );
        let _ = std::fs::remove_dir_all(&root);
        assert!(
            matches!(outcome, TrackStreamOutcome::Played),
            "seeking to exact EOF must return Played (not Failed/Empty), got {outcome:?}"
        );
        assert!(next_tail.is_none());
        assert!(!pending_end);
    }

    #[test]
    fn producer_loop_drains_rew_tail_across_rate_change_and_at_end_of_queue() {
        use flac_codec::encode::{FlacSampleWriter, Options};
        use std::fs::{self, File};
        use std::io::Write as _;

        let root =
            std::env::temp_dir().join(format!("ap_cli_engine_tail_drain_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let ir_dir = root.join("ir");
        let music_dir = root.join("music");
        fs::create_dir_all(&ir_dir).unwrap();
        fs::create_dir_all(&music_dir).unwrap();

        // Write 501-tap stereo IRs for 352.8 kHz and 384 kHz (flush_tail_samples = 500).
        let ir_taps = 501_usize;
        let write_ir = |path: &Path, rate: u32| {
            let mut ir = vec![0.0_f32; ir_taps * 2];
            ir[0] = 0.5;
            ir[1] = 0.5;
            ir[500 * 2] = 0.25;
            ir[500 * 2 + 1] = -0.25;
            let data_bytes = (ir.len() * 4) as u32;
            let mut f = File::create(path).unwrap();
            f.write_all(b"RIFF").unwrap();
            f.write_all(&(36u32 + data_bytes).to_le_bytes()).unwrap();
            f.write_all(b"WAVE").unwrap();
            f.write_all(b"fmt ").unwrap();
            f.write_all(&16u32.to_le_bytes()).unwrap();
            f.write_all(&3u16.to_le_bytes()).unwrap();
            f.write_all(&2u16.to_le_bytes()).unwrap();
            f.write_all(&rate.to_le_bytes()).unwrap();
            f.write_all(&(rate * 8).to_le_bytes()).unwrap();
            f.write_all(&8u16.to_le_bytes()).unwrap();
            f.write_all(&32u16.to_le_bytes()).unwrap();
            f.write_all(b"data").unwrap();
            f.write_all(&data_bytes.to_le_bytes()).unwrap();
            for s in ir {
                f.write_all(&s.to_le_bytes()).unwrap();
            }
        };
        write_ir(&ir_dir.join("ir_352800.wav"), 352_800);
        write_ir(&ir_dir.join("ir_384000.wav"), 384_000);

        // Write Track 1 (44.1 kHz, 400 frames) and Track 2 (48 kHz, 400 frames).
        let n_frames = 400_usize;
        let write_flac = |path: &Path, rate: u32| {
            let mut w =
                FlacSampleWriter::create(path, Options::default(), rate, 16, 2, None).unwrap();
            let samples: Vec<i32> = (0..(n_frames * 2))
                .map(|i| if i % 2 == 0 { 10_000 } else { -10_000 })
                .collect();
            w.write(&samples).unwrap();
            w.finalize().unwrap();
        };
        write_flac(&music_dir.join("01_44k.flac"), 44_100);
        write_flac(&music_dir.join("02_48k.flac"), 48_000);

        let pipeline = AudioPipeline::with_convolution_config(
            UpsamplerPolicy::default(),
            ConvolutionConfig::auto_dir(ir_dir),
        )
        .unwrap();
        let shared = SharedControl::new(music_dir.clone(), "Mock DAC");
        let buf = BoundedBlockStreamBuffer::new(DEFAULT_MAX_BUFFERED_FRAMES);
        let ep = buf.reset_and_flush();
        let ctrl = ProducerControl::new(
            ep,
            ProducerDirective::Active(PlayDirective::Sequential {
                root: music_dir.clone(),
                seq_gen: 1,
                start_after: None,
                folder_only: false,
                skip_count: 0,
            }),
        );

        let p_ctrl = Arc::clone(&ctrl);
        let p_buf = Arc::clone(&buf);
        let p_shared = Arc::clone(&shared);
        let handle = thread::spawn(move || producer_loop(pipeline, p_ctrl, p_buf, p_shared));

        let mut track_counts: Vec<(u32, usize)> = Vec::new();
        let mut saw_end_of_queue = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            match buf.pop_for_epoch_timeout(ep, Duration::from_millis(50)) {
                Some(StreamEvent::TrackStart { report, .. }) => {
                    let rate = report.output_rate_hz;
                    let mut frames = 0_usize;
                    loop {
                        match buf.try_pop_track_pcm_block_with_peak(ep).0 {
                            PopBlockResult::Block(b) => {
                                assert_eq!(b.sample_rate_hz, rate);
                                frames += b.frames.len();
                            }
                            PopBlockResult::Underrun => thread::sleep(Duration::from_millis(2)),
                            PopBlockResult::TrackEnd | PopBlockResult::StaleOrClosed => break,
                        }
                    }
                    track_counts.push((rate, frames));
                }
                Some(StreamEvent::EndOfQueue(_)) => {
                    saw_end_of_queue = true;
                    break;
                }
                Some(StreamEvent::FatalError(err)) => panic!("unexpected FatalError: {err}"),
                _ => {}
            }
        }

        buf.close();
        ctrl.set(ep + 1, ProducerDirective::Shutdown);
        handle.join().unwrap();
        let _ = fs::remove_dir_all(&root);

        // Review #6 #13: full zero-input FIR decay adds `m_half * ratio = 317 * 8 = 2536` samples
        // for `gauss-long-lp` at 8x when draining unconsumed carryover across rate changes / EOF.
        let expected_full = n_frames * 8 + 317 * 8 + (ir_taps - 1);
        assert!(
            saw_end_of_queue,
            "expected EndOfQueue after 2 sequential tracks"
        );
        assert_eq!(
            track_counts,
            vec![(352_800, expected_full), (384_000, expected_full),],
            "both rate-change track and final end-of-queue track must preserve full N*8 + FIR decay + flush_tail"
        );
    }

    #[test]
    fn producer_loop_drains_rew_tail_when_same_rate_next_track_is_corrupt_or_zero_frame() {
        // Review #3 Findings #3 & #17:
        // Valid 44.1k Track 1 followed by (a) a same-rate 44.1k FLAC with valid STREAMINFO whose
        // first audio frame is corrupt, then (b) a same-rate 44.1k 0-frame FLAC, then (c) valid
        // Track 4. Track 1 MUST NOT lose its REW convolution tail when Track 2 fails on block 1!
        use flac_codec::encode::{FlacSampleWriter, Options};
        use std::fs::{self, File};
        use std::io::Write as _;

        let root = std::env::temp_dir().join(format!(
            "ap_cli_engine_corrupt_handoff_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let ir_dir = root.join("ir");
        let music_dir = root.join("music");
        fs::create_dir_all(&ir_dir).unwrap();
        fs::create_dir_all(&music_dir).unwrap();

        let ir_taps = 501_usize;
        {
            let mut ir = vec![0.0_f32; ir_taps * 2];
            ir[0] = 0.5;
            ir[1] = 0.5;
            ir[500 * 2] = 0.25;
            ir[500 * 2 + 1] = -0.25;
            let data_bytes = (ir.len() * 4) as u32;
            let mut f = File::create(ir_dir.join("ir_352800.wav")).unwrap();
            f.write_all(b"RIFF").unwrap();
            f.write_all(&(36u32 + data_bytes).to_le_bytes()).unwrap();
            f.write_all(b"WAVE").unwrap();
            f.write_all(b"fmt ").unwrap();
            f.write_all(&16u32.to_le_bytes()).unwrap();
            f.write_all(&3u16.to_le_bytes()).unwrap();
            f.write_all(&2u16.to_le_bytes()).unwrap();
            f.write_all(&352_800u32.to_le_bytes()).unwrap();
            f.write_all(&(352_800u32 * 8).to_le_bytes()).unwrap();
            f.write_all(&8u16.to_le_bytes()).unwrap();
            f.write_all(&32u16.to_le_bytes()).unwrap();
            f.write_all(b"data").unwrap();
            f.write_all(&data_bytes.to_le_bytes()).unwrap();
            for s in ir {
                f.write_all(&s.to_le_bytes()).unwrap();
            }
        }

        let n_frames = 400_usize;
        let write_flac = |path: &Path, frames: usize| {
            let mut w =
                FlacSampleWriter::create(path, Options::default(), 44_100, 16, 2, None).unwrap();
            if frames > 0 {
                let samples: Vec<i32> = (0..(frames * 2))
                    .map(|i| if i % 2 == 0 { 12_000 } else { -12_000 })
                    .collect();
                w.write(&samples).unwrap();
            }
            w.finalize().unwrap();
        };

        let f01 = music_dir.join("01_good.flac");
        let f02 = music_dir.join("02_corrupt_first_block.flac");
        let f03 = music_dir.join("03_zero_frame.flac");
        let f04 = music_dir.join("04_good.flac");
        write_flac(&f01, n_frames);

        // Build 02 with a valid 44.1k STREAMINFO header (so FlacBlockReader::open succeeds!)
        // followed by corrupt audio frame bytes (so the very first read_next_block returns Err!).
        write_flac(&f02, 64);
        {
            let mut bytes = fs::read(&f02).unwrap();
            // Locate end of metadata blocks (after 4-byte "fLaC" + metadata blocks).
            let mut pos = 4_usize;
            loop {
                let header = bytes[pos];
                let is_last = (header & 0x80) != 0;
                let len = ((bytes[pos + 1] as usize) << 16)
                    | ((bytes[pos + 2] as usize) << 8)
                    | (bytes[pos + 3] as usize);
                pos += 4 + len;
                if is_last || pos >= bytes.len() {
                    break;
                }
            }
            assert!(
                pos < bytes.len(),
                "expected audio frame payload after metadata"
            );
            for b in &mut bytes[pos..] {
                *b = 0xAA; // invalid FLAC frame sync -> immediate first-block decode error
            }
            fs::write(&f02, &bytes).unwrap();
        }
        // Verify f02 opens cleanly (proving the test actually hits post-open first-block error!).
        assert!(
            FlacBlockReader::open(&f02).is_ok(),
            "02_corrupt_first_block.flac must have valid STREAMINFO so open() succeeds"
        );

        // Build 03 as a valid 0-frame 44.1 kHz FLAC (valid STREAMINFO with total_samples = 0 and no audio frames).
        write_flac(&f03, 64);
        {
            let mut bytes = fs::read(&f03).unwrap();
            let mut pos = 4_usize;
            loop {
                let header = bytes[pos];
                let is_last = (header & 0x80) != 0;
                let len = ((bytes[pos + 1] as usize) << 16)
                    | ((bytes[pos + 2] as usize) << 8)
                    | (bytes[pos + 3] as usize);
                pos += 4 + len;
                if is_last || pos >= bytes.len() {
                    break;
                }
            }
            bytes.truncate(pos);
            bytes[21] &= 0xF0;
            bytes[22] = 0;
            bytes[23] = 0;
            bytes[24] = 0;
            bytes[25] = 0;
            fs::write(&f03, &bytes).unwrap();
        }
        assert!(
            FlacBlockReader::open(&f03).is_ok(),
            "03_zero_frame.flac must open cleanly as a 0-frame FLAC"
        );

        write_flac(&f04, n_frames);

        let pipeline = AudioPipeline::with_convolution_config(
            UpsamplerPolicy::default(),
            ConvolutionConfig::auto_dir(ir_dir),
        )
        .unwrap();
        let shared = SharedControl::new(music_dir.clone(), "Mock DAC");
        let buf = BoundedBlockStreamBuffer::new(DEFAULT_MAX_BUFFERED_FRAMES);
        let ep = buf.reset_and_flush();
        let ctrl = ProducerControl::new(
            ep,
            ProducerDirective::Active(PlayDirective::Sequential {
                root: music_dir.clone(),
                seq_gen: 1,
                start_after: None,
                folder_only: false,
                skip_count: 0,
            }),
        );

        let p_ctrl = Arc::clone(&ctrl);
        let p_buf = Arc::clone(&buf);
        let p_shared = Arc::clone(&shared);
        let handle = thread::spawn(move || producer_loop(pipeline, p_ctrl, p_buf, p_shared));

        let mut track_counts: Vec<(PathBuf, usize, bool)> = Vec::new();
        let mut saw_end_of_queue = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            match buf.pop_for_epoch_timeout(ep, Duration::from_millis(50)) {
                Some(StreamEvent::TrackStart {
                    path,
                    had_gapless_carryover,
                    ..
                }) => {
                    let mut frames = 0_usize;
                    loop {
                        match buf.try_pop_track_pcm_block_with_peak(ep).0 {
                            PopBlockResult::Block(b) => frames += b.frames.len(),
                            PopBlockResult::Underrun => thread::sleep(Duration::from_millis(2)),
                            PopBlockResult::TrackEnd | PopBlockResult::StaleOrClosed => break,
                        }
                    }
                    track_counts.push((path, frames, had_gapless_carryover));
                }
                Some(StreamEvent::EndOfQueue(_)) => {
                    saw_end_of_queue = true;
                    break;
                }
                Some(StreamEvent::FatalError(err)) => panic!("unexpected FatalError: {err}"),
                _ => {}
            }
        }

        buf.close();
        ctrl.set(ep + 1, ProducerDirective::Shutdown);
        handle.join().unwrap();
        let _ = fs::remove_dir_all(&root);

        let expected_full = n_frames * 8 + 317 * 8 + (ir_taps - 1);
        assert!(saw_end_of_queue);
        assert_eq!(
            track_counts,
            vec![(f01, expected_full, false), (f04, expected_full, false),],
            "Track 1 MUST keep its full N*8 + FIR decay + REW flush_tail when same-rate Track 2 fails on block 1"
        );
    }

    #[test]
    fn next_before_first_track_starts_skips_track_one_in_play_sequential() {
        // Review #3 Finding #20: clicking Next right after PlaySequential before Track 1 starts
        // must skip Track 1 in both Case A (TrackStart(01) already queued) and Case B (still opening).
        let buf = BoundedBlockStreamBuffer::new(DEFAULT_MAX_BUFFERED_FRAMES);
        let root = PathBuf::from(r"C:\Music\Album");
        let f01 = root.join("01.flac");
        let f02 = root.join("02.flac");
        let ep0 = buf.current_epoch();
        let init = PlayDirective::Random { root: root.clone() };
        let ctrl = ProducerControl::new(ep0, ProducerDirective::Active(init.clone()));
        let shared = SharedControl::new(root.clone(), "Test DAC");
        let mut state = EngineState::new(ep0, init, &buf, &ctrl, &shared);

        // Case B: PlaySequential(root), buffer empty (producer still opening 01.flac), user clicks Next.
        state.dispatch(ControlCommand::PlaySequential(root.clone()));
        state.dispatch(ControlCommand::Next);
        match &state.last_play {
            PlayDirective::Sequential {
                start_after,
                skip_count,
                ..
            } => {
                assert_eq!(*start_after, None);
                assert_eq!(
                    *skip_count, 1,
                    "Next before Track 1 starts must restart with skip_count=1 to skip Track 1"
                );
            }
            other => panic!("expected Sequential, got {other:?}"),
        }

        // Case A: PlaySequential(root), TrackStart(01) + TrackStart(02) buffered before Track 1 starts,
        // user clicks Next -> must pop TrackStart(01) and land on TrackStart(02)!
        state.dispatch(ControlCommand::PlaySequential(root.clone()));
        let ep = state.active_epoch;
        let dummy_report = AudioPipeline::new(UpsamplerPolicy::default())
            .unwrap()
            .start_track(
                audiophile_player_core::format::StreamSpec {
                    sample_rate_hz: 44_100,
                    bits_per_sample: 16,
                    channels: 2,
                },
                &audiophile_player_core::headroom::TrackPeakMetadata::default(),
                false,
            )
            .unwrap()
            .report()
            .clone();
        assert!(buf.push_for_epoch(
            ep,
            StreamEvent::TrackStart {
                path: f01.clone(),
                upnp_uri: None,
                upnp_next_gen: None,
                upnp_transport_gen: None,
                mode_label: PlayModeLabel::Sequential,
                report: dummy_report.clone(),
                total_duration_s: Some(1.0),
                position_offset_s: 0.0,
                had_gapless_carryover: false,
                track_meta: None,
                upcoming_tracks: Vec::new(),
            }
        ));
        assert!(buf.push_for_epoch(ep, StreamEvent::TrackEnd));
        assert!(buf.push_for_epoch(
            ep,
            StreamEvent::TrackStart {
                path: f02.clone(),
                upnp_uri: None,
                upnp_next_gen: None,
                upnp_transport_gen: None,
                mode_label: PlayModeLabel::Sequential,
                report: dummy_report,
                total_duration_s: Some(1.0),
                position_offset_s: 0.0,
                had_gapless_carryover: false,
                track_meta: None,
                upcoming_tracks: Vec::new(),
            }
        ));

        state.dispatch(ControlCommand::Next);
        match buf.pop_for_epoch_timeout(state.active_epoch, Duration::from_millis(20)) {
            Some(StreamEvent::TrackStart { path, .. }) => {
                assert_eq!(
                    path, f02,
                    "Next before Track 1 started must advance directly to 02.flac"
                );
            }
            other => panic!("expected TrackStart(02.flac), got {other:?}"),
        }
    }

    #[test]
    fn next_during_prebuffer_after_natural_end_does_not_double_skip_and_mid_track_skip_drops_baked_carryover()
     {
        // Review #3 Findings #21 & #27.
        let buf = BoundedBlockStreamBuffer::new(DEFAULT_MAX_BUFFERED_FRAMES);
        let root = PathBuf::from(r"C:\Music\Album");
        let f01 = root.join("01.flac");
        let f02 = root.join("02.flac");
        let ep0 = buf.current_epoch();
        let init = PlayDirective::Sequential {
            root: root.clone(),
            seq_gen: 1,
            start_after: None,
            folder_only: false,
            skip_count: 0,
        };
        let ctrl = ProducerControl::new(ep0, ProducerDirective::Active(init.clone()));
        let shared = SharedControl::new(root.clone(), "Test DAC");
        let mut state = EngineState::new(ep0, init, &buf, &ctrl, &shared);

        let dummy_report = AudioPipeline::new(UpsamplerPolicy::default())
            .unwrap()
            .start_track(
                audiophile_player_core::format::StreamSpec {
                    sample_rate_hz: 44_100,
                    bits_per_sample: 16,
                    channels: 2,
                },
                &audiophile_player_core::headroom::TrackPeakMetadata::default(),
                false,
            )
            .unwrap()
            .report()
            .clone();

        // 1. Track 01 played and ended naturally -> state has anchor=01, just_skipped_track=false.
        state.record_anchor(f01.clone());
        state.just_skipped_track = false;

        // TrackStart(02) was popped and entered prebuffer; user clicks Next (meaning skip 01).
        // Re-queuing TrackStart(02) via push_front_for_epoch + dispatch(Next) must keep 02 (NOT skip to 03!).
        assert!(buf.push_front_for_epoch(
            state.active_epoch,
            StreamEvent::TrackStart {
                path: f02.clone(),
                upnp_uri: None,
                upnp_next_gen: None,
                upnp_transport_gen: None,
                mode_label: PlayModeLabel::Sequential,
                report: dummy_report.clone(),
                total_duration_s: Some(1.0),
                position_offset_s: 0.0,
                had_gapless_carryover: true,
                track_meta: None,
                upcoming_tracks: Vec::new(),
            }
        ));
        state.dispatch(ControlCommand::Next);
        match buf.pop_for_epoch_timeout(state.active_epoch, Duration::from_millis(20)) {
            Some(StreamEvent::TrackStart { path, .. }) => {
                assert_eq!(
                    path, f02,
                    "Next after natural EOF during prebuffer must NOT double-skip 02.flac"
                );
            }
            other => panic!("expected retained TrackStart(02.flac), got {other:?}"),
        }

        // 2. Mid-track skip during Track 01 when Track 02 is already buffered WITH baked gapless
        // carryover from Track 01's ending (Review #3 Finding #21): must FLUSH instead of reusing
        // so Track 02 restarts cleanly without Track 01's skipped ending decay!
        state.record_anchor(f01);
        state.just_skipped_track = false;
        let ep_before = state.active_epoch;
        assert!(buf.push_for_epoch(
            ep_before,
            StreamEvent::PcmBlock(audiophile_player_core::buffer::InterleavedInt32Buffer {
                sample_rate_hz: 352_800,
                frames: vec![[1, -1]; 128],
            })
        ));
        assert!(buf.push_for_epoch(ep_before, StreamEvent::TrackEnd));
        assert!(buf.push_for_epoch(
            ep_before,
            StreamEvent::TrackStart {
                path: f02,
                upnp_uri: None,
                upnp_next_gen: None,
                upnp_transport_gen: None,
                mode_label: PlayModeLabel::Sequential,
                report: dummy_report,
                total_duration_s: Some(1.0),
                position_offset_s: 0.0,
                had_gapless_carryover: true,
                track_meta: None,
                upcoming_tracks: Vec::new(),
            }
        ));
        state.dispatch(ControlCommand::Next);
        assert_ne!(
            state.active_epoch, ep_before,
            "mid-track Next must flush gapless-carryover-tainted next track instead of reusing it"
        );
        match &state.last_play {
            PlayDirective::Sequential {
                start_after,
                skip_count,
                ..
            } => {
                assert_eq!(start_after.as_ref(), Some(&root.join("01.flac")));
                assert_eq!(
                    *skip_count, 0,
                    "fresh restart plays 02.flac cleanly without 01's tail"
                );
            }
            other => panic!("expected Sequential restart after 01.flac, got {other:?}"),
        }
    }

    #[test]
    fn teardown_player_resources_releases_http_and_sink_before_producer_join() {
        // Review #4 Finding #19 & Review #5 Finding #22: deterministic condvar-synchronized
        // teardown order test verifying HTTP + UPnP close before sink drop before producer join.
        use std::net::{Ipv4Addr, SocketAddr, TcpStream};

        let dir =
            std::env::temp_dir().join(format!("ap_cli_teardown_order_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);

        let shared = SharedControl::new(dir.clone(), "Mock DAC");
        // Bind isolated ports outside ControlServer's default range (8085..=8199),
        // DEFAULT_UPNP_PORT_START..=END (49152..=49250), and Windows' dynamic ephemeral range
        // (49152..=65535) so parallel sibling tests cannot immediately steal a just-closed port
        // before `MockSink::drop` probes it.
        let (server, port) = (39000u16..=39499)
            .find_map(|p| {
                ControlServer::start(shared.clone(), Some(p))
                    .ok()
                    .map(|s| (s, p))
            })
            .expect("bind isolated HTTP port for teardown test");
        let (upnp_srv, upnp_port) = (39500u16..=39999)
            .find_map(|p| {
                UpnpRendererServer::start(
                    shared.clone(),
                    UpnpRendererConfig {
                        friendly_name: "Teardown Test Renderer".to_string(),
                        port: Some(p),
                        bind_ip: Some(Ipv4Addr::LOCALHOST),
                        enable_ssdp: false,
                    },
                )
                .ok()
                .map(|s| (s, p))
            })
            .expect("bind isolated UPnP port for teardown test");

        let log = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let sink_dropped_gate = Arc::new((Mutex::new(false), Condvar::new()));

        struct MockSink {
            log: Arc<Mutex<Vec<&'static str>>>,
            gate: Arc<(Mutex<bool>, Condvar)>,
            http_port: u16,
            upnp_port: u16,
        }
        impl Drop for MockSink {
            fn drop(&mut self) {
                // Verify HTTP and UPnP servers are ALREADY shut down before sink drops.
                let http_closed = TcpStream::connect_timeout(
                    &SocketAddr::from(([127, 0, 0, 1], self.http_port)),
                    Duration::from_millis(200),
                )
                .is_err();
                assert!(
                    http_closed,
                    "HTTP server must already be shut down before dropping the audio sink"
                );
                let upnp_closed = TcpStream::connect_timeout(
                    &SocketAddr::from(([127, 0, 0, 1], self.upnp_port)),
                    Duration::from_millis(200),
                )
                .is_err();
                assert!(
                    upnp_closed,
                    "UPnP server must already be shut down before dropping the audio sink"
                );
                self.log.lock().unwrap().push("http_and_upnp_closed");
                self.log.lock().unwrap().push("sink_dropped");
                let (lock, cv) = &*self.gate;
                *lock.lock().unwrap() = true;
                cv.notify_all();
            }
        }

        let buf = BoundedBlockStreamBuffer::new(DEFAULT_MAX_BUFFERED_FRAMES);
        let ep = buf.current_epoch();
        // Start paused so the mock producer blocks cleanly at 0% CPU inside `wait_active()`
        // until teardown publishes `Shutdown` (zero busy-spin).
        let prod_ctrl = ProducerControl::new(ep, ProducerDirective::Paused);
        let controller = ShutdownController::new();
        controller.trigger(ShutdownSignal::CtrlC);

        let log_prod = Arc::clone(&log);
        let gate_prod = Arc::clone(&sink_dropped_gate);
        let prod_ctrl_bg = Arc::clone(&prod_ctrl);
        let producer = thread::spawn(move || {
            // Blocks cleanly in Condvar::wait until teardown publishes Shutdown.
            assert!(prod_ctrl_bg.wait_active().is_none());
            // Wait deterministically until MockSink::drop has fired (proves teardown drops sink
            // BEFORE joining the producer thread, with zero sleep race).
            let (lock, cv) = &*gate_prod;
            let mut dropped = lock.lock().unwrap();
            while !*dropped {
                let (g, timeout) = cv.wait_timeout(dropped, Duration::from_secs(2)).unwrap();
                dropped = g;
                assert!(
                    !timeout.timed_out(),
                    "sink was NOT dropped before producer join!"
                );
            }
            log_prod.lock().unwrap().push("producer_exited");
        });

        let joined = teardown_player_resources_with_upnp(
            &buf,
            &prod_ctrl,
            ep,
            server,
            Some(upnp_srv),
            MockSink {
                log: Arc::clone(&log),
                gate: Arc::clone(&sink_dropped_gate),
                http_port: port,
                upnp_port,
            },
            producer,
            &controller,
            Duration::from_secs(2),
            Duration::from_secs(1),
        );

        let _ = std::fs::remove_dir_all(&dir);
        assert!(joined, "producer thread should join cleanly on teardown");
        assert_eq!(
            *log.lock().unwrap(),
            vec!["http_and_upnp_closed", "sink_dropped", "producer_exited"],
            "teardown must close HTTP + UPnP, then drop sink, then join producer"
        );
    }

    #[test]
    fn producer_loop_preserves_rew_tail_when_next_track_has_short_valid_prefix_then_corrupts_under_64k_ir()
     {
        // Review #4 Finding #2 (MEDIUM):
        // With a 65,536-tap REW IR (active_taps > 32768 -> UPOLS block_size = 65536), Track A
        // (44.1 kHz) hands off its REW reverb tail to Track B (44.1 kHz) whose first FLAC frame
        // (4096 frames -> ~32,768 upsampled < 65,536 -> 0 PCM emitted!) is valid, followed by
        // mid-stream corruption causing block 2 to error. Track A's full REW reverb tail MUST
        // still be flushed onto Track A before TrackEnd(A), and Track B MUST NOT open TrackStart!
        use flac_codec::encode::{FlacSampleWriter, Options};
        use std::fs::{self, File};
        use std::io::Write as _;

        let root = std::env::temp_dir().join(format!(
            "ap_cli_short_prefix_corrupt_64k_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let ir_dir = root.join("ir");
        let music_dir = root.join("music");
        fs::create_dir_all(&ir_dir).unwrap();
        fs::create_dir_all(&music_dir).unwrap();

        // 40,000-tap stereo 352.8 kHz IR (> 32,768 -> UPOLS block_size = 65,536!) with a strong
        // echo at tap 35,000 so Track A's REW reverb tail clearly extends ~35k samples past Track A.
        let ir_taps = 40_000_usize;
        let mut ir = vec![0.0_f32; ir_taps * 2];
        ir[0] = 0.5;
        ir[1] = 0.5;
        ir[35_000 * 2] = 0.35;
        ir[35_000 * 2 + 1] = -0.35;
        let data_bytes = (ir.len() * 4) as u32;
        {
            let mut f = File::create(ir_dir.join("ir_352800.wav")).unwrap();
            f.write_all(b"RIFF").unwrap();
            f.write_all(&(36u32 + data_bytes).to_le_bytes()).unwrap();
            f.write_all(b"WAVE").unwrap();
            f.write_all(b"fmt ").unwrap();
            f.write_all(&16u32.to_le_bytes()).unwrap();
            f.write_all(&3u16.to_le_bytes()).unwrap();
            f.write_all(&2u16.to_le_bytes()).unwrap();
            f.write_all(&352_800u32.to_le_bytes()).unwrap();
            f.write_all(&(352_800u32 * 8).to_le_bytes()).unwrap();
            f.write_all(&8u16.to_le_bytes()).unwrap();
            f.write_all(&32u16.to_le_bytes()).unwrap();
            f.write_all(b"data").unwrap();
            f.write_all(&data_bytes.to_le_bytes()).unwrap();
            for s in ir {
                f.write_all(&s.to_le_bytes()).unwrap();
            }
        }

        let write_flac = |path: &Path, frames: usize, amp: i32| {
            let mut w = FlacSampleWriter::create(
                path,
                Options::default(),
                44_100,
                16,
                2,
                Some((frames * 2) as u64),
            )
            .unwrap();
            let samples: Vec<i32> = (0..(frames * 2))
                .map(|i| if i % 2 == 0 { amp } else { -amp })
                .collect();
            w.write(&samples).unwrap();
            w.finalize().unwrap();
        };

        // 01_a.flac: valid 44.1 kHz track (10,000 frames = 80,000 upsampled > 65,536).
        let n_a = 10_000_usize;
        write_flac(&music_dir.join("01_a.flac"), n_a, 14_000);

        // 02_b_prefix_corrupt.flac: write 8192 frames (two 4096-frame FLAC blocks) then corrupt
        // the second half of the file so frame 1 (~4096 frames -> 32,768 upsampled < 65,536)
        // decodes cleanly and frame 2 errors!
        let b_path = music_dir.join("02_b_prefix_corrupt.flac");
        write_flac(&b_path, 8_192, 500);
        {
            let mut bytes = fs::read(&b_path).unwrap();
            let mid = (bytes.len() * 2) / 3;
            for b in &mut bytes[mid..] {
                *b ^= 0xA5;
            }
            fs::write(&b_path, &bytes).unwrap();
        }

        let pipeline = AudioPipeline::with_convolution_config(
            UpsamplerPolicy::default(),
            ConvolutionConfig::auto_dir(ir_dir),
        )
        .unwrap();
        let shared = SharedControl::new(music_dir.clone(), "Mock DAC");
        let buf = BoundedBlockStreamBuffer::new(DEFAULT_MAX_BUFFERED_FRAMES);
        let ep = buf.reset_and_flush();
        let ctrl = ProducerControl::new(
            ep,
            ProducerDirective::Active(PlayDirective::Sequential {
                root: music_dir.clone(),
                seq_gen: 1,
                start_after: None,
                folder_only: false,
                skip_count: 0,
            }),
        );

        let p_ctrl = Arc::clone(&ctrl);
        let p_buf = Arc::clone(&buf);
        let p_shared = Arc::clone(&shared);
        let handle = thread::spawn(move || producer_loop(pipeline, p_ctrl, p_buf, p_shared));

        let mut started_paths: Vec<PathBuf> = Vec::new();
        let mut track_a_frames: Vec<[i32; 2]> = Vec::new();
        let mut saw_end_of_queue = false;
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            match buf.pop_for_epoch_timeout(ep, Duration::from_millis(50)) {
                Some(StreamEvent::TrackStart { path, .. }) => {
                    started_paths.push(path);
                    loop {
                        match buf.try_pop_track_pcm_block_with_peak(ep).0 {
                            PopBlockResult::Block(b) => {
                                if started_paths.len() == 1 {
                                    track_a_frames.extend_from_slice(&b.frames);
                                }
                            }
                            PopBlockResult::Underrun => thread::sleep(Duration::from_millis(2)),
                            PopBlockResult::TrackEnd | PopBlockResult::StaleOrClosed => break,
                        }
                    }
                }
                Some(StreamEvent::EndOfQueue(_)) => {
                    saw_end_of_queue = true;
                    break;
                }
                Some(StreamEvent::FatalError(err)) => panic!("unexpected FatalError: {err}"),
                _ => {}
            }
        }

        buf.close();
        ctrl.set(ep + 1, ProducerDirective::Shutdown);
        handle.join().unwrap();
        let _ = fs::remove_dir_all(&root);

        assert!(
            saw_end_of_queue,
            "expected EndOfQueue after corrupt Track B"
        );
        assert_eq!(
            started_paths.len(),
            1,
            "corrupt pre-PCM Track B must NOT emit TrackStart: {started_paths:?}"
        );
        // Track A produced n_a * 8 = 80,000 main frames + ~35,000-tap echo tail -> MUST exceed
        // 80,000 + 30,000 frames and contain non-zero echo energy in the tail!
        assert!(
            track_a_frames.len() >= n_a * 8 + 30_000,
            "Track A REW tail was lost after Track B's short valid prefix errored! got {} frames",
            track_a_frames.len()
        );
        let echo_tail_energy: i64 = track_a_frames[(n_a * 8 + 10_000)..(n_a * 8 + 30_000)]
            .iter()
            .map(|f| i64::from(f[0]).abs())
            .sum();
        assert!(
            echo_tail_energy > 0,
            "Track A REW echo tail energy must be preserved across Track B post-handoff failure"
        );
    }

    #[test]
    fn convolver_only_handoff_without_rew_keeps_clean_carryover_flag_for_zero_ms_next() {
        // Review #4 Finding #14: with REW off (default), 44.1k -> 88.2k uses ConvolverOnlyHandoff
        // which drains all upsampler history onto A and attaches NOTHING to B. TrackStart(B) MUST
        // have `had_gapless_carryover == false` so mid-track Next on A reuses B without flushing!
        use flac_codec::encode::{FlacSampleWriter, Options};
        use std::fs;

        let root =
            std::env::temp_dir().join(format!("ap_cli_conv_only_no_rew_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        let write_flac = |path: &Path, rate: u32, frames: usize| {
            let mut w =
                FlacSampleWriter::create(path, Options::default(), rate, 16, 2, None).unwrap();
            let samples = vec![4_000_i32; frames * 2];
            w.write(&samples).unwrap();
            w.finalize().unwrap();
        };
        write_flac(&root.join("01_44k.flac"), 44_100, 512);
        write_flac(&root.join("02_88k.flac"), 88_200, 512);

        let pipeline = AudioPipeline::new(UpsamplerPolicy::default()).unwrap();
        let shared = SharedControl::new(root.clone(), "Mock DAC");
        let buf = BoundedBlockStreamBuffer::new(DEFAULT_MAX_BUFFERED_FRAMES);
        let ep = buf.reset_and_flush();
        let ctrl = ProducerControl::new(
            ep,
            ProducerDirective::Active(PlayDirective::Sequential {
                root: root.clone(),
                seq_gen: 1,
                start_after: None,
                folder_only: false,
                skip_count: 0,
            }),
        );

        let p_ctrl = Arc::clone(&ctrl);
        let p_buf = Arc::clone(&buf);
        let p_shared = Arc::clone(&shared);
        let handle = thread::spawn(move || producer_loop(pipeline, p_ctrl, p_buf, p_shared));

        let mut starts: Vec<(PathBuf, bool)> = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && starts.len() < 2 {
            match buf.pop_for_epoch_timeout(ep, Duration::from_millis(50)) {
                Some(StreamEvent::TrackStart {
                    path,
                    had_gapless_carryover,
                    ..
                }) => {
                    starts.push((path, had_gapless_carryover));
                    loop {
                        match buf.try_pop_track_pcm_block_with_peak(ep).0 {
                            PopBlockResult::Block(_) => {}
                            PopBlockResult::Underrun => thread::sleep(Duration::from_millis(2)),
                            PopBlockResult::TrackEnd | PopBlockResult::StaleOrClosed => break,
                        }
                    }
                }
                Some(StreamEvent::EndOfQueue(_)) => break,
                _ => {}
            }
        }

        buf.close();
        ctrl.set(ep + 1, ProducerDirective::Shutdown);
        handle.join().unwrap();
        let _ = fs::remove_dir_all(&root);

        assert_eq!(starts.len(), 2);
        assert!(
            !starts[1].1,
            "44.1k->88.2k ConvolverOnlyHandoff with REW off must NOT set had_gapless_carryover=true on Track B"
        );
    }

    #[test]
    fn consumer_step_handles_prebuffer_requeue_and_resumes_interrupted_track_on_rejected_playfile()
    {
        // Review #4 Findings #15 & #20: exercise REAL `step_consumer_once` with a mock sink to
        // verify:
        // 1. Next arriving during TrackStart prebuffer after natural Track 1 EOF re-queues
        //    TrackStart(02) and plays 02 (no double-skip to 03).
        // 2. A rejected TOCTOU PlayFile interrupting an active track resumes playing that track's
        //    remaining PCM blocks instead of discarding them as orphans and jumping to Track 2!
        let root =
            std::env::temp_dir().join(format!("ap_cli_consumer_step_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&root);
        let f01 = root.join("01.flac");
        let f02 = root.join("02.flac");

        let dummy_report = AudioPipeline::new(UpsamplerPolicy::default())
            .unwrap()
            .start_track(
                audiophile_player_core::format::StreamSpec {
                    sample_rate_hz: 44_100,
                    bits_per_sample: 16,
                    channels: 2,
                },
                &audiophile_player_core::headroom::TrackPeakMetadata::default(),
                false,
            )
            .unwrap()
            .report()
            .clone();

        struct MockBlockSink {
            stop_flag: Arc<AtomicBool>,
            /// Optional command injected on first block pull to simulate mid-track interruption.
            inject_once: Option<(Arc<SharedControl>, ControlCommand)>,
            frames_consumed_per_call: Vec<usize>,
        }
        impl BlockStreamAudioSink for MockBlockSink {
            fn play_block_stream<F>(
                &mut self,
                sample_rate_hz: u32,
                wire_format: DacWireFormat,
                mut next_block: F,
            ) -> Result<PlaybackStats, OutputError>
            where
                F: FnMut() -> audiophile_player_output_win::wdm_ks::StreamBlock,
            {
                let mut frames = 0usize;
                loop {
                    if self.stop_flag.load(Ordering::SeqCst) {
                        break;
                    }
                    match next_block() {
                        audiophile_player_output_win::wdm_ks::StreamBlock::Ready(b) => {
                            frames += b.frames.len();
                            if let Some((shared, cmd)) = self.inject_once.take() {
                                shared.submit_command(cmd);
                                break;
                            }
                        }
                        audiophile_player_output_win::wdm_ks::StreamBlock::Underrun => break,
                        audiophile_player_output_win::wdm_ks::StreamBlock::EndOfTrack => break,
                    }
                }
                self.frames_consumed_per_call.push(frames);
                Ok(PlaybackStats {
                    device_name: "Mock DAC".to_string(),
                    sample_rate_hz,
                    wire_format,
                    frames_played: frames,
                    wavert_buffer_bytes: 0,
                    notifications: 1,
                    mmcss_pro_audio: false,
                    underrun_halves: 0,
                    ..PlaybackStats::default()
                })
            }
        }

        // Part 1 (Finding #15): Next arrives during TrackStart(02) prebuffer after natural Track 01 EOF.
        let buf = BoundedBlockStreamBuffer::new(DEFAULT_MAX_BUFFERED_FRAMES);
        let ep0 = buf.current_epoch();
        let init = PlayDirective::Sequential {
            root: root.clone(),
            seq_gen: 1,
            start_after: None,
            folder_only: false,
            skip_count: 0,
        };
        let prod_ctrl = ProducerControl::new(ep0, ProducerDirective::Active(init.clone()));
        let shared = SharedControl::new(root.clone(), "Mock DAC");
        let stop_flag = Arc::new(AtomicBool::new(false));
        shared.attach_sink_stop_flag(Arc::clone(&stop_flag));
        let controller = ShutdownController::new();
        let mut state = EngineState::new(ep0, init, &buf, &prod_ctrl, &shared);
        state.record_anchor(f01.clone());
        state.just_skipped_track = false;

        // Push TrackStart(02) with only 64 frames (below 2 s prebuffer watermark, no TrackEnd yet)
        // so `step_consumer_once` enters the real prebuffer loop at lines 546-577.
        assert!(buf.push_for_epoch(
            ep0,
            StreamEvent::TrackStart {
                path: f02.clone(),
                upnp_uri: None,
                upnp_next_gen: None,
                upnp_transport_gen: None,
                mode_label: PlayModeLabel::Sequential,
                report: dummy_report.clone(),
                total_duration_s: Some(5.0),
                position_offset_s: 0.0,
                had_gapless_carryover: true,
                track_meta: None,
                upcoming_tracks: Vec::new(),
            }
        ));
        assert!(buf.push_for_epoch(
            ep0,
            StreamEvent::PcmBlock(audiophile_player_core::buffer::InterleavedInt32Buffer {
                sample_rate_hz: 352_800,
                frames: vec![[1, -1]; 64],
            })
        ));
        let shared_bg = shared.clone();
        let injector = thread::spawn(move || {
            thread::sleep(Duration::from_millis(25));
            shared_bg.submit_command(ControlCommand::Next);
        });
        let mut mock_sink = MockBlockSink {
            stop_flag: Arc::clone(&stop_flag),
            inject_once: None,
            frames_consumed_per_call: Vec::new(),
        };
        assert_eq!(
            step_consumer_once(
                &mut state,
                &buf,
                &shared,
                &controller,
                None,
                &stop_flag,
                &mut mock_sink,
                || false,
            ),
            ConsumerStepResult::Continue
        );
        injector.join().unwrap();
        // TrackStart(02) must have been re-queued and retained (NOT double-skipped!).
        assert!(mock_sink.frames_consumed_per_call.is_empty());
        assert!(buf.push_for_epoch(ep0, StreamEvent::TrackEnd));
        assert_eq!(
            step_consumer_once(
                &mut state,
                &buf,
                &shared,
                &controller,
                None,
                &stop_flag,
                &mut mock_sink,
                || false,
            ),
            ConsumerStepResult::Continue
        );
        assert_eq!(mock_sink.frames_consumed_per_call, vec![64]);
        assert_eq!(state.last_started_track.as_ref(), Some(&f02));

        // Part 2 (Finding #20): Rejected TOCTOU PlayFile during active Track 01 resumes Track 01!
        let buf2 = BoundedBlockStreamBuffer::new(DEFAULT_MAX_BUFFERED_FRAMES);
        let ep2 = buf2.current_epoch();
        let init2 = PlayDirective::Sequential {
            root: root.clone(),
            seq_gen: 2,
            start_after: None,
            folder_only: false,
            skip_count: 0,
        };
        let prod_ctrl2 = ProducerControl::new(ep2, ProducerDirective::Active(init2.clone()));
        let shared2 = SharedControl::new(root.clone(), "Mock DAC");
        let stop_flag2 = Arc::new(AtomicBool::new(false));
        shared2.attach_sink_stop_flag(Arc::clone(&stop_flag2));
        let mut state2 = EngineState::new(ep2, init2, &buf2, &prod_ctrl2, &shared2);

        assert!(buf2.push_for_epoch(
            ep2,
            StreamEvent::TrackStart {
                path: f01.clone(),
                upnp_uri: None,
                upnp_next_gen: None,
                upnp_transport_gen: None,
                mode_label: PlayModeLabel::Sequential,
                report: dummy_report.clone(),
                total_duration_s: Some(1.0),
                position_offset_s: 0.0,
                had_gapless_carryover: false,
                track_meta: None,
                upcoming_tracks: Vec::new(),
            }
        ));
        assert!(buf2.push_for_epoch(
            ep2,
            StreamEvent::PcmBlock(audiophile_player_core::buffer::InterleavedInt32Buffer {
                sample_rate_hz: 352_800,
                frames: vec![[10, -10]; 100],
            })
        ));
        assert!(buf2.push_for_epoch(
            ep2,
            StreamEvent::PcmBlock(audiophile_player_core::buffer::InterleavedInt32Buffer {
                sample_rate_hz: 352_800,
                frames: vec![[20, -20]; 200],
            })
        ));
        assert!(buf2.push_for_epoch(ep2, StreamEvent::TrackEnd));
        assert!(buf2.push_for_epoch(
            ep2,
            StreamEvent::TrackStart {
                path: f02.clone(),
                upnp_uri: None,
                upnp_next_gen: None,
                upnp_transport_gen: None,
                mode_label: PlayModeLabel::Sequential,
                report: dummy_report,
                total_duration_s: Some(1.0),
                position_offset_s: 0.0,
                had_gapless_carryover: false,
                track_meta: None,
                upcoming_tracks: Vec::new(),
            }
        ));

        let mut sink2 = MockBlockSink {
            stop_flag: Arc::clone(&stop_flag2),
            // After consuming block 1 (100 frames), inject a deleted/nonexistent PlayFile!
            inject_once: Some((
                shared2.clone(),
                ControlCommand::PlayFile(root.join("deleted_toctou.flac")),
            )),
            frames_consumed_per_call: Vec::new(),
        };
        assert_eq!(
            step_consumer_once(
                &mut state2,
                &buf2,
                &shared2,
                &controller,
                None,
                &stop_flag2,
                &mut sink2,
                || false,
            ),
            ConsumerStepResult::Continue
        );
        // Must have played block 1 (100 frames), caught rejected PlayFile, and immediately
        // resumed block 2 (200 frames) of Track 01 without discarding it or jumping to Track 02!
        assert_eq!(
            sink2.frames_consumed_per_call,
            vec![100, 200],
            "rejected PlayFile must resume remaining 200 frames of Track 01 instead of discarding them"
        );
        assert_eq!(state2.last_started_track.as_ref(), Some(&f01));
        // Track 02 must still sit cleanly at the front of the buffer ready to play next!
        match buf2.pop_for_epoch_timeout(ep2, Duration::from_millis(20)) {
            Some(StreamEvent::TrackStart { path, .. }) => assert_eq!(path, f02),
            other => panic!("expected TrackStart(02.flac) still queued, got {other:?}"),
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn simulated_foobar2000_upnp_session_plays_wav_and_gapless_next_flac_with_rate_following() {
        use audiophile_player_upnp::TransportState;
        use flac_codec::encode::{FlacSampleWriter, Options};
        use std::io::Read;
        use std::net::{Ipv4Addr, TcpListener, TcpStream};

        // 1. Build Track 1: 44.1 kHz / 16-bit streaming WAV (0xFFFFFFFF sentinel, chunked HTTP).
        let mut wav_pcm = Vec::new();
        for i in 0..4096i32 {
            let s = ((i * 11) % 10_000) as i16;
            wav_pcm.extend_from_slice(&s.to_le_bytes());
            wav_pcm.extend_from_slice(&(-s).to_le_bytes());
        }
        let mut wav_bytes = Vec::new();
        wav_bytes.extend_from_slice(b"RIFF");
        wav_bytes.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        wav_bytes.extend_from_slice(b"WAVEfmt ");
        wav_bytes.extend_from_slice(&16u32.to_le_bytes());
        wav_bytes.extend_from_slice(&1u16.to_le_bytes()); // PCM
        wav_bytes.extend_from_slice(&2u16.to_le_bytes()); // stereo
        wav_bytes.extend_from_slice(&44_100u32.to_le_bytes());
        wav_bytes.extend_from_slice(&(44_100u32 * 4).to_le_bytes());
        wav_bytes.extend_from_slice(&4u16.to_le_bytes());
        wav_bytes.extend_from_slice(&16u16.to_le_bytes());
        wav_bytes.extend_from_slice(b"data");
        wav_bytes.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        wav_bytes.extend_from_slice(&wav_pcm);

        // 2. Build Track 2: 96 kHz / 24-bit native FLAC (exercises dynamic rate following 352.8k -> 384k!).
        let mut flac_samples = Vec::new();
        for i in 0..4096i32 {
            flac_samples.push(i * 128);
            flac_samples.push(-i * 128);
        }
        let mut flac_cur = std::io::Cursor::new(Vec::new());
        {
            let mut w = FlacSampleWriter::new(
                &mut flac_cur,
                Options::default(),
                96_000,
                24,
                2,
                Some(flac_samples.len() as u64),
            )
            .unwrap();
            w.write(&flac_samples).unwrap();
            w.finalize().unwrap();
        }
        let flac_bytes = flac_cur.into_inner();

        // 3. Spawn simulated foobar2000 HTTP audio server serving `/track1.wav` and `/track2.flac`
        // on the primary LAN IPv4 so production SSRF blocking (loopback/link-local denied) stays
        // exercised end-to-end.
        let media_ip = audiophile_player_upnp::ssdp::detect_local_ipv4();
        if audiophile_player_source::http_stream::is_blocked_stream_ip(
            std::net::IpAddr::V4(media_ip),
            audiophile_player_source::http_stream::StreamTargetPolicy::BlockLoopbackAndLinkLocal,
        ) {
            eprintln!(
                "skipping simulated_foobar2000_upnp_session: no allowed LAN IPv4 available ({media_ip})"
            );
            return;
        }
        // Probe self-connectability before spawning `media_srv`: VPN / point-to-point primary
        // IPv4 addresses can time out when connecting to themselves (ap-1 N5).
        {
            let probe_listener = TcpListener::bind((media_ip, 0)).unwrap();
            let probe_addr = probe_listener.local_addr().unwrap();
            if let Err(e) =
                std::net::TcpStream::connect_timeout(&probe_addr, Duration::from_secs(1))
            {
                eprintln!(
                    "skipping simulated_foobar2000_upnp_session: self-connect to {media_ip} failed ({e})"
                );
                return;
            }
        }
        let media_listener = TcpListener::bind((media_ip, 0)).unwrap();
        media_listener.set_nonblocking(true).unwrap();
        let media_port = media_listener.local_addr().unwrap().port();
        let media_stop = Arc::new(AtomicBool::new(false));
        let media_stop_srv = Arc::clone(&media_stop);
        let media_srv = thread::spawn(move || {
            let srv_deadline = Instant::now() + Duration::from_secs(12);
            let mut served = 0usize;
            while served < 2
                && !media_stop_srv.load(Ordering::Acquire)
                && Instant::now() < srv_deadline
            {
                let mut s = match media_listener.accept() {
                    Ok((s, _)) => s,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    Err(_) => break,
                };
                let _ = s.set_nonblocking(false);
                let mut req_buf = [0u8; 1024];
                let n = s.read(&mut req_buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&req_buf[..n]);
                if req.contains("/track1.wav") {
                    let hdr = "HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
                    let _ = s.write_all(hdr.as_bytes());
                    for ch in wav_bytes.chunks(1024) {
                        let _ = s.write_all(format!("{:x}\r\n", ch.len()).as_bytes());
                        let _ = s.write_all(ch);
                        let _ = s.write_all(b"\r\n");
                    }
                    let _ = s.write_all(b"0\r\n\r\n");
                } else {
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: audio/flac\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        flac_bytes.len()
                    );
                    let _ = s.write_all(hdr.as_bytes());
                    let _ = s.write_all(&flac_bytes);
                }
                let _ = s.flush();
                served += 1;
            }
        });

        // 4. Start real UpnpRendererServer + real AudioPipeline + producer + mock WDM-KS sink.
        let root = std::env::temp_dir().join(format!("ap_cli_upnp_e2e_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&root);
        let shared = SharedControl::new(root.clone(), "Gungnir 2 Mock");
        let stop_flag = Arc::new(AtomicBool::new(false));
        shared.attach_sink_stop_flag(Arc::clone(&stop_flag));

        let mut upnp_srv = UpnpRendererServer::start(
            shared.clone(),
            UpnpRendererConfig {
                friendly_name: "Audiophile Player E2E".to_string(),
                port: None,
                bind_ip: Some(Ipv4Addr::LOCALHOST),
                enable_ssdp: false,
            },
        )
        .unwrap();
        let upnp_port = upnp_srv.port();
        let upnp_state = Arc::clone(upnp_srv.state());

        let soap = |action: &str, args: &str| {
            let body = format!(
                "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
                 <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\">\
                 <s:Body><u:{action} xmlns:u=\"urn:schemas-upnp-org:service:AVTransport:1\">{args}</u:{action}></s:Body>\
                 </s:Envelope>"
            );
            let req = format!(
                "POST /upnp/control/AVTransport HTTP/1.1\r\n\
                 Host: 127.0.0.1:{upnp_port}\r\n\
                 Content-Type: text/xml; charset=\"utf-8\"\r\n\
                 SOAPACTION: \"urn:schemas-upnp-org:service:AVTransport:1#{action}\"\r\n\
                 Content-Length: {}\r\n\
                 Connection: close\r\n\r\n{body}",
                body.len()
            );
            let mut s = TcpStream::connect(("127.0.0.1", upnp_port)).unwrap();
            s.write_all(req.as_bytes()).unwrap();
            let mut resp = String::new();
            let _ = s.read_to_string(&mut resp);
            assert!(
                resp.starts_with("HTTP/1.1 200 OK"),
                "SOAP {action} failed: {resp}"
            );
        };

        let buf = BoundedBlockStreamBuffer::new(DEFAULT_MAX_BUFFERED_FRAMES);
        let ep0 = buf.current_epoch();
        let prod_ctrl = ProducerControl::new(ep0, ProducerDirective::Paused);
        let pipeline = AudioPipeline::new(UpsamplerPolicy::default()).unwrap();
        let p_ctrl = Arc::clone(&prod_ctrl);
        let p_buf = Arc::clone(&buf);
        let p_shared = Arc::clone(&shared);
        let p_upnp = Some(Arc::clone(&upnp_state));
        let producer = thread::spawn(move || {
            producer_loop_with_upnp(pipeline, p_ctrl, p_buf, p_shared, p_upnp, None);
        });

        let controller = ShutdownController::new();
        let mut engine_state = EngineState::with_upnp(
            ep0,
            PlayDirective::Random { root: root.clone() },
            &buf,
            &prod_ctrl,
            &shared,
            Some(Arc::clone(&upnp_state)),
        );
        engine_state.is_paused = true;

        // foobar2000 sends SetAVTransportURI(track1.wav), SetNextAVTransportURI(track2.flac), Play!
        soap(
            "SetAVTransportURI",
            &format!(
                "<InstanceID>0</InstanceID>\
                 <CurrentURI>http://{media_ip}:{media_port}/track1.wav</CurrentURI>\
                 <CurrentURIMetaData></CurrentURIMetaData>"
            ),
        );
        soap(
            "SetNextAVTransportURI",
            &format!(
                "<InstanceID>0</InstanceID>\
                 <NextURI>http://{media_ip}:{media_port}/track2.flac</NextURI>\
                 <NextURIMetaData></NextURIMetaData>"
            ),
        );
        soap("Play", "<InstanceID>0</InstanceID><Speed>1</Speed>");

        struct RecordingRateSink {
            played_rates: Vec<(u32, usize)>,
        }
        impl BlockStreamAudioSink for RecordingRateSink {
            fn play_block_stream<F>(
                &mut self,
                sample_rate_hz: u32,
                _wire_format: DacWireFormat,
                mut next_block: F,
            ) -> Result<PlaybackStats, OutputError>
            where
                F: FnMut() -> audiophile_player_output_win::wdm_ks::StreamBlock,
            {
                let mut total_frames = 0usize;
                loop {
                    match next_block() {
                        audiophile_player_output_win::wdm_ks::StreamBlock::Ready(b) => {
                            total_frames += b.frames.len();
                        }
                        audiophile_player_output_win::wdm_ks::StreamBlock::Underrun => {
                            thread::sleep(Duration::from_millis(5));
                        }
                        audiophile_player_output_win::wdm_ks::StreamBlock::EndOfTrack => break,
                    }
                }
                self.played_rates.push((sample_rate_hz, total_frames));
                Ok(PlaybackStats {
                    device_name: "Gungnir 2 Mock".to_string(),
                    sample_rate_hz,
                    wire_format: DacWireFormat::Int32,
                    frames_played: total_frames,
                    wavert_buffer_bytes: 0,
                    notifications: 0,
                    mmcss_pro_audio: false,
                    underrun_halves: 0,
                    ..PlaybackStats::default()
                })
            }
        }

        let mut sink = RecordingRateSink {
            played_rates: Vec::new(),
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut iter = 0usize;
        let mut saw_unpaused = false;
        while Instant::now() < deadline {
            if iter > 0 && engine_state.is_paused {
                // Never enter the unbounded wait_for_command_or_shutdown() condvar in a test.
                break;
            }
            step_consumer_once(
                &mut engine_state,
                &buf,
                &shared,
                &controller,
                None,
                &stop_flag,
                &mut sink,
                || producer.is_finished(),
            );
            iter += 1;
            if !engine_state.is_paused {
                saw_unpaused = true;
            }
            if sink.played_rates.len() >= 2 && engine_state.is_paused {
                break;
            }
        }
        let recent_actions = shared.snapshot().recent_actions;
        let final_is_paused = engine_state.is_paused;
        let final_transport_state = upnp_state.snapshot().transport_state;

        // Clean shutdown BEFORE assertions so threads/listeners never leak on failure.
        buf.close();
        prod_ctrl.set(
            engine_state.active_epoch.wrapping_add(1),
            ProducerDirective::Shutdown,
        );
        upnp_srv.shutdown();
        media_stop.store(true, Ordering::Release);
        producer.join().unwrap();
        media_srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&root);

        assert_eq!(
            sink.played_rates.len(),
            2,
            "both Track 1 (WAV 44.1k) and gapless NextURI Track 2 (FLAC 96k) must play (saw_unpaused={saw_unpaused}, paused={final_is_paused}, recent_actions={recent_actions:?}, state={final_transport_state:?})"
        );
        assert_eq!(
            sink.played_rates[0].0, 352_800,
            "44.1 kHz WAV must dynamically upsample to 352.8 kHz"
        );
        assert_eq!(
            sink.played_rates[1].0, 384_000,
            "96 kHz FLAC must dynamically switch to 384 kHz (rate-following rule)"
        );
        assert!(sink.played_rates[0].1 >= 4096 * 8);
        assert!(sink.played_rates[1].1 >= 4096 * 4);
        assert!(
            final_is_paused,
            "after UPnP queue completes, engine must pause and release the WDM-KS DAC pin"
        );
        assert_eq!(final_transport_state, TransportState::Stopped);
    }

    #[test]
    fn late_set_next_after_end_of_queue_still_plays_and_rejected_playfile_does_not_preempt_upnp() {
        // Review #5 Findings #5, #6, #19:
        // 1. Rejected PlayFile during active UpnpStream must NOT preempt UPnP (state stays PLAYING, NextURI intact).
        // 2. Late SetNextAVTransportURI arriving after EndOfQueue is pushed causes consumer EndOfQueue
        //    to immediately promote & start the late-queued track instead of going STOPPED.
        use audiophile_player_upnp::TransportState;
        use std::net::Ipv4Addr;

        let root =
            std::env::temp_dir().join(format!("ap_cli_upnp_late_next_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&root);
        let shared = SharedControl::new(root.clone(), "Mock DAC");
        let stop_flag = Arc::new(AtomicBool::new(false));
        shared.attach_sink_stop_flag(Arc::clone(&stop_flag));

        let mut upnp_srv = UpnpRendererServer::start(
            shared.clone(),
            UpnpRendererConfig {
                friendly_name: "Late Next Test".to_string(),
                port: None,
                bind_ip: Some(Ipv4Addr::LOCALHOST),
                enable_ssdp: false,
            },
        )
        .unwrap();
        let upnp_state = Arc::clone(upnp_srv.state());

        let buf = BoundedBlockStreamBuffer::new(DEFAULT_MAX_BUFFERED_FRAMES);
        let ep0 = buf.current_epoch();
        let prod_ctrl = ProducerControl::new(ep0, ProducerDirective::Paused);
        let controller = ShutdownController::new();

        upnp_state.set_av_transport_uri("http://127.0.0.1:59999/a.flac".into(), String::new());
        upnp_state.play().unwrap();
        let play_cmd = shared.take_pending_command().unwrap();

        let mut state = EngineState::with_upnp(
            ep0,
            PlayDirective::Random { root: root.clone() },
            &buf,
            &prod_ctrl,
            &shared,
            Some(Arc::clone(&upnp_state)),
        );
        assert_eq!(state.dispatch(play_cmd), DispatchOutcome::Applied);
        upnp_state.engine_mark_playing("http://127.0.0.1:59999/a.flac", Some(10.0));
        upnp_state.set_next_av_transport_uri("http://127.0.0.1:59999/b.flac".into(), String::new());

        // Finding #19: Rejected PlayFile during active UPnP must NOT set UPnP to STOPPED or clear NextURI!
        assert_eq!(
            state.dispatch(ControlCommand::PlayFile(root.join("nonexistent.flac"))),
            DispatchOutcome::Rejected
        );
        let snap_after_reject = upnp_state.snapshot();
        assert_eq!(snap_after_reject.transport_state, TransportState::Playing);
        assert_eq!(
            snap_after_reject.next.as_ref().map(|n| n.uri.as_str()),
            Some("http://127.0.0.1:59999/b.flac")
        );

        // Finding #6: Producer already pushed EndOfQueue for Track A while Track B sits in st.next.
        // Consumer EndOfQueue arm must promote Track B and start PlayDirective::UpnpStream(B)!
        assert!(buf.push_for_epoch(
            state.active_epoch,
            StreamEvent::EndOfQueue("Finished UPnP stream".into())
        ));
        struct PanicSink;
        impl BlockStreamAudioSink for PanicSink {
            fn play_block_stream<F>(
                &mut self,
                _rate: u32,
                _fmt: DacWireFormat,
                _next: F,
            ) -> Result<PlaybackStats, OutputError>
            where
                F: FnMut() -> audiophile_player_output_win::wdm_ks::StreamBlock,
            {
                unreachable!("EndOfQueue step should not open sink")
            }
        }
        let mut sink = PanicSink;
        assert_eq!(
            step_consumer_once(
                &mut state,
                &buf,
                &shared,
                &controller,
                None,
                &stop_flag,
                &mut sink,
                || false,
            ),
            ConsumerStepResult::Continue
        );
        assert!(
            !state.is_paused,
            "late SetNextAVTransportURI must prevent pause on EndOfQueue"
        );
        match &state.last_play {
            PlayDirective::UpnpStream { request } => {
                assert_eq!(request.uri, "http://127.0.0.1:59999/b.flac");
            }
            other => panic!("expected UpnpStream for late NextURI, got {other:?}"),
        }

        upnp_srv.shutdown();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn review6_web_next_during_upnp_without_nexturi_rejects_and_resumes_stream_and_gen_prefetch() {
        use audiophile_player_upnp::{TransportState, UpnpRendererConfig, UpnpRendererServer};
        use std::net::Ipv4Addr;

        let root = std::env::temp_dir().join(format!("ap_cli_r6_upnp_next_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&root);
        let shared = SharedControl::new(root.clone(), "Mock DAC");
        let stop_flag = Arc::new(AtomicBool::new(false));
        shared.attach_sink_stop_flag(Arc::clone(&stop_flag));

        let mut upnp_srv = UpnpRendererServer::start(
            shared.clone(),
            UpnpRendererConfig {
                friendly_name: "R6 UPnP Test".to_string(),
                port: None,
                bind_ip: Some(Ipv4Addr::LOCALHOST),
                enable_ssdp: false,
            },
        )
        .unwrap();
        let upnp_state = Arc::clone(upnp_srv.state());

        let buf = BoundedBlockStreamBuffer::new(DEFAULT_MAX_BUFFERED_FRAMES);
        let ep0 = buf.current_epoch();
        let prod_ctrl = ProducerControl::new(ep0, ProducerDirective::Paused);
        let controller = ShutdownController::new();

        upnp_state.set_av_transport_uri("http://127.0.0.1:59999/a.flac".into(), String::new());
        upnp_state.play().unwrap();
        let play_cmd = shared.take_pending_command().unwrap();

        let mut state = EngineState::with_upnp(
            ep0,
            PlayDirective::Random { root: root.clone() },
            &buf,
            &prod_ctrl,
            &shared,
            Some(Arc::clone(&upnp_state)),
        );
        assert_eq!(state.dispatch(play_cmd), DispatchOutcome::Applied);

        // Finding #7: Web/CLI Next during UPnP with NO NextURI queued MUST return Rejected
        // (and when submitted mid-track, consumer must resume playing remaining blocks!).
        assert_eq!(
            state.dispatch(ControlCommand::Next),
            DispatchOutcome::Rejected,
            "Next during UPnP without NextURI must return Rejected so active stream resumes"
        );

        let ep = state.active_epoch;
        let report = AudioPipeline::new(UpsamplerPolicy::default())
            .unwrap()
            .start_track(
                audiophile_player_core::format::StreamSpec {
                    sample_rate_hz: 44_100,
                    bits_per_sample: 16,
                    channels: 2,
                },
                &audiophile_player_core::headroom::TrackPeakMetadata::default(),
                true,
            )
            .unwrap()
            .report()
            .clone();
        assert!(buf.push_for_epoch(
            ep,
            StreamEvent::TrackStart {
                path: PathBuf::from("a.flac [UPnP FLAC]"),
                upnp_uri: Some("http://127.0.0.1:59999/a.flac".into()),
                upnp_next_gen: None,
                upnp_transport_gen: None,
                mode_label: PlayModeLabel::UpnpRenderer,
                report,
                total_duration_s: Some(10.0),
                position_offset_s: 0.0,
                had_gapless_carryover: false,
                track_meta: None,
                upcoming_tracks: Vec::new(),
            }
        ));
        for _ in 0..4 {
            assert!(buf.push_for_epoch(
                ep,
                StreamEvent::PcmBlock(audiophile_player_core::buffer::InterleavedInt32Buffer {
                    sample_rate_hz: 44_100,
                    frames: vec![[100, -100]; 4096],
                })
            ));
        }
        assert!(buf.push_for_epoch(ep, StreamEvent::TrackEnd));

        struct InterruptOnceSink {
            shared: Arc<SharedControl>,
            stop_flag: Arc<AtomicBool>,
            interrupted: bool,
            frames_played: usize,
        }
        impl BlockStreamAudioSink for InterruptOnceSink {
            fn play_block_stream<F>(
                &mut self,
                rate: u32,
                _fmt: DacWireFormat,
                mut next: F,
            ) -> Result<PlaybackStats, OutputError>
            where
                F: FnMut() -> audiophile_player_output_win::wdm_ks::StreamBlock,
            {
                loop {
                    if self.stop_flag.load(Ordering::SeqCst) {
                        break;
                    }
                    match next() {
                        audiophile_player_output_win::wdm_ks::StreamBlock::Ready(b) => {
                            self.frames_played += b.frames.len();
                            if !self.interrupted {
                                self.interrupted = true;
                                // Simulate Web UI Next click mid-UPnP-track with no NextURI!
                                self.shared.submit_command(ControlCommand::Next);
                                break;
                            }
                        }
                        audiophile_player_output_win::wdm_ks::StreamBlock::EndOfTrack => break,
                        audiophile_player_output_win::wdm_ks::StreamBlock::Underrun => break,
                    }
                }
                Ok(PlaybackStats {
                    device_name: "Mock DAC".to_string(),
                    sample_rate_hz: rate,
                    wire_format: DacWireFormat::Int32,
                    frames_played: self.frames_played,
                    wavert_buffer_bytes: 0,
                    notifications: 1,
                    mmcss_pro_audio: false,
                    underrun_halves: 0,
                    ..PlaybackStats::default()
                })
            }
        }

        let mut sink = InterruptOnceSink {
            shared: shared.clone(),
            stop_flag: Arc::clone(&stop_flag),
            interrupted: false,
            frames_played: 0,
        };
        assert_eq!(
            step_consumer_once(
                &mut state,
                &buf,
                &shared,
                &controller,
                None,
                &stop_flag,
                &mut sink,
                || false,
            ),
            ConsumerStepResult::Continue
        );
        assert_eq!(
            sink.frames_played,
            4 * 4096,
            "consumer must resume after rejected Next and play all 4 blocks instead of discarding them"
        );
        assert_eq!(
            upnp_state.snapshot().transport_state,
            TransportState::Playing
        );

        // Finding #8: Replaced NextURI (B -> B2) after prefetching B promotes B accurately while
        // keeping B2 queued as NextURI, AND repeat-one (SetNext(B2) while playing B2) prefetches!
        upnp_state.set_next_av_transport_uri("http://127.0.0.1:59999/b.flac".into(), String::new());
        let pref_b = upnp_state
            .engine_peek_next_for_prefetch(None)
            .expect("must peek B");
        let gen_b = pref_b
            .prefetched_next_gen
            .expect("must carry generation token");
        assert_eq!(pref_b.uri, "http://127.0.0.1:59999/b.flac");

        // Control point replaces NextURI with B2 before B becomes audible.
        upnp_state
            .set_next_av_transport_uri("http://127.0.0.1:59999/b2.flac".into(), String::new());
        // B becomes audible on DAC -> must promote B to current AND keep B2 in next!
        upnp_state.engine_mark_playing_with_gen(&pref_b.uri, Some(20.0), Some(gen_b));
        let snap_b = upnp_state.snapshot();
        assert_eq!(
            snap_b.current.as_ref().map(|c| c.uri.as_str()),
            Some("http://127.0.0.1:59999/b.flac")
        );
        assert_eq!(
            snap_b.next.as_ref().map(|n| n.uri.as_str()),
            Some("http://127.0.0.1:59999/b2.flac")
        );

        // Producer now peeks B2 cleanly (new gen != gen_b), promotes B2, then queues repeat-one B2!
        let pref_b2 = upnp_state
            .engine_peek_next_for_prefetch(Some(gen_b))
            .expect("must peek B2");
        let gen_b2 = pref_b2.prefetched_next_gen.unwrap();
        assert_ne!(gen_b2, gen_b);
        upnp_state.engine_mark_playing_with_gen(&pref_b2.uri, Some(25.0), Some(gen_b2));
        upnp_state
            .set_next_av_transport_uri("http://127.0.0.1:59999/b2.flac".into(), String::new());
        let pref_repeat = upnp_state
            .engine_peek_next_for_prefetch(Some(gen_b2))
            .expect("repeat-one SetNext(B2) must prefetch gaplessly with fresh generation!");
        assert_eq!(pref_repeat.uri, "http://127.0.0.1:59999/b2.flac");
        assert_ne!(pref_repeat.prefetched_next_gen, Some(gen_b2));

        upnp_srv.shutdown();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ultimate_panic_after_carry_take_finalizes_prev_tail_f8() {
        // Engine-level F8 recovery test: invoke `stream_track_ultimate` under the same
        // `catch_unwind` + `panic_backup_carry` -> `finalize_prev_track` recovery flow used by
        // `engine.rs:1671-1701`, with a panic injected right after `incoming_carryover.take()`.
        // Assert Track A's nonzero REW carryover tail PCM and `TrackEnd` are both emitted!
        use crate::ultimate::{
            UltimateRuntimeContext, arm_test_panic_after_carry_take,
            disarm_test_panic_after_carry_take, stream_track_ultimate,
        };
        use audiophile_player_core::config::UltimateConfig;
        use audiophile_player_core::format::StreamSpec;
        use audiophile_player_core::headroom::TrackPeakMetadata;
        use audiophile_player_core::metadata::TrackMetadata;
        use audiophile_player_dsp::convolution::ConvolutionTail;
        use audiophile_player_dsp::pipeline::GaplessCarryover;
        use audiophile_player_dsp::selector::{
            FilterArchetype, NoiseShaperProfile, UpsamplerPolicy,
        };
        use audiophile_player_source::flac::AudioBlockSource;

        struct Dummy31sSource {
            spec: StreamSpec,
            cursor: usize,
            total: usize,
        }
        impl AudioBlockSource for Dummy31sSource {
            fn spec(&self) -> StreamSpec {
                self.spec
            }
            fn peak_meta(&self) -> TrackPeakMetadata {
                TrackPeakMetadata::default()
            }
            fn is_streaming(&self) -> bool {
                false
            }
            fn total_frames(&self) -> Option<u64> {
                Some(self.total as u64)
            }
            fn track_meta(&self) -> TrackMetadata {
                TrackMetadata::default()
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
            ) -> Result<Option<audiophile_player_core::buffer::StereoF64Buffer>, String>
            {
                if self.cursor >= self.total {
                    return Ok(None);
                }
                let n = max_frames.min(self.total - self.cursor);
                self.cursor += n;
                Ok(Some(audiophile_player_core::buffer::StereoF64Buffer {
                    sample_rate_hz: self.spec.sample_rate_hz,
                    left: vec![0.1; n],
                    right: vec![0.1; n],
                }))
            }
        }

        let root = std::env::temp_dir().join(format!("ap_eng_f8_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let track_b = root.join("track_b.flac");
        std::fs::write(&track_b, b"b").unwrap();

        let pipeline = AudioPipeline::with_convolution_config_full_tail(
            UpsamplerPolicy {
                filter_override: Some(FilterArchetype::Null),
                ..UpsamplerPolicy::default()
            },
            ConvolutionConfig::disabled(),
            true,
        )
        .unwrap();
        let ult = UltimateRuntimeContext::for_test(
            UltimateConfig {
                enabled: true,
                genre_rules: true,
                learn_on_play: false,
            },
            root.clone(),
        );
        let buf = BoundedBlockStreamBuffer::new(384_000 * 10);
        let ep = buf.current_epoch();

        let mut carried_tail = Some(GaplessCarryover {
            internal_rate_hz: 44_100,
            output_rate_hz: 44_100,
            output_bits: 24,
            effective_shaper: NoiseShaperProfile::TpdfDither,
            upsampler: None,
            deemphasis: None,
            convolver: None,
            additive_output_tail: Some(ConvolutionTail {
                sample_rate_hz: 44_100,
                left: vec![0.25; 512],
                right: vec![-0.25; 512],
            }),
            pre_boundary_frames: 0,
            prering_sub_phase: 0,
            downsampler: None,
            quantizer_state: None,
        });
        let mut panic_backup_carry: Option<GaplessCarryover> = None;
        let mut pending_track_end = true;

        let mut src = Dummy31sSource {
            spec: StreamSpec {
                sample_rate_hz: 44_100,
                bits_per_sample: 16,
                channels: 2,
            },
            cursor: 0,
            total: 44_100 * 31,
        };

        let target_b1 = track_b.to_string_lossy().into_owned();
        arm_test_panic_after_carry_take(Some(&target_b1));
        let res = catch_unwind(AssertUnwindSafe(|| {
            stream_track_ultimate(
                &pipeline,
                &ult,
                &buf,
                ep,
                || false,
                &mut src,
                &track_b,
                Some(&track_b),
                None,
                None,
                PlayModeLabel::SingleFile,
                Some(31.0),
                &mut carried_tail,
                &mut panic_backup_carry,
                &mut pending_track_end,
                false,
                16_384,
            )
        }));
        disarm_test_panic_after_carry_take(&target_b1);

        assert!(res.is_err(), "expected injected F8 panic");
        assert!(carried_tail.is_none());
        assert!(panic_backup_carry.is_some());

        // Exercise the shared production `ProducerCtx::run_guarded` panic recovery (Review #8 C5 / E6).
        let shared_test = SharedControl::new(root.clone(), "Mock DAC".to_string());
        let ctrl_test = ProducerControl::new(ep, ProducerDirective::Paused);
        let test_ctx = ProducerCtx {
            pipeline: Arc::new(pipeline),
            ctrl: ctrl_test,
            buf: Arc::clone(&buf),
            shared: shared_test,
            upnp_state: None,
            upnp_state_handle: None,
            capture_transport: None,
            ultimate_ctx: None,
        };
        let mut gapless = GaplessState {
            carried_tail,
            pending_track_end,
        };
        if gapless.carried_tail.is_none() {
            gapless.carried_tail = panic_backup_carry.take();
        }
        let _ = test_ctx.finalize_prev(ep, &mut gapless);
        assert!(gapless.carried_tail.is_none());
        assert!(!gapless.pending_track_end);

        let mut saw_tail_pcm = false;
        let mut saw_track_end = false;
        while let Some(ev) = buf.pop_for_epoch_timeout(ep, Duration::from_millis(50)) {
            match ev {
                StreamEvent::PcmBlock(b) => {
                    assert_eq!(b.frames.len(), 512);
                    assert!(b.frames.iter().any(|f| f[0] != 0 || f[1] != 0));
                    saw_tail_pcm = true;
                }
                StreamEvent::TrackEnd => {
                    saw_track_end = true;
                    break;
                }
                other => panic!("unexpected event after F8 panic recovery: {other:?}"),
            }
        }
        assert!(
            saw_tail_pcm,
            "F8: Track A's carryover tail PCM must be flushed on panic"
        );
        assert!(
            saw_track_end,
            "F8: Track A's TrackEnd must be emitted on panic"
        );

        // Review #8 C5: Also drive the real `producer_loop_with_sources` on a 2-track sequential
        // queue (Track A = 1 s normal FLAC with REW tail, Track B = 31 s Ultimate FLAC with
        // cross-thread `TEST_PANIC_AFTER_CARRY_TAKE` armed!) and assert Track A's tail + TrackEnd
        // + EndOfQueue are emitted cleanly without killing the producer thread.
        {
            use flac_codec::encode::{FlacSampleWriter, Options};
            let qdir = root.join("c5_queue");
            std::fs::create_dir_all(&qdir).unwrap();
            let write_flac = |path: &Path, frames: usize, amp: f64| {
                let mut samples = Vec::with_capacity(frames * 2);
                for n in 0..frames {
                    let s = (2.0 * std::f64::consts::PI * 440.0 * n as f64 / 44_100.0).sin() * amp;
                    let v = (s * 32767.0).round() as i32;
                    samples.push(v);
                    samples.push(v);
                }
                let mut w = FlacSampleWriter::create(
                    path,
                    Options::default(),
                    44_100,
                    16,
                    2,
                    Some(samples.len() as u64),
                )
                .unwrap();
                w.write(&samples).unwrap();
                w.finalize().unwrap();
            };
            // Track A: 1 s (< 30 s -> normal mode with REW carryover exported at EOF).
            write_flac(&qdir.join("01_track_a.flac"), 44_100, 0.4);
            // Track B: 31 s (>= 30 s -> enters stream_track_ultimate and hits TEST_PANIC_AFTER_CARRY_TAKE!).
            write_flac(&qdir.join("02_track_b.flac"), 44_100 * 31, 0.3);

            let rew_ir = qdir.join("rew_44100.wav");
            {
                let rate: u32 = 44_100;
                let ir_frames: u32 = 2_048;
                let data_bytes: u32 = ir_frames * 2 * 4;
                let mut wav = Vec::with_capacity(44 + data_bytes as usize);
                wav.extend_from_slice(b"RIFF");
                wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
                wav.extend_from_slice(b"WAVEfmt ");
                wav.extend_from_slice(&16u32.to_le_bytes());
                wav.extend_from_slice(&3u16.to_le_bytes()); // IEEE float
                wav.extend_from_slice(&2u16.to_le_bytes()); // stereo
                wav.extend_from_slice(&rate.to_le_bytes());
                wav.extend_from_slice(&(rate * 8).to_le_bytes());
                wav.extend_from_slice(&8u16.to_le_bytes());
                wav.extend_from_slice(&32u16.to_le_bytes());
                wav.extend_from_slice(b"data");
                wav.extend_from_slice(&data_bytes.to_le_bytes());
                for i in 0..ir_frames {
                    let v: f32 = if i == 0 {
                        0.5
                    } else if i == 1024 {
                        0.25
                    } else {
                        0.0
                    };
                    wav.extend_from_slice(&v.to_le_bytes());
                    wav.extend_from_slice(&v.to_le_bytes());
                }
                std::fs::write(&rew_ir, &wav).unwrap();
            }
            let q_pipeline = AudioPipeline::with_convolution_config_full_tail(
                UpsamplerPolicy {
                    filter_override: Some(FilterArchetype::Null),
                    ..UpsamplerPolicy::default()
                },
                ConvolutionConfig {
                    enabled: true,
                    dir: None,
                    file: Some(rew_ir),
                    file_352800: None,
                    file_384000: None,
                },
                true,
            )
            .unwrap();
            let q_buf = BoundedBlockStreamBuffer::new(384_000 * 35);
            let q_ep = q_buf.current_epoch();
            let q_ctrl = ProducerControl::new(
                q_ep,
                ProducerDirective::Active(PlayDirective::Sequential {
                    root: qdir.clone(),
                    seq_gen: 1,
                    start_after: None,
                    folder_only: true,
                    skip_count: 0,
                }),
            );
            let q_shared = SharedControl::new(qdir.clone(), "Mock DAC".to_string());
            let q_ult = UltimateRuntimeContext::for_test(
                UltimateConfig {
                    enabled: true,
                    genre_rules: false,
                    learn_on_play: false,
                },
                root.join("c5_db"),
            );

            let target_b2 = qdir.join("02_track_b.flac").to_string_lossy().into_owned();
            arm_test_panic_after_carry_take(Some(&target_b2));
            let p_ctrl = Arc::clone(&q_ctrl);
            let p_buf = Arc::clone(&q_buf);
            let p_shared = Arc::clone(&q_shared);
            let prod = thread::spawn(move || {
                producer_loop_with_sources(
                    q_pipeline,
                    p_ctrl,
                    p_buf,
                    p_shared,
                    None,
                    None,
                    Some(q_ult),
                );
            });

            let mut a_frames = 0usize;
            let mut saw_a_end = false;
            let mut saw_eoq = false;
            let deadline = Instant::now() + Duration::from_secs(30);
            while Instant::now() < deadline {
                match q_buf.pop_for_epoch_timeout(q_ep, Duration::from_secs(5)) {
                    Some(StreamEvent::TrackStart { .. }) => {}
                    Some(StreamEvent::PcmBlock(b)) => a_frames += b.frames.len(),
                    Some(StreamEvent::TrackEnd) => saw_a_end = true,
                    Some(StreamEvent::EndOfQueue(_)) => {
                        saw_eoq = true;
                        break;
                    }
                    Some(StreamEvent::FatalError(e)) => panic!("unexpected FatalError: {e}"),
                    Some(StreamEvent::ErrorThresholdPause { message, .. }) => {
                        panic!("unexpected ErrorThresholdPause: {message}")
                    }
                    None => {}
                }
            }
            disarm_test_panic_after_carry_take(&target_b2);
            q_ctrl.set(q_ep, ProducerDirective::Shutdown);
            q_buf.close();
            prod.join()
                .expect("producer thread must survive Track B panic");

            assert!(
                saw_a_end,
                "C5: producer_loop must emit TrackEnd for Track A after Track B panic"
            );
            assert!(
                a_frames > 44_100,
                "C5: Track A must include its flushed REW carryover tail (> 44,100 frames), got {a_frames}"
            );
            assert!(
                saw_eoq,
                "C5: producer_loop must reach EndOfQueue cleanly after Track B panic"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn stream_capture_end_to_end_upsamples_enforces_headroom_rejects_next_and_releases_dac() {
        use audiophile_player_source::stream_capture::{CaptureError, CaptureTransport};
        use audiophile_player_stream_protocol::{
            AP_STREAM_ABI_VERSION, ApDriverConfig, ApDriverStatus, ApPcmChunkHeader, ApStreamFormat,
        };

        struct MockCaptureTransport {
            chunks: std::collections::VecDeque<Vec<u8>>,
            generation: u32,
        }

        impl MockCaptureTransport {
            fn new(generation: u32, frames: usize) -> Self {
                // 24-in-32 integer PCM @ 44.1 kHz stereo, 1 kHz sine at 0.5 amplitude
                let mut pcm = Vec::with_capacity(frames * 8);
                for i in 0..frames {
                    let s =
                        (2.0 * std::f64::consts::PI * 1000.0 * (i as f64) / 44_100.0).sin() * 0.5;
                    let v = (s * 2_147_483_648.0).round() as i32;
                    pcm.extend_from_slice(&v.to_le_bytes());
                    pcm.extend_from_slice(&v.to_le_bytes());
                }
                let mut chunks = std::collections::VecDeque::new();
                for slice in pcm.chunks(4096 * 8) {
                    chunks.push_back(slice.to_vec());
                }
                Self { chunks, generation }
            }

            fn fmt() -> ApStreamFormat {
                ApStreamFormat {
                    sample_rate: 44_100,
                    channels: 2,
                    bits_per_sample: 32,
                    valid_bits_per_sample: 24,
                    block_align: 8,
                    is_float: 0,
                    packet_size_bytes: 8192,
                    packet_count: 2,
                    reserved: 0,
                }
            }

            fn caller(name: &str) -> [u8; 16] {
                let mut buf = [0u8; 16];
                let b = name.as_bytes();
                let n = b.len().min(15);
                buf[..n].copy_from_slice(&b[..n]);
                buf
            }
        }

        impl CaptureTransport for MockCaptureTransport {
            fn get_status(&mut self) -> Result<ApDriverStatus, CaptureError> {
                Ok(ApDriverStatus {
                    abi_version: AP_STREAM_ABI_VERSION,
                    stream_generation: self.generation,
                    stream_running: if self.chunks.is_empty() { 0 } else { 1 },
                    exclusive_verified: 1,
                    strict_reject_audiodg: 1,
                    format: Self::fmt(),
                    alloc_pid: 4242,
                    run_pid: 4242,
                    packet_pid: 4242,
                    alloc_proc: Self::caller("TIDALPlayer.ex"),
                    run_proc: Self::caller("TIDALPlayer.ex"),
                    packet_proc: Self::caller("TIDALPlayer.ex"),
                    create_proc: Self::caller("audiodg.exe"),
                    ..ApDriverStatus::default()
                })
            }

            fn set_config(&mut self, _cfg: ApDriverConfig) -> Result<(), CaptureError> {
                Ok(())
            }

            fn reset_ring(&mut self) -> Result<(), CaptureError> {
                Ok(())
            }

            fn read_pcm(
                &mut self,
                io_buf: &mut [u8],
            ) -> Result<(ApPcmChunkHeader, usize), CaptureError> {
                let hdr_sz = std::mem::size_of::<ApPcmChunkHeader>();
                if let Some(chunk) = self.chunks.pop_front() {
                    let n = chunk.len().min(io_buf.len() - hdr_sz);
                    io_buf[hdr_sz..hdr_sz + n].copy_from_slice(&chunk[..n]);
                    let hdr = ApPcmChunkHeader {
                        abi_version: AP_STREAM_ABI_VERSION,
                        stream_generation: self.generation,
                        format: Self::fmt(),
                        pcm_bytes: n as u32,
                        stream_running: 1,
                        exclusive_verified: 1,
                        ..ApPcmChunkHeader::default()
                    };
                    Ok((hdr, n))
                } else {
                    let hdr = ApPcmChunkHeader {
                        abi_version: AP_STREAM_ABI_VERSION,
                        stream_generation: self.generation,
                        format: Self::fmt(),
                        pcm_bytes: 0,
                        stream_running: 0,
                        exclusive_verified: 1,
                        ..ApPcmChunkHeader::default()
                    };
                    Ok((hdr, 0))
                }
            }
        }

        let transport =
            SharedCaptureTransport::new(Some(Box::new(MockCaptureTransport::new(7, 8_192))));
        let pipeline = AudioPipeline::with_convolution_config_full_tail(
            UpsamplerPolicy::default(),
            ConvolutionConfig::disabled(),
            true,
        )
        .unwrap();
        let buf = BoundedBlockStreamBuffer::new(384_000 * 10);
        let shared = SharedControl::new(PathBuf::from("."), "Mock DAC".to_string());
        let init_ep = buf.current_epoch();
        let req = StreamCaptureRequest {
            generation: 7,
            sample_rate_hz: 44_100,
            channels: 2,
            bits_per_sample: 32,
            valid_bits_per_sample: 24,
            caller_name: "TIDALPlayer.ex".to_string(),
            caller_pid: 4242,
        };
        let prod_ctrl = ProducerControl::new(init_ep, ProducerDirective::Paused);

        // Verify EngineState transitions cleanly on PlayStreamCapture and rejects Next while active,
        // and B5: Next while paused resumes the active capture generation!
        let mut eng_state = EngineState::with_sources(
            init_ep,
            PlayDirective::Random {
                root: PathBuf::from("."),
            },
            &buf,
            &prod_ctrl,
            &shared,
            None,
            Some(transport.clone()),
        );
        assert_eq!(
            eng_state.dispatch(ControlCommand::PlayStreamCapture(req.clone())),
            DispatchOutcome::Applied
        );
        assert_eq!(
            eng_state.dispatch(ControlCommand::Next),
            DispatchOutcome::Rejected,
            "Next must be rejected while live exclusive capture is actively playing"
        );
        // B1: a second PlayStreamCapture while already active must NOT flush the epoch!
        let ep_before = eng_state.active_epoch;
        let mut req_next = req.clone();
        req_next.generation = 8;
        assert_eq!(
            eng_state.dispatch(ControlCommand::PlayStreamCapture(req_next)),
            DispatchOutcome::Rejected,
            "B1: generation change while active must not flush or interrupt WDM-KS"
        );
        assert_eq!(eng_state.active_epoch, ep_before);

        // B5: Pause then Next resumes capture when stream is running!
        assert_eq!(
            eng_state.dispatch(ControlCommand::Pause),
            DispatchOutcome::Applied
        );
        assert!(eng_state.is_paused);
        assert_eq!(
            eng_state.dispatch(ControlCommand::Next),
            DispatchOutcome::Applied,
            "B5: Next while paused must resume active capture stream"
        );
        assert!(!eng_state.is_paused);
        let active_ep = eng_state.active_epoch;

        let buf_bg = Arc::clone(&buf);
        let ctrl_bg = Arc::clone(&prod_ctrl);
        let shared_bg = Arc::clone(&shared);
        let handle = thread::spawn(move || {
            producer_loop_with_sources(
                pipeline,
                ctrl_bg,
                buf_bg,
                shared_bg,
                None,
                Some(transport),
                None,
            );
        });

        let mut saw_start = false;
        let mut total_out_frames = 0usize;
        let mut saw_end_of_queue = false;
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Some(ev) = buf.pop_for_epoch_timeout(active_ep, Duration::from_millis(100)) {
                match ev {
                    StreamEvent::TrackStart {
                        mode_label, report, ..
                    } => {
                        assert_eq!(mode_label, PlayModeLabel::StreamCapture);
                        assert_eq!(report.output_rate_hz, 352_800);
                        assert!(
                            report.headroom.mode.gain_db() <= -2.99,
                            "live stream must enforce -3 dB safety headroom, got {} dB",
                            report.headroom.mode.gain_db()
                        );
                        saw_start = true;
                    }
                    StreamEvent::PcmBlock(b) => {
                        assert_eq!(b.sample_rate_hz, 352_800);
                        total_out_frames += b.frames.len();
                    }
                    StreamEvent::EndOfQueue(msg) => {
                        assert!(msg.contains("DAC released"));
                        saw_end_of_queue = true;
                        break;
                    }
                    StreamEvent::TrackEnd => {}
                    other => panic!("unexpected event in stream capture test: {other:?}"),
                }
            }
        }

        buf.close();
        prod_ctrl.set(active_ep.wrapping_add(1), ProducerDirective::Shutdown);
        handle.join().unwrap();

        assert!(
            saw_start,
            "expected TrackStart for PlayModeLabel::StreamCapture"
        );
        assert!(
            total_out_frames >= 8_192 * 8,
            "expected >= 8x upsampled PCM frames, got {total_out_frames}"
        );
        assert!(
            saw_end_of_queue,
            "expected EndOfQueue releasing DAC when capture pauses/stops"
        );
    }

    #[test]
    fn capture_generation_change_preserves_previous_tail_and_follows_rate_in_same_epoch_b1_b2() {
        use audiophile_player_source::stream_capture::{CaptureError, CaptureTransport};
        use audiophile_player_stream_protocol::{
            AP_STREAM_ABI_VERSION, ApDriverConfig, ApDriverStatus, ApPcmChunkHeader, ApStreamFormat,
        };

        fn caller16(s: &str) -> [u8; 16] {
            let mut b = [0u8; 16];
            let n = s.len().min(15);
            b[..n].copy_from_slice(&s.as_bytes()[..n]);
            b
        }
        fn make_fmt(rate: u32) -> ApStreamFormat {
            ApStreamFormat {
                sample_rate: rate,
                channels: 2,
                bits_per_sample: 16,
                valid_bits_per_sample: 16,
                block_align: 4,
                is_float: 0,
                packet_size_bytes: 4096,
                packet_count: 2,
                reserved: 0,
            }
        }
        fn make_pcm16(frames: usize, val: i16) -> Vec<u8> {
            let mut out = Vec::with_capacity(frames * 4);
            for _ in 0..frames {
                out.extend_from_slice(&val.to_le_bytes());
                out.extend_from_slice(&(-val).to_le_bytes());
            }
            out
        }

        struct DualRateCaptureMock {
            cur_gen: u32,
            running: bool,
            chunks: std::collections::VecDeque<(ApPcmChunkHeader, Vec<u8>)>,
        }
        impl CaptureTransport for DualRateCaptureMock {
            fn get_status(&mut self) -> Result<ApDriverStatus, CaptureError> {
                let rate = if self.cur_gen == 7 { 44_100 } else { 48_000 };
                Ok(ApDriverStatus {
                    abi_version: AP_STREAM_ABI_VERSION,
                    stream_generation: self.cur_gen,
                    stream_running: if self.running { 1 } else { 0 },
                    exclusive_verified: 1,
                    strict_reject_audiodg: 1,
                    format: make_fmt(rate),
                    alloc_pid: 4242,
                    run_pid: 4242,
                    packet_pid: 4242,
                    alloc_proc: caller16("TIDALPlayer.ex"),
                    run_proc: caller16("TIDALPlayer.ex"),
                    packet_proc: caller16("TIDALPlayer.ex"),
                    ..ApDriverStatus::default()
                })
            }
            fn set_config(&mut self, _: ApDriverConfig) -> Result<(), CaptureError> {
                Ok(())
            }
            fn reset_ring(&mut self) -> Result<(), CaptureError> {
                Ok(())
            }
            fn read_pcm(
                &mut self,
                io_buf: &mut [u8],
            ) -> Result<(ApPcmChunkHeader, usize), CaptureError> {
                let hdr_sz = std::mem::size_of::<ApPcmChunkHeader>();
                if let Some((hdr, data)) = self.chunks.pop_front() {
                    self.cur_gen = hdr.stream_generation;
                    let n = data.len();
                    io_buf[hdr_sz..hdr_sz + n].copy_from_slice(&data);
                    Ok((hdr, n))
                } else {
                    self.running = false;
                    let rate = if self.cur_gen == 7 { 44_100 } else { 48_000 };
                    let hdr = ApPcmChunkHeader {
                        abi_version: AP_STREAM_ABI_VERSION,
                        stream_generation: self.cur_gen,
                        stream_running: 0,
                        exclusive_verified: 1,
                        format: make_fmt(rate),
                        pcm_bytes: 0,
                        ..ApPcmChunkHeader::default()
                    };
                    Ok((hdr, 0))
                }
            }
        }

        let pcm7 = make_pcm16(4_096, 12_000);
        let pcm8 = make_pcm16(4_096, 10_000);
        let hdr7 = ApPcmChunkHeader {
            abi_version: AP_STREAM_ABI_VERSION,
            stream_generation: 7,
            stream_running: 1,
            exclusive_verified: 1,
            format: make_fmt(44_100),
            pcm_bytes: pcm7.len() as u32,
            ..ApPcmChunkHeader::default()
        };
        let hdr8 = ApPcmChunkHeader {
            abi_version: AP_STREAM_ABI_VERSION,
            stream_generation: 8,
            stream_running: 1,
            exclusive_verified: 1,
            format: make_fmt(48_000),
            pcm_bytes: pcm8.len() as u32,
            ..ApPcmChunkHeader::default()
        };

        let mock = DualRateCaptureMock {
            cur_gen: 7,
            running: true,
            chunks: std::collections::VecDeque::from([(hdr7, pcm7), (hdr8, pcm8)]),
        };
        let transport = SharedCaptureTransport::new(Some(Box::new(mock)));
        let pipeline = AudioPipeline::with_convolution_config_full_tail(
            UpsamplerPolicy::default(),
            ConvolutionConfig::disabled(),
            true,
        )
        .unwrap();
        let buf = BoundedBlockStreamBuffer::new(384_000 * 10);
        let shared = SharedControl::new(PathBuf::from("."), "Mock DAC".to_string());
        let ep = buf.current_epoch();
        let req = StreamCaptureRequest {
            generation: 7,
            sample_rate_hz: 44_100,
            channels: 2,
            bits_per_sample: 16,
            valid_bits_per_sample: 16,
            caller_name: "TIDALPlayer.ex".to_string(),
            caller_pid: 4242,
        };
        let prod_ctrl = ProducerControl::new(
            ep,
            ProducerDirective::Active(PlayDirective::StreamCapture { request: req }),
        );

        let buf_bg = Arc::clone(&buf);
        let ctrl_bg = Arc::clone(&prod_ctrl);
        let shared_bg = Arc::clone(&shared);
        let handle = thread::spawn(move || {
            producer_loop_with_sources(
                pipeline,
                ctrl_bg,
                buf_bg,
                shared_bg,
                None,
                Some(transport),
                None,
            );
        });

        let mut start_rates = Vec::new();
        let mut frames_352 = 0usize;
        let mut frames_384 = 0usize;
        let mut track_ends = 0usize;
        let mut saw_eoq = false;
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Some(ev) = buf.pop_for_epoch_timeout(ep, Duration::from_millis(100)) {
                match ev {
                    StreamEvent::TrackStart { report, .. } => {
                        start_rates.push(report.output_rate_hz);
                    }
                    StreamEvent::PcmBlock(b) => {
                        if b.sample_rate_hz == 352_800 {
                            frames_352 += b.frames.len();
                        } else if b.sample_rate_hz == 384_000 {
                            frames_384 += b.frames.len();
                        }
                    }
                    StreamEvent::TrackEnd => track_ends += 1,
                    StreamEvent::EndOfQueue(_) => {
                        saw_eoq = true;
                        break;
                    }
                    other => panic!("unexpected event: {other:?}"),
                }
            }
        }

        buf.close();
        prod_ctrl.set(ep.wrapping_add(1), ProducerDirective::Shutdown);
        handle.join().unwrap();

        assert_eq!(
            start_rates,
            vec![352_800, 384_000],
            "must follow 44.1 -> 48 kHz in ONE epoch"
        );
        assert!(
            frames_352 >= 4_096 * 8,
            "gen 7 tail must not be truncated: {frames_352}"
        );
        assert!(
            frames_384 >= 4_096 * 8,
            "gen 8 stashed opening must not be dropped: {frames_384}"
        );
        assert_eq!(
            track_ends, 2,
            "clean TrackEnd between gen 7 and gen 8 and at final pause"
        );
        assert!(saw_eoq);
    }

    #[test]
    fn pause_then_resume_replays_paused_track_and_continues_mode_and_noop_while_playing() {
        let root = std::env::temp_dir().join(format!("ap_eng_resume_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let t1 = root.join("01_first.flac");
        let t2 = root.join("02_second.flac");
        let t3 = root.join("03_third.flac");

        let shared = SharedControl::new(root.clone(), "Mock DAC");
        let buf = BoundedBlockStreamBuffer::new(DEFAULT_MAX_BUFFERED_FRAMES);
        let ep0 = buf.current_epoch();
        let prod_ctrl = ProducerControl::new(
            ep0,
            ProducerDirective::Active(PlayDirective::Sequential {
                root: root.clone(),
                seq_gen: 1,
                start_after: None,
                folder_only: false,
                skip_count: 0,
            }),
        );
        let mut state = EngineState::new(
            ep0,
            PlayDirective::Sequential {
                root: root.clone(),
                seq_gen: 1,
                start_after: None,
                folder_only: false,
                skip_count: 0,
            },
            &buf,
            &prod_ctrl,
            &shared,
        );

        // 1. Resume while already playing is a safe no-op (Rejected).
        assert_eq!(
            state.dispatch(ControlCommand::Resume),
            DispatchOutcome::Rejected
        );
        assert!(!state.is_paused);

        // 2. Sequential: play t2, Pause, Resume -> replays t2 then continues after t2 (t3...).
        state.record_anchor(t2.clone());
        assert_eq!(
            state.dispatch(ControlCommand::Pause),
            DispatchOutcome::Applied
        );
        assert!(state.is_paused);
        assert_eq!(
            state.dispatch(ControlCommand::Resume),
            DispatchOutcome::Applied
        );
        assert!(!state.is_paused);
        match &state.last_play {
            PlayDirective::ResumeThen { track, then } => {
                assert_eq!(track, &t2);
                match then.as_ref() {
                    PlayDirective::Sequential { start_after, .. } => {
                        assert_eq!(start_after.as_ref(), Some(&t2));
                    }
                    other => panic!("expected Sequential continuation, got {other:?}"),
                }
            }
            other => panic!("expected ResumeThen(t2, Sequential), got {other:?}"),
        }

        // 3. Random: play t1, Pause, Resume -> replays t1 then continues Random.
        assert_eq!(
            state.dispatch(ControlCommand::PlayRandom(root.clone())),
            DispatchOutcome::Applied
        );
        state.record_anchor(t1.clone());
        assert_eq!(
            state.dispatch(ControlCommand::Pause),
            DispatchOutcome::Applied
        );
        assert_eq!(
            state.dispatch(ControlCommand::Resume),
            DispatchOutcome::Applied
        );
        match &state.last_play {
            PlayDirective::ResumeThen { track, then } => {
                assert_eq!(track, &t1);
                assert!(matches!(then.as_ref(), PlayDirective::Random { .. }));
            }
            other => panic!("expected ResumeThen(t1, Random), got {other:?}"),
        }

        // 4. EndOfQueue in Sequential -> Resume restarts folder from track 1 (`start_after: None`).
        assert_eq!(
            state.dispatch(ControlCommand::PlaySequential(root.clone())),
            DispatchOutcome::Applied
        );
        state.record_anchor(t3.clone());
        state.pause_with_message("Finished sequential playback");
        state.resume_track = None;
        state.paused_at_end_of_queue = true;
        assert_eq!(
            state.dispatch(ControlCommand::Resume),
            DispatchOutcome::Applied
        );
        match &state.last_play {
            PlayDirective::Sequential { start_after, .. } => {
                assert_eq!(
                    *start_after, None,
                    "Resume after EndOfQueue must restart from track 1"
                );
            }
            other => panic!("expected Sequential(start_after=None), got {other:?}"),
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn source_block_frames_targets_internal_8fs_rate_not_downsampled_dac_rate() {
        // Review #9 E1: a 44.1 kHz track upsampled to 352.8 kHz internal (even on a 48 kHz DAC)
        // must chunk at ~8,192 source frames (~186 ms -> 1 UPOLS partition at 352.8 kHz),
        // NOT ~60,211 source frames (~1.37 s)!
        let internal_44 = source_block_frames_for_rates(44_100, 352_800);
        let buggy_48 = source_block_frames_for_rates(44_100, 48_000);
        assert_eq!(internal_44, 8_192);
        assert!(buggy_48 > 50_000);
        assert_eq!(source_block_frames_for_rates(48_000, 384_000), 8_192);
        assert_eq!(source_block_frames_for_rates(96_000, 384_000), 16_384);
    }

    /// **Issue #23 T13a (`§3.6`, §5)**: Real 2-track sequential Ultimate queue driven through
    /// `producer_loop_with_sources`. While Track 1 plays, the engine's E2 low-priority pre-scan
    /// renders Track 2 in the background and persists its exact `M` and `PostChainKey`; when
    /// Track 2 starts, it immediately hits E1 (`peak_source = "exact-M"`, `mode = "ultimate: cached"`,
    /// and identical `PostChainKey`).
    #[test]
    fn t13_two_track_sequential_queue_e2_prescan_hits_exact_m_on_track_2() {
        use audiophile_player_core::config::{ConvolutionConfig, UltimateConfig};
        use audiophile_player_core::filter_db::{FilterDbStore, LibraryManifest};
        use audiophile_player_core::user_filters::FilterMode;
        use audiophile_player_dsp::analysis::DETECTOR_VERSION;
        use audiophile_player_dsp::selector::{UpsamplerPolicy, build_post_chain_key};
        use flac_codec::encode::{FlacSampleWriter, Options};
        use std::f64::consts::PI;
        use std::fs;
        use std::time::{SystemTime, UNIX_EPOCH};

        let write_sine_flac =
            |path: &Path, rate: u32, duration_s: usize, freq_hz: f64, amp: f64| {
                let total_frames = (rate as usize) * duration_s;
                let mut writer = FlacSampleWriter::create(
                    path,
                    Options::default(),
                    rate,
                    16,
                    2,
                    Some((total_frames * 2) as u64),
                )
                .expect("create flac");
                let chunk = 8_192_usize;
                let mut interleaved = vec![0_i32; chunk * 2];
                let mut pos = 0_usize;
                while pos < total_frames {
                    let take = (total_frames - pos).min(chunk);
                    for i in 0..take {
                        let t = ((pos + i) as f64) / f64::from(rate);
                        let v = (amp * (2.0 * PI * freq_hz * t).sin() * 32_768.0)
                            .round()
                            .clamp(-32_768.0, 32_767.0) as i32;
                        interleaved[i * 2] = v;
                        interleaved[i * 2 + 1] = v;
                    }
                    writer.write(&interleaved[..take * 2]).unwrap();
                    pos += take;
                }
                writer.finalize().unwrap();
            };

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("ap_t13_e2_queue_{}_{}", std::process::id(), nanos));
        let music_dir = root.join("music");
        let filterdb_dir = root.join("filterdb");
        fs::create_dir_all(&music_dir).unwrap();

        let t1 = music_dir.join("01_track_one.flac");
        let t2 = music_dir.join("02_track_two.flac");
        write_sine_flac(&t1, 44_100, 31, 440.0, 0.35);
        write_sine_flac(&t2, 44_100, 31, 660.0, 0.40);

        let mut manifest = LibraryManifest::new(DETECTOR_VERSION);
        manifest.upsert_root("main", &music_dir);
        let mut ult_ctx = UltimateRuntimeContext::new(
            UltimateConfig {
                enabled: true,
                genre_rules: true,
                learn_on_play: true,
            },
            FilterDbStore::new(filterdb_dir.clone()),
            manifest,
            root.join("no_choices.yaml"),
            FilterMode::Auto,
        );
        // Avoid starving the below-normal E3 worker past the 2 s production deadline under CI load.
        ult_ctx.e3_scan_deadline = Duration::from_secs(30);

        let policy = UpsamplerPolicy {
            max_taps: 65_536,
            ..UpsamplerPolicy::default()
        };
        let pipeline = AudioPipeline::with_convolution_config_full_tail(
            policy,
            ConvolutionConfig::disabled(),
            true,
        )
        .unwrap();

        let buf = BoundedBlockStreamBuffer::with_limits(
            ULTIMATE_MAX_BUFFERED_FRAMES,
            Duration::from_secs(ULTIMATE_MAX_BUFFERED_SECONDS),
        );
        let ep = buf.current_epoch();
        let ctrl = ProducerControl::new(
            ep,
            ProducerDirective::Active(PlayDirective::Sequential {
                root: music_dir.clone(),
                seq_gen: 1,
                start_after: None,
                folder_only: false,
                skip_count: 0,
            }),
        );
        let shared = SharedControl::new(music_dir.clone(), "Mock DAC");

        let p_ctrl = Arc::clone(&ctrl);
        let p_buf = Arc::clone(&buf);
        let p_shared = Arc::clone(&shared);
        let prod_h = thread::spawn(move || {
            producer_loop_with_sources(pipeline, p_ctrl, p_buf, p_shared, None, None, Some(ult_ctx))
        });

        // 1. Wait for Track 1 TrackStart (this fires right as E2 pre-scan for Track 2 launches).
        let t1_report = match buf.pop_for_epoch_timeout(ep, Duration::from_secs(30)) {
            Some(StreamEvent::TrackStart { path, report, .. }) => {
                assert_eq!(path, t1);
                report
            }
            other => panic!("expected Track 1 TrackStart, got {other:?}"),
        };
        let u1 = t1_report
            .ultimate_report
            .as_ref()
            .expect("Track 1 ultimate_report");
        assert_eq!(
            u1.peak_source.as_deref(),
            Some("scan-tp"),
            "Track 1 cold play must use E3 scan-tp"
        );
        assert!(
            u1.throughput_x_rt.unwrap_or(0.0) >= crate::ultimate::E2_MIN_SPEED_X_RT,
            "Track 1 test throughput ({:?}) must exceed E2 guard (>= 3.0x RT)",
            u1.throughput_x_rt
        );

        // 2. Simulate real-time playback of Track 1: while Track 1 is buffered, wait for the
        //    low-priority E2 background pre-scan to finish persisting Track 2's Schema-2 YAML.
        let store = FilterDbStore::new(&filterdb_dir);
        let wait_deadline = Instant::now() + Duration::from_secs(20);
        let prescanned_t2 = loop {
            if let Some(alb) = store.load_album("main", "")
                && let Some(tr) = alb.get_track("02_track_two.flac")
                && !tr.post_chain_peaks.is_empty()
            {
                break tr.clone();
            }
            assert!(
                Instant::now() < wait_deadline,
                "E2 background pre-scan did not persist Track 2 post_chain_peaks before timeout"
            );
            thread::sleep(Duration::from_millis(25));
        };
        let prescanned_key = prescanned_t2.post_chain_peaks[0].key.clone();
        let prescanned_m = prescanned_t2.post_chain_peaks[0].peak_dbfs;

        // 3. Drain Track 1 through TrackEnd and observe Track 2 TrackStart -> E1 exact-M hit!
        let t2_report = loop {
            match buf.pop_for_epoch_timeout(ep, Duration::from_secs(30)) {
                Some(StreamEvent::PcmBlock(_)) | Some(StreamEvent::TrackEnd) => {}
                Some(StreamEvent::TrackStart { path, report, .. }) => {
                    assert_eq!(path, t2);
                    break report;
                }
                other => panic!("unexpected event waiting for Track 2: {other:?}"),
            }
        };
        let u2 = t2_report
            .ultimate_report
            .as_ref()
            .expect("Track 2 ultimate_report");
        assert_eq!(
            u2.peak_source.as_deref(),
            Some("exact-M"),
            "T13: Track 2 must start directly on E1 exact-M from E2 pre-scan, got {:?}",
            u2.peak_source
        );
        assert_eq!(u2.mode, "ultimate: cached");
        assert!(
            (u2.cached_m_dbfs.expect("Track 2 cached_m_dbfs") - prescanned_m).abs() <= 1e-9,
            "Track 2 cached M must equal E2 pre-scan M"
        );
        let t2_play_key = build_post_chain_key(
            &t2_report.dsp_plan,
            t2_report.source_spec.sample_rate_hz,
            t2_report.output_rate_hz,
            t2_report.convolver_content_hash.as_deref(),
        );
        assert_eq!(
            t2_play_key, prescanned_key,
            "T13: Track 2 playback PostChainKey must match E2 pre-scan PostChainKey"
        );

        // Shut down cleanly (closing buffer unblocks any producer push).
        let _ = buf.reset_and_flush();
        buf.close();
        ctrl.set(buf.current_epoch(), ProducerDirective::Shutdown);
        prod_h.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn upnp_stop_seturi_play_race_does_not_clobber_transitioning_and_ignores_stale_end_events() {
        use audiophile_player_upnp::TransportState;
        use std::net::Ipv4Addr;

        let root =
            std::env::temp_dir().join(format!("ap_cli_upnp_stop_play_race_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&root);
        let shared = SharedControl::new(root.clone(), "Mock DAC");
        let stop_flag = Arc::new(AtomicBool::new(false));
        shared.attach_sink_stop_flag(Arc::clone(&stop_flag));

        let mut upnp_srv = UpnpRendererServer::start(
            shared.clone(),
            UpnpRendererConfig {
                friendly_name: "UPnP Stop Play Race Test".to_string(),
                port: None,
                bind_ip: Some(Ipv4Addr::LOCALHOST),
                enable_ssdp: false,
            },
        )
        .unwrap();
        let upnp_state = Arc::clone(upnp_srv.state());

        let buf = BoundedBlockStreamBuffer::new(DEFAULT_MAX_BUFFERED_FRAMES);
        let ep0 = buf.current_epoch();
        let prod_ctrl = ProducerControl::new(ep0, ProducerDirective::Paused);

        // 1. Track A is actively playing.
        upnp_state.set_av_transport_uri("http://127.0.0.1:59999/a.flac".into(), String::new());
        upnp_state.play().unwrap();
        let play_a = shared.take_pending_command().unwrap();

        let mut state = EngineState::with_upnp(
            ep0,
            PlayDirective::Random { root: root.clone() },
            &buf,
            &prod_ctrl,
            &shared,
            Some(Arc::clone(&upnp_state)),
        );
        assert_eq!(state.dispatch(play_a), DispatchOutcome::Applied);
        if let PlayDirective::UpnpStream { ref request } = state.last_play {
            upnp_state.engine_mark_playing_with_session(
                &request.uri,
                Some(120.0),
                None,
                request.transport_gen,
            );
        }
        assert_eq!(
            upnp_state.snapshot().transport_state,
            TransportState::Playing
        );

        // 2. Control point sends Stop (queues PauseUpnp), consumer pops PauseUpnp, AND before
        //    consumer executes dispatch(PauseUpnp) the control point already sent
        //    SetAVTransportURI(B) + Play(B) (moving UPnP state to TRANSITIONING).
        upnp_state.stop();
        let pause_from_stop = shared.take_pending_command().unwrap();
        assert_eq!(pause_from_stop, ControlCommand::PauseUpnp);

        upnp_state.set_av_transport_uri("http://127.0.0.1:59999/b.flac".into(), String::new());
        upnp_state.play().unwrap();
        assert_eq!(
            upnp_state.snapshot().transport_state,
            TransportState::Transitioning
        );

        // Consumer dispatches the earlier PauseUpnp: MUST pause engine locally WITHOUT calling
        // engine_mark_preempted() (so Track B stays TRANSITIONING, NOT clobbered to STOPPED!).
        assert_eq!(state.dispatch(pause_from_stop), DispatchOutcome::Applied);
        assert!(state.is_paused);
        assert_eq!(
            upnp_state.snapshot().transport_state,
            TransportState::Transitioning,
            "UPnP-initiated Stop must never clobber a newer Play's TRANSITIONING state back to STOPPED"
        );

        // 3. Redundant PauseUpnp while already paused must be a quiet no-op with no epoch churn.
        let ep_while_paused = state.active_epoch;
        assert_eq!(
            state.dispatch(ControlCommand::PauseUpnp),
            DispatchOutcome::Applied
        );
        assert_eq!(state.active_epoch, ep_while_paused);
        assert_eq!(
            upnp_state.snapshot().transport_state,
            TransportState::Transitioning
        );

        // 4. Consumer pops queued PlayUpnp(B) and starts Track B cleanly.
        let play_b = shared.take_pending_command().unwrap();
        assert_eq!(state.dispatch(play_b), DispatchOutcome::Applied);
        assert!(!state.is_paused);
        assert_eq!(
            upnp_state.snapshot().transport_state,
            TransportState::Transitioning
        );

        // 5. Local Web UI Pause (`ControlCommand::Pause`) MUST still preempt UPnP -> STOPPED.
        assert_eq!(
            state.dispatch(ControlCommand::Pause),
            DispatchOutcome::Applied
        );
        assert!(state.is_paused);
        assert_eq!(
            upnp_state.snapshot().transport_state,
            TransportState::Stopped
        );

        // 6. Dual-Repo Review 2 PLY-2: local Web UI Resume on paused UPnP stream MUST stamp a
        //    fresh transport_gen so a subsequent UPnP Stop invalidates buffered TrackStart
        //    (preventing UPnP state from getting stuck at PLAYING while the engine is paused).
        assert_eq!(
            state.dispatch(ControlCommand::Resume),
            DispatchOutcome::Applied
        );
        assert!(!state.is_paused);
        assert_eq!(
            upnp_state.snapshot().transport_state,
            TransportState::Transitioning
        );
        let (resumed_uri, resumed_gen) = match &state.last_play {
            PlayDirective::UpnpStream { request } => (
                request.uri.clone(),
                request
                    .transport_gen
                    .expect("local Resume of UPnP stream must stamp transport_gen"),
            ),
            other => panic!("expected UpnpStream after Resume, got {other:?}"),
        };

        // Control point sends Stop while TrackStart from local Resume is in flight.
        upnp_state.stop();
        let pause_after_resume = shared.take_pending_command().unwrap();
        assert_eq!(pause_after_resume, ControlCommand::PauseUpnp);
        assert_eq!(
            upnp_state.snapshot().transport_state,
            TransportState::Stopped
        );

        // Buffered TrackStart (both URI-addressed and fallback current-URI) MUST be ignored!
        upnp_state.engine_mark_playing_with_session(
            &resumed_uri,
            Some(120.0),
            None,
            Some(resumed_gen),
        );
        upnp_state.engine_mark_playing_current_for_session(Some(120.0), Some(resumed_gen));
        assert_eq!(
            upnp_state.snapshot().transport_state,
            TransportState::Stopped,
            "PLY-2: stale TrackStart from locally-resumed UPnP stream must not resurrect PLAYING after Stop"
        );
        assert_eq!(state.dispatch(pause_after_resume), DispatchOutcome::Applied);
        assert!(state.is_paused);
        assert_eq!(
            upnp_state.snapshot().transport_state,
            TransportState::Stopped
        );

        // Local Resume WITHOUT intervening Stop still transitions cleanly TRANSITIONING -> PLAYING.
        assert_eq!(
            state.dispatch(ControlCommand::Resume),
            DispatchOutcome::Applied
        );
        let resumed_gen_2 = match &state.last_play {
            PlayDirective::UpnpStream { request } => request.transport_gen.unwrap(),
            other => panic!("expected UpnpStream after second Resume, got {other:?}"),
        };
        assert_ne!(resumed_gen_2, resumed_gen);
        upnp_state.engine_mark_playing_with_session(
            &resumed_uri,
            Some(120.0),
            None,
            Some(resumed_gen_2),
        );
        assert_eq!(
            upnp_state.snapshot().transport_state,
            TransportState::Playing
        );

        upnp_srv.shutdown();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn upnp_local_resume_handles_gapless_position_and_race_r3() {
        use audiophile_player_upnp::TransportState;
        use std::net::Ipv4Addr;

        let root = std::env::temp_dir().join(format!(
            "ap_cli_upnp_r3_local_resume_{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&root);
        let shared = SharedControl::new(root.clone(), "Test DAC");
        let mut upnp_srv = UpnpRendererServer::start(
            shared.clone(),
            UpnpRendererConfig {
                friendly_name: "UPnP R3 Local Resume Test".to_string(),
                port: None,
                bind_ip: Some(Ipv4Addr::LOCALHOST),
                enable_ssdp: false,
            },
        )
        .unwrap();
        let upnp_state = Arc::clone(upnp_srv.state());

        let buf = BoundedBlockStreamBuffer::new(DEFAULT_MAX_BUFFERED_FRAMES);
        let ep0 = buf.current_epoch();
        let prod_ctrl = ProducerControl::new(ep0, ProducerDirective::Paused);
        let mut state = EngineState::with_upnp(
            ep0,
            PlayDirective::Random { root: root.clone() },
            &buf,
            &prod_ctrl,
            &shared,
            Some(Arc::clone(&upnp_state)),
        );

        let uri_a = "http://127.0.0.1:59999/a.flac";
        let uri_b = "http://127.0.0.1:59999/b.flac";
        let didl_dur = |dur: &str| {
            format!(
                "<DIDL-Lite xmlns=\"urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/\"><item id=\"1\" parentID=\"0\" restricted=\"1\"><res duration=\"{dur}\">x</res></item></DIDL-Lite>"
            )
        };

        // AP-R3-1: gapless handoff A -> B, then local Pause -> Resume must restart B, not A.
        upnp_state.set_av_transport_uri(uri_a.into(), didl_dur("0:05:00"));
        upnp_state.play().unwrap();
        let play_a = shared.take_pending_command().unwrap();
        assert_eq!(state.dispatch(play_a), DispatchOutcome::Applied);
        if let PlayDirective::UpnpStream { ref request } = state.last_play {
            upnp_state.engine_mark_playing_with_session(
                &request.uri,
                Some(300.0),
                None,
                request.transport_gen,
            );
        }

        upnp_state.set_next_av_transport_uri(uri_b.into(), didl_dur("0:04:00"));
        let pre_b = upnp_state.engine_peek_next_for_prefetch(None).unwrap();
        upnp_state.engine_mark_playing_with_session(
            &pre_b.uri,
            Some(240.0),
            pre_b.prefetched_next_gen,
            pre_b.transport_gen,
        );
        state.sync_last_play_for_upnp_transition(&pre_b.uri, pre_b.transport_gen);

        assert_eq!(
            state.dispatch(ControlCommand::Pause),
            DispatchOutcome::Applied
        );
        assert_eq!(
            upnp_state.snapshot().transport_state,
            TransportState::Stopped
        );
        assert_eq!(
            state.dispatch(ControlCommand::Resume),
            DispatchOutcome::Applied
        );
        assert_eq!(
            upnp_state.snapshot().transport_state,
            TransportState::Transitioning
        );
        let resumed_b = match &state.last_play {
            PlayDirective::UpnpStream { request } => request.clone(),
            other => panic!("expected UpnpStream after Resume, got {other:?}"),
        };
        assert_eq!(resumed_b.uri, uri_b);
        assert_eq!(resumed_b.seek_offset_s, None);
        upnp_state.engine_mark_playing_with_session(
            &resumed_b.uri,
            Some(240.0),
            None,
            resumed_b.transport_gen,
        );
        let snap = upnp_state.snapshot();
        assert_eq!(snap.transport_state, TransportState::Playing);
        assert_eq!(snap.current.as_ref().unwrap().uri, uri_b);

        // AP-R3-2 (a): UPnP Pause preserves elapsed_s; local Resume matches RelTime.
        std::thread::sleep(Duration::from_millis(120));
        upnp_state.pause();
        let pause_upnp = shared.take_pending_command().unwrap();
        assert_eq!(state.dispatch(pause_upnp), DispatchOutcome::Applied);
        let paused_rel = upnp_state.snapshot().elapsed_s;
        assert!(
            paused_rel >= 0.08,
            "expected elapsed >= 0.08, got {paused_rel}"
        );
        assert_eq!(
            state.dispatch(ControlCommand::Resume),
            DispatchOutcome::Applied
        );
        let resumed_paused = match &state.last_play {
            PlayDirective::UpnpStream { request } => request.clone(),
            other => panic!("expected UpnpStream after Resume, got {other:?}"),
        };
        let off = resumed_paused
            .seek_offset_s
            .expect("local Resume from PAUSED_PLAYBACK must carry seek_offset_s");
        assert!((off - paused_rel).abs() < 0.05);
        upnp_state.engine_mark_playing_with_session(
            &resumed_paused.uri,
            Some(240.0),
            None,
            resumed_paused.transport_gen,
        );
        assert!((upnp_state.snapshot().elapsed_s - off).abs() < 0.25);

        // AP-R3-2 (b): Seek(90s) -> local Pause (preempt zeroes elapsed) -> Resume starts at 0.
        upnp_state.seek("REL_TIME", "00:01:30").unwrap();
        let seek_cmd = shared.take_pending_command().unwrap();
        assert_eq!(state.dispatch(seek_cmd), DispatchOutcome::Applied);
        if let PlayDirective::UpnpStream { ref request } = state.last_play {
            upnp_state.engine_mark_playing_with_session(
                &request.uri,
                Some(240.0),
                None,
                request.transport_gen,
            );
        }
        assert_eq!(
            state.dispatch(ControlCommand::Pause),
            DispatchOutcome::Applied
        );
        assert_eq!(
            state.dispatch(ControlCommand::Resume),
            DispatchOutcome::Applied
        );
        let resumed_after_preempt = match &state.last_play {
            PlayDirective::UpnpStream { request } => request.clone(),
            other => panic!("expected UpnpStream after Resume, got {other:?}"),
        };
        assert_eq!(resumed_after_preempt.seek_offset_s, None);
        upnp_state.engine_mark_playing_with_session(
            &resumed_after_preempt.uri,
            Some(240.0),
            None,
            resumed_after_preempt.transport_gen,
        );
        assert!(upnp_state.snapshot().elapsed_s < 0.5);

        // AP-R3-3: CP Stop or Play arriving while paused causes Resume to be rejected cleanly.
        assert_eq!(
            state.dispatch(ControlCommand::Pause),
            DispatchOutcome::Applied
        );
        upnp_state.stop();
        let gen_after_stop = upnp_state.current_transport_gen();
        assert_eq!(
            state.dispatch(ControlCommand::Resume),
            DispatchOutcome::Rejected
        );
        assert!(state.is_paused);
        assert_eq!(
            upnp_state.snapshot().transport_state,
            TransportState::Stopped
        );
        assert_eq!(upnp_state.current_transport_gen(), gen_after_stop);
        let _ = shared.take_pending_command();

        upnp_state.play().unwrap();
        let gen_after_play = upnp_state.current_transport_gen();
        assert_eq!(
            state.dispatch(ControlCommand::Resume),
            DispatchOutcome::Rejected
        );
        assert!(state.is_paused);
        assert_eq!(
            upnp_state.snapshot().transport_state,
            TransportState::Transitioning
        );
        assert_eq!(upnp_state.current_transport_gen(), gen_after_play);

        upnp_srv.shutdown();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn previous_walks_history_without_ping_pong_and_seek_dispatches_safely() {
        let root = std::env::temp_dir().join(format!("ap_prev_and_seek_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let t1 = root.join("01_a.flac");
        let t2 = root.join("02_b.flac");
        let t3 = root.join("03_c.flac");
        for p in [&t1, &t2, &t3] {
            std::fs::write(p, b"").unwrap();
        }

        let buf = BoundedBlockStreamBuffer::new(32);
        let shared = SharedControl::new(root.clone(), "Test DAC");
        let init = PlayDirective::Sequential {
            root: root.clone(),
            seq_gen: 1,
            start_after: None,
            folder_only: false,
            skip_count: 0,
        };
        let ep0 = buf.reset_and_flush();
        let ctrl = ProducerControl::new(ep0, ProducerDirective::Active(init.clone()));
        let mut state = EngineState::new(ep0, init, &buf, &ctrl, &shared);

        state.record_anchor(t1.clone());
        state.record_anchor(t2.clone());
        state.record_anchor(t3.clone());
        assert_eq!(state.history, VecDeque::from([t1.clone(), t2.clone()]));

        // First Previous pops t2 and re-anchors Sequential after t2.
        assert_eq!(
            state.dispatch(ControlCommand::Previous),
            DispatchOutcome::Applied
        );
        match &state.last_play {
            PlayDirective::ResumeThen { track, then } => {
                assert_eq!(track, &t2);
                assert!(matches!(
                    then.as_ref(),
                    PlayDirective::Sequential { start_after: Some(a), .. } if a == &t2
                ));
            }
            other => panic!("expected ResumeThen(t2), got {other:?}"),
        }
        // Consumer confirming TrackStart(t2) must NOT push t2 back onto history.
        state.record_anchor(t2.clone());
        assert_eq!(state.history, VecDeque::from([t1.clone()]));

        // Second Previous pops t1 (no ping-pong back to t3!).
        assert_eq!(
            state.dispatch(ControlCommand::Previous),
            DispatchOutcome::Applied
        );
        match &state.last_play {
            PlayDirective::ResumeThen { track, .. } => assert_eq!(track, &t1),
            other => panic!("expected ResumeThen(t1), got {other:?}"),
        }
        state.record_anchor(t1.clone());
        assert!(state.history.is_empty());

        // Third Previous with empty history restarts current track t1.
        assert_eq!(
            state.dispatch(ControlCommand::Previous),
            DispatchOutcome::Applied
        );
        match &state.last_play {
            PlayDirective::ResumeThen { track, .. } => assert_eq!(track, &t1),
            other => panic!("expected restart ResumeThen(t1), got {other:?}"),
        }

        // Seek while playing emits SeekThen with exact offset and re-anchored Sequential `then`.
        assert_eq!(
            state.dispatch(ControlCommand::SeekMs(45_500)),
            DispatchOutcome::Applied
        );
        match &state.last_play {
            PlayDirective::SeekThen {
                track,
                seek_offset_ms,
                then,
            } => {
                assert_eq!(track, &t1);
                assert_eq!(*seek_offset_ms, 45_500);
                assert!(matches!(
                    then.as_ref(),
                    PlayDirective::Sequential { start_after: Some(a), .. } if a == &t1
                ));
            }
            other => panic!("expected SeekThen(t1, 45500), got {other:?}"),
        }

        // Seek while paused is rejected without changing state.
        assert_eq!(
            state.dispatch(ControlCommand::Pause),
            DispatchOutcome::Applied
        );
        assert_eq!(
            state.dispatch(ControlCommand::SeekMs(10_000)),
            DispatchOutcome::Rejected
        );

        // Live StreamCapture rejects both Previous and SeekMs.
        state.start_directive(
            PlayDirective::StreamCapture {
                request: StreamCaptureRequest {
                    generation: 1,
                    sample_rate_hz: 48_000,
                    channels: 2,
                    bits_per_sample: 24,
                    valid_bits_per_sample: 24,
                    caller_name: "Test".to_string(),
                    caller_pid: 1,
                },
            },
            true,
        );
        assert_eq!(
            state.dispatch(ControlCommand::Previous),
            DispatchOutcome::Rejected
        );
        assert_eq!(
            state.dispatch(ControlCommand::SeekMs(5_000)),
            DispatchOutcome::Rejected
        );

        // UPnP SeekMs delegates to UpnpRendererState::engine_seek_current without double-enqueue.
        let mut upnp_srv = UpnpRendererServer::start(
            Arc::clone(&shared),
            UpnpRendererConfig {
                friendly_name: "UPnP Prev/Seek Test".to_string(),
                port: None,
                bind_ip: Some(std::net::Ipv4Addr::LOCALHOST),
                enable_ssdp: false,
            },
        )
        .unwrap();
        let upnp_state = Arc::clone(upnp_srv.state());
        state.upnp_state = Some(Arc::clone(&upnp_state));
        let didl = "<DIDL-Lite xmlns=\"urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/\"><item id=\"1\" parentID=\"0\" restricted=\"1\"><res duration=\"0:04:00\">x</res></item></DIDL-Lite>".to_string();
        upnp_state.set_av_transport_uri("http://198.51.100.10:9000/track.flac".into(), didl);
        let _ = shared.take_pending_command();
        upnp_state.play().unwrap();
        let play_cmd = shared.take_pending_command().unwrap();
        assert_eq!(state.dispatch(play_cmd), DispatchOutcome::Applied);
        if let PlayDirective::UpnpStream { ref request } = state.last_play {
            upnp_state.engine_mark_playing_with_session(
                &request.uri,
                Some(240.0),
                None,
                request.transport_gen,
            );
        }
        assert_eq!(
            state.dispatch(ControlCommand::SeekMs(75_000)),
            DispatchOutcome::Applied
        );
        assert_eq!(shared.take_pending_command(), None);
        match &state.last_play {
            PlayDirective::UpnpStream { request } => {
                assert_eq!(request.seek_offset_s, Some(75.0));
            }
            other => panic!("expected UpnpStream after SeekMs, got {other:?}"),
        }
        assert_eq!(
            state.dispatch(ControlCommand::Previous),
            DispatchOutcome::Applied
        );
        assert_eq!(shared.take_pending_command(), None);
        match &state.last_play {
            PlayDirective::UpnpStream { request } => {
                assert_eq!(request.seek_offset_s, None);
            }
            other => panic!("expected UpnpStream restarted at 0s, got {other:?}"),
        }

        upnp_srv.shutdown();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn supervisor_restart_transitions_engine_status_and_preserves_port_and_cookie() {
        use crate::control_backend::EngineSupervisorHooks;
        use audiophile_player_control::state::EngineStatusInfo;
        use audiophile_player_control::state::RestartWhen;
        use std::io::{Read, Write};
        use std::net::TcpStream;

        let dir = std::env::temp_dir().join(format!(
            "ap_supervisor_cookie_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let shared = SharedControl::new(dir.clone(), "Mock DAC");
        shared.set_api_token("deadbeef".to_string());
        shared.set_engine_status(EngineStatusInfo::running());
        let handle = UpnpStateHandle::new(None);
        let hub = SupervisorHub::new(Arc::clone(&shared), handle, UpnpCliOverride::default());
        let mut srv = ControlServer::start(Arc::clone(&shared), None).unwrap();
        let port = srv.addr().port();

        let nonce = shared.issue_login_nonce().unwrap();
        let mut s = TcpStream::connect(srv.addr()).unwrap();
        write!(
            s,
            "GET /login?nonce={nonce} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"
        )
        .unwrap();
        let mut login_resp = String::new();
        s.read_to_string(&mut login_resp).unwrap();
        let cookie = login_resp
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.trim()
                    .eq_ignore_ascii_case("set-cookie")
                    .then(|| v.split(';').next().unwrap().trim().to_string())
            })
            .unwrap();

        let eff = hub.request_engine_restart(RestartWhen::Now);
        assert_eq!(eff, RestartWhen::Now);
        assert!(hub.take_restart_now());
        assert_eq!(
            shared
                .api_v1_status_json()
                .get("engine")
                .and_then(|e| e.get("state"))
                .and_then(JsonValue::as_str),
            Some("restarting")
        );

        hub.clear_restart_flags();
        shared.set_engine_status(EngineStatusInfo::running());

        assert_eq!(srv.addr().port(), port);
        let mut s2 = TcpStream::connect(srv.addr()).unwrap();
        write!(
            s2,
            "GET /api/v1/status HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nCookie: {cookie}\r\n\r\n"
        )
        .unwrap();
        let mut st_resp = String::new();
        s2.read_to_string(&mut st_resp).unwrap();
        assert!(
            st_resp.starts_with("HTTP/1.1 200 OK"),
            "session cookie must stay valid across in-process restart: {st_resp}"
        );
        let body = st_resp.split_once("\r\n\r\n").unwrap().1;
        let parsed = JsonValue::parse(body).unwrap();
        assert_eq!(
            parsed
                .get("engine")
                .and_then(|e| e.get("state"))
                .and_then(JsonValue::as_str),
            Some("running")
        );

        srv.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    struct FakeWaitSink {
        mode: Arc<Mutex<VecDeque<FakeWaitSinkBehavior>>>,
        played_count: Arc<std::sync::atomic::AtomicUsize>,
        controller: Option<Arc<ShutdownController>>,
        stop_on_second_play: bool,
        open_idx: usize,
        stop_flag: Arc<AtomicBool>,
    }

    enum FakeWaitSinkBehavior {
        DisconnectAfterFirstBlock(Arc<std::sync::atomic::AtomicBool>),
        PlayThenStop(Arc<ShutdownController>),
    }

    impl BlockStreamAudioSink for FakeWaitSink {
        fn play_block_stream<F>(
            &mut self,
            _sample_rate_hz: u32,
            _wire_format: DacWireFormat,
            mut next_block: F,
        ) -> Result<PlaybackStats, OutputError>
        where
            F: FnMut() -> audiophile_player_output_win::wdm_ks::StreamBlock,
        {
            self.played_count.fetch_add(1, Ordering::SeqCst);
            let behavior = self.mode.lock().unwrap().pop_front();
            match behavior {
                Some(FakeWaitSinkBehavior::DisconnectAfterFirstBlock(flag)) => {
                    for _ in 0..200 {
                        if let audiophile_player_output_win::wdm_ks::StreamBlock::Ready(_) =
                            next_block()
                        {
                            break;
                        }
                        if self.stop_flag.load(Ordering::SeqCst) {
                            break;
                        }
                        thread::sleep(Duration::from_millis(5));
                    }
                    flag.store(true, Ordering::SeqCst);
                    Err(OutputError::DeviceNotFound("USB unplugged".to_string()))
                }
                Some(FakeWaitSinkBehavior::PlayThenStop(ctrl)) => {
                    ctrl.trigger(ShutdownSignal::ApiShutdown);
                    Ok(PlaybackStats::default())
                }
                None => {
                    let _ = self.open_idx;
                    let _ = self.stop_on_second_play;
                    if let Some(ref ctrl) = self.controller {
                        ctrl.trigger(ShutdownSignal::ApiShutdown);
                    }
                    Ok(PlaybackStats::default())
                }
            }
        }
    }

    fn make_fake_prepared_gen(
        music_dir: &Path,
        dac_name: &str,
        sink: FakeWaitSink,
    ) -> PreparedGeneration<FakeWaitSink> {
        let stop_handle = Arc::clone(&sink.stop_flag);
        let caps = audiophile_player_core::format::DacOutputCapabilities::native_8fs_capped(None);
        let shared_dac_caps = Arc::new(std::sync::RwLock::new(caps));
        let pipeline = AudioPipeline::new(UpsamplerPolicy::default())
            .unwrap()
            .with_shared_dac_capabilities(Arc::clone(&shared_dac_caps));
        PreparedGeneration {
            loaded_cfg: audiophile_player_core::config::LoadedPlayerConfig {
                config: PlayerConfig::default(),
                source_path: None,
            },
            effective_max_rate: None,
            optimization: OptimizationLevel::Normal,
            music_dir: music_dir.to_path_buf(),
            ultimate_ctx: None,
            sink,
            dac_name: dac_name.to_string(),
            stop_handle,
            backend_label: "WASAPI Exclusive",
            deferred_probe_needed: false,
            shared_dac_caps,
            pipeline,
            resolved_filters_mode: None,
            capture_enabled: false,
            effective_options_json: JsonValue::Object(Vec::new()),
        }
    }

    fn fast_wait_timings(auto_resume: Duration, dac_backoff: Vec<Duration>) -> WaitTimings {
        WaitTimings {
            dac_backoff,
            folder_retry: Duration::from_millis(20),
            folder_retry_display_s: 30,
            dac_lost_auto_resume: auto_resume,
            hotplug_settle_delay: Duration::ZERO,
            use_wasapi_watcher: false,
            spawn_capture_monitor: false,
        }
    }

    fn write_sine_flac(path: &Path, rate: u32, duration_s: usize, freq_hz: f64, amp: f64) {
        use flac_codec::encode::{FlacSampleWriter, Options};
        use std::f64::consts::PI;

        let total_frames = (rate as usize) * duration_s;
        let mut writer = FlacSampleWriter::create(
            path,
            Options::default(),
            rate,
            16,
            2,
            Some((total_frames * 2) as u64),
        )
        .expect("create flac");
        let chunk = 8_192_usize;
        let mut interleaved = vec![0_i32; chunk * 2];
        let mut pos = 0_usize;
        while pos < total_frames {
            let take = (total_frames - pos).min(chunk);
            for i in 0..take {
                let t = ((pos + i) as f64) / f64::from(rate);
                let v = (amp * (2.0 * PI * freq_hz * t).sin() * 32_768.0)
                    .round()
                    .clamp(-32_768.0, 32_767.0) as i32;
                interleaved[i * 2] = v;
                interleaved[i * 2 + 1] = v;
            }
            writer.write(&interleaved[..take * 2]).unwrap();
            pos += take;
        }
        writer.finalize().unwrap();
    }

    #[test]
    fn supervisor_waits_for_dac_not_found_three_times_then_runs_and_defers_upnp() {
        let root = std::env::temp_dir().join(format!(
            "ap_sup_wait_dac_{}_{}",
            std::process::id(),
            now_unix_secs()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let t1 = root.join("01_tone.flac");
        write_sine_flac(&t1, 44_100, 2, 440.0, 0.35);

        let shared = SharedControl::new(root.clone(), "Mojo 2");
        let upnp_handle = UpnpStateHandle::new(None);
        let sup = SupervisorHub::new(
            Arc::clone(&shared),
            Arc::clone(&upnp_handle),
            UpnpCliOverride::default(),
        );
        let controller = Arc::new(ShutdownController::new());
        controller.attach_shared_control(Arc::clone(&shared));
        let attempts_seen = Arc::new(Mutex::new(Vec::<(String, u32)>::new()));
        let upnp_started = Arc::new(AtomicBool::new(false));
        let mut count = 0u32;

        let shared_on_run = Arc::clone(&shared);
        let upnp_on_run = Arc::clone(&upnp_started);
        let ctrl_on_run = Arc::clone(&controller);
        let sup_check = Arc::clone(&sup);
        let attempts_check = Arc::clone(&attempts_seen);
        let res = run_supervisor_loop(
            &shared,
            &sup,
            &upnp_handle,
            &controller,
            "http://127.0.0.1:0",
            &fast_wait_timings(Duration::from_secs(60), vec![Duration::from_millis(15)]),
            |_| {
                count += 1;
                if count <= 3 {
                    assert!(
                        !upnp_on_run.load(Ordering::SeqCst),
                        "UPnP must not start before engine reaches running"
                    );
                    if count > 1
                        && let Some(es) = shared_on_run.engine_status()
                    {
                        attempts_check.lock().unwrap().push((es.state, es.attempts));
                    }
                    Err(PrepareError::DacNotFound {
                        wanted_dac: Some("Mojo 2".to_string()),
                        detail: "not found".to_string(),
                    })
                } else {
                    if let Some(es) = shared_on_run.engine_status() {
                        attempts_check.lock().unwrap().push((es.state, es.attempts));
                    }
                    let sink = FakeWaitSink {
                        mode: Arc::new(Mutex::new(VecDeque::from([
                            FakeWaitSinkBehavior::PlayThenStop(Arc::clone(&ctrl_on_run)),
                        ]))),
                        played_count: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                        controller: Some(Arc::clone(&ctrl_on_run)),
                        stop_on_second_play: false,
                        open_idx: count as usize,
                        stop_flag: Arc::new(AtomicBool::new(false)),
                    };
                    Ok(make_fake_prepared_gen(&root, "Mojo 2", sink))
                }
            },
            |_| {
                upnp_on_run.store(true, Ordering::SeqCst);
                Ok(())
            },
        );
        assert!(res.is_ok());
        assert!(upnp_started.load(Ordering::SeqCst));
        assert!(sup_check.has_reached_running());
        assert_eq!(
            *attempts_seen.lock().unwrap(),
            vec![
                ("waiting_for_dac".to_string(), 1),
                ("waiting_for_dac".to_string(), 2),
                ("waiting_for_dac".to_string(), 3),
            ]
        );
        assert_eq!(
            shared.engine_status().map(|e| e.state),
            Some("running".to_string())
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn supervisor_reports_dac_busy_plain_detail_and_recovers_on_retry() {
        let root = std::env::temp_dir().join(format!(
            "ap_sup_busy_{}_{}",
            std::process::id(),
            now_unix_secs()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        write_sine_flac(&root.join("01.flac"), 44_100, 2, 440.0, 0.35);

        let shared = SharedControl::new(root.clone(), "Mock DAC");
        let upnp_handle = UpnpStateHandle::new(None);
        let sup = SupervisorHub::new(
            Arc::clone(&shared),
            Arc::clone(&upnp_handle),
            UpnpCliOverride::default(),
        );
        let controller = Arc::new(ShutdownController::new());
        controller.attach_shared_control(Arc::clone(&shared));
        let step = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let details = Arc::new(Mutex::new(Vec::<String>::new()));

        let sup_bg = Arc::clone(&sup);
        let shared_bg = Arc::clone(&shared);
        let step_bg = Arc::clone(&step);
        let details_bg = Arc::clone(&details);
        let ctrl_bg = Arc::clone(&controller);
        let root_bg = root.clone();

        let worker = thread::spawn(move || {
            use crate::control_backend::EngineSupervisorHooks;
            // Wait for attempt 1 (AUDCLNT_E_DEVICE_IN_USE)
            for _ in 0..200 {
                if let Some(es) = shared_bg.engine_status()
                    && es.state == "waiting_for_dac"
                    && es.attempts == 1
                {
                    details_bg
                        .lock()
                        .unwrap()
                        .push(es.detail.unwrap_or_default());
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
            // Trigger retry_now while still busy (attempt 2: AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED)
            assert!(!sup_bg.retry_now());
            if let Some(es) = shared_bg.engine_status() {
                details_bg
                    .lock()
                    .unwrap()
                    .push(es.detail.unwrap_or_default());
            }
            // Flip to available and retry_now should return true and reach running.
            step_bg.store(2, Ordering::SeqCst);
            assert!(sup_bg.retry_now());
            let _ = ctrl_bg;
            let _ = root_bg;
        });

        let ctrl_run = Arc::clone(&controller);
        let res = run_supervisor_loop(
            &shared,
            &sup,
            &upnp_handle,
            &controller,
            "http://127.0.0.1:0",
            &fast_wait_timings(Duration::from_secs(60), vec![Duration::from_secs(30)]),
            |_| {
                let s = step.fetch_add(1, Ordering::SeqCst);
                if s == 0 {
                    Err(PrepareError::DacBusy {
                        wanted_dac: Some("Mock DAC".to_string()),
                        detail: format_device_busy_detail(
                            0x8889_000A,
                            "AUDCLNT_E_DEVICE_IN_USE",
                            true,
                        ),
                    })
                } else if s == 1 {
                    Err(PrepareError::DacBusy {
                        wanted_dac: Some("Mock DAC".to_string()),
                        detail: format_device_busy_detail(
                            AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED_U32,
                            "AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED",
                            true,
                        ),
                    })
                } else {
                    let sink = FakeWaitSink {
                        mode: Arc::new(Mutex::new(VecDeque::from([
                            FakeWaitSinkBehavior::PlayThenStop(Arc::clone(&ctrl_run)),
                        ]))),
                        played_count: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                        controller: Some(Arc::clone(&ctrl_run)),
                        stop_on_second_play: false,
                        open_idx: 3,
                        stop_flag: Arc::new(AtomicBool::new(false)),
                    };
                    Ok(make_fake_prepared_gen(&root, "Mock DAC", sink))
                }
            },
            |_| Ok(()),
        );
        worker.join().unwrap();
        assert!(res.is_ok());

        let captured = details.lock().unwrap();
        assert_eq!(captured.len(), 2);
        assert!(
            captured[0].contains("in use by another app (exclusive)"),
            "unexpected busy detail: {}",
            captured[0]
        );
        assert!(
            captured[1].contains("Allow applications to take exclusive control"),
            "unexpected exclusive-disabled detail: {}",
            captured[1]
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn supervisor_dac_lost_re_resolves_by_name_and_auto_resumes_within_window() {
        let root = std::env::temp_dir().join(format!(
            "ap_sup_dac_lost_ok_{}_{}",
            std::process::id(),
            now_unix_secs()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        write_sine_flac(&root.join("01.flac"), 44_100, 2, 440.0, 0.35);

        let shared = SharedControl::new(root.clone(), "Mock DAC 384");
        let upnp_handle = UpnpStateHandle::new(None);
        let sup = SupervisorHub::new(
            Arc::clone(&shared),
            Arc::clone(&upnp_handle),
            UpnpCliOverride::default(),
        );
        let controller = Arc::new(ShutdownController::new());
        controller.attach_shared_control(Arc::clone(&shared));
        let preferred_seen = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
        let saw_dac_lost_status = Arc::new(AtomicBool::new(false));
        let unplugged = Arc::new(AtomicBool::new(false));
        let resumed_plays = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut prepare_calls = 0u32;

        let shared_c = Arc::clone(&shared);
        let saw_lost_c = Arc::clone(&saw_dac_lost_status);
        let ctrl_c = Arc::clone(&controller);
        let pref_c = Arc::clone(&preferred_seen);
        let unplugged_c = Arc::clone(&unplugged);
        let plays_c = Arc::clone(&resumed_plays);
        let res = run_supervisor_loop(
            &shared,
            &sup,
            &upnp_handle,
            &controller,
            "http://127.0.0.1:0",
            &fast_wait_timings(Duration::from_secs(60), vec![Duration::from_millis(15)]),
            |preferred_dac| {
                prepare_calls += 1;
                pref_c
                    .lock()
                    .unwrap()
                    .push(preferred_dac.map(str::to_string));
                if prepare_calls == 1 {
                    let sink = FakeWaitSink {
                        mode: Arc::new(Mutex::new(VecDeque::from([
                            FakeWaitSinkBehavior::DisconnectAfterFirstBlock(Arc::clone(
                                &unplugged_c,
                            )),
                        ]))),
                        played_count: Arc::clone(&plays_c),
                        controller: Some(Arc::clone(&ctrl_c)),
                        stop_on_second_play: false,
                        open_idx: 1,
                        stop_flag: Arc::new(AtomicBool::new(false)),
                    };
                    Ok(make_fake_prepared_gen(&root, "Mock DAC 384", sink))
                } else if prepare_calls == 2 {
                    Err(PrepareError::DacNotFound {
                        wanted_dac: preferred_dac.map(str::to_string),
                        detail: "still unplugged".to_string(),
                    })
                } else {
                    if let Some(es) = shared_c.engine_status()
                        && es.state == "dac_lost"
                    {
                        saw_lost_c.store(true, Ordering::SeqCst);
                    }
                    let sink = FakeWaitSink {
                        mode: Arc::new(Mutex::new(VecDeque::from([
                            FakeWaitSinkBehavior::PlayThenStop(Arc::clone(&ctrl_c)),
                        ]))),
                        played_count: Arc::clone(&plays_c),
                        controller: Some(Arc::clone(&ctrl_c)),
                        stop_on_second_play: true,
                        open_idx: 3,
                        stop_flag: Arc::new(AtomicBool::new(false)),
                    };
                    Ok(make_fake_prepared_gen(&root, "Mock DAC 384", sink))
                }
            },
            |_| Ok(()),
        );
        assert!(res.is_ok());
        assert!(unplugged.load(Ordering::SeqCst));
        assert!(saw_dac_lost_status.load(Ordering::SeqCst));
        assert_eq!(
            *preferred_seen.lock().unwrap(),
            vec![
                None,
                Some("Mock DAC 384".to_string()),
                Some("Mock DAC 384".to_string()),
            ]
        );
        assert!(
            resumed_plays.load(Ordering::SeqCst) >= 2,
            "expected auto-resume playback after reconnect within window"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn supervisor_dac_lost_stays_paused_after_five_minute_window() {
        let root = std::env::temp_dir().join(format!(
            "ap_sup_dac_lost_pause_{}_{}",
            std::process::id(),
            now_unix_secs()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        write_sine_flac(&root.join("01.flac"), 44_100, 2, 440.0, 0.35);

        let shared = SharedControl::new(root.clone(), "Mock DAC 384");
        let upnp_handle = UpnpStateHandle::new(None);
        let sup = SupervisorHub::new(
            Arc::clone(&shared),
            Arc::clone(&upnp_handle),
            UpnpCliOverride::default(),
        );
        let controller = Arc::new(ShutdownController::new());
        controller.attach_shared_control(Arc::clone(&shared));
        let unplugged = Arc::new(AtomicBool::new(false));
        let resumed_plays = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let prepare_calls = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let prepare_calls_p = Arc::clone(&prepare_calls);
        let prepare_calls_r = Arc::clone(&prepare_calls);

        let shared_on_run = Arc::clone(&shared);
        let ctrl_on_run = Arc::clone(&controller);
        let unplugged_c = Arc::clone(&unplugged);
        let plays_c = Arc::clone(&resumed_plays);
        let saw_paused_on_reconnect = Arc::new(AtomicBool::new(false));
        let saw_paused_c = Arc::clone(&saw_paused_on_reconnect);
        let mut watcher_handle = None;

        let res = run_supervisor_loop(
            &shared,
            &sup,
            &upnp_handle,
            &controller,
            "http://127.0.0.1:0",
            &fast_wait_timings(Duration::from_millis(40), vec![Duration::from_millis(15)]),
            |_| {
                let call_no = prepare_calls_p.fetch_add(1, Ordering::SeqCst) + 1;
                if call_no == 1 {
                    let sink = FakeWaitSink {
                        mode: Arc::new(Mutex::new(VecDeque::from([
                            FakeWaitSinkBehavior::DisconnectAfterFirstBlock(Arc::clone(
                                &unplugged_c,
                            )),
                        ]))),
                        played_count: Arc::clone(&plays_c),
                        controller: Some(Arc::clone(&ctrl_on_run)),
                        stop_on_second_play: false,
                        open_idx: 1,
                        stop_flag: Arc::new(AtomicBool::new(false)),
                    };
                    Ok(make_fake_prepared_gen(&root, "Mock DAC 384", sink))
                } else {
                    thread::sleep(Duration::from_millis(80));
                    let sink = FakeWaitSink {
                        mode: Arc::new(Mutex::new(VecDeque::new())),
                        played_count: Arc::clone(&plays_c),
                        controller: Some(Arc::clone(&ctrl_on_run)),
                        stop_on_second_play: false,
                        open_idx: 2,
                        stop_flag: Arc::new(AtomicBool::new(false)),
                    };
                    Ok(make_fake_prepared_gen(&root, "Mock DAC 384", sink))
                }
            },
            |_| {
                if prepare_calls_r.load(Ordering::SeqCst) == 2 {
                    let sh = Arc::clone(&shared_on_run);
                    let ct = Arc::clone(&ctrl_on_run);
                    let sp = Arc::clone(&saw_paused_c);
                    watcher_handle = Some(thread::spawn(move || {
                        for _ in 0..200 {
                            if sh.engine_status().map(|e| e.state).as_deref() == Some("running") {
                                break;
                            }
                            thread::sleep(Duration::from_millis(5));
                        }
                        thread::sleep(Duration::from_millis(50));
                        if !sh.snapshot().is_playing {
                            sp.store(true, Ordering::SeqCst);
                        }
                        ct.trigger(ShutdownSignal::ApiShutdown);
                    }));
                }
                Ok(())
            },
        );
        if let Some(h) = watcher_handle {
            h.join().unwrap();
        }
        assert!(res.is_ok());
        assert!(unplugged.load(Ordering::SeqCst));
        assert!(saw_paused_on_reconnect.load(Ordering::SeqCst));
        assert_eq!(
            resumed_plays.load(Ordering::SeqCst),
            1,
            "expected reconnect after timeout window to stay paused instead of replaying"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn supervisor_music_folder_missing_wakes_on_drive_arrival() {
        let root = std::env::temp_dir().join(format!(
            "ap_sup_missing_dir_{}_{}",
            std::process::id(),
            now_unix_secs()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        write_sine_flac(&root.join("01.flac"), 44_100, 2, 440.0, 0.35);

        let shared = SharedControl::new(root.clone(), "Mock DAC");
        let upnp_handle = UpnpStateHandle::new(None);
        let sup = SupervisorHub::new(
            Arc::clone(&shared),
            Arc::clone(&upnp_handle),
            UpnpCliOverride::default(),
        );
        let controller = Arc::new(ShutdownController::new());
        controller.attach_shared_control(Arc::clone(&shared));
        let folder_ready = Arc::new(AtomicBool::new(false));
        let saw_missing = Arc::new(AtomicBool::new(false));

        let sup_bg = Arc::clone(&sup);
        let shared_bg = Arc::clone(&shared);
        let ready_bg = Arc::clone(&folder_ready);
        let saw_missing_bg = Arc::clone(&saw_missing);
        let wake_thread = thread::spawn(move || {
            for _ in 0..200 {
                if let Some(es) = shared_bg.engine_status()
                    && es.state == "music_folder_missing"
                {
                    assert_eq!(es.detail.as_deref(), Some(r"Z:\MissingMusic"));
                    saw_missing_bg.store(true, Ordering::SeqCst);
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
            ready_bg.store(true, Ordering::SeqCst);
            sup_bg.notify_wake();
        });

        let ctrl_c = Arc::clone(&controller);
        let ready_c = Arc::clone(&folder_ready);
        let timings = WaitTimings {
            dac_backoff: vec![Duration::from_secs(30)],
            folder_retry: Duration::from_secs(30),
            folder_retry_display_s: 30,
            dac_lost_auto_resume: Duration::from_secs(60),
            hotplug_settle_delay: Duration::ZERO,
            use_wasapi_watcher: false,
            spawn_capture_monitor: false,
        };
        let t0 = Instant::now();
        let res = run_supervisor_loop(
            &shared,
            &sup,
            &upnp_handle,
            &controller,
            "http://127.0.0.1:0",
            &timings,
            |_| {
                if !ready_c.load(Ordering::SeqCst) {
                    Err(PrepareError::MusicFolderMissing {
                        path: PathBuf::from(r"Z:\MissingMusic"),
                    })
                } else {
                    let sink = FakeWaitSink {
                        mode: Arc::new(Mutex::new(VecDeque::from([
                            FakeWaitSinkBehavior::PlayThenStop(Arc::clone(&ctrl_c)),
                        ]))),
                        played_count: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                        controller: Some(Arc::clone(&ctrl_c)),
                        stop_on_second_play: false,
                        open_idx: 1,
                        stop_flag: Arc::new(AtomicBool::new(false)),
                    };
                    Ok(make_fake_prepared_gen(&root, "Mock DAC", sink))
                }
            },
            |_| Ok(()),
        );
        wake_thread.join().unwrap();
        assert!(res.is_ok());
        assert!(saw_missing.load(Ordering::SeqCst));
        assert!(
            t0.elapsed() < Duration::from_secs(5),
            "notify_wake must interrupt the 30s music_folder_missing poll immediately"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn pause_mid_track_preserves_resume_position_and_emits_seek_then() {
        let root = std::env::temp_dir().join(format!(
            "ap_pause_resume_pos_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let t1 = root.join("01.flac");
        std::fs::write(&t1, b"").unwrap();

        let buf = BoundedBlockStreamBuffer::new(DEFAULT_MAX_BUFFERED_FRAMES);
        let ep0 = buf.current_epoch();
        let init = PlayDirective::Sequential {
            root: root.clone(),
            seq_gen: 1,
            start_after: None,
            folder_only: false,
            skip_count: 0,
        };
        let prod_ctrl = ProducerControl::new(ep0, ProducerDirective::Active(init.clone()));
        let shared = SharedControl::new(root.clone(), "Mock DAC");
        let mut state = EngineState::new(ep0, init, &buf, &prod_ctrl, &shared);

        // Case 1: Pause mid-track (>= 0.5 s) saves paused_track + resume_position_s -> SeekThen.
        state.record_anchor(t1.clone());
        shared.set_playing_rich(
            PlayModeLabel::Sequential,
            t1.display().to_string(),
            Some(t1.clone()),
            Some(CurrentTrackMeta {
                title: Some("Track One".to_string()),
                ..CurrentTrackMeta::default()
            }),
            "16/44100 Hz".to_string(),
            None,
            None,
            None,
            None,
            None,
            12.5,
            Some(120.0),
        );
        assert_eq!(
            state.dispatch(ControlCommand::Pause),
            DispatchOutcome::Applied
        );
        let st = shared.api_v1_status_json();
        assert_eq!(
            st.get("paused_track").and_then(JsonValue::as_str),
            Some(t1.to_string_lossy().as_ref())
        );
        let saved_pos = st
            .get("resume_position_s")
            .and_then(JsonValue::as_f64)
            .expect("resume_position_s must be saved on pause");
        assert!(saved_pos >= 12.5, "got {saved_pos}");

        assert_eq!(
            state.dispatch(ControlCommand::Resume),
            DispatchOutcome::Applied
        );
        match &state.last_play {
            PlayDirective::SeekThen {
                track,
                seek_offset_ms,
                then,
            } => {
                assert_eq!(track, &t1);
                assert!(*seek_offset_ms >= 12_500, "got {seek_offset_ms}");
                assert!(matches!(then.as_ref(), PlayDirective::Sequential { .. }));
            }
            other => panic!("expected SeekThen on mid-track resume, got {other:?}"),
        }

        // Case 2: Pause at 0.0 s (< 0.5 s threshold) emits ResumeThen.
        shared.set_playing_rich(
            PlayModeLabel::Sequential,
            t1.display().to_string(),
            Some(t1.clone()),
            None,
            "16/44100 Hz".to_string(),
            None,
            None,
            None,
            None,
            None,
            0.0,
            Some(120.0),
        );
        assert_eq!(
            state.dispatch(ControlCommand::Pause),
            DispatchOutcome::Applied
        );
        assert_eq!(
            state.dispatch(ControlCommand::Resume),
            DispatchOutcome::Applied
        );
        assert!(
            matches!(
                &state.last_play,
                PlayDirective::ResumeThen { track, then }
                if track == &t1 && matches!(then.as_ref(), PlayDirective::Sequential { .. })
            ),
            "expected ResumeThen at < 0.5s, got {:?}",
            state.last_play
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn play_from_starts_at_requested_track_for_sequential_and_random() {
        let root = std::env::temp_dir().join(format!(
            "ap_play_from_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let t2 = root.join("02.flac");
        std::fs::write(&t2, b"flac").unwrap();

        let buf = BoundedBlockStreamBuffer::new(DEFAULT_MAX_BUFFERED_FRAMES);
        let ep0 = buf.current_epoch();
        let init = PlayDirective::Random { root: root.clone() };
        let prod_ctrl = ProducerControl::new(ep0, ProducerDirective::Active(init.clone()));
        let shared = SharedControl::new(root.clone(), "Mock DAC");
        let mut state = EngineState::new(ep0, init, &buf, &prod_ctrl, &shared);

        assert_eq!(
            state.dispatch(ControlCommand::PlaySequentialFrom {
                dir: root.clone(),
                start_file: t2.clone(),
            }),
            DispatchOutcome::Applied
        );
        match &state.last_play {
            PlayDirective::ResumeThen { track, then } => {
                assert_eq!(track, &t2);
                match then.as_ref() {
                    PlayDirective::Sequential { start_after, .. } => {
                        assert_eq!(start_after.as_ref(), Some(&t2));
                    }
                    other => panic!("expected Sequential continuation, got {other:?}"),
                }
            }
            other => panic!("expected ResumeThen for PlaySequentialFrom, got {other:?}"),
        }

        assert_eq!(
            state.dispatch(ControlCommand::PlayRandomFrom {
                dir: root.clone(),
                start_file: t2.clone(),
            }),
            DispatchOutcome::Applied
        );
        assert!(matches!(
            &state.last_play,
            PlayDirective::ResumeThen { track, then }
            if track == &t2 && matches!(then.as_ref(), PlayDirective::Random { .. })
        ));

        // Non-existent start_file must be rejected cleanly.
        assert_eq!(
            state.dispatch(ControlCommand::PlaySequentialFrom {
                dir: root.clone(),
                start_file: root.join("missing.flac"),
            }),
            DispatchOutcome::Rejected
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn producer_populates_upcoming_queue_for_sequential_and_random() {
        let root = std::env::temp_dir().join(format!(
            "ap_producer_queue_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let files: Vec<PathBuf> = (1..=4)
            .map(|i| {
                let p = root.join(format!("0{i}.flac"));
                write_sine_flac(&p, 44_100, 1, 440.0 + (i as f64) * 50.0, 0.1);
                p
            })
            .collect();

        let pipeline = AudioPipeline::new(UpsamplerPolicy {
            filter_override: Some(FilterArchetype::Null),
            ..UpsamplerPolicy::default()
        })
        .unwrap();
        let buf = BoundedBlockStreamBuffer::new(DEFAULT_MAX_BUFFERED_FRAMES);
        let ep_seq = buf.current_epoch();
        let prod_ctrl = ProducerControl::new(
            ep_seq,
            ProducerDirective::Active(PlayDirective::Sequential {
                root: root.clone(),
                seq_gen: 1,
                start_after: None,
                folder_only: false,
                skip_count: 0,
            }),
        );
        let shared = SharedControl::new(root.clone(), "Mock DAC");
        let buf_bg = Arc::clone(&buf);
        let ctrl_bg = Arc::clone(&prod_ctrl);
        let shared_bg = Arc::clone(&shared);
        let producer = thread::spawn(move || {
            producer_loop(pipeline, ctrl_bg, buf_bg, shared_bg);
        });

        let mut seq_upcoming = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Some(StreamEvent::TrackStart {
                path,
                upcoming_tracks,
                ..
            }) = buf.pop_for_epoch_timeout(ep_seq, Duration::from_millis(100))
            {
                assert_eq!(path, files[0]);
                seq_upcoming = upcoming_tracks;
                break;
            }
        }
        assert_eq!(seq_upcoming, files);

        // Switch to Random and confirm upcoming queue contains chosen + distinct next tracks.
        let ep_rnd = buf.reset_and_flush();
        prod_ctrl.set(
            ep_rnd,
            ProducerDirective::Active(PlayDirective::Random { root: root.clone() }),
        );
        let mut rnd_upcoming = Vec::new();
        let deadline2 = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline2 {
            if let Some(StreamEvent::TrackStart {
                path,
                upcoming_tracks,
                ..
            }) = buf.pop_for_epoch_timeout(ep_rnd, Duration::from_millis(100))
            {
                assert_eq!(upcoming_tracks.first(), Some(&path));
                rnd_upcoming = upcoming_tracks;
                break;
            }
        }
        assert_eq!(rnd_upcoming.len(), 10);
        assert!(rnd_upcoming.iter().all(|p| files.contains(p)));

        prod_ctrl.set(ep_rnd.wrapping_add(1), ProducerDirective::Shutdown);
        buf.close();
        producer.join().unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }
}
