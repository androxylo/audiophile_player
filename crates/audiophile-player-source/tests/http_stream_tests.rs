// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

use std::io::{Cursor, Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use audiophile_player_source::flac::AudioBlockSource;
use audiophile_player_source::http_stream::{
    HttpAudioSource, HttpBodyReader, HttpScheme, HttpStreamHints, ParsedHttpUrl,
    StreamContainerFormat, StreamTargetPolicy, is_blocked_stream_ip, parse_lpcm_params,
    validate_stream_host_lexical,
};
use flac_codec::encode::{FlacSampleWriter, Options};

fn open_loopback(
    url: &str,
    hints: &HttpStreamHints,
    seek_offset_s: Option<f64>,
    cancel: Arc<AtomicBool>,
) -> Result<HttpAudioSource, String> {
    HttpAudioSource::open_at_offset_with_policy(
        url,
        hints,
        seek_offset_s,
        StreamTargetPolicy::AllowLoopback,
        cancel,
    )
}

fn encode_test_flac_bytes(rate_hz: u32, bits: u32, samples: &[i32]) -> Vec<u8> {
    let mut out = Cursor::new(Vec::new());
    let mut writer = FlacSampleWriter::new(
        &mut out,
        Options::default(),
        rate_hz,
        bits,
        2,
        Some(samples.len() as u64),
    )
    .expect("FlacSampleWriter");
    writer.write(samples).expect("write flac samples");
    writer.finalize().expect("finalize flac");
    out.into_inner()
}

/// Wrap a native FLAC byte buffer into a minimal RFC 3533 Ogg FLAC v1.0 logical bitstream.
fn wrap_native_flac_in_ogg(native_flac: &[u8], serial: u32) -> Vec<u8> {
    assert!(&native_flac[0..4] == b"fLaC");
    // Locate the end of STREAMINFO (4-byte header + 34-byte body = 38 bytes after "fLaC").
    let streaminfo_end = 4 + 4 + 34;
    let mut packets: Vec<Vec<u8>> = Vec::new();

    // Packet 0: Ogg FLAC BOS header + "fLaC" + STREAMINFO.
    let mut bos = Vec::new();
    bos.push(0x7F);
    bos.extend_from_slice(b"FLAC");
    bos.push(1); // major
    bos.push(0); // minor
    // Count additional metadata packets after STREAMINFO.
    let mut pos = streaminfo_end;
    let mut extra_meta = Vec::new();
    let mut is_last = (native_flac[4] & 0x80) != 0;
    while !is_last {
        let hdr = &native_flac[pos..pos + 4];
        is_last = (hdr[0] & 0x80) != 0;
        let len = ((hdr[1] as usize) << 16) | ((hdr[2] as usize) << 8) | (hdr[3] as usize);
        extra_meta.push(native_flac[pos..pos + 4 + len].to_vec());
        pos += 4 + len;
    }
    bos.extend_from_slice(&(extra_meta.len() as u16).to_be_bytes());
    bos.extend_from_slice(&native_flac[..streaminfo_end]);
    packets.push(bos);
    packets.extend(extra_meta);
    // Remaining bytes are raw FLAC audio frames -> put into one audio packet for test.
    packets.push(native_flac[pos..].to_vec());

    let mut out = Vec::new();
    for (idx, pkt) in packets.iter().enumerate() {
        let mut htype = 0u8;
        if idx == 0 {
            htype |= 0x02; // BOS
        }
        if idx + 1 == packets.len() {
            htype |= 0x04; // EOS
        }
        write_ogg_page(&mut out, htype, serial, idx as u32, pkt);
    }
    out
}

fn write_ogg_page(out: &mut Vec<u8>, header_type: u8, serial: u32, seq: u32, pkt: &[u8]) {
    let mut segs = Vec::new();
    let mut rem = pkt.len();
    while rem >= 255 {
        segs.push(255u8);
        rem -= 255;
    }
    segs.push(rem as u8);
    assert!(segs.len() <= 255);

    out.extend_from_slice(b"OggS");
    out.push(0); // version
    out.push(header_type);
    out.extend_from_slice(&0u64.to_le_bytes()); // granule
    out.extend_from_slice(&serial.to_le_bytes());
    out.extend_from_slice(&seq.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // crc (not verified by our demuxer)
    out.push(segs.len() as u8);
    out.extend_from_slice(&segs);
    out.extend_from_slice(pkt);
}

fn build_wav_bytes(
    rate_hz: u32,
    bits: u16,
    samples_le_bytes: &[u8],
    streaming_sentinel: bool,
) -> Vec<u8> {
    let channels: u16 = 2;
    let block_align = channels * (bits / 8);
    let byte_rate = rate_hz * u32::from(block_align);
    let data_len = if streaming_sentinel {
        0xFFFF_FFFFu32
    } else {
        samples_le_bytes.len() as u32
    };
    let riff_len = if streaming_sentinel {
        0xFFFF_FFFFu32
    } else {
        36 + data_len
    };
    let mut out = Vec::new();
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_len.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // WAVE_FORMAT_PCM
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&rate_hz.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&bits.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    out.extend_from_slice(samples_le_bytes);
    out
}

fn spawn_single_http_server(
    content_type: &'static str,
    body: Vec<u8>,
    chunked: bool,
) -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().unwrap();
    let url = format!("http://{addr}/stream");
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let mut req_buf = [0u8; 1024];
        let _ = stream.read(&mut req_buf);
        if chunked {
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
            );
            stream.write_all(hdr.as_bytes()).unwrap();
            for chunk in body.chunks(317) {
                let sz = format!("{:x}\r\n", chunk.len());
                stream.write_all(sz.as_bytes()).unwrap();
                stream.write_all(chunk).unwrap();
                stream.write_all(b"\r\n").unwrap();
            }
            stream.write_all(b"0\r\n\r\n").unwrap();
        } else {
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(hdr.as_bytes()).unwrap();
            stream.write_all(&body).unwrap();
        }
        let _ = stream.flush();
    });
    (url, handle)
}

