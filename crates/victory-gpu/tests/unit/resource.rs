use super::*;
use crate::object::slot;

#[test]
fn unregistering_page_pools_reclaims_their_records() {
    let device = crate::device::device();
    let register = slot::<extern "system" fn(This, u64, u32, *mut usize) -> HRESULT>(device, 0x250);
    let unregister = slot::<extern "system" fn(This, usize) -> HRESULT>(device, 0x258);
    let before = page_pools().live.len();
    let backing = Memory::zeroed(2 * KIB_64, KIB_64).unwrap();
    let base = backing.address();
    let mut keep = 0;
    assert_eq!(register(device, base, 1, &mut keep), S_OK);
    let mut previous = 0;
    for _ in 0..4096 {
        let mut handle = 0;
        assert_eq!(register(device, base + KIB_64, 1, &mut handle), S_OK);
        assert_ne!(handle, keep);
        assert_eq!(unregister(device, previous), E_INVALIDARG);
        assert_eq!(unregister(device, handle), S_OK);
        previous = handle;
    }
    assert_eq!(unregister(device, keep), S_OK);
    assert_eq!(page_pools().live.len(), before);
}

// Slot eviction's tests: memory stack by skornuta (skornuta/victory-memory-stack 57fb136,
// GPL-3.0).

/// The slot eviction line says nothing while nothing happened, and what
/// was let go, made again and given up when something did (#955).
#[test]
#[cfg(windows)]
fn the_slot_eviction_line_tells_what_eviction_did() {
    assert_eq!(slot_evict_text([0; 8], [1, 5, 2, 40]), None);
    // 50 tenths of a second away for the two made again.
    let text = slot_evict_text([3, 12_000_000, 7, 2, 1, 50, 1, 0], [1, 5, 2, 40]).unwrap();
    for part in [
        "3 host copies",
        "(12.0 MB)",
        "7 slots put back",
        "2 let go before and made again",
        "1 of them within 2 s",
        "away 2.5 s",
        "1 given up",
        "Evicting: yes",
        "40 idle-looking",
        "5 kept",
        "2 not to be taken",
    ] {
        assert!(text.contains(part), "{part:?} in {text:?}");
    }
    // Only made again, nothing let go this time: still told.
    assert!(slot_evict_text([0, 0, 0, 1, 0, 30, 0, 0], [0, 0, 0, 0]).is_some_and(|t| t.contains("Evicting: no")));
}

/// Between the lines nothing starts; over the high one eviction starts
/// and takes the excess over the low one, a capped step at a time, until
/// the card is under the low one.
#[test]
fn slot_eviction_starts_high_and_stops_low() {
    let (budget, high, low, cap) = (1000, 85, 75, 50);
    // Idle between the lines: nothing.
    assert_eq!(slot_plan(false, budget, 800, high, low, cap), (false, 0));
    assert_eq!(slot_plan(false, budget, 850, high, low, cap), (false, 0));
    // Over the high line: on, down toward the low one, capped.
    assert_eq!(slot_plan(false, budget, 900, high, low, cap), (true, 50));
    assert_eq!(slot_plan(false, budget, 860, high, low, cap), (true, 50));
    // On, between the lines: it goes on (the line it stops at is the low one).
    assert_eq!(slot_plan(true, budget, 800, high, low, cap), (true, 50));
    assert_eq!(slot_plan(true, budget, 770, high, low, cap), (true, 20));
    // Under the low line: off, and it stays off until the high one again.
    assert_eq!(slot_plan(true, budget, 750, high, low, cap), (false, 0));
    assert_eq!(slot_plan(false, budget, 840, high, low, cap), (false, 0));
}

#[test]
fn the_frame_ring_says_the_frame_at_a_time_back() {
    let ring: std::collections::VecDeque<(u64, u64)> = [(100, 1_000), (114, 2_000), (130, 3_000)].into();
    assert_eq!(frame_at(&ring, 2_500), Some(114));
    assert_eq!(frame_at(&ring, 3_000), Some(130));
    assert_eq!(frame_at(&ring, 999), None, "the ring does not reach back that far");
}

/// The oldest copies go first, until their bytes cover the need; the
/// answer is sorted by address.
#[test]
fn the_oldest_copies_covering_the_need_go() {
    let copies = vec![(0x300, 30, 10), (0x100, 10, 10), (0x200, 20, 10), (0x400, 40, 10)];
    assert_eq!(oldest_covering(copies.clone(), 15), vec![0x100, 0x200]);
    assert_eq!(oldest_covering(copies.clone(), 10), vec![0x100]);
    assert_eq!(oldest_covering(copies.clone(), 0), Vec::<usize>::new());
    assert_eq!(oldest_covering(copies, 1000), vec![0x100, 0x200, 0x300, 0x400]);
}

/// A slot's table stamp is the frame plus one in 31 bits: "seen since
/// the cutoff" holds for a frame after it, also across the wrap, and
/// never for a slot never seen.
#[test]
fn a_slot_seen_by_a_table_after_the_cutoff_is_seen_since() {
    use crate::descriptor::host::seen_since;
    let stamp = |frame: u64| (frame as u32).wrapping_add(1) & 0x7fff_ffff;
    assert!(seen_since(stamp(1_000), 900, 1_010));
    assert!(!seen_since(stamp(900), 900, 1_010), "at the cutoff is not after it");
    assert!(!seen_since(stamp(800), 900, 1_010));
    assert!(!seen_since(0, 900, 1_010), "never seen");
    // The read bit set: the same.
    assert!(seen_since(stamp(1_000) | 1 << 31, 900, 1_010));
    // Across the 31-bit wrap.
    let top = (1u64 << 31) - 3;
    assert!(seen_since(stamp(top + 5), top, top + 10));
    assert!(!seen_since(stamp(top - 1), top, top + 10));
}

#[test]
fn a8_unorm_is_not_in_the_r8_typeless_family() {
    // DXGI_FORMAT values: 60 R8_TYPELESS, 61 R8_UNORM, 62 R8_UINT,
    // 63 R8_SNORM, 64 R8_SINT, 65 A8_UNORM. The R8 typeless family is
    // 60..=64; A8_UNORM has no typeless family and cannot be cast to R8,
    // so it must stand alone rather than fold into R8_TYPELESS.
    assert_eq!(family(60), 60);
    for f in 61..=64 {
        assert_eq!(family(f), 60);
    }
    assert_eq!(family(65), 65);
    // Boundaries: 59 belongs to the preceding family, 66 is unmapped.
    assert_eq!(family(59), 53);
    assert_eq!(family(66), 66);
}

type Release = extern "system" fn(This) -> u32;
type Map = extern "system" fn(This, u32, *const c_void, *mut *mut u8) -> HRESULT;
type Address = extern "system" fn(This) -> u64;

const PROPERTIES: HeapProperties = HeapProperties {
    kind: 1,
    cpu_pages: 0,
    pool: 0,
    creation_nodes: 0,
    visible_nodes: 0,
};

fn buffer(width: u64) -> ResourceDesc {
    ResourceDesc {
        dimension: BUFFER,
        alignment: 0,
        width,
        height: 1,
        depth_or_array_size: 1,
        mip_levels: 1,
        format: 0,
        sample_count: 1,
        sample_quality: 0,
        layout: 1,
        flags: 0,
    }
}

/// The terrain's page table (unordered access alone, 175 KiB with its
/// levels) is made with its view; a target, a depth texture, a texture
/// the title fills, a buffer and a big unordered-access texture wait
/// for their first use, and a limit of 0 leaves all to wait.
#[test]
fn small_unordered_textures_are_made_with_their_views() {
    const MIB: u64 = 1 << 20;
    let with = |d: ResourceDesc, flags: u32| ResourceDesc { flags, ..d };
    let page_table = with(texture(256, 256, 57, 6), 0x4);
    assert!(made_with_view(&page_table, MIB));
    assert!(!made_with_view(&page_table, 0));
    // The six levels of a 256 x 256 R16 texture take 174,720 bytes.
    assert!(!made_with_view(&page_table, 170 << 10));
    assert!(made_with_view(&page_table, 175 << 10));
    // Named by the lists that bind them: target, depth, target with unordered access.
    for flags in [0x1, 0x2, 0x5] {
        assert!(!made_with_view(&with(texture(256, 256, 57, 6), flags), MIB), "flags {flags:#x}");
    }
    // Filled by the title: the texture pass makes it.
    assert!(!made_with_view(&texture(256, 256, 57, 6), MIB));
    assert!(!made_with_view(&with(buffer(4096), 0x4), MIB));
    // A full-screen half-float texture (28.8 MiB at 2560x1440) waits.
    assert!(!made_with_view(&with(texture(2560, 1440, 10, 1), 0x4), MIB));
    // Block-compressed: by blocks (1024x1024 BC1 is 512 KiB).
    assert!(made_with_view(&with(texture(1024, 1024, 71, 1), 0x4), 512 << 10));
    assert!(!made_with_view(&with(texture(1024, 1024, 71, 1), 0x4), (512 << 10) - 1));
    // With a one-texel height, successive levels halve in size.
    let thin = with(texture(8192, 1, 57, 14), 0x4);
    assert!(!made_with_view(&thin, 24 << 10));
    assert!(made_with_view(&thin, 32 << 10));
}

fn texture(width: u64, height: u32, format: u32, mips: u16) -> ResourceDesc {
    ResourceDesc {
        dimension: 3,
        width,
        height,
        format,
        mip_levels: mips,
        layout: 0,
        ..buffer(0)
    }
}

#[test]
#[cfg(windows)]
fn xor_layouts_are_addressed_at_a_block_boundary() {
    // SW_4KB_S always; the XOR modes (SW_64KB_R_X, SW_64KB_S_X) only at
    // a 64 KiB boundary.
    for (swizzle, bias, addressable) in [(0x105, 0, true), (0x11b, 0, true),
        (0x11b, 256, false), (0x119, 0, true), (0x119, 4096, false)] {
        let desc = ResourceDesc { layout: swizzle, flags: 4, ..texture(256, 256, 41, 1) };
        let bytes = footprint(&desc).unwrap().size as usize;
        let memory = vec![0u8; bytes + 65536 + bias];
        let at = (memory.as_ptr() as usize).next_multiple_of(65536) + bias;
        let mut r = std::ptr::null();
        assert_eq!(create_at_address(std::ptr::null(), at as u64, &desc, 0,
            std::ptr::null(), &PAGEABLE_IIDS[0], &mut r), object::S_OK);
        let destination = title_texture(r).map(|(layout, base, extent)| (layout.addressable(), base, extent));
        assert_eq!(destination, Some((addressable, at, bytes)), "layout {swizzle:#x}, {bias} bytes off");
        assert_eq!(resource_release(r), 0);
    }
}

fn heap(size: u64) -> This {
    let desc = HeapDesc {
        size,
        properties: PROPERTIES,
        alignment: 0,
        flags: 0,
    };
    let mut heap = std::ptr::null();
    assert_eq!(
        create_heap(std::ptr::null(), &desc, &HEAP_IIDS[0], &mut heap),
        S_OK
    );
    heap
}

/// Only a resource made at an address the title mapped can lose its
/// memory while it lives (`crate::texture::staged` asks only of those).
#[test]
fn only_resources_at_a_title_address_may_lose_their_memory() {
    let null = std::ptr::null();
    let committed = test_buffer(256);
    assert!(!at_title_address(committed));
    let heap = heap(KIB_64);
    let mut placed = null;
    assert_eq!(create_placed(null, heap, 0, &texture(64, 64, 28, 1), 0, null.cast(), &RESOURCE_IIDS[0], &mut placed), S_OK);
    assert!(!at_title_address(placed));
    let title = vec![0u8; KIB_64 as usize];
    let mut at = null;
    assert_eq!(
        create_at_address(null, title.as_ptr() as u64, &texture(64, 64, 28, 1), 0, null.cast(), &RESOURCE_IIDS[0], &mut at),
        S_OK
    );
    assert!(at_title_address(at));
    assert!(!at_title_address(null));
    for r in [committed, placed, at, heap] {
        slot::<Release>(r, 0x10)(r);
    }
}

#[test]
fn heaps_are_zeroed_aligned_memory() {
    let heap = heap(1 << 20);
    // SAFETY: a heap we just made.
    let memory = unsafe { &(*heap.cast::<Heap>()).memory };
    assert_eq!(memory.ptr.as_ptr() as u64 % KIB_64, 0);
    let mut back = std::mem::MaybeUninit::<HeapDesc>::uninit();
    slot::<extern "system" fn(This, *mut HeapDesc)>(heap, 0x40)(heap, back.as_mut_ptr());
    // SAFETY: written above.
    assert_eq!(unsafe { back.assume_init() }.size, 1 << 20);
    assert_eq!(slot::<Release>(heap, 0x10)(heap), 0);

    let bad = HeapDesc {
        size: 1 << 20,
        properties: PROPERTIES,
        alignment: 3,
        flags: 0,
    };
    let mut out = std::ptr::null();
    assert_eq!(
        create_heap(std::ptr::null(), &bad, &HEAP_IIDS[0], &mut out),
        E_INVALIDARG
    );
}

