// SPDX-License-Identifier: GPL-3.0-or-later
// Stage-3 review tests: UPnP AVTransport state machine (AP-R3-1/2/3, PLY-2 fix checks)
// and the LastChange render -> parse roundtrip.

use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use audiophile_player_control::state::{ControlCommand, SharedControl, UpnpPlayRequest};
use audiophile_player_upnp::gena::GenaEventHub;
use audiophile_player_upnp::xml::{
    extract_xml_element_text, extract_xml_tag_attribute, xml_escape,
};
use audiophile_player_upnp::{TransportState, UpnpRendererState};

const URI_A: &str = "http://192.168.1.10:9790/minimserver/A.flac";
const URI_B: &str = "http://192.168.1.10:9790/minimserver/B.flac";

fn didl(title: &str, dur: &str) -> String {
    format!(
        "<DIDL-Lite xmlns=\"urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/\" \
         xmlns:dc=\"http://purl.org/dc/elements/1.1/\"><item id=\"1\" parentID=\"0\" restricted=\"1\">\
         <dc:title>{}</dc:title><res protocolInfo=\"http-get:*:audio/flac:*\" duration=\"{dur}\">x</res>\
         </item></DIDL-Lite>",
        xml_escape(title)
    )
}

fn new_state() -> (Arc<SharedControl>, Arc<UpnpRendererState>) {
    let control = SharedControl::new(PathBuf::from("/tmp"), "Test DAC");
    let state = UpnpRendererState::new(
        Arc::clone(&control),
        GenaEventHub::new_for_test(),
        "uuid:review".to_string(),
        "Review Renderer".to_string(),
    );
    (control, state)
}

/// Drain the control queue and return the last `PlayUpnp` request (what the engine would start).
fn drain_play(control: &SharedControl) -> Option<UpnpPlayRequest> {
    let mut last = None;
    while let Some(cmd) = control.take_pending_command() {
        if let ControlCommand::PlayUpnp(req) = cmd {
            last = Some(req);
        }
    }
    last
}

/// CP: SetAVTransportURI(A) + Play; engine starts A and reports TrackStart for that generation.
fn start_a_playing(control: &SharedControl, state: &UpnpRendererState) -> UpnpPlayRequest {
    state.set_av_transport_uri(URI_A.to_string(), didl("A", "0:05:00"));
    state.play().unwrap();
    let req = drain_play(control).expect("Play must queue PlayUpnp");
    state.engine_mark_playing_with_session(&req.uri, Some(300.0), None, req.transport_gen);
    assert_eq!(state.snapshot().transport_state, TransportState::Playing);
    req
}

// ---------------------------------------------------------------------------------------------
// AP-R3-1: after a gapless NextURI hand-off, local Pause -> Resume rebuilds the request from
// CurrentURI (B) via engine_begin_local_resume_current so UPnP reports PLAYING on CurrentURI=B.
// ---------------------------------------------------------------------------------------------
#[test]
fn review_r3_1_local_resume_after_gapless_handoff_leaves_transport_playing() {
    let (control, state) = new_state();
    let _req_a = start_a_playing(&control, &state);

    // CP queues B gaplessly; producer prefetches it and consumer reports B audible.
    state.set_next_av_transport_uri(URI_B.to_string(), didl("B", "0:04:00"));
    let pre_b = state
        .engine_peek_next_for_prefetch(None)
        .expect("prefetch of B");
    state.engine_mark_playing_with_session(
        &pre_b.uri,
        Some(240.0),
        pre_b.prefetched_next_gen,
        pre_b.transport_gen,
    );
    let snap = state.snapshot();
    assert_eq!(snap.current.as_ref().unwrap().uri, URI_B);
    assert_eq!(snap.transport_state, TransportState::Playing);

    // Local Web UI Pause: engine -> notify_upnp_preempted -> engine_mark_preempted.
    let g_pause = state.engine_mark_preempted();
    // Local Resume rebuilds request from CurrentURI (B) with expected generation.
    let req = state
        .engine_begin_local_resume_current(Some(g_pause))
        .expect("local resume after gapless handoff");
    assert_eq!(req.uri, URI_B);
    assert_eq!(req.seek_offset_s, None);
    state.engine_mark_playing_with_session(&req.uri, Some(240.0), None, req.transport_gen);

    let snap = state.snapshot();
    let cur = snap.current.as_ref().unwrap().uri.clone();
    assert_eq!(
        (snap.transport_state, cur.as_str()),
        (TransportState::Playing, URI_B),
        "after local resume the renderer is {:?} on {cur} while expecting {URI_B}",
        snap.transport_state,
    );
}

