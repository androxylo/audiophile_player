// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Opt-in real-file corpus harness for Audiophile Player round-trip tests.
//!
//! Never reads the user's music folder unless `AP_CORPUS_DIR` / `AP_CORPUS_FILE` (or the legacy
//! `AP_NULL_LIBRARY` / `AP_NULL_FILE` env vars) are explicitly set. Strictly read-only: only opens
//! corpus files for reading; any temporary outputs belong in `std::env::temp_dir()` or `target/`.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Default maximum files sampled per test (`AP_CORPUS_N`).
pub const DEFAULT_CORPUS_N: usize = 3;

/// Default wall-clock budget in seconds per test (`AP_CORPUS_BUDGET_S`).
pub const DEFAULT_CORPUS_BUDGET_SECS: u64 = 60;

/// Default maximum file size in bytes (`512 MiB`, `AP_CORPUS_MAX_BYTES`).
pub const DEFAULT_CORPUS_MAX_BYTES: u64 = 512 * 1024 * 1024;

/// Maximum candidate files collected during a deterministic tree walk.
const MAX_WALK_CANDIDATES: usize = 50_000;

/// Optional format filter parsed from `AP_CORPUS_MIN_RATE`, `AP_CORPUS_MAX_RATE`, `AP_CORPUS_BITS`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FormatFilter {
    pub min_rate_hz: Option<u32>,
    pub max_rate_hz: Option<u32>,
    pub bits_per_sample: Option<u16>,
}

impl FormatFilter {
    /// Read optional format bounds from the environment.
    pub fn from_env() -> Self {
        Self {
            min_rate_hz: env_nonempty("AP_CORPUS_MIN_RATE", "").and_then(|s| s.parse().ok()),
            max_rate_hz: env_nonempty("AP_CORPUS_MAX_RATE", "").and_then(|s| s.parse().ok()),
            bits_per_sample: env_nonempty("AP_CORPUS_BITS", "").and_then(|s| s.parse().ok()),
        }
    }

    /// Returns true if `(sample_rate_hz, bits_per_sample)` matches all configured bounds.
    pub fn matches(&self, sample_rate_hz: u32, bits_per_sample: u16) -> bool {
        if let Some(min) = self.min_rate_hz
            && sample_rate_hz < min
        {
            return false;
        }
        if let Some(max) = self.max_rate_hz
            && sample_rate_hz > max
        {
            return false;
        }
        if let Some(bits) = self.bits_per_sample
            && bits_per_sample != bits
        {
            return false;
        }
        true
    }
}

/// Active opt-in corpus selection with deterministic seed and wall-clock budget.
#[derive(Debug, Clone)]
pub struct Corpus {
    pub seed: u64,
    pub files: Vec<PathBuf>,
    roots: Vec<PathBuf>,
    budget: Duration,
    started: Instant,
    test: &'static str,
    format_filter: FormatFilter,
}

/// Result of resolving the opt-in corpus environment variables.
#[derive(Debug, Clone)]
pub enum Source {
    Corpus(Corpus),
    None { reason: String },
}

fn env_nonempty(primary: &str, legacy: &str) -> Option<String> {
    let val = std::env::var(primary)
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            if legacy.is_empty() {
                None
            } else {
                std::env::var(legacy).ok().filter(|s| !s.trim().is_empty())
            }
        })?;
    Some(val.trim().to_owned())
}

fn parse_u64(s: &str) -> Option<u64> {
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16).ok()
    } else {
        s.parse::<u64>().ok()
    }
}

/// Generate a fresh non-zero seed from wall-clock nanoseconds and PID.
pub fn fresh_seed() -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x2026_1126_9E37_79B9);
    let mixed = nanos ^ (u64::from(std::process::id()).wrapping_mul(0x9E37_79B9_7F4A_7C15));
    if mixed == 0 {
        0xA5A5_5A5A_1234_5678
    } else {
        mixed
    }
}

