// SPDX-License-Identifier: GPL-3.0-or-later
// Stage-3 review tests: audiophile-player-core serialization boundaries (JSON, config.toml editor, YAML-lite,
// filterdb library/album/relink YAML, my-filters.yaml editor, root:rel keys).
// Note: T3-AP-4 JSON Float/Int variant and -0.0 tests were judged TEST_BUG and omitted.

use std::collections::BTreeMap;

use audiophile_player_core::config::{
    PlayerConfig, format_toml_value_for_key, toml_quote_string, unset_toml_key_preserving_comments,
    upsert_toml_key_preserving_comments,
};
use audiophile_player_core::filter_db::{
    AlbumAnalysisFile, AlbumTrackAnalysis, FILTER_DB_SCHEMA_VERSION, LibraryManifest, RelinkEntry,
    RelinkReport, TRUE_PEAK_METER_4X_12, TRUE_PEAK_METER_8X_64, normalize_rel_path, split_root_key,
};
use audiophile_player_core::json::JsonValue;
use audiophile_player_core::track_db::{PostChainKey, PostChainPeakEntry};
use audiophile_player_core::user_filters::{
    UserFiltersFile, format_root_rel_key, upsert_entry_preserving_comments,
};
use audiophile_player_core::yaml_lite::{parse_yaml_string, yaml_quote};

struct XorShift(u64);
impl XorShift {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
}

const PALETTE: &[char] = &[
    'a', 'Z', '7', ' ', '"', '\'', '\\', '#', ':', ',', '{', '}', '[', ']', '-', '!', '&', '*',
    '%', '|', '>', '\n', '\r', '\t', '\u{1}', '\u{7f}', '\u{85}', '\u{a0}', '\u{2028}', 'é', '日',
    '🎵', '\u{feff}',
];

fn gen_str(rng: &mut XorShift, max_len: u64) -> String {
    let n = rng.below(max_len + 1);
    (0..n)
        .map(|_| PALETTE[rng.below(PALETTE.len() as u64) as usize])
        .collect()
}

// =============================================================================================
// JSON
// =============================================================================================

fn gen_f64(rng: &mut XorShift) -> f64 {
    match rng.below(10) {
        0 => f64::MIN_POSITIVE / ((1 + rng.below(1 << 20)) as f64), // subnormal
        1 => f64::MAX / ((1 + rng.below(1000)) as f64),
        2 => -(rng.unit() * 1e-300),
        3 => 0.5,
        4 => (rng.next() as i64) as f64 * 1e10,
        _ => f64::from_bits(rng.next()),
    }
}

fn gen_json(rng: &mut XorShift, depth: u32) -> JsonValue {
    let pick = if depth >= 6 {
        rng.below(5)
    } else {
        rng.below(7)
    };
    match pick {
        0 => JsonValue::Null,
        1 => JsonValue::Bool(rng.below(2) == 0),
        2 => JsonValue::Int(match rng.below(4) {
            0 => i64::MIN,
            1 => i64::MAX,
            2 => 0,
            _ => rng.next() as i64,
        }),
        3 => {
            let f = gen_f64(rng);
            if f.is_finite() {
                JsonValue::Float(f)
            } else {
                JsonValue::Float(1.5)
            }
        }
        4 => JsonValue::Str(gen_str(rng, 24)),
        5 => JsonValue::Array(
            (0..rng.below(4))
                .map(|_| gen_json(rng, depth + 1))
                .collect(),
        ),
        _ => JsonValue::Object(
            (0..rng.below(4))
                .map(|_| (gen_str(rng, 8), gen_json(rng, depth + 1)))
                .collect(),
        ),
    }
}

/// Semantic equality: an integral Float may come back as Int (documented in finding notes), but
/// the numeric value must be bit-identical (so -0.0 vs 0 is a mismatch).
fn json_sem_eq(a: &JsonValue, b: &JsonValue) -> bool {
    match (a, b) {
        (JsonValue::Float(x), JsonValue::Float(y)) => x.to_bits() == y.to_bits(),
        (JsonValue::Float(x), JsonValue::Int(n)) => (*n as f64).to_bits() == x.to_bits(),
        (JsonValue::Array(x), JsonValue::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(p, q)| json_sem_eq(p, q))
        }
        (JsonValue::Object(x), JsonValue::Object(y)) => {
            x.len() == y.len()
                && x.iter()
                    .zip(y)
                    .all(|((k1, v1), (k2, v2))| k1 == k2 && json_sem_eq(v1, v2))
        }
        _ => a == b,
    }
}

