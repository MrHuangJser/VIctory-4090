use super::*;

fn rr(size: u64, offset: u64, len: u64) -> (Option<(u64, u32)>, Option<Cut>) {
    let (range, cut) = raw_range(size, offset, len);
    (range.map(|v| (v.first, v.elements)), cut)
}

fn range(size: u64, offset: u64, len: u64) -> Option<(u64, u32)> {
    rr(size, offset, len).0
}

/// The table of the first review, plus the counterexample it found: 100
/// bytes of buffer, an offset of 112 — the clamp this replaced viewed bytes
/// 96 to 99, which the request had asked nothing about.
#[test]
fn the_range_stays_inside_the_buffer() {
    assert_eq!(range(1024, 0, 256), Some((0, 64)));
    assert_eq!(range(1024, 768, 512), Some((192, 64)));
    assert_eq!(range(1024, 1024, 16), None, "a start at the end");
    assert_eq!(range(1024, 1040, 16), None, "a start past the end");
    assert_eq!(range(100, 112, 16), None, "no intersection: never the tail");
    assert_eq!(range(100, 96, 16), Some((24, 1)), "the last dword");
    assert_eq!(range(100, 96, 4), Some((24, 1)));
    assert_eq!(range(0, 0, 16), None, "an empty buffer");
    assert_eq!(range(3, 0, 16), None, "no whole dword");
    assert_eq!(range(1024, 0, 0), Some((0, 1)), "the floor of one element stands");
    assert_eq!(range(1024, 0, 1), Some((0, 1)), "as does a length under a dword");
    assert_eq!(range(1024, 3, 16), None, "not on 16 bytes");
    assert_eq!(range(1024, u64::MAX, 16), None, "no wrap, no clamp back");
    assert_eq!(range(1024, 0, u64::MAX), Some((0, 256)), "the length is cut");
}

/// Why a request was refused or cut, which is what the counters report.
#[test]
fn the_cause_is_the_one_the_counters_would_report() {
    assert_eq!(rr(100, 112, 16), (None, Some(Cut::Past)));
    assert_eq!(rr(1024, 3, 16), (None, Some(Cut::Unaligned)));
    assert_eq!(rr(1024, 0, 0), (Some((0, 1)), Some(Cut::Short)));
    assert_eq!(rr(1024, 768, 512), (Some((192, 64)), Some(Cut::Length)));
    // Nothing cut, nothing refused: no counter is touched at all.
    assert_eq!(rr(1024, 0, 256), (Some((0, 64)), None));
    assert_eq!(rr(1024, 0, 1020), (Some((0, 255)), None), "255 of 256 dwords");
}

/// `FirstElement` is 64-bit: a start past the 32-bit element index is kept
/// as it is, not narrowed to `u32::MAX`.
#[test]
fn a_start_past_32_bits_is_kept() {
    let size = 1u64 << 40;
    let offset = (u64::from(u32::MAX) + 10) * 16;
    let range = range(size, offset, 64).expect("inside the buffer");
    assert_eq!(range.0, offset / 4);
    assert!(range.0 > u64::from(u32::MAX));
    assert_eq!(range.1, 16);
}

/// `NumElements` is 32-bit: the length alone is cut at `u32::MAX`.
#[test]
fn the_length_is_cut_at_32_bits() {
    let size = 1u64 << 40;
    assert_eq!(range(size, 0, u64::MAX), Some((0, u32::MAX)));
}

/// An aligned start far past a buffer is still refused: alignment is not a
/// reason to accept a request, and the check is not reached by the
/// unaligned case first.
#[test]
fn an_aligned_start_past_the_buffer_is_refused() {
    let size = 1u64 << 40;
    assert_eq!(rr(size, 1u64 << 60, 64), (None, Some(Cut::Past)));
    assert_eq!(rr(size, size, 64), (None, Some(Cut::Past)));
    assert_eq!(rr(size, size - 16, 64), (Some((size / 4 - 4, 4)), Some(Cut::Length)));
}

/// Every accepted range holds the four things the patch promises, and no
/// request that the input rules allow is turned away for no reason.
#[test]
fn accepted_ranges_hold_their_invariant() {
    let sizes = [0u64, 1, 3, 4, 100, 1024, 4096, 1 << 30];
    let offsets = [0u64, 4, 16, 48, 96, 112, 1024, 1040, 4096, u64::MAX];
    let lens = [0u64, 1, 3, 4, 16, 512, 1 << 20, u64::MAX];
    for size in sizes {
        for offset in offsets {
            for len in lens {
                let (range, _) = raw_range(size, offset, len);
                let aligned = offset.is_multiple_of(16);
                let inside = offset / 4 < size / 4;
                match range {
                    Some(range) => {
                        assert!(range.elements > 0, "{size} {offset} {len}");
                        assert_eq!(
                            range.first,
                            offset / 4,
                            "{size} {offset} {len}: the start moved"
                        );
                        assert_eq!(range.first % 4, 0, "a raw view starts on 16 bytes");
                        assert!(
                            range.first + u64::from(range.elements) <= size / 4,
                            "{size} {offset} {len}: {} + {} past the buffer",
                            range.first,
                            range.elements
                        );
                    }
                    None => assert!(
                        !(aligned && inside),
                        "{size} {offset} {len}: refused though the rules allow it"
                    ),
                }
            }
        }
    }
}

/// A view of a host copy that begins at a later level shows the same
/// levels of it.
#[test]
fn views_count_from_the_first_level_of_the_host_copy() {
    let view = |first, levels, clamp| {
        let mut desc = srv_desc(&[98, 4, 5768, 0, first, levels, 0, 0, 0, 0]);
        desc.Anonymous.Texture2D.ResourceMinLODClamp = clamp;
        from_base(&mut desc, 3);
        // SAFETY: the member its dimension says.
        let t = unsafe { desc.Anonymous.Texture2D };
        (t.MostDetailedMip, t.MipLevels, t.ResourceMinLODClamp)
    };
    assert_eq!(view(3, 4, 0.0), (0, 4, 0.0));
    assert_eq!(view(5, u32::MAX, 5.5), (2, u32::MAX, 2.5));
    // (Two levels the copy has not.)
    assert_eq!(view(1, 4, 0.0), (0, 2, 0.0));
}

/// 2D textures and arrays have a neutral stand-in, others a null view.
#[test]
fn a_texture_not_there_yet_has_a_neutral_stand_in() {
    let Some(host) = host() else { return };
    // SAFETY: plain heap creation and queries.
    unsafe {
        let heap: ID3D12DescriptorHeap = host
            .device
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: 1,
                ..Default::default()
            })
            .unwrap();
        let at = heap.GetCPUDescriptorHandleForHeapStart();
        let view = |dimension| View::Shader(0, Some([98, dimension, 5768, 0, 0, 1, 0, 1, 0, 0]));
        assert!(neutral_for(&view(4), at).is_some());
        assert!(neutral_for(&view(5), at).is_some());
        assert!(neutral_for(&view(9), at).is_none());
        assert!(neutral_for(&view(8), at).is_none());
        assert!(host.device.GetDeviceRemovedReason().is_ok());
    }
}

/// Memory past the levels a slot's view shows is not its texture's.
#[test]
fn a_view_of_smaller_levels_is_not_told_of_memory_past_them() {
    let mut spans = Spans::default();
    spans.note(1, 0x10000, 0x50000, true);
    spans.shows(1, 3, 0x12000);
    spans.note(2, 0x10000, 0x50000, true);
    spans.shows(2, 0, 0x50000);
    assert_eq!(spans.slots_holding(0x11000, 0x11800), vec![1, 2]);
    assert_eq!(spans.slots_holding(0x20000, 0x21000), vec![2]);
    assert_eq!(spans.slots_in(0x20000, 0x21000), vec![2]);
    spans.forget(2);
    assert!(spans.slots_in(0x20000, 0x21000).is_empty());
    assert_eq!(spans.slots_in(0x0, 0x10001), vec![1]);
}

/// A texture filled with less than was mapped is looked at again, but
/// not for ever: memory that is shown and cannot be read ends it, and a
/// filling that got everything starts the count anew.
#[test]
fn a_short_filling_is_looked_at_again_a_few_times() {
    // An address no other test names.
    let start = 0x7fee_1234_0000u64;
    let pending = || super::SHORT.lock().unwrap().0.remove(&start);
    for _ in 0..super::SHORT_IN_A_ROW {
        super::read_short(start);
        assert!(pending());
    }
    super::read_short(start);
    assert!(!pending());
    super::read_all(start);
    super::read_short(start);
    assert!(pending());
    super::read_all(start);
}

/// A null texture UAV keeps the title's dimension (3D for the world's
/// wind field), and is 2D when the title names none.
#[test]
fn null_uavs_keep_the_titles_dimension() {
    let d = null_uav_desc(Some(8));
    assert_eq!(d.ViewDimension, D3D12_UAV_DIMENSION_TEXTURE3D);
    // SAFETY: the member the dimension names.
    assert_eq!(unsafe { d.Anonymous.Texture3D.WSize }, u32::MAX);
    let d = null_uav_desc(Some(5));
    assert_eq!(d.ViewDimension, D3D12_UAV_DIMENSION_TEXTURE2DARRAY);
    // SAFETY: the member the dimension names.
    assert_eq!(unsafe { d.Anonymous.Texture2DArray.ArraySize }, 1);
    let dimension = |d| null_uav_desc(d).ViewDimension;
    assert_eq!(dimension(Some(2)), D3D12_UAV_DIMENSION_TEXTURE1D);
    assert_eq!(dimension(Some(4)), D3D12_UAV_DIMENSION_TEXTURE2D);
    assert_eq!(dimension(None), D3D12_UAV_DIMENSION_TEXTURE2D);
    // Multisampled UAVs need a cap; they stay 2D.
    assert_eq!(dimension(Some(6)), D3D12_UAV_DIMENSION_TEXTURE2D);
}

/// What the texture code asks of the spans (levels on demand): where
/// the next texture starts inside a span, the lowest level a view of a
/// texture shows, and a texture's slots.
#[test]
fn spans_say_the_next_start_and_the_lowest_level_viewed() {
    let mut spans = Spans::default();
    // A 512x512 texture of 0x56000 bytes viewed from levels 3 and 1,
    // and the next one 0x6000 after it (run 188).
    spans.note(1, 0x1_0000, 0x1_0000 + 0x5_6000, true);
    spans.shows(1, 3, u64::MAX);
    spans.note(2, 0x1_0000, 0x1_0000 + 0x5_6000, true);
    spans.shows(2, 1, u64::MAX);
    spans.note(3, 0x1_6000, 0x1_6000 + 0x5_6000, true);
    assert_eq!(spans.next_start(0x1_0000, 0x1_0000 + 0x5_6000), Some(0x1_6000));
    assert_eq!(spans.next_start(0x1_6000, 0x1_6000 + 0x5_6000), None);
    assert_eq!(spans.first_viewed(0x1_0000), Some(1));
    assert_eq!(spans.first_viewed(0x1_6000), None);
    assert_eq!(spans.slots_at(0x1_0000), vec![1, 2]);
    // The view from level 1 goes: the texture is viewed from level 3.
    spans.forget(2);
    assert_eq!(spans.first_viewed(0x1_0000), Some(3));
}

/// Views of one placed texture are told from views of others by the
/// address and the resource description, not by what they show.
#[test]
fn views_of_one_placed_texture_are_told_by_address_and_description() {
    let texture = [3, 0, 0, 0, 512, 0, 512, 0x8_0001, 98, 1, 0, 0x105, 0, 0];
    let view = |resource: [u32; 14], first_mip: u32, address: u32| {
        let mut desc = [0u32; 16];
        (desc[0], desc[1], desc[4], desc[5], desc[10], desc[11]) = (98, 4, first_mip, 8 - first_mip, address, 0xb);
        View::Placed(false, resource, desc)
    };
    let low = view(texture, 3, 0x1000_0000);
    // more mips of the same texture
    assert!(same_placed_texture(&low, &view(texture, 0, 0x1000_0000)));
    // another address, another description, a buffer, an unordered view
    assert!(!same_placed_texture(&low, &view(texture, 3, 0x2000_0000)));
    let mut wider = texture;
    wider[4] = 1024;
    assert!(!same_placed_texture(&low, &view(wider, 3, 0x1000_0000)));
    let mut buffer = texture;
    buffer[0] = 1;
    assert!(!same_placed_texture(&view(buffer, 3, 0x1000_0000), &view(buffer, 3, 0x1000_0000)));
    let View::Placed(_, resource, desc) = low.clone() else { unreachable!() };
    assert!(!same_placed_texture(&low, &View::Placed(true, resource, desc)));
    assert!(!same_placed_texture(&low, &View::Shader(0, None)));
}

#[test]
fn structure_views_report_their_location_as_view_address() {
    const STRUCTURE: u32 = 11;
    let location = 0x0000_0007_8000_1200u64;
    let mut srv = [0u32; 10];
    srv[1] = STRUCTURE;
    assert_eq!(view_address(&View::Shader(0, Some(srv))), None);
    srv[4] = location as u32;
    srv[5] = (location >> 32) as u32;
    assert_eq!(view_address(&View::Shader(0, Some(srv))), Some(location));

    let mut placed = [0u32; 16];
    placed[1] = STRUCTURE;
    assert_eq!(view_address(&View::Placed(false, [0; 14], placed)), None);
    placed[4] = location as u32;
    placed[5] = (location >> 32) as u32;
    assert_eq!(
        view_address(&View::Placed(false, [0; 14], placed)),
        Some(location)
    );
}

#[test]
fn ranges_that_touch_are_one() {
    let mut ranges = vec![(40, 50), (30, 40), (35, 40), (10, 20), (45, 60), (60, 61), (1, 1)];
    join(&mut ranges);
    assert_eq!(ranges, [(1, 1), (10, 20), (30, 61)]);
    join(&mut ranges);
    assert_eq!(ranges.len(), 3);
}

/// Typed buffer views of integer formats are marked in the table of
/// strides; float, normalized, raw and structured ones are not.
#[test]
fn integer_typed_buffer_views_are_marked_in_the_table_of_strides() {
    use victory_shader::emit::{VIEW_INTEGER, VIEW_SIGNED};
    // Format, dimension (buffer), first element, count, stride, counter, flags.
    let uav = |format, stride, flags| View::Unordered(0, 0, Some([format, 1, 0, 0, 64, stride, 0, 0, flags, 0]));
    assert_eq!(view_kind(&uav(12, 0, 0)), VIEW_INTEGER, "R16G16B16A16_UINT");
    assert_eq!(view_kind(&uav(59, 0, 0)), VIEW_INTEGER | VIEW_SIGNED, "R16_SINT");
    assert_eq!(view_kind(&uav(10, 0, 0)), 0, "R16G16B16A16_FLOAT");
    assert_eq!(view_kind(&uav(58, 0, 0)), 0, "R16_SNORM");
    assert_eq!(view_kind(&uav(39, 0, 1)), 0, "raw");
    assert_eq!(view_kind(&uav(0, 16, 0)), 0, "structured");
    assert_eq!(view_stride(&uav(12, 0, 0)), Some(8));
}

/// What may stand for a texture that is not there yet: one of its kind in
/// another place or size; another one only if asked; nothing a shader
/// cannot read in its place.
#[test]
fn a_slot_shows_on_what_can_stand_for_its_new_texture() {
    let texture = [3, 0, 0, 0, 512, 0, 256, 0x8_0001, 98, 1, 0, 0x105, 0, 0];
    let view = |resource: [u32; 14], format: u32, dimension: u32, address: u32| {
        let mut desc = [0u32; 16];
        (desc[0], desc[1], desc[10], desc[11]) = (format, dimension, address, 0xb);
        View::Placed(false, resource, desc)
    };
    let old = view(texture, 98, 4, 0x1000_0000);
    let mut twice = texture;
    (twice[4], twice[6], twice[7]) = (1024, 512, 0x9_0001);
    let mut square = texture;
    square[6] = 512;
    let mut buffer = texture;
    buffer[0] = 1;
    assert_eq!(kin(&old, &view(texture, 98, 4, 0x1000_0000)), Kin::Same);
    assert_eq!(kin(&old, &view(texture, 98, 4, 0x2000_0000)), Kin::Moved);
    assert_eq!(kin(&old, &view(twice, 98, 4, 0x2000_0000)), Kin::Sized);
    assert_eq!(kin(&old, &view(square, 98, 4, 0x2000_0000)), Kin::Other);
    assert_eq!(kin(&old, &view(twice, 83, 4, 0x2000_0000)), Kin::Other);
    assert_eq!(kin(&old, &view(texture, 98, 9, 0x2000_0000)), Kin::None);
    assert_eq!(kin(&old, &view(buffer, 98, 1, 0x2000_0000)), Kin::None);
    for (kin, kept) in [(Kin::Same, [true; 3]), (Kin::Moved, [false, true, true]), (Kin::Sized, [false, true, true]), (Kin::Other, [false, false, true]), (Kin::None, [false; 3])] {
        assert_eq!([0, 1, 2].map(|keep| kin.kept(keep)), kept, "{kin:?}");
    }
}

/// A constant buffer view larger than the host takes is cut to what it
/// takes: the device, which such a view removes, stays.
#[test]
fn an_oversized_constant_buffer_view_leaves_the_device_alive() {
    let Some(host) = host() else {
        return; // no host GPU
    };
    let Some(heap) = HostHeap::new(false, 4) else {
        return;
    };
    // SAFETY: a plain device query.
    let alive = || unsafe { host.device.GetDeviceRemovedReason() }.is_ok();
    // Made first: an allocation that fails on a removed device must not
    // end the test early.
    let (buffer, _) = host.upload_buffer(1 << 20).expect("an upload buffer");
    let memory = vec![0u8; 2 << 20];
    let at = (memory.as_ptr() as u64).next_multiple_of(64 << 10);
    for size in [969_472u32, 896_256] {
        assert!(make(&View::Constant(at, size), heap.cpu(0)).is_some());
        assert!(alive(), "a view of {size} bytes");
    }
    // SAFETY: a live upload buffer.
    heap.constant_at(1, &buffer, unsafe { buffer.GetGPUVirtualAddress() }, 969_472);
    assert!(alive(), "a view of the list's own memory");
    assert_eq!(constant_bytes(480), 512);
    assert_eq!(constant_bytes(64 << 10), 64 << 10);
    assert_eq!(constant_bytes(u32::MAX), 64 << 10);
}

