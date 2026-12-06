use super::*;
#[test]
fn audit_range_matches_individual_with_aliases() {
    let memory = [0u64; 16];
    let start = memory.as_ptr() as u64;
    let register = |start, count| {
        let h = Box::new(Heap {
            object: Object::new(&FUNCTIONS),
            desc: HeapDesc {
                kind: 0,
                count,
                flags: SHADER_VISIBLE,
                nodes: 0,
            },
            start,
            memory: None,
            host: Default::default(),
            pending: Default::default(),
            written: None,
        });
        let mut heaps = SHADER_HEAPS.write().unwrap();
        heaps.push((
            start,
            start + u64::from(count) * 32,
            &*h as *const Heap as usize,
        ));
        update_shader_heap_range(&heaps);
        h
    };
    let earlier = register(start + 32, 1);
    let later = register(start, 3);
    for i in 0..3 {
        mirror(start + i * 32);
    }
    let take = || {
        (
            std::mem::take(&mut *earlier.pending.lock().unwrap()),
            std::mem::take(&mut *later.pending.lock().unwrap()),
        )
    };
    let expected = take();
    mirror_range(start, 3, 32);
    assert_eq!(take(), expected);
    mirror_ranges(32, [(start, 1), (start + 32, 1), (start + 64, 1)].into_iter());
    assert_eq!(take(), expected);
}

#[cfg(windows)]
#[test]
fn copy_multi_range_preserves_bytes_and_mirrors_single_slot_ranges() {
    let mut src_buf = [0u8; 32 * 4];
    for slot in 0..4usize {
        src_buf[slot * 32..(slot + 1) * 32].fill((slot + 1) as u8);
    }
    let mut dst_buf = [0u8; 32 * 5];
    let dst_base = dst_buf.as_mut_ptr() as u64;
    let src_base = src_buf.as_ptr() as u64;
    let heap = Box::new(Heap {
        object: Object::new(&FUNCTIONS),
        desc: HeapDesc {
            kind: 0,
            count: 5,
            flags: SHADER_VISIBLE,
            nodes: 0,
        },
        start: dst_base,
        memory: None,
        host: Default::default(),
        pending: Default::default(),
        written: None,
    });
    {
        let mut heaps = SHADER_HEAPS.write().unwrap();
        heaps.push((
            dst_base,
            dst_base + 5 * 32,
            &*heap as *const Heap as usize,
        ));
        update_shader_heap_range(&heaps);
    }
    let dst_starts = [dst_base, dst_base + 64, dst_base + 128];
    let dst_sizes = [1u32, 2, 1];
    let src_starts = [src_base, src_base + 32, src_base + 64, src_base + 96];
    copy(
        std::ptr::null(),
        dst_starts.len() as u32,
        dst_starts.as_ptr(),
        dst_sizes.as_ptr(),
        src_starts.len() as u32,
        src_starts.as_ptr(),
        std::ptr::null(),
        0,
    );
    assert_eq!(&dst_buf[0..32], &[1u8; 32]);
    assert_eq!(&dst_buf[32..64], &[0u8; 32]);
    assert_eq!(&dst_buf[64..96], &[2u8; 32]);
    assert_eq!(&dst_buf[96..128], &[3u8; 32]);
    assert_eq!(&dst_buf[128..160], &[4u8; 32]);
    assert_eq!(*heap.pending.lock().unwrap(), vec![0, 2, 3, 4]);
}
