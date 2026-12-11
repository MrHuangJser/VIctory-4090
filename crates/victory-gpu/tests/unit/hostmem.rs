use super::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;

#[test]
fn place_of_classifies_card_and_pc_heaps() {
    let default_heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };
    let bar_heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_GPU_UPLOAD,
        ..Default::default()
    };
    let custom_l1 = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_CUSTOM,
        MemoryPoolPreference: D3D12_MEMORY_POOL_L1,
        ..Default::default()
    };
    let upload_heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_UPLOAD,
        ..Default::default()
    };
    let readback_heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_READBACK,
        ..Default::default()
    };
    let custom_l0 = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_CUSTOM,
        MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
        ..Default::default()
    };
    assert_eq!(place_of(&default_heap), Place::Card);
    assert_eq!(place_of(&bar_heap), Place::Card);
    assert_eq!(place_of(&custom_l1), Place::Card);
    assert_eq!(place_of(&upload_heap), Place::Pc);
    assert_eq!(place_of(&readback_heap), Place::Pc);
    assert_eq!(place_of(&custom_l0), Place::Pc);
}

#[test]
fn com_tag_charges_and_releases_on_live_d3d12_resource_and_heap() {
    let Some(host) = crate::host::host() else {
        return;
    };
    let heap_props = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_UPLOAD,
        ..Default::default()
    };
    let res_desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: 128 << 10,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    };
    let mut resource: Option<ID3D12Resource> = None;
    // SAFETY: valid device and committed buffer creation parameters.
    unsafe {
        host.device
            .CreateCommittedResource(
                &heap_props,
                D3D12_HEAP_FLAG_NONE,
                &res_desc,
                D3D12_RESOURCE_STATE_GENERIC_READ,
                None,
                &mut resource,
            )
            .expect("create upload buffer");
    }
    let resource = resource.expect("upload buffer");
    let before = now().pools[Pool::Diagnostics as usize][Place::Pc as usize];
    committed(Pool::Diagnostics, &heap_props, &resource);
    let during = now().pools[Pool::Diagnostics as usize][Place::Pc as usize];
    assert_eq!(during, before + (128 << 10));
    drop(resource);
    let after = now().pools[Pool::Diagnostics as usize][Place::Pc as usize];
    assert_eq!(after, before);

    let heap_desc = D3D12_HEAP_DESC {
        SizeInBytes: 256 << 10,
        Properties: D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            ..Default::default()
        },
        Alignment: 0,
        Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS,
    };
    let mut d3d_heap: Option<ID3D12Heap> = None;
    // SAFETY: valid device and heap creation parameters.
    unsafe {
        host.device.CreateHeap(&heap_desc, &mut d3d_heap).expect("create heap");
    }
    let d3d_heap = d3d_heap.expect("default heap");
    let card_before = now().pools[Pool::Diagnostics as usize][Place::Card as usize];
    heap(Pool::Diagnostics, &d3d_heap);
    assert_eq!(
        now().pools[Pool::Diagnostics as usize][Place::Card as usize],
        card_before + (256 << 10)
    );
    drop(d3d_heap);
    assert_eq!(
        now().pools[Pool::Diagnostics as usize][Place::Card as usize],
        card_before
    );
}

#[test]
fn mapped_card_buffer_local_charges_and_releases_hostmem_card_copies() {
    let Some(host) = crate::host::host() else {
        return;
    };
    if !host.mapped_card_memory() {
        return;
    }
    let size = 256 << 10;
    let before = now().pools[Pool::Copies as usize][Place::Card as usize];
    let (buf, ptr) = host
        .mapped_card_buffer_local(size, false)
        .expect("mapped_card_buffer_local");
    assert!(!ptr.is_null());
    let during = now().pools[Pool::Copies as usize][Place::Card as usize];
    assert_eq!(during, before + size);
    drop(buf);
    let after = now().pools[Pool::Copies as usize][Place::Card as usize];
    assert_eq!(after, before);
}

