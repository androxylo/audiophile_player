// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Opt-in real-file corpus DSP round-trip tests (`roundtrip-audiophile_player.md` P4, P8):
//!
//! - **P4:** Layer D bit-perfect identity on real 16/24-bit music bit patterns relabelled as
//!   native `8fS` (`384 kHz` and `352.8 kHz`), plus un-relabelled native `>= 352.8 kHz` files.
//! - **P8:** Upsample (`fs -> 8fS`) then downsample (`8fS -> fs`) linear-phase round-trip error
//!   bound (in-band brickwall residual, least-squares gain error, and out-of-band energy check).

use std::path::PathBuf;

use audiophile_player_core::buffer::StereoF64Buffer;
use audiophile_player_core::format::{DacWireFormat, StreamSpec};
use audiophile_player_core::headroom::{HeadroomDecision, HeadroomMode, TrackPeakMetadata};
use audiophile_player_dsp::downsampler::build_downsampler;
use audiophile_player_dsp::pipeline::AudioPipeline;
use audiophile_player_dsp::selector::{
    FilterArchetype, NoiseShaperProfile, TrackSourceInfo, UpsamplerPolicy,
};
use audiophile_player_source::flac::{
    UNSUPPORTED_CHANNEL_LAYOUT_PREFIX, decode_flac_full_memory, decode_flac_full_memory_int32,
};
use audiophile_player_testkit::{FormatFilter, Source, bundled_fixture_path, corpus_with_limit};
use audiophile_player_verify::metrics::{peak_residual_db, rms_residual_db};
use audiophile_player_verify::runner::{NullRunConfig, run_loopback_null_buffers};
use rustfft::FftPlanner;
use rustfft::num_complex::Complex;

fn corpus_or_fixture(
    test: &'static str,
    max_files: usize,
) -> (u64, FormatFilter, bool, Vec<(PathBuf, String)>) {
    match corpus_with_limit(test, &["flac"], Some(max_files)) {
        Source::Corpus(c) => {
            let mut files = Vec::new();
            let seed = c.seed;
            let ff = c.format_filter();
            c.for_each(|p, _fseed, rel| files.push((p.to_path_buf(), rel.to_string())));
            (seed, ff, true, files)
        }
        Source::None { reason } => {
            println!("corpus[{test}]: {reason}; using bundled fixture");
            (
                0x2026_0504,
                FormatFilter::default(),
                false,
                vec![(
                    bundled_fixture_path(),
                    "original_nocturne_24_96.flac".to_string(),
                )],
            )
        }
    }
}

/// Ideal frequency-domain low-pass / high-pass brickwall filter via complex `rustfft` (`f64`).
fn fft_brickwall_band(x: &[f64], fs_hz: f64, f_lo_hz: f64, f_hi_hz: f64) -> Vec<f64> {
    let n = x.len();
    if n == 0 {
        return Vec::new();
    }
    let mut planner = FftPlanner::<f64>::new();
    let fwd = planner.plan_fft_forward(n);
    let inv = planner.plan_fft_inverse(n);
    let mut buf: Vec<Complex<f64>> = x.iter().map(|&v| Complex::new(v, 0.0)).collect();
    fwd.process(&mut buf);
    let df = fs_hz / (n as f64);
    let inv_n = 1.0 / (n as f64);
    for (k, bin) in buf.iter_mut().enumerate() {
        let freq = if k <= n / 2 {
            (k as f64) * df
        } else {
            ((n - k) as f64) * df
        };
        if freq >= f_lo_hz && freq <= f_hi_hz {
            *bin *= inv_n;
        } else {
            *bin = Complex::new(0.0, 0.0);
        }
    }
    inv.process(&mut buf);
    buf.into_iter().map(|c| c.re).collect()
}

fn rms_db(x: &[f64]) -> f64 {
    if x.is_empty() {
        return -350.0;
    }
    let mean_sq = x.iter().map(|&v| v * v).sum::<f64>() / (x.len() as f64);
    if mean_sq > 0.0 {
        10.0 * mean_sq.log10()
    } else {
        -350.0
    }
}

