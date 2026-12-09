use super::staging_budget_per_frame;

#[test]
fn direct_mesh_grid_limits() {
    use super::direct_mesh_grid;
    assert_eq!(direct_mesh_grid([2047, 2049, 1]), Some(([2047, 2049, 1], 4_194_303)));
    assert_eq!(direct_mesh_grid([2048, 2048, 1]), None);
    assert_eq!(direct_mesh_grid([u32::MAX; 3]), None);
    assert_eq!(direct_mesh_grid([65_536, 1, 1]), Some(([65_535, 1, 1], 65_535)));
    assert_eq!(direct_mesh_grid([4, 0, 2]), Some(([4, 0, 2], 0)));
    assert_eq!(direct_mesh_grid([4, 3, 0]), Some(([4, 3, 0], 0)));
}

#[test]
fn a_frames_pass_runs_share_the_texspk_cap() {
    use super::pass_span_left;
    use std::time::Duration;
    let ms = Duration::from_millis;
    // The first run of a frame: the run's own time, or the cap if less.
    assert_eq!(pass_span_left(ms(16), 8, 0), ms(8));
    assert_eq!(pass_span_left(ms(4), 8, 0), ms(4));
    // Later runs: what the frame has left.
    assert_eq!(pass_span_left(ms(16), 8, 5_000_000), ms(3));
    // Spent: nothing (the run stops at its first slot).
    assert_eq!(pass_span_left(ms(16), 8, 9_000_000), Duration::ZERO);
}

#[test]
fn texspk_cap_scales_with_vram_and_catchup() {
    use super::texspk_cap_ms;
    const GIB: u64 = 1 << 30;
    // 12 GiB baseline keeps 8 ms when calm and scales to 16 ms on foreground catchup.
    assert_eq!(texspk_cap_ms(8, Some(12 * GIB), true, false, false), 8);
    assert_eq!(texspk_cap_ms(8, Some(12 * GIB), true, false, true), 16);
    // >12 GiB (e.g. 16 GiB RTX 5080 / 24 GiB RTX 4090) with room doubles calm cap to 16 ms,
    // and caps foreground catchup at 24 ms (down from 96 ms) so driving stays smooth.
    assert_eq!(texspk_cap_ms(8, Some(16 * GIB), true, false, false), 16);
    assert_eq!(texspk_cap_ms(8, Some(16 * GIB), true, false, true), 24);
    // Full card or host-RAM pressure never expands the cap.
    assert_eq!(texspk_cap_ms(8, Some(16 * GIB), false, false, true), 8);
    assert_eq!(texspk_cap_ms(8, Some(16 * GIB), true, true, true), 8);
    // Clamped at 1000 ms.
    assert_eq!(texspk_cap_ms(600, Some(16 * GIB), true, false, true), 1000);
}

#[test]
fn staging_budget_scales_with_vram_budget() {
    const GIB: u64 = 1 << 30;
    const MIB: u64 = 1 << 20;
    assert_eq!(staging_budget_per_frame(None), 192 * MIB);
    assert_eq!(staging_budget_per_frame(Some(4 * GIB)), 96 * MIB);
    assert_eq!(staging_budget_per_frame(Some(6 * GIB)), 96 * MIB);
    assert_eq!(staging_budget_per_frame(Some(8 * GIB)), 192 * MIB);
    assert_eq!(staging_budget_per_frame(Some(12 * GIB)), 192 * MIB);
    assert_eq!(staging_budget_per_frame(Some(13 * GIB)), 256 * MIB);
    assert_eq!(staging_budget_per_frame(Some(14 * GIB)), 256 * MIB);
    assert_eq!(staging_budget_per_frame(Some(16 * GIB)), 256 * MIB);
    assert_eq!(staging_budget_per_frame(Some(20 * GIB)), 384 * MIB);
    assert_eq!(staging_budget_per_frame(Some(24 * GIB)), 384 * MIB);
    assert_eq!(staging_budget_per_frame(Some(32 * GIB)), 384 * MIB);
}

/// The bake's decoration records: the range at byte 0x78 of its
/// constants, only a plausible one.
#[test]
fn a_bakes_record_range_is_read_at_0x78() {
    use super::bake_record_range;
    let mut constants = vec![0u32; 0x80 / 4];
    assert_eq!(bake_record_range(&constants), None);
    constants[0x78 / 4] = 3;
    constants[0x7c / 4] = 7;
    assert_eq!(bake_record_range(&constants), Some((3, 7)));
    // Empty, reversed, implausibly long, or not there.
    constants[0x7c / 4] = 3;
    assert_eq!(bake_record_range(&constants), None);
    constants[0x7c / 4] = 2;
    assert_eq!(bake_record_range(&constants), None);
    constants[0x7c / 4] = 3 + 257;
    assert_eq!(bake_record_range(&constants), None);
    constants[0x7c / 4] = 3 + 256;
    assert_eq!(bake_record_range(&constants), Some((3, 259)));
    assert_eq!(bake_record_range(&constants[..0x78 / 4 + 1]), None);
}

/// Slot numbers among a bake's words: each once in the order they come,
/// not 0, only those that hold a texture view, at most 1,024.
#[test]
fn bake_candidates_are_texture_slots_once() {
    use super::bake_candidates;
    let words = vec![12, 0, 9, 12, 0x3f80_0000, 5, 9, 7];
    assert_eq!(bake_candidates(words, |w| w < 1000 && w != 7), vec![12, 9, 5]);
    let many: Vec<u32> = (1..3000).rev().collect();
    let got = bake_candidates(many, |_| true);
    assert_eq!(got.len(), 1024);
    assert_eq!(got.first(), Some(&2999));
    assert!(bake_candidates(vec![0, 0], |_| true).is_empty());
}
