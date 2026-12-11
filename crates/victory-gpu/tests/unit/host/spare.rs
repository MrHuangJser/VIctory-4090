use super::{Spare, make_or_free_and_retry};

/// Refused for want of memory, a buffer is asked again once memory was
/// given back; not when none was, nor after another refusal (#944).
#[test]
fn an_out_of_memory_refusal_is_tried_again_once_memory_is_given_back() {
    use std::cell::Cell;
    use windows::Win32::Foundation::{E_INVALIDARG, E_OUTOFMEMORY};
    use windows::core::{Error, HRESULT};
    let tries = Cell::new(0);
    // Refused, then made once 4 MiB went.
    let refused_once = || {
        tries.set(tries.get() + 1);
        if tries.get() == 1 { Err(Error::from(E_OUTOFMEMORY)) } else { Ok(7) }
    };
    let (made, freed) = make_or_free_and_retry(refused_once, || 4 << 20);
    assert_eq!((made.ok(), freed, tries.get()), (Some(7), 4 << 20, 2));
    // Refused, with nothing to give back: tried once.
    let refused = |code: HRESULT| {
        tries.set(tries.get() + 1);
        Err::<u32, _>(Error::from(code))
    };
    tries.set(0);
    let (made, freed) = make_or_free_and_retry(|| refused(E_OUTOFMEMORY), || 0);
    assert_eq!((made.map_err(|e| e.code()), freed, tries.get()), (Err(E_OUTOFMEMORY), 0, 1));
    // Another refusal: nothing is freed for it, and it is tried once.
    let asked_to_free = Cell::new(false);
    tries.set(0);
    let (made, freed) = make_or_free_and_retry(
        || refused(E_INVALIDARG),
        || {
            asked_to_free.set(true);
            1
        },
    );
    assert_eq!((made.map_err(|e| e.code()), freed, tries.get()), (Err(E_INVALIDARG), 0, 1));
    assert!(!asked_to_free.get());
}

fn legacy<T>(pool: &mut super::Spare<T>, most: u64) -> Vec<(T, u64)> {
    let mut out = Vec::new();
    while pool.bytes > most {
        let entry = pool.kept.remove(0);
        pool.bytes -= entry.1;
        out.push(entry);
    }
    pool.low = pool.low.min(pool.bytes);
    out
}

#[test]
fn pressure_trim_preserves_eviction_order_and_low_watermark() {
    for n in 0..24 {
        for most in 0..80 {
            let make = || {
                let mut p = super::Spare::new();
                for i in 0..n { p.give(i, 1 << (i % 4), u64::MAX); }
                p.low = p.bytes / 2;
                p
            };
            let (mut a, mut b) = (make(), make());
            assert_eq!(legacy(&mut a, most), b.trim_to(most));
            assert_eq!((a.bytes, a.low, a.kept), (b.bytes, b.low, b.kept));
        }
    }
}

#[test]
#[ignore = "timing comparison of pressure-sweep bookkeeping, not driver release"]
fn time_pressure_sweep() {
    for n in [64, 1024, 8192] {
        for most in [0, (n/4) << 16] {
            for optimized in [false, true] {
                let mut timings = Vec::new();
                for _ in 0..17 {
                    let mut p = super::Spare::new();
                    for i in 0..n { p.give([i;2], 1<<16, u64::MAX); }
                    let now = std::time::Instant::now();
                    let freed = if optimized {p.trim_to(most)} else {legacy(&mut p,most)};
                    std::hint::black_box((&freed,&p));
                    timings.push(now.elapsed().as_nanos());
                }
                timings.sort_unstable();
                eprintln!("n={n} keep={most} optimized={optimized} median_ns={}", timings[8]);
            }
        }
    }
}


/// Kept things come back by size, the last given first, and nothing is
/// kept past the limit.
#[test]
fn kept_things_come_back_by_size_within_the_limit() {
    let mut spare: Spare<u32> = Spare::new();
    assert_eq!(spare.take(4), None);
    assert_eq!(spare.give(1, 4, 10), None);
    assert_eq!(spare.give(2, 1, 10), None);
    assert_eq!(spare.give(3, 4, 10), None);
    assert_eq!(spare.bytes, 9);
    // Past the limit: handed back, nothing changes.
    assert_eq!(spare.give(4, 4, 10), Some(4));
    assert_eq!(spare.bytes, 9);
    assert_eq!(spare.take(2), None, "no thing of that size");
    assert_eq!(spare.take(4), Some(3));
    assert_eq!(spare.take(4), Some(1));
    assert_eq!(spare.take(4), None);
    assert_eq!(spare.take(1), Some(2));
    assert_eq!(spare.bytes, 0);
    assert!(spare.kept.is_empty());
}

