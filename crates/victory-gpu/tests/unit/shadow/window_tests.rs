use super::{
    WINDOW, cover, default_card_limits_mb, grid, holder, longest_tail, named_window, reach_of,
    resolve_card_limits, tail_of, unsized_window, window_of,
};

#[test]
fn small_card_copy_burst_can_displace_a_large_buffer() {
    use super::{AtomicU64, card_copy_size_allowed, reserve_card_copy_bytes};
    const MIB: u64 = 1 << 20;
    const LARGE: u64 = 64 * MIB;
    // Use the RTX 4060's reported DXGI budget from #946, with synthetic requests.
    let (default_min, limit) = resolve_card_limits(Some(7189 * MIB), None, None);
    let run = |minimum| {
        let bytes = AtomicU64::new(0);
        let admit = |size| {
            card_copy_size_allowed(size, minimum) && reserve_card_copy_bytes(&bytes, size, limit)
        };
        let small_copies = (0..1536).filter(|_| admit(MIB)).count();
        let large_admitted = admit(LARGE);
        (small_copies, large_admitted, bytes.into_inner())
    };

    // The launcher's 64 KiB minimum spends the allowance before the large copy arrives.
    assert_eq!(run(64 << 10), (1294, false, 1294 * MIB));
    // A 16 MiB minimum (the default before 65dc0af3) keeps the allowance for the large copy.
    assert_eq!(run(16 * MIB), (0, true, LARGE));
    // Since 65dc0af3 a card of 12 GiB or less keeps copies from half a MiB, so small copies
    // take the allowance first: measured faster there (CPU search 377 MB to 14.7 MB a frame).
    assert_eq!(default_min, 512 << 10);
    assert_eq!(run(default_min), (1294, false, 1294 * MIB));
}

#[test]
fn card_limits_scale_with_local_vram_budget() {
    const GIB: u64 = 1 << 30;
    const MIB: u64 = 1 << 20;

    // Unknown (WARP / query failure): the old baseline. <= 12 GiB: 18% of
    // the budget, 512 to 2048 MiB, from half a MiB up (0: the floor, #641).
    assert_eq!(default_card_limits_mb(None), (16, 512));
    assert_eq!(default_card_limits_mb(Some(2 * GIB)), (0, 512));
    assert_eq!(default_card_limits_mb(Some(8 * GIB)), (0, 1474));
    assert_eq!(default_card_limits_mb(Some(11229 * MIB)), (0, 2021));
    assert_eq!(default_card_limits_mb(Some(12 * GIB)), (0, 2048));

    // 16 GB tier (> 12 GiB, < 20 GiB), including WDDM budgets around 13.5–15 GiB.
    assert_eq!(default_card_limits_mb(Some(13 * GIB)), (1, 2048));
    assert_eq!(default_card_limits_mb(Some(14 * GIB)), (1, 2048));
    assert_eq!(default_card_limits_mb(Some(15 * GIB)), (1, 2048));
    assert_eq!(default_card_limits_mb(Some(16 * GIB)), (1, 2048));

    // 24–32+ GB tier (>= 20 GiB): 1 MiB min, 25% of budget capped at 8192 MiB.
    assert_eq!(default_card_limits_mb(Some(20 * GIB)), (1, 5120));
    assert_eq!(default_card_limits_mb(Some(24 * GIB)), (1, 6144));
    assert_eq!(default_card_limits_mb(Some(32 * GIB)), (1, 8192));
    assert_eq!(default_card_limits_mb(Some(48 * GIB)), (1, 8192));

    // Explicit env overrides always win, clamp min to >= half a MiB (#641), and saturate on overflow.
    assert_eq!(resolve_card_limits(Some(32 * GIB), Some(8), Some(4096)), (8 * MIB, 4096 * MIB));
    assert_eq!(resolve_card_limits(Some(12 * GIB), Some(0), Some(1024)), (512 << 10, 1024 * MIB));
    assert_eq!(resolve_card_limits(None, Some(u64::MAX), Some(u64::MAX)), (u64::MAX, u64::MAX));
    assert_eq!(resolve_card_limits(None, None, None), (16 * MIB, 512 * MIB));
}

#[test]
fn window_room_follows_the_budget() {
    const GIB: u64 = 1 << 30;
    assert_eq!(super::default_window_card_mb(None), 0);
    assert_eq!(super::default_window_card_mb(Some(6 * GIB)), 0);
    assert_eq!(super::default_window_card_mb(Some(8 * GIB)), 737);
    assert_eq!(super::default_window_card_mb(Some(11229 << 20)), 1010);
    assert_eq!(super::default_window_card_mb(Some(12 * GIB)), 1024);
    // 16 GB cards (an RX 9060 XT's budget: 15,450 MB), and 24 GB and more.
    assert_eq!(super::default_window_card_mb(Some(13 * GIB)), 2560);
    assert_eq!(super::default_window_card_mb(Some(15450 << 20)), 2560);
    assert_eq!(super::default_window_card_mb(Some(20 * GIB)), 5120);
    assert_eq!(super::default_window_card_mb(Some(24 * GIB)), 5120);
}

