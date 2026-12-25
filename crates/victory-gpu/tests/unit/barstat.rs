use super::*;

fn touch(at: u64, write: bool) -> Option<Access> {
    let mut a = Access::default();
    a.range(at, 16, write);
    Some(a)
}

fn counter(slot: usize) -> u64 {
    COUNT[slot].load(Relaxed)
}

#[test]
fn a_wait_before_unrelated_dispatches_is_redundant_and_before_a_reader_of_a_write_needed() {
    let (r0, n0, u0) = (counter(REDUNDANT), counter(NEEDED), counter(UNKNOWN_BETWEEN));
    let mut t = Track::default();
    // The list's start is unknown: the first wait is not judged redundant.
    t.wait(true);
    t.dispatch(touch(0, true), false);
    assert_eq!(counter(UNKNOWN_BETWEEN) - u0, 1);
    // Reads of something else: redundant.
    t.wait(true);
    t.dispatch(touch(1000, false), false);
    assert_eq!(counter(REDUNDANT) - r0, 1);
    // Reads what the first dispatch wrote, with the redundant wait left out meanwhile: needed.
    t.wait(true);
    t.dispatch(touch(8, false), false);
    assert_eq!(counter(NEEDED) - n0, 1);
    // Two reads of one thing need no wait between them.
    t.wait(true);
    t.dispatch(touch(8, false), false);
    assert_eq!(counter(REDUNDANT) - r0, 2);
}

#[test]
fn raw_texture_barrier_counts_undefined_layout_and_discard_flag() {
    let (all0, undef0, disc0) = (
        counter(RAW_TEX_BARRIERS),
        counter(RAW_TEX_LAYOUT_UNDEFINED),
        counter(RAW_TEX_FLAG_DISCARD),
    );
    // Defined layout, no discard flag.
    record_raw_texture_barrier(0, 0);
    // UNDEFINED layout only.
    record_raw_texture_barrier(0xFFFF_FFFF, 0);
    // DISCARD flag only.
    record_raw_texture_barrier(5, 0x1);
    // Both UNDEFINED layout and DISCARD flag.
    record_raw_texture_barrier(0xFFFF_FFFF, 0x3);

    assert_eq!(counter(RAW_TEX_BARRIERS) - all0, 4);
    assert_eq!(counter(RAW_TEX_LAYOUT_UNDEFINED) - undef0, 2);
    assert_eq!(counter(RAW_TEX_FLAG_DISCARD) - disc0, 2);
}

#[test]
fn narrow_global_triggers_and_requested_vs_emitted_counts_are_tracked() {
    let (du0, uav0, greq0, gemit0, breq0, bemit0) = (
        counter(DEPTH_UNORDERED_GLOBAL),
        counter(UAV_TO_OTHER_GLOBAL),
        counter(NARROW_ENH_GLOBAL_REQ),
        counter(NARROW_ENH_GLOBAL_EMIT),
        counter(NARROW_ENH_BUF_REQ),
        counter(NARROW_ENH_BUF_EMIT),
    );
    add(DEPTH_UNORDERED_GLOBAL, 2);
    add(UAV_TO_OTHER_GLOBAL, 3);
    record_narrow_enhanced(5, 8, 2, 3);
    record_narrow_enhanced(1, 4, 0, 0);

    assert_eq!(counter(DEPTH_UNORDERED_GLOBAL) - du0, 2);
    assert_eq!(counter(UAV_TO_OTHER_GLOBAL) - uav0, 3);
    assert_eq!(counter(NARROW_ENH_GLOBAL_REQ) - greq0, 6);
    assert_eq!(counter(NARROW_ENH_GLOBAL_EMIT) - gemit0, 2);
    assert_eq!(counter(NARROW_ENH_BUF_REQ) - breq0, 12);
    assert_eq!(counter(NARROW_ENH_BUF_EMIT) - bemit0, 3);
}

#[test]
fn w2_barstat_tracks_global_sync_all_split_discard_overlap_and_tex_outcomes() {
    let (
        raw0,
        undef0,
        disc0,
        cand0,
        ovl0,
        both0,
        one0,
        neither0,
        repl0,
        first0,
        same0,
        dedup0,
    ) = (
        counter(RAW_TEX_BARRIERS),
        counter(RAW_TEX_LAYOUT_UNDEFINED),
        counter(RAW_TEX_FLAG_DISCARD),
        counter(RAW_TEX_DISCARD_CANDIDATE),
        counter(RAW_TEX_DISCARD_OVERLAP),
        counter(GLOBAL_BOTH_ALL),
        counter(GLOBAL_ONE_ALL),
        counter(GLOBAL_NEITHER_ALL),
        counter(TEX_TRANSITION_REPLACED),
        counter(TEX_FIRST_TOUCH_DEFERRED),
        counter(TEX_SAME_STATE_FALLBACK),
        counter(UAV_TO_OTHER_DEDUPED),
    );

    // 4 raw texture barriers: plain, undefined-only, discard-only, both undefined+discard.
    record_raw_texture_barrier(0, 0);
    record_raw_texture_barrier(0xFFFF_FFFF, 0);
    record_raw_texture_barrier(4, 1);
    record_raw_texture_barrier(0xFFFF_FFFF, 1);

    assert_eq!(counter(RAW_TEX_BARRIERS) - raw0, 4);
    assert_eq!(counter(RAW_TEX_LAYOUT_UNDEFINED) - undef0, 2);
    assert_eq!(counter(RAW_TEX_FLAG_DISCARD) - disc0, 2);
    assert_eq!(counter(RAW_TEX_DISCARD_CANDIDATE) - cand0, 3);
    assert_eq!(counter(RAW_TEX_DISCARD_OVERLAP) - ovl0, 1);

    // Enhanced global barrier sync_all split.
    record_enhanced_global_sync(true, true);
    record_enhanced_global_sync(true, false);
    record_enhanced_global_sync(false, true);
    record_enhanced_global_sync(false, false);

    assert_eq!(counter(GLOBAL_BOTH_ALL) - both0, 1);
    assert_eq!(counter(GLOBAL_ONE_ALL) - one0, 2);
    assert_eq!(counter(GLOBAL_NEITHER_ALL) - neither0, 1);

    // Per-texture outcomes & Order 4 UAV dedup counter.
    add(TEX_TRANSITION_REPLACED, 5);
    add(TEX_FIRST_TOUCH_DEFERRED, 2);
    add(TEX_SAME_STATE_FALLBACK, 3);
    add(UAV_TO_OTHER_DEDUPED, 4);

    assert_eq!(counter(TEX_TRANSITION_REPLACED) - repl0, 5);
    assert_eq!(counter(TEX_FIRST_TOUCH_DEFERRED) - first0, 2);
    assert_eq!(counter(TEX_SAME_STATE_FALLBACK) - same0, 3);
    assert_eq!(counter(UAV_TO_OTHER_DEDUPED) - dedup0, 4);
}