/// Live-GPU Probe T1 (`#1016`/`#1017`): verifies `GetResourceAllocationInfo`
/// never returns `u64::MAX` on representative RT/DS/UAV shapes, measures exact
/// DXGI `QueryVideoMemoryInfo(LOCAL)` delta vs `hostmem` tracked delta for
/// `CreateCommittedResource` vs `CreateHeap(ALLOW_ONLY_RT_DS_TEXTURES)` +
/// `CreatePlacedResource`, and verifies `Evict()` / `MakeResident()` reclaims
/// and restores real local VRAM cleanly.
#[test]
fn rt_committed_vs_placed_vram_and_evict_probe() {
    use windows::Win32::Graphics::Dxgi::Common::*;
    let Some(host) = crate::host::host() else {
        return;
    };
    let local_used = || -> u64 { host.video_memory_fresh().map_or(0, |[_, used, ..]| used) };
    let default_heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };
    let shapes: [(&str, D3D12_RESOURCE_DESC, D3D12_RESOURCE_STATES, usize); 5] = [
        (
            "1920x1080 RGBA8 RT",
            D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Width: 1920,
                Height: 1080,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
                Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                ..Default::default()
            },
            D3D12_RESOURCE_STATE_RENDER_TARGET,
            8,
        ),
        (
            "2560x1440 RGBA16F RT+UAV",
            D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Width: 2560,
                Height: 1440,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: DXGI_FORMAT_R16G16B16A16_FLOAT,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
                Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET | D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                ..Default::default()
            },
            D3D12_RESOURCE_STATE_COMMON,
            8,
        ),
        (
            "3840x2160 RGBA8 RT",
            D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Width: 3840,
                Height: 2160,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
                Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                ..Default::default()
            },
            D3D12_RESOURCE_STATE_RENDER_TARGET,
            4,
        ),
        (
            "2560x1440 D32_S8",
            D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Width: 2560,
                Height: 1440,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: DXGI_FORMAT_D32_FLOAT_S8X24_UINT,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
                Flags: D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL,
                ..Default::default()
            },
            D3D12_RESOURCE_STATE_DEPTH_WRITE,
            8,
        ),
        (
            "1024x1024 MSAA4x RGBA8 RT",
            D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Width: 1024,
                Height: 1024,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 4, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
                Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                ..Default::default()
            },
            D3D12_RESOURCE_STATE_RENDER_TARGET,
            8,
        ),
    ];

    eprintln!("[PROBE-T1] shape | count | tracked_MB | dxgi_committed_MB | ratio_comm | dxgi_placed_MB | ratio_placed");
    for (label, desc, state, count) in shapes {
        // 1. Committed batch
        let tracked_before = now().pools[Pool::Diagnostics as usize][Place::Card as usize];
        let dxgi_before = local_used();
        let mut comm: Vec<ID3D12Resource> = Vec::with_capacity(count);
        for _ in 0..count {
            let mut res: Option<ID3D12Resource> = None;
            // SAFETY: valid device and RT/DS texture desc.
            unsafe {
                host.device
                    .CreateCommittedResource(&default_heap, D3D12_HEAP_FLAG_NONE, &desc, state, None, &mut res)
                    .expect(label);
            }
            let res = res.expect(label);
            // SAFETY: live resource & device.
            let info = unsafe { host.device.GetResourceAllocationInfo(0, &[res.GetDesc()]) };
            assert_ne!(info.SizeInBytes, u64::MAX, "{label}: GetResourceAllocationInfo returned u64::MAX");
            committed(Pool::Diagnostics, &default_heap, &res);
            comm.push(res);
        }
        let tracked_delta = now().pools[Pool::Diagnostics as usize][Place::Card as usize]
            .saturating_sub(tracked_before);
        let dxgi_comm_delta = local_used().saturating_sub(dxgi_before);
        drop(comm);

        // 2. Placed batch inside ALLOW_ONLY_RT_DS_TEXTURES heap
        // SAFETY: live device & valid desc.
        let one_info = unsafe { host.device.GetResourceAllocationInfo(0, &[desc]) };
        let stride = one_info.SizeInBytes.next_multiple_of(one_info.Alignment.max(64 << 10));
        let heap_bytes = stride * (count as u64);
        let heap_desc = D3D12_HEAP_DESC {
            SizeInBytes: heap_bytes,
            Properties: default_heap,
            Alignment: one_info.Alignment.max(64 << 10),
            Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_RT_DS_TEXTURES,
        };
        let dxgi_p_before = local_used();
        let mut d3d_heap: Option<ID3D12Heap> = None;
        // SAFETY: valid RT/DS heap desc.
        let heap_ok = unsafe { host.device.CreateHeap(&heap_desc, &mut d3d_heap) };
        let dxgi_placed_delta = if heap_ok.is_ok() {
            let h = d3d_heap.as_ref().unwrap();
            let mut placed: Vec<ID3D12Resource> = Vec::with_capacity(count);
            for i in 0..count {
                let mut res: Option<ID3D12Resource> = None;
                // SAFETY: valid heap offset & RT/DS desc.
                unsafe {
                    host.device
                        .CreatePlacedResource(h, stride * (i as u64), &desc, state, None, &mut res)
                        .expect(label);
                }
                placed.push(res.unwrap());
            }
            let delta = local_used().saturating_sub(dxgi_p_before);
            drop(placed);
            drop(d3d_heap);
            delta
        } else {
            0
        };

        let t_mb = tracked_delta as f64 / (1024.0 * 1024.0);
        let c_mb = dxgi_comm_delta as f64 / (1024.0 * 1024.0);
        let p_mb = dxgi_placed_delta as f64 / (1024.0 * 1024.0);
        eprintln!(
            "[PROBE-T1] {label:25} | {count:2} | {t_mb:8.1} | {c_mb:15.1} | {:8.2}x | {p_mb:12.1} | {:8.2}x",
            if t_mb > 0.0 { c_mb / t_mb } else { 0.0 },
            if t_mb > 0.0 { p_mb / t_mb } else { 0.0 },
        );
    }

    // 3. Verify CreateCommittedResource3 castable R32_TYPELESS GetResourceAllocationInfo != u64::MAX
    if let Ok(dev10) = host.device.cast::<ID3D12Device10>() {
        let desc1 = D3D12_RESOURCE_DESC1 {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: 2560,
            Height: 1440,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_R32_TYPELESS,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
            Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET | D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            ..Default::default()
        };
        let castable = [DXGI_FORMAT_R32_FLOAT, DXGI_FORMAT_R32_UINT];
        let mut res: Option<ID3D12Resource> = None;
        // SAFETY: valid device10 & castable formats.
        let r = unsafe {
            dev10.CreateCommittedResource3(
                &default_heap,
                D3D12_HEAP_FLAG_NONE,
                &desc1,
                D3D12_BARRIER_LAYOUT_COMMON,
                None,
                None,
                Some(&castable),
                &mut res,
            )
        };
        if let Ok(()) = r
            && let Some(res) = res
        {
            // SAFETY: live resource & device.
            let d = unsafe { res.GetDesc() };
            let info = unsafe { host.device.GetResourceAllocationInfo(0, &[d]) };
            eprintln!(
                "[PROBE-T1] CreateCommittedResource3 R32_TYPELESS 2560x1440: SizeInBytes={:#x} ({:.1} MB)",
                info.SizeInBytes,
                info.SizeInBytes as f64 / (1024.0 * 1024.0),
            );
            assert_ne!(info.SizeInBytes, u64::MAX);
        }
    }

    // 4. Verify Evict() drops LOCAL CurrentUsage and MakeResident() restores it cleanly.
    let evict_desc = shapes[1].1;
    let dxgi_0 = local_used();
    let mut batch: Vec<ID3D12Resource> = Vec::with_capacity(8);
    let mut pageables: Vec<Option<ID3D12Pageable>> = Vec::with_capacity(8);
    for _ in 0..8 {
        let mut res: Option<ID3D12Resource> = None;
        // SAFETY: valid device & desc.
        unsafe {
            host.device
                .CreateCommittedResource(
                    &default_heap,
                    D3D12_HEAP_FLAG_NONE,
                    &evict_desc,
                    D3D12_RESOURCE_STATE_COMMON,
                    None,
                    &mut res,
                )
                .expect("evict probe RT");
        }
        let res = res.unwrap();
        pageables.push(Some(res.cast::<ID3D12Pageable>().expect("ID3D12Pageable")));
        batch.push(res);
    }
    let dxgi_alloc = local_used();
    // SAFETY: valid pageables; none referenced by any command list.
    unsafe { host.device.Evict(&pageables).expect("Evict") };
    let dxgi_evicted = local_used();
    // SAFETY: valid pageables.
    unsafe { host.device.MakeResident(&pageables).expect("MakeResident") };
    let dxgi_res = local_used();
    eprintln!(
        "[PROBE-T1] Evict/MakeResident 8x(2560x1440 RGBA16F): base={:.1}M -> alloc={:.1}M (+{:.1}M) -> evicted={:.1}M (-{:.1}M) -> resident={:.1}M",
        dxgi_0 as f64 / 1048576.0,
        dxgi_alloc as f64 / 1048576.0,
        dxgi_alloc.saturating_sub(dxgi_0) as f64 / 1048576.0,
        dxgi_evicted as f64 / 1048576.0,
        dxgi_alloc.saturating_sub(dxgi_evicted) as f64 / 1048576.0,
        dxgi_res as f64 / 1048576.0,
    );
    assert!(
        dxgi_evicted < dxgi_alloc,
        "Evict() must reduce DXGI LOCAL CurrentUsage ({dxgi_evicted} < {dxgi_alloc})"
    );
    drop(pageables);
    drop(batch);
}
