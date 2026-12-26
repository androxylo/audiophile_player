// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Live localhost HTTP integration tests for `audiophile-player-control` (Web UI Step 1).

use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use audiophile_player_control::GITHUB_MANUAL_URL;
use audiophile_player_control::browser::{encode_path_token, url_encode};
use audiophile_player_control::log::ActionLog;
use audiophile_player_control::server::{
    ControlServer, DEFAULT_PORT_END, DEFAULT_PORT_START, bind_first_available_port,
};
use audiophile_player_control::state::{ControlCommand, PlayModeLabel, SharedControl};
use audiophile_player_core::json::JsonValue;

const TEST_TOKEN: &str = "0123456789abcdef0123456789abcdef";
const STRICT_CSP: &str = "Content-Security-Policy: default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'";

fn make_temp_music_dir(tag: &str) -> PathBuf {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "ap_control_test_{tag}_{}_{}",
        std::process::id(),
        stamp
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn http_request(addr: std::net::SocketAddr, raw: &str) -> String {
    let mut stream = TcpStream::connect(addr).expect("connect to control server");
    stream.write_all(raw.as_bytes()).unwrap();
    stream.flush().unwrap();
    let mut resp = String::new();
    stream.read_to_string(&mut resp).unwrap();
    resp
}

fn split_response(resp: &str) -> (&str, &str) {
    resp.split_once("\r\n\r\n").unwrap_or((resp, ""))
}

fn parse_json_body(resp: &str) -> JsonValue {
    let (_, body) = split_response(resp);
    JsonValue::parse(body).unwrap_or_else(|e| panic!("invalid JSON body ({e}): {body:?}"))
}

fn assert_error_envelope(resp: &str, expected_status_prefix: &str, expected_code: &str) {
    assert!(
        resp.starts_with(expected_status_prefix),
        "expected {expected_status_prefix}, got: {resp:?}"
    );
    let json = parse_json_body(resp);
    assert_eq!(json.get("ok").and_then(JsonValue::as_bool), Some(false));
    let err = json.get("error").expect("error object required");
    assert_eq!(
        err.get("code").and_then(JsonValue::as_str),
        Some(expected_code),
        "unexpected error envelope: {resp:?}"
    );
    assert!(
        err.get("message")
            .and_then(JsonValue::as_str)
            .is_some_and(|m| !m.is_empty()),
        "error.message must be non-empty: {resp:?}"
    );
}

fn extract_header_value<'a>(resp: &'a str, name: &str) -> Option<&'a str> {
    let (head, _) = split_response(resp);
    for line in head.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case(name)
        {
            return Some(v.trim());
        }
    }
    None
}

