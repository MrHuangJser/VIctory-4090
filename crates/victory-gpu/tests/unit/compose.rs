use super::*;

#[test]
fn shadow_lift_preserves_highlights_and_opaque_ui_on_warp() {
    use crate::indirect::tests::WarpHarness;
    // Black, dark gray, a bright neutral, a saturated highlight, opaque
    // phone/UI, and a translucent overlay over black, respectively.
    let scenes = [
        [0.0; 4],
        [0.1, 0.1, 0.1, 1.0],
        [0.8, 0.8, 0.8, 1.0],
        [0.8, 0.0, 0.0, 1.0],
        [0.0; 4],
        [0.0; 4],
    ];
    let overlays = [
        [0.0; 4],
        [0.0; 4],
        [0.0; 4],
        [0.0; 4],
        [0.1, 0.2, 0.3, 1.0],
        [0.0, 0.25, 0.0, 0.5],
    ];
    for lift in [0.0f32, 0.03, 0.12, 0.3] {
        let mut gpu = WarpHarness::new().expect("a D3D12 WARP adapter");
        let format = DXGI_FORMAT_R8G8B8A8_UNORM;
        let composer = Composer::for_device(&gpu.device, format).unwrap();
        let (readback, mapped, _) = gpu.shared_buffer(256);
        // SAFETY: every resource and descriptor remains alive until the
        // harness fence completes; all transitions and view formats agree.
        unsafe {
            let texture = || {
                let mut texture = None;
                gpu.device
                    .CreateCommittedResource(
                        &D3D12_HEAP_PROPERTIES {
                            Type: D3D12_HEAP_TYPE_DEFAULT,
                            ..Default::default()
                        },
                        D3D12_HEAP_FLAG_NONE,
                        &D3D12_RESOURCE_DESC {
                            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                            Width: 6,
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
                        },
                        D3D12_RESOURCE_STATE_RENDER_TARGET,
                        None,
                        &mut texture,
                    )
                    .unwrap();
                texture.unwrap()
            };
            let base: ID3D12Resource = texture();
            let overlay = texture();
            let output = texture();
            let rtvs: ID3D12DescriptorHeap = gpu
                .device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
                    NumDescriptors: 3,
                    ..Default::default()
                })
                .unwrap();
            let views: ID3D12DescriptorHeap = gpu
                .device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    NumDescriptors: 2,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                    ..Default::default()
                })
                .unwrap();
            let rtv_step = gpu
                .device
                .GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV)
                as usize;
            let rtv = |i| D3D12_CPU_DESCRIPTOR_HANDLE {
                ptr: rtvs.GetCPUDescriptorHandleForHeapStart().ptr + i * rtv_step,
            };
            let l = &gpu.list;
            for (i, resource) in [&base, &overlay, &output].iter().enumerate() {
                gpu.device.CreateRenderTargetView(*resource, None, rtv(i));
            }
            for (i, colors) in [&scenes, &overlays].iter().enumerate() {
                for (x, color) in colors.iter().enumerate() {
                    l.ClearRenderTargetView(
                        rtv(i),
                        color,
                        Some(&[windows::Win32::Foundation::RECT {
                            left: x as i32,
                            right: x as i32 + 1,
                            top: 0,
                            bottom: 1,
                        }]),
                    );
                }
            }
            let srv_step = gpu
                .device
                .GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV)
                as usize;
            for (i, resource) in [&base, &overlay].iter().enumerate() {
                gpu.device.CreateShaderResourceView(
                    *resource,
                    None,
                    D3D12_CPU_DESCRIPTOR_HANDLE {
                        ptr: views.GetCPUDescriptorHandleForHeapStart().ptr + i * srv_step,
                    },
                );
            }
            crate::barstat::rb(l, &[
                crate::host::transition(
                    &base,
                    D3D12_RESOURCE_STATE_RENDER_TARGET,
                    D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                ),
                crate::host::transition(
                    &overlay,
                    D3D12_RESOURCE_STATE_RENDER_TARGET,
                    D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                ),
            ]);
            l.OMSetRenderTargets(1, Some(&rtv(2)), false, None);
            l.SetDescriptorHeaps(&[Some(views.clone())]);
            l.SetGraphicsRootSignature(&composer.root);
            l.SetPipelineState(&composer.pso);
            // Both planes whole over the whole screen, then the lift.
            let mut constants = [0u32; CONSTANTS as usize];
            for (i, v) in Placement::WHOLE.uv(1, 1).into_iter().cycle().take(16).enumerate() {
                constants[i] = v.to_bits();
            }
            constants[16] = 1;
            constants[17] = lift.to_bits();
            l.SetGraphicsRoot32BitConstants(0, CONSTANTS, constants.as_ptr().cast(), 0);
            l.SetGraphicsRootDescriptorTable(1, views.GetGPUDescriptorHandleForHeapStart());
            l.IASetPrimitiveTopology(
                windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
            );
            l.RSSetViewports(&[D3D12_VIEWPORT {
                Width: 6.0,
                Height: 1.0,
                MaxDepth: 1.0,
                ..Default::default()
            }]);
            l.RSSetScissorRects(&[windows::Win32::Foundation::RECT {
                left: 0,
                right: 6,
                top: 0,
                bottom: 1,
            }]);
            l.DrawInstanced(3, 1, 0, 0);
            crate::barstat::rb(l, &[crate::host::transition(
                &output,
                D3D12_RESOURCE_STATE_RENDER_TARGET,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
            let destination = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&readback),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                        Offset: 0,
                        Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                            Format: format,
                            Width: 6,
                            Height: 1,
                            Depth: 1,
                            RowPitch: 256,
                        },
                    },
                },
            };
            let source = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&output),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    SubresourceIndex: 0,
                },
            };
            l.CopyTextureRegion(&destination, 0, 0, 0, &source, None);
            gpu.submit_and_wait();
            let actual = std::slice::from_raw_parts(mapped, 24);
            // Render-target clears quantize the input before composition.
            let quantize = |v: f32| (v * 255.0).round() / 255.0;
            for x in 0..6 {
                let s = scenes[x].map(quantize);
                let o = overlays[x].map(quantize);
                let dark = (1.0 - 2.0 * s[0].max(s[1]).max(s[2])).clamp(0.0, 1.0);
                for channel in 0..4 {
                    let expected = if channel == 3 {
                        255
                    } else {
                        ((o[channel] + (s[channel] + lift * dark * dark) * (1.0 - o[3]))
                            .clamp(0.0, 1.0)
                            * 255.0)
                            .round() as u8
                    };
                    assert!(
                        actual[x * 4 + channel].abs_diff(expected) <= 1,
                        "lift={lift}, pixel={x}, channel={channel}: {actual:?}, expected {expected}"
                    );
                }
            }
            eprintln!("shadow lift {lift}: WARP RGBA {actual:?}");
        }
    }
}

