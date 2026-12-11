use super::*;

/// What size of buffer is cut from a block, and the piece it takes.
#[test]
fn buffers_up_to_four_mib_are_cut_at_multiples_of_64_kib() {
    assert_eq!(buffer_piece(0), Some(64 << 10));
    assert_eq!(buffer_piece(1), Some(64 << 10));
    assert_eq!(buffer_piece(64 << 10), Some(64 << 10));
    assert_eq!(buffer_piece((64 << 10) + 1), Some(128 << 10));
    assert_eq!(buffer_piece(BUFFER_MOST), Some(BUFFER_MOST));
    assert_eq!(buffer_piece(BUFFER_MOST + 1), None);
    assert_eq!(buffer_piece(64 << 20), None);
}

/// Upload and shared buffers cut from blocks: apart, mapped, all zeros
/// (also a piece used again after its rest), known as cut from a block,
/// and their pieces back in the pool once they go.
#[test]
fn buffers_cut_from_blocks_start_as_zeros_and_come_back() {
    let Some(host) = crate::host::host() else { return };
    if !buffers_on() {
        return;
    }
    for kind in [CpuBuffer::Upload, CpuBuffer::Shared] {
        let a = cpu_buffer(&host.device, kind, 1000).expect("a buffer");
        let b = cpu_buffer(&host.device, kind, 70_000).expect("a buffer");
        assert!(in_block(&a.0) && in_block(&b.0));
        // SAFETY: plain queries of live buffers.
        let (at_a, at_b) = unsafe { (a.0.GetGPUVirtualAddress(), b.0.GetGPUVirtualAddress()) };
        assert!(at_a.abs_diff(at_b) >= 1000, "{kind:?}: the buffers overlap");
        // SAFETY: the buffers' mappings.
        unsafe {
            assert!(std::slice::from_raw_parts(a.1, 1000).iter().all(|&x| x == 0));
            std::ptr::write_bytes(a.1, 0xab, 1000);
            std::ptr::write_bytes(b.1, 0xcd, 70_000);
        }
        drop((a, b));
        // Past the rest, the same pieces are cut again, and zeroed.
        std::thread::sleep(std::time::Duration::from_millis(REST + 100));
        let mut again = Vec::new();
        for _ in 0..4 {
            let c = cpu_buffer(&host.device, kind, 70_000).expect("a buffer");
            // SAFETY: the buffer's mapping.
            assert!(unsafe { std::slice::from_raw_parts(c.1, 70_000) }.iter().all(|&x| x == 0), "{kind:?}: not zeros");
            again.push(c);
        }
    }
    // A committed buffer is not one.
    let (own, _) = host.upload_buffer_own(4096).expect("a buffer");
    assert!(!in_block(&own));
}

/// The card reads what the CPU wrote into an upload buffer cut from a
/// block, and writes a shared buffer cut from a block where the CPU
/// reads it: buffers at other places than a block's start, beside
/// others in the same block.
#[test]
fn the_card_reads_and_writes_buffers_cut_from_blocks() {
    let Some(host) = crate::host::host() else { return };
    if !buffers_on() {
        return;
    }
    const LEN: usize = 100_000;
    let device = &host.device;
    // Two of each, so that the second lies past the first in its block.
    let _first_upload = cpu_buffer(device, CpuBuffer::Upload, LEN as u64).expect("an upload buffer");
    let _first_shared = cpu_buffer(device, CpuBuffer::Shared, LEN as u64).expect("a shared buffer");
    let (from, from_data) = cpu_buffer(device, CpuBuffer::Upload, LEN as u64).expect("an upload buffer");
    let (to, to_data) = cpu_buffer(device, CpuBuffer::Shared, LEN as u64).expect("a shared buffer");
    let pattern: Vec<u8> = (0..LEN).map(|i| (i * 7 + i / 251) as u8).collect();
    // SAFETY: the buffers' mappings, `LEN` bytes each.
    unsafe {
        std::ptr::copy_nonoverlapping(pattern.as_ptr(), from_data, LEN);
        std::ptr::write_bytes(to_data, 0xee, LEN);
    }
    // SAFETY: plain object creation and a copy between two live
    // buffers, waited for before they go.
    unsafe {
        let queue: ID3D12CommandQueue = device
            .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() })
            .expect("a queue");
        let allocator: ID3D12CommandAllocator =
            device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).expect("an allocator");
        let list: ID3D12GraphicsCommandList =
            device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None).expect("a list");
        list.CopyBufferRegion(&to, 0, &from, 0, LEN as u64);
        list.Close().expect("the list closed");
        queue.ExecuteCommandLists(&[Some(list.cast().expect("a command list"))]);
        let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).expect("a fence");
        queue.Signal(&fence, 1).expect("a signal");
        let started = std::time::Instant::now();
        while fence.GetCompletedValue() < 1 {
            assert!(started.elapsed() < std::time::Duration::from_secs(10), "the copy never ran");
            std::thread::yield_now();
        }
        assert!(std::slice::from_raw_parts(to_data, LEN) == pattern.as_slice(), "the card's copy differs");
    }
}

/// Acceptance: buffers of 64 KiB, the size most are, cut from a block
/// against made each as an allocation of its own (what the threads that
/// translate and submit lists made 60 to 90 a second of, each kind, in
/// a play log of 2026-11-28). Prints both times; with
/// `VICTORY_ACCEPTANCE=1`, in a release build and a run of its own
/// (`cargo test --release -p victory-gpu --lib acceptance_buffers --
/// --test-threads=1`), fails unless the pool is at least five times as
/// fast. Measured 118 to 139 times on an RTX 5070 Ti.
#[test]
fn acceptance_buffers_cut_from_blocks() {
    let Some(host) = crate::host::host() else { return };
    if !buffers_on() {
        return;
    }
    const N: usize = 256;
    const SIZE: u64 = 64 << 10;
    let best_of = |work: &mut dyn FnMut()| {
        (0..3)
            .map(|_| {
                let began = std::time::Instant::now();
                work();
                began.elapsed()
            })
            .min()
            .unwrap_or_default()
    };
    for kind in [CpuBuffer::Upload, CpuBuffer::Shared] {
        let own = best_of(&mut || {
            let made: Vec<_> = (0..N)
                .map(|_| match kind {
                    CpuBuffer::Upload => host.upload_buffer_own(SIZE),
                    CpuBuffer::Shared => host.shared_buffer_own(SIZE),
                })
                .collect();
            assert!(made.iter().all(Option::is_some));
        });
        // The block is made first, once, as a frame's first buffer
        // would make it; what is timed is a frame's buffers after it.
        drop(cpu_buffer(&host.device, kind, SIZE));
        let cut = best_of(&mut || {
            let made: Vec<_> = (0..N).map(|_| cpu_buffer(&host.device, kind, SIZE)).collect();
            assert!(made.iter().all(Option::is_some));
        });
        let ratio = own.as_secs_f64() / cut.as_secs_f64().max(1e-9);
        eprintln!(
            "acceptance: {N} {kind:?} buffers of 64 KiB: own allocations {:.3} ms, cut from a block {:.3} ms, {ratio:.1} times as fast",
            own.as_secs_f64() * 1e3,
            cut.as_secs_f64() * 1e3
        );
        let checked = std::env::var_os("VICTORY_ACCEPTANCE").is_some_and(|v| v == "1");
        assert!(!checked || cfg!(debug_assertions) || ratio >= 5.0, "{kind:?}: {ratio:.2} times as fast, asked for 5");
    }
}

