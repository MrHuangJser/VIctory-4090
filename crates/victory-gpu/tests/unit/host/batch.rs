use super::Batch;
use std::sync::Arc;

#[test]
fn a_texture_is_checked_once_per_submission() {
    let mut batch = Batch::default();
    let (a, b) = (Arc::new([0u8; 16]), Arc::new([0u8; 16]));
    // The first list sampling each texture checks it ...
    assert!(batch.texture_due(&a));
    assert!(batch.texture_due(&b));
    // ... later lists of the same submission do not.
    assert!(!batch.texture_due(&a));
    assert!(!batch.texture_due(&a.clone()));
    assert!(!batch.texture_due(&b));
}

#[test]
fn title_writes_make_textures_due_again() {
    let mut batch = Batch::default();
    let a = Arc::new(1u32);
    assert!(batch.texture_due(&a));
    assert!(!batch.texture_due(&a));
    // A copy into title memory or work that may write it may have
    // changed the texture's memory.
    batch.title_written();
    assert!(batch.texture_due(&a));
    assert!(!batch.texture_due(&a));
    // A fresh submission starts over.
    let mut next = Batch::default();
    assert!(next.texture_due(&a));
}

/// The hashing a submission does for textures in physical-page memory,
/// with every list checking the textures it samples (before) and with
/// each checked once (after). Run with
/// `cargo test --release -p victory-gpu -- --ignored --nocapture texture_checks`.
#[test]
#[ignore = "benchmark"]
fn texture_checks_per_submission() {
    const TEXTURES: usize = 48;
    const SIZE: usize = 4 << 20;
    const LISTS: usize = 12;
    let textures: Vec<Arc<Vec<u8>>> = (0..TEXTURES)
        .map(|t| Arc::new((0..SIZE).map(|i| (i * 31 + t) as u8).collect()))
        .collect();
    let submit = |dedupe: bool| {
        let mut batch = Batch::default();
        let mut hashed = 0usize;
        let started = std::time::Instant::now();
        for _ in 0..LISTS {
            for t in &textures {
                if !dedupe || batch.texture_due(t) {
                    std::hint::black_box(blake3::hash(t));
                    hashed += 1;
                }
            }
        }
        (started.elapsed(), hashed)
    };
    submit(false); // warm up
    let (before, n_before) = submit(false);
    let (after, n_after) = submit(true);
    assert_eq!((n_before, n_after), (TEXTURES * LISTS, TEXTURES));
    println!(
        "{LISTS} lists sampling {TEXTURES} textures of {} MiB: \
         before {n_before} hashes in {before:?}, after {n_after} in {after:?} ({:.1}x)",
        SIZE >> 20,
        before.as_secs_f64() / after.as_secs_f64()
    );
}

#[test]
fn vram_idle_ms_scales_with_pressure() {
    let vram_idle_ms = |memory| super::vram_idle_for(memory, false);
    let keeps = |memory| super::vram_idle_for(memory, true);
    let gib = 1024 * 1024 * 1024;
    assert_eq!(keeps(Some([100, 67, 0, 0])), 600_000);
    assert_eq!(keeps(Some([100, 68, 0, 0])), 30_000);
    assert_eq!(keeps(Some([100, 75, 0, 0])), 2_500);
    assert_eq!(keeps(Some([100, 85, 0, 0])), 1_000);
    assert_eq!(keeps(None), 5_000);
    // Normal (< 75%)
    assert_eq!(vram_idle_ms(Some([10 * gib, 0, 0, 0])), 5_000);
    assert_eq!(vram_idle_ms(Some([10 * gib, 7 * gib, 0, 0])), 5_000);
    assert_eq!(vram_idle_ms(Some([100, 74, 0, 0])), 5_000);
    // Moderate (75%..85%)
    assert_eq!(vram_idle_ms(Some([100, 75, 0, 0])), 2_500);
    assert_eq!(vram_idle_ms(Some([100, 84, 0, 0])), 2_500);
    // High (>= 85%, including over-budget)
    assert_eq!(vram_idle_ms(Some([100, 85, 0, 0])), 1_000);
    assert_eq!(vram_idle_ms(Some([10 * gib, 12 * gib, 0, 0])), 1_000);
    // Missing or zero budget falls back to normal
    assert_eq!(vram_idle_ms(None), 5_000);
    assert_eq!(vram_idle_ms(Some([0, 100, 0, 0])), 5_000);
}