#[test]
fn composes_scaled_premultiplied_plane_on_gpu() {
    check_composite(DXGI_FORMAT_R8G8B8A8_UNORM);
}

#[test]
fn composes_bgrx_scene_with_rgba_overlay() {
    check_composite(DXGI_FORMAT_B8G8R8X8_UNORM);
}

#[test]
fn display_planes_keep_encoded_bytes_in_a_typed_unorm_view() {
    // 95f6ef0f makes the sampled path match a one-plane byte copy.
    for (storage, expected) in [
        (DXGI_FORMAT_R8G8B8A8_UNORM_SRGB, DXGI_FORMAT_R8G8B8A8_UNORM),
        (DXGI_FORMAT_B8G8R8A8_UNORM_SRGB, DXGI_FORMAT_B8G8R8A8_UNORM),
        (DXGI_FORMAT_B8G8R8X8_TYPELESS, DXGI_FORMAT_B8G8R8X8_UNORM),
        (DXGI_FORMAT_B8G8R8X8_UNORM, DXGI_FORMAT_B8G8R8X8_UNORM),
        (DXGI_FORMAT_B8G8R8X8_UNORM_SRGB, DXGI_FORMAT_B8G8R8X8_UNORM),
    ] {
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            DepthOrArraySize: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Format: storage,
            ..Default::default()
        };
        assert_eq!(view(&desc), Some(expected));
    }
}

