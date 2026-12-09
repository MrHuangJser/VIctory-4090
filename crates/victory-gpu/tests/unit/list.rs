use super::*;
use crate::object::slot;

/// Every slot a newer list fills sits where
/// the console's `ID3D12GraphicsCommandList8` puts
/// the method it answers, named here by that method's name.
#[test]
fn newer_list_slots_are_where_the_console_puts_them() {
    let at = |offset: usize| NEWER_LIST_FUNCTIONS.0[offset / 8];
    #[rustfmt::skip]
    let slots = [
        (0x0, list_query as *const (), "QueryInterface"),
        (0x8, object::add_ref as *const (), "AddRef"),
        (0x10, list_release as *const (), "Release"),
        (0x38, object::parent_device as *const (), "GetDevice"),
        (0x40, list_type as *const (), "GetType"),
        (0x48, close as *const (), "Close"),
        (0x50, reset as *const (), "Reset"),
        (0x60, state::draw as *const (), "DrawInstanced"),
        (0x68, state::draw_indexed as *const (), "DrawIndexedInstanced"),
        (0x70, state::dispatch as *const (), "Dispatch"),
        (0x78, copy_buffer_region as *const (), "CopyBufferRegion"),
        (0x80, copy_texture_region as *const (), "CopyTextureRegion"),
        (0x88, copy_resource as *const (), "CopyResource"),
        (0x98, resolve as *const (), "ResolveSubresource"),
        (0xa0, state::topology as *const (), "IASetPrimitiveTopology"),
        (0xa8, state::viewports as *const (), "RSSetViewports"),
        (0xb0, state::scissors as *const (), "RSSetScissorRects"),
        (0xb8, state::blend_factor as *const (), "OMSetBlendFactor"),
        (0xc0, state::stencil_ref as *const (), "OMSetStencilRef"),
        (0xc8, set_pipeline as *const (), "SetPipelineState"),
        (0xd0, barrier as *const (), "ResourceBarrier"),
        (0xe0, query_mark as *const (), "BeginQuery"),
        (0xe8, query_mark as *const (), "EndQuery"),
        (0xf0, resolve_queries as *const (), "ResolveQueryData"),
        (0x100, state::heaps as *const (), "SetDescriptorHeaps"),
        (0x108, ignored_state as *const (), "SetComputeRootSignature"),
        (0x110, ignored_state as *const (), "SetGraphicsRootSignature"),
        (0x118, state::compute_table as *const (), "SetComputeRootDescriptorTable"),
        (0x120, state::graphics_table as *const (), "SetGraphicsRootDescriptorTable"),
        (0x128, state::compute_constant as *const (), "SetComputeRoot32BitConstant"),
        (0x130, state::graphics_constant as *const (), "SetGraphicsRoot32BitConstant"),
        (0x138, state::compute_constants as *const (), "SetComputeRoot32BitConstants"),
        (0x140, state::graphics_constants as *const (), "SetGraphicsRoot32BitConstants"),
        (0x148, state::compute_view as *const (), "SetComputeRootConstantBufferView"),
        (0x150, state::graphics_view as *const (), "SetGraphicsRootConstantBufferView"),
        (0x158, state::compute_view as *const (), "SetComputeRootShaderResourceView"),
        (0x160, state::graphics_view as *const (), "SetGraphicsRootShaderResourceView"),
        (0x168, state::compute_view as *const (), "SetComputeRootUnorderedAccessView"),
        (0x170, state::graphics_view as *const (), "SetGraphicsRootUnorderedAccessView"),
        (0x178, state::index_buffer as *const (), "IASetIndexBuffer"),
        (0x180, state::vertex_buffers as *const (), "IASetVertexBuffers"),
        (0x190, state::targets as *const (), "OMSetRenderTargets"),
        (0x198, clear_dsv as *const (), "ClearDepthStencilView"),
        (0x1a0, clear_rtv as *const (), "ClearRenderTargetView"),
        (0x1a8, clear_uav_uint as *const (), "ClearUnorderedAccessViewUint"),
        (0x1b0, clear_uav_float as *const (), "ClearUnorderedAccessViewFloat"),
        (0x1e8, execute_indirect as *const (), "ExecuteIndirect"),
        (0x1f0, copy_memory as *const (), "CopyMemoryToMemoryX"),
        (0x230, state::depth_bounds as *const (), "OMSetDepthBoundsX"),
        (0x238, write32 as *const (), "Write32BitValueBottomOfPipeX"),
        (0x240, write64 as *const (), "Write64BitValueBottomOfPipeX"),
        (0x248, wait_value as *const (), "Wait32BitValueX"),
        (0x250, wait_value64 as *const (), "Wait64BitValueX"),
        (0x258, depth_force_z_order_x as *const (), "SetPixelShaderDepthForceZOrderX"),
        (0x280, dispatch_x as *const (), "DispatchX"),
        (0x2a8, copy_texture_region_x as *const (), "CopyTextureRegionX"),
        (0x2b0, copy_resource_x as *const (), "CopyResourceX"),
        (0x320, state::dispatch_mesh_x as *const (), "DispatchMeshX"),
        (0x328, driver_hint as *const (), "DriverHintX"),
        (0x3f0, shading_rate as *const (), "RSSetShadingRate"),
        (0x408, state::dispatch_mesh as *const (), "DispatchMesh"),
        (0x418, sync as *const (), "SyncTopOfPipeX"),
        (0x420, sync as *const (), "SyncBottomOfPipeX"),
        (0x458, reset_x as *const (), "ResetX"),
        (0x470, sample_mask_x as *const (), "OMSetSampleMaskX"),
        (0x490, barrier_groups as *const (), "Barrier"),
        (0x4a0, allocate_upload as *const (), "AllocateFromCommandAllocatorX"),
    ];
    for (offset, method, name) in slots {
        assert_eq!(at(offset), method, "{name} at {offset:#x}");
    }
    // Thin lists record it into their stream, which runs it later.
    #[cfg(windows)]
    assert_eq!(
        NEWER_THIN_FUNCTIONS.0[0x470 / 8],
        thin::sample_mask as *const ()
    );
}

/// A state value is noted the first time it is set, for the first
/// eight values; the depth order and shading rate slots take theirs
/// (null combiners too) without applying them.
#[test]
fn unapplied_states_are_noted_once_each() {
    let noted = Noted::new();
    let firsts: Vec<bool> = [3, 3, 4, 3, 4].map(|v| noted.first(v)).into();
    assert_eq!(firsts, [true, false, true, false, false]);
    // Eight in all.
    assert_eq!((10..20).filter(|&v| noted.first(v)).count(), 6);
    let list = std::ptr::null();
    depth_force_z_order_x(list, 1);
    depth_force_z_order_x(list, 0);
    shading_rate(list, 0, std::ptr::null());
    shading_rate(list, 0x5, &[1, 0]);
    shading_rate(list, 0x5, std::ptr::null());
}