/// Textures of 4 KiB multiples go to blocks of their own when kept
/// apart; everything else, and everything when not, to the others.
#[test]
fn small_textures_are_cut_from_blocks_of_their_own() {
    let small = |alignment: u64, apart: bool| pool_for(alignment, apart).1;
    assert!(small(4096, true));
    assert!(!small(64 << 10, true));
    assert!(!small(4 << 20, true));
    assert!(!small(4096, false));
    assert!(std::ptr::eq(pool_for(4096, true).0, &SMALL));
    assert!(std::ptr::eq(pool_for(64 << 10, true).0, &TEXTURES));
}

#[test]
fn ranges_are_cut_aligned_and_join_again() {
    let mut r = Ranges::new(1024);
    assert_eq!(r.take(100, 64), Some(0));
    assert_eq!(r.take(100, 64), Some(128));
    assert_eq!(r.take(28, 4), Some(100));
    assert_eq!(r.take(2000, 4), None);
    r.give(128, 100);
    r.give(0, 100);
    assert!(!r.whole(1024));
    r.give(100, 28);
    assert!(r.whole(1024));
}

/// A piece is cut from the fullest block with room, so that a sparse
/// block empties as its pieces go and is let go.
#[test]
fn pieces_are_cut_from_the_fullest_block_with_room() {
    let mut pool: Pool<u32> = Pool::new(SPARE);
    let made = std::cell::Cell::new(0);
    let make = || {
        made.set(made.get() + 1);
        Some(made.get())
    };
    // Two blocks: a quarter of each taken in eight pieces.
    let mut pieces = Vec::new();
    for _ in 0..16 {
        pieces.push(pool.take(BLOCK / 32, 65536, 0, make).unwrap().0);
    }
    let first = pieces[0].block;
    let mut more = Vec::new();
    while more.len() < 32 {
        let (p, _, _) = pool.take(BLOCK / 32, 65536, 0, make).unwrap();
        more.push(p);
    }
    assert!(pool.blocks() >= 2);
    // Every piece of the first block but one back: it is the sparse one.
    let (sparse, dense): (Vec<Piece>, Vec<Piece>) = pieces.into_iter().chain(more).partition(|p| p.block == first);
    let kept = sparse[0];
    for p in sparse.into_iter().skip(1) {
        pool.give(p, 0);
    }
    pool.rested(REST);
    let (p, _, _) = pool.take(BLOCK / 32, 65536, REST, make).unwrap();
    assert_ne!(p.block, kept.block, "a new piece goes to a fuller block");
    assert!(dense.iter().any(|d| d.block == p.block));
    // The last piece of the sparse block back: the block goes.
    let blocks = pool.blocks();
    pool.give(kept, REST);
    pool.reclaim(2 * REST, 0, true);
    assert_eq!(pool.blocks(), blocks - 1);
    assert_eq!(pool.fullness().iter().sum::<u64>(), pool.blocks() as u64);
}

#[test]
fn the_census_counts_what_is_free_resting_and_how_full_blocks_are() {
    let mut pool: Pool<u32> = Pool::new(2);
    let (kept, ..) = pool.take(BLOCK / 2, 64 << 10, 0, || Some(1)).unwrap();
    let (given, ..) = pool.take(1 << 20, 64 << 10, 0, || Some(1)).unwrap();
    assert_eq!((kept.start, given.start), (0, BLOCK / 2));
    let c = pool.census();
    assert_eq!((c.blocks, c.empty, c.ranges, c.resting), (1, 0, 1, 0));
    assert_eq!(c.free, BLOCK / 2 - (1 << 20));
    assert_eq!(c.full, [0, 0, 1, 0]);
    // A piece given back rests: neither held nor free.
    pool.give(given, 0);
    let c = pool.census();
    assert_eq!((c.resting, c.free, c.full), (1 << 20, BLOCK / 2 - (1 << 20), [0, 0, 1, 0]));
    pool.reclaim(REST, 2, false);
    let c = pool.census();
    assert_eq!((c.resting, c.free, c.ranges, c.largest, c.wide), (0, BLOCK / 2, 1, BLOCK / 2, BLOCK / 2));
    assert_eq!(c.full, [0, 0, 1, 0]);
}

#[test]
fn budget_room_tracks_free_ranges_through_release_reuse_and_trim() {
    let mut pool = Pool::new(2);
    let (first, ..) = pool.take(BLOCK / 2, 1, 0, || Some(1)).unwrap();
    let (second, ..) = pool.take(BLOCK / 2, 1, 0, || Some(2)).unwrap();
    assert_eq!(pool.free_bytes, 0);
    pool.give(first, 0);
    pool.reclaim(REST - 1, 2, false);
    assert_eq!(pool.free_bytes, 0);
    assert!(pool.take(1, 1, REST - 1, || None).is_none());
    assert_eq!(pool.free_bytes, 0);

    pool.reclaim(REST, 2, false);
    assert_eq!(pool.free_bytes, BLOCK / 2);
    let (reused, ..) = pool.take(BLOCK / 2, 1, REST, || None).unwrap();
    assert_eq!(reused, first);
    assert_eq!(pool.free_bytes, 0);
    pool.give(reused, REST);
    pool.give(second, REST);
    pool.reclaim(2 * REST, 2, true);
    assert_eq!(pool.free_bytes, BLOCK);
    pool.reclaim(2 * REST, 0, true);
    assert_eq!(pool.free_bytes, 0);
}

#[test]
fn rejected_texture_placement_stays_charged_until_reclaim() {
    static POOL: Mutex<Pool<u32>> = Mutex::new(Pool::new(2));
    let (piece, ..) = take_from(&POOL, BLOCK / 4, 1, || Ripe::ALL, || Some(1)).unwrap();
    let mut pool = lock(&POOL);
    assert_eq!(pool.free_bytes, 3 * BLOCK / 4);
    // CreatePlacedResource failed. Return the reservation without a live texture.
    pool.give(piece, 0);
    pool.reclaim(REST - 1, 2, false);
    assert_eq!(pool.free_bytes, 3 * BLOCK / 4);
    assert_eq!(pool.free_bytes, pool.census().free);
    pool.reclaim(REST, 2, false);
    assert_eq!(pool.free_bytes, BLOCK);
}

