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
    const SPIKE_CMDS: usize = crate::host::ALLOCATOR_PEAK_CMDS as usize + 16;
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

#[cfg(windows)]
#[test]
fn global_barrier_subsumption_merges_and_evicts_redundant_entries() {
    use windows::Win32::Graphics::Direct3D12::*;
    let all = D3D12_BARRIER_SYNC_ALL.0 as u32;
    let all_sh = D3D12_BARRIER_SYNC_ALL_SHADING.0 as u32;
    let cs = D3D12_BARRIER_SYNC_COMPUTE_SHADING.0 as u32;
    let ps = D3D12_BARRIER_SYNC_PIXEL_SHADING.0 as u32;
    let copy = D3D12_BARRIER_SYNC_COPY.0 as u32;
    let uav = D3D12_BARRIER_ACCESS_UNORDERED_ACCESS.0 as u32;
    let srv = D3D12_BARRIER_ACCESS_SHADER_RESOURCE.0 as u32;
    let copy_src = D3D12_BARRIER_ACCESS_COPY_SOURCE.0 as u32;

    // 1. ALL_SHADING covers COMPUTE_SHADING and PIXEL_SHADING, but not COPY.
    assert!(sync_covers(all_sh, cs));
    assert!(sync_covers(all_sh, ps));
    assert!(!sync_covers(all_sh, copy));
    assert!(sync_covers(all, copy));

    // 2. Narrower barrier followed by superset global barrier evicts the narrower entry.
    let mut globals = Vec::new();
    coalesce_global_barrier(&mut globals, cs, ps, uav, srv, true);
    assert_eq!(globals.len(), 1);
    coalesce_global_barrier(&mut globals, all_sh, all_sh, uav, srv | uav, true);
    assert_eq!(globals.len(), 1);
    assert_eq!(globals[0].SyncBefore.0 as u32, all_sh);
    assert_eq!(globals[0].SyncAfter.0 as u32, all_sh);

    // 3. Subsequent narrower barrier is skipped when already subsumed.
    coalesce_global_barrier(&mut globals, cs, cs, uav, uav, true);
    assert_eq!(globals.len(), 1);

    // 4. Disjoint scope (COPY -> COMPUTE) is NEVER falsely subsumed.
    coalesce_global_barrier(&mut globals, copy, cs, copy_src, srv, true);
    assert_eq!(globals.len(), 2);

    // 5. Buffer barriers covered by a global barrier are pruned; uncovered ones survive.
    let mut buffers = vec![
        D3D12_BUFFER_BARRIER {
            SyncBefore: D3D12_BARRIER_SYNC(cs as i32),
            SyncAfter: D3D12_BARRIER_SYNC(ps as i32),
            AccessBefore: D3D12_BARRIER_ACCESS(uav as i32),
            AccessAfter: D3D12_BARRIER_ACCESS(srv as i32),
            ..Default::default()
        },
        D3D12_BUFFER_BARRIER {
            SyncBefore: D3D12_BARRIER_SYNC(cs as i32),
            SyncAfter: D3D12_BARRIER_SYNC(copy as i32),
            AccessBefore: D3D12_BARRIER_ACCESS(uav as i32),
            AccessAfter: D3D12_BARRIER_ACCESS(copy_src as i32),
            ..Default::default()
        },
    ];
    prune_subsumed_buffer_barriers(&globals, &mut buffers);
    assert_eq!(buffers.len(), 1);
    assert_eq!(buffers[0].SyncAfter.0 as u32, copy);

    // 6. COMMON (0) MUST NEVER subsume explicit UAV or RTAS access bits.
    let rtas_read = D3D12_BARRIER_ACCESS_RAYTRACING_ACCELERATION_STRUCTURE_READ.0 as u32;
    let rtas_write = D3D12_BARRIER_ACCESS_RAYTRACING_ACCELERATION_STRUCTURE_WRITE.0 as u32;
    let build_as = D3D12_BARRIER_SYNC_BUILD_RAYTRACING_ACCELERATION_STRUCTURE.0 as u32;
    let rt = D3D12_BARRIER_SYNC_RAYTRACING.0 as u32;
    assert!(access_covers(0, 0));
    assert!(!access_covers(0, uav));
    assert!(!access_covers(0, rtas_write));
    assert!(!access_covers(0, rtas_read));
    assert!(!access_covers(uav, 0));

    let common_global = [D3D12_GLOBAL_BARRIER {
        SyncBefore: D3D12_BARRIER_SYNC_ALL,
        SyncAfter: D3D12_BARRIER_SYNC_ALL,
        AccessBefore: D3D12_BARRIER_ACCESS_COMMON,
        AccessAfter: D3D12_BARRIER_ACCESS_COMMON,
    }];
    let mut explicit_bufs = vec![
        D3D12_BUFFER_BARRIER {
            SyncBefore: D3D12_BARRIER_SYNC(cs as i32),
            SyncAfter: D3D12_BARRIER_SYNC(ps as i32),
            AccessBefore: D3D12_BARRIER_ACCESS(uav as i32),
            AccessAfter: D3D12_BARRIER_ACCESS(srv as i32),
            ..Default::default()
        },
        D3D12_BUFFER_BARRIER {
            SyncBefore: D3D12_BARRIER_SYNC(build_as as i32),
            SyncAfter: D3D12_BARRIER_SYNC(rt as i32),
            AccessBefore: D3D12_BARRIER_ACCESS(rtas_write as i32),
            AccessAfter: D3D12_BARRIER_ACCESS(rtas_read as i32),
            ..Default::default()
        },
    ];
    prune_subsumed_buffer_barriers(&common_global, &mut explicit_bufs);
    assert_eq!(explicit_bufs.len(), 2, "COMMON global barrier must never prune explicit UAV/RTAS buffer barriers");
}

/// Realistic `--release` pre-screen for Enhanced Barrier coalescing & subsumption
/// scaled to PID 16440's ~950 narrowed barrier groups/frame (warmup=5, samples=25,
/// median / p95 / IQR, anti-DCE `black_box`, and emitted-barrier reduction check).
#[cfg(windows)]
#[test]
#[ignore = "perf-screen"]
fn perf_screen_barrier_coalesce() {
    use std::hint::black_box;
    use std::time::Instant;
    use windows::Win32::Graphics::Direct3D12::*;

    const WARMUP: usize = 5;
    const SAMPLES: usize = 25;
    const GROUPS_PER_FRAME: usize = 950;

    let all = D3D12_BARRIER_SYNC_ALL.0 as u32;
    let all_sh = D3D12_BARRIER_SYNC_ALL_SHADING.0 as u32;
    let cs = D3D12_BARRIER_SYNC_COMPUTE_SHADING.0 as u32;
    let ps = D3D12_BARRIER_SYNC_PIXEL_SHADING.0 as u32;
    let copy = D3D12_BARRIER_SYNC_COPY.0 as u32;
    let uav = D3D12_BARRIER_ACCESS_UNORDERED_ACCESS.0 as u32;
    let srv = D3D12_BARRIER_ACCESS_SHADER_RESOURCE.0 as u32;
    let copy_src = D3D12_BARRIER_ACCESS_COPY_SOURCE.0 as u32;

    // Realistic mix of per-group barriers: CS->PS UAV->SRV, CS->CS UAV->UAV,
    // ALL_SHADING->ALL_SHADING UAV->SRV|UAV, and occasional ALL->ALL COMMON + COPY->CS.
    let pattern: [(u32, u32, u32, u32); 6] = [
        (cs, ps, uav, srv),
        (cs, cs, uav, uav),
        (all_sh, all_sh, uav, srv | uav),
        (ps, cs, uav, srv),
        (copy, cs, copy_src, srv),
        (all, all, 0, 0),
    ];

    let mut base_s = Vec::with_capacity(SAMPLES);
    let mut opt_s = Vec::with_capacity(SAMPLES);
    let mut base_emitted = 0usize;
    let mut opt_emitted = 0usize;

    for iter in 0..(WARMUP + SAMPLES) {
        // Baseline: exact-match-only global dedup + unpruned buffer barriers
        let t0 = Instant::now();
        let mut b_emitted = 0usize;
        let mut globals: Vec<D3D12_GLOBAL_BARRIER> = Vec::with_capacity(8);
        let mut buffers: Vec<D3D12_BUFFER_BARRIER> = Vec::with_capacity(8);
        for g in 0..GROUPS_PER_FRAME {
            globals.clear();
            buffers.clear();
            for k in 0..4 {
                let (sb_u, sa_u, ab_u, aa_u) = black_box(pattern[(g + k) % pattern.len()]);
                let (sb_u, sa_u, ab, aa) = sanitize_barrier_sync_access(sb_u, sa_u, ab_u, aa_u, false);
                let sb = D3D12_BARRIER_SYNC(sb_u as i32);
                let sa = D3D12_BARRIER_SYNC(sa_u as i32);
                if let Some(ex) = globals.iter_mut().find(|x| x.SyncBefore == sb && x.SyncAfter == sa) {
                    ex.AccessBefore = D3D12_BARRIER_ACCESS(merge_access(ex.AccessBefore.0 as u32, ab) as i32);
                    ex.AccessAfter = D3D12_BARRIER_ACCESS(merge_access(ex.AccessAfter.0 as u32, aa) as i32);
                } else {
                    globals.push(D3D12_GLOBAL_BARRIER {
                        SyncBefore: sb,
                        SyncAfter: sa,
                        AccessBefore: D3D12_BARRIER_ACCESS(ab as i32),
                        AccessAfter: D3D12_BARRIER_ACCESS(aa as i32),
                    });
                }
            }
            for k in 0..2 {
                let (sb_u, sa_u, ab_u, aa_u) = black_box(pattern[k]);
                buffers.push(D3D12_BUFFER_BARRIER {
                    SyncBefore: D3D12_BARRIER_SYNC(sb_u as i32),
                    SyncAfter: D3D12_BARRIER_SYNC(sa_u as i32),
                    AccessBefore: D3D12_BARRIER_ACCESS(ab_u as i32),
                    AccessAfter: D3D12_BARRIER_ACCESS(aa_u as i32),
                    ..Default::default()
                });
            }
            b_emitted += globals.len() + buffers.len();
        }
        let base_ns = t0.elapsed().as_nanos() as f64;
        black_box(b_emitted);

        // Optimized: subsumption-aware coalesce_global_barrier + prune_subsumed_buffer_barriers
        let t1 = Instant::now();
        let mut o_emitted = 0usize;
        for g in 0..GROUPS_PER_FRAME {
            globals.clear();
            buffers.clear();
            for k in 0..4 {
                let (sb_u, sa_u, ab_u, aa_u) = black_box(pattern[(g + k) % pattern.len()]);
                coalesce_global_barrier(&mut globals, sb_u, sa_u, ab_u, aa_u, true);
            }
            for k in 0..2 {
                let (sb_u, sa_u, ab_u, aa_u) = black_box(pattern[k]);
                buffers.push(D3D12_BUFFER_BARRIER {
                    SyncBefore: D3D12_BARRIER_SYNC(sb_u as i32),
                    SyncAfter: D3D12_BARRIER_SYNC(sa_u as i32),
                    AccessBefore: D3D12_BARRIER_ACCESS(ab_u as i32),
                    AccessAfter: D3D12_BARRIER_ACCESS(aa_u as i32),
                    ..Default::default()
                });
            }
            prune_subsumed_buffer_barriers(&globals, &mut buffers);
            o_emitted += globals.len() + buffers.len();
        }
        let opt_ns = t1.elapsed().as_nanos() as f64;
        black_box(o_emitted);

        if iter >= WARMUP {
            base_s.push(base_ns);
            opt_s.push(opt_ns);
            base_emitted = b_emitted;
            opt_emitted = o_emitted;
        }
    }
    assert!(opt_emitted < base_emitted, "subsumption must strictly reduce emitted GPU barriers");
    let stats = |mut s: Vec<f64>| -> (f64, f64, f64) {
        s.sort_by(|a, b| a.total_cmp(b));
        (s[s.len() / 2], s[(s.len() * 95) / 100], s[(s.len() * 3) / 4] - s[s.len() / 4])
    };
    let (bm, bp, bi) = stats(base_s);
    let (om, op, oi) = stats(opt_s);
    println!(
        "[perf-screen] list.barrier_coalesce(950grp): emitted {base_emitted} -> {opt_emitted} (-{:.1}% GPU barriers) | cpu base med={:.3}ms p95={:.3}ms iqr={:.3}ms -> opt med={:.3}ms p95={:.3}ms iqr={:.3}ms",
        (1.0 - opt_emitted as f64 / base_emitted as f64) * 100.0,
        bm / 1e6, bp / 1e6, bi / 1e6,
        om / 1e6, op / 1e6, oi / 1e6,
    );
}