/// Only the oldest idle lists, those past the age, are stale (memory
/// stack by skornuta, skornuta/victory-memory-stack 57fb136, GPL-3.0).
#[cfg(windows)]
#[test]
fn only_the_oldest_idle_lists_are_stale() {
    assert_eq!(stale([10, 20, 900, 950].into_iter(), 1000, 100), 2);
    assert_eq!(stale([950u64].into_iter(), 1000, 100), 0);
    assert_eq!(stale(std::iter::empty(), 1000, 100), 0);
    // A clock that reads earlier than a push does not make it stale.
    assert_eq!(stale([2000u64].into_iter(), 1000, 100), 0);
}

/// What barrier groups say of unordered access, from the access before
/// and after of each barrier; groups not understood count as ending one.
#[test]
fn barrier_groups_are_read_for_unordered_access() {
    const UNORDERED: u32 = 0x10;
    // Global barriers: sync before, sync after, access before, access after.
    let global = |access: [[u32; 2]; 2]| access.map(|[before, after]| [0u32, 0, before, after]);
    let writes = |kind: u32, barriers: &[[u32; 4]]| {
        let group = Group { kind, count: barriers.len() as u32, barriers: barriers.as_ptr().cast() };
        // SAFETY: one group of that many barriers, alive for the call.
        unsafe { group_writes(std::ptr::from_ref(&group).cast(), 1) }
    };
    assert_eq!(writes(0, &global([[1, 2], [UNORDERED, 2]])), GroupWrites::Ended);
    assert_eq!(writes(0, &global([[1, UNORDERED], [2, 4]])), GroupWrites::Begun);
    assert_eq!(writes(0, &global([[1, 2], [4, 8]])), GroupWrites::Other);
    // A kind unknown, and no groups given.
    assert_eq!(writes(3, &global([[1, 2], [4, 8]])), GroupWrites::Ended);
    // SAFETY: nothing is read.
    assert_eq!(unsafe { group_writes(std::ptr::null(), 2) }, GroupWrites::Ended);
}

#[test]
fn every_inline_command_falls_back_to_the_table() {
    let null = std::ptr::null();
    let mut allocator = null;
    assert_eq!(
        create_allocator(null, 0, &ALLOCATOR_IIDS[0], &mut allocator),
        S_OK
    );
    let mut list = null;
    let hr = create_list(null, 0, 0, allocator, null, &LIST_IIDS[1], &mut list);
    assert_eq!(hr, S_OK);
    // What the title's inline draw checks: put < draw limit.
    // SAFETY: the list is 0x560 bytes.
    let (put, draw_limit, api_limit) = unsafe {
        let at = |o: usize| list.cast::<u8>().add(o).cast::<u64>().read();
        (at(0x18), at(0x28), at(0x30))
    };
    assert!(put >= draw_limit && put >= api_limit);
    // The console's ID3D12GraphicsCommandList6, as the title asks.
    let mut same = null;
    assert_eq!(list_query(list, &LIST_IIDS[7], &mut same), S_OK);
    assert_eq!(same, list);
    assert_eq!(slot::<extern "system" fn(This) -> u32>(list, 0x10)(list), 1);
    assert_eq!(slot::<extern "system" fn(This) -> u32>(list, 0x40)(list), 0);
    assert_eq!(
        slot::<extern "system" fn(This) -> HRESULT>(list, 0x48)(list),
        S_OK
    );
    // List-owned upload memory: aligned, writable, gone at reset.
    let p = allocate_upload(list, 40, 0x100);
    assert!(!p.is_null() && (p as usize).is_multiple_of(0x100));
    // SAFETY: 40 bytes were handed out.
    unsafe { p.write_bytes(0xab, 40) };
    assert!(allocate_upload(list, 8, 0x30).is_null(), "not a power of two");
    assert_eq!(reset(list, allocator, null), S_OK);
    // SAFETY: the list is ours.
    assert!(unsafe { &(*list.cast::<List>()).uploads }.lock().unwrap().is_empty());
    let release = |o: This| slot::<extern "system" fn(This) -> u32>(o, 0x10)(o);
    assert_eq!(release(list), 0);
    assert_eq!(release(allocator), 0);
}

#[test]
fn indirect_single_argument_records_use_their_declared_stride() {
    for (kind, stride) in [(0, 16), (1, 20), (2, 12), (10, 12), (105, 12)] {
        let args = [[kind, 0, 0, 0]];
        assert_eq!(
            indirect_record_bytes(&args, stride, 1),
            Some(u64::from(stride))
        );
        assert_eq!(
            indirect_record_bytes(&args, stride + 4, 3),
            Some(u64::from(stride + 4) * 3)
        );
        assert_eq!(indirect_record_bytes(&args, stride - 4, 1), None);
        assert_eq!(indirect_record_bytes(&args, stride + 1, 1), None);
        assert_eq!(indirect_record_bytes(&args, stride, 0), None);
    }
    assert_eq!(indirect_record_bytes(&[], 12, 1), None);
    assert_eq!(indirect_record_bytes(&[[999, 0, 0, 0]], 12, 1), None);
    assert_eq!(indirect_record_bytes(&[[2, 0, 0, 0]; 2], 24, 1), None);
    let large = u32::MAX - 3;
    assert_eq!(
        indirect_record_bytes(&[[2, 0, 0, 0]], large, u32::MAX),
        Some(u64::from(large) * u64::from(u32::MAX))
    );
}

#[test]
fn indirect_argument_and_count_ranges_stay_inside_the_named_buffer() {
    let base = 0x1000;
    // Three padded 16-byte records at an offset of 16.
    assert_eq!(indirect_buffer_address(base, 64, 16, 48), Some(0x1010));
    assert_eq!(indirect_buffer_address(base, 64, 20, 48), None);
    // The last dword of a count buffer is valid; the next is not.
    assert_eq!(indirect_buffer_address(base, 64, 60, 4), Some(0x103c));
    assert_eq!(indirect_buffer_address(base, 64, 64, 4), None);
    assert_eq!(indirect_buffer_address(base, 63, 60, 4), None);
    assert_eq!(indirect_buffer_address(base, 64, 1, 4), None);
    assert_eq!(indirect_buffer_address(base, 64, 0, 0), None);
    assert_eq!(
        indirect_buffer_address(base, u64::MAX, u64::MAX - 3, 4),
        None
    );
    assert_eq!(indirect_buffer_address(u64::MAX - 3, 64, 4, 4), None);
    assert_eq!(indirect_buffer_address(u64::MAX - 7, 64, 4, 4), None);
}

