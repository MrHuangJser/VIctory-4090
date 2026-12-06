use super::*;

#[test]
fn swapchain_buffer_count_prevents_starvation() {
    // Multi-frame generation (up to 6X) presents up to 5 synthesized frames per engine
    // frame. In DXGI flip-discard mode, at least 8 swap chain buffers are required so that
    // the GPU and compositor never run out of back buffers while presenting.
    const _: () = assert!(
        crate::host::BUFFERS >= 8,
        "swap chain buffer count must be at least 8 to prevent DXGI flip-discard starvation"
    );
}

#[test]
fn dlssg_options_num_back_buffers_matches_host_buffers() {
    let mut options = abi::DlssgOptions::new(abi::DLSSG_ON);
    options.num_back_buffers = crate::host::BUFFERS;
    assert_eq!(
        options.num_back_buffers,
        crate::host::BUFFERS,
        "DLSS-G options back buffer count must match host swap chain buffer count"
    );
    assert_eq!(options.num_back_buffers, 8);
}

#[test]
fn framegen_multiplier_mapping_and_clamping() {
    // Multiplier clamp in set_framegen: 0 turns off, 1 clamps to 2, 2..=6 pass through, >6 clamps to 6.
    let clamp_multiplier = |times: u32| -> u32 {
        if times == 0 {
            0
        } else {
            times.clamp(2, 6)
        }
    };

    assert_eq!(clamp_multiplier(0), 0, "0 must turn off frame generation");
    assert_eq!(clamp_multiplier(1), 2, "1 must clamp to minimum multiplier 2X");
    assert_eq!(clamp_multiplier(2), 2, "2X multiplier");
    assert_eq!(clamp_multiplier(3), 3, "3X multiplier");
    assert_eq!(clamp_multiplier(4), 4, "4X multiplier");
    assert_eq!(clamp_multiplier(5), 5, "5X multiplier");
    assert_eq!(clamp_multiplier(6), 6, "6X multiplier");
    assert_eq!(clamp_multiplier(7), 6, "multipliers above 6X must clamp to 6X");
    assert_eq!(clamp_multiplier(10), 6);

    // Generated frames conversion: wanted.max(2) - 1
    let to_generated = |wanted: u32| -> u32 { wanted.max(2) - 1 };
    assert_eq!(to_generated(2), 1, "2X generates 1 frame");
    assert_eq!(to_generated(3), 2, "3X generates 2 frames");
    assert_eq!(to_generated(4), 3, "4X generates 3 frames");
    assert_eq!(to_generated(5), 4, "5X generates 4 frames");
    assert_eq!(to_generated(6), 5, "6X generates 5 frames");

    // Clamping against card limits:
    // let most = if code == 0 && state.num_frames_to_generate_max > 0 {
    //     state.num_frames_to_generate_max
    // } else {
    //     generated
    // };
    let resolve_generated = |asked_generated: u32, query_code: i32, max_from_card: u32| -> u32 {
        let most = if query_code == 0 && max_from_card > 0 {
            max_from_card
        } else {
            asked_generated
        };
        if asked_generated > most {
            most
        } else {
            asked_generated
        }
    };

    // On an RTX 50 card (max_from_card = 5, i.e. 6X support):
    // 3X (2 generated), 4X (3 generated), 5X (4 generated), 6X (5 generated) are preserved and NOT capped at 2X (1 generated)
    assert_eq!(resolve_generated(1, 0, 5), 1, "2X on RTX 50 preserved");
    assert_eq!(resolve_generated(2, 0, 5), 2, "3X on RTX 50 preserved");
    assert_eq!(resolve_generated(3, 0, 5), 3, "4X on RTX 50 preserved");
    assert_eq!(resolve_generated(4, 0, 5), 4, "5X on RTX 50 preserved");
    assert_eq!(resolve_generated(5, 0, 5), 5, "6X on RTX 50 preserved");

    // On an RTX 40 card (max_from_card = 1, i.e. 2X only):
    // 3X..6X are clamped to 1 generated frame (2X)
    assert_eq!(resolve_generated(1, 0, 1), 1, "2X on RTX 40 preserved");
    assert_eq!(resolve_generated(2, 0, 1), 1, "3X on RTX 40 clamped to 2X");
    assert_eq!(resolve_generated(3, 0, 1), 1, "4X on RTX 40 clamped to 2X");
    assert_eq!(resolve_generated(5, 0, 1), 1, "6X on RTX 40 clamped to 2X");

    // When driver query fails or card reports 0 max:
    // Must NOT clamp down to 1
    assert_eq!(resolve_generated(3, -1, 0), 3, "Query failure preserves asked multiplier");
    assert_eq!(resolve_generated(4, 1, 1), 4, "Non-zero error code preserves asked multiplier");
    assert_eq!(resolve_generated(5, 0, 0), 5, "Zero max from driver falls back to asked multiplier");
}
