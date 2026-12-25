// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Opt-in real-file corpus wire-format pack/unpack round-trip tests (`roundtrip-audiophile_player.md` P6).
//!
//! Feeds real MSB-aligned decoded FLAC PCM bit patterns through `WaveRtFramePump::fill_slice`
//! and `decode_wire_frames` across all supported DAC wire formats.

use std::path::PathBuf;

use audiophile_player_core::format::DacWireFormat;
use audiophile_player_output_win::wdm_ks::{WaveRtFramePump, decode_wire_frames};
use audiophile_player_source::flac::{
    UNSUPPORTED_CHANNEL_LAYOUT_PREFIX, decode_flac_full_memory_int32,
};
use audiophile_player_testkit::{FormatFilter, Source, bundled_fixture_path, corpus};

fn corpus_or_fixture(test: &'static str) -> (u64, FormatFilter, Vec<(PathBuf, String)>) {
    match corpus(test, &["flac"]) {
        Source::Corpus(c) => {
            let mut items = Vec::new();
            let seed = c.seed;
            let ff = c.format_filter();
            c.for_each(|p, _fseed, rel| items.push((p.to_path_buf(), rel.to_string())));
            (seed, ff, items)
        }
        Source::None { reason } => {
            println!("corpus[{test}]: {reason}; using bundled fixture");
            (
                0x2026_0506,
                FormatFilter::default(),
                vec![(
                    bundled_fixture_path(),
                    "original_nocturne_24_96.flac".to_string(),
                )],
            )
        }
    }
}

fn roundtrip_wire(frames: &[[i32; 2]], fmt: DacWireFormat) -> Vec<[i32; 2]> {
    let mut bytes = vec![0u8; frames.len() * fmt.bytes_per_frame()];
    let mut pump = WaveRtFramePump::new(frames, fmt);
    let written = pump.fill_slice(&mut bytes);
    assert_eq!(written, frames.len());
    decode_wire_frames(&bytes, fmt).expect("decode_wire_frames")
}

#[test]
fn corpus_wire_roundtrip_all_formats_real_pcm() {
    let (seed, ff, files) = corpus_or_fixture("corpus_wire_roundtrip");

    for (path, rel) in &files {
        let decoded = match decode_flac_full_memory_int32(path) {
            Ok(d) => d,
            Err(e) if e.starts_with(UNSUPPORTED_CHANNEL_LAYOUT_PREFIX) => continue,
            Err(e) => panic!("decode failed file={rel} seed={seed:#x}: {e}"),
        };
        let spec = decoded.spec;
        if !ff.matches(spec.sample_rate_hz, spec.bits_per_sample) {
            continue;
        }
        // Cap to 250k frames per file so wire-pack stays sub-second even on huge HiRes files.
        let take = decoded.pcm.frames.len().min(250_000);
        let frames = &decoded.pcm.frames[..take];

        // Int32 is always bit-exact for any decoded <=32-bit PCM.
        assert_eq!(
            roundtrip_wire(frames, DacWireFormat::Int32),
            frames,
            "Int32 wire mismatch file={rel} seed={seed:#x}"
        );

        // Int24In32 and Int24Packed are bit-exact for <=24-bit sources (lower 8 bits are 0).
        if spec.bits_per_sample <= 24 {
            assert_eq!(
                roundtrip_wire(frames, DacWireFormat::Int24In32),
                frames,
                "Int24In32 wire mismatch file={rel} seed={seed:#x}"
            );
            assert_eq!(
                roundtrip_wire(frames, DacWireFormat::Int24Packed),
                frames,
                "Int24Packed wire mismatch file={rel} seed={seed:#x}"
            );
        }

        // Int16 is bit-exact for <=16-bit sources, and strictly within +/- 1.5 LSB16 (TPDF + round)
        // when quantizing 24-bit sources down to Int16.
        let decoded_16 = roundtrip_wire(frames, DacWireFormat::Int16);
        assert_eq!(decoded_16.len(), frames.len());
        if spec.bits_per_sample <= 16 {
            assert_eq!(
                decoded_16, frames,
                "Int16 wire mismatch on {}-bit source file={rel} seed={seed:#x}",
                spec.bits_per_sample
            );
        } else {
            let lsb16 = (1_i64) << 16;
            let bound = (lsb16 * 3) / 2 + 1;
            for (i, (&orig, &rt)) in frames.iter().zip(decoded_16.iter()).enumerate() {
                for ch in 0..2 {
                    assert_eq!(
                        rt[ch] & 0xFFFF,
                        0,
                        "Int16 wire output must zero bottom 16 bits at frame {i}"
                    );
                    let err = (i64::from(rt[ch]) - i64::from(orig[ch])).abs();
                    assert!(
                        err <= bound,
                        "24->16 wire error {err} exceeded bound {bound} at frame {i} ch {ch} file={rel} seed={seed:#x}"
                    );
                }
            }
        }
    }
}
