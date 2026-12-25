// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Windows WASAPI microphone/input capture (`eCapture` / UMIK-1) reusing `audiophile-player-output-win`'s COM
//! scaffolding (`IMMDeviceEnumerator`, `IMMDevice`, `IAudioClient`, `ComGuard`, `OwnedEvent`).
//!
//! Designed for calibrated room-measurement capture (`roomfir` self-verification mode):
//! - Enumerates active `eCapture` endpoints (e.g. `"UMIK-1"`).
//! - Records at the microphone's native capture sample rate (e.g. `48,000 Hz`, 24-bit/f32) into
//!   pure `f64` mono samples without hidden clipping or resampling.
//! - Reports exact `peak_abs` and `clipped_samples` for headroom/overs verification (`T8`/`T9`).

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Metadata describing an active Windows WASAPI audio capture endpoint (`eCapture`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WasapiCaptureDevice {
    pub friendly_name: String,
    pub endpoint_id: String,
    /// Immutable Windows audio-adapter friendly name (`PKEY_DeviceInterface_FriendlyName`),
    /// populated during live COM enumeration so CAP3 virtual-endpoint exclusion matches even when
    /// `endpoint_id` is an opaque Windows GUID and the endpoint was renamed (PLY-4).
    pub adapter_name: Option<String>,
}

/// Captured mono audio buffer in pure `f64` (`[-1.0, 1.0]`) with clipping & continuity diagnostics
/// plus optional measurement-position passthrough metadata (Issue #8 B4).
#[derive(Debug, Clone)]
pub struct CapturedAudio {
    pub device_name: String,
    pub sample_rate_hz: u32,
    pub source_channels: u16,
    pub samples: Vec<f64>,
    pub peak_abs: f64,
    pub clipped_samples: usize,
    pub discontinuities: usize,
    /// Optional human-readable microphone position tag passed through from the caller (no acoustic logic).
    pub position_label: Option<String>,
    /// Optional 3D microphone coordinates `[x, y, z]` in meters passed through from the caller.
    pub position_m: Option<[f64; 3]>,
}

impl CapturedAudio {
    /// Attach caller-supplied position metadata (passthrough only; zero acoustic logic in player).
    pub fn with_position(
        mut self,
        position_label: Option<String>,
        position_m: Option<[f64; 3]>,
    ) -> Self {
        self.position_label = position_label;
        self.position_m = position_m;
        self
    }
}

/// Errors produced during capture device enumeration or recording.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureError {
    DeviceNotFound(String),
    InvalidConfig(String),
    Win32 {
        operation: &'static str,
        code: u32,
        detail: String,
    },
    Discontinuity {
        count: usize,
        detail: String,
    },
    IncompleteCapture {
        captured_frames: usize,
        expected_frames: usize,
        reason: String,
    },
    UnsupportedPlatform(String),
}

impl fmt::Display for CaptureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DeviceNotFound(s) => write!(f, "capture device not found: {s}"),
            Self::InvalidConfig(s) => write!(f, "invalid capture config: {s}"),
            Self::Win32 {
                operation,
                code,
                detail,
            } => write!(
                f,
                "WASAPI capture {operation} failed (0x{code:08x}): {detail}"
            ),
            Self::Discontinuity { count, detail } => {
                write!(
                    f,
                    "WASAPI capture discontinuity ({count} event(s)): {detail}"
                )
            }
            Self::IncompleteCapture {
                captured_frames,
                expected_frames,
                reason,
            } => write!(
                f,
                "incomplete capture ({captured_frames}/{expected_frames} frames): {reason}"
            ),
            Self::UnsupportedPlatform(s) => write!(f, "unsupported platform: {s}"),
        }
    }
}

impl std::error::Error for CaptureError {}

/// Trait abstracting mono microphone recording so tests can substitute deterministic in-memory
/// capture sources without physical hardware.
pub trait CaptureSource: Send {
    fn device_name(&self) -> &str;
    fn sample_rate_hz(&self) -> u32;
    fn record(
        &mut self,
        duration_s: f64,
        stop_flag: &AtomicBool,
    ) -> Result<CapturedAudio, CaptureError>;
}

/// Deterministic in-memory [`CaptureSource`] for unit and integration tests.
#[derive(Debug, Clone)]
pub struct MemoryCaptureSource {
    pub device_name: String,
    pub sample_rate_hz: u32,
    pub data: Vec<f64>,
}

impl MemoryCaptureSource {
    pub fn new(device_name: impl Into<String>, sample_rate_hz: u32, data: Vec<f64>) -> Self {
        Self {
            device_name: device_name.into(),
            sample_rate_hz,
            data,
        }
    }
}

impl CaptureSource for MemoryCaptureSource {
    fn device_name(&self) -> &str {
        &self.device_name
    }

    fn sample_rate_hz(&self) -> u32 {
        self.sample_rate_hz
    }

