// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Localhost-only HTTP/1.1 control server strictly decoupled from the audio output thread.
//!
//! Port selection policy:
//! - Starts at a reasonable conventional localhost range (`8085..=8199`).
//! - **Never** binds or touches port `80` or `8080`, and **never** kills or hijacks any
//!   other process listening on a candidate port.
//! - Accurately probes each candidate port (detecting both `127.0.0.1:port` and wildcard
//!   `0.0.0.0:port` / `[::]:port` listeners before binding) and automatically advances to
//!   the next free port when busy.
//!
//! Security & robustness guarantees:
//! - Validates `Host` strictly matches `127.0.0.1:<port>` or `localhost:<port>` (`403` otherwise)
//!   to block DNS rebinding and cross-site GET abuse.
//! - Retires unauthenticated `/action/*` and `/api/status` routes; all state and control live
//!   under `/api/v1/*`, authenticated via Bearer token (CLI/MCP) or an ephemeral single-use-nonce
//!   `HttpOnly; SameSite=Strict` session cookie (Web UI).
//! - Requires exact `Origin` on cookie-authenticated `POST` requests (rejects missing/foreign
//!   `Origin` with `403`), and rejects `Sec-Fetch-Site` when present and not `same-origin`/`none`.
//! - Rejects UNC, verbatim, device-namespace, reserved DOS device, and out-of-root paths before
//!   any filesystem syscall, and requires regular `.flac` files for `/api/v1/play-file`.
//! - Caps headers at 8 KiB, enforces an overall per-request deadline (5 s), and dispatches
//!   connections to bounded short-lived worker threads so slow clients or drives never stall
//!   `/api/v1/status` or `ControlServer::shutdown`.

use std::collections::HashMap;
use std::io::{ErrorKind, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Component, Path, PathBuf, Prefix};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use audiophile_player_core::http1::{
    HttpReadLimits, HttpRequest, read_http_request, write_all_bounded,
};
use audiophile_player_core::json::JsonValue;

use crate::browser::{
    FolderListing, decode_path_token, encode_path_token, list_folder_entries_in_root,
    parse_form_param,
};
use crate::security::{
    extract_unc_share, is_allowed_fetch_dest, is_allowed_fetch_site, is_valid_localhost_host,
    is_valid_localhost_origin, lexically_within_root, normalize_allowed_root,
    normalized_paths_equal, validate_path_syntax_for_root, validate_path_within_root,
    validate_playable_flac_path,
};
use crate::state::{BackendError, ControlCommand, RestartWhen, SharedControl};

const UI_INDEX_HTML: &str = include_str!("../assets/index.html");
const UI_APP_JS: &str = include_str!("../assets/app.js");
const UI_APP_CSS: &str = include_str!("../assets/app.css");
const OPENAPI_JSON: &str = include_str!("../assets/openapi.json");
const UI_CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'";
const UNAUTH_HTML: &str = "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>Audiophile Player</title><link rel=\"stylesheet\" href=\"/app.css\"></head><body><main class=\"card auth-card\"><h1>Audiophile Player</h1><p>Signed out. Open Audiophile Player from the tray icon or desktop shortcut to reconnect.</p><p class=\"muted\"><small>CLI: run <code>audiophile-player open</code>.</small></p></main></body></html>";
const INVALID_NONCE_HTML: &str = "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>Audiophile Player</title><link rel=\"stylesheet\" href=\"/app.css\"></head><body><main class=\"card auth-card\"><h1>Launch link expired</h1><p>This one-time launch link has expired or was already used. Open Audiophile Player from the tray icon or desktop shortcut to reconnect.</p><p class=\"muted\"><small>CLI: run <code>audiophile-player open</code>.</small></p></main></body></html>";

/// Reasonable default localhost port range (avoids 80, 443, 8080; auto-skips busy ports).
pub const DEFAULT_PORT_START: u16 = 8085;
pub const DEFAULT_PORT_END: u16 = 8199;

/// Maximum allowed HTTP request header block size (8 KiB).
pub const MAX_HEADER_BYTES: usize = 8 * 1024;
/// Maximum allowed HTTP request body size (64 KiB, `ap-10` convention).
pub const MAX_BODY_BYTES: usize = 64 * 1024;
/// Overall wall-clock deadline for reading a single HTTP request (prevents trickle slowloris).
pub const REQUEST_READ_DEADLINE: Duration = Duration::from_secs(5);
/// Maximum time a worker will wait on a blocking filesystem browse/validation operation
/// (strictly below `CONNECTION_TOTAL_DEADLINE` so a stalled NAS returns `504 Gateway Timeout`
/// cleanly instead of pinning worker slots or dropping an empty reply).
pub const FS_OP_DEADLINE: Duration = Duration::from_secs(4);
/// Overall wall-clock deadline for an entire HTTP connection (read + browse + chunked write)
/// so slow-reading clients cannot pin worker slots indefinitely.
pub const CONNECTION_TOTAL_DEADLINE: Duration = Duration::from_secs(10);
/// Chunk size used when writing HTTP response bodies under the overall connection deadline.
const RESPONSE_WRITE_CHUNK_BYTES: usize = 16 * 1024;
/// Maximum concurrent connection worker threads.
pub const MAX_CONCURRENT_WORKERS: usize = 16;
/// Maximum concurrent Server-Sent Events (`GET /api/v1/events`) streams so open browser tabs
/// can never starve normal `/api/v1/*` requests.
pub const MAX_CONCURRENT_SSE: usize = 6;
/// Heartbeat interval for idle SSE connections (also detects dead peers promptly).
const SSE_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(15);
/// Check interval for lock-free live DAC peak updates while audio is playing.
const SSE_PLAYING_REFRESH_INTERVAL: Duration = Duration::from_secs(1);
/// Per-write deadline on SSE streams so slow or wedged clients disconnect cleanly.
const SSE_WRITE_DEADLINE: Duration = Duration::from_secs(2);
/// Maximum concurrent blocking filesystem helpers allowed for a single storage root/volume
/// (`MAX_FS_HELPERS_PER_ROOT < MAX_CONCURRENT_WORKERS`), so one stalled NAS share or dead USB
/// drive can NEVER saturate the global helper pool and starve local drives (Review #4 Finding #3).
pub const MAX_FS_HELPERS_PER_ROOT: usize = 4;

#[derive(Default)]
struct FsHelperPoolState {
    total: usize,
    per_root: HashMap<String, usize>,
}

fn fs_helper_pool() -> &'static Mutex<FsHelperPoolState> {
    static POOL: OnceLock<Mutex<FsHelperPoolState>> = OnceLock::new();
    POOL.get_or_init(|| Mutex::new(FsHelperPoolState::default()))
}

fn lexical_volume_key(path: &Path) -> String {
    if let Some((srv, share)) = extract_unc_share(path) {
        return format!("unc:\\\\{srv}\\{share}");
    }
    if let Some(Component::Prefix(p)) = path.components().next() {
        match p.kind() {
            Prefix::Disk(d) | Prefix::VerbatimDisk(d) => {
                return format!("drive:{}", (d as char).to_ascii_lowercase());
            }
            Prefix::Verbatim(v) => {
                return format!("vol:{}", v.to_string_lossy().to_ascii_lowercase());
            }
            _ => {}
        }
    }
    "local".to_string()
}

const REPARSE_KEY_CACHE_MAX_ENTRIES: usize = 512;

fn reparse_key_cache() -> &'static Mutex<HashMap<String, String>> {
    static CACHE: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn has_unsafe_stat_prefix(path: &Path) -> bool {
    let Some(Component::Prefix(p)) = path.components().next() else {
        return false;
    };
    match p.kind() {
        Prefix::DeviceNS(_) => true,
        Prefix::Verbatim(v) => {
            let s = v.to_string_lossy();
            !(s.len() >= 7 && s[..7].eq_ignore_ascii_case("Volume{"))
        }
        _ => false,
    }
}

fn normalized_cache_path_key(path: &Path) -> String {
    path.to_string_lossy()
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_ascii_lowercase()
}

fn lookup_cached_reparse_volume_key(path: &Path) -> Option<String> {
    let Ok(cache) = reparse_key_cache().lock() else {
        return None;
    };
    if cache.is_empty() {
        return None;
    }
    // Check from full path up to ancestors so the deepest cached reparse hop wins.
    let mut cur = path;
    loop {
        let key = normalized_cache_path_key(cur);
        if let Some(bucket) = cache.get(&key) {
            return Some(bucket.clone());
        }
        match cur.parent() {
            Some(parent) if parent != cur => cur = parent,
            _ => break,
        }
    }
    None
}

/// Populate the in-memory reparse bucket cache strictly INSIDE a bounded filesystem worker thread
/// (never on the HTTP connection thread, Review #6 Finding #9).
fn populate_reparse_volume_cache_bounded(path: &Path) {
    if has_unsafe_stat_prefix(path) || extract_unc_share(path).is_some() {
        return;
    }
    let lexical = lexical_volume_key(path);
    let resolved = fs_volume_key_with(path, &|p| {
        if has_unsafe_stat_prefix(p) {
            return None;
        }
        let meta = std::fs::symlink_metadata(p).ok()?;
        if meta.file_type().is_symlink() {
            std::fs::read_link(p).ok()
        } else {
            None
        }
    });
    if resolved != lexical
        && let Ok(mut cache) = reparse_key_cache().lock()
    {
        if cache.len() >= REPARSE_KEY_CACHE_MAX_ENTRIES {
            cache.clear();
        }
        cache.insert(normalized_cache_path_key(path), resolved);
    }
}

/// Pure-lexical pre-validation (ZERO filesystem syscalls) enforcing syntax & allowed-root
/// containment BEFORE any bounded helper thread or bucket lookup runs (Review #6 Finding #9).
fn prevalidate_lexical_path_for_root(
    decoded: &Path,
    allowed_root: &Path,
) -> Result<PathBuf, String> {
    let norm_root = normalize_allowed_root(allowed_root);
    let allowed_unc = extract_unc_share(&norm_root);
    let share_ref = allowed_unc
        .as_ref()
        .map(|(s, sh)| (s.as_str(), sh.as_str()));
    let norm = validate_path_syntax_for_root(decoded, share_ref)?;
    if !lexically_within_root(&norm, &norm_root) {
        return Err(format!(
            "path '{}' escapes allowed music root '{}'",
            norm.display(),
            norm_root.display()
        ));
    }
    Ok(norm)
}

