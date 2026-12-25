use super::*;

#[test]
fn loading_pso_expansion_caps_at_24_and_respects_limited_ram_and_headroom() {
    assert_eq!(extra_workers_for(8, 32, true, false), 16);
    assert_eq!(extra_workers_for(8, 16, true, false), 8);
    assert_eq!(extra_workers_for(24, 32, true, false), 0);
    assert_eq!(extra_workers_for(8, 32, false, false), 0);
    // Limited-RAM hosts never spawn extra loading workers.
    assert_eq!(extra_workers_for(8, 32, true, true), 0);

    // 7 GiB physical + commit headroom floor.
    const GIB: u64 = 1 << 30;
    assert!(has_headroom(7 * GIB, 7 * GIB));
    assert!(has_headroom(16 * GIB, 8 * GIB));
    assert!(!has_headroom(7 * GIB - 1, 32 * GIB));
    assert!(!has_headroom(32 * GIB, 7 * GIB - 1));
    assert!(!has_headroom(0, 0));
}