#[test]
fn parses_http_and_https_urls_and_rejects_unsafe_or_unsupported_schemes() {
    let u = ParsedHttpUrl::parse("http://192.168.0.10:56923/stream.wav?id=1").unwrap();
    assert_eq!(u.scheme, HttpScheme::Http);
    assert_eq!(u.host, "192.168.0.10");
    assert_eq!(u.port, 56923);
    assert_eq!(u.path_and_query, "/stream.wav?id=1");
    assert_eq!(u.host_header, "192.168.0.10:56923");

    let s = ParsedHttpUrl::parse("https://example.com/tidal.flac?sig=abc").unwrap();
    assert_eq!(s.scheme, HttpScheme::Https);
    assert_eq!(s.host, "example.com");
    assert_eq!(s.port, 443);
    assert_eq!(s.path_and_query, "/tidal.flac?sig=abc");
    assert_eq!(s.host_header, "example.com");

    let s_port = ParsedHttpUrl::parse("https://example.com:8443/live").unwrap();
    assert_eq!(s_port.port, 8443);
    assert_eq!(s_port.host_header, "example.com:8443");

    let s_v6 = ParsedHttpUrl::parse("https://[2001:db8::1]:443/track.flac").unwrap();
    assert_eq!(s_v6.scheme, HttpScheme::Https);
    assert_eq!(s_v6.host, "2001:db8::1");
    assert_eq!(s_v6.port, 443);
    assert_eq!(s_v6.host_header, "[2001:db8::1]");

    assert!(ParsedHttpUrl::parse("file:///C:/Windows/win.ini").is_err());
    assert!(ParsedHttpUrl::parse("ftp://example.com/a.flac").is_err());
    assert!(ParsedHttpUrl::parse("http://127.0.0.1:8080/a\r\nX-Inject: 1").is_err());
    assert!(ParsedHttpUrl::parse("https://user:pass@example.com/a.flac").is_err());
    assert!(
        s.resolve_redirect("http://example.com/downgrade.flac")
            .is_err()
    );
}

#[test]
fn streams_chunked_native_flac_bit_accurately() {
    let mut samples = Vec::new();
    for i in 0..2048i32 {
        samples.push((i * 100) % 8_000_000);
        samples.push(-((i * 75) % 8_000_000));
    }
    let flac_bytes = encode_test_flac_bytes(96_000, 24, &samples);
    let (url, srv) = spawn_single_http_server("audio/flac", flac_bytes, true);

    let cancel = Arc::new(AtomicBool::new(false));
    let mut src = open_loopback(&url, &HttpStreamHints::default(), None, cancel).unwrap();
    assert_eq!(src.container_format(), StreamContainerFormat::Flac);
    assert!(src.is_streaming());
    assert_eq!(src.spec().sample_rate_hz, 96_000);
    assert_eq!(src.spec().bits_per_sample, 24);

    let mut total_l = Vec::new();
    let mut total_r = Vec::new();
    while let Some(blk) = src.read_next_block(512).unwrap() {
        total_l.extend_from_slice(&blk.left);
        total_r.extend_from_slice(&blk.right);
    }
    assert_eq!(total_l.len(), 2048);
    let inv = 1.0 / ((1_u64 << 31) as f64);
    for i in 0..2048 {
        let exp_l = ((samples[i * 2] << 8) as f64) * inv;
        let exp_r = ((samples[i * 2 + 1] << 8) as f64) * inv;
        assert!((total_l[i] - exp_l).abs() < 1e-15);
        assert!((total_r[i] - exp_r).abs() < 1e-15);
    }
    srv.join().unwrap();
}