/// Derive a stable volume/share concurrency bucket key for `path` (e.g. `unc:\\nas\music` or
/// `drive:c`) with **ZERO filesystem syscalls** on the HTTP connection thread (Review #6 #9):
/// - Consults the in-memory reparse-target cache (populated strictly inside bounded worker threads)
///   so known local junctions pointing to another volume (e.g. `C:\Music\Usb -> D:\Archive`) are
///   isolated to the target volume's bucket without ever risking an unbounded `symlink_metadata`
///   hang on the HTTP thread.
/// - Falls back immediately to purely lexical [`lexical_volume_key`].
pub fn fs_volume_key(path: &Path) -> String {
    if has_unsafe_stat_prefix(path) || extract_unc_share(path).is_some() {
        return lexical_volume_key(path);
    }
    lookup_cached_reparse_volume_key(path).unwrap_or_else(|| lexical_volume_key(path))
}

fn fs_volume_key_with(
    path: &Path,
    read_reparse_target: &dyn Fn(&Path) -> Option<PathBuf>,
) -> String {
    fn resolve_key(
        path: &Path,
        remaining_hops: usize,
        read_reparse_target: &dyn Fn(&Path) -> Option<PathBuf>,
    ) -> String {
        if has_unsafe_stat_prefix(path)
            || extract_unc_share(path).is_some()
            || audiophile_player_source::library::is_remote_network_dir(path)
        {
            return lexical_volume_key(path);
        }
        if remaining_hops == 0 {
            return lexical_volume_key(path);
        }
        let mut cur = PathBuf::new();
        let mut comps = path.components();
        while let Some(comp) = comps.next() {
            cur.push(comp.as_os_str());
            if matches!(comp, Component::Prefix(_) | Component::RootDir) {
                continue;
            }
            if let Some(target) = read_reparse_target(&cur) {
                let mut next = if target.is_absolute() {
                    target
                } else {
                    cur.parent().map(|p| p.join(&target)).unwrap_or(target)
                };
                for rest in comps {
                    next.push(rest.as_os_str());
                }
                return resolve_key(&next, remaining_hops - 1, read_reparse_target);
            }
        }
        lexical_volume_key(path)
    }

    resolve_key(path, 4, read_reparse_target)
}

/// Run a potentially blocking filesystem validation or directory-listing closure with a strict
/// wall-clock timeout, a per-volume concurrency cap ([`MAX_FS_HELPERS_PER_ROOT`]), and a global
/// cap ([`MAX_CONCURRENT_WORKERS`]) so a stalled NAS/USB drive can never starve local drives or
/// prevent `POST /api/v1/pause` from releasing the DAC.
#[allow(clippy::result_unit_err)]
pub fn run_fs_op_bounded_for_key<T, F>(key: &str, timeout: Duration, op: F) -> Result<T, ()>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    let key_owned = key.to_string();
    {
        let mut pool = fs_helper_pool().lock().unwrap_or_else(|e| e.into_inner());
        let root_active = pool.per_root.get(&key_owned).copied().unwrap_or(0);
        if pool.total >= MAX_CONCURRENT_WORKERS || root_active >= MAX_FS_HELPERS_PER_ROOT {
            return Err(());
        }
        pool.total += 1;
        *pool.per_root.entry(key_owned.clone()).or_insert(0) += 1;
    }

    struct HelperGuard {
        key: String,
    }
    impl Drop for HelperGuard {
        fn drop(&mut self) {
            let mut pool = fs_helper_pool().lock().unwrap_or_else(|e| e.into_inner());
            pool.total = pool.total.saturating_sub(1);
            if let Some(cnt) = pool.per_root.get_mut(&self.key) {
                *cnt = cnt.saturating_sub(1);
                if *cnt == 0 {
                    pool.per_root.remove(&self.key);
                }
            }
        }
    }

    let (tx, rx) = mpsc::sync_channel(1);
    let key_for_thread = key_owned.clone();
    let spawned = thread::Builder::new()
        .name("ap-http-fs".to_string())
        .spawn(move || {
            let _guard = HelperGuard {
                key: key_for_thread,
            };
            let _ = tx.send(op());
        });
    if spawned.is_err() {
        let mut pool = fs_helper_pool().lock().unwrap_or_else(|e| e.into_inner());
        pool.total = pool.total.saturating_sub(1);
        if let Some(cnt) = pool.per_root.get_mut(&key_owned) {
            *cnt = cnt.saturating_sub(1);
            if *cnt == 0 {
                pool.per_root.remove(&key_owned);
            }
        }
        return Err(());
    }

    rx.recv_timeout(timeout).map_err(|_| ())
}

/// Non-destructively check whether another service is already accepting TCP connections
/// on localhost at `port` (catches services bound to `0.0.0.0:port`, `[::]:port`, or
/// `127.0.0.1:port` so Windows' dual-bind quirk cannot hijack another process's traffic).
fn is_localhost_port_accepting(port: u16) -> bool {
    let v4 = SocketAddr::from(([127, 0, 0, 1], port));
    if TcpStream::connect_timeout(&v4, Duration::from_millis(20)).is_ok() {
        return true;
    }
    let v6 = SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], port));
    TcpStream::connect_timeout(&v6, Duration::from_millis(20)).is_ok()
}

/// Bind a localhost `TcpListener` on the first genuinely unused port in `start_port..=end_port`.
///
/// Guarantees:
/// - Never terminates or interferes with existing services.
/// - Detects listeners bound to `0.0.0.0:port`, `[::]:port`, or `127.0.0.1:port` and skips them.
pub fn bind_first_available_port(
    start_port: u16,
    end_port: u16,
) -> Result<(TcpListener, u16), String> {
    if start_port == 0 || start_port > end_port {
        return Err(format!("invalid port range {start_port}..={end_port}"));
    }
    let mut last_err = String::new();
    for port in start_port..=end_port {
        if is_localhost_port_accepting(port) {
            last_err = format!("port {port} is already accepting connections");
            continue;
        }
        match TcpListener::bind(("127.0.0.1", port)) {
            Ok(listener) => return Ok((listener, port)),
            Err(e) => last_err = e.to_string(),
        }
    }
    Err(format!(
        "could not bind any free localhost HTTP port in {start_port}..={end_port}: {last_err}"
    ))
}

/// Running rudimentary HTTP control server handle. Stops cleanly on [`ControlServer::shutdown`] or drop.
pub struct ControlServer {
    addr: SocketAddr,
    shared: Arc<SharedControl>,
    stop: Arc<AtomicBool>,
    active_workers: Arc<AtomicUsize>,
    handle: Option<JoinHandle<()>>,
}

impl ControlServer {
    /// Start the HTTP server on `explicit_port` (if given) or the first free port in
    /// [`DEFAULT_PORT_START`]..=[`DEFAULT_PORT_END`].
    pub fn start(shared: Arc<SharedControl>, explicit_port: Option<u16>) -> Result<Self, String> {
        let (listener, port) = match explicit_port {
            Some(p) => bind_first_available_port(p, p)?,
            None => bind_first_available_port(DEFAULT_PORT_START, DEFAULT_PORT_END)?,
        };
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("failed setting nonblocking listener: {e}"))?;
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let stop = Arc::new(AtomicBool::new(false));
        let active_workers = Arc::new(AtomicUsize::new(0));
        let active_sse = Arc::new(AtomicUsize::new(0));
        let stop_bg = Arc::clone(&stop);
        let workers_bg = Arc::clone(&active_workers);
        let shared_bg = Arc::clone(&shared);

        shared.record_action(format!("HTTP control server listening on http://{addr}"));

        let handle = thread::Builder::new()
            .name("ap-http-control".to_string())
            .spawn(move || serve_loop(listener, port, shared_bg, stop_bg, workers_bg, active_sse))
            .map_err(|e| format!("failed spawning HTTP control thread: {e}"))?;

