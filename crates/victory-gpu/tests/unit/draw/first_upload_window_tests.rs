use super::{
    FirstUploadBucket, FirstUploadDecision, FirstUploadStats, FirstUploadWindowOutcome, HostRamZone, ReuseLaneMode,
    first_upload_spend, first_upload_spend_outcome, first_upload_window_limits_detail, first_upload_window_limits_with,
    host_ram_zone_for, reuse_lane_mode_for, shared_spill_line,
};

#[test]
fn small_first_uploads_share_the_window_by_their_own_bytes() {
    let cap = 128 << 20;
    let mut window = (7, 0, 0);
    assert!(first_upload_spend(&mut window, 7, 12 << 10, cap, u32::MAX));
    assert!(first_upload_spend(&mut window, 7, 217 << 10, cap, u32::MAX));
    let spent = (12 + 217) << 10;
    assert_eq!(window, (7, spent, 2));
    assert!(first_upload_spend(&mut window, 7, 64 << 20, cap, u32::MAX));
    let spent = spent + (64 << 20);
    assert_eq!(window.1, spent);
    assert!(!first_upload_spend(&mut window, 7, 64 << 20, cap, u32::MAX));
    assert_eq!(window.1, spent, "a refused upload must not spend again");
    assert_eq!(window.2, 3, "a refused upload must not consume count");
    assert!(first_upload_spend(&mut window, 8, 64 << 20, cap, u32::MAX));
}

#[test]
fn a_ceiling_sized_window_admits_a_backlog() {
    let cap = 956 << 20;
    let mut window = (7, 0, 0);
    let each = 217 << 10;
    for _ in 0..4000 {
        assert!(first_upload_spend(&mut window, 7, each, cap, u32::MAX));
    }
    let spent = window.1;
    assert_eq!(spent, 4000 * each);
    assert!(!first_upload_spend(&mut window, 7, cap - spent + 1, cap, u32::MAX));
}

#[test]
fn a_refused_window_opener_starves_no_smaller_face() {
    let cap = 128 << 20;
    let mut window = (7, 0, 0);
    // The window's first request is past the cap: refused, nothing spent.
    assert!(!first_upload_spend(&mut window, 7, 256 << 20, cap, 512));
    assert_eq!(window, (7, 0, 0));
    // The smaller faces of the same window still go.
    assert!(first_upload_spend(&mut window, 7, 12 << 10, cap, 512));
    assert_eq!(window, (7, 12 << 10, 1));
}

#[test]
fn placed_buffer_is_excluded_from_texture_check() {
    let mut buf = [0u32; 14];
    buf[0] = 1; // D3D12_RESOURCE_DIMENSION_BUFFER
    let mut tex2d = [0u32; 14];
    tex2d[0] = 3; // D3D12_RESOURCE_DIMENSION_TEXTURE2D
    assert_eq!(crate::resource::placed_bytes(&buf), None);
    assert_ne!(buf[0], tex2d[0]);
}

#[test]
fn acute_physical_pressure_caps_implicit_first_upload_window_to_32_mib() {
    let mem = Some([22u64 << 30, 14 << 30, 16 << 30, 500 << 20]);
    let reserve = 1 << 20;
    let (normal, normal_cnt) = first_upload_window_limits_with(None, mem, reserve, false);
    assert!(normal > (32 << 20), "healthy RAM should keep full headroom ({normal})");
    assert_eq!(normal_cnt, u32::MAX);
    let (acute, acute_cnt) = first_upload_window_limits_with(None, mem, reserve, true);
    assert_eq!(acute, 32 << 20, "acute physical pressure must cap implicit window to 32 MiB");
    assert_eq!(acute_cnt, 512);
    // Explicit user override is still respected.
    assert_eq!(
        first_upload_window_limits_with(Some(128 << 20), mem, reserve, true),
        (128 << 20, u32::MAX)
    );
}