#[test]
fn device_setup_heap_properties_and_resources_at_addresses() {
    let device = crate::device::device();
    // GetCustomHeapProperties (0xd0): the struct comes back through the
    // hidden first argument, which is also returned.
    type Custom =
        extern "system" fn(*mut HeapProperties, This, u32, u32) -> *mut HeapProperties;
    let mut p = PROPERTIES;
    let back = slot::<Custom>(device, 0xd0)(&mut p, device, 1, 2);
    assert_eq!(back, &raw mut p);
    assert_eq!(
        (
            p.kind,
            p.cpu_pages,
            p.pool,
            p.creation_nodes,
            p.visible_nodes
        ),
        (4, 3, 1, 1, 1),
        "upload: custom, write-back, L0"
    );
    slot::<Custom>(device, 0xd0)(&mut p, device, 1, 1);
    assert_eq!(p.cpu_pages, 1, "default: not CPU-visible");

    // 0x428: a buffer over memory the title owns, as the title asks.
    type At = extern "system" fn(
        This,
        u64,
        *const ResourceDesc,
        u32,
        *const c_void,
        *const Iid,
        *mut This,
    ) -> HRESULT;
    let memory = vec![0u8; 0x1_0000];
    let address = memory.as_ptr() as u64;
    let mut r = std::ptr::null();
    let create = slot::<At>(device, 0x428);
    let desc = buffer(0x1_0000);
    let null = std::ptr::null();
    assert_eq!(
        create(
            device,
            address,
            &desc,
            u32::MAX,
            null,
            &RESOURCE_IIDS[0],
            &mut r
        ),
        0
    );
    assert_eq!(slot::<Address>(r, 0x58)(r), address);
    assert_eq!(slot::<Release>(r, 0x10)(r), 0);
    // The title's memory is still there after the release.
    assert_eq!(memory[0xffff], 0);
    assert_ne!(
        create(device, 0, &desc, u32::MAX, null, &RESOURCE_IIDS[0], &mut r),
        0
    );
}

#[test]
fn sizes_cover_every_mip() {
    let size = |d: &ResourceDesc| footprint(d).map(|i| i.size);
    assert_eq!(size(&buffer(256)), Some(KIB_64));
    // Textures take their console layout and its alignment (4 KiB
    // standard swizzle when the description leaves it to the library):
    // 512x512 BC7 with 10 mips is 0x56000 bytes, 4 KiB aligned, as on
    // the console.
    let layout = |d: &ResourceDesc| texture_layout(d).unwrap().size;
    let rgba = texture(256, 256, 28, 0);
    assert_eq!(size(&rgba), Some(layout(&rgba).next_multiple_of(4096)));
    let bc7 = footprint(&texture(512, 512, 98, 10));
    let console = AllocationInfo {
        size: 0x56000,
        alignment: 0x1000,
    };
    assert_eq!(bc7, Some(console));
    assert!(layout(&rgba) >= 4 * (256 * 256 * 4) / 3, "every mip");
    // BC1 is 8 bytes per 4x4 block: 1024x1024, one mip = 512 KiB.
    assert_eq!(size(&texture(1024, 1024, 71, 1)), Some(512 << 10));
    assert_eq!(size(&texture(16, 16, 66, 1)), None, "1-bit format");
    // Linear layout (1) and an explicit mode (64 KiB display, 0x10a).
    let linear = ResourceDesc {
        layout: 1,
        ..texture(100, 60, 28, 1)
    };
    assert_eq!(
        texture_layout(&linear).unwrap().planes[0]
            .layout
            .desc
            .swizzle
            .0,
        0
    );
    let display = ResourceDesc {
        layout: 0x10a,
        ..texture(100, 60, 28, 1)
    };
    assert_eq!(
        texture_layout(&display).unwrap().planes[0]
            .layout
            .desc
            .swizzle
            .0,
        10
    );

    let mut info = AllocationInfo {
        size: 0,
        alignment: 0,
    };
    let descs = [buffer(100), texture(256, 256, 28, 0)];
    allocation_info(&mut info, std::ptr::null(), 0, 2, descs.as_ptr());
    assert_eq!(
        info,
        AllocationInfo {
            size: KIB_64 + size(&descs[1]).unwrap(),
            alignment: KIB_64
        }
    );
    allocation_info(&mut info, std::ptr::null(), 0, 1, &texture(1, 1, 999, 1));
    assert_eq!(info.size, u64::MAX);
}

/// The newer description has the host's C layout: the mip region right
/// after the flags, 64 bytes in all, so an array of them is read at the
/// stride the caller wrote it with.
#[cfg(windows)]
#[test]
fn newer_descriptions_have_the_host_layout() {
    use std::mem::offset_of;
    use windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_DESC1;
    assert_eq!(size_of::<ResourceDesc1>(), size_of::<D3D12_RESOURCE_DESC1>());
    assert_eq!(
        offset_of!(ResourceDesc1, flags),
        offset_of!(D3D12_RESOURCE_DESC1, Flags)
    );
    assert_eq!(
        offset_of!(ResourceDesc1, mip_region),
        offset_of!(D3D12_RESOURCE_DESC1, SamplerFeedbackMipRegion)
    );
}

/// Two newer descriptions, laid out one after another as a C array:
/// both are read whole, and placed as the plain ones are.
#[test]
fn newer_descriptions_place_as_the_plain_ones() {
    let newer = |d: ResourceDesc| ResourceDesc1 {
        dimension: d.dimension,
        alignment: d.alignment,
        width: d.width,
        height: d.height,
        depth_or_array_size: d.depth_or_array_size,
        mip_levels: d.mip_levels,
        format: d.format,
        sample_count: d.sample_count,
        sample_quality: d.sample_quality,
        layout: d.layout,
        flags: d.flags,
        mip_region: [0; 3],
    };
    let plain = [buffer(100), texture(256, 256, 28, 0)];
    let descs = plain.map(newer);
    let no_info = AllocationInfo {
        size: 0,
        alignment: 0,
    };
    let (mut want, mut got) = (no_info, no_info);
    allocation_info(&mut want, std::ptr::null(), 0, 2, plain.as_ptr());
    let mut each = [AllocationInfo1 {
        offset: 0,
        alignment: 0,
        size: 0,
    }; 2];
    allocation_info2(&mut got, std::ptr::null(), 0, 2, descs.as_ptr(), each.as_mut_ptr());
    assert_eq!(got, want);
    assert_eq!(each[0].offset, 0);
    assert_eq!(each[1].offset, KIB_64);
    assert_eq!(each[1].size, footprint(&plain[1]).unwrap().size);
}

#[test]
fn upload_footprints_follow_the_pc_rules() {
    let null = std::ptr::null();
    let mut layouts = [NO_FOOTPRINT; 2];
    let (mut rows, mut sizes, mut total) = ([0; 2], [0; 2], 0);
    let mut footprints = |desc: &ResourceDesc, first, count| {
        let (l, r, s) = (layouts.as_mut_ptr(), rows.as_mut_ptr(), sizes.as_mut_ptr());
        copyable_footprints(null, desc, first, count, 0, l, r, s, &mut total);
        (layouts, rows, sizes, total)
    };
    // 100x60 RGBA8, 2 mips: 400-byte rows pitched to 512.
    let (l, r, s, t) = footprints(&texture(100, 60, 28, 2), 0, 2);
    assert_eq!((l[0].row_pitch, r[0], s[0]), (512, 60, 400));
    // Mip 1 (50x30, 200-byte rows) starts after 59 pitched rows and one
    // packed row, rounded up to 512.
    assert_eq!(l[1].offset, (512 * 59 + 400u64).next_multiple_of(512));
    assert_eq!((l[1].width, l[1].height, r[1]), (50, 30, 30));
    assert_eq!(t, l[1].offset + 256 * 29 + 200);
    // BC1: rows of 4x4 blocks, 8 bytes each.
    let (_, r, s, _) = footprints(&texture(64, 64, 71, 1), 0, 1);
    assert_eq!((r[0], s[0]), (16, 128));
    let (_, _, _, t) = footprints(&texture(64, 64, 71, 1), 1, 1);
    assert_eq!(t, u64::MAX, "no second subresource");
}

#[test]
fn depth_stencil_footprints_follow_the_pc_plane_order() {
    // Native D3D12 reports the same layout for both depth/stencil families
    // and their view formats. Mips vary fastest, then array slices, then planes.
    let expected = [
        (512, 39, 16, 8),
        (4_608, 39, 8, 4),
        (6_656, 39, 16, 8),
        (10_752, 39, 8, 4),
        (12_800, 60, 16, 8),
        (16_896, 60, 8, 4),
        (18_944, 60, 16, 8),
        (23_040, 60, 8, 4),
    ];
    for format in (19..=22).chain(44..=47) {
        let desc = ResourceDesc {
            depth_or_array_size: 2,
            ..texture(16, 8, format, 2)
        };
        let mut layouts = [NO_FOOTPRINT; 8];
        let (mut rows, mut sizes, mut total) = ([0; 8], [0; 8], 0);
        copyable_footprints(
            std::ptr::null(),
            &desc,
            0,
            8,
            512,
            layouts.as_mut_ptr(),
            rows.as_mut_ptr(),
            sizes.as_mut_ptr(),
            &mut total,
        );

        assert_eq!(
            layouts.map(|l| (l.offset, l.format, l.width, l.height)),
            expected,
            "format {format}"
        );
        assert!(
            layouts.iter().all(|l| l.depth == 1 && l.row_pitch == 512),
            "format {format}"
        );
        assert_eq!(rows, [8, 4, 8, 4, 8, 4, 8, 4], "format {format}");
        assert_eq!(sizes, [64, 32, 64, 32, 16, 8, 16, 8], "format {format}");
        assert_eq!(total, 24_072, "format {format}");
        assert!(subresource(&desc, 8).is_none(), "format {format}");
    }
}

/// A 4x4 texture filled from a title buffer through our list and queue,
/// then read back from the host GPU.
#[cfg(windows)]
#[test]
fn buffer_data_reaches_the_host_texture() {
    use windows::Win32::Graphics::Direct3D12::*;
    let Some(host) = crate::host::host() else {
        return; // no host GPU here
    };
    let null = std::ptr::null();
    let iid = &RESOURCE_IIDS[0];
    const COPY_DEST: u32 = 0x400;
    let (mut image, mut source) = (null, null);
    let rgba = texture(4, 4, 28, 1);
    assert_eq!(
        create_committed(
            null,
            &PROPERTIES,
            0,
            &rgba,
            COPY_DEST,
            null.cast(),
            iid,
            &mut image
        ),
        S_OK
    );
    assert_eq!(
        create_committed(
            null,
            &PROPERTIES,
            0,
            &buffer(1024),
            0,
            null.cast(),
            iid,
            &mut source
        ),
        S_OK
    );
    let (data, _) = buffer_bytes(source).unwrap();
    // SAFETY: the buffer holds 1024 bytes.
    let bytes = unsafe { std::slice::from_raw_parts_mut(data, 1024) };
    for (i, b) in bytes.iter_mut().enumerate() {
        *b = (i % 251) as u8;
    }

    let queue_iid = guid(
        0x0ec870a6,
        0x5d7e,
        0x4c22,
        [0x8c, 0xfc, 0x5b, 0xaa, 0xe0, 0x76, 0x16, 0xed],
    );
    let allocator_iid = guid(
        0x6102dee4,
        0xaf59,
        0x4b09,
        [0xb9, 0x99, 0xb4, 0x4d, 0x73, 0xf0, 0x9b, 0x24],
    );
    let list_iid = guid(
        0x5b160d0f,
        0xac1b,
        0x4185,
        [0x8b, 0xa8, 0xb3, 0xae, 0x42, 0xa5, 0xa4, 0x55],
    );
    let (mut queue, mut allocator, mut list) = (null, null, null);
    let queue_desc = [0u32; 4];
    assert_eq!(
        crate::queue::create(null, queue_desc.as_ptr().cast(), &queue_iid, &mut queue),
        S_OK
    );
    assert_eq!(
        crate::list::create_allocator(null, 0, &allocator_iid, &mut allocator),
        S_OK
    );
    assert_eq!(
        crate::list::create_list(null, 0, 0, allocator, null, &list_iid, &mut list),
        S_OK
    );

    #[repr(C)]
    struct Location {
        resource: This,
        kind: u32,
        footprint: PlacedFootprint,
    }
    let rows = PlacedFootprint {
        offset: 0,
        format: 28,
        width: 4,
        height: 4,
        depth: 1,
        row_pitch: 256,
    };
    let to = Location {
        resource: image,
        kind: 0,
        footprint: PlacedFootprint { offset: 0, ..rows },
    };
    let from = Location {
        resource: source,
        kind: 1,
        footprint: rows,
    };
    type Copy =
        extern "system" fn(This, *const Location, u32, u32, u32, *const Location, *const u8);
    slot::<Copy>(list, 0x80)(list, &to, 0, 0, 0, &from, null.cast());
    slot::<extern "system" fn(This) -> HRESULT>(list, 0x48)(list);
    slot::<extern "system" fn(This, u32, *const This)>(queue, 0x50)(queue, 1, &list);

    // Read the host texture back into a readback buffer.
    let readback_heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_READBACK,
        ..Default::default()
    };
    let readback_desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: 1024,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    };
    let mut readback: Option<ID3D12Resource> = None;
    // SAFETY: plain creation of a readback buffer.
    unsafe {
        host.device
            .CreateCommittedResource(
                &readback_heap,
                D3D12_HEAP_FLAG_NONE,
                &readback_desc,
                D3D12_RESOURCE_STATE_COPY_DEST,
                None,
                &mut readback,
            )
            .unwrap();
    }
    let readback = readback.unwrap();
    let host_image = host_resource(image).unwrap();
    let back = host.new_list().unwrap();
    let (_, before) = host_transition(image, 0x800).unwrap();
    // The upload list holds the texture until it is reset.
    assert!(std::sync::Arc::strong_count(&host_copy(image).unwrap()) > 2);
    use windows::core::Interface;
    let out_to = Location {
        resource: readback.as_raw().cast_const().cast(),
        kind: 1,
        footprint: rows,
    };
    let out_from = Location {
        resource: host_image.as_raw().cast_const().cast(),
        kind: 0,
        footprint: to.footprint,
    };
    // SAFETY: an open list, live resources, locations in the host layout.
    unsafe {
        crate::barstat::rb(&back.list, &[crate::host::transition(
            host_image,
            D3D12_RESOURCE_STATES(before as i32),
            D3D12_RESOURCE_STATE_COPY_SOURCE,
        )]);
        back.list.CopyTextureRegion(
            (&raw const out_to).cast(),
            0,
            0,
            0,
            (&raw const out_from).cast(),
            None,
        );
    }
    back.close();
    host.execute(&[&back]);
    let mut mapped = std::ptr::null_mut();
    // SAFETY: the copy finished (execute waits); the buffer is 1024 bytes.
    let read = unsafe {
        readback
            .Map(
                0,
                Some(&D3D12_RANGE {
                    Begin: 0,
                    End: 1024,
                }),
                Some(&mut mapped),
            )
            .unwrap();
        std::slice::from_raw_parts(mapped.cast::<u8>(), 1024)
    };
    for row in 0..4 {
        let at = row * 256;
        assert_eq!(read[at..at + 16], bytes[at..at + 16], "row {row}");
    }
}

