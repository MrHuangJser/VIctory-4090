use super::*;
use crate::object::{S_OK, slot};

#[test]
fn single_range_dispatch_preserves_complete_descriptor_bytes() {
    use std::ptr::null;

    for kind in 0..4 {
        let step = increment(kind).unwrap() as usize;
        let words = step / size_of::<u64>();
        for (source_size, destination_size) in [
            (None, None),
            (None, Some(4)),
            (Some(3), None),
            (Some(4), Some(4)),
            (Some(3), Some(2)),
            (Some(0), Some(4)),
            (Some(2), Some(0)),
        ] {
            for destination in [1, 4] {
                let mut actual: [u64; 128] = std::array::from_fn(|i| i as u64 + 17);
                let mut expected = actual;
                let copied =
                    source_size.unwrap_or(1).min(destination_size.unwrap_or(1)) as usize;
                expected.copy_within(..copied * words, destination * words);
                let src = actual.as_mut_ptr() as u64;
                let dst = src + (destination * step) as u64;

                copy(
                    null(),
                    1,
                    &dst,
                    destination_size.as_ref().map_or(null(), std::ptr::from_ref),
                    1,
                    &src,
                    source_size.as_ref().map_or(null(), std::ptr::from_ref),
                    kind,
                );
                assert_eq!(
                    actual, expected,
                    "{kind} {source_size:?} {destination_size:?} {destination}"
                );
            }
        }
    }
}

#[test]
fn general_path_snapshots_metadata_before_overwriting_it() {
    let mut descriptors = [11u64, 12, 13, 14, 21, 22, 23, 24, 0, 0, 0, 0, 0, 0, 0, 0];
    let slots = descriptors.as_mut_ptr();
    let start = slots as u64;
    let dest = [start + 64, start + 96];
    // SAFETY: both initialized source handle entries are in the first
    // destination slot, and all descriptor accesses stay in the array.
    unsafe {
        slots.add(8).write(start);
        slots.add(9).write(start + 32);
        copy(
            std::ptr::null(),
            2,
            dest.as_ptr(),
            std::ptr::null(),
            2,
            slots.add(8),
            std::ptr::null(),
            0,
        );
    }
    assert_eq!(
        descriptors,
        [
            11, 12, 13, 14, 21, 22, 23, 24, 11, 12, 13, 14, 21, 22, 23, 24
        ]
    );
}

/// What newer titles pass; tests use it throughout, so that reading the
/// placement stays inside the value.
#[repr(C)]
struct Extended(HeapDesc, Placement);

fn create(desc: HeapDesc, placement: Placement, out: &mut This) -> HRESULT {
    let extended = Extended(desc, placement);
    create_heap(std::ptr::null(), &extended.0, &HEAP_IIDS[0], out)
}

#[cfg(windows)]
#[test]
fn raw_heap_sync_stops_before_dynamic_host_slots() {
    let start = 0x1000usize;
    let step = 32;
    let capped = 5;
    assert_eq!(
        changed_slots(
            start + 3 * step + 4,
            start + 4 * step + 8,
            start,
            step as u64,
            capped
        ),
        3..5
    );
    assert_eq!(
        changed_slots(
            start + 6 * step,
            start + 9 * step,
            start,
            step as u64,
            capped
        ),
        5..5
    );
}

#[test]
fn heaps_hold_count_descriptors_from_their_start() {
    let null = std::ptr::null();
    let desc = HeapDesc {
        kind: 0,
        count: 1000,
        flags: 1,
        nodes: 0,
    };
    let none = Placement {
        address: 0,
        size: 0,
    };
    let mut h = null;
    assert_eq!(create(desc, none, &mut h), S_OK);
    let cpu = slot::<extern "system" fn(This) -> u64>(h, 0x48)(h);
    assert_eq!(cpu % 64, 0);
    assert_eq!(slot::<extern "system" fn(This) -> u64>(h, 0x50)(h), cpu);
    assert_eq!(increment_size(null, 0), 32);
    // SAFETY: the heap holds 1000 descriptors of 32 bytes.
    unsafe { (cpu as *mut u8).add(999 * 32 + 31).write(1) };
    assert_eq!(increment_size(null, 9), 0);
    let bad = HeapDesc { kind: 9, ..desc };
    assert_eq!(create(bad, none, &mut h), E_INVALIDARG);
}