#[test]
fn textures_are_kept_while_the_card_has_room() {
    use super::vram_keep;
    let gib = 1 << 30;
    assert_eq!(vram_keep(100 * gib, 87 * gib).0, 600_000);
    // Past it: the longest idle ones, enough to come down to 85 %.
    let (ms, bytes) = vram_keep(100 * gib, 90 * gib);
    assert_eq!((ms, bytes), (5_000, 5 * gib));
    assert_eq!(vram_keep(100 * gib, 120 * gib), (1_500, 35 * gib));
    assert_eq!(vram_keep(0, 7).0, 5_000);
    // Around a line of 93 % instead: kept under 91 %, down to 88 %.
    use super::vram_keep_below;
    assert_eq!(vram_keep_below(100 * gib, 90 * gib, 93 * gib).0, 600_000);
    assert_eq!(vram_keep_below(100 * gib, 92 * gib, 93 * gib), (5_000, 4 * gib));
    assert_eq!(vram_keep_below(100 * gib, 99 * gib, 93 * gib), (1_500, 11 * gib));
}

#[test]
fn vram_zone_hysteresis_and_low_vram_floors() {
    use super::{VramZone, vram_zone_step};
    let mib = 1u64 << 20;
    // PID 30432 live dip (17.87 / 20.90 GB = 85.5%, 3.03 GB free): stays Green!
    assert_eq!(vram_zone_step(VramZone::Green, 20_900 * mib, 17_870 * mib), VramZone::Green);

    // 12 GB card (~11.2 GiB = 11_468 MiB budget): y_enter = 1280 MiB, y_exit = 1792 MiB,
    // r_enter = 640 MiB, r_exit = 1024 MiB.
    let b12 = 11_468 * mib;
    assert_eq!(vram_zone_step(VramZone::Green, b12, b12 - 1_400 * mib), VramZone::Green);
    assert_eq!(vram_zone_step(VramZone::Green, b12, b12 - 1_200 * mib), VramZone::Yellow);
    // Hysteresis: stays Yellow at 1_500 MiB free until >= 1_792 MiB free.
    assert_eq!(vram_zone_step(VramZone::Yellow, b12, b12 - 1_500 * mib), VramZone::Yellow);
    assert_eq!(vram_zone_step(VramZone::Yellow, b12, b12 - 1_800 * mib), VramZone::Green);
    // Enters Red below 640 MiB free; stays Red at 800 MiB free; recovers to Yellow at >= 1024 MiB free.
    assert_eq!(vram_zone_step(VramZone::Yellow, b12, b12 - 600 * mib), VramZone::Red);
    assert_eq!(vram_zone_step(VramZone::Red, b12, b12 - 800 * mib), VramZone::Red);
    assert_eq!(vram_zone_step(VramZone::Red, b12, b12 - 1_050 * mib), VramZone::Yellow);
    assert_eq!(vram_zone_step(VramZone::Red, b12, b12 - 1_900 * mib), VramZone::Green);
}

#[test]
fn ram_idle_ms_scales_with_pressure() {
    let ram_idle_ms = |avail| super::ram_idle_for(avail, false);
    assert_eq!(super::ram_idle_for(Some(12 << 30), true), 300_000);
    assert_eq!(super::ram_idle_for(Some((12 << 30) - 1), true), 10_000);
    assert_eq!(super::ram_idle_for(None, true), 10_000);
    let gib = 1024 * 1024 * 1024;
    // Normal (>= 4 GiB)
    assert_eq!(ram_idle_ms(Some(8 * gib)), 10_000);
    assert_eq!(ram_idle_ms(Some(4 * gib)), 10_000);
    // Moderate (2 GiB..4 GiB)
    assert_eq!(ram_idle_ms(Some(4 * gib - 1)), 5_000);
    assert_eq!(ram_idle_ms(Some(2 * gib)), 5_000);
    // High (< 2 GiB)
    assert_eq!(ram_idle_ms(Some(2 * gib - 1)), 2_000);
    assert_eq!(ram_idle_ms(Some(0)), 2_000);
    // Missing falls back to normal
    assert_eq!(ram_idle_ms(None), 10_000);
}

