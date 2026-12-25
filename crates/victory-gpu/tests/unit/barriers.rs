use super::*;

#[test]
fn side_maps_displayed_depth_unordered_and_shader_resource() {
    // Console DISPLAYED (31) -> COMMON / ACCESS_COMMON / SYNC_ALL.
    assert_eq!(
        side(LAYOUT_DISPLAYED, ACCESS_SHADER_RESOURCE, SYNC_PIXEL_SHADING, false),
        (LAYOUT_COMMON, ACCESS_COMMON, SYNC_ALL)
    );
    // Depth-with-UAV: UNORDERED_ACCESS collapses to COMMON + copy sync.
    assert_eq!(
        side(LAYOUT_UNORDERED_ACCESS, ACCESS_UNORDERED_ACCESS, SYNC_COMPUTE_SHADING, true),
        (LAYOUT_COMMON, ACCESS_COMMON, SYNC_COMPUTE_SHADING | SYNC_COPY)
    );
    assert_eq!(
        side(LAYOUT_UNORDERED_ACCESS, ACCESS_NO_ACCESS, SYNC_NONE, true),
        (LAYOUT_COMMON, ACCESS_NO_ACCESS, SYNC_NONE)
    );
    // SHADER_RESOURCE upgrades to GENERIC_READ + COPY_SOURCE + SYNC_COPY so
    // layer-side readbacks/copies don't require extra transitions.
    assert_eq!(
        side(LAYOUT_SHADER_RESOURCE, ACCESS_SHADER_RESOURCE, SYNC_PIXEL_SHADING, false),
        (
            LAYOUT_GENERIC_READ,
            ACCESS_SHADER_RESOURCE | ACCESS_COPY_SOURCE,
            SYNC_PIXEL_SHADING | SYNC_COPY
        )
    );
    // Initial made_in replaces UNDEFINED with COMMON.
    assert_eq!(made_in(LAYOUT_UNDEFINED, false), LAYOUT_COMMON);
    assert_eq!(made_in(LAYOUT_DISPLAYED, false), LAYOUT_COMMON);
    assert_eq!(made_in(LAYOUT_RENDER_TARGET, false), LAYOUT_RENDER_TARGET);
}

#[test]
fn state_layout_maps_legacy_states_to_enhanced_layouts() {
    assert_eq!(state_layout(0), LAYOUT_COMMON);
    assert_eq!(state_layout(0x4), LAYOUT_RENDER_TARGET);
    assert_eq!(state_layout(0x8), LAYOUT_UNORDERED_ACCESS);
    assert_eq!(state_layout(0x10), LAYOUT_DEPTH_STENCIL_WRITE);
    assert_eq!(state_layout(0x20), LAYOUT_DEPTH_STENCIL_READ);
    assert_eq!(state_layout(0x40), LAYOUT_SHADER_RESOURCE);
    assert_eq!(state_layout(0x80), LAYOUT_SHADER_RESOURCE);
    assert_eq!(state_layout(0xc0), LAYOUT_SHADER_RESOURCE);
    assert_eq!(state_layout(0x400), LAYOUT_COPY_DEST);
    assert_eq!(state_layout(0x800), LAYOUT_COPY_SOURCE);
    assert_eq!(state_layout(0x1000), LAYOUT_RESOLVE_DEST);
    assert_eq!(state_layout(0x2000), LAYOUT_RESOLVE_SOURCE);
    assert_eq!(state_layout(0x100_0000), LAYOUT_SHADING_RATE_SOURCE);
    assert_eq!(state_layout(0x80 | 0x800), LAYOUT_GENERIC_READ);
    assert_eq!(state_layout(0x20 | 0x80), LAYOUT_DIRECT_GENERIC_READ);
}