#[test]
fn corpus_layer_d_bit_perfect_real_bits_relabelled_8fs() {
    let (seed, ff, is_corpus, files) = corpus_or_fixture("corpus_layer_d_bit_perfect", 2);
    // Keep CI fixture fast (~0.5 s at 384 kHz = 192k frames) and real corpus bounded (~2 s).
    let max_frames = if is_corpus { 384_000 * 2 } else { 96_000 * 2 };

    for (path, rel) in &files {
        let decoded = match decode_flac_full_memory_int32(path) {
            Ok(d) => d,
            Err(e) if e.starts_with(UNSUPPORTED_CHANNEL_LAYOUT_PREFIX) => continue,
            Err(e) => panic!("int32 decode failed file={rel} seed={seed:#x}: {e}"),
        };
        let src_spec = decoded.spec;
        if !ff.matches(src_spec.sample_rate_hz, src_spec.bits_per_sample) {
            continue;
        }
        if src_spec.bits_per_sample != 16 && src_spec.bits_per_sample != 24 {
            continue;
        }

        let take = decoded.pcm.frames.len().min(max_frames);
        let scale = 1.0_f64 / ((1_u64 << 31) as f64);
        let mut left = Vec::with_capacity(take);
        let mut right = Vec::with_capacity(take);
        for &[l, r] in &decoded.pcm.frames[..take] {
            left.push(f64::from(l) * scale);
            right.push(f64::from(r) * scale);
        }

        let mut wire_formats = vec![
            DacWireFormat::Int24In32,
            DacWireFormat::Int24Packed,
            DacWireFormat::Int32,
        ];
        if src_spec.bits_per_sample == 16 {
            wire_formats.push(DacWireFormat::Int16);
        }

        let mut rates_to_test = vec![384_000u32, 352_800u32];
        if src_spec.sample_rate_hz >= 352_800 && !rates_to_test.contains(&src_spec.sample_rate_hz) {
            rates_to_test.push(src_spec.sample_rate_hz);
        }

        for rate_hz in rates_to_test {
            let spec = StreamSpec {
                sample_rate_hz: rate_hz,
                bits_per_sample: src_spec.bits_per_sample,
                channels: 2,
            };
            for &wire_format in &wire_formats {
                let cfg = NullRunConfig {
                    filter_override: Some(FilterArchetype::Null),
                    shaper_override: Some(NoiseShaperProfile::Bypass),
                    wire_format,
                    fixed_gain_db: Some(0.0),
                    dac_margin_db: 0.0,
                    seed,
                    ..NullRunConfig::default()
                };
                let rep = run_loopback_null_buffers(
                    rel,
                    "corpus-layer-d",
                    spec,
                    TrackPeakMetadata {
                        true_peak_linear: Some(0.5),
                        ..TrackPeakMetadata::default()
                    },
                    &left,
                    &right,
                    false,
                    &cfg,
                )
                .unwrap_or_else(|e| {
                    panic!(
                        "Layer D failed file={rel} seed={seed:#x} rate={rate_hz} wire={wire_format:?}: {e}"
                    )
                });
                assert!(
                    rep.layer_d_applicable && rep.layer_d_mismatches == 0 && rep.passed,
                    "Layer D bit-perfect identity failed file={rel} seed={seed:#x} rate={rate_hz} \
                     bits={} wire={wire_format:?}: applicable={} mismatches={} passed={}",
                    src_spec.bits_per_sample,
                    rep.layer_d_applicable,
                    rep.layer_d_mismatches,
                    rep.passed
                );
            }
        }
    }
}