#[test]
fn w13_first_upload_window_caps_on_86pct_vram_or_1800mib_shared_and_enforces_512_count() {
    let budget = 22u64 << 30;
    let reserve = 1 << 20;
    // Healthy: 84% local + 1500 MiB shared -> full headroom, unlimited count.
    let (healthy_b, healthy_c) =
        first_upload_window_limits_with(None, Some([budget, budget / 100 * 84, 16 << 30, 1500 << 20]), reserve, false);
    assert!(healthy_b > (24 << 20), "healthy VRAM must keep full headroom ({healthy_b})");
    assert_eq!(healthy_c, u32::MAX);

    // 86% local VRAM pressure -> capped to <= 24 MiB and 512 count.
    let (vram86_b, vram86_c) =
        first_upload_window_limits_with(None, Some([budget, budget / 100 * 86, 16 << 30, 500 << 20]), reserve, false);
    assert!(vram86_b <= (24 << 20), "86% VRAM must cap bytes to <= 24 MiB ({vram86_b})");
    assert_eq!(vram86_c, 512);

    // Shared spill >= 1800 MiB even when local is 84% -> capped to <= 24 MiB and 512 count.
    let (spill_b, spill_c) =
        first_upload_window_limits_with(None, Some([budget, budget / 100 * 84, 16 << 30, 1800 << 20]), reserve, false);
    assert!(spill_b <= (24 << 20), "1800 MiB shared spill must cap bytes to <= 24 MiB ({spill_b})");
    assert_eq!(spill_c, 512);

    // 512 count cap stops tiny-texture floods even when total bytes << 24 MiB.
    let mut win = (10, 0, 0);
    for _ in 0..512 {
        assert!(first_upload_spend(&mut win, 10, 4096, 24 << 20, 512));
    }
    assert_eq!(win, (10, 512 * 4096, 512));
    assert!(!first_upload_spend(&mut win, 10, 4096, 24 << 20, 512));
    assert_eq!(win.2, 512);

    // Explicit override still wins even under 86% VRAM + 1800 MiB shared spill.
    assert_eq!(
        first_upload_window_limits_with(Some(128 << 20), Some([budget, budget / 100 * 86, 16 << 30, 1800 << 20]), reserve, false),
        (128 << 20, u32::MAX)
    );
}

#[test]
fn w0_first_upload_spend_outcome_distinguishes_oversized_count_and_bytes() {
    let cap = 24 << 20;
    let mut win = (1, 0, 0);

    // Request larger than `cap` on a fresh window -> OversizedWaiting, spends nothing.
    assert_eq!(
        first_upload_spend_outcome(&mut win, 2, 32 << 20, cap, 512),
        FirstUploadWindowOutcome::OversizedWaiting
    );
    assert_eq!(win, (2, 0, 0));

    // Normal admissions fit.
    assert_eq!(
        first_upload_spend_outcome(&mut win, 2, 16 << 20, cap, 2),
        FirstUploadWindowOutcome::Admitted
    );
    assert_eq!(win, (2, 16 << 20, 1));

    // Request <= cap that exceeds remaining bytes -> RefusedBytes.
    assert_eq!(
        first_upload_spend_outcome(&mut win, 2, 12 << 20, cap, 2),
        FirstUploadWindowOutcome::RefusedBytes
    );
    assert_eq!(win, (2, 16 << 20, 1));

    // Request > cap on an already-open window -> OversizedWaiting.
    assert_eq!(
        first_upload_spend_outcome(&mut win, 2, 25 << 20, cap, 2),
        FirstUploadWindowOutcome::OversizedWaiting
    );

    // Fill count cap (2nd request) then 3rd tiny request -> RefusedCount.
    assert_eq!(
        first_upload_spend_outcome(&mut win, 2, 4096, cap, 2),
        FirstUploadWindowOutcome::Admitted
    );
    assert_eq!(
        first_upload_spend_outcome(&mut win, 2, 4096, cap, 2),
        FirstUploadWindowOutcome::RefusedCount
    );
}