#[test]
fn indirect_method_keeps_both_console_list_slots() {
    let method = execute_indirect as *const ();
    assert_eq!(list_table(false)[59], method);
    assert_eq!(list_table(true)[61], method);
}

/// An offset near `u64::MAX` must not overflow and write outside the
/// query destination buffer.
#[test]
fn resolve_queries_rejects_overflowing_offset() {
    let null = std::ptr::null();
    let mut allocator = null;
    assert_eq!(
        create_allocator(null, 0, &ALLOCATOR_IIDS[0], &mut allocator),
        S_OK
    );
    let mut list = null;
    assert_eq!(
        create_list(null, 0, 0, allocator, null, &LIST_IIDS[1], &mut list),
        S_OK
    );
    let buffer = crate::resource::test_buffer(64);
    // Used to overflow `offset + count * 8` (panic in debug, wrap in release).
    resolve_queries(list, null, 0, 0, 2, buffer, u64::MAX - 8);
    let release = |o: This| slot::<extern "system" fn(This) -> u32>(o, 0x10)(o);
    for object in [buffer, list, allocator] {
        assert_eq!(release(object), 0);
    }
}

/// A back-copied texture written, whose memory the title then reuses
/// (its ticket goes stale), and written again in the same list: the
/// second write re-registers the read-back. The old dedup stopped at the
/// stale entry and dropped it, a missed read-back (the title's ocean
/// height map read back nothing).
#[cfg(windows)]
#[test]
fn a_rewritten_back_texture_after_reuse_is_read_back() {
    use crate::object::guid;
    use crate::resource::{create_committed, readback_test_descriptions};
    let Some(_) = crate::host::host() else {
        return; // no host GPU here
    };
    // Make 256x256 R32_FLOAT a back-copied kind, deterministically,
    // independent of the environment.
    let _test_kinds = ResetTestKinds(crate::texback::TEST_KINDS.replace(Some(&[(256, 256, 41)])));
    struct ResetTestKinds(Option<&'static [(u64, u32, u32)]>);
    impl Drop for ResetTestKinds {
        fn drop(&mut self) {
            crate::texback::TEST_KINDS.set(self.0);
        }
    }
    let null = std::ptr::null();
    let (heap, desc) = readback_test_descriptions();
    let resource = guid(
        0x696442be,
        0xa72e,
        0x4059,
        [0xbc, 0x79, 0x5b, 0x5c, 0x98, 0x04, 0x0f, 0xad],
    );
    let mut tex = null;
    assert_eq!(
        create_committed(null, &heap, 0, &desc, 0, null.cast(), &resource, &mut tex),
        S_OK
    );
    let (_, at, _) = crate::resource::title_texture(tex).expect("synthetic title texture");
    let release = |o: This| slot::<extern "system" fn(This) -> u32>(o, 0x10)(o);
    let new_list = || {
        let mut allocator = null;
        assert_eq!(create_allocator(null, 0, &ALLOCATOR_IIDS[0], &mut allocator), S_OK);
        let mut list = null;
        assert_eq!(create_list(null, 0, 0, allocator, null, &LIST_IIDS[1], &mut list), S_OK);
        (list, allocator)
    };
    let (list, allocator) = new_list();
    let host = host_list(list).expect("a host list");
    host.texture_written(tex);
    assert!(host.back_wanted_fresh(tex), "the write registered a read-back");
    // The title reuses the texture's memory: the ticket goes stale.
    crate::texback::replaced(at);
    assert!(!host.back_wanted_fresh(tex), "the reuse invalidated the read-back");
    // Written again in the same list: the read-back is re-registered, not
    // dropped (the old dedup saw an entry for this texture and stopped).
    host.texture_written(tex);
    assert!(host.back_wanted_fresh(tex), "the second write re-registered the read-back");
    host.close();
    assert_eq!(host.texture_back_count(), 1, "the rewritten texture was read back");
    eprintln!("texture ticket regression exercised on host device");
    assert_eq!(release(list), 0);
    assert_eq!(release(allocator), 0);
    assert_eq!(release(tex), 0);
}

#[test]
fn narrow_barrier_classification() {
    // Legacy buffer transitions: read-to-read skipped, write/COMMON kept.
    assert!(!buffer_transition_needs_uav(0x40, 0x80)); // NON_PIXEL_SRV -> PIXEL_SRV
    assert!(!buffer_transition_needs_uav(0x1, 0x200)); // VERTEX_AND_CB -> INDIRECT_ARG
    assert!(buffer_transition_needs_uav(0x8, 0x40)); // UAV -> SRV
    assert!(buffer_transition_needs_uav(0x400, 0x1)); // COPY_DEST -> VERTEX_AND_CB
    assert!(buffer_transition_needs_uav(0, 0x80)); // COMMON -> SRV

    // Console pipeline sync flags: color/depth block flushes, shader partial
    // flushes, idle and L1/L2 flushes kept; pure front-end flushes skipped.
    assert!(sync_flags_need_uav(0));
    assert!(sync_flags_need_uav(0x0002_0000)); // CS partial
    assert!(sync_flags_need_uav(0x0020_0000)); // idle
    assert!(sync_flags_need_uav(0x0000_0800)); // BOP L2 writeback
    assert!(sync_flags_need_uav(0x0000_0004 | 0x0000_0008)); // color/depth block data kept
    assert!(!sync_flags_need_uav(0x4000_0000 | 0x0800_0000)); // PFP/KCache only

    // NO_ACCESS execution barriers (with non-zero syncs) are preserved across all kinds.
    assert!(global_barrier_needs_host(0x80, 0x10, 0x8000_0000, 0x8000_0000));
    assert!(buffer_barrier_needs_host(0x80, 0x800, 0x10, 0x8000_0000));
    assert_eq!(
        classify_texture_barrier(0x40, 0x10, 0x8000_0000, 0x8000_0000),
        TextureBarrierKind::ScopedGlobal
    );
    // SYNC_NONE barriers are skipped.
    assert!(!global_barrier_needs_host(0, 0x10, 0x8000_0000, 0x8000_0000));
    assert!(!buffer_barrier_needs_host(0x80, 0, 0x10, 0x80));
    assert_eq!(classify_texture_barrier(0, 0x10, 0x8, 0x80), TextureBarrierKind::Skip);

    // WAR (read -> write) barriers are preserved; pure read -> read barriers are skipped.
    assert!(global_barrier_needs_host(0x10, 0x40, 0x80, 0x8)); // SRV -> RTV
    assert!(!global_barrier_needs_host(0x10, 0x80, 0x80, 0x80)); // SRV -> SRV
    assert!(buffer_barrier_needs_host(0x10, 0x80, 0x80, 0x10)); // SRV -> UAV
    assert!(!buffer_barrier_needs_host(0x8, 0x10, 0x1, 0x80)); // VB -> SRV

    // Enhanced texture barriers: RTV -> SRV narrows to a deduplicated stage-scoped global
    // barrier (never dropped), pure read -> read is skipped, and UAV -> UAV targets the texture.
    let tex_rt_to_srv = [
        TitleTextureBarrier {
            sync_before: 0x40,   // RENDER_TARGET
            sync_after: 0x10,    // PIXEL_SHADING
            access_before: 0x8,  // RENDER_TARGET
            access_after: 0x80,  // SHADER_RESOURCE
            layout_before: 4,
            layout_after: 5,
            resource: std::ptr::null(),
            subresources: [0; 6],
            flags: 0,
        },
        TitleTextureBarrier {
            sync_before: 0x40,
            sync_after: 0x10,
            access_before: 0x8,
            access_after: 0x80,
            layout_before: 4,
            layout_after: 5,
            resource: std::ptr::null(),
            subresources: [0; 6],
            flags: 0,
        },
    ];
    let group = TitleBarrierGroup {
        kind: 1,
        num: 2,
        ptr: tex_rt_to_srv.as_ptr().cast(),
    };
    match pack_barrier_groups(1, (&raw const group).cast()) {
        PackedGroups::Narrow(items) => {
            assert_eq!(items.len(), 1);
            assert_eq!(items[0].kind, 0);
            assert_eq!(items[0].sync_before, 0x40);
            assert_eq!(items[0].sync_after, 0x10);
            // RTV on a GlobalBarrier sanitizes to COMMON (0), and GlobalBarriers
            // must pair COMMON with COMMON (id=1331).
            assert_eq!(items[0].access_before, 0);
            assert_eq!(items[0].access_after, 0);
        }
        _ => panic!("expected deduplicated scoped global barrier for RTV -> SRV"),
    }

    // Non-null texture RTV -> SRV packs as per-texture transition (`kind == 3`)
    // with exact access bits preserved.
    let fake_tex = 0x5678usize as This;
    let tex_rt_nonnull = TitleTextureBarrier {
        sync_before: 0x40,
        sync_after: 0x10,
        access_before: 0x8,
        access_after: 0x80,
        layout_before: 4,
        layout_after: 5,
        resource: fake_tex,
        subresources: [0; 6],
        flags: 0,
    };
    let group_nonnull = TitleBarrierGroup {
        kind: 1,
        num: 1,
        ptr: (&raw const tex_rt_nonnull).cast(),
    };
    match pack_barrier_groups(1, (&raw const group_nonnull).cast()) {
        PackedGroups::Narrow(items) => {
            assert_eq!(items.len(), 1);
            assert_eq!(items[0].kind, 3);
            assert_eq!(items[0].resource, fake_tex);
            assert_eq!(items[0].access_before, 0x8);
            assert_eq!(items[0].access_after, 0x80);
        }
        _ => panic!("expected per-texture transition for non-null RTV -> SRV"),
    }
    assert_eq!(texture_access_to_legacy_state(0x80), Some(0xC0));
    assert_eq!(texture_access_to_legacy_state(0x40 | 0x80), Some(0xE0));
    assert_eq!(texture_access_to_legacy_state(0x8 | 0x80), None);
    assert_eq!(safe_access(0x10, 0x80, true), 0x10); // UAV with COMPUTE_SHADING
    assert_eq!(safe_access(0x8, 0x40, true), 0); // RTV invalid for buffer -> COMMON
    assert_eq!(safe_access(0x20, 0x20, false), 0); // DSV_WRITE requires texture layout transition -> COMMON
    assert_eq!(safe_access(0x8, 0x40, false), 0); // RTV requires texture layout transition -> COMMON
    assert_eq!(safe_access_pair(0x20, 0, 0x20, 0x80, false), (0, 0));
    assert_eq!(safe_access_pair(0x8000_0000, 0x10, 0x80, 0x80, true), (0, 0x10));
    assert_eq!(safe_access_pair(0x8000_0000, 0x8000_0000, 0x80, 0x80, true), (0x8000_0000, 0x8000_0000));
    assert_eq!(safe_access(0x200, 0x80, true), 0); // INDIRECT invalid with COMPUTE_SHADING -> COMMON
    assert_eq!(safe_access(0x200, 0x800, true), 0x200); // INDIRECT valid with EXECUTE_INDIRECT
    assert_eq!(safe_access(0x10 | 0x400, 0x1, true), 0); // multi-write invalid on buffer -> COMMON
    assert_eq!(merge_access(0x10, 0x80), 0x90);
    assert_eq!(merge_access(0, 0x80), 0);
    assert_eq!(merge_access(0x8000_0000, 0x80), 0x80);

    // Legacy buffer barrier state -> Enhanced Barrier `(sb, sa, ab, aa)` mapping.
    let (sb, sa, ab, aa) = legacy_buffer_barrier_sync_access(2, 0, 0);
    assert_eq!((sb, sa, ab, aa), (0x9000, 0x9000, 0x10, 0x10));
    assert!(access_compatible_with_sync(ab, sb) && access_compatible_with_sync(aa, sa));
    let (sb, sa, ab, aa) = legacy_buffer_barrier_sync_access(0, 0x8, 0x40); // UAV -> NON_PIXEL_SRV
    assert_eq!((sb, sa, ab, aa), (0x9000, 0x80_2000, 0x10, 0x80));
    assert!(access_compatible_with_sync(ab, sb) && access_compatible_with_sync(aa, sa));
    let (sb, sa, ab, aa) = legacy_buffer_barrier_sync_access(0, 0x400, 0x1 | 0x2 | 0x200); // COPY_DEST -> VB|CB|IB|INDIRECT
    assert_eq!((sb, ab), (0x200, 0x400));
    assert_eq!(aa, 0x1 | 0x2 | 0x4 | 0x200);
    assert!(access_compatible_with_sync(ab, sb) && access_compatible_with_sync(aa, sa));
    let (sb, sa, ab, aa) = legacy_buffer_barrier_sync_access(0, 0, 0x80); // COMMON -> PIXEL_SRV
    assert_eq!(sb & 1, 0); // never SYNC_ALL
    assert_eq!((ab, sa, aa), (0, 0x10, 0x80));
    assert!(access_compatible_with_sync(ab, sb) && access_compatible_with_sync(aa, sa));

    let tex_read_to_read = TitleTextureBarrier {
        sync_before: 0x10,   // PIXEL_SHADING
        sync_after: 0x200,   // COPY
        access_before: 0x80, // SHADER_RESOURCE
        access_after: 0x800, // COPY_SOURCE
        layout_before: 5,
        layout_after: 6,
        resource: std::ptr::null(),
        subresources: [0; 6],
        flags: 0,
    };
    let group = TitleBarrierGroup {
        kind: 1,
        num: 1,
        ptr: (&raw const tex_read_to_read).cast(),
    };
    assert!(matches!(pack_barrier_groups(1, (&raw const group).cast()), PackedGroups::Skip));

    let fake_res = 0x1234usize as This;
    let tex_uav_to_uav = TitleTextureBarrier {
        sync_before: 0x80,   // COMPUTE_SHADING
        sync_after: 0x80,    // COMPUTE_SHADING
        access_before: 0x10, // UNORDERED_ACCESS
        access_after: 0x10,  // UNORDERED_ACCESS
        layout_before: 7,
        layout_after: 7,
        resource: fake_res,
        subresources: [0; 6],
        flags: 0,
    };
    let group = TitleBarrierGroup {
        kind: 1,
        num: 1,
        ptr: (&raw const tex_uav_to_uav).cast(),
    };
    match pack_barrier_groups(1, (&raw const group).cast()) {
        PackedGroups::Narrow(items) => {
            assert_eq!(items.len(), 1);
            assert_eq!(items[0].kind, 1);
            assert_eq!(items[0].resource, fake_res);
        }
        _ => panic!("expected targeted texture UAV barrier"),
    }

    // Enhanced buffer UAV -> indirect barrier narrows to one CompactBarrier.
    let buf_uav = TitleBufferBarrier {
        sync_before: 0x80,   // COMPUTE_SHADING
        sync_after: 0x800,   // EXECUTE_INDIRECT
        access_before: 0x10, // UNORDERED_ACCESS
        access_after: 0x200, // INDIRECT_ARGUMENT
        resource: fake_res,
        offset: 0,
        size: u64::MAX,
    };
    let group = TitleBarrierGroup {
        kind: 2,
        num: 1,
        ptr: (&raw const buf_uav).cast(),
    };
    match pack_barrier_groups(1, (&raw const group).cast()) {
        PackedGroups::Narrow(items) => {
            assert_eq!(items.len(), 1);
            assert_eq!(items[0].kind, 2);
            assert_eq!(items[0].sync_before, 0x80);
            assert_eq!(items[0].sync_after, 0x800);
            assert_eq!(items[0].resource, fake_res);
        }
        _ => panic!("expected narrowed buffer barrier"),
    }

    // Split sync flag is stripped; unknown bits fall back to SYNC_ALL (1).
    assert_eq!(safe_sync(0x80 | 0x8000_0000), 0x80);
    assert_eq!(safe_sync(0x0001_0000), 1);
}

#[cfg(windows)]
#[test]
fn enhanced_barrier_sanitization_closes_cleanly_on_host_d3d12() {
    use windows::Win32::Graphics::Direct3D12::*;
    let Some(host) = crate::host::host() else {
        return;
    };
    if !crate::host::place::enhanced_barriers(host) {
        return;
    }
    let heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: 4096,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        ..Default::default()
    };
    let mut buf: Option<ID3D12Resource> = None;
    // SAFETY: valid buffer desc on live host device.
    unsafe {
        host.device
            .CreateCommittedResource(
                &heap,
                D3D12_HEAP_FLAG_NONE,
                &desc,
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut buf,
            )
            .expect("create test buffer");
    }
    let buf = buf.expect("buffer");

    // Exhaustively probe every bit of `KNOWN = 0x0180_FFFF` through
    // `sanitize_barrier_sync_access` with `ACCESS_COMMON (0)`, multi-write, and
    // one-sided `NO_ACCESS` on both Buffer and Global barriers. Every emitted
    // barrier must pass both retail `D3D12Core.dll` `Close()` and Debug Layer.
    let known_bits: &[u32] = &[
        0x1, 0x2, 0x4, 0x8, 0x10, 0x20, 0x40, 0x80, 0x100, 0x200, 0x400, 0x800, 0x1000, 0x2000,
        0x4000, 0x8000, 0x80_0000, 0x100_0000,
    ];
    let access_cases: &[(u32, u32)] = &[
        (0, 0),
        (0, 0x80),
        (0x10, 0x8000_0000),
        (0x10 | 0x400, 0x80),
        (0x10, 0x8),
        (0x8000_0000, 0x8000_0000),
    ];
    let mut failures = Vec::new();
    for &bit in known_bits {
        for &(raw_ab, raw_aa) in access_cases {
            for &(combo, is_buf) in &[(false, true), (true, true), (false, false), (true, false)] {
                let raw_sync = if combo { bit | 0x80 } else { bit };
                let (sb, sa, ab, aa) = sanitize_barrier_sync_access(raw_sync, 0x80, raw_ab, raw_aa, is_buf);
                let (sb2, sa2, ab2, aa2) = sanitize_barrier_sync_access(0x80, raw_sync, raw_ab, raw_aa, is_buf);
                for (sb, sa, ab, aa) in [(sb, sa, ab, aa), (sb2, sa2, ab2, aa2)] {
                    // SAFETY: valid allocator and list7 on live host device.
                    let alloc: ID3D12CommandAllocator =
                        unsafe { host.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT) }.unwrap();
                    let list: ID3D12GraphicsCommandList7 =
                        unsafe { host.device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None) }.unwrap();
                    if is_buf {
                        let mut b = [D3D12_BUFFER_BARRIER {
                            SyncBefore: D3D12_BARRIER_SYNC(sb as i32),
                            SyncAfter: D3D12_BARRIER_SYNC(sa as i32),
                            AccessBefore: D3D12_BARRIER_ACCESS(ab as i32),
                            AccessAfter: D3D12_BARRIER_ACCESS(aa as i32),
                            pResource: std::mem::ManuallyDrop::new(Some(buf.clone())),
                            Offset: 0,
                            Size: u64::MAX,
                        }];
                        let g = [D3D12_BARRIER_GROUP {
                            Type: D3D12_BARRIER_TYPE_BUFFER,
                            NumBarriers: 1,
                            Anonymous: D3D12_BARRIER_GROUP_0 { pBufferBarriers: b.as_ptr() },
                        }];
                        // SAFETY: open list7, live buffer.
                        unsafe { list.Barrier(&g) };
                        // SAFETY: drop once.
                        unsafe { std::mem::ManuallyDrop::drop(&mut b[0].pResource) };
                    } else {
                        let gb = [D3D12_GLOBAL_BARRIER {
                            SyncBefore: D3D12_BARRIER_SYNC(sb as i32),
                            SyncAfter: D3D12_BARRIER_SYNC(sa as i32),
                            AccessBefore: D3D12_BARRIER_ACCESS(ab as i32),
                            AccessAfter: D3D12_BARRIER_ACCESS(aa as i32),
                        }];
                        let g = [D3D12_BARRIER_GROUP {
                            Type: D3D12_BARRIER_TYPE_GLOBAL,
                            NumBarriers: 1,
                            Anonymous: D3D12_BARRIER_GROUP_0 { pGlobalBarriers: gb.as_ptr() },
                        }];
                        // SAFETY: open list7.
                        unsafe { list.Barrier(&g) };
                    }
                    // SAFETY: open list7.
                    let closed = unsafe { list.Close() };
                    let dbg_err = host.log_messages();
                    if closed.is_err() || dbg_err.is_some() {
                        failures.push(format!(
                            "bit={bit:#x} combo={combo} buf={is_buf} -> sb={sb:#x} sa={sa:#x} ab={ab:#x} aa={aa:#x} close={closed:?} dbg={dbg_err:?}"
                        ));
                    }
                }
            }
        }
    }
    assert!(failures.is_empty(), "Sanitized barriers failed D3D12 validation:\n{}", failures.join("\n"));
}