#[test]
fn textures_are_counted_by_their_piece() {
    assert_eq!([0x1_0000, 0x1_0001, 0x4_0000, 0x10_0000, 0x40_0000, 0x40_0001].map(class), [0, 1, 1, 2, 3, 4]);
}

#[test]
fn empty_blocks_stay_while_the_card_has_room() {
    let gib = 1u64 << 30;
    // Unified VramZone: Green (< 90% and >= 1.25 GiB free) -> SPARE_KEPT,
    // Yellow -> SPARE, Red (< 5% or < 640 MiB free) -> 0.
    assert_eq!(spares(Some([20 * gib, 16 * gib, 0, 0]), true), SPARE_KEPT);
    assert_eq!(spares(Some([20 * gib, 18500 << 20, 0, 0]), true), SPARE);
    assert_eq!(spares(Some([20 * gib, 19800 << 20, 0, 0]), true), 0);
    assert_eq!(spares(Some([20 * gib, 2 * gib, 0, 0]), false), SPARE);
    assert_eq!(spares(None, true), SPARE);
}

#[test]
fn empty_texture_blocks_scale_only_when_opted_in() {
    for (gib, without_ripe, with_ripe) in [
        // Without a ripe target: a 32nd of the card, at least STAGING_KEPT (2),
        // capped at TEXTURE_SPARE_CAP (3 = 192 MiB) unless ripe_ahead asks higher.
        (1u64, 2, DEFAULT_RIPE_BLOCKS),
        (8, TEXTURE_SPARE_CAP, DEFAULT_RIPE_BLOCKS),
        (12, TEXTURE_SPARE_CAP, DEFAULT_RIPE_BLOCKS),
        (16, TEXTURE_SPARE_CAP, DEFAULT_RIPE_BLOCKS),
        (24, TEXTURE_SPARE_CAP, DEFAULT_RIPE_BLOCKS),
        (32, TEXTURE_SPARE_CAP, DEFAULT_RIPE_BLOCKS),
        (256, TEXTURE_SPARE_CAP, DEFAULT_RIPE_BLOCKS),
    ] {
        let budget = gib << 30;
        // 75% is Green across all sizes (1..256 GiB); 92% is Yellow/Red.
        for (percent, expected_base) in [(75, SPARE_KEPT), (92, SPARE)] {
            let memory = Some([budget, (budget * percent).div_ceil(100), 0, 0]);
            let limit = spares(memory, true);
            let legacy = if percent == 75 { expected_base } else { limit };
            for (ripe_ahead, expected) in [
                (None, legacy),
                (Some(0), legacy.min(without_ripe)),
                (Some(DEFAULT_RIPE_BLOCKS), legacy.min(with_ripe)),
                (Some(16), legacy.min(without_ripe.max(16))),
            ] {
                let texture_limit = texture_spares(memory, limit, ripe_ahead);
                assert_eq!(texture_limit, expected, "{gib} GiB at {percent}%, ripe={ripe_ahead:?}");
                if let Some(ripe) = ripe_ahead {
                    assert_eq!(ripe.min(texture_limit), ripe.min(limit));
                }
            }
            // room() selects SPARE under host pressure even when the card has room.
            assert_eq!(texture_spares(memory, SPARE, Some(DEFAULT_RIPE_BLOCKS)), SPARE);
        }
    }
    assert_eq!(texture_spares(None, SPARE, Some(DEFAULT_RIPE_BLOCKS)), SPARE);
    assert_eq!(
        texture_spares(Some([8 << 30, 1 << 30, 0, 0]), SPARE_KEPT, Some(SPARE_KEPT + 1)),
        SPARE_KEPT
    );
}

#[test]
fn reclaim_paced_respects_min_idle_ms_and_max_drop_cap() {
    let mut pool: Pool<u32> = Pool::new(8);
    // Two BLOCK/2 pieces fill each block -> 10 pieces allocate 5 blocks.
    let mut pieces = Vec::new();
    for id in 1u32..=10 {
        let (p, _, _) = pool.take(BLOCK / 2, 65536, 1_000, || Some(id)).unwrap();
        pieces.push(p);
    }
    assert_eq!(pool.blocks(), 5);
    for p in pieces {
        pool.give(p, 1_000);
    }
    // At t = 1_000 + REST (1_500): pieces become free and empty_since = 1_500,
    // but min_idle_ms = 10_000 prevents premature block destruction.
    pool.reclaim_paced(1_000 + REST, 1, true, 2, 10_000);
    assert_eq!(pool.blocks(), 5, "freshly emptied blocks must wait min_idle_ms");

    // At t = 1_000 + REST + 10_000: max_drop = 2 drops at most 2 of the 4 excess blocks.
    pool.reclaim_paced(1_000 + REST + 10_000, 1, true, 2, 10_000);
    assert_eq!(pool.blocks(), 3, "max_drop=2 should drop exactly 2 blocks");

    // Next sweep drops the remaining 2 excess blocks, preserving the 1 warm spare floor.
    pool.reclaim_paced(1_000 + REST + 12_000, 1, true, 2, 10_000);
    assert_eq!(pool.blocks(), 1, "limit=1 warm spare floor must remain intact");
}

#[test]
fn texture_scaling_does_not_trim_more_staging_or_buffer_blocks() {
    let memory = Some([8 << 30, 1 << 30, 0, 0]);
    let limit = spares(memory, true);
    let scaled = texture_spares(memory, limit, Some(0)); // Lowest cap with room.
    for (most, expected) in [(SPARE_KEPT, scaled), (STAGING_KEPT, STAGING_KEPT), (BUFFERS_KEPT, BUFFERS_KEPT)] {
        let mut pool = Pool::new(most);
        for i in 0..SPARE_KEPT {
            pool.add(i, 0);
        }
        pool.reclaim(0, limit, true);
        assert_eq!(pool.blocks(), most);
        // The per-allocation rested() path passes the shared limit to reclaim.
        pool.reclaim(0, scaled, false);
        assert_eq!(pool.blocks(), expected);
    }
}

#[test]
fn a_failed_block_is_not_retried_for_each_small_upload() {
    let mut pool: Pool<u32> = Pool::new(2);
    let calls = std::cell::Cell::new(0);
    let refuse = || { calls.set(calls.get() + 1); None };
    for size in [704008, 179720, 179720, 24080, 48648, 524288, 89616, 351760] {
        assert!(pool.take(size, 512, 12, refuse).is_none());
    }
    assert_eq!(calls.get(), 1);
    assert!(pool.take(24080, 512, 1012, || Some(1)).is_some());
}