/// A descriptor copied into a placed heap as bytes is mirrored before
/// the next submission, even though no descriptor method saw the copy.
#[cfg(windows)]
#[test]
fn records_copied_as_bytes_are_made_at_the_next_sync() {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree,
    };
    const MEM_WRITE_WATCH: u32 = 0x20_0000;
    let memory = unsafe {
        VirtualAlloc(
            std::ptr::null(),
            crate::watch::PAGE,
            MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH,
            PAGE_READWRITE,
        )
    };
    assert!(!memory.is_null());
    let desc = HeapDesc {
        kind: SAMPLERS,
        count: 64,
        flags: SHADER_VISIBLE,
        nodes: 1,
    };
    let placement = Placement {
        address: memory as u64,
        size: 64 * 16,
    };
    let mut h: This = std::ptr::null();
    assert_eq!(create(desc, placement, &mut h), S_OK);
    if let Some(host) = heap(h).host() {
        let mut elsewhere = [0u64; 2];
        let source = elsewhere.as_mut_ptr() as u64;
        let sampler = [21, 3, 3, 3, 0, 1, 0, 0, 0, 0, 0, 0x7f7f_ffff, 0];
        create_sampler(std::ptr::null(), &sampler, source);
        // SAFETY: the heap slot and source both hold 16 descriptor bytes.
        unsafe {
            std::ptr::copy_nonoverlapping(
                source as *const u8,
                memory.cast::<u8>().add(5 * 16),
                16,
            )
        };
        assert!(!host.made(5));
        sync_heaps();
        assert!(host.made(5));
    }
    slot::<extern "system" fn(This) -> u32>(h, 0x10)(h);
    // SAFETY: this allocation belongs to the test.
    unsafe { VirtualFree(memory, 0, MEM_RELEASE) };
}

/// Two placed views alike but for the words their kind does not use
/// (the padding after the component mapping, the union's unused tail)
/// are one record; a used word still tells them apart.
#[test]
fn placed_views_ignore_unused_view_words() {
    let mut slot = [0u32; 8];
    let handle = slot.as_mut_ptr() as u64;
    let null = std::ptr::null();
    let resource = [1, 0, 0, 0, 0x4000, 0, 1, 0x10001, 0, 1, 0, 1, 0, 0];
    // A structured buffer view: words 4-5 first element, 6 count, 7
    // stride, 8 flags; 3 and 9 are not used.
    let srv = [0, 1, 0x1688, 0, 16, 0, 64, 16, 0, 0, 0x1000, 0x6, 0, 0, 0, 0];
    // An unordered buffer view: words 2-3 first element, 4 count, 5
    // stride, 6-7 counter offset, 8 flags; 9 is not used.
    let uav = [0, 1, 16, 0, 64, 16, 0, 0, 0, 0, 0x1000, 0x6, 0, 0, 0, 0];
    for (unordered, create, desc, unused, used) in [
        (false, create_placed_srv as extern "system" fn(_, _, _, _), srv, [3usize, 9], 6usize),
        (true, create_placed_uav, uav, [9, 9], 4),
    ] {
        create(null, &resource, &desc, handle);
        let first = slot;
        // Kept as `normal_placed` makes it (a buffer view's first element folded into its address).
        let (r, d) = normal_placed(unordered, resource, desc);
        assert_eq!(view(handle), Some(View::Placed(unordered, r, d)));
        let mut noisy = desc;
        for w in unused {
            noisy[w] = 0xdead_beef;
        }
        create(null, &resource, &noisy, handle);
        assert_eq!(slot, first, "unused words left out");
        let mut other = desc;
        other[used] += 1;
        create(null, &resource, &other, handle);
        assert_ne!(slot, first, "a used word counts");
    }
    // A 2D texture view uses four words of the union (4-7): 8 and 9 go.
    let mut tex = [28, 4, 0x1688, 0x77, 0, 1, 0, 0, 0x55, 0x66, 0x2000, 0x6, 0, 0, 0, 0];
    create_placed_srv(null, &resource, &tex, handle);
    tex[3] = 0;
    (tex[8], tex[9]) = (0, 0);
    assert_eq!(view(handle), Some(View::Placed(false, resource, tex)));
}