/// A null 3D UAV made on the real device leaves it alive.
#[test]
fn null_3d_uav_is_accepted_by_the_device() {
    let Some(host) = host() else {
        return; // no host GPU
    };
    let Some(heap) = HostHeap::new(false, 4) else {
        return;
    };
    let view = View::Unordered(0, 0, Some([28, 8, 0, 0, 0, 0, 0, 0, 0, 0]));
    null_for(&view, heap.cpu(0));
    // SAFETY: a plain device query.
    assert!(unsafe { host.device.GetDeviceRemovedReason() }.is_ok());
}

/// Dynamic slots stay taken until given back, and runs do not wrap.
#[test]
fn a_structured_view_made_raw_passes_the_host_check() {
    // 100 elements of 20 bytes from element 8, in a copy that starts 32
    // bytes before the view's memory: bytes 192..2192.
    let (first, count) = raw_window(32, 8, 100, 20).unwrap();
    assert_eq!((first, count), (48, 500));
    assert!(buffer_view_ok(DXGI_FORMAT_R32_TYPELESS, first, count, 0, true, 4096, false));
    // the format a raw view must name; the structured one's is refused
    assert!(!buffer_view_ok(DXGI_FORMAT_UNKNOWN, first, count, 0, true, 4096, false));
    // past the buffer, not on 16 bytes, no elements
    assert!(!buffer_view_ok(DXGI_FORMAT_R32_TYPELESS, first, count, 0, true, 2000, false));
    assert!(raw_window(4, 0, 100, 20).is_none());
    assert!(!buffer_view_ok(DXGI_FORMAT_R32_TYPELESS, 0, 0, 0, true, 4096, false));
    // a structured view the host takes as it is
    assert!(buffer_view_ok(DXGI_FORMAT_UNKNOWN, 1, 10, 12, false, 4096, false));
}

#[test]
fn formats_without_buffer_support_fail_the_host_check() {
    let Some(host) = host() else {
        eprintln!("no host GPU; skipped");
        return;
    };
    for format in [DXGI_FORMAT_R8G8B8A8_UNORM_SRGB, DXGI_FORMAT_D32_FLOAT] {
        let mut support = D3D12_FEATURE_DATA_FORMAT_SUPPORT {
            Format: format,
            ..Default::default()
        };
        // SAFETY: a plain query into our own structure.
        unsafe {
            host.device.CheckFeatureSupport(
                D3D12_FEATURE_FORMAT_SUPPORT,
                (&raw mut support).cast(),
                size_of_val(&support) as u32,
            )
        }
        .unwrap();
        assert_eq!(support.Support1.0 & D3D12_FORMAT_SUPPORT1_BUFFER.0, 0);
        assert!(
            !buffer_view_ok(format, 0, 16, 0, false, 4096, false),
            "format {} has no buffer support, but its view passed validation",
            format.0
        );
    }
}

#[test]
fn a_srv_buffer_format_is_not_necessarily_a_uav_format() {
    let Some(host) = host() else {
        eprintln!("no host GPU; skipped");
        return;
    };
    let format = DXGI_FORMAT_R32G32B32_FLOAT;
    let mut support = D3D12_FEATURE_DATA_FORMAT_SUPPORT {
        Format: format,
        ..Default::default()
    };
    // SAFETY: a plain query into our own structure.
    unsafe {
        host.device.CheckFeatureSupport(
            D3D12_FEATURE_FORMAT_SUPPORT,
            (&raw mut support).cast(),
            size_of_val(&support) as u32,
        )
    }
    .unwrap();
    assert_ne!(support.Support1.0 & D3D12_FORMAT_SUPPORT1_BUFFER.0, 0);
    let uav = support.Support1.0 & D3D12_FORMAT_SUPPORT1_TYPED_UNORDERED_ACCESS_VIEW.0 != 0;
    assert!(buffer_view_ok(format, 0, 16, 0, false, 4096, false));
    assert_eq!(buffer_view_ok(format, 0, 16, 0, false, 4096, true), uav);
}

#[test]
fn supported_typed_buffer_views_stay_available() {
    let Some(_) = host() else {
        eprintln!("no host GPU; skipped");
        return;
    };
    for format in [DXGI_FORMAT_R32_FLOAT, DXGI_FORMAT_R32_UINT] {
        for uav in [false, true] {
            assert!(buffer_view_ok(format, 2, 16, 0, false, 4096, uav));
            assert!(!buffer_view_ok(format, 1020, 16, 0, false, 4096, uav));
            assert!(!buffer_view_ok(format, 0, 0, 0, false, 4096, uav));
        }
    }
}

/// The raw twin of a view shows the same bytes: typed and structured ones
/// that begin on 16 bytes, whole dwords, none past the buffer.
#[test]
fn raw_twins_show_the_views_bytes() {
    let (u16s, u32s, none) = (DXGI_FORMAT(57), DXGI_FORMAT(42), DXGI_FORMAT_UNKNOWN);
    assert_eq!(twin_window(u32s, 4, 10, 0, false, 4096), Some((4, 10, 0)));
    assert_eq!(twin_window(u16s, 8, 7, 0, false, 4096), Some((4, 4, 0)));
    // the last dword would reach past the buffer
    assert_eq!(twin_window(u16s, 8, 7, 0, false, 30), Some((4, 3, 0)));
    assert_eq!(twin_window(none, 2, 3, 24, false, 4096), Some((12, 18, 0)));
    assert_eq!(twin_window(DXGI_FORMAT_R32_TYPELESS, 8, 5, 0, true, 4096), Some((8, 5, 0)));
    // where no raw view begins: from the 16 bytes below
    assert_eq!(twin_window(none, 1, 3, 24, false, 4096), Some((4, 20, 8)));
    assert_eq!(twin_window(u32s, 1, 10, 0, false, 4096), Some((0, 11, 4)));
    assert_eq!(twin_window(u32s, 1, 10, 0, false, 4), None);
}

/// Renderer port 5 (`port_cbv`): constant buffer twins require 16-byte
/// alignment, keep a null CBV when not 256-byte aligned (or under 256
/// bytes of room), and clamp without overflowing 32-bit width.
#[test]
fn constant_buffer_raw_twins_respect_alignment_and_bounds() {
    let base = 0x1_0000_0000u64;
    // Not 16-byte aligned or outside the buffer -> rejected.
    assert!(constant_descs(base, 4096, base + 8, 64).is_none());
    assert!(constant_descs(base, 4096, base + 4096, 64).is_none());
    assert!(constant_descs(base, 4096, base - 16, 64).is_none());
    // 16-byte aligned (not 256): null CBV, raw SRV covers rounded CB bytes.
    let (cbv, raw) = constant_descs(base, 4096, base + 16, 64).unwrap();
    assert_eq!((cbv.BufferLocation, cbv.SizeInBytes), (0, 0));
    // SAFETY: `raw` is a buffer SRV initialized above.
    let buf = unsafe { raw.unwrap().Anonymous.Buffer };
    assert_eq!((buf.FirstElement, buf.NumElements, buf.Flags), (4, 64, D3D12_BUFFER_SRV_FLAG_RAW));
    // 256-byte aligned with >4 GiB remaining width: CBV is not truncated.
    let (cbv, raw) = constant_descs(base, 0x1_0000_1000, base + 256, 300).unwrap();
    assert_eq!((cbv.BufferLocation, cbv.SizeInBytes), (base + 256, 512));
    // SAFETY: `raw` is a buffer SRV initialized above.
    let buf = unsafe { raw.unwrap().Anonymous.Buffer };
    assert_eq!((buf.FirstElement, buf.NumElements), (64, 128));
    // 256-byte aligned with <256 bytes of room: null CBV, raw SRV clamped.
    let (cbv, raw) = constant_descs(base, 320, base + 256, 64).unwrap();
    assert_eq!((cbv.BufferLocation, cbv.SizeInBytes), (0, 0));
    // SAFETY: `raw` is a buffer SRV initialized above.
    let buf = unsafe { raw.unwrap().Anonymous.Buffer };
    assert_eq!((buf.FirstElement, buf.NumElements), (64, 16));
    // Zero-size CBV: null CBV, no raw SRV.
    let (cbv, raw) = constant_descs(base, 4096, base, 0).unwrap();
    assert_eq!((cbv.BufferLocation, cbv.SizeInBytes), (0, 0));
    assert!(raw.is_none());
}

/// Descriptor handles name opaque, driver-defined objects. Check the
/// copied view by executing a shader rather than reading private bytes.
#[test]
fn views_are_made_beside_the_heap_and_copied_in() {
    let Some(host) = host() else {
        eprintln!("no D3D12 host; skipped");
        return;
    };

    let Some(heap) = HostHeap::new(false, 4) else {
        eprintln!("no descriptor heap; skipped");
        return;
    };

    let copy_enabled =
        std::env::var_os("VICTORY_VIEW_COPY")
            .is_none_or(|v| v != "0");

    if copy_enabled {
        let (Some(a), Some(b)) =
            (staged(false, 0), staged(false, 1))
        else {
            eprintln!("no staging descriptors; skipped");
            return;
        };

        assert_ne!(a.ptr, b.ptr);

        let other = std::thread::spawn(|| {
            staged(false, 0).map(|h| h.ptr)
        })
        .join()
        .unwrap()
        .expect("another thread's staging slot");

        assert_ne!(a.ptr, other);
    } else {
        assert!(staged(false, 0).is_none());
    }

    // Synthetic test data only. The CPU fills mapped system memory,
    // the GPU reads the SRV and writes four result dwords, and the CPU
    // examines those results after synchronous completion.
    const CS: &str = r#"
#define RS "DescriptorTable(SRV(t0, flags=DESCRIPTORS_VOLATILE)), UAV(u0)"

ByteAddressBuffer source : register(t0);
RWByteAddressBuffer output : register(u0);

[RootSignature(RS)]
[numthreads(1, 1, 1)]
void main() {
uint size;
source.GetDimensions(size);

uint last = size >= 4 ? size - 4 : 0;

output.Store(0, source.Load(0));
output.Store(4, source.Load(last));
output.Store(8, source.Load(size));
output.Store(12, size);
}
"#;

    let code = crate::host::compile(
        CS,
        windows::core::s!("main"),
        windows::core::s!("cs_5_1"),
    )
    .expect("descriptor test shader");

    // SAFETY: compiled bytecode and a live device.
    let root: ID3D12RootSignature = unsafe {
        host.device.CreateRootSignature(0, &code)
    }
    .expect("descriptor test root signature");

    // SAFETY: the root signature and bytecode outlive the call.
    let pso: ID3D12PipelineState = unsafe {
        host.device.CreateComputePipelineState(
            &D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                CS: D3D12_SHADER_BYTECODE {
                    pShaderBytecode: code.as_ptr().cast(),
                    BytecodeLength: code.len(),
                },
                ..Default::default()
            }
        )
    }
    .expect("descriptor test pipeline");

    let (buffer, source_ptr) = host
        .shared_buffer(1 << 16)
        .expect("source buffer");

    let (output, output_ptr) = host
        .shared_buffer(256)
        .expect("output buffer");

    let index = heap.dynamic(1).expect("dynamic slot");

    // SAFETY: the source mapping contains 65536 writable bytes.
    unsafe {
        for i in 0..16384usize {
            source_ptr
                .cast::<u32>()
                .add(i)
                .write_volatile(0xA500_0000u32 | i as u32);
        }
    }

    let read_descriptor = || -> [u32; 4] {
        let list = host.new_list().expect("descriptor test list");

        // SAFETY: live resources, mapped output and a valid slot.
        // Each earlier dispatch has completed before the next write.
        unsafe {
            for i in 0..4 {
                output_ptr
                    .cast::<u32>()
                    .add(i)
                    .write_volatile(0xDEAD_BEEF);
            }

            list.list.SetDescriptorHeaps(
                &[Some(heap.heap.clone())]
            );

            list.list.SetComputeRootSignature(&root);
            list.list.SetPipelineState(&pso);

            list.list.SetComputeRootDescriptorTable(
                0,
                heap.gpu_handle(index),
            );

            list.list.SetComputeRootUnorderedAccessView(
                1,
                output.GetGPUVirtualAddress(),
            );

            list.list.Dispatch(1, 1, 1);
        }

        list.close();
        host.execute(&[&list]);

        // SAFETY: synchronous execution has completed, and the
        // mapping contains at least four readable dwords.
        unsafe {
            std::array::from_fn(|i| {
                output_ptr
                    .cast::<u32>()
                    .add(i)
                    .read_volatile()
            })
        }
    };

    // 256 dwords starting at dword 16.
    heap.raw_at(index, &buffer, 64, 1024);

    let first = read_descriptor();

    assert_eq!(
        first,
        [0xA500_0010, 0xA500_010F, 0, 1024],
        "initial view must preserve address, size and bounds"
    );

    // Rewrite the same slot with a different offset and length.
    // 128 dwords starting at dword 32.
    heap.raw_at(index, &buffer, 128, 512);

    let second = read_descriptor();

    assert_eq!(
        second,
        [0xA500_0020, 0xA500_009F, 0, 512],
        "rewritten view must not retain its old address or size"
    );

    // The null view must no longer expose the previous resource.
    // Do not require a particular reported null-view dimension.
    heap.null_raw_at(index);

    let null = read_descriptor();

    assert_eq!(
        &null[..3],
        &[0, 0, 0],
        "null descriptor must read zeros"
    );

    // SAFETY: a plain query on a live device.
    assert!(unsafe {
        host.device.GetDeviceRemovedReason()
    }.is_ok());
}


/// A raw view moved on by some dwords says so in its descriptor, on a
/// card whose descriptors are what we take them for; on another nothing
/// is changed.
#[test]
fn a_raw_view_is_moved_only_where_its_descriptor_says_where_it_is() {
    let (Some(host), Some(at)) = (host(), staged(false, 1)) else {
        return; // no host GPU here
    };
    let (buffer, _) = host.shared_buffer(1 << 16).unwrap();
    let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: DXGI_FORMAT_R32_TYPELESS,
        ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
            Buffer: D3D12_BUFFER_SRV {
                FirstElement: 8,
                NumElements: 100,
                StructureByteStride: 0,
                Flags: D3D12_BUFFER_SRV_FLAG_RAW,
            },
        },
    };
    // SAFETY: this thread's slot, a live buffer.
    let start = unsafe {
        host.device.CreateShaderResourceView(&buffer, Some(&desc), at);
        buffer.GetGPUVirtualAddress() + 32
    };
    let words = || {
        let mut bytes = [0u8; 32];
        assert!(crate::host::read_into(at.ptr as *const u8, &mut bytes));
        bytes
    };
    let before = words();
    assert!(!move_raw(at, start + 16, 400, 8), "another address");
    assert!(!move_raw(at, start, 404, 8), "another size");
    assert!(!move_raw(at, start, 400, 400), "nothing left");
    assert_eq!(words(), before);
    if move_raw(at, start, 400, 8) {
        let moved = words();
        assert_eq!(moved[..8], (start + 8).to_le_bytes());
        assert_eq!(moved[8..12], 392u32.to_le_bytes());
        assert_eq!(moved[12..], before[12..]);
    } else {
        assert_eq!(words(), before);
    }
}

/// Views that begin where no host view can: raw ones off 16 bytes,
/// structured ones off their elements (and off 16 bytes, where they are
/// made raw), typed ones off theirs.
#[test]
fn views_off_their_elements_are_told() {
    // the colour table bakes' parameter block: raw, 8 bytes into its window
    assert!(off_elements(8, 0, true, 4));
    assert!(!off_elements(0, 0, true, 4));
    assert!(!off_elements(48, 0, true, 4));
    // 456-byte elements: on hosts with raw twins (`raw_views != 0`), at
    // an element boundary stays on its buffer's copy; without raw twins
    // (`raw_views == 0`, NVIDIA), non-16-byte offsets need an aligned
    // exact copy so `raw_window` succeeds and shaders read `RAW`.
    let no_twins = victory_shader::emit::raw_views() == 0;
    assert_eq!(off_elements(456, 456, false, 0), no_twins);
    assert_eq!(off_elements(8, 8, false, 0), no_twins);
    assert!(!off_elements(32, 456, false, 0));
    assert!(off_elements(100, 456, false, 0));
    // A typed view of 12-byte elements on 16 bytes and not on an element.
    assert!(off_elements(23_702_896, 0, false, 12));
    assert!(!off_elements(48, 0, false, 12));
    assert!(!off_elements(12, 0, false, 4));
    assert!(off_elements(12, 0, false, 8));
}

#[test]
fn constant_views_mark_view_constant_and_align_for_cbv_without_twins() {
    let as_raw = heap_cbv_as_raw();
    let expected_word = heap_cbv_stride_word(256, as_raw);
    let expected_stride = if as_raw { Some(16) } else { Some(0) };
    assert_eq!(view_stride_word(&View::Constant(0x20a5_c150, 256)), expected_word);
    assert_eq!(view_stride(&View::Constant(0x20a5_c150, 256)), expected_stride);
    assert_eq!(view_stride_word(&View::Constant(0, 0)), 0);
    assert_eq!(view_stride(&View::Constant(0, 0)), None);

    let Some(host) = host() else {
        return; // no host GPU here
    };
    const WINDOW: u64 = 4 << 20;
    let memory = vec![0u64; (2 * WINDOW / 8) as usize];
    let start = (memory.as_ptr() as u64).next_multiple_of(WINDOW);
    // SAFETY: plain CPU-side descriptor heap of one slot.
    let cpu: ID3D12DescriptorHeap = unsafe {
        host.device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
            Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
            NumDescriptors: 1,
            ..Default::default()
        })
    }
    .unwrap();
    // SAFETY: live heap.
    let at = unsafe { cpu.GetCPUDescriptorHandleForHeapStart() };
    // 16-byte-aligned but non-256-byte-aligned CBV (matches 0x20a5c150).
    let unaligned = View::Constant(start + 0x50, 320);
    let made = make(&unaligned, at)
        .expect("non-256B constant buffer must succeed via shadow::exact")
        .expect("backing host buffer");
    let (copy, address, len) = buffer_copy(&unaligned).expect("buffer_copy for View::Constant");
    assert_eq!((address, len), (start + 0x50, 320));
    assert_eq!(copy.gpu(address) % 256, 0, "exact CBV copy must be 256-byte aligned");
    use windows::core::Interface;
    assert_eq!(made.as_raw(), copy.buffer.as_raw(), "make and buffer_copy must share the exact copy");
}