#[test]
fn corpus_upsample_then_downsample_to_source_rate_error_bound() {
    let (seed, ff, is_corpus, files) = corpus_or_fixture("corpus_up_down_roundtrip", 1);
    let excerpt_secs = if is_corpus { 6.0 } else { 2.5 };

    for (path, rel) in &files {
        let decoded = match decode_flac_full_memory(path) {
            Ok(d) => d,
            Err(e) if e.starts_with(UNSUPPORTED_CHANNEL_LAYOUT_PREFIX) => continue,
            Err(e) => panic!("decode failed file={rel} seed={seed:#x}: {e}"),
        };
        let spec = decoded.spec;
        if !ff.matches(spec.sample_rate_hz, spec.bits_per_sample) {
            continue;
        }
        // Only test rates that upsample to 8fS (352.8 or 384 kHz) cleanly.
        if spec.sample_rate_hz >= 352_800 {
            continue;
        }
        let target_8fs = if spec.sample_rate_hz.is_multiple_of(44_100) {
            352_800u32
        } else if spec.sample_rate_hz.is_multiple_of(48_000) {
            384_000u32
        } else {
            continue;
        };
        let ratio = (target_8fs / spec.sample_rate_hz) as usize;
        let take = ((f64::from(spec.sample_rate_hz) * excerpt_secs) as usize)
            .min(decoded.audio.left.len());
        let src_l = &decoded.audio.left[..take];
        let src_r = &decoded.audio.right[..take];

        let policy = UpsamplerPolicy {
            filter_override: Some(FilterArchetype::ExtSharpLp),
            ..UpsamplerPolicy::default()
        };
        let pipeline = AudioPipeline::new(policy).expect("pipeline");
        let picker = audiophile_player_dsp::selector::UpsamplerPicker::new(pipeline.policy())
            .expect("picker");
        let selected_plan = picker.select(&TrackSourceInfo::from_stream_spec(spec));
        let hr = HeadroomDecision {
            mode: HeadroomMode::ZeroDb,
            peak_dbfs: Some(-6.0),
            peak_kind: None,
            convolution_scale_db: 0.0,
            reason: "P8 unity".to_string(),
        };
        let mut session = pipeline
            .start_track_with_plan_and_headroom(spec, selected_plan, hr)
            .expect("start track");
        let up_latency_internal = session.report().upsampler_latency_samples;

        let mut up = session
            .process_block_unity_f64(StereoF64Buffer {
                sample_rate_hz: spec.sample_rate_hz,
                left: src_l.to_vec(),
                right: src_r.to_vec(),
            })
            .expect("upsample block");
        let up_tail = session.flush_unity_f64().expect("upsample flush");
        up.left.extend_from_slice(&up_tail.left);
        up.right.extend_from_slice(&up_tail.right);
        assert_eq!(up.sample_rate_hz, target_8fs);

        let mut ds = build_downsampler(target_8fs, spec.sample_rate_hz).expect("build downsampler");
        let ds_pad_tail = ds.pad_tail_samples();
        let mut down = ds.process_block(up).expect("downsample block");
        let down_tail = ds.flush().expect("downsample flush");
        down.left.extend_from_slice(&down_tail.left);
        down.right.extend_from_slice(&down_tail.right);
        assert_eq!(down.sample_rate_hz, spec.sample_rate_hz);

        // Both ExtSharpLp (polyphase upsampler) and PolyphaseDecimator pre-pad internally by
        // their exact half-kernel latency (`pad_lead`), so the cascaded 8fS -> fs output is
        // zero-delay aligned (`y[n] == x[n]` at offset 0).
        assert_eq!(
            up_latency_internal % ratio,
            0,
            "expected integer source-domain upsampler latency"
        );
        let trim = ((up_latency_internal / ratio + ds_pad_tail / ratio) * 2).max(2_048);
        assert!(
            take > trim * 2 + 4_096,
            "excerpt too short for P8 trim={trim} take={take}"
        );
        let slice_len = take - trim * 2;
        let x_l = &src_l[trim..trim + slice_len];
        let x_r = &src_r[trim..trim + slice_len];

        // Exact zero-delay alignment at offset 0.
        let y_l = &down.left[trim..trim + slice_len];
        let y_r = &down.right[trim..trim + slice_len];

        let fs = f64::from(spec.sample_rate_hz);
        let pass_hi = 0.40 * fs;
        let oob_lo = 0.47 * fs;
        let nyq = 0.50 * fs;

        for (ch_name, x, y) in [("L", x_l, y_l), ("R", x_r, y_r)] {
            let x_bl = fft_brickwall_band(x, fs, 0.0, pass_hi);
            let y_bl = fft_brickwall_band(y, fs, 0.0, pass_hi);
            // Trim 1024 samples of circular FFT brickwall edge ringing on each end.
            let inner = 1024..x_bl.len() - 1024;
            let xi = &x_bl[inner.clone()];
            let yi = &y_bl[inner];

            let peak_db = peak_residual_db(yi, xi);
            let rms_err_db = rms_residual_db(yi, xi);
            assert!(
                peak_db <= -120.0,
                "P8 in-band peak residual too high ({ch_name}, file={rel}, seed={seed:#x}): {peak_db:+.2} dBFS (limit <= -120 dBFS)"
            );
            assert!(
                rms_err_db <= -140.0,
                "P8 in-band RMS residual too high ({ch_name}, file={rel}, seed={seed:#x}): {rms_err_db:+.2} dBFS (limit <= -140 dBFS)"
            );

            // Least-squares passband gain error |20*log10(g)| <= 0.001 dB.
            let dot_xy: f64 = xi.iter().zip(yi.iter()).map(|(&a, &b)| a * b).sum();
            let dot_xx: f64 = xi.iter().map(|&a| a * a).sum();
            if dot_xx > 1e-12 {
                let gain_err_db = 20.0 * (dot_xy / dot_xx).abs().log10();
                assert!(
                    gain_err_db.abs() <= 0.001,
                    "P8 passband gain error too high ({ch_name}, file={rel}): {gain_err_db:+.6} dB"
                );
            }

            // Out-of-band energy (> 0.47*fs) must not exceed source + 0.1 dB (no imaging/aliasing gain).
            let x_oob = fft_brickwall_band(x, fs, oob_lo, nyq);
            let y_oob = fft_brickwall_band(y, fs, oob_lo, nyq);
            let x_oob_db = rms_db(&x_oob[1024..x_oob.len() - 1024]);
            let y_oob_db = rms_db(&y_oob[1024..y_oob.len() - 1024]);
            if x_oob_db > -160.0 || y_oob_db > -160.0 {
                assert!(
                    y_oob_db <= x_oob_db.max(-160.0) + 0.1,
                    "P8 out-of-band energy increased ({ch_name}, file={rel}): y={y_oob_db:+.2} dB vs x={x_oob_db:+.2} dB"
                );
            }
            println!(
                "corpus[p8] {ch_name} file={rel} ({} -> {target_8fs} -> {} Hz): peak_res={peak_db:+.2} dBFS rms_res={rms_err_db:+.2} dBFS oob={y_oob_db:+.2}/{x_oob_db:+.2} dB",
                spec.sample_rate_hz, spec.sample_rate_hz
            );
        }
    }
}