#[test]
fn review_roundtrip_json_generated_compact_and_pretty() {
    let mut rng = XorShift(0x9e37_79b9_7f4a_7c15);
    let mut neg_zero_skips = 0;
    for i in 0..4000 {
        let v = gen_json(&mut rng, 0);
        let compact = v.to_compact_string();
        if compact.contains("-0,") || compact.ends_with("-0") {
            neg_zero_skips += 1; // -0.0 excluded (T3-AP-4 judged TEST_BUG)
        }
        for text in [compact.clone(), v.to_pretty_string()] {
            let back = JsonValue::parse(&text).unwrap_or_else(|e| panic!("case {i}: {e}\n{text}"));
            if !compact.contains("-0") {
                assert!(
                    json_sem_eq(&v, &back),
                    "case {i}: {v:?}\n -> {text}\n -> {back:?}"
                );
            }
            // decode -> encode is byte-stable.
            assert_eq!(
                back.to_compact_string(),
                JsonValue::parse(&back.to_compact_string())
                    .unwrap()
                    .to_compact_string()
            );
        }
    }
    let _ = neg_zero_skips;
}

#[test]
fn review_roundtrip_json_edge_strings_and_numbers() {
    let all_controls: String = (0u32..0x20).filter_map(char::from_u32).collect();
    let cases = vec![
        JsonValue::Str(String::new()),
        JsonValue::Str(all_controls),
        JsonValue::Str("\u{7f}\u{2028}\u{2029}\u{feff}\u{10ffff}🎵\\\"/".to_string()),
        JsonValue::Str("x".repeat(1 << 20)),
        JsonValue::Array(vec![]),
        JsonValue::Object(vec![]),
        JsonValue::Object(vec![
            ("".into(), JsonValue::Null),
            ("".into(), JsonValue::Int(1)),
        ]),
        JsonValue::Int(i64::MIN),
        JsonValue::Int(i64::MAX),
        JsonValue::Float(f64::MIN_POSITIVE),
        JsonValue::Float(5e-324),
        JsonValue::Float(f64::MAX),
        JsonValue::Float(-f64::MAX),
        JsonValue::Float(0.1 + 0.2),
    ];
    for v in cases {
        let back = JsonValue::parse(&v.to_compact_string()).unwrap();
        assert!(json_sem_eq(&v, &back), "{v:?} -> {back:?}");
    }
    // Non-finite floats serialize as null (documented lossy mapping).
    for f in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        assert_eq!(JsonValue::Float(f).to_compact_string(), "null");
    }
}

// =============================================================================================
// config.toml: format_toml_value_for_key -> upsert -> from_toml_str -> get_value_str
// =============================================================================================

fn config_roundtrip(key: &str, raw: &str) -> Result<Option<String>, String> {
    let lit = format_toml_value_for_key(key, raw)?;
    let text = upsert_toml_key_preserving_comments(None, key, &lit)?;
    let cfg = PlayerConfig::from_toml_str(&text).map_err(|e| format!("{e}\n---\n{text}"))?;
    Ok(cfg.get_value_str(key))
}

#[test]
fn review_roundtrip_config_every_key_sample_values() {
    #[cfg(windows)]
    let abs = r"C:\Users\Rev #1\Mü'sic";
    #[cfg(not(windows))]
    let abs = "/Users/rev #1/Mü'sic \"x\"";
    let cases: &[(&str, &str, &str)] = &[
        (
            "player.device",
            "Gungnir 2 'Unison' #1 \"x\"",
            "Gungnir 2 'Unison' #1 \"x\"",
        ),
        ("player.output", "wasapi", "wasapi"),
        ("player.music_dir", abs, abs),
        ("player.filter", "GAUSS-LONG-LP", "gauss-long-lp"),
        ("player.max_taps", "4000000", "4000000"),
        ("player.max_rate", "384000", "384000"),
        ("player.port", "65535", "65535"),
        ("player.opt", "HIGH", "high"),
        ("convolution.enabled", "off", "false"),
        ("quantizer.dac_bits", "24", "24"),
        ("upnp.enabled", "0", "false"),
        (
            "upnp.friendly_name",
            "Ünïcødé 'Room' # \\ \t tab",
            "Ünïcødé 'Room' # \\ \t tab",
        ),
        ("upnp.port", "1", "1"),
        ("upnp.bind_ip", "192.168.1.5", "192.168.1.5"),
        ("capture.enabled", "yes", "true"),
        ("ultimate.enabled", "true", "true"),
        ("ultimate.genre_rules", "false", "false"),
        ("ultimate.learn_on_play", "true", "true"),
        ("filters.mode", "mine", "mine"),
    ];
    for (key, raw, expected) in cases {
        let got = config_roundtrip(key, raw).unwrap_or_else(|e| panic!("{key}={raw:?}: {e}"));
        assert_eq!(got.as_deref(), Some(*expected), "{key}={raw:?}");
    }
}

