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

#[test]
fn mirror_skips_sampler_view_on_srv_heap() {
    use crate::descriptor::{VIEW_TAG, words_for};

    let Some(host_heap) = HostHeap::new(false, 8) else {
        return; // no host GPU
    };
    let words = words_for(View::Sampler([0; 13]));
    let mut record = [0u32; 8];
    record[..3].copy_from_slice(&[VIEW_TAG, words[0], words[1]]);
    let handle = record.as_ptr() as u64;
    // Mirroring a sampler record into a CBV_SRV_UAV heap must not call
    // `ID3D12Device::CreateSampler` on the non-sampler heap (D3D12 id=646).
    let view = host_heap.mirror(0, handle, true);
    assert!(matches!(view, Some(View::Sampler(_))));
}

#[test]
fn stage_listed_on_hit_releases_view_shard_lock() {
    use crate::descriptor::{VIEW_TAG, words_for};

    let Some(host_heap) = HostHeap::new(false, 8) else {
        return; // no host GPU
    };
    // Create a real committed texture resource so `View::Shader` is stored in
    // `VIEW_SHARDS` (`gen >> KIND_SHIFT == 0`) and takes the `with_view_at`
    // cold-miss path inside `stage_listed_with`.
    let (heap_props, desc) = crate::resource::readback_test_descriptions();
    let iid_resource = crate::object::guid(
        0x696442be,
        0xa72e,
        0x4059,
        [0xbc, 0x79, 0x5b, 0x5c, 0x98, 0x04, 0x0f, 0xad],
    );
    let mut res: crate::object::This = std::ptr::null_mut();
    let hr = crate::resource::create_committed(
        std::ptr::null_mut(),
        &heap_props,
        0,
        &desc,
        0,
        std::ptr::null(),
        &iid_resource,
        (&raw mut res).cast(),
    );
    assert_eq!(hr, 0);
    assert!(!res.is_null());

    // `R32_FLOAT` Texture2D SRV over the committed texture.
    let srv_desc = [41, 4, 0x1688, 0, 0, 1, 0, 0, 0, 0];
    let pair = words_for(View::Shader(res as usize, Some(srv_desc)));
    assert_eq!(pair[1] >> 29, 0, "object-backed view must live in VIEW_SHARDS");
    let (shard, _) = super::super::decode_view_id(pair[0]);
    let words = [VIEW_TAG, pair[0], pair[1]];

    let mut batch = host_heap.begin_table_batch();
    let mut retired = Vec::new();
    let mut on_hit_called = false;
    let outcome = batch.stage_listed_with(0x1234, words, 0, &mut retired, |_, _, hit| {
        assert!(!hit, "first lookup must be a cold miss");
        on_hit_called = true;
        // Must NOT hold `VIEW_SHARDS[shard].read()` here; otherwise a
        // concurrent `descriptor::forget` (`shard_write`) deadlocks when
        // `on_hit` invokes `HostHeap::mirror_after` -> `mirror_inner` ->
        // `with_view_at` on the same shard.
        assert!(
            super::super::view_shards()[shard].try_write().is_ok(),
            "stage_listed_with held VIEW_SHARDS[{shard}] read lock across on_hit"
        );
    });
    assert!(matches!(outcome, ListedOutcome::Hit));
    assert!(on_hit_called);
    drop(batch);
    // Release the console Resource via its COM vtable slot 2 (`IUnknown::Release`).
    // SAFETY: `res` was created by `create_committed` with refcount 1.
    unsafe {
        let vtable = *(res as *const *const extern "system" fn(crate::object::This) -> u32);
        (*vtable.add(2))(res);
    }
}