/// Synthetic release benchmark on the real host GPU (RTX 4090 D) pre-screening
/// same-submission small `HostList` coalescing (`220` vs `80` `HostList`s/frame
/// across 20 submissions/frame on 6 worker threads, doing identical logical D3D12
/// viewport/scissor/topology/state work and real `ExecuteCommandLists` + recycle).
#[test]
#[ignore = "benchmark"]
fn bench_hostlist_coalescing() {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Instant;
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::core::Interface;

    let Some(host) = crate::host::host() else {
        println!("No host GPU; skipping HostList coalescing bench");
        return;
    };

    const SUBMISSIONS_PER_FRAME: usize = 20;
    const LOGICAL_LISTS_PER_SUB: usize = 11; // 220 logical lists/frame matching opt43b
    const FRAMES: usize = 40;
    const WORKERS: usize = 6;

    // Pre-create a pool of real HostLists (2x double-buffered per frame submission).
    let run_mode = |label: &str, host_lists_per_sub: usize| {
        let logical_per_host_lo = LOGICAL_LISTS_PER_SUB / host_lists_per_sub;
        let logical_per_host_rem = LOGICAL_LISTS_PER_SUB % host_lists_per_sub;

        let pool: Vec<crate::host::HostList> = (0..host_lists_per_sub)
            .map(|_| host.new_list().expect("host list"))
            .collect();
        // Close freshly created lists so every iteration runs full `reset -> record -> close`.
        for hl in &pool {
            hl.close();
        }
        // SAFETY: valid host device and event handle.
        let fence: ID3D12Fence = unsafe { host.device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.unwrap();
        let event = unsafe { windows::Win32::System::Threading::CreateEventW(None, false, false, None) }.unwrap();
        let mut fence_val = 0u64;

        let mut worker_wall_us = 0u64;
        let worker_thread_us = AtomicU64::new(0);
        let mut exec_us = 0u64;
        let mut fence_us = 0u64;

        let vp = [D3D12_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: 2560.0,
            Height: 1440.0,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        }];
        let sc = [RECT { left: 0, top: 0, right: 2560, bottom: 1440 }];

        let active_workers = WORKERS.min(host_lists_per_sub);
        let b_start = std::sync::Barrier::new(active_workers + 1);
        let b_end = std::sync::Barrier::new(active_workers + 1);
        let stop = std::sync::atomic::AtomicBool::new(false);
        let timed_flag = std::sync::atomic::AtomicBool::new(false);
        let pool_ptr = pool.as_ptr() as usize;
        let chunk_sz = host_lists_per_sub.div_ceil(active_workers);

        std::thread::scope(|s| {
            for wi in 0..active_workers {
                let b_start = &b_start;
                let b_end = &b_end;
                let stop = &stop;
                let timed_flag = &timed_flag;
                let worker_thread_us = &worker_thread_us;
                s.spawn(move || {
                    let lo = wi * chunk_sz;
                    let hi = (lo + chunk_sz).min(host_lists_per_sub);
                    // SAFETY: disjoint slice of `pool` valid for scope duration.
                    let slice = unsafe { std::slice::from_raw_parts((pool_ptr as *const crate::host::HostList).add(lo), hi - lo) };
                    loop {
                        b_start.wait();
                        if stop.load(Ordering::Acquire) {
                            break;
                        }
                        let wt = Instant::now();
                        for (offset, hl) in slice.iter().enumerate() {
                            let idx = lo + offset;
                            let logical_n = logical_per_host_lo + usize::from(idx < logical_per_host_rem);
                            hl.reset();
                            for _l in 0..logical_n {
                                // SAFETY: open HostList with valid descriptors.
                                unsafe {
                                    hl.list.RSSetViewports(&vp);
                                    hl.list.RSSetScissorRects(&sc);
                                    hl.list.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                                    hl.list.OMSetBlendFactor(Some(&[1.0f32, 1.0, 1.0, 1.0]));
                                    hl.list.OMSetStencilRef(0);
                                }
                            }
                            hl.close();
                        }
                        if timed_flag.load(Ordering::Relaxed) {
                            worker_thread_us.fetch_add(wt.elapsed().as_micros() as u64, Ordering::Relaxed);
                        }
                        b_end.wait();
                    }
                });
            }

            // Warmup 5 frames + timed FRAMES
            for frame in 0..(FRAMES + 5) {
                let timed = frame >= 5;
                timed_flag.store(timed, Ordering::Relaxed);
                for _sub in 0..SUBMISSIONS_PER_FRAME {
                    let t_rec = Instant::now();
                    b_start.wait();
                    b_end.wait();
                    if timed {
                        worker_wall_us += t_rec.elapsed().as_micros() as u64;
                    }

                    let t_ex = Instant::now();
                    let raw: Vec<Option<ID3D12CommandList>> = pool
                        .iter()
                        .map(|hl| Some(hl.list.cast::<ID3D12CommandList>().unwrap()))
                        .collect();
                    // SAFETY: closed Direct command lists submitted to host queue.
                    unsafe { host.queue().ExecuteCommandLists(&raw) };
                    if timed {
                        exec_us += t_ex.elapsed().as_micros() as u64;
                    }
                    let t_f = Instant::now();
                    fence_val += 1;
                    // SAFETY: valid fence, queue, and Win32 event.
                    unsafe {
                        host.queue().Signal(&fence, fence_val).unwrap();
                        if fence.GetCompletedValue() < fence_val {
                            fence.SetEventOnCompletion(fence_val, event).unwrap();
                            windows::Win32::System::Threading::WaitForSingleObject(event, 10_000);
                        }
                    }
                    if timed {
                        fence_us += t_f.elapsed().as_micros() as u64;
                    }
                }
            }
            stop.store(true, Ordering::Release);
            b_start.wait();
        });
        // SAFETY: valid event handle created above.
        let _ = unsafe { windows::Win32::Foundation::CloseHandle(event) };
        let f = FRAMES as f64;
        println!(
            "[{label:<18}] lists/f={:3} | rec_wall={:6.2}ms/f rec_thread={:6.2}ms/f | ExecuteCL={:5.2}ms/f | gpu_wait={:5.2}ms/f",
            host_lists_per_sub * SUBMISSIONS_PER_FRAME,
            worker_wall_us as f64 / 1000.0 / f,
            worker_thread_us.load(Ordering::Relaxed) as f64 / 1000.0 / f,
            exec_us as f64 / 1000.0 / f,
            fence_us as f64 / 1000.0 / f,
        );
    };

    for round in 1..=2 {
        println!("--- Round {round} ---");
        run_mode("unmerged_220", 11);
        run_mode("coalesced_100", 5);
        run_mode("coalesced_60", 3);
    }
}