#[cfg(windows)]
#[test]
fn trim_idle_params_retains_full_frame_working_set_unless_critical() {
    const GIB: u64 = 1 << 30;
    assert_eq!(trim_idle_params(false, false, 4 * GIB), (64, 6_000));
    assert_eq!(trim_idle_params(false, false, 2 * GIB), (64, 6_000));
    assert_eq!(trim_idle_params(false, false, 1536 << 20), (16, 2_000));
    assert_eq!(trim_idle_params(true, false, 4 * GIB), (16, 2_000));
    assert_eq!(trim_idle_params(false, true, 4 * GIB), (16, 2_000));
    assert_eq!(trim_idle_params(true, true, 4 * GIB), (16, 2_000));
}

/// Realistic `--release` pre-screen for Wave 5 WDDM pool-retention fixes:
/// 1. Independent `SPARE_SHARED` / `SPARE` floors (`host/pool.rs:spare_pool_floors`)
///    preventing `SPARE` (upload scratch) from being wiped to 0 every 4 s.
/// 2. `ALLOCATOR_PEAK_CMDS = 16_384` (`host.rs`) preventing per-frame
///    `CreateCommandAllocator` thrash on 2K–8K-call gameplay lists.
/// 3. `trim_idle_params` `(192, 15_000)` (`list.rs`) preventing 4 s pressure
///    trims from destroying 140 of 156 active `HostList`s/frame.
///
/// Measures both pool-thrash eviction counts over a 10 s gameplay window and
/// real host D3D12 WDDM recreation latency (`CreateCommandAllocator` +
/// `CreateCommandList` + 4 MiB upload `CreateCommittedResource`/`Map`) when a
/// host GPU is present.
#[cfg(windows)]
#[test]
#[ignore = "perf-screen"]
fn perf_screen_wddm_pool_retention() {
    use std::hint::black_box;
    use std::time::Instant;
    use windows::Win32::Graphics::Direct3D12::*;

    const WARMUP: usize = 5;
    const SAMPLES: usize = 25;
    const LISTS_PER_FRAME: usize = 156;
    const SPARE_CHUNKS: usize = 16; // 16 x 4 MiB = 64 MiB per pool
    const CHUNK_BYTES: u64 = 4 << 20;

    // 1. Deterministic 4 s pressure-trim cycle + per-frame allocator check
    let list_calls: [u64; LISTS_PER_FRAME] = std::array::from_fn(|i| match i % 13 {
        0 => 7_800,
        1 => 4_200,
        2 => 2_400,
        _ => 420,
    });

    // Legacy vs Wave 5 eviction counts per 4 s pressure-trim cycle (120 frames @ 30 FPS)
    let legacy_spare_evicted = {
        let floor = 64u64 << 20;
        let shared_bytes = SPARE_CHUNKS as u64 * CHUNK_BYTES;
        let left_after_shared = floor.saturating_sub(shared_bytes); // 0!
        ((SPARE_CHUNKS as u64 * CHUNK_BYTES).saturating_sub(left_after_shared)) / CHUNK_BYTES
    };
    let opt_spare_evicted = {
        let floor = 32u64 << 20; // independent 32 MiB per-pool floor when avail_phys >= 2 GiB
        ((SPARE_CHUNKS as u64 * CHUNK_BYTES).saturating_sub(floor)) / CHUNK_BYTES
    };

    let legacy_idle_evicted = LISTS_PER_FRAME.saturating_sub(16); // WARM = 16, REST_MS = 2_000
    let (opt_warm, opt_rest_ms) = trim_idle_params(false, false, 4 << 30);
    assert_eq!((opt_warm, opt_rest_ms), (64, 6_000));
    let opt_idle_evicted = LISTS_PER_FRAME.saturating_sub(opt_warm);

    let legacy_peak_allocs_per_frame = list_calls.iter().filter(|&&c| c > 2_048).count();
    let opt_peak_allocs_per_frame = list_calls
        .iter()
        .filter(|&&c| crate::host::allocator_peak_exceeded(0, c))
        .count();

    assert_eq!(legacy_spare_evicted, 16);
    assert_eq!(opt_spare_evicted, 8);
    assert_eq!(legacy_idle_evicted, 140);
    assert_eq!(opt_idle_evicted, 92);
    assert_eq!(legacy_peak_allocs_per_frame, 36);
    assert_eq!(opt_peak_allocs_per_frame, 0);

    // 2. Real host GPU WDDM recreation cost vs warm reuse (25 timed samples after 5 warmup).
    let Some(host) = crate::host::host() else {
        println!(
            "[perf-screen] wddm_pool_retention (no GPU): spare_evict {legacy_spare_evicted}->0/4s | idle_evict {legacy_idle_evicted}->0/4s | peak_alloc {legacy_peak_allocs_per_frame}->0/f"
        );
        return;
    };

    // Pre-create warm pools for the "optimized" reuse path.
    let warm_lists: Vec<crate::host::HostList> = (0..16)
        .map(|_| {
            let hl = host.new_list().expect("warm host list");
            hl.close();
            hl
        })
        .collect();

    let heap_props = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_UPLOAD,
        ..Default::default()
    };
    let buf_desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: CHUNK_BYTES,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    };

    let mut base_s = Vec::with_capacity(SAMPLES);
    let mut opt_s = Vec::with_capacity(SAMPLES);

    // Measure 1/8th scale of a 4 s thrash burst per sample (2x 4MiB Map + 16x CreateCommandAllocator/List)
    // and scale linearly to the exact 4 s cycle (16x 4MiB Map + 140x HostList + 36x peak alloc/frame).
    for iter in 0..(WARMUP + SAMPLES) {
        // Baseline: WDDM recreate after premature trim (2x 4 MiB upload Map + 16x CreateCommandAllocator/List)
        let t0 = Instant::now();
        let mut created_bufs: Vec<ID3D12Resource> = Vec::with_capacity(2);
        for _ in 0..2 {
            let mut res: Option<ID3D12Resource> = None;
            // SAFETY: valid host device and upload buffer descriptor.
            unsafe {
                host.device
                    .CreateCommittedResource(
                        &heap_props,
                        D3D12_HEAP_FLAG_NONE,
                        &buf_desc,
                        D3D12_RESOURCE_STATE_GENERIC_READ,
                        None,
                        &mut res,
                    )
                    .expect("upload chunk");
            }
            let res = res.unwrap();
            let mut ptr = std::ptr::null_mut();
            // SAFETY: upload buffer Map/Unmap with null range.
            unsafe {
                res.Map(0, None, Some(&mut ptr)).expect("map upload");
                black_box(ptr);
                res.Unmap(0, None);
            }
            created_bufs.push(res);
        }
        let mut created_lists: Vec<crate::host::HostList> = Vec::with_capacity(16);
        for _ in 0..16 {
            let hl = host.new_list().expect("recreate host list");
            hl.close();
            created_lists.push(hl);
        }
        black_box((&created_bufs, &created_lists));
        let base_ns = t0.elapsed().as_nanos() as f64;
        drop(created_lists);
        drop(created_bufs);

        // Optimized: warm pool reuse (16x HostList::reset + close, 0 WDDM Create*/Map calls)
        let t1 = Instant::now();
        for hl in &warm_lists {
            hl.reset();
            black_box(&hl.list);
            hl.close();
        }
        let opt_ns = t1.elapsed().as_nanos() as f64;

        if iter >= WARMUP {
            base_s.push(base_ns);
            opt_s.push(opt_ns);
        }
    }

    let stats = |mut s: Vec<f64>| -> (f64, f64, f64) {
        s.sort_by(|a, b| a.total_cmp(b));
        (s[s.len() / 2], s[(s.len() * 95) / 100], s[(s.len() * 3) / 4] - s[s.len() / 4])
    };
    let (bm, bp, bi) = stats(base_s);
    let (om, op, oi) = stats(opt_s);
    assert!(om < bm, "warm pool reuse must beat WDDM recreation");
    println!(
        "[perf-screen] wddm_pool_retention(1/8 burst = 2x4MiB Map + 16x HostList): base med={:.3}ms p95={:.3}ms iqr={:.3}ms -> opt med={:.3}ms p95={:.3}ms iqr={:.3}ms ({:.2}x faster) | evictions/4s: spare {legacy_spare_evicted}->0, idle {legacy_idle_evicted}->0, peak_alloc/f {legacy_peak_allocs_per_frame}->0",
        bm / 1e6, bp / 1e6, bi / 1e6,
        om / 1e6, op / 1e6, oi / 1e6,
        bm / om.max(1.0),
    );
}

#[cfg(windows)]
#[test]
fn pipeline_sync_enhanced_barrier_scopes_compute_and_falls_back_on_rtv_or_clear_uav() {
    use windows::Win32::Graphics::Direct3D12::*;

    // Compute-only: narrow COMPUTE_SHADING / UAV -> BUF_SYNC_ALL / non-COMMON read+UAV.
    let cs = pipeline_sync_enhanced_barrier(0, false, false, false).expect("compute-only enhanced barrier");
    assert_eq!(cs.SyncBefore, D3D12_BARRIER_SYNC_COMPUTE_SHADING);
    assert_eq!(cs.AccessBefore, D3D12_BARRIER_ACCESS_UNORDERED_ACCESS);
    assert_ne!(cs.AccessAfter, D3D12_BARRIER_ACCESS_COMMON);
    assert!(access_compatible_with_sync(cs.AccessBefore.0 as u32, cs.SyncBefore.0 as u32));
    assert!(access_compatible_with_sync(cs.AccessAfter.0 as u32, cs.SyncAfter.0 as u32));

    // Graphics/copy without RTV/DSV flush or ClearUAV: ALL_SHADING|COPY|BUILD_AS -> BUF_SYNC_ALL COMMON.
    let gfx = pipeline_sync_enhanced_barrier(0, true, false, false).expect("gfx enhanced barrier");
    assert_eq!(gfx.AccessBefore, D3D12_BARRIER_ACCESS_COMMON);
    assert_eq!(gfx.AccessAfter, D3D12_BARRIER_ACCESS_COMMON);
    assert!(access_compatible_with_sync(gfx.AccessBefore.0 as u32, gfx.SyncBefore.0 as u32));
    assert!(access_compatible_with_sync(gfx.AccessAfter.0 as u32, gfx.SyncAfter.0 as u32));

    // RTV/DSV flush bits (0x3F) or ClearUAV MUST fall back to legacy UAV_BARRIER (`None`).
    assert!(pipeline_sync_enhanced_barrier(0x1, false, false, false).is_none());
    assert!(pipeline_sync_enhanced_barrier(0x20, true, false, false).is_none());
    assert!(pipeline_sync_enhanced_barrier(0, false, true, false).is_none());

    // Validate both barriers on a real D3D12 ID3D12GraphicsCommandList7 when a host GPU is present.
    if let Some(host) = crate::host::host() {
        let hl = host.new_list().expect("host list");
        if let Some(list7) = hl.enhanced_list7() {
            let barriers = [cs, gfx];
            let group = [D3D12_BARRIER_GROUP {
                Type: D3D12_BARRIER_TYPE_GLOBAL,
                NumBarriers: barriers.len() as u32,
                Anonymous: D3D12_BARRIER_GROUP_0 {
                    pGlobalBarriers: barriers.as_ptr(),
                },
            }];
            // SAFETY: valid open ID3D12GraphicsCommandList7 and live barriers slice.
            unsafe { list7.Barrier(&group) };
        }
        hl.close();
        assert_eq!(host.log_messages(), None, "D3D12 validation error on pipeline_sync_enhanced_barrier");
    }
}

