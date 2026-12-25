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
    assert_eq!(SHARED_BLOCK, 16 << 20);
    assert_eq!(TEX_BLOCK, 16 << 20);
    assert_eq!(MED_TEX_BLOCK, 8 << 20);
    assert_eq!(SMALL_TEX_BLOCK, 4 << 20);
    const { assert!(BUFFER_MOST * 4 <= SHARED_BLOCK) };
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
        // capped at TEXTURE_SPARE_CAP (6 = 96 MiB) unless ripe_ahead asks higher.
        (1u64, 2, DEFAULT_RIPE_BLOCKS),
        (8, 4, DEFAULT_RIPE_BLOCKS),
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
    let deferred = take_from_with_growth(&POOL, 512, 512, true, || Ripe::ALL, || BlockGrowth::Deferred);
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
        if at < pool.block_size {
            taken.push((i, at, pool.block_size));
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
    let resting = || lock(&TEXTURES).resting.len() + lock(&MED_TEXTURES).resting.len();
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

/// Deterministic splitmix64 PRNG for repeatable zero-asset long-play simulations.
fn sim_next(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// Realistic 4-chapter long-play simulator for `Pool::Streamed` (`TEXTURES` + `SMALL`)
/// and `Pool::Shared` (PC-spill L0 commit), exercising the real `Pool<()>` allocator
/// with empirically calibrated 10-min 4K size distributions (`#925`):
/// - 68.0% <= 16 KiB (`SMALL`), 20.0% 16-64 KiB (`SMALL`)
/// - 7.1% 64-256 KiB (`TEXTURES`), 4.2% 256 KiB-1 MiB, 0.7% 1-4 MiB, 0.05% 4-8 MiB
/// - 15% permanent pinned survivors across all 4 chapters + 85% chapter transients
///   (with 57% of chapter transients bindless-slot-blocked for 1 extra chapter)
///
/// Compares `64 MiB` (Baseline) vs `32/16 MiB` (Wave 21B) vs `16/8 MiB` (Wave 22)
/// vs 2-class Lifetime-Segregated (`16/8 MiB` Persistent + Transient ideal) and
/// asserts zero overlapping live spans and strict waste reductions.
#[test]
fn long_play_streamed_texture_and_shared_pool_simulator() {
    use std::collections::BTreeMap;

    #[derive(Clone, Copy)]
    struct TexOp {
        size: u64,
        align: u64,
        small: bool,
        survivor: bool,
        bindless_blocked: bool,
    }

    // Generate deterministic 4-chapter texture workload (~320 MiB working set/chapter,
    // exact empirical size distribution from #925, fast <0.5s in debug builds).
    let mut rng = 0x51a7_2026_0001_u64;
    let mut chapters: Vec<Vec<TexOp>> = Vec::with_capacity(4);
    for ch in 0..4usize {
        let target_bytes: u64 = if ch == 0 { 280 << 20 } else { 320 << 20 };
        let mut ops = Vec::new();
        let mut acc = 0u64;
        while acc < target_bytes {
            let p = (sim_next(&mut rng) % 10_000) as u32;
            let (size, align, small) = if p < 6800 {
                // <= 16 KiB (4 KiB..16 KiB)
                let kb = 4 + (sim_next(&mut rng) % 13);
                (kb << 10, 4 << 10, true)
            } else if p < 8800 {
                // 16..64 KiB
                let kb = 20 + (sim_next(&mut rng) % 45);
                (kb << 10, 4 << 10, true)
            } else if p < 9510 {
                // 64..256 KiB
                let kb = 64 + ((sim_next(&mut rng) % 4) * 64);
                (kb << 10, 64 << 10, false)
            } else if p < 9930 {
                // 256 KiB..1 MiB
                let kb = 256 + ((sim_next(&mut rng) % 13) * 64);
                (kb << 10, 64 << 10, false)
            } else if p < 9995 {
                // 1..4 MiB
                let mb = 1 + (sim_next(&mut rng) % 4);
                (mb << 20, 64 << 10, false)
            } else {
                // 4..8 MiB
                let mb = 5 + (sim_next(&mut rng) % 4);
                (mb << 20, 64 << 10, false)
            };
            let survivor = (sim_next(&mut rng) % 100) < 15;
            let bindless_blocked = !survivor && (sim_next(&mut rng) % 100) < 57;
            ops.push(TexOp { size, align, small, survivor, bindless_blocked });
            acc += size;
        }
        chapters.push(ops);
    }

    struct TexSimResult {
        label: &'static str,
        trough_live_mb: f64,
        trough_heap_mb: f64,
        trough_free_mb: f64,
        waste_pct: f64,
        survivor_pinned_blocks: usize,
        bindless_pinned_blocks: usize,
        spare_empty_blocks: usize,
        reclaimed_blocks: usize,
    }

    let run_tex_sim = |label: &'static str,
                       tex_block: u64,
                       med_cfg: Option<(u64, usize)>,
                       small_block: u64,
                       tex_spares: usize,
                       small_spares: usize,
                       segregate_lifetimes: bool,
                       release_bindless: bool|
     -> TexSimResult {
        let (med_block, med_spares) = med_cfg.unwrap_or((tex_block, tex_spares));
        let mut tex_main: Pool<()> = Pool::with_budget_and_block(tex_spares, &SPARES, tex_block);
        let mut med_main: Pool<()> = Pool::with_budget_and_block(med_spares, &SPARES, med_block);
        let mut small_main: Pool<()> = Pool::with_budget_and_block(small_spares, &SPARES, small_block);
        let mut tex_surv: Pool<()> = Pool::with_budget_and_block(tex_spares, &SPARES, tex_block);
        let mut med_surv: Pool<()> = Pool::with_budget_and_block(med_spares, &SPARES, med_block);
        let mut small_surv: Pool<()> = Pool::with_budget_and_block(small_spares, &SPARES, small_block);

        // Track live pieces + verify zero overlapping spans inside every block.
        let mut live_spans: BTreeMap<(u8, usize, u64), u64> = BTreeMap::new();
        let mut survivors: Vec<(u8, Piece, u64)> = Vec::new();
        let mut bindless_held: Vec<(u8, Piece, u64)> = Vec::new();
        let mut active_transients: Vec<(u8, Piece, u64)> = Vec::new();
        let mut peak_blocks = 0usize;
        let mut tick = 10_000u64;

        let check_insert = |map: &mut BTreeMap<(u8, usize, u64), u64>, pool_id: u8, p: &Piece| {
            let key = (pool_id, p.block, p.start);
            if let Some((&(pid_prev, b_prev, at_prev), &len_prev)) = map.range(..key).next_back()
                && pid_prev == pool_id
                && b_prev == p.block
            {
                assert!(at_prev + len_prev <= p.start, "overlapping live pool spans detected!");
            }
            if let Some((&(pid_next, b_next, at_next), _)) = map.range(key..).next()
                && pid_next == pool_id
                && b_next == p.block
            {
                assert!(p.start + p.len <= at_next, "overlapping live pool spans detected!");
            }
            assert!(map.insert(key, p.len).is_none(), "duplicate live pool span!");
        };

        let mut trough_live_bytes = 0u64;
        let mut trough_heap_bytes = 0u64;
        let mut trough_free_bytes = 0u64;
        let mut trough_surv_pinned = 0usize;
        let mut trough_bindless_pinned = 0usize;
        let mut trough_empty = 0usize;

        for (ch_idx, ch_ops) in chapters.iter().enumerate() {
            // Allocate chapter working set.
            for op in ch_ops {
                let is_med = med_cfg.is_some() && !op.small && op.size <= MED_TEX_MAX;
                let pool_id = match (op.small, is_med, segregate_lifetimes && op.survivor) {
                    (false, false, false) => 0u8,
                    (true, _, false) => 1u8,
                    (false, false, true) => 2u8,
                    (true, _, true) => 3u8,
                    (false, true, false) => 4u8,
                    (false, true, true) => 5u8,
                };
                let pool = match pool_id {
                    0 => &mut tex_main,
                    1 => &mut small_main,
                    2 => &mut tex_surv,
                    3 => &mut small_surv,
                    4 => &mut med_main,
                    _ => &mut med_surv,
                };
                if let Some((piece, _, _)) = pool.take(op.size, op.align, tick, || Some(())) {
                    check_insert(&mut live_spans, pool_id, &piece);
                    if op.survivor {
                        survivors.push((pool_id, piece, op.size));
                    } else if op.bindless_blocked {
                        bindless_held.push((pool_id, piece, op.size));
                    } else {
                        active_transients.push((pool_id, piece, op.size));
                    }
                }
            }
            peak_blocks = peak_blocks.max(
                tex_main.blocks()
                    + med_main.blocks()
                    + small_main.blocks()
                    + tex_surv.blocks()
                    + med_surv.blocks()
                    + small_surv.blocks(),
            );

            // Chapter transition: free previous chapter's unblocked transients +
            // older bindless-held textures from chapter-2, then run 15s of sweeps.
            for (pool_id, piece, _) in active_transients.drain(..) {
                assert!(live_spans.remove(&(pool_id, piece.block, piece.start)).is_some());
                match pool_id {
                    0 => tex_main.give(piece, tick),
                    1 => small_main.give(piece, tick),
                    2 => tex_surv.give(piece, tick),
                    3 => small_surv.give(piece, tick),
                    4 => med_main.give(piece, tick),
                    _ => med_surv.give(piece, tick),
                }
            }
            if release_bindless {
                for (pool_id, piece, _) in bindless_held.drain(..) {
                    assert!(live_spans.remove(&(pool_id, piece.block, piece.start)).is_some());
                    match pool_id {
                        0 => tex_main.give(piece, tick),
                        1 => small_main.give(piece, tick),
                        2 => tex_surv.give(piece, tick),
                        3 => small_surv.give(piece, tick),
                        4 => med_main.give(piece, tick),
                        _ => med_surv.give(piece, tick),
                    }
                }
            } else if ch_idx >= 1 {
                // Release half of older bindless-held textures after 1 chapter delay.
                let release_n = bindless_held.len() / 2;
                for (pool_id, piece, _) in bindless_held.drain(..release_n) {
                    assert!(live_spans.remove(&(pool_id, piece.block, piece.start)).is_some());
                    match pool_id {
                        0 => tex_main.give(piece, tick),
                        1 => small_main.give(piece, tick),
                        2 => tex_surv.give(piece, tick),
                        3 => small_surv.give(piece, tick),
                        4 => med_main.give(piece, tick),
                        _ => med_surv.give(piece, tick),
                    }
                }
            }
            // Simulate 16 seconds of 2s sweeps (`REST = 500ms`, `min_idle_ms = 10_000ms`),
            // byte-paced (`64 MiB / sweep` equivalent) so steady-state fragmentation is clear.
            let tex_drop = ((64u64 << 20) / tex_block).max(2) as usize;
            let med_drop = ((64u64 << 20) / med_block).max(2) as usize;
            let small_drop = ((64u64 << 20) / small_block).max(2) as usize;
            for _ in 0..10 {
                tick += 2_000;
                tex_main.reclaim_paced(tick, tex_spares, true, tex_drop, 10_000);
                med_main.reclaim_paced(tick, med_spares, true, med_drop, 10_000);
                small_main.reclaim_paced(tick, small_spares, true, small_drop, 10_000);
                tex_surv.reclaim_paced(tick, tex_spares, true, tex_drop, 10_000);
                med_surv.reclaim_paced(tick, med_spares, true, med_drop, 10_000);
                small_surv.reclaim_paced(tick, small_spares, true, small_drop, 10_000);
            }

            // Capture post-chapter trough snapshot on the final chapter transition.
            if ch_idx == 3 {
                let mut surv_blocks: std::collections::HashSet<(u8, usize)> = Default::default();
                let mut bind_blocks: std::collections::HashSet<(u8, usize)> = Default::default();
                for &(pid, ref p, sz) in &survivors {
                    surv_blocks.insert((pid, p.block));
                    trough_live_bytes += sz;
                }
                for &(pid, ref p, sz) in &bindless_held {
                    bind_blocks.insert((pid, p.block));
                    trough_live_bytes += sz;
                }
                trough_surv_pinned = surv_blocks.len();
                trough_bindless_pinned = bind_blocks.difference(&surv_blocks).count();
                let pools = [
                    (&tex_main, tex_block),
                    (&med_main, med_block),
                    (&small_main, small_block),
                    (&tex_surv, tex_block),
                    (&med_surv, med_block),
                    (&small_surv, small_block),
                ];
                for (p, bsz) in pools {
                    let c = p.census();
                    trough_heap_bytes += c.blocks * bsz;
                    trough_free_bytes += c.free;
                    trough_empty += c.empty as usize;
                }
            }
        }

        let final_blocks = tex_main.blocks()
            + med_main.blocks()
            + small_main.blocks()
            + tex_surv.blocks()
            + med_surv.blocks()
            + small_surv.blocks();
        let reclaimed = peak_blocks.saturating_sub(final_blocks);
        let live_mb = trough_live_bytes as f64 / 1_048_576.0;
        let heap_mb = trough_heap_bytes as f64 / 1_048_576.0;
        let free_mb = trough_free_bytes as f64 / 1_048_576.0;
        let waste_pct = if heap_mb > 0.0 { 100.0 * free_mb / heap_mb } else { 0.0 };
        TexSimResult {
            label,
            trough_live_mb: live_mb,
            trough_heap_mb: heap_mb,
            trough_free_mb: free_mb,
            waste_pct,
            survivor_pinned_blocks: trough_surv_pinned,
            bindless_pinned_blocks: trough_bindless_pinned,
            spare_empty_blocks: trough_empty,
            reclaimed_blocks: reclaimed,
        }
    };

    let r_64 = run_tex_sim("Baseline 64/64 MiB", 64 << 20, None, 64 << 20, 3, 1, false, false);
    let r_32 = run_tex_sim("Wave 21B 32/16 MiB", 32 << 20, None, 16 << 20, 4, 2, false, false);
    let r_16 = run_tex_sim("Wave 22  16/8  MiB", 16 << 20, None, 8 << 20, 6, 4, false, false);
    let r_w23 = run_tex_sim(
        "Wave 23 16/8/4 MiB",
        TEX_BLOCK,
        Some((MED_TEX_BLOCK, MED_SPARE_CAP)),
        SMALL_TEX_BLOCK,
        TEXTURE_SPARE_CAP,
        SMALL_SPARE_CAP,
        false,
        false,
    );
    let r_w23_unmap = run_tex_sim(
        "Wave 23 + UnmapBind",
        TEX_BLOCK,
        Some((MED_TEX_BLOCK, MED_SPARE_CAP)),
        SMALL_TEX_BLOCK,
        TEXTURE_SPARE_CAP,
        SMALL_SPARE_CAP,
        false,
        true,
    );
    let r_ideal = run_tex_sim(
        "Ideal 3-Tier+2Cls",
        TEX_BLOCK,
        Some((MED_TEX_BLOCK, MED_SPARE_CAP)),
        SMALL_TEX_BLOCK,
        TEXTURE_SPARE_CAP,
        SMALL_SPARE_CAP,
        true,
        true,
    );

    eprintln!("\n=== [SIM-1] 4-Chapter Streamed Texture Pool (N=4 chapters, 15% survivors, 57% bindless-held) ===");
    for r in [&r_64, &r_32, &r_16, &r_w23, &r_w23_unmap, &r_ideal] {
        eprintln!(
            "  {:<20} | live={:6.0} MB | heap={:6.0} MB | stranded_free={:6.0} MB ({:4.1}%) | surv_blks={:3} bind_blks={:3} empty={:2} | reclaimed={:3}",
            r.label, r.trough_live_mb, r.trough_heap_mb, r.trough_free_mb, r.waste_pct,
            r.survivor_pinned_blocks, r.bindless_pinned_blocks, r.spare_empty_blocks, r.reclaimed_blocks
        );
    }

    // Hard regression assertions: Wave 23 (16/8/4 MiB 3-tier) must beat 64/64 MiB and
    // 16/8 MiB 2-tier on stranded free slack, and unmapped-bindless release cuts heap further.
    assert!(
        r_16.trough_free_mb < r_64.trough_free_mb,
        "16/8 MiB must reduce stranded texture free slack vs 64/64 MiB ({:.0} vs {:.0} MB)",
        r_16.trough_free_mb, r_64.trough_free_mb
    );
    assert!(
        r_w23.trough_heap_mb < r_64.trough_heap_mb,
        "Wave 23 3-tier (16/8/4 MiB) must beat 64/64 MiB baseline heap ({:.0} vs {:.0} MB)",
        r_w23.trough_heap_mb, r_64.trough_heap_mb
    );
    assert!(
        r_w23_unmap.trough_heap_mb < r_16.trough_heap_mb,
        "Wave 23 3-tier + unmapped-bindless release must materially cut total heap vs Wave 22 ({:.0} vs {:.0} MB)",
        r_w23_unmap.trough_heap_mb, r_16.trough_heap_mb
    );
    assert!(
        r_ideal.trough_heap_mb < r_w23_unmap.trough_heap_mb,
        "Ideal 2-class lifetime segregation proves remaining survivor-pinning gap ({:.0} vs {:.0} MB)",
        r_ideal.trough_heap_mb, r_w23_unmap.trough_heap_mb
    );
    assert!(
        r_ideal.trough_free_mb < r_16.trough_free_mb,
        "2-class + bindless release must expose remaining pinning gap ({:.0} vs {:.0} MB)",
        r_ideal.trough_free_mb, r_16.trough_free_mb
    );

    // Part 2: `Pool::Shared` PC-spill burst (`64 MiB` vs `16 MiB` SHARED_BLOCK).
    let run_shared_sim = |block_sz: u64| -> (f64, f64) {
        let mut p: Pool<()> = Pool::with_budget_and_block(BUFFERS_KEPT, &SPARES, block_sz);
        let mut live = Vec::new();
        let mut rng2 = 0xfeed_face_0002_u64;
        let mut tick = 1_000u64;
        // Spill 120 transient 4 MiB windows (480 MiB), keep 12 scattered survivors (48 MiB).
        for i in 0..120usize {
            let sz = if sim_next(&mut rng2).is_multiple_of(3) { 6 << 20 } else { 4 << 20 };
            if let Some((piece, _, _)) = p.take(sz, 64 << 10, tick, || Some(())) {
                live.push((piece, i % 10 == 0, sz));
            }
        }
        let mut live_bytes = 0u64;
        for (piece, keep, sz) in live {
            if keep {
                live_bytes += sz;
            } else {
                p.give(piece, tick);
            }
        }
        for _ in 0..8 {
            tick += 2_000;
            p.reclaim_paced(tick, 1, true, 4, 5_000);
        }
        let heap_mb = ((p.blocks() as u64) * block_sz) as f64 / 1_048_576.0;
        let live_mb = live_bytes as f64 / 1_048_576.0;
        (live_mb, heap_mb)
    };
    let (s_live, s_64) = run_shared_sim(64 << 20);
    let (_, s_16) = run_shared_sim(SHARED_BLOCK);
    eprintln!(
        "=== [SIM-2] Pool::Shared PC-Spill Burst (live={s_live:.0} MB): 64 MiB={s_64:.0} MB -> 16 MiB={s_16:.0} MB (saved {:.0} MB / {:.1}x) ===",
        s_64 - s_16,
        s_64 / s_16.max(1.0),
    );
    assert!(s_16 < s_64 * 0.65, "16 MiB SHARED_BLOCK must slash PC-spill L0 commit amplification");
}

/// Realistic 4-chapter long-play simulator for `BAR_HEAPS` (`64 MiB` vs `24 MiB` vs
/// `12 MiB` + superseded-tail eviction + sparse-heap eviction bias vs 2-class
/// lifetime-segregated ideal) AND 12 GB / 16 GB / 24 GB `VramZone` hysteresis.
#[test]
fn long_play_bar_heap_fragmentation_and_vram_zone_simulator() {
    use std::collections::BTreeMap;

    #[derive(Clone)]
    struct SimBarBlock {
        id: u64,
        size: u64,
        bump: u64,
        free: Vec<(u64, u64)>,
        cached: Vec<(u64, u64, u64)>, // (offset, len, cached_at_ms)
        in_use: u64,
        empty_since_ms: u64,
        size_class: u8, // 0 = Exact4M, 1 = Exact6M, 2 = Tail
        tier: u8,       // 0 = Resident, 1 = Transient
    }

    impl SimBarBlock {
        fn new(id: u64, size: u64, size_class: u8, tier: u8) -> Self {
            Self {
                id,
                size,
                bump: 0,
                free: Vec::new(),
                cached: Vec::new(),
                in_use: 0,
                empty_since_ms: 0,
                size_class,
                tier,
            }
        }
        fn free_bytes(&self) -> u64 {
            self.size - self.in_use
        }
        fn alloc_cached(&mut self, len: u64) -> Option<u64> {
            let pos = self.cached.iter().position(|&(_, l, _)| l == len)?;
            let (off, _, _) = self.cached.swap_remove(pos);
            self.in_use += len;
            self.empty_since_ms = 0;
            Some(off)
        }
        fn can_fit_direct(&self, len: u64) -> bool {
            self.bump + len <= self.size || self.free.iter().any(|&(_, l)| l >= len)
        }
        fn can_fit_after_drain(&self, len: u64) -> bool {
            if self.can_fit_direct(len) {
                return true;
            }
            if self.cached.is_empty() || self.free_bytes() < len {
                return false;
            }
            let mut spans: Vec<(u64, u64)> = Vec::with_capacity(self.free.len() + self.cached.len() + 1);
            spans.extend_from_slice(&self.free);
            for &(o, l, _) in &self.cached {
                spans.push((o, l));
            }
            if self.bump < self.size {
                spans.push((self.bump, self.size - self.bump));
            }
            spans.sort_unstable_by_key(|&(o, _)| o);
            let (mut co, mut cl) = (0u64, 0u64);
            for (o, l) in spans {
                if cl > 0 && co + cl == o {
                    cl += l;
                } else {
                    co = o;
                    cl = l;
                }
                if cl >= len {
                    return true;
                }
            }
            false
        }
        fn free_range(&mut self, off: u64, len: u64) {
            let pos = self.free.partition_point(|&(o, _)| o < off);
            self.free.insert(pos, (off, len));
            // Coalesce neighbours.
            if pos + 1 < self.free.len() && self.free[pos].0 + self.free[pos].1 == self.free[pos + 1].0 {
                self.free[pos].1 += self.free[pos + 1].1;
                self.free.remove(pos + 1);
            }
            if pos > 0 && self.free[pos - 1].0 + self.free[pos - 1].1 == self.free[pos].0 {
                self.free[pos - 1].1 += self.free[pos].1;
                self.free.remove(pos);
            }
            while let Some(&(o, l)) = self.free.last()
                && o + l == self.bump
            {
                self.bump = o;
                self.free.pop();
            }
        }
        fn drain_cached_into_free(&mut self) {
            let drained = std::mem::take(&mut self.cached);
            for (o, l, _) in drained {
                self.free_range(o, l);
            }
        }
        fn drain_idle_cached(&mut self, now_ms: u64, idle_ms: u64) {
            let mut i = 0;
            while i < self.cached.len() {
                if now_ms.saturating_sub(self.cached[i].2) >= idle_ms {
                    let (o, l, _) = self.cached.swap_remove(i);
                    self.free_range(o, l);
                } else {
                    i += 1;
                }
            }
        }
        fn alloc_direct(&mut self, len: u64) -> Option<u64> {
            if let Some((idx, _)) = self
                .free
                .iter()
                .enumerate()
                .filter(|&(_, &(_, l))| l >= len)
                .min_by_key(|&(_, &(_, l))| l)
            {
                let (off, flen) = self.free[idx];
                if flen == len {
                    self.free.remove(idx);
                } else {
                    self.free[idx] = (off + len, flen - len);
                }
                self.in_use += len;
                self.empty_since_ms = 0;
                return Some(off);
            }
            if self.bump + len <= self.size {
                let off = self.bump;
                self.bump += len;
                self.in_use += len;
                self.empty_since_ms = 0;
                return Some(off);
            }
            None
        }
        fn release(&mut self, off: u64, len: u64, now_ms: u64) {
            self.in_use -= len;
            self.cached.push((off, len, now_ms));
            if self.in_use == 0 {
                self.empty_since_ms = now_ms;
            }
        }
    }

    struct SimBarPool {
        heap_bytes: u64,
        next_id: u64,
        blocks: Vec<SimBarBlock>,
        reclaimed: usize,
        live_audit: BTreeMap<(u64, u64), u64>, // (heap_id, offset) -> len
    }

    impl SimBarPool {
        fn new(heap_bytes: u64) -> Self {
            Self { heap_bytes, next_id: 1, blocks: Vec::new(), reclaimed: 0, live_audit: BTreeMap::new() }
        }
        fn alloc_excluding(
            &mut self,
            len: u64,
            segregated: bool,
            tier: u8,
            existing_only: bool,
            exclude_ids: &std::collections::HashSet<u64>,
        ) -> Option<(u64, u64)> {
            let size_class: u8 = if len == (4 << 20) {
                0
            } else if len == (6 << 20) {
                1
            } else {
                2
            };
            let try_match = |pool: &mut Self,
                             pred: &dyn Fn(&SimBarBlock) -> bool,
                             rank: &dyn Fn(&SimBarBlock) -> (u32, u64)|
             -> Option<(u64, u64)> {
                // 1. Exact cached_slots hit in fullest matching non-empty block.
                if let Some((i, _)) = pool
                    .blocks
                    .iter()
                    .enumerate()
                    .filter(|(_, b)| {
                        b.in_use > 0
                            && !exclude_ids.contains(&b.id)
                            && pred(b)
                            && b.cached.iter().any(|&(_, l, _)| l == len)
                    })
                    .max_by_key(|(_, b)| rank(b))
                {
                    let off = pool.blocks[i].alloc_cached(len).unwrap();
                    let id = pool.blocks[i].id;
                    pool.audit_insert(id, off, len);
                    return Some((id, off));
                }
                // 2. Direct fit in fullest matching non-empty block.
                if let Some((i, _)) = pool
                    .blocks
                    .iter()
                    .enumerate()
                    .filter(|(_, b)| {
                        b.in_use > 0 && !exclude_ids.contains(&b.id) && pred(b) && b.can_fit_direct(len)
                    })
                    .max_by_key(|(_, b)| rank(b))
                {
                    let off = pool.blocks[i].alloc_direct(len).unwrap();
                    let id = pool.blocks[i].id;
                    pool.audit_insert(id, off, len);
                    return Some((id, off));
                }
                // 3. Loop matching non-empty blocks sorted by rank descending with `can_fit_after_drain`.
                let mut order: Vec<usize> = pool
                    .blocks
                    .iter()
                    .enumerate()
                    .filter(|(_, b)| {
                        b.in_use > 0
                            && !exclude_ids.contains(&b.id)
                            && pred(b)
                            && !b.cached.is_empty()
                            && b.can_fit_after_drain(len)
                    })
                    .map(|(i, _)| i)
                    .collect();
                order.sort_unstable_by_key(|&i| std::cmp::Reverse(rank(&pool.blocks[i])));
                for i in order {
                    pool.blocks[i].drain_cached_into_free();
                    if let Some(off) = pool.blocks[i].alloc_direct(len) {
                        let id = pool.blocks[i].id;
                        pool.audit_insert(id, off, len);
                        return Some((id, off));
                    }
                }
                None
            };
            if segregated {
                // Size-class affinity with same-tier tie-breaker, then ANY fitting
                // existing block — NEVER opens a new heap while existing BAR heaps have a hole!
                if let Some(hit) = try_match(
                    self,
                    &|b| b.size_class == size_class,
                    &|b| (u32::from(b.tier == tier), b.in_use),
                ) {
                    return Some(hit);
                }
            }
            if let Some(hit) = try_match(self, &|_| true, &|b| (0, b.in_use)) {
                return Some(hit);
            }
            if existing_only {
                return None;
            }
            // 4. Warm empty block (in_use == 0) matching exact `block_bytes` when exact_fit.
            let block_bytes = if self.heap_bytes == 0 {
                if len <= (4 << 20) { 4 << 20 } else { 6 << 20 }
            } else {
                self.heap_bytes
            };
            if let Some(i) = self
                .blocks
                .iter()
                .position(|b| b.in_use == 0 && b.size == block_bytes && !exclude_ids.contains(&b.id))
            {
                self.blocks[i].size_class = size_class;
                self.blocks[i].tier = tier;
                self.blocks[i].drain_cached_into_free();
                if let Some(off) = self.blocks[i].alloc_direct(len) {
                    let id = self.blocks[i].id;
                    self.audit_insert(id, off, len);
                    return Some((id, off));
                }
            }
            // 5. New heap block.
            let id = self.next_id;
            self.next_id += 1;
            let mut blk = SimBarBlock::new(id, block_bytes, size_class, tier);
            let off = blk.alloc_direct(len).unwrap();
            self.blocks.push(blk);
            self.audit_insert(id, off, len);
            Some((id, off))
        }
        fn audit_insert(&mut self, id: u64, off: u64, len: u64) {
            if let Some((&(prev_id, prev_off), &prev_len)) = self.live_audit.range(..(id, off)).next_back()
                && prev_id == id
            {
                assert!(prev_off + prev_len <= off, "BAR heap overlap detected!");
            }
            if let Some((&(next_id, next_off), _)) = self.live_audit.range((id, off)..).next()
                && next_id == id
            {
                assert!(off + len <= next_off, "BAR heap overlap detected!");
            }
            assert!(self.live_audit.insert((id, off), len).is_none(), "BAR duplicate live slot!");
        }
        fn free(&mut self, id: u64, off: u64, len: u64, now_ms: u64) {
            assert!(self.live_audit.remove(&(id, off)).is_some(), "BAR double-free detected!");
            let blk = self.blocks.iter_mut().find(|b| b.id == id).expect("heap block exists");
            blk.release(off, len, now_ms);
        }
        fn trim(&mut self, now_ms: u64, byte_paced: bool) {
            for b in &mut self.blocks {
                b.drain_idle_cached(now_ms, 10_000);
            }
            // Match `trim_bar_heaps`: either fixed 1 block/sweep (`!dropped_one`,
            // which drains only 6 MiB/s at 12 MiB blocks!) or byte-paced
            // `64 MiB/sweep` (`>= 1` block/sweep, keeping drain rate constant at 32 MiB/s).
            let max_drop = if byte_paced {
                let unit = if self.heap_bytes == 0 { 4 << 20 } else { self.heap_bytes };
                ((64u64 << 20) / unit).max(1) as usize
            } else {
                1usize
            };
            let mut kept_empty = 0usize;
            let mut dropped = 0usize;
            let mut i = 0;
            while i < self.blocks.len() {
                let b = &self.blocks[i];
                if b.in_use == 0 {
                    if kept_empty == 0 {
                        kept_empty += 1;
                        i += 1;
                    } else if now_ms.saturating_sub(b.empty_since_ms) >= 10_000 && dropped < max_drop {
                        self.blocks.swap_remove(i);
                        dropped += 1;
                        self.reclaimed += 1;
                    } else {
                        i += 1;
                    }
                } else {
                    i += 1;
                }
            }
        }
        fn totals(&self) -> (u64, u64, usize) {
            let live: u64 = self.blocks.iter().map(|b| b.in_use).sum();
            let heap: u64 = self.blocks.iter().map(|b| b.size).sum();
            let empty_left = self.blocks.iter().filter(|b| b.in_use == 0).count();
            (live, heap, empty_left)
        }
    }

    // Build deterministic 4-chapter BAR loose-window workload (~4,200 MiB peak, 15% survivors).
    #[derive(Clone, Copy)]
    struct WinOp {
        len: u64,
        survivor: bool,
        grows_tail: bool,
    }
    let mut rng = 0xba40_2026_0003_u64;
    let mut chapters: Vec<Vec<WinOp>> = Vec::with_capacity(4);
    for ch in 0..4u64 {
        let mut ops = Vec::new();
        let mut acc = 0u64;
        let target: u64 = if ch == 0 { 3_400 << 20 } else { 3_800 << 20 };
        while acc < target {
            let p = (sim_next(&mut rng) % 100) as u32;
            let (len, grows_tail) = if p < 45 {
                (4 << 20, false)
            } else if p < 80 {
                (6 << 20, false)
            } else {
                // 256 KiB..3.75 MiB tail, half grow into 4 MiB in the same cell.
                let steps = 1 + (sim_next(&mut rng) % 15);
                (steps * (256 << 10), sim_next(&mut rng).is_multiple_of(2))
            };
            let survivor = (sim_next(&mut rng) % 100) < 15;
            ops.push(WinOp { len, survivor, grows_tail });
            acc += if grows_tail { 4 << 20 } else { len };
        }
        chapters.push(ops);
    }

    struct BarSimResult {
        label: &'static str,
        peak_heap_mb: f64,
        trough_live_mb: f64,
        trough_heap_mb: f64,
        waste_mb: f64,
        waste_pct: f64,
        reclaimed: usize,
        empty_left: usize,
    }

    let run_bar_sim = |label: &'static str,
                       heap_bytes: u64,
                       evict_superseded_tails: bool,
                       sparse_bias: bool,
                       segregate_lifetimes: bool,
                       byte_paced_trim: bool,
                       zero_oracle: bool|
     -> BarSimResult {
        let mut main_pool = SimBarPool::new(heap_bytes);
        let mut surv_pool = SimBarPool::new(heap_bytes);
        // (is_surv_pool, heap_id, off, len, last_used_ms, is_survivor)
        let mut live_wins: Vec<(bool, u64, u64, u64, u64, bool)> = Vec::new();
        let mut tick = 10_000u64;
        let mut peak_heap_bytes = 0u64;

        for (ch_idx, ch_ops) in chapters.iter().enumerate() {
            // Zero-oracle tier: boot chapter (`ch_idx == 0`) -> Resident (0),
            // post-boot chapters -> Transient (1).
            let tier: u8 = if ch_idx == 0 { 0 } else { 1 };
            let empty_excl = std::collections::HashSet::new();
            for op in ch_ops {
                let use_surv = segregate_lifetimes && op.survivor;
                let pool = if use_surv { &mut surv_pool } else { &mut main_pool };
                if op.grows_tail {
                    let (id1, off1) = pool.alloc_excluding(op.len, zero_oracle, tier, false, &empty_excl).unwrap();
                    let (id2, off2) = pool.alloc_excluding(4 << 20, zero_oracle, tier, false, &empty_excl).unwrap();
                    if evict_superseded_tails {
                        // Immediate/1s superseded-tail eviction (`#924`).
                        pool.free(id1, off1, op.len, tick);
                    } else {
                        live_wins.push((use_surv, id1, off1, op.len, tick, false));
                    }
                    live_wins.push((use_surv, id2, off2, 4 << 20, tick, op.survivor));
                } else {
                    let (id, off) = pool.alloc_excluding(op.len, zero_oracle, tier, false, &empty_excl).unwrap();
                    live_wins.push((use_surv, id, off, op.len, tick, op.survivor));
                }
            }
            let (_, h1, _) = main_pool.totals();
            let (_, h2, _) = surv_pool.totals();
            peak_heap_bytes = peak_heap_bytes.max(h1 + h2);

            // Chapter transition: free non-survivor windows of previous chapters.
            // With `sparse_bias`, idle windows in sparse heaps (in_use <= 4 MiB) also evict at 10s
            // instead of lingering 60s.
            tick += 12_000;
            let sparse_ids: std::collections::HashSet<u64> = if sparse_bias {
                main_pool
                    .blocks
                    .iter()
                    .filter(|b| b.in_use > 0 && b.in_use <= (4 << 20))
                    .map(|b| b.id)
                    .collect()
            } else {
                Default::default()
            };
            let mut kept = Vec::with_capacity(live_wins.len());
            for (use_surv, id, off, len, born, is_surv) in live_wins.drain(..) {
                let age = tick.saturating_sub(born);
                let evict_transient = !is_surv && (age >= 12_000 || (sparse_bias && sparse_ids.contains(&id)));
                // Also allow old non-current-chapter survivors in sparse heaps to remain pinned (never evict live survivors!).
                if evict_transient && ch_idx < 4 {
                    if use_surv {
                        surv_pool.free(id, off, len, tick);
                    } else {
                        main_pool.free(id, off, len, tick);
                    }
                } else {
                    kept.push((use_surv, id, off, len, born, is_surv));
                }
            }
            live_wins = kept;

            // Simulate 120 seconds of 2s sweeps after chapter transition (60 sweeps)
            // so steady-state fragmentation is cleanly separated from trim-rate throttling.
            for _ in 0..60 {
                tick += 2_000;
                // Wave 23 Zero-Oracle sparse-heap compaction: relocate up to 8 (or 24
                // when slack > 512 MiB) live windows/sweep out of the sparsest half of
                // sparse blocks into ALREADY-ALLOCATED fuller non-victim blocks
                // (`existing_only = true` -> mathematically zero heap bloat!).
                if zero_oracle && !segregate_lifetimes {
                    let (live_b, heap_b, _) = main_pool.totals();
                    let slack = heap_b.saturating_sub(live_b);
                    let limit = if slack > (512 << 20) {
                        main_pool.heap_bytes / 2
                    } else {
                        4 << 20
                    };
                    let mut sparse: Vec<(u64, u64)> = main_pool
                        .blocks
                        .iter()
                        .filter(|b| b.in_use > 0 && b.in_use <= limit)
                        .map(|b| (b.in_use, b.id))
                        .collect();
                    if sparse.len() >= 2 {
                        sparse.sort_unstable_by_key(|&(used, _)| used);
                        let half = sparse.len() / 2;
                        let victims: std::collections::HashSet<u64> =
                            sparse.into_iter().take(half).map(|(_, id)| id).collect();
                        let cap = if slack > (512 << 20) { 24 } else { 8 };
                        let mut moved = 0usize;
                        for w in &mut live_wins {
                            if moved >= cap {
                                break;
                            }
                            if !w.0 && victims.contains(&w.1) {
                                let (old_id, old_off, wlen) = (w.1, w.2, w.3);
                                if let Some((new_id, new_off)) =
                                    main_pool.alloc_excluding(wlen, true, 0, true, &victims)
                                {
                                    main_pool.free(old_id, old_off, wlen, tick);
                                    w.1 = new_id;
                                    w.2 = new_off;
                                    moved += 1;
                                }
                            }
                        }
                    }
                }
                main_pool.trim(tick, byte_paced_trim);
                surv_pool.trim(tick, byte_paced_trim);
            }
        }

        let (l1, h1, e1) = main_pool.totals();
        let (l2, h2, e2) = surv_pool.totals();
        let live_mb = (l1 + l2) as f64 / 1_048_576.0;
        let heap_mb = (h1 + h2) as f64 / 1_048_576.0;
        let waste_mb = (heap_mb - live_mb).max(0.0);
        let waste_pct = if heap_mb > 0.0 { 100.0 * waste_mb / heap_mb } else { 0.0 };
        BarSimResult {
            label,
            peak_heap_mb: peak_heap_bytes as f64 / 1_048_576.0,
            trough_live_mb: live_mb,
            trough_heap_mb: heap_mb,
            waste_mb,
            waste_pct,
            reclaimed: main_pool.reclaimed + surv_pool.reclaimed,
            empty_left: e1 + e2,
        }
    };

    let b_64 = run_bar_sim("Baseline 64 MiB (1/swp)", 64 << 20, false, false, false, false, false);
    let b_24 = run_bar_sim("Wave 21B 24 MiB (1/swp)", 24 << 20, false, false, false, false, false);
    let b_12_1 = run_bar_sim("Wave 22  12 MiB (1/swp)", 12 << 20, true, true, false, false, false);
    let b_12_bp = run_bar_sim("Wave 22  12 MiB (64M/sw)", 12 << 20, true, true, false, true, false);
    // Exact-fit 4 MiB / 6 MiB `BAR_HEAPS` (`heap_bytes == 0` sentinel, `zero_oracle == false` =
    // ZERO compaction, proving even 100% unmovable `HostHeap::kept` survivors pin ~1% slack!).
    let b_w23 = run_bar_sim("Wave 23  ExactFit 4M/6M", 0, true, true, false, true, false);
    let b_seg = run_bar_sim("Ideal Oracle 2-Class 12M", 12 << 20, true, true, true, true, true);

    eprintln!("\n=== [SIM-3] 4-Chapter BAR_HEAPS Loose-Window Pool (15% unmovable survivors, 4/6 MiB + growing tails) ===");
    for r in [&b_64, &b_24, &b_12_1, &b_12_bp, &b_w23, &b_seg] {
        eprintln!(
            "  {:<25} | peak={:6.0} MB | live={:6.0} MB | heap={:6.0} MB | waste={:6.0} MB ({:4.1}%) | reclaimed={:4} | empty={:3}",
            r.label, r.peak_heap_mb, r.trough_live_mb, r.trough_heap_mb, r.waste_mb, r.waste_pct, r.reclaimed, r.empty_left
        );
    }

    assert!(
        b_w23.peak_heap_mb <= b_12_bp.peak_heap_mb + 24.0,
        "Wave 23 ExactFit 4M/6M must NOT bloat peak BAR_HEAPS vs Wave 22 ({:.0} vs {:.0} MB)",
        b_w23.peak_heap_mb, b_12_bp.peak_heap_mb
    );
    assert!(
        b_w23.waste_pct < 5.0,
        "Wave 23 ExactFit 4M/6M must drop waste% below 5% even with 100% unmovable survivors ({:.1}%)",
        b_w23.waste_pct
    );

    assert!(
        b_12_bp.waste_pct < b_64.waste_pct,
        "12 MiB BAR_HEAPS + byte-paced trim must cut waste% vs 64 MiB ({:.1}% vs {:.1}%)",
        b_12_bp.waste_pct, b_64.waste_pct
    );
    assert!(
        b_12_bp.waste_pct < b_24.waste_pct,
        "12 MiB BAR_HEAPS + byte-paced trim must cut waste% vs 24 MiB ({:.1}% vs {:.1}%)",
        b_12_bp.waste_pct, b_24.waste_pct
    );
    assert!(
        b_w23.waste_pct < b_12_bp.waste_pct,
        "Wave 23 ExactFit 4M/6M must cut waste% vs Wave 22 12 MiB ({:.1}% vs {:.1}%)",
        b_w23.waste_pct, b_12_bp.waste_pct
    );

    // Part 4: 12 GB / 16 GB / 24 GB `VramZone` Hysteresis & Stability Simulation
    // under +/- 256 MiB jitter and a -2 GiB external WDDM desktop budget dip.
    eprintln!("\n=== [SIM-4] 12/16/24 GB VramZone Hysteresis & Zero-Thrash Check ===");
    for (name, budget_gib, steady_used_gib) in [
        ("12 GB GPU (11.2 GiB)", 11_468u64 << 20, 9_800u64 << 20),
        ("16 GB GPU (14.8 GiB)", 15_155u64 << 20, 13_400u64 << 20),
        ("24 GB GPU (22.5 GiB)", 23_040u64 << 20, 17_800u64 << 20),
    ] {
        let mut zone = crate::host::VramZone::Green;
        let mut transitions = 0usize;
        // Oscillate +/- 256 MiB around steady_used_gib for 40 ticks -> must NOT flip-flop!
        for step in 0..40u64 {
            let delta = if step % 2 == 0 { 256u64 << 20 } else { 0 };
            let next = crate::host::vram_zone_step(zone, budget_gib, steady_used_gib + delta);
            if next != zone {
                transitions += 1;
                zone = next;
            }
        }
        assert!(
            transitions <= 1,
            "{name} thrashing under +/-256 MiB jitter: {transitions} transitions"
        );
        // Simulate a -2 GiB external WDDM dip (e.g. Chrome video decode).
        let dipped = crate::host::vram_zone_step(zone, budget_gib - (2 << 30), steady_used_gib);
        eprintln!(
            "  {:<22} | steady_zone={:?} (jitter_flips={}) | after -2 GiB dip -> {:?}",
            name, zone, transitions, dipped
        );
        // On 24 GB GPU at 17.8 GiB used, even after a -2 GiB dip (20.5 GiB budget),
        // 2.7 GiB remains free -> must stay Green and NEVER trigger the 90% PC-spill cliff!
        if budget_gib >= (22 << 30) {
            assert_eq!(dipped, crate::host::VramZone::Green);
        }
    }
}

#[test]
fn w1_take_reuse_only_concurrent_race_never_grows_and_release_unused_restores_immediately() {
    use std::sync::{Arc, Barrier};
    // Seed a single-block pool with exactly 1 block of size `BLOCK` and `BLOCK / 2` free.
    let pool: Arc<Mutex<Pool<u32>>> = Arc::new(Mutex::new(Pool::new(1)));
    {
        let mut p = pool.lock().unwrap();
        let _ = p.add(77, 0);
        // Take first half so only 1 slice of `BLOCK / 2` remains free.
        let _held = p.take_reuse_only(BLOCK / 2, 1, 0, Ripe::ALL).expect("seed half");
        assert_eq!(p.free_bytes, BLOCK / 2);
        assert_eq!(p.blocks.len(), 1);
    }

    // Two concurrent threads race for the single remaining `BLOCK / 2` slice via `take_reuse_only`:
    // exactly 1 MUST succeed, 0 heap growth, and returning unused restores `free_bytes` immediately!
    let barrier = Arc::new(Barrier::new(2));
    let mut handles = Vec::new();
    for _ in 0..2 {
        let p = pool.clone();
        let b = barrier.clone();
        handles.push(std::thread::spawn(move || {
            b.wait();
            p.lock().unwrap().take_reuse_only(BLOCK / 2, 1, 0, Ripe::ALL)
        }));
    }
    let mut wins = Vec::new();
    for h in handles {
        if let Some((piece, mem, _)) = h.join().unwrap() {
            wins.push((piece, mem));
        }
    }
    assert_eq!(wins.len(), 1, "exactly one racer may win the single free slice");
    assert_eq!(wins[0].1, 77);
    {
        let mut p = pool.lock().unwrap();
        assert_eq!(p.blocks.len(), 1, "take_reuse_only must NEVER allocate a second block");
        assert_eq!(p.free_bytes, 0);
        // Dropping an unused reservation via `release_unused` restores `free_bytes` immediately (0 REST wait).
        p.release_unused(wins[0].0);
        assert_eq!(p.free_bytes, BLOCK / 2);
        assert!(p.take_reuse_only(BLOCK / 2, 1, 0, Ripe::ALL).is_some());
    }
}