/// A trim frees only what stayed kept through the whole window since the
/// last one (memory stack by skornuta, skornuta/victory-memory-stack
/// 57fb136, GPL-3.0).
#[test]
fn a_trim_frees_only_what_was_never_asked_for_since_the_last() {
    let mut spare: Spare<u32> = Spare::new();
    for (thing, size) in [(1, 4), (2, 4), (3, 4)] {
        assert_eq!(spare.give(thing, size, 100), None);
    }
    // The first trim knows no window yet: nothing goes.
    assert!(spare.trim().is_empty());
    assert_eq!(spare.bytes, 12);
    // One taken and given back: 8 bytes stayed kept all the while.
    assert_eq!(spare.take(4), Some(3));
    assert_eq!(spare.give(3, 4, 100), None);
    let gone = spare.trim();
    assert_eq!(gone.iter().map(|g| g.1).sum::<u64>(), 8);
    assert_eq!(gone.iter().map(|g| g.0).collect::<Vec<_>>(), vec![1, 2], "the oldest go");
    assert_eq!(spare.bytes, 4);
    assert_eq!(spare.take(4), Some(3));
}

/// A list's small first chunk takes a kept 4 MiB one of the same memory
/// when none of its own size is kept (`VICTORY_SCRATCH_ANY_SIZE`), and
/// says so by its size; a kept small one comes first, other sizes take
/// only their own, and a chunk of the other memory is never taken.
#[test]
fn a_small_first_chunk_takes_a_kept_4_mib_one() {
    use super::{SCRATCH_CHUNK, SCRATCH_FIRST, take_kept};
    let any = |_: &u32| true;
    let mut spare: Spare<u32> = Spare::new();
    assert_eq!(spare.give(1, SCRATCH_CHUNK, u64::MAX), None);
    assert_eq!(take_kept(&mut spare, SCRATCH_FIRST, false, any), None, "switched off: its own size only");
    assert_eq!(take_kept(&mut spare, 8 << 20, true, any), None, "only the small first chunk");
    assert_eq!(take_kept(&mut spare, SCRATCH_FIRST, true, |&c| c != 1), None, "not a chunk of the other memory");
    assert_eq!(take_kept(&mut spare, SCRATCH_FIRST, true, any), Some((1, SCRATCH_CHUNK)));
    assert_eq!(spare.bytes, 0);
    // A kept small one is taken before a 4 MiB one.
    assert_eq!(spare.give(2, SCRATCH_CHUNK, u64::MAX), None);
    assert_eq!(spare.give(3, SCRATCH_FIRST, u64::MAX), None);
    assert_eq!(take_kept(&mut spare, SCRATCH_FIRST, true, any), Some((3, SCRATCH_FIRST)));
    assert_eq!(take_kept(&mut spare, SCRATCH_CHUNK, true, any), Some((2, SCRATCH_CHUNK)));
    assert_eq!(take_kept(&mut spare, SCRATCH_FIRST, true, any), None);
}