// ---------------------------------------------------------------------------------------------
// AP-R3-2 (a): CP Pause accumulates elapsed time; local Resume reconciles seek_offset_s with
// accumulated_elapsed_s so audible position and RelTime agree.
// ---------------------------------------------------------------------------------------------
#[test]
fn review_r3_2a_local_resume_after_upnp_pause_reports_audible_position() {
    let (control, state) = new_state();
    let _req_a = start_a_playing(&control, &state);
    thread::sleep(Duration::from_millis(400));
    state.pause(); // CP Pause: accumulates ~0.4 s, engine gets PauseUpnp (no preempt).
    let _ = drain_play(&control);
    let paused_elapsed = state.snapshot().elapsed_s;
    assert!(
        paused_elapsed >= 0.35,
        "pause must accumulate elapsed, got {paused_elapsed}"
    );

    let req = state
        .engine_begin_local_resume_current(Some(state.current_transport_gen()))
        .expect("local resume from PAUSED_PLAYBACK");
    let audible = req
        .seek_offset_s
        .expect("local resume from PAUSED_PLAYBACK must resume at accumulated_elapsed_s");
    assert!(
        (audible - paused_elapsed).abs() < 0.05,
        "seek_offset_s {audible:.3}s must match paused_elapsed {paused_elapsed:.3}s"
    );
    state.engine_mark_playing_with_session(&req.uri, Some(300.0), None, req.transport_gen);
    let rel = state.snapshot().elapsed_s;
    assert!(
        (rel - audible).abs() < 0.2,
        "RelTime {rel:.3}s but audio restarted at {audible:.3}s"
    );
}

// AP-R3-2 (b): CP seeks to 90 s:
// - If local Pause preempts PLAYING (STOPPED, accumulated=0), local Resume restarts at 0 s.
// - If CP seeks to 90 s while STOPPED (accumulated=90), local Resume starts at 90 s.
#[test]
fn review_r3_2b_local_resume_after_seek_reports_seek_offset() {
    let (control, state) = new_state();
    let _ = start_a_playing(&control, &state);
    state.seek("REL_TIME", "00:01:30").unwrap();
    let seek_req = drain_play(&control).expect("active seek queues PlayUpnp");
    assert_eq!(seek_req.seek_offset_s, Some(90.0));
    state.engine_mark_playing_with_session(
        &seek_req.uri,
        Some(300.0),
        None,
        seek_req.transport_gen,
    );
    assert!(state.snapshot().elapsed_s >= 89.9);

    let g_pause = state.engine_mark_preempted(); // local Pause zeroes accumulated_elapsed_s
    let req = state
        .engine_begin_local_resume_current(Some(g_pause))
        .expect("local resume after preempt");
    assert_eq!(req.seek_offset_s, None);
    state.engine_mark_playing_with_session(&req.uri, Some(300.0), None, req.transport_gen);
    let rel = state.snapshot().elapsed_s;
    assert!(
        (rel - 0.0).abs() < 0.2,
        "audio resumes at 0 s after preempt but RelTime reports {rel:.3}s"
    );

    // Mirror case: seek to 90 s while STOPPED sets accumulated_elapsed_s = 90 s.
    let g_pause2 = state.engine_mark_preempted();
    assert_eq!(state.snapshot().transport_state, TransportState::Stopped);
    state.seek("REL_TIME", "00:01:30").unwrap();
    let req2 = state
        .engine_begin_local_resume_current(Some(g_pause2))
        .expect("local resume after stopped seek");
    assert_eq!(req2.seek_offset_s, Some(90.0));
    state.engine_mark_playing_with_session(&req2.uri, Some(300.0), None, req2.transport_gen);
    let rel2 = state.snapshot().elapsed_s;
    assert!(
        (rel2 - 90.0).abs() < 0.5,
        "audio resumes at 90 s but RelTime reports {rel2:.3}s"
    );
}

