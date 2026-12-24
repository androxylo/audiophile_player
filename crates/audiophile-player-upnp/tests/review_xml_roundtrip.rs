// SPDX-License-Identifier: GPL-3.0-or-later
// Stage-3 review tests: UPnP XML escape/unescape, element/attribute extraction, DIDL-Lite and
// duration roundtrips with generated edge-case inputs.

use audiophile_player_upnp::xml::{
    extract_xml_element_text, extract_xml_tag_attribute, format_upnp_duration, parse_didl_lite,
    parse_upnp_duration, render_device_description_xml, xml_escape, xml_unescape,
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
    'a', 'Z', '0', ' ', '&', '<', '>', '"', '\'', ';', '#', 'x', '/', '=', ':', '?', '!', '-', '[',
    ']', '\n', '\t', 'é', '日', '🎵', '\u{200B}', '\u{FEFF}', '\u{2028}',
];

fn gen_text(rng: &mut XorShift, max_len: u64) -> String {
    let n = rng.below(max_len + 1);
    (0..n)
        .map(|_| PALETTE[rng.below(PALETTE.len() as u64) as usize])
        .collect()
}

#[test]
fn review_roundtrip_xml_escape_unescape_identity_generated() {
    let mut rng = XorShift(0x1234_5678_9abc_def1);
    for _ in 0..5000 {
        let s = gen_text(&mut rng, 40);
        let esc = xml_escape(&s);
        assert!(!esc.contains('<') && !esc.contains('>') && !esc.contains('"'));
        assert_eq!(xml_unescape(&esc), s, "escape->unescape for {s:?}");
    }
    // Entity-looking literals must survive too.
    for s in [
        "&amp;",
        "&lt;&gt;",
        "&#65;",
        "&#x1F3B5;",
        "&",
        "&&;;",
        "&#xZZ;",
        "&#1114112;",
    ] {
        assert_eq!(xml_unescape(&xml_escape(s)), s);
    }
    // Very long string.
    let long: String = "&<>\"'é".repeat(20_000);
    assert_eq!(xml_unescape(&xml_escape(&long)), long);
}

#[test]
fn review_roundtrip_element_and_attribute_extraction_generated() {
    let mut rng = XorShift(0xdead_beef_cafe_f00d);
    for _ in 0..3000 {
        let text = gen_text(&mut rng, 30);
        let attr = gen_text(&mut rng, 30);
        let doc = format!(
            "<?xml version=\"1.0\"?><!-- <dc:title>decoy</dc:title> --><root>\
             <dc:title>{}</dc:title><res protocolInfo=\"{}\">u</res></root>",
            xml_escape(&text),
            xml_escape(&attr)
        );
        assert_eq!(
            extract_xml_element_text(&doc, "title").as_deref(),
            Some(text.as_str())
        );
        assert_eq!(
            extract_xml_tag_attribute(&doc, "res", "protocolInfo").as_deref(),
            Some(attr.as_str()),
            "attr {attr:?}"
        );
    }
}

#[test]
fn review_roundtrip_didl_lite_fields() {
    let mut rng = XorShift(42);
    for _ in 0..1000 {
        let title = format!("t{}", gen_text(&mut rng, 20));
        let artist = format!("a{}", gen_text(&mut rng, 20));
        let album = format!("b{}", gen_text(&mut rng, 20));
        let rate = 1 + rng.below(768_000) as u32;
        let ch = 1 + rng.below(8) as u16;
        let bits = [16u16, 24, 32][rng.below(3) as usize];
        let secs = rng.below(99 * 3600);
        let dur = format!(
            "{}:{:02}:{:02}.250",
            secs / 3600,
            (secs % 3600) / 60,
            secs % 60
        );
        let xml = format!(
            "<DIDL-Lite xmlns:dc=\"d\" xmlns:upnp=\"u\"><item>\
             <dc:title>{}</dc:title><upnp:artist>{}</upnp:artist><upnp:album>{}</upnp:album>\
             <res protocolInfo=\"http-get:*:audio/flac:*\" duration=\"{dur}\" sampleFrequency=\"{rate}\" \
             nrAudioChannels=\"{ch}\" bitsPerSample=\"{bits}\">http://x/y?a=1&amp;b=2</res></item></DIDL-Lite>",
            xml_escape(&title),
            xml_escape(&artist),
            xml_escape(&album)
        );
        let d = parse_didl_lite(&xml);
        assert_eq!(d.title.as_deref(), Some(title.trim()));
        assert_eq!(d.artist.as_deref(), Some(artist.trim()));
        assert_eq!(d.album.as_deref(), Some(album.trim()));
        assert_eq!(d.sample_rate_hz, Some(rate));
        assert_eq!(d.channels, Some(ch));
        assert_eq!(d.bits_per_sample, Some(bits));
        assert_eq!(d.duration_s, Some(secs as f64 + 0.25));
        assert_eq!(d.protocol_info.as_deref(), Some("http-get:*:audio/flac:*"));
    }
}