#[test]
fn wc_bar_window_cap_scales_for_24gb_cards() {
    const GIB: u64 = 1 << 30;
    assert_eq!(super::default_wc_bar_window_mb(None), 6144);
    assert_eq!(super::default_wc_bar_window_mb(Some(12 * GIB)), 6144);
    assert_eq!(super::default_wc_bar_window_mb(Some(16 * GIB)), 6144);
    assert_eq!(super::default_wc_bar_window_mb(Some(20 * GIB)), 9216);
    assert_eq!(super::default_wc_bar_window_mb(Some(24 * GIB)), 9216);
}

#[test]
fn window_line_keeps_the_room_held_for_targets() {
    use super::{default_window_card_percent, window_line};
    const GIB: u64 = 1 << 30;
    const MIB: u64 = 1 << 20;
    assert_eq!(default_window_card_percent(7400 * MIB), 80);
    assert_eq!(default_window_card_percent(11229 * MIB), 80);
    assert_eq!(default_window_card_percent(12 * GIB), 80);
    assert_eq!(default_window_card_percent(15450 * MIB), 89);
    assert_eq!(default_window_card_percent(24 * GIB), 91);
    const ANY: u64 = u64::MAX;
    // Up to 12 GiB: four fifths, whatever is kept, as before.
    let b = 11229 * MIB;
    assert_eq!(window_line(b, 80, 0, ANY), b / 100 * 80);
    assert_eq!(window_line(b, 80, 3 * GIB, ANY), b / 100 * 80);
    // A 16 GB card: 89 % once nothing is kept, four fifths while the
    // targets' 3,072 MiB are.
    let b = 15450 * MIB;
    assert_eq!(window_line(b, 89, 0, ANY), b / 100 * 89);
    assert_eq!(window_line(b, 89, 3072 * MIB, ANY), b / 100 * 80);
    assert_eq!(window_line(b, 89, 512 * MIB, ANY), b / 100 * 89 - 512 * MIB);
    // Not over the texture queue's line (play with frame generation
    // ready: 86; on: 80), nor under four fifths for a lower one.
    assert_eq!(window_line(b, 89, 0, b / 100 * 86), b / 100 * 86);
    assert_eq!(window_line(b, 89, 0, b / 100 * 80), b / 100 * 80);
    assert_eq!(window_line(b, 89, 0, b / 100 * 60), b / 100 * 80);
    // A lower share asked for is kept to.
    assert_eq!(window_line(b, 60, 0, ANY), b / 100 * 60);
    assert_eq!(window_line(b, 60, GIB, ANY), b / 100 * 60);
}

/// An ask that may take any window takes the longest that holds all of
/// it, and none that holds only a part.
#[test]
fn an_ask_takes_the_longest_window_that_holds_it() {
    let cell = 0xd_1200_0000u64;
    let (ask, end) = (cell + 0x9_0000, cell + 0xb_0000);
    assert_eq!(holder([].into_iter(), ask, end), None);
    let there = [
        (cell, 0x4_0000),            // ends below the ask
        (cell + 0x8_0000, 0x2_0000), // holds its first half only
        (cell + 0x8_0000, 0x4_0000), // holds it
        (cell + 0x4_0000, 0x10_0000), // holds it, longer
        (cell + 0xa_0000, 0x40_0000), // begins above it
    ];
    assert_eq!(holder(there.into_iter(), ask, end), Some((cell + 0x4_0000, 0x10_0000)));
    // Of two as long, the one that begins lower.
    let two = [(cell + 0x8_0000, 0x8_0000), (cell + 0x4_0000, 0x8_0000)];
    assert_eq!(holder(two.into_iter(), ask, end), Some((cell + 0x4_0000, 0x8_0000)));
}

/// What windows lie over counts each byte once.
#[test]
fn overlapping_windows_cover_their_memory_once() {
    assert_eq!(cover([].into_iter()), 0);
    let apart = [(0x10_0000u64, 0x4_0000u64), (0x20_0000, 0x4_0000)];
    assert_eq!(cover(apart.into_iter()), 0x8_0000);
    // One inside another, one overlapping its end, one touching.
    let over = [
        (0x10_0000u64, 0x10_0000u64),
        (0x14_0000, 0x4_0000),
        (0x1c_0000, 0x8_0000),
        (0x24_0000, 0x4_0000),
    ];
    assert_eq!(cover(over.into_iter()), 0x18_0000);
}

