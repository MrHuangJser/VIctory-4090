use super::*;
use crate::ir::Exit;

fn cand(place: Place, kind: Kind, weight: u64) -> Candidate {
    Candidate { place, kind, weight }
}

fn view(n: u32, weight: u64) -> Candidate {
    cand((0, n), Kind::View { shape: 2, props1: 0x409 }, weight)
}

fn limits(budget: u32, bundle: Bundle) -> Limits {
    Limits {
        budget,
        bundle,
        raw_views: RAW_VIEWS,
        raw_tables: true,
        allow_bundle_raw: true,
        uavs: MOST_UAVS,
    }
}

/// A plan never spends more than its budget, whatever is asked, in any
/// bundle mode; with the stage's fixed part that keeps every stage at or
/// under its cap and every pipeline at or under 64 DWORDs.
#[test]
fn a_plan_never_passes_its_budget() {
    let mut all = Vec::new();
    for n in 0..40u32 {
        all.push(cand((1, n), Kind::Cbv, u64::from(n % 7 + 1)));
        all.push(cand((2, n), Kind::ConstRaw { max_bytes: 64 }, u64::from(n % 5 + 1)));
        all.push(cand((3, n), Kind::Raw, u64::from(n % 3 + 1)));
        all.push(view(n, u64::from(n % 11 + 1)));
        all.push(cand((4, n), Kind::Uav { shape: 2, props1: 0x409 }, 1));
        all.push(cand((5 + (n % 3) as u8, n), Kind::Samplers { count: 4 }, 2));
    }
    for bundle in [Bundle::Off, Bundle::Overflow, Bundle::All] {
        for budget in 0..=64u32 {
            let p = plan(&all, limits(budget, bundle));
            assert!(p.dwords() <= budget, "{bundle:?} {budget}: {} dwords", p.dwords());
            assert!(p.cbvs.len() <= MOST_CBVS);
            let raw_uavs = p.uavs.iter().filter(|u| u.1 == 11).count();
            assert!(p.root_srvs.len() + p.raw_tables.len() + raw_uavs <= RAW_VIEWS);
            if p.bundle_raw {
                assert!(p.views.is_empty());
                let total_bundled = p.raw_tables.len() + p.bundled.len();
                assert!((2..=MOST_BUNDLED).contains(&total_bundled));
            } else {
                assert!(p.raw_tables.len() + p.views.len() <= MOST_TABLES);
                assert!(p.bundled.len() <= MOST_BUNDLED && p.bundled.len() != 1);
            }
            assert!(p.uavs.len() <= MOST_UAVS);
            // No place twice.
            let mut places: Vec<Place> = p
                .cbvs
                .iter()
                .copied()
                .chain(p.root_srvs.iter().map(|x| x.0))
                .chain(p.raw_tables.iter().copied())
                .chain(p.views.iter().map(|x| x.0))
                .chain(p.bundled.iter().map(|x| x.0))
                .chain(p.uavs.iter().map(|x| x.0))
                .chain(p.samplers.iter().map(|x| x.0))
                .collect();
            let n = places.len();
            places.sort_unstable();
            places.dedup();
            assert_eq!(places.len(), n);
        }
    }
    // The caps of the stages: the fixed part and the plan together.
    for (cap, fixed) in [(64u32, 20u32), (36, 12), (28, 9)] {
        let p = plan(&all, limits(cap - fixed, Bundle::Overflow));
        assert!(fixed + p.dwords() <= cap);
    }
}

#[test]
fn candidates_are_taken_by_weight_per_dword() {
    // A root CBV costs two DWORDs: at the same weight a table wins, at
    // more than twice the weight the CBV does.
    let c = [cand((0, 0), Kind::Cbv, 10), cand((0, 1), Kind::Raw, 10), cand((0, 2), Kind::Cbv, 30)];
    let p = plan(&c, limits(3, Bundle::Off));
    assert_eq!(p.cbvs, vec![(0, 2)]);
    assert_eq!(p.raw_tables, vec![(0, 1)]);
    // Ties go to the lower place.
    let c = [view(5, 1), view(3, 1), view(4, 1)];
    let p = plan(&c, limits(2, Bundle::Off));
    assert_eq!(p.views.iter().map(|v| v.0.1).collect::<Vec<_>>(), vec![3, 4]);
    // Nothing with no use, nothing without budget.
    assert_eq!(plan(&[view(0, 0)], limits(8, Bundle::Overflow)), Plan::default());
    assert_eq!(plan(&c, limits(0, Bundle::All)), Plan::default());
}