#[test]
fn host_spare_budget_is_independent_of_vram_and_recovers() {
    assert_eq!(host_spares(SPARE_KEPT, false, false, false), (STAGING_KEPT, BUFFERS_KEPT));
    assert_eq!(host_spares(SPARE_KEPT, false, true, false), (1, 1));
    assert_eq!(host_spares(SPARE_KEPT, true, false, false), (1, 1));
    assert_eq!(host_spares(SPARE_KEPT, false, false, true), (0, 0));
    assert_eq!(host_spares(SPARE, false, false, false), (SPARE, BUFFERS_KEPT));
}

#[test]
fn host_budget_survives_four_hundred_allocation_cycles() {
    // Independent fixture budgets: no modifications to production globals.
    static BUDGET: AtomicUsize = AtomicUsize::new(0);
    BUDGET.store(0, Ordering::Relaxed);
    let mut pool = Pool::with_budget(STAGING_KEPT, &BUDGET);
    // Hold half a block across all cycles. A resting piece cannot be
    // reclaimed or reused until REST has elapsed.
    let (live, _, _) = pool.take(BLOCK / 2, 1, 0, || Some(1u32)).unwrap();
    let (resting, _, _) = pool.take(BLOCK / 2, 1, 0, || Some(2)).unwrap();
    pool.give(resting, 0);
    pool.rested(REST - 1);
    assert_eq!(pool.resting.len(), 1);
    assert_eq!(pool.blocks(), 1);
    for i in 0..400u64 {
        let tick = REST + i * (REST + 1);
        // Fill the free half of the live block, then force one new
        // block. Returning both must leave no entirely idle blocks.
        let (half, _, _) = pool.take(BLOCK / 2, 1, tick, || Some(3)).unwrap();
        assert_eq!(half.block, live.block);
        let (piece, _, _) = pool.take(BLOCK / 2, 1, tick, || Some(4)).unwrap();
        assert_ne!(piece.block, live.block);
        pool.give(half, tick);
        pool.give(piece, tick);
        pool.rested(tick + REST);
        assert_eq!(pool.census().empty, 0);
        assert_eq!(pool.blocks(), 1);
        assert!(pool.blocks[live.block].is_some());
        assert!(pool.blocks[piece.block].is_none());
    }
    // Recovery restores a bounded spare budget on the allocation path.
    BUDGET.store(2, Ordering::Relaxed);
    for i in 0..4 {
        pool.add(i, 0);
    }
    pool.reclaim(1_000_000, BUDGET.load(Ordering::Relaxed), true);
    assert_eq!(pool.census().empty, 2);
    assert_eq!(pool.blocks(), 3);
    BUDGET.store(0, Ordering::Relaxed);
    pool.rested(1_000_001);
    assert_eq!(pool.blocks(), 1);
}

#[test]
fn budget_tick_reclaims_idle_blocks_without_reusing_live_or_resting_pieces() {
    let mut pool = Pool::new(STAGING_KEPT);
    let (held, _, _) = pool.take(BLOCK / 2, 1, 0, || Some(1)).unwrap();
    let (resting, _, _) = pool.take(BLOCK / 2, 1, 0, || Some(2)).unwrap();
    pool.give(resting, 0);
    for i in 0..12 {
        pool.add(i, 0);
    }
    pool.reclaim(0, SPARE_KEPT, true);
    assert_eq!(pool.blocks(), STAGING_KEPT + 1);
    pool.reclaim(REST - 1, SPARE, true);
    assert_eq!(pool.blocks(), SPARE + 1);
    assert_eq!(pool.resting.len(), 1);
    pool.reclaim(REST, 0, true);
    assert_eq!(pool.blocks(), 1);
    assert!(pool.resting.is_empty());
    pool.give(held, REST);
    pool.reclaim(2 * REST, 0, true);
    assert_eq!(pool.blocks(), 0);
}

#[test]
fn pieces_never_overlap_and_rest_before_they_are_used_again() {
    let mut pool: Pool<u32> = Pool::new(SPARE);
    let made = std::cell::Cell::new(0);
    let make = || {
        made.set(made.get() + 1);
        Some(made.get())
    };
    let mut taken: Vec<Piece> = Vec::new();
    for i in 0..500u64 {
        let (p, _, again) = pool.take(65536 * (1 + i % 7), 65536, 0, make).unwrap();
        assert!(!again);
        assert!(taken.iter().all(|q| q.block != p.block || p.start + p.len <= q.start || q.start + q.len <= p.start));
        taken.push(p);
    }
    let blocks = pool.blocks();
    assert!(blocks >= 2);
    // Given back at 10: not used again before 10 + REST.
    let first = taken[0];
    pool.give(first, 10);
    let (p, _, _) = pool.take(first.len, 65536, 10 + REST - 1, make).unwrap();
    assert_ne!((p.block, p.start), (first.block, first.start));
    let (q, _, again) = pool.take(first.len, 65536, 10 + REST, make).unwrap();
    assert_eq!((q.block, q.start, again), (first.block, first.start, true));
    // Everything back: the empty blocks past the spare ones go.
    for p in taken.drain(1..).chain([p, q]) {
        pool.give(p, 20);
    }
    pool.rested(20 + REST);
    assert_eq!(pool.blocks(), blocks.min(SPARE));
    // Too big for a block, and a block that cannot be made.
    assert!(pool.take(BLOCK, 65536, 30, make).is_none());
    let mut none: Pool<u32> = Pool::new(SPARE);
    assert!(none.take(65536, 65536, 0, || None).is_none());
}

#[test]
fn speculative_staging_deferral_leaves_required_growth_available() {
    static POOL: Mutex<Pool<u64>> = Mutex::new(Pool::new(STAGING_KEPT));
    let deferred = take_from_with_growth(&POOL, 512, 512, || Ripe::ALL, || BlockGrowth::Deferred);
    assert!(deferred.is_none());
    assert_eq!(lock(&POOL).retry_growth_at, 0);

    let (_, block, reused) = take_from(&POOL, 512, 512, || Ripe::ALL, || Some(7)).unwrap();
    assert_eq!(block, 7);
    assert!(!reused);
}

