// SPDX-License-Identifier: GPL-3.0-or-later
// Stage-3 review tests: Web UI path-token and URL/form codecs.

use std::path::PathBuf;

use audiophile_player_control::browser::{
    RAW_OS_PATH_PREFIX_BYTES, RAW_OS_PATH_PREFIX_UTF16, decode_path_token, encode_path_token,
    parse_form_param, url_decode, url_encode,
};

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
}

const PALETTE: &[char] = &[
    'a', 'Z', '0', ' ', '+', '%', '&', '=', '?', '#', '/', '\\', ':', '"', '\'', '<', '>', '~',
    '.', '-', '_', '\n', '\t', '\u{1}', '\u{7f}', 'é', '日', '🎵', '\u{feff}', '\u{2028}',
];

fn gen_str(rng: &mut XorShift, max_len: u64) -> String {
    let n = rng.below(max_len + 1);
    (0..n)
        .map(|_| PALETTE[rng.below(PALETTE.len() as u64) as usize])
        .collect()
}

#[test]
fn review_roundtrip_url_encode_decode_generated() {
    let mut rng = XorShift(0xabcdef);
    for _ in 0..5000 {
        let s = gen_str(&mut rng, 40);
        let enc = url_encode(&s);
        assert!(
            enc.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.~%".contains(&b))
        );
        assert_eq!(url_decode(&enc), s, "{s:?}");
    }
    // Trailing partial escapes and literal '%' at the end.
    for s in ["%", "%%", "100%", "a%2", "%zz", "%2", "%41"] {
        assert_eq!(url_decode(&url_encode(s)), s);
    }
}

#[test]
fn review_roundtrip_form_params_generated() {
    let mut rng = XorShift(77);
    for _ in 0..2000 {
        let k1 = format!("k{}", gen_str(&mut rng, 8));
        let v1 = gen_str(&mut rng, 30);
        let v2 = gen_str(&mut rng, 30);
        let body = format!(
            "{}={}&other={}",
            url_encode(&k1),
            url_encode(&v1),
            url_encode(&v2)
        );
        assert_eq!(parse_form_param(&body, &k1).as_deref(), Some(v1.as_str()));
        if k1 != "other" {
            assert_eq!(
                parse_form_param(&body, "other").as_deref(),
                Some(v2.as_str())
            );
        }
    }
}

#[test]
fn review_roundtrip_path_token_utf8_and_prefix_collisions() {
    let mut rng = XorShift(9);
    let mut cases: Vec<PathBuf> = vec![
        PathBuf::from(""),
        PathBuf::from("/"),
        PathBuf::from(RAW_OS_PATH_PREFIX_BYTES),
        PathBuf::from(format!("{RAW_OS_PATH_PREFIX_UTF16}0041")),
        PathBuf::from(format!("{RAW_OS_PATH_PREFIX_BYTES}zz")),
        PathBuf::from("/Music/ap-os-hex:not-a-prefix"),
        PathBuf::from("x".repeat(40_000)),
    ];
    for _ in 0..2000 {
        cases.push(PathBuf::from(format!("/{}", gen_str(&mut rng, 40))));
    }
    for p in cases {
        let tok = encode_path_token(&p);
        let back = decode_path_token(&tok).unwrap_or_else(|e| panic!("{p:?} -> {tok:?}: {e}"));
        assert_eq!(back, p, "token {tok:?}");
        // And through the URL layer used by the HTML page.
        let via_url = decode_path_token(&url_decode(&url_encode(&tok))).unwrap();
        assert_eq!(via_url, p);
    }
}

#[cfg(unix)]
#[test]
fn review_roundtrip_path_token_non_utf8_unix_bytes() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    let mut rng = XorShift(1);
    for _ in 0..2000 {
        let n = 1 + rng.below(64) as usize;
        let mut bytes: Vec<u8> = (0..n).map(|_| rng.next() as u8).collect();
        bytes.retain(|&b| b != 0);
        if bytes.is_empty() {
            continue;
        }
        bytes.push(0xff); // guarantee invalid UTF-8
        let p = PathBuf::from(OsString::from_vec(bytes));
        let tok = encode_path_token(&p);
        assert!(tok.starts_with(RAW_OS_PATH_PREFIX_BYTES));
        assert_eq!(decode_path_token(&tok).unwrap(), p);
    }
    // 32 KiB of raw bytes is the documented decoder cap (65 536 hex chars).
    let big = PathBuf::from(OsString::from_vec(vec![0xffu8; 32_768]));
    assert_eq!(decode_path_token(&encode_path_token(&big)).unwrap(), big);
}
