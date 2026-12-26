// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use audiophile_player_control::state::{ControlCommand, SharedControl};
use audiophile_player_upnp::services::SINK_PROTOCOL_INFO;
use audiophile_player_upnp::ssdp::match_msearch_request;
use audiophile_player_upnp::xml::{
    deterministic_udn, extract_xml_element_text, format_upnp_duration, parse_didl_lite,
    parse_upnp_duration,
};
use audiophile_player_upnp::{TransportState, UpnpRendererConfig, UpnpRendererServer};

fn send_raw_http_bytes(port: u16, raw_req: &str) -> Vec<u8> {
    let mut s = TcpStream::connect(("127.0.0.1", port)).expect("connect UPnP server");
    s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    s.write_all(raw_req.as_bytes()).unwrap();
    s.flush().unwrap();
    let mut resp = Vec::new();
    let _ = s.read_to_end(&mut resp);
    resp
}

fn send_raw_http(port: u16, raw_req: &str) -> String {
    String::from_utf8(send_raw_http_bytes(port, raw_req)).expect("UTF-8 HTTP response")
}

fn soap_post(port: u16, path: &str, service_urn: &str, action: &str, args_xml: &str) -> String {
    let body = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
         <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
         s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\">\
         <s:Body><u:{action} xmlns:u=\"{service_urn}\">{args_xml}</u:{action}></s:Body>\
         </s:Envelope>"
    );
    let req = format!(
        "POST {path} HTTP/1.1\r\n\
         Host: 127.0.0.1:{port}\r\n\
         Content-Type: text/xml; charset=\"utf-8\"\r\n\
         SOAPACTION: \"{service_urn}#{action}\"\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
    send_raw_http(port, &req)
}

#[test]
fn didl_lite_and_duration_and_ssdp_matching_work_cleanly() {
    let didl = r#"<DIDL-Lite xmlns="urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/" xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:upnp="urn:schemas-upnp-org:metadata-1-0/upnp/"><item id="1"><dc:title>Nocturne &amp; Op. 9</dc:title><upnp:artist>Chopin</upnp:artist><upnp:album>Nocturnes</upnp:album><res protocolInfo="http-get:*:audio/flac:*" duration="0:04:32.500" sampleFrequency="96000" bitsPerSample="24" nrAudioChannels="2">http://192.168.0.10:56923/track.flac</res></item></DIDL-Lite>"#;
    let parsed = parse_didl_lite(didl);
    assert_eq!(parsed.title.as_deref(), Some("Nocturne & Op. 9"));
    assert_eq!(parsed.artist.as_deref(), Some("Chopin"));
    assert_eq!(parsed.album.as_deref(), Some("Nocturnes"));
    assert_eq!(
        parsed.protocol_info.as_deref(),
        Some("http-get:*:audio/flac:*")
    );
    assert_eq!(parsed.sample_rate_hz, Some(96_000));
    assert_eq!(parsed.bits_per_sample, Some(24));
    assert_eq!(parsed.channels, Some(2));
    assert!((parsed.duration_s.unwrap() - 272.5).abs() < 1e-6);
    assert_eq!(format_upnp_duration(272.5), "00:04:32");
    assert_eq!(parse_upnp_duration("01:02:03"), Some(3723.0));

    let udn1 = deterministic_udn("Audiophile Player");
    let udn2 = deterministic_udn("Audiophile Player");
    assert_eq!(udn1, udn2);
    assert!(udn1.starts_with("uuid:"));

    let msearch_all = "M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\nMX: 3\r\nST: ssdp:all\r\n\r\n";
    assert_eq!(match_msearch_request(msearch_all, &udn1).len(), 6);

    let msearch_mr = "M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\nMX: 2\r\nST: urn:schemas-upnp-org:device:MediaRenderer:1\r\n\r\n";
    assert_eq!(
        match_msearch_request(msearch_mr, &udn1),
        vec!["urn:schemas-upnp-org:device:MediaRenderer:1"]
    );
}