    fn record(
        &mut self,
        duration_s: f64,
        stop_flag: &AtomicBool,
    ) -> Result<CapturedAudio, CaptureError> {
        if !duration_s.is_finite() || duration_s <= 0.0 {
            return Err(CaptureError::InvalidConfig(format!(
                "duration_s must be finite and > 0, got {duration_s}"
            )));
        }
        let target_len = ((duration_s * f64::from(self.sample_rate_hz)).round() as usize).max(1);
        let mut out = Vec::with_capacity(target_len);
        let mut peak_abs = 0.0_f64;
        let mut clipped_samples = 0usize;
        let mut aborted = false;
        for i in 0..target_len {
            if stop_flag.load(Ordering::Relaxed) {
                aborted = true;
                break;
            }
            let s = self.data.get(i).copied().unwrap_or(0.0);
            let a = s.abs();
            if a > peak_abs {
                peak_abs = a;
            }
            if a >= 0.9999 {
                clipped_samples += 1;
            }
            out.push(s);
        }
        if aborted || out.len() < target_len {
            return Err(CaptureError::IncompleteCapture {
                captured_frames: out.len(),
                expected_frames: target_len,
                reason: "capture aborted before reaching target frames".to_string(),
            });
        }
        Ok(CapturedAudio {
            device_name: self.device_name.clone(),
            sample_rate_hz: self.sample_rate_hz,
            source_channels: 1,
            samples: out,
            peak_abs,
            clipped_samples,
            discontinuities: 0,
            position_label: None,
            position_m: None,
        })
    }
}

/// WASAPI `AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY` bit (0x1).
pub const CAPTURE_FLAG_DATA_DISCONTINUITY: u32 = 0x1;
/// WASAPI `AUDCLNT_BUFFERFLAGS_SILENT` bit (0x2).
pub const CAPTURE_FLAG_SILENT: u32 = 0x2;

/// Platform-independent capture stream accumulator enforcing CAP1 (no silent short captures),
/// CAP2 (fail on mid-stream `DATA_DISCONTINUITY`), and CAP5 (bounded initial preallocation).
pub struct CaptureStreamAccumulator {
    device_name: String,
    sample_rate_hz: u32,
    channels: u16,
    bits_per_sample: u16,
    is_float: bool,
    channel_idx: usize,
    target_frames: usize,
    samples: Vec<f64>,
    peak_abs: f64,
    clipped_samples: usize,
    discontinuities: usize,
    packets_seen: usize,
}

impl CaptureStreamAccumulator {
    /// Maximum initial vector preallocation (~3.84 MB) so long/high-rate captures grow cleanly
    /// instead of reserving hundreds of megabytes up front (CAP5).
    const MAX_INITIAL_PREALLOC_FRAMES: usize = 48_000 * 10;

    pub fn new(
        device_name: impl Into<String>,
        sample_rate_hz: u32,
        channels: u16,
        bits_per_sample: u16,
        is_float: bool,
        channel_idx: usize,
        target_frames: usize,
    ) -> Self {
        Self {
            device_name: device_name.into(),
            sample_rate_hz,
            channels,
            bits_per_sample,
            is_float,
            channel_idx,
            target_frames: target_frames.max(1),
            samples: Vec::with_capacity(target_frames.min(Self::MAX_INITIAL_PREALLOC_FRAMES)),
            peak_abs: 0.0,
            clipped_samples: 0,
            discontinuities: 0,
            packets_seen: 0,
        }
    }

    pub fn captured_frames(&self) -> usize {
        self.samples.len()
    }

    pub fn is_complete(&self) -> bool {
        self.samples.len() >= self.target_frames
    }

    /// Consume one captured packet. Fails immediately on mid-stream `DATA_DISCONTINUITY` (CAP2)
    /// or malformed/truncated packet bytes.
    pub fn push_packet(
        &mut self,
        bytes: Option<&[u8]>,
        num_frames: usize,
        flags: u32,
    ) -> Result<(), CaptureError> {
        let is_discontinuous = (flags & CAPTURE_FLAG_DATA_DISCONTINUITY) != 0;
        if is_discontinuous && self.packets_seen > 0 {
            self.discontinuities += 1;
            return Err(CaptureError::Discontinuity {
                count: self.discontinuities,
                detail: format!(
                    "AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY detected on '{}' at frame {}",
                    self.device_name,
                    self.samples.len()
                ),
            });
        }
        self.packets_seen += 1;

        let take_frames = num_frames.min(self.target_frames.saturating_sub(self.samples.len()));
        if take_frames == 0 {
            return Ok(());
        }
        if (flags & CAPTURE_FLAG_SILENT) != 0 || bytes.is_none() {
            self.samples.resize(self.samples.len() + take_frames, 0.0);
            return Ok(());
        }
        decode_capture_packet_to_mono_f64(
            bytes.unwrap_or(&[]),
            take_frames,
            self.channels,
            self.bits_per_sample,
            self.is_float,
            self.channel_idx,
            &mut self.samples,
            &mut self.peak_abs,
            &mut self.clipped_samples,
        )
    }

    /// Finalize the stream, rejecting any incomplete, timed-out, aborted, or discontinuous capture
    /// (CAP1/CAP2).
    pub fn finish(self, aborted: bool, timed_out: bool) -> Result<CapturedAudio, CaptureError> {
        if self.discontinuities > 0 {
            return Err(CaptureError::Discontinuity {
                count: self.discontinuities,
                detail: format!(
                    "capture on '{}' suffered {} discontinuity event(s)",
                    self.device_name, self.discontinuities
                ),
            });
        }
        if aborted {
            return Err(CaptureError::IncompleteCapture {
                captured_frames: self.samples.len(),
                expected_frames: self.target_frames,
                reason: "capture aborted by stop flag".to_string(),
            });
        }
        if self.samples.len() < self.target_frames {
            let reason = if timed_out {
                "capture deadline expired before reaching target frame count"
            } else {
                "capture stream ended before reaching target frame count"
            };
            return Err(CaptureError::IncompleteCapture {
                captured_frames: self.samples.len(),
                expected_frames: self.target_frames,
                reason: reason.to_string(),
            });
        }
        Ok(CapturedAudio {
            device_name: self.device_name,
            sample_rate_hz: self.sample_rate_hz,
            source_channels: self.channels,
            samples: self.samples,
            peak_abs: self.peak_abs,
            clipped_samples: self.clipped_samples,
            discontinuities: self.discontinuities,
            position_label: None,
            position_m: None,
        })
    }
}