#[test]
fn ram_watermark_transitions_smoothly_across_green_yellow_and_red() {
    use super::{MemoryZone, ram_watermark_for};
    const MIB: u64 = 1 << 20;
    const GIB: u64 = 1 << 30;

    // > 32 GiB host with ample free RAM keeps 5-minute cache retention.
    assert_eq!(ram_watermark_for(Some(16 * GIB), Some(28 * GIB), false), (MemoryZone::Green, 300_000));

    // 32 GiB host (`limited_ram = true`):
    // Green: committed < 28.5 GiB and avail_phys >= 4.0 GiB -> 8,000 ms.
    assert_eq!(ram_watermark_for(Some(4 * GIB), Some(28 * GIB), true), (MemoryZone::Green, 8_000));
    assert_eq!(ram_watermark_for(Some(4 * GIB), Some(28 * GIB + 511 * MIB), true), (MemoryZone::Green, 8_000));

    // Yellow (by commit): 28.5 GiB -> 5,000 ms, midpoint 29.25 GiB -> 3,500 ms, approaching 30.0 GiB -> 2,000 ms.
    let (z_mid, ms_mid) = ram_watermark_for(Some(5 * GIB), Some(29 * GIB + 256 * MIB), true);
    assert_eq!(z_mid, MemoryZone::Yellow);
    assert!((3_450..=3_550).contains(&ms_mid), "expected ~3,500 ms at commit midpoint, got {ms_mid}");

    // Yellow (by avail_phys): 3.25 GiB (halfway between 4.0 and 2.5 GiB) -> ~3,500 ms.
    let (z_av, ms_av) = ram_watermark_for(Some(3 * GIB + 256 * MIB), Some(20 * GIB), true);
    assert_eq!(z_av, MemoryZone::Yellow);
    assert!((3_450..=3_550).contains(&ms_av), "expected ~3,500 ms at avail_phys midpoint, got {ms_av}");

    // Red: committed >= 30.0 GiB OR avail_phys < 2.5 GiB -> 1,500 ms + Red zone.
    assert_eq!(ram_watermark_for(Some(5 * GIB), Some(30 * GIB), true), (MemoryZone::Red, 1_500));
    assert_eq!(ram_watermark_for(Some(2 * GIB + 400 * MIB), Some(20 * GIB), true), (MemoryZone::Red, 1_500));
    assert_eq!(ram_watermark_for(Some(2 * GIB), Some(31 * GIB), true), (MemoryZone::Red, 1_500));
}

/// Part `N` writing a texture readback (`deferred.texture_backs`) over
/// `[a, b)` cannot be joined with part `N+1` reading `[a, b)` on the CPU
/// (`Step::Fill`), while non-overlapping ranges still join.
#[test]
fn joinable_waits_for_texture_backs_and_joins_disjoint_parts() {
    let Some(host) = super::host() else {
        return;
    };
    let ahead = host.new_list().unwrap();
    let (a, b) = (0x20_0000usize, 0x28_0000usize);
    ahead.deferred().texture_backs.push(crate::texback::Back::test_range(a, b));

    // Overlapping `Step::Fill` (> 64 KiB so `fill_is_titles` never masks it) is blocked.
    let next_overlap = host.new_list().unwrap();
    next_overlap.defer_fill(0x1000 as *mut u8, (a + 0x1_0000) as *const u8, 0x2_0000);
    assert!(!super::joinable(std::iter::once(&ahead), &[&next_overlap]));

    // Single-byte overlap at the start boundary `[a - 0x2_0000 + 1, a + 1)` is also blocked.
    let next_edge = host.new_list().unwrap();
    next_edge.defer_fill(0x1000 as *mut u8, (a - 0x2_0000 + 1) as *const u8, 0x2_0000);
    assert!(!super::joinable(std::iter::once(&ahead), &[&next_edge]));

    // Adjacent `[a - 0x2_0000, a)` and disjoint `[b, b + 0x2_0000)` ranges still join.
    let next_before = host.new_list().unwrap();
    next_before.defer_fill(0x1000 as *mut u8, (a - 0x2_0000) as *const u8, 0x2_0000);
    assert!(super::joinable(std::iter::once(&ahead), &[&next_before]));

    let next_after = host.new_list().unwrap();
    next_after.defer_fill(0x1000 as *mut u8, b as *const u8, 0x2_0000);
    assert!(super::joinable(std::iter::once(&ahead), &[&next_after]));

    for list in [&ahead, &next_overlap, &next_edge, &next_before, &next_after] {
        list.close();
        list.reset();
    }
}