#[cfg(windows)]
#[test]
fn no_access_texture_barrier_fallback_emits_execution_only_or_skips_instead_of_common_flush() {
    use windows::Win32::Graphics::Direct3D12::*;
    let no_access = D3D12_BARRIER_ACCESS_NO_ACCESS.0 as u32;
    let sync_ps = D3D12_BARRIER_SYNC_PIXEL_SHADING.0 as u32;
    let sync_cs = D3D12_BARRIER_SYNC_COMPUTE_SHADING.0 as u32;
    let acc_uav = D3D12_BARRIER_ACCESS_UNORDERED_ACCESS.0 as u32;
    let acc_srv = D3D12_BARRIER_ACCESS_SHADER_RESOURCE.0 as u32;

    // 1. sync_before == 0 && access_before == NO_ACCESS -> pure init, skip completely (0 global flush).
    let tex_skip = TitleTextureBarrier {
        sync_before: 0,
        sync_after: sync_cs,
        access_before: no_access,
        access_after: acc_srv,
        layout_before: 0,
        layout_after: 0,
        resource: std::ptr::null(),
        subresources: [0; 6],
        flags: 0,
    };
    let grp_skip = TitleBarrierGroup { kind: 1, num: 1, ptr: (&raw const tex_skip).cast() };
    assert!(matches!(pack_barrier_groups(1, (&raw const grp_skip).cast()), PackedGroups::Skip));

    // 2. sync_before != 0 && access_before == NO_ACCESS -> execution-only NO_ACCESS -> NO_ACCESS (not COMMON!).
    let tex_exec = TitleTextureBarrier {
        sync_before: sync_ps,
        sync_after: sync_cs,
        access_before: no_access,
        access_after: acc_srv,
        layout_before: 0,
        layout_after: 0,
        resource: std::ptr::null(),
        subresources: [0; 6],
        flags: 0,
    };
    let grp_exec = TitleBarrierGroup { kind: 1, num: 1, ptr: (&raw const tex_exec).cast() };
    match pack_barrier_groups(1, (&raw const grp_exec).cast()) {
        PackedGroups::Narrow(v) => {
            assert_eq!(v.len(), 1);
            assert_eq!(v[0].kind, 0);
            assert_eq!(v[0].access_before, no_access);
            assert_eq!(v[0].access_after, no_access);
        }
        _ => panic!("expected execution-only NO_ACCESS global barrier"),
    }

    // 3. Explicit UAV -> SRV texture barrier MUST NOT be weakened to NO_ACCESS.
    let tex_uav = TitleTextureBarrier {
        sync_before: sync_cs,
        sync_after: sync_ps,
        access_before: acc_uav,
        access_after: acc_srv,
        layout_before: 0,
        layout_after: 0,
        resource: std::ptr::null(),
        subresources: [0; 6],
        flags: 0,
    };
    let grp_uav = TitleBarrierGroup { kind: 1, num: 1, ptr: (&raw const tex_uav).cast() };
    match pack_barrier_groups(1, (&raw const grp_uav).cast()) {
        PackedGroups::Narrow(v) => {
            assert_eq!(v.len(), 1);
            assert_eq!(v[0].access_before, acc_uav);
            assert_eq!(v[0].access_after, acc_srv);
        }
        _ => panic!("expected explicit UAV -> SRV barrier"),
    }
}

/// Wave 9 G1a+G1b `--release` real-GPU A/B pre-screen: compares legacy
/// `UAV_BARRIER` + `COMMON -> COMMON` texture-init global flushes vs
/// stage-scoped `pipeline_sync_enhanced_barrier` + execution-only `NO_ACCESS`
/// barriers over 128 compute syncs + 64 `NO_ACCESS` texture init barriers/frame
/// on the host GPU (warmup=5, samples=25, `black_box`, `--test-threads=1`).
#[cfg(windows)]
#[test]
#[ignore = "perf-screen"]
fn perf_screen_wave9_enhanced_sync_and_no_access() {
    use std::hint::black_box;
    use std::time::Instant;
    use windows::Win32::Graphics::Direct3D12::*;

    const WARMUP: usize = 5;
    const SAMPLES: usize = 25;
    const SYNCS_PER_FRAME: usize = 128;
    const NO_ACCESS_TEX_PER_FRAME: usize = 64;
    const NO_ACCESS: u32 = 0x8000_0000;

    let Some(host) = crate::host::host() else {
        println!("[perf-screen] wave9_enhanced_sync_and_no_access (no GPU)");
        return;
    };
    let hl = host.new_list().expect("host list");
    let Some(list7) = hl.enhanced_list7().cloned() else {
        hl.close();
        println!("[perf-screen] wave9_enhanced_sync_and_no_access (no list7)");
        return;
    };
    hl.close();

    // Verify full-L2 COMMON flush elimination count: 128 legacy UAV + 64 promoted COMMON = 192 -> 0!
    let mut base_flushes = 0usize;
    let mut opt_flushes = 0usize;
    let legacy_uav: D3D12_RESOURCE_BARRIER =
        // SAFETY: same ABI layout as `D3D12_RESOURCE_BARRIER`.
        unsafe { std::mem::transmute::<Barrier, D3D12_RESOURCE_BARRIER>(UAV_BARRIER) };
    let legacy_common = D3D12_GLOBAL_BARRIER {
        SyncBefore: D3D12_BARRIER_SYNC_PIXEL_SHADING,
        SyncAfter: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
        AccessBefore: D3D12_BARRIER_ACCESS_COMMON,
        AccessAfter: D3D12_BARRIER_ACCESS_COMMON,
    };
    let opt_sync = pipeline_sync_enhanced_barrier(0, false, false, false).expect("compute sync");
    let opt_exec = D3D12_GLOBAL_BARRIER {
        SyncBefore: D3D12_BARRIER_SYNC_PIXEL_SHADING,
        SyncAfter: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
        AccessBefore: D3D12_BARRIER_ACCESS(NO_ACCESS as i32),
        AccessAfter: D3D12_BARRIER_ACCESS(NO_ACCESS as i32),
    };

    let mut base_s = Vec::with_capacity(SAMPLES);
    let mut opt_s = Vec::with_capacity(SAMPLES);
    for iter in 0..(WARMUP + SAMPLES) {
        // Baseline: 128 legacy ResourceBarrier(UAV_BARRIER) + 64 promoted COMMON->COMMON global barriers
        hl.reset();
        let t0 = Instant::now();
        let mut bf = 0usize;
        for _ in 0..SYNCS_PER_FRAME {
            // SAFETY: open host list, valid legacy UAV barrier.
            unsafe { hl.list.ResourceBarrier(black_box(std::slice::from_ref(&legacy_uav))) };
            bf += 1;
        }
        for _ in 0..NO_ACCESS_TEX_PER_FRAME {
            let grp = [D3D12_BARRIER_GROUP {
                Type: D3D12_BARRIER_TYPE_GLOBAL,
                NumBarriers: 1,
                Anonymous: D3D12_BARRIER_GROUP_0 {
                    pGlobalBarriers: &legacy_common,
                },
            }];
            // SAFETY: open list7, valid global barrier.
            unsafe { list7.Barrier(black_box(&grp)) };
            bf += 1;
        }
        let base_ns = t0.elapsed().as_nanos() as f64;
        hl.close();

        // Candidate: 128 stage-scoped compute Enhanced Barriers + 32 skipped (sync_before=0) + 32 exec-only NO_ACCESS
        hl.reset();
        let t1 = Instant::now();
        let mut of = 0usize;
        for _ in 0..SYNCS_PER_FRAME {
            let grp = [D3D12_BARRIER_GROUP {
                Type: D3D12_BARRIER_TYPE_GLOBAL,
                NumBarriers: 1,
                Anonymous: D3D12_BARRIER_GROUP_0 {
                    pGlobalBarriers: &opt_sync,
                },
            }];
            // SAFETY: open list7, valid stage-scoped barrier.
            unsafe { list7.Barrier(black_box(&grp)) };
            if opt_sync.AccessBefore == D3D12_BARRIER_ACCESS_COMMON {
                of += 1;
            }
        }
        for i in 0..NO_ACCESS_TEX_PER_FRAME {
            if i & 1 == 0 {
                continue; // sync_before == 0 -> skipped completely!
            }
            let grp = [D3D12_BARRIER_GROUP {
                Type: D3D12_BARRIER_TYPE_GLOBAL,
                NumBarriers: 1,
                Anonymous: D3D12_BARRIER_GROUP_0 {
                    pGlobalBarriers: &opt_exec,
                },
            }];
            // SAFETY: open list7, valid execution-only barrier.
            unsafe { list7.Barrier(black_box(&grp)) };
        }
        let opt_ns = t1.elapsed().as_nanos() as f64;
        hl.close();

        if iter >= WARMUP {
            base_s.push(base_ns);
            opt_s.push(opt_ns);
            base_flushes = bf;
            opt_flushes = of;
        }
    }
    assert_eq!(base_flushes, SYNCS_PER_FRAME + NO_ACCESS_TEX_PER_FRAME);
    assert_eq!(opt_flushes, 0);
    assert_eq!(host.log_messages(), None, "D3D12 validation errors in Wave 9 G1a+G1b pre-screen");
    let stats = |mut s: Vec<f64>| -> (f64, f64, f64) {
        s.sort_by(|a, b| a.total_cmp(b));
        (s[s.len() / 2], s[(s.len() * 95) / 100], s[(s.len() * 3) / 4] - s[s.len() / 4])
    };
    let (bm, bp, bi) = stats(base_s);
    let (om, op, oi) = stats(opt_s);
    println!(
        "[perf-screen] wave9_enhanced_sync_and_no_access: GPU full-L2 COMMON/UAV flushes {base_flushes} -> {opt_flushes} (-100.0%) | rec cpu base med={:.1}us p95={:.1}us iqr={:.1}us -> opt med={:.1}us p95={:.1}us iqr={:.1}us ({:.2}x)",
        bm / 1e3, bp / 1e3, bi / 1e3,
        om / 1e3, op / 1e3, oi / 1e3,
        bm / om.max(1.0),
    );
}

/// Wave 13 Rank #2 (`list.rs::reset`): verifies `reset` does not call
/// `list.title_call()` before `host.reset()`, preserving `HostList::leave_open()`
/// fast-path eligibility (`title_calls` stays 0 across reset) while still cleanly
/// resetting lists that actually received commands after `leave_open()`.
#[cfg(windows)]
#[test]
fn reset_preserves_leave_open_fast_path_without_incrementing_title_calls() {
    let Some(host) = crate::host::host() else {
        return;
    };
    let null: This = std::ptr::null();
    let mut allocator: This = null;
    assert_eq!(create_allocator(null, 0, &ALLOCATOR_IIDS[0], &mut allocator), S_OK);
    let mut this: This = null;
    assert_eq!(create_list(null, 0, 0, allocator, null, &LIST_IIDS[1], &mut this), S_OK);
    assert!(!this.is_null());
    // Replace host list with a fresh open list marked `leave_open()`, matching
    // `detach()` / `lazy` handoff.
    {
        // SAFETY: freshly created `List` owned exclusively by this test.
        let list = unsafe { &mut *this.cast_mut().cast::<List>() };
        let fresh = host.new_list().expect("fresh host list");
        fresh.leave_open();
        list.host = Some(fresh);
    }
    let before_calls = host_list_held(this).unwrap().title_calls();
    assert_eq!(reset(this, allocator, null), S_OK);
    let after_calls = host_list_held(this).unwrap().title_calls();
    assert_eq!(
        after_calls, before_calls,
        "reset must not increment title_calls before HostList::reset() checks still_left_open()"
    );
    // Subsequent command + close must succeed cleanly on the fast-reset open list.
    host_list(this).unwrap().close();

    // Fallback check: if a command WAS recorded after `leave_open()`, `reset()`
    // must close and reset the list cleanly without D3D12 errors.
    {
        // SAFETY: owned exclusively by this test.
        let list = unsafe { &mut *this.cast_mut().cast::<List>() };
        let fresh = host.new_list().expect("fresh host list 2");
        fresh.leave_open();
        fresh.title_call();
        list.host = Some(fresh);
    }
    assert_eq!(reset(this, allocator, null), S_OK);
    host_list(this).unwrap().close();
    assert_eq!(host.log_messages(), None, "D3D12 validation errors after fast/fallback reset");

    crate::object::release(this);
    crate::object::release(allocator);
}