/// Decode a raw WASAPI capture packet (IEEE float32, PCM16, PCM24 packed, PCM24-in-32, or PCM32)
/// into mono `f64` samples (taking `channel_idx`, clamped to `channels - 1`), updating peak & clip counters.
#[allow(clippy::too_many_arguments)]
pub fn decode_capture_packet_to_mono_f64(
    bytes: &[u8],
    frames: usize,
    channels: u16,
    bits_per_sample: u16,
    is_float: bool,
    channel_idx: usize,
    out: &mut Vec<f64>,
    peak_abs: &mut f64,
    clipped_samples: &mut usize,
) -> Result<(), CaptureError> {
    if channels == 0 {
        return Err(CaptureError::InvalidConfig(
            "capture channels == 0".to_string(),
        ));
    }
    let ch_count = usize::from(channels);
    let ch = channel_idx.min(ch_count - 1);
    let bytes_per_sample = usize::from(bits_per_sample / 8);
    if bytes_per_sample == 0 {
        return Err(CaptureError::InvalidConfig(format!(
            "unsupported bits_per_sample={bits_per_sample}"
        )));
    }
    let block_align = ch_count * bytes_per_sample;
    let needed = frames
        .checked_mul(block_align)
        .ok_or_else(|| CaptureError::InvalidConfig("packet size overflow".to_string()))?;
    if bytes.len() < needed {
        return Err(CaptureError::InvalidConfig(format!(
            "capture packet truncated: got {} bytes, expected >= {needed}",
            bytes.len()
        )));
    }

    out.reserve(frames);
    for f in 0..frames {
        let off = f * block_align + ch * bytes_per_sample;
        let sample = if is_float && bits_per_sample == 32 {
            let v =
                f32::from_le_bytes([bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]]);
            if v.is_finite() { f64::from(v) } else { 0.0 }
        } else if !is_float && bits_per_sample == 16 {
            let v = i16::from_le_bytes([bytes[off], bytes[off + 1]]);
            f64::from(v) / 32_768.0
        } else if !is_float && bits_per_sample == 24 {
            // 24-bit signed little-endian packed PCM -> sign-extend to i32.
            let raw = (i32::from(bytes[off]) << 8)
                | (i32::from(bytes[off + 1]) << 16)
                | (i32::from(bytes[off + 2]) << 24);
            f64::from(raw >> 8) / 8_388_608.0
        } else if !is_float && bits_per_sample == 32 {
            let v =
                i32::from_le_bytes([bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]]);
            f64::from(v) / 2_147_483_648.0
        } else {
            return Err(CaptureError::InvalidConfig(format!(
                "unsupported capture sample format: is_float={is_float}, bits={bits_per_sample}"
            )));
        };

        let a = sample.abs();
        if a > *peak_abs {
            *peak_abs = a;
        }
        if a >= 0.9999 {
            *clipped_samples += 1;
        }
        out.push(sample);
    }
    Ok(())
}

/// Enumerate all active Windows WASAPI audio capture endpoints (`eCapture`, `DEVICE_STATE_ACTIVE`),
/// reusing `audiophile-player-output-win`'s COM enumeration loop directly.
#[cfg(windows)]
pub fn enumerate_wasapi_capture_devices() -> Result<Vec<WasapiCaptureDevice>, CaptureError> {
    let devs =
        audiophile_player_output_win::wasapi_exclusive::wasapi_com::enumerate_capture_endpoints()
            .map_err(|e| CaptureError::DeviceNotFound(e.to_string()))?;
    Ok(devs
        .into_iter()
        .map(|d| WasapiCaptureDevice {
            friendly_name: d.friendly_name,
            endpoint_id: d.endpoint_id,
            adapter_name: d.adapter_name,
        })
        .collect())
}

#[cfg(not(windows))]
pub fn enumerate_wasapi_capture_devices() -> Result<Vec<WasapiCaptureDevice>, CaptureError> {
    Err(CaptureError::UnsupportedPlatform(
        "WASAPI capture is only supported on Windows".to_string(),
    ))
}

/// Exclude Audiophile Player's own virtual endpoints so auto-selection never measures a digital
/// loopback instead of the room microphone (CAP3 / PLY-4, mirrors `audiophile-player-output-win`).
///
/// Real Windows WASAPI `endpoint_id` strings are opaque GUIDs (`{0.0.1.00000000}.{GUID}`), so
/// live exclusion checks both the immutable driver adapter name (`PKEY_DeviceInterface_FriendlyName`)
/// and `friendly_name`, keeping the `endpoint_id` check as a secondary guard for symbolic/SWD IDs.
pub fn is_own_virtual_capture_endpoint(dev: &WasapiCaptureDevice) -> bool {
    let matches_marker = |s: &str| {
        let lower = s.to_ascii_lowercase();
        lower.contains("audiophile player")
            || lower.contains("apexclusiveaudio")
            || lower.contains("aptidaltest")
    };
    dev.adapter_name.as_deref().is_some_and(matches_marker)
        || matches_marker(&dev.friendly_name)
        || matches_marker(&dev.endpoint_id)
}