/// A tail runs from the ask's page to the end of its 4 MiB cell, and an
/// ask takes the longest tail there is that holds it.
#[test]
fn tails_run_to_the_cells_end_and_the_longest_is_taken() {
    let cell = 0xd_1200_0000u64;
    let ask = cell + 0x12_3456;
    assert_eq!(tail_of(ask, ask + 1, 0), (cell + 0x10_0000, WINDOW - 0x10_0000));
    // The cell's first page: the whole cell, the window there always was.
    assert_eq!(tail_of(cell + 0xffff, cell + 0x1_0000, 0), (cell, WINDOW));
    let end = cell + WINDOW;
    let tail = |from: u64| (cell + from, WINDOW - from);
    // Nothing there, or only tails that begin above the ask.
    assert_eq!(longest_tail([].into_iter(), ask, ask + 1, 0), None);
    assert_eq!(longest_tail([tail(0x20_0000)].into_iter(), ask, ask + 1, 0), None);
    // The longest of those that hold the ask; windows that do not reach
    // the cell's end (cut on a finer grid for asks with a length) and
    // windows of other cells are not tails.
    let there = [
        (cell - WINDOW, WINDOW),
        (cell, 0x4_0000),
        tail(0x8_0000),
        tail(0x10_0000),
        (cell + 0x10_0000, 0x4_0000),
        tail(0x20_0000),
    ];
    assert_eq!(longest_tail(there.into_iter(), ask, ask + 1, 0), Some(tail(0x8_0000)));
    let (start, bytes) = tail(0x8_0000);
    assert!(start <= ask && start + bytes == end);
    // The whole cell's window is the longest tail of all.
    let with_whole = [(cell, WINDOW), tail(0x8_0000)];
    assert_eq!(longest_tail(with_whole.into_iter(), ask, ask + 1, 0), Some((cell, WINDOW)));
}

/// An ask without a length reads past the end of its 4 MiB cell: a mesh's
/// vertex block that begins 128 KiB below the line and is 1.1 MB long
/// (a van's, in a captured frame) lies whole in its window.
#[test]
fn an_unsized_ask_reads_past_its_cells_end() {
    let cell = 0xc_9a80_0000u64;
    let (ask, block) = (cell + 0x3e_0040, 1_155_028u64);
    // As it was: the window ends with the cell, 131,008 bytes on.
    let (start, bytes) = unsized_window(ask, 0);
    assert_eq!((start, bytes), (cell, WINDOW));
    assert_eq!(start + bytes - ask, 131_008);
    assert!(start + bytes < ask + block);
    // With the default reach the block is whole, and so is one of the
    // reach's length that begins on the cell's last byte.
    let reach = reach_of(None);
    assert_eq!(reach, 2 << 20);
    let (start, bytes) = unsized_window(ask, reach);
    assert_eq!((start, bytes), (cell, WINDOW + reach));
    assert!(start + bytes >= ask + block);
    let last = cell + WINDOW - 1;
    let (start, bytes) = unsized_window(last, reach);
    assert!(start == cell && start + bytes >= last + reach);
    // Every ask of a cell names the same window.
    assert_eq!(unsized_window(cell, reach), unsized_window(last, reach));
    // An ask with a length inside the cell names the same window, on
    // the 4 MiB grid: the cell's memory is held once. One cut finer, or
    // over two cells, names the window it did.
    let long = unsized_window(ask, reach);
    assert_eq!(named_window(ask, ask + 1, true, WINDOW, reach), long);
    assert_eq!(named_window(cell + 0x1000, cell + 0x9000, false, WINDOW, reach), long);
    assert_eq!(named_window(cell + 0x1000, cell + 0x9000, false, 64 << 10, reach), (cell, 0x1_0000));
    assert_eq!(named_window(last, last + 0x1000, false, WINDOW, reach), (cell, 2 * WINDOW));
    assert_eq!(named_window(cell + 0x1000, cell + 0x9000, false, WINDOW, 0), (cell, WINDOW));
    // A tail reaches as far.
    assert_eq!(tail_of(ask, ask + 1, reach), (cell + 0x3c_0000, 0x4_0000 + reach));
    let tail = tail_of(ask, ask + 1, reach);
    assert_eq!(longest_tail([(cell, WINDOW), tail].into_iter(), ask, ask + 1, reach), Some(tail));
    // The setting: multiples of 64 KiB up to 4 MiB, 0 for none.
    assert_eq!(reach_of(Some(0)), 0);
    assert_eq!(reach_of(Some(1024)), 1 << 20);
    assert_eq!(reach_of(Some(4096)), 4 << 20);
    for bad in [1, 100, 8192] {
        assert_eq!(reach_of(Some(bad)), 2 << 20, "{bad}");
    }
}

/// The setting takes powers of two from 64 KiB to 4 MiB; anything else
/// leaves the grid as it was.
#[test]
fn the_grid_is_a_power_of_two_or_the_default() {
    assert_eq!(grid(None), WINDOW);
    assert_eq!(grid(Some(4096)), WINDOW);
    assert_eq!(grid(Some(1024)), 1 << 20);
    assert_eq!(grid(Some(256)), 256 << 10);
    assert_eq!(grid(Some(64)), 64 << 10);
    for bad in [0, 32, 100, 1000, 8192] {
        assert_eq!(grid(Some(bad)), WINDOW, "{bad}");
    }
}