#[test]
fn review_roundtrip_upnp_duration_format_parse() {
    for secs in [
        0u64,
        1,
        59,
        60,
        61,
        3599,
        3600,
        3661,
        86_399,
        99 * 3600 + 59 * 60 + 59,
    ] {
        let s = format_upnp_duration(secs as f64);
        assert_eq!(parse_upnp_duration(&s), Some(secs as f64), "{secs} -> {s}");
        // Fractional seconds are floored by format.
        assert_eq!(
            parse_upnp_duration(&format_upnp_duration(secs as f64 + 0.999)),
            Some(secs as f64)
        );
    }
    // Non-finite / negative / -0.0 / subnormal format to zero.
    for v in [
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
        -0.0,
        -1.0,
        f64::MIN_POSITIVE / 4.0,
    ] {
        assert_eq!(format_upnp_duration(v), "00:00:00", "{v}");
    }
}

/// Edge cases the parser should reject: non-finite components must never become a duration or a
/// seek target (Seek clamps with `min(dur)`, so `inf` would seek to the end of the track).
#[test]
fn review_parse_upnp_duration_rejects_non_finite_components() {
    for raw in [
        "inf:00:00",
        "0:0:inf",
        "NaN:00:00",
        "0:00:infinity",
        "1e400:00:00",
    ] {
        assert_eq!(parse_upnp_duration(raw), None, "{raw} parsed as a duration");
    }
}

/// Durations above 99 h cap monotonically at 99:59:59 (T3-AP-3).
#[test]
fn review_format_upnp_duration_above_99h_is_monotonic_cap() {
    let s = format_upnp_duration(100.0 * 3600.0 + 5.0 * 60.0);
    assert_eq!(s, "99:59:59", "100h05m formats as {s}");
}

/// XML 1.0 forbids C0 control characters (other than TAB/LF/CR) even when escaped as entities;
/// xml_escape replaces them with U+FFFD (T3-AP-1).
#[test]
fn review_xml_escape_output_is_well_formed_for_control_chars() {
    for c in [
        '\u{0}', '\u{1}', '\u{8}', '\u{b}', '\u{c}', '\u{1f}', '\u{fffe}',
    ] {
        let s = format!("x{c}y");
        let esc = xml_escape(&s);
        let illegal = esc.chars().any(|ch| {
            let u = ch as u32;
            (u < 0x20 && !matches!(ch, '\t' | '\n' | '\r')) || u == 0xFFFE || u == 0xFFFF
        });
        assert!(
            !illegal,
            "xml_escape emitted XML-illegal char U+{:04X}",
            c as u32
        );
    }
}

#[test]
fn review_roundtrip_device_description_escapes_friendly_name() {
    for name in ["Living Room", "A&B <DAC> \"q\" 'x'", "日本語 🎵", "&amp;"] {
        let xml = render_device_description_xml("uuid:1234", name, "DAC & Co <x>");
        assert_eq!(
            extract_xml_element_text(&xml, "friendlyName").as_deref(),
            Some(name)
        );
        assert_eq!(
            extract_xml_element_text(&xml, "UDN").as_deref(),
            Some("uuid:1234")
        );
    }
}