#[test]
fn deferred_buffer_mirror_keeps_stride_zero_until_materialized_and_typed_null_srv() {
    let Some(host) = host() else {
        return; // no host GPU here
    };
    let Some(heap) = HostHeap::new(false, 8) else {
        return;
    };
    const WINDOW: u64 = 4 << 20;
    let memory = vec![0u64; (2 * WINDOW / 8) as usize];
    let start = (memory.as_ptr() as u64).next_multiple_of(WINDOW);
    let mut slot_words = [0u32; 8];
    let handle = slot_words.as_mut_ptr() as u64;
    super::super::record(handle, View::Constant(start + 0x100, 256));

    let read_stride = |idx: u32| -> u32 {
        let Some((_, _, data)) = &heap.strides else { return 0 };
        // SAFETY: test slot index is within `SLOT_STRIDES_COUNT`.
        unsafe { (*data as *const u32).add(idx as usize).read_volatile() }
    };

    // Deferred (`for_draw = false`) mirror places a null stand-in; SLOT_STRIDES
    // must remain 0 so shaders never read a deferred null slot as live, while
    // `buffers` still tracks the slot for the buffer pass to materialize it.
    assert!(heap.mirror(1, handle, false).is_some());
    assert_eq!(read_stride(1), 0, "deferred buffer mirror must keep SLOT_STRIDES=0");
    assert!(heap.buffer_slots().contains(&1), "deferred slot must stay tracked in buffers");

    // Materializing (`for_draw = true`) publishes `heap_cbv_stride_word` after `put`.
    assert!(heap.mirror(1, handle, true).is_some());
    assert_eq!(
        read_stride(1),
        heap_cbv_stride_word(256, heap_cbv_as_raw()),
        "materialized CBV must publish expected SLOT_STRIDES word"
    );

    // Typed buffer SRV (`R16_UINT`, format 57) and raw buffer SRV null stand-ins.
    let mut typed_desc = [0u32; 10];
    typed_desc[0] = 57; // DXGI_FORMAT_R16_UINT
    typed_desc[1] = 1; // D3D12_SRV_DIMENSION_BUFFER
    typed_desc[5] = 4; // NumElements
    null_for(&View::Shader(0, Some(typed_desc)), heap.cpu(2));
    let mut raw_desc = [0u32; 10];
    raw_desc[0] = 39; // DXGI_FORMAT_R32_TYPELESS
    raw_desc[1] = 1; // D3D12_SRV_DIMENSION_BUFFER
    raw_desc[5] = 4;
    raw_desc[7] = 1; // D3D12_BUFFER_SRV_FLAG_RAW
    null_for(&View::Shader(0, Some(raw_desc)), heap.cpu(3));
    // SAFETY: plain device removal query.
    assert!(unsafe { host.device.GetDeviceRemovedReason() }.is_ok());
}

/// Such a view is made on a copy of its own bytes, and that copy is the one
/// brought up to date for it; another's is its buffer's.
#[test]
fn views_off_their_elements_get_a_copy_of_their_bytes() {
    let Some(host) = host() else {
        return; // no host GPU here
    };
    // The host copy of this memory is the 4 MiB window over it
    // (`crate::shadow`), and a view is off its elements by where it lies
    // in that copy. The views are placed from a window's start, so that
    // this does not depend on where the allocator put `memory`: from a
    // page start, the 456-byte structured view at +8 lay on its elements
    // in some runs (about one in ten), and got the window.
    const WINDOW: u64 = 4 << 20;
    let memory = vec![0u64; (2 * WINDOW / 8) as usize];
    let start = (memory.as_ptr() as u64).next_multiple_of(WINDOW);
    // SAFETY: a plain CPU-side heap of one view.
    let cpu: ID3D12DescriptorHeap = unsafe {
        host.device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
            Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
            NumDescriptors: 1,
            ..Default::default()
        })
    }
    .unwrap();
    // SAFETY: a live heap.
    let at = unsafe { cpu.GetCPUDescriptorHandleForHeapStart() };
    // Memory placed at `address`, seen as the title passes it: raw, 32
    // dwords, or four 456-byte elements.
    let view = |address: u64, raw: bool| {
        let resource: [u32; 14] = [1, 0, 0, 0, 4 * 456, 0, 1, 1 | 1 << 16, 0, 1, 0, 1, 0, 0];
        let mut desc = [0u32; 16];
        let words = if raw {
            [39, 1, 5768, 0, 0, 0, 32, 0, 1, 0]
        } else {
            [0, 1, 5768, 0, 0, 0, 4, 456, 0, 0]
        };
        desc[..10].copy_from_slice(&words);
        (desc[10], desc[11]) = (address as u32, (address >> 32) as u32);
        View::Placed(false, resource, desc)
    };
    let width = |v: &View| {
        let made = make(v, at).expect("a view").expect("a buffer");
        // SAFETY: a live buffer.
        unsafe { made.GetDesc() }.Width
    };
    for (off, raw, len) in [(8, true, 128u64), (8, false, 4 * 456)] {
        let v = view(start + off, raw);
        assert_eq!(width(&v), crate::shadow::exact_suballoc_resource_width(len));
        let (copy, address, bytes) = buffer_copy(&v).unwrap();
        assert_eq!((copy.span(), address, bytes), ((start + off, len), start + off, len));
        assert_eq!(copy.gpu(start + off) % 256, 0);
        assert!(copy.width() - copy.offset(start + off) >= len);
    }
    for (off, raw) in [(16, true), (32, false)] {
        let v = view(start + off, raw);
        let (copy, ..) = buffer_copy(&v).unwrap();
        assert_ne!(copy.span().0, start + off, "its buffer's copy");
        // SAFETY: a live buffer.
        assert_eq!(width(&v), unsafe { copy.buffer.GetDesc() }.Width);
    }
}

/// The queue of textures picked by index serves the slots looked at
/// before first, then the newest write and the oldest in turns; a
/// slot whose memory is not there is looked at again after
/// 1, 2, 4 frames up to the limit; and what the pass reports about a
/// slot written again meanwhile is dropped.
/// A slot given up as streamed out whose memory comes back is taken
/// first, ahead of slots written later and never looked at; one noted
/// as changed the usual way keeps its place among them.
#[test]
fn a_streamed_out_slot_whose_memory_came_back_goes_first() {
    let mut q = TextureQueue::default();
    for i in 0..8u32 {
        q.written(10 + i, u64::from(i) + 1, 0, false);
    }
    q.changed_soon(3, 9, 9);
    q.changed(4, 9, 9);
    let order: Vec<u32> = q.due(9, 100).into_iter().map(|d| d.0).collect();
    assert_eq!(order[0], 3);
    assert_eq!(order.len(), 10);
    // Taken with a pass of one slot alone.
    assert_eq!(q.due(9, 1)[0].0, 3);
    // Written again the usual way, it loses its place in front: a slot
    // written after it goes first, as the newest write.
    q.changed(3, 10, 10);
    q.written(20, 11, 0, false);
    assert_eq!(q.due(11, 100)[0].0, 20);
}

#[test]
fn the_texture_queue_serves_the_newest_writes_first() {
    let mut q = TextureQueue::default();
    // Slots 10..18 written in frames 1..9, slot 5 last.
    for i in 0..8u32 {
        q.written(10 + i, u64::from(i) + 1, 0, false);
    }
    q.written(5, 9, 0, false);
    let order: Vec<u32> = q.due(9, 100).into_iter().map(|d| d.0).collect();
    // newest, oldest, newest, oldest, and so on
    assert_eq!(order, [5, 10, 17, 11, 16, 12, 15, 13, 14]);
    assert_eq!(q.due(9, 2).len(), 2);
    assert_eq!(q.census(9), [9, 9, 0, 0, 8, 0]);
    // Slot 17's memory is not mapped: again next frame, then in 2, 4, 4.
    let write = |q: &TextureQueue, index: u32| q.due(u64::MAX, 100).iter().find(|d| d.0 == index).unwrap().1;
    let w17 = write(&q, 17);
    let mut frame = 9;
    for wait in [1, 2, 4, 4] {
        q.later(17, w17, frame, 4);
        assert!(!q.due(frame + wait - 1, 100).iter().any(|d| d.0 == 17));
        frame += wait;
        // Due again, and ahead of every slot never looked at.
        assert_eq!(q.due(frame, 100)[0].0, 17);
    }
    assert_eq!(q.census(9)[2], 1);
    // The census made with the slots due is the census.
    for at in [0, 9, frame, u64::MAX] {
        assert_eq!(q.due_and_census(at).1, q.census(at));
    }
    q.done(17, w17);
    assert!(!q.due(u64::MAX, 100).iter().any(|d| d.0 == 17));
    // Uploaded with part of its memory there: kept, with what was there.
    let w16 = write(&q, 16);
    q.partly(16, w16, 12, 4096);
    assert_eq!(q.mapped(16), 4096);
    assert_eq!(q.due(12, 100)[0].0, 16);
    // The title writes slot 16 again while the pass works on it: what
    // the pass then says about the old write changes nothing.
    q.written(16, 13, 0, false);
    q.done(16, w16);
    q.later(16, w16, 13, 4);
    assert_eq!(q.mapped(16), 0);
    assert_eq!(q.due(13, 100)[0].0, 16);
    // A draw that makes the host slot (`seen`) keeps what the queue knows,
    let w15 = write(&q, 15);
    q.partly(15, w15, 20, 8192);
    q.written(15, 14, 0, true);
    assert_eq!(q.mapped(15), 8192);
    // and queues a slot the queue did not hold.
    q.written(99, 14, 0, true);
    assert!(q.due(14, 100).iter().any(|d| d.0 == 99));
    // A write due later (a table's slot) is not handed out before.
    q.written(98, 14, 16, false);
    assert!(!q.due(15, 100).iter().any(|d| d.0 == 98));
    assert!(q.due(16, 100).iter().any(|d| d.0 == 98));
}

/// A slot uploaded whole that waits for a look again is counted apart:
/// not as waiting for its memory, and not as the oldest due slot.
#[test]
fn slots_waiting_for_a_look_again_are_not_waiting_for_their_memory() {
    let mut q = TextureQueue::default();
    q.written(1, 1, 0, false);
    q.written(2, 5, 0, false);
    let write = |q: &TextureQueue, index: u32| q.due(u64::MAX, 100).iter().find(|d| d.0 == index).unwrap().1;
    let (w1, w2) = (write(&q, 1), write(&q, 2));
    // Slot 1 uploaded whole at frame 10, looked at again from frame 14;
    // slot 2's memory not there at frame 10.
    q.recheck(1, w1, 14, (0x1_0000, 4096), 7, 0, 10);
    q.later(2, w2, 10, 4);
    let c = q.census(20);
    assert_eq!((c[2], c[5]), (1, 1));
    assert_eq!(c[4], 15, "the oldest is slot 2's write, not slot 1's");
    for at in [0, 12, 20] {
        assert_eq!(q.due_and_census(at).1, q.census(at));
    }
}

/// Slots held back for lack of room on the card are not handed out
/// until their frame, keep their place, are not counted as waiting
/// for their memory, and all come back at once when the card has room;
/// a slot written again meanwhile is the title's new write.
#[test]
fn slots_held_for_lack_of_room_come_back_when_there_is_room() {
    let mut q = TextureQueue::default();
    for i in 0..4u32 {
        q.written(20 + i, 1, 0, false);
    }
    let due = q.due(1, 100);
    assert_eq!(due.len(), 4);
    // The card is full: slots 20 and 21 are held back until frame 101.
    for &(index, write) in due.iter().filter(|d| d.0 < 22) {
        q.hold(index, write, 101);
    }
    let now: Vec<u32> = q.due(2, 100).into_iter().map(|d| d.0).collect();
    assert!(!now.contains(&20) && !now.contains(&21));
    assert!(now.contains(&22) && now.contains(&23));
    assert_eq!(q.census(2)[2], 0, "held slots do not wait for their memory");
    // Due again at their frame, in the order they had.
    assert_eq!(q.due(101, 100), due);
    // Slot 21 is written again while held: due as written.
    q.written(21, 3, 0, false);
    assert!(q.due(3, 100).iter().any(|d| d.0 == 21));
    // Room again at frame 5: slot 20 is due at once, and only it was
    // still held as it was.
    assert_eq!(q.room(5), 1);
    assert!(q.due(5, 100).iter().any(|d| d.0 == 20));
    assert_eq!(q.room(6), 0);
}

/// Textures smaller than the 4 KiB head, back to back: the colour tables
/// far buildings take their walls' tint from are 256 bytes each (three of
/// a run's log, where writing one made its neighbours null and the walls
/// black). Writing any of them leaves the others; one written where
/// another lies still takes its place.
#[test]
fn small_neighbours_stay() {
    let mut spans = Spans::default();
    assert_eq!(spans.rule, Rule::Start);
    let at = 0xc_042b_e000u64;
    let table = |from: u64| (at + from, at + from + 0x100);
    let (a, b, c) = (table(0), table(0x100), table(0xa00));
    assert!(spans.note(76_523, a.0, a.1, true).is_empty());
    assert!(spans.note(97_420, b.0, b.1, true).is_empty());
    assert!(spans.note(127_320, c.0, c.1, true).is_empty());
    assert!(spans.note(76_523, a.0, a.1, true).is_empty());
    assert_eq!(spans.slots_at(a.0), vec![76_523]);
    assert_eq!(spans.slots_at(b.0), vec![97_420]);
    // Inside another's bytes: that one is stale, its neighbour is not.
    assert_eq!(spans.note(5, a.0 + 0x80, a.0 + 0x180, true), vec![76_523, 97_420]);
    assert_eq!(spans.slots_at(c.0), vec![127_320]);
    // At the same start with another length, as before.
    assert_eq!(spans.note(6, c.0, c.0 + 0x400, true), vec![127_320]);
    // A larger texture's head is its first 4 KiB, as before.
    let big = 0xb_86bf_8000u64;
    assert!(spans.note(7, big, big + 0x2c000, true).is_empty());
    assert_eq!(spans.note(8, big + 0x800, big + 0x800 + 0x2c000, true), vec![7]);
    assert!(spans.note(9, big + 0x2800, big + 0x2800 + 0x2c000, true).is_empty());
}

/// Views at address 0 describe no memory: the title writes them one
/// after the other, each of its own size, and none makes another stale
/// (108,157 of a run's 139,485 stale views were these).
#[test]
fn views_of_no_memory_take_no_place() {
    let mut spans = Spans::default();
    assert!(spans.note(11_680, 0, 0x1000, true).is_empty());
    assert!(spans.note(11_681, 0, 0x4000, true).is_empty());
    assert!(spans.note(11_682, 0, 0xc0_0000, true).is_empty());
    assert!(spans.slots_at(0).is_empty());
    // One that had memory and is written with none is forgotten there.
    let at = 0xc_042b_e000u64;
    assert!(spans.note(3, at, at + 0x100, true).is_empty());
    assert!(spans.note(3, 0, 0x100, true).is_empty());
    assert!(spans.slots_at(at).is_empty());
}

/// Textures of which only the smallest levels are held, packed into
/// one another's address range (the three of run 188: 0x2c000 bytes
/// each at full size, their starts 0x2000 and 0x4000 apart): writing
/// any of them, in any order and again, leaves the others.
#[test]
fn packed_neighbours_stay() {
    let mut spans = Spans::default();
    assert_eq!(spans.rule, Rule::Start);
    let at = 0xb_86bf_8000u64;
    let (a, b, c) = (at, at + 0x2000, at + 0x6000);
    assert!(spans.note(105_998, a, a + 0x2c000, true).is_empty());
    assert!(spans.note(106_004, b, b + 0x2c000, true).is_empty());
    assert!(spans.note(108_521, c, c + 0x2c000, true).is_empty());
    // The first written again (as a title does when levels arrive),
    // from another slot too: its span reaches over the other two.
    assert!(spans.note(7, a, a + 0x2c000, true).is_empty());
    assert!(spans.note(106_004, b, b + 0x2c000, true).is_empty());
    let mut all = spans.slots_in(0, u64::MAX);
    all.sort_unstable();
    assert_eq!(all, [7, 105_998, 106_004, 108_521]);
    // A draw makes a slot of the second texture: it is one of them.
    assert!(spans.note(9, b, b + 0x2c000, false).is_empty());
    assert_eq!(spans.by_slot.get(&9), Some(&b));
}

/// A texture written where another starts replaces it: at the same
/// address with another length, or inside the block of its smallest
/// levels. The packed neighbours of the one replaced stay.
#[test]
fn a_texture_written_at_the_start_of_another_replaces_it() {
    let mut spans = Spans::default();
    let at = 0x7_0000_0000u64;
    assert!(spans.note(1, at, at + 0x2c000, true).is_empty());
    assert!(spans.note(2, at + 0x2000, at + 0x2e000, true).is_empty());
    // Another length from the same start: slot 1 is stale, slot 2 not.
    assert_eq!(spans.note(3, at, at + 0xb000, true), [1]);
    // A start inside the first 4 KiB of slot 3's texture: stale too.
    assert_eq!(spans.note(4, at + 0x800, at + 0x1800, true), [3]);
    // And the other way: a texture that starts just before one.
    assert_eq!(spans.note(5, at + 0x1800, at + 0x4800, true), [2]);
    let mut left = spans.slots_in(0, u64::MAX);
    left.sort_unstable();
    assert_eq!(left, [4, 5]);
    // Exactly 4 KiB apart: both there.
    assert!(spans.note(6, at + 0x2800, at + 0x3800, true).is_empty());
    // A draw's view that clashes is left out, and nothing is stale.
    assert!(spans.note(8, at + 0x900, at + 0x2900, false).is_empty());
    assert_eq!(spans.by_slot.get(&8), None);
    assert_eq!(spans.by_slot.len(), 3);
}

/// A slot written with another texture leaves its old span; the same
/// view written again changes nothing.
#[test]
fn a_slot_rewritten_moves_to_its_new_span() {
    let mut spans = Spans::default();
    assert!(spans.note(1, 0x10000, 0x3c000, true).is_empty());
    assert!(spans.note(2, 0x12000, 0x3e000, true).is_empty());
    assert!(spans.note(1, 0x10000, 0x3c000, true).is_empty());
    assert_eq!(spans.slots_in(0x10000, 0x10001), [1]);
    // Slot 1 now views a texture far away.
    assert!(spans.note(1, 0x90000, 0x91000, true).is_empty());
    assert_eq!(spans.slots_in(0x10000, 0x10001), [] as [u32; 0]);
    assert_eq!(spans.slots_in(0x12000, 0x12001), [2]);
    assert_eq!(spans.slots_in(0x90000, 0x90001), [1]);
    spans.forget(1);
    spans.forget(2);
    assert!(spans.by_start.is_empty() && spans.by_slot.is_empty());
}