#[test]
fn review_roundtrip_config_free_text_generated() {
    let mut rng = XorShift(7);
    for _ in 0..2000 {
        let s = gen_str(&mut rng, 30);
        let s = s.trim().to_string();
        if s.is_empty() {
            continue;
        }
        for key in ["player.device", "upnp.friendly_name"] {
            match config_roundtrip(key, &s) {
                Ok(got) => assert_eq!(got.as_deref(), Some(s.as_str()), "{key}={s:?}"),
                Err(e) => {
                    panic!("{key}={s:?} accepted by the writer but rejected by the reader: {e}")
                }
            }
        }
    }
}

#[test]
fn review_roundtrip_toml_quote_then_upsert_unset_preserves_comments() {
    let base = "# header\n[player]\n# keep me\ndevice = 'old' # trailing\n\n[upnp]\nport = 5000\n";
    let lit = toml_quote_string("new # not a comment");
    let up = upsert_toml_key_preserving_comments(Some(base), "player.device", &lit).unwrap();
    assert!(up.contains("# keep me") && up.contains("# trailing") && up.contains("[upnp]"));
    let cfg = PlayerConfig::from_toml_str(&up).unwrap();
    assert_eq!(
        cfg.get_value_str("player.device").as_deref(),
        Some("new # not a comment")
    );
    let (unset, removed) = unset_toml_key_preserving_comments(&up, "player.device").unwrap();
    assert!(removed);
    let cfg2 = PlayerConfig::from_toml_str(&unset).unwrap();
    assert_eq!(cfg2.get_value_str("player.device"), None);
    assert_eq!(cfg2.get_value_str("upnp.port").as_deref(), Some("5000"));
}

// =============================================================================================
// YAML-lite string quoting
// =============================================================================================

#[test]
fn review_roundtrip_yaml_quote_parse_generated() {
    let mut rng = XorShift(99);
    for _ in 0..5000 {
        let s = gen_str(&mut rng, 40);
        assert_eq!(parse_yaml_string(&yaml_quote(&s)).unwrap(), s, "{s:?}");
    }
    let long = "\\\"'#: \u{1}".repeat(10_000);
    assert_eq!(parse_yaml_string(&yaml_quote(&long)).unwrap(), long);
}

// =============================================================================================
// filterdb/library.yaml
// =============================================================================================

#[test]
fn review_roundtrip_library_manifest_generated() {
    let mut rng = XorShift(1234);
    for _ in 0..500 {
        let mut m = LibraryManifest::new(rng.below(1000) as u32);
        let n = rng.below(4);
        for i in 0..n {
            let name = if i == 0 {
                "main".to_string()
            } else {
                format!("root{}", i + 1)
            };
            m.roots.insert(name, gen_str(&mut rng, 30));
        }
        m.last_scan_started_unix_s = rng.next();
        m.last_scan_finished_unix_s = u64::MAX;
        m.last_scan_folders = 0;
        m.last_scan_files = rng.next();
        m.suggested_changed_since_previous = rng.below(10);
        let y = m.to_yaml_string();
        let back = LibraryManifest::from_yaml_str(&y).unwrap_or_else(|e| panic!("{e}\n{y}"));
        assert_eq!(back, m, "\n{y}");
        assert_eq!(back.to_yaml_string(), y);
    }
}

// =============================================================================================
// Per-album analysis YAML
// =============================================================================================

fn fmt_round(v: f64, prec: usize) -> f64 {
    format!("{v:.prec$}").parse().unwrap()
}