/// A window holds its ask and is cut on the grid; on the default grid
/// it is the window there always was.
#[test]
fn windows_hold_their_ask_on_the_grid() {
    let (address, end) = (0xd_1234_5678u64, 0xd_1234_5678u64 + 0x9000);
    assert_eq!(window_of(address, end, WINDOW), (0xd_1200_0000, 4 << 20));
    assert_eq!(window_of(address, end, 1 << 20), (0xd_1230_0000, 1 << 20));
    assert_eq!(window_of(address, end, 256 << 10), (0xd_1234_0000, 256 << 10));
    // An ask across a grid line takes both cells.
    let end = address + 0x4_0000;
    assert_eq!(window_of(address, end, 256 << 10), (0xd_1234_0000, 512 << 10));
    for g in [64u64 << 10, 256 << 10, 1 << 20, WINDOW] {
        let (start, len) = window_of(address, end, g);
        assert!(start <= address && start + len >= end);
        assert!(start % g == 0 && len % g == 0);
    }
}

#[test]
fn snapshot_pool_cap_is_strict_including_oversized_buffers() {
    const MIB: usize = 1 << 20;
    // An oversized single buffer exceeding cap is never retained.
    assert_eq!(super::snapshot_pool_keep_count([80 * MIB, 16 * MIB], 64, 64 * MIB), 0);
    // Keeps descending buffers strictly within cap_bytes and max_count.
    assert_eq!(
        super::snapshot_pool_keep_count([32 * MIB, 24 * MIB, 16 * MIB, 8 * MIB], 64, 64 * MIB),
        2
    );
    assert_eq!(
        super::snapshot_pool_keep_count([4 * MIB; 12], 8, 64 * MIB),
        8
    );
}

/// Tier 1 (M3): a 64 MiB shadow with two 4 KiB declared GPU write ranges must
/// allocate only 2 × 64 KiB = 128 KiB (saving 99.8% commit vs a full 64 MiB
/// `Vec<u8>`) while merging GPU writes and concurrent CPU neighbor dword
/// writes bit-identically to a dense snapshot.
#[test]
fn sparse_before_snapshot_allocates_only_touched_chunks_and_merges_exact_dwords() {
    use super::{PIECE, SparseSnapshot, back_piece, merge_piece};

    const WINDOW_LEN: usize = 64 << 20;
    const BASE_ADDR: usize = 0x1_0000_2000; // intentionally non-64K-aligned start
    let ranges: [(usize, usize); 2] = [(4096, 8192), (33_554_432, 33_558_528)];

    let mut snap = SparseSnapshot::new(BASE_ADDR);
    // Seed initial pre-submission bytes for each declared range (without
    // allocating a 64 MiB dense buffer for the whole window).
    let mut dense_before: Vec<(usize, Vec<u8>)> = Vec::new();
    for &(from, to) in &ranges {
        let len = to - from;
        let orig: Vec<u8> = (0..len).map(|i| ((from + i).wrapping_mul(13) ^ 0xA5) as u8).collect();
        let mut at = from;
        while at < to {
            let n = (PIECE - (BASE_ADDR + at) % PIECE).min(to - at);
            let dst = snap.ensure_ptr_at(at);
            // SAFETY: `dst` points into a 64 KiB `Chunk64K` with at least `n` bytes remaining.
            unsafe {
                std::ptr::copy_nonoverlapping(orig[at - from..at - from + n].as_ptr(), dst, n);
            }
            at += n;
        }
        dense_before.push((from, orig));
    }

    // Only the two 64 KiB chunks touched by `[4096, 8192)` and `[32 MiB, 32 MiB + 4 KiB)`
    // are committed (`128 KiB` vs `64 MiB` = 99.8% memory saved).
    assert_eq!(snap.allocated_bytes(), 2 * PIECE);
    assert!(snap.allocated_bytes() * 500 < WINDOW_LEN);
    // Untouched offset in the middle has no backing chunk allocated.
    assert!(snap.slice_at(16 << 20, 64).is_none());

    // Simulate concurrent GPU writes to target dwords and CPU title writes to
    // adjacent dwords in both ranges; verify `back_piece` and `merge_piece`
    // produce bit-identical results against the dense reference.
    for (from, orig) in dense_before {
        let len = orig.len();
        let mut gpu_sparse = orig.clone();
        let mut gpu_dense = orig.clone();
        let mut title_sparse = orig.clone();
        let mut title_dense = orig.clone();

        // GPU writes dwords at offsets 16..20 and 2048..2052.
        for off in [16usize, 2048] {
            for b in 0..4 {
                gpu_sparse[off + b] ^= 0x55;
                gpu_dense[off + b] ^= 0x55;
            }
        }
        // Title CPU concurrently writes adjacent dwords at offsets 20..24 and 2052..2056.
        for off in [20usize, 2052] {
            for b in 0..4 {
                title_sparse[off + b] ^= 0xCC;
                title_dense[off + b] ^= 0xCC;
            }
        }

        // Compare `back_piece` (used by `copy_back_with`):
        let old_sparse = snap.slice_at(from, len).expect("declared range must be backed");
        let (mut s_title, mut s_mask, mut s_runs) = (Vec::new(), Vec::new(), Vec::new());
        let (mut d_title, mut d_mask, mut d_runs) = (Vec::new(), Vec::new(), Vec::new());
        let res_s = back_piece(&mut gpu_sparse, old_sparse, &mut s_title, &mut s_mask, &mut s_runs, |first, dst| {
            dst.copy_from_slice(&title_sparse[first..first + dst.len()]);
            true
        });
        let res_d = back_piece(&mut gpu_dense, &orig, &mut d_title, &mut d_mask, &mut d_runs, |first, dst| {
            dst.copy_from_slice(&title_dense[first..first + dst.len()]);
            true
        });
        assert_eq!(res_s, res_d);
        assert_eq!(s_title, d_title);
        assert_eq!(s_mask, d_mask);
        assert_eq!(s_runs, d_runs);
        assert_eq!(gpu_sparse, gpu_dense);

        // Compare `merge_piece` (used by `relay_merge`):
        let mut dense_held = orig.clone();
        let sparse_held = snap.slice_mut_at(from, len).expect("declared range must be backed");
        assert_eq!(
            merge_piece(&gpu_sparse, sparse_held, &mut title_sparse),
            merge_piece(&gpu_dense, &mut dense_held, &mut title_dense)
        );
        assert_eq!(title_sparse, title_dense);
        assert_eq!(sparse_held, dense_held.as_slice());
        // Verify CPU neighbor dwords were preserved while GPU target dwords landed.
        assert_eq!(&title_sparse[16..20], &gpu_sparse[16..20]);
        assert_eq!(&title_sparse[20..24], &[orig[20] ^ 0xCC, orig[21] ^ 0xCC, orig[22] ^ 0xCC, orig[23] ^ 0xCC]);
    }

    // `write_existing` updates only allocated chunks without allocating new ones.
    let patch = vec![0x77u8; 4096];
    snap.write_existing(4096, &patch);
    assert_eq!(snap.slice_at(4096, 4096).unwrap(), patch.as_slice());
    snap.write_existing(16 << 20, &patch);
    assert_eq!(snap.allocated_bytes(), 2 * PIECE);

    drop(snap);
    super::trim_snapshot_pool(0);
}

