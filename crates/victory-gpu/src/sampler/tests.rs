use super::*;

#[test]
fn console_descriptions_decode() {
    let mut w = [0u32; 27];
    w[1] = 1; // bilinear magnification
    w[2] = 0; // point minification
    w[3] = 2; // linear mips
    w[6..9].copy_from_slice(&[3, 3, 3]);
    w[10] = 1000.0f32.to_bits();
    let d = console(&w, true);
    assert_eq!(d.Filter.0, 0x5, "min point, mag and mip linear");
    assert_eq!(d.AddressW, D3D12_TEXTURE_ADDRESS_MODE_CLAMP);
    assert_eq!(d.MaxLOD, 1000.0);
    // A less-or-equal test makes a comparison sampler; never does not.
    w[16] = 4;
    assert_eq!(console(&w, true).Filter.0, 0x85);
    assert_eq!(
        console(&w, true).ComparisonFunc,
        D3D12_COMPARISON_FUNC_LESS_EQUAL
    );
    w[16] = 1;
    assert_eq!(console(&w, true).Filter.0, 0x5);
}

/// Anisotropic samplers keep their mip filter: point mips where the
/// host has anisotropic point-mip filtering (as static samplers do),
/// linear mips where it has not; comparison and min/max reduction
/// stay.
#[test]
fn anisotropic_samplers_keep_point_mips_where_the_host_can() {
    let mut w = [0u32; 27];
    w[1] = 3; // anisotropic bilinear magnification
    w[2] = 3; // and minification
    w[13] = 8;
    for (mip, supported, filter) in [
        (1, true, 0x54),
        (1, false, 0x55),
        (2, true, 0x55),
        (2, false, 0x55),
        (0, true, 0x54),
    ] {
        w[3] = mip;
        let d = console(&w, supported);
        assert_eq!(
            d.Filter.0, filter,
            "mip filter {mip}, point-mip support {supported}"
        );
        assert_eq!(d.MaxAnisotropy, 8);
    }
    w[3] = 1;
    w[16] = 4; // less or equal: a comparison sampler
    assert_eq!(console(&w, true).Filter.0, 0xd4);
    assert_eq!(console(&w, false).Filter.0, 0xd5);
    w[16] = 0;
    w[5] = 2; // maximum reduction
    assert_eq!(console(&w, true).Filter.0, 0x1d4);
    assert_eq!(console(&w, false).Filter.0, 0x1d5);
    w[5] = 1; // minimum reduction
    assert_eq!(console(&w, true).Filter.0, 0x154);
    assert_eq!(console(&w, false).Filter.0, 0x155);
}

/// The host takes the anisotropic samplers it says it can filter: a
/// point-mip one where it has the feature, made in a sampler heap of
/// ours, leaves the device as it was. It says which it made (a run
/// without a device says it was skipped).
#[test]
fn the_host_takes_its_anisotropic_samplers() {
    let Some(host) = crate::host::host() else {
        eprintln!("skipped: no host GPU here");
        return;
    };
    let supported = aniso_point_mip(&host.device);
    let mut w = [0u32; 27];
    (w[1], w[2], w[3], w[13]) = (3, 3, 1, 16);
    let desc = console(&w, supported);
    assert_eq!(desc.Filter.0, if supported { 0x54 } else { 0x55 });
    let heap_desc = D3D12_DESCRIPTOR_HEAP_DESC {
        Type: D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER,
        NumDescriptors: 1,
        Flags: D3D12_DESCRIPTOR_HEAP_FLAG_NONE,
        NodeMask: 0,
    };
    // SAFETY: plain creation; the slot is the heap's first.
    unsafe {
        let heap: ID3D12DescriptorHeap = host.device.CreateDescriptorHeap(&heap_desc).unwrap();
        host.device
            .CreateSampler(&desc, heap.GetCPUDescriptorHandleForHeapStart());
        assert!(
            host.device.GetDeviceRemovedReason().is_ok(),
            "point-mip support {supported}"
        );
    }
    eprintln!("made an anisotropic sampler, filter {:#x}", desc.Filter.0);
}