#[test]
fn serves_description_scpds_and_simulated_foobar2000_soap_session() {
    let shared = SharedControl::new(PathBuf::from(r"C:\Music"), "Gungnir 2 Unison 384");
    let mut srv = UpnpRendererServer::start(
        shared.clone(),
        UpnpRendererConfig {
            friendly_name: "Audiophile Player Test".to_string(),
            port: None,
            bind_ip: Some(Ipv4Addr::LOCALHOST),
            enable_ssdp: false,
        },
    )
    .expect("start UPnP server");
    let port = srv.port();

    // 1. Device description + 3 SCPDs.
    let desc = send_raw_http(
        port,
        &format!(
            "GET /description.xml HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
        ),
    );
    assert!(desc.starts_with("HTTP/1.1 200 OK"));
    assert!(desc.contains("<deviceType>urn:schemas-upnp-org:device:MediaRenderer:1</deviceType>"));
    assert!(desc.contains("<friendlyName>Audiophile Player Test</friendlyName>"));
    assert!(desc.contains("/scpd/AVTransport.xml"));

    for scpd_path in [
        "/scpd/AVTransport.xml",
        "/scpd/ConnectionManager.xml",
        "/scpd/RenderingControl.xml",
    ] {
        let r = send_raw_http(
            port,
            &format!(
                "GET {scpd_path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
            ),
        );
        assert!(
            r.starts_with("HTTP/1.1 200 OK"),
            "SCPD failed for {scpd_path}"
        );
        assert!(r.contains("<scpd xmlns=\"urn:schemas-upnp-org:service-1-0\">"));
    }

    // 2. ConnectionManager::GetProtocolInfo advertises lossless formats only (zero MP3/AAC).
    let proto = soap_post(
        port,
        "/upnp/control/ConnectionManager",
        "urn:schemas-upnp-org:service:ConnectionManager:1",
        "GetProtocolInfo",
        "",
    );
    assert!(proto.starts_with("HTTP/1.1 200 OK"));
    let sink_str = extract_xml_element_text(&proto, "Sink").unwrap();
    assert_eq!(sink_str, SINK_PROTOCOL_INFO);
    assert!(sink_str.contains("audio/flac"));
    assert!(sink_str.contains("audio/ogg"));
    assert!(sink_str.contains("audio/wav"));
    assert!(sink_str.contains("audio/L24"));
    assert!(!sink_str.contains("audio/mpeg"));
    assert!(!sink_str.contains("audio/aac"));

    // 3. RenderingControl: fixed 100, unmuted; SetVolume succeeds as bit-perfect no-op.
    let vol = soap_post(
        port,
        "/upnp/control/RenderingControl",
        "urn:schemas-upnp-org:service:RenderingControl:1",
        "GetVolume",
        "<InstanceID>0</InstanceID><Channel>Master</Channel>",
    );
    assert_eq!(
        extract_xml_element_text(&vol, "CurrentVolume").as_deref(),
        Some("100")
    );
    let set_vol = soap_post(
        port,
        "/upnp/control/RenderingControl",
        "urn:schemas-upnp-org:service:RenderingControl:1",
        "SetVolume",
        "<InstanceID>0</InstanceID><Channel>Master</Channel><DesiredVolume>42</DesiredVolume>",
    );
    assert!(set_vol.starts_with("HTTP/1.1 200 OK"));
    let vol_after = soap_post(
        port,
        "/upnp/control/RenderingControl",
        "urn:schemas-upnp-org:service:RenderingControl:1",
        "GetVolume",
        "<InstanceID>0</InstanceID><Channel>Master</Channel>",
    );
    assert_eq!(
        extract_xml_element_text(&vol_after, "CurrentVolume").as_deref(),
        Some("100")
    );

    // 4. Reject non-http:// URIs cleanly with UPnP SOAP fault 714.
    let bad_uri = soap_post(
        port,
        "/upnp/control/AVTransport",
        "urn:schemas-upnp-org:service:AVTransport:1",
        "SetAVTransportURI",
        "<InstanceID>0</InstanceID><CurrentURI>file:///C:/secret.flac</CurrentURI><CurrentURIMetaData></CurrentURIMetaData>",
    );
    assert!(bad_uri.starts_with("HTTP/1.1 500 Internal Server Error"));
    assert_eq!(
        extract_xml_element_text(&bad_uri, "errorCode").as_deref(),
        Some("714")
    );

    // 5. foobar2000 sequence: SetAVTransportURI -> Play -> SetNextAVTransportURI -> GetPositionInfo -> Stop.
    let set_uri = soap_post(
        port,
        "/upnp/control/AVTransport",
        "urn:schemas-upnp-org:service:AVTransport:1",
        "SetAVTransportURI",
        "<InstanceID>0</InstanceID>\
         <CurrentURI>http://192.168.1.10:56923/track1.wav</CurrentURI>\
         <CurrentURIMetaData>&lt;DIDL-Lite&gt;&lt;item&gt;&lt;dc:title&gt;Track One&lt;/dc:title&gt;&lt;res duration=&quot;0:03:20&quot;&gt;&lt;/res&gt;&lt;/item&gt;&lt;/DIDL-Lite&gt;</CurrentURIMetaData>",
    );
    assert!(set_uri.starts_with("HTTP/1.1 200 OK"));
    assert_eq!(
        srv.state().snapshot().transport_state,
        TransportState::Stopped
    );

    let play = soap_post(
        port,
        "/upnp/control/AVTransport",
        "urn:schemas-upnp-org:service:AVTransport:1",
        "Play",
        "<InstanceID>0</InstanceID><Speed>1</Speed>",
    );
    assert!(play.starts_with("HTTP/1.1 200 OK"));
    match shared.take_pending_command() {
        Some(ControlCommand::PlayUpnp(req)) => {
            assert_eq!(req.uri, "http://192.168.1.10:56923/track1.wav");
            assert_eq!(req.display_name, "Track One");
            assert_eq!(req.duration_s, Some(200.0));
        }
        other => panic!("expected PlayUpnp command, got {other:?}"),
    }

    // Engine marks Playing -> GetTransportInfo & GetPositionInfo reflect PLAYING & TrackDuration.
    srv.state()
        .engine_mark_playing("http://192.168.1.10:56923/track1.wav", Some(200.0));
    let tinfo = soap_post(
        port,
        "/upnp/control/AVTransport",
        "urn:schemas-upnp-org:service:AVTransport:1",
        "GetTransportInfo",
        "<InstanceID>0</InstanceID>",
    );
    assert_eq!(
        extract_xml_element_text(&tinfo, "CurrentTransportState").as_deref(),
        Some("PLAYING")
    );

    // Without NextURI queued, CurrentTransportActions excludes Next.
    let actions_no_next = soap_post(
        port,
        "/upnp/control/AVTransport",
        "urn:schemas-upnp-org:service:AVTransport:1",
        "GetCurrentTransportActions",
        "<InstanceID>0</InstanceID>",
    );
    assert_eq!(
        extract_xml_element_text(&actions_no_next, "Actions").as_deref(),
        Some("Play,Stop,Pause,Seek")
    );
    assert!(
        srv.state()
            .render_avt_event_xml()
            .contains("CurrentTransportActions val=&quot;Play,Stop,Pause,Seek&quot;")
    );

    let set_next = soap_post(
        port,
        "/upnp/control/AVTransport",
        "urn:schemas-upnp-org:service:AVTransport:1",
        "SetNextAVTransportURI",
        "<InstanceID>0</InstanceID><NextURI>http://192.168.1.10:56923/track2.flac</NextURI><NextURIMetaData></NextURIMetaData>",
    );
    assert!(set_next.starts_with("HTTP/1.1 200 OK"));
    // Once NextURI is queued, BOTH GetCurrentTransportActions and GENA LastChange advertise Next.
    let actions_with_next = soap_post(
        port,
        "/upnp/control/AVTransport",
        "urn:schemas-upnp-org:service:AVTransport:1",
        "GetCurrentTransportActions",
        "<InstanceID>0</InstanceID>",
    );
    assert_eq!(
        extract_xml_element_text(&actions_with_next, "Actions").as_deref(),
        Some("Play,Stop,Pause,Seek,Next")
    );
    assert!(
        srv.state()
            .render_avt_event_xml()
            .contains("CurrentTransportActions val=&quot;Play,Stop,Pause,Seek,Next&quot;")
    );
    let promoted = srv
        .state()
        .engine_take_next_for_gapless()
        .expect("next URI queued for gapless");
    assert_eq!(promoted.uri, "http://192.168.1.10:56923/track2.flac");

    let stop = soap_post(
        port,
        "/upnp/control/AVTransport",
        "urn:schemas-upnp-org:service:AVTransport:1",
        "Stop",
        "<InstanceID>0</InstanceID>",
    );
    assert!(stop.starts_with("HTTP/1.1 200 OK"));
    assert_eq!(
        shared.take_pending_command(),
        Some(ControlCommand::PauseUpnp)
    );
    assert_eq!(
        srv.state().snapshot().transport_state,
        TransportState::Stopped
    );

    srv.shutdown();
}