        Ok(Self {
            addr,
            shared,
            stop,
            active_workers,
            handle: Some(handle),
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.shared.notify_state_waiters();
        // Joining the accept loop drops the TcpListener promptly (within <= 25 ms),
        // releasing the port without blocking on stuck client worker threads.
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        // Give active fast workers a brief grace period to finish writing responses,
        // without ever blocking shutdown indefinitely on a stuck client or dead drive.
        let drain_deadline = Instant::now() + Duration::from_millis(200);
        while self.active_workers.load(Ordering::Acquire) > 0 && Instant::now() < drain_deadline {
            thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for ControlServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct SlotGuard {
    counter: Arc<AtomicUsize>,
}

impl Drop for SlotGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

fn try_acquire_slot(counter: &Arc<AtomicUsize>, max: usize) -> Option<SlotGuard> {
    let mut cur = counter.load(Ordering::Acquire);
    while cur < max {
        match counter.compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => {
                return Some(SlotGuard {
                    counter: Arc::clone(counter),
                });
            }
            Err(observed) => cur = observed,
        }
    }
    None
}

fn serve_loop(
    listener: TcpListener,
    bound_port: u16,
    shared: Arc<SharedControl>,
    stop: Arc<AtomicBool>,
    active_workers: Arc<AtomicUsize>,
    active_sse: Arc<AtomicUsize>,
) {
    while !stop.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((mut stream, _)) => {
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));

                let Some(slot_guard) = try_acquire_slot(&active_workers, MAX_CONCURRENT_WORKERS)
                else {
                    let deadline = Instant::now() + Duration::from_secs(1);
                    json_err(
                        &mut stream,
                        "503 Service Unavailable",
                        "busy",
                        "too many concurrent HTTP requests",
                        deadline,
                        &stop,
                    );
                    continue;
                };

                let shared_w = Arc::clone(&shared);
                let stop_w = Arc::clone(&stop);
                let sse_w = Arc::clone(&active_sse);
                let spawn_res = thread::Builder::new()
                    .name("ap-http-worker".to_string())
                    .spawn(move || {
                        let _guard = slot_guard;
                        handle_connection(&mut stream, bound_port, &shared_w, &sse_w, &stop_w);
                    });
                if spawn_res.is_err() {
                    // `slot_guard` was moved into closure or dropped if spawn failed before moving;
                    // thread::Builder::spawn drops the closure on Err so the slot is released.
                }
            }
            Err(ref e) if e.kind() == ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(25));
            }
            Err(_) => {
                thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

const CONTROL_READ_LIMITS: HttpReadLimits = HttpReadLimits {
    max_header_bytes: MAX_HEADER_BYTES,
    max_body_bytes: MAX_BODY_BYTES,
    first_byte_deadline: REQUEST_READ_DEADLINE,
    read_deadline: REQUEST_READ_DEADLINE,
    allow_chunked: false,
    honor_expect_100: false,
};

enum BoundedValidationError {
    Rejected(String),
    TimedOut,
}

fn text_err(stream: &mut TcpStream, status: &str, msg: &str, deadline: Instant, stop: &AtomicBool) {
    write_response(
        stream,
        status,
        "text/plain; charset=utf-8",
        msg.as_bytes(),
        None,
        deadline,
        stop,
    );
}

fn json_err(
    stream: &mut TcpStream,
    status: &str,
    code: &str,
    msg: impl Into<String>,
    deadline: Instant,
    stop: &AtomicBool,
) {
    json_err_with_fields(stream, status, code, msg, &[], deadline, stop);
}

fn json_err_with_fields(
    stream: &mut TcpStream,
    status: &str,
    code: &str,
    msg: impl Into<String>,
    fields: &[(String, String)],
    deadline: Instant,
    stop: &AtomicBool,
) {
    let mut err_entries = vec![
        ("code", JsonValue::from(code)),
        ("message", JsonValue::from(msg.into())),
    ];
    if !fields.is_empty() {
        let field_map = fields
            .iter()
            .map(|(k, v)| (k.clone(), JsonValue::from(v.as_str())))
            .collect();
        err_entries.push(("fields", JsonValue::Object(field_map)));
    }
    write_json_response(
        stream,
        status,
        &JsonValue::obj(vec![
            ("ok", JsonValue::from(false)),
            ("error", JsonValue::obj(err_entries)),
        ]),
        deadline,
        stop,
    );
}

fn write_backend_error(
    stream: &mut TcpStream,
    err: BackendError,
    deadline: Instant,
    stop: &AtomicBool,
) {
    json_err_with_fields(
        stream,
        err.status,
        &err.code,
        err.message,
        &err.fields,
        deadline,
        stop,
    );
}

fn is_json_content_type(ct: Option<&str>) -> bool {
    let Some(raw) = ct else {
        return false;
    };
    let media_type = raw.split(';').next().unwrap_or("").trim();
    media_type.eq_ignore_ascii_case("application/json")
}

fn login_redirect_location(query: &str) -> &'static str {
    match parse_form_param(query, "view").as_deref() {
        Some("now") => "/#view=now",
        Some("library") => "/#view=library",
        Some("sound") => "/#view=sound",
        Some("settings") => "/#view=settings",
        Some("about") => "/#view=about",
        _ => "/",
    }
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Parse a URL query parameter decoding `%XX` sequences as UTF-8 while preserving literal `+`
/// (so filesystem paths like `C:\Music\Rock+Roll` survive both `%2B` and unencoded `+`).
fn parse_query_param_percent(query: &str, key: &str) -> Result<Option<String>, &'static str> {
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, raw_v) = pair.split_once('=').unwrap_or((pair, ""));
        if k != key {
            continue;
        }
        let bytes = raw_v.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] == b'%' {
                if i + 2 >= bytes.len() {
                    return Err("truncated percent-escape in query parameter");
                }
                let hi =
                    hex_nibble(bytes[i + 1]).ok_or("invalid percent-escape in query parameter")?;
                let lo =
                    hex_nibble(bytes[i + 2]).ok_or("invalid percent-escape in query parameter")?;
                let decoded = (hi << 4) | lo;
                if decoded == 0 {
                    return Err("NUL byte not allowed in query parameter");
                }
                out.push(decoded);
                i += 3;
            } else {
                if bytes[i] == 0 {
                    return Err("NUL byte not allowed in query parameter");
                }
                out.push(bytes[i]);
                i += 1;
            }
        }
        let s = String::from_utf8(out).map_err(|_| "query parameter is not valid UTF-8")?;
        return Ok(Some(s));
    }
    Ok(None)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ApiAuth {
    Bearer,
    SessionCookie(String),
}

fn session_cookie_name(bound_port: u16) -> String {
    format!("ap_session_{bound_port}")
}

fn parse_session_cookie(req: &HttpRequest, bound_port: u16) -> Option<&str> {
    if req.has_duplicate_header("cookie") {
        return None;
    }
    let expected_name = session_cookie_name(bound_port);
    let header = req.header("cookie")?;
    let mut found: Option<&str> = None;
    for part in header.split(';') {
        let trimmed = part.trim();
        if let Some((name, val)) = trimmed.split_once('=')
            && name.trim() == expected_name
        {
            if found.is_some() {
                // Reject duplicate session cookies (fail closed against cookie shadowing).
                return None;
            }
            let v = val.trim();
            if !v.is_empty() {
                found = Some(v);
            }
        }
    }
    found
}

/// Lexical pre-validation + per-volume bounded filesystem validation shared across HTML & `/api/v1`
/// folder/file routes (Review #9 O1).
fn validate_path_bounded(
    raw: &Path,
    allowed_root: &Path,
    is_file: bool,
) -> Result<PathBuf, BoundedValidationError> {
    let prevalidated = prevalidate_lexical_path_for_root(raw, allowed_root)
        .map_err(BoundedValidationError::Rejected)?;
    let root_for_fs = allowed_root.to_path_buf();
    let key = fs_volume_key(&prevalidated);
    match run_fs_op_bounded_for_key(&key, FS_OP_DEADLINE, move || {
        populate_reparse_volume_cache_bounded(&prevalidated);
        if is_file {
            validate_playable_flac_path(&prevalidated, Some(&root_for_fs))
        } else {
            validate_path_within_root(&prevalidated, &root_for_fs)
        }
    }) {
        Ok(Ok(valid)) => Ok(valid),
        Ok(Err(reason)) => Err(BoundedValidationError::Rejected(reason)),
        Err(()) => Err(BoundedValidationError::TimedOut),
    }
}

fn handle_connection(
    stream: &mut TcpStream,
    bound_port: u16,
    shared: &SharedControl,
    active_sse: &Arc<AtomicUsize>,
    stop: &AtomicBool,
) {
    let conn_deadline = Instant::now() + CONNECTION_TOTAL_DEADLINE;
    let req = match read_http_request(stream, &CONTROL_READ_LIMITS, stop) {
        Ok(r) => r,
        Err(err) => {
            if let Some((status, msg)) = err.http_status() {
                use audiophile_player_core::http1::HttpReadError;
                let code = match err {
                    HttpReadError::Timeout => "timeout",
                    HttpReadError::HeaderTooLarge => "header_too_large",
                    HttpReadError::BodyTooLarge => "payload_too_large",
                    HttpReadError::TransferEncodingNotSupported => "not_implemented",
                    _ => "bad_request",
                };
                json_err(stream, status, code, msg, conn_deadline, stop);
                // Signal EOF on our write half before closing so Windows loopback clients
                // can finish reading the error envelope even when unread request body bytes
                // remain in the kernel receive buffer (e.g. 413 Payload Too Large).
                let _ = stream.shutdown(std::net::Shutdown::Write);
            }
            return;
        }
    };

    let (path, query) = req
        .target
        .split_once('?')
        .unwrap_or((req.target.as_str(), ""));
    let is_api_v1 = path.starts_with("/api/v1/");

    // Strict `Host` validation blocks DNS rebinding and cross-site GET/POST abuse.
    let valid_host = !req.has_duplicate_header("host")
        && req
            .header("host")
            .is_some_and(|h| is_valid_localhost_host(h, bound_port));
    if !valid_host {
        if is_api_v1 {
            json_err(
                stream,
                "403 Forbidden",
                "forbidden",
                "invalid Host header",
                conn_deadline,
                stop,
            );
        } else {
            text_err(
                stream,
                "403 Forbidden",
                "Forbidden: invalid Host header",
                conn_deadline,
                stop,
            );
        }
        return;
    }

    // Block framing / clickjacking attempts (iframe, frame, object, embed) on EVERY route.
    if req
        .header("sec-fetch-dest")
        .is_some_and(|dest| !is_allowed_fetch_dest(dest))
    {
        if is_api_v1 {
            json_err(
                stream,
                "403 Forbidden",
                "forbidden",
                "embedded framing rejected",
                conn_deadline,
                stop,
            );
        } else {
            text_err(
                stream,
                "403 Forbidden",
                "Forbidden: embedded framing rejected",
                conn_deadline,
                stop,
            );
        }
        return;
    }

    let allowed_root = shared.allowed_root();

    // Authenticated JSON API (`/api/v1/*`) used by Web UI, CLI lifecycle commands, and MCP.
    if is_api_v1 {
        handle_api_v1(
            stream,
            &req,
            bound_port,
            path,
            query,
            shared,
            active_sse,
            &allowed_root,
            conn_deadline,
            stop,
        );
        return;
    }

    match (req.method.as_str(), path) {
        ("GET", "/login") => {
            if req.has_duplicate_header("sec-fetch-site")
                || req
                    .header("sec-fetch-site")
                    .is_some_and(|site| !is_allowed_fetch_site(site))
            {
                text_err(
                    stream,
                    "403 Forbidden",
                    "Forbidden: cross-site login rejected",
                    conn_deadline,
                    stop,
                );
                return;
            }
            let nonce = parse_form_param(query, "nonce").unwrap_or_default();
            match shared.consume_login_nonce_and_create_session(&nonce) {
                Ok(Some(session)) => {
                    let cookie_name = session_cookie_name(bound_port);
                    let cookie =
                        format!("{cookie_name}={session}; HttpOnly; SameSite=Strict; Path=/");
                    let location = login_redirect_location(query);
                    write_response_ext(
                        stream,
                        "303 See Other",
                        "text/plain; charset=utf-8",
                        b"OK",
                        Some(location),
                        "no-store",
                        UI_CSP,
                        Some(&cookie),
                        Some("no-referrer"),
                        conn_deadline,
                        stop,
                    );
                }
                Ok(None) => {
                    write_response_ext(
                        stream,
                        "403 Forbidden",
                        "text/html; charset=utf-8",
                        INVALID_NONCE_HTML.as_bytes(),
                        None,
                        "no-store",
                        UI_CSP,
                        None,
                        Some("no-referrer"),
                        conn_deadline,
                        stop,
                    );
                }
                Err(err) => text_err(
                    stream,
                    "500 Internal Server Error",
                    &format!("session creation error: {err}"),
                    conn_deadline,
                    stop,
                ),
            }
        }
        ("GET", "/") => {
            let has_session = parse_session_cookie(&req, bound_port)
                .is_some_and(|token| shared.verify_session_token(token));
            if has_session {
                write_response_ext(
                    stream,
                    "200 OK",
                    "text/html; charset=utf-8",
                    UI_INDEX_HTML.as_bytes(),
                    None,
                    "no-cache",
                    UI_CSP,
                    None,
                    Some("no-referrer"),
                    conn_deadline,
                    stop,
                );
            } else {
                write_response_ext(
                    stream,
                    "200 OK",
                    "text/html; charset=utf-8",
                    UNAUTH_HTML.as_bytes(),
                    None,
                    "no-store",
                    UI_CSP,
                    None,
                    Some("no-referrer"),
                    conn_deadline,
                    stop,
                );
            }
        }
        ("GET", "/app.js") => {
            write_response_ext(
                stream,
                "200 OK",
                "application/javascript; charset=utf-8",
                UI_APP_JS.as_bytes(),
                None,
                "no-cache",
                UI_CSP,
                None,
                Some("no-referrer"),
                conn_deadline,
                stop,
            );
        }
        ("GET", "/app.css") => {
            write_response_ext(
                stream,
                "200 OK",
                "text/css; charset=utf-8",
                UI_APP_CSS.as_bytes(),
                None,
                "no-cache",
                UI_CSP,
                None,
                Some("no-referrer"),
                conn_deadline,
                stop,
            );
        }
        _ => text_err(stream, "404 Not Found", "Not Found", conn_deadline, stop),
    }
}