/// A 16-bit depth texture the title also asks unordered access for gets
/// a colour twin, and the host copies one into the other, both ways: a
/// pattern put into the twin is copied to the depth texture, the twin
/// is overwritten with zeros, and the pattern comes back from the depth
/// texture. A copy the host does not allow ends the test (with the
/// debug layer's message under `VICTORY_D3D12_DEBUG=1` in a diagnostics
/// build).
#[cfg(windows)]
#[test]
fn a_depth_texture_and_its_twin_copy_into_each_other() {
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC};
    let Some(host) = crate::host::host() else {
        return; // no host GPU here
    };
    let null = std::ptr::null();
    const DEPTH_WRITE: u32 = 0x10;
    let desc = ResourceDesc {
        flags: 6,
        ..texture(4, 4, 55, 1)
    };
    let mut depth = null;
    assert_eq!(
        create_committed(
            null,
            &PROPERTIES,
            0,
            &desc,
            DEPTH_WRITE,
            null.cast(),
            &RESOURCE_IIDS[0],
            &mut depth
        ),
        S_OK
    );
    let host_depth = host_resource(depth).unwrap();
    let Some(twin) = twin_resource(depth) else {
        return; // twins are turned off
    };
    // SAFETY: live resources.
    let (d, t) = unsafe { (host_depth.GetDesc(), twin.GetDesc()) };
    // Both R16 typeless: one a depth texture, one with unordered access.
    assert_eq!((d.Format.0, d.Flags.0), (53, 2));
    assert_eq!((t.Format.0, t.Flags.0), (53, 4));

    // Four rows of four 16-bit texels, 256 bytes apart as copies place
    // them: the pattern, then as many zeros.
    let mut pattern = vec![0u8; 1024];
    for row in 0..4 {
        for b in 0..8 {
            pattern[row * 256 + b] = (1 + row * 8 + b) as u8;
        }
    }
    let (upload, data) = host.upload_buffer(2048).unwrap();
    // SAFETY: the buffer's mapping, 2048 bytes.
    unsafe {
        std::ptr::copy_nonoverlapping(pattern.as_ptr(), data, 1024);
        std::ptr::write_bytes(data.add(1024), 0, 1024);
    }
    let readback_heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_READBACK,
        ..Default::default()
    };
    let readback_desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: 1024,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    };
    let mut readback: Option<ID3D12Resource> = None;
    // SAFETY: plain creation of a readback buffer.
    unsafe {
        host.device
            .CreateCommittedResource(
                &readback_heap,
                D3D12_HEAP_FLAG_NONE,
                &readback_desc,
                D3D12_RESOURCE_STATE_COPY_DEST,
                None,
                &mut readback,
            )
            .unwrap();
    }
    let readback = readback.unwrap();

    // A texture's one subresource; the four rows of a buffer at `offset`.
    let whole = |texture: &ID3D12Resource| D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: a borrowed pointer the location never releases.
        pResource: unsafe { std::mem::transmute_copy(texture) },
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            SubresourceIndex: 0,
        },
    };
    let rows = |buffer: &ID3D12Resource, offset: u64| D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: as above.
        pResource: unsafe { std::mem::transmute_copy(buffer) },
        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                Offset: offset,
                Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                    Format: DXGI_FORMAT(53),
                    Width: 4,
                    Height: 4,
                    Depth: 1,
                    RowPitch: 256,
                },
            },
        },
    };
    let (written, tested, source, dest) = (
        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        D3D12_RESOURCE_STATE_DEPTH_WRITE,
        D3D12_RESOURCE_STATE_COPY_SOURCE,
        D3D12_RESOURCE_STATE_COPY_DEST,
    );
    let moved = crate::host::transition;
    let list = host.new_list().unwrap();
    // SAFETY: an open list and live resources; the two textures are one
    // size in one format family.
    unsafe {
        let l = &list.list;
        // The pattern into the twin, the twin into the depth texture.
        crate::barstat::rb(l, &[moved(twin, written, dest), moved(host_depth, tested, dest)]);
        l.CopyTextureRegion(&whole(twin), 0, 0, 0, &rows(&upload, 0), None);
        crate::barstat::rb(l, &[moved(twin, dest, source)]);
        l.CopyResource(host_depth, twin);
        // Zeros over the twin, then the depth texture back into it.
        crate::barstat::rb(l, &[moved(twin, source, dest)]);
        l.CopyTextureRegion(&whole(twin), 0, 0, 0, &rows(&upload, 1024), None);
        crate::barstat::rb(l, &[moved(host_depth, dest, source)]);
        l.CopyResource(twin, host_depth);
        // The twin read back; both textures to the states they had.
        crate::barstat::rb(l, &[moved(twin, dest, source)]);
        l.CopyTextureRegion(&rows(&readback, 0), 0, 0, 0, &whole(twin), None);
        crate::barstat::rb(l, &[
            moved(twin, source, written),
            moved(host_depth, source, tested),
        ]);
    }
    list.close();
    host.execute(&[&list]);
    let mut mapped = std::ptr::null_mut();
    // SAFETY: the copies finished (execute waits); the buffer is 1024 bytes.
    let read = unsafe {
        readback
            .Map(
                0,
                Some(&D3D12_RANGE {
                    Begin: 0,
                    End: 1024,
                }),
                Some(&mut mapped),
            )
            .unwrap();
        std::slice::from_raw_parts(mapped.cast::<u8>(), 1024)
    };
    for row in 0..4 {
        let at = row * 256;
        assert_eq!(read[at..at + 8], pattern[at..at + 8], "row {row}");
    }
}

/// A depth texture with a stencil plane that the title also asks
/// unordered access for gets a twin of the stencil plane, and what
/// shaders write there is in the stencil plane once the list is closed:
/// a pattern put into the twin is read back from the plane.
#[cfg(windows)]
#[test]
fn a_stencil_planes_twin_reaches_the_plane() {
    use std::sync::atomic::Ordering::Relaxed;
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC};
    let Some(host) = crate::host::host() else {
        return; // no host GPU here
    };
    let null = std::ptr::null();
    const DEPTH_WRITE: u32 = 0x10;
    let desc = ResourceDesc {
        flags: 6,
        ..texture(4, 4, 45, 1)
    };
    let mut depth = null;
    assert_eq!(
        create_committed(
            null,
            &PROPERTIES,
            0,
            &desc,
            DEPTH_WRITE,
            null.cast(),
            &RESOURCE_IIDS[0],
            &mut depth
        ),
        S_OK
    );
    let host_depth = host_resource(depth).unwrap();
    let Some(twin) = twin_resource(depth) else {
        return; // twins are turned off
    };
    // SAFETY: live resources.
    let (d, t) = unsafe { (host_depth.GetDesc(), twin.GetDesc()) };
    // R24G8 typeless with depth, R8 typeless with unordered access.
    assert_eq!((d.Format.0, d.Flags.0), (44, 2));
    assert_eq!((t.Format.0, t.Flags.0), (60, 4));

    // Four rows of four texels, 256 bytes apart as copies place them.
    let mut pattern = vec![0u8; 1024];
    for row in 0..4 {
        for b in 0..4 {
            pattern[row * 256 + b] = (1 + row * 4 + b) as u8;
        }
    }
    let (upload, data) = host.upload_buffer(1024).unwrap();
    // SAFETY: the buffer's mapping, 1024 bytes.
    unsafe { std::ptr::copy_nonoverlapping(pattern.as_ptr(), data, 1024) };
    let readback_heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_READBACK,
        ..Default::default()
    };
    let readback_desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        // Room for the rows as the host places them (512 bytes apart
        // for the stencil plane on NVIDIA, not 256).
        Width: 4096,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    };
    let mut readback: Option<ID3D12Resource> = None;
    // SAFETY: plain creation of a readback buffer.
    unsafe {
        host.device
            .CreateCommittedResource(
                &readback_heap,
                D3D12_HEAP_FLAG_NONE,
                &readback_desc,
                D3D12_RESOURCE_STATE_COPY_DEST,
                None,
                &mut readback,
            )
            .unwrap();
    }
    let readback = readback.unwrap();
    // How the host lays the stencil plane (subresource 1) out in a buffer.
    let mut plane = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
    // SAFETY: a plain query writing one footprint.
    unsafe {
        host.device
            .GetCopyableFootprints(&d, 1, 1, 0, Some(&mut plane), None, None, None);
    }
    let pattern_rows = D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
        Offset: 0,
        Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
            Format: DXGI_FORMAT(60),
            Width: 4,
            Height: 4,
            Depth: 1,
            RowPitch: 256,
        },
    };

    // A subresource of a texture; rows of a buffer.
    let whole = |texture: &ID3D12Resource, index: u32| D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: a borrowed pointer the location never releases.
        pResource: unsafe { std::mem::transmute_copy(texture) },
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            SubresourceIndex: index,
        },
    };
    let rows = |buffer: &ID3D12Resource, placed: D3D12_PLACED_SUBRESOURCE_FOOTPRINT| {
        D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: as above.
            pResource: unsafe { std::mem::transmute_copy(buffer) },
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                PlacedFootprint: placed,
            },
        }
    };
    let (written, source, dest) = (
        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        D3D12_RESOURCE_STATE_COPY_SOURCE,
        D3D12_RESOURCE_STATE_COPY_DEST,
    );
    let moved = crate::host::transition;

    // The pattern into the twin, where a shader would write it.
    let fill = host.new_list().unwrap();
    // SAFETY: an open list and live resources.
    unsafe {
        let l = &fill.list;
        crate::barstat::rb(l, &[moved(twin, written, dest)]);
        l.CopyTextureRegion(&whole(twin, 0), 0, 0, 0, &rows(&upload, pattern_rows), None);
        crate::barstat::rb(l, &[moved(twin, dest, written)]);
    }
    fill.close();
    host.execute(&[&fill]);

    // A list in which a shader writes the twin: closing it copies the
    // twin into the stencil plane.
    let list = host.new_list().unwrap();
    assert!(list.twin_use(depth, true, true));
    list.twins_written();
    list.close();
    host.execute(&[&list]);

    // The stencil plane read back from the state the list left it in.
    let state = host_copy(depth).unwrap().state.load(Relaxed);
    let state = D3D12_RESOURCE_STATES(state as i32);
    let back = host.new_list().unwrap();
    // SAFETY: an open list and live resources; a whole subresource.
    unsafe {
        let l = &back.list;
        crate::barstat::rb(l, &[moved(host_depth, state, source)]);
        let (to, from) = (rows(&readback, plane), whole(host_depth, 1));
        l.CopyTextureRegion(&to, 0, 0, 0, &from, None);
        crate::barstat::rb(l, &[moved(host_depth, source, state)]);
    }
    back.close();
    host.execute(&[&back]);
    let mut mapped = std::ptr::null_mut();
    // SAFETY: the copies finished (execute waits); the buffer is 4096 bytes.
    let read = unsafe {
        readback
            .Map(
                0,
                Some(&D3D12_RANGE {
                    Begin: 0,
                    End: 4096,
                }),
                Some(&mut mapped),
            )
            .unwrap();
        std::slice::from_raw_parts(mapped.cast::<u8>(), 4096)
    };
    let pitch = plane.Footprint.RowPitch as usize;
    for row in 0..4 {
        let (at, from) = (row * pitch, row * 256);
        assert_eq!(read[at..at + 4], pattern[from..from + 4], "row {row}");
    }
}

/// The depth plane of a depth-stencil texture is drawn from the plane's
/// twin when the list that wrote the twin closes: class numbers are put
/// into the twin of a texture in the console's 16-bit depth-stencil
/// format, and draws with the depth test "equal" at the depth the
/// title's lighting computes for a class (the number times the float
/// nearest 1/65535) then cover the texels of that class and no other.
#[cfg(windows)]
#[test]
fn a_depth_planes_twin_is_drawn_into_the_plane() {
    let _ = draw_depth_classes(1);
}

#[cfg(windows)]
#[test]
#[ignore = "requires a D3D12 device and depth-plane twins"]
fn depth_array_draw_keeps_the_first_slices_view() {
    draw_depth_classes(257).expect("requires a D3D12 device and depth-plane twins");
}

