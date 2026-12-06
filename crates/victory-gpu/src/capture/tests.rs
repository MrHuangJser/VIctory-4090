#[test]
fn each_capture_marker_selects_one_frame_and_queued_frames_stay_selected() {
    let requests = super::RequestedFrames::default();
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let marker = std::env::temp_dir().join(format!("victory-capture-{}-{stamp}.request", std::process::id()));
    assert_eq!(requests.consume(&marker, 39).unwrap(), None);
    assert!(!requests.contains(0));
    std::fs::File::create_new(&marker).unwrap();
    assert_eq!(requests.consume(&marker, 40).unwrap(), Some(42));
    assert_eq!(requests.consume(&marker, 41).unwrap(), None);
    std::fs::File::create_new(&marker).unwrap();
    assert_eq!(requests.consume(&marker, 43).unwrap(), Some(45));
    assert!(requests.contains(42));
    assert!(requests.contains(45));
    assert!(!requests.contains(43));
    assert!(!requests.contains(46));
}

#[test]
fn signed_normal_targets_keep_negative_channels_dark() {
    // Two synthetic normals on separate rows, including inter-row padding.
    let words = [
        -16384i16, 8192, 16384, 32767, 0, 0, 0, 0, 32767, -32768, 0, 32767,
    ];
    let rows: Vec<u8> = words.into_iter().flat_map(i16::to_le_bytes).collect();
    for format in [13, 14] {
        // RGBA16_SNORM and RGBA16_SINT
        assert_eq!(
            super::to_rgba(format, 1, 2, 16, &rows),
            Some(vec![0, 63, 127, 255, 255, 0, 0, 255])
        );
    }
    for format in [37, 38] {
        // RG16_SNORM and RG16_SINT
        assert_eq!(
            super::to_rgba(format, 1, 2, 16, &rows),
            Some(vec![0, 63, 0, 255, 255, 0, 0, 255])
        );
    }
}

#[test]
#[ignore = "requires a D3D12 device with an RGBA16_SNORM render target"]
fn signed_normal_readback_matches_the_captured_image() {
    use super::*;
    use windows::Win32::Foundation::RECT;

    let host = crate::host::host().expect("D3D12 device");
    let list = host.new_list().unwrap();
    let format = DXGI_FORMAT_R16G16B16A16_SNORM;
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Width: 2,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
        ..Default::default()
    };
    let target = D3D12_RESOURCE_STATE_RENDER_TARGET;
    // SAFETY: all objects outlive synchronous execution. The single row contains 16 bytes.
    unsafe {
        let mut tex = None;
        host.device
            .CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES {
                    Type: D3D12_HEAP_TYPE_DEFAULT,
                    ..Default::default()
                },
                D3D12_HEAP_FLAG_NONE,
                &desc,
                target,
                None,
                &mut tex,
            )
            .unwrap();
        let tex = tex.unwrap();
        let rtv = host.rtv(Some(&tex), None);
        list.list
            .ClearRenderTargetView(rtv, &[-0.5, 0.25, 0.5, 1.0], None);
        list.list.ClearRenderTargetView(
            rtv,
            &[1.0, -1.0, 0.0, 1.0],
            Some(&[RECT {
                left: 1,
                top: 0,
                right: 2,
                bottom: 1,
            }]),
        );
        list.list.ResourceBarrier(&[crate::host::transition(
            &tex,
            target,
            D3D12_RESOURCE_STATE_COPY_SOURCE,
        )]);
        let (buffer, fp) = read_back(&host.device, &list.list, &tex).unwrap();
        list.close();
        host.execute(&[&list]);
        host.device.GetDeviceRemovedReason().unwrap();
        let mut ptr = std::ptr::null_mut();
        buffer.Map(0, None, Some(&mut ptr)).unwrap();
        let bytes = std::slice::from_raw_parts(ptr.cast::<u8>().add(fp.Offset as usize), 16);
        let rgba = to_rgba(
            fp.Footprint.Format.0 as u32,
            2,
            1,
            fp.Footprint.RowPitch as usize,
            bytes,
        )
        .unwrap();
        buffer.Unmap(0, Some(&D3D12_RANGE::default()));
        eprintln!("Signed normal RGBA readback: {rgba:?}");
        assert!(
            rgba.iter()
                .zip([0, 63, 127, 255, 255, 0, 0, 255])
                .all(|(v, e)| v.abs_diff(e) <= 1)
        );
    }
}

/// A time window lists every `every`th frame inside it, and none outside.
#[test]
fn frames_are_listed_by_their_time_after_the_world() {
    let spec = super::parse_seconds("328, 338, 40").unwrap();
    assert_eq!(spec, (328.0, 338.0, 40));
    assert!(super::in_window(330.0, 27840, spec));
    assert!(!super::in_window(330.0, 27845, spec));
    assert!(!super::in_window(339.0, 27840, spec));
    assert_eq!(super::parse_seconds("1,2"), Some((1.0, 2.0, 1)));
    assert_eq!(super::parse_seconds("x"), None);
}

/// R16G16B16A16_UNORM is integers, not half floats; 89 is 10:10:10:2,
/// not B8G8R8A8.
#[test]
fn unorm16_and_xr_bias_targets_decode_as_their_formats() {
    // Red 0x8000 (a half-float -0), green 0x4000, blue 0.
    let unorm16 = [0x00, 0x80, 0x00, 0x40, 0, 0, 0xff, 0xff];
    assert_eq!(super::to_rgba(11, 1, 1, 8, &unorm16), Some(vec![255, 127, 0, 255]));
    // Red 0x3ff, green 0x1ff, blue 0, alpha 3.
    let xr = (0x3ffu32 | 0x1ff << 10 | 3 << 30).to_le_bytes();
    assert_eq!(super::to_rgba(89, 1, 1, 4, &xr), Some(vec![255, 127, 0, 255]));
    // B8G8R8A8 still swaps to RGBA.
    assert_eq!(super::to_rgba(87, 1, 1, 4, &[1, 2, 3, 4]), Some(vec![3, 2, 1, 255]));
}
