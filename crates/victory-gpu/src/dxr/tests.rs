use super::*;

fn desc_bytes(dest: u64, flags: u32, count: u32, descs: u64) -> Vec<u8> {
    let mut b = Vec::new();
    b.extend(dest.to_le_bytes()); // result
    b.extend(1u32.to_le_bytes()); // bottom level
    b.extend(flags.to_le_bytes());
    b.extend(count.to_le_bytes());
    b.extend(0u32.to_le_bytes()); // desc layout: an array
    b.extend(descs.to_le_bytes());
    b.extend(0u64.to_le_bytes()); // source
    b.extend(0x1_dc00_0000u64.to_le_bytes()); // scratch
    assert_eq!(b.len(), BUILD_DESC_BYTES);
    b
}

fn element_bytes(desc: &[u8], postbuilds: u32, postbuild_descs: u64) -> Vec<u8> {
    let mut b = desc.to_vec();
    b.extend(u64::from(postbuilds).to_le_bytes());
    b.extend(postbuild_descs.to_le_bytes());
    b.extend([0u8; 16]);
    assert_eq!(b.len(), ELEMENT_BYTES);
    b
}

fn triangles(indices: u32, vertices: u32, buffer: u64) -> Geometry {
    Geometry::Triangles {
        flags: 1,
        transform: 0,
        index_format: 57,
        vertex_format: 6,
        indices,
        vertices,
        index_buffer: buffer,
        vertex_buffer: buffer + 0x100,
        vertex_stride: 12,
    }
}

fn geometry_bytes(indices: u32, vertices: u32) -> Vec<u8> {
    let mut b = vec![0u8; GEOMETRY_DESC_BYTES];
    b[0..4].copy_from_slice(&0u32.to_le_bytes()); // triangles
    b[4..8].copy_from_slice(&1u32.to_le_bytes());
    b[16..20].copy_from_slice(&57u32.to_le_bytes());
    b[20..24].copy_from_slice(&6u32.to_le_bytes());
    b[24..28].copy_from_slice(&indices.to_le_bytes());
    b[28..32].copy_from_slice(&vertices.to_le_bytes());
    b
}

#[test]
fn sizes_are_answered_unless_switched_off() {
    assert!(parse_answers(None));
    assert!(parse_answers(Some("1")));
    assert!(!parse_answers(Some(" 0 ")));
}

#[test]
fn only_the_two_methods_are_wrapped() {
    assert_eq!(wrapper_of(BATCHED_SYMBOL).map(|w| w.0), Some(BATCHED));
    assert_eq!(wrapper_of(PREBUILD_SYMBOL).map(|w| w.0), Some(PREBUILD));
    assert_eq!(wrapper_of("?SomethingElse@XboxBvhBuilder@@QEAAXXZ"), None);
}

#[test]
fn a_batched_element_holds_its_postbuild_descs() {
    let desc = desc_bytes(0xd_6000_8700, 0xa, 1, 0xd_1000_6ed0);
    let e = element_bytes(&desc, 1, 0x5f_f000_5d50);
    let got = Element::parse(&e).unwrap();
    assert_eq!(
        (got.desc.dest, got.postbuilds, got.postbuild_descs),
        (0xd_6000_8700, 1, 0x5f_f000_5d50)
    );
    assert!(got.desc.plausible());
    assert_eq!(got.desc.inputs, Inputs::parse(&desc[8..]).unwrap());
    assert_eq!(Element::parse(&e[..72]), None);
}

#[test]
fn sizes_follow_from_counts_not_from_addresses() {
    let inputs = |flags, descs| Inputs {
        top: false,
        flags,
        count: 1,
        pointers: false,
        descs,
    };
    let key = inputs(0xa, 0x1000).key(&[triangles(300, 120, 0x7000)]);
    assert_eq!(key, inputs(0xa, 0x2000).key(&[triangles(300, 120, 0x9000)]));
    assert_ne!(key, inputs(0xa, 0x1000).key(&[triangles(303, 120, 0x7000)]));
    assert_ne!(key, inputs(0xa, 0x1000).key(&[triangles(300, 121, 0x7000)]));
    assert_ne!(key, inputs(0xb, 0x1000).key(&[triangles(300, 120, 0x7000)]));
    assert_ne!(
        key,
        inputs(0xa, 0x1000).key(&[Geometry::Boxes {
            flags: 1,
            count: 100,
            boxes: 0x7000,
            stride: 24
        }])
    );
}

#[test]
fn told_sizes_are_bounded() {
    let mut told = Told::default();
    for key in 0..TOLD as u64 + 10 {
        told.put(key, key + 1);
    }
    told.put(TOLD as u64 + 9, 7);
    assert_eq!((told.sizes.len(), told.order.len()), (TOLD, TOLD));
    assert_eq!(told.sizes.get(&9), None);
    assert_eq!(told.sizes.get(&10), Some(&11));
    assert_eq!(told.sizes.get(&(TOLD as u64 + 9)), Some(&7));
}