#[test]
fn streams_chained_ogg_flac_same_rate_and_rate_change_segments() {
    let mut s1 = Vec::new();
    for i in 0..1024i32 {
        s1.push(i * 16);
        s1.push(-i * 16);
    }
    let mut s2 = Vec::new();
    for i in 0..512i32 {
        s2.push(1000 + i * 8);
        s2.push(-1000 - i * 8);
    }
    let mut s3 = Vec::new();
    for i in 0..768i32 {
        s3.push(i * 32);
        s3.push(i * 16);
    }

    // Chain: 44.1k (seg 1) + 44.1k (seg 2, merged seamlessly) + 96k (seg 3, rate change!).
    let mut body = wrap_native_flac_in_ogg(&encode_test_flac_bytes(44_100, 16, &s1), 101);
    body.extend_from_slice(&wrap_native_flac_in_ogg(
        &encode_test_flac_bytes(44_100, 16, &s2),
        102,
    ));
    body.extend_from_slice(&wrap_native_flac_in_ogg(
        &encode_test_flac_in_ogg_96k_helper(&s3),
        103,
    ));

    let (url, srv) = spawn_single_http_server("application/ogg", body, true);
    let cancel = Arc::new(AtomicBool::new(false));
    let mut src = open_loopback(&url, &HttpStreamHints::default(), None, cancel).unwrap();
    assert_eq!(src.container_format(), StreamContainerFormat::OggFlac);
    assert_eq!(src.spec().sample_rate_hz, 44_100);

    let mut seg12_frames = 0usize;
    while let Some(blk) = src.read_next_block(400).unwrap() {
        seg12_frames += blk.len();
    }
    assert_eq!(seg12_frames, 1024 + 512);

    let mut next_seg = src
        .take_next_chained_segment()
        .expect("96 kHz chained segment must be staged");
    assert_eq!(next_seg.spec().sample_rate_hz, 96_000);
    let mut seg3_frames = 0usize;
    while let Some(blk) = next_seg.read_next_block(400).unwrap() {
        seg3_frames += blk.len();
    }
    assert_eq!(seg3_frames, 768);
    assert!(next_seg.take_next_chained_segment().is_none());
    srv.join().unwrap();
}

fn encode_test_flac_in_ogg_96k_helper(samples: &[i32]) -> Vec<u8> {
    encode_test_flac_bytes(96_000, 24, samples)
}

#[test]
fn streams_chunked_wav_with_streaming_sentinel_header_24bit() {
    let mut pcm = Vec::new();
    for i in 0..1500i32 {
        let l = (i * 256) - 100_000;
        let r = -(i * 128) + 50_000;
        let lb = l.to_le_bytes();
        let rb = r.to_le_bytes();
        pcm.extend_from_slice(&lb[0..3]);
        pcm.extend_from_slice(&rb[0..3]);
    }
    let wav = build_wav_bytes(48_000, 24, &pcm, true);
    let (url, srv) = spawn_single_http_server("audio/wav", wav, true);

    let cancel = Arc::new(AtomicBool::new(false));
    let mut src = open_loopback(&url, &HttpStreamHints::default(), None, cancel).unwrap();
    assert_eq!(src.container_format(), StreamContainerFormat::Wav);
    assert_eq!(src.spec().sample_rate_hz, 48_000);
    assert_eq!(src.spec().bits_per_sample, 24);
    assert_eq!(src.total_frames(), None); // 0xFFFFFFFF streaming sentinel!

    let mut total = 0usize;
    while let Some(blk) = src.read_next_block(500).unwrap() {
        total += blk.len();
    }
    assert_eq!(total, 1500);
    srv.join().unwrap();
}

#[test]
fn streams_raw_lpcm_l24_big_endian_from_content_type_params() {
    assert_eq!(
        parse_lpcm_params(
            Some("audio/L24;rate=88200;channels=2"),
            &HttpStreamHints::default()
        ),
        Some((24, 88_200, 2))
    );

    let mut raw = Vec::new();
    for i in 0..600i32 {
        let l: i32 = i * 500;
        let r: i32 = -i * 500;
        let lb = l.to_be_bytes();
        let rb = r.to_be_bytes();
        // Low 24 bits in big-endian are bytes [1..4] of i32.
        raw.extend_from_slice(&lb[1..4]);
        raw.extend_from_slice(&rb[1..4]);
    }
    let (url, srv) = spawn_single_http_server("audio/L24;rate=88200;channels=2", raw, false);

    let cancel = Arc::new(AtomicBool::new(false));
    let mut src = open_loopback(&url, &HttpStreamHints::default(), None, cancel).unwrap();
    assert_eq!(src.container_format(), StreamContainerFormat::Lpcm24Be);
    assert_eq!(src.spec().sample_rate_hz, 88_200);
    assert_eq!(src.spec().bits_per_sample, 24);

    let mut frames = 0usize;
    while let Some(blk) = src.read_next_block(256).unwrap() {
        frames += blk.len();
    }
    assert_eq!(frames, 600);
    srv.join().unwrap();
}

