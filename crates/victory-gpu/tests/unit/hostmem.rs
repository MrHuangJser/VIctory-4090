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