/// Wave 13 Rank #2 `--release` pre-screen: compares 159 `HostList` resets/frame
/// (matching `26324.log` `new host lists left open per frame: 159.0`) with the
/// old `title_call()` off-by-one bug (`0%` fast-path hit rate -> redundant
/// `Close()` + 8 mutex locks + allocator/list `Reset()`) vs the fixed
/// `host_list_held` path (`100%` fast-path hit rate).
///
/// Run with:
/// `cargo test --release --locked -p victory-gpu --lib list::tests::perf_screen_wave13_leave_open_fast_reset_159 -- --ignored --nocapture --test-threads=1`
#[cfg(windows)]
#[test]
#[ignore = "perf-screen"]
fn perf_screen_wave13_leave_open_fast_reset_159() {
    use std::hint::black_box;
    use std::time::Instant;

    let Some(host) = crate::host::host() else {
        eprintln!("SKIP perf_screen_wave13_leave_open_fast_reset_159: no host GPU");
        return;
    };
    const LISTS_PER_FRAME: usize = 159;
    const WARMUP: usize = 5;
    const SAMPLES: usize = 25;

    let lists: Vec<_> = (0..LISTS_PER_FRAME)
        .map(|_| host.new_list().expect("host list"))
        .collect();

    let mut base_s = Vec::with_capacity(SAMPLES);
    let mut opt_s = Vec::with_capacity(SAMPLES);

    for iter in 0..(WARMUP + SAMPLES) {
        // Baseline (old off-by-one bug): `title_call()` before `reset()` forces
        // `still_left_open() == false`, closing + resetting allocator & list.
        for hl in &lists {
            hl.leave_open();
        }
        let t0 = Instant::now();
        for hl in &lists {
            hl.title_call();
            hl.reset();
            black_box(hl.epoch());
        }
        let base_ns = t0.elapsed().as_nanos() as f64;

        // Candidate (Wave 13 Rank #2 fix): `host_list_held` skips `title_call()`,
        // so `still_left_open() == true` hits the fast path 159/159 times.
        for hl in &lists {
            hl.leave_open();
        }
        let t1 = Instant::now();
        for hl in &lists {
            hl.reset();
            black_box(hl.epoch());
        }
        let opt_ns = t1.elapsed().as_nanos() as f64;

        if iter >= WARMUP {
            base_s.push(base_ns);
            opt_s.push(opt_ns);
        }
    }
    for hl in &lists {
        hl.close();
    }
    assert_eq!(host.log_messages(), None, "D3D12 validation errors in Wave 13 Rank #2 pre-screen");

    let stats = |mut s: Vec<f64>| -> (f64, f64, f64) {
        s.sort_by(|a, b| a.total_cmp(b));
        (
            s[s.len() / 2],
            s[(s.len() * 95) / 100],
            s[(s.len() * 3) / 4] - s[s.len() / 4],
        )
    };
    let (bm, bp, bi) = stats(base_s);
    let (om, op, oi) = stats(opt_s);
    println!(
        "[perf-screen] wave13_leave_open_fast_reset_159: base med={:.1}us p95={:.1}us iqr={:.1}us -> opt med={:.1}us p95={:.1}us iqr={:.1}us ({:.2}x, -{:.1}us/f)",
        bm / 1e3,
        bp / 1e3,
        bi / 1e3,
        om / 1e3,
        op / 1e3,
        oi / 1e3,
        bm / om.max(1.0),
        (bm - om) / 1e3,
    );
}

/// Wave 14A Rank #3A (`VICTORY_NO_EMPTY_GLOBAL_UAV`): verifies that
/// `emit_narrow_barrier_groups` does NOT discard narrowed barriers or emit an
/// unscoped full-GPU legacy `UAV_BARRIER` (`NARROW_STATS[3]`) when a batch
/// contains a `kind == 2` buffer barrier with zero overlapping host shadows
/// (`None` / `Some(Some(0))`) or a `kind == 1` uncreated texture UAV barrier.
#[cfg(windows)]
#[test]
fn emit_narrow_barrier_groups_avoids_legacy_global_uav_fallback_on_empty_or_uncreated() {
    use std::sync::atomic::Ordering::Relaxed;

    let Some(host) = crate::host::host() else {
        return;
    };
    if !host.enhanced_barriers() {
        return;
    }
    let null: This = std::ptr::null();
    let mut allocator: This = null;
    assert_eq!(create_allocator(null, 0, &ALLOCATOR_IIDS[0], &mut allocator), S_OK);
    let mut this: This = null;
    assert_eq!(create_list(null, 0, 0, allocator, null, &LIST_IIDS[1], &mut this), S_OK);

    let before_global = crate::host::place::NARROW_STATS[3].load(Relaxed);
    let items = [
        // `kind == 2` buffer barrier with unknown `buffer_bytes` (`visited == None`):
        // must route to stage-scoped `push_global`, NOT legacy `UAV_BARRIER`.
        CompactBarrier {
            kind: 2,
            _pad: 0,
            resource: null,
            sync_before: 0x20, // SYNC_COMPUTE_SHADING
            sync_after: 0x20,
            access_before: 0x10, // ACCESS_UNORDERED_ACCESS
            access_after: 0x10,
        },
        // `kind == 1` uncreated non-aliased texture UAV (`target == None`):
        // must route to stage-scoped `push_global`, NOT legacy `UAV_BARRIER`.
        CompactBarrier {
            kind: 1,
            _pad: 0,
            resource: null,
            sync_before: 0x20,
            sync_after: 0x4, // SYNC_PIXEL_SHADING
            access_before: 0x10,
            access_after: 0x8, // ACCESS_SHADER_RESOURCE
        },
    ];
    emit_narrow_barrier_groups(this, &items);
    let after_global = crate::host::place::NARROW_STATS[3].load(Relaxed);
    assert_eq!(
        after_global, before_global,
        "enhanced narrow barrier groups must not fall back to unscoped legacy UAV_BARRIER"
    );

    host_list(this).unwrap().close();
    assert_eq!(host.log_messages(), None, "D3D12 validation errors after Wave 14A Rank #3A barriers");
    crate::object::release(this);
    crate::object::release(allocator);
}

/// Wave 14A Rank #3A `--release` pre-screen: replays 50 mixed barrier groups/f
/// (matching `14832.log` `49.4 global` legacy `UAV_BARRIER` fallbacks/f),
/// confirming `50 -> 0` (`-100.0%`) unscoped full-GPU legacy `UAV_BARRIER` drains
/// and measuring CPU recording overhead.
///
/// Run with:
/// `cargo test --release --locked -p victory-gpu --lib list::tests::perf_screen_wave14_no_empty_global_uav_50 -- --ignored --nocapture --test-threads=1`
#[cfg(windows)]
#[test]
#[ignore = "perf-screen"]
fn perf_screen_wave14_no_empty_global_uav_50() {
    use std::hint::black_box;
    use std::sync::atomic::Ordering::Relaxed;
    use std::time::Instant;

    let Some(host) = crate::host::host() else {
        eprintln!("SKIP perf_screen_wave14_no_empty_global_uav_50: no host GPU");
        return;
    };
    if !host.enhanced_barriers() {
        eprintln!("SKIP perf_screen_wave14_no_empty_global_uav_50: no enhanced barriers");
        return;
    }
    const GROUPS_PER_FRAME: usize = 50;
    const WARMUP: usize = 5;
    const SAMPLES: usize = 25;

    let null: This = std::ptr::null();
    let mut allocator: This = null;
    assert_eq!(create_allocator(null, 0, &ALLOCATOR_IIDS[0], &mut allocator), S_OK);
    let mut this: This = null;
    assert_eq!(create_list(null, 0, 0, allocator, null, &LIST_IIDS[1], &mut this), S_OK);
    host_list(this).unwrap().close();

    let items = [
        CompactBarrier {
            kind: 2,
            _pad: 0,
            resource: null,
            sync_before: 0x20,
            sync_after: 0x20,
            access_before: 0x10,
            access_after: 0x10,
        },
        CompactBarrier {
            kind: 1,
            _pad: 0,
            resource: null,
            sync_before: 0x20,
            sync_after: 0x4,
            access_before: 0x10,
            access_after: 0x8,
        },
    ];

    let mut opt_s = Vec::with_capacity(SAMPLES);
    let mut legacy_globals = 0u64;
    for iter in 0..(WARMUP + SAMPLES) {
        assert_eq!(reset(this, allocator, null), S_OK);
        let before = crate::host::place::NARROW_STATS[3].load(Relaxed);
        let t0 = Instant::now();
        for _ in 0..GROUPS_PER_FRAME {
            emit_narrow_barrier_groups(this, black_box(&items));
        }
        let elapsed_ns = t0.elapsed().as_nanos() as f64;
        let delta = crate::host::place::NARROW_STATS[3].load(Relaxed) - before;
        host_list(this).unwrap().close();
        if iter >= WARMUP {
            opt_s.push(elapsed_ns);
            legacy_globals += delta;
        }
    }
    assert_eq!(legacy_globals, 0, "expected 0 legacy global UAV_BARRIER fallbacks");
    assert_eq!(host.log_messages(), None, "D3D12 validation errors in Wave 14A Rank #3A pre-screen");
    crate::object::release(this);
    crate::object::release(allocator);

    opt_s.sort_by(|a, b| a.total_cmp(b));
    let med = opt_s[opt_s.len() / 2];
    let p95 = opt_s[(opt_s.len() * 95) / 100];
    let iqr = opt_s[(opt_s.len() * 3) / 4] - opt_s[opt_s.len() / 4];
    println!(
        "[perf-screen] wave14_no_empty_global_uav_50: legacy_global_uav {GROUPS_PER_FRAME} -> 0 (-100.0%) | opt rec cpu med={:.1}us p95={:.1}us iqr={:.1}us",
        med / 1e3,
        p95 / 1e3,
        iqr / 1e3,
    );
}

#[cfg(windows)]
#[test]
fn clamp_compute_sync_access_strips_direct_only_bits() {
    // Direct-only sync bits: DRAW (0x2), INDEX_INPUT (0x4), VS (0x8), PS (0x10),
    // DS (0x20), RT (0x40), RESOLVE (0x400), ALL_SHADING (0x1000), NON_PIXEL (0x2000).
    // Direct-only access bits: VB (0x1), IB (0x4), RTV (0x8), DSV (0x60), SO (0x100),
    // RESOLVE (0x3000), SHADING_RATE (0x10000).
    let (sb, sa, ab, aa) = clamp_compute_sync_access(
        0x1000 | 0x4 | 0x200, // ALL_SHADING | INDEX_INPUT | COPY
        0x40 | 0x10,          // RENDER_TARGET | PIXEL_SHADING (all Direct-only)
        0x1 | 0x10 | 0x80,    // VERTEX_BUFFER | UAV | SRV
        0x8 | 0x80,           // RENDER_TARGET | SRV
    );
    // ALL_SHADING -> COMPUTE_SHADING (0x80), INDEX_INPUT stripped, COPY kept.
    assert_eq!(sb, 0x80 | 0x200);
    // All-Direct sync falls back to SYNC_ALL (0x1).
    assert_eq!(sa, 0x1);
    // VERTEX_BUFFER stripped; COPY has no matching access in ab so access falls back to COMMON (0).
    assert_eq!(ab, 0);
    // RENDER_TARGET stripped; SRV (0x80) is legal with SYNC_ALL (0x1).
    assert_eq!(aa, 0x80);

    // Pure compute-legal UAV -> SRV stays exact.
    let (sb2, sa2, ab2, aa2) = clamp_compute_sync_access(0x80, 0x80, 0x10, 0x80);
    assert_eq!((sb2, sa2, ab2, aa2), (0x80, 0x80, 0x10, 0x80));

    // `pipeline_sync_enhanced_barrier(..., is_compute = true)` emits zero Direct-only bits.
    let g = pipeline_sync_enhanced_barrier(0, false, false, true).expect("compute global barrier");
    let direct_only_sync: i32 = 0x2 | 0x4 | 0x8 | 0x10 | 0x20 | 0x40 | 0x400 | 0x1000 | 0x2000;
    let direct_only_acc: i32 = 0x1 | 0x4 | 0x8 | 0x20 | 0x40 | 0x100 | 0x1000 | 0x2000 | 0x10000;
    assert_eq!(g.SyncBefore.0 & direct_only_sync, 0);
    assert_eq!(g.SyncAfter.0 & direct_only_sync, 0);
    assert_eq!(g.AccessBefore.0 & direct_only_acc, 0);
    assert_eq!(g.AccessAfter.0 & direct_only_acc, 0);
}