#[test]
fn w0_first_upload_stats_records_reasons_and_max_admission_gap_across_periods() {
    let stats = FirstUploadStats::new();
    stats.note_visibility(false);
    stats.record(FirstUploadDecision::NotVisible, 100);

    stats.note_visibility(true);
    stats.record(FirstUploadDecision::RoomRefused(crate::resource::FirstUpload::FilledCeiling), 110);
    stats.note_visibility(true);
    stats.record(FirstUploadDecision::RoomRefused(crate::resource::FirstUpload::WholeCard), 120);
    stats.note_visibility(true);
    stats.record(FirstUploadDecision::RoomRefused(crate::resource::FirstUpload::AllowanceOff), 130);

    // 1. Window reserved AND admit_texture_pass succeeded -> admitted at t=1000.
    stats.note_visibility(true);
    stats.note_room_allowed();
    stats.record(FirstUploadDecision::WindowReserved, 0);
    stats.record(FirstUploadDecision::Admitted, 1000);

    // 2. Window reserved BUT admit_texture_pass refused -> win_res increments,
    //    admitted and max_gap_ms MUST NOT advance, host_p increments.
    stats.note_visibility(true);
    stats.note_room_allowed();
    stats.record(FirstUploadDecision::WindowReserved, 0);
    stats.record(FirstUploadDecision::HostPressureRefused, 0);

    // 3. Window refusal variants.
    stats.note_visibility(true);
    stats.note_room_allowed();
    stats.record(FirstUploadDecision::WindowRefusedBytes, 0);
    stats.note_visibility(true);
    stats.note_room_allowed();
    stats.record(FirstUploadDecision::WindowRefusedCount, 0);
    stats.note_visibility(true);
    stats.note_room_allowed();
    stats.record(FirstUploadDecision::OversizedWaiting, 0);

    // 4. Second real admission 4910 ms later -> max_gap_ms must capture 4910.
    stats.note_visibility(true);
    stats.note_room_allowed();
    stats.record(FirstUploadDecision::WindowReserved, 0);
    stats.record(FirstUploadDecision::Admitted, 5910);

    let line1 = stats.take_line();
    assert_eq!(
        line1,
        "first_upload: vis=9 not_vis=1 room_ok=6 room_ref(ceil=1 card=1 oth=1) win_res=3 admitted=2 win_ref(bytes=1 cnt=1 oversized=1) host_p=1 max_gap_ms=4910"
    );

    // 5. Cross-period admission gap: `last_admitted_ms` persists across `take_line()`.
    stats.note_visibility(true);
    stats.note_room_allowed();
    stats.record(FirstUploadDecision::WindowReserved, 0);
    stats.record(FirstUploadDecision::Admitted, 11050);
    let line2 = stats.take_line();
    assert_eq!(
        line2,
        "first_upload: vis=1 not_vis=0 room_ok=1 room_ref(ceil=0 card=0 oth=0) win_res=1 admitted=1 win_ref(bytes=0 cnt=0 oversized=0) host_p=0 max_gap_ms=5140"
    );
}

#[test]
fn w0_first_upload_gap_is_monotonic_under_out_of_order_timestamps_and_explicit_override_not_acute() {
    // Out-of-order timestamps `1000 -> 1020 -> 1010 -> 1030`:
    // monotonic tracking must NOT regress `last_admitted_ms` to 1010 and inflate gap to 20/30.
    let stats = FirstUploadStats::new();
    stats.record(FirstUploadDecision::Admitted, 1000);
    stats.record(FirstUploadDecision::Admitted, 1020);
    stats.record(FirstUploadDecision::Admitted, 1010);
    stats.record(FirstUploadDecision::Admitted, 1030);
    let line = stats.take_line();
    assert!(
        line.ends_with("admitted=4 win_ref(bytes=0 cnt=0 oversized=0) host_p=0 max_gap_ms=20"),
        "expected max_gap_ms=20 without out-of-order inflation, got: {line}"
    );

    // Explicit user cap with `acute_pressure == true` must report `acute_capped == false`,
    // whereas implicit cap with `acute_pressure == true` reports `acute_capped == true`.
    let mem = Some([22u64 << 30, 14 << 30, 16 << 30, 500 << 20]);
    let (exp_b, exp_c, exp_acute) = first_upload_window_limits_detail(Some(16 << 20), mem, 1 << 20, true);
    assert_eq!((exp_b, exp_c, exp_acute), (16 << 20, u32::MAX, false));
    let (imp_b, imp_c, imp_acute) = first_upload_window_limits_detail(None, mem, 1 << 20, true);
    assert_eq!((imp_b, imp_c, imp_acute), (32 << 20, 512, true));
}