fn path_display_name(path: &Path) -> String {
    path.file_name()
        .filter(|n| !n.is_empty())
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}

fn build_browse_json(listing: &FolderListing, allowed_root: &Path) -> JsonValue {
    let norm_root = normalize_allowed_root(allowed_root);
    let mut crumbs = Vec::new();
    let mut cur = listing.current_dir.clone();
    loop {
        if !lexically_within_root(&cur, &norm_root) {
            break;
        }
        crumbs.push(JsonValue::obj(vec![
            ("token", JsonValue::from(encode_path_token(&cur))),
            ("name", JsonValue::from(path_display_name(&cur))),
        ]));
        if normalized_paths_equal(&cur, &norm_root) {
            break;
        }
        match cur.parent() {
            Some(parent) if parent != cur => cur = parent.to_path_buf(),
            _ => break,
        }
    }
    crumbs.reverse();

    let parent_json = match &listing.parent_dir {
        Some(p) => JsonValue::obj(vec![
            ("token", JsonValue::from(encode_path_token(p))),
            ("name", JsonValue::from(path_display_name(p))),
        ]),
        None => JsonValue::Null,
    };

    let subdirs_json = listing
        .subdirs
        .iter()
        .map(|p| {
            JsonValue::obj(vec![
                ("token", JsonValue::from(encode_path_token(p))),
                ("name", JsonValue::from(path_display_name(p))),
            ])
        })
        .collect();

    let files_json = listing
        .flac_files
        .iter()
        .map(|p| {
            JsonValue::obj(vec![
                ("token", JsonValue::from(encode_path_token(p))),
                ("name", JsonValue::from(path_display_name(p))),
            ])
        })
        .collect();

    JsonValue::obj(vec![
        ("schema", JsonValue::from("ap.browse/1")),
        (
            "dir",
            JsonValue::obj(vec![
                (
                    "token",
                    JsonValue::from(encode_path_token(&listing.current_dir)),
                ),
                (
                    "display",
                    JsonValue::from(listing.current_dir.to_string_lossy().into_owned()),
                ),
            ]),
        ),
        ("parent", parent_json),
        ("breadcrumbs", JsonValue::Array(crumbs)),
        ("subdirs", JsonValue::Array(subdirs_json)),
        ("files", JsonValue::Array(files_json)),
        ("error", JsonValue::opt_str(listing.error.as_deref())),
    ])
}

fn write_json_response(
    stream: &mut TcpStream,
    status: &str,
    payload: &JsonValue,
    deadline: Instant,
    stop: &AtomicBool,
) {
    let body = payload.to_compact_string();
    write_response_ext(
        stream,
        status,
        "application/json; charset=utf-8",
        body.as_bytes(),
        None,
        "no-store",
        "frame-ancestors 'none'",
        None,
        Some("no-referrer"),
        deadline,
        stop,
    );
}