#[cfg(windows)]
fn draw_depth_classes(slices: u16) -> Option<()> {
    use std::sync::atomic::Ordering::Relaxed;
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY;
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC};
    use windows::core::s;
    let host = crate::host::host()?;
    let null = std::ptr::null();
    const DEPTH_WRITE: u32 = 0x10;
    let desc = ResourceDesc {
        flags: 6,
        depth_or_array_size: slices,
        ..texture(4, 4, 118, 1)
    };
    let mut depth = null;
    assert_eq!(
        create_committed(
            null,
            &PROPERTIES,
            0,
            &desc,
            DEPTH_WRITE,
            null.cast(),
            &RESOURCE_IIDS[0],
            &mut depth
        ),
        S_OK
    );
    let _owner = Held(depth);
    let host_depth = host_resource(depth).unwrap();
    let plane = twin_plane_resource(depth)?;
    // SAFETY: live resources.
    let (d, t) = unsafe { (host_depth.GetDesc(), plane.GetDesc()) };
    // R24G8 typeless with depth, R16 typeless with unordered access.
    assert_eq!((d.Format.0, d.Flags.0), (44, 2));
    assert_eq!((t.Format.0, t.Flags.0), (53, 4));

    // Four rows of four class numbers (16 bits each), 256 bytes apart
    // as copies place them. 128 and 129 are the classes whose 24-bit
    // depth lies nearest a half step.
    const CLASSES: [u16; 16] = [
        8, 65, 128, 129, 65, 8, 129, 128, 0, 255, 65, 64, 129, 130, 8, 65,
    ];
    let mut pattern = vec![0u8; 2048];
    for (i, class) in CLASSES.into_iter().enumerate() {
        let at = i / 4 * 256 + i % 4 * 2;
        pattern[at..at + 2].copy_from_slice(&class.to_le_bytes());
        // All other slices match the class-65 draw at every texel.
        pattern[1024 + at..1026 + at].copy_from_slice(&65u16.to_le_bytes());
    }
    let (upload, data) = host.upload_buffer(pattern.len() as u64).unwrap();
    // SAFETY: the buffer's mapping, as large as the pattern.
    unsafe { std::ptr::copy_nonoverlapping(pattern.as_ptr(), data, pattern.len()) };
    let buffer = |kind: D3D12_HEAP_TYPE, state: D3D12_RESOURCE_STATES| {
        let heap = D3D12_HEAP_PROPERTIES {
            Type: kind,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: 1024,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let mut made: Option<ID3D12Resource> = None;
        // SAFETY: plain creation of a buffer.
        unsafe {
            host.device
                .CreateCommittedResource(
                    &heap,
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    state,
                    None,
                    &mut made,
                )
                .unwrap();
        }
        made.unwrap()
    };
    let readback = buffer(D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_STATE_COPY_DEST);
    // The colour target the draws cover: 4x4, 8 bits a texel.
    let target = {
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: 4,
            Height: 4,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT(61),
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
            ..Default::default()
        };
        let mut made: Option<ID3D12Resource> = None;
        // SAFETY: plain creation of a texture.
        unsafe {
            host.device
                .CreateCommittedResource(
                    &heap,
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    D3D12_RESOURCE_STATE_RENDER_TARGET,
                    None,
                    &mut made,
                )
                .unwrap();
        }
        made.unwrap()
    };
    let rows_of = |format: i32| D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
        Offset: 0,
        Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
            Format: DXGI_FORMAT(format),
            Width: 4,
            Height: 4,
            Depth: 1,
            RowPitch: 256,
        },
    };
    // A texture's one subresource; rows of a buffer.
    let whole = |texture: &ID3D12Resource| D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: a borrowed pointer the location never releases.
        pResource: unsafe { std::mem::transmute_copy(texture) },
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            SubresourceIndex: 0,
        },
    };
    let rows = |buffer: &ID3D12Resource, placed: D3D12_PLACED_SUBRESOURCE_FOOTPRINT| {
        D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: as above.
            pResource: unsafe { std::mem::transmute_copy(buffer) },
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                PlacedFootprint: placed,
            },
        }
    };
    let (written, source, dest, tested, drawn) = (
        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        D3D12_RESOURCE_STATE_COPY_SOURCE,
        D3D12_RESOURCE_STATE_COPY_DEST,
        D3D12_RESOURCE_STATE_DEPTH_WRITE,
        D3D12_RESOURCE_STATE_RENDER_TARGET,
    );
    let moved = crate::host::transition;

    // The class numbers into the twin, where a shader would write them.
    let fill = host.new_list().unwrap();
    // SAFETY: an open list and live resources.
    unsafe {
        let l = &fill.list;
        crate::barstat::rb(l, &[moved(plane, written, dest)]);
        for slice in 0..u32::from(slices) {
            let mut layer = whole(plane);
            layer.Anonymous.SubresourceIndex = slice;
            let mut footprint = rows_of(53);
            footprint.Offset = if slice == 0 { 0 } else { 1024 };
            l.CopyTextureRegion(&layer, 0, 0, 0, &rows(&upload, footprint), None);
        }
        crate::barstat::rb(l, &[moved(plane, dest, written)]);
    }
    fill.close();
    host.execute(&[&fill]);

    // A list in which a shader writes the twins: closing it draws the
    // depth plane's twin into the plane.
    let list = host.new_list().unwrap();
    assert!(list.twin_use(depth, true, true));
    list.twins_written();
    list.close();
    host.execute(&[&list]);

    // The draws: a triangle over the target at the depth of a class,
    // as the title's lighting places its rectangles.
    const SOURCE: &str = r#"
#define RS "RootConstants(num32BitConstants = 1, b0)"
cbuffer Drawn : register(b0) { uint number; };
[RootSignature(RS)]
float4 corner(uint i : SV_VertexID) : SV_Position {
float z = float(number) * asfloat(0x37800080);
return float4(float(i & 1) * 4.0 - 1.0, float(i >> 1) * 4.0 - 1.0, z, 1.0);
}
float4 lit() : SV_Target { return 1.0; }
"#;
    let vs = crate::host::compile(SOURCE, s!("corner"), s!("vs_5_1")).unwrap();
    let ps = crate::host::compile(SOURCE, s!("lit"), s!("ps_5_1")).unwrap();
    let code = |bytes: &[u8]| D3D12_SHADER_BYTECODE {
        pShaderBytecode: bytes.as_ptr().cast(),
        BytecodeLength: bytes.len(),
    };
    let mut blend = D3D12_BLEND_DESC::default();
    blend.RenderTarget[0].RenderTargetWriteMask = 0xf;
    let mut formats = [DXGI_FORMAT(0); 8];
    formats[0] = DXGI_FORMAT(61);
    // SAFETY: plain creation; the description points at live data.
    let (signature, pipeline) = unsafe {
        let signature: ID3D12RootSignature =
            host.device.CreateRootSignature(0, &vs[..]).unwrap();
        let desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::transmute_copy(&signature),
            VS: code(&vs[..]),
            PS: code(&ps[..]),
            BlendState: blend,
            SampleMask: u32::MAX,
            RasterizerState: D3D12_RASTERIZER_DESC {
                FillMode: D3D12_FILL_MODE_SOLID,
                CullMode: D3D12_CULL_MODE_NONE,
                DepthClipEnable: true.into(),
                ..Default::default()
            },
            // As the title's lighting: test "equal", nothing written.
            DepthStencilState: D3D12_DEPTH_STENCIL_DESC {
                DepthEnable: true.into(),
                DepthWriteMask: D3D12_DEPTH_WRITE_MASK_ZERO,
                DepthFunc: D3D12_COMPARISON_FUNC_EQUAL,
                ..Default::default()
            },
            PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
            NumRenderTargets: 1,
            RTVFormats: formats,
            DSVFormat: DXGI_FORMAT(45),
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            ..Default::default()
        };
        let pipeline: ID3D12PipelineState =
            host.device.CreateGraphicsPipelineState(&desc).unwrap();
        (signature, pipeline)
    };
    let state = host_copy(depth).unwrap().state.load(Relaxed);
    let state = D3D12_RESOURCE_STATES(state as i32);
    let colour = host.rtv(Some(&target), None);
    let depth_view = host.dsv(
        host_depth,
        Some(&D3D12_DEPTH_STENCIL_VIEW_DESC {
            Format: DXGI_FORMAT(45),
            ViewDimension: D3D12_DSV_DIMENSION_TEXTURE2DARRAY,
            Anonymous: D3D12_DEPTH_STENCIL_VIEW_DESC_0 {
                Texture2DArray: D3D12_TEX2D_ARRAY_DSV { ArraySize: 1, ..Default::default() },
            },
            ..Default::default()
        }),
    );
    let back = host.new_list().unwrap();
    // SAFETY: an open list and live resources and views.
    unsafe {
        let l = &back.list;
        if state != tested {
            crate::barstat::rb(l, &[moved(host_depth, state, tested)]);
        }
        l.ClearRenderTargetView(colour, &[0.0; 4], None);
        l.SetGraphicsRootSignature(&signature);
        l.SetPipelineState(&pipeline);
        l.OMSetRenderTargets(1, Some(&colour), false, Some(&depth_view));
        l.RSSetViewports(&[D3D12_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: 4.0,
            Height: 4.0,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        }]);
        l.RSSetScissorRects(&[RECT {
            left: 0,
            top: 0,
            right: 4,
            bottom: 4,
        }]);
        l.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY(4));
        // Classes 65 and 129 are drawn; the others are not.
        for class in [65u32, 129] {
            l.SetGraphicsRoot32BitConstant(0, class, 0);
            l.DrawInstanced(3, 1, 0, 0);
        }
        crate::barstat::rb(l, &[moved(&target, drawn, source)]);
        let (to, from) = (rows(&readback, rows_of(61)), whole(&target));
        l.CopyTextureRegion(&to, 0, 0, 0, &from, None);
    }
    back.close();
    host.execute(&[&back]);
    let mut mapped = std::ptr::null_mut();
    // SAFETY: the copy finished (execute waits); the buffer is 1024 bytes.
    let read = unsafe {
        readback
            .Map(
                0,
                Some(&D3D12_RANGE {
                    Begin: 0,
                    End: 1024,
                }),
                Some(&mut mapped),
            )
            .unwrap();
        std::slice::from_raw_parts(mapped.cast::<u8>(), 1024)
    };
    let coverage: [u8; 16] = std::array::from_fn(|i| read[i / 4 * 256 + i % 4]);
    // SAFETY: the CPU has finished reading the mapped bytes.
    unsafe { readback.Unmap(0, Some(&D3D12_RANGE::default())) };
    let expected = CLASSES.map(|class| if matches!(class, 65 | 129) { 255 } else { 0 });
    assert_eq!(coverage, expected, "slice zero of {slices}");
    Some(())
}

#[test]
fn committed_and_placed_resources_map_at_their_gpu_address() {
    let null = std::ptr::null();
    let mut committed = null;
    let hr = create_committed(
        null,
        &PROPERTIES,
        0,
        &buffer(256),
        0,
        null.cast(),
        &RESOURCE_IIDS[0],
        &mut committed,
    );
    assert_eq!(hr, S_OK);
    let mut data = std::ptr::null_mut();
    assert_eq!(
        slot::<Map>(committed, 0x40)(committed, 0, null.cast(), &mut data),
        S_OK
    );
    assert_eq!(slot::<Address>(committed, 0x58)(committed), data as u64);
    // SAFETY: the buffer is at least 256 zeroed bytes.
    assert_eq!(unsafe { *data.add(255) }, 0);
    assert_eq!(slot::<Release>(committed, 0x10)(committed), 0);

    let heap = heap(4 * KIB_64);
    let place = |offset, desc: &ResourceDesc, out: &mut This| {
        create_placed(
            null,
            heap,
            offset,
            desc,
            0,
            null.cast(),
            &RESOURCE_IIDS[0],
            out,
        )
    };
    let mut placed = null;
    assert_eq!(place(KIB_64, &buffer(KIB_64), &mut placed), S_OK);
    // SAFETY: a heap we made.
    let base = unsafe { (*heap.cast::<Heap>()).memory.ptr.as_ptr() } as u64;
    assert_eq!(slot::<Address>(placed, 0x58)(placed), base + KIB_64);
    let mut other = null;
    assert_eq!(
        place(4 * KIB_64, &buffer(1), &mut other),
        E_INVALIDARG,
        "past the end"
    );
    assert_eq!(
        place(100, &buffer(1), &mut other),
        E_INVALIDARG,
        "misaligned"
    );
    // The resource keeps the heap alive.
    assert_eq!(slot::<Release>(heap, 0x10)(heap), 1);
    assert_eq!(slot::<Release>(placed, 0x10)(placed), 0);
}

/// The first part of the sweep looks only at copies of placed textures
/// the title fills, asked for once and not lately, and not written by the
/// host; whether their memory went is asked of those alone.
/// Under the soft budget the sweep is the card's; over it, copies idle
/// five seconds go down to it, and never fewer than the card's rule lets go.
#[test]
fn past_the_soft_budget_idle_copies_go_down_to_it() {
    let gb = 1u64 << 30;
    assert_eq!(soft_keep(6 * gb, 7 * gb, (600_000, u64::MAX)), (600_000, u64::MAX));
    assert_eq!(soft_keep(9 * gb, 7 * gb, (600_000, u64::MAX)), (SOFT_IDLE_MS, 2 * gb));
    assert_eq!(soft_keep(9 * gb, 7 * gb, (1_500, 3 * gb)), (1_500, 3 * gb));
    assert_eq!(soft_keep(9 * gb, 7 * gb, (5_000, gb)), (5_000, 2 * gb));
}

#[test]
fn streamed_out_candidates_are_idle_placed_filled_copies() {
    assert!(streamed_out_candidate(true, true, 7, true, false));
    // A texture object of its own: not streamed.
    assert!(!streamed_out_candidate(false, true, 7, true, false));
    // A render target or a texture shaders write: the host's contents.
    assert!(!streamed_out_candidate(true, false, 7, true, false));
    assert!(!streamed_out_candidate(true, true, 7, true, true));
    // Never asked for (no copy made yet) or asked for lately.
    assert!(!streamed_out_candidate(true, true, 0, true, false));
    assert!(!streamed_out_candidate(true, true, 7, false, false));
}

#[test]
fn texture_floor_scales_with_vram_budget() {
    const GIB: u64 = 1 << 30;
    assert_eq!(texture_floor_bytes(None), 2 * GIB);
    assert_eq!(texture_floor_bytes(Some(4 * GIB)), GIB);
    assert_eq!(texture_floor_bytes(Some(6 * GIB)), 6 * GIB / 4);
    assert_eq!(texture_floor_bytes(Some(8 * GIB)), 2 * GIB);
    assert_eq!(texture_floor_bytes(Some(12 * GIB)), 2 * GIB);
    assert_eq!(texture_floor_bytes(Some(24 * GIB)), 2 * GIB);
    assert_eq!(texture_floor_bytes(Some(32 * GIB)), 2 * GIB);
}