/// Select a capture device by optional case-insensitive substring filter (defaulting to a UMIK
/// device if present, otherwise the first eligible active capture device), excluding Audiophile
/// Player's own virtual endpoints.
pub fn select_capture_device(
    devices: &[WasapiCaptureDevice],
    filter: Option<&str>,
) -> Result<WasapiCaptureDevice, CaptureError> {
    if devices.is_empty() {
        return Err(CaptureError::DeviceNotFound(
            "no active WASAPI capture devices found".to_string(),
        ));
    }
    let eligible: Vec<&WasapiCaptureDevice> = devices
        .iter()
        .filter(|d| !is_own_virtual_capture_endpoint(d))
        .collect();
    if eligible.is_empty() {
        return Err(CaptureError::DeviceNotFound(
            "no eligible WASAPI capture devices found (only virtual loopback endpoints present)"
                .to_string(),
        ));
    }
    if let Some(pat) = filter.map(str::trim).filter(|s| !s.is_empty()) {
        let lower = pat.to_ascii_lowercase();
        if let Some(d) = eligible
            .iter()
            .find(|d| d.friendly_name.to_ascii_lowercase().contains(&lower))
        {
            return Ok((*d).clone());
        }
        let avail = eligible
            .iter()
            .map(|d| d.friendly_name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        return Err(CaptureError::DeviceNotFound(format!(
            "no capture device matching '{pat}' (available: {avail})"
        )));
    }
    if let Some(umik) = eligible
        .iter()
        .find(|d| d.friendly_name.to_ascii_lowercase().contains("umik"))
    {
        return Ok((*umik).clone());
    }
    Ok(eligible[0].clone())
}

/// Live Windows WASAPI microphone capture handle (`eCapture`, e.g. UMIK-1).
pub struct WasapiCaptureSource {
    device: WasapiCaptureDevice,
    native_rate_hz: u32,
    channel_idx: usize,
    stop_flag: Arc<AtomicBool>,
}

impl WasapiCaptureSource {
    /// Open a WASAPI capture endpoint matching `device_filter` (e.g. `Some("UMIK-1")`, or `None`
    /// to prefer a UMIK device / default active capture endpoint) and probe its native mix format.
    #[cfg(windows)]
    pub fn open(device_filter: Option<&str>) -> Result<Self, CaptureError> {
        let devices = enumerate_wasapi_capture_devices()?;
        let device = select_capture_device(&devices, device_filter)?;
        let native_rate_hz = win_cap::probe_native_sample_rate(&device)?;
        Ok(Self {
            device,
            native_rate_hz,
            channel_idx: 0,
            stop_flag: Arc::new(AtomicBool::new(false)),
        })
    }

    #[cfg(not(windows))]
    pub fn open(_device_filter: Option<&str>) -> Result<Self, CaptureError> {
        Err(CaptureError::UnsupportedPlatform(
            "WASAPI capture is only supported on Windows".to_string(),
        ))
    }

    pub fn device(&self) -> &WasapiCaptureDevice {
        &self.device
    }

    pub fn stop_handle(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.stop_flag)
    }

    pub fn with_channel(mut self, channel_idx: usize) -> Self {
        self.channel_idx = channel_idx;
        self
    }
}

impl CaptureSource for WasapiCaptureSource {
    fn device_name(&self) -> &str {
        &self.device.friendly_name
    }

    fn sample_rate_hz(&self) -> u32 {
        self.native_rate_hz
    }

    #[cfg(windows)]
    fn record(
        &mut self,
        duration_s: f64,
        stop_flag: &AtomicBool,
    ) -> Result<CapturedAudio, CaptureError> {
        if !duration_s.is_finite() || duration_s <= 0.0 || duration_s > 120.0 {
            return Err(CaptureError::InvalidConfig(format!(
                "capture duration_s must be in (0, 120], got {duration_s}"
            )));
        }
        win_cap::record_shared_native(
            &self.device,
            duration_s,
            self.channel_idx,
            &self.stop_flag,
            stop_flag,
        )
    }

    #[cfg(not(windows))]
    fn record(
        &mut self,
        _duration_s: f64,
        _stop_flag: &AtomicBool,
    ) -> Result<CapturedAudio, CaptureError> {
        Err(CaptureError::UnsupportedPlatform(
            "WASAPI capture is only supported on Windows".to_string(),
        ))
    }
}