#[allow(clippy::too_many_arguments)]
fn handle_api_v1(
    stream: &mut TcpStream,
    req: &HttpRequest,
    bound_port: u16,
    path: &str,
    query: &str,
    shared: &SharedControl,
    active_sse: &Arc<AtomicUsize>,
    allowed_root: &Path,
    deadline: Instant,
    stop: &AtomicBool,
) {
    let auth = if shared.verify_bearer_token(req.header("authorization")) {
        ApiAuth::Bearer
    } else if let Some(tok) =
        parse_session_cookie(req, bound_port).filter(|tok| shared.verify_session_token(tok))
    {
        ApiAuth::SessionCookie(tok.to_string())
    } else {
        json_err(
            stream,
            "401 Unauthorized",
            "unauthorized",
            "unauthorized: missing or invalid Bearer token or session cookie",
            deadline,
            stop,
        );
        return;
    };

    if req.has_duplicate_header("origin") || req.has_duplicate_header("sec-fetch-site") {
        json_err(
            stream,
            "403 Forbidden",
            "forbidden",
            "duplicate Origin or Sec-Fetch-Site header rejected",
            deadline,
            stop,
        );
        return;
    }

    if req.method == "POST" {
        match &auth {
            ApiAuth::SessionCookie(_) => {
                // Cookie-authenticated POST requires exact Origin; Sec-Fetch-Site is enforced when
                // present (older browsers / WebViews omit it; ap-2 F7).
                let valid_origin = req
                    .header("origin")
                    .is_some_and(|origin| is_valid_localhost_origin(origin, bound_port));
                if !valid_origin {
                    json_err(
                        stream,
                        "403 Forbidden",
                        "forbidden",
                        "missing or invalid Origin header for cookie-authenticated POST",
                        deadline,
                        stop,
                    );
                    return;
                }
                if req
                    .header("sec-fetch-site")
                    .is_some_and(|site| !is_allowed_fetch_site(site))
                {
                    json_err(
                        stream,
                        "403 Forbidden",
                        "forbidden",
                        "cross-site Sec-Fetch-Site header rejected for cookie-authenticated POST",
                        deadline,
                        stop,
                    );
                    return;
                }
            }
            ApiAuth::Bearer => {
                if req
                    .header("origin")
                    .is_some_and(|origin| !is_valid_localhost_origin(origin, bound_port))
                {
                    json_err(
                        stream,
                        "403 Forbidden",
                        "forbidden",
                        "cross-origin POST rejected",
                        deadline,
                        stop,
                    );
                    return;
                }
                if req
                    .header("sec-fetch-site")
                    .is_some_and(|site| !is_allowed_fetch_site(site))
                {
                    json_err(
                        stream,
                        "403 Forbidden",
                        "forbidden",
                        "cross-site POST rejected",
                        deadline,
                        stop,
                    );
                    return;
                }
            }
        }
    } else if req
        .header("sec-fetch-site")
        .is_some_and(|site| !is_allowed_fetch_site(site))
    {
        json_err(
            stream,
            "403 Forbidden",
            "forbidden",
            "cross-site API request rejected",
            deadline,
            stop,
        );
        return;
    }

    let body_str = req.body_lossy();
    if req.method == "POST"
        && (!body_str.is_empty() || req.header("content-type").is_some())
        && !is_json_content_type(req.header("content-type"))
    {
        json_err(
            stream,
            "415 Unsupported Media Type",
            "unsupported_media_type",
            "expected Content-Type: application/json",
            deadline,
            stop,
        );
        return;
    }
    match (req.method.as_str(), path) {
        ("GET", "/api/v1/status") => {
            write_json_response(
                stream,
                "200 OK",
                &shared.api_v1_status_json(),
                deadline,
                stop,
            );
        }
        ("GET", "/api/v1/queue") => {
            let n = match parse_form_param(query, "n") {
                Some(raw) if !raw.trim().is_empty() => match raw.trim().parse::<usize>() {
                    Ok(v) if (1..=100).contains(&v) => v,
                    _ => {
                        json_err(
                            stream,
                            "400 Bad Request",
                            "bad_request",
                            "invalid 'n' parameter; expected integer in 1..=100",
                            deadline,
                            stop,
                        );
                        return;
                    }
                },
                _ => 10,
            };
            let q = shared.queue_state();
            let capped: Vec<PathBuf> = q.paths.iter().take(n).cloned().collect();
            let meta_for_first = q.current_meta.clone();
            let need_tags: Vec<(usize, PathBuf)> = capped
                .iter()
                .enumerate()
                .filter(|(idx, p)| {
                    !(*idx == 0 && q.current_index == 0 && meta_for_first.is_some())
                        && audiophile_player_source::library::is_flac_path(p)
                })
                .map(|(idx, p)| (idx, p.clone()))
                .collect();
            let mut tags_by_idx: HashMap<usize, (Option<String>, Option<String>)> = HashMap::new();
            if !need_tags.is_empty() {
                let key = need_tags
                    .first()
                    .map(|(_, p)| fs_volume_key(p))
                    .unwrap_or_else(|| "local".to_string());
                if let Ok(read_tags) =
                    run_fs_op_bounded_for_key(&key, Duration::from_secs(1), move || {
                        let mut out = Vec::with_capacity(need_tags.len());
                        for (idx, p) in need_tags {
                            if let Some(m) =
                                audiophile_player_source::flac::read_flac_vorbis_metadata(&p)
                            {
                                out.push((idx, (m.title, m.artist)));
                            }
                        }
                        out
                    })
                {
                    for (idx, pair) in read_tags {
                        tags_by_idx.insert(idx, pair);
                    }
                }
            }
            let items: Vec<JsonValue> = capped
                .iter()
                .enumerate()
                .map(|(idx, p)| {
                    let (title, artist) = if idx == 0
                        && q.current_index == 0
                        && let Some(ref m) = meta_for_first
                    {
                        (m.title.clone(), m.artist.clone())
                    } else {
                        tags_by_idx.get(&idx).cloned().unwrap_or((None, None))
                    };
                    JsonValue::obj(vec![
                        ("token", JsonValue::from(encode_path_token(p))),
                        ("name", JsonValue::from(path_display_name(p))),
                        ("title", JsonValue::opt_str(title.as_deref())),
                        ("artist", JsonValue::opt_str(artist.as_deref())),
                    ])
                })
                .collect();
            let payload = JsonValue::obj(vec![
                ("schema", JsonValue::from("ap.queue/1")),
                ("order", JsonValue::from(q.order.as_str())),
                (
                    "folder",
                    if q.folder.as_os_str().is_empty() {
                        JsonValue::Null
                    } else {
                        JsonValue::from(q.folder.to_string_lossy().into_owned())
                    },
                ),
                ("current_index", JsonValue::from(q.current_index)),
                ("items", JsonValue::Array(items)),
            ]);
            write_json_response(stream, "200 OK", &payload, deadline, stop);
        }
        ("GET", route @ ("/api/v1/art/current" | "/api/v1/art")) => {
            let token_param = if route == "/api/v1/art" {
                match parse_query_param_percent(query, "token") {
                    Ok(v) => v.filter(|s| !s.trim().is_empty()),
                    Err(msg) => {
                        json_err(
                            stream,
                            "400 Bad Request",
                            "bad_request",
                            msg,
                            deadline,
                            stop,
                        );
                        return;
                    }
                }
            } else {
                None
            };
            let target_opt = if let Some(tok) = token_param {
                let decoded = match decode_path_token(&tok) {
                    Ok(p) => p,
                    Err(reason) => {
                        json_err(
                            stream,
                            "400 Bad Request",
                            "bad_request",
                            format!("invalid art token: {reason}"),
                            deadline,
                            stop,
                        );
                        return;
                    }
                };
                match validate_path_bounded(&decoded, allowed_root, true) {
                    Ok(valid) => Some(valid),
                    Err(BoundedValidationError::Rejected(reason)) => {
                        json_err(
                            stream,
                            "403 Forbidden",
                            "path_rejected",
                            format!("rejected art path: {reason}"),
                            deadline,
                            stop,
                        );
                        return;
                    }
                    Err(BoundedValidationError::TimedOut) => {
                        json_err(
                            stream,
                            "504 Gateway Timeout",
                            "busy",
                            "storage timed out validating art path",
                            deadline,
                            stop,
                        );
                        return;
                    }
                }
            } else {
                shared.current_art_path()
            };
            let Some(target) = target_opt else {
                write_response_ext(
                    stream,
                    "204 No Content",
                    "application/octet-stream",
                    b"",
                    None,
                    "no-store",
                    "frame-ancestors 'none'",
                    None,
                    Some("no-referrer"),
                    deadline,
                    stop,
                );
                return;
            };
            let key = fs_volume_key(&target);
            match run_fs_op_bounded_for_key(&key, FS_OP_DEADLINE, move || {
                audiophile_player_source::flac::extract_flac_embedded_picture(&target)
            }) {
                Ok(Ok(Some(pic))) => {
                    write_response_ext(
                        stream,
                        "200 OK",
                        pic.mime,
                        &pic.data,
                        None,
                        "private, max-age=3600",
                        "frame-ancestors 'none'",
                        None,
                        Some("no-referrer"),
                        deadline,
                        stop,
                    );
                }
                Ok(Ok(None)) | Ok(Err(_)) => {
                    write_response_ext(
                        stream,
                        "204 No Content",
                        "application/octet-stream",
                        b"",
                        None,
                        "no-store",
                        "frame-ancestors 'none'",
                        None,
                        Some("no-referrer"),
                        deadline,
                        stop,
                    );
                }
                Err(()) => {
                    json_err(
                        stream,
                        "504 Gateway Timeout",
                        "busy",
                        "storage timed out reading album art",
                        deadline,
                        stop,
                    );
                }
            }
        }
        ("GET", "/api/v1/events") => {
            let session_tok = match &auth {
                ApiAuth::SessionCookie(tok) => Some(tok.as_str()),
                ApiAuth::Bearer => None,
            };
            stream_sse_events(stream, shared, active_sse, session_tok, deadline, stop);
        }
        ("GET", "/api/v1/openapi.json") => {
            write_response_ext(
                stream,
                "200 OK",
                "application/json; charset=utf-8",
                OPENAPI_JSON.as_bytes(),
                None,
                "no-store",
                "frame-ancestors 'none'",
                None,
                Some("no-referrer"),
                deadline,
                stop,
            );
        }
        ("GET", "/api/v1/browse") => {
            let raw_dir_param = parse_form_param(query, "dir").filter(|s| !s.trim().is_empty());
            let fallback_dir = shared.snapshot().active_folder;
            let prevalidated_dir = if let Some(raw) = raw_dir_param.as_deref() {
                let decoded = match decode_path_token(raw) {
                    Ok(p) => p,
                    Err(reason) => {
                        json_err(
                            stream,
                            "400 Bad Request",
                            "bad_request",
                            format!("invalid dir token: {reason}"),
                            deadline,
                            stop,
                        );
                        return;
                    }
                };
                match prevalidate_lexical_path_for_root(&decoded, allowed_root) {
                    Ok(norm) => norm,
                    Err(reason) => {
                        json_err(
                            stream,
                            "403 Forbidden",
                            "path_rejected",
                            format!("forbidden path: {reason}"),
                            deadline,
                            stop,
                        );
                        return;
                    }
                }
            } else {
                fallback_dir.clone()
            };

            let root_for_fs = allowed_root.to_path_buf();
            let fs_key = fs_volume_key(&prevalidated_dir);
            let has_raw_dir = raw_dir_param.is_some();
            let fs_res = run_fs_op_bounded_for_key(&fs_key, FS_OP_DEADLINE, move || {
                let browse_dir = if has_raw_dir {
                    match validate_path_within_root(&prevalidated_dir, &root_for_fs) {
                        Ok(valid) => {
                            populate_reparse_volume_cache_bounded(&valid);
                            valid
                        }
                        Err(reason) => return Err(reason),
                    }
                } else {
                    fallback_dir
                };
                Ok(list_folder_entries_in_root(&browse_dir, &root_for_fs))
            });
            match fs_res {
                Ok(Ok(listing)) => {
                    let payload = build_browse_json(&listing, allowed_root);
                    write_json_response(stream, "200 OK", &payload, deadline, stop);
                }
                Ok(Err(reason)) => json_err(
                    stream,
                    "403 Forbidden",
                    "path_rejected",
                    format!("forbidden path: {reason}"),
                    deadline,
                    stop,
                ),
                Err(()) => json_err(
                    stream,
                    "504 Gateway Timeout",
                    "busy",
                    "storage timed out or is busy while reading folder",
                    deadline,
                    stop,
                ),
            }
        }
        (
            "POST",
            route @ ("/api/v1/pause" | "/api/v1/resume" | "/api/v1/next" | "/api/v1/previous"),
        ) => {
            let (cmd, action) = match route {
                "/api/v1/pause" => (ControlCommand::Pause, "pause"),
                "/api/v1/resume" => (ControlCommand::Resume, "resume"),
                "/api/v1/previous" => (ControlCommand::Previous, "previous"),
                _ => (ControlCommand::Next, "next"),
            };
            shared.submit_command(cmd);
            write_json_response(
                stream,
                "200 OK",
                &JsonValue::obj(vec![
                    ("schema", JsonValue::from("ap.action/1")),
                    ("ok", JsonValue::from(true)),
                    ("action", JsonValue::from(action)),
                ]),
                deadline,
                stop,
            );
        }
        ("POST", "/api/v1/seek") => {
            const MAX_SEEK_S: f64 = 604_800.0; // 7 days
            let body_json = match JsonValue::parse(&body_str) {
                Ok(v) => v,
                Err(err) => {
                    json_err(
                        stream,
                        "400 Bad Request",
                        "bad_request",
                        format!("invalid JSON body: {err}"),
                        deadline,
                        stop,
                    );
                    return;
                }
            };
            let Some(raw_pos) = body_json.get("position_s").and_then(JsonValue::as_f64) else {
                json_err(
                    stream,
                    "400 Bad Request",
                    "bad_request",
                    "missing or non-numeric 'position_s' field",
                    deadline,
                    stop,
                );
                return;
            };
            if !raw_pos.is_finite() || raw_pos < 0.0 || raw_pos > MAX_SEEK_S {
                json_err(
                    stream,
                    "400 Bad Request",
                    "bad_request",
                    format!("invalid 'position_s'; expected finite number in 0..={MAX_SEEK_S}"),
                    deadline,
                    stop,
                );
                return;
            }
            let snap = shared.snapshot();
            if !snap.is_playing || shared.has_pending_pause_or_play() {
                json_err(
                    stream,
                    "409 Conflict",
                    "not_playing",
                    if !snap.is_playing {
                        "cannot seek while paused"
                    } else {
                        "cannot seek while a pause or track transition is pending"
                    },
                    deadline,
                    stop,
                );
                return;
            }
            let clamped_s = match snap.duration_s {
                Some(dur) if dur.is_finite() && dur > 0.0 => raw_pos.min(dur),
                _ => raw_pos,
            };
            let position_ms = (clamped_s * 1000.0).round() as u64;
            let rounded_s = (position_ms as f64) / 1000.0;
            shared.submit_command(ControlCommand::SeekMs(position_ms));
            write_json_response(
                stream,
                "200 OK",
                &JsonValue::obj(vec![
                    ("schema", JsonValue::from("ap.action/1")),
                    ("ok", JsonValue::from(true)),
                    ("action", JsonValue::from("seek")),
                    ("position_s", JsonValue::from(rounded_s)),
                ]),
                deadline,
                stop,
            );
        }
        ("POST", "/api/v1/play") => {
            let parsed = if body_str.trim().is_empty() {
                Ok(JsonValue::Object(Vec::new()))
            } else {
                JsonValue::parse(&body_str)
            };
            let body_json = match parsed {
                Ok(v) => v,
                Err(err) => {
                    json_err(
                        stream,
                        "400 Bad Request",
                        "bad_request",
                        format!("invalid JSON body: {err}"),
                        deadline,
                        stop,
                    );
                    return;
                }
            };
            let order = body_json
                .get("order")
                .and_then(JsonValue::as_str)
                .unwrap_or("random")
                .to_ascii_lowercase();
            let dir_token = body_json.get("dir_token").and_then(JsonValue::as_str);
            let raw_folder = body_json.get("folder").and_then(JsonValue::as_str);
            let start_file_token = body_json
                .get("start_file_token")
                .and_then(JsonValue::as_str)
                .filter(|s| !s.trim().is_empty());
            if dir_token.is_some() && raw_folder.is_some() {
                json_err(
                    stream,
                    "400 Bad Request",
                    "bad_request",
                    "provide either 'dir_token' or 'folder', not both",
                    deadline,
                    stop,
                );
                return;
            }
            let valid_start = if let Some(stok) = start_file_token {
                let decoded_start = match decode_path_token(stok) {
                    Ok(p) => p,
                    Err(reason) => {
                        json_err(
                            stream,
                            "400 Bad Request",
                            "bad_request",
                            format!("invalid 'start_file_token': {reason}"),
                            deadline,
                            stop,
                        );
                        return;
                    }
                };
                match validate_path_bounded(&decoded_start, allowed_root, true) {
                    Ok(p) => Some(p),
                    Err(BoundedValidationError::Rejected(reason)) => {
                        json_err(
                            stream,
                            "403 Forbidden",
                            "path_rejected",
                            format!("rejected start file: {reason}"),
                            deadline,
                            stop,
                        );
                        return;
                    }
                    Err(BoundedValidationError::TimedOut) => {
                        json_err(
                            stream,
                            "504 Gateway Timeout",
                            "busy",
                            "storage timed out validating start file",
                            deadline,
                            stop,
                        );
                        return;
                    }
                }
            } else {
                None
            };
            let folder_raw = if let Some(tok) = dir_token {
                match decode_path_token(tok) {
                    Ok(p) => p,
                    Err(reason) => {
                        json_err(
                            stream,
                            "400 Bad Request",
                            "bad_request",
                            format!("invalid 'dir_token': {reason}"),
                            deadline,
                            stop,
                        );
                        return;
                    }
                }
            } else if let Some(f) = raw_folder {
                PathBuf::from(f)
            } else if let Some(ref sf) = valid_start {
                sf.parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| shared.snapshot().active_folder)
            } else {
                shared.snapshot().active_folder
            };

            let valid_dir = match validate_path_bounded(&folder_raw, allowed_root, false) {
                Ok(d) => d,
                Err(BoundedValidationError::Rejected(reason)) => {
                    json_err(
                        stream,
                        "403 Forbidden",
                        "path_rejected",
                        format!("forbidden folder: {reason}"),
                        deadline,
                        stop,
                    );
                    return;
                }
                Err(BoundedValidationError::TimedOut) => {
                    json_err(
                        stream,
                        "504 Gateway Timeout",
                        "busy",
                        "storage timed out validating folder",
                        deadline,
                        stop,
                    );
                    return;
                }
            };
            if let Some(ref sf) = valid_start
                && !lexically_within_root(sf, &valid_dir)
            {
                json_err(
                    stream,
                    "400 Bad Request",
                    "bad_request",
                    "start_file_token must be inside the requested folder",
                    deadline,
                    stop,
                );
                return;
            }
            match (order.as_str(), valid_start) {
                ("sequential", Some(sf)) => {
                    shared.submit_command(ControlCommand::PlaySequentialFrom {
                        dir: valid_dir.clone(),
                        start_file: sf,
                    })
                }
                ("random", Some(sf)) => shared.submit_command(ControlCommand::PlayRandomFrom {
                    dir: valid_dir.clone(),
                    start_file: sf,
                }),
                ("sequential", None) => {
                    shared.submit_command(ControlCommand::PlaySequential(valid_dir.clone()))
                }
                ("random", None) => {
                    shared.submit_command(ControlCommand::PlayRandom(valid_dir.clone()))
                }
                (other, _) => {
                    json_err(
                        stream,
                        "400 Bad Request",
                        "bad_request",
                        format!("invalid order '{other}'; expected random or sequential"),
                        deadline,
                        stop,
                    );
                    return;
                }
            }
            write_json_response(
                stream,
                "200 OK",
                &JsonValue::obj(vec![
                    ("schema", JsonValue::from("ap.action/1")),
                    ("ok", JsonValue::from(true)),
                    ("action", JsonValue::from("play")),
                    ("order", JsonValue::from(order)),
                    (
                        "folder",
                        JsonValue::from(valid_dir.to_string_lossy().into_owned()),
                    ),
                ]),
                deadline,
                stop,
            );
        }
        ("POST", "/api/v1/play-file") => {
            let body_json = match JsonValue::parse(&body_str) {
                Ok(v) => v,
                Err(err) => {
                    json_err(
                        stream,
                        "400 Bad Request",
                        "bad_request",
                        format!("invalid JSON body: {err}"),
                        deadline,
                        stop,
                    );
                    return;
                }
            };
            let file_token = body_json.get("file_token").and_then(JsonValue::as_str);
            let raw_path = body_json.get("path").and_then(JsonValue::as_str);
            let target_path = match (file_token, raw_path) {
                (Some(_), Some(_)) => {
                    json_err(
                        stream,
                        "400 Bad Request",
                        "bad_request",
                        "provide either 'file_token' or 'path', not both",
                        deadline,
                        stop,
                    );
                    return;
                }
                (Some(tok), None) => match decode_path_token(tok) {
                    Ok(p) => p,
                    Err(reason) => {
                        json_err(
                            stream,
                            "400 Bad Request",
                            "bad_request",
                            format!("invalid 'file_token': {reason}"),
                            deadline,
                            stop,
                        );
                        return;
                    }
                },
                (None, Some(p)) => PathBuf::from(p),
                (None, None) => {
                    json_err(
                        stream,
                        "400 Bad Request",
                        "bad_request",
                        "missing 'file_token' or 'path' field",
                        deadline,
                        stop,
                    );
                    return;
                }
            };
            let valid_file = match validate_path_bounded(&target_path, allowed_root, true) {
                Ok(p) => p,
                Err(BoundedValidationError::Rejected(reason)) => {
                    json_err(
                        stream,
                        "403 Forbidden",
                        "path_rejected",
                        format!("rejected file path: {reason}"),
                        deadline,
                        stop,
                    );
                    return;
                }
                Err(BoundedValidationError::TimedOut) => {
                    json_err(
                        stream,
                        "504 Gateway Timeout",
                        "busy",
                        "storage timed out validating file",
                        deadline,
                        stop,
                    );
                    return;
                }
            };
            shared.submit_command(ControlCommand::PlayFile(valid_file.clone()));
            write_json_response(
                stream,
                "200 OK",
                &JsonValue::obj(vec![
                    ("schema", JsonValue::from("ap.action/1")),
                    ("ok", JsonValue::from(true)),
                    ("action", JsonValue::from("play_file")),
                    (
                        "path",
                        JsonValue::from(valid_file.to_string_lossy().into_owned()),
                    ),
                ]),
                deadline,
                stop,
            );
        }
        ("POST", "/api/v1/login-nonce") => {
            if auth != ApiAuth::Bearer {
                json_err(
                    stream,
                    "403 Forbidden",
                    "forbidden",
                    "login-nonce requires Bearer authentication",
                    deadline,
                    stop,
                );
                return;
            }
            match shared.issue_login_nonce() {
                Ok(nonce) => {
                    let ui_url = format!("http://127.0.0.1:{bound_port}/login?nonce={nonce}");
                    write_json_response(
                        stream,
                        "200 OK",
                        &JsonValue::obj(vec![
                            ("schema", JsonValue::from("ap.login_nonce/1")),
                            ("ok", JsonValue::from(true)),
                            ("ui_url", JsonValue::from(ui_url)),
                        ]),
                        deadline,
                        stop,
                    );
                }
                Err(err) => json_err(
                    stream,
                    "500 Internal Server Error",
                    "internal_error",
                    format!("failed issuing login nonce: {err}"),
                    deadline,
                    stop,
                ),
            }
        }
        ("GET", "/api/v1/devices") => {
            let Some(backend) = shared.backend() else {
                json_err(
                    stream,
                    "404 Not Found",
                    "not_found",
                    "unknown API route GET /api/v1/devices",
                    deadline,
                    stop,
                );
                return;
            };
            match backend.devices_get() {
                Ok(payload) => write_json_response(stream, "200 OK", &payload, deadline, stop),
                Err(err) => write_backend_error(stream, err, deadline, stop),
            }
        }
        ("GET", "/api/v1/folders") => {
            let Some(backend) = shared.backend() else {
                json_err(
                    stream,
                    "404 Not Found",
                    "not_found",
                    "unknown API route GET /api/v1/folders",
                    deadline,
                    stop,
                );
                return;
            };
            let raw_path = match parse_query_param_percent(query, "path") {
                Ok(p) => p.filter(|s| !s.trim().is_empty()),
                Err(msg) => {
                    json_err(
                        stream,
                        "400 Bad Request",
                        "bad_request",
                        msg,
                        deadline,
                        stop,
                    );
                    return;
                }
            };
            match backend.folders_list(raw_path.as_deref()) {
                Ok(payload) => write_json_response(stream, "200 OK", &payload, deadline, stop),
                Err(err) => write_backend_error(stream, err, deadline, stop),
            }
        }
        ("GET", "/api/v1/settings") => {
            let Some(backend) = shared.backend() else {
                json_err(
                    stream,
                    "404 Not Found",
                    "not_found",
                    "unknown API route GET /api/v1/settings",
                    deadline,
                    stop,
                );
                return;
            };
            match backend.settings_get() {
                Ok(payload) => write_json_response(stream, "200 OK", &payload, deadline, stop),
                Err(err) => write_backend_error(stream, err, deadline, stop),
            }
        }
        ("POST", "/api/v1/settings") => {
            let Some(backend) = shared.backend() else {
                json_err(
                    stream,
                    "404 Not Found",
                    "not_found",
                    "unknown API route POST /api/v1/settings",
                    deadline,
                    stop,
                );
                return;
            };
            let body_json = match JsonValue::parse(&body_str) {
                Ok(v) if matches!(v, JsonValue::Object(_)) => v,
                Ok(_) => {
                    json_err(
                        stream,
                        "400 Bad Request",
                        "bad_request",
                        "settings JSON body must be an object",
                        deadline,
                        stop,
                    );
                    return;
                }
                Err(err) => {
                    json_err(
                        stream,
                        "400 Bad Request",
                        "bad_request",
                        format!("invalid JSON body: {err}"),
                        deadline,
                        stop,
                    );
                    return;
                }
            };
            match backend.settings_apply(&body_json) {
                Ok(payload) => write_json_response(stream, "200 OK", &payload, deadline, stop),
                Err(err) => write_backend_error(stream, err, deadline, stop),
            }
        }
        ("POST", "/api/v1/engine/restart") => {
            let Some(backend) = shared.backend() else {
                json_err(
                    stream,
                    "404 Not Found",
                    "not_found",
                    "unknown API route POST /api/v1/engine/restart",
                    deadline,
                    stop,
                );
                return;
            };
            let mut when = "now".to_string();
            if !body_str.trim().is_empty() {
                let parsed = match JsonValue::parse(&body_str) {
                    Ok(v) if matches!(v, JsonValue::Object(_)) => v,
                    Ok(_) => {
                        json_err(
                            stream,
                            "400 Bad Request",
                            "bad_request",
                            "restart JSON body must be an object",
                            deadline,
                            stop,
                        );
                        return;
                    }
                    Err(err) => {
                        json_err(
                            stream,
                            "400 Bad Request",
                            "bad_request",
                            format!("invalid JSON body: {err}"),
                            deadline,
                            stop,
                        );
                        return;
                    }
                };
                if let Some(raw_when) = parsed.get("when") {
                    if let Some(w) = raw_when.as_str() {
                        when = w.to_string();
                    } else if !matches!(raw_when, JsonValue::Null) {
                        json_err(
                            stream,
                            "400 Bad Request",
                            "bad_request",
                            "invalid 'when' field: expected 'now' or 'after_track'",
                            deadline,
                            stop,
                        );
                        return;
                    }
                }
            }
            let restart_when = match when.trim().to_ascii_lowercase().as_str() {
                "" | "now" => RestartWhen::Now,
                "after_track" | "after-track" => RestartWhen::AfterTrack,
                _ => {
                    json_err(
                        stream,
                        "400 Bad Request",
                        "bad_request",
                        format!("invalid 'when' value '{when}'; expected 'now' or 'after_track'"),
                        deadline,
                        stop,
                    );
                    return;
                }
            };
            match backend.restart_engine(restart_when) {
                Ok(payload) => write_json_response(stream, "200 OK", &payload, deadline, stop),
                Err(err) => write_backend_error(stream, err, deadline, stop),
            }
        }
        ("POST", "/api/v1/engine/retry") => {
            let Some(backend) = shared.backend() else {
                json_err(
                    stream,
                    "404 Not Found",
                    "not_found",
                    "unknown API route POST /api/v1/engine/retry",
                    deadline,
                    stop,
                );
                return;
            };
            match backend.engine_retry() {
                Ok(payload) => write_json_response(stream, "200 OK", &payload, deadline, stop),
                Err(err) => write_backend_error(stream, err, deadline, stop),
            }
        }
        ("GET", "/api/v1/update") => {
            let Some(backend) = shared.backend() else {
                json_err(
                    stream,
                    "404 Not Found",
                    "not_found",
                    "unknown API route GET /api/v1/update",
                    deadline,
                    stop,
                );
                return;
            };
            match backend.update_get() {
                Ok(payload) => write_json_response(stream, "200 OK", &payload, deadline, stop),
                Err(err) => write_backend_error(stream, err, deadline, stop),
            }
        }
        ("POST", "/api/v1/update/check") => {
            let Some(backend) = shared.backend() else {
                json_err(
                    stream,
                    "404 Not Found",
                    "not_found",
                    "unknown API route POST /api/v1/update/check",
                    deadline,
                    stop,
                );
                return;
            };
            match backend.update_check() {
                Ok(payload) => write_json_response(stream, "200 OK", &payload, deadline, stop),
                Err(err) => write_backend_error(stream, err, deadline, stop),
            }
        }
        ("POST", "/api/v1/update/install") => {
            let Some(backend) = shared.backend() else {
                json_err(
                    stream,
                    "404 Not Found",
                    "not_found",
                    "unknown API route POST /api/v1/update/install",
                    deadline,
                    stop,
                );
                return;
            };
            let parsed = if body_str.trim().is_empty() {
                JsonValue::Object(Vec::new())
            } else {
                match JsonValue::parse(&body_str) {
                    Ok(v) if matches!(v, JsonValue::Object(_)) => v,
                    Ok(_) => {
                        json_err(
                            stream,
                            "400 Bad Request",
                            "bad_request",
                            "update install JSON body must be an object",
                            deadline,
                            stop,
                        );
                        return;
                    }
                    Err(err) => {
                        json_err(
                            stream,
                            "400 Bad Request",
                            "bad_request",
                            format!("invalid JSON body: {err}"),
                            deadline,
                            stop,
                        );
                        return;
                    }
                }
            };
            match backend.update_install(&parsed) {
                Ok(payload) => write_json_response(stream, "200 OK", &payload, deadline, stop),
                Err(err) => write_backend_error(stream, err, deadline, stop),
            }
        }
        ("POST", "/api/v1/update/cancel") => {
            let Some(backend) = shared.backend() else {
                json_err(
                    stream,
                    "404 Not Found",
                    "not_found",
                    "unknown API route POST /api/v1/update/cancel",
                    deadline,
                    stop,
                );
                return;
            };
            match backend.update_cancel() {
                Ok(payload) => write_json_response(stream, "200 OK", &payload, deadline, stop),
                Err(err) => write_backend_error(stream, err, deadline, stop),
            }
        }
        ("POST", "/api/v1/update/dismiss") => {
            let Some(backend) = shared.backend() else {
                json_err(
                    stream,
                    "404 Not Found",
                    "not_found",
                    "unknown API route POST /api/v1/update/dismiss",
                    deadline,
                    stop,
                );
                return;
            };
            let parsed = if body_str.trim().is_empty() {
                JsonValue::Object(Vec::new())
            } else {
                match JsonValue::parse(&body_str) {
                    Ok(v) if matches!(v, JsonValue::Object(_)) => v,
                    Ok(_) => {
                        json_err(
                            stream,
                            "400 Bad Request",
                            "bad_request",
                            "update dismiss JSON body must be an object",
                            deadline,
                            stop,
                        );
                        return;
                    }
                    Err(err) => {
                        json_err(
                            stream,
                            "400 Bad Request",
                            "bad_request",
                            format!("invalid JSON body: {err}"),
                            deadline,
                            stop,
                        );
                        return;
                    }
                }
            };
            match backend.update_dismiss(&parsed) {
                Ok(payload) => write_json_response(stream, "200 OK", &payload, deadline, stop),
                Err(err) => write_backend_error(stream, err, deadline, stop),
            }
        }
        ("POST", "/api/v1/shutdown") => {
            if auth != ApiAuth::Bearer {
                json_err(
                    stream,
                    "403 Forbidden",
                    "forbidden",
                    "shutdown requires Bearer authentication",
                    deadline,
                    stop,
                );
                return;
            }
            let mut when = parse_form_param(query, "when").unwrap_or_default();
            if !body_str.trim().is_empty() {
                let parsed = match JsonValue::parse(&body_str) {
                    Ok(v) if matches!(v, JsonValue::Object(_)) => v,
                    Ok(_) => {
                        json_err(
                            stream,
                            "400 Bad Request",
                            "bad_request",
                            "shutdown JSON body must be an object",
                            deadline,
                            stop,
                        );
                        return;
                    }
                    Err(err) => {
                        json_err(
                            stream,
                            "400 Bad Request",
                            "bad_request",
                            format!("invalid JSON body: {err}"),
                            deadline,
                            stop,
                        );
                        return;
                    }
                };
                if let Some(raw_when) = parsed.get("when") {
                    if let Some(w) = raw_when.as_str() {
                        if when.is_empty() {
                            when = w.to_string();
                        }
                    } else if !matches!(raw_when, JsonValue::Null) {
                        json_err(
                            stream,
                            "400 Bad Request",
                            "bad_request",
                            "invalid 'when' field: expected a string ('now' or 'after_track')",
                            deadline,
                            stop,
                        );
                        return;
                    }
                }
            }
            let norm_when = when.trim().to_ascii_lowercase();
            let after_track = matches!(norm_when.as_str(), "after_track" | "after-track");
            if !norm_when.is_empty() && norm_when != "now" && !after_track {
                json_err(
                    stream,
                    "400 Bad Request",
                    "bad_request",
                    format!("invalid 'when' value '{when}'; expected 'now' or 'after_track'"),
                    deadline,
                    stop,
                );
                return;
            }
            let immediate = if after_track {
                shared.request_shutdown_after_track()
            } else {
                shared.request_shutdown();
                true
            };
            write_json_response(
                stream,
                "202 Accepted",
                &JsonValue::obj(vec![
                    ("schema", JsonValue::from("ap.action/1")),
                    ("ok", JsonValue::from(true)),
                    ("accepted", JsonValue::from(true)),
                    (
                        "when",
                        JsonValue::from(if after_track { "after_track" } else { "now" }),
                    ),
                    ("immediate", JsonValue::from(immediate)),
                ]),
                deadline,
                stop,
            );
        }
        _ => json_err(
            stream,
            "404 Not Found",
            "not_found",
            format!("unknown API route {} {path}", req.method),
            deadline,
            stop,
        ),
    }
}