#[test]
fn pressure_trim_thresholds_avoid_thrashing_on_32gib_while_protecting_small_hosts() {
    use super::pool::{SPARE_FLOOR_HIGH, spare_trim_to_phys};
    use super::{
        SPARE_FLOOR, SPARE_FLOOR_WARM, SPARE_MOST, keeps_under_pressure_for, spare_trim_to_for,
    };
    const GIB: u64 = 1 << 30;
    // 32+ GiB hosts keep full SPARE_MOST while >= 3.5 GiB physical RAM is free and commit is non-critical.
    assert!(keeps_under_pressure_for(false, 4 * GIB, false));
    assert!(keeps_under_pressure_for(false, 3584 << 20, false));
    assert!(!keeps_under_pressure_for(false, 2 * GIB, false));
    assert!(!keeps_under_pressure_for(false, GIB, false));
    assert!(!keeps_under_pressure_for(false, 10 * GIB, true));
    // < 24 GiB hosts keep the strict 8 GiB gate.
    assert!(!keeps_under_pressure_for(true, 4 * GIB, false));
    assert!(keeps_under_pressure_for(true, 8 * GIB, false));

    // Trim targets: critical -> 0; keeps -> SPARE_MOST; low non-critical -> 64 MiB (>=3GiB) / 32 MiB (2..3GiB) / 16 MiB (1.25..2GiB or 16G) / 0 (<1.25GiB).
    assert_eq!(spare_trim_to_for(true, true, false), 0);
    assert_eq!(spare_trim_to_for(true, false, false), SPARE_MOST);
    assert_eq!(spare_trim_to_for(false, false, false), SPARE_FLOOR_WARM);
    assert_eq!(spare_trim_to_for(false, false, true), SPARE_FLOOR);
    assert_eq!(spare_trim_to_phys(false, false, false, 3 * GIB), SPARE_FLOOR_HIGH);
    assert_eq!(spare_trim_to_phys(false, false, false, 2560 << 20), SPARE_FLOOR_WARM);
    assert_eq!(spare_trim_to_phys(false, false, false, 1536 << 20), SPARE_FLOOR);
    assert_eq!(spare_trim_to_phys(false, false, false, GIB), 0);
}

#[test]
fn dxgi_budget_log_throttle_logs_immediately_then_coalesces_within_cooldown() {
    use std::sync::atomic::AtomicU64;
    use super::{BUDGET_LOG_COOLDOWN_MS, BUDGET_LOG_NEVER, budget_change_should_log};

    let last = AtomicU64::new(BUDGET_LOG_NEVER);
    let suppressed = AtomicU64::new(0);

    // First jump logs immediately even at t = 0 ms, with 0 suppressed.
    assert_eq!(budget_change_should_log(&last, &suppressed, 0, BUDGET_LOG_COOLDOWN_MS), Some(0));
    // Jumps inside the 5s cooldown are suppressed and counted.
    assert_eq!(budget_change_should_log(&last, &suppressed, 1_000, BUDGET_LOG_COOLDOWN_MS), None);
    assert_eq!(budget_change_should_log(&last, &suppressed, 4_999, BUDGET_LOG_COOLDOWN_MS), None);
    // At t = 5000 ms the cooldown expires, logging once and reporting the 2 suppressed jumps.
    assert_eq!(budget_change_should_log(&last, &suppressed, 5_000, BUDGET_LOG_COOLDOWN_MS), Some(2));
    // Counter was reset; next immediate jump is suppressed again.
    assert_eq!(budget_change_should_log(&last, &suppressed, 5_001, BUDGET_LOG_COOLDOWN_MS), None);
    assert_eq!(budget_change_should_log(&last, &suppressed, 10_000, BUDGET_LOG_COOLDOWN_MS), Some(1));
}