/// A block is made with the pool's lock let go (making one waits for
/// residency, up to a second near the card's budget), it is marked with
/// the submissions begun after its making, and a block made ahead is
/// counted off again whether it was made or not.
#[test]
fn blocks_are_made_with_the_pool_let_go() {
    static POOL: Mutex<Pool<u64>> = Mutex::new(Pool::new(SPARE_KEPT));
    let made = std::cell::Cell::new(0u64);
    let make = || {
        assert!(POOL.try_lock().is_ok(), "a block was made with the pool's lock held");
        made.set(made.get() + 1);
        Some(made.get())
    };
    // Ten more submissions begun for every block made: a mark taken
    // before a making would be ten lower.
    let ripe = || Ripe { started: made.get() * 10, finished: 0, ahead: 2 };
    let (piece, memory, again) = take_from(&POOL, BLOCK / 2, 65536, ripe, make).unwrap();
    assert_eq!((piece.start, memory, again), (0, 1, false));
    assert_eq!(made.get(), 2, "one more made ahead");
    {
        let p = lock(&POOL);
        let marks: Vec<u64> = p.blocks.iter().flatten().map(|b| b.made).collect();
        assert_eq!(marks, [10, 20]);
        assert_eq!(p.making_ahead, 0);
        assert_eq!(p.free_bytes, BLOCK + BLOCK / 2);
    }
    // Block 2 is empty, so one more is made ahead; then that one fails.
    assert_eq!(take_from(&POOL, BLOCK / 2, 65536, ripe, make).unwrap().1, 1);
    assert_eq!(made.get(), 3);
    let refuse = || {
        assert!(POOL.try_lock().is_ok(), "a block was made with the pool's lock held");
        None
    };
    let full = || Ripe { started: 100, finished: 100, ahead: 4 };
    assert!(take_from(&POOL, BLOCK / 2, 65536, full, refuse).is_some(), "cut from a block there is");
    let p = lock(&POOL);
    assert_eq!(p.making_ahead, 0, "a block not made is counted off");
    assert!(!p.may_grow(now()), "and blocks are not asked for again at once");
    assert_eq!(p.free_bytes, p.census().free);
}

#[test]
fn pieces_come_from_blocks_older_than_the_lists_that_run() {
    let mut pool: Pool<u64> = Pool::new(SPARE_KEPT);
    let made = std::cell::Cell::new(0);
    let make = || {
        made.set(made.get() + 1);
        Some(made.get())
    };
    let at = |started, finished| Ripe { started, finished, ahead: 2 };
    let take = |pool: &mut Pool<u64>, ripe| pool.take_ripe(BLOCK / 2, 65536, 0, ripe, make).unwrap().1;
    // Nothing runs: at once, and two are made ahead, one a time.
    assert_eq!(take(&mut pool, at(0, 0)), 1);
    assert_eq!(made.get(), 2);
    assert_eq!(take(&mut pool, at(0, 0)), 1);
    assert_eq!(made.get(), 3);
    // 4 is made while submission 5 runs.
    assert_eq!(take(&mut pool, at(5, 4)), 2);
    assert_eq!(made.get(), 4);
    assert_eq!(take(&mut pool, at(5, 4)), 2);
    assert_eq!(take(&mut pool, at(6, 4)), 3);
    assert_eq!(take(&mut pool, at(6, 4)), 3);
    // None is ripe: the oldest; it is ripe once 5 has finished.
    assert_eq!(take(&mut pool, at(7, 4)), 4);
    assert_eq!(pool.free_bytes, pool.census().free);
    assert_eq!(take(&mut pool, at(7, 5)), 4);
    // A whole block's worth too.
    assert_eq!(pool.take_ripe(BLOCK, 65536, 0, at(8, 7), make).unwrap().1, 5);
    // Off: the first with room, whatever its age, none ahead.
    let n = made.get();
    assert_eq!(pool.take(BLOCK / 2, 65536, 0, make).unwrap().1, 6);
    assert_eq!(made.get(), n);
    assert!(pool.take(BLOCK, 65536, 0, make).is_none());
}

/// Milliseconds calls took, summed up: mean, median, 99th percentile,
/// longest.
fn spread(mut ms: Vec<f64>) -> String {
    ms.sort_by(f64::total_cmp);
    let at = |q: f64| ms[((ms.len() - 1) as f64 * q).round() as usize];
    format!(
        "{} calls: mean {:.3} ms, median {:.3}, 99th {:.3}, longest {:.3}",
        ms.len(),
        ms.iter().sum::<f64>() / ms.len() as f64,
        at(0.5),
        at(0.99),
        ms[ms.len() - 1]
    )
}

/// A texture of `side` x `side` RGBA8, one level: 4 x side^2 bytes.
fn square(side: u64) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Width: side,
        Height: side as u32,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM,
        SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        ..Default::default()
    }
}

/// Bench (`--ignored --nocapture`, with `VICTORY_RIPE_BLOCKS=0`): a
/// thread places textures of 256 KiB, which blocks with pieces have
/// room for, while another places textures of 24 MiB, which need a new
/// block every second one.
#[test]
#[ignore]
fn bench_textures_placed_while_another_thread_makes_blocks() {
    let Some(host) = crate::host::host() else { return };
    let (small, big) = (square(256), square(2560));
    let stop = std::sync::atomic::AtomicBool::new(false);
    // SAFETY: valid descriptions, here and below.
    let mut keep: Vec<ID3D12Resource> = (0..4).filter_map(|_| unsafe { texture(&host.device, &small, D3D12_RESOURCE_STATE_COMMON) }).collect();
    let mut ms = Vec::new();
    std::thread::scope(|s| {
        s.spawn(|| {
            let mut held = std::collections::VecDeque::new();
            while !stop.load(Ordering::Relaxed) {
                held.extend(unsafe { texture(&host.device, &big, D3D12_RESOURCE_STATE_COMMON) });
                if held.len() > 16 {
                    held.pop_front();
                }
            }
        });
        std::thread::sleep(std::time::Duration::from_millis(100));
        for _ in 0..1000 {
            let began = std::time::Instant::now();
            keep.extend(unsafe { texture(&host.device, &small, D3D12_RESOURCE_STATE_COMMON) });
            ms.push(began.elapsed().as_secs_f64() * 1e3);
        }
        stop.store(true, Ordering::Relaxed);
    });
    eprintln!(
        "textures of 256 KiB placed while another thread makes blocks: {}",
        spread(ms)
    );
}



/// Bench (`--ignored --nocapture`): a thread stages pieces of 64 KiB
/// while another stages pieces of 8 MiB and keeps them, so that new
/// staging blocks are made.
#[test]
#[ignore]
fn bench_staging_while_another_thread_makes_blocks() {
    let Some(host) = crate::host::host() else { return };
    let stop = std::sync::atomic::AtomicBool::new(false);
    let mut ms = Vec::new();
    let mut keep = Vec::new();
    keep.extend(staging(host, 64 << 10));
    std::thread::scope(|s| {
        s.spawn(|| {
            let mut held = std::collections::VecDeque::new();
            while !stop.load(Ordering::Relaxed) {
                held.extend(staging(host, 8 << 20));
                if held.len() > 64 {
                    held.pop_front();
                }
            }
        });
        std::thread::sleep(std::time::Duration::from_millis(100));
        for _ in 0..1000 {
            let began = std::time::Instant::now();
            keep.extend(staging(host, 64 << 10));
            ms.push(began.elapsed().as_secs_f64() * 1e3);
        }
        stop.store(true, Ordering::Relaxed);
    });
    eprintln!(
        "staging of 64 KiB while another thread makes staging blocks: {}",
        spread(ms)
    );
}