fn write_sse_bytes(stream: &mut TcpStream, bytes: &[u8], stop: &AtomicBool) -> bool {
    let deadline = Instant::now() + SSE_WRITE_DEADLINE;
    write_all_bounded(
        stream,
        bytes,
        deadline,
        Some(stop),
        RESPONSE_WRITE_CHUNK_BYTES,
    )
    .is_ok()
        && stream.flush().is_ok()
}

fn stream_sse_events(
    stream: &mut TcpStream,
    shared: &SharedControl,
    active_sse: &Arc<AtomicUsize>,
    session_token: Option<&str>,
    err_deadline: Instant,
    stop: &AtomicBool,
) {
    let Some(_sse_slot) = try_acquire_slot(active_sse, MAX_CONCURRENT_SSE) else {
        json_err(
            stream,
            "503 Service Unavailable",
            "busy",
            "too many concurrent event streams",
            err_deadline,
            stop,
        );
        return;
    };

    let head = concat!(
        "HTTP/1.1 200 OK\r\n",
        "Content-Type: text/event-stream; charset=utf-8\r\n",
        "Cache-Control: no-cache, no-store\r\n",
        "X-Accel-Buffering: no\r\n",
        "X-Frame-Options: DENY\r\n",
        "Content-Security-Policy: frame-ancestors 'none'\r\n",
        "X-Content-Type-Options: nosniff\r\n",
        "Referrer-Policy: no-referrer\r\n",
        "Connection: close\r\n\r\n"
    );
    if !write_sse_bytes(stream, head.as_bytes(), stop) {
        return;
    }

    // Read cursor before serializing so any concurrent state bump is caught on the next iteration.
    let (mut last_seq, mut was_playing, mut last_peak_raw) = shared.state_event_cursor();
    let initial_payload = shared.api_v1_status_json().to_compact_string();
    let initial_frame =
        format!("retry: 2000\nid: {last_seq}\nevent: status\ndata: {initial_payload}\n\n");
    if !write_sse_bytes(stream, initial_frame.as_bytes(), stop) {
        return;
    }
    let mut last_write = Instant::now();

    loop {
        if stop.load(Ordering::SeqCst) || shared.is_shutdown() {
            return;
        }
        if let Some(tok) = session_token
            && !shared.verify_session_token(tok)
        {
            return;
        }
        let wait_timeout = if was_playing {
            SSE_PLAYING_REFRESH_INTERVAL
        } else {
            SSE_KEEPALIVE_INTERVAL
                .saturating_sub(last_write.elapsed())
                .max(Duration::from_millis(50))
        };
        if shared.wait_for_state_change(last_seq, wait_timeout, stop) {
            return;
        }
        if let Some(tok) = session_token
            && !shared.verify_session_token(tok)
        {
            return;
        }
        let (cur_seq, cur_playing, cur_peak_raw) = shared.state_event_cursor();
        if cur_seq != last_seq || (cur_playing && cur_peak_raw != last_peak_raw) {
            let payload = shared.api_v1_status_json().to_compact_string();
            let frame = format!("id: {cur_seq}\nevent: status\ndata: {payload}\n\n");
            if !write_sse_bytes(stream, frame.as_bytes(), stop) {
                return;
            }
            last_seq = cur_seq;
            was_playing = cur_playing;
            last_peak_raw = cur_peak_raw;
            last_write = Instant::now();
        } else if last_write.elapsed() >= SSE_KEEPALIVE_INTERVAL {
            if !write_sse_bytes(stream, b": keepalive\n\n", stop) {
                return;
            }
            last_write = Instant::now();
        }
    }
}

