// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

use std::f64::consts::PI;
use std::sync::atomic::AtomicBool;

use audiophile_player_capture::{
    CAPTURE_FLAG_DATA_DISCONTINUITY, CAPTURE_FLAG_SILENT, CaptureError, CaptureSource,
    CaptureStreamAccumulator, MemoryCaptureSource, WasapiCaptureDevice,
    decode_capture_packet_to_mono_f64, enumerate_wasapi_capture_devices, select_capture_device,
};
use audiophile_player_verify::analog::find_alignment_lag;

#[test]
fn decode_capture_packets_supports_f32_pcm16_pcm24_and_detects_clipping() {
    // 1. Stereo IEEE float32: ch0 = [0.25, -1.0], ch1 = [0.5, 0.75]
    let mut f32_bytes = Vec::new();
    for s in [0.25_f32, 0.5_f32, -1.0_f32, 0.75_f32] {
        f32_bytes.extend_from_slice(&s.to_le_bytes());
    }
    let mut out = Vec::new();
    let mut peak = 0.0;
    let mut clips = 0;
    decode_capture_packet_to_mono_f64(
        &f32_bytes, 2, 2, 32, true, 0, &mut out, &mut peak, &mut clips,
    )
    .unwrap();
    assert_eq!(out.len(), 2);
    assert!((out[0] - 0.25).abs() < 1e-6);
    assert!((out[1] - (-1.0)).abs() < 1e-6);
    assert_eq!(clips, 1);
    assert!((peak - 1.0).abs() < 1e-6);

    // 2. Mono 24-bit packed PCM: +0.5 -> 0x400000, -0.5 -> 0xC00000
    let pcm24 = [0x00u8, 0x00, 0x40, 0x00, 0x00, 0xC0];
    let mut out24 = Vec::new();
    let mut peak24 = 0.0;
    let mut clips24 = 0;
    decode_capture_packet_to_mono_f64(
        &pcm24,
        2,
        1,
        24,
        false,
        0,
        &mut out24,
        &mut peak24,
        &mut clips24,
    )
    .unwrap();
    assert!((out24[0] - 0.5).abs() < 1e-6);
    assert!((out24[1] - (-0.5)).abs() < 1e-6);
    assert_eq!(clips24, 0);

    // 3. Mono 16-bit PCM: +16384 -> +0.5
    let pcm16 = 16_384_i16.to_le_bytes();
    let mut out16 = Vec::new();
    let mut peak16 = 0.0;
    let mut clips16 = 0;
    decode_capture_packet_to_mono_f64(
        &pcm16,
        1,
        1,
        16,
        false,
        0,
        &mut out16,
        &mut peak16,
        &mut clips16,
    )
    .unwrap();
    assert!((out16[0] - 0.5).abs() < 1e-6);
}

#[test]
fn select_capture_device_prefers_umik_by_default_and_matches_filter() {
    let devs = vec![
        WasapiCaptureDevice {
            friendly_name: "Built-in Mic".to_string(),
            endpoint_id: "id-1".to_string(),
            adapter_name: Some("Built-in Audio".to_string()),
        },
        WasapiCaptureDevice {
            friendly_name: "Microphone (UMIK-1 Gain: 18dB)".to_string(),
            endpoint_id: "id-2".to_string(),
            adapter_name: Some("UMIK-1 Gain: 18dB".to_string()),
        },
    ];
    let auto = select_capture_device(&devs, None).unwrap();
    assert_eq!(auto.endpoint_id, "id-2");

    let filtered = select_capture_device(&devs, Some("built-in")).unwrap();
    assert_eq!(filtered.endpoint_id, "id-1");

    assert!(select_capture_device(&devs, Some("nonexistent")).is_err());
}

#[test]
fn memory_capture_aligns_with_ap_verify_find_alignment_lag() {
    let sr = 48_000u32;
    let n = 4_096usize;
    let mut reference = vec![0.0_f64; n];
    for (i, dst) in reference.iter_mut().enumerate().take(1_024) {
        let t = (i as f64) / f64::from(sr);
        // Short chirp probe for crisp cross-correlation peak.
        let phase = 2.0 * PI * (200.0 * t + 20_000.0 * t * t);
        *dst = 0.5 * phase.sin();
    }

    let true_lag = 137usize;
    let mut delayed = vec![0.0_f64; n];
    for i in 0..(n - true_lag) {
        delayed[i + true_lag] = reference[i] * 0.7;
    }

    let mut cap = MemoryCaptureSource::new("Mock UMIK-1", sr, delayed);
    let stop = AtomicBool::new(false);
    let recorded = cap
        .record((n as f64) / f64::from(sr), &stop)
        .unwrap()
        .with_position(Some("main_seat".to_string()), Some([2.0, 3.2, 1.0]));
    assert_eq!(recorded.clipped_samples, 0);
    assert_eq!(recorded.position_label.as_deref(), Some("main_seat"));
    assert_eq!(recorded.position_m, Some([2.0, 3.2, 1.0]));

    let est_lag = find_alignment_lag(&reference, &recorded.samples);
    assert_eq!(
        est_lag, true_lag as isize,
        "expected lag {true_lag}, got {est_lag}"
    );
}

