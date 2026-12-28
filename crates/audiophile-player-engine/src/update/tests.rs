// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use minisign_verify::PublicKey;

use super::apply::{
    HELPER_EXIT_INSTALLER_FAILED, SessionHandoff, extract_portable_exe, map_setup_exit_code,
    old_exe_path_for, rollback_portable_binary, swap_portable_binary,
};
use super::check::{
    is_allowed_github_https_url, parse_github_release_json, sanitize_release_notes, split_https_url,
};
use super::keys::UPDATE_PUBKEYS;
use super::verify::{
    constant_time_eq_32, format_hex_32, parse_sha256sums_for_asset, sha256_file,
    verify_sha256sums_signature, verify_sha256sums_signature_with_comment,
};
use super::{InstallKind, UpdateError, UpdateStateFile, Version, detect_install_kind_for};

// Official public test vectors from minisign-verify 0.3.2 (message = b"test").
const ED25519_TEST_PK: &str = "RWQf6LRCGA9i53mlYecO4IzT51TGPpvWucNSCh1CBM0QTaLn73Y7GFO3";
const ED25519_PREHASHED_SIG: &str = "untrusted comment: signature from minisign secret key
RUQf6LRCGA9i559r3g7V1qNyJDApGip8MfqcadIgT9CuhV3EMhHoN1mGTkUidF/z7SrlQgXdy8ofjb7bNJJylDOocrCo8KLzZwo=
trusted comment: timestamp:1556193335\tfile:test
y/rUw2y8/hOUYjZU71eHp/Wo1KZ40fGy2VJEDl34XMJM+TX48Ss/17u3IvIfbVR1FkZZSNCisQbuQY+bHwhEBg==";
const ED25519_LEGACY_SIG: &str = "untrusted comment: signature from minisign secret key
RWQf6LRCGA9i59SLOFxz6NxvASXDJeRtuZykwQepbDEGt87ig1BNpWaVWuNrm73YiIiJbq71Wi+dP9eKL8OC351vwIasSSbXxwA=
trusted comment: timestamp:1555779966\tfile:test
QtKMXWyYcwdpZAlPF7tE2ENJkRd1ujvKjlj1m9RtHTBnZPa5WKU5uWRs5GoP5M/VqE81QFuMKI5k/SfNQUaOAA==";

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let d = std::env::temp_dir().join(format!("ap_update_{tag}_{}_{}", std::process::id(), nanos));
    fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn embedded_slh_dsa_public_keys_both_parse_cleanly() {
    for pk in UPDATE_PUBKEYS {
        assert!(
            pk.starts_with("U0"),
            "expected Minisign 2.x SLH-DSA key prefix 'U0', got '{pk}'"
        );
        PublicKey::from_base64(pk).expect("embedded public key must parse cleanly");
    }
    assert_ne!(UPDATE_PUBKEYS[0], UPDATE_PUBKEYS[1]);
}