#[test]
fn placed_views_share_resources_across_description_padding() {
    let mut slot = [0u32; 8];
    let handle = slot.as_mut_ptr() as u64;
    let view_desc = [0u32; 16];
    let null = std::ptr::null();
    let mut resource = [3, 0, 0, 0, 8, 0, 8, 0x10001, 28, 1, 0, 0, 0, 0];
    let expected = resource;
    for (unordered, create) in [
        (false, create_placed_srv as extern "system" fn(_, _, _, _)),
        (true, create_placed_uav),
    ] {
        create(null, &expected, &view_desc, handle);
        let first = slot;
        resource[1] = 0xaaaa_aaaa;
        resource[13] = 0xbbbb_bbbb;
        create(null, &resource, &view_desc, handle);
        assert_eq!(slot, first);
        assert_eq!(
            view(handle),
            Some(View::Placed(unordered, expected, view_desc))
        );
        let mut other = resource;
        other[12] = 4;
        create(null, &other, &view_desc, handle);
        assert_ne!(slot, first);
    }
}

/// A null constant buffer view description writes a null view over the
/// slot, as D3D12 does: the view there before is not read again.
#[test]
fn a_null_cbv_clears_the_view_there_before() {
    let null = std::ptr::null();
    let slots = [0u64; 2 * 4];
    let at = slots.as_ptr() as u64;
    create_cbv(null, &[0x1000, 1, 256, 0], at);
    assert_eq!(view(at), Some(View::Constant(0x1_0000_1000, 256)));
    create_cbv(null, std::ptr::null(), at);
    assert_eq!(view(at), Some(View::Constant(0, 0)));
    create_srv(null, null, std::ptr::null(), at);
    assert_eq!(view(at), Some(View::Shader(0, None)));
    create_cbv(null, std::ptr::null(), at);
    assert_eq!(view(at), Some(View::Constant(0, 0)));
}

#[test]
fn views_survive_copies() {
    let null = std::ptr::null();
    let mut heap = vec![0u64; 4 * 8]; // four 32-byte slots
    let at = |i: usize| heap.as_ptr() as u64 + 32 * i as u64;
    let (s0, s1, s2, s3) = (at(0), at(1), at(2), at(3));
    create_cbv(null, &[0x1000, 1, 256, 0], s0);
    assert_eq!(view(s0), Some(View::Constant(0x1_0000_1000, 256)));
    create_srv(null, null, std::ptr::null(), s1);
    assert_eq!(view(s1), Some(View::Shader(0, None)));
    // The same view twice is one entry.
    create_srv(null, null, std::ptr::null(), s2);
    // SAFETY: both slots are in `heap`.
    assert_eq!(unsafe { *(s1 as *const [u32; 3]) }, unsafe {
        *(s2 as *const [u32; 3])
    });
    // Two ranges of one into one range of two.
    let (dst, dst_n, src, src_n) = ([s2], [2u32], [s0, s1], [1u32, 1]);
    copy(
        null,
        1,
        dst.as_ptr(),
        dst_n.as_ptr(),
        2,
        src.as_ptr(),
        src_n.as_ptr(),
        0,
    );
    assert_eq!(view(s2), view(s0));
    assert_eq!(view(s3), view(s1));
    assert_eq!(view(at(0) + 8), None);
    heap[0] = 0;
}