#[test]
fn spare_pool_floors_keep_both_pools_independent_under_soft_pressure() {
    use super::pool::{SPARE_FLOOR_HIGH, SPARE_FLOOR_WARM, spare_pool_floors};
    use super::{SPARE_FLOOR, Spare};
    const GIB: u64 = 1 << 30;

    assert_eq!(spare_pool_floors(true, false, false, 4 * GIB), [SPARE_FLOOR_HIGH, SPARE_FLOOR_HIGH]);
    assert_eq!(spare_pool_floors(false, false, false, 3 * GIB), [SPARE_FLOOR_HIGH, SPARE_FLOOR_HIGH]);
    assert_eq!(spare_pool_floors(false, false, false, 2560 << 20), [SPARE_FLOOR_WARM, SPARE_FLOOR_WARM]);
    assert_eq!(spare_pool_floors(false, false, false, 1536 << 20), [SPARE_FLOOR, SPARE_FLOOR]);
    assert_eq!(spare_pool_floors(false, false, true, 4 * GIB), [SPARE_FLOOR, SPARE_FLOOR]);
    assert_eq!(spare_pool_floors(false, false, false, GIB), [0, 0]);
    assert_eq!(spare_pool_floors(true, true, false, 4 * GIB), [0, 0]);
    assert_eq!(spare_pool_floors(false, true, true, 4 * GIB), [0, 0]);

    // Simulate SPARE_SHARED holding 64 MiB and SPARE holding 64 MiB (16 x 4 MiB each).
    // Independent 4-tier floors step down 64 MiB (>=3 GiB) -> 32 MiB (2..3 GiB) -> 16 MiB (1.25..2 GiB) -> 0 (<1.25 GiB).
    let mut shared: Spare<u32> = Spare::new();
    let mut upload: Spare<u32> = Spare::new();
    for i in 0..16 {
        assert_eq!(shared.give(i, 4 << 20, u64::MAX), None);
        assert_eq!(upload.give(100 + i, 4 << 20, u64::MAX), None);
    }
    let [f_shared, f_upload] = spare_pool_floors(false, false, false, 3 * GIB);
    assert!(shared.trim_to(f_shared).is_empty());
    assert!(upload.trim_to(f_upload).is_empty());
    assert_eq!(shared.bytes, SPARE_FLOOR_HIGH);
    assert_eq!(upload.bytes, SPARE_FLOOR_HIGH);

    let [f_shared_warm, f_upload_warm] = spare_pool_floors(false, false, false, 2560 << 20);
    assert_eq!(shared.trim_to(f_shared_warm).len(), 8);
    assert_eq!(upload.trim_to(f_upload_warm).len(), 8);
    assert_eq!(shared.bytes, SPARE_FLOOR_WARM);
    assert_eq!(upload.bytes, SPARE_FLOOR_WARM);

    let [f_shared_low, f_upload_low] = spare_pool_floors(false, false, false, 1536 << 20);
    assert_eq!(shared.trim_to(f_shared_low).len(), 4);
    assert_eq!(upload.trim_to(f_upload_low).len(), 4);
    assert_eq!(shared.bytes, SPARE_FLOOR);
    assert_eq!(upload.bytes, SPARE_FLOOR);

    let [f_shared_crit, f_upload_crit] = spare_pool_floors(false, false, false, GIB);
    assert_eq!(shared.trim_to(f_shared_crit).len(), 4);
    assert_eq!(upload.trim_to(f_upload_crit).len(), 4);
    assert_eq!(shared.bytes, 0);
    assert_eq!(upload.bytes, 0);
}

#[test]
fn allocator_peak_threshold_avoids_gameplay_thrash_while_catching_anomalies() {
    use crate::host::{ALLOCATOR_PEAK_CMDS, allocator_peak_exceeded};

    const _: () = assert!(ALLOCATOR_PEAK_CMDS == 8_192);
    assert!(!allocator_peak_exceeded(0, 2_048));
    assert!(!allocator_peak_exceeded(0, 8_000));
    assert!(!allocator_peak_exceeded(1_000, 1_000 + ALLOCATOR_PEAK_CMDS));
    assert!(allocator_peak_exceeded(1_000, 1_000 + ALLOCATOR_PEAK_CMDS + 1));
}

#[test]
fn relay_copy_coalescing_merges_contiguous_spans_and_preserves_byte_layout() {
    use crate::host::for_each_coalesced_relay_copy;

    // (buf_id, lo, hi, at)
    let pieces: Vec<(usize, usize, usize, u64)> = vec![
        // 4 contiguous 64 KiB pieces on buf 1 -> 1 merged 256 KiB copy
        (1, 0, 64, 0),
        (1, 64, 128, 64),
        (1, 128, 192, 128),
        (1, 192, 256, 192),
        // Source gap on same buf 1 -> must NOT merge
        (1, 320, 384, 256),
        // Contiguous after source gap -> merges with (320..384)
        (1, 384, 448, 320),
        // Different buffer -> must NOT merge
        (2, 0, 64, 384),
        // Destination gap on buf 2 -> must NOT merge
        (2, 64, 128, 512),
        // Out-of-order source offset -> must NOT merge
        (2, 0, 64, 576),
    ];

    let mut merged = Vec::new();
    for_each_coalesced_relay_copy(
        &pieces,
        |&(buf, lo, hi, at)| (buf, lo, hi, at),
        |idx, lo, hi, at| merged.push((pieces[idx].0, lo, hi, at)),
    );
    assert_eq!(
        merged,
        vec![
            (1, 0, 256, 0),
            (1, 320, 448, 256),
            (2, 0, 64, 384),
            (2, 64, 128, 512),
            (2, 0, 64, 576),
        ]
    );

    // Verify bit-identical destination layout across uncoalesced vs coalesced copies.
    let src1: Vec<u8> = (0usize..512).map(|i| (i.wrapping_mul(37) ^ 0xA5) as u8).collect();
    let src2: Vec<u8> = (0usize..256).map(|i| (i.wrapping_mul(53) ^ 0x5A) as u8).collect();
    let mut dst_base = vec![0xCCu8; 640];
    let mut dst_opt = vec![0xCCu8; 640];
    for &(buf, lo, hi, at) in &pieces {
        let src = if buf == 1 { &src1 } else { &src2 };
        dst_base[at as usize..at as usize + (hi - lo)].copy_from_slice(&src[lo..hi]);
    }
    for &(buf, lo, hi, at) in &merged {
        let src = if buf == 1 { &src1 } else { &src2 };
        dst_opt[at as usize..at as usize + (hi - lo)].copy_from_slice(&src[lo..hi]);
    }
    assert_eq!(dst_base, dst_opt, "coalesced relay copies must produce bit-identical destination bytes");

    // Empty input emits nothing.
    let mut empty_count = 0usize;
    for_each_coalesced_relay_copy::<(usize, usize, usize, u64), usize>(
        &[],
        |&x| x,
        |_, _, _, _| empty_count += 1,
    );
    assert_eq!(empty_count, 0);
}