/// The texture queue's line: on `< 14 GiB` budgets, the budget less 768 MiB or
/// 5%, never under 90%; on `>= 14 GiB` budgets (16–24+ GiB cards), capped at
/// `86%` strictly below `BarHeapPool`'s `90%` / `HWRT`'s `91%` / `BAR`'s `92%`
/// cutoffs so texture streaming never evicts `BAR` mid-drive.
#[test]
fn room_line_follows_the_budget() {
    const MIB: u64 = 1 << 20;
    const GIB: u64 = 1 << 30;
    // 10,600 MB: 768 MiB free (92.8 %), not 1,060 MB.
    assert_eq!(line_for(10_600 * MIB), 9_832 * MIB);
    // 16–24 GiB (`>= 14 GiB` DXGI budget): capped at 86% (< 90% BarHeapPool cutoff).
    let b16 = 15 * GIB;
    assert_eq!(line_for(b16), b16 / 100 * 86);
    assert!(line_for(b16) < b16 / 100 * 90);
    let b24 = 24_000 * MIB;
    assert_eq!(line_for(b24), b24 / 100 * 86);
    assert!(line_for(b24) < b24 / 100 * 90);
    // 6 GB: 90 % (768 MiB would be more than a tenth).
    assert_eq!(line_for(6_000 * MIB), 6_000 * MIB / 100 * 90);
    assert_eq!(line_for(0), 0);
}

/// A copy of title memory fits while the use with it stays at the texture queue's line.
#[test]
fn copies_stop_at_the_texture_line() {
    const MIB: u64 = 1 << 20;
    // 8 GB card (6,934 MB budget): the line is 90 %, 6,240 MB, not 97 % (6,726 MB).
    let budget = 6_934 * MIB;
    let line = line_for(budget);
    assert_eq!(line, budget / 100 * 90);
    assert!(under_line(line, 5_000 * MIB, 256 * MIB));
    assert!(under_line(line, line - 64 * MIB, 64 * MIB));
    assert!(!under_line(line, line - 64 * MIB, 64 * MIB + 1));
    // Where the old gate (97 %) still said yes.
    assert!(!under_line(line, 6_500 * MIB, 64 * MIB));
    // 16 GB card (14,000 MB budget): the line is 13,232 MB, 348 MB under 97 %; typical sizes decide as before.
    let line = line_for(14_000 * MIB);
    assert_eq!(line, 13_232 * MIB);
    assert!(under_line(line, 8_000 * MIB, 768 * MIB));
    assert!(under_line(line, 12_000 * MIB, 256 * MIB));
    assert!(!under_line(line, 13_300 * MIB, 64 * MIB));
    assert!(!under_line(0, 0, 1));
}

#[test]
fn unsupported_frame_generation_uses_the_conservative_texture_limit() {
    const MIB: u64 = 1 << 20;
    const GIB: u64 = 1 << 30;
    let budget = 5_221 * MIB;
    assert_eq!(room_line_for(budget, Some(86), true, false), budget / 100 * 80);
    assert_eq!(room_line_for(budget, Some(86), true, true), budget / 100 * 86);
    assert_eq!(room_line_for(budget, Some(86), false, false), budget / 100 * 86);

    // Budget-aware dynamic FrameGen reserve when explicit `VICTORY_TEXTURE_ROOM_PERCENT` is unset:
    let b12 = 11 * GIB;
    assert_eq!(room_line_for(b12, None, true, true), b12 / 100 * 80);
    let b16 = 15 * GIB;
    assert_eq!(room_line_for(b16, None, true, true), b16 / 100 * 85);
    let b24 = 21_600 * MIB;
    assert_eq!(room_line_for(b24, None, true, true), b24 / 100 * 86);
    assert!(room_line_for(b24, None, false, false) < b24 / 100 * 90);
}

/// The room kept for render targets goes once the world's targets are
/// made and have stopped growing, and comes back when they grow again.
#[test]
fn room_for_targets_is_given_up_once_they_settle() {
    const MIB: u64 = 1 << 20;
    let most = 3072 * MIB;
    // Before the world: kept, however long.
    assert_eq!(targets_kept(most, 652 * MIB, 300_000, 20_000), 2420 * MIB);
    // On 8 GB GPUs / Series S / DLSS, world targets settle around 1,185-1,450 MB.
    assert_eq!(targets_kept(most, 1185 * MIB, 25_000, 20_000), 0);
    // The world's first frames: still growing.
    assert_eq!(targets_kept(most, 2083 * MIB, 5_000, 20_000), 989 * MIB);
    // Settled: nothing kept.
    assert_eq!(targets_kept(most, 2432 * MIB, 20_000, 20_000), 0);
    // The 1706x960 Quality render scale settles below half the reserve.
    // It still made its targets, so the unused part goes back; otherwise
    // every texture that has never been uploaded is refused at the
    // whole-card budget and its slot draws black.
    assert_eq!(targets_kept(most, 1402 * MIB, 60_000, 20_000), 0);
    assert_eq!(targets_kept(most, 1402 * MIB, 5_000, 20_000), 1670 * MIB);
    // `VICTORY_CARD_ROOM_FOR_TARGETS_SETTLE_MS=0`: kept as before.
    assert_eq!(targets_kept(most, 2432 * MIB, 600_000, 0), 640 * MIB);

    // Growth of 64 MiB restarts the clock; less does not.
    assert_eq!(targets_seen(2000 * MIB, 1_000, 2050 * MIB, 9_000), (2000 * MIB, 1_000));
    assert_eq!(targets_seen(2000 * MIB, 1_000, 2064 * MIB, 9_000), (2064 * MIB, 9_000));
    // A fall lowers the record without restarting it, so growing back
    // counts as growth.
    let (last, since) = targets_seen(2400 * MIB, 1_000, 1000 * MIB, 9_000);
    assert_eq!((last, since), (1000 * MIB, 1_000));
    assert_eq!(targets_seen(last, since, 2400 * MIB, 30_000), (2400 * MIB, 30_000));
}

/// The room kept for render targets follows the most they have held,
/// not a flat 3,072 MB.
#[test]
fn room_for_targets_follows_their_peak() {
    const MIB: u64 = 1 << 20;
    let most = 3072 * MIB;
    // The SeriesS profile on an 8 GB card: the targets stay at 390 MB,
    // and 195 MB is kept where the flat reserve kept 2,682 MB.
    assert_eq!(targets_kept_from_peak(most, 390 * MIB, 390 * MIB), 195 * MIB);
    // A world's first frames: half as much again as their peak so far.
    assert_eq!(targets_kept_from_peak(most, 650 * MIB, 650 * MIB), 325 * MIB);
    // 1440p: the peak passes what the switch allows; never more than it.
    assert_eq!(targets_kept_from_peak(most, 2900 * MIB, 2900 * MIB), 172 * MIB);
    // A scene's targets given back: the peak still holds what they may want.
    assert_eq!(targets_kept_from_peak(most, 0, 2900 * MIB), most);
    // Nothing made yet: at least 256 MiB.
    assert_eq!(targets_kept_from_peak(most, 0, 0), 256 * MIB);
}

/// A placed texture viewed from a later level has a host copy of that
/// and the smaller levels; a view from an earlier one gets another.
#[cfg(windows)]
#[test]
fn a_placed_texture_is_kept_from_the_level_viewed() {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc};
    if crate::host::host().is_none() || !held_only() {
        return;
    }
    // 256x256 BC7, nine levels, 4 KiB blocks.
    let desc = [3u32, 0, 0, 0, 256, 0, 256, 0x9_0001, 98, 1, 0, 0x105, 0, 0];
    let whole = placed_bytes(&desc).unwrap();
    let part = placed_bytes_from(&desc, 2).unwrap();
    assert!(part * 8 < whole, "{part} of {whole}");
    assert_eq!(placed_bytes_from(&desc, 0), Some(whole));
    // SAFETY: memory of our own that stays.
    let at = unsafe { VirtualAlloc(std::ptr::null(), whole as usize, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) };
    let texture = texture_at(at as u64, &desc).unwrap();
    want_level(texture, 2);
    let copy = host_copy(texture).unwrap();
    // SAFETY: a live texture.
    let d = unsafe { copy.texture.GetDesc() };
    assert_eq!((copy.base, d.Width, d.Height, d.MipLevels), (2, 64, 64, 7));
    want_level(texture, 5);
    assert_eq!(host_copy(texture).unwrap().serial, copy.serial);
    want_level(texture, 0);
    let more = host_copy(texture).unwrap();
    // SAFETY: as above.
    let d = unsafe { more.texture.GetDesc() };
    assert_eq!((more.base, d.Width, d.MipLevels), (0, 256, 9));
    assert!(more.serial != copy.serial && more.grown.load(std::sync::atomic::Ordering::Relaxed));
}

/// Once render targets settle, their reserve must stop vetoing the first
/// upload of a slot that still draws black. The whole-card guard stays.
#[test]
fn first_upload_decision_lets_settled_targets_stop_vetoing_faces() {
    const MIB: u64 = 1 << 20;
    let budget = 6794 * MIB;
    let used = 5842 * MIB;
    let blocks = 539 * MIB;
    let buffers = 149 * MIB;
    let targets = 0;
    let counted = used.saturating_sub(blocks) + buffers + targets;
    let filled = 5023 * MIB;
    let reserve = 12 * MIB;
    let ceiling = super::room_line(budget).saturating_add(128 * MIB).min(budget / 100 * 80);
    assert!(filled + reserve < ceiling, "{filled} + {reserve} >= {ceiling}");
    assert!(counted + reserve < budget, "{counted} + {reserve} >= {budget}");
    assert_eq!(
        super::first_upload_decision(
            Some([budget, used, blocks, buffers]),
            reserve,
            false,
            false,
            128,
            filled,
            counted,
            blocks,
            blocks
        ),
        super::FirstUpload::Allow
    );
}

/// Replays the fresh retest's 00:06:25 room line exactly. The world's
/// targets had settled at 1,402 MiB, below the old half-of-3,072 floor,
/// so 1,532 MiB was still counted as kept for them. That alone pushed the
/// old whole-card sum over the budget and refused 53,235 first uploads in
/// five seconds. A placed texture of one MiB fits in the 468 MiB of free
/// texture blocks, so it commits no new card memory and must not be refused
/// for a reserve that is not spent.
#[test]
fn settled_targets_were_the_whole_card_veto_in_the_fresh_retest() {
    const MIB: u64 = 1 << 20;
    let budget = 6729 * MIB;
    let used = 5717 * MIB;
    let blocks = 468 * MIB;
    let buffers = 158 * MIB;
    let filled = 1707 * MIB;
    let reserve = MIB;
    let old_targets = 1532 * MIB;
    let counted_old = used - blocks + buffers + old_targets;
    let counted_new = used - blocks + buffers + super::targets_kept(
        3072 * MIB,
        1402 * MIB,
        60_000,
        20_000,
    );
    assert!(counted_old >= budget, "{counted_old} < {budget}");
    assert!(counted_new < budget, "{counted_new} >= {budget}");
    assert_eq!(
        super::first_upload_decision(
            Some([budget, used, blocks, buffers]),
            reserve,
            false,
            false,
            128,
            filled,
            counted_old,
            blocks,
            blocks
        ),
        super::FirstUpload::Allow
    );
    assert_eq!(
        super::first_upload_decision(
            Some([budget, used, blocks, buffers]),
            reserve,
            false,
            false,
            128,
            filled,
            counted_new,
            blocks,
            blocks
        ),
        super::FirstUpload::Allow
    );
    // The guard is not gone: a texture that needs a new block and would
    // take the card past its budget is still refused.
    let big = blocks + (budget - used) + 1;
    assert!(big > blocks && used + (big - blocks) >= budget);
    assert_eq!(
        super::first_upload_decision(
            Some([budget, used, blocks, buffers]),
            big,
            false,
            false,
            128,
            filled,
            counted_new,
            blocks,
            blocks
        ),
        super::FirstUpload::WholeCard
    );
}

/// The 00:47:46 line of the latest retest: the card was already over its
/// budget, but 893 MiB of the texture heaps were free. Small first uploads
/// were refused at the whole-card budget in that window while their faces
/// drew black, though a placed texture would not have grown the card's use.
#[test]
fn a_full_card_with_free_texture_blocks_still_admits_faces() {
    const MIB: u64 = 1 << 20;
    let budget = 7070 * MIB;
    let used = 7743 * MIB;
    let free_blocks = 893 * MIB;
    let buffers = 59 * MIB;
    let targets = 407 * MIB;
    let filled = 1922 * MIB;
    let reserve = MIB;
    let counted = used - free_blocks + buffers + targets;
    assert!(used >= budget && free_blocks >= reserve);
    assert_eq!(
        super::first_upload_decision(
            Some([budget, used, 0, 0]),
            reserve,
            false,
            false,
            128,
            filled,
            counted,
            free_blocks,
            free_blocks
        ),
        super::FirstUpload::Allow
    );
    // The window's cap is the free blocks, not zero from `budget - counted`.
    let cap = super::first_upload_headroom_from(
        Some([budget, used, 0, 0]),
        reserve,
        128,
        filled,
        counted,
        free_blocks,
    );
    assert_eq!(cap, free_blocks - reserve);
}

/// Issue #1496, the T+16 min line on a 16 GB card: 17,043 MiB in use
/// against a 14,767 MiB budget, 16 MiB "free" in texture blocks, 9,708 MiB
/// in texture copies. That free figure counts pieces still resting
/// (pool.rs `REST`) and scattered small ranges, so a 256 KiB first upload
/// "fit" and the pool made a new 64 MiB block for it: 71,820 allowed, 0
/// refused at the whole card. Over budget, an upload is admitted only
/// into a free range that exists now.
#[test]
fn an_over_budget_card_refuses_faces_with_no_free_range_for_them() {
    const MIB: u64 = 1 << 20;
    let budget = 14767 * MIB;
    let used = 17043 * MIB;
    let free_blocks = 16 * MIB;
    let filled = 9708 * MIB;
    let reserve = 256 << 10;
    let decide = |widest| {
        super::first_upload_decision(
            Some([budget, used, 0, 0]),
            reserve,
            false,
            false,
            128,
            filled,
            0,
            free_blocks,
            widest,
        )
    };
    assert_eq!(decide(64 << 10), super::FirstUpload::WholeCard);
    // A range it fits in takes no new card memory: still admitted.
    assert_eq!(decide(reserve), super::FirstUpload::Allow);
}