/// Memory the runtime maps, unmaps or writes names the textures that
/// are there: among packed neighbours the one whose held levels the
/// range lies in (it ends where the next one starts), and the ones
/// that start inside the range.
#[test]
fn memory_changed_under_packed_neighbours_names_the_ones_there() {
    let mut spans = Spans::default();
    let at = 0x7_0000_0000u64;
    assert!(spans.note(1, at, at + 0x2c000, true).is_empty());
    assert!(spans.note(2, at + 0x2000, at + 0x2e000, true).is_empty());
    assert!(spans.note(3, at + 0x6000, at + 0x32000, true).is_empty());
    // Inside the first one's held levels.
    assert_eq!(spans.slots_in(at + 0x1000, at + 0x2000), [1]);
    // Inside the second's: not the first, which ends where it starts.
    assert_eq!(spans.slots_in(at + 0x3000, at + 0x4000), [2]);
    // Past the last start: the last one.
    assert_eq!(spans.slots_in(at + 0x20000, at + 0x21000), [3]);
    // A range over all of them.
    assert_eq!(spans.slots_in(at, at + 0x8000), [1, 2, 3]);
    // Past the end of all: none.
    assert_eq!(spans.slots_in(at + 0x32000, at + 0x33000), [] as [u32; 0]);
}

/// A write names the textures that hold its bytes: the one that
/// starts where the write starts, not the neighbour before it, whose
/// held levels end there.
#[test]
fn a_write_at_the_start_of_a_packed_texture_names_it_alone() {
    let mut spans = Spans::default();
    let at = 0x7_0000_0000u64;
    assert!(spans.note(1, at, at + 0x2c000, true).is_empty());
    assert!(spans.note(2, at + 0x2000, at + 0x2e000, true).is_empty());
    assert!(spans.note(3, at + 0x6000, at + 0x32000, true).is_empty());
    // A request that fills the second texture's held levels.
    assert_eq!(spans.slots_in(at + 0x2000, at + 0x6000), [1, 2]);
    assert_eq!(spans.slots_holding(at + 0x2000, at + 0x6000), [2]);
    // From inside the first one's held levels on: both.
    assert_eq!(spans.slots_holding(at + 0x1000, at + 0x3000), [1, 2]);
    // A whole 64 KiB page: every texture that starts in it.
    assert_eq!(spans.slots_holding(at, at + 0x10000), [1, 2, 3]);
    // Past the last start, the last one; past all, or no bytes, none.
    assert_eq!(spans.slots_holding(at + 0x20000, at + 0x21000), [3]);
    assert_eq!(spans.slots_holding(at + 0x32000, at + 0x33000), [] as [u32; 0]);
    assert_eq!(spans.slots_holding(at + 0x2000, at + 0x2000), [] as [u32; 0]);
}

/// A write behind the guards' back under a placed texture: a slot
/// waiting for its first upload is left alone, one uploaded before is
/// counted, and made due two frames on when that is asked for. (The
/// ranges are handed over here, not through the list all heaps share.)
#[test]
fn a_page_write_makes_an_uploaded_texture_slot_due_when_asked() {
    let Some(heap) = HostHeap::new(false, 8) else {
        return; // no host GPU
    };
    let slots = |at: u64| -> Vec<u32> { heap.texture_slots_due(at, 8).0.into_iter().map(|d| d.0).collect() };
    // 64x64 BC7, one mip, at an address no test and no title uses.
    let at = 0x7fed_0000_0000u64;
    let mut desc = [0u32; 16];
    (desc[10], desc[11]) = (at as u32, (at >> 32) as u32);
    let view = View::Placed(false, [3, 0, 0, 0, 64, 0, 64, 0x1_0001, 98, 1, 0, 0x105, 0, 0], desc);
    assert!(heap.note_buffer(1, Some(&view), false).is_empty());
    let written = [(at, at + 0x1000)];
    // Waiting for its first upload: held, not uploaded, nothing done.
    assert_eq!(heap.slots_written_under(&written, 50, true), [1, 0, 0]);
    let (queued, write) = heap.texture_slots_due(u64::MAX, 8).0[0];
    assert_eq!(queued, 1);
    heap.texture_slot_done(1, write, None);
    assert_eq!(slots(u64::MAX), []);
    // Uploaded and out of the queue. Memory elsewhere: nothing.
    assert_eq!(heap.slots_written_under(&[(at + 0x10_0000, at + 0x10_1000)], 60, true), [0, 0, 0]);
    // Under it, counted only: it stays out of the queue.
    assert_eq!(heap.slots_written_under(&written, 60, false), [1, 1, 0]);
    assert_eq!(slots(u64::MAX), []);
    // Under it, asked for: due two frames on, not before.
    assert_eq!(heap.slots_written_under(&written, 60, true), [1, 1, 1]);
    assert_eq!(slots(61), []);
    assert_eq!(slots(62), [1]);
}

#[test]
fn a_speculative_recheck_is_claimed_once_and_old_snapshots_cannot_stage() {
    let Some(heap) = HostHeap::new(false, 8) else {
        return; // no host GPU
    };
    let (at, len, print) = (0x7fed_1200_0000, 0x1_0000, 9);
    heap.queue(super::super::queue_site::WRITE).written(1, 1, 2, false);
    let (_, write) = heap.texture_slots_due(2, 8).0[0];
    heap.texture_slot_recheck(1, write, 2, (at, len), print, 0, 1);
    let expected = (at, len, print, 0, 1);
    let claim = heap.claim_texture_recheck(1, write, 2, expected).unwrap();
    assert!(heap.claim_texture_recheck(1, write, 2, expected).is_none());
    drop(claim);
    // An abandoned pass can be retried.
    let claim = heap.claim_texture_recheck(1, write, 2, expected).unwrap();
    // A second snapshot taken before the first pass told the queue
    // cannot claim the new fingerprint or upload ahead of its due time.
    heap.texture_slot_recheck(1, write, 3, (at, len), print + 1, 0, 2);
    drop(claim);
    assert!(heap.claim_texture_recheck(1, write, 3, expected).is_none());
    let next = (at, len, print + 1, 0, 2);
    assert!(heap.claim_texture_recheck(1, write, 2, next).is_none());
    assert!(heap.claim_texture_recheck(1, write, 3, next).is_some());
    // A remap invalidates a checked entry even if the address is reused.
    heap.queue(super::super::queue_site::MADE_DUE).changed(1, 3, 4);
    assert!(heap.claim_texture_recheck(1, write, 4, next).is_none());
}

/// `VICTORY_STALE_TEXTURES=0`: nothing is ever stale, and a view that
/// overlaps others is left out of the spans, as before.
#[test]
fn never_stale_leaves_overlapping_views_out() {
    let mut spans = Spans { rule: Rule::Never, ..Default::default() };
    assert!(spans.note(1, 0x1000, 0x3000, true).is_empty());
    assert!(spans.note(2, 0x2000, 0x4000, true).is_empty());
    assert!(spans.note(3, 0x1000, 0x2000, true).is_empty());
    assert_eq!(spans.slots_in(0, u64::MAX), [1]);
}

/// The rule until run 188 (`VICTORY_STALE_TEXTURES=overlap`): a view
/// written over memory that older views describe otherwise makes
/// those stale; views of the same span are one texture's.
#[test]
fn a_newer_view_of_other_memory_makes_the_older_stale() {
    let mut spans = Spans { rule: Rule::Overlap, ..Default::default() };
    // Three textures side by side, the first in two slots.
    assert!(spans.note(1, 0x1000, 0x3000, true).is_empty());
    assert!(spans.note(2, 0x1000, 0x3000, true).is_empty());
    assert!(spans.note(3, 0x3000, 0x4000, true).is_empty());
    assert!(spans.note(4, 0x8000, 0x9000, true).is_empty());
    // The same slot written with the same span again: nothing changes.
    assert!(spans.note(2, 0x1000, 0x3000, true).is_empty());
    assert_eq!(spans.slots_in(0x2000, 0x3800), [1, 2, 3]);
    assert_eq!(spans.slots_in(0x4000, 0x8000), [] as [u32; 0]);
    // A draw makes a slot whose view overlaps them: left out, nothing stale.
    assert!(spans.note(9, 0x2000, 0x3800, false).is_empty());
    assert_eq!(spans.slots_in(0x2000, 0x3800), [1, 2, 3]);
    // The title writes a texture over the end of the first and all of
    // the second: their three slots are stale.
    let mut stale = spans.note(5, 0x2000, 0x4000, true);
    stale.sort_unstable();
    assert_eq!(stale, [1, 2, 3]);
    assert_eq!(spans.slots_in(0, u64::MAX), [5, 4]);
    // Another start in the same memory: stale in turn. Another length
    // from the same start too.
    assert_eq!(spans.note(6, 0x2800, 0x3000, true), [5]);
    assert_eq!(spans.note(7, 0x2800, 0x2c00, true), [6]);
    // A slot that moves to another texture leaves its span behind.
    assert!(spans.note(7, 0x8000, 0x9000, true).is_empty());
    assert_eq!(spans.slots_in(0x2800, 0x2c00), [] as [u32; 0]);
    assert_eq!(spans.slots_in(0x8000, 0x8001), [4, 7]);
    spans.forget(4);
    spans.forget(7);
    assert!(spans.by_start.is_empty() && spans.by_slot.is_empty());
}

#[test]
fn remap_history_delivers_extended_ranges_and_detects_eviction() {
    let mut history = RemapQueue::new();
    assert!(!history.record(10, 20, 2));
    assert!(!history.record(20, 30, 2));
    let captured = history.latest;
    assert_eq!(history.snapshot(0), Some(vec![(10, 30)]));
    assert!(!history.record(30, 40, 2));
    assert_eq!(history.snapshot(captured), Some(vec![(30, 40)]));
    assert!(history.record(60, 70, 2));
    assert_eq!(history.snapshot(0), None);
    assert_eq!(history.snapshot(captured), Some(vec![(30, 40), (60, 70)]));
    assert_eq!(history.snapshot(history.latest), Some(Vec::new()));
    assert_eq!(history.ranges.len(), 2);
}

#[test]
fn remap_history_compacts_unpublished_bursts_without_evicting() {
    // 1. Overlapping, identical, and descending-adjacent back-to-back writes
    //    coalesce in O(1) without growing the queue.
    let mut history = RemapQueue::new();
    assert!(!history.record(20, 30, 4));
    assert!(!history.record(10, 20, 4)); // descending-adjacent
    assert!(!history.record(15, 25, 4)); // interior duplicate
    assert_eq!(history.ranges.len(), 1);
    let first_snap = history.latest;
    assert_eq!(history.snapshot(0), Some(vec![(10, 30)]));

    // 2. Interleaved multi-threaded bursts over the same two spans compact
    //    on overflow without evicting the already-published entry `(10, 30)`.
    for _ in 0..20 {
        assert!(!history.record(100, 200, 4));
        assert!(!history.record(300, 400, 4));
        assert!(!history.record(150, 250, 4));
    }
    assert_eq!(history.evicted, 0, "compacting unpublished tail must not evict");
    // Earlier cursor still sees published `(10, 30)` plus compacted unpublished spans.
    let mut from_zero = history.snapshot(0).expect("must not evict");
    join(&mut from_zero);
    assert_eq!(from_zero, vec![(10, 30), (100, 250), (300, 400)]);
    // Cursor that already saw `first_snap` gets only the compacted unpublished spans.
    let mut from_snap = history.snapshot(first_snap).expect("must not evict");
    join(&mut from_snap);
    assert_eq!(from_snap, vec![(100, 250), (300, 400)]);

    // 3. Truly exceeding `limit` with disjoint spans still sets `evicted`
    //    and signals overflow (`None` for lagged cursors).
    let mut small = RemapQueue::new();
    assert!(!small.record(10, 20, 2));
    assert!(!small.record(30, 40, 2));
    assert!(small.record(50, 60, 2));
    assert_eq!(small.snapshot(0), None);
    assert_eq!(small.ranges.len(), 2);
}

#[test]
fn refresh_remapped_advances_cursor_when_no_slots_match() {
    let Some(heap) = HostHeap::new(false, 8) else {
        return;
    };
    let at = 0x7fec_0000_0000u64;
    let mut desc = [0u32; 16];
    (desc[10], desc[11]) = (at as u32, (at >> 32) as u32);
    let view = View::Placed(false, [3, 0, 0, 0, 64, 0, 64, 0x1_0001, 98, 1, 0, 0x105, 0, 0], desc);
    assert!(heap.note_buffer(1, Some(&view), false).is_empty());
    let (_, write) = heap.texture_slots_due(u64::MAX, 8).0[0];
    heap.texture_slot_done(1, write, None);

    let history = Mutex::new(RemapQueue::new());
    *heap.remap_cursor.lock().unwrap() = 0;
    // Record unrelated ranges that do not touch slot 1 -> `slots.is_empty()`.
    {
        let mut q = history.lock().unwrap();
        assert!(!q.record(at + 0x10_0000, at + 0x10_1000, 2));
        assert!(!q.record(at + 0x20_0000, at + 0x20_1000, 2));
    }
    assert_eq!(heap.refresh_remapped(&history, 10), 0);
    // Cursor must have advanced even though 0 slots matched!
    let cursor_after = *heap.remap_cursor.lock().unwrap();
    assert_eq!(cursor_after, history.lock().unwrap().latest);
    // Now push one more unrelated range so the oldest entry is evicted.
    // Because `cursor_after` advanced past the evicted entry, `refresh_remapped`
    // must NOT trigger a spurious full-heap rescan that marks slot 1 due.
    {
        let mut q = history.lock().unwrap();
        assert!(q.record(at + 0x30_0000, at + 0x30_1000, 2));
    }
    assert_eq!(heap.refresh_remapped(&history, 11), 0);
    assert!(heap.texture_slots_due(12, 8).0.is_empty(), "slot 1 must not be spuriously rescanned");
}

/// Memory the runtime maps under a slot's texture makes the slot due
/// again from the next frame; a stale slot leaves the queue.
#[test]
fn remapped_memory_makes_its_texture_slots_due() {
    let Some(heap) = HostHeap::new(false, 8) else {
        return; // no host GPU
    };
    let other = HostHeap::new(false, 8).expect("second view heap");
    let slots = |at: u64| -> Vec<u32> { heap.texture_slots_due(at, 8).0.into_iter().map(|d| d.0).collect() };
    // 64x64 BC7, one mip, at an address no test and no title uses.
    let at = 0x7fee_0000_0000u64;
    let view = |address: u64, width: u32| {
        let mut desc = [0u32; 16];
        (desc[10], desc[11]) = (address as u32, (address >> 32) as u32);
        View::Placed(false, [3, 0, 0, 0, width, 0, 64, 0x1_0001, 98, 1, 0, 0x105, 0, 0], desc)
    };
    let len = crate::resource::placed_bytes(&[3, 0, 0, 0, 64, 0, 64, 0x1_0001, 98, 1, 0, 0x105, 0, 0]).unwrap();
    assert!(heap.note_buffer(1, Some(&view(at, 64)), false).is_empty());
    let (queued, write) = heap.texture_slots_due(u64::MAX, 8).0[0];
    assert_eq!(queued, 1);
    heap.texture_slot_done(1, write, None);
    assert_eq!(slots(u64::MAX), []);
    assert!(other.note_buffer(3, Some(&view(at, 64)), false).is_empty());
    let (queued, write) = other.texture_slots_due(u64::MAX, 8).0[0];
    assert_eq!(queued, 3);
    other.texture_slot_done(3, write, None);
    // Memory elsewhere: nothing. Under the texture: due from the next frame.
    remapped_ranges([((at + 2 * len) as usize, 0x1000), (at as usize, 0x1000)]);
    assert_eq!(heap.texture_slots_remapped(50), 1);
    assert_eq!(other.texture_slots_remapped(50), 1);
    assert!(other.texture_slots_due(50, 8).0.is_empty());
    assert_eq!(other.texture_slots_due(51, 8).0[0].0, 3);
    assert_eq!(other.texture_slots_remapped(51), 0);
    assert_eq!(slots(50), []);
    assert_eq!(slots(51), [1]);
    heap.texture_slot_done(1, heap.texture_slots_due(51, 8).0[0].1, None);
    other.tabled_in(3, true, 51);
    assert!(other.note_buffer(4, Some(&view(at - 4 * len, 64)), false).is_empty());
    other.texture_slot_done(4, other.texture_slots_due(u64::MAX, 8).0[0].1, None);
    // Lose the relevant range behind a burst in a small, isolated history.
    let history = Mutex::new(RemapQueue::new());
    *heap.remap_cursor.lock().unwrap() = 0;
    *other.remap_cursor.lock().unwrap() = 0;
    {
        let mut ranges = history.lock().unwrap();
        ranges.record(at, at + 0x1000, 2);
        ranges.record(at + 4 * len, at + 4 * len + 0x1000, 2);
        ranges.record(at + 8 * len, at + 8 * len + 0x1000, 2);
    }
    // Both heaps catch up once. A draw-table-owned slot still waits for
    // its draw, even when its heap has to rescan all placed slots.
    assert_eq!(other.refresh_remapped(&history, 52), 1);
    assert_eq!(heap.refresh_remapped(&history, 52), 1);
    assert_eq!(other.refresh_remapped(&history, 53), 0);
    assert_eq!(other.texture_slots_due(53, 8).0[0].0, 4);
    assert_eq!(heap.refresh_remapped(&history, 53), 0);
    assert_eq!(slots(53), [1]);
    // A wider texture written at the same address: slot 1 is stale.
    assert_eq!(heap.note_buffer(2, Some(&view(at, 128)), false), [(1, 0)]);
    assert_eq!(slots(u64::MAX), [2]);
}

