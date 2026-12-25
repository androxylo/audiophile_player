// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Opt-in real-file HTTP streaming equivalence tests (`roundtrip-audiophile_player.md` P7).
//!
//! Skips cleanly (with a `skipped:` diagnostic line) when `AP_CORPUS_DIR` / `AP_CORPUS_FILE` are
//! unset, because synthetic HTTP loopback tests already cover the framing logic on CI.

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::thread;

use audiophile_player_source::flac::{
    AudioBlockSource, UNSUPPORTED_CHANNEL_LAYOUT_PREFIX, decode_flac_full_memory,
    decode_flac_full_memory_int32,
};
use audiophile_player_source::http_stream::{
    HttpAudioSource, HttpStreamHints, StreamTargetPolicy,
};
use audiophile_player_testkit::{corpus_or_skip, splitmix64};

const MAX_HTTP_CORPUS_BYTES: u64 = 200 * 1024 * 1024;
const MAX_HTTP_CORPUS_FILES: usize = 3;

fn build_wav_bytes_streaming_sentinel(rate_hz: u32, bits: u16, pcm_le: &[u8]) -> Vec<u8> {
    let channels: u16 = 2;
    let block_align = channels * (bits / 8);
    let byte_rate = rate_hz * u32::from(block_align);
    let mut out = Vec::with_capacity(44 + pcm_le.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&rate_hz.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&bits.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    out.extend_from_slice(pcm_le);
    out
}

fn spawn_loopback_server(
    content_type: String,
    body: Vec<u8>,
    chunked_seed: Option<u64>,
) -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().unwrap();
    let url = format!("http://{addr}/stream");
    let handle = thread::spawn(move || {
        let Ok((mut stream, _)) = listener.accept() else {
            return;
        };
        let mut req_buf = [0u8; 2048];
        let _ = stream.read(&mut req_buf);
        if let Some(mut st) = chunked_seed {
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
            );
            let _ = stream.write_all(hdr.as_bytes());
            let mut pos = 0usize;
            while pos < body.len() {
                let sz = (257 + (splitmix64(&mut st) as usize % 8_192)).min(body.len() - pos);
                let chunk = &body[pos..pos + sz];
                let line = format!("{:x}\r\n", chunk.len());
                if stream.write_all(line.as_bytes()).is_err()
                    || stream.write_all(chunk).is_err()
                    || stream.write_all(b"\r\n").is_err()
                {
                    break;
                }
                pos += sz;
            }
            let _ = stream.write_all(b"0\r\n\r\n");
        } else {
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(hdr.as_bytes());
            let _ = stream.write_all(&body);
        }
        let _ = stream.flush();
    });
    (url, handle)
}

fn drain_http_source(
    url: &str,
    seek_offset_s: Option<f64>,
) -> (Vec<f64>, Vec<f64>) {
    let mut src = HttpAudioSource::open_at_offset_with_policy(
        url,
        &HttpStreamHints::default(),
        seek_offset_s,
        StreamTargetPolicy::AllowLoopback,
        Arc::new(AtomicBool::new(false)),
    )
    .expect("open loopback HTTP source");
    let mut l = Vec::new();
    let mut r = Vec::new();
    while let Some(block) = src.read_next_block(8_192).expect("read HTTP block") {
        l.extend_from_slice(&block.left);
        r.extend_from_slice(&block.right);
    }
    (l, r)
}

fn assert_bitwise_eq(got: &[f64], expected: &[f64], label: &str) {
    assert_eq!(
        got.len(),
        expected.len(),
        "{label}: length mismatch {} vs {}",
        got.len(),
        expected.len()
    );
    for (i, (&g, &e)) in got.iter().zip(expected.iter()).enumerate() {
        assert_eq!(
            g.to_bits(),
            e.to_bits(),
            "{label}: sample mismatch at frame {i}"
        );
    }
}