#[test]
fn joinable_allows_disjoint_copy_and_blocks_overlapping_copy() {
    let Some(host) = super::host() else {
        return;
    };
    let ahead = host.new_list().unwrap();
    let (r_lo, r_len) = (0x40_0000usize, 0x1000usize);
    let (w_lo, w_hi) = (0x80_0000usize, 0x84_0000usize);
    ahead.defer_fill(0x1000 as *mut u8, r_lo as *const u8, r_len);
    ahead.deferred().texture_backs.push(crate::texback::Back::test_range(w_lo, w_hi));

    // Disjoint Step::Copy (different 64 KiB piece from ahead reads/writes) joins.
    let next_disjoint = host.new_list().unwrap();
    next_disjoint.defer_copy(0xC0_0000 as *mut u8, 0xD0_0000 as *const u8, 0x1000);
    assert!(super::joinable(std::iter::once(&ahead), &[&next_disjoint]));

    // Step::Copy whose dst lands in the same 64 KiB block as an ahead read is blocked.
    let next_same_block = host.new_list().unwrap();
    next_same_block.defer_copy((r_lo + 0x2000) as *mut u8, 0xD0_0000 as *const u8, 0x1000);
    assert!(!super::joinable(std::iter::once(&ahead), &[&next_same_block]));

    // Step::Copy whose src overlaps ahead GPU writes is blocked.
    let next_raw = host.new_list().unwrap();
    next_raw.defer_copy(0xC0_0000 as *mut u8, (w_lo + 0x1000) as *const u8, 0x1000);
    assert!(!super::joinable(std::iter::once(&ahead), &[&next_raw]));

    // Step::Copy whose dst overlaps ahead GPU writes is blocked.
    let next_waw = host.new_list().unwrap();
    next_waw.defer_copy((w_lo + 0x1000) as *mut u8, 0xD0_0000 as *const u8, 0x1000);
    assert!(!super::joinable(std::iter::once(&ahead), &[&next_waw]));

    for list in [&ahead, &next_disjoint, &next_same_block, &next_raw, &next_waw] {
        list.close();
        list.reset();
    }
}

#[test]
fn joinable_blocks_cross_shadow_raw_and_allows_same_shadow() {
    let Some(host) = super::host() else {
        return;
    };
    let mut backing = vec![0u8; 8192];
    let base = backing.as_mut_ptr() as u64;
    let writer = crate::shadow::Shadow::unbacked(base, backing.as_mut_ptr(), 4096, false);
    // SAFETY: offset 512 and 4096 lie inside the 8192-byte `backing` vec.
    let other_reader = crate::shadow::Shadow::unbacked(base + 512, unsafe { backing.as_mut_ptr().add(512) }, 2048, false);
    // SAFETY: offset 4096 + 4096 == 8192 lies inside `backing`.
    let disjoint_reader = crate::shadow::Shadow::unbacked(base + 4096, unsafe { backing.as_mut_ptr().add(4096) }, 4096, false);

    let ahead = host.new_list().unwrap();
    ahead.defer_gpu_write(&writer, base as usize, 2048);

    // Same shadow reading the written span still joins (ordered in GPU queue).
    let next_same = host.new_list().unwrap();
    next_same.defer_refresh(&writer, (base + 512) as usize, 512);
    assert!(super::joinable(std::iter::once(&ahead), &[&next_same]));

    // Different shadow reading an overlapping span: with `VICTORY_CROSS_SPLICE`
    // default ON, spliceable shadow-to-shadow RAW joins (handled by `plan_mid_cross`);
    // if `other_reader` is ALSO GPU-written on an overlapping range in `next`, it must split.
    let next_cross = host.new_list().unwrap();
    next_cross.defer_refresh(&other_reader, (base + 512) as usize, 512);
    assert_eq!(
        super::joinable(std::iter::once(&ahead), &[&next_cross]),
        super::cross::splice_on()
    );

    let next_cross_written = host.new_list().unwrap();
    next_cross_written.defer_refresh(&other_reader, (base + 512) as usize, 512);
    next_cross_written.defer_gpu_write(&other_reader, (base + 512) as usize, 512);
    assert!(!super::joinable(std::iter::once(&ahead), &[&next_cross_written]));

    // Different shadow reading a disjoint span still joins.
    let next_disjoint = host.new_list().unwrap();
    next_disjoint.defer_refresh(&disjoint_reader, (base + 4096) as usize, 512);
    assert!(super::joinable(std::iter::once(&ahead), &[&next_disjoint]));

    for list in [&ahead, &next_same, &next_cross, &next_cross_written, &next_disjoint] {
        list.close();
        list.reset();
    }
}