#[test]
fn holds_checks_layout_access_compatibility() {
    assert!(holds(LAYOUT_COMMON, ACCESS_COPY_SOURCE));
    assert!(holds(LAYOUT_COMMON, ACCESS_COPY_DEST));
    assert!(holds(LAYOUT_COMMON, ACCESS_SHADER_RESOURCE));
    assert!(!holds(LAYOUT_COMMON, ACCESS_COMMON));
    assert!(!holds(LAYOUT_COMMON, ACCESS_UNORDERED_ACCESS));
    assert!(holds(LAYOUT_GENERIC_READ, ACCESS_SHADER_RESOURCE | ACCESS_COPY_SOURCE));
    assert!(!holds(LAYOUT_GENERIC_READ, ACCESS_COPY_DEST));
    assert!(holds(LAYOUT_RENDER_TARGET, ACCESS_RENDER_TARGET));
    assert!(!holds(LAYOUT_RENDER_TARGET, ACCESS_COPY_SOURCE));
    assert!(holds(LAYOUT_DEPTH_STENCIL_WRITE, ACCESS_DEPTH_STENCIL_WRITE));
    assert!(holds(LAYOUT_DEPTH_STENCIL_WRITE, ACCESS_DEPTH_STENCIL_READ));
}

#[test]
fn subresource_in_range_and_resolve_layout_handle_whole_single_and_ranges() {
    let shape = [4, 2, 1]; // 4 mips x 2 slices x 1 plane = 8 subresources
    assert!(subresource_in_range(shape, WHOLE, 0));
    assert!(subresource_in_range(shape, WHOLE, 7));
    assert!(!subresource_in_range(shape, WHOLE, 8));

    // Single flattened subresource index (num_mips == 0).
    assert!(subresource_in_range(shape, [5, 0, 0, 0, 0, 0], 5));
    assert!(!subresource_in_range(shape, [5, 0, 0, 0, 0, 0], 4));

    // Explicit range: mips 1..3, slice 1..2, plane 0..1 -> flattened 5, 6.
    let range = [1, 2, 1, 1, 0, 1];
    assert!(!subresource_in_range(shape, range, 1));
    assert!(!subresource_in_range(shape, range, 4));
    assert!(subresource_in_range(shape, range, 5));
    assert!(subresource_in_range(shape, range, 6));
    assert!(!subresource_in_range(shape, range, 7));

    let history = [
        (WHOLE, LAYOUT_COMMON),
        (range, LAYOUT_COPY_DEST),
        ([5, 0, 0, 0, 0, 0], LAYOUT_SHADER_RESOURCE),
    ];
    assert_eq!(resolve_subresource_layout(shape, LAYOUT_UNDEFINED, history, 0), Some(LAYOUT_COMMON));
    assert_eq!(resolve_subresource_layout(shape, LAYOUT_UNDEFINED, history, 5), Some(LAYOUT_SHADER_RESOURCE));
    assert_eq!(resolve_subresource_layout(shape, LAYOUT_UNDEFINED, history, 6), Some(LAYOUT_COPY_DEST));
    assert_eq!(resolve_subresource_layout(shape, LAYOUT_UNDEFINED, history, 8), None);
}

#[test]
fn dedup_globals_merges_subsumes_preserves_splits_and_collapses_full() {
    // Same-sync globals merge their access masks when compatible.
    let g1 = Global {
        sync: [SYNC_COMPUTE_SHADING, SYNC_COMPUTE_SHADING],
        access: [ACCESS_UNORDERED_ACCESS, ACCESS_SHADER_RESOURCE],
    };
    let g2 = Global {
        sync: [SYNC_COMPUTE_SHADING, SYNC_COMPUTE_SHADING],
        access: [ACCESS_UNORDERED_ACCESS, ACCESS_COPY_SOURCE],
    };
    let mut v = vec![g1, g2];
    dedup_globals_with(&mut v, true);
    assert_eq!(v.len(), 1);
    assert_eq!(v[0].access, [ACCESS_UNORDERED_ACCESS, ACCESS_SHADER_RESOURCE | ACCESS_COPY_SOURCE]);

    // Broader sync subsumes narrower sync.
    let broad = Global {
        sync: [SYNC_ALL_SHADING, SYNC_ALL_SHADING],
        access: [ACCESS_UNORDERED_ACCESS, ACCESS_SHADER_RESOURCE],
    };
    let narrow = Global {
        sync: [SYNC_PIXEL_SHADING, SYNC_COMPUTE_SHADING],
        access: [ACCESS_UNORDERED_ACCESS, ACCESS_SHADER_RESOURCE],
    };
    let mut v = vec![narrow, broad];
    dedup_globals_with(&mut v, true);
    assert_eq!(v, vec![broad]);

    // FULL collapses non-split globals while preserving split barriers.
    let split = Global {
        sync: [SYNC_COMPUTE_SHADING, SYNC_SPLIT],
        access: [ACCESS_UNORDERED_ACCESS, ACCESS_NO_ACCESS],
    };
    let mut v = vec![narrow, split, FULL, broad];
    dedup_globals_with(&mut v, true);
    assert_eq!(v, vec![FULL, split]);
}

