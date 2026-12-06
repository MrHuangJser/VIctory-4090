use super::*;

#[test]
fn pagefile_entries_say_their_volume_and_largest_size() {
    let f = parse_pagefile(r"?:\pagefile.sys", "C:").unwrap();
    assert_eq!((f.root.as_str(), f.max_mb), (r"C:\", None));
    let f = parse_pagefile(r"d:\pagefile.sys 0 0", "C:").unwrap();
    assert_eq!((f.root.as_str(), f.max_mb), (r"D:\", None));
    let f = parse_pagefile(r"C:\pagefile.sys 16384 49152", "C:").unwrap();
    assert_eq!((f.root.as_str(), f.max_mb), (r"C:\", Some(49152)));
    assert!(parse_pagefile("", "C:").is_none());
}

#[test]
fn bake_and_lookahead_leave_room_for_live_game_allocations() {
    for (commit, bake, lookahead, growth) in [
        (128 * MIB, false, false, false),
        (256 * MIB, true, false, false),
        (512 * MIB, true, true, false),
        (768 * MIB, true, true, false),
        (1024 * MIB, true, true, true),
    ] {
        assert_eq!(has_upload_reserve(commit, true), bake);
        assert_eq!(has_upload_reserve(commit, false), lookahead);
        assert_eq!(has_growth_reserve(commit, false), growth);
    }
}

#[test]
fn a_budget_of_a_16_gb_pc_is_small_and_one_of_32_is_not() {
    assert!(small_budget(7224 * MIB));
    assert!(!small_budget(16 * GIB));
    assert!(!small_budget(0), "no answer is not a small budget");
}

#[test]
fn either_constraint_enters_pressure_and_both_must_recover() {
    assert!(next_pressure(false, 12 * GIB, 4 * GIB));
    assert!(next_pressure(false, 3 * GIB, 16 * GIB));
    assert!(next_pressure(true, 4 * GIB, 7 * GIB));
    assert!(next_pressure(true, 6 * GIB, 5 * GIB));
    assert!(!next_pressure(true, 5 * GIB, 6 * GIB));
    assert!(!next_pressure(false, 4 * GIB, 5 * GIB));
}

#[test]
fn prefetch_respects_existing_budgets_and_resumes_after_recovery() {
    assert_eq!(prefetch_limit(512 << 20, false, false, true, GIB), 64 << 20);
    assert_eq!(prefetch_limit(512 << 20, false, false, true, GIB - 1), 512 << 20);
    assert_eq!(prefetch_limit(512 << 20, false, false, false, 2 * GIB), 512 << 20);
    assert_eq!(prefetch_limit(0, true, true, false, 0), 0);
    assert_eq!(prefetch_limit(8 << 20, true, true, false, 0), 8 << 20);
    assert_eq!(prefetch_limit(512 << 20, true, false, false, 0), 64 << 20);
    assert_eq!(prefetch_limit(512 << 20, true, true, false, 0), 16 << 20);
    assert_eq!(prefetch_limit(192 << 20, false, false, false, 0), 192 << 20);
}

#[test]
fn host_texture_idle_follows_host_commit_not_only_the_card() {
    assert_eq!(host_texture_idle_for(20 * GIB, 64 * GIB), None);
    assert_eq!(host_texture_idle_for(16 * GIB, 64 * GIB), None);
    assert_eq!(host_texture_idle_for(15 * GIB, 64 * GIB), Some(5_000));
    assert_eq!(host_texture_idle_for(8 * GIB, 64 * GIB), Some(5_000));
    assert_eq!(host_texture_idle_for(7 * GIB, 64 * GIB), Some(1_000));
    assert_eq!(host_texture_idle_for(9 * GIB, 32 * GIB), None);
    assert_eq!(host_texture_idle_for(7 * GIB, 32 * GIB), Some(1_000));
    assert_eq!(host_texture_idle_for(GIB, 0), None);
}

#[test]
fn a_scaled_default_takes_the_switch_and_falls_back_by_host_size() {
    // An explicit value decides on any host, 0 included.
    assert_eq!(scaled_default_with(true, Some(0), 128, 1024), 0);
    assert_eq!(scaled_default_with(false, Some(7), 128, 1024), 7);
    // Unset: the small host's value under 24 GiB of RAM, the large one's on
    // bigger machines.
    assert_eq!(scaled_default_with(true, None, 128, 1024), 128);
    assert_eq!(scaled_default_with(false, None, 128, 1024), 1024);
}