/// Real-GPU verification that `HostList::soft_reset_between_lists` +
/// `draw::State::soft_reset_between_lists` resets guest D3D12 bindings (including
/// non-default blend/stencil/depth-bounds) on an open `HostList` and closes/runs
/// cleanly with zero D3D12 validation errors.
#[test]
fn soft_reset_between_lists_resets_guest_state_cleanly_on_gpu() {
    let Some(host) = crate::host::host() else {
        return;
    };
    let hl = host.new_list().expect("host list");
    let mut st = crate::draw::State::default();
    st.reset(0x1111 as This);
    st.set_blend_factor(&hl, Some(&[0.5, 0.25, 0.75, 1.0]));
    st.set_stencil_ref(&hl, 7);
    st.set_depth_bounds(&hl, 0.1, 0.9);
    st.set_topology(&hl, 4);
    st.set_viewports(&hl, &[windows::Win32::Graphics::Direct3D12::D3D12_VIEWPORT {
        TopLeftX: 0.0,
        TopLeftY: 0.0,
        Width: 1280.0,
        Height: 720.0,
        MinDepth: 0.0,
        MaxDepth: 1.0,
    }]);

    let clobbered = hl.soft_reset_between_lists();
    assert!(!clobbered, "list with no depth twins must not clobber host state");
    st.soft_reset_between_lists(&hl, 0x2222 as This, clobbered);
    // Second guest list re-binds topology cleanly on the same open HostList.
    st.set_topology(&hl, 4);
    hl.close();
    assert_eq!(host.log_messages(), None, "D3D12 validation errors after soft_reset_between_lists");
}

