use super::*;
#[test]
fn audit_shared_copy_table() {
    audit_shared_copy(false);
}

#[test]
fn audit_shared_copy_stale() {
    audit_shared_copy(true);
}

fn audit_shared_copy(stale: bool) {
    use crate::descriptor::{
        FUNCTIONS, Heap, HeapDesc, SHADER_HEAPS, SHADER_VISIBLE, VIEW_TAG, mirror_range,
        words_for,
    };
    use crate::object::Object;
    let bytes = vec![0u8; 65536];
    let address = bytes.as_ptr() as u64;
    let view = |width| {
        let mut desc = [0; 16];
        (desc[10], desc[11]) = (address as u32, (address >> 32) as u32);
        View::Placed(
            false,
            [3, 0, 0, 0, width, 0, 64, 0x10001, 98, 1, 0, 0x105, 0, 0],
            desc,
        )
    };
    let words = words_for(view(64));
    let mut records = [0u32; 64];
    records[..3].copy_from_slice(&[VIEW_TAG, words[0], words[1]]);
    let start = records.as_ptr() as u64;
    let heap = Box::new(Heap {
        object: Object::new(&FUNCTIONS),
        desc: HeapDesc {
            kind: 0,
            count: 8,
            flags: SHADER_VISIBLE,
            nodes: 0,
        },
        start,
        memory: None,
        host: Default::default(),
        pending: Default::default(),
        written: None,
    });
    let Some(host_heap) = HostHeap::new(false, 8) else {
        return; // no host GPU
    };
    heap.host.set(Some(host_heap)).ok().unwrap();
    SHADER_HEAPS
        .write()
        .unwrap()
        .push((start, start + 256, &*heap as *const Heap as usize));
    let h = heap.host.get().unwrap().as_ref().unwrap();
    std::thread::scope(|s| {
        // Pause the copy at slot 1 so the observer runs after slot 0 was mirrored.
        let second = h.made.lock(1);
        let a = s.spawn(move || mirror_range(start, 2, 32));
        let limit = std::time::Instant::now() + std::time::Duration::from_secs(8);
        let mut reached = false;
        while std::time::Instant::now() < limit {
            if !h.spanned.all(|i| i == 0).is_empty() {
                reached = true;
                break;
            }
            std::thread::yield_now();
        }
        if reached {
            // Wait until the producer has released the first slot.
            drop(h.made.lock(0));
            if stale {
                let victims = h.note_buffer(2, Some(&view(128)), false);
                assert!(victims.iter().any(|&(slot, _)| slot == 0));
                h.unmake_stale(2, victims);
            } else {
                h.texture_slot_tabled(0, true);
            }
        }
        drop(second);
        a.join().unwrap();
        assert!(reached);
    });
    let order = h.texture_slots_due(u64::MAX, 16).0;
    assert!(
        !order.iter().any(|&(i, _)| i == 0),
        "shared bulk mirror left slot 0 queued: {order:?}"
    );
}