fn write_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
    location: Option<&str>,
    deadline: Instant,
    stop: &AtomicBool,
) {
    write_response_ext(
        stream,
        status,
        content_type,
        body,
        location,
        "no-store",
        "frame-ancestors 'none'",
        None,
        None,
        deadline,
        stop,
    );
}

#[allow(clippy::too_many_arguments)]
fn write_response_ext(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
    location: Option<&str>,
    cache_control: &str,
    csp: &str,
    set_cookie: Option<&str>,
    referrer_policy: Option<&str>,
    deadline: Instant,
    stop: &AtomicBool,
) {
    let mut head = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Cache-Control: {cache_control}\r\n\
         X-Frame-Options: DENY\r\n\
         Content-Security-Policy: {csp}\r\n\
         X-Content-Type-Options: nosniff\r\n",
        body.len()
    );
    if let Some(rp) = referrer_policy {
        head.push_str(&format!("Referrer-Policy: {rp}\r\n"));
    }
    if let Some(cookie) = set_cookie {
        head.push_str(&format!("Set-Cookie: {cookie}\r\n"));
    }
    if let Some(loc) = location {
        head.push_str(&format!("Location: {loc}\r\n"));
    }
    head.push_str("Connection: close\r\n\r\n");
    if body.len() <= RESPONSE_WRITE_CHUNK_BYTES {
        let mut combined = Vec::with_capacity(head.len() + body.len());
        combined.extend_from_slice(head.as_bytes());
        combined.extend_from_slice(body);
        if write_all_bounded(
            stream,
            &combined,
            deadline,
            Some(stop),
            combined.len().max(1),
        )
        .is_ok()
        {
            let _ = stream.flush();
        }
    } else if write_all_bounded(
        stream,
        head.as_bytes(),
        deadline,
        Some(stop),
        RESPONSE_WRITE_CHUNK_BYTES,
    )
    .is_ok()
    {
        let _ = write_all_bounded(
            stream,
            body,
            deadline,
            Some(stop),
            RESPONSE_WRITE_CHUNK_BYTES,
        );
        let _ = stream.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn fs_volume_key_isolates_reparse_targets_to_destination_volume_and_caps_cycles() {
        let reader = |p: &Path| -> Option<PathBuf> {
            let s = p.to_string_lossy();
            if s.eq_ignore_ascii_case(r"C:\Music\NasLink") {
                Some(PathBuf::from(r"Z:\NasMusic"))
            } else if s.eq_ignore_ascii_case(r"C:\Music\UncLink") {
                Some(PathBuf::from(r"\\192.168.1.50\FLAC"))
            } else if s.eq_ignore_ascii_case(r"C:\Music\CycleA") {
                Some(PathBuf::from(r"C:\Music\CycleB"))
            } else if s.eq_ignore_ascii_case(r"C:\Music\CycleB") {
                Some(PathBuf::from(r"C:\Music\CycleA"))
            } else {
                None
            }
        };

        assert_eq!(
            fs_volume_key_with(Path::new(r"C:\Music\LocalAlbum"), &reader),
            "drive:c"
        );
        assert_eq!(
            fs_volume_key_with(Path::new(r"C:\Music\NasLink\Jazz"), &reader),
            "drive:z",
            "junction on C: pointing to mapped drive Z: must bill to drive:z"
        );
        assert_eq!(
            fs_volume_key_with(Path::new(r"C:\Music\UncLink\Rock"), &reader),
            r"unc:\\192.168.1.50\flac",
            "junction on C: pointing to UNC share must bill to that UNC bucket"
        );
        assert_eq!(
            fs_volume_key_with(Path::new(r"C:\Music\CycleA\Sub"), &reader),
            "drive:c",
            "cyclic junctions must terminate cleanly at hop limit"
        );

        // Review #6 Finding #9: DeviceNS and non-Volume{} Verbatim prefixes MUST NEVER invoke
        // the reparse/stat reader (prevents unsolicited SMB contact from raw POST paths).
        let panicking_reader = |p: &Path| -> Option<PathBuf> {
            panic!("must never stat unsafe prefix path: {}", p.display());
        };
        let _ = fs_volume_key_with(
            Path::new(r"\\.\UNC\evilhost\share\x.flac"),
            &panicking_reader,
        );
        let _ = fs_volume_key_with(
            Path::new(r"\\?\GLOBALROOT\Device\Mup\evilhost\share\x.flac"),
            &panicking_reader,
        );
        assert!(
            prevalidate_lexical_path_for_root(
                Path::new(r"\\.\UNC\evilhost\share\x.flac"),
                Path::new(r"C:\Music")
            )
            .is_err()
        );
        assert!(
            prevalidate_lexical_path_for_root(
                Path::new(r"\\?\GLOBALROOT\Device\Mup\evilhost\share\x.flac"),
                Path::new(r"C:\Music")
            )
            .is_err()
        );
    }
}