#[test]
fn w0_finalize_first_upload_admission_does_not_bump_first_full_when_residency_refuses() {
    use std::sync::atomic::{AtomicU64, Ordering};

    let stats = FirstUploadStats::new();
    let first_full = AtomicU64::new(0);

    // 1. Window reserved, but `admit_texture_pass` refuses:
    //    `HEAP_TEXTURES_FIRST_FULL` MUST stay 0, `admitted` stays 0, `host_p` increments.
    stats.record(FirstUploadDecision::WindowReserved, 0);
    assert_eq!(
        super::heap_textures::finalize_first_upload_admission(true, true, false, &stats, &first_full, 1000),
        None
    );
    assert_eq!(first_full.load(Ordering::Relaxed), 0);

    // 2. Non-first-upload pass (e.g. reupload or `room == true`) refused by residency:
    //    neither `first_full` nor `host_p` increments.
    assert_eq!(
        super::heap_textures::finalize_first_upload_admission(false, false, false, &stats, &first_full, 1050),
        None
    );
    assert_eq!(first_full.load(Ordering::Relaxed), 0);

    // 3. Window reserved AND residency admits -> `first_full` bumps to 1 and `admitted` bumps to 1.
    stats.record(FirstUploadDecision::WindowReserved, 0);
    assert_eq!(
        super::heap_textures::finalize_first_upload_admission(true, true, true, &stats, &first_full, 2000),
        Some(1)
    );
    assert_eq!(first_full.load(Ordering::Relaxed), 1);

    let line = stats.take_line();
    assert_eq!(
        line,
        "first_upload: vis=0 not_vis=0 room_ok=0 room_ref(ceil=0 card=0 oth=0) win_res=2 admitted=1 win_ref(bytes=0 cnt=0 oversized=0) host_p=1 max_gap_ms=0"
    );
}