#[test]
fn cooperative_cancel_aborts_stalled_http_stream_promptly() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let url = format!("http://{addr}/slow");
    let srv_done = Arc::new(AtomicBool::new(false));
    let srv_done_bg = Arc::clone(&srv_done);

    let srv = thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let mut req = [0u8; 512];
        let _ = s.read(&mut req);
        // Send headers, then stall indefinitely without sending body bytes.
        let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: audio/flac\r\n\r\n");
        let _ = s.flush();
        while !srv_done_bg.load(Ordering::Acquire) {
            thread::sleep(std::time::Duration::from_millis(20));
        }
    });

    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_bg = Arc::clone(&cancel);
    thread::spawn(move || {
        thread::sleep(std::time::Duration::from_millis(120));
        cancel_bg.store(true, Ordering::Release);
    });

    let started = std::time::Instant::now();
    let res = open_loopback(&url, &HttpStreamHints::default(), None, cancel);
    assert!(res.is_err());
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "cancelled HTTP open must abort promptly"
    );
    srv_done.store(true, Ordering::Release);
    srv.join().unwrap();
}

#[test]
fn never_misinterprets_non_lpcm_stream_as_raw_pcm_when_didl_has_bits_per_sample() {
    // Review #5 Finding #1 [HIGH]: an HTML error page or unrecognized codec with
    // `protocolInfo="http-get:*:audio/flac:*"` and `bits_per_sample=24` MUST be rejected,
    // never played as full-scale raw LPCM noise!
    let hints = HttpStreamHints {
        protocol_info: Some("http-get:*:audio/flac:*".to_string()),
        sample_rate_hz: Some(96_000),
        channels: Some(2),
        bits_per_sample: Some(24),
    };
    assert_eq!(parse_lpcm_params(Some("text/html"), &hints), None);
    assert_eq!(parse_lpcm_params(Some("audio/flac"), &hints), None);

    let (url, srv) = spawn_single_http_server(
        "text/html",
        b"<html><body>404 Not Found</body></html>".to_vec(),
        false,
    );
    let cancel = Arc::new(AtomicBool::new(false));
    let err = match open_loopback(&url, &hints, None, cancel) {
        Ok(_) => panic!("HTML body with FLAC DIDL hints must be rejected, not played as LPCM"),
        Err(e) => e,
    };
    assert!(
        err.contains("unsupported HTTP audio stream format"),
        "unexpected error: {err}"
    );
    srv.join().unwrap();
}

#[test]
fn skips_leading_id3v2_tag_before_native_flac_stream() {
    let mut samples = Vec::new();
    for i in 0..512i32 {
        samples.push(i * 100);
        samples.push(-i * 100);
    }
    let flac = encode_test_flac_bytes(44_100, 16, &samples);
    // Prepend a 26-byte ID3v2.3 tag (10-byte header + 16-byte payload).
    let mut body = Vec::new();
    body.extend_from_slice(b"ID3");
    body.extend_from_slice(&[3, 0, 0]); // v2.3, flags=0
    body.extend_from_slice(&[0, 0, 0, 16]); // synchsafe size = 16
    body.extend_from_slice(&[0u8; 16]);
    body.extend_from_slice(&flac);

    let (url, srv) = spawn_single_http_server("audio/flac", body, false);
    let cancel = Arc::new(AtomicBool::new(false));
    let mut src = open_loopback(&url, &HttpStreamHints::default(), None, cancel).unwrap();
    assert_eq!(src.container_format(), StreamContainerFormat::Flac);
    let mut total = 0usize;
    while let Some(b) = src.read_next_block(256).unwrap() {
        total += b.len();
    }
    assert_eq!(total, 512);
    srv.join().unwrap();
}

#[test]
fn detects_content_length_truncation_and_resumes_when_accept_ranges_supported() {
    // Review #5 Finding #9 [MEDIUM]:
    // Case A: Server declares Content-Length > bytes sent and no Accept-Ranges -> MUST return Err!
    let mut pcm = Vec::new();
    for i in 0..1024i16 {
        pcm.extend_from_slice(&i.to_le_bytes());
        pcm.extend_from_slice(&(-i).to_le_bytes());
    }
    let full_wav = build_wav_bytes(44_100, 16, &pcm, false);
    let half = full_wav.len() / 2;

    let listener_a = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr_a = listener_a.local_addr().unwrap();
    let wav_a = full_wav.clone();
    let srv_a = thread::spawn(move || {
        let (mut s, _) = listener_a.accept().unwrap();
        let mut req = [0u8; 512];
        let _ = s.read(&mut req);
        let hdr = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            wav_a.len()
        );
        s.write_all(hdr.as_bytes()).unwrap();
        s.write_all(&wav_a[..half]).unwrap();
    });

    let mut src_a = open_loopback(
        &format!("http://{addr_a}/trunc.wav"),
        &HttpStreamHints::default(),
        None,
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    let mut saw_err = false;
    loop {
        match src_a.read_next_block(256) {
            Ok(Some(_)) => continue,
            Ok(None) => break,
            Err(e) => {
                assert!(
                    e.contains("truncated") || e.contains("UnexpectedEof") || e.contains("EOF"),
                    "err={e}"
                );
                saw_err = true;
                break;
            }
        }
    }
    assert!(
        saw_err,
        "truncated Content-Length stream must report an error instead of silent EOF"
    );
    srv_a.join().unwrap();

    // Case B: Server advertises Accept-Ranges: bytes -> single Range reconnect finishes all 1024 frames!
    let listener_b = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr_b = listener_b.local_addr().unwrap();
    let wav_b = full_wav;
    let srv_b = thread::spawn(move || {
        // First connection drops halfway.
        {
            let (mut s, _) = listener_b.accept().unwrap();
            let mut req = [0u8; 512];
            let _ = s.read(&mut req);
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                wav_b.len()
            );
            s.write_all(hdr.as_bytes()).unwrap();
            s.write_all(&wav_b[..half]).unwrap();
        }
        // Second connection receives `Range: bytes=<half>-` and serves the rest with 206.
        {
            let (mut s, _) = listener_b.accept().unwrap();
            let mut req = [0u8; 512];
            let n = s.read(&mut req).unwrap();
            let req_str = String::from_utf8_lossy(&req[..n]);
            assert!(
                req_str.contains(&format!("Range: bytes={half}-")),
                "expected Range resume header, got: {req_str}"
            );
            let rest = &wav_b[half..];
            let hdr = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Type: audio/wav\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                rest.len()
            );
            s.write_all(hdr.as_bytes()).unwrap();
            s.write_all(rest).unwrap();
        }
    });

    let mut src_b = open_loopback(
        &format!("http://{addr_b}/resume.wav"),
        &HttpStreamHints::default(),
        None,
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    let mut frames = 0usize;
    while let Some(b) = src_b.read_next_block(256).unwrap() {
        frames += b.len();
    }
    assert_eq!(frames, 1024);
    srv_b.join().unwrap();
}

