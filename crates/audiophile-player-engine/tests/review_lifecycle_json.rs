// SPDX-License-Identifier: GPL-3.0-or-later
// Stage-3 review tests: run.json RunStateFile to_json -> text -> parse -> from_json roundtrip.
// Note: T3-AP-7 (u64::MAX saturating to i64::MAX) was judged TEST_BUG and omitted.

use audiophile_player_core::json::JsonValue;
use audiophile_player_engine::lifecycle::RunStateFile;

#[test]
fn review_roundtrip_run_state_file_edge_values() {
    let weird = "C:\\Program Files\\ap \"x\" \n\t\u{1}🎵\u{2028}";
    let cases = [
        (0u32, 0u64, String::new(), vec![]),
        (
            u32::MAX,
            i64::MAX as u64,
            weird.to_string(),
            vec![String::new(), weird.to_string()],
        ),
        (
            1,
            1_700_000_000,
            "0.4.0".to_string(),
            vec!["--max-rate".into(), "384000".into()],
        ),
    ];
    for (pid, started, version, argv) in cases {
        let rs = RunStateFile {
            pid,
            url: format!("http://127.0.0.1:8085/{version}"),
            ui_url: Some(format!(
                "http://127.0.0.1:8085/login?nonce={}",
                "cd".repeat(32)
            )),
            token: "ab".repeat(32),
            argv: argv.clone(),
            effective_options: JsonValue::obj(vec![
                (
                    "nested",
                    JsonValue::Array(vec![JsonValue::Null, JsonValue::from(-1_i64)]),
                ),
                ("s", JsonValue::from(weird)),
            ]),
            started_unix_s: started,
            version: version.clone(),
        };
        for text in [
            rs.to_json().to_pretty_string(),
            rs.to_json().to_compact_string(),
        ] {
            let back = RunStateFile::from_json(&JsonValue::parse(&text).unwrap()).unwrap();
            assert_eq!(back.pid, pid);
            assert_eq!(back.url, rs.url);
            assert_eq!(back.ui_url, rs.ui_url);
            assert_eq!(back.token, rs.token);
            assert_eq!(back.argv, argv);
            assert_eq!(back.effective_options, rs.effective_options);
            assert_eq!(back.started_unix_s, started);
            assert_eq!(back.version, version);
        }
    }
}