#[test]
fn w1_smooth_bucket_never_regresses_on_out_of_order_clock_and_admits_oversized_without_starving_small() {
    const MIB: u64 = 1 << 20;
    // VRAM-tight smooth bucket: 4.8 MiB/s average, 2.4 MiB / 500 ms burst, 102.4 tex/s (51 burst), max single 32 MiB.
    let rate_b = (24 * MIB) / 5;
    let burst_b = rate_b / 2;
    let rate_c = 102_400;
    let burst_c = 51;
    let max_single = 32 * MIB;

    let mut bucket = FirstUploadBucket::new();
    // 1. Spend 1 MiB at t=1000 -> balance = 1.4 MiB.
    assert_eq!(
        bucket.spend(1000, MIB, rate_b, burst_b, rate_c, burst_c, max_single),
        FirstUploadWindowOutcome::Admitted
    );
    // 2. Out-of-order older timestamp t=500 must NOT reset or refill the bucket.
    assert_eq!(
        bucket.spend(500, 2 * MIB, rate_b, burst_b, rate_c, burst_c, max_single),
        FirstUploadWindowOutcome::RefusedBytes
    );
    // 3. While balance (1.4 MiB) < burst_b (2.4 MiB), an oversized 8 MiB texture is
    //    refused as OversizedWaiting WITHOUT spending anything, so small visible faces still pass!
    assert_eq!(
        bucket.spend(1000, 8 * MIB, rate_b, burst_b, rate_c, burst_c, max_single),
        FirstUploadWindowOutcome::OversizedWaiting
    );
    assert_eq!(
        bucket.spend(1000, 12 << 10, rate_b, burst_b, rate_c, burst_c, max_single),
        FirstUploadWindowOutcome::Admitted
    );
    // 4. After 500 ms (t=1500), bucket refills to full `burst_b` (2.4 MiB):
    //    8 MiB oversized single texture is ADMITTED by borrowing credit (never permanently starved
    //    even though small 12 KiB faces ran while it was waiting!).
    assert_eq!(
        bucket.spend(1500, 8 * MIB, rate_b, burst_b, rate_c, burst_c, max_single),
        FirstUploadWindowOutcome::Admitted
    );
    // 5. While in debt (-5.6 MiB), small visible faces (<= 64 KiB) can still draw from
    //    their bounded `small_reserve`, while larger medium textures (> 64 KiB) wait until
    //    main debt clears.
    assert_eq!(
        bucket.spend(1500, 12 << 10, rate_b, burst_b, rate_c, burst_c, max_single),
        FirstUploadWindowOutcome::Admitted
    );
    assert_eq!(
        bucket.spend(1500, 256 << 10, rate_b, burst_b, rate_c, burst_c, max_single),
        FirstUploadWindowOutcome::RefusedBytes
    );
    assert_eq!(
        bucket.spend(2800, 256 << 10, rate_b, burst_b, rate_c, burst_c, max_single),
        FirstUploadWindowOutcome::Admitted
    );
    // 6. 16 MiB & 32 MiB single textures also succeed once refilled to full burst,
    //    AND a 32 MiB debt fully clears after 10 s idle (no 5 s refill clamp on debt, `P1-13`)!
    assert_eq!(
        bucket.spend(4000, 16 * MIB, rate_b, burst_b, rate_c, burst_c, max_single),
        FirstUploadWindowOutcome::Admitted
    );
    assert_eq!(
        bucket.spend(9000, 32 * MIB, rate_b, burst_b, rate_c, burst_c, max_single),
        FirstUploadWindowOutcome::Admitted
    );
    // 10 s idle after 32 MiB borrow at 4.8 MiB/s (+48 MiB) must clear debt back to full burst.
    assert_eq!(
        bucket.spend(19_000, 2 * MIB, rate_b, burst_b, rate_c, burst_c, max_single),
        FirstUploadWindowOutcome::Admitted
    );

    // 7. Exact remainder accumulation (`P1-13`): 1 ms ticks over 5 s at 102.4/s
    //    must admit exact `512` (zero rounding drift to 510).
    let mut b_rem = FirstUploadBucket::new();
    // Drain initial burst (51) at t=0.
    for _ in 0..51 {
        assert_eq!(
            b_rem.spend(0, 1024, rate_b, burst_b, 102_400, 51, max_single),
            FirstUploadWindowOutcome::Admitted
        );
    }
    let mut admitted_5s = 0u32;
    for t in 1..=5_000u64 {
        while b_rem.spend(t, 1024, rate_b, burst_b, 102_400, 51, max_single)
            == FirstUploadWindowOutcome::Admitted
        {
            admitted_5s += 1;
        }
    }
    assert_eq!(admitted_5s, 512, "exact remainder accumulation must yield 512 over 5 s");

    // 8. `oversized_pending` TTL expiry (`P1-13`): if an oversized texture
    //    vanishes, `oversized_pending` clears after 2,000 ms so >64 KiB
    //    ordinary uploads are never blocked permanently.
    let mut b_ttl = FirstUploadBucket::new();
    assert_eq!(
        b_ttl.spend(1000, MIB, rate_b, burst_b, rate_c, burst_c, max_single),
        FirstUploadWindowOutcome::Admitted
    );
    assert_eq!(
        b_ttl.spend(1000, 8 * MIB, rate_b, burst_b, rate_c, burst_c, max_single),
        FirstUploadWindowOutcome::OversizedWaiting
    );
    // Within 2,000 ms TTL, medium >64 KiB texture is held so oversized can refill.
    assert_eq!(
        b_ttl.spend(2999, 256 << 10, rate_b, burst_b, rate_c, burst_c, max_single),
        FirstUploadWindowOutcome::RefusedBytes
    );
    // At exact 2,000 ms TTL boundary (t=3000 == 1000+2000), oversized_pending auto-expires.
    assert_eq!(
        b_ttl.spend(3000, 256 << 10, rate_b, burst_b, rate_c, burst_c, max_single),
        FirstUploadWindowOutcome::Admitted
    );

    // 9. Strict `<= 100%` total byte rate (`75% main + 25% small` with overflow
    //    back to `main`, `P1-13`): continuous mixed small + medium traffic over
    //    10 s must never exceed `rate_b * 10` (never 125%).
    let mut b_rate = FirstUploadBucket::new();
    // Drain initial burst + small_reserve at t=0.
    while b_rate.spend(0, 256 << 10, rate_b, burst_b, 1_000_000, 1000, max_single)
        == FirstUploadWindowOutcome::Admitted
    {}
    while b_rate.spend(0, 64 << 10, rate_b, burst_b, 1_000_000, 1000, max_single)
        == FirstUploadWindowOutcome::Admitted
    {}
    let mut total_bytes_10s = 0u64;
    for step in 1..=100u64 {
        let t = step * 100;
        while b_rate.spend(t, 64 << 10, rate_b, burst_b, 1_000_000, 1000, max_single)
            == FirstUploadWindowOutcome::Admitted
        {
            total_bytes_10s += 64 << 10;
        }
        while b_rate.spend(t, 256 << 10, rate_b, burst_b, 1_000_000, 1000, max_single)
            == FirstUploadWindowOutcome::Admitted
        {
            total_bytes_10s += 256 << 10;
        }
    }
    assert!(
        total_bytes_10s <= rate_b * 10,
        "total admitted bytes {total_bytes_10s} must stay <= 100% of 10 s budget {}",
        rate_b * 10
    );
    assert!(
        total_bytes_10s >= (rate_b * 10) - (512 << 10),
        "total admitted bytes {total_bytes_10s} should utilize ~100% of 10 s budget {} (overflow back to main)",
        rate_b * 10
    );
}

