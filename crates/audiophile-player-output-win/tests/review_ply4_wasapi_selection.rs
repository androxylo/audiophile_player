// SPDX-License-Identifier: GPL-3.0-or-later
// Stage-3 review fix checks: DUAL_REPO_REVIEW_2 PLY-4 (exclude own virtual endpoint via the
// immutable adapter name even when the endpoint is renamed and endpoint_id is a GUID).

use audiophile_player_output_win::wasapi_exclusive::{WasapiRenderDevice, select_wasapi_device};

fn dev(friendly: &str, id: &str, adapter: Option<&str>) -> WasapiRenderDevice {
    WasapiRenderDevice {
        friendly_name: friendly.to_string(),
        endpoint_id: id.to_string(),
        adapter_name: adapter.map(str::to_string),
    }
}

#[test]
fn review_fix_ply4_renamed_virtual_render_endpoint_is_excluded_by_adapter_name() {
    let virt = dev(
        "Speakers (renamed by user)",
        "{0.0.0.00000000}.{11111111-2222-3333-4444-555555555555}",
        Some("Audiophile Player"),
    );
    let dac = dev(
        "Speakers (Gungnir 2 Unison)",
        "{0.0.0.00000000}.{66666666-7777-8888-9999-000000000000}",
        Some("Schiit Unison USB"),
    );
    assert!(select_wasapi_device(std::slice::from_ref(&virt), None).is_err());
    assert_eq!(
        select_wasapi_device(&[virt.clone(), dac.clone()], None).unwrap(),
        dac
    );
    // A filter that matches only the renamed virtual endpoint must not select it.
    assert!(select_wasapi_device(&[virt.clone(), dac.clone()], Some("renamed")).is_err());
    // Adapter-name match is case-insensitive.
    let virt_lc = dev(
        "Speakers",
        "{0.0.0.00000000}.{x}",
        Some("AUDIOPHILE PLAYER"),
    );
    assert_eq!(
        select_wasapi_device(&[virt_lc, dac.clone()], Some("speakers")).unwrap(),
        dac
    );
}

#[test]
fn review_fix_ply4_unknown_adapter_name_still_falls_back_to_friendly_name() {
    let virt = dev("Line (Audiophile Player)", "{0.0.0.00000000}.{a}", None);
    let dac = dev("Speakers (RME ADI-2)", "{0.0.0.00000000}.{b}", None);
    assert_eq!(
        select_wasapi_device(&[virt, dac.clone()], None).unwrap(),
        dac
    );
}