/// A write of no placed texture view forgets the slot in the spans
/// whether it goes by their lock or not (`spans_quick`): slots that are
/// in them stay marked, also one another's view made stale.
#[test]
fn writes_of_other_views_leave_the_spans_as_under_their_lock() {
    let Some(heap) = HostHeap::new(false, 8) else {
        return; // no host GPU
    };
    let marked = |slot: u32| heap.spanned.all(|_| true).contains(&slot);
    let at = 0x7fed_0000_0000u64;
    let view = |address: u64, width: u32| {
        let mut desc = [0u32; 16];
        (desc[10], desc[11]) = (address as u32, (address >> 32) as u32);
        View::Placed(false, [3, 0, 0, 0, width, 0, 64, 0x1_0001, 98, 1, 0, 0x105, 0, 0], desc)
    };
    assert!(heap.note_buffer(1, Some(&view(at, 64)), false).is_empty());
    assert!(marked(1) && !marked(2));
    // Slot 1 made stale by slot 2: out of `by_slot`, still in `first`.
    assert_eq!(heap.note_buffer(2, Some(&view(at, 128)), false), [(1, 0)]);
    assert!(marked(1) && marked(2));
    assert!(heap.placed.lock().unwrap().first.contains_key(&1));
    // Written with no view: forgotten, under the lock, and unmarked.
    assert!(heap.note_buffer(1, None, false).is_empty());
    assert!(!marked(1) && !heap.placed.lock().unwrap().first.contains_key(&1));
    // A slot never in the spans: nothing there to change.
    assert!(heap.note_buffer(3, None, false).is_empty());
    assert!(heap.note_buffer(2, None, false).is_empty());
    let spans = heap.placed.lock().unwrap();
    assert!(spans.by_slot.is_empty() && spans.by_start.is_empty() && spans.first.is_empty());
    assert!(heap.spanned.all(|_| true).is_empty());
}

#[test]
fn a_set_of_slots_holds_what_was_put_in() {
    let set = Slots::new(200);
    for slot in [199, 0, 64, 63, 130, 64] {
        set.put(slot);
    }
    assert_eq!(set.all(|_| true), [0, 63, 64, 130, 199]);
    assert_eq!(set.all(|slot| slot % 2 == 0), [0, 64, 130]);
    assert!(set.remove(64) && !set.remove(64) && !set.remove(5));
    assert_eq!(set.take(), [0, 63, 130, 199]);
    assert!(set.take().is_empty());
}

#[test]
fn masked_slot_partitions_match_the_full_scan_in_slot_order() {
    let set = Slots::new(200);
    for slot in [0, 1, 3, 63, 64, 65, 127, 128, 129, 199] {
        set.put(slot);
    }
    for parts in [1, 2, 3, 8, 32, 64, 65, 128] {
        for part in 0..parts {
            assert_eq!(set.partition(part, parts), set.all(|slot| slot % parts == part));
        }
    }
}

#[test]
#[ignore = "benchmark"]
fn bench_ryzen_slot_partitions() {
    let set = Slots::new(1 << 20);
    for slot in (0..1 << 20).step_by(13) {
        set.put(slot);
    }
    let mut samples = [Vec::new(), Vec::new()];
    for round in 0..12 {
        for mode in [round % 2, 1 - round % 2] {
            let start = std::time::Instant::now();
            for part in 0..8 {
                let slots = if mode == 0 { set.all(|slot| slot % 8 == part) } else { set.partition(part, 8) };
                std::hint::black_box(slots);
            }
            if round > 0 {
                samples[mode].push(start.elapsed() / 8);
            }
        }
    }
    for (label, mut times) in ["full scan", "word mask"].into_iter().zip(samples) {
        times.sort_unstable();
        eprintln!("{label}: {:?} per partition (median)", times[times.len() / 2]);
    }
}

/// A slot a draw read through a table leaves the queue; the title's
/// next write of it waits for its draw, and is due after the grace
/// frames if none reads it.
#[test]
fn slots_read_through_tables_leave_the_texture_queue() {
    let Some(heap) = HostHeap::new(false, 8) else {
        return; // no host GPU
    };
    let frame = 100;
    let slots = |at: u64| -> Vec<u32> { heap.texture_slots_due(at, 8).0.into_iter().map(|d| d.0).collect() };
    let texture = View::Placed(false, [3, 0, 0, 0, 4, 0, 4, 0x1_0001, 28, 1, 0, 0x105, 0, 0], [0; 16]);
    assert!(is_texture_view(&texture));
    heap.queue_texture(2, true, false, frame);
    heap.queue_texture(3, true, false, frame);
    assert_eq!(slots(frame), [3, 2]);
    heap.tabled_in(3, true, frame);
    assert_eq!(slots(frame), [2]);
    // Made in place by the draw that read it: still out.
    heap.queue_texture(3, true, true, frame);
    assert_eq!(slots(frame), [2]);
    // Written again in the next frame: due once the grace frames have
    // passed without a draw that reads it.
    heap.queue_texture(3, true, false, frame + 1);
    assert_eq!(slots(frame + TABLED_GRACE), [2]);
    assert_eq!(slots(frame + 1 + TABLED_GRACE), [3, 2]);
    // The draw comes after all: out again.
    heap.tabled_in(3, true, frame + 1);
    assert_eq!(slots(u64::MAX), [2]);
    // A slot of a table no draw read stays queued; its next write waits.
    heap.tabled_in(2, false, frame + 1);
    assert_eq!(slots(frame + 1), [2]);
    heap.queue_texture(2, true, false, frame + 2);
    assert_eq!(slots(frame + 2), []);
    // Long after the last table, a write is due at once.
    heap.queue_texture(2, true, false, frame + 3 + TABLED_FRAMES);
    assert_eq!(slots(frame + 3 + TABLED_FRAMES), [2]);
    // Notes that change nothing (taken out of a queue that does not
    // hold the slot, made as the queue holds it) leave it as it is,
    // and its marks say what it holds.
    let marks = |heap: &HostHeap| (0..8).map(|i| heap.queued(i)).collect::<Vec<_>>();
    let held = |queued: &[u32]| (0..8).map(|i| Some(queued.contains(&i))).collect::<Vec<_>>();
    assert_eq!(marks(&heap), held(&[2]));
    heap.queue_texture(5, false, false, frame + 4 + TABLED_FRAMES);
    heap.queue_texture(2, true, true, frame + 4 + TABLED_FRAMES);
    heap.tabled_in(6, true, frame + 4 + TABLED_FRAMES);
    assert_eq!(slots(u64::MAX), [2]);
    assert_eq!(marks(&heap), held(&[2]));
    heap.queue_texture(2, false, false, frame + 5 + TABLED_FRAMES);
    assert_eq!(slots(u64::MAX), []);
    assert_eq!(marks(&heap), held(&[]));
}

/// A slot written after its first table read of a frame waits for its
/// grace frames; a later read in that frame takes it out only with
/// `VICTORY_TABLED_REREAD=1` (`tabled_in_as`'s `reread`).
#[test]
fn a_slot_written_after_its_read_leaves_at_the_next_read_when_asked() {
    let Some(heap) = HostHeap::new(false, 8) else {
        return; // no host GPU
    };
    if !tabled_out() {
        return;
    }
    let frame = 200;
    let slots = |at: u64| -> Vec<u32> { heap.texture_slots_due(at, 8).0.into_iter().map(|d| d.0).collect() };
    heap.tabled_in_as(4, true, frame, true);
    heap.queue_texture(4, true, false, frame);
    assert_eq!(slots(frame + TABLED_GRACE - 1), []);
    assert_eq!(slots(frame + TABLED_GRACE), [4]);
    // Read again in that frame, as before: it stays.
    heap.tabled_in_as(4, true, frame, false);
    assert_eq!(slots(frame + TABLED_GRACE), [4]);
    // With the re-read: out, and counted.
    let before = TABLED_WRITES[2].load(std::sync::atomic::Ordering::Relaxed);
    heap.tabled_in_as(4, true, frame, true);
    assert_eq!(slots(u64::MAX), []);
    assert!(TABLED_WRITES[2].load(std::sync::atomic::Ordering::Relaxed) > before);
    assert!(!heap.texture_slot_queued(4));
    // A slot not queued: nothing to take out.
    heap.tabled_in_as(5, true, frame, true);
    heap.tabled_in_as(5, true, frame, true);
    assert_eq!(slots(u64::MAX), []);
}

/// The slots due come in their order with what the queue knew of each
/// (a slot uploaded whole and waiting for a look again), as asked slot
/// by slot.
#[test]
fn the_slots_due_come_with_what_is_known_of_them() {
    let mut q = TextureQueue::default();
    for i in 0..4u32 {
        q.written(30 + i, 1, 0, false);
    }
    let write = |q: &TextureQueue, index: u32| q.due(u64::MAX, 100).iter().find(|d| d.0 == index).unwrap().1;
    let w31 = write(&q, 31);
    q.recheck(31, w31, 5, (0x2000, 4096), 9, 0, 2);
    let w32 = write(&q, 32);
    q.later(32, w32, 2, 4);
    let (order, known) = q.due_and_census(u64::MAX).0.ordered(100);
    assert_eq!(order, q.due(u64::MAX, 100));
    assert_eq!(known.len(), order.len());
    for (&(index, _), knew) in order.iter().zip(&known) {
        assert_eq!(*knew, q.checked(index));
    }
    assert_eq!(known.iter().filter(|k| k.is_some()).count(), 1);
    let (order, known) = q.due_and_census(u64::MAX).0.ordered(1);
    assert_eq!((order.len(), known.len()), (1, 1));
}

/// What the pass tells of several slots under one take of the lock ends
/// as told slot by slot.
#[test]
fn slots_told_together_end_as_told_one_at_a_time() {
    let (Some(a), Some(b)) = (HostHeap::new(false, 8), HostHeap::new(false, 8)) else {
        return; // no host GPU
    };
    for heap in [&a, &b] {
        for i in 0..6 {
            heap.queue_texture(i, true, false, 10);
        }
    }
    let due = |heap: &HostHeap, at: u64| heap.texture_slots_due(at, 8).0;
    let handed = due(&a, u64::MAX);
    assert_eq!(handed, due(&b, u64::MAX));
    let w = |i: u32| handed.iter().find(|d| d.0 == i).unwrap().1;
    let what = [
        (0, Told::Done(None)),
        (1, Told::Done(Some((12, 4096)))),
        (2, Told::Recheck(14, (0x1000, 64), 7, 0, 10)),
        (3, Told::Later(10, 4)),
        (4, Told::Held(30)),
        // A write the queue does not hold any more: dropped.
        (5, Told::Done(None)),
    ];
    let mut told: Vec<_> = what.iter().map(|&(i, t)| (i, if i == 5 { 0 } else { w(i) }, 10, t)).collect();
    a.texture_slots_told(&mut told);
    assert!(told.is_empty());
    b.texture_slot_done(0, w(0), None);
    b.texture_slot_done(1, w(1), Some((12, 4096)));
    b.texture_slot_recheck(2, w(2), 14, (0x1000, 64), 7, 0, 10);
    b.texture_slot_later(3, w(3), 10, 4);
    b.texture_slot_held(4, w(4), 30);
    b.texture_slot_done(5, 0, None);
    for at in [10, 11, 12, 14, 30, u64::MAX] {
        assert_eq!(due(&a, at), due(&b, at), "due at {at}");
    }
    for i in 0..6 {
        assert_eq!(a.texture_slot_checked(i), b.texture_slot_checked(i));
        assert_eq!(a.texture_slot_mapped(i), b.texture_slot_mapped(i));
        assert_eq!(a.texture_slot_write(i).map(|w| w != 0), b.texture_slot_write(i).map(|w| w != 0));
    }
}

/// The queue's marks say which slots it holds, by the write of each
/// entry: set by writes and memory made due, kept by looks, uploads in
/// part and makes of a slot it holds, cleared when the slot leaves.
#[test]
fn the_texture_queue_marks_what_it_holds() {
    let marks = std::sync::Arc::new(QueueMarks::new(32));
    let mut q = TextureQueue::with_marks(marks.clone());
    let write = |q: &TextureQueue, index: u32| q.due(u64::MAX, 100).iter().find(|d| d.0 == index).unwrap().1;
    q.written(1, 1, 0, false);
    q.written(2, 1, 0, false);
    let w1 = write(&q, 1);
    assert_eq!(marks.get(1), Some(w1));
    // Made as it is held: the entry and its mark stay.
    q.written(1, 2, 0, true);
    assert_eq!(marks.get(1), Some(w1));
    q.done(1, w1);
    assert_eq!(marks.get(1), Some(0));
    // Written again; a done of the old write changes nothing.
    q.written(1, 3, 0, false);
    let w1b = write(&q, 1);
    q.done(1, w1);
    assert_eq!(marks.get(1), Some(w1b));
    // Made due by memory: the new write is marked.
    q.changed(1, 4, 5);
    assert_eq!(marks.get(1), Some(write(&q, 1)));
    assert_ne!(marks.get(1), Some(w1b));
    // Looks, uploads in part and looks again keep entry and mark.
    let w2 = write(&q, 2);
    q.later(2, w2, 4, 4);
    q.partly(2, w2, 6, 4096);
    q.recheck(2, w2, 8, (0x1000, 4096), 7, 0, 6);
    q.hold(2, w2, 9);
    assert_eq!(marks.get(2), Some(w2));
    q.remove(2);
    assert_eq!(marks.get(2), Some(0));
    assert!(q.take_out(1));
    assert!(!q.take_out(1));
    assert_eq!(marks.get(1), Some(0));
    // Past the marks: not known.
    assert_eq!(marks.get(32), None);
    // A queue made without marks works as one with them.
    let mut plain = TextureQueue::default();
    plain.written(40, 1, 0, false);
    assert!(plain.take_out(40));
}

/// Dense swap-remove, in-place overwrite, cold `checked` (both `print != 0`
/// and `print == 0`) and `mapped` side maps, and lock-free `QueueMarks`
/// shadows (`writes`, `has_held`) all stay strictly consistent.
#[test]
fn dense_texture_queue_invariants_and_cold_maps() {
    let marks = std::sync::Arc::new(QueueMarks::new(64));
    let mut q = TextureQueue::with_marks(marks.clone());
    let check_invariants = |q: &TextureQueue| {
        assert_eq!(q.entries.len(), q.by_slot.len());
        assert_eq!(q.marks.writes(), q.writes);
        assert_eq!(q.marks.has_held(), !q.held.is_empty());
        let mut checked_count = 0usize;
        let mut mapped_count = 0usize;
        for (pos, e) in q.entries.iter().enumerate() {
            assert_eq!(q.by_slot.get(&e.index), Some(&(pos as u32)));
            assert_eq!(q.marks.get(e.index), Some(e.write));
            if e.flags & FLAG_CHECKED != 0 {
                checked_count += 1;
                let c = q.checked.get(&e.index).expect("FLAG_CHECKED must be in checked map");
                assert_ne!(c.2, 0);
            } else {
                assert!(!q.checked.contains_key(&e.index));
            }
            if e.flags & FLAG_MAPPED != 0 {
                mapped_count += 1;
                let &m = q.mapped.get(&e.index).expect("FLAG_MAPPED must be in mapped map");
                assert!(m >= 1);
            } else {
                assert!(!q.mapped.contains_key(&e.index));
            }
        }
        assert_eq!(q.checked.len(), checked_count);
        assert_eq!(q.mapped.len(), mapped_count);
        for at in [0, 5, 10, 25, u64::MAX] {
            assert_eq!(q.due_and_census(at).1, q.census(at));
        }
    };

    for slot in [10u32, 20, 30, 40, 50] {
        q.written(slot, 1, 0, false);
    }
    check_invariants(&q);
    assert!(!marks.has_held());

    // `partly` sets FLAG_MAPPED; `recheck(print != 0)` clears FLAG_MAPPED and sets FLAG_CHECKED.
    let w10 = q.entry(10).unwrap().write;
    q.partly(10, w10, 6, 4096);
    assert_eq!(q.mapped(10), 4096);
    assert_eq!(q.checked(10), None);
    assert!(q.was_uploaded(10));
    check_invariants(&q);

    q.recheck(10, w10, 8, (0x1000, 4096), 0xabc, 1, 5);
    assert_eq!(q.mapped(10), 0);
    assert_eq!(q.checked(10), Some((0x1000, 4096, 0xabc, 1, 5)));
    check_invariants(&q);

    // A partial upload replaces the whole-upload recheck.
    q.partly(10, w10, 9, 8192);
    assert_eq!(q.mapped(10), 8192);
    assert_eq!(q.checked(10), None);
    let (due, known) = q.due_and_census(9).0.ordered(100);
    let pos = due.iter().position(|&(slot, _)| slot == 10).unwrap();
    assert_eq!(known[pos], None);
    check_invariants(&q);

    // In-place overwrite reuses slot position and clears both cold maps.
    let pos10 = q.by_slot[&10];
    q.written(10, 10, 10, false);
    assert_eq!(q.by_slot[&10], pos10);
    assert_eq!(q.mapped(10), 0);
    assert_eq!(q.checked(10), None);
    assert!(!q.was_uploaded(10));
    check_invariants(&q);

    // `recheck` with `print == 0` clears FLAG_CHECKED and removes from cold `checked` map.
    let w20 = q.entry(20).unwrap().write;
    q.recheck(20, w20, 12, (0x2000, 1024), 99, 0, 5);
    assert!(q.checked(20).is_some());
    q.later(20, w20, 12, 4);
    assert_eq!(q.checked(20), None);
    check_invariants(&q);
    q.recheck(20, w20, 13, (0x2000, 1024), 99, 0, 5);
    check_invariants(&q);
    q.recheck(20, w20, 14, (0x2000, 1024), 0, 1, 5);
    assert_eq!(q.checked(20), None);
    assert_eq!(q.entry(20).unwrap().flags & FLAG_CHECKED, 0);
    check_invariants(&q);

    // `hold` / `room` toggle `marks.has_held()`.
    let w30 = q.entry(30).unwrap().write;
    q.hold(30, w30, 100);
    assert!(marks.has_held());
    check_invariants(&q);
    assert_eq!(q.room(10), 1);
    assert!(!marks.has_held());
    check_invariants(&q);

    // `changed` overwrites in place, clears cold maps, and preserves min `due`.
    let w40 = q.entry(40).unwrap().write;
    q.partly(40, w40, 3, 2048);
    let pos40 = q.by_slot[&40];
    q.changed(40, 11, 20);
    assert_eq!(q.by_slot[&40], pos40);
    assert_eq!(q.entry(40).unwrap().due, 3);
    assert_eq!(q.mapped(40), 0);
    check_invariants(&q);

    // Swap-remove from front (moves last element into pos 0), middle, and back.
    let w50 = q.entry(50).unwrap().write;
    q.recheck(50, w50, 5, (0x5000, 512), 55, 0, 2);
    check_invariants(&q);
    assert!(q.take_out(10)); // front
    assert_eq!(marks.get(10), Some(0));
    check_invariants(&q);
    assert!(q.take_out(30)); // middle
    assert_eq!(marks.get(30), Some(0));
    check_invariants(&q);
    assert!(q.take_out(50)); // moved element with checked metadata
    assert_eq!(marks.get(50), Some(0));
    assert_eq!(q.checked(50), None);
    check_invariants(&q);
    assert!(q.take_out(40));
    assert!(q.take_out(20));
    assert!(!q.take_out(20));
    assert!(q.entries.is_empty());
    check_invariants(&q);
}