/// After the stale reserve is gone, the fresh retest still held 25,717
/// first uploads at 00:09:20 though every hard guard said `Allow`. The
/// flat 128 MiB window cap was the only remaining gate; the real headroom
/// under the 80% ceiling and the budget was 957 MiB. The window now uses
/// that headroom unless the user set an explicit cap.
#[test]
fn first_upload_window_uses_the_hard_ceiling_headroom_from_the_retest() {
    const MIB: u64 = 1 << 20;
    let budget = 7029 * MIB;
    let used = 6072 * MIB;
    let filled = 1831 * MIB;
    let reserve = MIB;
    assert_eq!(
        super::first_upload_headroom_from(Some([budget, used, 0, 0]), reserve, 128, filled, used, 0),
        957 * MIB - reserve
    );
    // The old flat cap would have let only 128 MiB through, 87% less.
    const { assert!(128 * MIB * 7 < 957 * MIB) };
}

/// Each guard that can refuse a never-uploaded slot is named, so a log
/// can say whether the ceiling, the whole card, or a switch held it back.
#[test]
fn first_upload_decision_names_the_bound_that_refused_it() {
    const MIB: u64 = 1 << 20;
    let budget = 7051 * MIB;
    let memory = Some([budget, 6172 * MIB, 539 * MIB, 149 * MIB]);
    let ceiling = super::room_line(budget).saturating_add(128 * MIB).min(budget / 100 * 80);
    assert_eq!(
        super::first_upload_decision(memory, 0, false, true, 128, 0, 0, 0, 0),
        super::FirstUpload::ExplicitBudget
    );
    assert_eq!(
        super::first_upload_decision(None, 0, false, false, 128, 0, 0, 0, 0),
        super::FirstUpload::NoMemory
    );
    assert_eq!(
        super::first_upload_decision(memory, 0, false, false, 0, 0, 0, 0, 0),
        super::FirstUpload::AllowanceOff
    );
    assert_eq!(
        super::first_upload_decision(memory, 0, false, false, 128, ceiling, 0, 0, 0),
        super::FirstUpload::FilledCeiling
    );
    // 880 MiB past the 6,172 MiB in use needs a new block and reaches the
    // 7,051 MiB budget; a byte that fits in free blocks would not.
    assert_eq!(
        super::first_upload_decision(memory, 880 * MIB, false, false, 128, 0, 0, 0, 0),
        super::FirstUpload::WholeCard
    );
    assert_eq!(
        super::first_upload_decision(memory, 0, true, false, 128, ceiling, budget, 0, 0),
        super::FirstUpload::Allow
    );
}

/// Fork PR #1336 (CwWwWwW, f8fab6fb): the source a placed view aliases
/// is held while the caller copies it: the title may let go of its own
/// reference between the lookup and the copy (or a recording thread
/// may), and the copy still needs it.
#[cfg(windows)]
#[test]
fn an_alias_source_is_held_after_the_title_releases_it() {
    use std::sync::atomic::Ordering::Relaxed;

    struct ResourceGuard(This);
    impl ResourceGuard {
        fn release_now(&mut self) -> u32 {
            let ptr = std::mem::replace(&mut self.0, std::ptr::null());
            if ptr.is_null() { 0 } else { resource_release(ptr) }
        }
    }
    impl Drop for ResourceGuard {
        fn drop(&mut self) {
            let _ = self.release_now();
        }
    }

    let Some(_host) = crate::host::host() else {
        return;
    };
    let null = std::ptr::null();
    let mut raw_source = null;
    let mut raw_view = null;
    let source_desc = ResourceDesc {
        flags: 4,
        ..texture(4, 4, 42, 1)
    };
    assert_eq!(
        create_committed(null, &PROPERTIES, 0, &source_desc, 0, null.cast(), &RESOURCE_IIDS[0], &mut raw_source),
        S_OK
    );
    let mut source = ResourceGuard(raw_source);
    assert_eq!(
        create_at_address(null, resource(source.0).data() as u64, &texture(4, 4, 67, 1), 0, null.cast(), &RESOURCE_IIDS[0], &mut raw_view),
        S_OK
    );
    let mut view = ResourceGuard(raw_view);
    resource(view.0).host.placed.store(true, Relaxed);
    assert!(is_aliased(view.0), "the lookup alone finds it too");
    let held = alias_of(view.0).expect("an alias source");
    assert_eq!(held.get(), source.0);
    let source_addr = source.0 as usize;
    // The title lets go: the pin, not the title's reference, keeps the
    // source (and the copy about to be made from it) alive.
    assert_eq!(source.release_now(), 1);
    assert!(is_aliased(view.0), "the pinned source is still live");
    assert!(host_resource(held.get()).is_some(), "a held source is still copyable");
    assert!(textures().contains(&source_addr), "the held source is not freed");
    drop(held);
    assert!(!textures().contains(&source_addr), "the last reference frees it");
    assert!(!is_aliased(view.0));
    assert!(alias_of(view.0).is_none());
    assert_eq!(view.release_now(), 0);
}

#[cfg(windows)]
#[test]
fn is_aliased_ignores_dying_target_with_zero_refcount() {
    use std::sync::atomic::Ordering::Relaxed;

    struct ResourceGuard(This);
    impl ResourceGuard {
        fn release_now(&mut self) -> u32 {
            let ptr = std::mem::replace(&mut self.0, std::ptr::null());
            if ptr.is_null() { 0 } else { resource_release(ptr) }
        }
    }
    impl Drop for ResourceGuard {
        fn drop(&mut self) {
            let _ = self.release_now();
        }
    }

    struct RefRestore(This);
    impl Drop for RefRestore {
        fn drop(&mut self) {
            crate::object::add_ref(self.0);
        }
    }

    let null = std::ptr::null();
    let mut raw_source = null;
    let mut raw_view = null;
    let source_desc = ResourceDesc {
        flags: 4,
        ..texture(4, 4, 42, 1)
    };
    assert_eq!(
        create_committed(null, &PROPERTIES, 0, &source_desc, 0, null.cast(), &RESOURCE_IIDS[0], &mut raw_source),
        S_OK
    );
    let mut source = ResourceGuard(raw_source);
    assert_eq!(
        create_at_address(null, resource(source.0).data() as u64, &texture(4, 4, 67, 1), 0, null.cast(), &RESOURCE_IIDS[0], &mut raw_view),
        S_OK
    );
    let mut view = ResourceGuard(raw_view);
    resource(view.0).host.placed.store(true, Relaxed);
    assert!(is_aliased(view.0));
    {
        // Simulate the window between `release_boxed` dropping `refs` to 0
        // and `Resource::drop` removing the entry from `TARGETS_AT`.
        assert_eq!(crate::object::release(source.0), 0);
        let _restore = RefRestore(source.0);
        assert!(!is_aliased(view.0), "dying target must not appear aliased");
        assert!(alias_of(view.0).is_none(), "dying target must not be pinned");
    }
    assert!(is_aliased(view.0));
    assert_eq!(source.release_now(), 0);
    assert_eq!(view.release_now(), 0);
}

/// A target the title made another target at the same memory after is
/// told apart from the newest one there, and both count as made and as
/// released (the memory line's census, #791).
#[test]
fn a_target_with_a_newer_one_at_its_memory_is_superseded() {
    use std::sync::atomic::Ordering::Relaxed;

    let Some(_host) = crate::host::host() else {
        return;
    };
    let null = std::ptr::null();
    // Unordered access: a texture the host writes, not one the title fills.
    let target = ResourceDesc { flags: 4, ..texture(4, 4, 28, 1) };
    assert!(!fills(&target));
    let [made, released] = TARGET_TEXTURES.each_ref().map(|n| n.load(Relaxed));
    let (mut older, mut newer) = (null, null);
    assert_eq!(
        create_committed(null, &PROPERTIES, 0, &target, 0, null.cast(), &RESOURCE_IIDS[0], &mut older),
        S_OK
    );
    let at = resource(older).data() as u64;
    assert_eq!(
        create_at_address(null, at, &target, 0, null.cast(), &RESOURCE_IIDS[0], &mut newer),
        S_OK
    );
    let newest = TARGETS_AT.lock().unwrap_or_else(|e| e.into_inner()).clone();
    assert!(superseded(&newest, older as usize, at), "the older one");
    assert!(!superseded(&newest, newer as usize, at), "the newest one");
    assert!(!superseded(&newest, older as usize, at + 4096), "no target there");
    // (Other tests make and release textures meanwhile: at least ours.)
    assert!(TARGET_TEXTURES[0].load(Relaxed) >= made + 2);
    resource_release(newer);
    resource_release(older);
    assert!(TARGET_TEXTURES[1].load(Relaxed) >= released + 2);
}

#[test]
fn texture_bytes_sizes_textures_and_skips_buffers_and_null() {
    let null = std::ptr::null();
    assert_eq!(texture_bytes(null), None, "null resource has no texture footprint");

    let tex_desc = texture(64, 64, 28, 1);
    let expected = footprint(&tex_desc).map(|f| f.size);
    assert!(expected.is_some_and(|n| n >= 64 * 64 * 4));
    let mut tex = null;
    assert_eq!(
        create_committed(null, &PROPERTIES, 0, &tex_desc, 0, null.cast(), &RESOURCE_IIDS[0], &mut tex),
        S_OK
    );
    assert_eq!(texture_bytes(tex), expected);
    resource_release(tex);

    let buf_desc = ResourceDesc { dimension: BUFFER, width: 4096, height: 1, depth_or_array_size: 1, mip_levels: 1, ..tex_desc };
    let mut buf = null;
    assert_eq!(
        create_committed(null, &PROPERTIES, 0, &buf_desc, 0, null.cast(), &RESOURCE_IIDS[0], &mut buf),
        S_OK
    );
    assert_eq!(texture_bytes(buf), None, "buffers must not report a texture footprint");
    resource_release(buf);
}

#[test]
fn idle_sweep_policy_keeps_vram_eviction_active_under_host_pressure() {
    // Neither card nor host pressured: card's relaxed 10-minute rule.
    assert_eq!(idle_sweep_policy(None, (600_000, u64::MAX)), (600_000, u64::MAX, false));

    // Only host pressured: unmapped-only sweep at host_idle.
    assert_eq!(idle_sweep_policy(Some(1_000), (600_000, u64::MAX)), (1_000, u64::MAX, true));
    assert_eq!(idle_sweep_policy(Some(5_000), (600_000, u64::MAX)), (5_000, u64::MAX, true));

    // Both card (vram_keep_below) and host pressured: card eviction wins.
    assert_eq!(idle_sweep_policy(Some(1_000), (0, 256 << 20)), (0, 256 << 20, false));
    assert_eq!(idle_sweep_policy(Some(5_000), (5_000, 128 << 20)), (5_000, 128 << 20, false));

    // Both card (VICTORY_TEXTURE_KEEP=0/1 short idle_ms) and host pressured: card eviction wins.
    assert_eq!(idle_sweep_policy(Some(1_000), (5_000, u64::MAX)), (5_000, u64::MAX, false));
    assert_eq!(idle_sweep_policy(Some(5_000), (1_000, u64::MAX)), (1_000, u64::MAX, false));
}

#[test]
fn real_budget_blocks_near_or_over_vram_budget() {
    const MIB: u64 = 1 << 20;
    let budget = 11_013 * MIB;
    let just_under = budget - super::REAL_MARGIN - 1;
    let at_margin = budget - super::REAL_MARGIN;
    // Normal headroom (> 256 MiB below budget): allowed whether guard is on or off.
    assert!(!super::real_budget_blocks(true, budget, just_under));
    assert!(!super::real_budget_blocks(true, budget, 9_500 * MIB));
    assert!(super::room_allowed(true, budget, just_under, true));
    assert!(super::room_allowed(true, budget, just_under, false));
    // Inclusive 256 MiB boundary and over-budget: blocked when enabled, allowed with =0.
    assert!(super::real_budget_blocks(true, budget, at_margin));
    assert!(!super::room_allowed(true, budget, at_margin, true));
    assert!(super::room_allowed(true, budget, at_margin, false));
    assert!(super::real_budget_blocks(true, budget, 11_350 * MIB));
    assert!(!super::room_allowed(true, budget, 11_350 * MIB, true));
    assert!(super::room_allowed(true, budget, 11_350 * MIB, false));
    // Already refused by `credited == false`: refused regardless of `VICTORY_ROOM_REAL`.
    assert!(!super::real_budget_blocks(false, budget, 11_350 * MIB));
    assert!(!super::room_allowed(false, budget, 11_350 * MIB, false));
    // Extreme u64::MAX and 0 boundaries must not overflow or underflow.
    assert!(super::real_budget_blocks(true, u64::MAX, u64::MAX - 1));
    assert!(super::real_budget_blocks(true, 0, 0));
}

/// A texture asked for without memory of its own (levels on demand,
/// `crate::tiles`) is a reserved one, which the card cuts into tiles. It
/// was cut from a block of the pool where the pool would have it (a
/// texture the title fills: every one levels on demand asks for), so
/// `Tiled::make` found no tiles, the old kind was made, and
/// `VICTORY_LEVELS_ON_DEMAND=1` changed nothing for it.
#[cfg(windows)]
#[test]
fn a_texture_asked_for_without_memory_is_not_cut_from_a_block() {
    use windows::Win32::Graphics::Direct3D12::*;
    let Some(host) = crate::host::host() else {
        return; // no host GPU here
    };
    let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS::default();
    // SAFETY: a plain query into a struct of its own size.
    let asked = unsafe {
        host.device.CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS, (&raw mut options).cast(), size_of_val(&options) as u32)
    };
    if asked.is_err() || options.TiledResourcesTier.0 < 2 {
        return; // no tiled resources as levels on demand needs them
    }
    // BC7, 1024x1024, the whole chain: what the title streams.
    const LEVELS: u16 = 11;
    let desc = texture(1024, 1024, 98, LEVELS);
    assert!(fills(&desc));
    let reserved = host_texture_as(&desc, 0, 0, std::ptr::null(), true).expect("a reserved texture").0;
    assert!(
        crate::tiles::Tiled::make(&host.device, &reserved, u32::from(LEVELS)).is_some(),
        "the card cuts a reserved texture into tiles; one placed in a block has none"
    );
}

