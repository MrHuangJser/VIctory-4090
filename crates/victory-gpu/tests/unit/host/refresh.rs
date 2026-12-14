use super::{front_large_tier, split_dirty_guarded_card_spans};

#[test]
fn front_large_tier_lpt_and_dirty_guarded_nc_split() {
    // 1. Cost-aware LPT tiers: `ww=0, card=0` (0) < `ww=0, card=1` (1) < `ww=1` / unwatched (2).
    assert_eq!(front_large_tier(false, false, false), 0);
    assert_eq!(front_large_tier(false, false, true), 1);
    assert_eq!(front_large_tier(true, false, false), 2);
    assert_eq!(front_large_tier(true, false, true), 2);
    assert_eq!(front_large_tier(false, true, false), 2);
    assert_eq!(front_large_tier(false, true, true), 2);

    // 2. Verify `W8-2b` predicate splits ONLY dirty `> 512 KiB` `ww=0, card=0` spans
    //    and leaves `card=1`, `ww=1`, and clean `ww=0, card=0` untouched (clean dropped under fused_sift).
    const MIB: usize = 1 << 20;
    const HALF: usize = 512 << 10;
    // span_idx: 0 = dirty ww=0 card=0 (1 MiB) -> splits into 2x 512 KiB
    //           1 = clean ww=0 card=0 (1 MiB) -> dropped as clean
    //           2 = dirty ww=0 card=1 (1 MiB) -> NOT split by nc_stripe
    //           3 = dirty ww=1 card=0 (1 MiB) -> NOT split by nc_stripe
    let meta = [
        (false, false, false, false), // 0: dirty ww=0 card=0
        (false, false, false, true),  // 1: clean ww=0 card=0
        (false, false, true, false),  // 2: dirty ww=0 card=1
        (true, false, false, false),  // 3: dirty ww=1 card=0
    ];
    let mut spans = vec![
        (0, 0x1000_0000, 0x1000_0000 + MIB),
        (1, 0x2000_0000, 0x2000_0000 + MIB),
        (2, 0x3000_0000, 0x3000_0000 + MIB),
        (3, 0x4000_0000, 0x4000_0000 + MIB),
    ];
    let (extra, clean) = split_dirty_guarded_card_spans(
        &mut spans,
        0,
        HALF,
        true,
        |idx| {
            let (asked, unwatched, carded, _) = meta[idx];
            !asked && !unwatched && !carded
        },
        |idx, _, _| meta[idx].3,
    );
    assert_eq!(extra, 1, "only the 1 MiB dirty ww=0 card=0 span splits (+1 extra)");
    assert_eq!(clean, 1, "clean ww=0 card=0 span is dropped");
    assert_eq!(
        spans,
        vec![
            (0, 0x1000_0000, 0x1000_0000 + HALF),
            (2, 0x3000_0000, 0x3000_0000 + MIB),
            (3, 0x4000_0000, 0x4000_0000 + MIB),
            (0, 0x1000_0000 + HALF, 0x1000_0000 + MIB),
        ]
    );

    // 3. LPT sort puts tier 0 (`ww=0, card=0`) -> tier 1 (`ww=0, card=1`) -> tier 2 (`ww=1`).
    spans.sort_unstable_by_key(|s| {
        let (asked, unwatched, carded, _) = meta[s.0];
        (front_large_tier(asked, unwatched, carded), std::cmp::Reverse(s.2 - s.1))
    });
    let tiers: Vec<u8> = spans
        .iter()
        .map(|s| {
            let (asked, unwatched, carded, _) = meta[s.0];
            front_large_tier(asked, unwatched, carded)
        })
        .collect();
    assert_eq!(tiers, vec![0, 0, 1, 2]);
    let n_guarded = spans.partition_point(|s| {
        let (asked, unwatched, carded, _) = meta[s.0];
        front_large_tier(asked, unwatched, carded) < 2
    });
    assert_eq!(n_guarded, 3);
}