#[test]
fn red_zone_lru_evicts_oldest_cold_windows_up_to_256mb_cap() {
    use super::select_red_zone_lru;
    const MIB: u64 = 1 << 20;

    // Unsorted `(used_timestamp, len_bytes, key)` candidates:
    let mut cands = vec![
        (300u64, 128 * MIB, 3u32),
        (100u64, 100 * MIB, 1u32),
        (400u64, 100 * MIB, 4u32),
        (200u64, 120 * MIB, 2u32),
        (50u64, 64 * MIB, 0u32),
    ];
    // Budget 256 MiB: oldest 0 (64 MiB) + 1 (100 MiB) = 164 MiB; adding 2 (120 MiB)
    // would reach 284 MiB > 256 MiB, so incremental cap stops at [0, 1].
    let picked = select_red_zone_lru(&mut cands, 256 * MIB);
    assert_eq!(picked, vec![0, 1]);

    // A single window larger than the budget still gets picked when nothing else
    // was selected so Red-zone reclamation cannot stall permanently.
    let mut huge = vec![(10u64, 300 * MIB, 9u32), (20u64, 64 * MIB, 10u32)];
    assert_eq!(select_red_zone_lru(&mut huge, 256 * MIB), vec![9]);
    assert!(select_red_zone_lru(&mut huge, 0).is_empty());
}