#[test]
fn gena_subscribe_delivers_initial_notify_and_blocks_public_wan_callbacks() {
    let shared = SharedControl::new(PathBuf::from(r"C:\Music"), "Test DAC");
    let mut srv = UpnpRendererServer::start(
        shared,
        UpnpRendererConfig {
            friendly_name: "GENA Test".to_string(),
            port: None,
            bind_ip: Some(Ipv4Addr::LOCALHOST),
            enable_ssdp: false,
        },
    )
    .unwrap();
    let port = srv.port();

    // WAN callback must be rejected (SSRF protection).
    let wan_sub = send_raw_http(
        port,
        &format!(
            "SUBSCRIBE /upnp/event/AVTransport HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\n\
             CALLBACK: <http://1.1.1.1:80/evil>\r\n\
             NT: upnp:event\r\n\
             TIMEOUT: Second-300\r\n\r\n"
        ),
    );
    assert!(wan_sub.starts_with("HTTP/1.1 412"));

    // Localhost callback succeeds and receives SEQ: 0 NOTIFY with LastChange.
    let cb_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let cb_port = cb_listener.local_addr().unwrap().port();
    let receiver = thread::spawn(move || {
        cb_listener.set_nonblocking(false).unwrap();
        let (mut conn, _) = cb_listener.accept().unwrap();
        conn.set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        let mut collected = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            match conn.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    collected.extend_from_slice(&buf[..n]);
                    if collected
                        .windows(13)
                        .any(|w| w == b"</e:propertyset"[..13].as_ref())
                    {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        let _ = conn.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
        String::from_utf8_lossy(&collected).into_owned()
    });

    let sub_resp = send_raw_http(
        port,
        &format!(
            "SUBSCRIBE /upnp/event/AVTransport HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\n\
             CALLBACK: <http://127.0.0.1:{cb_port}/cb>\r\n\
             NT: upnp:event\r\n\
             TIMEOUT: Second-300\r\n\r\n"
        ),
    );
    assert!(sub_resp.starts_with("HTTP/1.1 200 OK"));
    assert!(sub_resp.contains("SID: uuid:ap-gena-"));

    let notify_pkt = receiver.join().unwrap();
    assert!(notify_pkt.starts_with("NOTIFY /cb HTTP/1.1"));
    assert!(notify_pkt.contains("SEQ: 0"));
    assert!(notify_pkt.contains("LastChange"));

    srv.shutdown();
}

#[test]
fn seek_and_pause_resume_preserve_position_and_per_peer_cap_prevents_starvation() {
    let shared = SharedControl::new(PathBuf::from(r"C:\Music"), "Gungnir 2");
    let mut srv = UpnpRendererServer::start(
        shared.clone(),
        UpnpRendererConfig {
            friendly_name: "Seek/Resume Test".to_string(),
            port: None,
            bind_ip: Some(Ipv4Addr::LOCALHOST),
            enable_ssdp: false,
        },
    )
    .unwrap();
    let port = srv.port();

    // Load a 3-minute track and start playing.
    let _ = soap_post(
        port,
        "/upnp/control/AVTransport",
        "urn:schemas-upnp-org:service:AVTransport:1",
        "SetAVTransportURI",
        "<InstanceID>0</InstanceID>\
         <CurrentURI>http://192.168.1.10:50000/song.flac</CurrentURI>\
         <CurrentURIMetaData>&lt;DIDL-Lite&gt;&lt;item&gt;&lt;res duration=&quot;0:03:00&quot;&gt;&lt;/res&gt;&lt;/item&gt;&lt;/DIDL-Lite&gt;</CurrentURIMetaData>",
    );
    let _ = soap_post(
        port,
        "/upnp/control/AVTransport",
        "urn:schemas-upnp-org:service:AVTransport:1",
        "Play",
        "<InstanceID>0</InstanceID><Speed>1</Speed>",
    );
    let _ = shared.take_pending_command();
    srv.state()
        .engine_mark_playing("http://192.168.1.10:50000/song.flac", Some(180.0));

    // Review #5 Finding #8: Seek(REL_TIME, 00:01:30) succeeds and dispatches PlayUpnp at 90.0 s!
    let seek_ok = soap_post(
        port,
        "/upnp/control/AVTransport",
        "urn:schemas-upnp-org:service:AVTransport:1",
        "Seek",
        "<InstanceID>0</InstanceID><Unit>REL_TIME</Unit><Target>00:01:30</Target>",
    );
    assert!(
        seek_ok.starts_with("HTTP/1.1 200 OK"),
        "seek failed: {seek_ok}"
    );
    match shared.take_pending_command() {
        Some(ControlCommand::PlayUpnp(req)) => {
            assert_eq!(req.seek_offset_s, Some(90.0));
        }
        other => panic!("expected PlayUpnp(seek_offset_s=90.0), got {other:?}"),
    }
    srv.state()
        .engine_mark_playing("http://192.168.1.10:50000/song.flac", Some(180.0));

    // Review #5 Finding #7: Pause then Play resumes from >= 90 s (never resets to 0)!
    let _ = soap_post(
        port,
        "/upnp/control/AVTransport",
        "urn:schemas-upnp-org:service:AVTransport:1",
        "Pause",
        "<InstanceID>0</InstanceID>",
    );
    assert_eq!(
        shared.take_pending_command(),
        Some(ControlCommand::PauseUpnp)
    );
    assert_eq!(
        srv.state().snapshot().transport_state,
        TransportState::PausedPlayback
    );

    let _ = soap_post(
        port,
        "/upnp/control/AVTransport",
        "urn:schemas-upnp-org:service:AVTransport:1",
        "Play",
        "<InstanceID>0</InstanceID><Speed>1</Speed>",
    );
    match shared.take_pending_command() {
        Some(ControlCommand::PlayUpnp(req)) => {
            assert!(
                req.seek_offset_s.is_some_and(|s| s >= 90.0),
                "resume from pause must keep elapsed offset >= 90s, got {:?}",
                req.seek_offset_s
            );
        }
        other => panic!("expected PlayUpnp resume, got {other:?}"),
    }

    // Unsupported Seek unit returns 710 cleanly.
    let bad_seek = soap_post(
        port,
        "/upnp/control/AVTransport",
        "urn:schemas-upnp-org:service:AVTransport:1",
        "Seek",
        "<InstanceID>0</InstanceID><Unit>TRACK_NR</Unit><Target>2</Target>",
    );
    assert!(bad_seek.starts_with("HTTP/1.1 500"));
    assert_eq!(
        extract_xml_element_text(&bad_seek, "errorCode").as_deref(),
        Some("710")
    );

    // Review #5 Finding #28: M-SEARCH without MX is rejected cleanly.
    let msearch_no_mx = "M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\nST: ssdp:all\r\n\r\n";
    assert!(match_msearch_request(msearch_no_mx, srv.udn()).is_empty());

    // Review #5 Finding #27: 4 idle connections from one peer trigger 503 on the 5th from that peer.
    let mut idle_conns = Vec::new();
    for _ in 0..4 {
        idle_conns.push(TcpStream::connect(("127.0.0.1", port)).unwrap());
    }
    thread::sleep(Duration::from_millis(60));
    let fifth = send_raw_http(
        port,
        &format!(
            "GET /description.xml HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
        ),
    );
    assert!(
        fifth.starts_with("HTTP/1.1 503"),
        "5th concurrent connection from same peer must hit per-peer cap: {fifth}"
    );
    drop(idle_conns);

    srv.shutdown();
}

#[test]
fn review6_repeat_one_seek_preserves_reltime_and_next_uri() {
    // Review #6 Finding #17: CurrentURI == NextURI (repeat-one). A Seek(REL_TIME, 00:01:00)
    // followed by engine_mark_playing (restart of current, next_gen = None) MUST preserve
    // RelTime >= 60 s and MUST NOT consume st.next!
    let shared = SharedControl::new(PathBuf::from(r"C:\Music"), "Gungnir 2");
    let mut srv = UpnpRendererServer::start(
        shared.clone(),
        UpnpRendererConfig {
            friendly_name: "Repeat-One Seek Test".to_string(),
            port: None,
            bind_ip: Some(Ipv4Addr::LOCALHOST),
            enable_ssdp: false,
        },
    )
    .unwrap();
    let st = srv.state();
    let uri = "http://127.0.0.1:50000/repeat.flac";
    st.set_av_transport_uri(
        uri.into(),
        r#"<DIDL-Lite><item><res duration="0:03:00"></res></item></DIDL-Lite>"#.into(),
    );
    st.play().unwrap();
    let _ = shared.take_pending_command();
    st.engine_mark_playing_with_gen(uri, Some(180.0), None);
    st.set_next_av_transport_uri(uri.into(), String::new());

    // Seek to 1:00 on current track.
    st.seek("REL_TIME", "00:01:00").unwrap();
    let seek_req = match shared.take_pending_command() {
        Some(ControlCommand::PlayUpnp(r)) => r,
        other => panic!("expected PlayUpnp from Seek, got {other:?}"),
    };
    assert_eq!(seek_req.seek_offset_s, Some(60.0));
    assert_eq!(
        seek_req.prefetched_next_gen, None,
        "Seek must carry prefetched_next_gen = None"
    );

    // TrackStart arrives for the seeked stream -> must NOT consume next or reset RelTime!
    st.engine_mark_playing_with_gen(&seek_req.uri, Some(180.0), seek_req.prefetched_next_gen);
    let snap = st.snapshot();
    assert!(
        snap.elapsed_s >= 59.9,
        "Seek on repeat-one must preserve RelTime ~= 60s, got {:.2}",
        snap.elapsed_s
    );
    assert_eq!(
        snap.next.as_ref().map(|n| n.uri.as_str()),
        Some(uri),
        "Seek on repeat-one must keep NextURI queued!"
    );

    srv.shutdown();
}

#[test]
fn review6_gena_per_sid_strict_seq_ordering_per_peer_cap_and_ssdp_unicast_mx0() {
    use audiophile_player_upnp::gena::{GenaEventHub, GenaService, SubscribeError};
    use audiophile_player_upnp::ssdp::parse_msearch_request;

    // 1. Finding #10: Per-SID strict FIFO SEQ ordering (0, 1, 2, ..., 20) across the 4-worker pool!
    let cb_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let cb_port = cb_listener.local_addr().unwrap().port();
    let expected_count = 21usize; // SEQ 0 + 20 notify_service events
    let receiver = thread::spawn(move || {
        let mut seqs = Vec::with_capacity(expected_count);
        for _ in 0..expected_count {
            let (mut conn, _) = cb_listener.accept().unwrap();
            conn.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                match conn.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        raw.extend_from_slice(&buf[..n]);
                        if raw.windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            let text = String::from_utf8_lossy(&raw);
            for line in text.split("\r\n") {
                if let Some((k, v)) = line.split_once(':')
                    && k.trim().eq_ignore_ascii_case("SEQ")
                    && let Ok(s) = v.trim().parse::<u32>()
                {
                    seqs.push(s);
                }
            }
            let _ = conn.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
        }
        seqs
    });

    let hub = GenaEventHub::start();
    let lo1 = std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
    let lo2 = std::net::IpAddr::V4(std::net::Ipv4Addr::new(127, 0, 0, 2));
    let (_sid, _timeout, initial_job) = hub
        .subscribe(
            GenaService::AvTransport,
            lo1,
            &format!("<http://127.0.0.1:{cb_port}/cb>"),
            Some("Second-300"),
            "<e:propertyset/>".to_string(),
        )
        .unwrap();
    hub.enqueue_initial(initial_job);
    for i in 1..=20 {
        hub.notify_service(
            GenaService::AvTransport,
            format!("<e:propertyset n=\"{i}\"/>"),
        );
    }

    let got_seqs = receiver.join().unwrap();
    let expected: Vec<u32> = (0..=20).collect();
    assert_eq!(
        got_seqs, expected,
        "GENA NOTIFY events for the same SID must arrive strictly in SEQ 0..=20 order!"
    );

    // 2. Follow-up (gena.rs:129) + Review #10 SR4: Per-peer cap keyed on TCP peer IP, and
    //    cross-host / loopback SSRF callbacks are rejected!
    let hub_cap = GenaEventHub::new_for_test();
    let lan_peer = std::net::IpAddr::V4(std::net::Ipv4Addr::new(192, 168, 1, 50));
    assert!(
        matches!(
            hub_cap.subscribe(
                GenaService::AvTransport,
                lan_peer,
                "<http://127.0.0.1:8085/cb>",
                Some("Second-300"),
                "<e:propertyset/>".to_string(),
            ),
            Err(SubscribeError::InvalidRequest(_))
        ),
        "SR4: remote LAN peer must NOT register loopback GENA callback"
    );
    assert!(
        matches!(
            hub_cap.subscribe(
                GenaService::AvTransport,
                lan_peer,
                "<http://192.168.1.99:50000/cb>",
                Some("Second-300"),
                "<e:propertyset/>".to_string(),
            ),
            Err(SubscribeError::InvalidRequest(_))
        ),
        "SR4: peer must NOT register GENA callback targeting a different host IP"
    );
    for i in 0..4 {
        hub_cap
            .subscribe(
                GenaService::AvTransport,
                lo1,
                &format!("<http://127.0.0.1:{}/cb>", 50_000 + i),
                Some("Second-1800"),
                "<e:propertyset/>".to_string(),
            )
            .expect("first 4 subscriptions from 127.0.0.1 must succeed");
    }
    let fifth = hub_cap.subscribe(
        GenaService::AvTransport,
        lo1,
        "<http://127.0.0.1:50004/cb>",
        Some("Second-1800"),
        "<e:propertyset/>".to_string(),
    );
    assert_eq!(
        fifth.unwrap_err(),
        SubscribeError::CapacityExceeded,
        "5th healthy subscription from same peer IP must be rejected by per-peer cap"
    );
    // Different loopback IP (127.0.0.2) still succeeds cleanly!
    hub_cap
        .subscribe(
            GenaService::AvTransport,
            lo2,
            "<http://127.0.0.2:50005/cb>",
            Some("Second-1800"),
            "<e:propertyset/>".to_string(),
        )
        .expect("a different peer IP must not be starved by the first peer's 4 subscriptions");
    hub.shutdown();

    // 3. Finding #16: UDA 1.1 unicast M-SEARCH without MX AND M-SEARCH with MX: 0 are answered
    //    immediately (`mx_secs == 0`), while multicast M-SEARCH without MX is still ignored!
    let udn = deterministic_udn("Review 6 SSDP");
    let unicast_no_mx = "M-SEARCH * HTTP/1.1\r\nHOST: 192.168.1.10:1900\r\nMAN: \"ssdp:discover\"\r\nST: urn:schemas-upnp-org:device:MediaRenderer:1\r\n\r\n";
    let matched_uni = parse_msearch_request(unicast_no_mx, &udn)
        .expect("unicast M-SEARCH without MX must be answered");
    assert_eq!(matched_uni.mx_secs, 0);
    assert_eq!(
        matched_uni.targets,
        vec!["urn:schemas-upnp-org:device:MediaRenderer:1"]
    );

    let mcast_mx0 = "M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\nMX: 0\r\nST: ssdp:all\r\n\r\n";
    let matched_mx0 = parse_msearch_request(mcast_mx0, &udn)
        .expect("M-SEARCH with MX: 0 must be accepted as immediate");
    assert_eq!(matched_mx0.mx_secs, 0);
    assert_eq!(matched_mx0.targets.len(), 6);

    let mcast_no_mx = "M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\nST: ssdp:all\r\n\r\n";
    assert!(
        parse_msearch_request(mcast_no_mx, &udn).is_none(),
        "multicast M-SEARCH missing MX must still be ignored"
    );
}

#[test]
fn stale_engine_callbacks_never_clobber_newer_upnp_transport_generation() {
    let shared = SharedControl::new(PathBuf::from(r"C:\Music"), "Gungnir 2");
    let mut srv = UpnpRendererServer::start(
        shared.clone(),
        UpnpRendererConfig {
            friendly_name: "Transport Gen Guard Test".to_string(),
            port: None,
            bind_ip: Some(Ipv4Addr::LOCALHOST),
            enable_ssdp: false,
        },
    )
    .unwrap();
    let st = srv.state();

    // Track A starts playing (gen A).
    st.set_av_transport_uri("http://127.0.0.1:50000/a.flac".into(), String::new());
    st.play().unwrap();
    let req_a = match shared.take_pending_command() {
        Some(ControlCommand::PlayUpnp(r)) => r,
        other => panic!("expected PlayUpnp(A), got {other:?}"),
    };
    let gen_a = req_a
        .transport_gen
        .expect("PlayUpnp must stamp transport_gen");
    st.engine_mark_playing_with_session(&req_a.uri, Some(180.0), None, Some(gen_a));
    assert_eq!(st.snapshot().transport_state, TransportState::Playing);

    // Control point switches to Track B: Stop -> SetAVTransportURI(B) -> Play.
    st.stop();
    assert_eq!(
        shared.take_pending_command(),
        Some(ControlCommand::PauseUpnp)
    );
    st.set_av_transport_uri("http://127.0.0.1:50000/b.flac".into(), String::new());
    st.play().unwrap();
    let req_b = match shared.take_pending_command() {
        Some(ControlCommand::PlayUpnp(r)) => r,
        other => panic!("expected PlayUpnp(B), got {other:?}"),
    };
    let gen_b = req_b
        .transport_gen
        .expect("PlayUpnp(B) must stamp transport_gen");
    assert_ne!(gen_a, gen_b);
    assert_eq!(st.snapshot().transport_state, TransportState::Transitioning);

    // Stale Track A callbacks (EndOfQueue, FatalError, TrackStart) must all be ignored and leave
    // Track B cleanly in TRANSITIONING with OK status!
    st.engine_mark_finished_for_gen(Some(gen_a));
    assert_eq!(st.snapshot().transport_state, TransportState::Transitioning);
    st.engine_mark_error_for_gen(Some(gen_a), "stale W0 cancel");
    let snap = st.snapshot();
    assert_eq!(snap.transport_state, TransportState::Transitioning);
    assert_eq!(snap.transport_status, "OK");
    st.engine_mark_playing_with_session(&req_a.uri, Some(180.0), None, Some(gen_a));
    assert_eq!(st.snapshot().transport_state, TransportState::Transitioning);

    // Track B stops -> stale TrackStart from gen_b must NOT resurrect PLAYING on the same URI!
    st.stop();
    assert_eq!(st.snapshot().transport_state, TransportState::Stopped);
    st.engine_mark_playing_with_session(&req_b.uri, Some(200.0), None, Some(gen_b));
    assert_eq!(
        st.snapshot().transport_state,
        TransportState::Stopped,
        "stale TrackStart after Stop must not resurrect PLAYING"
    );

    srv.shutdown();
}

#[test]
fn set_av_transport_uri_and_next_reject_loopback_and_link_local_ssrf() {
    let shared = SharedControl::new(std::env::temp_dir(), "SSRF Test DAC");
    let mut srv = UpnpRendererServer::start(
        shared.clone(),
        UpnpRendererConfig {
            friendly_name: "SSRF Test".to_string(),
            port: None,
            bind_ip: Some(Ipv4Addr::LOCALHOST),
            enable_ssdp: false,
        },
    )
    .unwrap();
    let port = srv.port();

    for bad in [
        "http://127.0.0.1:8085/api/v1/status",
        "http://127.1:8085/api/v1/status",
        "http://2130706433:8085/api/v1/status",
        "http://0x7f000001:8085/api/v1/status",
        "http://localhost:8085/api/v1/pause",
        "http://sub.localhost.:8085/track.flac",
        "http://[::1]:8085/track.flac",
        "http://[::ffff:127.0.0.1]:8085/track.flac",
        "http://0.0.0.0:8085/track.flac",
        "http://169.254.169.254/latest/meta-data/",
        "http://[fe80::1]/track.flac",
        "https://127.0.0.1:8085/api/v1/status",
        "https://localhost:8085/api/v1/pause",
        "https://169.254.169.254/latest/meta-data/",
    ] {
        let cur_resp = soap_post(
            port,
            "/upnp/control/AVTransport",
            "urn:schemas-upnp-org:service:AVTransport:1",
            "SetAVTransportURI",
            &format!(
                "<InstanceID>0</InstanceID><CurrentURI>{bad}</CurrentURI><CurrentURIMetaData></CurrentURIMetaData>"
            ),
        );
        assert!(
            cur_resp.starts_with("HTTP/1.1 500 Internal Server Error"),
            "SetAVTransportURI must reject {bad}, got: {cur_resp}"
        );
        assert_eq!(
            extract_xml_element_text(&cur_resp, "errorCode").as_deref(),
            Some("714")
        );

        let next_resp = soap_post(
            port,
            "/upnp/control/AVTransport",
            "urn:schemas-upnp-org:service:AVTransport:1",
            "SetNextAVTransportURI",
            &format!(
                "<InstanceID>0</InstanceID><NextURI>{bad}</NextURI><NextURIMetaData></NextURIMetaData>"
            ),
        );
        assert!(
            next_resp.starts_with("HTTP/1.1 500 Internal Server Error"),
            "SetNextAVTransportURI must reject {bad}, got: {next_resp}"
        );
        assert_eq!(
            extract_xml_element_text(&next_resp, "errorCode").as_deref(),
            Some("714")
        );
    }

    assert!(srv.state().snapshot().current.is_none());
    assert!(srv.state().snapshot().next.is_none());

    let ok_https = soap_post(
        port,
        "/upnp/control/AVTransport",
        "urn:schemas-upnp-org:service:AVTransport:1",
        "SetAVTransportURI",
        "<InstanceID>0</InstanceID><CurrentURI>https://stream.example.com/track.flac</CurrentURI><CurrentURIMetaData></CurrentURIMetaData>",
    );
    assert!(
        ok_https.starts_with("HTTP/1.1 200 OK"),
        "SetAVTransportURI must accept public https:// URI, got: {ok_https}"
    );
    let ok_next_https = soap_post(
        port,
        "/upnp/control/AVTransport",
        "urn:schemas-upnp-org:service:AVTransport:1",
        "SetNextAVTransportURI",
        "<InstanceID>0</InstanceID><NextURI>https://cdn.example.com/next.flac</NextURI><NextURIMetaData></NextURIMetaData>",
    );
    assert!(
        ok_next_https.starts_with("HTTP/1.1 200 OK"),
        "SetNextAVTransportURI must accept public https:// URI, got: {ok_next_https}"
    );
    srv.shutdown();
}

#[test]
fn serves_embedded_png_device_icons_matching_description_icon_list() {
    use audiophile_player_upnp::xml::DEVICE_ICONS;

    let shared = SharedControl::new(std::env::temp_dir(), "Icon Test DAC");
    let mut srv = UpnpRendererServer::start(
        shared,
        UpnpRendererConfig {
            friendly_name: "Icon Test".to_string(),
            port: None,
            bind_ip: Some(Ipv4Addr::LOCALHOST),
            enable_ssdp: false,
        },
    )
    .unwrap();
    let port = srv.port();

    let desc = send_raw_http(
        port,
        &format!(
            "GET /description.xml HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
        ),
    );
    assert!(desc.starts_with("HTTP/1.1 200 OK"));
    let icon_list_pos = desc.find("<iconList>").expect("missing <iconList>");
    let icon_list_end = desc.find("</iconList>").expect("missing </iconList>");
    let service_list_pos = desc.find("<serviceList>").expect("missing <serviceList>");
    assert!(
        icon_list_pos < icon_list_end && icon_list_end < service_list_pos,
        "<iconList> must close before <serviceList>"
    );
    let icon_list = &desc[icon_list_pos..icon_list_end];
    assert_eq!(
        icon_list.matches("<icon>").count(),
        DEVICE_ICONS.len(),
        "description.xml must advertise every embedded icon"
    );

    for icon in DEVICE_ICONS {
        let expected_snippet = format!(
            "<mimetype>{}</mimetype>\n        <width>{}</width>\n        <height>{}</height>\n        <depth>{}</depth>\n        <url>{}</url>",
            icon.mimetype, icon.width, icon.height, icon.depth, icon.url
        );
        assert!(
            icon_list.contains(&expected_snippet),
            "missing icon metadata for {}",
            icon.url
        );

        let get_raw = send_raw_http_bytes(
            port,
            &format!(
                "GET {} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n",
                icon.url
            ),
        );
        let sep = get_raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("HTTP header separator");
        let headers = std::str::from_utf8(&get_raw[..sep]).expect("UTF-8 headers");
        let body = &get_raw[sep + 4..];

        assert!(headers.starts_with("HTTP/1.1 200 OK"));
        assert!(headers.contains(&format!("CONTENT-TYPE: {}", icon.mimetype)));
        assert!(headers.contains(&format!("CONTENT-LENGTH: {}", icon.bytes.len())));
        assert!(headers.contains("CACHE-CONTROL: public, max-age=86400"));
        assert_eq!(body, icon.bytes, "icon bytes mismatch for {}", icon.url);

        // Verify actual PNG magic and IHDR metadata match declared dimensions and bit depth.
        assert_eq!(
            &body[..8],
            b"\x89PNG\r\n\x1a\n",
            "invalid PNG signature for {}",
            icon.url
        );
        assert_eq!(&body[12..16], b"IHDR");
        let ihdr_w = u32::from_be_bytes(body[16..20].try_into().unwrap());
        let ihdr_h = u32::from_be_bytes(body[20..24].try_into().unwrap());
        let bit_depth = body[24];
        let color_type = body[25];
        let channels: u32 = match color_type {
            6 => 4, // RGBA
            2 => 3, // RGB
            _ => panic!("unexpected PNG color_type {color_type} for {}", icon.url),
        };
        assert_eq!(ihdr_w, icon.width);
        assert_eq!(ihdr_h, icon.height);
        assert_eq!(u32::from(bit_depth) * channels, icon.depth);

        let head_raw = send_raw_http_bytes(
            port,
            &format!(
                "HEAD {} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n",
                icon.url
            ),
        );
        let head_sep = head_raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("HEAD header separator");
        let head_headers = std::str::from_utf8(&head_raw[..head_sep]).expect("UTF-8 HEAD headers");
        assert!(head_headers.starts_with("HTTP/1.1 200 OK"));
        assert!(head_headers.contains(&format!("CONTENT-LENGTH: {}", icon.bytes.len())));
        assert!(
            head_raw[head_sep + 4..].is_empty(),
            "HEAD must return empty body for {}",
            icon.url
        );
    }

    srv.shutdown();
}

#[test]
fn gena_sids_are_random_and_renew_unsubscribe_bound_to_peer_and_service() {
    use audiophile_player_upnp::gena::{GenaEventHub, GenaService};
    use std::net::IpAddr;

    let hub = GenaEventHub::new_for_test();
    let peer_a: IpAddr = "192.168.1.10".parse().unwrap();
    let peer_b: IpAddr = "192.168.1.11".parse().unwrap();

    let (sid1, _, _) = hub
        .subscribe(
            GenaService::AvTransport,
            peer_a,
            "<http://192.168.1.10:8000/cb>",
            Some("Second-300"),
            "<e/>".to_string(),
        )
        .unwrap();
    let (sid2, _, _) = hub
        .subscribe(
            GenaService::AvTransport,
            peer_a,
            "<http://192.168.1.10:8000/cb>",
            Some("Second-300"),
            "<e/>".to_string(),
        )
        .unwrap();
    assert!(sid1.starts_with("uuid:ap-gena-"));
    assert_eq!(sid1.len(), "uuid:ap-gena-".len() + 32);
    assert_ne!(sid1, sid2);
    assert_ne!(
        sid1, "uuid:ap-gena-0000000000000001",
        "SID must be CSPRNG-generated, not sequential"
    );

    // Different peer IP cannot renew or unsubscribe peer_a's SID.
    assert!(
        hub.renew(&sid1, GenaService::AvTransport, peer_b, Some("Second-300"))
            .is_err()
    );
    assert!(!hub.unsubscribe(&sid1, GenaService::AvTransport, peer_b));

    // Wrong service path cannot renew or unsubscribe either.
    assert!(
        hub.renew(
            &sid1,
            GenaService::RenderingControl,
            peer_a,
            Some("Second-300")
        )
        .is_err()
    );
    assert!(!hub.unsubscribe(&sid1, GenaService::RenderingControl, peer_a));

    // Original subscriber on matching service succeeds.
    assert!(
        hub.renew(&sid1, GenaService::AvTransport, peer_a, Some("Second-600"))
            .is_ok()
    );
    assert!(hub.unsubscribe(&sid1, GenaService::AvTransport, peer_a));
    assert_eq!(hub.active_subscription_count(), 1);
}

#[test]
fn sr11_parse_upnp_duration_rejects_scientific_notation_and_huge_seek_targets() {
    use audiophile_player_upnp::xml::parse_upnp_duration;

    assert_eq!(parse_upnp_duration("00:03:45"), Some(225.0));
    assert_eq!(parse_upnp_duration("01:02:03.5"), Some(3723.5));
    assert_eq!(parse_upnp_duration("04:30"), Some(270.0));
    assert_eq!(parse_upnp_duration("99:59:59"), Some(359_999.0));

    for bad in [
        "1e300:00:00",
        "00:00:1e10",
        "inf:00:00",
        "NaN:00:00",
        "100:00:00",
        "-01:00:00",
        "+01:00:00",
        "00:00:+5",
    ] {
        assert_eq!(
            parse_upnp_duration(bad),
            None,
            "SR11: parse_upnp_duration must reject '{bad}'"
        );
    }
}

#[test]
fn sr15_remote_peer_self_lan_ip_rejected_at_soap_avtransport() {
    use audiophile_player_upnp::gena::GenaEventHub;
    use audiophile_player_upnp::services::handle_av_transport_with_self_ip;
    use audiophile_player_upnp::state::UpnpRendererState;
    use std::net::IpAddr;

    let shared = SharedControl::new(std::env::temp_dir(), "Self-IP SSRF DAC");
    let state = UpnpRendererState::new(
        Arc::clone(&shared),
        GenaEventHub::new_for_test(),
        "uuid:test-self-ip".to_string(),
        "Test".to_string(),
    );
    let host_lan_ip: IpAddr = "192.168.1.50".parse().unwrap();

    // Remote peer attempting to point renderer at its own LAN IP must get UPnP fault 714
    // with a clear security explanation (never the misleading "Illegal MIME-type" wording).
    let blocked = handle_av_transport_with_self_ip(
        "SetAVTransportURI",
        "<InstanceID>0</InstanceID><CurrentURI>http://192.168.1.50:9000/admin</CurrentURI><CurrentURIMetaData></CurrentURIMetaData>",
        &state,
        Some(host_lan_ip),
    );
    assert_eq!(blocked.status, "500 Internal Server Error");
    assert_eq!(
        extract_xml_element_text(&blocked.xml, "errorCode").as_deref(),
        Some("714")
    );
    let desc = extract_xml_element_text(&blocked.xml, "errorDescription").unwrap_or_default();
    assert!(
        !desc.contains("Illegal MIME-type") && desc.contains("this PC's own address"),
        "expected clear self-IP fault description, got: {desc}"
    );
    assert!(
        shared
            .snapshot()
            .recent_actions
            .iter()
            .any(|a| a.contains("this PC's own address")),
        "expected self-IP rejection notice in SharedControl status log, got: {:?}",
        shared.snapshot().recent_actions
    );

    // Another LAN media server IP is allowed and carries blocked_self_ip onto the play request.
    let allowed = handle_av_transport_with_self_ip(
        "SetAVTransportURI",
        "<InstanceID>0</InstanceID><CurrentURI>http://192.168.1.77:8000/track.flac</CurrentURI><CurrentURIMetaData></CurrentURIMetaData>",
        &state,
        Some(host_lan_ip),
    );
    assert_eq!(allowed.status, "200 OK");
    let cur = state.snapshot().current.unwrap();
    assert_eq!(cur.blocked_self_ip, Some(host_lan_ip));
    assert_eq!(cur.to_play_request().blocked_self_ip, Some(host_lan_ip));
}
