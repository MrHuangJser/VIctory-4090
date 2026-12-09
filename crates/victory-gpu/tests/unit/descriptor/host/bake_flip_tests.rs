use super::*;

#[test]
fn pending_list_flips_promote_once_and_clean_up() {
    let heap = 0xdead_beefusize;
    let id1 = NEXT_PENDING_FLIP.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let id2 = NEXT_PENDING_FLIP.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    {
        let mut pending = PENDING_LIST_FLIPS.lock().unwrap_or_else(|e| e.into_inner());
        pending.push(PendingListFlip {
            id: id1,
            origin: (1, 1),
            flip: Flip { after: 0, heap, index: 7, handle: 0, key: 11, late: Some(1) },
        });
        pending.push(PendingListFlip {
            id: id2,
            origin: (2, 1),
            flip: Flip { after: 0, heap, index: 8, handle: 0, key: 12, late: Some(1) },
        });
        PENDING_LIST_COUNT.store(pending.len(), std::sync::atomic::Ordering::Release);
    }
    let taken = take_pending_list_flip(id1).expect("id1 should be present");
    assert_eq!(taken.index, 7);
    assert!(take_pending_list_flip(id1).is_none(), "second take must be a no-op");
    remove_pending_list_flip(id2);
    assert!(take_pending_list_flip(id2).is_none(), "removed entry must be gone");
}

#[test]
fn deferred_flip_closure_keeps_pending_entry_alive_until_called_or_dropped() {
    let heap = 0xcafe_babeusize;
    let id1 = NEXT_PENDING_FLIP.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let id2 = NEXT_PENDING_FLIP.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    {
        let mut pending = PENDING_LIST_FLIPS.lock().unwrap_or_else(|e| e.into_inner());
        for (id, idx) in [(id1, 10), (id2, 11)] {
            pending.push(PendingListFlip {
                id,
                origin: (3, 1),
                flip: Flip { after: 0, heap, index: idx, handle: 0, key: 20, late: Some(1) },
            });
        }
        PENDING_LIST_COUNT.store(pending.len(), std::sync::atomic::Ordering::Release);
    }
    struct TestGuard(u64);
    impl TestGuard {
        fn id(&self) -> u64 {
            self.0
        }
    }
    impl Drop for TestGuard {
        fn drop(&mut self) {
            remove_pending_list_flip(self.0);
        }
    }
    let make_cb = |id: u64| -> Box<dyn Fn() -> Option<u32> + Send + 'static> {
        let guard = TestGuard(id);
        Box::new(move || take_pending_list_flip(guard.id()).map(|f| f.index))
    };
    let cb1 = make_cb(id1);
    let cb2 = make_cb(id2);
    // Must still be present after make_cb returns (guard moved, not dropped).
    assert_eq!(cb1(), Some(10));
    assert_eq!(cb1(), None);
    drop(cb2);
    assert!(take_pending_list_flip(id2).is_none(), "dropping uncalled closure cleans up entry");
}

/// `VICTORY_KEEP_SHOWN=checked`: a texture of the same description elsewhere stands for the
/// new one only where both memories begin and end alike (a move), not where a streamer
/// gave the slot another texture of that size and format, nor where a memory is unreadable.
#[test]
fn a_moved_texture_is_kept_only_with_the_same_ends() {
    let memory: Vec<u8> = (0..64 * 1024u32).map(|i| (i * 31 + i / 4096) as u8).collect();
    let mut moved = memory.clone();
    let mut other = memory.clone();
    // (The middle of a move may still differ: only the ends are compared.)
    moved[20_000] ^= 0xff;
    other[64 * 1024 - 1] ^= 1;
    let all = [memory.as_slice(), moved.as_slice(), other.as_slice()];
    let base = |i: usize| (i as u64 + 1) << 32;
    let read = |at: u64, out: &mut [u8]| {
        let Some(bytes) = all.get(((at >> 32) as usize).wrapping_sub(1)) else {
            return false;
        };
        let offset = (at & 0xffff_ffff) as usize;
        match bytes.get(offset..offset + out.len()) {
            Some(src) => {
                out.copy_from_slice(src);
                true
            }
            None => false,
        }
    };
    let len = memory.len() as u64;
    assert!(super::same_ends(base(0), base(1), len, read));
    assert!(!super::same_ends(base(0), base(2), len, read));
    // Unreadable (no such memory) or no address: not kept.
    assert!(!super::same_ends(base(0), base(7), len, read));
    assert!(!super::same_ends(0, base(1), len, read));
    // Under 8 KiB: compared whole.
    assert!(super::same_ends(base(0), base(1), 6000, read));
}

#[test]
fn scoped_bake_pending_flips_extract_only_requested_slots() {
    let heap = 0xfeed_faceusize;
    let id1 = NEXT_PENDING_FLIP.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let id2 = NEXT_PENDING_FLIP.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let id3 = NEXT_PENDING_FLIP.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    {
        let mut pending = PENDING_LIST_FLIPS.lock().unwrap_or_else(|e| e.into_inner());
        for (id, idx) in [(id1, 100), (id2, 200), (id3, 300)] {
            pending.push(PendingListFlip {
                id,
                origin: (1, 1),
                flip: Flip { after: 0, heap, index: idx, handle: 0, key: idx as u64 + 1, late: Some(1) },
            });
        }
        PENDING_LIST_COUNT.store(pending.len(), std::sync::atomic::Ordering::Release);
    }
    // Extract only slot 200 via the production scoped helper.
    let taken = HostHeap::take_pending_list_flips_for_heap(heap, Some(&[200, 999]));
    assert_eq!(taken.len(), 1);
    assert_eq!(taken[0].index(), 200);
    // Unrelated slots 100 and 300 remain intact for asynchronous flipping.
    assert_eq!(take_pending_list_flip(id1).map(|f| f.index), Some(100));
    assert_eq!(take_pending_list_flip(id3).map(|f| f.index), Some(300));
    assert!(take_pending_list_flip(id2).is_none());
}