#[test]
fn batch_try_merge_coalesces_disjoint_and_g4_mixed_and_rejects_overlaps_or_hazards() {
    let tex = |res: usize, sub: [u32; 6], access_after: u32| Texture {
        sync: [SYNC_COPY, SYNC_PIXEL_SHADING],
        access: [ACCESS_COPY_DEST, access_after],
        layout: [LAYOUT_COPY_DEST, LAYOUT_SHADER_RESOURCE],
        resource: res as *mut core::ffi::c_void,
        sub,
        flags: 0,
    };

    // Disjoint resources merge cleanly.
    let mut b = Batch::default();
    assert!(b.try_merge_with(&[], &[tex(0x100, WHOLE, ACCESS_SHADER_RESOURCE)], true));
    assert!(b.try_merge_with(&[], &[tex(0x200, WHOLE, ACCESS_SHADER_RESOURCE)], true));
    assert_eq!(b.textures.len(), 2);

    // Overlapping subresource on same resource is rejected.
    assert!(!b.try_merge_with(&[], &[tex(0x100, [0, 1, 0, 1, 0, 1], ACCESS_SHADER_RESOURCE)], true));

    // G4 mixed merge: read-only texture transition followed by buffer-only global merges when enabled.
    let buf_global = Global {
        sync: [SYNC_COMPUTE_SHADING, SYNC_COMPUTE_SHADING],
        access: [ACCESS_CONSTANT_BUFFER, ACCESS_INDIRECT_ARGUMENT],
    };
    assert!(!b.try_merge_with(&[buf_global], &[], false));
    assert!(b.try_merge_with(&[buf_global], &[], true));
    assert_eq!(b.prefix, 2);
    assert_eq!(b.globals.len(), 1);

    // Write hazard global after texture transition is rejected even with mixed=true.
    let mut b2 = Batch::default();
    assert!(b2.try_merge_with(&[], &[tex(0x300, WHOLE, ACCESS_SHADER_RESOURCE)], true));
    let write_global = Global {
        sync: [SYNC_COMPUTE_SHADING, SYNC_PIXEL_SHADING],
        access: [ACCESS_UNORDERED_ACCESS, ACCESS_SHADER_RESOURCE],
    };
    assert!(!b2.try_merge_with(&[write_global], &[], true));
}

#[test]
fn transition_runs_joins_adjacent_mips_and_slices() {
    let mk = |mip: u32, slice: u32| Texture {
        sync: [SYNC_COPY, SYNC_PIXEL_SHADING],
        access: [ACCESS_COPY_DEST, ACCESS_SHADER_RESOURCE],
        layout: [LAYOUT_COPY_DEST, LAYOUT_SHADER_RESOURCE],
        resource: 0x400 as *mut core::ffi::c_void,
        sub: [mip, 1, slice, 1, 0, 1],
        flags: 0,
    };
    let input = [mk(0, 0), mk(1, 0), mk(2, 0), mk(0, 1), mk(1, 1)];
    let joined = transition_runs(&input, true);
    assert_eq!(joined.len(), 2);
    assert_eq!(joined[0].sub, [0, 3, 0, 1, 0, 1]);
    assert_eq!(joined[1].sub, [0, 2, 1, 1, 0, 1]);

    // Disabled returns borrowed input untouched.
    let unjoined = transition_runs(&input, false);
    assert_eq!(unjoined.len(), input.len());
}