#[test]
fn a_constant_offset_raw_view_is_a_root_srv_or_a_table() {
    let c = [
        cand((0, 0), Kind::ConstRaw { max_bytes: 96 }, 4),
        cand((0, 1), Kind::ConstRaw { max_bytes: 16 }, 3),
    ];
    let p = plan(&c, limits(3, Bundle::Off));
    assert_eq!(p.root_srvs, vec![((0, 0), 96)]);
    assert_eq!(p.raw_tables, vec![(0, 1)]);
    // Each takes one of the sixteen shift fields, as either.
    let many: Vec<Candidate> = (0..20).map(|n| cand((0, n), Kind::Raw, 1)).collect();
    let p = plan(&many, limits(64, Bundle::Off));
    assert_eq!(p.raw_tables.len(), RAW_VIEWS);
    let p = plan(&many, Limits { raw_views: 3, ..limits(64, Bundle::Off) });
    assert_eq!(p.raw_tables.len(), 3);
    // Where raw tables are off, the one that finds no two DWORDs stays.
    let p = plan(&c, Limits { raw_tables: false, ..limits(3, Bundle::Off) });
    assert_eq!((p.root_srvs.len(), p.raw_tables.len()), (1, 0));
}

/// The bundle's layout: `Overflow` leaves what fits its own tables and
/// gives the rest one; `All` gives every view the one; either way two
/// views at least, and one DWORD.
#[test]
fn views_share_a_table_as_the_mode_says() {
    let v: Vec<Candidate> = (0..6).map(|n| view(n, u64::from(10 - n))).collect();
    // All fit: no bundle.
    let p = plan(&v, limits(6, Bundle::Overflow));
    assert_eq!((p.views.len(), p.bundled.len(), p.dwords()), (6, 0, 6));
    // Three DWORDs: the two heaviest keep a table, the third joins the
    // three that found none.
    let p = plan(&v, limits(3, Bundle::Overflow));
    assert_eq!(p.views.iter().map(|x| x.0.1).collect::<Vec<_>>(), vec![0, 1]);
    assert_eq!(p.bundled.iter().map(|x| x.0.1).collect::<Vec<_>>(), vec![2, 3, 4, 5]);
    assert_eq!(p.dwords(), 3);
    // Off: the rest stays in the heap.
    let p = plan(&v, limits(3, Bundle::Off));
    assert_eq!((p.views.len(), p.bundled.len()), (3, 0));
    // All: one DWORD for the six.
    let p = plan(&v, limits(3, Bundle::All));
    assert_eq!((p.views.len(), p.bundled.len(), p.dwords()), (0, 6, 1));
    // One view is no bundle.
    let p = plan(&v[..1], limits(3, Bundle::All));
    assert_eq!((p.views.len(), p.bundled.len()), (1, 0));
    // One DWORD and two views: both in the bundle.
    let p = plan(&v[..2], limits(1, Bundle::Overflow));
    assert_eq!((p.views.len(), p.bundled.len(), p.dwords()), (0, 2, 1));
    // The DWORDs the bundle frees go to what could not fit before.
    let mut mixed = v.clone();
    mixed.push(cand((1, 0), Kind::Cbv, 4));
    let p = plan(&mixed, limits(3, Bundle::All));
    assert_eq!((p.cbvs.len(), p.bundled.len(), p.dwords()), (1, 6, 3));
}

#[test]
fn overflow_bundle_reclaims_view_dwords_for_cbvs_and_srvs() {
    // 10 hot views (weight 10..19) plus 4 CBVs (weight 12 -> score 6/DW < views).
    // With budget 11: all 4 CBVs (8 DW) + 2 hottest views (2 DW) + 8 bundled views (1 DW) = 11 DW.
    let mut c: Vec<Candidate> = (0..10).map(|n| view(n, u64::from(19 - n))).collect();
    for n in 0..4u32 {
        c.push(cand((1, n), Kind::Cbv, 12));
    }
    let p = plan(&c, limits(11, Bundle::Overflow));
    assert_eq!(p.cbvs.len(), 4);
    assert_eq!(p.views.len(), 2);
    assert_eq!(p.bundled.len(), 8);
    assert_eq!(p.dwords(), 11);
}

