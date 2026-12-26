// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Minisign signature verification and SHA-256 asset authentication for updates.

#[cfg(windows)]
use std::fs::File;
#[cfg(windows)]
use std::io::Read;
use std::path::Path;

use minisign_verify::{PublicKey, Signature};

use super::{MAX_METADATA_BYTES, UpdateError, Version};

/// Verify a downloaded `SHA256SUMS` manifest against its detached `.minisig` signature,
/// compiled-in public keys, expected release tag, and currently running version.
///
/// Enforces:
/// 1. Both inputs are bounded (`<= 64 KiB`).
/// 2. The signature is cryptographically valid under one of `pubkeys` (SLH-DSA or pre-hashed
///    Ed25519; legacy non-prehashed Ed25519 is rejected).
/// 3. The signed trusted comment matches `audiophile-player version:<expected_tag> file:SHA256SUMS`
///    verbatim (anti-mix-and-match).
/// 4. `<expected_tag>` parses as a strict `major.minor.patch` version strictly greater than
///    `current_version` (anti-rollback).
pub fn verify_sha256sums_signature(
    sums_bytes: &[u8],
    sig_text: &str,
    expected_tag: &str,
    current_version: &Version,
    pubkeys: &[&str],
) -> Result<(), UpdateError> {
    let expected_comment = format!("audiophile-player version:{expected_tag} file:SHA256SUMS");
    verify_sha256sums_signature_with_comment(
        sums_bytes,
        sig_text,
        expected_tag,
        current_version,
        pubkeys,
        &expected_comment,
    )
}

pub(crate) fn verify_sha256sums_signature_with_comment(
    sums_bytes: &[u8],
    sig_text: &str,
    expected_tag: &str,
    current_version: &Version,
    pubkeys: &[&str],
    expected_comment: &str,
) -> Result<(), UpdateError> {
    if sums_bytes.is_empty()
        || sums_bytes.len() > MAX_METADATA_BYTES
        || sig_text.is_empty()
        || sig_text.len() > MAX_METADATA_BYTES
    {
        return Err(UpdateError::SignatureInvalid(
            "signature or SHA256SUMS exceeded metadata size bounds".to_string(),
        ));
    }

    let target_ver = Version::parse(expected_tag).ok_or_else(|| {
        UpdateError::SignatureInvalid(format!("invalid release tag '{expected_tag}'"))
    })?;
    if target_ver <= *current_version {
        return Err(UpdateError::SignatureInvalid(format!(
            "release version {target_ver} is not newer than running version {current_version}"
        )));
    }

    let signature = Signature::decode(sig_text)
        .map_err(|e| UpdateError::SignatureInvalid(format!("invalid minisign signature: {e}")))?;

    let mut verified = false;
    let mut last_err = String::from("no public keys configured");
    for pk_b64 in pubkeys {
        let pk = match PublicKey::from_base64(pk_b64) {
            Ok(pk) => pk,
            Err(e) => {
                last_err = format!("invalid embedded public key: {e}");
                continue;
            }
        };
        match pk.verify(sums_bytes, &signature, false) {
            Ok(()) => {
                verified = true;
                break;
            }
            Err(e) => {
                last_err = e.to_string();
            }
        }
    }
    if !verified {
        return Err(UpdateError::SignatureInvalid(format!(
            "signature did not verify against embedded keys: {last_err}"
        )));
    }

    if signature.trusted_comment().trim() != expected_comment {
        return Err(UpdateError::SignatureInvalid(format!(
            "trusted comment mismatch: expected '{expected_comment}'"
        )));
    }
    Ok(())
}

/// Look up the expected 32-byte SHA-256 digest for `asset_name` in a verified `SHA256SUMS` text.
///
/// Accepts standard GNU/PowerShell formats (`<hex>  <name>`, `<hex> *<name>`, optional `./` prefix).
pub fn parse_sha256sums_for_asset(sums_text: &str, asset_name: &str) -> Option<[u8; 32]> {
    for raw_line in sums_text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.splitn(2, |c: char| c.is_ascii_whitespace());
        let hex = parts.next()?.trim();
        let rest = parts.next()?.trim();
        let name = rest
            .strip_prefix('*')
            .unwrap_or(rest)
            .strip_prefix("./")
            .unwrap_or_else(|| rest.strip_prefix('*').unwrap_or(rest));
        if name == asset_name {
            return decode_hex_32(hex);
        }
    }
    None
}