// ---------------------------------------------------------------------------------------------
// AP-R3-3 (1): a UPnP Stop lands after the engine dequeued Resume but before it stamps the
// generation; engine_begin_local_resume_current refuses because gen moved / command is pending.
// ---------------------------------------------------------------------------------------------
#[test]
fn review_r3_3a_stop_racing_local_resume_does_not_leave_transitioning() {
    let (control, state) = new_state();
    let _req_a = start_a_playing(&control, &state);
    let g_pause = state.engine_mark_preempted(); // local Pause
    // Engine dequeued local Resume ... CP Stop lands now:
    state.stop();
    assert!(
        state
            .engine_begin_local_resume_current(Some(g_pause))
            .is_none()
    );
    assert!(state.engine_begin_local_resume_current(None).is_none());
    // Engine then dequeues PauseUpnp and pauses; no further UPnP callback arrives.
    let mut saw_pause = false;
    while let Some(cmd) = control.take_pending_command() {
        saw_pause |= matches!(cmd, ControlCommand::PauseUpnp);
    }
    assert!(saw_pause);
    assert_eq!(
        state.snapshot().transport_state,
        TransportState::Stopped,
        "renderer stuck in TRANSITIONING with no audio after Stop raced local Resume"
    );
}

// AP-R3-3 (2): a UPnP Play lands in the same window: Play queues PlayUpnp(G2);
// engine_begin_local_resume_current refuses so PlayUpnp(G2) is never invalidated.
#[test]
fn review_r3_3b_play_racing_local_resume_still_reaches_playing() {
    let (control, state) = new_state();
    let _req_a = start_a_playing(&control, &state);
    let g_pause = state.engine_mark_preempted(); // local Pause -> STOPPED
    state.play().unwrap(); // CP Play lands in the window -> PlayUpnp(G2)
    assert!(
        state
            .engine_begin_local_resume_current(Some(g_pause))
            .is_none()
    );
    assert!(state.engine_begin_local_resume_current(None).is_none());
    let play_g2 = drain_play(&control).expect("CP Play queued PlayUpnp");
    // Engine starts PlayUpnp(G2) and reports TrackStart for it.
    state.engine_mark_playing_with_session(&play_g2.uri, Some(300.0), None, play_g2.transport_gen);
    assert_eq!(
        state.snapshot().transport_state,
        TransportState::Playing,
        "TrackStart for the CP's Play was dropped as stale"
    );
}

// ---------------------------------------------------------------------------------------------
// Fix checks for DUAL_REPO_REVIEW_2 PLY-2 (local resume stamps a fresh generation).
// ---------------------------------------------------------------------------------------------
#[test]
fn review_fix_ply2_stop_after_local_resume_drops_buffered_trackstart() {
    let (control, state) = new_state();
    let _req_a = start_a_playing(&control, &state);
    let g_pause = state.engine_mark_preempted();
    let req = state
        .engine_begin_local_resume_current(Some(g_pause))
        .expect("local resume");
    let g = req.transport_gen.unwrap();
    assert_eq!(
        state.snapshot().transport_state,
        TransportState::Transitioning
    );
    state.stop(); // CP Stop after local resume
    // Buffered TrackStart from the resumed stream arrives late.
    state.engine_mark_playing_current_for_session(Some(300.0), Some(g));
    state.engine_mark_playing_with_session(&req.uri, Some(300.0), None, Some(g));
    assert_eq!(state.snapshot().transport_state, TransportState::Stopped);
}

#[test]
fn review_fix_ply2_resume_generation_accepts_own_callbacks_and_rejects_old() {
    let (control, state) = new_state();
    let req_a = start_a_playing(&control, &state);
    let old_gen = req_a.transport_gen;
    let g_pause = state.engine_mark_preempted();
    let req = state
        .engine_begin_local_resume_current(Some(g_pause))
        .expect("local resume");
    let g = req.transport_gen.unwrap();
    assert_ne!(Some(g), old_gen);
    // Old-generation EndOfQueue / FatalError are ignored.
    state.engine_mark_finished_for_gen(old_gen);
    state.engine_mark_error_for_gen(old_gen, "stale");
    assert_eq!(
        state.snapshot().transport_state,
        TransportState::Transitioning
    );
    assert_eq!(state.snapshot().transport_status, "OK");
    // Resumed stream's TrackStart (via publish_track_start_ui current-path) is accepted.
    state.engine_mark_playing_current_for_session(Some(300.0), Some(g));
    assert_eq!(state.snapshot().transport_state, TransportState::Playing);
    // And its own EndOfQueue finishes the session.
    state.engine_mark_finished_for_gen(Some(g));
    assert_eq!(state.snapshot().transport_state, TransportState::Stopped);
}