/// `Due::ordered` truncation matches a naive full-sort reference across
/// `again.len() > max`, `fresh.len() > max`, mixed queues, and edge `max`.
#[test]
fn due_ordered_truncation_matches_full_sort() {
    let reference = |q: &TextureQueue, frame: u64, max: usize| -> (Vec<(u32, u64)>, Vec<Option<Checked>>) {
        let mut again: Vec<(u32, u64, Option<Checked>)> = Vec::new();
        let mut fresh: Vec<(u32, u64)> = Vec::new();
        for e in &q.entries {
            if e.due <= frame {
                let mapped = e.flags & FLAG_MAPPED != 0;
                if e.looks > 0 || mapped {
                    again.push((e.index, e.write, q.checked(e.index)));
                } else {
                    fresh.push((e.index, e.write));
                }
            }
        }
        again.sort_unstable_by_key(|e| std::cmp::Reverse(e.1));
        fresh.sort_unstable_by_key(|e| std::cmp::Reverse(e.1));
        let mut order: Vec<(u32, u64)> = again.iter().map(|&(i, w, _)| (i, w)).collect();
        let mut known: Vec<Option<Checked>> = again.iter().map(|a| a.2).collect();
        let (mut new, mut old) = (0, fresh.len());
        while new < old && order.len() < max {
            order.push(fresh[new]);
            new += 1;
            if new < old && order.len() < max {
                old -= 1;
                order.push(fresh[old]);
            }
        }
        order.truncate(max);
        known.resize(order.len(), None);
        (order, known)
    };

    // Mixed queue: 11 `again` (recheck, partly, later) + 15 `fresh` (`< 16`, calm non-deferred), scrambled write order.
    let mut mixed = TextureQueue::default();
    for i in 0..26u32 {
        mixed.written(100 + i, 1, 0, false);
    }
    // Rewrite a subset to scramble entry order vs write order.
    for i in [3u32, 19, 7, 25, 11, 0, 14] {
        mixed.written(100 + i, 2, 0, false);
    }
    for (k, i) in [0u32, 2, 5, 7, 9, 11, 13, 15, 17, 19, 21].into_iter().enumerate() {
        let slot = 100 + i;
        let w = mixed.entry(slot).unwrap().write;
        match k % 3 {
            0 => mixed.recheck(slot, w, 5, (0x1000 * (u64::from(i) + 1), 4096), u64::from(i) + 1, k as u8, 2),
            1 => mixed.partly(slot, w, 5, 1024 * (u64::from(i) + 1)),
            _ => mixed.later(slot, w, 3, 2),
        }
    }
    for max in 0..=32 {
        let got = mixed.due_and_census(20).0.ordered(max);
        let want = reference(&mixed, 20, max);
        assert_eq!(got, want, "mixed mismatch at max={max}");
    }

    // Pure fresh queue (`fresh.len() > max` for odd/even `max`, `max == 1`, etc.).
    let mut fresh_only = TextureQueue::default();
    for i in 0..23u32 {
        fresh_only.written(200 + ((i * 7) % 23), 1, 0, false);
    }
    for max in 0..=25 {
        let got = fresh_only.due_and_census(10).0.ordered(max);
        let want = reference(&fresh_only, 10, max);
        assert_eq!(got, want, "fresh-only mismatch at max={max}");
    }

    // Pure again queue (`again.len() > max`).
    let mut again_only = TextureQueue::default();
    for i in 0..15u32 {
        again_only.written(300 + i, 1, 0, false);
        let w = again_only.entry(300 + i).unwrap().write;
        again_only.recheck(300 + i, w, 4, (0x8000, 4096), u64::from(i) + 1, 0, 1);
    }
    for max in 0..=17 {
        let got = again_only.due_and_census(10).0.ordered(max);
        let want = reference(&again_only, 10, max);
        assert_eq!(got, want, "again-only mismatch at max={max}");
    }
}

/// `QueueBatch` safety: a deferred `RemoveIf` with a stale write number
/// never removes a newer concurrent write, and batched `Write`/`RemoveIf`
/// sequences match unbatched updates identically.
#[test]
fn queue_batch_remove_if_never_clobbers_newer_write_and_matches_unbatched() {
    let marks = std::sync::Arc::new(QueueMarks::new(32));
    let mut q = TextureQueue::with_marks(marks.clone());
    for slot in 1..=5u32 {
        q.written(slot, 10, 0, false);
    }
    let w2_old = marks.get(2).unwrap();
    let w3_cur = marks.get(3).unwrap();
    let w4_cur = marks.get(4).unwrap();

    // Concurrent newer write on slot 2 before the batch flushes.
    q.written(2, 11, 0, false);
    let w2_new = marks.get(2).unwrap();
    assert_ne!(w2_new, w2_old);

    let mut batch = QueueBatch::default();
    for op in [
        QueueOp::RemoveIf { index: 2, state: 0, write: w2_old, frame: 12 },
        QueueOp::RemoveIf { index: 3, state: 0, write: w3_cur, frame: 12 },
        QueueOp::Write { index: 4, state: 1, frame: 12, due: 0, seen: true },
        QueueOp::Write { index: 6, state: 1, frame: 12, due: 15, seen: false },
    ] {
        batch.seen_bits |= 1u64 << (op.index() & 63);
        batch.ops.push(op);
    }
    assert!(batch.has_slot(2) && batch.has_slot(6) && !batch.has_slot(7));
    batch.apply(&mut q, &[]);
    assert!(batch.ops.is_empty() && batch.seen_bits == 0);

    // Slot 2 survived because `w2_old != w2_new`; slot 3 was removed;
    // slot 4 kept its original write (`seen = true`); slot 6 was inserted.
    assert_eq!(marks.get(2), Some(w2_new));
    assert_eq!(marks.get(3), Some(0));
    assert_eq!(q.entry(3), None);
    assert_eq!(marks.get(4), Some(w4_cur));
    assert_eq!(q.entry(6).map(|e| e.due), Some(15));

    // Full batched vs unbatched parity through `HostHeap::queue_texture_inner`
    // across > `QueueBatch::LIMIT` ops including same-slot transitions.
    let (Some(a), Some(b)) = (HostHeap::new(false, 128), HostHeap::new(false, 128)) else {
        return; // no host GPU
    };
    let mut heap_batch = QueueBatch::default();
    for i in 0..100u32 {
        let slot = i % 80;
        let texture = i % 5 != 0;
        let seen = i % 7 == 0;
        let frame = 50 + u64::from(i / 20);
        a.queue_texture_inner(slot, texture, seen, frame, Some(&mut heap_batch));
        b.queue_texture_inner(slot, texture, seen, frame, None);
    }
    // Same-slot Write -> Remove -> Write within a single un-flushed batch.
    for &(slot, texture, seen) in &[
        (5u32, true, false),
        (5, false, false),
        (6, true, false),
        (6, true, true),
        (6, false, false),
        (6, true, false),
    ] {
        a.queue_texture_inner(slot, texture, seen, 60, Some(&mut heap_batch));
        b.queue_texture_inner(slot, texture, seen, 60, None);
    }
    heap_batch.flush(&a);

    for at in [50, 60, 100, u64::MAX] {
        let (oa, ka, ca) = a.texture_slots_due_known(at, 200);
        let (ob, kb, cb) = b.texture_slots_due_known(at, 200);
        assert_eq!(oa, ob, "order mismatch at frame {at}");
        assert_eq!(ka, kb, "known mismatch at frame {at}");
        assert_eq!(ca, cb, "census mismatch at frame {at}");
    }
    assert_eq!(a.texture_news().0, b.texture_news().0);
    for slot in 0..80u32 {
        assert_eq!(a.texture_slot_write(slot), b.texture_slot_write(slot));
    }
}

/// `VICTORY_DUE_INDEX=1` (`DueBuckets`) must match the default flat
/// `TextureQueue` across randomized mixed operations, including `written`,
/// `remove`, `done`, `later`, `hold`, `room`, `partly`, `recheck`
/// (`print == 0` and `print != 0`), `changed`, and `QueueBatch::apply`.
#[test]
fn due_buckets_matches_flat_texture_queue() {
    let marks_flat = std::sync::Arc::new(QueueMarks::new(128));
    let marks_idx = std::sync::Arc::new(QueueMarks::new(128));
    let mut flat = TextureQueue::with_marks_and_index(marks_flat.clone(), false);
    let mut idx = TextureQueue::with_marks_and_index(marks_idx.clone(), true);

    let check_invariants = |q: &TextureQueue| {
        let b = q.due_buckets.as_ref().expect("indexed queue");
        assert!(q.entries.is_empty() && q.by_slot.is_empty());
        assert_eq!(b.len, b.by_slot.len());
        let mut total = 0usize;
        let mut counts = [0u64; 3];
        let mut checked_count = 0usize;
        let mut mapped_count = 0usize;
        for (&due_frame, bucket) in &b.by_due {
            assert!(!bucket.is_empty(), "empty bucket left in by_due at frame {due_frame}");
            for (pos, e) in bucket.iter().enumerate() {
                total += 1;
                assert_eq!(e.due, due_frame);
                assert_eq!(b.by_slot.get(&e.index), Some(&(due_frame, pos as u32)));
                assert_eq!(q.marks.get(e.index), Some(e.write));
                if let Some(k) = entry_census_kind(e) {
                    counts[k] += 1;
                }
                if e.flags & FLAG_CHECKED != 0 {
                    checked_count += 1;
                    assert!(q.checked.contains_key(&e.index));
                } else {
                    assert!(!q.checked.contains_key(&e.index));
                }
                if e.flags & FLAG_MAPPED != 0 {
                    mapped_count += 1;
                    assert!(q.mapped.contains_key(&e.index));
                } else {
                    assert!(!q.mapped.contains_key(&e.index));
                }
            }
        }
        assert_eq!(total, b.len);
        assert_eq!(counts, b.counts);
        assert_eq!(checked_count, q.checked.len());
        assert_eq!(mapped_count, q.mapped.len());
        assert_eq!(q.marks.writes(), q.writes);
        assert_eq!(q.marks.has_held(), !q.held.is_empty());
    };

    let mut rng = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };

    for step in 0..4000u64 {
        let frame = 10 + step / 15;
        let slot = (next() % 112) as u32;
        let cur_write = flat.entry(slot).map_or(0, |e| e.write);
        let use_write = if next() % 6 == 0 { cur_write.wrapping_add(1) } else { cur_write };
        match next() % 11 {
            0 | 1 => {
                let due = frame + (next() % 8);
                let seen = next() % 3 == 0;
                flat.written(slot, frame, due, seen);
                idx.written(slot, frame, due, seen);
            }
            2 => {
                flat.remove(slot);
                idx.remove(slot);
            }
            3 => {
                flat.done(slot, use_write);
                idx.done(slot, use_write);
            }
            4 => {
                let most = 1 + (next() % 32);
                flat.later(slot, use_write, frame, most);
                idx.later(slot, use_write, frame, most);
            }
            5 => {
                let due = frame + 1 + (next() % 40);
                flat.hold(slot, use_write, due);
                idx.hold(slot, use_write, due);
            }
            6 => {
                let r_flat = flat.room(frame);
                let r_idx = idx.room(frame);
                assert_eq!(r_flat, r_idx);
            }
            7 => {
                let due = frame + (next() % 12);
                let mapped = next() % 65536;
                flat.partly(slot, use_write, due, mapped);
                idx.partly(slot, use_write, due, mapped);
            }
            8 => {
                let due = frame + (next() % 16);
                let print = if next() % 4 == 0 { 0 } else { next() | 1 };
                let looks = (next() % 5) as u8;
                flat.recheck(slot, use_write, due, (0x1000 + u64::from(slot), 4096), print, looks, frame);
                idx.recheck(slot, use_write, due, (0x1000 + u64::from(slot), 4096), print, looks, frame);
            }
            9 => {
                let due = frame + (next() % 10);
                flat.changed(slot, frame, due);
                idx.changed(slot, frame, due);
            }
            _ => {
                let mut b_flat = QueueBatch::default();
                let mut b_idx = QueueBatch::default();
                let op = if next() % 2 == 0 {
                    QueueOp::Write { index: slot, state: 0, frame, due: frame + (next() % 5), seen: next() % 2 == 0 }
                } else {
                    QueueOp::RemoveIf { index: slot, state: 0, write: use_write, frame }
                };
                b_flat.ops.push(op);
                b_idx.ops.push(op);
                // (Every slot in state 0, as the ops say.)
                let states: Vec<std::sync::atomic::AtomicU32> = (0..=slot).map(|_| std::sync::atomic::AtomicU32::new(0)).collect();
                b_flat.apply(&mut flat, &states);
                b_idx.apply(&mut idx, &states);
            }
        }

        if step % 25 == 0 {
            check_invariants(&idx);
            for probe in [0, frame.saturating_sub(2), frame, frame + 5, u64::MAX] {
                let (df, cf) = flat.due_and_census(probe);
                let (di, ci) = idx.due_and_census(probe);
                assert_eq!(cf, ci, "census mismatch at step {step} probe {probe}");
                assert_eq!(flat.census(probe), idx.census(probe), "census() mismatch at step {step}");
                assert_eq!(df.ordered(17), di.ordered(17), "ordered(17) mismatch at step {step}");
                let (df2, _) = flat.due_and_census(probe);
                let (di2, _) = idx.due_and_census(probe);
                assert_eq!(df2.ordered(200), di2.ordered(200), "ordered(200) mismatch at step {step}");
                let mut af = flat.all_due(probe);
                let mut ai = idx.all_due(probe);
                af.sort_unstable();
                ai.sort_unstable();
                assert_eq!(af, ai, "all_due mismatch at step {step}");
            }
            for s in 0..112u32 {
                assert_eq!(flat.checked(s), idx.checked(s));
                assert_eq!(flat.mapped(s), idx.mapped(s));
                assert_eq!(flat.was_uploaded(s), idx.was_uploaded(s));
                assert_eq!(marks_flat.get(s), marks_idx.get(s));
            }
        }
    }
    check_invariants(&idx);
}

/// Verifies `DueBuckets` skips future buckets when nothing is due and
/// recycles empty bucket capacity into `spare`.
#[test]
fn due_buckets_skips_future_and_recycles_spare() {
    let marks = std::sync::Arc::new(QueueMarks::new(32));
    let mut q = TextureQueue::with_marks_and_index(marks, true);
    for slot in 0..16u32 {
        q.written(slot, 10, 50, false);
    }
    let (due_early, census_early) = q.due_and_census(49);
    assert!(due_early.again.is_empty() && due_early.fresh.is_empty());
    assert_eq!(census_early, [16, 0, 0, 0, 0, 0]);
    assert_eq!(q.census(49), census_early);

    // Drain frame 50 completely: bucket is removed and its Vec capacity
    // is retained in `spare` for the next new bucket.
    for slot in 0..16u32 {
        let w = q.entry(slot).unwrap().write;
        q.done(slot, w);
    }
    let buckets = q.due_buckets.as_ref().unwrap();
    assert!(buckets.by_due.is_empty());
    assert!(buckets.spare.as_ref().is_some_and(|v| v.capacity() >= 16));

    // Inserting into frame 51 reuses `spare`.
    q.written(0, 51, 51, false);
    let buckets = q.due_buckets.as_ref().unwrap();
    assert!(buckets.spare.is_none());
    assert!(buckets.by_due[&51].capacity() >= 16);
}

#[test]
fn queue_batch_concurrent_published_writes_and_removes_stay_consistent() {
    use std::sync::{Arc, atomic::Ordering::SeqCst};

    let Some(heap) = HostHeap::new(false, 64).map(Arc::new) else {
        return; // no host GPU
    };
    std::thread::scope(|s| {
        for tid in 0..8u32 {
            let heap = heap.clone();
            s.spawn(move || {
                let mut batch = QueueBatch::default();
                let mut x = 0x9e37_79b9u32.wrapping_mul(tid + 1);
                for iter in 0..2000u32 {
                    x = x.wrapping_mul(1664525).wrapping_add(1013904223);
                    let slot = (x >> 16) % 32;
                    let texture = (x & 1) != 0;
                    let seen = (x & 2) != 0;
                    let use_batch = (tid & 1) == 0 || (x & 4) != 0;
                    let frame = 100 + u64::from(iter / 250);
                    {
                        let _held = heap.made.lock(slot);
                        heap.queue_texture_inner(
                            slot,
                            texture,
                            seen,
                            frame,
                            use_batch.then_some(&mut batch),
                        );
                    }
                    if iter % 17 == 0 {
                        batch.flush(&heap);
                    }
                }
                batch.flush(&heap);
            });
        }
    });
    let textures = heap.textures.lock().unwrap_or_else(|e| e.into_inner());
    for slot in 0..32u32 {
        let want_queued = (heap.slot_state[slot as usize].load(SeqCst) & 1) != 0;
        let in_queue = textures.entry(slot).is_some();
        let marked = heap.marks.get(slot).unwrap_or(0) != 0;
        assert_eq!(in_queue, want_queued, "slot {slot} queue presence mismatch");
        assert_eq!(marked, want_queued, "slot {slot} mark presence mismatch");
    }
}

#[test]
fn dynamic_slots_are_held_until_released() {
    let Some(heap) = HostHeap::new(false, 4) else {
        return; // no host GPU
    };
    let a = heap.dynamic(heap.dynamic - 100).unwrap();
    let b = heap.dynamic(60).unwrap();
    assert_eq!((a, b), (4, 4 + heap.dynamic - 100));
    // 40 left at the end: 50 do not fit until something is given back.
    assert_eq!(heap.dynamic(50), None);
    heap.release(heap.id(), a, 50, true);
    assert_eq!(heap.dynamic(50), Some(4));
    assert_eq!(heap.dynamic(40), Some(4 + heap.dynamic - 40));
}