#[cfg(windows)]
mod win_cap {
    use core::ffi::c_void;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    use audiophile_player_output_win::wasapi_exclusive::aligned_buffer_duration_hns;
    use audiophile_player_output_win::wasapi_exclusive::wasapi_com::{
        ComGuard, ComPtr, IAudioClientRaw, IMMDeviceRaw, IUnknownVtbl, OwnedEvent,
        WasapiStartGuard, activate_audio_client, open_endpoint_by_id,
    };
    use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
    use windows_sys::Win32::Media::Audio::{
        AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY, AUDCLNT_BUFFERFLAGS_SILENT,
        AUDCLNT_SHAREMODE_EXCLUSIVE, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
        WAVEFORMATEX, WAVEFORMATEXTENSIBLE, WAVEFORMATEXTENSIBLE_0,
    };
    use windows_sys::Win32::Media::KernelStreaming::{
        KSDATAFORMAT_SUBTYPE_PCM, SPEAKER_FRONT_CENTER, SPEAKER_FRONT_LEFT, SPEAKER_FRONT_RIGHT,
        WAVE_FORMAT_EXTENSIBLE,
    };
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::System::Threading::WaitForSingleObject;
    use windows_sys::core::{GUID, HRESULT};

    use super::{
        CAPTURE_FLAG_DATA_DISCONTINUITY, CAPTURE_FLAG_SILENT, CaptureError,
        CaptureStreamAccumulator, CapturedAudio, WasapiCaptureDevice,
    };