#[test]
fn open_at_offset_seeks_accurately_into_flac_stream() {
    let mut samples = Vec::new();
    for i in 0..4410i32 {
        samples.push(i);
        samples.push(-i);
    }
    let flac = encode_test_flac_bytes(44_100, 16, &samples);
    let (url, srv) = spawn_single_http_server("audio/flac", flac, false);

    // Seek to 0.05 s = 2205 frames into 4410-frame (0.10 s) track -> exactly 2205 frames remain.
    let mut src = open_loopback(
        &url,
        &HttpStreamHints::default(),
        Some(0.05),
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    let mut remaining = 0usize;
    while let Some(b) = src.read_next_block(512).unwrap() {
        remaining += b.len();
    }
    assert_eq!(remaining, 2205);
    srv.join().unwrap();
}

#[test]
fn review6_http_stream_resumes_after_connection_reset_and_validates_content_range() {
    // Review #6 Finding #15:
    // Part A: Mid-stream TCP RST (SO_LINGER=0 / ConnectionReset) on a Content-Length +
    //         Accept-Ranges stream MUST resume via Range: bytes=<offset>- with valid Content-Range!
    let mut pcm_bytes = Vec::with_capacity(1024 * 4);
    for i in 0..1024i16 {
        let v = (i.wrapping_mul(17)) % 30_000;
        pcm_bytes.extend_from_slice(&v.to_le_bytes());
        pcm_bytes.extend_from_slice(&(-v).to_le_bytes());
    }
    let wav = build_wav_bytes(44_100, 16, &pcm_bytes, false);
    let split = 44 + 512 * 4;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let wav_a = wav.clone();
    let srv_a = thread::spawn(move || {
        // First connection sends half then forces TCP RST via Windows/BSD SO_LINGER(on=1, linger=0).
        {
            let (mut s, _) = listener.accept().unwrap();
            let mut req = [0u8; 512];
            let _ = s.read(&mut req);
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                wav_a.len()
            );
            s.write_all(hdr.as_bytes()).unwrap();
            s.write_all(&wav_a[..split]).unwrap();
            s.flush().unwrap();
            // Give the client a moment to drain the first half before forcing TCP RST so we test
            // mid-PCM ConnectionReset rather than wiping the loopback receive buffer during header read.
            thread::sleep(std::time::Duration::from_millis(40));
            #[cfg(windows)]
            {
                use std::os::windows::io::AsRawSocket;
                #[repr(C)]
                struct Linger {
                    l_onoff: u16,
                    l_linger: u16,
                }
                const SOL_SOCKET: i32 = 0xffff;
                const SO_LINGER: i32 = 0x0080;
                unsafe extern "system" {
                    fn setsockopt(
                        s: usize,
                        level: i32,
                        optname: i32,
                        optval: *const u8,
                        optlen: i32,
                    ) -> i32;
                }
                let ling = Linger {
                    l_onoff: 1,
                    l_linger: 0,
                };
                unsafe {
                    setsockopt(
                        s.as_raw_socket() as usize,
                        SOL_SOCKET,
                        SO_LINGER,
                        (&ling as *const Linger).cast::<u8>(),
                        std::mem::size_of::<Linger>() as i32,
                    );
                }
            }
            drop(s);
        }
        // Second connection receives Range: bytes=<split>- and responds with matching Content-Range.
        {
            let (mut s, _) = listener.accept().unwrap();
            let mut req = [0u8; 512];
            let n = s.read(&mut req).unwrap();
            let req_str = String::from_utf8_lossy(&req[..n]);
            let range_start: usize = req_str
                .lines()
                .find_map(|l| {
                    let rest = l.strip_prefix("Range: bytes=")?;
                    let (start_s, _) = rest.split_once('-')?;
                    start_s.trim().parse::<usize>().ok()
                })
                .unwrap_or_else(|| {
                    panic!("expected Range resume header after TCP RST, got: {req_str}")
                });
            assert!(
                range_start > 0 && range_start <= split,
                "expected Range resume start in (0..={split}], got {range_start}"
            );
            let rest = &wav_a[range_start..];
            let hdr = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Type: audio/wav\r\nContent-Range: bytes {range_start}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                wav_a.len() - 1,
                wav_a.len(),
                rest.len()
            );
            s.write_all(hdr.as_bytes()).unwrap();
            s.write_all(rest).unwrap();
        }
    });

    let mut src = open_loopback(
        &format!("http://{addr}/rst.wav"),
        &HttpStreamHints::default(),
        None,
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    let mut total_frames = 0usize;
    while let Some(b) = src.read_next_block(256).unwrap() {
        total_frames += b.len();
    }
    assert_eq!(
        total_frames, 1024,
        "must recover all 1024 frames across TCP RST"
    );
    srv_a.join().unwrap();

    // Part B: 206 response with mismatched Content-Range start byte MUST be rejected cleanly!
    let listener_b = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr_b = listener_b.local_addr().unwrap();
    let wav_b = wav;
    let srv_b = thread::spawn(move || {
        {
            let (mut s, _) = listener_b.accept().unwrap();
            let mut req = [0u8; 512];
            let _ = s.read(&mut req);
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                wav_b.len()
            );
            s.write_all(hdr.as_bytes()).unwrap();
            s.write_all(&wav_b[..split]).unwrap();
        }
        {
            let (mut s, _) = listener_b.accept().unwrap();
            let mut req = [0u8; 512];
            let _ = s.read(&mut req);
            let rest = &wav_b[split..];
            // Bogus Content-Range start = 0 instead of `split`!
            let hdr = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Type: audio/wav\r\nContent-Range: bytes 0-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                rest.len() - 1,
                wav_b.len(),
                rest.len()
            );
            s.write_all(hdr.as_bytes()).unwrap();
            s.write_all(rest).unwrap();
        }
    });

    let mut src_b = open_loopback(
        &format!("http://{addr_b}/bad_range.wav"),
        &HttpStreamHints::default(),
        None,
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    let mut err_seen = false;
    loop {
        match src_b.read_next_block(256) {
            Ok(Some(_)) => {}
            Ok(None) => break,
            Err(_) => {
                err_seen = true;
                break;
            }
        }
    }
    assert!(
        err_seen,
        "mismatched Content-Range start byte on 206 resume must fail instead of splicing bad bytes"
    );
    srv_b.join().unwrap();
}

