// SPDX-License-Identifier: GPL-3.0-or-later
// Stage-3 review tests: integer PCM encode (LE bytes) -> decode_integer_pcm_to_f64 roundtrip.

use audiophile_player_source::stream_capture::decode_integer_pcm_to_f64;
use audiophile_player_stream_protocol::ApStreamFormat;

fn fmt(bits: u16) -> ApStreamFormat {
    ApStreamFormat {
        sample_rate: 384_000,
        channels: 2,
        bits_per_sample: bits,
        valid_bits_per_sample: bits,
        block_align: 2 * bits / 8,
        ..Default::default()
    }
}

fn edge_values(bits: u32) -> Vec<i64> {
    let max = (1i64 << (bits - 1)) - 1;
    let min = -(1i64 << (bits - 1));
    let mut v = vec![
        min,
        min + 1,
        -2,
        -1,
        0,
        1,
        2,
        max - 1,
        max,
        min / 2,
        max / 2,
    ];
    let mut x: u64 = 0x2545_F491_4F6C_DD1D;
    for _ in 0..4000 {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let span = (max - min + 1) as u64;
        v.push(min + (x % span) as i64);
    }
    v
}

#[test]
fn review_roundtrip_integer_pcm_16_24_32_bit_exact() {
    for bits in [16u32, 24, 32] {
        let vals = edge_values(bits);
        let mut raw = Vec::new();
        for (i, &l) in vals.iter().enumerate() {
            let r = vals[vals.len() - 1 - i];
            for s in [l, r] {
                let b = (s as i32).to_le_bytes();
                raw.extend_from_slice(&b[..(bits / 8) as usize]);
            }
        }
        let (mut left, mut right) = (Vec::new(), Vec::new());
        let n = decode_integer_pcm_to_f64(&raw, &fmt(bits as u16), &mut left, &mut right).unwrap();
        assert_eq!(n, vals.len());
        let scale = (1u64 << (bits - 1)) as f64;
        for (i, &l) in vals.iter().enumerate() {
            let r = vals[vals.len() - 1 - i];
            assert_eq!(left[i] * scale, l as f64, "{bits}-bit L sample {l}");
            assert_eq!(right[i] * scale, r as f64, "{bits}-bit R sample {r}");
            assert!((-1.0..1.0).contains(&left[i]));
        }
    }
}

#[test]
fn review_pcm_decode_rejects_partial_frames_and_empty_is_zero() {
    for bits in [16u16, 24, 32] {
        let (mut l, mut r) = (Vec::new(), Vec::new());
        assert_eq!(
            decode_integer_pcm_to_f64(&[], &fmt(bits), &mut l, &mut r).unwrap(),
            0
        );
        let frame = (2 * bits / 8) as usize;
        assert!(
            decode_integer_pcm_to_f64(&vec![0u8; frame + 1], &fmt(bits), &mut l, &mut r).is_err()
        );
    }
}