    const WAVE_FORMAT_IEEE_FLOAT_TAG: u16 = 3;
    const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: GUID =
        GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);
    const IID_IAUDIO_CAPTURE_CLIENT: GUID = GUID::from_u128(0xc8adbd64_e71e_48a0_a4de_185c395cd317);
    const IID_IAUDIO_CLIENT2: GUID = GUID::from_u128(0x726778cd_f60a_4eda_82de_e47610cd78aa);
    const AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED: i32 = 0x8889_0019_u32 as i32;
    const AUDCLNT_STREAMOPTIONS_RAW: u32 = 0x1;

    #[repr(C)]
    struct AudioClientProperties {
        cb_size: u32,
        b_is_offload: i32,
        e_category: u32, // 0 = AudioCategory_Other
        options: u32, // 1 = AUDCLNT_STREAMOPTIONS_RAW (bypasses Windows Noise Suppression / APO!)
    }

    #[repr(C)]
    struct IAudioClient2Vtbl {
        // Inherits IUnknown (3) + IAudioClient (12) = 15 methods before IAudioClient2 methods.
        base_and_client: [*const c_void; 15],
        is_offload_capable: unsafe extern "system" fn(*mut c_void, u32, *mut i32) -> HRESULT,
        set_client_properties:
            unsafe extern "system" fn(*mut c_void, *const AudioClientProperties) -> HRESULT,
    }

    #[repr(C)]
    struct IAudioClient2Raw {
        vtbl: *const IAudioClient2Vtbl,
    }

    fn build_capture_pcm_format(
        sample_rate_hz: u32,
        channels: u16,
        bits_per_sample: u16,
        valid_bits: u16,
        channel_mask: u32,
    ) -> WAVEFORMATEXTENSIBLE {
        let block_align = channels * (bits_per_sample / 8);
        WAVEFORMATEXTENSIBLE {
            Format: WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_EXTENSIBLE as u16,
                nChannels: channels,
                nSamplesPerSec: sample_rate_hz,
                nAvgBytesPerSec: sample_rate_hz * u32::from(block_align),
                nBlockAlign: block_align,
                wBitsPerSample: bits_per_sample,
                cbSize: 22,
            },
            Samples: WAVEFORMATEXTENSIBLE_0 {
                wValidBitsPerSample: valid_bits,
            },
            dwChannelMask: channel_mask,
            SubFormat: KSDATAFORMAT_SUBTYPE_PCM,
        }
    }

    /// Try initializing `AUDCLNT_SHAREMODE_EXCLUSIVE` on the capture device (bit-exact raw mic,
    /// completely bypassing Windows `audiodg.exe` Noise Suppression / Voice Clarity / AGC APOs).
    fn try_open_exclusive_capture(
        dev: &ComPtr<IMMDeviceRaw>,
        device_name: &str,
        rate_hz: u32,
        mix_channels: u16,
    ) -> Option<(ComPtr<IAudioClientRaw>, u16, u16, bool)> {
        let mut ch_order = vec![mix_channels];
        for c in [2_u16, 1_u16] {
            if !ch_order.contains(&c) {
                ch_order.push(c);
            }
        }
        let bit_candidates: [(u16, u16); 4] = [(24, 24), (32, 24), (32, 32), (16, 16)];

        for &ch in &ch_order {
            let std_mask = if ch == 1 {
                SPEAKER_FRONT_CENTER
            } else {
                SPEAKER_FRONT_LEFT | SPEAKER_FRONT_RIGHT
            };
            for &(bits, valid_bits) in &bit_candidates {
                for mask in [std_mask, 0_u32] {
                    let wf = build_capture_pcm_format(rate_hz, ch, bits, valid_bits, mask);
                    let fmt_ptr = (&wf as *const WAVEFORMATEXTENSIBLE).cast::<WAVEFORMATEX>();
                    let Ok(client) = activate_audio_client(dev, device_name) else {
                        continue;
                    };
                    let hr_sup = unsafe {
                        let vtbl = (*client.as_ptr()).vtbl;
                        ((*vtbl).is_format_supported)(
                            client.as_ptr().cast::<c_void>(),
                            AUDCLNT_SHAREMODE_EXCLUSIVE,
                            fmt_ptr,
                            core::ptr::null_mut(),
                        )
                    };
                    if hr_sup != 0 {
                        continue;
                    }
                    let mut def_period: i64 = 0;
                    let mut min_period: i64 = 0;
                    let _ = unsafe {
                        let vtbl = (*client.as_ptr()).vtbl;
                        ((*vtbl).get_device_period)(
                            client.as_ptr().cast::<c_void>(),
                            &mut def_period,
                            &mut min_period,
                        )
                    };
                    let req_hns = def_period.max(min_period).max(100_000);
                    let hr = unsafe {
                        let vtbl = (*client.as_ptr()).vtbl;
                        ((*vtbl).initialize)(
                            client.as_ptr().cast::<c_void>(),
                            AUDCLNT_SHAREMODE_EXCLUSIVE,
                            AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                            req_hns,
                            req_hns,
                            fmt_ptr,
                            core::ptr::null(),
                        )
                    };
                    if hr == 0 {
                        return Some((client, ch, bits, false));
                    }
                    if hr == AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED {
                        let mut aligned_frames: u32 = 0;
                        let hr_sz = unsafe {
                            let vtbl = (*client.as_ptr()).vtbl;
                            ((*vtbl).get_buffer_size)(
                                client.as_ptr().cast::<c_void>(),
                                &mut aligned_frames,
                            )
                        };
                        drop(client);
                        if hr_sz >= 0 && aligned_frames > 0 {
                            let aligned_hns = aligned_buffer_duration_hns(aligned_frames, rate_hz);
                            if let Ok(fresh) = activate_audio_client(dev, device_name) {
                                let hr2 = unsafe {
                                    let vtbl = (*fresh.as_ptr()).vtbl;
                                    ((*vtbl).initialize)(
                                        fresh.as_ptr().cast::<c_void>(),
                                        AUDCLNT_SHAREMODE_EXCLUSIVE,
                                        AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                                        aligned_hns,
                                        aligned_hns,
                                        fmt_ptr,
                                        core::ptr::null(),
                                    )
                                };
                                if hr2 == 0 {
                                    return Some((fresh, ch, bits, false));
                                }
                            }
                        }
                    }
                }
            }
        }
        None
    }

    /// Best-effort `IAudioClient2::SetClientProperties(AUDCLNT_STREAMOPTIONS_RAW)` to disable
    /// Windows Shared-Mode mic enhancements / Noise Suppression / Voice Clarity APOs.
    fn try_enable_raw_shared_mode(client: &ComPtr<IAudioClientRaw>) -> bool {
        let mut raw2: *mut c_void = core::ptr::null_mut();
        let hr = unsafe {
            let vtbl = (*client.as_ptr()).vtbl;
            ((*vtbl).base.query_interface)(
                client.as_ptr().cast::<c_void>(),
                &IID_IAUDIO_CLIENT2,
                &mut raw2,
            )
        };
        if hr < 0 || raw2.is_null() {
            return false;
        }
        let Some(client2) = (unsafe { ComPtr::from_raw(raw2.cast::<IAudioClient2Raw>()) }) else {
            return false;
        };
        let props = AudioClientProperties {
            cb_size: core::mem::size_of::<AudioClientProperties>() as u32,
            b_is_offload: 0,
            e_category: 0, // AudioCategory_Other
            options: AUDCLNT_STREAMOPTIONS_RAW,
        };
        let hr2 = unsafe {
            let vtbl = (*client2.as_ptr()).vtbl;
            ((*vtbl).set_client_properties)(client2.as_ptr().cast::<c_void>(), &props)
        };
        hr2 >= 0
    }

    #[repr(C)]
    struct IAudioCaptureClientVtbl {
        base: IUnknownVtbl,
        get_buffer: unsafe extern "system" fn(
            *mut c_void,
            *mut *mut u8,
            *mut u32,
            *mut u32,
            *mut u64,
            *mut u64,
        ) -> HRESULT,
        release_buffer: unsafe extern "system" fn(*mut c_void, u32) -> HRESULT,
        get_next_packet_size: unsafe extern "system" fn(*mut c_void, *mut u32) -> HRESULT,
    }

    #[repr(C)]
    struct IAudioCaptureClientRaw {
        vtbl: *const IAudioCaptureClientVtbl,
    }

    struct CoTaskMemWaveFormat(*mut WAVEFORMATEX);

    impl Drop for CoTaskMemWaveFormat {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { CoTaskMemFree(self.0.cast::<c_void>()) };
            }
        }
    }

    fn guid_eq(a: GUID, b: GUID) -> bool {
        a.data1 == b.data1 && a.data2 == b.data2 && a.data3 == b.data3 && a.data4 == b.data4
    }

    fn inspect_wave_format(wf: *const WAVEFORMATEX) -> (u32, u16, u16, bool) {
        let base = unsafe { &*wf };
        let rate = base.nSamplesPerSec;
        let channels = base.nChannels;
        let bits = base.wBitsPerSample;
        let is_float = if base.wFormatTag == WAVE_FORMAT_IEEE_FLOAT_TAG {
            true
        } else if base.wFormatTag == WAVE_FORMAT_EXTENSIBLE as u16 && base.cbSize >= 22 {
            let ext = unsafe { &*(wf.cast::<WAVEFORMATEXTENSIBLE>()) };
            guid_eq(ext.SubFormat, KSDATAFORMAT_SUBTYPE_IEEE_FLOAT)
        } else {
            false
        };
        (rate, channels, bits, is_float)
    }

    pub(super) fn probe_native_sample_rate(
        device: &WasapiCaptureDevice,
    ) -> Result<u32, CaptureError> {
        let _com = ComGuard::init_mta().map_err(|e| CaptureError::Win32 {
            operation: "CoInitializeEx",
            code: 0,
            detail: e.to_string(),
        })?;
        let dev = open_endpoint_by_id(&device.endpoint_id, &device.friendly_name)
            .map_err(|e| CaptureError::DeviceNotFound(e.to_string()))?;
        let client = activate_audio_client(&dev, &device.friendly_name).map_err(|e| {
            CaptureError::Win32 {
                operation: "Activate(IAudioClient)",
                code: 0,
                detail: e.to_string(),
            }
        })?;

        let mut wf_raw: *mut WAVEFORMATEX = core::ptr::null_mut();
        let hr = unsafe {
            let vtbl = (*client.as_ptr()).vtbl;
            ((*vtbl).get_mix_format)(client.as_ptr().cast::<c_void>(), &mut wf_raw)
        };
        if hr < 0 || wf_raw.is_null() {
            return Err(CaptureError::Win32 {
                operation: "IAudioClient::GetMixFormat",
                code: hr as u32,
                detail: format!("failed to query mix format for '{}'", device.friendly_name),
            });
        }
        let wf_guard = CoTaskMemWaveFormat(wf_raw);
        let (rate, _ch, _bits, _is_float) = inspect_wave_format(wf_guard.0);
        if rate == 0 {
            return Err(CaptureError::InvalidConfig(format!(
                "capture device '{}' reported 0 Hz mix format",
                device.friendly_name
            )));
        }
        Ok(rate)
    }

    pub(super) fn record_shared_native(
        device: &WasapiCaptureDevice,
        duration_s: f64,
        channel_idx: usize,
        own_stop: &AtomicBool,
        ext_stop: &AtomicBool,
    ) -> Result<CapturedAudio, CaptureError> {
        let _com = ComGuard::init_mta().map_err(|e| CaptureError::Win32 {
            operation: "CoInitializeEx",
            code: 0,
            detail: e.to_string(),
        })?;
        let dev = open_endpoint_by_id(&device.endpoint_id, &device.friendly_name)
            .map_err(|e| CaptureError::DeviceNotFound(e.to_string()))?;
        let client = activate_audio_client(&dev, &device.friendly_name).map_err(|e| {
            CaptureError::Win32 {
                operation: "Activate(IAudioClient)",
                code: 0,
                detail: e.to_string(),
            }
        })?;

        let mut wf_raw: *mut WAVEFORMATEX = core::ptr::null_mut();
        let hr = unsafe {
            let vtbl = (*client.as_ptr()).vtbl;
            ((*vtbl).get_mix_format)(client.as_ptr().cast::<c_void>(), &mut wf_raw)
        };
        if hr < 0 || wf_raw.is_null() {
            return Err(CaptureError::Win32 {
                operation: "IAudioClient::GetMixFormat",
                code: hr as u32,
                detail: format!("failed to query mix format for '{}'", device.friendly_name),
            });
        }
        let wf_guard = CoTaskMemWaveFormat(wf_raw);
        let (rate_hz, mix_channels, mix_bits, mix_is_float) = inspect_wave_format(wf_guard.0);

        // Prefer bit-exact WASAPI Exclusive capture (bypasses Windows Noise Suppression / Voice Clarity APOs!).
        // Fall back to Shared Mode with AUDCLNT_STREAMOPTIONS_RAW if Exclusive capture is unavailable.
        let (client, channels, bits_per_sample, is_float, mode_tag) =
            if let Some((ex_client, ex_ch, ex_bits, ex_float)) =
                try_open_exclusive_capture(&dev, &device.friendly_name, rate_hz, mix_channels)
            {
                drop(client);
                (ex_client, ex_ch, ex_bits, ex_float, "WASAPI Exclusive")
            } else {
                let raw_ok = try_enable_raw_shared_mode(&client);
                let hns_buffer_duration: i64 = 1_000_000; // 100 ms
                let hr = unsafe {
                    let vtbl = (*client.as_ptr()).vtbl;
                    ((*vtbl).initialize)(
                        client.as_ptr().cast::<c_void>(),
                        AUDCLNT_SHAREMODE_SHARED,
                        AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                        hns_buffer_duration,
                        0,
                        wf_guard.0,
                        core::ptr::null(),
                    )
                };
                if hr < 0 {
                    return Err(CaptureError::Win32 {
                        operation: "IAudioClient::Initialize(capture)",
                        code: hr as u32,
                        detail: format!(
                            "failed to initialize capture client for '{}'",
                            device.friendly_name
                        ),
                    });
                }
                let tag = if raw_ok {
                    "WASAPI Shared-RAW"
                } else {
                    "WASAPI Shared"
                };
                (client, mix_channels, mix_bits, mix_is_float, tag)
            };

        let event = OwnedEvent::create_auto_reset().map_err(|e| CaptureError::Win32 {
            operation: "CreateEventW",
            code: 0,
            detail: e.to_string(),
        })?;
        let hr = unsafe {
            let vtbl = (*client.as_ptr()).vtbl;
            ((*vtbl).set_event_handle)(client.as_ptr().cast::<c_void>(), event.raw())
        };
        if hr < 0 {
            return Err(CaptureError::Win32 {
                operation: "IAudioClient::SetEventHandle",
                code: hr as u32,
                detail: format!("failed to set capture event for '{}'", device.friendly_name),
            });
        }

        let mut cap_raw: *mut c_void = core::ptr::null_mut();
        let hr = unsafe {
            let vtbl = (*client.as_ptr()).vtbl;
            ((*vtbl).get_service)(
                client.as_ptr().cast::<c_void>(),
                &IID_IAUDIO_CAPTURE_CLIENT,
                &mut cap_raw,
            )
        };
        if hr < 0 {
            return Err(CaptureError::Win32 {
                operation: "IAudioClient::GetService(IAudioCaptureClient)",
                code: hr as u32,
                detail: format!(
                    "failed to acquire IAudioCaptureClient for '{}'",
                    device.friendly_name
                ),
            });
        }
        let cap_client = unsafe { ComPtr::from_raw(cap_raw.cast::<IAudioCaptureClientRaw>()) }
            .ok_or_else(|| CaptureError::Win32 {
                operation: "GetService(IAudioCaptureClient)",
                code: 0,
                detail: "null IAudioCaptureClient".to_string(),
            })?;

        let target_frames = ((duration_s * f64::from(rate_hz)).ceil() as usize).max(1);
        let mut acc = CaptureStreamAccumulator::new(
            format!("{} [{mode_tag}]", device.friendly_name),
            rate_hz,
            channels,
            bits_per_sample,
            is_float,
            channel_idx,
            target_frames,
        );

        let _started = WasapiStartGuard::start(&client, &device.friendly_name).map_err(|e| {
            CaptureError::Win32 {
                operation: "IAudioClient::Start(capture)",
                code: 0,
                detail: e.to_string(),
            }
        })?;

        // Allow generous slack (+5s and +15% of duration) for USB Exclusive endpoint spin-up and
        // multi-pass continuous captures (e.g. 37 s 6-pass sweeps) while still bounding a stalled mic.
        let deadline = Instant::now() + Duration::from_secs_f64(duration_s * 1.15 + 5.0);
        let mut aborted = false;
        let mut timed_out = false;
        while !acc.is_complete() {
            if own_stop.load(Ordering::Relaxed) || ext_stop.load(Ordering::Relaxed) {
                aborted = true;
                break;
            }
            if Instant::now() >= deadline {
                timed_out = true;
                break;
            }
            let wait_res = unsafe { WaitForSingleObject(event.raw(), 100) };
            if wait_res != WAIT_OBJECT_0 {
                continue;
            }
            loop {
                let mut pkt_frames: u32 = 0;
                let hr = unsafe {
                    let vtbl = (*cap_client.as_ptr()).vtbl;
                    ((*vtbl).get_next_packet_size)(
                        cap_client.as_ptr().cast::<c_void>(),
                        &mut pkt_frames,
                    )
                };
                if hr < 0 {
                    return Err(CaptureError::Win32 {
                        operation: "IAudioCaptureClient::GetNextPacketSize",
                        code: hr as u32,
                        detail: format!(
                            "capture stream failed mid-recording on '{}' at frame {}",
                            device.friendly_name,
                            acc.captured_frames()
                        ),
                    });
                }
                if pkt_frames == 0 {
                    break;
                }
                let mut data_ptr: *mut u8 = core::ptr::null_mut();
                let mut num_frames: u32 = 0;
                let mut flags: u32 = 0;
                let hr = unsafe {
                    let vtbl = (*cap_client.as_ptr()).vtbl;
                    ((*vtbl).get_buffer)(
                        cap_client.as_ptr().cast::<c_void>(),
                        &mut data_ptr,
                        &mut num_frames,
                        &mut flags,
                        core::ptr::null_mut(),
                        core::ptr::null_mut(),
                    )
                };
                if hr < 0 {
                    return Err(CaptureError::Win32 {
                        operation: "IAudioCaptureClient::GetBuffer",
                        code: hr as u32,
                        detail: format!(
                            "capture GetBuffer failed mid-recording on '{}' at frame {}",
                            device.friendly_name,
                            acc.captured_frames()
                        ),
                    });
                }

                let mut norm_flags: u32 = 0;
                if (flags & (AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY as u32)) != 0 {
                    norm_flags |= CAPTURE_FLAG_DATA_DISCONTINUITY;
                }
                if (flags & (AUDCLNT_BUFFERFLAGS_SILENT as u32)) != 0 {
                    norm_flags |= CAPTURE_FLAG_SILENT;
                }

                let push_res = if (norm_flags & CAPTURE_FLAG_SILENT) != 0 || data_ptr.is_null() {
                    acc.push_packet(None, num_frames as usize, norm_flags)
                } else {
                    let block_align = usize::from(channels) * usize::from(bits_per_sample / 8);
                    let byte_len = (num_frames as usize) * block_align;
                    let slice = unsafe { core::slice::from_raw_parts(data_ptr, byte_len) };
                    acc.push_packet(Some(slice), num_frames as usize, norm_flags)
                };

                unsafe {
                    let vtbl = (*cap_client.as_ptr()).vtbl;
                    let _ =
                        ((*vtbl).release_buffer)(cap_client.as_ptr().cast::<c_void>(), num_frames);
                }

                push_res?;
                if acc.is_complete() {
                    break;
                }
            }
        }

        acc.finish(aborted, timed_out)
    }
}