#[test]
fn blocks_loopback_link_local_and_redirect_ssrf_by_default() {
    use std::net::IpAddr;

    // 1. Default policy rejects loopback, unspecified, link-local, multicast, broadcast,
    //    and IPv4-mapped / IPv4-compatible equivalents, while allowing LAN and public IPs.
    for blocked in [
        "127.0.0.1",
        "127.255.255.254",
        "0.0.0.0",
        "0.1.2.3",
        "169.254.169.254",
        "169.254.0.1",
        "224.0.0.1",
        "255.255.255.255",
        "::1",
        "::",
        "fe80::1",
        "ff02::1",
        "::ffff:127.0.0.1",
        "::ffff:169.254.169.254",
        "::ffff:0.0.0.0",
        "::127.0.0.1",
        "::169.254.169.254",
    ] {
        let ip: IpAddr = blocked.parse().unwrap();
        assert!(
            is_blocked_stream_ip(ip, StreamTargetPolicy::BlockLoopbackAndLinkLocal),
            "{blocked} must be blocked under default policy"
        );
    }
    for allowed in [
        "192.168.1.10",
        "10.0.0.5",
        "172.16.0.5",
        "fd00::1",
        "93.184.216.34",
    ] {
        let ip: IpAddr = allowed.parse().unwrap();
        assert!(
            !is_blocked_stream_ip(ip, StreamTargetPolicy::BlockLoopbackAndLinkLocal),
            "{allowed} must be allowed under default policy"
        );
    }
    assert!(!is_blocked_stream_ip(
        "127.0.0.1".parse().unwrap(),
        StreamTargetPolicy::AllowLoopback
    ));
    assert!(is_blocked_stream_ip(
        "169.254.169.254".parse().unwrap(),
        StreamTargetPolicy::AllowLoopback
    ));

    // 2. Lexical host check rejects localhost variants, trailing dots, blocked IP literals,
    //    and non-canonical inet_aton IPv4 forms.
    for host in [
        "127.0.0.1",
        "127.1",
        "2130706433",
        "0x7f000001",
        "0177.0.0.1",
        "localhost",
        "LOCALHOST.",
        "api.localhost",
        "[::1]",
        "[::ffff:127.0.0.1]",
        "0.0.0.0",
        "0",
        "169.254.169.254",
        "0xa9fea9fe",
        "[fe80::1]",
    ] {
        assert!(
            validate_stream_host_lexical(host).is_err(),
            "host '{host}' must be rejected lexically"
        );
    }
    assert!(validate_stream_host_lexical("192.168.1.10").is_ok());
    assert!(validate_stream_host_lexical("media.local").is_ok());

    // 3. Default HttpBodyReader::connect refuses loopback and non-canonical IPv4 aliases
    //    before opening a TCP connection.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();

    for bad_url in [
        format!("http://{addr}/secret"),
        format!("http://localhost:{}/secret", addr.port()),
        format!("http://2130706433:{}/secret", addr.port()),
        "http://169.254.169.254/latest/meta-data/".to_string(),
        format!("https://{addr}/secret"),
        format!("https://localhost:{}/secret", addr.port()),
        format!("https://2130706433:{}/secret", addr.port()),
        "https://169.254.169.254/latest/meta-data/".to_string(),
    ] {
        let err = HttpBodyReader::connect(&bad_url, Arc::new(AtomicBool::new(false)))
            .err()
            .unwrap_or_else(|| panic!("expected SSRF block for {bad_url}"));
        assert!(
            err.contains("disallowed") || err.contains("blocked"),
            "unexpected error for {bad_url}: {err}"
        );
    }
    assert!(
        listener.accept().is_err(),
        "blocked SSRF request must NEVER initiate a TCP connection to loopback listener"
    );

    // 4. Redirect to link-local metadata IP is blocked even under AllowLoopback.
    listener.set_nonblocking(false).unwrap();
    let redir_srv = thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let mut req = [0u8; 512];
        let _ = s.read(&mut req);
        let _ = s.write_all(
            b"HTTP/1.1 302 Found\r\nLocation: http://169.254.169.254/latest/meta-data/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
    });
    let redir_err = HttpBodyReader::connect_with_policy(
        &format!("http://{addr}/redirect"),
        None,
        StreamTargetPolicy::AllowLoopback,
        Arc::new(AtomicBool::new(false)),
    )
    .err()
    .expect("redirect to link-local must be blocked");
    assert!(
        redir_err.contains("disallowed") || redir_err.contains("blocked"),
        "unexpected redirect error: {redir_err}"
    );
    redir_srv.join().unwrap();
}