#[test]
fn w1_host_ram_zone_red_blocks_reuse_lane_and_shared_spill_scales_by_budget() {
    const MIB: u64 = 1 << 20;
    const GIB: u64 = 1 << 30;
    // Hard crisis -> Red (`ReuseLaneMode::Off`):
    // - None physical RAM fails closed (`P1-11`)
    // - < 768 MiB physical RAM
    // - critical_commit or upload_refused
    // - soft dip (768 MiB..4 GiB) with < 8 GiB available commit
    assert_eq!(host_ram_zone_for(None, Some(60 * GIB), false, false), HostRamZone::Red);
    assert_eq!(host_ram_zone_for(Some(500 * MIB), Some(60 * GIB), false, false), HostRamZone::Red);
    assert_eq!(host_ram_zone_for(Some(768 * MIB - 1), Some(60 * GIB), false, false), HostRamZone::Red);
    assert_eq!(host_ram_zone_for(Some(1200 * MIB), Some(4 * GIB), false, false), HostRamZone::Red);
    assert_eq!(host_ram_zone_for(Some(1200 * MIB), None, false, false), HostRamZone::Red);
    assert_eq!(host_ram_zone_for(Some(12 * GIB), Some(60 * GIB), true, false), HostRamZone::Red);
    assert_eq!(host_ram_zone_for(Some(12 * GIB), Some(60 * GIB), false, true), HostRamZone::Red);

    // OS file-cache soft dip (768 MiB..4 GiB phys + >= 8 GiB commit, no hard crisis) -> Yellow (Conservative reuse).
    assert_eq!(host_ram_zone_for(Some(768 * MIB), Some(8 * GIB), false, false), HostRamZone::Yellow);
    assert_eq!(host_ram_zone_for(Some(1200 * MIB), Some(60 * GIB), false, false), HostRamZone::Yellow);
    assert_eq!(host_ram_zone_for(Some(3 * GIB), Some(60 * GIB), false, false), HostRamZone::Yellow);

    // Healthy (>= 4 GiB phys, no hard crisis) -> Green (Full reuse).
    assert_eq!(host_ram_zone_for(Some(4 * GIB), Some(60 * GIB), false, false), HostRamZone::Green);

    // Proportional shared_spill_line: < 10 GiB -> 1800 MiB; 16 GiB -> 4096 MiB; 12 GiB -> 3072 MiB.
    assert_eq!(shared_spill_line(8 * GIB), 1800 * MIB);
    assert_eq!(shared_spill_line(12 * GIB), 3072 * MIB);
    assert_eq!(shared_spill_line(16 * GIB), 4096 * MIB);
    assert_eq!(shared_spill_line(32 * GIB), 4096 * MIB);

    // Reuse lane modes: Red -> Off; Yellow (soft dip + 60 GiB commit) -> Conservative; Green -> Full.
    let mem_ok = Some([22 * GIB, 19 * GIB, 16 * GIB, 2200 * MIB]);
    assert_eq!(reuse_lane_mode_for(HostRamZone::Red, mem_ok), ReuseLaneMode::Off);
    assert_eq!(reuse_lane_mode_for(HostRamZone::Yellow, mem_ok), ReuseLaneMode::Conservative);
    assert_eq!(reuse_lane_mode_for(HostRamZone::Green, mem_ok), ReuseLaneMode::Full);
    // True shared spill (>= 4096 MiB on 16 GiB shared budget) blocks reuse lane even when Green/Yellow.
    let mem_spill = Some([22 * GIB, 19 * GIB, 16 * GIB, 4096 * MIB]);
    assert_eq!(reuse_lane_mode_for(HostRamZone::Green, mem_spill), ReuseLaneMode::Off);
    assert_eq!(reuse_lane_mode_for(HostRamZone::Yellow, mem_spill), ReuseLaneMode::Off);
}

