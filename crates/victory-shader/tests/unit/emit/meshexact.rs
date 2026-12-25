use std::collections::HashSet;

use super::{MeshExact, dominates_all, forced, mesh_exact, parse, plan, with_mode};

#[test]
fn the_switch_parses_with_live_default() {
    assert_eq!(parse(None).0, MeshExact::Live);
    assert_eq!(parse(Some("")).0, MeshExact::Live);
    assert_eq!(parse(Some("on")).0, MeshExact::Live);
    assert_eq!(parse(Some("0")).0, MeshExact::Off);
    assert_eq!(parse(Some("off")).0, MeshExact::Off);
    assert_eq!(parse(Some(" Report ")).0, MeshExact::Report);
    assert_eq!(parse(Some("verify")).0, MeshExact::Verify);
    assert_eq!(parse(Some("1")).0, MeshExact::Live);
    let (mode, unknown) = parse(Some("yes"));
    assert_eq!(mode, MeshExact::Off);
    assert_eq!(unknown.as_deref(), Some("yes"));
}

#[test]
fn with_mode_restores_override_on_return_and_unwind() {
    let base = mesh_exact();
    assert!(!forced());
    with_mode(MeshExact::Verify, || {
        assert!(forced());
        assert_eq!(mesh_exact(), MeshExact::Verify);
        let panicked = std::panic::catch_unwind(|| {
            with_mode(MeshExact::Live, || {
                assert_eq!(mesh_exact(), MeshExact::Live);
                panic!("simulated exact lowering failure");
            });
        });
        assert!(panicked.is_err());
        assert!(forced());
        assert_eq!(mesh_exact(), MeshExact::Verify);
    });
    assert!(!forced());
    assert_eq!(mesh_exact(), base);
}

#[test]
fn dominates_all_checks_host_block_dominance() {
    // 0 -> 1 -> (2, 3) -> 4
    let succ = vec![vec![1], vec![2, 3], vec![4], vec![4], vec![]];
    assert!(dominates_all(&succ, 0, 0, &[2, 3, 4]));
    assert!(dominates_all(&succ, 0, 1, &[2, 3, 4]));
    assert!(!dominates_all(&succ, 0, 2, &[4]));
    // 0 -> (1, 2), 1 -> 3, 2 -> 3
    let bypass = vec![vec![1, 2], vec![3], vec![3], vec![]];
    assert!(!dominates_all(&bypass, 0, 1, &[3]));
    assert!(dominates_all(&bypass, 0, 1, &[1]));
}

#[test]
fn plan_rejects_entry_alloc_and_accepts_non_entry_thread0_alloc() {
    // Entry-block GS_ALLOC_REQ: handled by the entry-block fast path, so meshexact::plan
    // returns Err("request in the entry").
    let entry_words: [u32; 4] = [
        0xBEFC_03FF, // s_mov_b32 m0, literal
        (48 << 12) | 64,
        0xBF90_0009, // s_sendmsg GS_ALLOC_REQ
        0xBF81_0000, // s_endpgm
    ];
    let entry_code: Vec<u8> = entry_words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let entry_p = crate::ir::build(&entry_code, false, 4).unwrap();
    let err = plan(&entry_p, &HashSet::new(), 9).unwrap_err();
    assert_eq!(err, "request in the entry");

    // Non-entry GS_ALLOC_REQ: block 0 builds counts into s2/s3 and branches conditionally
    // to block 1 (thread 0 does s_lshl_b32 + s_or_b32 -> m0 + s_sendmsg(9)) and joins at block 2.
    let non_entry_words: [u32; 12] = [
        0xBE82_03FF, // s_mov_b32 s2, 64 (vertices)
        64,
        0xBE83_03FF, // s_mov_b32 s3, 48 (primitives)
        48,
        0xBF06_8002, // s_cmp_eq_u32 s2, 0 (sets scc)
        0xBF84_0004, // s_cbranch_scc0 +4 (skip alloc block -> endpgm)
        // block 1 (alloc):
        0x8F04_8C03, // s_lshl_b32 s4, s3, 12
        0x8804_0402, // s_or_b32 s4, s2, s4
        0xBEFC_0304, // s_mov_b32 m0, s4
        0xBF90_0009, // s_sendmsg GS_ALLOC_REQ
        // block 2 (join):
        0xBF80_0000, // s_nop 0
        0xBF81_0000, // s_endpgm
    ];
    let code: Vec<u8> = non_entry_words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let p = crate::ir::build(&code, false, 4).unwrap();
    assert!(p.blocks.len() >= 3, "expected diamond CFG, got {} blocks", p.blocks.len());
    let join_block = p.blocks.len() - 1;
    let mut exports = HashSet::new();
    exports.insert(join_block);
    let planned = plan(&p, &exports, 9).expect("expected valid non-entry meshexact plan");
    assert_eq!(planned.block, 0);
}