#[test]
fn sr6_chunked_206_resume_decodes_chunks_cleanly_and_rejects_malformed_chunk_framing() {
    let payload: Vec<u8> = (0..4096u32).map(|i| ((i * 31 + 7) & 0xFF) as u8).collect();
    let total_len = payload.len();
    let split = 1024usize;
    let first_half = payload[..split].to_vec();
    let second_half = payload[split..].to_vec();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = thread::spawn(move || {
        // Request 1: Content-Length full stream, drops connection after `split` bytes.
        let (mut s1, _) = listener.accept().unwrap();
        let mut req1 = [0u8; 1024];
        let _ = s1.read(&mut req1);
        let hdr1 = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            total_len
        );
        s1.write_all(hdr1.as_bytes()).unwrap();
        s1.write_all(&first_half).unwrap();
        drop(s1);

        // Request 2: 206 Partial Content using Transfer-Encoding: chunked (SR6).
        let (mut s2, _) = listener.accept().unwrap();
        let mut req2 = [0u8; 1024];
        let n = s2.read(&mut req2).unwrap();
        let req2_str = String::from_utf8_lossy(&req2[..n]);
        assert!(
            req2_str.contains(&format!("Range: bytes={split}-")),
            "expected Range resume header, got: {req2_str}"
        );
        let hdr2 = format!(
            "HTTP/1.1 206 Partial Content\r\nContent-Type: application/octet-stream\r\nContent-Range: bytes {}-{}/{}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
            split,
            total_len - 1,
            total_len
        );
        s2.write_all(hdr2.as_bytes()).unwrap();
        for chunk in second_half.chunks(500) {
            let line = format!("{:x}\r\n", chunk.len());
            s2.write_all(line.as_bytes()).unwrap();
            s2.write_all(chunk).unwrap();
            s2.write_all(b"\r\n").unwrap();
        }
        s2.write_all(b"0\r\n\r\n").unwrap();
        drop(s2);
    });

    let mut reader = HttpBodyReader::connect_with_policy(
        &format!("http://{addr}/track.bin"),
        None,
        StreamTargetPolicy::AllowLoopback,
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    let mut got = Vec::new();
    reader.read_to_end(&mut got).unwrap();
    srv.join().unwrap();
    assert_eq!(
        got, payload,
        "SR6: chunked 206 resume must decode chunk headers cleanly without splicing them into body"
    );

    // Also verify leading `+` chunk size and garbage trailing CRLF bytes are rejected.
    for bad_chunk_body in [
        b"+4\r\nabcd\r\n0\r\n\r\n".as_slice(),
        b"4\r\nabcdEXTRA\r\n0\r\n\r\n".as_slice(),
    ] {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let a = l.local_addr().unwrap();
        let body_bytes = bad_chunk_body.to_vec();
        let t = thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let mut req = [0u8; 512];
            let _ = s.read(&mut req);
            let _ = s.write_all(
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
            );
            let _ = s.write_all(&body_bytes);
        });
        let mut r = HttpBodyReader::connect_with_policy(
            &format!("http://{a}/badchunk"),
            None,
            StreamTargetPolicy::AllowLoopback,
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
        let mut out = Vec::new();
        assert!(
            r.read_to_end(&mut out).is_err(),
            "malformed chunked response must error"
        );
        t.join().unwrap();
    }
}