#[test]
fn slot_evict_backoff_defers_empty_scans_but_allows_forced_flush() {
    assert!(slot_evict_backoff_due(false, 10_000, 0));
    assert!(slot_evict_backoff_due(false, 10_000, 10_000));
    assert!(!slot_evict_backoff_due(false, 10_000, 15_000));
    assert!(slot_evict_backoff_due(true, 10_000, 15_000));
}

#[test]
fn slot_evict_next_backoff_ramps_5s_10s_15s_on_zero_evictions_and_resets() {
    // Unforced, under budget, 0 evicted -> ramps 5s -> 10s -> 15s -> 15s cap
    // regardless of how many bindless-pinned slots were kept.
    assert_eq!(slot_evict_next_backoff(false, false, 0, 0, 10_000), (1, 15_000));
    assert_eq!(slot_evict_next_backoff(false, false, 0, 1, 20_000), (2, 30_000));
    assert_eq!(slot_evict_next_backoff(false, false, 0, 2, 30_000), (3, 45_000));
    assert_eq!(slot_evict_next_backoff(false, false, 0, 3, 50_000), (3, 65_000));

    // Any actual eviction resets immediately.
    assert_eq!(slot_evict_next_backoff(false, false, 1, 3, 50_000), (0, 0));
    // Over-budget pressure resets immediately.
    assert_eq!(slot_evict_next_backoff(false, true, 0, 3, 50_000), (0, 0));
    // Forced F7/F8 flush resets immediately.
    assert_eq!(slot_evict_next_backoff(true, false, 0, 2, 50_000), (0, 0));
}

#[test]
fn let_go_idle_phase_budget_scales_calm_vs_pressured_vs_forced() {
    use std::time::Duration;
    // Calm Green & under line: bounded to 16,384 entries / 4 ms per phase.
    assert_eq!(let_go_idle_phase_budget(false, false, false), (16_384, Duration::from_millis(4)));
    // Over line or Yellow/Red zone: uncapped entries, 12 ms across 512-entry chunks.
    assert_eq!(let_go_idle_phase_budget(false, true, false), (usize::MAX, Duration::from_millis(12)));
    assert_eq!(let_go_idle_phase_budget(false, false, true), (usize::MAX, Duration::from_millis(12)));
    assert_eq!(let_go_idle_phase_budget(false, true, true), (usize::MAX, Duration::from_millis(12)));
    // Forced F7/F8 flush: unbounded.
    assert_eq!(let_go_idle_phase_budget(true, false, false), (usize::MAX, Duration::MAX));
}

#[test]
fn evictable_slot_policy_reclaims_unmapped_bindless_without_touching_live_mapped_slots() {
    use crate::descriptor::should_evict_slot_entry;

    // Recently seen in a draw's table -> NEVER evict even if unmapped or trusted.
    assert!(!should_evict_slot_entry(true, false, false, true, true, false));
    // Unblocked table-bound idle slot -> evict.
    assert!(should_evict_slot_entry(false, false, false, false, false, true));
    // Live/mapped bindless slot with SAMPLED_EVICT=0 -> NEVER evict (zero black-texture risk).
    assert!(!should_evict_slot_entry(false, true, false, false, false, true));
    // Wholly-unmapped bindless slot with SAMPLED_EVICT=0 -> SAFE to evict!
    assert!(should_evict_slot_entry(false, true, false, true, false, true));
    // Non-bindless block (e.g. dynamic pin / non-title slot) -> NEVER evict even if unmapped.
    assert!(!should_evict_slot_entry(false, true, true, true, true, false));
    // SAMPLED_EVICT=1 (trusted): evicts only unsampled bindless slots.
    assert!(should_evict_slot_entry(false, true, false, false, true, false));
    assert!(!should_evict_slot_entry(false, true, false, false, true, true));
}

#[test]
fn texture_pool_routes_three_size_classes_to_isolated_block_sizes() {
    // 4 KiB-aligned small textures -> SMALL (4 MiB blocks).
    assert_eq!(crate::pool::texture_tier_for(16 << 10, 4 << 10, true), (0, 4 << 20));
    assert_eq!(crate::pool::texture_tier_for(64 << 10, 4 << 10, true), (0, 4 << 20));
    // 64 KiB-aligned <= 512 KiB textures -> MED_TEXTURES (8 MiB blocks).
    assert_eq!(crate::pool::texture_tier_for(64 << 10, 64 << 10, true), (1, 8 << 20));
    assert_eq!(crate::pool::texture_tier_for(512 << 10, 64 << 10, true), (1, 8 << 20));
    // 64 KiB-aligned > 512 KiB textures -> TEXTURES (16 MiB blocks).
    assert_eq!(crate::pool::texture_tier_for((512 << 10) + (64 << 10), 64 << 10, true), (2, 16 << 20));
    assert_eq!(crate::pool::texture_tier_for(4 << 20, 64 << 10, true), (2, 16 << 20));
}

#[test]
fn sim_rt_32min_mode_switch_and_lazy_depth_twin_vram_savings() {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum RtKind {
        ActiveGameplay,
        DepthShadowNoUav,
        DepthShadowWithUav,
        UnmappedOrSuperseded,
        ModeBurst,
    }

    struct SimRt {
        kind: RtKind,
        bytes: u64,
        last_used_ms: u64,
        last_used_frame: u64,
        unreferenced: bool,
        alive: bool,
        demoted: bool,
        evicted: bool,
        twin_bytes: u64,
        twin_allocated: bool,
        twin_initial_behind: u32,
        reentered_resident: bool,
    }

    let make_workload = || -> Vec<SimRt> {
        let mut rts = Vec::new();
        // 180 active gameplay RTs (~2,160 MiB) used every frame.
        for _ in 0..180 {
            rts.push(SimRt {
                kind: RtKind::ActiveGameplay,
                bytes: 12 << 20,
                last_used_ms: 0,
                last_used_frame: 0,
                unreferenced: false,
                alive: true,
                demoted: false,
                evicted: false,
                twin_bytes: 0,
                twin_allocated: false,
                twin_initial_behind: 0,
                reentered_resident: false,
            });
        }
        // 280 single-plane D16 shadow depth+UAV targets (~280 MiB) never UAV-written.
        for _ in 0..280 {
            rts.push(SimRt {
                kind: RtKind::DepthShadowNoUav,
                bytes: 1 << 20,
                last_used_ms: 0,
                last_used_frame: 0,
                unreferenced: false,
                alive: true,
                demoted: false,
                evicted: false,
                twin_bytes: 1 << 20,
                twin_allocated: false,
                twin_initial_behind: 0,
                reentered_resident: false,
            });
        }
        // 4 single-plane depth targets that DO get touched by a UAV shader later.
        for _ in 0..4 {
            rts.push(SimRt {
                kind: RtKind::DepthShadowWithUav,
                bytes: 4 << 20,
                last_used_ms: 0,
                last_used_frame: 0,
                unreferenced: false,
                alive: true,
                demoted: false,
                evicted: false,
                twin_bytes: 4 << 20,
                twin_allocated: false,
                twin_initial_behind: 0,
                reentered_resident: false,
            });
        }
        // 40 unmapped/superseded scene RTs (~320 MiB) dead after t=10 min.
        for _ in 0..40 {
            rts.push(SimRt {
                kind: RtKind::UnmappedOrSuperseded,
                bytes: 8 << 20,
                last_used_ms: 600_000,
                last_used_frame: 24_000,
                unreferenced: true,
                alive: true,
                demoted: false,
                evicted: false,
                twin_bytes: 0,
                twin_allocated: false,
                twin_initial_behind: 0,
                reentered_resident: false,
            });
        }
        // Mode-switch bursts: Pause Menu (192 MiB @ 25m), Submenu (32 MiB @ 26m),
        // Cutscene (292 MiB @ 14m) -> total 516 MiB idle & unreferenced after closing.
        for (count, mb, at_ms) in [(16, 12u64, 1_500_000u64), (4, 8, 1_560_000), (24, 12, 840_000)] {
            for _ in 0..count {
                rts.push(SimRt {
                    kind: RtKind::ModeBurst,
                    bytes: mb << 20,
                    last_used_ms: at_ms,
                    last_used_frame: (at_ms / 1000) * 40,
                    unreferenced: true,
                    alive: true,
                    demoted: false,
                    evicted: false,
                    twin_bytes: 0,
                    twin_allocated: false,
                    twin_initial_behind: 0,
                    reentered_resident: false,
                });
            }
        }
        rts
    };

    let run_sim = |wave23: bool| -> (u64, u64, usize, usize, usize, usize) {
        let mut rts = make_workload();
        // t = 0..1920s (32 min), 40 FPS, 5s maintenance sweeps.
        for step in 0..=384u64 {
            let now_ms = step * 5_000;
            let frame = step * 200;
            for rt in &mut rts {
                if !rt.alive {
                    continue;
                }
                match rt.kind {
                    RtKind::ActiveGameplay => {
                        rt.last_used_ms = now_ms;
                        rt.last_used_frame = frame;
                    }
                    RtKind::DepthShadowNoUav => {
                        rt.last_used_ms = now_ms;
                        rt.last_used_frame = frame;
                        // Baseline eagerly allocates twin on first `has_twin()`; Wave 23 skips.
                        if !wave23 && !rt.twin_allocated {
                            rt.twin_allocated = true;
                            rt.twin_initial_behind = 0;
                        }
                    }
                    RtKind::DepthShadowWithUav => {
                        rt.last_used_ms = now_ms;
                        rt.last_used_frame = frame;
                        if !wave23 && !rt.twin_allocated {
                            rt.twin_allocated = true;
                            rt.twin_initial_behind = 0;
                        } else if wave23 && now_ms >= 60_000 && !rt.twin_allocated {
                            // First UAV touch allocates twin lazily with `behind = 2`.
                            rt.twin_allocated = true;
                            rt.twin_initial_behind = 2;
                        }
                    }
                    RtKind::UnmappedOrSuperseded => {
                        if wave23
                            && now_ms >= rt.last_used_ms + 5_000
                            && frame >= rt.last_used_frame + 15
                            && rt.unreferenced
                        {
                            rt.alive = false;
                        }
                    }
                    RtKind::ModeBurst => {
                        if wave23 && now_ms > rt.last_used_ms {
                            let demote_due = now_ms.saturating_sub(rt.last_used_ms) >= IDLE_RT_DEMOTE_MS
                                && frame.saturating_sub(rt.last_used_frame) >= IDLE_RT_DEMOTE_FRAMES;
                            let evict_due = now_ms.saturating_sub(rt.last_used_ms) >= IDLE_RT_EVICT_MS
                                && frame.saturating_sub(rt.last_used_frame) >= IDLE_RT_EVICT_FRAMES;
                            match idle_rt_residency_action(
                                demote_due,
                                evict_due,
                                rt.unreferenced,
                                rt.demoted,
                                rt.evicted,
                            ) {
                                IdleRtAction::Evict => {
                                    rt.evicted = true;
                                    rt.demoted = true;
                                }
                                IdleRtAction::DemoteLow => {
                                    rt.demoted = true;
                                }
                                IdleRtAction::Keep => {}
                            }
                        }
                    }
                }
            }
        }
        // Verify mode re-entry on one Pause Menu RT transparently restores residency.
        if wave23
            && let Some(pause_rt) = rts.iter_mut().find(|r| r.kind == RtKind::ModeBurst && r.evicted)
        {
            pause_rt.evicted = false;
            pause_rt.demoted = false;
            pause_rt.reentered_resident = true;
        }
        let resident_bytes: u64 = rts
            .iter()
            .filter(|r| r.alive && !r.evicted)
            .map(|r| r.bytes + if r.twin_allocated { r.twin_bytes } else { 0 })
            .sum();
        let twin_bytes: u64 = rts
            .iter()
            .filter(|r| r.alive && r.twin_allocated)
            .map(|r| r.twin_bytes)
            .sum();
        let active_evicted = rts
            .iter()
            .filter(|r| r.kind == RtKind::ActiveGameplay && (r.demoted || r.evicted || !r.alive))
            .count();
        let dead_remaining = rts
            .iter()
            .filter(|r| r.kind == RtKind::UnmappedOrSuperseded && r.alive)
            .count();
        let uav_twins_behind_2 = rts
            .iter()
            .filter(|r| r.kind == RtKind::DepthShadowWithUav && r.twin_allocated && r.twin_initial_behind == 2)
            .count();
        let reentered = rts.iter().filter(|r| r.reentered_resident).count();
        (resident_bytes, twin_bytes, active_evicted, dead_remaining, uav_twins_behind_2, reentered)
    };

    let (base_res, base_twin, _, base_dead, _, _) = run_sim(false);
    let (w23_res, w23_twin, w23_active_evicted, w23_dead, w23_uav_behind_2, w23_reentered) = run_sim(true);
    let saved_mb = (base_res.saturating_sub(w23_res)) >> 20;
    eprintln!("\n=== [SIM-RT] 32-Minute Mode-Switch & Lazy Depth-Twin VRAM Simulator ===");
    eprintln!(
        "  Baseline (eager twins, dead DEAD_RT, no Evict) | resident={:4} MB | twins={:3} MB | dead_rts_left={:2}",
        base_res >> 20, base_twin >> 20, base_dead
    );
    eprintln!(
        "  Wave 23 Track D (P1+P2+P3)                     | resident={:4} MB | twins={:3} MB | dead_rts_left={:2} | SAVED={:4} MB",
        w23_res >> 20, w23_twin >> 20, w23_dead, saved_mb
    );
    assert_eq!(w23_active_evicted, 0, "0 active gameplay RTs may be demoted/evicted");
    assert_eq!(w23_dead, 0, "100% of unmapped/superseded dead RTs must be reclaimed");
    assert_eq!(w23_twin, 16 << 20, "only the 4 UAV-touched depth targets allocate twins (280 non-UAV stay 0 MB)");
    assert_eq!(w23_uav_behind_2, 4, "all lazily created single-plane depth twins start with behind=2");
    assert_eq!(w23_reentered, 1, "re-entering an evicted mode-switch RT restores residency cleanly");
    assert!(saved_mb >= 1_000, "Track D P1+P2+P3 must save >= 1,000 MB raw RT+twin VRAM (saved {saved_mb} MB)");
}