#[test]
fn a_half_red_srgb_plane_reaches_the_display_encoded() {
    if !crate::resource::casting_support().0 {
        eprintln!("skipping sRGB display-plane readback without fully typed casting");
        return;
    }
    check_composite(DXGI_FORMAT_B8G8R8X8_UNORM_SRGB);
}

fn check_composite(base_format: DXGI_FORMAT) {
    let Some(host) = crate::host::host() else {
        eprintln!("skipping display-plane readback: no D3D12 device");
        return;
    };
    let format = DXGI_FORMAT_R8G8B8A8_UNORM;
    let mut compositor = Composer::new(host, format).unwrap();
    let list = host.new_list().unwrap();
    let texture = |width: u64, format: DXGI_FORMAT| -> ID3D12Resource {
        let mut resource = None;
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: width,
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
        unsafe {
            host.device
                .CreateCommittedResource(
                    &D3D12_HEAP_PROPERTIES {
                        Type: D3D12_HEAP_TYPE_DEFAULT,
                        ..Default::default()
                    },
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    D3D12_RESOURCE_STATE_RENDER_TARGET,
                    None,
                    &mut resource,
                )
                .unwrap()
        };
        resource.unwrap()
    };
    // A half-red base at one resolution. The overlay at output resolution
    // contains transparent, half-opaque green and fully opaque blue pixels.
    let base = texture(1, base_format);
    let overlay = texture(3, format);
    let output = texture(3, format);
    let target = D3D12_RESOURCE_STATE_RENDER_TARGET;
    let read = D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE;
    let cmds = &list.list;
    unsafe {
        cmds.ClearRenderTargetView(host.rtv(Some(&base), None), &[0.5, 0.0, 0.0, 1.0], None);
        let overlay_rtv = host.rtv(Some(&overlay), None);
        let colors = [
            [0.0, 0.0, 0.0, 0.0],
            [0.0, 0.5, 0.0, 0.5],
            [0.0, 0.0, 1.0, 1.0],
        ];
        for (i, color) in colors.iter().enumerate() {
            let rect = windows::Win32::Foundation::RECT {
                left: i as i32,
                right: i as i32 + 1,
                top: 0,
                bottom: 1,
            };
            cmds.ClearRenderTargetView(overlay_rtv, color, Some(&[rect]));
        }
        crate::barstat::rb(cmds, &[
            crate::host::transition(&base, target, read),
            crate::host::transition(&overlay, target, read),
        ]);
        compositor
            .record(
                host,
                0,
                cmds,
                (&base, view(&base.GetDesc()).expect("sampled display plane"), Placement::WHOLE),
                Some((&overlay, format, Placement::WHOLE)),
                &output,
                (3, 1),
            )
            .unwrap();
        crate::barstat::rb(cmds, &[crate::host::transition(
            &output,
            target,
            D3D12_RESOURCE_STATE_COPY_SOURCE,
        )]);
        let (buffer, footprint) =
            crate::capture::read_back(&host.device, cmds, &output).unwrap();
        list.close();
        host.execute(&[&list]);
        host.device.GetDeviceRemovedReason().unwrap();
        let mut mapped = std::ptr::null_mut();
        buffer.Map(0, None, Some(&mut mapped)).unwrap();
        let start = mapped.cast::<u8>().add(footprint.Offset as usize);
        let pixels: [u8; 12] = std::slice::from_raw_parts(start, 12).try_into().unwrap();
        buffer.Unmap(0, None);
        // An sRGB render-target clear encodes linear 0.5 as 188. An
        // accidental second decode while sampling would turn it back to 128.
        let red: u8 = if base_format == DXGI_FORMAT_B8G8R8X8_UNORM_SRGB { 188 } else { 128 };
        for (actual, expected) in pixels
            .iter()
            .zip([red, 0, 0, 255, red / 2, 128, 0, 255, 0, 0, 255, 255])
        {
            assert!(
                actual.abs_diff(expected) <= 1,
                "unexpected composite {pixels:?}"
            );
        }
        eprintln!("D3D12 display-plane readback RGBA: {pixels:?}");
    }
}