#[test]
fn signature_verifier_enforces_key_comment_tamper_legacy_and_anti_rollback() {
    let cur = Version::parse("0.6.1").unwrap();
    let comment = "timestamp:1556193335\tfile:test";

    // Valid pre-hashed signature passes with exact trusted comment and newer target version.
    verify_sha256sums_signature_with_comment(
        b"test",
        ED25519_PREHASHED_SIG,
        "v0.7.0",
        &cur,
        &[ED25519_TEST_PK],
        comment,
    )
    .expect("valid prehashed signature must pass");

    // Wrong key (production SLH-DSA keys) must fail.
    assert!(matches!(
        verify_sha256sums_signature_with_comment(
            b"test",
            ED25519_PREHASHED_SIG,
            "v0.7.0",
            &cur,
            &UPDATE_PUBKEYS,
            comment,
        ),
        Err(UpdateError::SignatureInvalid(_))
    ));

    // Tampered payload must fail.
    assert!(matches!(
        verify_sha256sums_signature_with_comment(
            b"Test",
            ED25519_PREHASHED_SIG,
            "v0.7.0",
            &cur,
            &[ED25519_TEST_PK],
            comment,
        ),
        Err(UpdateError::SignatureInvalid(_))
    ));

    // Wrong trusted comment (production format mismatch) must fail.
    assert!(matches!(
        verify_sha256sums_signature(
            b"test",
            ED25519_PREHASHED_SIG,
            "v0.7.0",
            &cur,
            &[ED25519_TEST_PK],
        ),
        Err(UpdateError::SignatureInvalid(_))
    ));

    // Legacy non-prehashed Ed25519 signature must be rejected.
    assert!(matches!(
        verify_sha256sums_signature_with_comment(
            b"test",
            ED25519_LEGACY_SIG,
            "v0.7.0",
            &cur,
            &[ED25519_TEST_PK],
            "timestamp:1555779966\tfile:test",
        ),
        Err(UpdateError::SignatureInvalid(_))
    ));

    // Equal or older target version (rollback) must fail.
    for old_tag in ["v0.6.1", "v0.6.0", "0.5.9"] {
        assert!(matches!(
            verify_sha256sums_signature_with_comment(
                b"test",
                ED25519_PREHASHED_SIG,
                old_tag,
                &cur,
                &[ED25519_TEST_PK],
                comment,
            ),
            Err(UpdateError::SignatureInvalid(_))
        ));
    }

    // Oversized metadata must fail.
    let huge = vec![b'a'; super::MAX_METADATA_BYTES + 1];
    assert!(matches!(
        verify_sha256sums_signature(
            &huge,
            ED25519_PREHASHED_SIG,
            "v0.7.0",
            &cur,
            &[ED25519_TEST_PK]
        ),
        Err(UpdateError::SignatureInvalid(_))
    ));
}