#[test]
fn cap1_cap2_accumulator_rejects_short_captures_aborts_and_midstream_discontinuities() {
    let mut pkt = Vec::new();
    for s in [0.25_f32, -0.25_f32] {
        pkt.extend_from_slice(&s.to_le_bytes());
    }

    // CAP1: short capture / timeout must return IncompleteCapture, never Ok.
    let mut short_acc = CaptureStreamAccumulator::new("Mock UMIK-1", 48_000, 1, 32, true, 0, 4);
    short_acc.push_packet(Some(&pkt), 2, 0).unwrap();
    let err = short_acc.finish(false, true).unwrap_err();
    assert!(
        matches!(
            err,
            CaptureError::IncompleteCapture {
                captured_frames: 2,
                expected_frames: 4,
                ..
            }
        ),
        "expected IncompleteCapture on timeout, got {err:?}"
    );

    // CAP1: abort flag returns IncompleteCapture even if frames were captured.
    let mut abort_acc = CaptureStreamAccumulator::new("Mock UMIK-1", 48_000, 1, 32, true, 0, 2);
    abort_acc.push_packet(Some(&pkt), 2, 0).unwrap();
    let err = abort_acc.finish(true, false).unwrap_err();
    assert!(matches!(err, CaptureError::IncompleteCapture { .. }));

    // CAP2: mid-stream DATA_DISCONTINUITY must return CaptureError::Discontinuity.
    let mut disc_acc = CaptureStreamAccumulator::new("Mock UMIK-1", 48_000, 1, 32, true, 0, 4);
    disc_acc.push_packet(Some(&pkt), 2, 0).unwrap();
    let err = disc_acc
        .push_packet(Some(&pkt), 2, CAPTURE_FLAG_DATA_DISCONTINUITY)
        .unwrap_err();
    assert!(
        matches!(err, CaptureError::Discontinuity { count: 1, .. }),
        "expected Discontinuity on mid-stream gap, got {err:?}"
    );

    // Healthy stream with SILENT packet completes cleanly with discontinuities == 0.
    let mut ok_acc = CaptureStreamAccumulator::new("Mock UMIK-1", 48_000, 1, 32, true, 0, 4);
    ok_acc.push_packet(Some(&pkt), 2, 0).unwrap();
    ok_acc.push_packet(None, 2, CAPTURE_FLAG_SILENT).unwrap();
    let audio = ok_acc.finish(false, false).unwrap();
    assert_eq!(audio.samples.len(), 4);
    assert_eq!(audio.discontinuities, 0);
}

#[test]
fn cap3_select_capture_device_excludes_own_virtual_loopback_endpoints() {
    let devs = vec![
        WasapiCaptureDevice {
            friendly_name: "Audiophile Player Virtual Capture (UMIK-1)".to_string(),
            endpoint_id: "{0.0.1.00000000}.{aaaa1111-bbbb-cccc-dddd-eeeeeeeeeeee}".to_string(),
            adapter_name: Some("Audiophile Player".to_string()),
        },
        WasapiCaptureDevice {
            // PLY-4: renamed virtual endpoint with opaque GUID ID must still be excluded via
            // immutable `PKEY_DeviceInterface_FriendlyName` (`adapter_name`).
            friendly_name: "Custom Studio Mic (UMIK-1)".to_string(),
            endpoint_id: "{0.0.1.00000000}.{bbbb2222-bbbb-cccc-dddd-eeeeeeeeeeee}".to_string(),
            adapter_name: Some("Audiophile Player".to_string()),
        },
        WasapiCaptureDevice {
            friendly_name: "Line In (Realtek)".to_string(),
            endpoint_id: "{0.0.1.00000000}.{cccc3333-bbbb-cccc-dddd-eeeeeeeeeeee}".to_string(),
            adapter_name: Some("Realtek High Definition Audio".to_string()),
        },
    ];
    let picked = select_capture_device(&devs, None).unwrap();
    assert_eq!(
        picked.endpoint_id,
        "{0.0.1.00000000}.{cccc3333-bbbb-cccc-dddd-eeeeeeeeeeee}"
    );
    assert!(select_capture_device(&devs[..2], None).is_err());
    assert!(select_capture_device(&devs, Some("Custom Studio Mic")).is_err());
}

#[test]
#[ignore = "requires local Windows audio input hardware (e.g. UMIK-1)"]
fn local_hardware_enumerate_wasapi_capture_devices() {
    let devs = enumerate_wasapi_capture_devices().expect("enumerate WASAPI capture devices");
    for d in &devs {
        eprintln!("capture device: {} ({})", d.friendly_name, d.endpoint_id);
    }
    assert!(!devs.is_empty());
}