#[test]
fn compute_sanitization_strips_direct_only_sync_access_and_layouts() {
    let g = Global {
        sync: [SYNC_RENDER_TARGET, SYNC_PIXEL_SHADING],
        access: [ACCESS_RENDER_TARGET, ACCESS_SHADER_RESOURCE],
    };
    let cg = sanitize_compute_global(&g);
    assert_eq!(cg.sync[0], SYNC_NONE);
    assert_eq!(cg.access[0], ACCESS_NO_ACCESS);
    assert_eq!(cg.sync[1], SYNC_COMPUTE_SHADING);
    assert_eq!(cg.access[1], ACCESS_SHADER_RESOURCE);

    let t = Texture {
        sync: [SYNC_RENDER_TARGET, SYNC_COMPUTE_SHADING],
        access: [ACCESS_RENDER_TARGET, ACCESS_UNORDERED_ACCESS],
        layout: [LAYOUT_RENDER_TARGET, LAYOUT_UNORDERED_ACCESS],
        resource: 0x500 as *mut core::ffi::c_void,
        sub: WHOLE,
        flags: 0,
    };
    let ct = sanitize_compute_texture(&t);
    assert_eq!(ct.layout[0], LAYOUT_COMMON);
    assert_eq!(ct.layout[1], LAYOUT_UNORDERED_ACCESS);
    assert_eq!(ct.access[1], ACCESS_UNORDERED_ACCESS);
}

#[test]
fn serialize_and_read_serialized_groups_round_trip() {
    let globals = [Global {
        sync: [SYNC_COMPUTE_SHADING, SYNC_COPY],
        access: [ACCESS_UNORDERED_ACCESS, ACCESS_COPY_SOURCE],
    }];
    let buffers = [BufferRecord {
        sync: [SYNC_COPY, SYNC_EXECUTE_INDIRECT],
        access: [ACCESS_COPY_DEST, ACCESS_INDIRECT_ARGUMENT],
        resource: 0x1234,
        offset: 0,
        size: u64::MAX,
    }];
    let groups = [
        Group {
            kind: GROUP_GLOBAL,
            count: globals.len() as u32,
            records: globals.as_ptr().cast(),
        },
        Group {
            kind: GROUP_BUFFER,
            count: buffers.len() as u32,
            records: buffers.as_ptr().cast(),
        },
    ];
    let mut bytes = Vec::new();
    assert!(serialize_groups(groups.len() as u32, groups.as_ptr().cast(), &mut bytes));
    assert!(!bytes.is_empty());

    let mut read = Read::default();
    read_serialized_groups(&bytes, &mut read);
    assert_eq!(read.kept.len(), 2);
    assert!(read.orders_indirect);
    assert_eq!(read.kept[0], globals[0]);
    assert_eq!(
        read.kept[1],
        Global {
            sync: [SYNC_COPY, SYNC_EXECUTE_INDIRECT],
            access: [ACCESS_COPY_DEST, ACCESS_INDIRECT_ARGUMENT],
        }
    );

    // Truncated payload degrades safely to FULL.
    read_serialized_groups(&bytes[..6], &mut read);
    assert_eq!(read.kept, vec![FULL]);
}

#[test]
fn can_prepend_upload_respects_scoped_flag() {
    let t = Texture {
        sync: [SYNC_COPY, SYNC_ALL],
        access: [ACCESS_COPY_DEST, ACCESS_COMMON],
        layout: [LAYOUT_COPY_DEST, LAYOUT_COMMON],
        resource: std::ptr::null_mut(),
        sub: WHOLE,
        flags: 0,
    };
    assert!(can_prepend_upload(&[t], false));
    assert!(!can_prepend_upload(&[t], true));
    assert!(can_prepend_upload(&[], true));
}

#[test]
fn queue_layout_classifiers_keep_queue_common_layouts_untouched() {
    // Queue-common layouts (`0/1/3/6/7/8`) are neither Direct-only nor Compute-only.
    for l in [
        LAYOUT_COMMON,
        LAYOUT_GENERIC_READ,
        LAYOUT_UNORDERED_ACCESS,
        LAYOUT_SHADER_RESOURCE,
        LAYOUT_COPY_SOURCE,
        LAYOUT_COPY_DEST,
        LAYOUT_UNDEFINED,
    ] {
        assert!(!is_direct_only_layout(l), "layout {l} must be queue-common");
        assert!(!is_compute_only_layout(l), "layout {l} must be queue-common");
    }
    // Direct-only layouts (`RTV`, `DSV*`, `RESOLVE*`, `SHADING_RATE_SOURCE`, `18..=23`).
    for l in [
        LAYOUT_RENDER_TARGET,
        LAYOUT_DEPTH_STENCIL_WRITE,
        LAYOUT_DEPTH_STENCIL_READ,
        LAYOUT_RESOLVE_SOURCE,
        LAYOUT_RESOLVE_DEST,
        LAYOUT_SHADING_RATE_SOURCE,
        18,
        LAYOUT_DIRECT_GENERIC_READ,
        23,
    ] {
        assert!(is_direct_only_layout(l), "layout {l} must be Direct-only");
        assert!(!is_compute_only_layout(l));
    }
    // Compute-only layouts (`24..=29`).
    for l in 24..=29 {
        assert!(is_compute_only_layout(l), "layout {l} must be Compute-only");
        assert!(!is_direct_only_layout(l));
    }
}