/// Tier 2 (M4): spikes 256 real D3D12 `HostList`s with 8,000 commands each to
/// bloat their `ID3D12CommandAllocator`s, waits on the GPU fence, then resets
/// into lightweight recordings and measures `PROCESS_MEMORY_COUNTERS_EX::PrivateUsage`
/// reclamation after peak-triggered allocator refresh.
/// Run with:
/// `cargo test --release --locked -p victory-gpu --lib bench_d3d12_allocator_spike_and_settle -- --ignored --nocapture`
#[cfg(windows)]
#[test]
#[ignore = "benchmark"]
fn bench_d3d12_allocator_spike_and_settle() {
    use std::sync::atomic::Ordering::Relaxed;
    use std::time::Instant;
    use windows::Win32::Foundation::{CloseHandle, RECT};
    use windows::Win32::Graphics::Direct3D12::{D3D12_FENCE_FLAG_NONE, ID3D12CommandList, ID3D12Fence};
    use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    let Some(host) = crate::host::host() else {
        return;
    };
    let private_bytes = || -> u64 {
        // SAFETY: zeroed struct with exact `cb` size for current process.
        unsafe {
            let mut c: PROCESS_MEMORY_COUNTERS_EX = std::mem::zeroed();
            c.cb = size_of_val(&c) as u32;
            assert_ne!(K32GetProcessMemoryInfo(GetCurrentProcess(), (&raw mut c).cast(), c.cb), 0);
            c.PrivateUsage as u64
        }
    };

    const LISTS: usize = 256;
    const SPIKE_CMDS: usize = 8_000;
    const LIGHT_FRAMES: usize = 120;

    // SAFETY: plain D3D12 fence and Win32 auto-reset event creation.
    let fence: ID3D12Fence = unsafe { host.device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.unwrap();
    let event = unsafe { CreateEventW(None, false, false, None) }.unwrap();
    let mut fence_val = 0u64;

    let wait_gpu = |val: &mut u64| {
        *val += 1;
        // SAFETY: valid fence, queue, and Win32 event.
        unsafe {
            host.queue().Signal(&fence, *val).unwrap();
            if fence.GetCompletedValue() < *val {
                fence.SetEventOnCompletion(*val, event).unwrap();
                WaitForSingleObject(event, 10_000);
            }
        }
    };

    // Test A: measure per-list baseline cost AND whether NVIDIA reuses a
    // dropped allocator's pool slot when replaced one-by-one vs batched via `retire()`.
    let base_before_lists = private_bytes();
    let lists: Vec<_> = (0..LISTS).map(|_| host.new_list().expect("host list")).collect();
    let base_commit = private_bytes();
    let peak_trims_before = crate::host::ALLOCATOR_PEAK_TRIMS.load(Relaxed);

    // Phase 1: spike all 256 allocators with 8,000 real D3D12 commands each.
    let rects = [RECT { left: 0, top: 0, right: 1280, bottom: 720 }];
    let blend = [0.25f32, 0.5, 0.75, 1.0];
    for hl in &lists {
        let raw = &hl.list;
        for i in 0..SPIKE_CMDS {
            // SAFETY: open Direct command list; valid scissor/blend state commands.
            unsafe {
                if i & 1 == 0 {
                    raw.RSSetScissorRects(&rects);
                } else {
                    raw.OMSetBlendFactor(Some(&blend));
                }
            }
            hl.title_call();
        }
        hl.close();
    }
    let raw_cls: Vec<Option<ID3D12CommandList>> = lists.iter().map(|h| Some(h.list.clone().into())).collect();
    // SAFETY: all lists closed cleanly above.
    unsafe { host.queue().ExecuteCommandLists(&raw_cls) };
    wait_gpu(&mut fence_val);
    let spike_commit = private_bytes();

    // Phase 2: reset all 256 lists (triggering M4 peak-command allocator refresh),
    // record 120 lightweight rounds, wait on GPU, and flush retired allocators.
    let light_t0 = Instant::now();
    let mut after_f0_reset = 0u64;
    let mut after_f0_flush = 0u64;
    for frame in 0..LIGHT_FRAMES {
        for hl in &lists {
            hl.reset();
            let raw = &hl.list;
            for _ in 0..8 {
                // SAFETY: open Direct command list.
                unsafe { raw.RSSetScissorRects(&rects) };
                hl.title_call();
            }
            hl.close();
        }
        if frame == 0 {
            after_f0_reset = private_bytes();
            unsafe { host.queue().ExecuteCommandLists(&raw_cls) };
            wait_gpu(&mut fence_val);
            crate::host::flush_retired_for_test();
            after_f0_flush = private_bytes();
        } else if frame + 1 == LIGHT_FRAMES {
            unsafe { host.queue().ExecuteCommandLists(&raw_cls) };
            wait_gpu(&mut fence_val);
        }
    }
    let light_ms_per_frame = light_t0.elapsed().as_secs_f64() * 1e3 / LIGHT_FRAMES as f64;
    crate::host::flush_retired_for_test();
    let settled_commit = private_bytes();
    let peak_trims = crate::host::ALLOCATOR_PEAK_TRIMS.load(Relaxed) - peak_trims_before;

    // Phase 3: probe raw D3D12 CreateCommandAllocator drop-before-create vs batch-retire!
    drop(raw_cls);
    drop(lists);
    let after_drop = private_bytes();
    let mut raw_allocs = Vec::with_capacity(LISTS);
    for _ in 0..LISTS {
        // SAFETY: plain D3D12 allocator creation.
        raw_allocs.push(unsafe {
            host.device
                .CreateCommandAllocator::<windows::Win32::Graphics::Direct3D12::ID3D12CommandAllocator>(
                    windows::Win32::Graphics::Direct3D12::D3D12_COMMAND_LIST_TYPE_DIRECT,
                )
        }.unwrap());
    }
    let after_256_reuse = private_bytes();
    // Create 256 MORE concurrently (total 512)
    let mut raw_allocs2 = Vec::with_capacity(LISTS);
    for _ in 0..LISTS {
        raw_allocs2.push(unsafe {
            host.device
                .CreateCommandAllocator::<windows::Win32::Graphics::Direct3D12::ID3D12CommandAllocator>(
                    windows::Win32::Graphics::Direct3D12::D3D12_COMMAND_LIST_TYPE_DIRECT,
                )
        }.unwrap());
    }
    let after_512 = private_bytes();
    drop(raw_allocs);
    drop(raw_allocs2);
    let after_drop_raw = private_bytes();

    eprintln!(
        "bench_d3d12_allocator_spike_and_settle ({LISTS} lists x {SPIKE_CMDS} cmds -> {LIGHT_FRAMES} light frames):\n  \
         before_lists={} MiB base={} MiB (+{} MiB) spike={} MiB (+{} MiB)\n  \
         f0_reset={} MiB f0_flush={} MiB settled={} MiB peak_trims={} light_rec={:.2} ms/f\n  \
         after_drop={} MiB | raw_256_reuse={} MiB | raw_512={} MiB | after_drop_raw={} MiB",
        base_before_lists >> 20,
        base_commit >> 20,
        base_commit.saturating_sub(base_before_lists) >> 20,
        spike_commit >> 20,
        spike_commit.saturating_sub(base_commit) >> 20,
        after_f0_reset >> 20,
        after_f0_flush >> 20,
        settled_commit >> 20,
        peak_trims,
        light_ms_per_frame,
        after_drop >> 20,
        after_256_reuse >> 20,
        after_512 >> 20,
        after_drop_raw >> 20,
    );
    assert_eq!(peak_trims, LISTS as u64, "every spiked list must trigger peak allocator refresh on reset");
    assert!(
        settled_commit.saturating_sub(base_commit) < 64 << 20,
        "peak allocator refresh must drop old allocators 1-by-1 without doubling NVIDIA's pool (settled delta {} MiB)",
        settled_commit.saturating_sub(base_commit) >> 20
    );
    assert_eq!(host.log_messages(), None, "D3D12 validation errors during allocator spike/settle");
    // SAFETY: valid Win32 event handle created above.
    let _ = unsafe { CloseHandle(event) };
}

#[cfg(windows)]
#[test]
fn merge_buffer_barrier_bits_combines_sync_and_access_and_sanitizes_common() {
    use windows::Win32::Graphics::Direct3D12::*;
    let cs = D3D12_BARRIER_SYNC_COMPUTE_SHADING.0 as u32;
    let copy = D3D12_BARRIER_SYNC_COPY.0 as u32;
    let ps = D3D12_BARRIER_SYNC_PIXEL_SHADING.0 as u32;
    let uav = D3D12_BARRIER_ACCESS_UNORDERED_ACCESS.0 as u32;
    let srv = D3D12_BARRIER_ACCESS_SHADER_RESOURCE.0 as u32;
    let cbv = D3D12_BARRIER_ACCESS_CONSTANT_BUFFER.0 as u32;
    let copy_dst = D3D12_BARRIER_ACCESS_COPY_DEST.0 as u32;
    let no_acc = D3D12_BARRIER_ACCESS_NO_ACCESS.0 as u32;

    // Compatible read-after-write stages/accesses merge cleanly without degrading to COMMON.
    let (sb, sa, ab, aa) = try_merge_buffer_barrier_bits((cs, ps, uav, srv), (cs, cs, uav, cbv))
        .expect("compatible UAV -> SRV|CBV merge");
    assert_eq!(sb, cs);
    assert_eq!(sa, ps | cs);
    assert_eq!(ab, uav);
    assert_eq!(aa, srv | cbv);

    // Incompatible multi-write (`UAV | COPY_DEST`) refuses merge rather than degrading to COMMON.
    assert_eq!(
        try_merge_buffer_barrier_bits((cs, ps, uav, srv), (copy, cs, copy_dst, uav)),
        None
    );

    // NO_ACCESS yields to concrete access bits on merge.
    let (sb2, sa2, ab2, aa2) = try_merge_buffer_barrier_bits((0, ps, no_acc, srv), (cs, cs, uav, srv))
        .expect("NO_ACCESS merge");
    assert_eq!(sb2, cs);
    assert_eq!(sa2, ps | cs);
    assert_eq!(ab2, uav);
    assert_eq!(aa2, srv);

    // Explicitly merging with an already-COMMON (0) barrier succeeds.
    let (_, _, ab3, aa3) = try_merge_buffer_barrier_bits((cs, ps, uav, srv), (cs, ps, 0, 0))
        .expect("COMMON merge");
    assert_eq!(ab3, 0);
    assert_eq!(aa3, 0);
}