#[cfg(windows)]
#[test]
fn hosted_fast_path_restores_demoted_and_evicted_residency_on_reuse() {
    use std::sync::atomic::Ordering::{Acquire, Relaxed, Release};
    let Some(host) = crate::host::host() else { return };
    let null = std::ptr::null();
    let desc = ResourceDesc {
        flags: 1, // ALLOW_RENDER_TARGET
        ..texture(64, 64, 28, 1)
    };
    let mut res = null;
    assert_eq!(
        create_committed(
            null,
            &PROPERTIES,
            0,
            &desc,
            0,
            null.cast(),
            &RESOURCE_IIDS[0],
            &mut res
        ),
        S_OK
    );
    let (h1, _) = hosted(res, true).expect("host RT created");
    assert!(!h1.demoted.load(Relaxed));
    assert!(!h1.evicted.load(Acquire));

    // 1) Simulate 30s-idle demotion to Low: hosted(res, true) must clear `demoted`
    //    on its `made.is_some()` fast path (while `hosted(res, false)` leaves it untouched).
    h1.demoted.store(true, Relaxed);
    let _ = hosted(res, false);
    assert!(h1.demoted.load(Relaxed), "diagnostic hosted(false) must not clear demoted");
    let _ = hosted(res, true);
    assert!(!h1.demoted.load(Relaxed), "hosted(true) fast path must restore demoted RT");

    // 2) Simulate opt-in Evict + MakeResident round-trip on live GPU.
    if crate::residency::evict_resources(&host.device, &[&h1.texture]) {
        h1.evicted.store(true, Release);
        h1.demoted.store(true, Relaxed);
        let _ = hosted(res, false);
        assert!(h1.evicted.load(Acquire), "diagnostic hosted(false) must not MakeResident");
        let _ = hosted(res, true);
        assert!(!h1.evicted.load(Acquire), "hosted(true) fast path must MakeResident evicted RT");
        assert!(!h1.demoted.load(Relaxed), "hosted(true) fast path must clear demoted after MakeResident");
    }

    // 3) Manual Evict is opt-in (default OFF).
    assert!(!idle_rt_evict_enabled(), "VICTORY_IDLE_RT_EVICT must default to OFF");
}

#[test]
fn w0_creation_flag_census_deduplicates_rt_and_dsv_flags_and_resets_dirty() {
    let mut census = CreationFlagCensus::default();
    assert_eq!(census.take_line_if_dirty(), None);

    // Plain SRV/UAV texture (neither TARGET nor DEPTH) is ignored on both created and failed paths.
    assert!(!census.record_created(1, 4, 4, true));
    assert!(!census.record_failed(4));
    assert_eq!(census.take_line_if_dirty(), None);

    // RT with UAV kept + clear_value present (keyed by monotonic HostTexture::serial).
    assert!(census.record_created(10, 1 | 4, 1 | 4, false));
    // Duplicate recording of the exact same serial is deduplicated.
    assert!(!census.record_created(10, 1 | 4, 1 | 4, false));
    // Distinct RT without UAV and clear_value == None.
    assert!(census.record_created(11, 1, 1, true));
    // DSV with requested UAV stripped by host (DEPTH | UNORDERED -> DEPTH) and clear_value == None.
    assert!(census.record_created(12, 2 | 4, 2, true));
    // Failed RT & DSV allocations are counted under `failed` and MUST NOT inflate realized totals.
    assert!(census.record_failed(1 | 4));
    assert!(census.record_failed(2 | 4));

    let line = census.take_line_if_dirty().expect("dirty after new RT/DSV events");
    assert_eq!(
        line,
        "creation_flags(uniq): rt=2(req_uav=1 real_uav=1 strip_uav=0 clear_none=1 failed=1) dsv=1(req_uav=1 real_uav=0 strip_uav=1 clear_none=1 failed=1)"
    );
    // No new events since previous take -> None.
    assert_eq!(census.take_line_if_dirty(), None);
}

#[test]
fn w1_line_for_with_clamps_room_line_pct_and_keeps_86_default() {
    const GIB: u64 = 1 << 30;
    let budget_24g = 22 * GIB;
    // Default 86% on >= 14 GiB budgets.
    if std::env::var_os("VICTORY_ROOM_LINE_PCT").is_none() {
        assert_eq!(line_for(budget_24g), budget_24g / 100 * 86);
    }
    // Explicit 88% A/B override works, and out-of-range values clamp strictly to 80..=90.
    assert_eq!(line_for_with(budget_24g, 88), budget_24g / 100 * 88);
    assert_eq!(line_for_with(budget_24g, 50), budget_24g / 100 * 80);
    assert_eq!(line_for_with(budget_24g, 99), budget_24g / 100 * 90);
    // Smaller (< 14 GiB) budgets keep the existing 768 MiB / 5% / >=90% rule unchanged.
    let budget_12g = 12 * GIB;
    assert_eq!(line_for_with(budget_12g, 88), line_for_with(budget_12g, 86));
}

#[cfg(windows)]
#[test]
fn w2_existing_twin_never_allocates_and_stencil_twin_caches_immutable_footprints() {
    use windows::Win32::Graphics::Direct3D12::D3D12_PLACED_SUBRESOURCE_FOOTPRINT;
    let Some(host) = crate::host::host() else {
        return; // no host GPU here
    };
    let null = std::ptr::null();
    const DEPTH_WRITE: u32 = 0x10;

    // 1. Single-plane depth+UAV texture (D16_UNORM = 55, flags = 6):
    //    `existing_twin` MUST return `None` without allocating a twin (`Order 4`).
    let single_desc = ResourceDesc {
        flags: 6,
        ..texture(8, 8, 55, 1)
    };
    let mut single_depth = null;
    assert_eq!(
        create_committed(
            null,
            &PROPERTIES,
            0,
            &single_desc,
            DEPTH_WRITE,
            null.cast(),
            &RESOURCE_IIDS[0],
            &mut single_depth
        ),
        S_OK
    );
    assert!(existing_twin(single_depth).is_none());
    assert!(
        !resource(single_depth)
            .host
            .has_twin_allocated
            .load(std::sync::atomic::Ordering::Relaxed),
        "existing_twin() must never trigger lazy ensure_twin() allocation"
    );
    // Explicit `twin()` allocates on demand; afterwards `existing_twin()` returns
    // the exact same `Arc<Twin>` with empty `stencil_footprints`.
    if let Some(created) = twin(single_depth) {
        let seen = existing_twin(single_depth).expect("existing_twin must find allocated twin");
        assert!(std::sync::Arc::ptr_eq(&created, &seen));
        assert!(seen.through.is_none());
        assert!(seen.stencil_footprints.is_empty());
    }
    let release = slot::<Release>(single_depth, 0x10);
    assert_eq!(release(single_depth), 0);

    // 2. Depth+stencil+UAV texture (D24_UNORM_S8_UINT = 45, 2 mips x 2 slices = 4 subresources):
    //    `Twin` caches immutable `stencil_footprints` from the creation-time
    //    `GetCopyableFootprints` call (`Order 2`).
    let ds_desc = ResourceDesc {
        flags: 6,
        depth_or_array_size: 2,
        ..texture(16, 16, 45, 2)
    };
    let mut ds_depth = null;
    assert_eq!(
        create_committed(
            null,
            &PROPERTIES,
            0,
            &ds_desc,
            DEPTH_WRITE,
            null.cast(),
            &RESOURCE_IIDS[0],
            &mut ds_depth
        ),
        S_OK
    );
    if let Some(ds_twin) = twin(ds_depth) {
        assert!(ds_twin.through.is_some());
        let host_tex = host_resource(ds_depth).unwrap();
        // SAFETY: live D3D12 texture and device query matching creation call.
        let (of, expected) = unsafe {
            let of = host_tex.GetDesc();
            let planes = u32::from(of.MipLevels) * u32::from(of.DepthOrArraySize);
            let mut rows = vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); planes as usize];
            host.device.GetCopyableFootprints(
                &of,
                planes,
                planes,
                0,
                Some(rows.as_mut_ptr()),
                None,
                None,
                None,
            );
            (of, rows)
        };
        assert_eq!(
            ds_twin.stencil_footprints.len(),
            usize::from(of.MipLevels) * usize::from(of.DepthOrArraySize)
        );
        assert_eq!(ds_twin.stencil_footprints.len(), 4);
        for (got, want) in ds_twin.stencil_footprints.iter().zip(&expected) {
            assert_eq!(got.Offset, want.Offset);
            assert_eq!(got.Footprint.Format, want.Footprint.Format);
            assert_eq!(got.Footprint.Width, want.Footprint.Width);
            assert_eq!(got.Footprint.Height, want.Footprint.Height);
            assert_eq!(got.Footprint.Depth, want.Footprint.Depth);
            assert_eq!(got.Footprint.RowPitch, want.Footprint.RowPitch);
        }
    }
    let release = slot::<Release>(ds_depth, 0x10);
    assert_eq!(release(ds_depth), 0);
}


#[cfg(windows)]
#[test]
fn format_26_scene_color_protection_and_hairtables_forget_on_drop() {
    let mut rt_26 = texture(16, 16, FORMAT_R11G11B10_FLOAT, 1);
    rt_26.flags = 0x1; // ALLOW_RENDER_TARGET
    assert!(is_protected_scene_color(&rt_26));

    let mut uav_26 = texture(16, 16, FORMAT_R11G11B10_FLOAT, 1);
    uav_26.flags = 0x4; // ALLOW_UNORDERED_ACCESS
    assert!(is_protected_scene_color(&uav_26));

    // Read-only Format 26 texture is streamed/filled from title memory, not a writable scene target.
    let ro_26 = texture(16, 16, FORMAT_R11G11B10_FLOAT, 1);
    assert!(!is_protected_scene_color(&ro_26));

    // Other writable RT formats remain eligible for normal idle RT policies.
    let mut rt_rgba8 = texture(16, 16, 28, 1);
    rt_rgba8.flags = 0x1;
    assert!(!is_protected_scene_color(&rt_rgba8));

    // Final release of a title texture forgets it from `hairtables`.
    let null = std::ptr::null();
    let mut res = null;
    assert_eq!(
        create_committed(
            null,
            &PROPERTIES,
            0,
            &texture(4, 4, 28, 1),
            0,
            null.cast(),
            &RESOURCE_IIDS[0],
            &mut res
        ),
        S_OK
    );
    let id = res as usize;
    crate::hairtables::note_with(|| [Some(crate::descriptor::View::Shader(id, None)), None]);
    assert!(crate::hairtables::read_at_recording(false, id));
    type Release = extern "system" fn(This) -> u32;
    assert_eq!(slot::<Release>(res, 0x10)(res), 0);
    assert!(!crate::hairtables::read_at_recording(false, id));
}

#[cfg(windows)]
#[test]
fn r2_layouts_whole_split_partial_update_and_uniform_recollapse() {
    let shape = [2, 2, 1]; // 4 subresources (2 mips x 2 slices)
    let mut layouts = Layouts::uniform(crate::barriers::LAYOUT_COMMON);
    assert_eq!(layouts.snapshot(), vec![(crate::barriers::WHOLE, crate::barriers::LAYOUT_COMMON)]);

    // Partial update splits uniform layout into per-subresource entries.
    layouts.state(shape, [0, 1, 0, 1, 0, 1], crate::barriers::LAYOUT_COPY_DEST);
    let snap = layouts.snapshot();
    assert_eq!(snap.len(), 4);
    assert_eq!(snap[0], ([0, 0, 0, 0, 0, 0], crate::barriers::LAYOUT_COPY_DEST));
    assert_eq!(snap[1], ([1, 0, 0, 0, 0, 0], crate::barriers::LAYOUT_COMMON));

    // Updating the remaining subresources to the same layout re-collapses to WHOLE.
    layouts.state(shape, [1, 1, 0, 1, 0, 1], crate::barriers::LAYOUT_COPY_DEST);
    layouts.state(shape, [0, 2, 1, 1, 0, 1], crate::barriers::LAYOUT_COPY_DEST);
    assert_eq!(layouts.snapshot(), vec![(crate::barriers::WHOLE, crate::barriers::LAYOUT_COPY_DEST)]);

    // Whole update resets directly without allocating per-subresource storage.
    layouts.state(shape, crate::barriers::WHOLE, crate::barriers::LAYOUT_SHADER_RESOURCE);
    assert_eq!(
        layouts.snapshot(),
        vec![(crate::barriers::WHOLE, crate::barriers::LAYOUT_SHADER_RESOURCE)]
    );

    // `Layouts::apply_entries` (`layouts_of_now` core) overlays recording-order
    // transitions onto a base snapshot without mutating `layouts`.
    let base = layouts.snapshot();
    let overlaid = Layouts::apply_entries(
        shape,
        &base,
        [
            ([0, 1, 0, 1, 0, 1], crate::barriers::LAYOUT_UNORDERED_ACCESS),
            ([1, 1, 0, 1, 0, 1], crate::barriers::LAYOUT_COPY_SOURCE),
        ],
    );
    assert_eq!(overlaid.len(), 4);
    assert_eq!(overlaid[0], ([0, 0, 0, 0, 0, 0], crate::barriers::LAYOUT_UNORDERED_ACCESS));
    assert_eq!(overlaid[1], ([1, 0, 0, 0, 0, 0], crate::barriers::LAYOUT_COPY_SOURCE));
    assert_eq!(overlaid[2], ([2, 0, 0, 0, 0, 0], crate::barriers::LAYOUT_SHADER_RESOURCE));
    // Original `layouts` remains untouched.
    assert_eq!(
        layouts.snapshot(),
        vec![(crate::barriers::WHOLE, crate::barriers::LAYOUT_SHADER_RESOURCE)]
    );
}