fn login_and_get_cookie(addr: std::net::SocketAddr, shared: &SharedControl) -> (String, String) {
    let port = addr.port();
    let nonce = shared.issue_login_nonce().unwrap();
    let login_resp = http_request(
        addr,
        &format!("GET /login?nonce={nonce} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
    );
    assert!(
        login_resp.starts_with("HTTP/1.1 303 See Other"),
        "expected 303 login redirect, got: {login_resp:?}"
    );
    let set_cookie = extract_header_value(&login_resp, "set-cookie")
        .expect("Set-Cookie header missing on /login")
        .to_string();
    assert!(
        set_cookie.contains("HttpOnly"),
        "missing HttpOnly: {set_cookie}"
    );
    assert!(
        set_cookie.contains("SameSite=Strict"),
        "missing SameSite=Strict: {set_cookie}"
    );
    assert!(
        set_cookie.contains("Path=/"),
        "missing Path=/: {set_cookie}"
    );
    assert!(
        !set_cookie.contains("Max-Age=") && !set_cookie.contains("Expires="),
        "session cookie must be ephemeral (no Max-Age/Expires): {set_cookie}"
    );
    let cookie_pair = set_cookie.split(';').next().unwrap().trim().to_string();
    assert!(
        cookie_pair.starts_with(&format!("ap_session_{port}=")),
        "session cookie must be port-scoped (ap_session_{port}=...), got: {cookie_pair}"
    );
    (cookie_pair, nonce)
}

fn cookie_post(addr: std::net::SocketAddr, cookie: &str, path: &str, body: &str) -> String {
    let port = addr.port();
    http_request(
        addr,
        &format!(
            "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\nSec-Fetch-Site: same-origin\r\nCookie: {cookie}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        ),
    )
}

fn bearer_req(
    addr: std::net::SocketAddr,
    method: &str,
    path: &str,
    token: &str,
    body: &str,
) -> String {
    let port = addr.port();
    http_request(
        addr,
        &format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        ),
    )
}

#[test]
fn action_log_is_strictly_bounded_and_discards_oldest_entries() {
    let mut log = ActionLog::new(50);
    for i in 0..120 {
        log.push(format!("event-{i}"));
    }
    assert_eq!(log.len(), 50);
    let snap = log.snapshot();
    assert!(snap.first().unwrap().contains("event-70"));
    assert!(snap.last().unwrap().contains("event-119"));
}

#[test]
fn default_port_range_starts_at_8085_avoids_80_and_8080_and_skips_loopback_and_wildcard_listeners()
{
    assert_eq!(DEFAULT_PORT_START, 8085);
    assert!(!(DEFAULT_PORT_START..=DEFAULT_PORT_END).contains(&80));
    assert!(!(DEFAULT_PORT_START..=DEFAULT_PORT_END).contains(&8080));

    let (occ_v4_loopback, port_a) = bind_first_available_port(8140, 8180).unwrap();
    let port_b = port_a + 1;
    let occ_wildcard = TcpListener::bind(("0.0.0.0", port_b));

    let (_picked, picked_port) = bind_first_available_port(port_a, 8190).unwrap();
    if occ_wildcard.is_ok() {
        assert_eq!(
            picked_port,
            port_b + 1,
            "must skip both 127.0.0.1:{port_a} AND wildcard 0.0.0.0:{port_b}"
        );
    } else {
        assert!(picked_port > port_a);
    }

    assert_eq!(occ_v4_loopback.local_addr().unwrap().port(), port_a);
    drop(occ_wildcard);
    drop(occ_v4_loopback);
}

#[test]
fn spa_assets_nonce_cookie_auth_legacy_404_and_restart_invalidation() {
    let dir = make_temp_music_dir("spa_step1");
    let sub = dir.join("AlbumOne");
    fs::create_dir_all(&sub).unwrap();
    let sample = dir.join("sample.flac");
    fs::write(&sample, b"").unwrap();

    let shared = SharedControl::new(dir.clone(), "Gungnir 2 Unison 384");
    shared.set_api_token(TEST_TOKEN.to_string());
    let stop_flag = Arc::new(AtomicBool::new(false));
    shared.attach_sink_stop_flag(Arc::clone(&stop_flag));

    let mut server = ControlServer::start(Arc::clone(&shared), None).unwrap();
    let addr = server.addr();
    let port = addr.port();
    assert!((DEFAULT_PORT_START..=DEFAULT_PORT_END).contains(&port));

    // 1. Unauthenticated GET / returns only minimal launcher prompt with strict CSP (no player state leaked).
    let unauth_page = http_request(
        addr,
        &format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
    );
    assert!(unauth_page.starts_with("HTTP/1.1 200 OK"));
    assert!(unauth_page.contains(STRICT_CSP));
    assert!(unauth_page.contains("audiophile-player open"));
    assert!(!unauth_page.contains("Gungnir 2 Unison 384"));
    assert!(!unauth_page.contains("AlbumOne"));

    // 2. Single-use nonce grants HttpOnly SameSite=Strict cookie once; replay is rejected.
    let (cookie, nonce) = login_and_get_cookie(addr, &shared);
    let replay = http_request(
        addr,
        &format!("GET /login?nonce={nonce} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
    );
    assert!(
        replay.starts_with("HTTP/1.1 403 Forbidden"),
        "reused nonce must fail with 403: {replay:?}"
    );
    assert!(replay.contains("Referrer-Policy: no-referrer"));

    // 3. Authenticated GET / serves index.html, and every referenced asset is served with strict CSP.
    let index_resp = http_request(
        addr,
        &format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nCookie: {cookie}\r\n\r\n"),
    );
    assert!(index_resp.starts_with("HTTP/1.1 200 OK"));
    assert!(index_resp.contains(STRICT_CSP));
    assert!(index_resp.contains("Cache-Control: no-cache"));
    assert!(index_resp.contains(GITHUB_MANUAL_URL));
    assert!(
        !index_resp.to_ascii_lowercase().contains("volume"),
        "volume control must NEVER exist on the page"
    );
    let (_, html_body) = split_response(&index_resp);
    for asset in ["/app.css", "/app.js"] {
        assert!(
            html_body.contains(asset),
            "index.html should reference {asset}"
        );
        let asset_resp = http_request(
            addr,
            &format!("GET {asset} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
        );
        assert!(
            asset_resp.starts_with("HTTP/1.1 200 OK"),
            "asset {asset} failed: {asset_resp:?}"
        );
        assert!(asset_resp.contains(STRICT_CSP));
        assert!(asset_resp.contains("Cache-Control: no-cache"));
    }

    // 4. Legacy unauthenticated routes are permanently retired (404).
    for (method, route) in [
        ("GET", "/api/status"),
        ("POST", "/action/play-random"),
        ("POST", "/action/play-sequential"),
        ("POST", "/action/play-file"),
        ("POST", "/action/next"),
        ("POST", "/action/pause"),
        ("POST", "/action/resume"),
    ] {
        let resp = http_request(
            addr,
            &format!(
                "{method} {route} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\nSec-Fetch-Site: same-origin\r\nContent-Length: 0\r\n\r\n"
            ),
        );
        assert!(
            resp.starts_with("HTTP/1.1 404 Not Found"),
            "expected retired route {method} {route} to return 404, got: {resp:?}"
        );
    }

    // 5. Cookie-authenticated browse returns ap.browse/1 with tokens & breadcrumbs.
    let browse_resp = http_request(
        addr,
        &format!(
            "GET /api/v1/browse HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nCookie: {cookie}\r\n\r\n"
        ),
    );
    assert!(browse_resp.starts_with("HTTP/1.1 200 OK"));
    let browse = parse_json_body(&browse_resp);
    assert_eq!(
        browse.get("schema").and_then(JsonValue::as_str),
        Some("ap.browse/1")
    );
    assert_eq!(browse.get("parent"), Some(&JsonValue::Null));
    let root_token = browse
        .get("dir")
        .and_then(|d| d.get("token"))
        .and_then(JsonValue::as_str)
        .unwrap()
        .to_string();
    let files = browse.get("files").and_then(JsonValue::as_array).unwrap();
    assert_eq!(files.len(), 1);
    let file_token = files[0]
        .get("token")
        .and_then(JsonValue::as_str)
        .unwrap()
        .to_string();
    assert_eq!(
        files[0].get("name").and_then(JsonValue::as_str),
        Some("sample.flac")
    );

    // 6. Cookie-authenticated POST with dir_token / file_token works.
    let play_dir_resp = cookie_post(
        addr,
        &cookie,
        "/api/v1/play",
        &format!(
            r#"{{"order":"sequential","dir_token":{}}}"#,
            JsonValue::from(root_token).to_compact_string()
        ),
    );
    assert!(
        play_dir_resp.starts_with("HTTP/1.1 200 OK"),
        "got: {play_dir_resp}"
    );
    assert_eq!(
        shared.take_pending_command(),
        Some(ControlCommand::PlaySequential(shared.allowed_root()))
    );
    assert!(stop_flag.load(Ordering::SeqCst));

    let play_file_resp = cookie_post(
        addr,
        &cookie,
        "/api/v1/play-file",
        &format!(
            r#"{{"file_token":{}}}"#,
            JsonValue::from(file_token).to_compact_string()
        ),
    );
    assert!(
        play_file_resp.starts_with("HTTP/1.1 200 OK"),
        "got: {play_file_resp}"
    );
    assert!(matches!(
        shared.take_pending_command(),
        Some(ControlCommand::PlayFile(p)) if p.ends_with("sample.flac")
    ));

    // Reject supplying both token and raw path.
    let both_resp = cookie_post(
        addr,
        &cookie,
        "/api/v1/play-file",
        r#"{"file_token":"a","path":"b"}"#,
    );
    assert_error_envelope(&both_resp, "HTTP/1.1 400 Bad Request", "bad_request");

    // 7. Transport actions via cookie and status output_backend / peak_source.
    for (route, expected, trips_stop) in [
        ("/api/v1/next", ControlCommand::Next, true),
        ("/api/v1/pause", ControlCommand::Pause, true),
        ("/api/v1/resume", ControlCommand::Resume, false),
    ] {
        stop_flag.store(false, Ordering::SeqCst);
        let resp = cookie_post(addr, &cookie, route, "");
        assert!(resp.starts_with("HTTP/1.1 200 OK"), "{route} got: {resp}");
        assert_eq!(shared.take_pending_command(), Some(expected));
        assert_eq!(stop_flag.load(Ordering::SeqCst), trips_stop);
    }

    let idle_status = bearer_req(addr, "GET", "/api/v1/status", TEST_TOKEN, "");
    assert!(idle_status.starts_with("HTTP/1.1 200 OK"));
    let idle_json = parse_json_body(&idle_status);
    assert_eq!(idle_json.get("position_s"), Some(&JsonValue::Null));
    assert_eq!(idle_json.get("duration_s"), Some(&JsonValue::Null));

    shared.set_playing_with_timing(
        PlayModeLabel::Random,
        "test.flac".to_string(),
        "[ultimate: cached] 16/44100 Hz -> 352800 Hz f64".to_string(),
        Some("mode=[ultimate: cached] rule=rule_R_1x_clean".to_string()),
        Some("-0.85 dBFS (exact-M)".to_string()),
        Some("exact-M".to_string()),
        12.5,
        Some(240.0),
    );
    shared.observe_output_peak_u32(1 << 30);
    let status = bearer_req(addr, "GET", "/api/v1/status", TEST_TOKEN, "");
    assert!(status.starts_with("HTTP/1.1 200 OK"));
    let sjson = parse_json_body(&status);
    assert_eq!(
        sjson.get("schema").and_then(JsonValue::as_str),
        Some("ap.status/1")
    );
    assert_eq!(
        sjson.get("output_backend").and_then(JsonValue::as_str),
        Some("WASAPI Exclusive")
    );
    assert_eq!(
        sjson.get("peak_source").and_then(JsonValue::as_str),
        Some("exact-M")
    );
    assert_eq!(
        sjson.get("current_peak").and_then(JsonValue::as_str),
        Some("-0.85 dBFS (exact-M) · Live DAC: -6.02 dBFS")
    );
    let pos_s = sjson
        .get("position_s")
        .and_then(JsonValue::as_f64)
        .expect("playing status must include numeric position_s");
    assert!(
        (12.5..=240.0).contains(&pos_s),
        "unexpected position_s={pos_s}"
    );
    assert_eq!(
        sjson.get("duration_s").and_then(JsonValue::as_f64),
        Some(240.0)
    );

    // 8. Privileged endpoints (login-nonce, shutdown) reject cookie auth and accept Bearer auth.
    assert_error_envelope(
        &cookie_post(addr, &cookie, "/api/v1/login-nonce", ""),
        "HTTP/1.1 403 Forbidden",
        "forbidden",
    );
    assert_error_envelope(
        &cookie_post(addr, &cookie, "/api/v1/shutdown", ""),
        "HTTP/1.1 403 Forbidden",
        "forbidden",
    );
    let minted = bearer_req(addr, "POST", "/api/v1/login-nonce", TEST_TOKEN, "");
    assert!(minted.starts_with("HTTP/1.1 200 OK"));
    let mjson = parse_json_body(&minted);
    assert_eq!(
        mjson.get("schema").and_then(JsonValue::as_str),
        Some("ap.login_nonce/1")
    );
    assert!(
        mjson
            .get("ui_url")
            .and_then(JsonValue::as_str)
            .is_some_and(|u| u.starts_with(&format!("http://127.0.0.1:{port}/login?nonce=")))
    );

    server.shutdown();

    // 9. Restarted player (fresh SharedControl) rejects the previous session cookie.
    let restarted = SharedControl::new(dir.clone(), "Gungnir 2 Unison 384");
    restarted.set_api_token(TEST_TOKEN.to_string());
    let mut server2 = ControlServer::start(Arc::clone(&restarted), None).unwrap();
    let port2 = server2.addr().port();
    let stale = http_request(
        server2.addr(),
        &format!(
            "GET /api/v1/status HTTP/1.1\r\nHost: 127.0.0.1:{port2}\r\nCookie: {cookie}\r\n\r\n"
        ),
    );
    assert_error_envelope(&stale, "HTTP/1.1 401 Unauthorized", "unauthorized");
    server2.shutdown();

    let _ = fs::remove_dir_all(&dir);
}

#[cfg(windows)]
#[test]
fn folder_browser_lists_windows_ntfs_junction_mounted_directories() {
    let root = make_temp_music_dir("junction_root");
    let target = make_temp_music_dir("junction_target");
    fs::write(target.join("mounted_track.flac"), b"").unwrap();

    let junction_path = root.join("Favorite");
    let status = std::process::Command::new("cmd")
        .args([
            "/C",
            "mklink",
            "/J",
            &junction_path.to_string_lossy(),
            &target.to_string_lossy(),
        ])
        .status()
        .expect("mklink /J failed");
    assert!(status.success(), "mklink /J exited with {status:?}");

    let shared = SharedControl::new(root.clone(), "Test DAC");
    shared.set_api_token(TEST_TOKEN.to_string());
    let mut server = ControlServer::start(Arc::clone(&shared), None).unwrap();
    let (cookie, _) = login_and_get_cookie(server.addr(), &shared);
    let port = server.addr().port();

    let j_enc = url_encode(&encode_path_token(&junction_path));
    let j_resp = http_request(
        server.addr(),
        &format!(
            "GET /api/v1/browse?dir={j_enc} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nCookie: {cookie}\r\n\r\n"
        ),
    );
    assert!(j_resp.starts_with("HTTP/1.1 200 OK"), "got: {j_resp}");
    let j_json = parse_json_body(&j_resp);
    assert!(j_json.get("parent").is_some_and(|p| !p.is_null()));
    let file_token = j_json
        .get("files")
        .and_then(JsonValue::as_array)
        .and_then(|arr| arr.first())
        .and_then(|f| f.get("token"))
        .and_then(JsonValue::as_str)
        .expect("mounted_track.flac missing inside junction")
        .to_string();

    let play_resp = cookie_post(
        server.addr(),
        &cookie,
        "/api/v1/play-file",
        &format!(
            r#"{{"file_token":{}}}"#,
            JsonValue::from(file_token).to_compact_string()
        ),
    );
    assert!(
        play_resp.starts_with("HTTP/1.1 200 OK"),
        "expected junction play-file to succeed, got: {play_resp}"
    );
    assert!(matches!(
        shared.take_pending_command(),
        Some(ControlCommand::PlayFile(p)) if p.ends_with("mounted_track.flac")
    ));

    server.shutdown();
    let _ = fs::remove_dir(&junction_path);
    let _ = fs::remove_dir_all(&root);
    let _ = fs::remove_dir_all(&target);
}

#[test]
fn rejects_invalid_missing_or_dns_rebinding_host_headers() {
    let dir = make_temp_music_dir("host_check");
    let shared = SharedControl::new(dir.clone(), "Test DAC");
    shared.set_api_token(TEST_TOKEN.to_string());
    let mut server = ControlServer::start(Arc::clone(&shared), None).unwrap();
    let port = server.addr().port();

    let bad_requests = [
        format!("GET / HTTP/1.1\r\nHost: evil.example:{port}\r\n\r\n"),
        "GET / HTTP/1.1\r\nHost: localhost\r\n\r\n".to_string(),
        "GET / HTTP/1.1\r\nHost: 127.0.0.1:9999\r\n\r\n".to_string(),
        format!("GET / HTTP/1.1\r\nHost: localhost:{port}\r\nHost: evil.example:{port}\r\n\r\n"),
    ];
    for req in &bad_requests {
        let resp = http_request(server.addr(), req);
        assert!(
            resp.starts_with("HTTP/1.1 403 Forbidden"),
            "expected 403 for {req:?}, got {resp:?}"
        );
    }

    let bad_api = http_request(server.addr(), "GET /api/v1/status HTTP/1.1\r\n\r\n");
    assert_error_envelope(&bad_api, "HTTP/1.1 403 Forbidden", "forbidden");

    for good_host in [format!("127.0.0.1:{port}"), format!("LOCALHOST:{port}")] {
        let resp = http_request(
            server.addr(),
            &format!(
                "GET /api/v1/status HTTP/1.1\r\nHost: {good_host}\r\nAuthorization: Bearer {TEST_TOKEN}\r\n\r\n"
            ),
        );
        assert!(
            resp.starts_with("HTTP/1.1 200 OK"),
            "expected 200 for Host {good_host}, got {resp:?}"
        );
    }

    server.shutdown();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn cookie_post_requires_origin_and_sec_fetch_site_and_blocks_csrf() {
    let dir = make_temp_music_dir("csrf_check");
    let shared = SharedControl::new(dir.clone(), "Test DAC");
    shared.set_api_token(TEST_TOKEN.to_string());
    let mut server = ControlServer::start(Arc::clone(&shared), None).unwrap();
    let (cookie, _) = login_and_get_cookie(server.addr(), &shared);
    let port = server.addr().port();

    let csrf_posts = [
        // Missing Origin
        format!(
            "POST /api/v1/pause HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nCookie: {cookie}\r\nSec-Fetch-Site: same-origin\r\nContent-Length: 0\r\n\r\n"
        ),
        // Foreign Origin
        format!(
            "POST /api/v1/next HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nCookie: {cookie}\r\nOrigin: https://evil.example\r\nSec-Fetch-Site: same-origin\r\nContent-Length: 0\r\n\r\n"
        ),
        // Origin: null
        format!(
            "POST /api/v1/pause HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nCookie: {cookie}\r\nOrigin: null\r\nSec-Fetch-Site: same-origin\r\nContent-Length: 0\r\n\r\n"
        ),
        // Cross-site Sec-Fetch-Site
        format!(
            "POST /api/v1/pause HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nCookie: {cookie}\r\nOrigin: http://127.0.0.1:{port}\r\nSec-Fetch-Site: cross-site\r\nContent-Length: 0\r\n\r\n"
        ),
        // Same-site Sec-Fetch-Site
        format!(
            "POST /api/v1/pause HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nCookie: {cookie}\r\nOrigin: http://127.0.0.1:{port}\r\nSec-Fetch-Site: same-site\r\nContent-Length: 0\r\n\r\n"
        ),
        // Duplicate ap_session cookie must fail closed (401)
    ];
    for req in &csrf_posts {
        let resp = http_request(server.addr(), req);
        assert_error_envelope(&resp, "HTTP/1.1 403 Forbidden", "forbidden");
        assert_eq!(shared.take_pending_command(), None);
    }

    // Cookie-authenticated POST with valid exact Origin and NO Sec-Fetch-Site is accepted (ap-2 F7).
    let no_fetch_site = http_request(
        server.addr(),
        &format!(
            "POST /api/v1/pause HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nCookie: {cookie}\r\nOrigin: http://127.0.0.1:{port}\r\nContent-Length: 0\r\n\r\n"
        ),
    );
    assert!(
        no_fetch_site.starts_with("HTTP/1.1 200 OK"),
        "POST with exact Origin and omitted Sec-Fetch-Site must succeed, got: {no_fetch_site}"
    );
    assert!(shared.take_pending_command().is_some());

    let dup_cookie = http_request(
        server.addr(),
        &format!(
            "GET /api/v1/status HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nCookie: {cookie}; {cookie}\r\n\r\n"
        ),
    );
    assert_error_envelope(&dup_cookie, "HTTP/1.1 401 Unauthorized", "unauthorized");

    // Duplicate Cookie headers, unscoped ap_session, wrong-port cookie, forged, and empty must fail closed.
    let raw_token = cookie.split_once('=').unwrap().1;
    let other_port = port.wrapping_add(1);
    for bad_cookie_hdr in [
        format!("Cookie: {cookie}\r\nCookie: other=1"),
        format!("Cookie: ap_session={raw_token}"),
        format!("Cookie: ap_session_{other_port}={raw_token}"),
        format!("Cookie: ap_session_{port}=forgeddeadbeef"),
        format!("Cookie: ap_session_{port}="),
    ] {
        let resp = http_request(
            server.addr(),
            &format!(
                "GET /api/v1/status HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{bad_cookie_hdr}\r\n\r\n"
            ),
        );
        assert_error_envelope(&resp, "HTTP/1.1 401 Unauthorized", "unauthorized");
    }

    // Duplicate Origin or Sec-Fetch-Site headers must be rejected with 403.
    for dup_hdr in [
        format!("Origin: http://127.0.0.1:{port}\r\nOrigin: https://evil.example"),
        "Sec-Fetch-Site: same-origin\r\nSec-Fetch-Site: cross-site".to_string(),
    ] {
        let resp = http_request(
            server.addr(),
            &format!(
                "POST /api/v1/pause HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nCookie: {cookie}\r\n{dup_hdr}\r\nContent-Length: 0\r\n\r\n"
            ),
        );
        assert_error_envelope(&resp, "HTTP/1.1 403 Forbidden", "forbidden");
    }

    // Cookie-authenticated GET without Origin / Sec-Fetch-Site headers succeeds.
    let bare_cookie_get = http_request(
        server.addr(),
        &format!(
            "GET /api/v1/status HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nCookie: {cookie}\r\n\r\n"
        ),
    );
    assert!(bare_cookie_get.starts_with("HTTP/1.1 200 OK"));

    // Cross-site GET /login must be rejected without consuming the nonce.
    let fresh_nonce = shared.issue_login_nonce().unwrap();
    let xs_login = http_request(
        server.addr(),
        &format!(
            "GET /login?nonce={fresh_nonce} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nSec-Fetch-Site: cross-site\r\n\r\n"
        ),
    );
    assert!(xs_login.starts_with("HTTP/1.1 403 Forbidden"));
    let ok_login = http_request(
        server.addr(),
        &format!("GET /login?nonce={fresh_nonce} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
    );
    assert!(ok_login.starts_with("HTTP/1.1 303 See Other"));

    // Cross-site GET /api/v1/browse is also rejected.
    let xs_browse = http_request(
        server.addr(),
        &format!(
            "GET /api/v1/browse HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nCookie: {cookie}\r\nSec-Fetch-Site: cross-site\r\n\r\n"
        ),
    );
    assert_error_envelope(&xs_browse, "HTTP/1.1 403 Forbidden", "forbidden");

    // Bearer request succeeds without Cookie, Origin, or Sec-Fetch-Site.
    let bearer_ok = bearer_req(server.addr(), "POST", "/api/v1/next", TEST_TOKEN, "");
    assert!(bearer_ok.starts_with("HTTP/1.1 200 OK"));
    assert_eq!(shared.take_pending_command(), Some(ControlCommand::Next));

    server.shutdown();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn rejects_unc_device_reserved_and_out_of_root_paths_on_browse_and_play() {
    let dir = make_temp_music_dir("path_sec");
    let sub = dir.join("AlbumOne");
    fs::create_dir_all(&sub).unwrap();
    fs::write(dir.join("notes.txt"), b"not audio").unwrap();
    let valid_flac = dir.join("ok.flac");
    fs::write(&valid_flac, b"").unwrap();

    let shared = SharedControl::new(dir.clone(), "Test DAC");
    shared.set_api_token(TEST_TOKEN.to_string());
    let mut server = ControlServer::start(Arc::clone(&shared), None).unwrap();
    let (cookie, _) = login_and_get_cookie(server.addr(), &shared);
    let port = server.addr().port();

    let parent_escape = dir
        .join("..")
        .join("outside")
        .to_string_lossy()
        .into_owned();
    let bad_dirs = [
        r"\\attacker.example\share",
        r"//attacker.example/share",
        r"\\?\C:\Windows",
        r"\\.\pipe\ap_fake_pipe",
        r"C:\Windows\System32",
        "CONIN$",
        parent_escape.as_str(),
    ];

    for bad in bad_dirs {
        let enc = url_encode(bad);
        let resp = http_request(
            server.addr(),
            &format!(
                "GET /api/v1/browse?dir={enc} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nCookie: {cookie}\r\n\r\n"
            ),
        );
        assert_error_envelope(&resp, "HTTP/1.1 403 Forbidden", "path_rejected");

        let post_resp = cookie_post(
            server.addr(),
            &cookie,
            "/api/v1/play",
            &format!(
                r#"{{"order":"random","dir_token":{}}}"#,
                JsonValue::from(bad).to_compact_string()
            ),
        );
        assert_error_envelope(&post_resp, "HTTP/1.1 403 Forbidden", "path_rejected");
        assert_eq!(shared.take_pending_command(), None);
    }

    let bad_files = [
        "CONIN$".to_string(),
        dir.join("CON.flac").to_string_lossy().into_owned(),
        r"\\.\pipe\ap_fake_pipe".to_string(),
        r"\\attacker.example\share\evil.flac".to_string(),
        dir.join("notes.txt").to_string_lossy().into_owned(),
        sub.to_string_lossy().into_owned(),
        r"C:\Windows\System32\drivers\etc\hosts".to_string(),
    ];
    for bad in &bad_files {
        let resp = cookie_post(
            server.addr(),
            &cookie,
            "/api/v1/play-file",
            &format!(
                r#"{{"file_token":{}}}"#,
                JsonValue::from(bad.as_str()).to_compact_string()
            ),
        );
        assert_error_envelope(&resp, "HTTP/1.1 403 Forbidden", "path_rejected");
        assert_eq!(shared.take_pending_command(), None);
    }

    let good_resp = bearer_req(
        server.addr(),
        "POST",
        "/api/v1/play-file",
        TEST_TOKEN,
        &format!(
            r#"{{"path":{}}}"#,
            JsonValue::from(valid_flac.to_string_lossy().into_owned()).to_compact_string()
        ),
    );
    assert!(
        good_resp.starts_with("HTTP/1.1 200 OK"),
        "got: {good_resp:?}"
    );
    assert!(matches!(
        shared.take_pending_command(),
        Some(ControlCommand::PlayFile(p)) if p.ends_with("ok.flac")
    ));

    server.shutdown();
    let _ = fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn unix_symlink_cycle_device_and_escape_are_rejected_on_browse_and_play() {
    use std::os::unix::fs::symlink;

    let dir = make_temp_music_dir("unix_sym_root");
    let outside = make_temp_music_dir("unix_sym_outside");
    let sub_target = outside.join("album");
    fs::create_dir_all(&sub_target).unwrap();

    // 1. Cyclic symlink pair inside music root.
    let loop_a = dir.join("loop_a");
    let loop_b = dir.join("loop_b");
    symlink(&loop_b, &loop_a).unwrap();
    symlink(&loop_a, &loop_b).unwrap();

    // 2. Symlink pointing at /dev/null disguised as a .flac file.
    let dev_null_flac = dir.join("dev_null.flac");
    symlink("/dev/null", &dev_null_flac).unwrap();

    // 3. Symlinked subdirectory used in a lexical parent escape attempt.
    let sublink = dir.join("sublink");
    symlink(&sub_target, &sublink).unwrap();

    let shared = SharedControl::new(dir.clone(), "Test DAC");
    shared.set_api_token(TEST_TOKEN.to_string());
    let mut server = ControlServer::start(Arc::clone(&shared), None).unwrap();
    let (cookie, _) = login_and_get_cookie(server.addr(), &shared);
    let port = server.addr().port();

    let loop_a_str = loop_a.to_string_lossy().into_owned();
    let loop_enc = url_encode(&loop_a_str);
    let browse_loop = http_request(
        server.addr(),
        &format!(
            "GET /api/v1/browse?dir={loop_enc} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nCookie: {cookie}\r\n\r\n"
        ),
    );
    assert_error_envelope(&browse_loop, "HTTP/1.1 403 Forbidden", "path_rejected");

    let play_loop = cookie_post(
        server.addr(),
        &cookie,
        "/api/v1/play",
        &format!(
            r#"{{"order":"random","dir_token":{}}}"#,
            JsonValue::from(loop_a_str.as_str()).to_compact_string()
        ),
    );
    assert_error_envelope(&play_loop, "HTTP/1.1 403 Forbidden", "path_rejected");

    let play_file_loop = cookie_post(
        server.addr(),
        &cookie,
        "/api/v1/play-file",
        &format!(
            r#"{{"file_token":{}}}"#,
            JsonValue::from(loop_a_str.as_str()).to_compact_string()
        ),
    );
    assert_error_envelope(&play_file_loop, "HTTP/1.1 403 Forbidden", "path_rejected");
    assert_eq!(shared.take_pending_command(), None);

    let dev_null_str = dev_null_flac.to_string_lossy().into_owned();
    let play_dev_null = cookie_post(
        server.addr(),
        &cookie,
        "/api/v1/play-file",
        &format!(
            r#"{{"file_token":{}}}"#,
            JsonValue::from(dev_null_str.as_str()).to_compact_string()
        ),
    );
    assert_error_envelope(&play_dev_null, "HTTP/1.1 403 Forbidden", "path_rejected");
    assert_eq!(shared.take_pending_command(), None);

    let outside_name = outside.file_name().unwrap().to_string_lossy();
    let escape_via_sublink = sublink
        .join("..")
        .join("..")
        .join(outside_name.as_ref())
        .to_string_lossy()
        .into_owned();
    let outside_str = outside.to_string_lossy().into_owned();

    for bad_dir in [escape_via_sublink.as_str(), outside_str.as_str()] {
        let enc = url_encode(bad_dir);
        let browse_resp = http_request(
            server.addr(),
            &format!(
                "GET /api/v1/browse?dir={enc} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nCookie: {cookie}\r\n\r\n"
            ),
        );
        assert_error_envelope(&browse_resp, "HTTP/1.1 403 Forbidden", "path_rejected");

        let play_resp = cookie_post(
            server.addr(),
            &cookie,
            "/api/v1/play",
            &format!(
                r#"{{"order":"sequential","dir_token":{}}}"#,
                JsonValue::from(bad_dir).to_compact_string()
            ),
        );
        assert_error_envelope(&play_resp, "HTTP/1.1 403 Forbidden", "path_rejected");
        assert_eq!(shared.take_pending_command(), None);
    }

    server.shutdown();
    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(&outside);
}

#[test]
fn slow_idle_client_does_not_block_concurrent_status_or_shutdown_and_caps_8k_headers() {
    let dir = make_temp_music_dir("concurrency_caps");
    let shared = SharedControl::new(dir.clone(), "Test DAC");
    shared.set_api_token(TEST_TOKEN.to_string());
    let probe = TcpListener::bind(("127.0.0.1", 0)).expect("bind ephemeral port");
    let dedicated_port = probe.local_addr().unwrap().port();
    drop(probe);
    let mut server = ControlServer::start(Arc::clone(&shared), Some(dedicated_port)).unwrap();
    let addr = server.addr();
    let port = addr.port();

    let mut slow_client = TcpStream::connect(addr).expect("slow connect");
    slow_client.write_all(b"G").unwrap();
    slow_client.flush().unwrap();

    let t0 = std::time::Instant::now();
    let status = bearer_req(addr, "GET", "/api/v1/status", TEST_TOKEN, "");
    assert!(status.starts_with("HTTP/1.1 200 OK"), "got: {status}");
    assert!(
        t0.elapsed() < std::time::Duration::from_millis(500),
        "concurrent request stalled behind slow client: {:?}",
        t0.elapsed()
    );

    let huge_header = "X-Pad: ".to_string() + &"a".repeat(9000);
    let resp_431 = http_request(
        addr,
        &format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{huge_header}\r\n\r\n"),
    );
    assert!(
        resp_431.starts_with("HTTP/1.1 431 Request Header Fields Too Large"),
        "expected 431 for >8KiB headers, got: {resp_431:?}"
    );

    let t_sd = std::time::Instant::now();
    server.shutdown();
    assert!(
        t_sd.elapsed() < std::time::Duration::from_secs(1),
        "shutdown stalled on slow client: {:?}",
        t_sd.elapsed()
    );
    assert!(TcpListener::bind(addr).is_ok());

    drop(slow_client);
    let _ = fs::remove_dir_all(&dir);
}

#[cfg(windows)]
#[test]
fn round_trips_unpaired_utf16_surrogate_paths_losslessly_on_windows() {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;

    let root = make_temp_music_dir("surrogate_roundtrip");

    let mut sub_units: Vec<u16> = "Album_".encode_utf16().collect();
    sub_units.push(0xD800);
    let sub_name = OsString::from_wide(&sub_units);
    let sub_dir = root.join(&sub_name);
    fs::create_dir_all(&sub_dir).expect("NTFS should allow unpaired UTF-16 surrogate dir name");

    let mut file_units: Vec<u16> = "Track_".encode_utf16().collect();
    file_units.push(0xD800);
    file_units.extend(".flac".encode_utf16());
    let file_name = OsString::from_wide(&file_units);
    let flac_path = sub_dir.join(&file_name);
    fs::write(&flac_path, b"").expect("NTFS should allow unpaired UTF-16 surrogate file name");

    let shared = SharedControl::new(root.clone(), "Test DAC");
    shared.set_api_token(TEST_TOKEN.to_string());
    let mut server = ControlServer::start(Arc::clone(&shared), None).unwrap();
    let (cookie, _) = login_and_get_cookie(server.addr(), &shared);
    let port = server.addr().port();

    let root_resp = http_request(
        server.addr(),
        &format!(
            "GET /api/v1/browse HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nCookie: {cookie}\r\n\r\n"
        ),
    );
    let root_json = parse_json_body(&root_resp);
    let sub_token = root_json
        .get("subdirs")
        .and_then(JsonValue::as_array)
        .and_then(|arr| arr.first())
        .and_then(|d| d.get("token"))
        .and_then(JsonValue::as_str)
        .unwrap()
        .to_string();
    assert!(
        sub_token.starts_with("ap-os-u16:"),
        "expected lossless UTF-16 token, got {sub_token}"
    );

    let sub_resp = http_request(
        server.addr(),
        &format!(
            "GET /api/v1/browse?dir={} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nCookie: {cookie}\r\n\r\n",
            url_encode(&sub_token)
        ),
    );
    let sub_json = parse_json_body(&sub_resp);
    let file_token = sub_json
        .get("files")
        .and_then(JsonValue::as_array)
        .and_then(|arr| arr.first())
        .and_then(|f| f.get("token"))
        .and_then(JsonValue::as_str)
        .unwrap()
        .to_string();
    assert!(file_token.starts_with("ap-os-u16:"));

    let play_resp = cookie_post(
        server.addr(),
        &cookie,
        "/api/v1/play-file",
        &format!(
            r#"{{"file_token":{}}}"#,
            JsonValue::from(file_token).to_compact_string()
        ),
    );
    assert!(
        play_resp.starts_with("HTTP/1.1 200 OK"),
        "expected 200 for surrogate play-file, got: {play_resp}"
    );
    assert_eq!(
        shared.take_pending_command(),
        Some(ControlCommand::PlayFile(flac_path.clone())),
        "decoded PlayFile path must match exact OS path with unpaired UTF-16 surrogate"
    );

    server.shutdown();
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn browser_listing_uses_natural_order_and_skips_hidden_and_appledouble_entries() {
    let root = make_temp_music_dir("browser_natural_hidden");
    fs::create_dir_all(root.join("Zappa")).unwrap();
    fs::create_dir_all(root.join("abba")).unwrap();
    fs::create_dir_all(root.join("Disc 10")).unwrap();
    fs::create_dir_all(root.join("Disc 2")).unwrap();
    fs::create_dir_all(root.join("...And Justice for All")).unwrap();
    fs::create_dir_all(root.join(".Trash")).unwrap();
    fs::create_dir_all(root.join("$RECYCLE.BIN")).unwrap();
    fs::create_dir_all(root.join("System Volume Information")).unwrap();

    fs::write(root.join("10.flac"), b"").unwrap();
    fs::write(root.join("1.flac"), b"").unwrap();
    fs::write(root.join("2.flac"), b"").unwrap();
    fs::write(root.join("._01.flac"), b"").unwrap();
    fs::write(root.join(".DS_Store"), b"").unwrap();

    #[cfg(windows)]
    {
        let hidden = root.join("win_hidden.flac");
        fs::write(&hidden, b"").unwrap();
        let st = std::process::Command::new("attrib")
            .args(["+H", &hidden.to_string_lossy()])
            .status()
            .expect("attrib +H failed");
        assert!(st.success());
    }

    let listing = audiophile_player_control::browser::list_folder_entries_in_root(&root, &root);
    assert!(listing.error.is_none());
    let dir_names: Vec<_> = listing
        .subdirs
        .iter()
        .map(|p| p.file_name().unwrap().to_string_lossy().to_string())
        .collect();
    let flac_names: Vec<_> = listing
        .flac_files
        .iter()
        .map(|p| p.file_name().unwrap().to_string_lossy().to_string())
        .collect();

    assert_eq!(
        dir_names,
        vec![
            "...And Justice for All",
            "abba",
            "Disc 2",
            "Disc 10",
            "Zappa"
        ]
    );
    assert_eq!(flac_names, vec!["1.flac", "2.flac", "10.flac"]);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn trusted_unc_music_root_allows_own_share_and_blocks_foreign_unc() {
    #[cfg(windows)]
    {
        use audiophile_player_control::security::{
            validate_local_path_syntax, validate_path_syntax_for_root, validate_path_within_root,
        };
        use std::path::Path;

        let err_dos = validate_local_path_syntax(&PathBuf::from("C:\\Music").join("CON.flac"))
            .expect_err("CON.flac must be rejected as reserved DOS name");
        assert!(err_dos.contains("reserved Windows device name"));
        let err_unc = validate_local_path_syntax(Path::new(r"\\attacker\share\a.flac"))
            .expect_err("UNC must be rejected for local root");
        assert!(err_unc.contains("UNC"));
        let err_escape =
            validate_local_path_syntax(&PathBuf::from("C:\\").join("..").join("outside"))
                .expect_err("escaping above root must be rejected");
        assert!(err_escape.contains("escapes filesystem root"));

        let unc_root = Path::new(r"\\NAS\Music");
        let sub_ok = validate_path_within_root(Path::new(r"\\nas\music\Artist\Album"), unc_root)
            .expect("subfolder under configured UNC root must be allowed");
        assert!(
            sub_ok
                .to_string_lossy()
                .to_ascii_lowercase()
                .contains("artist")
        );

        let err_foreign = validate_path_within_root(Path::new(r"\\Evil\Share\Album"), unc_root)
            .expect_err("foreign UNC share must remain blocked");
        assert!(err_foreign.contains("UNC"));

        let err_same_srv_other_share =
            validate_path_within_root(Path::new(r"\\NAS\Private\Secrets"), unc_root)
                .expect_err("different share on same NAS must remain blocked");
        assert!(
            err_same_srv_other_share.contains("UNC")
                || err_same_srv_other_share.contains("outside")
        );

        let err_dev =
            validate_path_syntax_for_root(Path::new(r"\\.\pipe\foo"), Some(("nas", "music")))
                .expect_err("Win32 device namespace must stay blocked");
        assert!(err_dev.contains("UNC") || err_dev.contains("device"));

        let err_dos_unc = validate_path_within_root(Path::new(r"\\NAS\Music\CON.flac"), unc_root)
            .expect_err("reserved DOS name inside UNC root must still be blocked");
        assert!(err_dos_unc.contains("reserved Windows device name"));
    }
}

#[test]
fn anti_clickjacking_headers_and_sec_fetch_dest_block_framing() {
    let dir = make_temp_music_dir("clickjacking_sec");
    let shared = SharedControl::new(dir.clone(), "Test DAC");
    let mut server = ControlServer::start(Arc::clone(&shared), None).unwrap();
    let port = server.addr().port();

    let resp = http_request(
        server.addr(),
        &format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
    );
    assert!(resp.starts_with("HTTP/1.1 200 OK"));
    assert!(resp.contains("X-Frame-Options: DENY\r\n"));
    assert!(resp.contains(STRICT_CSP));
    assert!(resp.contains("X-Content-Type-Options: nosniff\r\n"));

    for dest in ["iframe", "frame", "object", "embed"] {
        let framed = http_request(
            server.addr(),
            &format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nSec-Fetch-Dest: {dest}\r\n\r\n"),
        );
        assert!(
            framed.starts_with("HTTP/1.1 403 Forbidden"),
            "expected 403 for Sec-Fetch-Dest: {dest}, got {framed:?}"
        );
    }

    server.shutdown();
    let _ = fs::remove_dir_all(&dir);
}

#[cfg(windows)]
#[test]
fn reparse_tag_detector_identifies_ntfs_junctions_and_rejects_cyclic_link_chains() {
    use audiophile_player_control::security::validate_path_within_root;
    use audiophile_player_source::library::is_symlink_or_mount_point;

    let root = make_temp_music_dir("reparse_tag_check");
    let target = make_temp_music_dir("reparse_tag_target");
    let junction = root.join("MountPoint");
    let st = std::process::Command::new("cmd")
        .args([
            "/C",
            "mklink",
            "/J",
            &junction.to_string_lossy(),
            &target.to_string_lossy(),
        ])
        .status()
        .expect("mklink /J failed");
    assert!(st.success());

    let root_meta = fs::symlink_metadata(&root).unwrap();
    let junc_meta = fs::symlink_metadata(&junction).unwrap();
    assert!(!is_symlink_or_mount_point(&root_meta));
    assert!(is_symlink_or_mount_point(&junc_meta));
    assert!(validate_path_within_root(&junction, &root).is_ok());

    let cyc_dir = make_temp_music_dir("reparse_cycle_check");
    let j1 = cyc_dir.join("J1");
    let j2 = cyc_dir.join("J2");
    let s1 = std::process::Command::new("cmd")
        .args([
            "/C",
            "mklink",
            "/J",
            &j1.to_string_lossy(),
            &j2.to_string_lossy(),
        ])
        .status()
        .unwrap();
    let s2 = std::process::Command::new("cmd")
        .args([
            "/C",
            "mklink",
            "/J",
            &j2.to_string_lossy(),
            &j1.to_string_lossy(),
        ])
        .status()
        .unwrap();
    assert!(s1.success() && s2.success());
    let err = validate_path_within_root(&j1, &cyc_dir)
        .expect_err("cyclic junction chain must exceed hop limit and be rejected");
    assert!(err.contains("exceeded"), "unexpected err: {err}");

    let _ = fs::remove_dir(&junction);
    let _ = fs::remove_dir(&j1);
    let _ = fs::remove_dir(&j2);
    let _ = fs::remove_dir_all(&root);
    let _ = fs::remove_dir_all(&target);
    let _ = fs::remove_dir_all(&cyc_dir);
}

#[cfg(windows)]
#[test]
fn pause_and_next_never_touch_filesystem_and_stalled_root_returns_busy_without_starving_local() {
    use audiophile_player_control::server::{
        MAX_FS_HELPERS_PER_ROOT, fs_volume_key, run_fs_op_bounded_for_key,
    };
    use std::sync::{Arc as StdArc, Condvar, Mutex};
    use std::time::{Duration, Instant};

    let stalled_root = PathBuf::from(r"\\192.0.2.99\StalledShare");
    let stalled_key = fs_volume_key(&stalled_root);
    let local_dir = make_temp_music_dir("local_unstarved");
    assert_ne!(stalled_key, fs_volume_key(&local_dir));

    let release = StdArc::new((Mutex::new(false), Condvar::new()));
    for _ in 0..MAX_FS_HELPERS_PER_ROOT {
        let rel = StdArc::clone(&release);
        let res = run_fs_op_bounded_for_key(&stalled_key, Duration::from_millis(15), move || {
            let (lock, cv) = &*rel;
            let mut done = lock.lock().unwrap();
            while !*done {
                let (g, _) = cv.wait_timeout(done, Duration::from_secs(5)).unwrap();
                done = g;
            }
        });
        assert!(res.is_err());
    }

    // Local drive remains completely unstarved.
    let local_shared = SharedControl::new(local_dir.clone(), "Test DAC");
    local_shared.set_api_token(TEST_TOKEN.to_string());
    let mut local_server = ControlServer::start(Arc::clone(&local_shared), None).unwrap();
    let local_resp = bearer_req(local_server.addr(), "GET", "/api/v1/browse", TEST_TOKEN, "");
    assert!(
        local_resp.starts_with("HTTP/1.1 200 OK"),
        "got: {local_resp:?}"
    );
    local_server.shutdown();

    // Saturated stalled root returns structured 504 busy on browse/play, while pause/next stay instant.
    let stalled_shared = SharedControl::new(stalled_root.clone(), "Test DAC");
    stalled_shared.set_api_token(TEST_TOKEN.to_string());
    let mut stalled_server = ControlServer::start(Arc::clone(&stalled_shared), None).unwrap();

    for (endpoint, expected_cmd) in [
        ("/api/v1/pause", ControlCommand::Pause),
        ("/api/v1/next", ControlCommand::Next),
    ] {
        let t0 = Instant::now();
        let resp = bearer_req(stalled_server.addr(), "POST", endpoint, TEST_TOKEN, "");
        assert!(resp.starts_with("HTTP/1.1 200 OK"));
        assert!(
            t0.elapsed() < Duration::from_millis(500),
            "{endpoint} must NOT block on filesystem I/O"
        );
        assert_eq!(stalled_shared.take_pending_command(), Some(expected_cmd));
    }

    let browse_busy = bearer_req(
        stalled_server.addr(),
        "GET",
        "/api/v1/browse",
        TEST_TOKEN,
        "",
    );
    assert_error_envelope(&browse_busy, "HTTP/1.1 504 Gateway Timeout", "busy");

    let play_busy = bearer_req(
        stalled_server.addr(),
        "POST",
        "/api/v1/play",
        TEST_TOKEN,
        r#"{"order":"random"}"#,
    );
    assert_error_envelope(&play_busy, "HTTP/1.1 504 Gateway Timeout", "busy");

    stalled_server.shutdown();

    let (lock, cv) = &*release;
    *lock.lock().unwrap() = true;
    cv.notify_all();
    let _ = fs::remove_dir_all(&local_dir);
}

#[test]
fn api_v1_requires_auth_and_supports_deferred_shutdown_and_strict_body_limits() {
    let dir = make_temp_music_dir("api_v1_auth");
    fs::write(dir.join("track01.flac"), b"").unwrap();

    let shared = SharedControl::new(dir.clone(), "Test DAC");
    shared.set_api_token(TEST_TOKEN.to_string());
    shared.set_effective_options(JsonValue::obj(vec![
        ("ultimate", JsonValue::from(true)),
        ("device", JsonValue::from("Test DAC")),
    ]));
    let shutdown_fired = Arc::new(AtomicBool::new(false));
    let sf = Arc::clone(&shutdown_fired);
    shared.attach_shutdown_callback(Arc::new(move || {
        sf.store(true, Ordering::SeqCst);
    }));

    let mut server = ControlServer::start(Arc::clone(&shared), None).unwrap();
    let addr = server.addr();
    let port = addr.port();

    assert_error_envelope(
        &http_request(
            addr,
            &format!("GET /api/v1/status HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
        ),
        "HTTP/1.1 401 Unauthorized",
        "unauthorized",
    );
    assert_error_envelope(
        &bearer_req(addr, "GET", "/api/v1/status", "wrongtoken", ""),
        "HTTP/1.1 401 Unauthorized",
        "unauthorized",
    );

    shared.set_playing(
        PlayModeLabel::Random,
        "track01.flac".to_string(),
        "16/44100 Hz -> 352800 Hz f64".to_string(),
    );
    let deferred = bearer_req(
        addr,
        "POST",
        "/api/v1/shutdown?when=after_track",
        TEST_TOKEN,
        "",
    );
    assert!(deferred.starts_with("HTTP/1.1 202 Accepted"));
    let djson = parse_json_body(&deferred);
    assert_eq!(
        djson.get("schema").and_then(JsonValue::as_str),
        Some("ap.action/1")
    );
    assert_eq!(
        djson.get("immediate").and_then(JsonValue::as_bool),
        Some(false)
    );
    assert!(shared.is_shutdown_after_track());
    assert!(!shutdown_fired.load(Ordering::SeqCst));

    let now_resp = bearer_req(addr, "POST", "/api/v1/shutdown?when=now", TEST_TOKEN, "");
    assert!(now_resp.starts_with("HTTP/1.1 202 Accepted"));
    assert!(shutdown_fired.load(Ordering::SeqCst));

    let chunked_resp = http_request(
        addr,
        &format!(
            "POST /api/v1/play HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {TEST_TOKEN}\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n{{}}\r\n0\r\n\r\n"
        ),
    );
    assert_error_envelope(
        &chunked_resp,
        "HTTP/1.1 501 Not Implemented",
        "not_implemented",
    );
    assert_eq!(shared.take_pending_command(), None);

    {
        let mut s = TcpStream::connect(addr).unwrap();
        let req = format!(
            "POST /api/v1/play HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {TEST_TOKEN}\r\nContent-Length: 50\r\n\r\n{{\"a\":"
        );
        s.write_all(req.as_bytes()).unwrap();
        let _ = s.shutdown(std::net::Shutdown::Write);
        let mut resp = String::new();
        let _ = s.read_to_string(&mut resp);
        assert_error_envelope(&resp, "HTTP/1.1 400 Bad Request", "bad_request");
        assert_eq!(shared.take_pending_command(), None);
    }

    server.shutdown();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn sse_events_require_auth_push_state_changes_cap_slots_and_exit_cleanly_on_shutdown() {
    use audiophile_player_control::server::MAX_CONCURRENT_SSE;
    use std::io::{BufRead, BufReader};
    use std::time::{Duration, Instant};

    fn read_sse_headers(reader: &mut BufReader<TcpStream>) -> String {
        let mut headers = String::new();
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line).expect("read SSE header line");
            assert!(n > 0, "EOF before SSE header end; got so far: {headers:?}");
            headers.push_str(&line);
            if line == "\r\n" || line == "\n" {
                break;
            }
        }
        headers
    }

    fn read_sse_event(
        reader: &mut BufReader<TcpStream>,
    ) -> (Option<u64>, Option<String>, JsonValue) {
        let mut id = None;
        let mut event = None;
        let mut data = String::new();
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line).expect("read SSE frame line");
            assert!(n > 0, "EOF before SSE event completed");
            let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
            if trimmed.is_empty() {
                if event.is_some() || !data.is_empty() {
                    let parsed = JsonValue::parse(&data)
                        .unwrap_or_else(|e| panic!("invalid SSE JSON ({e}): {data:?}"));
                    return (id, event, parsed);
                }
                continue;
            }
            if trimmed.starts_with(':') {
                continue;
            }
            if let Some(v) = trimmed.strip_prefix("id:") {
                id = v.trim().parse::<u64>().ok();
            } else if let Some(v) = trimmed.strip_prefix("event:") {
                event = Some(v.trim().to_string());
            } else if let Some(v) = trimmed.strip_prefix("data:") {
                if !data.is_empty() {
                    data.push('\n');
                }
                data.push_str(v.trim_start());
            }
        }
    }

    fn open_sse_stream(
        addr: std::net::SocketAddr,
        auth_header: &str,
    ) -> (BufReader<TcpStream>, String) {
        let port = addr.port();
        let mut stream = TcpStream::connect(addr).expect("connect SSE");
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let req = format!(
            "GET /api/v1/events HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{auth_header}\r\n\r\n"
        );
        stream.write_all(req.as_bytes()).unwrap();
        stream.flush().unwrap();
        let mut reader = BufReader::new(stream);
        let headers = read_sse_headers(&mut reader);
        (reader, headers)
    }

    let dir = make_temp_music_dir("sse_events");
    let shared = SharedControl::new(dir.clone(), "SSE Test DAC");
    shared.set_api_token(TEST_TOKEN.to_string());
    let mut server = ControlServer::start(Arc::clone(&shared), None).unwrap();
    let addr = server.addr();
    let port = addr.port();

    // 1. Unauthenticated and cross-site SSE requests are rejected.
    assert_error_envelope(
        &http_request(
            addr,
            &format!("GET /api/v1/events HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
        ),
        "HTTP/1.1 401 Unauthorized",
        "unauthorized",
    );
    assert_error_envelope(
        &http_request(
            addr,
            &format!(
                "GET /api/v1/events HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {TEST_TOKEN}\r\nSec-Fetch-Site: cross-site\r\n\r\n"
            ),
        ),
        "HTTP/1.1 403 Forbidden",
        "forbidden",
    );

    // 2. Cookie-authenticated SSE streams headers and initial ap.status/1 snapshot.
    let (cookie, _) = login_and_get_cookie(addr, &shared);
    let (mut cookie_reader, headers) = open_sse_stream(addr, &format!("Cookie: {cookie}"));
    assert!(
        headers.starts_with("HTTP/1.1 200 OK"),
        "expected 200 OK for SSE, got: {headers:?}"
    );
    assert!(headers.contains("Content-Type: text/event-stream; charset=utf-8"));
    assert!(headers.contains("Cache-Control: no-cache, no-store"));
    assert!(headers.contains("X-Accel-Buffering: no"));
    assert!(headers.contains("Content-Security-Policy: frame-ancestors 'none'"));

    let (id0, ev0, data0) = read_sse_event(&mut cookie_reader);
    assert_eq!(ev0.as_deref(), Some("status"));
    assert_eq!(
        data0.get("schema").and_then(JsonValue::as_str),
        Some("ap.status/1")
    );
    assert_eq!(
        data0.get("is_playing").and_then(JsonValue::as_bool),
        Some(false)
    );

    // 3. State transitions push immediately with monotonic event IDs.
    let t_push = Instant::now();
    shared.set_playing_with_timing(
        PlayModeLabel::Random,
        "sse_track.flac".to_string(),
        "24/96 -> 384".to_string(),
        None,
        None,
        None,
        5.0,
        Some(180.0),
    );
    let (id1, ev1, data1) = read_sse_event(&mut cookie_reader);
    assert!(
        t_push.elapsed() < Duration::from_millis(750),
        "SSE push took too long: {:?}",
        t_push.elapsed()
    );
    assert_eq!(ev1.as_deref(), Some("status"));
    assert!(id1.unwrap() > id0.unwrap());
    assert_eq!(
        data1.get("is_playing").and_then(JsonValue::as_bool),
        Some(true)
    );
    assert_eq!(
        data1.get("current_track").and_then(JsonValue::as_str),
        Some("sse_track.flac")
    );
    assert_eq!(
        data1.get("duration_s").and_then(JsonValue::as_f64),
        Some(180.0)
    );

    shared.set_paused("Paused by test");
    let (id2, ev2, data2) = read_sse_event(&mut cookie_reader);
    assert_eq!(ev2.as_deref(), Some("status"));
    assert!(id2.unwrap() > id1.unwrap());
    assert_eq!(
        data2.get("is_playing").and_then(JsonValue::as_bool),
        Some(false)
    );

    // 4. Cap concurrent SSE streams at MAX_CONCURRENT_SSE without starving normal API routes.
    let mut streams = vec![cookie_reader];
    for _ in 1..MAX_CONCURRENT_SSE {
        let (mut r, h) = open_sse_stream(addr, &format!("Authorization: Bearer {TEST_TOKEN}"));
        assert!(h.starts_with("HTTP/1.1 200 OK"), "slot open failed: {h:?}");
        let _ = read_sse_event(&mut r);
        streams.push(r);
    }
    let overflow = bearer_req(addr, "GET", "/api/v1/events", TEST_TOKEN, "");
    assert_error_envelope(&overflow, "HTTP/1.1 503 Service Unavailable", "busy");

    // Normal status & pause remain responsive with all SSE slots saturated.
    let status = bearer_req(addr, "GET", "/api/v1/status", TEST_TOKEN, "");
    assert!(status.starts_with("HTTP/1.1 200 OK"));
    let pause = bearer_req(addr, "POST", "/api/v1/pause", TEST_TOKEN, "");
    assert!(pause.starts_with("HTTP/1.1 200 OK"));

    // 5. Server shutdown wakes all blocked SSE workers promptly.
    let t_stop = Instant::now();
    server.shutdown();
    assert!(
        t_stop.elapsed() < Duration::from_secs(1),
        "ControlServer::shutdown waited too long with open SSE streams: {:?}",
        t_stop.elapsed()
    );
    drop(streams);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn previous_and_seek_endpoints_validate_auth_csrf_bounds_and_playing_state() {
    let dir = make_temp_music_dir("previous_and_seek");
    let shared = SharedControl::new(dir.clone(), "Test DAC");
    shared.set_api_token(TEST_TOKEN.to_string());
    let stop_flag = Arc::new(AtomicBool::new(false));
    shared.attach_sink_stop_flag(Arc::clone(&stop_flag));

    let mut server = ControlServer::start(Arc::clone(&shared), None).unwrap();
    let addr = server.addr();
    let port = addr.port();
    let (cookie, _) = login_and_get_cookie(addr, &shared);

    // 1. Auth & CSRF checks.
    assert_error_envelope(
        &http_request(
            addr,
            &format!(
                "POST /api/v1/previous HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: 0\r\n\r\n"
            ),
        ),
        "HTTP/1.1 401 Unauthorized",
        "unauthorized",
    );
    assert_error_envelope(
        &http_request(
            addr,
            &format!(
                "POST /api/v1/seek HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: 17\r\n\r\n{{\"position_s\":10}}"
            ),
        ),
        "HTTP/1.1 401 Unauthorized",
        "unauthorized",
    );
    assert_error_envelope(
        &http_request(
            addr,
            &format!(
                "POST /api/v1/seek HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nCookie: {cookie}\r\nOrigin: https://evil.example\r\nContent-Length: 17\r\n\r\n{{\"position_s\":10}}"
            ),
        ),
        "HTTP/1.1 403 Forbidden",
        "forbidden",
    );

    // 2. Previous works over cookie and Bearer, trips stop_flag.
    stop_flag.store(false, Ordering::SeqCst);
    let prev_cookie = cookie_post(addr, &cookie, "/api/v1/previous", "");
    assert!(
        prev_cookie.starts_with("HTTP/1.1 200 OK"),
        "got: {prev_cookie}"
    );
    let prev_json = parse_json_body(&prev_cookie);
    assert_eq!(
        prev_json.get("schema").and_then(JsonValue::as_str),
        Some("ap.action/1")
    );
    assert_eq!(
        prev_json.get("action").and_then(JsonValue::as_str),
        Some("previous")
    );
    assert_eq!(
        shared.take_pending_command(),
        Some(ControlCommand::Previous)
    );
    assert!(stop_flag.load(Ordering::SeqCst));

    // 3. Seek while paused returns 409 Conflict (not_playing).
    let paused_seek = bearer_req(
        addr,
        "POST",
        "/api/v1/seek",
        TEST_TOKEN,
        r#"{"position_s":15}"#,
    );
    assert_error_envelope(&paused_seek, "HTTP/1.1 409 Conflict", "not_playing");
    assert_eq!(shared.take_pending_command(), None);

    // 4. Seek while playing validates bounds and clamps to track duration.
    shared.set_playing_with_timing(
        PlayModeLabel::Sequential,
        "track.flac".to_string(),
        "16/44100 Hz -> 352800 Hz f64".to_string(),
        None,
        None,
        None,
        0.0,
        Some(120.0),
    );
    for bad_body in [
        "",
        "{bad",
        "{}",
        r#"{"position_s":"10"}"#,
        r#"{"position_s":-1}"#,
        r#"{"position_s":9999999}"#,
    ] {
        let resp = bearer_req(addr, "POST", "/api/v1/seek", TEST_TOKEN, bad_body);
        assert_error_envelope(&resp, "HTTP/1.1 400 Bad Request", "bad_request");
        assert_eq!(shared.take_pending_command(), None);
    }

    stop_flag.store(false, Ordering::SeqCst);
    let ok_seek = cookie_post(addr, &cookie, "/api/v1/seek", r#"{"position_s":42.1256}"#);
    assert!(ok_seek.starts_with("HTTP/1.1 200 OK"), "got: {ok_seek}");
    let ok_json = parse_json_body(&ok_seek);
    assert_eq!(
        ok_json.get("action").and_then(JsonValue::as_str),
        Some("seek")
    );
    assert_eq!(
        ok_json.get("position_s").and_then(JsonValue::as_f64),
        Some(42.126)
    );
    assert_eq!(
        shared.take_pending_command(),
        Some(ControlCommand::SeekMs(42_126))
    );
    assert!(stop_flag.load(Ordering::SeqCst));

    let clamped_seek = bearer_req(
        addr,
        "POST",
        "/api/v1/seek",
        TEST_TOKEN,
        r#"{"position_s":999}"#,
    );
    assert!(
        clamped_seek.starts_with("HTTP/1.1 200 OK"),
        "got: {clamped_seek}"
    );
    let clamped_json = parse_json_body(&clamped_seek);
    assert_eq!(
        clamped_json.get("position_s").and_then(JsonValue::as_f64),
        Some(120.0)
    );
    assert_eq!(
        shared.take_pending_command(),
        Some(ControlCommand::SeekMs(120_000))
    );

    server.shutdown();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn openapi_spec_is_valid_json_in_sync_with_docs_and_covers_all_api_v1_routes() {
    let dir = make_temp_music_dir("openapi_spec");
    let shared = SharedControl::new(dir.clone(), "Test DAC");
    shared.set_api_token(TEST_TOKEN.to_string());
    let mut server = ControlServer::start(Arc::clone(&shared), None).unwrap();
    let addr = server.addr();
    let port = addr.port();

    // 1. Endpoint stays behind authentication like every other /api/v1/* route.
    assert_error_envelope(
        &http_request(
            addr,
            &format!("GET /api/v1/openapi.json HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
        ),
        "HTTP/1.1 401 Unauthorized",
        "unauthorized",
    );

    // 2. Authenticated GET returns valid OpenAPI 3.1 JSON matching docs/openapi.json.
    let resp = bearer_req(addr, "GET", "/api/v1/openapi.json", TEST_TOKEN, "");
    assert!(resp.starts_with("HTTP/1.1 200 OK"), "got: {resp}");
    let body = resp.split_once("\r\n\r\n").unwrap().1;
    let spec = JsonValue::parse(body).expect("openapi.json must be valid JSON");
    assert_eq!(
        spec.get("openapi").and_then(JsonValue::as_str),
        Some("3.1.0")
    );

    let docs_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("docs")
        .join("openapi.json");
    let docs_raw = fs::read_to_string(&docs_path).expect("docs/openapi.json must exist");
    let normalize = |s: &str| s.replace("\r\n", "\n");
    assert_eq!(
        normalize(body),
        normalize(&docs_raw),
        "crates/audiophile-player-control/assets/openapi.json and docs/openapi.json drifted out of sync"
    );

    // 3. Every /api/v1 route handled by server.rs is documented in openapi.json paths.
    let paths = spec
        .get("paths")
        .expect("openapi.json missing paths object");
    for (route, method) in [
        ("/api/v1/status", "get"),
        ("/api/v1/events", "get"),
        ("/api/v1/browse", "get"),
        ("/api/v1/openapi.json", "get"),
        ("/api/v1/play", "post"),
        ("/api/v1/play-file", "post"),
        ("/api/v1/pause", "post"),
        ("/api/v1/resume", "post"),
        ("/api/v1/next", "post"),
        ("/api/v1/previous", "post"),
        ("/api/v1/seek", "post"),
        ("/api/v1/login-nonce", "post"),
        ("/api/v1/devices", "get"),
        ("/api/v1/folders", "get"),
        ("/api/v1/settings", "get"),
        ("/api/v1/settings", "post"),
        ("/api/v1/engine/restart", "post"),
        ("/api/v1/shutdown", "post"),
    ] {
        let item = paths
            .get(route)
            .unwrap_or_else(|| panic!("openapi.json missing path {route}"));
        let op = item
            .get(method)
            .unwrap_or_else(|| panic!("openapi.json missing {method} on {route}"));
        assert!(
            op.get("operationId").and_then(JsonValue::as_str).is_some(),
            "{method} {route} missing operationId"
        );
        assert!(
            op.get("responses").is_some(),
            "{method} {route} missing responses"
        );
    }

    // Also guard against newly added route arms in handle_api_v1() missing from openapi.json.
    let server_rs =
        fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/server.rs"))
            .expect("read server.rs");
    for line in server_rs.lines() {
        let trimmed = line.trim();
        if (trimmed.starts_with("(\"GET\",") || trimmed.starts_with("(\"POST\","))
            && trimmed.contains("\"/api/v1/")
        {
            let mut rest = trimmed;
            while let Some(idx) = rest.find("\"/api/v1/") {
                let after = &rest[idx + 1..];
                let end = after.find('"').unwrap();
                let route = &after[..end];
                assert!(
                    paths.get(route).is_some(),
                    "route '{route}' in server.rs is missing from openapi.json"
                );
                rest = &after[end + 1..];
            }
        }
    }

    server.shutdown();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn shutdown_rejects_malformed_json_and_non_string_when() {
    let dir = make_temp_music_dir("shutdown_bad_json");
    let shared = SharedControl::new(dir.clone(), "Test DAC");
    shared.set_api_token(TEST_TOKEN.to_string());
    let mut server = ControlServer::start(Arc::clone(&shared), None).unwrap();
    let addr = server.addr();

    // Truncated JSON, non-string `when`, and non-object JSON must all return 400 and NEVER shut down.
    for bad_body in [
        r#"{"when":"after_track""#,
        r#"{"when":1}"#,
        r#"{"when":true}"#,
        r#"["after_track"]"#,
    ] {
        let resp = bearer_req(addr, "POST", "/api/v1/shutdown", TEST_TOKEN, bad_body);
        assert_error_envelope(&resp, "HTTP/1.1 400 Bad Request", "bad_request");
        assert!(
            !shared.is_shutdown() && !shared.is_shutdown_after_track(),
            "malformed shutdown body {bad_body:?} must not trigger shutdown"
        );
    }

    // Valid JSON `{"when":"after_track"}` is accepted without immediate shutdown while playing.
    shared.set_playing(
        audiophile_player_control::state::PlayModeLabel::Random,
        "Track A".to_string(),
        "24/96".to_string(),
    );
    let ok_resp = bearer_req(
        addr,
        "POST",
        "/api/v1/shutdown",
        TEST_TOKEN,
        r#"{"when":"after_track"}"#,
    );
    assert!(
        ok_resp.starts_with("HTTP/1.1 202 Accepted"),
        "got: {ok_resp}"
    );
    let json = parse_json_body(&ok_resp);
    assert_eq!(
        json.get("when").and_then(JsonValue::as_str),
        Some("after_track")
    );
    assert_eq!(
        json.get("immediate").and_then(JsonValue::as_bool),
        Some(false)
    );
    assert!(shared.is_shutdown_after_track());
    assert!(!shared.is_shutdown());

    server.shutdown();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn seek_does_not_discard_queued_pause_or_play_command() {
    let dir = make_temp_music_dir("seek_vs_pause");
    let shared = SharedControl::new(dir.clone(), "Test DAC");
    shared.set_api_token(TEST_TOKEN.to_string());
    shared.set_playing(
        audiophile_player_control::state::PlayModeLabel::Random,
        "Track A".to_string(),
        "24/96".to_string(),
    );
    let mut server = ControlServer::start(Arc::clone(&shared), None).unwrap();
    let addr = server.addr();

    // Queue Pause, then issue POST /api/v1/seek before the engine drains Pause: must return 409
    // and keep Pause intact!
    let pause_resp = bearer_req(addr, "POST", "/api/v1/pause", TEST_TOKEN, "");
    assert!(pause_resp.starts_with("HTTP/1.1 200 OK"));
    let seek_resp = bearer_req(
        addr,
        "POST",
        "/api/v1/seek",
        TEST_TOKEN,
        r#"{"position_s":12.5}"#,
    );
    assert_error_envelope(&seek_resp, "HTTP/1.1 409 Conflict", "not_playing");
    assert_eq!(shared.take_pending_command(), Some(ControlCommand::Pause));

    // Also verify SharedControl::submit_command itself never discards a queued Pause or PlayFile.
    shared.submit_command(ControlCommand::PlayFile(dir.join("01.flac")));
    shared.submit_command(ControlCommand::SeekMs(5_000));
    assert_eq!(
        shared.take_pending_command(),
        Some(ControlCommand::PlayFile(dir.join("01.flac")))
    );
    assert_eq!(shared.take_pending_command(), None);

    server.shutdown();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn evicted_session_closes_open_sse_stream() {
    let dir = make_temp_music_dir("sse_evict");
    let shared = SharedControl::new(dir.clone(), "Test DAC");
    shared.set_api_token(TEST_TOKEN.to_string());
    let mut server = ControlServer::start(Arc::clone(&shared), None).unwrap();
    let addr = server.addr();
    let port = addr.port();
    let (cookie1, _) = login_and_get_cookie(addr, &shared);

    // Open an SSE stream using session 1.
    let mut sse_stream = TcpStream::connect(addr).unwrap();
    sse_stream
        .set_read_timeout(Some(std::time::Duration::from_secs(3)))
        .unwrap();
    let req = format!(
        "GET /api/v1/events HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nCookie: {cookie1}\r\nAccept: text/event-stream\r\n\r\n"
    );
    sse_stream.write_all(req.as_bytes()).unwrap();
    let mut buf = [0u8; 4096];
    let n = sse_stream.read(&mut buf).unwrap();
    let initial = String::from_utf8_lossy(&buf[..n]);
    assert!(
        initial.starts_with("HTTP/1.1 200 OK"),
        "expected SSE 200 OK, got: {initial}"
    );

    // Mint 16 fresh sessions to evict session 1 (MAX_ACTIVE_SESSIONS = 16).
    for _ in 0..16 {
        let nonce = shared.issue_login_nonce().unwrap();
        let _ = shared
            .consume_login_nonce_and_create_session(&nonce)
            .unwrap();
    }

    // The server must close the SSE socket promptly once session 1 is evicted.
    let mut drained = Vec::new();
    let read_res = sse_stream.read_to_end(&mut drained);
    assert!(
        read_res.is_ok(),
        "SSE stream authenticated by evicted session must close cleanly, got: {read_res:?}"
    );

    server.shutdown();
    let _ = fs::remove_dir_all(&dir);
}

fn resolve_json_pointer<'a>(root: &'a JsonValue, ptr: &str) -> &'a JsonValue {
    let rel = ptr
        .strip_prefix("#/")
        .unwrap_or_else(|| panic!("unsupported $ref pointer: {ptr}"));
    let mut cur = root;
    for seg in rel.split('/') {
        cur = cur
            .get(seg)
            .unwrap_or_else(|| panic!("unresolved $ref segment '{seg}' in {ptr}"));
    }
    cur
}

fn json_value_matches_type(val: &JsonValue, ty: &str) -> bool {
    match ty {
        "null" => val.is_null(),
        "boolean" => val.as_bool().is_some(),
        "integer" => val.as_i64().is_some(),
        "number" => val.as_f64().is_some(),
        "string" => val.as_str().is_some(),
        "array" => val.as_array().is_some(),
        "object" => val.as_object().is_some(),
        other => panic!("unsupported JSON Schema type '{other}'"),
    }
}

fn validate_against_schema(
    root: &JsonValue,
    schema: &JsonValue,
    val: &JsonValue,
    path: &str,
) -> Result<(), String> {
    if let Some(ref_str) = schema.get("$ref").and_then(JsonValue::as_str) {
        let target = resolve_json_pointer(root, ref_str);
        return validate_against_schema(root, target, val, path);
    }

    if let Some(one_of) = schema.get("oneOf").and_then(JsonValue::as_array) {
        let matches = one_of
            .iter()
            .filter(|sub| validate_against_schema(root, sub, val, path).is_ok())
            .count();
        if matches != 1 {
            return Err(format!(
                "{path}: expected exactly 1 oneOf match, got {matches} for {val:?}"
            ));
        }
        return Ok(());
    }

    if let Some(type_val) = schema.get("type") {
        let ok = if let Some(ty) = type_val.as_str() {
            json_value_matches_type(val, ty)
        } else if let Some(arr) = type_val.as_array() {
            arr.iter()
                .filter_map(JsonValue::as_str)
                .any(|ty| json_value_matches_type(val, ty))
        } else {
            false
        };
        if !ok {
            return Err(format!(
                "{path}: value {val:?} does not match type {type_val:?}"
            ));
        }
    }

    if let Some(expected_const) = schema.get("const")
        && val != expected_const
    {
        return Err(format!(
            "{path}: expected const {expected_const:?}, got {val:?}"
        ));
    }

    if let Some(enum_vals) = schema.get("enum").and_then(JsonValue::as_array)
        && !enum_vals.iter().any(|e| e == val)
    {
        return Err(format!("{path}: value {val:?} not in enum {enum_vals:?}"));
    }

    if let Some(n) = val.as_f64() {
        if let Some(min) = schema.get("minimum").and_then(JsonValue::as_f64)
            && n < min
        {
            return Err(format!("{path}: {n} < minimum {min}"));
        }
        if let Some(max) = schema.get("maximum").and_then(JsonValue::as_f64)
            && n > max
        {
            return Err(format!("{path}: {n} > maximum {max}"));
        }
    }

    if let Some(s) = val.as_str()
        && schema.get("format").and_then(JsonValue::as_str) == Some("uri")
        && !(s.starts_with("http://") || s.starts_with("https://"))
    {
        return Err(format!("{path}: expected URI string, got {s:?}"));
    }

    if let Some(obj) = val.as_object() {
        if let Some(req) = schema.get("required").and_then(JsonValue::as_array) {
            for r in req {
                let key = r.as_str().expect("required entry must be string");
                if val.get(key).is_none() {
                    return Err(format!("{path}: missing required field '{key}'"));
                }
            }
        }
        if let Some(props) = schema.get("properties") {
            for (k, v) in obj {
                if let Some(prop_schema) = props.get(k) {
                    validate_against_schema(root, prop_schema, v, &format!("{path}.{k}"))?;
                } else if schema
                    .get("additionalProperties")
                    .and_then(JsonValue::as_bool)
                    == Some(false)
                {
                    return Err(format!("{path}: unexpected additional property '{k}'"));
                }
            }
        }
    }

    if let Some(arr) = val.as_array()
        && let Some(item_schema) = schema.get("items")
    {
        for (i, item) in arr.iter().enumerate() {
            validate_against_schema(root, item_schema, item, &format!("{path}[{i}]"))?;
        }
    }

    Ok(())
}

fn response_schema<'a>(
    spec: &'a JsonValue,
    route: &str,
    method: &str,
    status: &str,
) -> &'a JsonValue {
    let resp_obj = spec
        .get("paths")
        .and_then(|p| p.get(route))
        .and_then(|r| r.get(method))
        .and_then(|op| op.get("responses"))
        .and_then(|rs| rs.get(status))
        .unwrap_or_else(|| panic!("missing OpenAPI response {status} for {method} {route}"));
    let resolved = if let Some(ref_str) = resp_obj.get("$ref").and_then(JsonValue::as_str) {
        resolve_json_pointer(spec, ref_str)
    } else {
        resp_obj
    };
    resolved
        .get("content")
        .and_then(|c| c.get("application/json"))
        .and_then(|m| m.get("schema"))
        .unwrap_or_else(|| panic!("missing application/json schema for {method} {route} {status}"))
}

struct StubBackend {
    revision: std::sync::Mutex<String>,
}

impl StubBackend {
    fn new(rev: &str) -> Arc<Self> {
        Arc::new(Self {
            revision: std::sync::Mutex::new(rev.to_string()),
        })
    }
}

impl audiophile_player_control::state::ControlBackend for StubBackend {
    fn settings_get(&self) -> Result<JsonValue, audiophile_player_control::state::BackendError> {
        let rev = self.revision.lock().unwrap().clone();
        Ok(JsonValue::obj(vec![
            ("schema", JsonValue::from("ap.settings/2")),
            ("revision", JsonValue::from(rev)),
            ("config_file", JsonValue::from(r"C:\Test\config.toml")),
            ("install_kind", JsonValue::from("source")),
            (
                "values",
                JsonValue::obj(vec![("autostart", JsonValue::from(false))]),
            ),
            ("choices", JsonValue::Object(Vec::new())),
            ("fields", JsonValue::Object(Vec::new())),
        ]))
    }

    fn settings_apply(
        &self,
        body: &JsonValue,
    ) -> Result<JsonValue, audiophile_player_control::state::BackendError> {
        let mut rev = self.revision.lock().unwrap();
        if let Some(base) = body.get("base_revision").and_then(JsonValue::as_str)
            && base != rev.as_str()
        {
            return Err(audiophile_player_control::state::BackendError::conflict(
                "Settings were changed elsewhere.",
            ));
        }
        if body
            .get("values")
            .and_then(|v| v.get("music_dir"))
            .and_then(JsonValue::as_str)
            == Some("bad")
        {
            return Err(
                audiophile_player_control::state::BackendError::invalid_settings(
                    "Some settings need fixing.",
                    vec![("music_dir".to_string(), "Bad folder.".to_string())],
                ),
            );
        }
        *rev = "rev-2".to_string();
        Ok(JsonValue::obj(vec![
            ("schema", JsonValue::from("ap.settings_result/1")),
            ("ok", JsonValue::from(true)),
            (
                "saved",
                JsonValue::Array(vec![JsonValue::from("autostart")]),
            ),
            (
                "hot_applied",
                JsonValue::Array(vec![JsonValue::from("autostart")]),
            ),
            ("restart", JsonValue::from("none")),
            ("revision", JsonValue::from(rev.as_str())),
            ("checks", JsonValue::Object(Vec::new())),
            ("warnings", JsonValue::Object(Vec::new())),
        ]))
    }

    fn restart_engine(
        &self,
        when: audiophile_player_control::state::RestartWhen,
    ) -> Result<JsonValue, audiophile_player_control::state::BackendError> {
        Ok(JsonValue::obj(vec![
            ("schema", JsonValue::from("ap.action/1")),
            ("ok", JsonValue::from(true)),
            ("action", JsonValue::from("restart")),
            ("when", JsonValue::from(when.as_str())),
        ]))
    }

    fn engine_retry(&self) -> Result<JsonValue, audiophile_player_control::state::BackendError> {
        Ok(JsonValue::obj(vec![
            ("schema", JsonValue::from("ap.action/1")),
            ("ok", JsonValue::from(true)),
            ("action", JsonValue::from("retry")),
            ("found", JsonValue::from(false)),
        ]))
    }

    fn devices_get(&self) -> Result<JsonValue, audiophile_player_control::state::BackendError> {
        Ok(JsonValue::obj(vec![
            ("schema", JsonValue::from("ap.devices/2")),
            ("output", JsonValue::from("wasapi")),
            ("saved", JsonValue::Null),
            ("configured", JsonValue::Null),
            (
                "devices",
                JsonValue::Array(vec![JsonValue::obj(vec![
                    ("friendly_name", JsonValue::from("Test DAC")),
                    ("id", JsonValue::from("dev-1")),
                    ("present", JsonValue::from(true)),
                    ("in_use", JsonValue::from(true)),
                    ("default", JsonValue::from(true)),
                    ("supports_8fs", JsonValue::from(true)),
                    ("max_rate_44k", JsonValue::from(352_800u32)),
                    ("max_rate_48k", JsonValue::from(384_000u32)),
                    ("supports_any_rate", JsonValue::from(true)),
                    ("note", JsonValue::Null),
                ])]),
            ),
        ]))
    }

    fn folders_list(
        &self,
        path: Option<&str>,
    ) -> Result<JsonValue, audiophile_player_control::state::BackendError> {
        if path == Some(r"C:\Missing") {
            return Err(audiophile_player_control::state::BackendError::not_found(
                "This folder doesn't exist.",
            ));
        }
        if path == Some(r"C:\Denied") {
            return Err(audiophile_player_control::state::BackendError::forbidden(
                "Windows won't let the player open this folder.",
            ));
        }
        if path == Some(r"C:\Slow") {
            return Err(audiophile_player_control::state::BackendError::busy(
                "This drive took too long to respond.",
            ));
        }
        let roots = JsonValue::Array(vec![JsonValue::obj(vec![
            ("name", JsonValue::from("Local Disk (C:)")),
            ("path", JsonValue::from(r"C:\")),
            ("kind", JsonValue::from("drive")),
        ])]);
        let (path_val, parent_val, flac_val) = match path {
            Some(p) => (
                JsonValue::from(p),
                JsonValue::from(r"C:\Music"),
                JsonValue::from(4u32),
            ),
            None => (JsonValue::Null, JsonValue::Null, JsonValue::Null),
        };
        Ok(JsonValue::obj(vec![
            ("schema", JsonValue::from("ap.folders/1")),
            ("path", path_val),
            ("parent", parent_val),
            ("roots", roots),
            ("entries", JsonValue::Array(Vec::new())),
            ("flac_here", flac_val),
            ("truncated", JsonValue::from(false)),
        ]))
    }

    fn update_get(&self) -> Result<JsonValue, audiophile_player_control::state::BackendError> {
        Ok(JsonValue::obj(vec![
            ("schema", JsonValue::from("ap.update/1")),
            ("state", JsonValue::from("available")),
            ("current", JsonValue::from("0.6.1")),
            (
                "latest",
                JsonValue::obj(vec![
                    ("version", JsonValue::from("0.7.0")),
                    (
                        "notes",
                        JsonValue::Array(vec![JsonValue::from("Bug fixes")]),
                    ),
                ]),
            ),
            ("install_kind", JsonValue::from("setup")),
            (
                "release_url",
                JsonValue::from(
                    "https://github.com/androxylo/audiophile_player/releases/tag/v0.7.0",
                ),
            ),
            (
                "releases_url",
                JsonValue::from("https://github.com/androxylo/audiophile_player/releases"),
            ),
            ("progress", JsonValue::Null),
            ("error_code", JsonValue::Null),
            ("last_check_unix_s", JsonValue::from(1_798_200_000u64)),
            ("dismissed", JsonValue::Null),
            ("command", JsonValue::Null),
            ("check_enabled", JsonValue::from(true)),
        ]))
    }

    fn update_check(&self) -> Result<JsonValue, audiophile_player_control::state::BackendError> {
        self.update_get()
    }

    fn update_install(
        &self,
        body: &JsonValue,
    ) -> Result<JsonValue, audiophile_player_control::state::BackendError> {
        if body.get("version").and_then(JsonValue::as_str) != Some("0.7.0") {
            return Err(audiophile_player_control::state::BackendError::conflict(
                "version mismatch",
            ));
        }
        self.update_get()
    }

    fn update_cancel(&self) -> Result<JsonValue, audiophile_player_control::state::BackendError> {
        self.update_get()
    }

    fn update_dismiss(
        &self,
        _body: &JsonValue,
    ) -> Result<JsonValue, audiophile_player_control::state::BackendError> {
        self.update_get()
    }
}

#[test]
fn openapi_get_responses_conform_to_spec_schemas() {
    let dir = make_temp_music_dir("openapi_conformance");
    let shared = SharedControl::new(dir.clone(), "Test DAC");
    shared.attach_backend(StubBackend::new("rev-1"));
    shared.set_api_token(TEST_TOKEN.to_string());
    shared.set_engine_status(audiophile_player_control::state::EngineStatusInfo::running());
    shared.set_playing(
        audiophile_player_control::state::PlayModeLabel::Random,
        "Track 01".to_string(),
        "24/96 -> 384 kHz".to_string(),
    );
    let mut server = ControlServer::start(Arc::clone(&shared), None).unwrap();
    let addr = server.addr();

    let spec_resp = bearer_req(addr, "GET", "/api/v1/openapi.json", TEST_TOKEN, "");
    assert!(spec_resp.starts_with("HTTP/1.1 200 OK"));
    let spec = parse_json_body(&spec_resp);

    // 1. Validate every JSON GET /api/v1/* endpoint declared in openapi.json paths.
    let paths = spec.get("paths").and_then(JsonValue::as_object).unwrap();
    let mut checked_get = 0usize;
    for (route, path_item) in paths {
        let Some(get_op) = path_item.get("get") else {
            continue;
        };
        let Some(resp_200) = get_op.get("responses").and_then(|r| r.get("200")) else {
            continue;
        };
        let Some(schema) = resp_200
            .get("content")
            .and_then(|c| c.get("application/json"))
            .and_then(|m| m.get("schema"))
        else {
            // Non-JSON GET (e.g. text/event-stream /api/v1/events).
            continue;
        };
        let resp = bearer_req(addr, "GET", route, TEST_TOKEN, "");
        assert!(
            resp.starts_with("HTTP/1.1 200 OK"),
            "GET {route} failed: {resp}"
        );
        let body = parse_json_body(&resp);
        validate_against_schema(&spec, schema, &body, &format!("GET {route} 200"))
            .unwrap_or_else(|e| panic!("OpenAPI schema mismatch: {e}"));
        checked_get += 1;
    }
    assert!(
        checked_get >= 3,
        "expected >= 3 JSON GET routes validated, got {checked_get}"
    );

    // 2. Validate representative POST 200/202 responses against ActionResponse & LoginNonceResponse.
    for (route, body_str, expected_prefix, status_code) in [
        (
            "/api/v1/play",
            r#"{"order":"random"}"#,
            "HTTP/1.1 200 OK",
            "200",
        ),
        ("/api/v1/pause", "", "HTTP/1.1 200 OK", "200"),
        ("/api/v1/resume", "", "HTTP/1.1 200 OK", "200"),
        ("/api/v1/next", "", "HTTP/1.1 200 OK", "200"),
        ("/api/v1/previous", "", "HTTP/1.1 200 OK", "200"),
        ("/api/v1/login-nonce", "", "HTTP/1.1 200 OK", "200"),
        (
            "/api/v1/shutdown",
            r#"{"when":"after_track"}"#,
            "HTTP/1.1 202 Accepted",
            "202",
        ),
    ] {
        let resp = bearer_req(addr, "POST", route, TEST_TOKEN, body_str);
        assert!(
            resp.starts_with(expected_prefix),
            "POST {route} expected {expected_prefix}, got: {resp}"
        );
        let json = parse_json_body(&resp);
        let schema = response_schema(&spec, route, "post", status_code);
        validate_against_schema(&spec, schema, &json, &format!("POST {route} {status_code}"))
            .unwrap_or_else(|e| panic!("OpenAPI schema mismatch: {e}"));
    }

    // 3. Validate error envelopes (401 Unauthorized, 400 Bad Request, 409 Conflict).
    let port = addr.port();
    let unauth_resp = http_request(
        addr,
        &format!("GET /api/v1/status HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
    );
    assert!(unauth_resp.starts_with("HTTP/1.1 401 Unauthorized"));
    let unauth_json = parse_json_body(&unauth_resp);
    let schema_401 = response_schema(&spec, "/api/v1/status", "get", "401");
    validate_against_schema(&spec, schema_401, &unauth_json, "GET /api/v1/status 401")
        .unwrap_or_else(|e| panic!("OpenAPI 401 mismatch: {e}"));

    let bad_seek = bearer_req(addr, "POST", "/api/v1/seek", TEST_TOKEN, "{not-json");
    assert!(bad_seek.starts_with("HTTP/1.1 400 Bad Request"));
    let bad_seek_json = parse_json_body(&bad_seek);
    let schema_400 = response_schema(&spec, "/api/v1/seek", "post", "400");
    validate_against_schema(&spec, schema_400, &bad_seek_json, "POST /api/v1/seek 400")
        .unwrap_or_else(|e| panic!("OpenAPI 400 mismatch: {e}"));

    shared.set_paused("test paused");
    let conflict_seek = bearer_req(
        addr,
        "POST",
        "/api/v1/seek",
        TEST_TOKEN,
        r#"{"position_s":5}"#,
    );
    assert!(conflict_seek.starts_with("HTTP/1.1 409 Conflict"));
    let conflict_json = parse_json_body(&conflict_seek);
    let schema_409 = response_schema(&spec, "/api/v1/seek", "post", "409");
    validate_against_schema(&spec, schema_409, &conflict_json, "POST /api/v1/seek 409")
        .unwrap_or_else(|e| panic!("OpenAPI 409 mismatch: {e}"));

    server.shutdown();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn settings_api_enforces_json_body_limits_csrf_conflict_validation_and_swaps_root_keeping_session()
{
    let root_a = make_temp_music_dir("settings_root_a");
    let root_b = make_temp_music_dir("settings_root_b");
    fs::write(root_a.join("old.flac"), b"").unwrap();
    fs::write(root_b.join("new.flac"), b"").unwrap();

    let shared = SharedControl::new(root_a.clone(), "Test DAC");
    shared.set_api_token(TEST_TOKEN.to_string());
    shared.attach_backend(StubBackend::new("rev-1"));
    let mut server = ControlServer::start(Arc::clone(&shared), None).unwrap();
    let addr = server.addr();
    let port = addr.port();
    let (cookie, _) = login_and_get_cookie(addr, &shared);

    // 1. Both Cookie and Bearer work on GET /api/v1/settings.
    let get_cookie = http_request(
        addr,
        &format!(
            "GET /api/v1/settings HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nCookie: {cookie}\r\n\r\n"
        ),
    );
    assert!(get_cookie.starts_with("HTTP/1.1 200 OK"), "{get_cookie}");
    assert_eq!(
        parse_json_body(&get_cookie)
            .get("schema")
            .and_then(JsonValue::as_str),
        Some("ap.settings/2")
    );
    let get_bearer = bearer_req(addr, "GET", "/api/v1/settings", TEST_TOKEN, "");
    assert!(get_bearer.starts_with("HTTP/1.1 200 OK"));

    // 2. 415 on form-encoded POST and non-empty POST without Content-Type.
    let form_post = http_request(
        addr,
        &format!(
            "POST /api/v1/settings HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\nSec-Fetch-Site: same-origin\r\nCookie: {cookie}\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: 3\r\n\r\na=b"
        ),
    );
    assert_error_envelope(
        &form_post,
        "HTTP/1.1 415 Unsupported Media Type",
        "unsupported_media_type",
    );
    let no_ct_post = http_request(
        addr,
        &format!(
            "POST /api/v1/settings HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {TEST_TOKEN}\r\nContent-Length: 2\r\n\r\n{{}}"
        ),
    );
    assert_error_envelope(
        &no_ct_post,
        "HTTP/1.1 415 Unsupported Media Type",
        "unsupported_media_type",
    );

    // 3. 413 on >64 KiB POST body (Windows sends RST if the server replies 413 & closes before
    // draining unread body bytes, so read until EOF or ConnectionReset).
    let oversized = format!(r#"{{"pad":"{}"}}"#, "x".repeat(65 * 1024));
    let mut s413 = TcpStream::connect(addr).unwrap();
    let req413 = format!(
        "POST /api/v1/settings HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {TEST_TOKEN}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{oversized}",
        oversized.len()
    );
    let _ = s413.write_all(req413.as_bytes());
    let _ = s413.flush();
    let mut buf413 = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match s413.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => buf413.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset && !buf413.is_empty() => {
                break;
            }
            Err(e) => panic!("unexpected read error on 413 test: {e}"),
        }
    }
    let too_big = String::from_utf8_lossy(&buf413).into_owned();
    assert_error_envelope(
        &too_big,
        "HTTP/1.1 413 Payload Too Large",
        "payload_too_large",
    );

    // 4. 403 on missing Origin for cookie-authenticated POST /api/v1/settings.
    let no_origin = http_request(
        addr,
        &format!(
            "POST /api/v1/settings HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nCookie: {cookie}\r\nContent-Type: application/json\r\nContent-Length: 13\r\n\r\n{{\"values\":{{}}}}"
        ),
    );
    assert_error_envelope(&no_origin, "HTTP/1.1 403 Forbidden", "forbidden");

    // 5. 409 on stale base_revision.
    let stale_rev = cookie_post(
        addr,
        &cookie,
        "/api/v1/settings",
        r#"{"values":{},"base_revision":"stale"}"#,
    );
    assert_error_envelope(&stale_rev, "HTTP/1.1 409 Conflict", "conflict");

    // 6. 422 invalid_settings with error.fields map.
    let invalid = cookie_post(
        addr,
        &cookie,
        "/api/v1/settings",
        r#"{"values":{"music_dir":"bad"}}"#,
    );
    assert_error_envelope(
        &invalid,
        "HTTP/1.1 422 Unprocessable Entity",
        "invalid_settings",
    );
    let invalid_json = parse_json_body(&invalid);
    assert_eq!(
        invalid_json
            .get("error")
            .and_then(|e| e.get("fields"))
            .and_then(|f| f.get("music_dir"))
            .and_then(JsonValue::as_str),
        Some("Bad folder.")
    );

    // 7. Cookie and Bearer both succeed on POST /api/v1/settings and /api/v1/engine/restart.
    let ok_save = cookie_post(
        addr,
        &cookie,
        "/api/v1/settings",
        r#"{"values":{"autostart":true},"base_revision":"rev-1"}"#,
    );
    assert!(ok_save.starts_with("HTTP/1.1 200 OK"), "{ok_save}");
    let ok_restart_cookie = cookie_post(
        addr,
        &cookie,
        "/api/v1/engine/restart",
        r#"{"when":"after_track"}"#,
    );
    assert!(
        ok_restart_cookie.starts_with("HTTP/1.1 200 OK"),
        "{ok_restart_cookie}"
    );
    let ok_restart_bearer = bearer_req(
        addr,
        "POST",
        "/api/v1/engine/restart",
        TEST_TOKEN,
        r#"{"when":"now"}"#,
    );
    assert!(
        ok_restart_bearer.starts_with("HTTP/1.1 200 OK"),
        "{ok_restart_bearer}"
    );

    // 8. Swapping allowed_root keeps same port & session cookie (200 OK) and rejects old-root token.
    let old_token = encode_path_token(&root_a);
    shared.set_allowed_root(root_b.clone());
    assert_eq!(server.addr().port(), port);
    let browse_new = http_request(
        addr,
        &format!(
            "GET /api/v1/browse HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nCookie: {cookie}\r\n\r\n"
        ),
    );
    assert!(browse_new.starts_with("HTTP/1.1 200 OK"), "{browse_new}");
    let new_files = parse_json_body(&browse_new);
    assert_eq!(
        new_files
            .get("files")
            .and_then(JsonValue::as_array)
            .and_then(|a| a.first())
            .and_then(|f| f.get("name"))
            .and_then(JsonValue::as_str),
        Some("new.flac")
    );
    let browse_old = http_request(
        addr,
        &format!(
            "GET /api/v1/browse?dir={} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nCookie: {cookie}\r\n\r\n",
            url_encode(&old_token)
        ),
    );
    assert_error_envelope(&browse_old, "HTTP/1.1 403 Forbidden", "path_rejected");

    server.shutdown();
    let _ = fs::remove_dir_all(&root_a);
    let _ = fs::remove_dir_all(&root_b);
}

#[test]
fn devices_folders_and_login_view_redirect_allowlist() {
    let root = make_temp_music_dir("dev_folders_view");
    let shared = SharedControl::new(root.clone(), "Test DAC");
    shared.set_api_token(TEST_TOKEN.to_string());
    shared.attach_backend(StubBackend::new("rev-1"));
    let mut server = ControlServer::start(Arc::clone(&shared), None).unwrap();
    let addr = server.addr();
    let port = addr.port();

    // 1. GET /api/v1/devices returns ap.devices/2.
    let dev_resp = bearer_req(addr, "GET", "/api/v1/devices", TEST_TOKEN, "");
    assert!(dev_resp.starts_with("HTTP/1.1 200 OK"), "{dev_resp}");
    assert_eq!(
        parse_json_body(&dev_resp)
            .get("schema")
            .and_then(JsonValue::as_str),
        Some("ap.devices/2")
    );

    // 2. GET /api/v1/folders roots-only + literal '+' preserved in both %2B and raw '+' forms.
    let roots_resp = bearer_req(addr, "GET", "/api/v1/folders", TEST_TOKEN, "");
    assert!(roots_resp.starts_with("HTTP/1.1 200 OK"), "{roots_resp}");
    assert!(parse_json_body(&roots_resp).get("path").unwrap().is_null());

    for encoded in ["C%3A%5CMusic%5CA%2BB", "C%3A%5CMusic%5CA+B"] {
        let resp = bearer_req(
            addr,
            "GET",
            &format!("/api/v1/folders?path={encoded}"),
            TEST_TOKEN,
            "",
        );
        assert!(resp.starts_with("HTTP/1.1 200 OK"), "{resp}");
        assert_eq!(
            parse_json_body(&resp)
                .get("path")
                .and_then(JsonValue::as_str),
            Some(r"C:\Music\A+B"),
            "query {encoded} must preserve literal '+'"
        );
    }

    // 3. Error propagation (404, 403, 504, and 400 on bad percent escape).
    let r404 = bearer_req(
        addr,
        "GET",
        "/api/v1/folders?path=C%3A%5CMissing",
        TEST_TOKEN,
        "",
    );
    assert_error_envelope(&r404, "HTTP/1.1 404 Not Found", "not_found");
    let r403 = bearer_req(
        addr,
        "GET",
        "/api/v1/folders?path=C%3A%5CDenied",
        TEST_TOKEN,
        "",
    );
    assert_error_envelope(&r403, "HTTP/1.1 403 Forbidden", "forbidden");
    let r504 = bearer_req(
        addr,
        "GET",
        "/api/v1/folders?path=C%3A%5CSlow",
        TEST_TOKEN,
        "",
    );
    assert_error_envelope(&r504, "HTTP/1.1 504 Gateway Timeout", "busy");
    let r400 = bearer_req(addr, "GET", "/api/v1/folders?path=%ZZ", TEST_TOKEN, "");
    assert_error_envelope(&r400, "HTTP/1.1 400 Bad Request", "bad_request");

    // 4. GET /login?nonce=...&view=<allowlisted> redirects to /#view=<v>, invalid drops to /.
    for (view_q, expected_loc) in [
        ("&view=now", "/#view=now"),
        ("&view=library", "/#view=library"),
        ("&view=sound", "/#view=sound"),
        ("&view=settings", "/#view=settings"),
        ("&view=about", "/#view=about"),
        ("&view=evil", "/"),
        ("&view=settings%0d%0aX-Bad:1", "/"),
        ("&view=", "/"),
        ("", "/"),
    ] {
        let nonce = shared.issue_login_nonce().unwrap();
        let resp = http_request(
            addr,
            &format!("GET /login?nonce={nonce}{view_q} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
        );
        assert!(
            resp.starts_with("HTTP/1.1 303 See Other"),
            "view={view_q} expected 303, got: {resp}"
        );
        let expected_hdr = format!("\r\nLocation: {expected_loc}\r\n");
        assert!(
            resp.contains(&expected_hdr),
            "view={view_q} expected Location '{expected_loc}', got:\n{resp}"
        );
    }

    server.shutdown();
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn engine_retry_route_and_wait_status_with_network_warning() {
    let root = make_temp_music_dir("engine_retry_status");
    let shared = SharedControl::new(root.clone(), "Test DAC");
    shared.set_api_token(TEST_TOKEN.to_string());
    shared.attach_backend(StubBackend::new("rev-1"));
    let mut server = ControlServer::start(Arc::clone(&shared), None).unwrap();
    let addr = server.addr();
    let port = addr.port();
    let (cookie, _) = login_and_get_cookie(addr, &shared);

    // 1. Cookie POST with Origin and empty body (no Content-Type) returns 200.
    let retry_cookie = http_request(
        addr,
        &format!(
            "POST /api/v1/engine/retry HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\nSec-Fetch-Site: same-origin\r\nCookie: {cookie}\r\nContent-Length: 0\r\n\r\n"
        ),
    );
    assert!(
        retry_cookie.starts_with("HTTP/1.1 200 OK"),
        "{retry_cookie}"
    );
    let rj = parse_json_body(&retry_cookie);
    assert_eq!(
        rj.get("schema").and_then(JsonValue::as_str),
        Some("ap.action/1")
    );
    assert_eq!(rj.get("ok").and_then(JsonValue::as_bool), Some(true));
    assert_eq!(rj.get("action").and_then(JsonValue::as_str), Some("retry"));
    assert_eq!(rj.get("found").and_then(JsonValue::as_bool), Some(false));

    // 2. Bearer POST returns 200.
    let retry_bearer = bearer_req(addr, "POST", "/api/v1/engine/retry", TEST_TOKEN, "");
    assert!(
        retry_bearer.starts_with("HTTP/1.1 200 OK"),
        "{retry_bearer}"
    );

    // 3. Status exposes waiting_for_dac, dac_lost, music_folder_missing, and network_warning.
    shared.set_network_warning(Some("Public network detected".to_string()));
    shared.set_engine_status(
        audiophile_player_control::state::EngineStatusInfo::waiting_for_dac(
            Some("Mojo 2".to_string()),
            Some(2),
            1,
            Some("in use".to_string()),
            Some(1234),
        ),
    );
    let st_wait = parse_json_body(&bearer_req(addr, "GET", "/api/v1/status", TEST_TOKEN, ""));
    assert_eq!(
        st_wait.get("network_warning").and_then(JsonValue::as_str),
        Some("Public network detected")
    );
    let eng = st_wait.get("engine").expect("engine field missing");
    assert_eq!(
        eng.get("state").and_then(JsonValue::as_str),
        Some("waiting_for_dac")
    );
    assert_eq!(
        eng.get("wanted_dac").and_then(JsonValue::as_str),
        Some("Mojo 2")
    );
    assert_eq!(eng.get("retry_in_s").and_then(JsonValue::as_u64), Some(2));
    assert_eq!(eng.get("attempts").and_then(JsonValue::as_u64), Some(1));
    assert_eq!(
        eng.get("detail").and_then(JsonValue::as_str),
        Some("in use")
    );
    assert_eq!(
        eng.get("since_unix_s").and_then(JsonValue::as_u64),
        Some(1234)
    );

    shared.set_engine_status(
        audiophile_player_control::state::EngineStatusInfo::dac_lost(
            Some("Mojo 2".to_string()),
            Some(5),
            2,
            None,
            Some(5678),
        ),
    );
    let st_lost = parse_json_body(&bearer_req(addr, "GET", "/api/v1/status", TEST_TOKEN, ""));
    assert_eq!(
        st_lost
            .get("engine")
            .and_then(|e| e.get("state"))
            .and_then(JsonValue::as_str),
        Some("dac_lost")
    );

    shared.set_engine_status(
        audiophile_player_control::state::EngineStatusInfo::music_folder_missing(
            r"Z:\Music",
            Some(30),
            3,
            Some(9999),
        ),
    );
    let st_dir = parse_json_body(&bearer_req(addr, "GET", "/api/v1/status", TEST_TOKEN, ""));
    let eng_dir = st_dir.get("engine").expect("engine field missing");
    assert_eq!(
        eng_dir.get("state").and_then(JsonValue::as_str),
        Some("music_folder_missing")
    );
    assert_eq!(
        eng_dir.get("detail").and_then(JsonValue::as_str),
        Some(r"Z:\Music")
    );

    server.shutdown();
    let _ = fs::remove_dir_all(&root);
}

fn write_test_flac_with_blocks(path: &std::path::Path, blocks: &[(u8, Vec<u8>)]) {
    let mut bytes = Vec::from(&b"fLaC"[..]);
    for (i, (btype, payload)) in blocks.iter().enumerate() {
        let last = if i + 1 == blocks.len() { 0x80 } else { 0x00 };
        let len_b = (payload.len() as u32).to_be_bytes();
        bytes.extend_from_slice(&[last | (btype & 0x7F), len_b[1], len_b[2], len_b[3]]);
        bytes.extend_from_slice(payload);
    }
    fs::write(path, bytes).unwrap();
}

fn build_test_picture_block(pic_type: u32, mime: &str, data: &[u8]) -> Vec<u8> {
    let mut v = Vec::new();
    v.extend_from_slice(&pic_type.to_be_bytes());
    v.extend_from_slice(&(mime.len() as u32).to_be_bytes());
    v.extend_from_slice(mime.as_bytes());
    v.extend_from_slice(&0u32.to_be_bytes()); // description len
    v.extend_from_slice(&[0u8; 16]); // dimensions
    v.extend_from_slice(&(data.len() as u32).to_be_bytes());
    v.extend_from_slice(data);
    v
}

fn build_test_vorbis_block(fields: &[&str]) -> Vec<u8> {
    let vendor = b"ap-test";
    let mut v = Vec::new();
    v.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
    v.extend_from_slice(vendor);
    v.extend_from_slice(&(fields.len() as u32).to_le_bytes());
    for f in fields {
        v.extend_from_slice(&(f.len() as u32).to_le_bytes());
        v.extend_from_slice(f.as_bytes());
    }
    v
}

#[test]
fn rich_status_queue_art_and_play_start_file_token() {
    let root = make_temp_music_dir("rich_now_playing");
    let album = root.join("Album");
    let other_dir = root.join("Other");
    fs::create_dir_all(&album).unwrap();
    fs::create_dir_all(&other_dir).unwrap();
    let outside_root = make_temp_music_dir("rich_now_playing_outside");

    let jpeg_bytes: &[u8] = &[0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
    let png_bytes: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0d";

    let t1 = album.join("01 - First.flac");
    let t2 = album.join("02 - Second.flac");
    let t_svg = album.join("03 - BadArt.flac");
    let t_no_art = album.join("04 - NoArt.flac");
    let t_other = other_dir.join("99 - Other.flac");
    let t_outside = outside_root.join("outside.flac");

    write_test_flac_with_blocks(
        &t1,
        &[
            (0, vec![0; 34]),
            (
                4,
                build_test_vorbis_block(&["TITLE=First Tag", "ARTIST=Artist One"]),
            ),
            (
                6,
                build_test_picture_block(3, "application/octet-stream", jpeg_bytes),
            ),
        ],
    );
    write_test_flac_with_blocks(
        &t2,
        &[
            (0, vec![0; 34]),
            (
                4,
                build_test_vorbis_block(&["TITLE=Second Tag", "ARTIST=Artist Two"]),
            ),
            (6, build_test_picture_block(3, "image/png", png_bytes)),
        ],
    );
    write_test_flac_with_blocks(
        &t_svg,
        &[
            (0, vec![0; 34]),
            (
                6,
                build_test_picture_block(3, "image/jpeg", b"<svg onload=x()>"),
            ),
        ],
    );
    write_test_flac_with_blocks(&t_no_art, &[(0, vec![0; 34])]);
    write_test_flac_with_blocks(&t_other, &[(0, vec![0; 34])]);
    write_test_flac_with_blocks(&t_outside, &[(0, vec![0; 34])]);

    let shared = SharedControl::new(root.clone(), "Test DAC");
    shared.set_api_token(TEST_TOKEN.to_string());
    let mut server = ControlServer::start(Arc::clone(&shared), None).unwrap();
    let addr = server.addr();

    // No active track -> /api/v1/art/current returns 204.
    let no_track_art = bearer_req(addr, "GET", "/api/v1/art/current", TEST_TOKEN, "");
    assert!(
        no_track_art.starts_with("HTTP/1.1 204 No Content"),
        "{no_track_art}"
    );

    // Rich status fields including negative peak dBFS + queue.
    let meta = audiophile_player_control::state::CurrentTrackMeta {
        title: Some("First Tag".to_string()),
        artist: Some("Artist One".to_string()),
        album: Some("Test Album".to_string()),
        track_no: Some(1),
        year: Some(2001),
    };
    let fmt = audiophile_player_control::state::CurrentFormatInfo {
        src_bits: 24,
        src_rate: 96_000,
        internal_rate: 384_000,
        out_rate: 384_000,
        out_bits: 24,
        output: "WASAPI Exclusive".to_string(),
        exclusive: true,
        filter: Some("sinc-mp-long".to_string()),
        wire: Some("Int32".to_string()),
    };
    let dsp = audiophile_player_control::state::DspChainInfo {
        ratio: "4x".to_string(),
        filter: "gauss-hires-lp".to_string(),
        filter_reason: "ultimate: clean hi-res (96000 Hz) -> gauss-hires-lp".to_string(),
        filter_overridden: false,
        effective_nyquist_hz: None,
        hf_noise_filter: false,
        filter_metrics: Some(audiophile_player_control::state::DspFilterMetrics {
            phase: "linear".to_string(),
            num_taps: 1473,
            taps_per_phase: 369,
            length_ms: 3.83,
            group_delay_ms: 1.92,
            passband_edge_hz: 40_320.0,
            level_at_20khz_db: Some(0.0),
            stopband_edge_hz: 48_000.0,
            stopband_db: -300.0,
            l1_norm: 2.486,
            l1_norm_db: 7.91,
        }),
        deemphasis: false,
        deemphasis_name: "none".to_string(),
        convolver: "null".to_string(),
        convolver_active: false,
        delay: "null-delay".to_string(),
        downsampler: "bypass".to_string(),
        requested_shaper: "ns-gentle-2".to_string(),
        effective_shaper: "ns-gentle-2".to_string(),
        shaper_overridden: false,
        output_bits: 24,
        wire_format: "Int32".to_string(),
        headroom_mode: "0 dB".to_string(),
        headroom_gain_db: 0.0,
        conv_scale_db: 0.0,
        total_gain_db: 0.0,
        headroom_reason: "exact M=-0.75 dBFS".to_string(),
        ultimate: Some(audiophile_player_control::state::DspUltimateInfo {
            mode: "ultimate: cached".to_string(),
            winning_rule: "rule_R_hires_clean".to_string(),
            override_label: None,
            suggested_filter: Some("gauss-hires-lp".to_string()),
            suggested_rule: Some("rule_R_hires_clean".to_string()),
            fired_rules: vec![],
            cache_hit: true,
            m30_dbfs: Some(-1.5),
            cached_m_dbfs: Some(-0.75),
            fixed_gain_db: 0.0,
            quantizer_margin_db: 0.0,
            peak_source: Some("exact-M".to_string()),
            peak_scan_ms: None,
            a_tp_db: Some(0.0),
            a_up_db: Some(0.1),
            throughput_x_rt: Some(12.7),
            warnings: vec![],
        }),
    };
    shared.set_playing_rich_with_dsp(
        PlayModeLabel::Sequential,
        t1.display().to_string(),
        Some(t1.clone()),
        Some(meta.clone()),
        "24/96000 Hz -> 384000 Hz f64".to_string(),
        Some(fmt),
        Some(dsp),
        None,
        Some("-0.75 dBFS (exact-M)".to_string()),
        Some(-0.75),
        Some("exact-M".to_string()),
        15.0,
        Some(200.0),
    );
    shared.set_queue(audiophile_player_control::state::QueueSnapshot {
        order: "sequential".to_string(),
        folder: album.clone(),
        current_index: 0,
        paths: vec![t1.clone(), t2.clone(), t_no_art.clone()],
        current_meta: Some(meta),
    });

    let st_json = parse_json_body(&bearer_req(addr, "GET", "/api/v1/status", TEST_TOKEN, ""));
    assert_eq!(
        st_json
            .get("dsp")
            .and_then(|d| d.get("effective_shaper"))
            .and_then(JsonValue::as_str),
        Some("ns-gentle-2")
    );
    assert_eq!(
        st_json
            .get("dsp")
            .and_then(|d| d.get("filter_metrics"))
            .and_then(|m| m.get("num_taps"))
            .and_then(JsonValue::as_u64),
        Some(1473)
    );
    assert_eq!(
        st_json
            .get("peak")
            .and_then(|p| p.get("dbfs"))
            .and_then(JsonValue::as_f64),
        Some(-0.75)
    );
    assert_eq!(
        st_json
            .get("format")
            .and_then(|f| f.get("out_rate"))
            .and_then(JsonValue::as_u64),
        Some(384_000)
    );
    assert_eq!(
        st_json
            .get("current_meta")
            .and_then(|m| m.get("title"))
            .and_then(JsonValue::as_str),
        Some("First Tag")
    );

    // Queue: default returns 3 items with Vorbis tags on track 2; ?n=2 caps; ?n=0 -> 400.
    let q_json = parse_json_body(&bearer_req(addr, "GET", "/api/v1/queue", TEST_TOKEN, ""));
    assert_eq!(
        q_json.get("schema").and_then(JsonValue::as_str),
        Some("ap.queue/1")
    );
    let q_items = q_json.get("items").and_then(JsonValue::as_array).unwrap();
    assert_eq!(q_items.len(), 3);
    assert_eq!(
        q_items[0].get("title").and_then(JsonValue::as_str),
        Some("First Tag")
    );
    assert_eq!(
        q_items[1].get("title").and_then(JsonValue::as_str),
        Some("Second Tag")
    );
    assert_eq!(
        q_items[1].get("artist").and_then(JsonValue::as_str),
        Some("Artist Two")
    );
    let q2_json = parse_json_body(&bearer_req(
        addr,
        "GET",
        "/api/v1/queue?n=2",
        TEST_TOKEN,
        "",
    ));
    assert_eq!(
        q2_json
            .get("items")
            .and_then(JsonValue::as_array)
            .unwrap()
            .len(),
        2
    );
    let q_bad = bearer_req(addr, "GET", "/api/v1/queue?n=0", TEST_TOKEN, "");
    assert_error_envelope(&q_bad, "HTTP/1.1 400 Bad Request", "bad_request");

    // Art: current track returns sniffed image/jpeg + private cache header.
    let mut s_art = TcpStream::connect(addr).unwrap();
    let req_art = format!(
        "GET /api/v1/art/current HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {TEST_TOKEN}\r\n\r\n",
        addr.port()
    );
    s_art.write_all(req_art.as_bytes()).unwrap();
    s_art.flush().unwrap();
    let mut raw_art = Vec::new();
    s_art.read_to_end(&mut raw_art).unwrap();
    let split_pos = raw_art.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let art_head = String::from_utf8_lossy(&raw_art[..split_pos]);
    let art_body = &raw_art[split_pos + 4..];
    assert!(art_head.starts_with("HTTP/1.1 200 OK"), "{art_head}");
    assert!(
        art_head.contains("Content-Type: image/jpeg\r\n"),
        "{art_head}"
    );
    assert!(
        art_head.contains("Cache-Control: private, max-age=3600\r\n"),
        "{art_head}"
    );
    assert_eq!(art_body, jpeg_bytes);

    // Art by token: PNG returns image/png, SVG/no-art return 204, outside-root returns 403.
    let mut s_png = TcpStream::connect(addr).unwrap();
    let req_png = format!(
        "GET /api/v1/art?token={} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {TEST_TOKEN}\r\n\r\n",
        url_encode(&encode_path_token(&t2)),
        addr.port()
    );
    s_png.write_all(req_png.as_bytes()).unwrap();
    s_png.flush().unwrap();
    let mut raw_png = Vec::new();
    s_png.read_to_end(&mut raw_png).unwrap();
    let png_split = raw_png.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let png_head = String::from_utf8_lossy(&raw_png[..png_split]);
    assert!(png_head.starts_with("HTTP/1.1 200 OK"), "{png_head}");
    assert!(
        png_head.contains("Content-Type: image/png\r\n"),
        "{png_head}"
    );
    assert_eq!(&raw_png[png_split + 4..], png_bytes);

    let svg_art = bearer_req(
        addr,
        "GET",
        &format!(
            "/api/v1/art?token={}",
            url_encode(&encode_path_token(&t_svg))
        ),
        TEST_TOKEN,
        "",
    );
    assert!(svg_art.starts_with("HTTP/1.1 204 No Content"), "{svg_art}");
    let no_art = bearer_req(
        addr,
        "GET",
        &format!(
            "/api/v1/art?token={}",
            url_encode(&encode_path_token(&t_no_art))
        ),
        TEST_TOKEN,
        "",
    );
    assert!(no_art.starts_with("HTTP/1.1 204 No Content"), "{no_art}");
    let outside_art = bearer_req(
        addr,
        "GET",
        &format!(
            "/api/v1/art?token={}",
            url_encode(&encode_path_token(&t_outside))
        ),
        TEST_TOKEN,
        "",
    );
    assert_error_envelope(&outside_art, "HTTP/1.1 403 Forbidden", "path_rejected");

    // POST /api/v1/play with start_file_token (sequential, random, wrong folder -> 400, outside -> 403).
    let play_seq = bearer_req(
        addr,
        "POST",
        "/api/v1/play",
        TEST_TOKEN,
        &format!(
            r#"{{"order":"sequential","dir_token":{},"start_file_token":{}}}"#,
            JsonValue::from(encode_path_token(&album)).to_compact_string(),
            JsonValue::from(encode_path_token(&t2)).to_compact_string()
        ),
    );
    assert!(play_seq.starts_with("HTTP/1.1 200 OK"), "{play_seq}");
    assert_eq!(
        shared.take_pending_command(),
        Some(ControlCommand::PlaySequentialFrom {
            dir: album.clone(),
            start_file: t2.clone(),
        })
    );

    let play_rnd = bearer_req(
        addr,
        "POST",
        "/api/v1/play",
        TEST_TOKEN,
        &format!(
            r#"{{"order":"random","start_file_token":{}}}"#,
            JsonValue::from(encode_path_token(&t2)).to_compact_string()
        ),
    );
    assert!(play_rnd.starts_with("HTTP/1.1 200 OK"), "{play_rnd}");
    assert_eq!(
        shared.take_pending_command(),
        Some(ControlCommand::PlayRandomFrom {
            dir: album.clone(),
            start_file: t2,
        })
    );

    let play_mismatch = bearer_req(
        addr,
        "POST",
        "/api/v1/play",
        TEST_TOKEN,
        &format!(
            r#"{{"order":"sequential","dir_token":{},"start_file_token":{}}}"#,
            JsonValue::from(encode_path_token(&album)).to_compact_string(),
            JsonValue::from(encode_path_token(&t_other)).to_compact_string()
        ),
    );
    assert_error_envelope(&play_mismatch, "HTTP/1.1 400 Bad Request", "bad_request");

    let play_outside = bearer_req(
        addr,
        "POST",
        "/api/v1/play",
        TEST_TOKEN,
        &format!(
            r#"{{"order":"sequential","start_file_token":{}}}"#,
            JsonValue::from(encode_path_token(&t_outside)).to_compact_string()
        ),
    );
    assert_error_envelope(&play_outside, "HTTP/1.1 403 Forbidden", "path_rejected");

    server.shutdown();
    let _ = fs::remove_dir_all(&root);
    let _ = fs::remove_dir_all(&outside_root);
}

#[test]
fn update_routes_session_handoff_and_sha256_vectors() {
    use audiophile_player_control::state::sha256_hex;

    // FIPS 180-4 SHA-256 test vectors.
    assert_eq!(
        sha256_hex(b""),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        sha256_hex(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );

    let dir = make_temp_music_dir("update_api");
    let shared = SharedControl::new(dir.clone(), "Test DAC");
    shared.attach_backend(StubBackend::new("rev-1"));
    shared.set_api_token(TEST_TOKEN.to_string());
    shared.set_updated_from(Some("0.6.1".to_string()));
    shared.set_update_status(Some(JsonValue::obj(vec![
        ("state", JsonValue::from("available")),
        ("current", JsonValue::from("0.6.1")),
        ("latest", JsonValue::from("0.7.0")),
    ])));

    // Seed a session hash simulating an ACL'd session handoff from the prior binary.
    let handoff_token = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let handoff_hash = sha256_hex(handoff_token.as_bytes());
    shared.seed_session_hashes(vec![handoff_hash.clone()]);
    assert!(shared.verify_session_token(handoff_token));
    assert!(!shared.verify_session_token("wrong-session"));
    assert!(shared.active_session_hashes().contains(&handoff_hash));

    let mut server = ControlServer::start(Arc::clone(&shared), None).unwrap();
    let addr = server.addr();

    let status_resp = bearer_req(addr, "GET", "/api/v1/status", TEST_TOKEN, "");
    assert!(status_resp.starts_with("HTTP/1.1 200 OK"), "{status_resp}");
    let st_json = parse_json_body(&status_resp);
    assert_eq!(
        st_json.get("updated_from").and_then(JsonValue::as_str),
        Some("0.6.1")
    );
    assert_eq!(
        st_json
            .get("update")
            .and_then(|u| u.get("state"))
            .and_then(JsonValue::as_str),
        Some("available")
    );

    let upd_get = bearer_req(addr, "GET", "/api/v1/update", TEST_TOKEN, "");
    assert!(upd_get.starts_with("HTTP/1.1 200 OK"), "{upd_get}");
    let upd_json = parse_json_body(&upd_get);
    assert_eq!(
        upd_json.get("schema").and_then(JsonValue::as_str),
        Some("ap.update/1")
    );
    assert_eq!(
        upd_json
            .get("latest")
            .and_then(|l| l.get("version"))
            .and_then(JsonValue::as_str),
        Some("0.7.0")
    );

    // Cookie from handoff can hit GET /api/v1/update directly.
    let cookie_name = format!("ap_session_{}", addr.port());
    let mut stream = TcpStream::connect(addr).unwrap();
    stream
        .write_all(
            format!(
                "GET /api/v1/update HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nCookie: {cookie_name}={handoff_token}\r\nConnection: close\r\n\r\n",
                addr.port()
            )
            .as_bytes(),
        )
        .unwrap();
    let mut cookie_resp = String::new();
    stream.read_to_string(&mut cookie_resp).unwrap();
    assert!(cookie_resp.starts_with("HTTP/1.1 200 OK"), "{cookie_resp}");

    // Install rejects mismatched version with 409 conflict, accepts matching version.
    let mismatch = bearer_req(
        addr,
        "POST",
        "/api/v1/update/install",
        TEST_TOKEN,
        r#"{"version":"0.6.9","when":"now"}"#,
    );
    assert_error_envelope(&mismatch, "HTTP/1.1 409 Conflict", "conflict");

    let ok_install = bearer_req(
        addr,
        "POST",
        "/api/v1/update/install",
        TEST_TOKEN,
        r#"{"version":"0.7.0","when":"now"}"#,
    );
    assert!(ok_install.starts_with("HTTP/1.1 200 OK"), "{ok_install}");

    for route in [
        "/api/v1/update/check",
        "/api/v1/update/cancel",
        "/api/v1/update/dismiss",
    ] {
        let r = bearer_req(addr, "POST", route, TEST_TOKEN, "{}");
        assert!(r.starts_with("HTTP/1.1 200 OK"), "{route}: {r}");
    }

    // Non-object JSON body on install/dismiss returns 400.
    let bad_body = bearer_req(addr, "POST", "/api/v1/update/install", TEST_TOKEN, "[]");
    assert_error_envelope(&bad_body, "HTTP/1.1 400 Bad Request", "bad_request");

    server.shutdown();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn control_server_strictly_binds_loopback_only() {
    let dir = make_temp_music_dir("loopback_only");
    let shared = SharedControl::new(dir.clone(), "Test DAC");
    shared.set_api_token(TEST_TOKEN.to_string());
    let mut server = ControlServer::start(Arc::clone(&shared), None).unwrap();
    let addr = server.addr();
    assert!(
        addr.ip().is_loopback(),
        "ControlServer must only bind loopback, got {addr}"
    );
    assert_eq!(addr.ip().to_string(), "127.0.0.1");
    assert!(server.url().starts_with("http://127.0.0.1:"));
    server.shutdown();
    let _ = fs::remove_dir_all(&dir);
}