#[test]
fn mip_none_clamps_to_min_lod_and_inverted_lod_range_clamps() {
    let mut w = [0u32; 27];
    w[3] = 0; // mip none
    w[9] = 3.0f32.to_bits();
    w[10] = 8.0f32.to_bits();
    let d = console(&w, true);
    assert_eq!((d.MinLOD, d.MaxLOD), (3.0, 3.0));

    w[9] = f32::NAN.to_bits();
    w[10] = 8.0f32.to_bits();
    let d = console(&w, true);
    assert_eq!((d.MinLOD, d.MaxLOD), (0.0, 0.0));

    w[9] = f32::INFINITY.to_bits();
    w[10] = 8.0f32.to_bits();
    let d = console(&w, true);
    assert_eq!((d.MinLOD, d.MaxLOD), (D3D12_FLOAT32_MAX, D3D12_FLOAT32_MAX));

    w[3] = 2; // linear mips
    w[9] = 4.0f32.to_bits();
    w[10] = 1.0f32.to_bits();
    let d = console(&w, true);
    assert_eq!((d.MinLOD, d.MaxLOD), (4.0, 4.0));

    w[9] = f32::NAN.to_bits();
    w[10] = f32::INFINITY.to_bits();
    let d = console(&w, true);
    assert_eq!((d.MinLOD, d.MaxLOD), (0.0, D3D12_FLOAT32_MAX));

    w[9] = 2.5f32.to_bits();
    w[10] = f32::NAN.to_bits();
    let d = console(&w, true);
    assert_eq!((d.MinLOD, d.MaxLOD), (2.5, 2.5));

    w[9] = f32::NEG_INFINITY.to_bits();
    w[10] = f32::NEG_INFINITY.to_bits();
    let d = console(&w, true);
    assert_eq!(
        (d.MinLOD, d.MaxLOD),
        (-D3D12_FLOAT32_MAX, -D3D12_FLOAT32_MAX)
    );
}

#[test]
fn bias_address_and_comparison_stay_in_host_bounds() {
    let mut w = [0u32; 27];
    w[6..9].copy_from_slice(&[0, 6, 3]);
    w[11] = 24.0f32.to_bits();
    w[16] = 99;
    let d = console(&w, true);
    assert_eq!(d.MipLODBias, D3D12_MIP_LOD_BIAS_MAX);
    assert_eq!(
        [d.AddressU, d.AddressV, d.AddressW],
        [D3D12_TEXTURE_ADDRESS_MODE_CLAMP; 3]
    );
    assert_eq!(d.ComparisonFunc, D3D12_COMPARISON_FUNC_NEVER);

    w[11] = (-24.0f32).to_bits();
    w[5] = 1; // minimum reduction
    w[16] = 4; // less-or-equal, ignored when reduction != 1
    let d = console(&w, true);
    assert_eq!(d.MipLODBias, D3D12_MIP_LOD_BIAS_MIN);
    assert_eq!(d.ComparisonFunc, D3D12_COMPARISON_FUNC_NEVER);

    w[11] = f32::NAN.to_bits();
    w[5] = 0; // plain mode, reduction == 1 from compare == 4
    w[6..9].copy_from_slice(&[1, 4, 5]);
    w[16] = 4;
    let d = console(&w, true);
    assert_eq!(d.MipLODBias, 0.0);
    assert_eq!(
        [d.AddressU, d.AddressV, d.AddressW],
        [
            D3D12_TEXTURE_ADDRESS_MODE_WRAP,
            D3D12_TEXTURE_ADDRESS_MODE_BORDER,
            D3D12_TEXTURE_ADDRESS_MODE_MIRROR_ONCE,
        ]
    );
    assert_eq!(d.ComparisonFunc, D3D12_COMPARISON_FUNC_LESS_EQUAL);
}