#[test]
fn cut_for_intra_raw_splits_at_first_cross_shadow_reader() {
    let Some(host) = super::host() else {
        return;
    };
    let mut backing = vec![0u8; 8192];
    let base = backing.as_mut_ptr() as u64;
    let writer = crate::shadow::Shadow::unbacked(base, backing.as_mut_ptr(), 4096, false);
    // SAFETY: offset 512 lies inside the 8192-byte `backing` vec.
    let other = crate::shadow::Shadow::unbacked(base + 512, unsafe { backing.as_mut_ptr().add(512) }, 2048, false);

    let l0 = host.new_list().unwrap();
    l0.defer_gpu_write(&writer, base as usize, 2048);
    let l1 = host.new_list().unwrap();
    l1.defer_refresh(&writer, (base + 512) as usize, 512); // same shadow: ok
    let l2 = host.new_list().unwrap();
    l2.defer_refresh(&other, (base + 512) as usize, 512); // different shadow: spliced when on, else cut at 2
    let l3 = host.new_list().unwrap();
    l3.defer_gpu_write(&other, (base + 512) as usize, 512); // overlapping write on reader: always cut at 2

    assert_eq!(super::cross::cut_for_intra_raw(&[&l0, &l1]), None);
    if super::cross::splice_on() {
        assert_eq!(super::cross::cut_for_intra_raw(&[&l0, &l1, &l2]), None);
        let mid = super::cross::plan_mid_cross(&[&l0, &l1, &l2]);
        assert_eq!(mid.len(), 1);
        assert_eq!(mid[0].0, 2);
    } else {
        assert_eq!(super::cross::cut_for_intra_raw(&[&l0, &l1, &l2]), Some(2));
    }
    assert_eq!(super::cross::cut_for_intra_raw(&[&l0, &l1, &l2, &l3]), Some(2));

    for list in [&l0, &l1, &l2, &l3] {
        list.close();
        list.reset();
    }
}

#[test]
fn spares_are_trimmed_to_a_hot_floor_while_memory_is_short() {
    use crate::host::{SPARE_FLOOR, SPARE_MOST, spare_trim_to};
    // Plenty free: the usual line.
    assert_eq!(spare_trim_to(true, false), SPARE_MOST);
    // Memory short, commit fine: the hot floor stays, so each second's
    // first copies reuse a chunk instead of allocating anew (on a 16 GB
    // PC the memory pressure never clears; wiping whole at 1 Hz, #1520).
    assert_eq!(spare_trim_to(false, false), SPARE_FLOOR);
    // Memory short and commit critical: everything goes, as before.
    assert_eq!(spare_trim_to(false, true), 0);
    // Commit critical wins over plenty free: it is the harder state.
    assert_eq!(spare_trim_to(true, true), SPARE_MOST);
}