/// Threads that place textures at once, some of them making new blocks
/// (outside the pool's lock, [`take_from`]), get every texture,
/// each in a piece of its own.
#[test]
fn threads_that_place_textures_at_once_make_blocks_and_keep_their_pieces_apart() {
    let Some(host) = crate::host::host() else { return };
    // 4 MiB each: 16 to a block, so 8 threads of 24 need new blocks
    // while others place theirs.
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Width: 1024,
        Height: 1024,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM,
        SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        ..Default::default()
    };
    let made: Vec<ID3D12Resource> = std::thread::scope(|s| {
        let threads: Vec<_> = (0..8)
            .map(|_| {
                s.spawn(|| {
                    (0..24)
                        // SAFETY: a valid description.
                        .filter_map(|_| unsafe { texture(&host.device, &desc, D3D12_RESOURCE_STATE_COMMON) })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        threads.into_iter().flat_map(|t| t.join().unwrap()).collect()
    });
    assert_eq!(made.len(), 8 * 24, "every texture was placed");
    // Each texture's piece is its own: no two of a block overlap.
    let pool = lock(&TEXTURES);
    let mut taken: Vec<(usize, u64, u64)> = Vec::new();
    for (i, block) in pool.blocks.iter().enumerate() {
        let Some(block) = block else { continue };
        let mut at = 0;
        for (&start, &len) in &block.free.0 {
            if start > at {
                taken.push((i, at, start));
            }
            at = start + len;
        }
        if at < BLOCK {
            taken.push((i, at, BLOCK));
        }
    }
    let held: u64 = taken.iter().map(|&(_, a, b)| b - a).sum();
    drop(pool);
    assert!(held >= 8 * 24 * (4 << 20), "the pieces held cover every texture");
    drop(made);
    // SAFETY: plain query.
    assert!(unsafe { host.device.GetDeviceRemovedReason() }.is_ok());
    assert_eq!(host.log_messages(), None, "the debug layer found an error");
}

/// Threads that stage at once, some making new staging blocks (outside
/// the pool's lock), each get pieces of their own that begin as zeros.
#[test]
fn threads_that_stage_at_once_get_zeroed_pieces_of_their_own() {
    let Some(host) = crate::host::host() else { return };
    const BYTES: usize = 8 << 20;
    // Bytes looked at: upload memory is write-combined, and the CPU
    // reads it slowly. One in every 4 KiB, and the last.
    let looked = |data: *mut u8| (0..BYTES).step_by(4096).chain([BYTES - 1]).map(move |i| unsafe { *data.add(i) });
    std::thread::scope(|s| {
        for t in 0..8u8 {
            s.spawn(move || {
                // 8 of 8 MiB a thread: 64 MiB each, so new blocks are made.
                let pieces: Vec<_> = (0..8).filter_map(|_| staging(host, BYTES as u64)).collect();
                assert_eq!(pieces.len(), 8);
                for (_, _, _, data) in &pieces {
                    // SAFETY: the piece's mapping, ours alone.
                    unsafe {
                        assert!(looked(*data).all(|b| b == 0), "a piece is not zeros");
                        std::ptr::write_bytes(*data, t + 1, BYTES);
                    }
                }
                for (_, _, _, data) in &pieces {
                    assert!(looked(*data).all(|b| b == t + 1), "another thread wrote this piece");
                }
            });
        }
    });
}

/// A pooled texture's piece comes back when its last reference goes, not
/// before; its staging piece begins as zeros.
#[test]
fn a_texture_gives_its_piece_back_when_it_goes() {
    let Some(host) = crate::host::host() else { return };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Width: 256,
        Height: 256,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM,
        SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        ..Default::default()
    };
    // SAFETY: a valid description.
    let Some(t) = (unsafe { texture(&host.device, &desc, D3D12_RESOURCE_STATE_COMMON) }) else { return };
    assert_eq!(crate::host::references(&t), 1, "what the texture holds is no reference to it");
    let resting = || lock(&TEXTURES).resting.len();
    let before = resting();
    let other = t.clone();
    drop(t);
    assert_eq!(resting(), before);
    drop(other);
    assert_eq!(resting(), before + 1);
    // SAFETY: the piece's mapping, 4096 bytes of it ours.
    unsafe {
        let (piece, _, at, data) = staging(host, 4096).unwrap();
        assert!(at.is_multiple_of(512));
        std::ptr::write_bytes(data, 0xAB, 4096);
        drop(piece);
        lock(&STAGING).rested(u64::MAX);
        let (_piece, _, _, data) = staging(host, 4096).unwrap();
        assert!((0..4096).all(|i| *data.add(i) == 0));
        // SAFETY: plain query.
        assert!(host.device.GetDeviceRemovedReason().is_ok());
    }
}

#[test]
fn local_uav_budget_gates_on_vram_and_critical_commit_not_soft_host_pressure() {
    // 24 GiB card at 78% VRAM (~5.3 GiB free -> Green): keeps warm spare block + 32 MiB cap.
    let vram_24g_ok = Some([24u64 << 30, 18u64 << 30, 0, 0]);
    assert!(vram_has_room(vram_24g_ok));
    assert_eq!(local_uav_budget(vram_24g_ok, false), (BUF_SPARE_KEPT, 32 << 20));
    // 24 GiB card at 89% (~2.64 GiB free >= 2.4 GiB y_enter -> Green): still warm.
    let vram_24g_89 = Some([24u64 << 30, (24u64 << 30) * 89 / 100, 0, 0]);
    assert!(vram_has_room(vram_24g_89));
    assert_eq!(local_uav_budget(vram_24g_89, false), (BUF_SPARE_KEPT, 32 << 20));
    // 24 GiB card at 91% (~2.16 GiB free < 2.4 GiB y_enter -> Yellow): keeps 1 warm spare + 32 MiB cap.
    let vram_24g_91 = Some([24u64 << 30, (24u64 << 30) * 91 / 100, 0, 0]);
    assert!(!vram_has_room(vram_24g_91));
    assert_eq!(local_uav_budget(vram_24g_91, false), (1, 32 << 20));
    // 24 GiB card at 96% (~0.96 GiB free < 1.2 GiB r_enter -> Red): 0 spares, 16 MiB cap.
    let vram_24g_96 = Some([24u64 << 30, (24u64 << 30) * 96 / 100, 0, 0]);
    assert_eq!(local_uav_budget(vram_24g_96, false), (0, 16 << 20));
    // 16 GiB card with 1.0 GiB free (< 1.6 GiB y_enter -> Yellow): not Green.
    let vram_16g_tight = Some([16u64 << 30, (16u64 << 30) - (1024 << 20), 0, 0]);
    assert!(!vram_has_room(vram_16g_tight));
    // 8 GiB card: y_enter = 1.25 GiB (~84.4%), so 80% is Green and 86% is Yellow.
    assert!(vram_has_room(Some([8u64 << 30, (8u64 << 30) * 80 / 100, 0, 0])));
    assert!(!vram_has_room(Some([8u64 << 30, (8u64 << 30) * 86 / 100, 0, 0])));
    // Critical Windows commit charge trims everything to 0 regardless of VRAM.
    assert_eq!(local_uav_budget(vram_24g_ok, true), (0, 0));
    // Missing budget info is conservative (no empty block, 32 MiB cap).
    assert_eq!(local_uav_budget(None, false), (0, 32 << 20));
    // Upload recycle cap is 8 MiB when avail_phys >= 2 GiB and !host_low && !critical, else 0.
    assert_eq!(UPLOAD_RECYCLE_CAP, 8 << 20);
    assert_eq!(upload_recycle_cap(3 << 30, false, false), UPLOAD_RECYCLE_CAP);
    assert_eq!(upload_recycle_cap(2 << 30, false, false), UPLOAD_RECYCLE_CAP);
    assert_eq!(upload_recycle_cap((2 << 30) - 1, false, false), 0);
    assert_eq!(upload_recycle_cap(4 << 30, true, false), 0);
    assert_eq!(upload_recycle_cap(4 << 30, false, true), 0);
}

#[test]
fn recycle_bucket_maps_sizes_to_power_of_two_slots() {
    assert_eq!(recycle_bucket(0), Some((0, 64 << 10)));
    assert_eq!(recycle_bucket(1), Some((0, 64 << 10)));
    assert_eq!(recycle_bucket(64 << 10), Some((0, 64 << 10)));
    assert_eq!(recycle_bucket((64 << 10) + 1), Some((1, 128 << 10)));
    assert_eq!(recycle_bucket(256 << 10), Some((2, 256 << 10)));
    assert_eq!(recycle_bucket(BUFFER_MOST), Some((6, BUFFER_MOST)));
    assert_eq!(recycle_bucket(BUFFER_MOST + 1), None);
}

#[test]
fn upload_recycle_reuses_persistently_mapped_buffer_zeroed_without_aliasing() {
    let Some(host) = crate::host::host() else { return };
    if !buffers_on() || !upload_recycle_on() {
        return;
    }
    // Clear any cached buffers left by earlier tests so the 8 MiB cap has room.
    trim_upload_recycle(now(), 0);
    trim_upload_recycle(now(), UPLOAD_RECYCLE_CAP);
    const SIZE: u64 = 96 << 10; // bucket 128 KiB
    let (a, a_ptr) = cpu_buffer(&host.device, CpuBuffer::Upload, SIZE).expect("first upload");
    assert!(in_block(&a));
    // SAFETY: plain query + writing to our mapped buffer.
    let gpu_a = unsafe {
        std::ptr::write_bytes(a_ptr, 0x5A, SIZE as usize);
        a.GetGPUVirtualAddress()
    };
    // While `a` is still live, a second request MUST NOT alias `a`.
    let (b, b_ptr) = cpu_buffer(&host.device, CpuBuffer::Upload, SIZE).expect("second upload");
    // SAFETY: plain query.
    let gpu_b = unsafe { b.GetGPUVirtualAddress() };
    assert_ne!(gpu_a, gpu_b, "live upload buffer must not alias");
    assert_ne!(a_ptr, b_ptr);

    // Dropping `a` returns refcount to 1; next request reuses `a` with zero
    // new `CUT_BUFFERS` allocations and zeroes `0..SIZE`.
    drop(a);
    let cuts_before = CUT_BUFFERS[CpuBuffer::Upload as usize].load(Ordering::Relaxed);
    let hits_before = RECYCLED_UPLOAD_HITS.load(Ordering::Relaxed);
    let (c, c_ptr) = cpu_buffer(&host.device, CpuBuffer::Upload, SIZE).expect("recycled upload");
    let cuts_after = CUT_BUFFERS[CpuBuffer::Upload as usize].load(Ordering::Relaxed);
    let hits_after = RECYCLED_UPLOAD_HITS.load(Ordering::Relaxed);
    assert_eq!(cuts_after, cuts_before, "expected recycled cache hit without new CreatePlacedResource/Map");
    assert!(hits_after > hits_before);
    assert!(in_block(&c));
    // SAFETY: plain query + verifying zeroed mapping.
    unsafe {
        assert_eq!(c.GetGPUVirtualAddress(), gpu_a);
        assert!(std::slice::from_raw_parts(c_ptr, SIZE as usize).iter().all(|&x| x == 0), "recycled buffer not zeroed");
    }
    drop((b, c));
    // Trimming to 0 clears the cache cleanly.
    trim_upload_recycle(now(), 0);
    assert_eq!(lock(&UPLOAD_RECYCLE).bytes, 0);
    trim_upload_recycle(now(), UPLOAD_RECYCLE_CAP);
}

/// `--release` A/B pre-screen measuring `CreatePlacedResource + Map(0, None)`
/// (baseline, recycle cache disabled/emptied) vs persistently-mapped
/// `UPLOAD_RECYCLE` reuse (candidate) across realistic `victory-list-*` upload
/// sizes (`64 KiB..=512 KiB`).
///
/// Run: `cargo test --release -p victory-gpu --lib upload_recycle_perf_screen -- --ignored --nocapture --test-threads=1`
#[test]
#[ignore = "perf-screen"]
fn upload_recycle_perf_screen() {
    let Some(host) = crate::host::host() else { return };
    if !buffers_on() || !upload_recycle_on() {
        return;
    }
    let device = &host.device;
    // Representative mix of per-frame upload sizes on victory-list-0..7.
    const SIZES: [u64; 16] = [
        64 << 10, 64 << 10, 64 << 10, 64 << 10,
        128 << 10, 128 << 10, 128 << 10, 128 << 10,
        256 << 10, 256 << 10, 256 << 10, 256 << 10,
        512 << 10, 512 << 10, 64 << 10, 128 << 10,
    ];
    const WARMUP: usize = 5;
    const SAMPLES: usize = 25;

    // Warm the underlying UPLOADS 64 MiB block and advance `used_to = BLOCK`
    // so the baseline measures the real steady-state path (`again == true`,
    // matching gameplay after the first 64 MiB of uploads) rather than
    // artificially skipping `write_bytes` on a brand-new virgin block.
    {
        let _ = cpu_buffer(device, CpuBuffer::Upload, 512 << 10);
        let mut p = lock(&UPLOADS);
        for b in p.blocks.iter_mut().flatten() {
            b.used_to = b.used_to.max(BLOCK);
        }
        p.rested(u64::MAX);
    }

    let mut base_us = Vec::with_capacity(SAMPLES);
    let mut cand_us = Vec::with_capacity(SAMPLES);

    // 1) Steady-state single-threaded A/B (16 uploads 64-512 KiB).
    for iter in 0..(WARMUP + SAMPLES) {
        trim_upload_recycle(now(), 0);
        lock(&UPLOADS).rested(u64::MAX);
        let t0 = std::time::Instant::now();
        let mut checksum = 0u64;
        for &sz in &SIZES {
            let (buf, ptr) = cpu_buffer(device, CpuBuffer::Upload, sz).expect("baseline upload");
            // SAFETY: valid mapped range of `sz` bytes.
            unsafe {
                *ptr = 0x11;
                checksum = checksum.wrapping_add(u64::from(*ptr));
                checksum = checksum.wrapping_add(buf.GetGPUVirtualAddress());
            }
            drop(buf);
        }
        std::hint::black_box(checksum);
        let us = t0.elapsed().as_secs_f64() * 1e6;
        if iter >= WARMUP {
            base_us.push(us);
        }
    }

    // Candidate: cap = 32 MiB -> steady-state persistently-mapped recycle hits
    // (zero CreatePlacedResource, zero Map()).
    trim_upload_recycle(now(), UPLOAD_RECYCLE_CAP);
    for &sz in &SIZES {
        let _ = cpu_buffer(device, CpuBuffer::Upload, sz).expect("prime recycle");
    }
    let cuts_before = CUT_BUFFERS[CpuBuffer::Upload as usize].load(Ordering::Relaxed);
    let hits_before = RECYCLED_UPLOAD_HITS.load(Ordering::Relaxed);
    for iter in 0..(WARMUP + SAMPLES) {
        let t0 = std::time::Instant::now();
        let mut checksum = 0u64;
        for &sz in &SIZES {
            let (buf, ptr) = cpu_buffer(device, CpuBuffer::Upload, sz).expect("recycled upload");
            // SAFETY: valid mapped range of `sz` bytes.
            unsafe {
                debug_assert_eq!(*ptr, 0, "recycled buffer must be zeroed");
                *ptr = 0x11;
                checksum = checksum.wrapping_add(u64::from(*ptr));
                checksum = checksum.wrapping_add(buf.GetGPUVirtualAddress());
            }
            drop(buf);
        }
        std::hint::black_box(checksum);
        let us = t0.elapsed().as_secs_f64() * 1e6;
        if iter >= WARMUP {
            cand_us.push(us);
        }
    }
    let cuts_after = CUT_BUFFERS[CpuBuffer::Upload as usize].load(Ordering::Relaxed);
    let hits_after = RECYCLED_UPLOAD_HITS.load(Ordering::Relaxed);
    assert_eq!(cuts_after, cuts_before, "steady-state candidate must do 0 new CreatePlacedResource+Map");
    assert_eq!(hits_after - hits_before, ((WARMUP + SAMPLES) * SIZES.len()) as u64);

    // 2) 8-thread concurrent A/B (matches `victory-list-0..7` WDDM `DxgkLock2`
    // contention when multiple recording threads allocate upload buffers).
    const THREADS: usize = 8;
    let mut base_mt_us = Vec::with_capacity(SAMPLES);
    let mut cand_mt_us = Vec::with_capacity(SAMPLES);
    for iter in 0..(WARMUP + SAMPLES) {
        trim_upload_recycle(now(), 0);
        lock(&UPLOADS).rested(u64::MAX);
        let t0 = std::time::Instant::now();
        std::thread::scope(|s| {
            for _ in 0..THREADS {
                s.spawn(|| {
                    let mut csum = 0u64;
                    for &sz in &SIZES {
                        let (buf, ptr) = cpu_buffer(device, CpuBuffer::Upload, sz).expect("mt baseline");
                        // SAFETY: valid mapped range of `sz` bytes.
                        unsafe {
                            *ptr = 0x22;
                            csum = csum.wrapping_add(u64::from(*ptr));
                            csum = csum.wrapping_add(buf.GetGPUVirtualAddress());
                        }
                        drop(buf);
                    }
                    std::hint::black_box(csum);
                });
            }
        });
        let us = t0.elapsed().as_secs_f64() * 1e6;
        if iter >= WARMUP {
            base_mt_us.push(us);
        }
    }
    trim_upload_recycle(now(), UPLOAD_RECYCLE_CAP);
    // Prime 8 concurrent buffers per bucket class (within 32 MiB cap).
    let mut primed = Vec::new();
    for _ in 0..THREADS {
        for sz in [64 << 10, 128 << 10, 256 << 10, 512 << 10] {
            primed.push(cpu_buffer(device, CpuBuffer::Upload, sz).expect("prime mt"));
        }
    }
    drop(primed);
    for iter in 0..(WARMUP + SAMPLES) {
        let t0 = std::time::Instant::now();
        std::thread::scope(|s| {
            for _ in 0..THREADS {
                s.spawn(|| {
                    let mut csum = 0u64;
                    for &sz in &SIZES {
                        let (buf, ptr) = cpu_buffer(device, CpuBuffer::Upload, sz).expect("mt recycled");
                        // SAFETY: valid mapped range of `sz` bytes.
                        unsafe {
                            debug_assert_eq!(*ptr, 0, "mt recycled buffer must be zeroed");
                            *ptr = 0x22;
                            csum = csum.wrapping_add(u64::from(*ptr));
                            csum = csum.wrapping_add(buf.GetGPUVirtualAddress());
                        }
                        drop(buf);
                    }
                    std::hint::black_box(csum);
                });
            }
        });
        let us = t0.elapsed().as_secs_f64() * 1e6;
        if iter >= WARMUP {
            cand_mt_us.push(us);
        }
    }

    let stats = |v: &mut Vec<f64>| -> (f64, f64, f64) {
        v.sort_by(|a, b| a.total_cmp(b));
        let med = v[v.len() / 2];
        let p95 = v[(v.len() * 95) / 100];
        let iqr = v[(v.len() * 3) / 4] - v[v.len() / 4];
        (med, p95, iqr)
    };
    let (b_med, b_p95, b_iqr) = stats(&mut base_us);
    let (c_med, c_p95, c_iqr) = stats(&mut cand_us);
    let (bm_med, bm_p95, bm_iqr) = stats(&mut base_mt_us);
    let (cm_med, cm_p95, cm_iqr) = stats(&mut cand_mt_us);
    eprintln!(
        "upload_recycle_perf_screen 1T (16 uploads 64-512 KiB, steady-state): baseline med={b_med:.1} us p95={b_p95:.1} us iqr={b_iqr:.1} us | candidate med={c_med:.1} us p95={c_p95:.1} us iqr={c_iqr:.1} us | speedup={:.2}x (new_cuts=0, hits={})",
        b_med / c_med.max(1e-9),
        hits_after - hits_before
    );
    eprintln!(
        "upload_recycle_perf_screen 8T (8x16 uploads 64-512 KiB, contended): baseline med={bm_med:.1} us p95={bm_p95:.1} us iqr={bm_iqr:.1} us | candidate med={cm_med:.1} us p95={cm_p95:.1} us iqr={cm_iqr:.1} us | speedup={:.2}x",
        bm_med / cm_med.max(1e-9),
    );
}