/// Realistic `--release` pre-screen for Wave 5B `relay_card_back` readback
/// `CopyBufferRegion` coalescing (`~530` 64 KiB pieces/frame across ~22 shadows
/// -> `~110` coalesced `CopyBufferRegion` calls/frame on a real D3D12 COPY list).
#[cfg(windows)]
#[test]
#[ignore = "perf-screen"]
fn perf_screen_relay_copy_coalesce() {
    use std::hint::black_box;
    use std::time::Instant;
    use windows::Win32::Graphics::Direct3D12::*;
    use crate::host::for_each_coalesced_relay_copy;

    const WARMUP: usize = 5;
    const SAMPLES: usize = 25;
    const PIECE_BYTES: usize = 64 << 10;
    const SHADOWS: usize = 22;

    // Realistic gameplay pattern matching wave4-nsys.sqlite (~530 pieces/f across 22 shadows,
    // avg ~4.8 contiguous 64 KiB pieces per run -> ~110 runs).
    let mut pieces: Vec<(usize, usize, usize, u64)> = Vec::with_capacity(530);
    let mut total = 0u64;
    for s in 0..SHADOWS {
        for r in 0..5 {
            let run_len = match (s + r) % 4 {
                0 => 6,
                1 => 5,
                _ => 4,
            };
            let base_off = r * 8 * PIECE_BYTES;
            for p in 0..run_len {
                let lo = base_off + p * PIECE_BYTES;
                let hi = lo + PIECE_BYTES;
                pieces.push((s, lo, hi, total));
                total += PIECE_BYTES as u64;
            }
        }
    }
    let raw_count = pieces.len();
    let mut coalesced_count = 0usize;
    for_each_coalesced_relay_copy(
        &pieces,
        |&(s, lo, hi, at)| (s, lo, hi, at),
        |_, _, _, _| coalesced_count += 1,
    );
    assert!(raw_count >= 500 && coalesced_count <= 120);

    let Some(host) = crate::host::host() else {
        println!("[perf-screen] relay_copy_coalesce (no GPU): copies {raw_count} -> {coalesced_count}");
        return;
    };

    // Create a real D3D12 COPY command allocator/list and source/dest buffers to measure real CopyBufferRegion cost.
    // SAFETY: valid host device and COPY allocator/list descriptors.
    let (alloc, list): (ID3D12CommandAllocator, ID3D12GraphicsCommandList) = unsafe {
        let a: ID3D12CommandAllocator = host.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COPY).unwrap();
        let l: ID3D12GraphicsCommandList =
            host.device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COPY, &a, None).unwrap();
        l.Close().unwrap();
        (a, l)
    };
    let make_buf = |heap_type: D3D12_HEAP_TYPE, state: D3D12_RESOURCE_STATES, width: u64| -> ID3D12Resource {
        let props = D3D12_HEAP_PROPERTIES { Type: heap_type, ..Default::default() };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: width,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let mut res: Option<ID3D12Resource> = None;
        // SAFETY: valid device and buffer desc.
        unsafe {
            host.device
                .CreateCommittedResource(&props, D3D12_HEAP_FLAG_NONE, &desc, state, None, &mut res)
                .unwrap();
        }
        res.unwrap()
    };
    let src_width = (40 * PIECE_BYTES) as u64;
    let srcs: Vec<ID3D12Resource> = (0..SHADOWS)
        .map(|_| make_buf(D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_STATE_COMMON, src_width))
        .collect();
    let dst = make_buf(D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_STATE_COPY_DEST, total);

    let mut base_s = Vec::with_capacity(SAMPLES);
    let mut opt_s = Vec::with_capacity(SAMPLES);
    for iter in 0..(WARMUP + SAMPLES) {
        // Baseline: uncoalesced CopyBufferRegion per 64 KiB piece
        // SAFETY: allocator/list are idle and never submitted to a queue.
        unsafe {
            alloc.Reset().unwrap();
            list.Reset(&alloc, None).unwrap();
        }
        let t0 = Instant::now();
        for &(s, lo, hi, at) in black_box(&pieces) {
            // SAFETY: valid open COPY list and in-bounds buffer ranges.
            unsafe {
                list.CopyBufferRegion(&dst, at, &srcs[s], lo as u64, (hi - lo) as u64);
            }
        }
        let base_ns = t0.elapsed().as_nanos() as f64;
        // SAFETY: open list.
        unsafe { list.Close().unwrap() };

        // Candidate: coalesced CopyBufferRegion via for_each_coalesced_relay_copy
        // SAFETY: allocator/list are idle and never submitted to a queue.
        unsafe {
            alloc.Reset().unwrap();
            list.Reset(&alloc, None).unwrap();
        }
        let t1 = Instant::now();
        for_each_coalesced_relay_copy(
            black_box(&pieces),
            |&(s, lo, hi, at)| (s, lo, hi, at),
            |idx, lo, hi, at| {
                let s = pieces[idx].0;
                // SAFETY: valid open COPY list and in-bounds contiguous buffer ranges.
                unsafe {
                    list.CopyBufferRegion(&dst, at, &srcs[s], lo as u64, (hi - lo) as u64);
                }
            },
        );
        let opt_ns = t1.elapsed().as_nanos() as f64;
        // SAFETY: open list.
        unsafe { list.Close().unwrap() };

        if iter >= WARMUP {
            base_s.push(base_ns);
            opt_s.push(opt_ns);
        }
    }

    let stats = |mut s: Vec<f64>| -> (f64, f64, f64) {
        s.sort_by(|a, b| a.total_cmp(b));
        (s[s.len() / 2], s[(s.len() * 95) / 100], s[(s.len() * 3) / 4] - s[s.len() / 4])
    };
    let (bm, bp, bi) = stats(base_s);
    let (om, op, oi) = stats(opt_s);
    assert!(om < bm, "coalesced relay CopyBufferRegion must beat uncoalesced baseline");
    println!(
        "[perf-screen] relay_copy_coalesce({raw_count} -> {coalesced_count} CopyBufferRegion, -{:.1}%): base med={:.1}us p95={:.1}us iqr={:.1}us -> opt med={:.1}us p95={:.1}us iqr={:.1}us ({:.2}x faster)",
        (1.0 - coalesced_count as f64 / raw_count as f64) * 100.0,
        bm / 1e3, bp / 1e3, bi / 1e3,
        om / 1e3, op / 1e3, oi / 1e3,
        bm / om.max(1.0),
    );
}