#[cfg(feature = "diagnostics")]
#[test]
fn wbi_report_formats_ring_wraparound_and_interleaved_list_ops() {
    let (op_ring, list_ring) = super::wbi::test_ring_sizes();
    let mut ops = vec![(0u32, 0u32, String::new()); op_ring];
    let mut lists = vec![(0u32, String::new()); list_ring];

    let list_seq = (list_ring as u32) + 7;
    lists[(list_seq as usize) & (list_ring - 1)] = (list_seq, "cs_probe, ms_main".to_owned());

    let base = (op_ring as u32) + 10;
    ops[(base as usize) & (op_ring - 1)] = (base, list_seq, "bind ms_main".to_owned());
    ops[((base + 1) as usize) & (op_ring - 1)] = (base + 1, list_seq + 1, "unrelated_other_list".to_owned());
    ops[((base + 2) as usize) & (op_ring - 1)] = (base + 2, list_seq, "hwrt_tlas n=4000".to_owned());
    ops[((base + 15) as usize) & (op_ring - 1)] = (base + 15, list_seq, "dispatch cs_next".to_owned());

    let copy_state = [
        (7, 7, 7, "relay_copy pieces=3 bytes=12288".to_owned()),
        (12, 11, 12, "tex_ahead_0 jobs=4".to_owned()),
        (0, 0, 0, String::new()),
        (0, 0, 0, String::new()),
    ];
    let report = super::wbi::format_report(base + 2, base, list_seq, list_seq - 1, &ops, &lists, &copy_state);
    assert!(report.contains(&format!("op_in={} op_out={}", base + 2, base)));
    assert!(report.contains("relay_copy=7/7(last=#7 [relay_copy pieces=3 bytes=12288])"));
    assert!(report.contains("tex_ahead_0=12/11 [IN!=OUT](last=#12 [tex_ahead_0 jobs=4])"));
    assert!(!report.contains("tex_ahead_1="));
    assert!(report.contains(&format!("L{list_seq}=[cs_probe, ms_main]")));
    assert!(report.contains(&format!("#{base}(L{list_seq}) [OUT]: bind ms_main")));
    assert!(report.contains(&format!("#{}(L{list_seq}) [IN]: hwrt_tlas n=4000", base + 2)));
    assert!(report.contains(&format!("#{}(L{list_seq}): dispatch cs_next", base + 15)));

    let mut execs = vec![(0u64, 0u64, 0u32, String::new()); 16];
    execs[1] = (1, 10, 412039, "title(L412039)".to_owned());
    execs[2] = (2, 10, 412040, "title(L412040)".to_owned());
    execs[3] = (3, 0, 0, "[before_present]".to_owned());
    execs[4] = (4, 11, 411900, "title(L411900)".to_owned());
    let exec_report = super::wbi::format_exec_order(412040, 412040, 2, 5, &execs);
    assert!(exec_report.contains("exec_fence=2/4"));
    assert!(exec_report.contains("E2 S10 L412040 [DONE,IN]: title(L412040)"));
    assert!(exec_report.contains("E3 S0 L0: [before_present]"));
    assert!(exec_report.contains("E4 S11 L411900: title(L411900)"));

    let mut stages = vec![super::wbi::StageEntry::default(); 8];
    stages[1] = super::wbi::StageEntry { seq: 9, us: 10_000, tid: 100, stage: "submit", detail: "after S10".to_owned(), ok: true };
    stages[2] = super::wbi::StageEntry { seq: 10, us: 10_250, tid: 200, stage: "tex_ahead_before", detail: "w=0 jobs=1".to_owned(), ok: true };
    stages[3] = super::wbi::StageEntry { seq: 11, us: 10_900, tid: 200, stage: "tex_ahead_after", detail: "w=0 jobs=1".to_owned(), ok: false };
    let stage_report = super::wbi::format_stages(11_000, 12, &stages);
    assert!(stage_report.contains("-1000us [tid=100] submit (after S10) OK"));
    assert!(stage_report.contains("-750us [tid=200] tex_ahead_before (w=0 jobs=1) OK"));
    assert!(stage_report.contains("-100us [tid=200] tex_ahead_after (w=0 jobs=1) REMOVED"));
}

#[test]
fn late_met_respects_latest_write_and_interleaved_flights() {
    use super::{LateEntry, late_met_in};
    use crate::list::ValueWait;
    use crate::queue::Written;

    let addr = 0x4000usize;
    // comparison 3 == equal to 1 (32-bit).
    let wait = ValueWait::for_test(addr as u64, 3, 1, false);

    // Overwritten BOP value `[Value(1), Value(0)]`: latest write fails the wait.
    let overwritten = [
        LateEntry::Run { touches_wait: false },
        LateEntry::Write(addr, Written::Value(1), 4),
        LateEntry::Run { touches_wait: false },
        LateEntry::Write(addr, Written::Value(0), 4),
    ];
    assert_eq!(late_met_in(&[], overwritten.iter().copied(), &[], &wait), Some(false));

    // Shader write AFTER `Value(1)` leaves the final value undecided -> None.
    let shader_after = [
        LateEntry::Run { touches_wait: false },
        LateEntry::Write(addr, Written::Value(1), 4),
        LateEntry::Run { touches_wait: true },
    ];
    assert_eq!(late_met_in(&[], shader_after.iter().copied(), &[(addr, addr + 4)], &wait), None);

    // Shader write BEFORE `Value(1)` (same flight) is superseded by the BOP write -> Some(true).
    let shader_before = [
        LateEntry::Run { touches_wait: true },
        LateEntry::Write(addr, Written::Value(1), 4),
    ];
    assert_eq!(late_met_in(&[], shader_before.iter().copied(), &[(addr, addr + 4)], &wait), Some(true));

    // Unknown write (timestamp) after `Value(1)` leaves final value undecided -> None.
    let ts_after = [
        LateEntry::Run { touches_wait: false },
        LateEntry::Write(addr, Written::Value(1), 4),
        LateEntry::Write(addr, Written::GpuTimestamp, 8),
    ];
    assert_eq!(late_met_in(&[], ts_after.iter().copied(), &[], &wait), None);

    // `in_hand` `Value(1)` superseded by newer `line` `Value(0)` -> Some(false).
    let in_hand = [(addr, Written::Value(1), 4)];
    let reset_in_line = [
        LateEntry::Run { touches_wait: false },
        LateEntry::Write(addr, Written::Value(0), 4),
    ];
    assert_eq!(late_met_in(&in_hand, reset_in_line.iter().copied(), &[], &wait), Some(false));

    // `in_hand` `Value(1)` alone without overlapping shader writes -> Some(true),
    // and with overlapping shader writes still in `line.written` -> None.
    assert_eq!(late_met_in(&in_hand, std::iter::empty(), &[], &wait), Some(true));
    assert_eq!(late_met_in(&in_hand, std::iter::empty(), &[(addr, addr + 4)], &wait), None);
}