#[test]
fn dynamic_slots_are_given_back_only_to_the_heap_that_took_them() {
    let (Some(a), Some(b)) = (HostHeap::new(false, 4), HostHeap::new(false, 4)) else {
        return; // no host GPU
    };
    assert_ne!(a.id(), b.id());
    let first = a.dynamic(2).unwrap();
    let after_alloc = a.free.load(std::sync::atomic::Ordering::Relaxed);
    a.release(b.id(), first, 2, true);
    assert_eq!(
        a.free.load(std::sync::atomic::Ordering::Relaxed),
        after_alloc,
        "releasing with another heap's identity must not free slots"
    );
    a.release(a.id(), first, 2, true);
    assert_eq!(a.free.load(std::sync::atomic::Ordering::Relaxed), after_alloc + 2);
}

#[test]
fn releasing_dynamic_slots_removes_only_their_resource_owners() {
    let (Some(host), Some(heap)) = (host(), HostHeap::new(false, 4)) else {
        eprintln!("no host descriptor heap; skipped");
        return;
    };
    let (buffer, _) = host.upload_buffer(256).expect("upload buffer");
    let first = heap.dynamic(2).expect("two dynamic slots");
    for slot in [0, first, first + 1] {
        heap.keep_ref(slot, Some(&buffer));
        assert!(heap.kept_in(slot).is_some());
    }

    heap.release(heap.id().wrapping_add(1), first, 1, true);
    assert!(heap.kept_in(first).is_some());
    heap.release(heap.id(), first, 1, true);
    assert!(heap.kept_in(first).is_none());

    heap.release(heap.id(), first, 1, true);
    assert!(heap.kept_in(0).is_some());
    assert!(heap.kept_in(first + 1).is_some());
    heap.release(heap.id(), first + 1, 1, true);
    assert!(heap.kept_in(first + 1).is_none());

    let attached = heap.dynamic(1).expect("a dynamic slot");
    heap.keep_ref(attached, Some(&buffer));
    heap.release(heap.id(), attached, 1, false);
    assert!(heap.kept_in(attached).is_some());
}

#[test]
fn dynamic_search_can_find_a_run_across_the_cursor() {
    let Some(heap) = HostHeap::new(false, 4) else {
        eprintln!("no host descriptor heap; skipped");
        return;
    };
    let first = heap.dynamic(1).unwrap();
    let left = heap.dynamic(2).unwrap();
    let right = heap.dynamic(2).unwrap();
    let rest = heap.dynamic(heap.dynamic - 5).unwrap();
    assert_eq!((first, left, right, rest), (4, 5, 7, 9));

    // Reallocating the left half puts the cursor back in the middle.
    heap.release(heap.id(), left, 2, true);
    assert_eq!(heap.dynamic(2), Some(left));
    heap.release(heap.id(), left, 2, true);
    heap.release(heap.id(), right, 2, true);
    assert_eq!(heap.dynamic(4), Some(left));
    assert_eq!(heap.dynamic(1), None);

    // A free slot at each physical end does not form a two-slot range.
    heap.release(heap.id(), first, 1, true);
    let last = first + heap.dynamic - 1;
    heap.release(heap.id(), last, 1, true);
    assert_eq!(heap.dynamic(2), None);
}

#[test]
fn guest_view_addresses_follow_title_records_and_deferred_copies() {
    let Some(heap) = HostHeap::new(false, 2) else { return };
    let (_, _, data) = heap.strides.as_ref().expect("mapped view metadata");
    let entry = |index: usize| {
        assert!(index <= heap.count as usize + 1);
        // SAFETY: header, title slots and sentinel in the mapped upload buffer.
        unsafe {
            ((*data as *const u8).add(VIEW_ADDRESSES_OFFSET as usize) as *const u64)
                .add(index).read_volatile()
        }
    };
    let record = |view| {
        let [i, generation] = crate::descriptor::words_for(view);
        [VIEW_TAG, i, generation]
    };
    let acceleration = |address: u64| {
        let mut desc = [0; 10];
        desc[1] = D3D12_SRV_DIMENSION_RAYTRACING_ACCELERATION_STRUCTURE.0 as u32;
        desc[4] = address as u32;
        desc[5] = (address >> 32) as u32;
        record(View::Shader(0, Some(desc)))
    };
    let address = 0x0000_0012_3456_7800;
    let structure = acceleration(address);
    let constant = record(View::Constant(0x0000_0010_4321_0000, 256));
    let empty = [0u32; 3];
    assert_eq!([entry(0), entry(1), entry(2), entry(3)], [2, 0, 0, 0]);
    heap.mirror(1, structure.as_ptr() as u64, false);
    assert_eq!(entry(2), address);

    // Change just the logical record while its physical descriptor is deferred.
    heap.copied_view_address(1, constant.as_ptr() as u64);
    assert_eq!(entry(2), 0x0000_0010_4321_0000);
    heap.mirror(1, structure.as_ptr() as u64, false);
    assert_eq!(entry(2), address);
    heap.mirror(1, empty.as_ptr() as u64, false);
    assert_eq!(entry(2), 0);

    let mut resource = [0; 14];
    resource[0] = 1;
    let mut desc = [0; 16];
    desc[1] = 1; // buffer SRV, first element 3, stride 16
    desc[4] = 3;
    desc[7] = 16;
    desc[10] = address as u32;
    desc[11] = (address >> 32) as u32;
    let placed = record(View::Placed(false, resource, desc));
    heap.copied_view_address(0, placed.as_ptr() as u64);
    assert_eq!(entry(1), address + 48);
    assert!(!heap.shows_none(0));
    heap.mirror(0, empty.as_ptr() as u64, false);
    assert!(heap.shows_none(0));
    assert_eq!([entry(1), entry(2), entry(3)], [0, 0, 0]);
}

#[test]
fn dynamic_slots_populate_and_clear_stride_table() {
    use victory_shader::emit::{VIEW_INTEGER, VIEW_SIGNED};
    let Some(heap) = HostHeap::new(false, 4) else {
        return; // no host GPU
    };
    let Some((_, _, data)) = heap.strides else {
        panic!("view heap should allocate strides table");
    };
    let read_stride = |slot: u32| -> u32 {
        // SAFETY: inside `SLOT_STRIDES_COUNT` mapping of `heap.strides`.
        unsafe { *(data as *const u32).add(slot as usize) }
    };
    let memory = vec![0u64; 1 << 11];
    let addr = (memory.as_ptr() as u64).next_multiple_of(4096);
    let placed_typed = |uav: bool, dxgi_fmt: u32, elems: u32| {
        let resource: [u32; 14] = [1, 0, 0, 0, 4096, 0, 1, 1 | 1 << 16, 0, 1, 0, 1, 0, 0];
        let mut desc = [0u32; 16];
        // [format, dim=1 (buffer), mapping/pad, ..., num_elements @6, stride @7, flags @8]
        let words = if uav {
            [dxgi_fmt, 1, 0, 0, elems, 0, 0, 0, 0, 0]
        } else {
            [dxgi_fmt, 1, 5768, 0, 0, 0, elems, 0, 0, 0]
        };
        desc[..10].copy_from_slice(&words);
        (desc[10], desc[11]) = (addr as u32, (addr >> 32) as u32);
        View::Placed(uav, resource, desc)
    };

    let s0 = heap.dynamic(4).unwrap();
    // R16G16B16A16_UINT (12): 8 bytes + VIEW_INTEGER
    let u16x4 = placed_typed(true, 12, 64);
    heap.make_at(s0, &u16x4);
    assert_eq!(read_stride(s0), 8 | VIEW_INTEGER);

    // R16_SINT (59): 2 bytes + VIEW_INTEGER | VIEW_SIGNED
    let s16 = placed_typed(false, 59, 64);
    heap.make_at(s0 + 1, &s16);
    assert_eq!(read_stride(s0 + 1), 2 | VIEW_INTEGER | VIEW_SIGNED);

    // R16G16B16A16_FLOAT (10): 8 bytes, no integer bits
    let f16x4 = placed_typed(true, 10, 64);
    heap.make_at(s0 + 2, &f16x4);
    assert_eq!(read_stride(s0 + 2), 8);

    // Clearing / nulling / raw views overwrite stale bits cleanly.
    heap.make_null(s0);
    assert_eq!(read_stride(s0), 0);
    heap.null_raw_at(s0 + 1);
    assert_eq!(read_stride(s0 + 1), 0);
    heap.null_raw_uav_at(s0 + 2);
    assert_eq!(read_stride(s0 + 2), 0);

    // `make_listed` (both cold creation and cached copy hit) must populate strides.
    let mut slot_mem = [0u32; 8];
    crate::descriptor::record(slot_mem.as_mut_ptr() as u64, u16x4);
    let rec = [slot_mem[0], slot_mem[1], slot_mem[2]];
    assert!(heap.make_listed(0x1234, rec, s0).is_some());
    assert_eq!(read_stride(s0), 8 | VIEW_INTEGER);
    heap.make_null(s0 + 3);
    assert_eq!(read_stride(s0 + 3), 0);
    assert!(heap.make_listed(0x1234, rec, s0 + 3).is_some());
    assert_eq!(read_stride(s0 + 3), 8 | VIEW_INTEGER);
}

/// Regression test for the `null < PORTABLE_VIEWS` off-by-one bug: on
/// NVIDIA `probe_view_limit` sets `null = PORTABLE_VIEWS - 1 = 999_999`.
#[test]
fn dynamic_slots_for_portable_and_uncapped_hosts() {
    let nvidia_null = PORTABLE_VIEWS - 1;
    assert_eq!(dynamic_slots_for(1_000_000, nvidia_null, None), (PORTABLE_DYNAMIC_DEFAULT, false));
    assert_eq!(dynamic_slots_for(1_048_576, nvidia_null, None), (PORTABLE_DYNAMIC_DEFAULT, false));
    assert_eq!(dynamic_slots_for(1_000_000, nvidia_null, Some(393_216)), (393_216, false));
    assert_eq!(dynamic_slots_for(1_000_000, nvidia_null, Some(524_288)), (524_288, false));
    assert_eq!(
        dynamic_slots_for(1_000_000, nvidia_null, Some(900_000)),
        (PORTABLE_DYNAMIC_CAP, true)
    );
    assert_eq!(dynamic_slots_for(600_000, nvidia_null, None), (PORTABLE_DYNAMIC_DEFAULT, false));
    assert_eq!(dynamic_slots_for(4, nvidia_null, None), (PORTABLE_DYNAMIC_CAP, false));

    let amd_null = UNCAPPED_VIEWS - 1;
    assert_eq!(dynamic_slots_for(1_000_000, amd_null, None), (DYNAMIC << 2, false));
    assert_eq!(dynamic_slots_for(1_000_000, amd_null, Some(524_288)), (524_288, false));

    assert_eq!(dynamic_slots_for(4, 0, None), (DYNAMIC, false));
    assert_eq!(dynamic_slots_for(4, 0, Some(393_216)), (393_216, false));
}

/// End-to-end `HostHeap` creation regression test under the NVIDIA
/// `PORTABLE_VIEWS` cap (`null == 999_999`).
#[test]
fn host_heap_honors_dynamic_slots_within_portable_views_cap() {
    let nvidia_null = PORTABLE_VIEWS - 1;
    let Some(default_heap) = HostHeap::new_with(false, 1_000_000, Some(nvidia_null), None)
    else {
        return;
    };
    // SAFETY: live heap query.
    assert_eq!(unsafe { default_heap.heap.GetDesc().NumDescriptors }, PORTABLE_VIEWS);
    assert_eq!(default_heap.dynamic, PORTABLE_DYNAMIC_DEFAULT);
    assert_eq!(default_heap.count, nvidia_null - PORTABLE_DYNAMIC_DEFAULT);

    let raised = HostHeap::new_with(false, 1_000_000, Some(nvidia_null), Some(393_216))
        .expect("PORTABLE_VIEWS heap with 393,216 dynamic slots");
    // SAFETY: live heap query.
    assert_eq!(unsafe { raised.heap.GetDesc().NumDescriptors }, PORTABLE_VIEWS);
    assert_eq!(raised.dynamic, 393_216);
    assert_eq!(raised.count, nvidia_null - 393_216);
    assert_eq!(raised.dynamic(393_216), Some(raised.count));
    assert_eq!(raised.dynamic(1), None);

    let capped = HostHeap::new_with(false, 1_000_000, Some(nvidia_null), Some(900_000))
        .expect("PORTABLE_VIEWS heap with capped dynamic slots");
    assert_eq!(capped.dynamic, PORTABLE_DYNAMIC_CAP);
    assert_eq!(capped.count, nvidia_null - PORTABLE_DYNAMIC_CAP);
    assert_eq!(capped.dynamic(PORTABLE_DYNAMIC_CAP), Some(capped.count));
}

/// Subprocess regression test running real `HostHeap::new(false, 1_000_000)`
/// with `VICTORY_DYNAMIC_SLOTS=393216` in the environment.
#[test]
fn host_heap_new_honors_env_dynamic_slots_on_host_device() {
    const CHILD: &str = "VICTORY_TEST_DYNAMIC_SLOTS_CHILD";
    if std::env::var_os(CHILD).is_some() {
        if let Some(heap) = HostHeap::new(false, 1_000_000) {
            println!("\nheap-dynamic={} heap-count={}", heap.dynamic, heap.count);
        } else {
            println!("\nheap-none");
        }
        return;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "host_heap_new_honors_env_dynamic_slots_on_host_device",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD, "1")
        .env("VICTORY_DYNAMIC_SLOTS", "393216")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    if stdout.contains("heap-none") {
        return;
    }
    let stats = stdout
        .split_once("heap-dynamic=")
        .map(|(_, rest)| rest.lines().next().unwrap_or(rest))
        .unwrap_or_else(|| panic!("child output missing heap stats: {stdout}"));
    assert!(
        stats.starts_with("393216 "),
        "HostHeap::new ignored VICTORY_DYNAMIC_SLOTS=393216: heap-dynamic={stats}"
    );
}