#[test]
fn corpus_http_stream_flac_wav_l24be_equal_local_decode() {
    let c = corpus_or_skip!("corpus_http_stream", &["flac"]);
    let ff = c.format_filter();
    let mut tested = 0usize;

    c.for_each(|path, fseed, rel| {
        if tested >= MAX_HTTP_CORPUS_FILES {
            return;
        }
        let Ok(meta) = fs::metadata(path) else {
            return;
        };
        if meta.len() > MAX_HTTP_CORPUS_BYTES {
            println!("corpus[p7]: skipping oversized file={rel} ({} bytes)", meta.len());
            return;
        }
        let raw_i32 = match decode_flac_full_memory_int32(path) {
            Ok(d) => d,
            Err(e) if e.starts_with(UNSUPPORTED_CHANNEL_LAYOUT_PREFIX) => return,
            Err(e) => panic!("decode_flac_full_memory_int32 failed file={rel}: {e}"),
        };
        let spec = raw_i32.spec;
        if !ff.matches(spec.sample_rate_hz, spec.bits_per_sample) {
            return;
        }
        if spec.bits_per_sample != 16 && spec.bits_per_sample != 24 {
            return;
        }
        let full_f64 = decode_flac_full_memory(path).expect("full f64 decode");
        let flac_bytes = fs::read(path).expect("read FLAC bytes");

        // (a) Native FLAC over chunked HTTP with seeded chunk sizes.
        let (url_flac, h_flac) =
            spawn_loopback_server("audio/flac".to_string(), flac_bytes.clone(), Some(fseed));
        let (gl, gr) = drain_http_source(&url_flac, None);
        let _ = h_flac.join();
        assert_bitwise_eq(&gl, &full_f64.audio.left, &format!("flac-L file={rel}"));
        assert_bitwise_eq(&gr, &full_f64.audio.right, &format!("flac-R file={rel}"));

        // (a2) Seek via open_at_offset on native FLAC.
        let total_frames = full_f64.audio.left.len();
        if total_frames > spec.sample_rate_hz as usize {
            let mut st = fseed;
            let seek_frame = 1024 + (splitmix64(&mut st) as usize % (total_frames - 1024));
            let seek_s = (seek_frame as f64) / f64::from(spec.sample_rate_hz);
            let expected_start = (seek_s * f64::from(spec.sample_rate_hz)).round() as usize;
            let (url_seek, h_seek) =
                spawn_loopback_server("audio/flac".to_string(), flac_bytes, None);
            let (sl, sr) = drain_http_source(&url_seek, Some(seek_s));
            let _ = h_seek.join();
            let got_start = total_frames.saturating_sub(sl.len());
            assert!(
                got_start.abs_diff(expected_start) <= 1,
                "HTTP seek offset drift > 1 frame on file={rel}: got_start={got_start} expected={expected_start}"
            );
            assert_bitwise_eq(
                &sl,
                &full_f64.audio.left[got_start..],
                &format!("flac-seek-L file={rel}"),
            );
            assert_bitwise_eq(
                &sr,
                &full_f64.audio.right[got_start..],
                &format!("flac-seek-R file={rel}"),
            );
        }

        // Pack decoded PCM into LE (WAV) and BE (raw L16/L24) buffers.
        let bytes_per_sample = usize::from(spec.bits_per_sample / 8);
        let mut pcm_le = Vec::with_capacity(raw_i32.pcm.frames.len() * 2 * bytes_per_sample);
        let mut pcm_be = Vec::with_capacity(raw_i32.pcm.frames.len() * 2 * bytes_per_sample);
        for &[l, r] in &raw_i32.pcm.frames {
            for s in [l, r] {
                if spec.bits_per_sample == 16 {
                    let v = (s >> 16) as i16;
                    pcm_le.extend_from_slice(&v.to_le_bytes());
                    pcm_be.extend_from_slice(&v.to_be_bytes());
                } else {
                    let b = s.to_le_bytes(); // MSB-aligned in i32 => bytes [1..=3] are 24-bit LE
                    pcm_le.extend_from_slice(&[b[1], b[2], b[3]]);
                    pcm_be.extend_from_slice(&[b[3], b[2], b[1]]);
                }
            }
        }

        // (b) Streaming-sentinel WAV over HTTP.
        let wav = build_wav_bytes_streaming_sentinel(spec.sample_rate_hz, spec.bits_per_sample, &pcm_le);
        let (url_wav, h_wav) = spawn_loopback_server("audio/wav".to_string(), wav, None);
        let (wl, wr) = drain_http_source(&url_wav, None);
        let _ = h_wav.join();
        assert_bitwise_eq(&wl, &full_f64.audio.left, &format!("wav-L file={rel}"));
        assert_bitwise_eq(&wr, &full_f64.audio.right, &format!("wav-R file={rel}"));

        // (c) Raw big-endian L16 / L24 over HTTP.
        let lpcm_mime = if spec.bits_per_sample == 16 {
            format!("audio/L16;rate={};channels=2", spec.sample_rate_hz)
        } else {
            format!("audio/L24;rate={};channels=2", spec.sample_rate_hz)
        };
        let (url_lpcm, h_lpcm) = spawn_loopback_server(lpcm_mime, pcm_be, None);
        let (ll, lr) = drain_http_source(&url_lpcm, None);
        let _ = h_lpcm.join();
        assert_bitwise_eq(&ll, &full_f64.audio.left, &format!("lpcm-L file={rel}"));
        assert_bitwise_eq(&lr, &full_f64.audio.right, &format!("lpcm-R file={rel}"));

        tested += 1;
    });
}
