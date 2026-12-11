use super::*;

/// Verifies `max_shader_visible_views`, `probe_view_limit`, and
/// `HostHeap::new` on the hardware adapter without triggering
/// `D3D12_MESSAGE_ID_CREATE_DESCRIPTOR_HEAP_INVALID_DESC` (`id=645`).
#[test]
fn shader_visible_view_heap_stays_within_device_limit() {
    use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
    use windows::core::Interface;

    // SAFETY: optional debug-layer enablement before creating a standalone test device.
    unsafe {
        let mut dbg: Option<ID3D12Debug> = None;
        // Only when asked: the layer turned on after the host device was made (an
        // earlier test in this process) removes that device, and every later GPU
        // test fails (VICTORY_TEST_DEBUG_LAYER=1, the test alone).
        if std::env::var_os("VICTORY_TEST_DEBUG_LAYER").is_some_and(|v| v == "1")
            && D3D12GetDebugInterface(&mut dbg).is_ok()
            && let Some(d) = &dbg
        {
            d.EnableDebugLayer();
        }
    }
    let Some((adapter, _, _)) = victory_shader::emit::host::hardware_adapter() else {
        return;
    };
    let mut device: Option<ID3D12Device> = None;
    // SAFETY: plain hardware device creation.
    if unsafe { D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut device) }.is_err() {
        return;
    }
    let Some(device) = device else { return };
    let info = device.cast::<ID3D12InfoQueue>().ok();
    if let Some(q) = &info {
        // SAFETY: clears startup messages before probing.
        unsafe { q.ClearStoredMessages() };
    }

    let max = max_shader_visible_views(&device);
    if let Some(limit) = max {
        assert!(limit >= PORTABLE_VIEWS, "unexpected view heap limit {limit}");
        // Creating a heap at the reported limit (or PORTABLE_VIEWS) must succeed cleanly.
        let probe_size = limit.min(2 * RAW_TWINS);
        // SAFETY: plain shader-visible heap creation within `limit`.
        let made: windows::core::Result<ID3D12DescriptorHeap> = unsafe {
            device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: probe_size,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })
        };
        assert!(made.is_ok(), "heap of {probe_size} views within limit {limit} must succeed");
    }

    probe_view_limit();
    let chosen_null = victory_shader::emit::view_heap_limit();
    let chosen_raw = victory_shader::emit::raw_views();
    let chosen_total = if chosen_raw == 0 {
        if victory_shader::emit::heap_cbv_raw() {
            chosen_null + 2
        } else {
            chosen_null + 1
        }
    } else {
        2 * chosen_raw
    };
    if let Some(limit) = max {
        assert!(
            chosen_total <= limit,
            "chosen host view heap size {chosen_total} exceeds device limit {limit}"
        );
    }
    let heap = HostHeap::new(false, 1024).expect("host view heap");
    assert!(heap.count() > 0);

    if let Some(q) = &info {
        let mut bad = Vec::new();
        // SAFETY: reads stored messages into buffers sized by `GetMessage`.
        unsafe {
            for i in 0..q.GetNumStoredMessages() {
                let mut size = 0;
                if q.GetMessage(i, None, &mut size).is_err() || size == 0 {
                    continue;
                }
                let mut buf = vec![0u64; size.div_ceil(8)];
                let m = buf.as_mut_ptr().cast::<D3D12_MESSAGE>();
                if q.GetMessage(i, Some(m), &mut size).is_ok()
                    && ((*m).Severity.0 <= D3D12_MESSAGE_SEVERITY_ERROR.0
                        || (*m).ID == D3D12_MESSAGE_ID_CREATE_DESCRIPTOR_HEAP_INVALID_DESC)
                {
                    let text = std::slice::from_raw_parts((*m).pDescription, (*m).DescriptionByteLength);
                    bad.push(format!("id={} sev={}: {}", (*m).ID.0, (*m).Severity.0, String::from_utf8_lossy(text).trim_end_matches('\0')));
                }
            }
            q.ClearStoredMessages();
        }
        assert!(bad.is_empty(), "unexpected D3D12 heap validation errors: {bad:?}");
    }
}

#[test]
fn heap_cbv_stride_and_raw_srv_descriptor_contract() {
    assert_eq!(heap_cbv_stride_word(0, false), 0);
    assert_eq!(heap_cbv_stride_word(0, true), 0);
    assert_eq!(heap_cbv_stride_word(256, false), victory_shader::emit::VIEW_CONSTANT);
    assert_eq!(heap_cbv_stride_word(256, true), 16);

    let Some(host) = host() else {
        return;
    };
    let Some((buf, _)) = host.upload_buffer(1024) else {
        return;
    };
    // SAFETY: live upload buffer and CPU-only 2-slot descriptor heap.
    unsafe {
        let heap: ID3D12DescriptorHeap = host
            .device
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: 2,
                ..Default::default()
            })
            .expect("test descriptor heap");
        let start = heap.GetCPUDescriptorHandleForHeapStart();
        let step = host
            .device
            .GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV)
            as usize;
        let base_gpu = buf.GetGPUVirtualAddress();
        // Slot 0: live 256-byte constant range written as in-place RAW SRV.
        write_heap_cbv(&host.device, &buf, base_gpu, base_gpu + 256, 256, true, start);
        // Slot 1: zero-byte fallback written as null RAW SRV.
        let slot1 = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: start.ptr + step };
        write_heap_cbv(&host.device, &buf, base_gpu, base_gpu, 0, true, slot1);
    }
}
