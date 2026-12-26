// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! GitHub Releases metadata polling and resumable HTTPS downloads via Windows WinHTTP
//! (zero external TLS dependencies).

#[cfg(not(windows))]
use std::path::Path;
#[cfg(not(windows))]
use std::sync::atomic::AtomicBool;

use audiophile_player_core::json::JsonValue;

use super::{MAX_NOTES_LINES, REPO_NAME, REPO_OWNER, UpdateError, Version};

pub const USER_AGENT: &str = "audiophile-player-update-check";
pub const ACCEPT_GITHUB_JSON: &str = "application/vnd.github+json";
pub const LATEST_RELEASE_API_URL: &str =
    "https://api.github.com/repos/androxylo/audiophile_player/releases/latest";

/// Parsed release asset metadata from the GitHub Releases API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseAsset {
    pub name: String,
    pub size: u64,
    pub download_url: String,
}

impl ReleaseAsset {
    pub fn to_json(&self) -> JsonValue {
        JsonValue::obj(vec![
            ("name", JsonValue::from(self.name.as_str())),
            ("size", JsonValue::from(self.size)),
            ("download_url", JsonValue::from(self.download_url.as_str())),
        ])
    }

    pub fn from_json(v: &JsonValue) -> Option<Self> {
        let name = v.get("name")?.as_str()?.trim().to_string();
        let size = v.get("size")?.as_u64()?;
        let download_url = v.get("download_url")?.as_str()?.trim().to_string();
        if name.is_empty() || !is_allowed_github_https_url(&download_url) {
            return None;
        }
        Some(Self {
            name,
            size,
            download_url,
        })
    }
}

/// Parsed GitHub release summary persisted in `update.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LatestReleaseInfo {
    pub tag_name: String,
    pub version: String,
    pub release_url: String,
    pub notes: Vec<String>,
    pub assets: Vec<ReleaseAsset>,
}

impl LatestReleaseInfo {
    pub fn find_asset(&self, name: &str) -> Option<&ReleaseAsset> {
        self.assets.iter().find(|a| a.name == name)
    }

    pub fn to_json(&self) -> JsonValue {
        JsonValue::obj(vec![
            ("tag_name", JsonValue::from(self.tag_name.as_str())),
            ("version", JsonValue::from(self.version.as_str())),
            ("release_url", JsonValue::from(self.release_url.as_str())),
            (
                "notes",
                JsonValue::Array(self.notes.iter().cloned().map(JsonValue::from).collect()),
            ),
            (
                "assets",
                JsonValue::Array(self.assets.iter().map(ReleaseAsset::to_json).collect()),
            ),
        ])
    }

    pub fn from_json(v: &JsonValue) -> Option<Self> {
        let tag_name = v.get("tag_name")?.as_str()?.trim().to_string();
        let version = Version::parse(v.get("version")?.as_str()?)?.to_string();
        let release_url = v
            .get("release_url")
            .and_then(JsonValue::as_str)
            .filter(|u| is_allowed_github_https_url(u))
            .map(str::to_string)
            .unwrap_or_else(|| {
                format!("https://github.com/{REPO_OWNER}/{REPO_NAME}/releases/tag/{tag_name}")
            });
        let notes = v
            .get("notes")
            .and_then(JsonValue::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(JsonValue::as_str)
                    .map(str::to_string)
                    .take(MAX_NOTES_LINES)
                    .collect()
            })
            .unwrap_or_default();
        let assets = v
            .get("assets")
            .and_then(JsonValue::as_array)
            .map(|arr| arr.iter().filter_map(ReleaseAsset::from_json).collect())
            .unwrap_or_default();
        Some(Self {
            tag_name,
            version,
            release_url,
            notes,
            assets,
        })
    }
}

/// Result of polling `/releases/latest`.
#[derive(Debug, Clone)]
pub enum CheckOutcome {
    NotModified {
        etag: Option<String>,
    },
    Release {
        info: LatestReleaseInfo,
        etag: Option<String>,
    },
}