/// Compare two 32-byte digests in constant time.
pub fn constant_time_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn decode_hex_32(hex: &str) -> Option<[u8; 32]> {
    if hex.len() != 64 {
        return None;
    }
    let bytes = hex.as_bytes();
    let mut out = [0u8; 32];
    for (i, slot) in out.iter_mut().enumerate() {
        let hi = hex_nibble(bytes[i * 2])?;
        let lo = hex_nibble(bytes[i * 2 + 1])?;
        *slot = (hi << 4) | lo;
    }
    Some(out)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Format a 32-byte digest as lowercase hex.
pub fn format_hex_32(digest: &[u8; 32]) -> String {
    let mut s = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

/// Compute the SHA-256 digest of a file on disk using Windows BCrypt (streaming, 64 KiB chunks).
#[cfg(windows)]
pub fn sha256_file(path: &Path) -> Result<[u8; 32], UpdateError> {
    use windows_sys::Win32::Security::Cryptography::{
        BCRYPT_ALG_HANDLE, BCRYPT_HASH_HANDLE, BCRYPT_SHA256_ALGORITHM,
        BCryptCloseAlgorithmProvider, BCryptCreateHash, BCryptDestroyHash, BCryptFinishHash,
        BCryptHashData, BCryptOpenAlgorithmProvider,
    };

    struct AlgGuard(BCRYPT_ALG_HANDLE);
    impl Drop for AlgGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = BCryptCloseAlgorithmProvider(self.0, 0);
            }
        }
    }
    struct HashGuard(BCRYPT_HASH_HANDLE);
    impl Drop for HashGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = BCryptDestroyHash(self.0);
            }
        }
    }

    let mut alg: BCRYPT_ALG_HANDLE = std::ptr::null_mut();
    let status = unsafe {
        BCryptOpenAlgorithmProvider(&mut alg, BCRYPT_SHA256_ALGORITHM, std::ptr::null(), 0)
    };
    if status != 0 || alg.is_null() {
        return Err(UpdateError::ChecksumMismatch(format!(
            "BCryptOpenAlgorithmProvider(SHA256) failed: 0x{:08x}",
            status as u32
        )));
    }
    let _alg_guard = AlgGuard(alg);

    let mut hash: BCRYPT_HASH_HANDLE = std::ptr::null_mut();
    let status = unsafe {
        BCryptCreateHash(
            alg,
            &mut hash,
            std::ptr::null_mut(),
            0,
            std::ptr::null(),
            0,
            0,
        )
    };
    if status != 0 || hash.is_null() {
        return Err(UpdateError::ChecksumMismatch(format!(
            "BCryptCreateHash failed: 0x{:08x}",
            status as u32
        )));
    }
    let _hash_guard = HashGuard(hash);

    let mut file = File::open(path)
        .map_err(|e| UpdateError::DownloadFailed(format!("failed opening asset to hash: {e}")))?;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(|e| {
            UpdateError::DownloadFailed(format!("failed reading asset to hash: {e}"))
        })?;
        if n == 0 {
            break;
        }
        let st = unsafe { BCryptHashData(hash, buf.as_ptr(), n as u32, 0) };
        if st != 0 {
            return Err(UpdateError::ChecksumMismatch(format!(
                "BCryptHashData failed: 0x{:08x}",
                st as u32
            )));
        }
    }

    let mut digest = [0u8; 32];
    let st = unsafe { BCryptFinishHash(hash, digest.as_mut_ptr(), 32, 0) };
    if st != 0 {
        return Err(UpdateError::ChecksumMismatch(format!(
            "BCryptFinishHash failed: 0x{:08x}",
            st as u32
        )));
    }
    Ok(digest)
}

#[cfg(not(windows))]
pub fn sha256_file(path: &Path) -> Result<[u8; 32], UpdateError> {
    let bytes = std::fs::read(path)
        .map_err(|e| UpdateError::DownloadFailed(format!("failed reading asset to hash: {e}")))?;
    let hex = audiophile_player_control::state::sha256_hex(&bytes);
    decode_hex_32(&hex)
        .ok_or_else(|| UpdateError::ChecksumMismatch("failed decoding SHA-256 hex".to_string()))
}