/// SplitMix64 PRNG matching `audiophile-player-verify::pick::random_chunk_sizes`.
#[inline]
pub fn splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Deterministic seeded random chunk-size sequence (mixing tiny, medium, and large blocks)
/// summing to `total_frames`.
pub fn random_chunk_sizes(total_frames: usize, seed: u64) -> Vec<usize> {
    let mut state = if seed == 0 {
        0xA5A5_5A5A_1234_5678
    } else {
        seed
    };
    let mut chunks = Vec::new();
    let mut remaining = total_frames;
    while remaining > 0 {
        let r = splitmix64(&mut state);
        let size = match r % 3 {
            0 => 1 + (r as usize % 37),         // tiny edge blocks
            1 => 128 + (r as usize % 3_969),    // medium blocks (128..4096)
            _ => 4_097 + (r as usize % 20_480), // large blocks (4097..24576)
        };
        let take = size.min(remaining);
        chunks.push(take);
        remaining -= take;
    }
    chunks
}

fn resolve_corpus_path(path: PathBuf) -> PathBuf {
    if path.exists() || path.is_absolute() {
        return path;
    }
    let from_workspace = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join(&path);
    if from_workspace.exists() {
        from_workspace
    } else {
        path
    }
}

fn is_remote_root(path: &Path) -> bool {
    let s = path.to_string_lossy();
    s.starts_with(r"\\") || s.starts_with("//")
}

fn has_allowed_ext(path: &Path, exts: &[String]) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    exts.iter().any(|allowed| ext.eq_ignore_ascii_case(allowed))
}

fn walk_sorted(dir: &Path, exts: &[String], max_bytes: u64, out: &mut Vec<PathBuf>, cap: usize) {
    if out.len() >= cap {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|de| de.path())).collect();
    entries.sort();
    for path in entries {
        if out.len() >= cap {
            break;
        }
        if let Some(name) = path.file_name().and_then(|n| n.to_str())
            && (name.starts_with('.')
                || name.eq_ignore_ascii_case("$RECYCLE.BIN")
                || name.eq_ignore_ascii_case("System Volume Information"))
        {
            continue;
        }
        // Never follow symlinks or directory junctions.
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            walk_sorted(&path, exts, max_bytes, out, cap);
        } else if meta.is_file() && meta.len() <= max_bytes && has_allowed_ext(&path, exts) {
            out.push(path);
        }
    }
}

/// Resolve the opt-in real-file corpus for `test` using default `AP_CORPUS_N` (`3`).
pub fn corpus(test: &'static str, exts: &[&str]) -> Source {
    corpus_with_limit(test, exts, None)
}