/// D3D12 hardware + WARP OOB raw-view clamp test exercising `raw_view_range`
/// and `HostHeap::{raw_at, raw_uav_at}` with zero D3D12 debug layer errors.
#[test]
fn raw_view_clamp_bounds_srv_and_uav_on_hardware_and_warp() {
    use crate::host::transition;
    use crate::indirect::tests::WarpHarness;
    use windows::core::{Interface, s};

    const SHADER: &str = r#"
#define RS "DescriptorTable(SRV(t0), UAV(u0), UAV(u1))"
ByteAddressBuffer src : register(t0);
RWByteAddressBuffer dst : register(u0);
RWByteAddressBuffer out_buf : register(u1);
[RootSignature(RS)]
[numthreads(4, 1, 1)]
void main(uint3 tid : SV_DispatchThreadID) {
uint i = tid.x;
out_buf.Store(i * 4, src.Load(i * 4));
dst.Store(i * 4, 0x11111111u * (i + 1));
}
"#;
    let debug = cfg!(feature = "diagnostics") && crate::switch::on("VICTORY_D3D12_DEBUG");
    if debug {
        let _ = host();
    }
    let code = crate::host::compile(SHADER, s!("main"), s!("cs_5_1"))
        .expect("raw clamp test shader compiles");

    let mut ran = 0;
    for (label, software) in [("hardware", false), ("warp", true)] {
        let Some(mut harness) = WarpHarness::on(software) else {
            eprintln!("no {label} D3D12 device; skipped");
            continue;
        };
        // SAFETY: plain D3D12 test resource, descriptor, and dispatch setup.
        unsafe {
            if let Ok(queue) = harness.device.cast::<ID3D12InfoQueue>() {
                queue.ClearStoredMessages();
            }
            let root: ID3D12RootSignature =
                harness.device.CreateRootSignature(0, &code).unwrap();
            let pso_desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&Some(root.clone())),
                CS: D3D12_SHADER_BYTECODE {
                    pShaderBytecode: code.as_ptr().cast(),
                    BytecodeLength: code.len(),
                },
                ..Default::default()
            };
            let pso: ID3D12PipelineState =
                harness.device.CreateComputePipelineState(&pso_desc).unwrap();

            let make_buf = |heap_type, width, flags, state| -> ID3D12Resource {
                let mut res: Option<ID3D12Resource> = None;
                harness
                    .device
                    .CreateCommittedResource(
                        &D3D12_HEAP_PROPERTIES {
                            Type: heap_type,
                            ..Default::default()
                        },
                        D3D12_HEAP_FLAG_NONE,
                        &D3D12_RESOURCE_DESC {
                            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                            Width: width,
                            Height: 1,
                            DepthOrArraySize: 1,
                            MipLevels: 1,
                            SampleDesc: DXGI_SAMPLE_DESC {
                                Count: 1,
                                Quality: 0,
                            },
                            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                            Flags: flags,
                            ..Default::default()
                        },
                        state,
                        None,
                        &mut res,
                    )
                    .unwrap();
                res.unwrap()
            };

            let src_buf = make_buf(
                D3D12_HEAP_TYPE_DEFAULT,
                100,
                D3D12_RESOURCE_FLAG_NONE,
                D3D12_RESOURCE_STATE_COPY_DEST,
            );
            let dst_buf = make_buf(
                D3D12_HEAP_TYPE_DEFAULT,
                100,
                D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                D3D12_RESOURCE_STATE_COPY_DEST,
            );
            let out_buf = make_buf(
                D3D12_HEAP_TYPE_DEFAULT,
                64,
                D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            );
            let upload_src = make_buf(
                D3D12_HEAP_TYPE_UPLOAD,
                256,
                D3D12_RESOURCE_FLAG_NONE,
                D3D12_RESOURCE_STATE_GENERIC_READ,
            );
            let upload_dst = make_buf(
                D3D12_HEAP_TYPE_UPLOAD,
                256,
                D3D12_RESOURCE_FLAG_NONE,
                D3D12_RESOURCE_STATE_GENERIC_READ,
            );
            let readback = make_buf(
                D3D12_HEAP_TYPE_READBACK,
                256,
                D3D12_RESOURCE_FLAG_NONE,
                D3D12_RESOURCE_STATE_COPY_DEST,
            );

            let mut up_src_ptr = std::ptr::null_mut();
            upload_src.Map(0, None, Some(&mut up_src_ptr)).unwrap();
            let mut up_dst_ptr = std::ptr::null_mut();
            upload_dst.Map(0, None, Some(&mut up_dst_ptr)).unwrap();
            for i in 0..25u32 {
                up_src_ptr.cast::<u32>().add(i as usize).write(0xAAAA_0000 + i);
                up_dst_ptr.cast::<u32>().add(i as usize).write(0x5555_0000 + i);
            }

            let heap: ID3D12DescriptorHeap = harness
                .device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    NumDescriptors: 3,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                    NodeMask: 0,
                })
                .unwrap();
            let step = harness
                .device
                .GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV)
                as usize;
            let cpu0 = heap.GetCPUDescriptorHandleForHeapStart();
            let cpu_at = |i: usize| D3D12_CPU_DESCRIPTOR_HANDLE {
                ptr: cpu0.ptr + i * step,
            };

            harness.list.CopyBufferRegion(&src_buf, 0, &upload_src, 0, 100);
            crate::barstat::rb(&harness.list, &[transition(
                &src_buf,
                D3D12_RESOURCE_STATE_COPY_DEST,
                D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
            )]);
            harness.submit_and_wait();

            let out_uav = D3D12_UNORDERED_ACCESS_VIEW_DESC {
                Format: DXGI_FORMAT_R32_TYPELESS,
                ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
                Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                    Buffer: D3D12_BUFFER_UAV {
                        FirstElement: 0,
                        NumElements: 16,
                        Flags: D3D12_BUFFER_UAV_FLAG_RAW,
                        ..Default::default()
                    },
                },
            };
            harness.device.CreateUnorderedAccessView(
                &out_buf,
                None::<&ID3D12Resource>,
                Some(&out_uav),
                cpu_at(2),
            );

            let cases: &[(&str, u64, u64, [u32; 4], &[(usize, u32)])] = &[
                (
                    "shortened_tail",
                    96,
                    16,
                    [0xAAAA_0018, 0, 0, 0],
                    &[(24, 0x1111_1111)],
                ),
                ("past_end", 112, 16, [0, 0, 0, 0], &[]),
                ("unaligned", 4, 16, [0, 0, 0, 0], &[]),
                (
                    "in_bounds",
                    16,
                    16,
                    [0xAAAA_0004, 0xAAAA_0005, 0xAAAA_0006, 0xAAAA_0007],
                    &[
                        (4, 0x1111_1111),
                        (5, 0x2222_2222),
                        (6, 0x3333_3333),
                        (7, 0x4444_4444),
                    ],
                ),
            ];

            let local_srv_counts = [const { AtomicU64::new(0) }; 4];
            let local_uav_counts = [const { AtomicU64::new(0) }; 4];

            for &(case_name, offset, len, want_read, want_writes) in cases {
                match raw_view_range(&src_buf, offset, len, &local_srv_counts) {
                    Some(r) => {
                        let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
                            Format: DXGI_FORMAT_R32_TYPELESS,
                            ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                                Buffer: D3D12_BUFFER_SRV {
                                    FirstElement: r.first,
                                    NumElements: r.elements,
                                    StructureByteStride: 0,
                                    Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                                },
                            },
                        };
                        harness
                            .device
                            .CreateShaderResourceView(&src_buf, Some(&desc), cpu_at(0));
                    }
                    None => {
                        let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
                            Format: DXGI_FORMAT_R32_TYPELESS,
                            ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                                Buffer: D3D12_BUFFER_SRV {
                                    NumElements: 1,
                                    Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                                    ..Default::default()
                                },
                            },
                        };
                        harness.device.CreateShaderResourceView(
                            None::<&ID3D12Resource>,
                            Some(&desc),
                            cpu_at(0),
                        );
                    }
                }
                match raw_view_range(&dst_buf, offset, len, &local_uav_counts) {
                    Some(r) => {
                        let desc = D3D12_UNORDERED_ACCESS_VIEW_DESC {
                            Format: DXGI_FORMAT_R32_TYPELESS,
                            ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
                            Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                                Buffer: D3D12_BUFFER_UAV {
                                    FirstElement: r.first,
                                    NumElements: r.elements,
                                    StructureByteStride: 0,
                                    CounterOffsetInBytes: 0,
                                    Flags: D3D12_BUFFER_UAV_FLAG_RAW,
                                },
                            },
                        };
                        harness.device.CreateUnorderedAccessView(
                            &dst_buf,
                            None::<&ID3D12Resource>,
                            Some(&desc),
                            cpu_at(1),
                        );
                    }
                    None => {
                        let desc = D3D12_UNORDERED_ACCESS_VIEW_DESC {
                            Format: DXGI_FORMAT_R32_TYPELESS,
                            ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
                            Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                                Buffer: D3D12_BUFFER_UAV {
                                    NumElements: 1,
                                    Flags: D3D12_BUFFER_UAV_FLAG_RAW,
                                    ..Default::default()
                                },
                            },
                        };
                        harness.device.CreateUnorderedAccessView(
                            None::<&ID3D12Resource>,
                            None::<&ID3D12Resource>,
                            Some(&desc),
                            cpu_at(1),
                        );
                    }
                }

                harness.list.CopyBufferRegion(&dst_buf, 0, &upload_dst, 0, 100);
                crate::barstat::rb(&harness.list, &[transition(
                    &dst_buf,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                )]);

                harness.list.SetDescriptorHeaps(&[Some(heap.clone())]);
                harness.list.SetComputeRootSignature(&root);
                harness.list.SetPipelineState(&pso);
                harness.list.SetComputeRootDescriptorTable(
                    0,
                    heap.GetGPUDescriptorHandleForHeapStart(),
                );
                harness.list.Dispatch(1, 1, 1);

                crate::barstat::rb(&harness.list, &[
                    transition(
                        &out_buf,
                        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                        D3D12_RESOURCE_STATE_COPY_SOURCE,
                    ),
                    transition(
                        &dst_buf,
                        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                        D3D12_RESOURCE_STATE_COPY_SOURCE,
                    ),
                ]);
                harness.list.CopyBufferRegion(&readback, 0, &out_buf, 0, 16);
                harness.list.CopyBufferRegion(&readback, 16, &dst_buf, 0, 100);
                crate::barstat::rb(&harness.list, &[
                    transition(
                        &out_buf,
                        D3D12_RESOURCE_STATE_COPY_SOURCE,
                        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    ),
                    transition(
                        &dst_buf,
                        D3D12_RESOURCE_STATE_COPY_SOURCE,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                    ),
                ]);
                harness.submit_and_wait();

                let mut rb_ptr = std::ptr::null_mut();
                readback.Map(0, None, Some(&mut rb_ptr)).unwrap();
                let got_read = std::slice::from_raw_parts(rb_ptr.cast::<u32>(), 4);
                assert_eq!(got_read, want_read, "{label} {case_name}: SRV read mismatch");
                let got_dst = std::slice::from_raw_parts(rb_ptr.cast::<u32>().add(4), 25);
                for (idx, &val) in got_dst.iter().enumerate() {
                    let expected = want_writes
                        .iter()
                        .find(|&&(w_idx, _)| w_idx == idx)
                        .map_or(0x5555_0000 + idx as u32, |&(_, w_val)| w_val);
                    assert_eq!(val, expected, "{label} {case_name}: dst dword {idx} mismatch");
                }
                readback.Unmap(0, None);
            }

            assert_eq!(
                local_srv_counts.each_ref().map(|c| c.load(Ordering::Relaxed)),
                [1, 1, 0, 1],
                "{label}: SRV clamp counts"
            );
            assert_eq!(
                local_uav_counts.each_ref().map(|c| c.load(Ordering::Relaxed)),
                [1, 1, 0, 1],
                "{label}: UAV clamp counts"
            );

            if let Ok(queue) = harness.device.cast::<ID3D12InfoQueue>() {
                let mut severities = [
                    D3D12_MESSAGE_SEVERITY_CORRUPTION,
                    D3D12_MESSAGE_SEVERITY_ERROR,
                ];
                let filter = D3D12_INFO_QUEUE_FILTER {
                    AllowList: D3D12_INFO_QUEUE_FILTER_DESC {
                        NumSeverities: severities.len() as u32,
                        pSeverityList: severities.as_mut_ptr(),
                        ..Default::default()
                    },
                    ..Default::default()
                };
                queue.PushRetrievalFilter(&filter).unwrap();
                assert_eq!(
                    queue.GetNumStoredMessagesAllowedByRetrievalFilter(),
                    0,
                    "{label}: D3D12 debug layer errors"
                );
                queue.PopRetrievalFilter();
            } else {
                assert!(
                    !debug,
                    "{label}: expected D3D12 info queue under VICTORY_D3D12_DEBUG=1"
                );
            }
        }
        ran += 1;
    }
    assert!(ran > 0, "no D3D12 device available for raw view clamp test");

    if let (Some(h), Some(host_dev)) = (HostHeap::new(false, 4), host())
        && let Some(buf) = host_dev.uav_buffer(100)
    {
        let before = raw_view_counts();
        let slot = h.dynamic(2).expect("two dynamic slots");
        for (off, len) in [(112, 16), (96, 16), (0, 1), (4, 16)] {
            h.raw_at(slot, &buf, off, len);
            h.raw_uav_at(slot + 1, &buf, off, len);
        }
        let after = raw_view_counts();
        for kind in 0..2 {
            for cut in 0..4 {
                assert!(
                    after[kind][cut] > before[kind][cut],
                    "raw_view_counts()[{kind}][{cut}] did not increment: before={before:?} after={after:?}"
                );
            }
        }
        h.release(h.id(), slot, 2, true);
    }
}

#[test]
fn away_retries_defer_behind_fresh_burst_and_do_not_inflate_fresh_range() {
    for indexed in [false, true] {
        let mut q = TextureQueue::with_marks_and_index(std::sync::Arc::new(QueueMarks::new(512)), indexed);
        // 100 previously-unmapped `Away` slots (`looks > 0` via `later`).
        for slot in 0..100u32 {
            let w = q.written_returning(slot, 1, 1, false).expect("fresh write");
            q.later(slot, w, 1, 2);
        }
        // 80 genuinely brand-new fresh slots (`>= 64` triggers burst deferral).
        for slot in 200..280u32 {
            q.written(slot, 5, 5, false);
        }
        let (due, _) = q.due_and_census(5);
        assert_eq!(due.away.len(), 100, "indexed={indexed}");
        assert_eq!(due.fresh.len(), 80, "indexed={indexed}");
        let (order, _, fresh_range) = due.ordered_with_fresh(120);
        // All 80 genuinely brand-new fresh slots MUST come before the 100 Away retries.
        assert_eq!(fresh_range, 0..80, "indexed={indexed}");
        assert!(order[fresh_range.clone()].iter().all(|&(s, _)| (200..280).contains(&s)));
        assert!(order[80..].iter().all(|&(s, _)| s < 100));
    }
}

#[test]
fn large_away_backlog_defers_behind_even_small_fresh_batches_and_changed_soon_works_when_indexed() {
    for indexed in [false, true] {
        let mut q = TextureQueue::with_marks_and_index(std::sync::Arc::new(QueueMarks::new(1024)), indexed);
        // 300 previously-unmapped `Away` slots (`>= 256` cold backlog).
        for slot in 0..300u32 {
            let w = q.written_returning(slot, 1, 1, false).expect("fresh write");
            q.later(slot, w, 1, 2);
        }
        // Only 4 genuinely brand-new map textures arrive this frame + 1 `changed_soon` slot.
        for slot in 500..504u32 {
            q.written(slot, 5, 5, false);
        }
        q.changed_soon(600, 5, 5);
        let (due, _) = q.due_and_census(5);
        assert_eq!(due.again.len(), 1, "changed_soon must populate FLAG_SOON -> again (indexed={indexed})");
        assert_eq!(due.fresh.len(), 4, "indexed={indexed}");
        assert_eq!(due.away.len(), 300, "indexed={indexed}");
        let (order, _, fresh_range) = due.ordered_with_fresh(32);
        // Order: slot 600 (`FLAG_SOON`), then the 4 fresh slots, then `away` retries.
        assert_eq!(order[0].0, 600, "indexed={indexed}");
        assert_eq!(fresh_range, 1..5, "indexed={indexed}");
        assert!(order[fresh_range].iter().all(|&(s, _)| (500..504).contains(&s)));
        assert!(order[5..].iter().all(|&(s, _)| s < 300));
    }
}

#[test]
fn speculative_rechecks_defer_behind_fresh_at_16_threshold() {
    for indexed in [false, true] {
        // At 16 fresh slots, FLAG_CHECKED speculative rechecks defer behind fresh.
        let mut q = TextureQueue::with_marks_and_index(std::sync::Arc::new(QueueMarks::new(512)), indexed);
        for slot in 0..20u32 {
            let w = q.written_returning(slot, 1, 1, false).expect("write");
            q.recheck(slot, w, 5, (0x1000 * (u64::from(slot) + 1), 4096), u64::from(slot) + 1, 0, 1);
        }
        for slot in 100..116u32 {
            q.written(slot, 5, 5, false);
        }
        let (due, _) = q.due_and_census(5);
        let (order, known, fresh_range) = due.ordered_with_fresh(64);
        assert_eq!(fresh_range, 0..16, "16 fresh slots must preempt FLAG_CHECKED rechecks (indexed={indexed})");
        assert!(order[..16].iter().all(|&(s, _)| (100..116).contains(&s)));
        assert!(known[..16].iter().all(Option::is_none));
        assert!(order[16..].iter().all(|&(s, _)| s < 20));
        assert!(known[16..].iter().all(Option::is_some));

        // At 15 fresh slots (and cold backlog < 256), FLAG_CHECKED rechecks remain ahead of fresh.
        let mut calm = TextureQueue::with_marks_and_index(std::sync::Arc::new(QueueMarks::new(512)), indexed);
        for slot in 0..10u32 {
            let w = calm.written_returning(slot, 1, 1, false).expect("write");
            calm.recheck(slot, w, 5, (0x1000 * (u64::from(slot) + 1), 4096), u64::from(slot) + 1, 0, 1);
        }
        for slot in 100..115u32 {
            calm.written(slot, 5, 5, false);
        }
        let (due_calm, _) = calm.due_and_census(5);
        let (order_calm, known_calm, fresh_range_calm) = due_calm.ordered_with_fresh(64);
        assert_eq!(fresh_range_calm, 10..25, "15 fresh slots stay calm when cold < 256 (indexed={indexed})");
        assert!(order_calm[..10].iter().all(|&(s, _)| s < 10));
        assert!(known_calm[..10].iter().all(Option::is_some));
    }
}

#[test]
fn integer_texture_views_publish_view_integer_flags_without_stride() {
    use victory_shader::emit::{VIEW_CONSTANT, VIEW_INTEGER, VIEW_SIGNED, VIEW_STRIDE_BITS};

    let make_tex_srv = |fmt: u32| {
        let mut desc = [0u32; 10];
        desc[0] = fmt;
        desc[1] = 4; // D3D12_SRV_DIMENSION_TEXTURE2D
        View::Shader(0, Some(desc))
    };
    let make_tex_uav = |fmt: u32| {
        let mut desc = [0u32; 10];
        desc[0] = fmt;
        desc[1] = 4; // D3D12_UAV_DIMENSION_TEXTURE2D
        View::Unordered(0, 0, Some(desc))
    };

    // R16_UINT (57): unsigned integer texture view (e.g., VT page table).
    let r16_uint_srv = view_stride_word(&make_tex_srv(57));
    assert_eq!(r16_uint_srv & VIEW_STRIDE_BITS, 0);
    assert_eq!(r16_uint_srv & VIEW_CONSTANT, 0);
    assert_eq!(r16_uint_srv & (VIEW_INTEGER | VIEW_SIGNED), VIEW_INTEGER);

    let r16_uint_uav = view_stride_word(&make_tex_uav(57));
    assert_eq!(r16_uint_uav & VIEW_STRIDE_BITS, 0);
    assert_eq!(r16_uint_uav & VIEW_CONSTANT, 0);
    assert_eq!(r16_uint_uav & (VIEW_INTEGER | VIEW_SIGNED), VIEW_INTEGER);

    // R16_SINT (59): signed integer texture view.
    let r16_sint_srv = view_stride_word(&make_tex_srv(59));
    assert_eq!(r16_sint_srv & VIEW_STRIDE_BITS, 0);
    assert_eq!(r16_sint_srv & (VIEW_INTEGER | VIEW_SIGNED), VIEW_INTEGER | VIEW_SIGNED);

    // Stencil SRV integer formats (X32_TYPELESS_G8X24_UINT = 22, X24_TYPELESS_G8_UINT = 47).
    assert_eq!(view_stride_word(&make_tex_srv(22)) & (VIEW_INTEGER | VIEW_SIGNED), VIEW_INTEGER);
    assert_eq!(view_stride_word(&make_tex_srv(47)) & (VIEW_INTEGER | VIEW_SIGNED), VIEW_INTEGER);

    // Float / BC textures must leave VIEW_INTEGER clear so d16 keeps f16<->f32 conversion.
    assert_eq!(view_stride_word(&make_tex_srv(71)), 0); // BC1_UNORM
    assert_eq!(view_stride_word(&make_tex_srv(10)), 0); // R16G16B16A16_FLOAT
}

#[test]
fn sampler_heap_initialize_slots_preserves_linear_clamp_beyond_title_count() {
    let mut written = Vec::new();
    let mut filled_null = None;
    initialize_slots(
        true,
        128,
        2048,
        |i, desc| {
            written.push((i, desc.Filter, desc.AddressU, desc.AddressV, desc.AddressW, desc.MaxLOD));
        },
        |total| {
            filled_null = Some(total);
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(filled_null, Some(128));
    assert_eq!(written.len(), 2048 - 128);
    assert_eq!(written.first().unwrap().0, 128);
    assert_eq!(written.last().unwrap().0, 2047);
    for &(_, filter, u, v, w, max_lod) in &written {
        assert_eq!(filter, D3D12_FILTER_MIN_MAG_MIP_LINEAR);
        assert_eq!(u, D3D12_TEXTURE_ADDRESS_MODE_CLAMP);
        assert_eq!(v, D3D12_TEXTURE_ADDRESS_MODE_CLAMP);
        assert_eq!(w, D3D12_TEXTURE_ADDRESS_MODE_CLAMP);
        assert_eq!(max_lod, f32::MAX);
    }

    // View heaps still null-fill all `size` slots and write no samplers.
    let mut view_samplers = 0usize;
    let mut view_null = None;
    initialize_slots(
        false,
        512,
        1024,
        |_, _| view_samplers += 1,
        |total| {
            view_null = Some(total);
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(view_samplers, 0);
    assert_eq!(view_null, Some(1024));
}

#[test]
fn desc_read_yield_backoff_policy() {
    assert!(!desc_yield_on_retry(0, true));
    assert!(!desc_yield_on_retry(3, true));
    assert!(desc_yield_on_retry(4, true));
    assert!(!desc_yield_on_retry(5, true));
    assert!(desc_yield_on_retry(8, true));
    assert!(!desc_yield_on_retry(4, false));
    assert!(!desc_yield_on_retry(8, false));
}