#[test]
fn sr15_self_lan_ip_policy_blocks_host_ip_in_canonical_and_encoded_forms() {
    use audiophile_player_source::http_stream::validate_stream_host_lexical_with_policy;
    use std::net::IpAddr;

    let self_ip: IpAddr = "192.168.1.50".parse().unwrap();
    let policy = StreamTargetPolicy::BlockLoopbackLinkLocalAndSelf(self_ip);

    // Self LAN IP blocked in canonical, IPv4-mapped IPv6, and hex/decimal forms.
    for blocked in [
        "192.168.1.50",
        "[::ffff:192.168.1.50]",
        "0xc0a80132",
        "3232235826",
        "127.0.0.1",
        "localhost",
    ] {
        assert!(
            validate_stream_host_lexical_with_policy(blocked, policy).is_err(),
            "expected '{blocked}' to be blocked under self-LAN policy"
        );
    }
    assert!(is_blocked_stream_ip(self_ip, policy));
    assert!(is_blocked_stream_ip(
        "::ffff:192.168.1.50".parse().unwrap(),
        policy
    ));

    // Another LAN peer (e.g. a NAS or BubbleUPnP server) remains allowed.
    let other_lan: IpAddr = "192.168.1.77".parse().unwrap();
    assert!(!is_blocked_stream_ip(other_lan, policy));
    assert!(validate_stream_host_lexical_with_policy("192.168.1.77", policy).is_ok());

    // Self-IP error message explains the reason clearly.
    let err = validate_stream_host_lexical_with_policy("192.168.1.50", policy).unwrap_err();
    assert!(
        err.contains("this PC's own address"),
        "unexpected error: {err}"
    );
}

#[test]
fn f3_self_ip_policy_blocks_other_local_host_adapters() {
    use audiophile_player_source::http_stream::validate_stream_host_lexical_with_policy;
    use std::net::{IpAddr, UdpSocket};

    // Detect any real non-loopback local adapter IP via outbound route selection (no packets sent).
    let Some(real_local_ip) = UdpSocket::bind("0.0.0.0:0")
        .ok()
        .and_then(|s| s.connect("8.8.8.8:80").ok().map(|()| s))
        .and_then(|s| s.local_addr().ok())
        .map(|a| a.ip())
        .filter(|ip| !ip.is_loopback() && !ip.is_unspecified())
    else {
        return;
    };
    let synthetic_self: IpAddr = "192.0.2.1".parse().unwrap();
    let policy = StreamTargetPolicy::BlockLoopbackLinkLocalAndSelf(synthetic_self);
    assert!(
        is_blocked_stream_ip(real_local_ip, policy),
        "expected secondary local host adapter {real_local_ip} to be blocked under self-IP policy"
    );
    let err =
        validate_stream_host_lexical_with_policy(&real_local_ip.to_string(), policy).unwrap_err();
    assert!(
        err.contains("this PC's own address"),
        "unexpected error: {err}"
    );
}

#[test]
fn f8_format_friendly_stream_error_translates_common_failures() {
    use audiophile_player_source::http_stream::format_friendly_stream_error;

    let cert = format_friendly_stream_error(
        "TLS handshake failed for 'nas': The certificate chain was issued by an authority that is not trusted (os error -2146893019)",
    );
    assert!(cert.contains("untrusted or invalid HTTPS certificate"));
    assert!(cert.contains("-2146893019"));

    let timeout = format_friendly_stream_error("HTTP stream timed out waiting for audio data");
    assert!(timeout.contains("stopped responding"));
    assert!(timeout.contains("timed out"));

    let ssrf = format_friendly_stream_error(
        "blocked HTTP stream destination 'evil:80' resolved to disallowed address '127.0.0.1'",
    );
    assert!(ssrf.contains("blocked for safety"));
    assert!(ssrf.contains("127.0.0.1"));

    let self_msg = "refused UPnP stream from this PC's own address '192.168.1.50' for security (play local files directly, or stream from a remote UPnP server)";
    assert_eq!(format_friendly_stream_error(self_msg), self_msg);

    let refused =
        format_friendly_stream_error("failed connecting to 'nas:8000': connection refused");
    assert!(refused.contains("check that it is still running"));
}