/// Constant buffer views are named whole in their records: any address
/// a program can have, any size below 16 KiB, multiples of 256 bytes
/// up to 4 MiB; what does not fit says so.
#[test]
fn constant_views_fit_their_records() {
    let top = (1u64 << CONSTANT_ADDRESS_BITS) - 1;
    for address in [0u64, 0x100, 0x2602_0000, 0xd_6b60_0000, 0x7ffd_a34f_0000, top] {
        for size in [0u32, 1, 255, 256, 4000, (1 << 14) - 1, 1 << 14, 65536, (1 << 22) - 256] {
            let [i, generation] = constant_words(address, size).expect("fits");
            assert_eq!(generation >> KIND_SHIFT, CONSTANT);
            assert_eq!(view_at(i, generation), Some(View::Constant(address, size)), "{address:#x} {size}");
        }
    }
    assert_eq!(constant_words(top + 1, 256), None, "an address past 47 bits");
    assert_eq!(constant_words(0x1000, (1 << 14) + 1), None, "16 KiB or more, no multiple of 256");
    assert_eq!(constant_words(0x1000, 1 << 22), None, "4 MiB");
    // Different views never share their words.
    assert_ne!(constant_words(0x1000, 256), constant_words(0x1000, 512));
    assert_ne!(constant_words(0x1000, 256), constant_words(0x1100, 256));
    assert_ne!(constant_words(0x1000, 1 << 14), constant_words(0x1000, 64));
}

/// Entries of views no resource releases stay under their cap: the
/// oldest go stale, the newest still name their views, entries are
/// reused rather than added, and views of resources are never dropped.
#[test]
fn ownerless_entries_are_capped() {
    let mut views = Views {
        list: Vec::new(),
        index: FastMap::default(),
        by_resource: FastMap::default(),
        free: Vec::new(),
        ownerless: std::collections::VecDeque::new(),
    };
    let placed = |n: u32| View::Placed(false, [n; 14], [n; 16]);
    let named = |views: &Views, words: [u32; 2], view: &View| {
        views.list.get(words[0] as usize).is_some_and(|(v, g)| *g == words[1] && v == view)
    };
    let words: Vec<[u32; 2]> = (0..10).map(|n| views.entry_kept(placed(n), 4)).collect();
    assert_eq!(views.index.len(), 4, "four kept");
    assert!(views.list.len() <= 5, "entries reused, not added: {}", views.list.len());
    for n in 0..6 {
        assert!(!named(&views, words[n], &placed(n as u32)), "entry {n} stale");
    }
    for n in 6..10 {
        assert!(named(&views, words[n], &placed(n as u32)), "entry {n} kept");
    }
    // The same view written again keeps its words.
    assert_eq!(views.entry_kept(placed(9), 4), words[9]);
    // A view of a resource is freed with the resource only.
    let shader = View::Shader(0x1234, None);
    let kept = views.entry_kept(shader.clone(), 4);
    for n in 10..40 {
        views.entry_kept(placed(n), 4);
    }
    assert!(named(&views, kept, &shader));
    assert!(views.list.len() <= 6);
    // 0 keeps them all.
    for n in 40..60 {
        views.entry_kept(placed(n), 0);
    }
    assert_eq!(views.index.len(), 1 + 4 + 20);
}

/// The leak of run 65: a title that writes constant buffer views and
/// views of placed memory at ever new addresses adds nothing to the
/// table; one shape stands for all the placed views alike.
#[test]
fn buffer_views_differing_in_padding_are_one_shape_and_offsets_stay_apart() {
    let null = std::ptr::null();
    let slots = [0u64; 4];
    let at = slots.as_ptr() as u64;
    // A raw buffer view of 17 dwords (format 0x27, raw flag), its
    // resource 0x1_0000 bytes wide; padding as a stack might leave it.
    let resource = |junk: u32, width: u32| -> [u32; 14] {
        [1, junk, 0, 0, width, 0, 1, 0x10001, 0, 1, 0, 1, 0, junk ^ 0x5a5a]
    };
    let view_desc = |junk: u32, first: u32, address: u64| -> [u32; 16] {
        let mut d = [0u32; 16];
        d[..10].copy_from_slice(&[0x27, 1, 0x1688, junk, first, 0, 17, 0, 1, junk.rotate_left(7)]);
        (d[10], d[11]) = (address as u32, (address >> 32) as u32);
        d[12] = 0x16;
        d
    };
    let base = 0xd_7771_0000u64;
    let kept: [u32; 14] = [1, 0, 0, 0, 0x1_0000, 0, 1, 0x10001, 0, 1, 0, 1, 0, 0];
    let mut seen = Vec::new();
    for n in 0..500u32 {
        // Other padding every time, seven offsets into one ring.
        create_placed_srv(null, &resource(n.wrapping_mul(0x9e37_79b9), 0x1_0000), &view_desc(n.wrapping_mul(0x85eb_ca6b), n % 7, base), at);
        let Some(View::Placed(false, r, d)) = view(at) else { panic!("a placed view") };
        // Padding cleared; the first element and the address kept as given
        // (folding them is VICTORY_PLACED_FOLD=1, off: it swapped clothing).
        assert_eq!(u64::from(d[10]) | u64::from(d[11]) << 32, base);
        assert_eq!((d[4], d[5], d[6], r), (n % 7, 0, 17, kept));
        assert_eq!((r[1], r[13], d[3], d[9]), (0, 0, 0, 0));
        seen.push((r, d[..10].to_vec()));
    }
    seen.sort();
    seen.dedup();
    assert_eq!(seen.len(), 7, "one shape for each offset, whatever the padding");
}