#[test]
fn card_window_evict_policy_protects_vram_windows_from_soft_host_red_zone() {
    use super::card_window_evict_policy;
    use crate::host::MemoryZone;

    // When VRAM has room and commit is not critical, host Red zone (1.5 s) must
    // NOT evict card-local VRAM buffer windows or trigger Red-zone LRU thrash,
    // while Green-zone idle is capped at 60 s (instead of 5 min) to free dead
    // pre-warp windows cleanly.
    assert_eq!(card_window_evict_policy(MemoryZone::Red, 1_500, 0, false), (15_000, false));
    assert_eq!(card_window_evict_policy(MemoryZone::Green, 300_000, 0, false), (60_000, false));
    assert_eq!(card_window_evict_policy(MemoryZone::Red, 1_500, 20_000, false), (20_000, false));
    assert_eq!(super::bar_pool::BAR_HEAP_BYTES, 4 << 20);
    assert_eq!(super::bar_pool::BAR_SPARE_HEAPS_MAX, 4);
    assert_eq!(super::bar_pool::BAR_TRIM_BYTES_PER_SWEEP, 64 << 20);

    // Under actual VRAM pressure or critical OS commit, Red-zone eviction activates.
    assert_eq!(card_window_evict_policy(MemoryZone::Red, 1_500, 0, true), (1_500, true));
    assert_eq!(card_window_evict_policy(MemoryZone::Yellow, 3_000, 0, true), (3_000, false));
    assert_eq!(card_window_evict_policy(MemoryZone::Red, 1_500, 1_000, true), (1_000, true));
}

#[test]
fn bar_window_vram_fits_allows_90pct_with_reserve_on_high_vram_gpus() {
    use super::bar_pool::bar_window_vram_fits;
    const GIB: u64 = 1 << 30;
    const MIB: u64 = 1 << 20;
    let budget_24g = 21 * GIB;
    // At 80.7–88% of 21 GiB (~2.5–4 GiB free), 64 MiB BAR heaps must stay allowed.
    assert!(bar_window_vram_fits(budget_24g, 17 * GIB, 64 * MIB));
    assert!(bar_window_vram_fits(budget_24g, 18 * GIB + 800 * MIB, 64 * MIB));
    // Above 90% or < 1.5 GiB reserve, refuse new BAR heap creation.
    assert!(!bar_window_vram_fits(budget_24g, 19 * GIB + 500 * MIB, 64 * MIB));
    // Smaller (< 14 GiB) GPUs retain the conservative 80% cutoff.
    let budget_12g = 11 * GIB;
    assert!(bar_window_vram_fits(budget_12g, 8 * GIB, 64 * MIB));
    assert!(!bar_window_vram_fits(budget_12g, 9 * GIB, 64 * MIB));
}

#[test]
fn loose_window_idle_ms_tightens_sparse_bar_heaps_and_pc_spill() {
    use super::loose_window_idle_ms;

    // Unwritten superseded shorter tail evicts after 0ms (still gated on IDLE_FRAMES=4 + evictable).
    assert_eq!(loose_window_idle_ms(false, true, false, true, false, 300_000, 60_000, false, false), 0);
    // Written superseded tail does NOT fast-evict; falls back to normal policy.
    assert_eq!(loose_window_idle_ms(false, true, false, true, true, 300_000, 60_000, false, false), 300_000);
    // Card-copied windows always honor card_idle_ms.
    assert_eq!(loose_window_idle_ms(true, false, false, false, false, 300_000, 60_000, true, true), 60_000);
    // BAR-mapped window in a sparse heap tightens to 10s when sparse_bias is active.
    assert_eq!(loose_window_idle_ms(false, true, true, false, false, 300_000, 60_000, true, false), 10_000);
    assert_eq!(loose_window_idle_ms(false, true, true, false, false, 3_000, 60_000, true, false), 3_000);
    // BAR-mapped window in a well-packed heap keeps normal idle_ms even when sparse_bias is active.
    assert_eq!(loose_window_idle_ms(false, true, false, false, false, 300_000, 60_000, true, true), 300_000);
    // PC-spilled loose window tightens to 2.5s when DXGI shared > 2 GiB, otherwise keeps idle_ms.
    assert_eq!(loose_window_idle_ms(false, false, false, false, false, 300_000, 60_000, false, true), 2_500);
    assert_eq!(loose_window_idle_ms(false, false, false, false, false, 1_500, 15_000, false, true), 1_500);
    assert_eq!(loose_window_idle_ms(false, false, false, false, false, 300_000, 60_000, false, false), 300_000);
}

#[test]
fn superseded_tail_keys_selects_only_strictly_shorter_same_end_tails() {
    use super::superseded_tail_keys;
    const MIB: u64 = 1 << 20;
    let base = 0x1_0000_0000u64;
    let keys = [
        (base, 6 * MIB),                  // exact same key -> not superseded
        (base + 2 * MIB, 4 * MIB),        // shorter tail ending at base+6M -> superseded
        (base + 4 * MIB, 2 * MIB),        // shorter tail ending at base+6M -> superseded
        (base + 2 * MIB, 2 * MIB),        // ends earlier (base+4M) -> keep
        (base + 2 * MIB, 6 * MIB),        // extends past base+6M -> keep
        (base + 6 * MIB, 4 * MIB),        // starts at end -> keep
    ];
    assert_eq!(
        superseded_tail_keys(keys, base, 6 * MIB),
        vec![(base + 2 * MIB, 4 * MIB), (base + 4 * MIB, 2 * MIB)]
    );
}

