use super::{
    BufSnapEntry, Entry, HOT_BUFS, HOT_EMPTY, LooseSnapEntry, WINDOW, holder, longest_tail,
    named_window, snap_buf_find, snap_buf_find_with_bounds, snap_loose_find, tail_of,
    window_of,
};
use std::collections::BTreeMap;

fn lcg(state: &mut u64) -> u64 {
    *state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
    *state
}

#[test]
fn snap_buf_find_matches_raw_btreemap_across_overlapping_buffers() {
    let mut seed = 0x5EED_1234_5678_9ABCu64;
    for trial in 0..40 {
        let mut map: BTreeMap<(u64, usize), Entry> = BTreeMap::new();
        map.insert((0, 0), Entry { end: 4096, shadow: None });
        map.insert((100, 1), Entry { end: 1000, shadow: None });
        map.insert((100, 2), Entry { end: 150, shadow: None });
        if trial % 2 == 0 {
            for i in 0..70u64 {
                let s = 2000 + i * 4;
                map.insert((s, i as usize + 10), Entry { end: s + 2, shadow: None });
            }
        }
        for i in 0..50usize {
            let s = (lcg(&mut seed) >> 32) % 3800;
            let len = 1 + ((lcg(&mut seed) >> 32) % 600);
            map.insert((s, 100 + i), Entry { end: s + len, shadow: None });
        }
        let mut running_max = 0u64;
        let snap: Vec<BufSnapEntry> = map
            .iter()
            .map(|(&(start, res), e)| {
                running_max = running_max.max(e.end);
                BufSnapEntry {
                    start,
                    res,
                    end: e.end,
                    prefix_max_end: running_max,
                    shadow: None,
                }
            })
            .collect();
        for _ in 0..1000 {
            let addr = (lcg(&mut seed) >> 32) % 4100;
            let len = 1 + ((lcg(&mut seed) >> 32) % 400);
            let end = addr + len;
            let expected = map
                .range(..=(addr, usize::MAX))
                .rev()
                .take(64)
                .find(|(_, e)| e.end >= end)
                .map(|(&(s, r), e)| (s, r, e.end));
            let got = snap_buf_find(&snap, addr, end).map(|e| (e.start, e.res, e.end));
            assert_eq!(got, expected, "trial {trial}: mismatch on [{addr}, {end})");
        }
    }
}

#[test]
fn snap_buf_hot_interval_cache_matches_raw_btreemap_across_overlapping_buffers() {
    let mut seed = 0xD00D_F00D_9876_5432u64;
    for trial in 0..40 {
        let mut map: BTreeMap<(u64, usize), Entry> = BTreeMap::new();
        // Outer giant heap plus nested, same-start, zero-len, and 64-deep inner buffers.
        map.insert((0, 0), Entry { end: 10_000, shadow: None });
        map.insert((100, 1), Entry { end: 1000, shadow: None });
        map.insert((100, 2), Entry { end: 150, shadow: None });
        map.insert((500, 3), Entry { end: 500, shadow: None });
        if trial % 2 == 0 {
            for i in 0..70u64 {
                let s = 2000 + i * 4;
                map.insert((s, i as usize + 10), Entry { end: s + 2, shadow: None });
            }
        }
        for i in 0..60usize {
            let s = (lcg(&mut seed) >> 32) % 9500;
            let len = (lcg(&mut seed) >> 32) % 600;
            map.insert((s, 100 + i), Entry { end: s + len, shadow: None });
        }
        let mut running_max = 0u64;
        let snap: Vec<BufSnapEntry> = map
            .iter()
            .map(|(&(start, res), e)| {
                running_max = running_max.max(e.end);
                BufSnapEntry {
                    start,
                    res,
                    end: e.end,
                    prefix_max_end: running_max,
                    shadow: None,
                }
            })
            .collect();
        let mut hot = [HOT_EMPTY; HOT_BUFS];
        let mut hot_hits = 0usize;
        for _ in 0..2000 {
            let addr = (lcg(&mut seed) >> 32) % 10_200;
            let len = 1 + ((lcg(&mut seed) >> 32) % 400);
            let end = addr + len;
            let expected = map
                .range(..=(addr, usize::MAX))
                .rev()
                .take(64)
                .find(|(_, e)| e.end >= end)
                .map(|(&(s, r), e)| (s, r, e.end));
            let mut got_idx = None;
            for i in 0..HOT_BUFS {
                let (lo, hi, buf_end, idx) = hot[i];
                if addr >= lo && addr < hi && end <= buf_end {
                    if i != 0 {
                        hot[..=i].rotate_right(1);
                    }
                    hot_hits += 1;
                    got_idx = Some(idx);
                    break;
                }
            }
            if got_idx.is_none()
                && let Some((idx, lo, hi)) = snap_buf_find_with_bounds(&snap, addr, end)
            {
                let buf_end = snap[idx].end;
                if lo < hi && lo < buf_end {
                    hot.rotate_right(1);
                    hot[0] = (lo, hi, buf_end, idx);
                }
                got_idx = Some(idx);
            }
            let got = got_idx.map(|idx| {
                let e = &snap[idx];
                (e.start, e.res, e.end)
            });
            assert_eq!(got, expected, "trial {trial}: hot cache mismatch on [{addr}, {end})");
        }
        assert!(hot_hits > 0, "trial {trial}: expected hot interval cache hits");
    }
}