#[test]
fn w1_first_upload_retry_frames_distinguishes_all_refusal_reasons() {
    let most = 256;
    let took_ms = 25; // 40 FPS
    assert_eq!(
        super::heap_textures::first_upload_retry_frames(FirstUploadDecision::NotVisible, most, took_ms, false),
        most
    );
    assert_eq!(
        super::heap_textures::first_upload_retry_frames(
            FirstUploadDecision::RoomRefused(crate::resource::FirstUpload::FilledCeiling),
            most,
            took_ms,
            false,
        ),
        most
    );
    assert_eq!(
        super::heap_textures::first_upload_retry_frames(FirstUploadDecision::WindowRefusedBytes, most, took_ms, false),
        20
    );
    assert_eq!(
        super::heap_textures::first_upload_retry_frames(FirstUploadDecision::WindowRefusedCount, most, took_ms, false),
        20
    );
    assert_eq!(
        super::heap_textures::first_upload_retry_frames(FirstUploadDecision::OversizedWaiting, most, took_ms, false),
        40
    );
    // Non-critical commit (`!critical_commit`): 500 ms backoff (20 frames at 40 FPS).
    assert_eq!(
        super::heap_textures::first_upload_retry_frames(FirstUploadDecision::HostPressureRefused, most, took_ms, false),
        20
    );
    // Hard critical commit (`critical_commit`): 1,500 ms backoff (60 frames at 40 FPS).
    assert_eq!(
        super::heap_textures::first_upload_retry_frames(FirstUploadDecision::HostPressureRefused, most, took_ms, true),
        60
    );
}