#[test]
fn a_late_store_stays_off_an_answered_slot() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    reset_slots();
    let title = Box::new([0x11u8; 32]);
    let at = title.as_ptr() as usize;
    let mut merged = *title;
    merged[4..20].fill(0x22);
    assert_eq!(keep_answers(at, &*title, &merged), None);
    let slot = at as u64 + 8;
    assert!(hold_slot(slot));
    let kept = keep_answers(at, &*title, &merged).unwrap();
    assert_eq!(
        (&kept[4..8], &kept[8..16], &kept[16..20]),
        (&[0x22; 4][..], &[0x11; 8][..], &[0x22; 4][..])
    );
    let kept = keep_answers(at + 12, &title[12..], &merged[12..]).unwrap();
    assert_eq!((&kept[..4], &kept[4..8]), (&[0x11; 4][..], &[0x22; 4][..]));
    assert_eq!(keep_answers(at, &*title, &*title), None);
    assert_eq!(keep_answers(at + 16, &title[16..], &merged[16..]), None);
    free_slot(slot);
    assert_eq!(keep_answers(at, &*title, &merged), None);
}

/// The builder's prebuild method in the test below: 0x1000 a geometry.
extern "system" fn told(_: *mut c_void, inputs: *const c_void, _: *const c_void, info: *mut u64) {
    // SAFETY: the test's inputs and its three qwords.
    unsafe {
        let n = inputs.cast::<u32>().add(2).read_unaligned();
        info.write(u64::from(n) * 0x1000);
        info.add(1).write(0x40);
        info.add(2).write(0x20);
    }
}

#[test]
fn a_compacted_size_is_answered_with_what_the_builder_said() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    reset_slots();
    let post = |slot: u64, kind: u32| {
        let mut b = slot.to_le_bytes().to_vec();
        b.extend(u64::from(kind).to_le_bytes());
        b
    };
    REAL[PREBUILD].store(told as *const () as usize, Ordering::Relaxed);
    let slots = Box::new([0xAAAAu64; 4]);
    let slot = |k: usize| std::ptr::from_ref(&slots[k]) as u64;
    let posts = [
        post(slot(0), COMPACTED_SIZE),
        post(slot(1), COMPACTED_SIZE),
        [post(slot(2), COMPACTED_SIZE), post(slot(3), 3)].concat(),
    ];
    // The title asks the first structure's size before the build.
    let asked = geometry_bytes(300, 120);
    let asked_desc = desc_bytes(0x100, 0xa, 2, asked.as_ptr() as u64);
    let mut info = [0u64; 3];
    prebuild(
        std::ptr::null_mut(),
        asked_desc[8..].as_ptr().cast(),
        std::ptr::null(),
        info.as_mut_ptr(),
    );
    assert_eq!(info[0], 0x2000);
    // Three builds: one was told, two are asked of the builder again.
    let (one, two, three) = (geometry_bytes(600, 120), geometry_bytes(30, 90), geometry_bytes(30, 90));
    let descs = [
        element_bytes(&desc_bytes(0xd_6000_0100, 0xa, 2, one.as_ptr() as u64), 1, posts[0].as_ptr() as u64),
        element_bytes(&desc_bytes(0xd_6000_4100, 0xa, 3, two.as_ptr() as u64), 1, posts[1].as_ptr() as u64),
        element_bytes(&desc_bytes(0xd_6000_8100, 0xa, 1, three.as_ptr() as u64), 2, posts[2].as_ptr() as u64),
    ];
    let elements = [descs[0].as_slice(), descs[1].as_slice(), descs[2].as_slice()].concat();
    // A slot that held an older answer and is now asked for another
    // kind of information is the builder's again.
    assert!(hold_slot(slot(3)));
    let answered = answer_sizes(std::ptr::null_mut(), 3, elements.as_ptr() as u64);
    assert_eq!(answered, [(slot(0), 0x2000), (slot(1), 0x3000), (slot(2), 0x1000)]);
    assert_eq!(*slots, [0x2000, 0x3000, 0x1000, 0xAAAA]);
    // The builder's stores land late: off the answered slots only.
    let title: Vec<u8> = slots.iter().flat_map(|s| s.to_le_bytes()).collect();
    let kept = keep_answers(slot(0) as usize, &title, &[0x77; 32]).unwrap();
    assert_eq!((&kept[..24], &kept[24..]), (&title[..24], &[0x77; 8][..]));
    for s in [slot(0), slot(1), slot(2)] {
        free_slot(s);
    }
}