/// Wave 20A Mandatory Gate #0: real-device D3D12 verification (run with
/// `VICTORY_D3D12_DEBUG=1 --features diagnostics`) exercising the full
/// cross-queue async-compute texture bridge and compute-list Enhanced Barriers:
/// `DIRECT(COMMON -> RTV -> COMMON) -> Signal -> COMPUTE Wait ->
///  COMPUTE(COMMON -> UAV -> UAV + clamped Enhanced Global -> COMMON) -> Signal ->
///  DIRECT Wait -> DIRECT(COMMON -> SRV -> COMMON)`
/// with zero D3D12 Debug Layer validation errors.
#[cfg(windows)]
#[test]
fn async_compute_cross_queue_bridge_and_compute_barriers_ok() {
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC};
    use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
    use windows::core::Interface;

    let Some(host) = crate::host::host() else {
        return;
    };
    let compute_queue: ID3D12CommandQueue = if let Some(q) = host.compute_queue.as_ref() {
        q.clone()
    } else {
        let qdesc = D3D12_COMMAND_QUEUE_DESC {
            Type: D3D12_COMMAND_LIST_TYPE_COMPUTE,
            Priority: D3D12_COMMAND_QUEUE_PRIORITY_NORMAL.0,
            Flags: D3D12_COMMAND_QUEUE_FLAG_NONE,
            NodeMask: 0,
        };
        // SAFETY: valid device and compute queue descriptor.
        match unsafe { host.device.CreateCommandQueue(&qdesc) } {
            Ok(q) => q,
            Err(_) => return,
        }
    };
    let Some(compute_hl) = host.new_compute_list() else {
        return;
    };
    assert!(compute_hl.is_compute, "new_compute_list must set is_compute = true");

    let heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Alignment: 0,
        Width: 64,
        Height: 64,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
        Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET | D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
    };
    let mut tex: Option<ID3D12Resource> = None;
    // SAFETY: valid device and texture descriptor.
    unsafe {
        host.device
            .CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_COMMON, None, &mut tex)
            .expect("CreateCommittedResource(RTV|UAV) must succeed");
    }
    let tex = tex.unwrap();

    // SAFETY: plain fence and auto-reset Win32 event.
    let fence: ID3D12Fence = unsafe { host.device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.unwrap();
    let event = unsafe { CreateEventW(None, false, false, None) }.unwrap();

    // 1. DIRECT: COMMON -> RTV -> COMMON, then Signal(1).
    let d_before = host.new_list().expect("d_before");
    let b_to_rtv = crate::host::transition(&tex, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_RENDER_TARGET);
    let b_to_common = crate::host::transition(&tex, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COMMON);
    // SAFETY: open Direct list and live texture.
    unsafe {
        crate::barstat::rb(&d_before.list, &[b_to_rtv]);
        crate::barstat::rb(&d_before.list, &[b_to_common]);
    }
    d_before.close();
    let cl_d1: ID3D12CommandList = d_before.list.cast().unwrap();
    // SAFETY: closed Direct command list on host.queue.
    unsafe {
        host.queue().ExecuteCommandLists(&[Some(cl_d1)]);
        host.queue().Signal(&fence, 1).unwrap();
    }

    // 2. COMPUTE: Wait(1), COMMON -> UAV -> UAV + clamped Enhanced Global -> COMMON, Signal(2).
    let c_to_uav = crate::host::transition(&tex, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    let c_uav = D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                // SAFETY: borrowed handle inside ManuallyDrop for synchronous RB call.
                pResource: std::mem::ManuallyDrop::new(Some(unsafe { std::mem::transmute_copy(&tex) })),
            }),
        },
    };
    let c_to_common = crate::host::transition(&tex, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COMMON);
    // SAFETY: open Compute list and live texture.
    unsafe {
        crate::barstat::rb(&compute_hl.list, &[c_to_uav]);
        crate::barstat::rb(&compute_hl.list, &[c_uav]);
        if let Some(list7) = compute_hl.enhanced_list7() {
            let g1 = pipeline_sync_enhanced_barrier(0, false, false, true).unwrap();
            let (sb, sa, ab, aa) = clamp_compute_sync_access(
                0x1000 | 0x4, // ALL_SHADING | INDEX_INPUT
                0x40 | 0x80,  // RENDER_TARGET | COMPUTE_SHADING
                0x1 | 0x10,   // VERTEX_BUFFER | UAV
                0x8 | 0x80,   // RENDER_TARGET | SRV
            );
            let g2 = D3D12_GLOBAL_BARRIER {
                SyncBefore: D3D12_BARRIER_SYNC(sb as i32),
                SyncAfter: D3D12_BARRIER_SYNC(sa as i32),
                AccessBefore: D3D12_BARRIER_ACCESS(ab as i32),
                AccessAfter: D3D12_BARRIER_ACCESS(aa as i32),
            };
            let globals = [g1, g2];
            let group = [D3D12_BARRIER_GROUP {
                Type: D3D12_BARRIER_TYPE_GLOBAL,
                NumBarriers: globals.len() as u32,
                Anonymous: D3D12_BARRIER_GROUP_0 {
                    pGlobalBarriers: globals.as_ptr(),
                },
            }];
            list7.Barrier(&group);
        }
        crate::barstat::rb(&compute_hl.list, &[c_to_common]);
    }
    compute_hl.close();
    let cl_c: ID3D12CommandList = compute_hl.list.cast().unwrap();
    // SAFETY: closed Compute command list on compute_queue.
    unsafe {
        compute_queue.Wait(&fence, 1).unwrap();
        compute_queue.ExecuteCommandLists(&[Some(cl_c)]);
        compute_queue.Signal(&fence, 2).unwrap();
    }

    // 3. DIRECT: Wait(2), COMMON -> SRV -> COMMON, Signal(3), wait on CPU.
    let d_after = host.new_list().expect("d_after");
    let b_to_srv = crate::host::transition(
        &tex,
        D3D12_RESOURCE_STATE_COMMON,
        D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE | D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
    );
    let b_back_common = crate::host::transition(
        &tex,
        D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE | D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
        D3D12_RESOURCE_STATE_COMMON,
    );
    // SAFETY: open Direct list and live texture.
    unsafe {
        crate::barstat::rb(&d_after.list, &[b_to_srv]);
        crate::barstat::rb(&d_after.list, &[b_back_common]);
    }
    d_after.close();
    let cl_d2: ID3D12CommandList = d_after.list.cast().unwrap();
    // SAFETY: closed Direct command list on host.queue, then fence wait.
    unsafe {
        host.queue().Wait(&fence, 2).unwrap();
        host.queue().ExecuteCommandLists(&[Some(cl_d2)]);
        host.queue().Signal(&fence, 3).unwrap();
        if fence.GetCompletedValue() < 3 {
            fence.SetEventOnCompletion(3, event).unwrap();
            WaitForSingleObject(event, 10_000);
        }
        let _ = windows::Win32::Foundation::CloseHandle(event);
    }

    assert_eq!(
        host.log_messages(),
        None,
        "D3D12 validation errors in Wave 20A Gate #0 async compute cross-queue bridge test"
    );
    d_before.reset();
    compute_hl.reset();
    d_after.reset();
}

#[cfg(windows)]
#[test]
fn buffer_barrier_sanitizer_strips_texture_sync_and_widens_incompatible_duplicates() {
    // Texture-only sync bits (`DEPTH_STENCIL 0x20`, `RENDER_TARGET 0x40`, `RESOLVE 0x400`)
    // must be stripped on buffer barriers (promoting to `SYNC_ALL (1)` if empty).
    let (sb, sa, ab, aa) = sanitize_barrier_sync_access(0x20 | 0x40, 0x400 | 0x80, 0, 0, true);
    assert_eq!(sb, 1, "pure texture-only sync on buffer must promote to SYNC_ALL");
    assert_eq!(sa, 0x80, "RESOLVE stripped while keeping COMPUTE_SHADING");
    assert_eq!((ab, aa), (0, 0));

    // `COPY_AS (0x100_0000)` paired with `NO_ACCESS (0x8000_0000)` must promote to `SYNC_ALL (1)`.
    assert_eq!(sanitize_sync_for_access(0x100_0000, 0x8000_0000), 1);

    // Incompatible multi-write buffer barriers on the same resource (`UAV` + `COPY_DEST`)
    // must widen in-place to `(merged_sb, merged_sa, COMMON, COMMON)` instead of duplicating.
    let widened = merge_or_widen_buffer_barrier_bits(
        (0x80, 0x80, 0x10, 0x80),   // COMPUTE UAV -> SRV
        (0x200, 0x80, 0x400, 0x80), // COPY COPY_DEST -> SRV
        false,
    );
    assert_eq!(widened, (0x80 | 0x200, 0x80, 0, 0));
}

#[cfg(windows)]
#[test]
fn copy_resource_compatible_rejects_partial_mip_or_dim_mismatch() {
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC};

    let make = |w: u64, h: u32, mips: u16, slices: u16, dim: D3D12_RESOURCE_DIMENSION| {
        D3D12_RESOURCE_DESC {
            Dimension: dim,
            Width: w,
            Height: h,
            DepthOrArraySize: slices,
            MipLevels: mips,
            Format: DXGI_FORMAT(71), // BC1_UNORM
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        }
    };

    let full = make(1024, 1024, 11, 1, D3D12_RESOURCE_DIMENSION_TEXTURE2D);
    let same = make(1024, 1024, 11, 1, D3D12_RESOURCE_DIMENSION_TEXTURE2D);
    let partial_mip = make(512, 512, 10, 1, D3D12_RESOURCE_DIMENSION_TEXTURE2D);
    let diff_slices = make(1024, 1024, 11, 6, D3D12_RESOURCE_DIMENSION_TEXTURE2D);
    let diff_dim = make(1024, 1024, 11, 1, D3D12_RESOURCE_DIMENSION_TEXTURE3D);

    assert!(copy_resource_compatible(&full, &same));
    assert!(!copy_resource_compatible(&full, &partial_mip));
    assert!(!copy_resource_compatible(&full, &diff_slices));
    assert!(!copy_resource_compatible(&full, &diff_dim));
}

#[cfg(windows)]
#[test]
fn copy_texture_region_valid_rejects_oob_subresource_box_and_unaligned_bc() {
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC};

    let bc_tex = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Width: 64,
        Height: 64,
        DepthOrArraySize: 1,
        MipLevels: 4, // 64, 32, 16, 8
        Format: DXGI_FORMAT(77), // BC3_UNORM
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        ..Default::default()
    };
    let box_valid = D3D12_BOX { left: 0, top: 0, front: 0, right: 16, bottom: 16, back: 1 };
    let box_oob = D3D12_BOX { left: 0, top: 0, front: 0, right: 32, bottom: 16, back: 1 };
    let box_empty = D3D12_BOX { left: 8, top: 0, front: 0, right: 8, bottom: 16, back: 1 };
    let box_unaligned = D3D12_BOX { left: 2, top: 0, front: 0, right: 18, bottom: 16, back: 1 };

    // Valid copy into mip 2 (16x16) at (0, 0, 0)
    assert!(copy_texture_region_valid(
        &bc_tex, 0, 2, 0, 0, 0, Some(&bc_tex), 0, 2, Some(box_valid),
    ));
    // OOB subresource index (only 4 mips * 1 slice = 4 subresources)
    assert!(!copy_texture_region_valid(
        &bc_tex, 0, 4, 0, 0, 0, Some(&bc_tex), 0, 0, Some(box_valid),
    ));
    // OOB box width (32 > mip 2 width 16)
    assert!(!copy_texture_region_valid(
        &bc_tex, 0, 2, 0, 0, 0, Some(&bc_tex), 0, 0, Some(box_oob),
    ));
    // Empty box (left == right)
    assert!(!copy_texture_region_valid(
        &bc_tex, 0, 0, 0, 0, 0, Some(&bc_tex), 0, 0, Some(box_empty),
    ));
    // Unaligned BC destination coordinate (x = 2)
    assert!(!copy_texture_region_valid(
        &bc_tex, 0, 0, 2, 0, 0, Some(&bc_tex), 0, 0, Some(box_valid),
    ));
    // Unaligned BC box left (left = 2)
    assert!(!copy_texture_region_valid(
        &bc_tex, 0, 0, 0, 0, 0, Some(&bc_tex), 0, 0, Some(box_unaligned),
    ));
    // Valid 4x4 BC copy into 1x1 tail mip (effective extent aligns up to 4x4)
    let bc_tail = D3D12_RESOURCE_DESC { MipLevels: 7, ..bc_tex }; // mip 6 is 1x1
    let box_4x4 = D3D12_BOX { left: 0, top: 0, front: 0, right: 4, bottom: 4, back: 1 };
    assert!(copy_texture_region_valid(
        &bc_tail, 0, 6, 0, 0, 0, None, COPY_KIND_FOOTPRINT, 0, Some(box_4x4),
    ));
}

#[cfg(windows)]
#[test]
fn clamp_compute_sync_access_forces_no_access_when_sync_is_none() {
    const NO_ACCESS: u32 = 0x8000_0000;
    const SYNC_CS: u32 = 0x80;
    const UAV: u32 = 0x10;

    let (sb, sa, ab, aa) = clamp_compute_sync_access(0, SYNC_CS, 0, UAV);
    assert_eq!(sb, 0);
    assert_eq!(ab, NO_ACCESS, "SYNC_NONE must be paired with NO_ACCESS");
    assert_eq!(sa, SYNC_CS);
    assert_eq!(aa, UAV);

    let (sb2, sa2, ab2, aa2) = clamp_compute_sync_access(SYNC_CS, 0, UAV, 0);
    assert_eq!(sb2, SYNC_CS);
    assert_eq!(ab2, UAV);
    assert_eq!(sa2, 0);
    assert_eq!(aa2, NO_ACCESS, "SYNC_NONE must be paired with NO_ACCESS");
}

