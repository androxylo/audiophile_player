// SPDX-License-Identifier: GPL-3.0-or-later
// Stage-3 review fix checks: DUAL_REPO_REVIEW_2 PLY-4 on the capture side.

use audiophile_player_capture::{
    WasapiCaptureDevice, is_own_virtual_capture_endpoint, select_capture_device,
};

fn dev(friendly: &str, id: &str, adapter: Option<&str>) -> WasapiCaptureDevice {
    WasapiCaptureDevice {
        friendly_name: friendly.to_string(),
        endpoint_id: id.to_string(),
        adapter_name: adapter.map(str::to_string),
    }
}

#[test]
fn review_fix_ply4_renamed_virtual_capture_endpoint_excluded() {
    let virt = dev(
        "Microphone (renamed)",
        "{0.0.1.00000000}.{deadbeef}",
        Some("Audiophile Player"),
    );
    assert!(is_own_virtual_capture_endpoint(&virt));
    let mic = dev(
        "Microphone (Realtek)",
        "{0.0.1.00000000}.{cafef00d}",
        Some("Realtek High Definition Audio"),
    );
    assert!(!is_own_virtual_capture_endpoint(&mic));
    assert!(select_capture_device(std::slice::from_ref(&virt), None).is_err());
    assert_eq!(
        select_capture_device(&[virt.clone(), mic.clone()], None).unwrap(),
        mic
    );
    assert!(select_capture_device(&[virt, mic], Some("renamed")).is_err());
}

#[test]
fn review_fix_ply4_umik_preferred_over_virtual_named_umik() {
    let fake = dev(
        "UMIK-1 (renamed loopback)",
        "{0.0.1.00000000}.{1}",
        Some("Audiophile Player"),
    );
    let umik = dev(
        "Microphone (UMIK-1)",
        "{0.0.1.00000000}.{2}",
        Some("miniDSP UMIK-1"),
    );
    let other = dev("Microphone (Realtek)", "{0.0.1.00000000}.{3}", None);
    assert_eq!(
        select_capture_device(&[fake, other, umik.clone()], None).unwrap(),
        umik
    );
}