fn gen_track(rng: &mut XorShift) -> AlbumTrackAnalysis {
    let sample_rate = [44_100u32, 48_000, 96_000, 192_000, 384_000][rng.below(5) as usize];
    let tp = if rng.below(3) == 0 {
        None
    } else {
        Some(fmt_round(-20.0 * rng.unit(), 4))
    };
    let meter = match (tp, rng.below(3)) {
        (Some(_), 0) => Some(TRUE_PEAK_METER_4X_12.to_string()),
        (Some(_), 1) => Some(TRUE_PEAK_METER_8X_64.to_string()),
        _ => None,
    };
    let feff = if rng.below(2) == 0 {
        None
    } else {
        Some(19_381 + rng.below((sample_rate / 2 - 19_381) as u64 + 1) as u32)
    };
    let peaks = (0..rng.below(3))
        .map(|_| PostChainPeakEntry {
            key: PostChainKey {
                upsampler: format!("u{}", gen_str(rng, 10)),
                f_eff_hz: rng.next() as u32,
                output_rate_hz: rng.next() as u32,
                deemphasis: rng.below(2) == 0,
                hf_noise_filter: rng.below(2) == 0,
                rew_filter_hash: gen_str(rng, 16),
            },
            peak_dbfs: fmt_round(-30.0 * rng.unit() + 3.0, 10),
        })
        .collect();
    AlbumTrackAnalysis {
        suggested: gen_str(rng, 12),
        why: format!("w{}", gen_str(rng, 20)),
        rule: gen_str(rng, 12),
        detector_version: rng.next() as u32,
        md5: if rng.below(2) == 0 {
            None
        } else {
            Some(gen_str(rng, 32))
        },
        size: rng.next(),
        mtime_unix_s: rng.next(),
        seconds: fmt_round(rng.unit() * 10_000.0, 3),
        head_hash: if rng.below(2) == 0 {
            None
        } else {
            Some(gen_str(rng, 32))
        },
        sample_rate,
        bits: rng.next() as u16,
        effective_bits: rng.next() as u16,
        bandwidth_hz: rng.next() as u32,
        fake_hires: gen_str(rng, 10),
        effective_nyquist_hz: feff,
        apodizing_needed: gen_str(rng, 10),
        apod_events: rng.next() as u32,
        loud_and_clipped: gen_str(rng, 10),
        hf_noise: gen_str(rng, 10),
        lossy_origin: rng.below(2) == 0,
        deemphasis: rng.below(2) == 0,
        lufs: if rng.below(2) == 0 {
            None
        } else {
            Some(fmt_round(-40.0 * rng.unit(), 3))
        },
        sample_peak: fmt_round(rng.unit(), 6),
        true_peak_dbtp: tp,
        true_peak_meter: meter,
        clipped_runs: rng.next() as u32,
        post_chain_peaks: peaks,
    }
}

#[test]
fn review_roundtrip_album_analysis_yaml_generated() {
    let mut rng = XorShift(0x5151_5151);
    for case in 0..300 {
        let mut album = AlbumAnalysisFile::new(
            gen_str(&mut rng, 10),
            normalize_rel_path(&gen_str(&mut rng, 30)),
            rng.next() as u32,
        );
        album.scanned_unix_s = rng.next();
        for _ in 0..rng.below(4) {
            album
                .tracks
                .insert(gen_str(&mut rng, 25), gen_track(&mut rng));
        }
        let y = album.to_yaml_string();
        let back = AlbumAnalysisFile::from_yaml_str(&y)
            .unwrap_or_else(|e| panic!("case {case}: {e}\n{y}"));
        assert_eq!(back, album, "case {case}\n{y}");
        assert_eq!(
            back.to_yaml_string(),
            y,
            "decode->encode byte-equal, case {case}"
        );
    }
}

#[test]
fn review_roundtrip_album_analysis_empty_tracks_and_empty_strings() {
    let mut album = AlbumAnalysisFile::new("", "", 0);
    album.scanned_unix_s = 0;
    let back = AlbumAnalysisFile::from_yaml_str(&album.to_yaml_string()).unwrap();
    assert_eq!(back, album);
    album.tracks.insert(
        String::new(),
        AlbumTrackAnalysis {
            why: "x".into(),
            ..Default::default()
        },
    );
    let y = album.to_yaml_string();
    let back = AlbumAnalysisFile::from_yaml_str(&y).unwrap_or_else(|e| panic!("{e}\n{y}"));
    assert_eq!(back, album, "\n{y}");
}

/// A writer-side non-finite value (e.g. NaN sample_peak / seconds from a corrupt Schema-1 entry
/// migrated via `from_schema1`) must be sanitized rather than emitting `NaN`/`inf` that breaks
/// loading the entire album file (T3-AP-5).
#[test]
fn review_album_yaml_non_finite_fields_do_not_poison_file() {
    let mut album = AlbumAnalysisFile::new("main", "A/B", 1);
    let ok = AlbumTrackAnalysis {
        why: "x".into(),
        sample_peak: 0.5,
        ..Default::default()
    };
    album.tracks.insert("good.flac".into(), ok);
    album.tracks.insert(
        "bad.flac".into(),
        AlbumTrackAnalysis {
            why: "x".into(),
            sample_peak: f64::NAN,
            seconds: f64::INFINITY,
            ..Default::default()
        },
    );
    let y = album.to_yaml_string();
    let back = AlbumAnalysisFile::from_yaml_str(&y);
    assert!(
        back.is_ok(),
        "writer output rejected by reader: {:?}",
        back.err()
    );
}