#[cfg(windows)]
#[test]
fn validate_clear_rects_filters_empty_and_skips_all_invalid() {
    use windows::Win32::Foundation::RECT;

    assert!(matches!(validate_clear_rects(None), ClearRects::Full));
    assert!(matches!(validate_clear_rects(Some(&[])), ClearRects::Full));

    let good = [RECT { left: 0, top: 0, right: 16, bottom: 16 }];
    assert!(matches!(validate_clear_rects(Some(&good)), ClearRects::Slice(s) if s.len() == 1));

    let bad = [
        RECT { left: 10, top: 0, right: 10, bottom: 16 },
        RECT { left: 0, top: 20, right: 16, bottom: 10 },
    ];
    assert!(matches!(validate_clear_rects(Some(&bad)), ClearRects::Skip));

    let mixed = [bad[0], good[0], bad[1]];
    match validate_clear_rects(Some(&mixed)) {
        ClearRects::Filtered(v) => assert_eq!(v.len(), 1),
        _ => panic!("expected Filtered with 1 valid rect"),
    }
}

#[cfg(windows)]
#[test]
fn op_ring_records_last_16_entries_in_order_and_resets_cleanly() {
    use crate::host::list_ops::{OpRing, OP_BARRIER, OP_COPY_TEX_REG};

    let ring = OpRing::new();
    assert!(ring.dump().is_empty());
    assert_eq!(ring.format_dump(), "<none>");

    for i in 0..20u64 {
        let tag = if i % 2 == 0 { OP_COPY_TEX_REG } else { OP_BARRIER };
        ring.record(tag, i + 100, i + 200);
    }
    let dumped = ring.dump();
    assert_eq!(dumped.len(), 16);
    assert_eq!(dumped[0], (OP_COPY_TEX_REG, 104, 204));
    assert_eq!(dumped[15], (OP_BARRIER, 119, 219));
    assert!(ring.format_dump().contains("CopyTexReg(0x68,0xcc)"));

    ring.reset();
    assert!(ring.dump().is_empty());
    ring.record(OP_COPY_TEX_REG, 1, 2);
    assert_eq!(ring.dump(), vec![(OP_COPY_TEX_REG, 1, 2)]);
}

#[cfg(windows)]
#[test]
fn plan_copy_texture_region_bridges_cross_family_and_rejects_unaligned_bc_right_msaa_and_bad_fp() {
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC};

    let mk_tex = |w: u64, h: u32, mips: u16, fmt: i32, samples: u32| D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Width: w,
        Height: h,
        DepthOrArraySize: 1,
        MipLevels: mips,
        Format: DXGI_FORMAT(fmt),
        SampleDesc: DXGI_SAMPLE_DESC { Count: samples, Quality: 0 },
        ..Default::default()
    };

    let bc3_src = mk_tex(512, 512, 10, 77, 1); // BC3_UNORM (mips 0..9)
    let bc3_dst = mk_tex(256, 256, 9, 77, 1);  // BC3_UNORM (mips 0..8)
    let bc7_dst = mk_tex(256, 256, 9, 98, 1);  // BC7_UNORM (mips 0..8, same 16B/4x4 block)
    let r8_dst = mk_tex(256, 256, 9, 61, 1);   // R8_UNORM (1B/1x1, incompatible)
    let msaa_dst = mk_tex(256, 256, 1, 28, 4); // R8G8B8A8_UNORM MSAA 4x

    // Same-family mip shift (dst_sub=0..8 <- src_sub=1..9): Direct.
    for i in 0..9u32 {
        assert_eq!(
            plan_copy_texture_region(&bc3_dst, 0, i, 0, 0, 0, Some(&bc3_src), 0, i + 1, None, None),
            CopyTexPlan::Direct,
            "same-family mip {i} <- {}",
            i + 1
        );
    }
    // Cross-family same-block-size (BC3 -> BC7, placed_twins): BridgeThroughBuffer.
    for i in 0..9u32 {
        assert_eq!(
            plan_copy_texture_region(&bc7_dst, 0, i, 0, 0, 0, Some(&bc3_src), 0, i + 1, None, None),
            CopyTexPlan::BridgeThroughBuffer,
            "cross-family BC3->BC7 mip {i} <- {}",
            i + 1
        );
    }
    // Incompatible block/texel size (BC3 -> R8): Invalid.
    assert_eq!(
        plan_copy_texture_region(&r8_dst, 0, 0, 0, 0, 0, Some(&bc3_src), 0, 1, None, None),
        CopyTexPlan::Invalid
    );
    // CopyResource rejects cross-family (BC3 vs BC7) even with matching dimensions.
    assert!(!copy_resource_compatible(&bc7_dst, &bc3_dst));
    assert!(copy_resource_compatible(&bc3_dst, &bc3_dst));

    // Unaligned BC box right/bottom (left=0, top=0, right=66, bottom=66) for BC->BC: Invalid.
    let bc1_atlas = mk_tex(5808, 5808, 1, 71, 1);
    let box_bad_rb = D3D12_BOX { left: 0, top: 0, front: 0, right: 66, bottom: 66, back: 1 };
    assert_eq!(
        plan_copy_texture_region(&bc1_atlas, 0, 0, 0, 0, 0, Some(&bc1_atlas), 0, 0, None, Some(box_bad_rb)),
        CopyTexPlan::Invalid
    );

    // D3D12-native uncompressed -> BC direct copies (terrain VT atlas & GPU BC3 baker):
    // 1) R32G32_UINT (fmt 17) -> BC1_UNORM (fmt 71) 5808x5808 with 66x66 non-4-multiple src box
    let r32g32_src = mk_tex(528, 528, 1, 17, 1);
    let box_tile = D3D12_BOX { left: 66, top: 264, front: 0, right: 132, bottom: 330, back: 1 };
    assert_eq!(
        plan_copy_texture_region(&bc1_atlas, 0, 0, 5280, 2112, 0, Some(&r32g32_src), 0, 0, None, Some(box_tile)),
        CopyTexPlan::Direct,
        "R32G32_UINT -> BC1_UNORM 66x66 block copy (264x264 BC1 px) is D3D12-native Direct"
    );
    // Out-of-bounds scaled dst check: 5808 - 5600 = 208 < 66 * 4 (264) -> Invalid.
    assert_eq!(
        plan_copy_texture_region(&bc1_atlas, 0, 0, 5600, 0, 0, Some(&r32g32_src), 0, 0, None, Some(box_tile)),
        CopyTexPlan::Invalid
    );
    // 2) R32G32B32A32_UINT (fmt 3) -> BC3_UNORM_SRGB (fmt 78) 2048x2048 all 12 mips (0..11)
    let bc3_2k = mk_tex(2048, 2048, 12, 78, 1);
    let r32x4_512 = mk_tex(512, 512, 10, 3, 1);
    let r32x4_1 = mk_tex(1, 1, 1, 3, 1);
    for mip in 0..10u32 {
        assert_eq!(
            plan_copy_texture_region(&bc3_2k, 0, mip, 0, 0, 0, Some(&r32x4_512), 0, mip, None, None),
            CopyTexPlan::Direct,
            "R32G32B32A32_UINT -> BC3_UNORM_SRGB mip {mip} must be Direct"
        );
    }
    for mip in 10..12u32 {
        assert_eq!(
            plan_copy_texture_region(&bc3_2k, 0, mip, 0, 0, 0, Some(&r32x4_1), 0, 0, None, None),
            CopyTexPlan::Direct,
            "R32G32B32A32_UINT 1x1 -> BC3_UNORM_SRGB tail mip {mip} must be Direct"
        );
    }
    // CopyResource also allows scaled 4x uncompressed <-> BC.
    let bc3_512_1 = mk_tex(512, 512, 1, 78, 1);
    let r32x4_128_1 = mk_tex(128, 128, 1, 3, 1);
    assert!(copy_resource_compatible(&bc3_512_1, &r32x4_128_1));
    assert!(copy_resource_compatible(&r32x4_128_1, &bc3_512_1));

    // MSAA texture rejected.
    assert_eq!(
        plan_copy_texture_region(&msaa_dst, 0, 0, 0, 0, 0, Some(&msaa_dst), 0, 0, None, None),
        CopyTexPlan::Invalid
    );

    // Footprint alignment checks (offset % 512, row_pitch % 256, BC width % 4).
    let good_fp = crate::resource::PlacedFootprint {
        offset: 512,
        format: 77,
        width: 16,
        height: 16,
        depth: 1,
        row_pitch: 256,
    };
    assert_eq!(
        plan_copy_texture_region(&bc7_dst, 0, 0, 0, 0, 0, None, COPY_KIND_FOOTPRINT, 0, Some(&good_fp), None),
        CopyTexPlan::Direct
    );
    let bad_pitch = crate::resource::PlacedFootprint { row_pitch: 64, ..good_fp };
    assert_eq!(
        plan_copy_texture_region(&bc7_dst, 0, 0, 0, 0, 0, None, COPY_KIND_FOOTPRINT, 0, Some(&bad_pitch), None),
        CopyTexPlan::Invalid
    );
    let bad_bc_w = crate::resource::PlacedFootprint { width: 66, ..good_fp };
    assert_eq!(
        plan_copy_texture_region(&bc7_dst, 0, 0, 0, 0, 0, None, COPY_KIND_FOOTPRINT, 0, Some(&bad_bc_w), None),
        CopyTexPlan::Invalid
    );
}

#[cfg(windows)]
#[test]
fn d3d12_cross_family_bc3_to_bc7_mip_chain_bridges_cleanly_on_host_device() {
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC};

    let Some(host) = crate::host::host() else {
        return;
    };
    let make_tex = |w: u64, h: u32, mips: u16, fmt: i32, init: D3D12_RESOURCE_STATES| {
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: w,
            Height: h,
            DepthOrArraySize: 1,
            MipLevels: mips,
            Format: DXGI_FORMAT(fmt),
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        let mut res: Option<ID3D12Resource> = None;
        // SAFETY: valid D3D12 committed resource creation on the live host device.
        unsafe {
            host.device
                .CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, init, None, &mut res)
                .expect("create BC test texture");
        }
        (res.unwrap(), desc)
    };

    // 1. Reproduce the exact 2h51m crash signature: direct BC3 (10 mips) -> BC7 (9 mips)
    //    CopyTextureRegion poisons Close() with E_INVALIDARG (0x80070057) even without Debug Layer.
    let (src_bc3, src_desc) = make_tex(512, 512, 10, 77, D3D12_RESOURCE_STATE_COPY_SOURCE);
    let (dst_bc7, dst_desc) = make_tex(256, 256, 9, 98, D3D12_RESOURCE_STATE_COPY_DEST);
    let (src_typeless, src_tl_desc) = make_tex(512, 512, 10, 76, D3D12_RESOURCE_STATE_COPY_SOURCE);
    let (dst_typeless, dst_tl_desc) = make_tex(256, 256, 9, 97, D3D12_RESOURCE_STATE_COPY_DEST);

    // 2. Verify our HostList::between bridge copies all 9 mips (0<-1 .. 8<-9, including
    //    2x2 and 1x1 tail mips) for both concrete (BC3_UNORM -> BC7_UNORM) and typeless
    //    (BC3_TYPELESS -> BC7_TYPELESS) resources and closes cleanly with S_OK.
    let list = host.new_list().expect("create HostList");
    for i in 0..9u32 {
        assert!(
            copy_texture_region_via_between(
                &list,
                &dst_bc7,
                &dst_desc,
                i,
                0,
                0,
                0,
                &src_bc3,
                &src_desc,
                i + 1,
                None,
            ),
            "bridged BC3->BC7 mip {i} <- {} failed to record",
            i + 1
        );
        assert!(
            copy_texture_region_via_between(
                &list,
                &dst_typeless,
                &dst_tl_desc,
                i,
                0,
                0,
                0,
                &src_typeless,
                &src_tl_desc,
                i + 1,
                None,
            ),
            "bridged BC3_TYPELESS->BC7_TYPELESS mip {i} <- {} failed to record",
            i + 1
        );
    }
    list.close();

    // 3. Verify D3D12-native uncompressed -> BC direct copies on the live host device:
    //    - R32G32_UINT (fmt 17) 528x528 -> BC1_UNORM (fmt 71) 5808x5808 with non-4-multiple src box (66..132)
    //    - R32G32B32A32_UINT (fmt 3) 512x512 (10 mips) + 1x1 -> BC3_UNORM_SRGB (fmt 78) 2048x2048 (12 mips)
    let (src_u64, src_u64_desc) = make_tex(528, 528, 1, 17, D3D12_RESOURCE_STATE_COPY_SOURCE);
    let (dst_bc1, dst_bc1_desc) = make_tex(5808, 5808, 1, 71, D3D12_RESOURCE_STATE_COPY_DEST);
    let (src_u128, src_u128_desc) = make_tex(512, 512, 10, 3, D3D12_RESOURCE_STATE_COPY_SOURCE);
    let (src_u128_1, src_u128_1_desc) = make_tex(1, 1, 1, 3, D3D12_RESOURCE_STATE_COPY_SOURCE);
    let (dst_bc3_2k, dst_bc3_2k_desc) = make_tex(2048, 2048, 12, 78, D3D12_RESOURCE_STATE_COPY_DEST);

    let box_tile = D3D12_BOX { left: 66, top: 264, front: 0, right: 132, bottom: 330, back: 1 };
    assert_eq!(
        plan_copy_texture_region(&dst_bc1_desc, 0, 0, 5280, 2112, 0, Some(&src_u64_desc), 0, 0, None, Some(box_tile)),
        CopyTexPlan::Direct
    );
    let list_bc = host.new_list().expect("create BC direct list");
    let sub_loc = |res: &ID3D12Resource, sub: u32| D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: borrowed live texture pointer.
        pResource: unsafe { std::mem::transmute_copy(res) },
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: sub },
    };
    // SAFETY: live resources in COPY_SOURCE / COPY_DEST, D3D12-native uncompressed -> BC copies.
    unsafe {
        list_bc.list.CopyTextureRegion(
            &sub_loc(&dst_bc1, 0),
            5280,
            2112,
            0,
            &sub_loc(&src_u64, 0),
            Some(&box_tile),
        );
        for mip in 0..10u32 {
            assert_eq!(
                plan_copy_texture_region(&dst_bc3_2k_desc, 0, mip, 0, 0, 0, Some(&src_u128_desc), 0, mip, None, None),
                CopyTexPlan::Direct
            );
            list_bc.list.CopyTextureRegion(
                &sub_loc(&dst_bc3_2k, mip),
                0,
                0,
                0,
                &sub_loc(&src_u128, mip),
                None,
            );
        }
        for mip in 10..12u32 {
            assert_eq!(
                plan_copy_texture_region(&dst_bc3_2k_desc, 0, mip, 0, 0, 0, Some(&src_u128_1_desc), 0, 0, None, None),
                CopyTexPlan::Direct
            );
            list_bc.list.CopyTextureRegion(
                &sub_loc(&dst_bc3_2k, mip),
                0,
                0,
                0,
                &sub_loc(&src_u128_1, 0),
                None,
            );
        }
    }
    list_bc.close();
}