#[test]
fn views_at_new_addresses_add_no_entries() {
    let null = std::ptr::null();
    let slots = [0u64; 4];
    let at = slots.as_ptr() as u64;
    // A resource description and a view no other test uses; words 1 and
    // 13 are the description's padding, which placed views keep as zero.
    let resource: [u32; 14] = std::array::from_fn(|k| if k == 1 || k == 13 { 0 } else { 0x5ee0_0000 + k as u32 });
    let mut desc: [u32; 16] = std::array::from_fn(|k| 0x7a70_0000 + k as u32);
    // (As views are kept: their padding cleared, `normal_placed`.)
    let kept = normal_placed(false, resource, desc).0;
    let mine = |v: &View| match v {
        View::Constant(address, _) => (0x6_0000_0000..0x6_1000_0000).contains(address),
        View::Placed(_, r, _) => *r == kept,
        _ => false,
    };
    let entries = || -> usize {
        (0..VIEW_SHARDS_COUNT)
            .map(|s| shard_read(s).list.iter().filter(|(v, _)| mine(v)).count())
            .sum()
    };
    let shapes = || shapes_read().keys().filter(|s| s.1 == kept).count();
    for n in 0..20_000u64 {
        let address = 0x6_0000_0000 + n * 0x100;
        create_cbv(null, &[address as u32, (address >> 32) as u32, 512, 0], at);
        assert_eq!(view(at), Some(View::Constant(address, 512)));
        let placed = 0xd_4940_0000 + n * 0x1_0000;
        (desc[10], desc[11]) = (placed as u32, (placed >> 32) as u32);
        create_placed_srv(null, &resource, &desc, at);
        let (r, d) = normal_placed(false, resource, desc);
        assert_eq!(view(at), Some(View::Placed(false, r, d)));
    }
    assert_eq!(entries(), 0, "no table entries");
    assert_eq!(shapes(), 1, "one shape for 20,000 placed views");
    // The same shape, unordered: another shape.
    create_placed_uav(null, &resource, &desc, at);
    let (r, d) = normal_placed(true, resource, desc);
    assert_eq!(view(at), Some(View::Placed(true, r, d)));
    assert_eq!(shapes(), 2);
    // Placed memory past 1 TiB (not title memory) is a table entry.
    (desc[10], desc[11]) = (0, 0x100);
    create_placed_srv(null, &resource, &desc, at);
    let (r, d) = normal_placed(false, resource, desc);
    assert_eq!(view(at), Some(View::Placed(false, r, d)));
    assert_eq!(entries(), 1);
    // A record's words are the same for the same view (the host knows
    // a slot's view by them), and differ with the address.
    // SAFETY: both handles are slots of 32 bytes above.
    let words = |handle: u64| unsafe { *(handle as *const [u32; 3]) };
    let other = [0u64; 4];
    create_cbv(null, &[0x40, 6, 512, 0], at);
    create_cbv(null, &[0x40, 6, 512, 0], other.as_ptr() as u64);
    assert_eq!(words(at), words(other.as_ptr() as u64));
    create_cbv(null, &[0x140, 6, 512, 0], other.as_ptr() as u64);
    assert_ne!(words(at), words(other.as_ptr() as u64));
}