#[cfg(windows)]
#[test]
fn upload_at_suballocates_512b_aligned_slices_without_overlap() {
    use windows::core::Interface;

    let Some(host) = crate::host::host() else {
        return;
    };
    let hl = host.new_list().expect("host list");
    let sizes = [1024u64, 17 * 1024 + 13, 64 * 1024, 192 * 1024, crate::host::UPLOAD_SUBALLOC_MAX];
    let mut spans: Vec<(usize, u64, u64)> = Vec::new();
    for &sz in &sizes {
        let (buf, off, ptr) = hl.upload_at(host, sz, 512).expect("upload_at");
        assert_eq!(off % 512, 0, "CopyTextureRegion requires 512B alignment");
        assert!(!ptr.is_null());
        let key = buf.as_raw() as usize;
        for &(pk, po, pe) in &spans {
            if pk == key {
                assert!(off >= pe || off + sz <= po, "overlapping suballocations in same chunk");
            }
        }
        spans.push((key, off, off + sz));
    }
    // > UPLOAD_SUBALLOC_MAX falls back to dedicated upload buffer at offset 0.
    let (_big_buf, big_off, big_ptr) = hl
        .upload_at(host, crate::host::UPLOAD_SUBALLOC_MAX + 4096, 512)
        .expect("large upload_at");
    assert_eq!(big_off, 0);
    assert!(!big_ptr.is_null());
    hl.close();
}