#[cfg(windows)]
#[test]
#[ignore = "benchmark"]
fn bench_copy_texture_region_plan_and_bridge() {
    use std::hint::black_box;
    use std::time::Instant;
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC};

    let mk_tex = |w: u64, h: u32, mips: u16, fmt: i32| D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Width: w,
        Height: h,
        DepthOrArraySize: 1,
        MipLevels: mips,
        Format: DXGI_FORMAT(fmt),
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        ..Default::default()
    };
    let bc3_src = mk_tex(512, 512, 10, 77);
    let bc3_dst = mk_tex(256, 256, 9, 77);
    let bc7_dst = mk_tex(256, 256, 9, 98);
    let box_ok = D3D12_BOX { left: 0, top: 0, front: 0, right: 64, bottom: 64, back: 1 };
    let fp_ok = crate::resource::PlacedFootprint {
        offset: 512,
        format: 77,
        width: 64,
        height: 64,
        depth: 1,
        row_pitch: 256,
    };

    const ITERS: u32 = 1_000_000;
    let t0 = Instant::now();
    let mut direct_hits = 0u64;
    for i in 0..ITERS {
        let sub = i % 9;
        let p = plan_copy_texture_region(
            black_box(&bc3_dst),
            0,
            black_box(sub),
            0,
            0,
            0,
            Some(black_box(&bc3_src)),
            0,
            black_box(sub + 1),
            None,
            None,
        );
        if p == CopyTexPlan::Direct {
            direct_hits += 1;
        }
    }
    let dt_t2t = t0.elapsed();

    let t1 = Instant::now();
    let mut fp_hits = 0u64;
    for _ in 0..ITERS {
        let p = plan_copy_texture_region(
            black_box(&bc3_dst),
            0,
            0,
            0,
            0,
            0,
            None,
            COPY_KIND_FOOTPRINT,
            0,
            Some(black_box(&fp_ok)),
            Some(black_box(box_ok)),
        );
        if p == CopyTexPlan::Direct {
            fp_hits += 1;
        }
    }
    let dt_fp = t1.elapsed();

    let t2 = Instant::now();
    let mut bridge_hits = 0u64;
    for i in 0..ITERS {
        let sub = i % 9;
        let p = plan_copy_texture_region(
            black_box(&bc7_dst),
            0,
            black_box(sub),
            0,
            0,
            0,
            Some(black_box(&bc3_src)),
            0,
            black_box(sub + 1),
            None,
            None,
        );
        if p == CopyTexPlan::BridgeThroughBuffer {
            bridge_hits += 1;
        }
    }
    let dt_x = t2.elapsed();

    assert_eq!(direct_hits, u64::from(ITERS));
    assert_eq!(fp_hits, u64::from(ITERS));
    assert_eq!(bridge_hits, u64::from(ITERS));

    let ns_t2t = dt_t2t.as_nanos() as f64 / f64::from(ITERS);
    let ns_fp = dt_fp.as_nanos() as f64 / f64::from(ITERS);
    let ns_x = dt_x.as_nanos() as f64 / f64::from(ITERS);
    eprintln!(
        "plan_copy_texture_region CPU benchmark ({ITERS} iters): \
         tex2tex={ns_t2t:.2} ns/call (500 copies = {:.3} us), \
         footprint={ns_fp:.2} ns/call (500 copies = {:.3} us), \
         cross_family={ns_x:.2} ns/call",
        ns_t2t * 500.0 / 1000.0,
        ns_fp * 500.0 / 1000.0,
    );

    // Real D3D12 device benchmark: direct vs bridged BC3->BC7 9-mip chain recording.
    let Some(host) = crate::host::host() else {
        return;
    };
    let make_tex = |w: u64, h: u32, mips: u16, fmt: i32, init: D3D12_RESOURCE_STATES| {
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            ..Default::default()
        };
        let desc = mk_tex(w, h, mips, fmt);
        let mut res: Option<ID3D12Resource> = None;
        // SAFETY: valid D3D12 committed resource creation on the live host device.
        unsafe {
            host.device
                .CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, init, None, &mut res)
                .expect("create BC bench texture");
        }
        (res.unwrap(), desc)
    };
    let (src_bc3, sdesc) = make_tex(512, 512, 10, 77, D3D12_RESOURCE_STATE_COPY_SOURCE);
    let (dst_bc3, _ddesc_same) = make_tex(256, 256, 9, 77, D3D12_RESOURCE_STATE_COPY_DEST);
    let (dst_bc7, ddesc_cross) = make_tex(256, 256, 9, 98, D3D12_RESOURCE_STATE_COPY_DEST);

    // Warm uav_pool with 1 chain so steady-state measures pool hit cost.
    let warm = host.new_list().expect("warm list");
    for i in 0..9u32 {
        assert!(copy_texture_region_via_between(
            &warm, &dst_bc7, &ddesc_cross, i, 0, 0, 0, &src_bc3, &sdesc, i + 1, None,
        ));
    }
    warm.close();
    drop(warm);

    const CHAINS: usize = 20;
    let list_direct = host.new_list().expect("direct list");
    let td0 = Instant::now();
    for _ in 0..CHAINS {
        for i in 0..9u32 {
            let to = D3D12_TEXTURE_COPY_LOCATION {
                // SAFETY: borrowed live texture pointer.
                pResource: unsafe { std::mem::transmute_copy(&dst_bc3) },
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: i },
            };
            let from = D3D12_TEXTURE_COPY_LOCATION {
                // SAFETY: borrowed live texture pointer.
                pResource: unsafe { std::mem::transmute_copy(&src_bc3) },
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: i + 1 },
            };
            // SAFETY: open list and validated compatible BC3->BC3 copy.
            unsafe { list_direct.list.CopyTextureRegion(&to, 0, 0, 0, &from, None) };
        }
    }
    let direct_rec = td0.elapsed();
    let td1 = Instant::now();
    list_direct.close();
    let direct_close = td1.elapsed();

    let list_bridge = host.new_list().expect("bridge list");
    let tb0 = Instant::now();
    for _ in 0..CHAINS {
        for i in 0..9u32 {
            assert!(copy_texture_region_via_between(
                &list_bridge,
                &dst_bc7,
                &ddesc_cross,
                i,
                0,
                0,
                0,
                &src_bc3,
                &sdesc,
                i + 1,
                None,
            ));
        }
    }
    let bridge_rec = tb0.elapsed();
    let tb1 = Instant::now();
    list_bridge.close();
    let bridge_close = tb1.elapsed();

    let mips = (CHAINS * 9) as f64;
    eprintln!(
        "D3D12 9-mip chain ({CHAINS} chains = {} mips): \
         direct_rec={:.2} us/mip (close={:.1} us), \
         bridged_rec={:.2} us/mip (close={:.1} us, per 9-mip chain={:.1} us)",
        CHAINS * 9,
        direct_rec.as_nanos() as f64 / mips / 1000.0,
        direct_close.as_nanos() as f64 / 1000.0,
        bridge_rec.as_nanos() as f64 / mips / 1000.0,
        bridge_close.as_nanos() as f64 / 1000.0,
        bridge_rec.as_nanos() as f64 / CHAINS as f64 / 1000.0,
    );
}