#[test]
fn bar_size_class_and_zero_oracle_tier_classification() {
    use super::bar_pool::{
        BAR_BOOT_FRAMES, BAR_HEAP_BYTES, BAR_HEAP_LARGE_BYTES, BarSizeClass, BarTier,
        EvictedWindowHistory, bar_heap_bytes_for,
    };
    const MIB: u64 = 1 << 20;

    // Exact-fit heap sizing: <= 4 MiB -> 4 MiB heap (0% waste on 4M), >4..6 MiB -> 6 MiB heap (0% waste on 6M).
    assert_eq!(bar_heap_bytes_for(0), None);
    assert_eq!(bar_heap_bytes_for(256 << 10), Some(BAR_HEAP_BYTES));
    assert_eq!(bar_heap_bytes_for(4 * MIB), Some(BAR_HEAP_BYTES));
    assert_eq!(bar_heap_bytes_for(5 * MIB), Some(BAR_HEAP_LARGE_BYTES));
    assert_eq!(bar_heap_bytes_for(6 * MIB), Some(BAR_HEAP_LARGE_BYTES));
    assert_eq!(bar_heap_bytes_for(8 * MIB), None);

    // Size-class buckets stay cleanly separated.
    assert_eq!(BarSizeClass::for_size(4 * MIB), BarSizeClass::Exact4M);
    assert_eq!(BarSizeClass::for_size(6 * MIB), BarSizeClass::Exact6M);
    assert_eq!(BarSizeClass::for_size(256 << 10), BarSizeClass::Tail);
    assert_eq!(BarSizeClass::for_size(3 * MIB), BarSizeClass::Tail);
    assert_eq!(BarSizeClass::for_size(5 * MIB), BarSizeClass::Tail);

    // Zero-oracle history: boot frames -> Resident; post-boot fresh -> Transient;
    // previously evicted then re-faulted -> Resident; FIFO cap drops oldest.
    let mut hist = EvictedWindowHistory::new(2);
    assert_eq!(hist.classify(0x1000, 4 * MIB, 0), BarTier::Resident);
    assert_eq!(hist.classify(0x1000, 4 * MIB, BAR_BOOT_FRAMES - 1), BarTier::Resident);
    assert_eq!(hist.classify(0x1000, 4 * MIB, BAR_BOOT_FRAMES), BarTier::Transient);

    hist.record((0x1000, 4 * MIB));
    assert_eq!(hist.classify(0x1000, 4 * MIB, BAR_BOOT_FRAMES + 100), BarTier::Resident);
    hist.record((0x2000, 6 * MIB));
    hist.record((0x3000, 4 * MIB)); // evicts (0x1000, 4M) from cap=2 FIFO
    assert_eq!(hist.classify(0x1000, 4 * MIB, BAR_BOOT_FRAMES + 200), BarTier::Transient);
    assert_eq!(hist.classify(0x2000, 6 * MIB, BAR_BOOT_FRAMES + 200), BarTier::Resident);
    assert_eq!(hist.classify(0x3000, 4 * MIB, BAR_BOOT_FRAMES + 200), BarTier::Resident);
}

#[test]
fn pc_spill_to_bar_promotion_eligibility_and_safety_gate() {
    use super::bar_pool::{
        PROMOTE_MAX_BYTES, PROMOTE_MAX_IDLE_FRAMES, PROMOTE_MIN_FRAMES, pc_spill_promotable,
    };
    const MIB: u64 = 1 << 20;

    // Hot, unreferenced, read-only PC-spilled window is eligible for BAR promotion.
    assert!(pc_spill_promotable(
        true,
        false,
        false,
        false,
        false,
        4 * MIB,
        PROMOTE_MIN_FRAMES,
        0,
        1,
        1
    ));
    assert!(pc_spill_promotable(
        true,
        false,
        false,
        false,
        false,
        6 * MIB,
        PROMOTE_MIN_FRAMES + 10,
        PROMOTE_MAX_IDLE_FRAMES,
        1,
        1
    ));

    // Rejects any unsafe or non-spilled case:
    assert!(!pc_spill_promotable(false, false, false, false, false, 4 * MIB, 10, 0, 1, 1)); // not window
    assert!(!pc_spill_promotable(true, true, false, false, false, 4 * MIB, 10, 0, 1, 1));   // already BAR
    assert!(!pc_spill_promotable(true, false, true, false, false, 4 * MIB, 10, 0, 1, 1));   // already card
    assert!(!pc_spill_promotable(true, false, false, true, false, 4 * MIB, 10, 0, 1, 1));   // placed
    assert!(!pc_spill_promotable(true, false, false, false, true, 4 * MIB, 10, 0, 1, 1));   // GPU-written!
    assert!(!pc_spill_promotable(true, false, false, false, false, 0, 10, 0, 1, 1));        // 0 bytes
    assert!(!pc_spill_promotable(true, false, false, false, false, PROMOTE_MAX_BYTES + MIB, 10, 0, 1, 1)); // >12M
    assert!(!pc_spill_promotable(true, false, false, false, false, 4 * MIB, PROMOTE_MIN_FRAMES - 1, 0, 1, 1)); // cold
    assert!(!pc_spill_promotable(true, false, false, false, false, 4 * MIB, 10, PROMOTE_MAX_IDLE_FRAMES + 1, 1, 1)); // stale
    assert!(!pc_spill_promotable(true, false, false, false, false, 4 * MIB, 10, 0, 2, 1));  // Arc held
    assert!(!pc_spill_promotable(true, false, false, false, false, 4 * MIB, 10, 0, 1, 2));  // D3D12 ref held!
}