/// Wave 8 B4 `--release` real-GPU A/B pre-screen: compares dedicated
/// `CreateCommittedResource` + `Map()` (on `UPLOAD_SPARE` miss) vs `HostList::upload_at`
/// suballocation out of the list's persistent 4 MiB scratch chunk for 16 small
/// texture uploads (`16..128 KiB`).
#[cfg(windows)]
#[test]
#[ignore = "perf-screen"]
fn perf_screen_wave8_upload_suballoc() {
    use std::hint::black_box;
    use std::time::Instant;

    let Some(host) = crate::host::host() else {
        println!("[perf-screen] wave8_upload_suballoc (no GPU)");
        return;
    };

    const WARMUP: usize = 5;
    const SAMPLES: usize = 25;
    let sizes: [u64; 16] = [
        16 << 10, 32 << 10, 48 << 10, 64 << 10, 16 << 10, 96 << 10, 32 << 10, 128 << 10,
        24 << 10, 64 << 10, 48 << 10, 16 << 10, 80 << 10, 32 << 10, 64 << 10, 128 << 10,
    ];

    let hl = host.new_list().expect("host list");
    // Prime the list's persistent scratch chunk once (steady state).
    let _ = hl.upload_at(host, 4096, 512).expect("prime");
    hl.close();

    let mut base_s = Vec::with_capacity(SAMPLES);
    let mut opt_s = Vec::with_capacity(SAMPLES);

    for iter in 0..(WARMUP + SAMPLES) {
        // Baseline: WDDM CreateCommittedResource + Map() on upload pool miss (16 small buffers)
        let t0 = Instant::now();
        let mut bufs = Vec::with_capacity(sizes.len());
        for &sz in black_box(&sizes) {
            let (b, p) = host.upload_buffer_own(sz.max(64 << 10).next_power_of_two()).expect("own upload");
            black_box(p);
            bufs.push(b);
        }
        let base_ns = t0.elapsed().as_nanos() as f64;
        drop(bufs);

        // Candidate: HostList::upload_at suballocation out of persistent scratch chunk (0 WDDM Map calls)
        hl.reset();
        let t1 = Instant::now();
        let mut off_sum = 0u64;
        for &sz in black_box(&sizes) {
            let (b, off, p) = hl.upload_at(host, sz, 512).expect("suballoc");
            off_sum += off;
            black_box((&b, p));
        }
        let opt_ns = t1.elapsed().as_nanos() as f64;
        black_box(off_sum);
        hl.close();

        if iter >= WARMUP {
            base_s.push(base_ns);
            opt_s.push(opt_ns);
        }
    }

    let stats = |mut s: Vec<f64>| -> (f64, f64, f64) {
        s.sort_by(|a, b| a.total_cmp(b));
        (s[s.len() / 2], s[(s.len() * 95) / 100], s[(s.len() * 3) / 4] - s[s.len() / 4])
    };
    let (bm, bp, bi) = stats(base_s);
    let (om, op, oi) = stats(opt_s);
    assert!(om < bm, "upload_at suballocation must beat CreateCommittedResource+Map");
    println!(
        "[perf-screen] wave8_upload_suballoc(16x 16..128KiB): base(Create+Map) med={:.3}ms p95={:.3}ms iqr={:.3}ms -> opt(upload_at) med={:.3}ms p95={:.3}ms iqr={:.3}ms ({:.1}x faster, -{:.1}%)",
        bm / 1e6, bp / 1e6, bi / 1e6,
        om / 1e6, op / 1e6, oi / 1e6,
        bm / om.max(1.0),
        (1.0 - om / bm) * 100.0,
    );
}