/// One plane, part of it shown (a dynamic resolution's source
/// rectangle), then all of it in the right half of the screen.
#[test]
fn shows_a_planes_source_rectangle_in_its_place() {
    let Some(host) = crate::host::host() else {
        eprintln!("skipping display-plane readback: no D3D12 device");
        return;
    };
    let format = DXGI_FORMAT_R8G8B8A8_UNORM;
    let mut composer = Composer::new(host, format).unwrap();
    let texture = |width: u64| -> ID3D12Resource {
        let mut resource = None;
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: width,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
            ..Default::default()
        };
        // SAFETY: a description and an out pointer of ours.
        unsafe {
            host.device
                .CreateCommittedResource(
                    &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    D3D12_RESOURCE_STATE_RENDER_TARGET,
                    None,
                    &mut resource,
                )
                .unwrap()
        };
        resource.unwrap()
    };
    let mut shown = |placement: Placement| -> [u8; 8] {
        let list = host.new_list().unwrap();
        // Red, green, blue, white.
        let base = texture(4);
        let output = texture(2);
        let (target, read) = (D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE);
        let cmds = &list.list;
        // SAFETY: an open list and live textures of ours.
        unsafe {
            let rtv = host.rtv(Some(&base), None);
            let colors = [[1.0, 0.0, 0.0, 1.0], [0.0, 1.0, 0.0, 1.0], [0.0, 0.0, 1.0, 1.0], [1.0; 4]];
            for (i, color) in colors.iter().enumerate() {
                let rect = windows::Win32::Foundation::RECT { left: i as i32, right: i as i32 + 1, top: 0, bottom: 1 };
                cmds.ClearRenderTargetView(rtv, color, Some(&[rect]));
            }
            cmds.ResourceBarrier(&[crate::host::transition(&base, target, read)]);
            composer.record(host, 0, cmds, (&base, format, placement), None, &output, (2, 1)).unwrap();
            cmds.ResourceBarrier(&[crate::host::transition(&output, target, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
            let (buffer, footprint) = crate::capture::read_back(&host.device, cmds, &output).unwrap();
            list.close();
            host.execute(&[&list]);
            host.device.GetDeviceRemovedReason().unwrap();
            let mut mapped = std::ptr::null_mut();
            buffer.Map(0, None, Some(&mut mapped)).unwrap();
            let start = mapped.cast::<u8>().add(footprint.Offset as usize);
            let pixels = std::slice::from_raw_parts(start, 8).try_into().unwrap();
            buffer.Unmap(0, None);
            pixels
        }
    };
    // Texels 1 and 2 (green, blue) over the two pixels of the screen.
    assert_eq!(
        shown(Placement { source: Some([1, 0, 3, 1]), dest: None }),
        [0, 255, 0, 255, 0, 0, 255, 255]
    );
    // The first texel alone, in the right half: black, then red.
    assert_eq!(
        shown(Placement { source: Some([0, 0, 1, 1]), dest: Some([0.5, 0.0, 1.0, 1.0]) }),
        [0, 0, 0, 255, 255, 0, 0, 255]
    );
}
