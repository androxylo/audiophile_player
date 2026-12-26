// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Opt-in real-file corpus round-trip tests for FLAC decoding, seeking, streaming chunks,
//! and metadata/peak header fuzzing (`roundtrip-audiophile_player.md` P1, P2, P3, P12).
//!
//! When `AP_CORPUS_DIR` / `AP_CORPUS_FILE` (or `AP_NULL_LIBRARY` / `AP_NULL_FILE`) are unset,
//! tests fall back deterministically to the bundled CC0 24-bit / 96 kHz Nocturne fixture.

use std::path::{Path, PathBuf};

use audiophile_player_source::flac::{
    AudioBlockSource, FlacBlockReader, UNSUPPORTED_CHANNEL_LAYOUT_PREFIX, decode_flac_full_memory,
    decode_flac_full_memory_int32, validate_flac_stream_params,
};
use audiophile_player_source::md5::{FlacSampleMd5Hasher, md5_to_hex};
use audiophile_player_testkit::{
    FormatFilter, Source, bundled_fixture_path, corpus, corpus_with_limit, random_chunk_sizes,
    splitmix64,
};

fn corpus_files_or_fixture(
    test: &'static str,
    limit: Option<usize>,
) -> (u64, FormatFilter, Vec<(PathBuf, String)>) {
    match corpus_with_limit(test, &["flac"], limit) {
        Source::Corpus(c) => {
            let mut items = Vec::new();
            let seed = c.seed;
            let ff = c.format_filter();
            c.for_each(|p, _fseed, rel| {
                items.push((p.to_path_buf(), rel.to_string()));
            });
            (seed, ff, items)
        }
        Source::None { reason } => {
            println!("corpus[{test}]: {reason}; using bundled fixture");
            let fixture = bundled_fixture_path();
            (
                0x2026_0501,
                FormatFilter::default(),
                vec![(fixture, "original_nocturne_24_96.flac".to_string())],
            )
        }
    }
}

fn check_single_file_p1_p3(
    path: &Path,
    rel: &str,
    seed: u64,
    filter: FormatFilter,
) -> Option<bool> {
    let mut reader = match FlacBlockReader::open(path) {
        Ok(r) => r,
        Err(e) if e.starts_with(UNSUPPORTED_CHANNEL_LAYOUT_PREFIX) => {
            println!("corpus[p1/p3]: unsupported multichannel skipped file={rel} ({e})");
            return None;
        }
        Err(e) => panic!("FlacBlockReader::open failed on file={rel} seed={seed:#x}: {e}"),
    };

    let spec = reader.spec();
    if !filter.matches(spec.sample_rate_hz, spec.bits_per_sample) {
        return None;
    }

    let total_est = reader.total_frames().unwrap_or(65_536) as usize;
    let chunks = random_chunk_sizes(total_est.max(1), seed);
    let mut chunk_iter = chunks.into_iter().cycle();

    let mut streamed_l = Vec::new();
    let mut streamed_r = Vec::new();
    while let Some(block) = reader
        .read_next_block(chunk_iter.next().unwrap_or(4096))
        .unwrap_or_else(|e| {
            panic!(
                "read_next_block failed on file={rel} seed={seed:#x} rate={} bits={}: {e}",
                spec.sample_rate_hz, spec.bits_per_sample
            )
        })
    {
        if reader.source_channels() == 1 {
            for (i, (&l, &r)) in block.left.iter().zip(block.right.iter()).enumerate() {
                assert_eq!(
                    l.to_bits(),
                    r.to_bits(),
                    "mono dual-mono mismatch at block offset {i} file={rel} seed={seed:#x}"
                );
            }
        }
        streamed_l.extend_from_slice(&block.left);
        streamed_r.extend_from_slice(&block.right);
    }

    if let Some(expected_frames) = reader.total_frames() {
        assert_eq!(
            streamed_l.len() as u64,
            expected_frames,
            "frame count mismatch file={rel} seed={seed:#x} rate={} bits={}",
            spec.sample_rate_hz,
            spec.bits_per_sample
        );
    }

    // P1: Independent RFC 9639 §8.2 STREAMINFO.md5 verification.
    let md5_present = match reader.streaminfo_md5() {
        Some(expected_md5) => {
            let computed = reader.computed_md5();
            if computed != Some(expected_md5) {
                // Re-decode via full-memory int32 path to distinguish streaming reader vs decoder bug.
                let full_i32 = decode_flac_full_memory_int32(path).expect("full int32 re-decode");
                let shift = 32u32.saturating_sub(u32::from(spec.bits_per_sample));
                let mut hasher = FlacSampleMd5Hasher::new(spec.bits_per_sample);
                let mut raw_samples = Vec::with_capacity(
                    full_i32.pcm.frames.len() * usize::from(reader.source_channels()),
                );
                for &[l, r] in &full_i32.pcm.frames {
                    raw_samples.push(l >> shift);
                    if reader.source_channels() == 2 {
                        raw_samples.push(r >> shift);
                    }
                }
                hasher.update_raw_samples(&raw_samples);
                let full_md5 = hasher.finalize();
                panic!(
                    "MD5 mismatch file={rel} seed={seed:#x} rate={} bits={} ch={}: \
                     streaminfo={} streaming={:?} full_i32={}",
                    spec.sample_rate_hz,
                    spec.bits_per_sample,
                    reader.source_channels(),
                    md5_to_hex(&expected_md5),
                    computed.map(|d| md5_to_hex(&d)),
                    md5_to_hex(&full_md5),
                );
            }
            true
        }
        None => false,
    };

    // P3: Bitwise equality against full-memory f64 decode.
    let full = decode_flac_full_memory(path).unwrap_or_else(|e| {
        panic!("decode_flac_full_memory failed file={rel} seed={seed:#x}: {e}")
    });
    assert_eq!(
        reader.spec(),
        full.spec,
        "StreamSpec mismatch file={rel} seed={seed:#x}"
    );
    assert_eq!(
        streamed_l.len(),
        full.audio.left.len(),
        "streamed vs full length mismatch file={rel} seed={seed:#x}"
    );
    for (i, (&sl, &fl)) in streamed_l.iter().zip(full.audio.left.iter()).enumerate() {
        assert_eq!(
            sl.to_bits(),
            fl.to_bits(),
            "left sample mismatch at frame {i} file={rel} seed={seed:#x}"
        );
    }
    for (i, (&sr, &fr)) in streamed_r.iter().zip(full.audio.right.iter()).enumerate() {
        assert_eq!(
            sr.to_bits(),
            fr.to_bits(),
            "right sample mismatch at frame {i} file={rel} seed={seed:#x}"
        );
    }

    Some(md5_present)
}