#[test]
fn sha256sums_parser_and_file_hasher_match_fips_vectors() {
    let dir = temp_dir("sha256");
    let empty_file = dir.join("empty.bin");
    fs::write(&empty_file, b"").unwrap();
    let abc_file = dir.join("abc.bin");
    fs::write(&abc_file, b"abc").unwrap();

    let empty_hash = sha256_file(&empty_file).unwrap();
    let abc_hash = sha256_file(&abc_file).unwrap();
    assert_eq!(
        format_hex_32(&empty_hash),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        format_hex_32(&abc_hash),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert!(constant_time_eq_32(&abc_hash, &abc_hash));
    assert!(!constant_time_eq_32(&abc_hash, &empty_hash));

    let sums = format!(
        "# comment\n\
         {}  audiophile-player-setup-v0.7.0-win-x64.exe\n\
         {} *./audiophile-player-v0.7.0-win-x64.zip\n",
        format_hex_32(&abc_hash),
        format_hex_32(&empty_hash)
    );
    assert_eq!(
        parse_sha256sums_for_asset(&sums, "audiophile-player-setup-v0.7.0-win-x64.exe"),
        Some(abc_hash)
    );
    assert_eq!(
        parse_sha256sums_for_asset(&sums, "audiophile-player-v0.7.0-win-x64.zip"),
        Some(empty_hash)
    );
    assert_eq!(parse_sha256sums_for_asset(&sums, "missing.exe"), None);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn version_install_kind_and_url_allowlist_rules() {
    assert!(Version::parse("0.7.0") > Version::parse("0.6.1"));
    assert_eq!(Version::parse("v0.7.0"), Version::parse("0.7.0"));
    assert_eq!(Version::parse("0.7.0-rc.1"), None);
    assert_eq!(Version::parse("0.7"), None);
    assert_eq!(Version::parse("not-a-version"), None);

    let lad = Path::new(r"C:\Users\u\AppData\Local");
    let up = Path::new(r"C:\Users\u");
    let setup_loc = Path::new(r"C:\Program Files\Audiophile Player");

    assert_eq!(
        detect_install_kind_for(
            Some(Path::new(
                r"C:\Program Files\Audiophile Player\audiophile-player.exe"
            )),
            Some(setup_loc),
            Some(lad),
            Some(up)
        ),
        InstallKind::Setup
    );
    assert_eq!(
        detect_install_kind_for(
            Some(Path::new(
                r"C:\Users\u\scoop\apps\audiophile-player\0.6.1\audiophile-player.exe"
            )),
            Some(setup_loc),
            Some(lad),
            Some(up)
        ),
        InstallKind::Scoop
    );
    assert_eq!(
        detect_install_kind_for(
            Some(Path::new(
                r"C:\Users\u\AppData\Local\Microsoft\WinGet\Packages\androxylo.AudiophilePlayer\audiophile-player.exe"
            )),
            Some(setup_loc),
            Some(lad),
            Some(up)
        ),
        InstallKind::Winget
    );
    assert_eq!(
        detect_install_kind_for(
            Some(Path::new(
                r"C:\Users\u\AppData\Local\Microsoft\WinGet\Links\audiophile-player.exe"
            )),
            Some(setup_loc),
            Some(lad),
            Some(up)
        ),
        InstallKind::Winget
    );
    assert_eq!(
        detect_install_kind_for(
            Some(Path::new(r"C:\Users\u\.cargo\bin\audiophile-player.exe")),
            Some(setup_loc),
            Some(lad),
            Some(up)
        ),
        InstallKind::Cargo
    );
    assert_eq!(
        detect_install_kind_for(
            Some(Path::new(r"D:\Tools\AP\audiophile-player.exe")),
            Some(setup_loc),
            Some(lad),
            Some(up)
        ),
        InstallKind::Portable
    );

    assert_eq!(
        InstallKind::Scoop.update_command(),
        Some("scoop update audiophile-player")
    );
    assert_eq!(
        InstallKind::Winget.update_command(),
        Some("winget upgrade --id androxylo.AudiophilePlayer --exact")
    );
    assert_eq!(
        InstallKind::Chocolatey.update_command(),
        Some("choco upgrade audiophile-player")
    );
    assert_eq!(
        InstallKind::Cargo.update_command(),
        Some("cargo binstall audiophile-player")
    );

    // Marker-based detection: custom Scoop, custom CARGO_HOME, machine-scope winget, Bootstrap, Chocolatey.
    assert_eq!(
        super::detect_install_kind_with_markers(
            Some(Path::new(
                r"D:\MyScoop\apps\ap-custom\0.7.1\audiophile-player.exe"
            )),
            Some(setup_loc),
            Some(lad),
            Some(up),
            None,
            |p| matches!(
                p.file_name().and_then(|n| n.to_str()),
                Some("install.json" | "manifest.json")
            ),
        ),
        InstallKind::Scoop
    );
    assert_eq!(
        super::detect_install_kind_with_markers(
            Some(Path::new(r"D:\RustHome\bin\audiophile-player.exe")),
            Some(setup_loc),
            Some(lad),
            Some(up),
            None,
            |p| p == Path::new(r"D:\RustHome\.crates2.json"),
        ),
        InstallKind::Cargo
    );
    assert_eq!(
        super::detect_install_kind_with_markers(
            Some(Path::new(
                r"C:\Program Files\WinGet\Packages\androxylo.AudiophilePlayer\audiophile-player.exe"
            )),
            Some(setup_loc),
            Some(lad),
            Some(up),
            None,
            |_| false,
        ),
        InstallKind::Winget
    );
    assert_eq!(
        super::detect_install_kind_with_markers(
            Some(Path::new(
                r"C:\Users\u\AppData\Local\AudiophilePlayer\bin\v0.7.1\audiophile-player.exe"
            )),
            Some(setup_loc),
            Some(lad),
            Some(up),
            None,
            |p| p == Path::new(r"C:\Users\u\AppData\Local\AudiophilePlayer\install-receipt.yaml"),
        ),
        InstallKind::Bootstrap
    );
    assert_eq!(
        super::detect_install_kind_with_markers(
            Some(Path::new(
                r"C:\Program Files\Audiophile Player\audiophile-player.exe"
            )),
            Some(setup_loc),
            Some(lad),
            Some(up),
            Some(Path::new(r"C:\ProgramData\chocolatey")),
            |p| p
                == Path::new(
                    r"C:\ProgramData\chocolatey\lib\audiophile-player\audiophile-player.nupkg"
                ),
        ),
        InstallKind::Chocolatey
    );
    assert_eq!(InstallKind::Setup.update_command(), None);
    assert_eq!(InstallKind::Portable.update_command(), None);

    // URL allowlist & HTTPS parser
    assert!(is_allowed_github_https_url(
        "https://api.github.com/repos/androxylo/audiophile_player/releases/latest"
    ));
    assert!(is_allowed_github_https_url(
        "https://objects.githubusercontent.com/github-production-release-asset/123"
    ));
    assert!(!is_allowed_github_https_url(
        "http://api.github.com/repos/androxylo/audiophile_player/releases/latest"
    ));
    assert!(!is_allowed_github_https_url(
        "https://evil.example/payload.exe"
    ));
    assert!(!is_allowed_github_https_url(
        "https://api.github.com@evil.example/x"
    ));
    assert!(!is_allowed_github_https_url(
        "https://api.github.com:8443/x"
    ));
    assert_eq!(
        split_https_url("https://127.0.0.1/x").map(|(h, _)| h),
        Some("127.0.0.1".to_string())
    );
    assert!(!is_allowed_github_https_url("https://127.0.0.1/x"));

    assert_eq!(map_setup_exit_code(0), 0);
    assert_eq!(map_setup_exit_code(1), HELPER_EXIT_INSTALLER_FAILED);
    assert_eq!(map_setup_exit_code(5), HELPER_EXIT_INSTALLER_FAILED);
}

#[test]
fn github_release_parser_and_notes_sanitizer() {
    let long_body = (1..=30)
        .map(|i| format!("- Line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(sanitize_release_notes(&long_body).len(), 20);

    let json = r###"{
      "tag_name": "v0.7.0",
      "html_url": "https://github.com/androxylo/audiophile_player/releases/tag/v0.7.0",
      "body": "## Highlights\n- Added updater\n* Fixed bug",
      "assets": [
        {
          "name": "audiophile-player-setup-v0.7.0-win-x64.exe",
          "size": 12345,
          "browser_download_url": "https://github.com/androxylo/audiophile_player/releases/download/v0.7.0/audiophile-player-setup-v0.7.0-win-x64.exe"
        },
        {
          "name": "evil.exe",
          "size": 100,
          "browser_download_url": "https://evil.example/evil.exe"
        }
      ]
    }"###;
    let info = parse_github_release_json(json).unwrap();
    assert_eq!(info.version, "0.7.0");
    assert_eq!(info.notes, vec!["Highlights", "Added updater", "Fixed bug"]);
    assert_eq!(info.assets.len(), 1);
    assert!(info.find_asset("evil.exe").is_none());
}

#[test]
fn session_handoff_roundtrip_expiry_and_state_file_persistence() {
    let dir = temp_dir("handoff");
    let hp = dir.join("session-handoff.json");
    let valid_hash = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_string();

    let hf = SessionHandoff {
        port: 8087,
        cookie_hashes: vec![valid_hash.clone(), "bad-short".to_string()],
        expires_unix_s: 1_000,
    };
    hf.write_secure(&hp).unwrap();
    let loaded = SessionHandoff::read_and_delete(&hp, 999).expect("unexpired handoff must load");
    assert_eq!(loaded.port, 8087);
    assert_eq!(loaded.cookie_hashes, vec![valid_hash]);
    assert!(!hp.exists(), "handoff file must be deleted on read");

    hf.write_secure(&hp).unwrap();
    assert_eq!(SessionHandoff::read_and_delete(&hp, 1_001), None);
    assert!(!hp.exists(), "expired handoff file must be deleted");

    let sp = dir.join("update.json");
    let sf = UpdateStateFile {
        last_check_unix_s: Some(1_798_200_000),
        etag: Some("\"abc\"".to_string()),
        latest: None,
        dismissed: Some("0.7.0".to_string()),
    };
    sf.save(&sp);
    let sf2 = UpdateStateFile::load(&sp);
    assert_eq!(sf2.last_check_unix_s, Some(1_798_200_000));
    assert_eq!(sf2.etag.as_deref(), Some("\"abc\""));
    assert_eq!(sf2.dismissed.as_deref(), Some("0.7.0"));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn portable_zip_extract_swap_and_rollback_in_temp_dir() {
    let dir = temp_dir("portable");
    let zip_ok = dir.join("ok.zip");
    {
        let f = File::create(&zip_ok).unwrap();
        let mut zw = zip::ZipWriter::new(f);
        let opts = zip::write::SimpleFileOptions::default();
        zw.start_file("sub/audiophile-player.exe", opts).unwrap();
        zw.write_all(b"NEW-BINARY").unwrap();
        zw.finish().unwrap();
    }
    let extracted = extract_portable_exe(&zip_ok, &dir.join("out")).unwrap();
    assert_eq!(fs::read(&extracted).unwrap(), b"NEW-BINARY");

    let current_exe = dir.join("audiophile-player.exe");
    fs::write(&current_exe, b"OLD-BINARY").unwrap();
    let old_exe = old_exe_path_for(&current_exe);

    swap_portable_binary(&current_exe, &extracted, &old_exe).unwrap();
    assert_eq!(fs::read(&current_exe).unwrap(), b"NEW-BINARY");
    assert_eq!(fs::read(&old_exe).unwrap(), b"OLD-BINARY");

    rollback_portable_binary(&old_exe, &current_exe).unwrap();
    assert_eq!(fs::read(&current_exe).unwrap(), b"OLD-BINARY");
    assert!(!old_exe.exists());

    // Zip-slip path traversal must be rejected.
    let zip_evil = dir.join("evil.zip");
    {
        let f = File::create(&zip_evil).unwrap();
        let mut zw = zip::ZipWriter::new(f);
        let opts = zip::write::SimpleFileOptions::default();
        zw.start_file("../audiophile-player.exe", opts).unwrap();
        zw.write_all(b"EVIL").unwrap();
        zw.finish().unwrap();
    }
    assert!(matches!(
        extract_portable_exe(&zip_evil, &dir.join("out_evil")),
        Err(UpdateError::SignatureInvalid(_))
    ));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn cli_extracts_and_strips_one_shot_update_launch_args() {
    let args = [
        "audiophile-player",
        "--tray",
        "--after-update=0.6.1",
        "--session-handoff",
        r"C:\Temp\hf.json",
        "--update-failed=uac_declined",
    ];
    let (clean, launch) =
        crate::cli_args::extract_update_launch_args(args.iter().map(std::ffi::OsString::from));
    assert_eq!(
        clean,
        vec![
            std::ffi::OsString::from("audiophile-player"),
            std::ffi::OsString::from("--tray"),
        ]
    );
    assert_eq!(launch.after_update.as_deref(), Some("0.6.1"));
    assert_eq!(launch.update_failed.as_deref(), Some("uac_declined"));
    assert_eq!(
        launch.session_handoff,
        Some(PathBuf::from(r"C:\Temp\hf.json"))
    );

    // Helper modes preserve their full argv.
    let helper_args = [
        "helper.exe",
        "--apply-update",
        r"C:\setup.exe",
        "--log",
        r"C:\a.log",
        "--session-handoff",
        r"C:\hf.json",
        "--old-exe",
        r"C:\old.exe",
    ];
    let (clean_helper, launch_helper) = crate::cli_args::extract_update_launch_args(
        helper_args.iter().map(std::ffi::OsString::from),
    );
    assert_eq!(clean_helper.len(), helper_args.len());
    assert_eq!(launch_helper.session_handoff, None);
}

#[test]
fn msix_install_kind_takes_precedence_and_disables_self_update() {
    use super::detect_install_kind_with_msix;

    let setup_exe = Path::new(r"C:\Program Files\Audiophile Player\audiophile-player.exe");
    let setup_loc = Path::new(r"C:\Program Files\Audiophile Player");
    let lad = Path::new(r"C:\Users\u\AppData\Local");
    let up = Path::new(r"C:\Users\u");
    let choco = Path::new(r"C:\ProgramData\chocolatey");

    let kind = detect_install_kind_with_msix(
        true,
        Some(setup_exe),
        Some(setup_loc),
        Some(lad),
        Some(up),
        Some(choco),
        |_| true,
    );
    assert_eq!(kind, InstallKind::Msix);
    assert_eq!(kind.as_str(), "msix");
    assert!(kind.is_package_manager());
    assert_eq!(
        kind.update_command(),
        Some("Microsoft Store > Library > Get updates")
    );

    // When not packaged, falls through to normal marker detection.
    let unpacked = detect_install_kind_with_msix(
        false,
        Some(setup_exe),
        Some(setup_loc),
        Some(lad),
        Some(up),
        Some(choco),
        |_| true,
    );
    assert_eq!(unpacked, InstallKind::Chocolatey);
}