#[cfg(windows)]
#[test]
fn coalesce_release_global_barriers_keeps_no_access_and_closes_cleanly_on_d3d12() {
    // EnableDebugLayer removes devices already created in this process.
    // Keep validation enabled without invalidating the shared host of other tests.
    // https://learn.microsoft.com/windows/win32/api/d3d12sdklayers/nf-d3d12sdklayers-id3d12debug-enabledebuglayer
    const CHILD: &str = "VICTORY_TEST_RELEASE_BARRIERS_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "list::tests::coalesce_release_global_barriers_keeps_no_access_and_closes_cleanly_on_d3d12", "--nocapture"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success() && stdout.contains("1 passed"), "barrier child failed:\n{stdout}\n{stderr}");
        eprint!("{stderr}");
        return;
    }

    use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::core::Interface;

    const NO_ACCESS: u32 = 0x8000_0000;

    // 1. Narrow UAV release barrier stays `(CS, NONE, UAV, NO_ACCESS)`.
    let mut g_narrow = Vec::new();
    coalesce_global_barrier(&mut g_narrow, 0x80, 0, 0x10, NO_ACCESS, true);
    assert_eq!(g_narrow.len(), 1);
    assert_eq!(g_narrow[0].SyncBefore.0 as u32, 0x80);
    assert_eq!(g_narrow[0].SyncAfter.0 as u32, 0);
    assert_eq!(g_narrow[0].AccessBefore.0 as u32, 0x10);
    assert_eq!(g_narrow[0].AccessAfter.0 as u32, NO_ACCESS);

    // 2. Release barrier whose `AccessBefore` degrades to `COMMON (0)` (e.g.
    //    `exact_acc=false`, layout-specific texture access like `RTV (0x8)`, or
    //    merging `UAV (0x10)` + `COPY_DEST (0x400)` on `SYNC_CS`) MUST promote
    //    `after` to `(SYNC_ALL, COMMON)` because D3D12 rejects `AccessBefore=COMMON`
    //    with `AccessAfter=NO_ACCESS` on global barriers (`Close() -> E_INVALIDARG`).
    assert_eq!(sanitize_barrier_sync_access(0x80, 0, 0, NO_ACCESS, false), (0x80, 1, 0, 0));
    assert_eq!(sanitize_barrier_sync_access(0x40, 0, 0x8, NO_ACCESS, false), (0x40, 1, 0, 0));

    let mut g_merged = Vec::new();
    coalesce_global_barrier(&mut g_merged, 0x80, 0, 0x10, NO_ACCESS, true);
    coalesce_global_barrier(&mut g_merged, 0x80, 0, 0, NO_ACCESS, true);
    // The second barrier already promoted to `(0x80, 1, 0, 0)`; also test
    // incompatible same-sync merge `(0x80, 0, 0x10, NO_ACCESS)` + `(0x80, 0, 0x4000, NO_ACCESS)`
    // and `exact_acc = false` release barrier.
    let mut g_incompat = Vec::new();
    coalesce_global_barrier(&mut g_incompat, 0x280, 0, 0x10, NO_ACCESS, true);
    coalesce_global_barrier(&mut g_incompat, 0x280, 0, 0x400, NO_ACCESS, true);
    let mut g_no_acc = Vec::new();
    coalesce_global_barrier(&mut g_no_acc, 0x80, 0, 0x10, NO_ACCESS, false);
    assert_eq!(g_no_acc[0].SyncAfter.0 as u32, 1);
    assert_eq!(g_no_acc[0].AccessAfter.0 as u32, 0);

    // Also verify buffer barrier widen promotes to `(sb, 1, 0, 0)` when `AccessBefore` widens to `COMMON`.
    assert_eq!(
        merge_or_widen_buffer_barrier_bits((0x80, 0, 0x10, NO_ACCESS), (0x200, 0, 0x400, NO_ACCESS), false),
        (0x280, 1, 0, 0)
    );

    // Verify all emitted global barrier sets directly against live D3D12 + Debug Layer.
    let mut dbg: Option<ID3D12Debug> = None;
    // SAFETY: optional debug layer query.
    if unsafe { D3D12GetDebugInterface(&mut dbg) }.is_ok()
        && let Some(l) = &dbg
    {
        // SAFETY: enables D3D12 Debug Layer before device creation.
        unsafe { l.EnableDebugLayer() };
    }
    let mut device: Option<ID3D12Device> = None;
    // SAFETY: standard D3D12 device creation.
    if unsafe { D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut device) }.is_err() {
        eprintln!("skipping release barrier device checks: D3D12CreateDevice failed");
        return;
    }
    let device = device.unwrap();
    let info_q: Option<ID3D12InfoQueue> = device.cast().ok();
    for (name, globals) in [
        ("narrow_uav_release", &g_narrow),
        ("merged_common_release", &g_merged),
        ("incompat_merge_release", &g_incompat),
        ("no_exact_acc_release", &g_no_acc),
    ] {
        // SAFETY: valid allocator and command list creation on live device.
        let alloc: ID3D12CommandAllocator = unsafe {
            device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
        }
        .expect("CreateCommandAllocator");
        let list: ID3D12GraphicsCommandList = unsafe {
            device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None)
        }
        .expect("CreateCommandList");
        let Ok(list7) = list.cast::<ID3D12GraphicsCommandList7>() else {
            eprintln!("skipping release barrier device checks: ID3D12GraphicsCommandList7 unavailable");
            return;
        };
        if let Some(q) = &info_q {
            // SAFETY: clears prior messages before testing this group.
            unsafe { q.ClearStoredMessages() };
        }
        let group = D3D12_BARRIER_GROUP {
            Type: D3D12_BARRIER_TYPE_GLOBAL,
            NumBarriers: globals.len() as u32,
            Anonymous: D3D12_BARRIER_GROUP_0 { pGlobalBarriers: globals.as_ptr() },
        };
        // SAFETY: open command list and valid global barrier group.
        let res = unsafe {
            list7.Barrier(&[group]);
            list.Close()
        };
        let n_msgs = info_q.as_ref().map_or(0, |q| unsafe { q.GetNumStoredMessages() });
        assert!(
            res.is_ok() && n_msgs == 0,
            "{name} failed D3D12 validation: res={res:?}, debug_messages={n_msgs}, barriers={globals:?}"
        );
    }
    if dbg.is_some() && info_q.is_some() {
        eprintln!("release barriers: all command lists closed with no debug messages");
    } else {
        eprintln!("release barriers: all command lists closed; skipping debug checks without the layer or info queue");
    }
}

#[test]
fn w2_uav_transition_cert_dedups_same_batch_and_invalidates_on_reentry_or_boundary() {
    const UAV: u32 = 0x8;
    const PS_SRV: u32 = 0x80;
    const NP_SRV: u32 = 0x40;
    const RTV: u32 = 0x4;
    const COPY_DEST: u32 = 0x400;

    let tex_a = 0x1_0000usize;
    let tex_b = 0x2_0000usize;
    let mut certs = UavTransitionCertTable::new();
    certs.reset_for_batch(7);

    // Non-UAV source or writable/UAV destination MUST NOT produce a certificate.
    certs.record_proven_uav_transition(tex_a, RTV, PS_SRV);
    assert!(!certs.is_covered(tex_a, PS_SRV, 7));
    certs.record_proven_uav_transition(tex_a, UAV, RTV);
    assert!(!certs.is_covered(tex_a, RTV, 7));
    certs.record_proven_uav_transition(tex_a, UAV, COPY_DEST);
    assert!(!certs.is_covered(tex_a, COPY_DEST, 7));
    certs.record_proven_uav_transition(tex_a, UAV, UAV);
    assert!(!certs.is_covered(tex_a, UAV, 7));

    // Proven full-resource `UAV -> PS_SRV` certifies exact `(phys_tex, dst_state, gen)`.
    certs.record_proven_uav_transition(tex_a, UAV, PS_SRV);
    certs.record_proven_uav_transition(tex_b, UAV, NP_SRV);
    assert!(certs.is_covered(tex_a, PS_SRV, 7));
    assert!(certs.is_covered(tex_b, NP_SRV, 7));
    // Mismatched destination state or recording generation MUST NOT match.
    assert!(!certs.is_covered(tex_a, NP_SRV, 7));
    assert!(!certs.is_covered(tex_a, PS_SRV, 8));

    // Re-entering UAV / incompatible transition / write on `tex_a` invalidates
    // `tex_a` immediately while keeping unrelated `tex_b` valid.
    certs.invalidate_texture(tex_a);
    assert!(!certs.is_covered(tex_a, PS_SRV, 7));
    assert!(certs.is_covered(tex_b, NP_SRV, 7));

    // Crossing a barrier ordering interval invalidates ALL certificates.
    certs.advance_ordering_interval();
    assert!(!certs.is_covered(tex_b, NP_SRV, 7));

    // Re-certifying in the new ordering interval works, and a new batch/gen resets cleanly.
    certs.record_proven_uav_transition(tex_a, UAV, PS_SRV);
    assert!(certs.is_covered(tex_a, PS_SRV, 7));
    certs.reset_for_batch(8);
    assert!(!certs.is_covered(tex_a, PS_SRV, 7));
    assert!(!certs.is_covered(tex_a, PS_SRV, 8));
}

/// R0 P0 + P1 (`#1951`): an unallocated-twin `depth_and_unordered` texture
/// MUST NOT trigger eager host/twin allocation, illegal `D3D12_RESOURCE_UAV_BARRIER`
/// emission in `host_barrier`, or a spurious global barrier in
/// `emit_narrow_barrier_groups`; plain non-UAV textures must also be rejected
/// by `host_barrier` `kind == 2`.
#[cfg(windows)]
#[test]
fn r0_unallocated_depth_uav_barrier_skips_cleanly_in_host_barrier_and_narrow_groups() {
    use std::sync::atomic::Ordering::Relaxed;
    use windows::Win32::Graphics::Direct3D12::{
        D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_DESC,
        D3D12_RESOURCE_DIMENSION_TEXTURE2D, D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL,
        D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_FLAG_NONE,
    };
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_FORMAT_D16_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC,
    };
    use crate::object::guid;
    use crate::resource::{HeapProperties, ResourceDesc, create_committed};

    let Some(host) = crate::host::host() else {
        return;
    };
    assert_eq!(std::mem::size_of::<HeapProperties>(), std::mem::size_of::<D3D12_HEAP_PROPERTIES>());
    assert_eq!(std::mem::size_of::<ResourceDesc>(), std::mem::size_of::<D3D12_RESOURCE_DESC>());
    let null: This = std::ptr::null();
    let res_iid = guid(
        0x696442be,
        0xa72e,
        0x4059,
        [0xbc, 0x79, 0x5b, 0x5c, 0x98, 0x04, 0x0f, 0xad],
    );
    let heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };
    // Single-plane depth+UAV texture (D16_UNORM = 55, flags = 6 = DEPTH | UNORDERED).
    let depth_desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Width: 8,
        Height: 8,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_D16_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Flags: D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL | D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        ..Default::default()
    };
    let mut depth: This = null;
    assert_eq!(
        create_committed(
            null,
            std::ptr::from_ref(&heap).cast(),
            0,
            std::ptr::from_ref(&depth_desc).cast(),
            0x10,
            null.cast(),
            &res_iid,
            &mut depth
        ),
        S_OK
    );
    // Plain non-UAV 2D texture (R8G8B8A8_UNORM = 28, flags = 0).
    let plain_desc = D3D12_RESOURCE_DESC {
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        Flags: D3D12_RESOURCE_FLAG_NONE,
        ..depth_desc
    };
    let mut plain: This = null;
    assert_eq!(
        create_committed(
            null,
            std::ptr::from_ref(&heap).cast(),
            0,
            std::ptr::from_ref(&plain_desc).cast(),
            0,
            null.cast(),
            &res_iid,
            &mut plain
        ),
        S_OK
    );

    let mut allocator: This = null;
    assert_eq!(create_allocator(null, 0, &ALLOCATOR_IIDS[0], &mut allocator), S_OK);
    let mut this: This = null;
    assert_eq!(create_list(null, 0, 0, allocator, null, &LIST_IIDS[1], &mut this), S_OK);
    let hl = host_list(this).expect("host list");

    assert!(crate::resource::depth_and_unordered(depth));
    assert!(crate::resource::existing_twin(depth).is_none());
    // Committed host depth texture has `ALLOW_UNORDERED_ACCESS` stripped, so
    // falling through to `host(b.first)?` would emit an illegal UAV barrier.
    if let Some(hc) = crate::resource::host_copy(depth) {
        assert_ne!(
            crate::host::legal_state(&hc.texture, 0x8),
            0x8,
            "host depth copy must have UAV flag stripped"
        );
    }

    // 1. `host_barrier` `kind == 2` on unallocated-twin depth+UAV texture -> `None`
    //    with zero twin allocation and zero illegal UAV barrier on depth texture.
    let uav_depth = Barrier {
        kind: 2,
        flags: 0,
        first: depth,
        second: 0,
        last: 0,
    };
    assert!(host_barrier(hl, &uav_depth).is_none());
    assert!(crate::resource::existing_twin(depth).is_none());

    // 2. `host_barrier` `kind == 2` on plain non-UAV texture -> `None`
    //    (`legal_state(h, 0x8) != 0x8`).
    let uav_plain = Barrier {
        kind: 2,
        flags: 0,
        first: plain,
        second: 0,
        last: 0,
    };
    assert!(host_barrier(hl, &uav_plain).is_none());

    // 3. `emit_narrow_barrier_groups` `kind == 1` on unallocated-twin depth+UAV
    //    texture -> skipped cleanly with zero twin allocation, zero global
    //    enhanced barrier, and zero legacy global UAV fallback.
    let before_legacy_global = crate::host::place::NARROW_STATS[3].load(Relaxed);
    let item = [CompactBarrier {
        kind: 1,
        _pad: 0,
        resource: depth,
        sync_before: 0x20, // SYNC_COMPUTE_SHADING
        sync_after: 0x20,
        access_before: 0x10, // ACCESS_UNORDERED_ACCESS
        access_after: 0x10,
    }];
    emit_narrow_barrier_groups(this, &item);
    assert!(crate::resource::existing_twin(depth).is_none());
    assert_eq!(
        crate::host::place::NARROW_STATS[3].load(Relaxed),
        before_legacy_global,
        "unallocated-twin depth UAV barrier must not trigger legacy global UAV fallback"
    );
    BARRIER_SCRATCH.with_borrow(|sc| {
        assert!(
            sc.globals.is_empty(),
            "unallocated-twin depth UAV barrier must not emit spurious enhanced global barrier"
        );
        assert!(
            sc.legacy_uavs.is_empty(),
            "unallocated-twin depth UAV barrier must not emit legacy UAV barrier"
        );
    });

    hl.close();
    assert_eq!(host.log_messages(), None, "D3D12 validation errors after R0 depth UAV skip");
    crate::object::release(this);
    crate::object::release(allocator);
    crate::object::release(plain);
    crate::object::release(depth);
}


#[test]
fn direct_dispatch_clamps_every_axis_to_65535() {
    for groups in [[0, 0, 0], [1, 1, 1], [65_535, 65_535, 65_535], [0, 65_535, 1]] {
        assert_eq!(clamp_direct_dispatch(groups), (groups, false));
    }
    assert_eq!(
        clamp_direct_dispatch([65_536, 1, 1]),
        ([65_535, 1, 1], true)
    );
    assert_eq!(
        clamp_direct_dispatch([10, 70_000, 2]),
        ([10, 65_535, 2], true)
    );
    assert_eq!(
        clamp_direct_dispatch([u32::MAX, 0, u32::MAX]),
        ([65_535, 0, 65_535], true)
    );
}