/// Resolve the opt-in real-file corpus with an optional default max-file override (e.g. `1` for
/// heavy DSP tests or `500` for header-only metadata fuzz). `AP_CORPUS_N` still caps or overrides
/// when explicitly set.
pub fn corpus_with_limit(
    test: &'static str,
    exts: &[&str],
    default_n_override: Option<usize>,
) -> Source {
    let seed = env_nonempty("AP_CORPUS_SEED", "AP_NULL_SEED")
        .and_then(|s| parse_u64(&s))
        .unwrap_or_else(fresh_seed);
    let n = env_nonempty("AP_CORPUS_N", "")
        .and_then(|s| s.parse::<usize>().ok())
        .or(default_n_override)
        .unwrap_or(DEFAULT_CORPUS_N)
        .max(1);
    let budget = Duration::from_secs(
        env_nonempty("AP_CORPUS_BUDGET_S", "")
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(DEFAULT_CORPUS_BUDGET_SECS),
    );
    let max_bytes = env_nonempty("AP_CORPUS_MAX_BYTES", "")
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(DEFAULT_CORPUS_MAX_BYTES);
    let format_filter = FormatFilter::from_env();

    let allowed_exts: Vec<String> = match env_nonempty("AP_CORPUS_EXT", "") {
        Some(raw) => raw
            .split(',')
            .map(|s| s.trim().trim_start_matches('.').to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect(),
        None => exts
            .iter()
            .map(|s| s.trim_start_matches('.').to_ascii_lowercase())
            .collect(),
    };

    if let Some(list) = env_nonempty("AP_CORPUS_FILE", "AP_NULL_FILE") {
        let files: Vec<PathBuf> = std::env::split_paths(&list)
            .map(resolve_corpus_path)
            .filter(|p| {
                std::fs::symlink_metadata(p)
                    .map(|m| !m.file_type().is_symlink() && m.is_file() && m.len() <= max_bytes)
                    .unwrap_or(false)
            })
            .collect();
        if files.is_empty() {
            return Source::None {
                reason: "AP_CORPUS_FILE had no readable regular files within size limit".into(),
            };
        }
        return Source::Corpus(Corpus {
            seed,
            files,
            roots: Vec::new(),
            budget,
            started: Instant::now(),
            test,
            format_filter,
        });
    }

    let Some(raw_roots) = env_nonempty("AP_CORPUS_DIR", "AP_NULL_LIBRARY") else {
        return Source::None {
            reason: "AP_CORPUS_DIR not set".into(),
        };
    };

    let allow_remote = env_nonempty("AP_CORPUS_ALLOW_REMOTE", "").as_deref() == Some("1");
    let mut roots = Vec::new();
    let mut candidates = Vec::new();
    for root in std::env::split_paths(&raw_roots).map(resolve_corpus_path) {
        if !root.is_dir() {
            continue;
        }
        if is_remote_root(&root) && !allow_remote {
            continue;
        }
        walk_sorted(
            &root,
            &allowed_exts,
            max_bytes,
            &mut candidates,
            MAX_WALK_CANDIDATES,
        );
        roots.push(root);
    }

    if candidates.is_empty() {
        return Source::None {
            reason: format!("no {allowed_exts:?} files found under AP_CORPUS_DIR"),
        };
    }

    candidates.sort();
    candidates.dedup();

    // Deterministic seeded partial Fisher-Yates shuffle.
    let mut st = seed;
    let pick = n.min(candidates.len());
    for i in 0..pick {
        let j = i + (splitmix64(&mut st) as usize) % (candidates.len() - i);
        candidates.swap(i, j);
    }
    candidates.truncate(pick);

    Source::Corpus(Corpus {
        seed,
        files: candidates,
        roots,
        budget,
        started: Instant::now(),
        test,
        format_filter,
    })
}

impl Corpus {
    /// Optional format filter configured via `AP_CORPUS_MIN_RATE`/`MAX_RATE`/`BITS`.
    pub fn format_filter(&self) -> FormatFilter {
        self.format_filter
    }

    /// Format a corpus path relative to its root (or filename-only if from `AP_CORPUS_FILE`),
    /// avoiding leaking absolute home directory paths in logs or failure messages.
    pub fn display_rel(&self, path: &Path) -> String {
        for root in &self.roots {
            if let Ok(rel) = path.strip_prefix(root) {
                return rel.to_string_lossy().replace('\\', "/");
            }
        }
        path.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "<file>".to_string())
    }

    /// Iterate sampled files until all files are visited or the wall-clock budget expires,
    /// printing seed + root-relative path provenance for every file.
    pub fn for_each(&self, mut f: impl FnMut(&Path, u64, &str)) {
        for (i, path) in self.files.iter().enumerate() {
            if i > 0 && self.started.elapsed() > self.budget {
                println!(
                    "corpus[{}]: budget {:?} reached after {i}/{} file(s) (seed={:#x})",
                    self.test,
                    self.budget,
                    self.files.len(),
                    self.seed
                );
                break;
            }
            let fseed = self.seed ^ (i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
            let rel = self.display_rel(path);
            println!("corpus[{}]: seed={:#x} file={rel}", self.test, self.seed);
            f(path, fseed, &rel);
        }
    }
}

/// Path to the bundled CC0 24-bit / 96 kHz Nocturne FLAC fixture in the repository.
pub fn bundled_fixture_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("audiophile-player-verify")
        .join("fixtures")
        .join("original_nocturne_24_96.flac")
}

/// For tests with no meaningful non-corpus fallback: print a `skipped:` line and return early.
#[macro_export]
macro_rules! corpus_or_skip {
    ($test:expr, $exts:expr) => {
        match $crate::corpus($test, $exts) {
            $crate::Source::Corpus(c) => c,
            $crate::Source::None { reason } => {
                eprintln!(
                    "skipped: {} ({reason}); set AP_CORPUS_DIR to run on real files",
                    $test
                );
                return;
            }
        }
    };
}
