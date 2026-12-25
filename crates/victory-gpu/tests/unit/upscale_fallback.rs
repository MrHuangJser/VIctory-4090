use super::*;

/// Two texels (red, green) of a 4-wide source, of which the render is
/// half, over four output pixels: red, blends, green.
#[test]
fn the_render_region_is_stretched_over_the_output() {
    let Some(host) = crate::host::host() else {
        eprintln!("skipping: no D3D12 device");
        return;
    };
    let texture = |width: u64, flags| -> ID3D12Resource {
        let mut resource = None;
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: width,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Flags: flags,
            ..Default::default()
        };
        // SAFETY: a description and an out pointer of ours.
        unsafe {
            host.device
                .CreateCommittedResource(
                    &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    D3D12_RESOURCE_STATE_COMMON,
                    None,
                    &mut resource,
                )
                .unwrap()
        };
        resource.unwrap()
    };
    let source = texture(4, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET);
    let output = texture(4, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
    let list = host.new_list().unwrap();
    let cmds = &list.list;
    // SAFETY: an open list and textures of ours.
    unsafe {
        cmds.ResourceBarrier(&[crate::host::transition(&source, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_RENDER_TARGET)]);
        let rtv = host.rtv(Some(&source), None);
        let colors = [[1.0, 0.0, 0.0, 1.0], [0.0, 1.0, 0.0, 1.0], [0.0, 0.0, 1.0, 1.0], [0.0, 0.0, 1.0, 1.0]];
        for (i, color) in colors.iter().enumerate() {
            let rect = windows::Win32::Foundation::RECT { left: i as i32, right: i as i32 + 1, top: 0, bottom: 1 };
            cmds.ClearRenderTargetView(rtv, color, Some(&[rect]));
        }
        cmds.ResourceBarrier(&[
            crate::host::transition(&source, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE),
            crate::host::transition(&output, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_UNORDERED_ACCESS),
        ]);
        assert!(record(host, &list, &source, [2, 1], &output, [4, 1]));
        cmds.ResourceBarrier(&[crate::host::transition(&output, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
        let (buffer, footprint) = crate::capture::read_back(&host.device, cmds, &output).unwrap();
        list.close();
        host.execute(&[&list]);
        host.device.GetDeviceRemovedReason().unwrap();
        let mut mapped = std::ptr::null_mut();
        buffer.Map(0, None, Some(&mut mapped)).unwrap();
        let start = mapped.cast::<u8>().add(footprint.Offset as usize);
        let px: [u8; 16] = std::slice::from_raw_parts(start, 16).try_into().unwrap();
        buffer.Unmap(0, None);
        // At 0.25, 0.75, 1.25 and 1.75 texels into the two-texel region,
        // the ends held half a texel inside it: red, 3:1 red, 3:1 green,
        // green; never the blue past the region.
        let expect = [[255, 0, 0], [191, 64, 0], [64, 191, 0], [0, 255, 0]];
        for (i, e) in expect.iter().enumerate() {
            for c in 0..3 {
                assert!(px[4 * i + c].abs_diff(e[c]) <= 2, "pixel {i}: {:?}", &px[4 * i..4 * i + 4]);
            }
        }
    }
}