#[test]
fn deferred_summary_hoist_spans_and_post_steps_match_write_order() {
    use super::{Deferred, Step};
    use crate::shadow::Shadow;

    let mut buf_a = vec![0u8; 4096];
    let mut buf_b = vec![0u8; 4096];
    let a = Shadow::unbacked(0x10000, buf_a.as_mut_ptr(), 4096, false);
    let b = Shadow::unbacked(0x20000, buf_b.as_mut_ptr(), 4096, false);

    // Case 1: Only pre-write refreshes + GpuWrite(A) + Refresh(B) (B != A).
    // Neither refresh is locally blocked -> `has_local_post_refresh == false`,
    // `post_steps` is empty, `hoist_spans` coalesces A and B.
    let mut d1 = Deferred::default();
    d1.copies.push(Step::Refresh(a.clone(), 0x10000, 64));
    d1.copies.push(Step::Refresh(a.clone(), 0x10100, 64));
    d1.copies.push(Step::GpuWrite(a.clone(), 0x10000, 128));
    d1.copies.push(Step::Refresh(b.clone(), 0x20000, 64));
    d1.copies.push(Step::Refresh(b.clone(), 0x20200, 64));
    d1.build_summary();
    let s1 = d1.summary.as_ref().unwrap();
    assert!(!s1.has_local_post_refresh);
    assert!(s1.post_steps.is_empty());
    assert_eq!(s1.non_refresh, vec![2]);
    assert_eq!(s1.hoist_spans, vec![(0, 0x10000, 0x10140), (1, 0x20000, 0x20240)]);

    // Case 2: Refresh(A) -> GpuWrite(A) -> Refresh(A) -> Refresh(B).
    // Second Refresh(A) is blocked by local GpuWrite(A); Refresh(B) is not.
    let mut d2 = Deferred::default();
    d2.copies.push(Step::Refresh(a.clone(), 0x10000, 64));
    d2.copies.push(Step::GpuWrite(a.clone(), 0x10000, 64));
    d2.copies.push(Step::Refresh(a.clone(), 0x10040, 64));
    d2.copies.push(Step::Refresh(b.clone(), 0x20000, 64));
    d2.build_summary();
    let s2 = d2.summary.as_ref().unwrap();
    assert!(s2.has_local_post_refresh);
    assert_eq!(s2.non_refresh, vec![1]);
    assert_eq!(s2.post_steps, vec![1, 2]);
    assert_eq!(s2.hoist_spans, vec![(0, 0x10000, 0x10040), (1, 0x20000, 0x20040)]);

    // Case 3: Refresh(A) -> Copy -> Refresh(B) (even non-overlapping B might
    // alias a 64 KiB physical page, so Copy blocks all later refreshes).
    let mut d3 = Deferred::default();
    d3.copies.push(Step::Refresh(a.clone(), 0x10000, 64));
    d3.copies.push(Step::Copy(0x30000, 0x40000, 64));
    d3.copies.push(Step::Refresh(b.clone(), 0x20000, 64));
    d3.build_summary();
    let s3 = d3.summary.as_ref().unwrap();
    assert!(s3.has_local_post_refresh);
    assert_eq!(s3.non_refresh, vec![1]);
    assert_eq!(s3.post_steps, vec![1, 2]);
    assert_eq!(s3.hoist_spans, vec![(0, 0x10000, 0x10040)]);
}