#[test]
fn raw_tables_and_uavs_bundle_under_tight_budget() {
    // 8 raw SRVs + 6 texture views + 4 CBVs + 4 raw/tex UAVs under a tight 10-DW budget:
    // 4 CBVs (8 DW) + 1 bundled SRV table (all 8 raw + 6 views = 1 DW) + 1 UAV table (all 4 UAVs = 1 DW) = 10 DW.
    let mut c = Vec::new();
    for n in 0..8u32 {
        c.push(cand((0, n), Kind::Raw, 20));
    }
    for n in 0..6u32 {
        c.push(cand((1, n), Kind::View { shape: 2, props1: 0x409 }, 15));
    }
    for n in 0..4u32 {
        c.push(cand((2, n), Kind::Cbv, 18));
    }
    for n in 0..2u32 {
        c.push(cand((3, n), Kind::Uav { shape: 11, props1: 0 }, 16));
    }
    for n in 2..4u32 {
        c.push(cand((3, n), Kind::Uav { shape: 2, props1: 0x409 }, 12));
    }
    let p = plan(&c, limits(10, Bundle::Overflow));
    assert_eq!(p.cbvs.len(), 4);
    assert!(p.bundle_raw);
    assert_eq!(p.raw_tables.len(), 8);
    assert_eq!(p.bundled.len(), 6);
    assert!(p.views.is_empty());
    assert_eq!(p.uavs.len(), 4);
    // Raw UAVs ordered first in `p.uavs`.
    assert_eq!(p.uavs[0].1, 11);
    assert_eq!(p.uavs[1].1, 11);
    assert_eq!(p.dwords(), 10);

    // When `allow_bundle_raw` is false (Ms/Vs stages), raw tables are never folded
    // into the texture bundle.
    let mut no_raw_bun = limits(10, Bundle::Overflow);
    no_raw_bun.allow_bundle_raw = false;
    let p2 = plan(&c, no_raw_bun);
    assert!(!p2.bundle_raw);
    assert!(p2.dwords() <= 10);
}

#[test]
fn the_bundle_switch_parses() {
    assert_eq!(bundle_of(None), Bundle::Overflow);
    assert_eq!(bundle_of(Some("1")), Bundle::Overflow);
    assert_eq!(bundle_of(Some("overflow")), Bundle::Overflow);
    assert_eq!(bundle_of(Some(" ALL ")), Bundle::All);
    for off in ["0", "off", "OFF", "false"] {
        assert_eq!(bundle_of(Some(off)), Bundle::Off);
    }
}

fn block(preds: &[usize], exit: Exit) -> Block {
    Block { offset: 0, preds: preds.to_vec(), phis: Vec::new(), insts: Vec::new(), exit }
}

#[test]
fn loop_depths_count_the_loops_around_a_block() {
    // 0 -> 1 (outer header) -> 2 (inner header) -> 3 -> 2, 3 -> 4 -> 1, 4 -> 5.
    let blocks = vec![
        block(&[], Exit::Jump(1)),
        block(&[0, 4], Exit::Jump(2)),
        block(&[1, 3], Exit::Jump(3)),
        block(&[2], Exit::Branch { taken: 2, not_taken: 4 }),
        block(&[3], Exit::Branch { taken: 1, not_taken: 5 }),
        block(&[4], Exit::End),
    ];
    assert_eq!(loop_depths(&blocks), vec![0, 1, 2, 2, 1, 0]);
    assert_eq!(loop_depths(&[block(&[], Exit::End)]), vec![0]);
    assert_eq!(use_weight(0), 1);
    assert_eq!(use_weight(2), LOOP_BOOST * LOOP_BOOST);
    assert_eq!(use_weight(9), use_weight(LOOP_LEVELS));
}

#[test]
fn stage_weights_favor_stage_local_work() {
    use crate::native::HwStage;
    assert_eq!(stage_weight(HwStage::Ps, Kind::View { shape: 2, props1: 0 }), 6);
    assert_eq!(stage_weight(HwStage::Ms, Kind::Raw), 6);
    assert_eq!(stage_weight(HwStage::Cs, Kind::Raw), 5);
    assert_eq!(stage_weight(HwStage::Vs, Kind::Samplers { count: 4 }), 2);
    assert_eq!(stage_weight(HwStage::Vs, Kind::Cbv), 4);
}

#[test]
fn promote_bindings_kill_switch_disables_all_promotions_on_thread() {
    let before = super::super::promote_bindings_enabled();
    super::super::with_promote_cbvs_disabled(|| {
        assert!(!super::super::promote_bindings_enabled());
    });
    assert_eq!(super::super::promote_bindings_enabled(), before);
}