#[test]
fn corpus_flac_decode_md5_and_random_chunks_match_streaminfo_and_full_decode() {
    let (seed, ff, files) = corpus_files_or_fixture("corpus_flac_decode_md5_and_chunks", None);
    let mut checked = 0usize;
    let mut md5_unset = 0usize;
    for (i, (path, rel)) in files.iter().enumerate() {
        let fseed = seed ^ (i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        if let Some(md5_set) = check_single_file_p1_p3(path, rel, fseed, ff) {
            checked += 1;
            if !md5_set {
                md5_unset += 1;
            }
        }
    }
    println!("corpus[p1/p3]: checked={checked} md5_unset={md5_unset}/{checked} seed={seed:#x}");
}

#[test]
fn corpus_skip_frames_then_read_equals_full_decode_suffix() {
    let (seed, ff, files) = corpus_files_or_fixture("corpus_skip_frames", None);
    for (idx, (path, rel)) in files.iter().enumerate() {
        let probe = match FlacBlockReader::open(path) {
            Ok(r) => r,
            Err(e) if e.starts_with(UNSUPPORTED_CHANNEL_LAYOUT_PREFIX) => continue,
            Err(e) => panic!("FlacBlockReader::open failed file={rel} seed={seed:#x}: {e}"),
        };
        let spec = probe.spec();
        if !ff.matches(spec.sample_rate_hz, spec.bits_per_sample) {
            continue;
        }
        drop(probe);

        let full = decode_flac_full_memory(path)
            .unwrap_or_else(|e| panic!("full decode failed file={rel} seed={seed:#x}: {e}"));
        let n = full.audio.left.len() as u64;
        if n < 2 {
            continue;
        }

        let mut st = seed ^ (idx as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let k_rand = 1 + (splitmix64(&mut st) % (n - 1));
        let max_chunks = (n / 4096).max(1);
        let m = 1 + (splitmix64(&mut st) % max_chunks);
        let delta: i64 = if splitmix64(&mut st) & 1 == 0 { -1 } else { 1 };
        let k_boundary = ((m as i64 * 4096 + delta).clamp(1, (n - 1) as i64)) as u64;
        let k_last = n - 1;

        for &k in &[k_rand, k_boundary, k_last] {
            let mut r = FlacBlockReader::open(path).expect("reopen FLAC");
            let skipped = r.skip_frames(k, None).unwrap_or_else(|e| {
                panic!("skip_frames({k}) failed file={rel} seed={seed:#x}: {e}")
            });
            assert_eq!(
                skipped, k,
                "skip_frames returned {skipped}, expected {k} file={rel} seed={seed:#x}"
            );

            let mut suf_l = Vec::new();
            let mut suf_r = Vec::new();
            while let Some(block) = r.read_next_block(3_331).expect("read after skip") {
                suf_l.extend_from_slice(&block.left);
                suf_r.extend_from_slice(&block.right);
            }
            assert_eq!(
                r.computed_md5(),
                None,
                "computed_md5 must be None after skip_frames file={rel} seed={seed:#x}"
            );

            let start = k as usize;
            let exp_l = &full.audio.left[start..];
            let exp_r = &full.audio.right[start..];
            assert_eq!(
                suf_l.len(),
                exp_l.len(),
                "suffix length mismatch at k={k} file={rel} seed={seed:#x}"
            );
            for (i, (&gl, &el)) in suf_l.iter().zip(exp_l.iter()).enumerate() {
                assert_eq!(
                    gl.to_bits(),
                    el.to_bits(),
                    "left suffix mismatch at k={k} offset={i} file={rel} seed={seed:#x}"
                );
            }
            for (i, (&gr, &er)) in suf_r.iter().zip(exp_r.iter()).enumerate() {
                assert_eq!(
                    gr.to_bits(),
                    er.to_bits(),
                    "right suffix mismatch at k={k} offset={i} file={rel} seed={seed:#x}"
                );
            }
        }

        // Skipping past EOF must report exact N skipped and set is_eof().
        let mut r_eof = FlacBlockReader::open(path).expect("reopen for eof skip");
        let skipped_eof = r_eof.skip_frames(n + 10, None).expect("skip past eof");
        assert_eq!(
            skipped_eof, n,
            "skip_frames(N+10) expected {n}, got {skipped_eof} file={rel} seed={seed:#x}"
        );
        assert!(
            r_eof.is_eof(),
            "reader must report is_eof() after skipping past EOF file={rel} seed={seed:#x}"
        );
        assert!(
            r_eof
                .read_next_block(1024)
                .expect("read after eof")
                .is_none(),
            "read after past-EOF skip must return None"
        );
    }
}

#[test]
fn corpus_metadata_parse_never_errors_and_peak_meta_finite() {
    let (seed, ff, files) = corpus_files_or_fixture("corpus_metadata_parse", Some(500));
    let mut checked = 0usize;
    let mut unsupported = 0usize;
    for (path, rel) in &files {
        let reader = match FlacBlockReader::open(path) {
            Ok(r) => r,
            Err(e) if e.starts_with(UNSUPPORTED_CHANNEL_LAYOUT_PREFIX) => {
                unsupported += 1;
                continue;
            }
            Err(e) => panic!("metadata header open failed file={rel} seed={seed:#x}: {e}"),
        };
        let spec = reader.spec();
        if !ff.matches(spec.sample_rate_hz, spec.bits_per_sample) {
            continue;
        }
        validate_flac_stream_params(
            reader.source_channels(),
            spec.sample_rate_hz,
            u32::from(spec.bits_per_sample),
            path,
        )
        .unwrap_or_else(|e| {
            panic!("validate_flac_stream_params rejected opened file={rel} seed={seed:#x}: {e}")
        });

        let peak = reader.peak_meta();
        for (label, val) in [
            ("true_peak_linear", peak.true_peak_linear),
            ("replaygain_track_peak", peak.replaygain_track_peak),
            ("replaygain_album_peak", peak.replaygain_album_peak),
        ] {
            if let Some(v) = val {
                assert!(
                    v.is_finite() && (0.0..=4.0).contains(&v),
                    "out-of-range {label}={v} file={rel} seed={seed:#x}"
                );
            }
        }
        for (label, val) in [
            ("replaygain_track_gain_db", peak.replaygain_track_gain_db),
            ("replaygain_album_gain_db", peak.replaygain_album_gain_db),
        ] {
            if let Some(v) = val {
                assert!(
                    v.is_finite(),
                    "non-finite {label}={v} file={rel} seed={seed:#x}"
                );
            }
        }
        let _track_meta = reader.track_meta();
        checked += 1;
    }
    println!("corpus[p12]: checked={checked} unsupported={unsupported} seed={seed:#x}");
    // Ensure corpus() default helper compiles and is exercised cleanly too.
    let _ = corpus("corpus_metadata_parse_probe", &["flac"]);
}