/// A released resource's views go stale; the same view of a new
/// resource at the same address is a new record.
#[test]
fn views_die_with_their_resource() {
    let null = std::ptr::null();
    let slots = [0u64; 2 * 4];
    let (a, b) = (slots.as_ptr() as u64, slots.as_ptr() as u64 + 32);
    let resource = 0x7777_0000usize as This;
    create_srv(null, resource, std::ptr::null(), a);
    assert_eq!(view(a), Some(View::Shader(0x7777_0000, None)));
    forget(0x7777_0000);
    assert_eq!(view(a), None, "stale after release");
    create_srv(null, resource, std::ptr::null(), b);
    assert_eq!(view(b), Some(View::Shader(0x7777_0000, None)));
    // SAFETY: both slots are in `slots`.
    let (old, new) = unsafe { (*(a as *const [u32; 3]), *(b as *const [u32; 3])) };
    assert_ne!(old, new, "a new generation");
}

/// The title places its shader-visible heap in its own memory
/// and checks that the heap starts there.
#[test]
fn placed_heaps_start_at_the_title_memory() {
    let mut memory = vec![0u8; 64 * 32];
    let address = memory.as_mut_ptr() as u64;
    let desc = HeapDesc {
        kind: 0,
        count: 64,
        flags: 1,
        nodes: 1,
    };
    let mut h = std::ptr::null();
    assert_eq!(
        create(
            desc,
            Placement {
                address,
                size: 64 * 32
            },
            &mut h
        ),
        S_OK
    );
    assert_eq!(slot::<extern "system" fn(This) -> u64>(h, 0x48)(h), address);
    assert_eq!(slot::<extern "system" fn(This) -> u64>(h, 0x50)(h), address);
    // A size that does not match the count is not a placement.
    assert_eq!(create(desc, Placement { address, size: 7 }, &mut h), S_OK);
    assert_ne!(slot::<extern "system" fn(This) -> u64>(h, 0x48)(h), address);
}

#[cfg(windows)]
#[test]
fn contiguous_descriptor_copies_replay_pending_and_update_live_slots() {
    let null = std::ptr::null();
    let desc = HeapDesc { kind: SAMPLERS, count: 320, flags: SHADER_VISIBLE, nodes: 0 };
    let mut h = null;
    assert_eq!(create(desc, Placement { address: 0, size: 0 }, &mut h), S_OK);
    let heap = heap(h);
    let dst = heap.start;
    let mut source = [[0u64; 2]; 304];
    let src = source.as_mut_ptr() as u64;
    for i in [0, 255, 256, 303] {
        create_sampler(null, &[21, 3, 3, 3, 0, 1, 0, 0, 0, 0, 0, 0x7f7f_ffff, 0], src + i * 16);
    }
    copy_simple(null, 304, dst, src, SAMPLERS);
    assert_eq!(heap.pending.lock().unwrap().as_slice(), (0..304).collect::<Vec<_>>());
    if crate::host::host().is_some() {
        let host = heap.host().expect("host sampler heap");
        for i in [0, 255, 256, 303] {
            assert!(host.made(i));
        }
        // SAFETY: these are full descriptors in the live source and destination.
        unsafe {
            std::ptr::copy_nonoverlapping(src as *const u8, (dst + 16) as *mut u8, 16);
            (dst as *mut [u64; 2]).write_unaligned([0; 2]);
        }
        copy_simple(null, 304, dst, dst, SAMPLERS);
        assert!(!host.made(0));
        assert!(host.made(1));
        assert!(host.made(303));
    }
    release(h);
}

#[test]
fn w14_hooked_sync_uses_in_place_avx2() {
    assert!(use_in_place_sync(true, 32, true, false));
    assert!(use_in_place_sync(true, 32, true, true));
    assert!(!use_in_place_sync(false, 32, true, true));
    assert!(!use_in_place_sync(true, 16, true, true));
    assert!(!use_in_place_sync(true, 32, false, true));
}