#[test]
fn compute_sanitization_maps_direct_queue_layouts_to_common_and_narrows_shading_sync() {
    // Direct-only queue layouts (`18..=23`) were bridged to `LAYOUT_COMMON` on Direct
    // before `d2c_fence`, so `compute_layout` MUST map them to `LAYOUT_COMMON` (not `24..=29`).
    for l in 18..=23 {
        let t = Texture {
            sync: [SYNC_ALL_SHADING, 0x2000],
            access: [ACCESS_SHADER_RESOURCE, ACCESS_UNORDERED_ACCESS],
            layout: [l, LAYOUT_UNORDERED_ACCESS],
            resource: 0x600 as *mut core::ffi::c_void,
            sub: WHOLE,
            flags: 0,
        };
        let ct = sanitize_compute_texture(&t);
        assert_eq!(ct.layout[0], LAYOUT_COMMON, "Direct layout {l} must map to COMMON");
        assert_eq!(ct.layout[1], LAYOUT_UNORDERED_ACCESS);
        // `SYNC_ALL_SHADING` (0x1000) and `NON_PIXEL_SHADING` (0x2000) must be stripped
        // and replaced with `SYNC_COMPUTE_SHADING | SYNC_RAYTRACING`.
        assert_eq!(ct.sync[0] & (SYNC_ALL_SHADING | 0x2000), 0);
        assert_eq!(ct.sync[1] & (SYNC_ALL_SHADING | 0x2000), 0);
        assert_eq!(ct.sync[0], SYNC_COMPUTE_SHADING | SYNC_RAYTRACING);
        assert_eq!(ct.sync[1], SYNC_COMPUTE_SHADING | SYNC_RAYTRACING);
    }

    // Global barriers carrying `SYNC_ALL_SHADING` / `NON_PIXEL_SHADING` are narrowed identically.
    let g = Global {
        sync: [SYNC_ALL_SHADING, 0x2000 | SYNC_COPY],
        access: [ACCESS_UNORDERED_ACCESS, ACCESS_SHADER_RESOURCE | ACCESS_COPY_SOURCE],
    };
    let cg = sanitize_compute_global(&g);
    assert_eq!(cg.sync[0], SYNC_COMPUTE_SHADING | SYNC_RAYTRACING);
    assert_eq!(cg.sync[1], SYNC_COMPUTE_SHADING | SYNC_RAYTRACING | SYNC_COPY);

    // Queue-specific UAV layouts `20` (DIRECT_QUEUE_UNORDERED_ACCESS) and `26`
    // (COMPUTE_QUEUE_UNORDERED_ACCESS) match `LAYOUT_UNORDERED_ACCESS` symmetrically
    // in `side(..., depth_unordered=true)` and `twin_barrier_actions`.
    for uav_layout in [LAYOUT_UNORDERED_ACCESS, 20, 26] {
        let (l, a, _) = side(uav_layout, ACCESS_UNORDERED_ACCESS, SYNC_COMPUTE_SHADING, true);
        assert_eq!((l, a), (LAYOUT_COMMON, ACCESS_COMMON));
        assert_eq!(twin_barrier_actions(LAYOUT_DEPTH_STENCIL_WRITE, uav_layout, 0), (true, Some(true)));
        assert_eq!(twin_barrier_actions(uav_layout, LAYOUT_SHADER_RESOURCE, 0), (true, Some(false)));
        assert_eq!(twin_barrier_actions(uav_layout, LAYOUT_UNORDERED_ACCESS, 0), (true, None));
    }
}