/// Strictly allow only HTTPS URLs pointing at GitHub or GitHub release-asset CDNs.
pub fn is_allowed_github_https_url(url: &str) -> bool {
    let Some((host, _)) = split_https_url(url) else {
        return false;
    };
    let h = host.to_ascii_lowercase();
    matches!(
        h.as_str(),
        "api.github.com"
            | "github.com"
            | "objects.githubusercontent.com"
            | "release-assets.githubusercontent.com"
    )
}

/// Parse `https://<host>[:<port>]/<path_and_query>` without external URL crates.
///
/// Rejects embedded credentials (`@`), non-HTTPS schemes, empty hosts, control chars, and
/// non-443 explicit ports.
pub fn split_https_url(url: &str) -> Option<(String, String)> {
    let trimmed = url.trim();
    if trimmed.chars().any(|c| c.is_control()) {
        return None;
    }
    let rest = trimmed.strip_prefix("https://")?;
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    if authority.is_empty() || authority.contains('@') || authority.contains('?') {
        return None;
    }
    let host = match authority.split_once(':') {
        Some((h, port)) => {
            if port != "443" {
                return None;
            }
            h
        }
        None => authority,
    };
    if host.is_empty()
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
    {
        return None;
    }
    Some((host.to_string(), path.to_string()))
}

/// Convert a release markdown body into up to 20 clean plain-text lines for the UI dialog.
pub fn sanitize_release_notes(body: &str) -> Vec<String> {
    let mut lines = Vec::new();
    for raw in body.lines() {
        let mut s = raw.trim();
        if s.is_empty() {
            continue;
        }
        while let Some(rest) = s.strip_prefix('#') {
            s = rest.trim_start();
        }
        if let Some(rest) = s
            .strip_prefix("- ")
            .or_else(|| s.strip_prefix("* "))
            .or_else(|| s.strip_prefix("• "))
        {
            s = rest.trim_start();
        }
        if s.is_empty() {
            continue;
        }
        // Truncate overly long lines cleanly on char boundary.
        let clipped: String = s.chars().take(240).collect();
        lines.push(clipped);
        if lines.len() >= MAX_NOTES_LINES {
            break;
        }
    }
    lines
}

