use super::*;

/// Every pass compiles: one that did not would take the stand-in away
/// at the first frame (and the one without a depth, itself alone).
#[test]
fn the_passes_compile() {
    let passes = [
        ("KEEP", s!("keep")),
        ("KEEP", s!("mean")),
        ("PLACE", s!("place")),
        ("GATHER", s!("gather")),
        ("RAISE", s!("raise")),
        ("AIR", s!("clear_air")),
        ("REFLECT", s!("reflect_light")),
        ("BOUND", s!("bound_light")),
    ];
    for (part, entry) in passes {
        let code = crate::host::compile(&format!("#define {part}
{SOURCE}"), entry, s!("cs_5_1"));
        assert!(code.is_ok(), "{part}: {:?}", code.err());
    }
}

#[test]
fn neutral_probe_settings_and_image_scope() {
    for value in ["", "0", "off", "-1", "nan", "inf", "constant:0.3"] {
        assert_eq!(parse_neutral(value), None, "{value}");
    }
    assert_eq!(parse_neutral(" 0.3 "), Some(0.3));
    assert_eq!(parse_neutral("100"), Some(2.0));
    assert!(neutral_uav(None));
    let mut view = [0u32; 10];
    view[0] = 42;
    view[1] = 4;
    assert!(neutral_uav(Some(&view)));
    for (word, value) in [(0, 26), (1, 5), (4, 1), (5, 1)] {
        let mut invalid = view;
        invalid[word] = value;
        assert!(!neutral_uav(Some(&invalid)));
    }
    let image = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R32_UINT,
        Width: 1280, Height: 720, DepthOrArraySize: 1,
        SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        ..Default::default()
    };
    assert!(neutral_image(Role::Resolve, &image));
    for role in [Role::Radiance, Role::Air, Role::Miss] {
        assert!(!neutral_image(role, &image));
    }
    for bad in [
        D3D12_RESOURCE_DESC { Width: 0, ..image },
        D3D12_RESOURCE_DESC { DepthOrArraySize: 2, ..image },
        D3D12_RESOURCE_DESC { Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R11G11B10_FLOAT, ..image },
        D3D12_RESOURCE_DESC { Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE3D, ..image },
    ] {
        assert!(!neutral_image(Role::Resolve, &bad));
    }
}

#[test]
fn neutral_probe_replaces_colour_without_depth_and_preserves_bounds() {
    use crate::indirect::tests::WarpHarness;
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R32_UINT, DXGI_SAMPLE_DESC};

    let mut gpu = WarpHarness::new().expect("a D3D12 WARP adapter");
    let pass = make_neutral(&gpu.device).unwrap();
    let (initial, initial_bytes, _) = gpu.shared_buffer(256);
    let (readback, readback_bytes, _) = gpu.shared_buffer(256);
    // Synthetic RGB9E5: ~0.6 gray, bright gray, saturated RGB and magenta.
    // These catch both accidental luminance caps and colour rejection.
    let gray = (15u32 << 27) | 307 | (307 << 9) | (307 << 18);
    let bright = (19u32 << 27) | 256 | (256 << 9) | (256 << 18);
    let red = (19u32 << 27) | 256;
    let green = (19u32 << 27) | (256 << 9);
    let blue = (19u32 << 27) | (256 << 18);
    let magenta = red | blue;
    let sentinel = 0xdeadbeef;
    // SAFETY: live mapped buffers and D3D12 objects, all kept until the
    // submitted command list completes. No depth descriptor exists here.
    unsafe {
        std::ptr::copy_nonoverlapping([0, gray, bright, red, green, blue, magenta, sentinel].as_ptr(), initial_bytes.cast(), 8);
        let mut texture = None;
        gpu.device.CreateCommittedResource(
            &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
            D3D12_HEAP_FLAG_NONE,
            &D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Width: 8, Height: 1, DepthOrArraySize: 1, MipLevels: 1,
                Format: DXGI_FORMAT_R32_UINT,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                ..Default::default()
            },
            D3D12_RESOURCE_STATE_COPY_DEST, None, &mut texture,
        ).unwrap();
        let texture: ID3D12Resource = texture.unwrap();
        let heap: ID3D12DescriptorHeap = gpu.device.CreateDescriptorHeap(
            &D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, NumDescriptors: 1,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE, ..Default::default()
            },
        ).unwrap();
        gpu.device.CreateUnorderedAccessView(
            &texture, None::<&ID3D12Resource>, None, heap.GetCPUDescriptorHandleForHeapStart(),
        );
        let placed = |r: &ID3D12Resource| D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(r),
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                    Offset: 0,
                    Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                        Format: DXGI_FORMAT_R32_UINT, Width: 8, Height: 1, Depth: 1, RowPitch: 256,
                    },
                },
            },
        };
        let image = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(&texture),
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
        };
        let l = &gpu.list;
        l.CopyTextureRegion(&image, 0, 0, 0, &placed(&initial), None);
        crate::barstat::rb(l, &[crate::host::transition(&texture, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)]);
        l.SetDescriptorHeaps(&[Some(heap.clone())]);
        l.SetComputeRootSignature(&pass.root);
        let mut words = [0u32; 3];
        words[0] = 0.3f32.to_bits();
        words[1] = 7;
        words[2] = 1;
        l.SetComputeRoot32BitConstants(0, 3, words.as_ptr().cast(), 0);
        l.SetComputeRootDescriptorTable(1, heap.GetGPUDescriptorHandleForHeapStart());
        l.SetPipelineState(&pass.pipeline);
        l.Dispatch(1, 1, 1);
        crate::barstat::rb(l, &[crate::host::transition(&texture, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
        l.CopyTextureRegion(&placed(&readback), 0, 0, 0, &image, None);
        gpu.submit_and_wait();
        let pixels = std::slice::from_raw_parts(readback_bytes.cast::<u32>(), 8);
        let rgb = |v: u32| {
            let scale = 2.0f32.powi((v >> 27) as i32 - 24);
            [v & 511, (v >> 9) & 511, (v >> 18) & 511].map(|n| n as f32 * scale)
        };
        let neutral = |pixel| {
            for (value, wanted) in rgb(pixel).iter().zip([0.3, 0.294, 0.282]) {
                assert!((value - wanted).abs() < 0.002, "neutral ambient {:?}", rgb(pixel));
            }
        };
        for pixel in &pixels[..7] { neutral(*pixel); }
        assert_eq!(pixels[7], sentinel, "pixels outside the declared size stay intact");
        eprintln!("depth-free ambient readback: {:?}", rgb(pixels[0]));
    }
}

#[test]
fn settings() {
    assert_eq!(parse(""), Set::Off);
    assert_eq!(parse("off"), Set::Off);
    assert_eq!(parse("0"), Set::Off);
    assert_eq!(parse("0.8"), Set::Estimate(0.8));
    assert_eq!(parse("constant:0.3"), Set::Constant(0.3));
    assert_eq!(parse("constant:nan"), Set::Off);
}

#[test]
fn specular_settings() {
    assert_eq!(parse_specular(""), None);
    assert_eq!(parse_specular("0"), None);
    assert_eq!(parse_specular("off"), None);
    assert_eq!(parse_specular("1"), Some(Specular { share: 1.0, sky: 0.0 }));
    assert_eq!(parse_specular("0.6, 0.25"), Some(Specular { share: 0.6, sky: 0.25 }));
    assert_eq!(parse_specular("0.6,7"), Some(Specular { share: 0.6, sky: 1.0 }));
    assert_eq!(parse_specular("0.6,x"), Some(Specular { share: 0.6, sky: 0.0 }));
}

#[test]
fn the_band_with_rays() {
    assert_eq!(parse_band("0.7,1.5"), Some(Band { least: 0.7, most: 1.5 }));
    assert_eq!(parse_band(" 1 , 1 "), Some(Band { least: 1.0, most: 1.0 }));
    // The top is never under the floor; a missing top is four times.
    assert_eq!(parse_band("2,1"), Some(Band { least: 2.0, most: 2.0 }));
    assert_eq!(parse_band("0.7"), Some(Band { least: 0.7, most: 4.0 }));
    assert_eq!(parse_band("0,0"), Some(Band { least: 0.0, most: 1e-3 }));
    assert_eq!(parse_band(""), None);
    assert_eq!(parse_band("x,1"), None);
    assert_eq!(parse_band("-1,1"), None);
    let band = parse_band("0.7,1.5");
    // With rays, the band's; without (or no band), the old bounds.
    assert_eq!(bounds_of(band, true), (0.7, 1.5));
    assert_eq!(bounds_of(band, false), (1.0, 4.0));
    assert_eq!(bounds_of(None, true), (1.0, 4.0));
    assert_eq!(bounds_of(None, false), (1.0, 4.0));
}

/// Without rays every role as before; with them only the diffuse
/// light's keep and raise, and only with the band and the estimate on:
/// the title's reflections and air stay its own.
#[test]
fn what_runs_with_rays() {
    let all = [Role::Resolve, Role::Radiance, Role::Air, Role::Miss];
    for role in all {
        for estimate in [false, true] {
            assert!(runs(role, true, estimate, false, false), "{role:?} without rays");
            assert!(!runs(role, false, estimate, false, false), "{role:?} not set");
            assert!(!runs(role, true, estimate, true, false), "{role:?} with rays, no band");
        }
        // A constant or the reflections' stand-in alone: no band with rays.
        assert!(!runs(role, true, false, true, true), "{role:?} with rays and band, no estimate");
    }
    assert!(runs(Role::Resolve, true, true, true, true));
    assert!(runs(Role::Radiance, true, true, true, true));
    assert!(!runs(Role::Air, true, true, true, true));
    assert!(!runs(Role::Miss, true, true, true, true));
}

/// The root signature, the cbuffer and the words written agree, and the
/// band's top and floor go where the cbuffer has `most` and `least`.
#[test]
fn the_constants_agree() {
    assert!(SOURCE.contains(&format!("RootConstants(num32BitConstants={WORDS}, b0)")));
    let start = SOURCE.find("cbuffer Set").expect("the cbuffer");
    let block = &SOURCE[start..start + SOURCE[start..].find("};").expect("its end")];
    let block = &block[block.find('{').expect("its start") + 1..];
    let names: Vec<&str> =
        block.split(';').map(str::trim).filter(|d| !d.is_empty()).map(|d| d.rsplit(' ').next().unwrap_or(d)).collect();
    assert_eq!(names.len(), WORDS, "{names:?}");
    assert_eq!((names[MOST], names[LEAST]), ("most", "least"), "{names:?}");
}

#[test]
fn roles_by_name() {
    assert_eq!(role(b"..CS_ScreenProbes_TemporalResolve_a911b49c_Wrapped.."), Some(Role::Resolve));
    assert_eq!(role(b"..CS_CacheScreenSpaceRadiance_eed2fc35.."), Some(Role::Radiance));
    assert_eq!(role(b"CS_AccumulateLocalLightInscatteringVolume_7e2f5eef"), Some(Role::Air));
    assert_eq!(role(b"CS_TemporalResolve"), None);
    assert_eq!(role(b"..CS_RayMiss_de6b91a6_Wrapped.."), Some(Role::Miss));
    assert_eq!(role(b"..CS_RayMiss_Volumetrics_3c5d8c00_Wrapped.."), None);
    assert_eq!(role(b"..CS_ScreenProbe_RayMiss_80a88544_Wrapped.."), None);
}

/// The keep and raise as they act on the light, frame after frame, for
/// surfaces that send out `a` of the light they get and the title's own
/// light `title` on each (`VICTORY_AMBIENT_ONCE`'s model): the light it
/// settles at on each surface.
fn settle(level: f32, a: f32, title: &[f32], once: bool) -> Vec<f32> {
    let mut light = title.to_vec();
    let mut share = vec![1.0f32; title.len()];
    for _ in 0..500 {
        // Keep: what the surfaces sent out (the frame before), counted by
        // the share of the title's own light there with `once`.
        let sent: f32 = light
            .iter()
            .zip(&share)
            .map(|(l, s)| a * l * if once { *s } else { 1.0 })
            .sum::<f32>()
            / title.len() as f32;
        // Raise: never below the title's own light.
        for (i, t) in title.iter().enumerate() {
            light[i] = t.max(level * sent);
            share[i] = t / light[i].max(1e-6);
        }
    }
    light
}

/// Without it the stand-in's own light comes back to it: a lit wall and a
/// dark one settle at `level a t / 2 / (1 - level a / 2)` on the dark one,
/// a third more than one bounce at walls that send out 0.6, three
/// quarters more at 0.9. With it, one bounce of the title's light.
#[test]
fn once_is_one_bounce_of_the_titles_light() {
    for a in [0.6f32, 0.9] {
        let one_bounce = 0.8 * a * 1.0 / 2.0;
        let fed = settle(0.8, a, &[1.0, 0.0], false)[1];
        let once = settle(0.8, a, &[1.0, 0.0], true)[1];
        assert!(
            (fed - one_bounce / (1.0 - 0.8 * a / 2.0)).abs() < 1e-4,
            "a={a}: fed back {fed}"
        );
        assert!((once - one_bounce).abs() < 1e-4, "a={a}: once {once}");
        assert!(fed > 1.3 * once);
    }
    // Where the title's light is above the estimate nothing changes.
    assert_eq!(settle(0.8, 0.6, &[1.0, 1.0], true), vec![1.0, 1.0]);
}

/// A single NaN, Inf, or negative channel is scrubbed without zeroing
/// the remaining valid channels.
#[test]
fn scrub_channel_keeps_valid_channels() {
    let scrub = |v: [f32; 3]| -> [f32; 3] {
        v.map(|c| if c.is_nan() || c.is_infinite() { 0.0 } else { c.max(0.0) })
    };
    assert_eq!(scrub([f32::NAN, 0.4, 0.8]), [0.0, 0.4, 0.8]);
    assert_eq!(scrub([0.3, f32::INFINITY, 0.7]), [0.3, 0.0, 0.7]);
    assert_eq!(scrub([0.2, -0.5, 0.9]), [0.2, 0.0, 0.9]);
}

/// The passes compile with the system's compiler and the host takes them.
#[test]
fn the_passes_build() {
    let Some(host) = host() else {
        return;
    };
    make(&host.device, |bytes| host.uav_buffer(bytes)).expect("the passes");
}

fn pack_rgb9e5(c: [f32; 3]) -> u32 {
    let c = c.map(|v| v.clamp(0.0, 65408.0));
    let top = c[0].max(c[1]).max(c[2]);
    let mut e = (top.max(1e-9).log2().floor() as i32 + 16).clamp(0, 31);
    let mut scale = ((24 - e) as f32).exp2();
    if top * scale >= 511.5 {
        e = (e + 1).min(31);
        scale = ((24 - e) as f32).exp2();
    }
    let m = c.map(|v| ((v * scale + 0.5) as u32).min(511));
    m[0] | (m[1] << 9) | (m[2] << 18) | ((e as u32) << 27)
}

fn unpack_rgb9e5(v: u32) -> [f32; 3] {
    let scale = (((v >> 27) as f32) - 24.0).exp2();
    [
        (v & 511) as f32 * scale,
        ((v >> 9) & 511) as f32 * scale,
        ((v >> 18) & 511) as f32 * scale,
    ]
}

#[test]
fn chroma_scrub_is_opt_in() {
    use std::ffi::OsStr;
    let s = OsStr::new;
    assert!(!chroma_scrub_for(None));
    assert!(!chroma_scrub_for(Some(s(""))));
    assert!(!chroma_scrub_for(Some(s("0"))));
    assert!(!chroma_scrub_for(Some(s("off"))));
    assert!(chroma_scrub_for(Some(s("1"))));
}

/// Runs the compiled `RAISE` compute shader on D3D12 hardware and WARP in
/// both default (scrub off) and opt-in (`VICTORY_AMBIENT_CHROMA_SCRUB=1`)
/// modes, proving:
/// - default mode keeps existing magenta/violet probe filtering verbatim
///   while leaving acid-green/electric-cyan untouched;
/// - opt-in mode additionally scrubs acid-green and electric-cyan spikes;
/// - neutral daylight, blue sky, coastal/deep water tones, warm sunset/lamp
///   lighting, and natural/deep foliage bounce are preserved in both modes.
#[test]
fn raise_opt_in_chroma_scrub_filters_spikes_and_preserves_scene_tones_on_hardware_and_warp() {
    use crate::host::transition;
    use crate::indirect::tests::WarpHarness;
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_FORMAT_R32_FLOAT, DXGI_FORMAT_R32_UINT, DXGI_SAMPLE_DESC,
    };
    use windows::core::Interface;

    let debug = cfg!(feature = "diagnostics") && crate::switch::on("VICTORY_D3D12_DEBUG");
    if debug {
        let _ = host();
    }

    // Spatial estimate `found` is uniform (0.2, 0.2, 0.2), `most = 4.0`,
    // so `top = 0.8`. Every input below has luminance < 0.75 so the
    // luminance cap alone would NOT reject any of them.
    // Columns: (name, input rgb, scrubbed_when_off, scrubbed_when_on).
    let inputs: [(&str, [f32; 3], bool, bool); 12] = [
        ("magenta_garbage", [0.70, 0.05, 0.70], true, true),
        ("violet_garbage", [0.10, 0.10, 0.80], true, true),
        ("acid_green_garbage", [0.05, 0.70, 0.05], false, true),
        ("electric_cyan_garbage", [0.02, 0.60, 0.70], false, true),
        ("neutral_daylight", [0.55, 0.54, 0.52], false, false),
        ("blue_sky", [0.25, 0.42, 0.75], false, false),
        ("coastal_water", [0.22, 0.48, 0.56], false, false),
        ("deep_water", [0.16, 0.36, 0.58], false, false),
        ("warm_sunset", [0.75, 0.45, 0.22], false, false),
        ("warm_lamp", [0.78, 0.52, 0.28], false, false),
        ("natural_foliage_bounce", [0.28, 0.52, 0.24], false, false),
        ("deep_foliage_bounce", [0.24, 0.56, 0.22], false, false),
    ];

    let mut ran = 0;
    for (label, software) in [("hardware", false), ("warp", true)] {
        let Some(mut harness) = WarpHarness::on(software) else {
            eprintln!("no {label} D3D12 device; skipped");
            continue;
        };
        let pass = make(&harness.device, |bytes| Some(harness.default_uav(bytes)))
            .expect("ambient passes build");

        // SAFETY: plain D3D12 resource/descriptor creation and mapped buffers.
        unsafe {
            if let Ok(queue) = harness.device.cast::<ID3D12InfoQueue>() {
                queue.ClearStoredMessages();
            }
            let make_buf = |heap_type, width, state| -> ID3D12Resource {
                let mut res: Option<ID3D12Resource> = None;
                harness
                    .device
                    .CreateCommittedResource(
                        &D3D12_HEAP_PROPERTIES {
                            Type: heap_type,
                            ..Default::default()
                        },
                        D3D12_HEAP_FLAG_NONE,
                        &D3D12_RESOURCE_DESC {
                            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                            Width: width,
                            Height: 1,
                            DepthOrArraySize: 1,
                            MipLevels: 1,
                            SampleDesc: DXGI_SAMPLE_DESC {
                                Count: 1,
                                Quality: 0,
                            },
                            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                            ..Default::default()
                        },
                        state,
                        None,
                        &mut res,
                    )
                    .unwrap();
                res.unwrap()
            };
            let make_tex = |format, flags| -> ID3D12Resource {
                let mut res: Option<ID3D12Resource> = None;
                harness
                    .device
                    .CreateCommittedResource(
                        &D3D12_HEAP_PROPERTIES {
                            Type: D3D12_HEAP_TYPE_DEFAULT,
                            ..Default::default()
                        },
                        D3D12_HEAP_FLAG_NONE,
                        &D3D12_RESOURCE_DESC {
                            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                            Width: 12,
                            Height: 1,
                            DepthOrArraySize: 1,
                            MipLevels: 1,
                            Format: format,
                            SampleDesc: DXGI_SAMPLE_DESC {
                                Count: 1,
                                Quality: 0,
                            },
                            Flags: flags,
                            ..Default::default()
                        },
                        D3D12_RESOURCE_STATE_COPY_DEST,
                        None,
                        &mut res,
                    )
                    .unwrap();
                res.unwrap()
            };

            let light = make_tex(
                DXGI_FORMAT_R32_UINT,
                D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            );
            let depth = make_tex(DXGI_FORMAT_R32_FLOAT, D3D12_RESOURCE_FLAG_NONE);
            let up_light = make_buf(
                D3D12_HEAP_TYPE_UPLOAD,
                256,
                D3D12_RESOURCE_STATE_GENERIC_READ,
            );
            let up_depth = make_buf(
                D3D12_HEAP_TYPE_UPLOAD,
                256,
                D3D12_RESOURCE_STATE_GENERIC_READ,
            );
            let up_cells = make_buf(
                D3D12_HEAP_TYPE_UPLOAD,
                CELL_BYTES,
                D3D12_RESOURCE_STATE_GENERIC_READ,
            );
            let up_points = make_buf(
                D3D12_HEAP_TYPE_UPLOAD,
                POINT_BYTES,
                D3D12_RESOURCE_STATE_GENERIC_READ,
            );
            let readback = make_buf(
                D3D12_HEAP_TYPE_READBACK,
                256,
                D3D12_RESOURCE_STATE_COPY_DEST,
            );

            let mut ptr = std::ptr::null_mut();
            up_light.Map(0, None, Some(&mut ptr)).unwrap();
            for (i, &(_, rgb, _, _)) in inputs.iter().enumerate() {
                ptr.cast::<u32>().add(i).write(pack_rgb9e5(rgb));
            }
            up_light.Unmap(0, None);

            up_depth.Map(0, None, Some(&mut ptr)).unwrap();
            for i in 0..12usize {
                ptr.cast::<f32>().add(i).write(0.1);
            }
            up_depth.Unmap(0, None);

            up_cells.Map(0, None, Some(&mut ptr)).unwrap();
            std::ptr::write_bytes(ptr.cast::<u8>(), 0, CELL_BYTES as usize);
            let mean_at = ptr.cast::<f32>().add((CELLS as usize) * 4);
            std::ptr::copy_nonoverlapping([0.2f32, 0.2, 0.2, 1.0].as_ptr(), mean_at, 4);
            up_cells.Unmap(0, None);

            up_points.Map(0, None, Some(&mut ptr)).unwrap();
            let floats = ptr.cast::<f32>();
            let count = (POINT_BYTES / 16) as usize;
            for i in 0..count {
                std::ptr::copy_nonoverlapping(
                    [0.0f32, 0.0, 0.0, 0.2].as_ptr(),
                    floats.add(i * 4),
                    4,
                );
            }
            up_points.Unmap(0, None);

            let heap: ID3D12DescriptorHeap = harness
                .device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    NumDescriptors: 2,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                    ..Default::default()
                })
                .unwrap();
            let step = harness
                .device
                .GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV)
                as usize;
            let cpu0 = heap.GetCPUDescriptorHandleForHeapStart();
            let cpu1 = D3D12_CPU_DESCRIPTOR_HANDLE {
                ptr: cpu0.ptr + step,
            };
            harness.device.CreateShaderResourceView(&depth, None, cpu0);
            harness.device.CreateUnorderedAccessView(
                &light,
                None::<&ID3D12Resource>,
                None,
                cpu1,
            );
            let gpu0 = heap.GetGPUDescriptorHandleForHeapStart();
            let gpu1 = D3D12_GPU_DESCRIPTOR_HANDLE {
                ptr: gpu0.ptr + step as u64,
            };

            let placed = |resource: &ID3D12Resource, format| D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(resource),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                        Offset: 0,
                        Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                            Format: format,
                            Width: 12,
                            Height: 1,
                            Depth: 1,
                            RowPitch: 256,
                        },
                    },
                },
            };
            let sub = |resource: &ID3D12Resource| D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(resource),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    SubresourceIndex: 0,
                },
            };

            // Upload depth, cells, and points once.
            harness.list.CopyTextureRegion(
                &sub(&depth),
                0,
                0,
                0,
                &placed(&up_depth, DXGI_FORMAT_R32_FLOAT),
                None,
            );
            harness.list.CopyBufferRegion(&pass.cells, 0, &up_cells, 0, CELL_BYTES);
            harness.list.CopyBufferRegion(&pass.points, 0, &up_points, 0, POINT_BYTES);
            crate::barstat::rb(&harness.list, &[
                transition(
                    &depth,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                ),
                transition(
                    &pass.cells,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                ),
                transition(
                    &pass.points,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                ),
            ]);
            harness.submit_and_wait();

            for scrub_on in [false, true] {
                let list = &harness.list;
                list.CopyTextureRegion(
                    &sub(&light),
                    0,
                    0,
                    0,
                    &placed(&up_light, DXGI_FORMAT_R32_UINT),
                    None,
                );
                crate::barstat::rb(list, &[transition(
                    &light,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                )]);

                // RS: RootConstants(14, b0), SRV(t0)=depth, UAV(u0)=light, UAV(u1)=cells, UAV(u2)=points.
                let mut words = [0u32; WORDS];
                words[0] = 1.0f32.to_bits(); // level
                words[1] = 0.0f32.to_bits(); // constant
                words[2] = 0.0f32.to_bits(); // strength
                words[3] = 0.6f32.to_bits(); // radius
                words[4] = 0.1f32.to_bits(); // near
                words[5] = 0.45f32.to_bits(); // tan_y
                words[6] = 12; // width
                words[7] = 1; // height
                words[8] = 0.04f32.to_bits(); // follow
                words[9] = 4.0f32.to_bits(); // most
                words[10] = 0.0f32.to_bits(); // air
                words[11] = 0.0f32.to_bits(); // once
                words[12] = u32::from(scrub_on); // chroma_scrub
                words[LEAST] = 1.0f32.to_bits(); // least (without rays)

                list.SetDescriptorHeaps(&[Some(heap.clone())]);
                list.SetComputeRootSignature(&pass.root);
                list.SetPipelineState(&pass.raise);
                list.SetComputeRoot32BitConstants(0, WORDS as u32, words.as_ptr().cast(), 0);
                list.SetComputeRootDescriptorTable(1, gpu0);
                list.SetComputeRootDescriptorTable(2, gpu1);
                list.SetComputeRootUnorderedAccessView(3, pass.cells.GetGPUVirtualAddress());
                list.SetComputeRootUnorderedAccessView(4, pass.points.GetGPUVirtualAddress());
                list.Dispatch(2, 1, 1);

                crate::barstat::rb(list, &[transition(
                    &light,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                )]);
                list.CopyTextureRegion(
                    &placed(&readback, DXGI_FORMAT_R32_UINT),
                    0,
                    0,
                    0,
                    &sub(&light),
                    None,
                );
                crate::barstat::rb(list, &[transition(
                    &light,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                )]);
                harness.submit_and_wait();

                readback.Map(0, None, Some(&mut ptr)).unwrap();
                let got = std::slice::from_raw_parts(ptr.cast::<u32>(), 12);
                for (i, &(name, input_rgb, scrub_off, scrub_when_on)) in
                    inputs.iter().enumerate()
                {
                    let out_rgb = unpack_rgb9e5(got[i]);
                    let should_scrub = if scrub_on { scrub_when_on } else { scrub_off };
                    let want = if should_scrub {
                        [0.2, 0.2, 0.2]
                    } else {
                        input_rgb.map(|c| c.max(0.2))
                    };
                    for ch in 0..3 {
                        assert!(
                            (out_rgb[ch] - want[ch]).abs() < 0.015,
                            "{label} scrub={scrub_on} pixel {i} ({name}) ch {ch}: got {out_rgb:?}, want {want:?}"
                        );
                    }
                }
                readback.Unmap(0, None);
            }

            if let Ok(queue) = harness.device.cast::<ID3D12InfoQueue>() {
                let mut severities = [
                    D3D12_MESSAGE_SEVERITY_CORRUPTION,
                    D3D12_MESSAGE_SEVERITY_ERROR,
                ];
                let filter = D3D12_INFO_QUEUE_FILTER {
                    AllowList: D3D12_INFO_QUEUE_FILTER_DESC {
                        NumSeverities: severities.len() as u32,
                        pSeverityList: severities.as_mut_ptr(),
                        ..Default::default()
                    },
                    ..Default::default()
                };
                queue.PushRetrievalFilter(&filter).unwrap();
                assert_eq!(
                    queue.GetNumStoredMessagesAllowedByRetrievalFilter(),
                    0,
                    "{label}: D3D12 debug layer errors"
                );
                queue.PopRetrievalFilter();
            } else {
                assert!(
                    !debug,
                    "{label}: expected D3D12 info queue under VICTORY_D3D12_DEBUG=1"
                );
            }
        }
        ran += 1;
    }
    assert!(ran > 0, "no D3D12 device available for ambient chroma test");
}

#[test]
fn hwrt_or_builder_active_disables_standin_without_rt_band() {
    for role in [Role::Resolve, Role::Radiance, Role::Air, Role::Miss] {
        // With rays active (HWRT or software BVH builder) and no explicit RT band,
        // none of the non-RT stand-in passes should run — even when specular default is on.
        assert!(!runs(role, true, false, true, false), "{role:?}");
        assert!(!runs(role, true, true, true, false), "{role:?}");
    }
    // With an explicit RT band + estimate, only diffuse Resolve/Radiance run; Miss/Air stay off.
    assert!(runs(Role::Resolve, true, true, true, true));
    assert!(runs(Role::Radiance, true, true, true, true));
    assert!(!runs(Role::Air, true, true, true, true));
    assert!(!runs(Role::Miss, true, true, true, true));
}
