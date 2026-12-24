// SPDX-License-Identifier: GPL-3.0-or-later
// Stage-3 review tests: write_stereo_wav -> load_stereo_wav with edge-case samples, and
// hand-built integer PCM WAVs -> load_stereo_wav.

use std::fs;
use std::path::PathBuf;

use audiophile_player_dsp::convolution::{WavOutputFormat, load_stereo_wav, write_stereo_wav};

fn tmp(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("ap_review_wav_{}_{name}", std::process::id()))
}

struct XorShift(u64);
impl XorShift {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
}

fn gen_samples(rng: &mut XorShift, n: usize) -> Vec<f64> {
    let mut v = vec![
        0.0,
        -0.0,
        1.0,
        -1.0,
        f64::MIN_POSITIVE,
        5e-324,
        -5e-324,
        1e-310,
        0.999_999_999_999,
    ];
    while v.len() < n {
        let f = f64::from_bits(rng.next());
        v.push(if f.is_finite() && f.abs() <= 4.0 {
            f
        } else {
            (rng.next() as i64 as f64) / 9.3e18
        });
    }
    v
}

#[test]
fn review_roundtrip_wav_f64_bit_exact_edge_values() {
    let mut rng = XorShift(0x0bad_cafe);
    let left = gen_samples(&mut rng, 4096);
    let right: Vec<f64> = left.iter().rev().copied().collect();
    let path = tmp("f64.wav");
    write_stereo_wav(&path, 352_800, &left, &right, WavOutputFormat::Float64).unwrap();
    let w = load_stereo_wav(&path).unwrap();
    let _ = fs::remove_file(&path);
    assert_eq!(w.sample_rate_hz, 352_800);
    assert_eq!(w.left.len(), left.len());
    for (i, (a, b)) in w.left.iter().zip(&left).enumerate() {
        assert_eq!(a.to_bits(), b.to_bits(), "L[{i}] {b:e} -> {a:e}");
    }
    for (a, b) in w.right.iter().zip(&right) {
        assert_eq!(a.to_bits(), b.to_bits());
    }
}

#[test]
fn review_roundtrip_wav_f32_matches_f32_cast() {
    let mut rng = XorShift(17);
    let left = gen_samples(&mut rng, 2048);
    let right = left.clone();
    let path = tmp("f32.wav");
    write_stereo_wav(&path, 44_100, &left, &right, WavOutputFormat::Float32).unwrap();
    let w = load_stereo_wav(&path).unwrap();
    let _ = fs::remove_file(&path);
    for (a, b) in w.left.iter().zip(&left) {
        assert_eq!(a.to_bits(), ((*b as f32) as f64).to_bits(), "{b:e}");
    }
}

#[test]
fn review_roundtrip_wav_single_frame_and_odd_rates() {
    for rate in [1u32, 8_000, 384_000, 768_000, u32::MAX] {
        let path = tmp(&format!("one_{rate}.wav"));
        if write_stereo_wav(&path, rate, &[0.25], &[-0.75], WavOutputFormat::Float64).is_err() {
            // Writer refusing (e.g. byte_rate overflow at u32::MAX) is a clean rejection.
            continue;
        }
        let w = load_stereo_wav(&path);
        let _ = fs::remove_file(&path);
        match w {
            Ok(w) => {
                assert_eq!(w.sample_rate_hz, rate);
                assert_eq!((w.left[0], w.right[0]), (0.25, -0.75));
            }
            Err(e) => panic!("rate {rate}: writer accepted but reader rejected: {e}"),
        }
    }
}

fn int_wav(bits: u16, frames: &[[i32; 2]]) -> Vec<u8> {
    let bps = (bits / 8) as u32;
    let data_len = frames.len() as u32 * 2 * bps;
    let mut b = Vec::new();
    b.extend_from_slice(b"RIFF");
    b.extend_from_slice(&(36 + data_len).to_le_bytes());
    b.extend_from_slice(b"WAVEfmt ");
    b.extend_from_slice(&16u32.to_le_bytes());
    b.extend_from_slice(&1u16.to_le_bytes());
    b.extend_from_slice(&2u16.to_le_bytes());
    b.extend_from_slice(&48_000u32.to_le_bytes());
    b.extend_from_slice(&(48_000 * 2 * bps).to_le_bytes());
    b.extend_from_slice(&((2 * bps) as u16).to_le_bytes());
    b.extend_from_slice(&bits.to_le_bytes());
    b.extend_from_slice(b"data");
    b.extend_from_slice(&data_len.to_le_bytes());
    for f in frames {
        for &s in f {
            b.extend_from_slice(&s.to_le_bytes()[..bps as usize]);
        }
    }
    b
}

#[test]
fn review_roundtrip_int_pcm_wav_load_sign_extension() {
    let mut rng = XorShift(3);
    for bits in [16u16, 24, 32] {
        let max = ((1i64 << (bits - 1)) - 1) as i32;
        let min = (-(1i64 << (bits - 1))) as i32;
        let mut frames = vec![[min, max], [-1, 0], [1, min + 1]];
        for _ in 0..1000 {
            let x = rng.next() as i32;
            let shift = 32 - u32::from(bits);
            frames.push([
                (x << shift) >> shift,
                ((x.rotate_left(7)) << shift) >> shift,
            ]);
        }
        let path = tmp(&format!("int{bits}.wav"));
        fs::write(&path, int_wav(bits, &frames)).unwrap();
        let w = load_stereo_wav(&path);
        let _ = fs::remove_file(&path);
        let w = w.unwrap_or_else(|e| panic!("{bits}-bit int WAV: {e}"));
        let scale = (1u64 << (bits - 1)) as f64;
        for (i, f) in frames.iter().enumerate() {
            assert_eq!(w.left[i] * scale, f64::from(f[0]), "{bits}-bit L[{i}]");
            assert_eq!(w.right[i] * scale, f64::from(f[1]), "{bits}-bit R[{i}]");
        }
    }
}