// Fix check for 7271084 (Stop -> Play clobber): TrackStart of a stream started before Stop must
// not flip the renderer back to PLAYING.
#[test]
fn review_fix_stale_trackstart_after_stop_is_ignored() {
    let (control, state) = new_state();
    state.set_av_transport_uri(URI_A.to_string(), didl("A", "0:05:00"));
    state.play().unwrap();
    let req = drain_play(&control).unwrap();
    state.stop();
    state.engine_mark_playing_with_session(&req.uri, Some(300.0), None, req.transport_gen);
    assert_eq!(state.snapshot().transport_state, TransportState::Stopped);
    // A fresh Play still works.
    state.play().unwrap();
    let req2 = drain_play(&control).unwrap();
    state.engine_mark_playing_with_session(&req2.uri, Some(300.0), None, req2.transport_gen);
    assert_eq!(state.snapshot().transport_state, TransportState::Playing);
}

// ---------------------------------------------------------------------------------------------
// Roundtrip: render_avt_event_xml (double-escaped LastChange) -> parse back -> URI/metadata equal.
// ---------------------------------------------------------------------------------------------
fn lastchange_val(event_xml: &str, tag: &str) -> Option<String> {
    let inner = extract_xml_element_text(event_xml, "LastChange")?;
    extract_xml_tag_attribute(&inner, tag, "val")
}

#[test]
fn review_roundtrip_lastchange_uri_and_metadata_survive_double_escaping() {
    let (_control, state) = new_state();
    let tricky_titles = [
        "Plain",
        "Tom & Jerry <live> \"quoted\" 'single'",
        "&amp; already-escaped &lt;x&gt; &#x41;",
        "Ünïcødé 日本語 🎵",
        "]]> <!-- not a comment --> <![CDATA[x]]>",
        "a\tb",
    ];
    for (i, title) in tricky_titles.iter().enumerate() {
        let uri = format!("http://h:1/a?x=1&y=2&t={i}&q=\"<>\"");
        let meta = didl(title, "1:02:03.500");
        state.set_av_transport_uri(uri.clone(), meta.clone());
        let next_uri = format!("http://h:1/next{i}?a&b");
        let next_meta = didl(&format!("next {title}"), "0:00:01");
        state.set_next_av_transport_uri(next_uri.clone(), next_meta.clone());
        let ev = state.render_avt_event_xml();
        assert_eq!(
            lastchange_val(&ev, "AVTransportURI").as_deref(),
            Some(uri.as_str()),
            "{title}"
        );
        assert_eq!(
            lastchange_val(&ev, "CurrentTrackURI").as_deref(),
            Some(uri.as_str())
        );
        assert_eq!(
            lastchange_val(&ev, "AVTransportURIMetaData").as_deref(),
            Some(meta.as_str()),
            "metadata roundtrip for {title:?}"
        );
        assert_eq!(
            lastchange_val(&ev, "NextAVTransportURI").as_deref(),
            Some(next_uri.as_str())
        );
        assert_eq!(
            lastchange_val(&ev, "NextAVTransportURIMetaData").as_deref(),
            Some(next_meta.as_str())
        );
        assert_eq!(
            lastchange_val(&ev, "TransportState").as_deref(),
            Some("STOPPED")
        );
        assert_eq!(
            lastchange_val(&ev, "CurrentTrackDuration").as_deref(),
            Some("01:02:03")
        );
        // And the parsed title survives the metadata roundtrip too.
        let parsed = audiophile_player_upnp::xml::parse_didl_lite(
            &lastchange_val(&ev, "CurrentTrackMetaData").unwrap(),
        );
        assert_eq!(parsed.title.as_deref(), Some(title.trim()));
    }
}