/// Parse a GitHub `/releases/latest` JSON payload into [`LatestReleaseInfo`].
pub fn parse_github_release_json(body: &str) -> Result<LatestReleaseInfo, UpdateError> {
    let val = JsonValue::parse(body)
        .map_err(|e| UpdateError::Network(format!("invalid GitHub release JSON: {e}")))?;
    let tag_name = val
        .get("tag_name")
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| UpdateError::Network("GitHub release missing tag_name".to_string()))?
        .to_string();
    let version = Version::parse(&tag_name)
        .ok_or_else(|| {
            UpdateError::Network(format!(
                "GitHub release tag '{tag_name}' is not semver major.minor.patch"
            ))
        })?
        .to_string();
    let release_url = val
        .get("html_url")
        .and_then(JsonValue::as_str)
        .filter(|u| is_allowed_github_https_url(u))
        .map(str::to_string)
        .unwrap_or_else(|| {
            format!("https://github.com/{REPO_OWNER}/{REPO_NAME}/releases/tag/{tag_name}")
        });
    let notes = val
        .get("body")
        .and_then(JsonValue::as_str)
        .map(sanitize_release_notes)
        .unwrap_or_default();
    let assets = val
        .get("assets")
        .and_then(JsonValue::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let name = item.get("name")?.as_str()?.trim().to_string();
                    let size = item.get("size")?.as_u64()?;
                    let download_url = item
                        .get("browser_download_url")?
                        .as_str()?
                        .trim()
                        .to_string();
                    if name.is_empty() || !is_allowed_github_https_url(&download_url) {
                        return None;
                    }
                    Some(ReleaseAsset {
                        name,
                        size,
                        download_url,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(LatestReleaseInfo {
        tag_name,
        version,
        release_url,
        notes,
        assets,
    })
}

#[cfg(windows)]
mod winhttp {
    use std::ffi::c_void;
    use std::fs::{self, OpenOptions};
    use std::io::{Seek, SeekFrom, Write};
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    use windows_sys::Win32::Foundation::{ERROR_DISK_FULL, GetLastError};
    use windows_sys::Win32::Networking::WinHttp::{
        WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_FLAG_SECURE, WINHTTP_OPTION_REDIRECT_POLICY,
        WINHTTP_OPTION_REDIRECT_POLICY_NEVER, WINHTTP_QUERY_CONTENT_LENGTH, WINHTTP_QUERY_ETAG,
        WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_LOCATION, WINHTTP_QUERY_STATUS_CODE,
        WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryHeaders,
        WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetOption,
        WinHttpSetTimeouts,
    };

    use super::{
        ACCEPT_GITHUB_JSON, CheckOutcome, LATEST_RELEASE_API_URL, USER_AGENT,
        is_allowed_github_https_url, parse_github_release_json, split_https_url,
    };
    use crate::update::UpdateError;

    const MAX_REDIRECTS: usize = 5;
    const TOTAL_DEADLINE: Duration = Duration::from_secs(60);
    const MAX_API_JSON_BYTES: usize = 512 * 1024;
    const INTERNET_DEFAULT_HTTPS_PORT: u16 = 443;

    struct WinHttpHandle(*mut c_void);
    impl Drop for WinHttpHandle {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    let _ = WinHttpCloseHandle(self.0);
                }
            }
        }
    }

    fn to_wide(s: &str) -> Vec<u16> {
        let mut w: Vec<u16> = s.encode_utf16().collect();
        w.push(0);
        w
    }

    fn query_header_string(h_req: *mut c_void, query: u32) -> Option<String> {
        let mut size_bytes: u32 = 0;
        let ok = unsafe {
            WinHttpQueryHeaders(
                h_req,
                query,
                std::ptr::null(),
                std::ptr::null_mut(),
                &mut size_bytes,
                std::ptr::null_mut(),
            )
        };
        if ok != 0 || size_bytes == 0 || size_bytes > 16 * 1024 {
            return None;
        }
        let mut buf = vec![0u16; (size_bytes as usize).div_ceil(2)];
        let ok = unsafe {
            WinHttpQueryHeaders(
                h_req,
                query,
                std::ptr::null(),
                buf.as_mut_ptr() as *mut c_void,
                &mut size_bytes,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return None;
        }
        let len_u16 = (size_bytes as usize) / 2;
        let slice = &buf[..len_u16.min(buf.len())];
        let trimmed = slice
            .iter()
            .position(|&c| c == 0)
            .map_or(slice, |i| &slice[..i]);
        let s = String::from_utf16_lossy(trimmed).trim().to_string();
        if s.is_empty() { None } else { Some(s) }
    }

    fn query_status_code(h_req: *mut c_void) -> Option<u32> {
        let mut code: u32 = 0;
        let mut size: u32 = std::mem::size_of::<u32>() as u32;
        let ok = unsafe {
            WinHttpQueryHeaders(
                h_req,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                std::ptr::null(),
                &mut code as *mut u32 as *mut c_void,
                &mut size,
                std::ptr::null_mut(),
            )
        };
        if ok != 0 { Some(code) } else { None }
    }

    fn query_content_length(h_req: *mut c_void) -> Option<u64> {
        query_header_string(h_req, WINHTTP_QUERY_CONTENT_LENGTH)?
            .parse::<u64>()
            .ok()
    }

    fn open_get_following_github_redirects(
        url: &str,
        extra_headers: &[String],
        deadline: Instant,
    ) -> Result<(WinHttpHandle, WinHttpHandle, WinHttpHandle, u32), UpdateError> {
        let ua = to_wide(USER_AGENT);
        let h_session = unsafe {
            WinHttpOpen(
                ua.as_ptr(),
                WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
                std::ptr::null(),
                std::ptr::null(),
                0,
            )
        };
        if h_session.is_null() {
            return Err(UpdateError::Network(format!(
                "WinHttpOpen failed: {}",
                unsafe { GetLastError() }
            )));
        }
        let session = WinHttpHandle(h_session);
        // Resolve 10s, Connect 10s, Send 10s, Receive 20s (ap-10 §5a).
        unsafe {
            let _ = WinHttpSetTimeouts(session.0, 10_000, 10_000, 10_000, 20_000);
        }

        let mut current_url = url.to_string();
        for hop in 0..=MAX_REDIRECTS {
            if Instant::now() >= deadline {
                return Err(UpdateError::Network("request timed out".to_string()));
            }
            if !is_allowed_github_https_url(&current_url) {
                return Err(UpdateError::Network(format!(
                    "refusing disallowed update URL: {current_url}"
                )));
            }
            let (host, path) = split_https_url(&current_url)
                .ok_or_else(|| UpdateError::Network("invalid HTTPS URL".to_string()))?;
            let w_host = to_wide(&host);
            let w_path = to_wide(&path);
            let h_conn = unsafe {
                WinHttpConnect(session.0, w_host.as_ptr(), INTERNET_DEFAULT_HTTPS_PORT, 0)
            };
            if h_conn.is_null() {
                return Err(UpdateError::Network(format!(
                    "WinHttpConnect failed: {}",
                    unsafe { GetLastError() }
                )));
            }
            let conn = WinHttpHandle(h_conn);
            let verb = to_wide("GET");
            let h_req = unsafe {
                WinHttpOpenRequest(
                    conn.0,
                    verb.as_ptr(),
                    w_path.as_ptr(),
                    std::ptr::null(),
                    std::ptr::null(),
                    std::ptr::null(),
                    WINHTTP_FLAG_SECURE,
                )
            };
            if h_req.is_null() {
                return Err(UpdateError::Network(format!(
                    "WinHttpOpenRequest failed: {}",
                    unsafe { GetLastError() }
                )));
            }
            let req = WinHttpHandle(h_req);

            let redirect_policy: u32 = WINHTTP_OPTION_REDIRECT_POLICY_NEVER;
            unsafe {
                let _ = WinHttpSetOption(
                    req.0,
                    WINHTTP_OPTION_REDIRECT_POLICY,
                    &redirect_policy as *const u32 as *const c_void,
                    std::mem::size_of::<u32>() as u32,
                );
            }

            let headers_joined = if extra_headers.is_empty() {
                None
            } else {
                Some(to_wide(&extra_headers.join("\r\n")))
            };
            let (hdr_ptr, hdr_len) = match headers_joined.as_ref() {
                Some(w) => (w.as_ptr(), (w.len() - 1) as u32),
                None => (std::ptr::null(), 0),
            };

            let sent =
                unsafe { WinHttpSendRequest(req.0, hdr_ptr, hdr_len, std::ptr::null(), 0, 0, 0) };
            if sent == 0 {
                return Err(UpdateError::Network(format!(
                    "WinHttpSendRequest failed: {}",
                    unsafe { GetLastError() }
                )));
            }
            let recvd = unsafe { WinHttpReceiveResponse(req.0, std::ptr::null_mut()) };
            if recvd == 0 {
                return Err(UpdateError::Network(format!(
                    "WinHttpReceiveResponse failed: {}",
                    unsafe { GetLastError() }
                )));
            }
            let status = query_status_code(req.0)
                .ok_or_else(|| UpdateError::Network("missing HTTP status code".to_string()))?;
            if matches!(status, 301 | 302 | 303 | 307 | 308) {
                if hop == MAX_REDIRECTS {
                    return Err(UpdateError::Network("too many HTTP redirects".to_string()));
                }
                let loc = query_header_string(req.0, WINHTTP_QUERY_LOCATION).ok_or_else(|| {
                    UpdateError::Network("redirect missing Location header".to_string())
                })?;
                if !is_allowed_github_https_url(&loc) {
                    return Err(UpdateError::Network(format!(
                        "refusing redirect to disallowed host: {loc}"
                    )));
                }
                current_url = loc;
                continue;
            }
            return Ok((session, conn, req, status));
        }
        Err(UpdateError::Network("too many HTTP redirects".to_string()))
    }

    pub fn fetch_latest_release(etag: Option<&str>) -> Result<CheckOutcome, UpdateError> {
        let mut headers = vec![format!("Accept: {ACCEPT_GITHUB_JSON}")];
        if let Some(et) = etag.map(str::trim).filter(|s| !s.is_empty()) {
            headers.push(format!("If-None-Match: {et}"));
        }
        let deadline = Instant::now() + TOTAL_DEADLINE;
        let (_session, _conn, req, status) =
            open_get_following_github_redirects(LATEST_RELEASE_API_URL, &headers, deadline)?;
        let resp_etag = query_header_string(req.0, WINHTTP_QUERY_ETAG);
        if status == 304 {
            return Ok(CheckOutcome::NotModified {
                etag: resp_etag.or_else(|| etag.map(str::to_string)),
            });
        }
        if status != 200 {
            return Err(UpdateError::Network(format!(
                "GitHub releases API returned HTTP {status}"
            )));
        }
        let bytes = read_bounded(req.0, MAX_API_JSON_BYTES, deadline, None)?;
        let body = String::from_utf8(bytes)
            .map_err(|e| UpdateError::Network(format!("non-UTF-8 release JSON: {e}")))?;
        let info = parse_github_release_json(&body)?;
        Ok(CheckOutcome::Release {
            info,
            etag: resp_etag,
        })
    }

    pub fn download_bytes(
        url: &str,
        max_bytes: usize,
        cancel: &AtomicBool,
    ) -> Result<Vec<u8>, UpdateError> {
        let deadline = Instant::now() + TOTAL_DEADLINE;
        let (_session, _conn, req, status) =
            open_get_following_github_redirects(url, &[], deadline)?;
        if status != 200 {
            return Err(UpdateError::DownloadFailed(format!(
                "metadata download returned HTTP {status}"
            )));
        }
        if let Some(len) = query_content_length(req.0)
            && len > max_bytes as u64
        {
            return Err(UpdateError::DownloadFailed(
                "metadata file exceeded maximum allowed size".to_string(),
            ));
        }
        read_bounded(req.0, max_bytes, deadline, Some(cancel))
    }

    fn read_bounded(
        h_req: *mut c_void,
        max_bytes: usize,
        deadline: Instant,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<u8>, UpdateError> {
        let mut out = Vec::new();
        let mut buf = [0u8; 16 * 1024];
        loop {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err(UpdateError::Cancelled);
            }
            if Instant::now() >= deadline {
                return Err(UpdateError::Network("request timed out".to_string()));
            }
            let mut read_bytes: u32 = 0;
            let ok = unsafe {
                WinHttpReadData(
                    h_req,
                    buf.as_mut_ptr() as *mut c_void,
                    buf.len() as u32,
                    &mut read_bytes,
                )
            };
            if ok == 0 {
                return Err(UpdateError::Network(format!(
                    "WinHttpReadData failed: {}",
                    unsafe { GetLastError() }
                )));
            }
            if read_bytes == 0 {
                break;
            }
            if out.len().saturating_add(read_bytes as usize) > max_bytes {
                return Err(UpdateError::DownloadFailed(
                    "response exceeded maximum allowed size".to_string(),
                ));
            }
            out.extend_from_slice(&buf[..read_bytes as usize]);
        }
        Ok(out)
    }

    pub fn download_file_resumable(
        url: &str,
        dest: &Path,
        expected_size: u64,
        max_bytes: u64,
        cancel: &AtomicBool,
        mut on_progress: impl FnMut(f64),
    ) -> Result<(), UpdateError> {
        if expected_size == 0 || expected_size > max_bytes {
            return Err(UpdateError::DownloadFailed(format!(
                "refusing asset of size {expected_size} bytes (max {max_bytes})"
            )));
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|e| map_io_err("create update dir", e))?;
        }
        let existing_len = fs::metadata(dest).map(|m| m.len()).unwrap_or(0);
        if existing_len == expected_size {
            on_progress(1.0);
            return Ok(());
        }
        let resume_from = if existing_len > 0 && existing_len < expected_size {
            existing_len
        } else {
            0
        };
        let headers = if resume_from > 0 {
            vec![format!("Range: bytes={resume_from}-")]
        } else {
            Vec::new()
        };
        let deadline = Instant::now() + Duration::from_secs(600);
        let (_session, _conn, req, status) =
            open_get_following_github_redirects(url, &headers, deadline)?;

        let mut file = if resume_from > 0 && status == 206 {
            let mut f = OpenOptions::new()
                .create(true)
                .append(true)
                .open(dest)
                .map_err(|e| map_io_err("open partial update", e))?;
            f.seek(SeekFrom::End(0))
                .map_err(|e| map_io_err("seek partial update", e))?;
            f
        } else if status == 200 {
            OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(dest)
                .map_err(|e| map_io_err("create update file", e))?
        } else {
            return Err(UpdateError::DownloadFailed(format!(
                "asset download returned HTTP {status}"
            )));
        };

        let mut downloaded = if resume_from > 0 && status == 206 {
            resume_from
        } else {
            0
        };
        if let Some(cl) = query_content_length(req.0)
            && downloaded.saturating_add(cl) > max_bytes
        {
            return Err(UpdateError::DownloadFailed(
                "asset Content-Length exceeds maximum allowed size".to_string(),
            ));
        }
        on_progress((downloaded as f64 / expected_size as f64).clamp(0.0, 1.0));

        let mut buf = [0u8; 64 * 1024];
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(UpdateError::Cancelled);
            }
            if Instant::now() >= deadline {
                return Err(UpdateError::DownloadFailed(
                    "asset download timed out".to_string(),
                ));
            }
            let mut read_bytes: u32 = 0;
            let ok = unsafe {
                WinHttpReadData(
                    req.0,
                    buf.as_mut_ptr() as *mut c_void,
                    buf.len() as u32,
                    &mut read_bytes,
                )
            };
            if ok == 0 {
                return Err(UpdateError::DownloadFailed(format!(
                    "WinHttpReadData failed: {}",
                    unsafe { GetLastError() }
                )));
            }
            if read_bytes == 0 {
                break;
            }
            downloaded = downloaded.saturating_add(read_bytes as u64);
            if downloaded > max_bytes || downloaded > expected_size {
                return Err(UpdateError::DownloadFailed(
                    "downloaded asset exceeded expected size".to_string(),
                ));
            }
            file.write_all(&buf[..read_bytes as usize])
                .map_err(|e| map_io_err("write update asset", e))?;
            on_progress((downloaded as f64 / expected_size as f64).clamp(0.0, 1.0));
        }
        file.flush()
            .map_err(|e| map_io_err("flush update asset", e))?;
        if downloaded != expected_size {
            return Err(UpdateError::DownloadFailed(format!(
                "incomplete download: got {downloaded} of {expected_size} bytes"
            )));
        }
        Ok(())
    }

    fn map_io_err(ctx: &str, err: std::io::Error) -> UpdateError {
        if err.raw_os_error() == Some(ERROR_DISK_FULL as i32)
            || err.kind() == std::io::ErrorKind::StorageFull
        {
            UpdateError::DiskFull(format!("{ctx}: {err}"))
        } else {
            UpdateError::DownloadFailed(format!("{ctx}: {err}"))
        }
    }
}

#[cfg(windows)]
pub use winhttp::{download_bytes, download_file_resumable, fetch_latest_release};

#[cfg(not(windows))]
pub fn fetch_latest_release(_etag: Option<&str>) -> Result<CheckOutcome, UpdateError> {
    Err(UpdateError::Network(
        "automatic update checks require Windows WinHTTP".to_string(),
    ))
}

#[cfg(not(windows))]
pub fn download_bytes(
    _url: &str,
    _max_bytes: usize,
    _cancel: &AtomicBool,
) -> Result<Vec<u8>, UpdateError> {
    Err(UpdateError::DownloadFailed(
        "automatic update downloads require Windows WinHTTP".to_string(),
    ))
}

#[cfg(not(windows))]
pub fn download_file_resumable(
    _url: &str,
    _dest: &Path,
    _expected_size: u64,
    _max_bytes: u64,
    _cancel: &AtomicBool,
    _on_progress: impl FnMut(f64),
) -> Result<(), UpdateError> {
    Err(UpdateError::DownloadFailed(
        "automatic update downloads require Windows WinHTTP".to_string(),
    ))
}