#[test]
fn snap_loose_find_matches_raw_btreemap_across_fine_and_tail_modes() {
    let mut seed = 0xCAFE_BABE_1357_2468u64;
    let win = 1u64 << 20;
    let reach_bytes = 2u64 << 20;
    let step = 256u64 << 10;
    for trial in 0..40 {
        let mut map: BTreeMap<(u64, u64), ()> = BTreeMap::new();
        for cell_idx in 1..=3u64 {
            let cell = WINDOW * cell_idx;
            for _ in 0..8 {
                let s = cell + (((lcg(&mut seed) >> 32) % 16) * step);
                let l = (1 + ((lcg(&mut seed) >> 32) % 24)) * step;
                map.insert((s, l), ());
            }
            map.insert((cell, win), ());
            map.insert((cell + win, win), ());
            map.insert((cell, WINDOW + reach_bytes), ());
        }
        let snap: Vec<LooseSnapEntry> = map
            .keys()
            .map(|&(start, len)| LooseSnapEntry {
                start,
                len,
                shadow: std::sync::Weak::new(),
            })
            .collect();
        for _ in 0..500 {
            let addr = WINDOW + ((lcg(&mut seed) >> 32) % (WINDOW * 3));
            let unsized_ask = (lcg(&mut seed) & 3) == 0;
            let any = (lcg(&mut seed) & 1) == 0;
            let len = if unsized_ask { 1 } else { 64 + ((lcg(&mut seed) >> 32) % (2 << 20)) };
            let end = addr + len;
            let (cell, _) = window_of(addr, end, WINDOW);
            let named = named_window(addr, end, unsized_ask, win, reach_bytes);
            let expected_key = if unsized_ask {
                let there = map.range((cell, 0)..=(addr, u64::MAX)).map(|(&k, _)| k);
                longest_tail(there, addr, end, reach_bytes).unwrap_or_else(|| tail_of(addr, end, reach_bytes))
            } else if any {
                let there = map.range((cell, 0)..=(addr, u64::MAX)).map(|(&k, _)| k);
                holder(there, addr, end).unwrap_or(named)
            } else {
                named
            };
            let expected = map.contains_key(&expected_key).then_some(expected_key);
            let got = snap_loose_find(&snap, addr, end, unsized_ask, any, win, reach_bytes, true, true)
                .map(|e| (e.start, e.len));
            assert_eq!(got, expected, "trial {trial}: mismatch on [{addr:#x}, {end:#x}) unsized={unsized_ask} any={any}");
        }
    }
}