// =============================================================================================
// relink-report.yaml
// =============================================================================================

#[test]
fn review_roundtrip_relink_report_generated() {
    let mut rng = XorShift(31337);
    for _ in 0..500 {
        let moves = (0..rng.below(4))
            .map(|_| RelinkEntry {
                old_key: format!("main:{}", gen_str(&mut rng, 20)),
                new_key: format!("nas:{}", gen_str(&mut rng, 20)),
                md5: if rng.below(2) == 0 {
                    None
                } else {
                    Some(gen_str(&mut rng, 32))
                },
            })
            .collect();
        let mut r = RelinkReport::new(moves);
        r.generated_unix_s = rng.next();
        let y = r.to_yaml_string();
        let back = RelinkReport::from_yaml_str(&y).unwrap_or_else(|e| panic!("{e}\n{y}"));
        assert_eq!(back, r, "\n{y}");
        assert_eq!(back.schema, FILTER_DB_SCHEMA_VERSION);
    }
}

// =============================================================================================
// my-filters.yaml editor + root:rel keys
// =============================================================================================

#[test]
fn review_roundtrip_user_filters_upsert_then_parse_generated() {
    let mut rng = XorShift(4242);
    let mut text: Option<String> = None;
    let mut expected: BTreeMap<String, (String, Option<String>)> = BTreeMap::new();
    for i in 0..200 {
        // Keys as produced by the app: root:rel/folder/file with arbitrary file names.
        let fname = format!("f{i}{}", gen_str(&mut rng, 15).replace(['/', '\\'], "_"));
        let fname = fname.trim().to_string();
        let key = format_root_rel_key("main", "Album/CD 1", Some(&fname));
        let note = gen_str(&mut rng, 20);
        let new_text = upsert_entry_preserving_comments(
            text.as_deref(),
            "tracks",
            &key,
            Some("sinc-steep-4m"),
            Some(rng.below(2) == 0),
            None,
            Some("0123456789abcdef0123456789abcdef"),
            Some(&note),
        );
        let parsed = UserFiltersFile::from_yaml_str(&new_text)
            .unwrap_or_else(|e| panic!("iteration {i} key {key:?}: {e}\n{new_text}"));
        let (root, rel) = split_root_key(&key);
        #[cfg(windows)]
        let canon = format!("{}:{}", root.to_lowercase(), rel.to_lowercase());
        #[cfg(not(windows))]
        let canon = format!("{root}:{rel}");
        expected.insert(
            canon,
            (
                key.clone(),
                if note.is_empty() {
                    None
                } else {
                    Some(note.clone())
                },
            ),
        );
        for (canon, (orig, note)) in &expected {
            let (got_orig, entry) = parsed
                .tracks
                .get(canon)
                .unwrap_or_else(|| panic!("iteration {i}: lost entry {canon:?}\n{new_text}"));
            assert_eq!(got_orig, orig);
            assert_eq!(entry.filter.as_deref(), Some("sinc-steep-4m"));
            assert_eq!(&entry.note, note, "note for {orig:?}");
        }
        assert_eq!(parsed.tracks.len(), expected.len());
        text = Some(new_text);
    }
}

#[test]
fn review_roundtrip_root_rel_key_format_split() {
    let mut rng = XorShift(5);
    for _ in 0..3000 {
        let seg = |rng: &mut XorShift| {
            let s: String = gen_str(rng, 8)
                .chars()
                .filter(|c| !matches!(c, '/' | '\\'))
                .collect();
            let s = s.trim().to_string();
            if s.is_empty() || s == "." {
                "d".to_string()
            } else {
                s
            }
        };
        let folder = format!("{}/{}", seg(&mut rng), seg(&mut rng));
        let file = format!("{}.flac", seg(&mut rng));
        let key = format_root_rel_key("root2", &folder, Some(&file));
        let (root, rel) = split_root_key(&key);
        assert_eq!(root, "root2");
        assert_eq!(rel, format!("{folder}/{file}"), "key {key:?}");
    }
}

/// File names with leading/trailing spaces or a backslash (legal on macOS/Linux; leading space
/// legal on Windows) survive format_root_rel_key -> split_root_key without colliding (T3-AP-6).
#[test]
fn review_root_rel_key_preserves_edge_file_names() {
    for file in [" intro.flac", "outro.flac ", "a\\b.flac"] {
        let key = format_root_rel_key("main", "", Some(file));
        let (_, rel) = split_root_key(&key);
        assert_eq!(rel, file, "file {file:?} -> key {key:?} -> rel {rel:?}");
    }
}
