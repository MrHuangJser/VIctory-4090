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