#[test]
fn bar_sparse_compaction_safety_gate_rejects_written_in_flight_or_recent_windows() {
    use super::bar_pool::{BAR_HEAP_BYTES, COMPACT_MIN_IDLE_FRAMES, bar_compact_eligible};
    const MIB: u64 = 1 << 20;

    // Eligible: BAR-mapped, read-only, in victim 4 MiB tail heap, >= 4 idle frames, unreferenced.
    assert!(bar_compact_eligible(
        true,
        true,
        false,
        false,
        false,
        true,
        2 * MIB,
        COMPACT_MIN_IDLE_FRAMES,
        1,
        1
    ));
    assert!(bar_compact_eligible(
        true,
        true,
        false,
        false,
        false,
        true,
        3 * MIB,
        100,
        1,
        1
    ));

    // Rejects any unsafe or non-victim case:
    assert!(!bar_compact_eligible(false, true, false, false, false, true, 2 * MIB, 10, 1, 1));  // not window
    assert!(!bar_compact_eligible(true, false, false, false, false, true, 2 * MIB, 10, 1, 1));  // not BAR-mapped
    assert!(!bar_compact_eligible(true, true, true, false, false, true, 2 * MIB, 10, 1, 1));    // has card
    assert!(!bar_compact_eligible(true, true, false, true, false, true, 2 * MIB, 10, 1, 1));    // placed
    assert!(!bar_compact_eligible(true, true, false, false, true, true, 2 * MIB, 10, 1, 1));    // GPU-written!
    assert!(!bar_compact_eligible(true, true, false, false, false, false, 2 * MIB, 10, 1, 1));  // not in victim
    assert!(!bar_compact_eligible(true, true, false, false, false, true, 0, 10, 1, 1));         // 0 bytes
    assert!(!bar_compact_eligible(true, true, false, false, false, true, BAR_HEAP_BYTES + MIB, 10, 1, 1));
    assert!(!bar_compact_eligible(true, true, false, false, false, true, 2 * MIB, COMPACT_MIN_IDLE_FRAMES - 1, 1, 1)); // too recent
    assert!(!bar_compact_eligible(true, true, false, false, false, true, 2 * MIB, 10, 2, 1));   // Arc held
    assert!(!bar_compact_eligible(true, true, false, false, false, true, 2 * MIB, 10, 1, 2));   // D3D12 ref held!
}

#[test]
fn select_drainable_bar_blocks_skips_partial_and_prioritizes_single_window_heaps() {
    use super::bar_pool::select_drainable_bar_blocks;

    // Heap 10: 2 total windows, only 1 movable -> MUST BE SKIPPED (cannot empty heap).
    // Heap 20: 2 total windows, 2 movable -> drainable (priority 2).
    // Heap 30: 1 total window, 1 movable -> drainable (priority 1, picked FIRST!).
    // Heap 40: 1 total window, 1 movable -> drainable (priority 1, picked SECOND!).
    let groups = vec![
        (10u64, 2usize, vec!["h10_w1"]),
        (20u64, 2usize, vec!["h20_w1", "h20_w2"]),
        (30u64, 1usize, vec!["h30_w1"]),
        (40u64, 1usize, vec!["h40_w1"]),
    ];
    let (picked, drainable) = select_drainable_bar_blocks(groups, 3);
    assert_eq!(drainable, 3);
    // Max move = 3: picks heap 30 (1) + heap 40 (1) = 2; heap 20 (2) would exceed 3 so whole-block stops cleanly.
    assert_eq!(picked, vec!["h30_w1", "h40_w1"]);

    // With max_move = 4, picks heap 30 (1), heap 40 (1), AND whole heap 20 (2).
    let groups2 = vec![
        (10u64, 2usize, vec!["h10_w1"]),
        (20u64, 2usize, vec!["h20_w1", "h20_w2"]),
        (30u64, 1usize, vec!["h30_w1"]),
        (40u64, 1usize, vec!["h40_w1"]),
    ];
    let (picked2, _) = select_drainable_bar_blocks(groups2, 4);
    assert_eq!(picked2, vec!["h30_w1", "h40_w1", "h20_w1", "h20_w2"]);
}