#[test]
fn take_landed_single_pass_matches_changed_and_unchanged_pages() {
    use super::{KERNEL_PAGE, Shadow};

    // Allocate 4 page-aligned 4 KiB pages for title memory and held CPU mirror.
    const PAGES: usize = 4;
    const BYTES: usize = PAGES * KERNEL_PAGE;
    let layout = std::alloc::Layout::from_size_align(BYTES, KERNEL_PAGE).unwrap();
    // SAFETY: non-zero aligned allocations, freed at end of test.
    let (title_ptr, held_ptr) = unsafe {
        let t = std::alloc::alloc_zeroed(layout);
        let h = std::alloc::alloc_zeroed(layout);
        assert!(!t.is_null() && !h.is_null());
        (t, h)
    };
    // SAFETY: owned `BYTES` slices.
    let (title, held) = unsafe {
        (
            std::slice::from_raw_parts_mut(title_ptr, BYTES),
            std::slice::from_raw_parts_mut(held_ptr, BYTES),
        )
    };
    for i in 0..BYTES {
        let v = ((i * 131 + 17) & 0xff) as u8;
        title[i] = v;
        held[i] = v;
    }
    // Page 0: unchanged echo. Page 1: 1 byte changed near the end.
    // Page 2: unchanged echo. Page 3: first byte changed.
    title[KERNEL_PAGE + KERNEL_PAGE - 3] ^= 0x5a;
    title[3 * KERNEL_PAGE] ^= 0xa5;

    let shadow = Shadow::unbacked(title_ptr as u64, held_ptr, BYTES as u64, true);
    shadow.note_landing(0, BYTES);
    let moved = shadow.take_landed(title_ptr as usize, title_ptr as usize + BYTES);
    assert_eq!(moved, BYTES);
    assert_eq!(held, title);
    let dirty = shadow.card_dirty_now();
    assert_eq!(dirty, vec![(KERNEL_PAGE, 2 * KERNEL_PAGE), (3 * KERNEL_PAGE, 4 * KERNEL_PAGE)]);

    // Partial unaligned slice fallback path (not full KERNEL_PAGE):
    title[100] ^= 0xff;
    shadow.note_landing(0, KERNEL_PAGE);
    let partial = shadow.take_landed(title_ptr as usize + 64, title_ptr as usize + 256);
    assert_eq!(partial, 192);
    assert_eq!(held[100], title[100]);

    drop(shadow);
    // SAFETY: matches allocations above.
    unsafe {
        std::alloc::dealloc(title_ptr, layout);
        std::alloc::dealloc(held_ptr, layout);
    }
}

#[test]
fn merge_stripe_mask_and_sharded_locks_allow_disjoint_stripes_concurrently() {
    use super::{Shadow, merge_stripe_mask};
    assert_eq!(merge_stripe_mask(0, 0), 0);
    assert_eq!(merge_stripe_mask(100, 100), 0);
    assert_eq!(merge_stripe_mask(0, 1), 1u64 << 0);
    assert_eq!(merge_stripe_mask((1 << 20) - 1, (1 << 20) + 1), (1u64 << 0) | (1u64 << 1));
    assert_eq!(merge_stripe_mask(0, 64 << 20), u64::MAX);
    assert_eq!(merge_stripe_mask(64 << 20, (64 << 20) + 4096), 1u64 << 0);

    let mut buf = [0u8; 64];
    let shadow = Shadow::unbacked(buf.as_ptr() as u64, buf.as_mut_ptr(), 4 << 20, false);
    let read_s0 = shadow.lock_merging_read(merge_stripe_mask(0, 1 << 20));
    // Exclusive write on disjoint stripe 1 must not block on stripe 0 read lock.
    let write_s1 = shadow.lock_merging_write(merge_stripe_mask(1 << 20, 2 << 20));
    drop(write_s1);
    drop(read_s0);
}
