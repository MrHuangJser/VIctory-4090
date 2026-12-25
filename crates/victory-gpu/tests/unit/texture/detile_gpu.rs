use super::*;
use victory_formats::texture::{Desc, Dimension, Layout, Swizzle};

fn bc_layout(width: u32, height: u32, mips: u32, element_bytes: u32, swizzle: Swizzle) -> Layout {
    Layout::new(&Desc {
        dimension: Dimension::Tex2d,
        width,
        height,
        depth: 1,
        mips,
        element_bytes,
        block: 4,
        samples: 1,
        swizzle,
    })
    .expect("valid BC layout")
}

#[test]
fn eligibility_accepts_2d_bc_non_xor_and_rejects_disallowed_shapes() {
    // 1024x1024 BC7 (16 B/block) SW_64KB_S: mip 0 is 1 MiB, non-tail -> eligible.
    let bc7 = bc_layout(1024, 1024, 11, 16, Swizzle::SW_64KB_S);
    assert!(supports_mip(&bc7, 0));
    assert!(supports_mip(&bc7, 1));
    assert!(supports_mip(&bc7, 2));
    // Tail mips (< 64 KiB or tail-packed) are handled on CPU, not GPU.
    assert!(!supports_mip(&bc7, 6));
    assert!(!supports_mip(&bc7, 10));

    // 1024x1024 BC1 (8 B/block) SW_64KB_D: mip 0 is 512 KiB -> eligible.
    let bc1 = bc_layout(1024, 1024, 10, 8, Swizzle::SW_64KB_D);
    assert!(supports_mip(&bc1, 0));
    assert!(supports_mip(&bc1, 1));

    // Disallowed: LINEAR, XOR, 3D, array (depth > 1), non-BC (block == 1), MSAA.
    let linear = bc_layout(1024, 1024, 1, 16, Swizzle::LINEAR);
    assert!(!supports_mip(&linear, 0));

    let xor = bc_layout(1024, 1024, 1, 16, Swizzle::SW_64KB_S_X);
    assert!(!supports_mip(&xor, 0));

    let tex3d = Layout::new(&Desc {
        dimension: Dimension::Tex3d,
        width: 256,
        height: 256,
        depth: 16,
        mips: 1,
        element_bytes: 16,
        block: 4,
        samples: 1,
        swizzle: Swizzle::SW_64KB_S,
    })
    .expect("valid 3D layout");
    assert!(!supports_mip(&tex3d, 0));

    let array2d = Layout::new(&Desc {
        dimension: Dimension::Tex2d,
        width: 512,
        height: 512,
        depth: 6,
        mips: 1,
        element_bytes: 16,
        block: 4,
        samples: 1,
        swizzle: Swizzle::SW_64KB_S,
    })
    .expect("valid 2D array layout");
    assert!(!supports_mip(&array2d, 0));

    let rgba8 = Layout::new(&Desc {
        dimension: Dimension::Tex2d,
        width: 512,
        height: 512,
        depth: 1,
        mips: 1,
        element_bytes: 4,
        block: 1,
        samples: 1,
        swizzle: Swizzle::SW_64KB_S,
    })
    .expect("valid RGBA8 layout");
    assert!(!supports_mip(&rgba8, 0));

    // Shape checks: min_bytes floor, 16 MiB cap, on_demand, once, first == level0.
    let valid_shape = StagingShape {
        on_demand: false,
        once: true,
        first: 0,
        level0: 0,
        read_bytes: bc7.size as usize,
        staging_bytes: bc7.size,
    };
    assert!(supports_shape(&bc7, valid_shape, 262_144));
    assert!(!supports_shape(
        &bc7,
        StagingShape { on_demand: true, ..StagingShape { on_demand: false, once: true, first: 0, level0: 0, read_bytes: bc7.size as usize, staging_bytes: bc7.size } },
        262_144,
    ));
    assert!(!supports_shape(
        &bc7,
        StagingShape { on_demand: false, once: false, first: 0, level0: 0, read_bytes: bc7.size as usize, staging_bytes: bc7.size },
        262_144,
    ));
    assert!(!supports_shape(
        &bc7,
        StagingShape { on_demand: false, once: true, first: 0, level0: 0, read_bytes: 128 << 10, staging_bytes: bc7.size },
        262_144,
    ));
    assert!(!supports_shape(
        &bc7,
        StagingShape { on_demand: false, once: true, first: 0, level0: 0, read_bytes: bc7.size as usize, staging_bytes: SCRATCH_BYTES + 1 },
        262_144,
    ));
}

#[test]
fn parameters_match_layout_offset_across_all_non_xor_swizzle_modes() {
    let modes = [
        Swizzle::SW_256B_S,
        Swizzle::SW_256B_D,
        Swizzle::SW_4KB_S,
        Swizzle::SW_4KB_D,
        Swizzle::SW_64KB_S,
        Swizzle::SW_64KB_D,
    ];
    for swizzle in modes {
        for element_bytes in [8u32, 16u32] {
            let layout = bc_layout(512, 512, 1, element_bytes, swizzle);
            let m = &layout.mips[0];
            let row_pitch = (m.width * element_bytes).next_multiple_of(256);
            let p = parameters(&layout, 0, row_pitch).expect("parameters must succeed");
            assert_eq!(p[0], m.width);
            assert_eq!(p[1], m.height);
            assert_eq!(p[2], row_pitch);
            assert_eq!(p[3], element_bytes);
            let bw_log2 = p[4];
            let bh_log2 = p[5];
            let blocks_per_row = p[6];
            let block_bytes = p[7];
            // Exhaustively verify shader address formula against Layout::offset
            // for every element in the 128x128 block grid.
            for y in 0..m.height {
                for x in 0..m.width {
                    let bx = x >> bw_log2;
                    let by = y >> bh_log2;
                    let lx = x & ((1u32 << bw_log2) - 1);
                    let ly = y & ((1u32 << bh_log2) - 1);
                    let mut in_block = 0u32;
                    for bit in 0..8 {
                        if (lx & (1u32 << bit)) != 0 {
                            in_block |= p[8 + bit];
                        }
                        if (ly & (1u32 << bit)) != 0 {
                            in_block |= p[16 + bit];
                        }
                    }
                    let shader_src = u64::from((by * blocks_per_row + bx) * block_bytes + in_block);
                    let oracle = layout.offset(0, x, y, 0).expect("offset") - m.offset;
                    assert_eq!(
                        shader_src, oracle,
                        "address mismatch for swizzle={swizzle:?} eb={element_bytes} at ({x}, {y})"
                    );
                }
            }
        }
    }
}

#[test]
fn bounded_arena_pool_caps_by_vram_zone_falls_back_non_blockingly_and_trims() {
    assert_eq!(arena_limit_for_zone(crate::host::VramZone::Green), 4);
    assert_eq!(arena_limit_for_zone(crate::host::VramZone::Yellow), 3);
    assert_eq!(arena_limit_for_zone(crate::host::VramZone::Red), 2);

    let pool: BoundedPool<usize> = BoundedPool::new();
    let next_id = std::cell::Cell::new(0usize);
    let make = || -> Result<usize, ()> {
        let id = next_id.get() + 1;
        next_id.set(id);
        Ok(id)
    };

    // Acquire up to Green limit (4).
    let a1 = pool.try_acquire(4, make).unwrap().expect("slot 1");
    let a2 = pool.try_acquire(4, make).unwrap().expect("slot 2");
    let a3 = pool.try_acquire(4, make).unwrap().expect("slot 3");
    let a4 = pool.try_acquire(4, make).unwrap().expect("slot 4");
    assert_eq!(pool.counts(), (0, 4));

    // 5th acquire MUST return Ok(None) immediately (anti-livelock CPU fallback).
    assert_eq!(pool.try_acquire(4, make).unwrap(), None);
    assert_eq!(next_id.get(), 4, "busy pool must not allocate past limit");

    // Release 2 slots while still in Green (limit 4) -> both kept idle & reused.
    pool.release(a1, 4);
    pool.release(a2, 4);
    assert_eq!(pool.counts(), (2, 2));
    let reused = pool.try_acquire(4, make).unwrap().expect("reused slot");
    assert_eq!(reused, a2);
    assert_eq!(next_id.get(), 4, "reusing idle slot must not allocate");

    // VRAM tightens to Yellow (limit 3) as remaining slots return -> excess trimmed.
    pool.release(reused, 3);
    pool.release(a3, 3);
    pool.release(a4, 3);
    assert_eq!(pool.counts(), (3, 0));

    // VRAM tightens to Red (limit 2): acquiring & releasing trims idle down to 2.
    let r1 = pool.try_acquire(2, make).unwrap().expect("red slot");
    pool.release(r1, 2);
    assert_eq!(pool.counts(), (2, 0));

    // Failed construction releases reservation so pool never leaks capacity.
    let err_pool: BoundedPool<usize> = BoundedPool::new();
    assert!(err_pool.try_acquire(1, || Err::<usize, &'static str>("oom")).is_err());
    assert_eq!(err_pool.counts(), (0, 0));
}

#[test]
fn compute_shader_gpu_detile_matches_cpu_oracle_byte_for_byte() {
    let Some(host) = crate::host::host() else { return };
    let cases = [
        (512u32, 512u32, 16u32, Swizzle::SW_64KB_S), // BC7 256 KiB
        (512u32, 512u32, 8u32, Swizzle::SW_64KB_D),  // BC1 128 KiB
        (768u32, 512u32, 16u32, Swizzle::SW_4KB_S),  // Non-power-of-two width BC7
    ];
    for (width, height, element_bytes, swizzle) in cases {
        let layout = bc_layout(width, height, 4, element_bytes, swizzle);
        let m0 = &layout.mips[0];
        let row_pitch = (m0.width * element_bytes).next_multiple_of(256) as usize;
        let linear_len = row_pitch * m0.height as usize;

        // Deterministic patterned linear source -> tile via CPU -> detile on GPU
        // -> compare byte-for-byte against CPU Layout::detile oracle!
        let mut src_linear = vec![0u8; linear_len];
        for y in 0..m0.height as usize {
            for x in 0..(m0.width * element_bytes) as usize {
                src_linear[y * row_pitch + x] =
                    ((y * 37 + x * 13 + (x >> 3) * 7 + element_bytes as usize) & 0xff) as u8;
            }
        }
        let mut tiled = vec![0u8; layout.size as usize];
        layout
            .tile(&mut tiled, 0, 0, &src_linear, row_pitch, linear_len)
            .expect("tile source");

        let mut cpu_expected = vec![0u8; linear_len];
        layout
            .detile(&tiled, 0, 0, &mut cpu_expected, row_pitch, linear_len)
            .expect("cpu detile oracle");

        let gpu_actual = detile_mip_on_gpu_for_test(host, &layout, 0, &tiled, row_pitch as u32)
            .expect("GPU compute detile must succeed on active D3D12 host");
        assert_eq!(gpu_actual.len(), cpu_expected.len());
        // Compare every active block byte in each row (padding bytes past width*eb
        // are untouched by both CPU detile and GPU shader).
        let active_row_bytes = (m0.width * element_bytes) as usize;
        for y in 0..m0.height as usize {
            let off = y * row_pitch;
            assert_eq!(
                &gpu_actual[off..off + active_row_bytes],
                &cpu_expected[off..off + active_row_bytes],
                "GPU detile mismatch vs CPU oracle at row {y} ({width}x{height} eb={element_bytes} {swizzle:?})"
            );
        }
    }
}

#[test]
fn large_placed_bc7_texture_uploads_end_to_end_through_ahead_gpu_detile() {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc};
    let Some(host) = crate::host::host() else { return };
    // 512x512 BC7 (DXGI_FORMAT_BC7_UNORM = 98), 10 mips -> ~349 KiB (> 256 KiB threshold).
    let desc = [3u32, 0, 0, 0, 512, 0, 512, 0xa_0001, 98, 1, 0, 0x105, 0, 0];
    let whole = crate::resource::placed_bytes(&desc).unwrap() as usize;
    // SAFETY: test-owned virtual memory kept alive across upload & readback.
    let at = unsafe { VirtualAlloc(std::ptr::null(), whole, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) }
        .cast::<u8>();
    assert!(!at.is_null(), "VirtualAlloc failed");
    // SAFETY: valid writable allocation of `whole` bytes.
    unsafe { (0..whole).for_each(|i| at.add(i).write(((i * 19 + i / 257) & 0xff) as u8)) };

    let texture = crate::resource::texture_at(at as u64, &desc).unwrap();
    crate::resource::want_level(texture, 0);
    let copy = crate::resource::host_copy(texture).unwrap();
    if !crate::pool::fresh(&copy.texture) {
        return;
    }
    let Some(super::super::Taken::New(job)) = super::super::claim(texture, 0, u64::MAX) else {
        panic!("large 512x512 BC7 placed texture must be claimed by ahead");
    };
    assert!(
        supports(&job.staging),
        "512x512 BC7 placed texture (>= 256 KiB) must be eligible for GPU detile"
    );
    super::super::send(&job);
    assert!(super::super::drain() >= 1);
    assert!(super::super::there(texture));

    // Verify mip 0 (GPU-detiled) AND mip 5 (tail/small CPU-detiled in the same
    // COMPUTE wave) match Layout::detile byte-for-byte on the host texture!
    let layout = crate::resource::texture_memory(texture)
        .and_then(|(_, d)| crate::resource::texture_layout(&d).map(|t| t.planes[0].layout.clone()))
        .unwrap();
    // SAFETY: `at` is valid for `whole` bytes.
    let tiled = unsafe { std::slice::from_raw_parts(at, whole) };
    for (mip, tex_w, tex_h, pitch, rows) in [(0u32, 512u32, 512u32, 2048usize, 128usize), (5u32, 16u32, 16u32, 256usize, 4usize)] {
        let mut expected = vec![0u8; pitch * rows];
        layout.detile(tiled, mip, 0, &mut expected, pitch, pitch * rows).unwrap();
        let back = host.read_back_buffer((pitch * rows) as u64).unwrap();
        let list = host.new_list().unwrap();
        list.close();
        list.reset();
        let footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
            Offset: 0,
            Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT(98),
                Width: tex_w,
                Height: tex_h,
                Depth: 1,
                RowPitch: pitch as u32,
            },
        };
        let to = D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: borrowed pointer never released by the location.
            pResource: unsafe { std::mem::transmute_copy(&back) },
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: footprint },
        };
        let from = D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: as above.
            pResource: unsafe { std::mem::transmute_copy(&copy.texture) },
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: mip },
        };
        // SAFETY: open list and live resources; mapping spans buffer.
        unsafe {
            list.list.CopyTextureRegion(&to, 0, 0, 0, &from, None);
            list.close();
            host.execute(&[&list]);
            let mut data = std::ptr::null_mut();
            back.Map(0, None, Some(&mut data)).unwrap();
            let seen = std::slice::from_raw_parts(data.cast::<u8>(), pitch * rows);
            let active = (tex_w.div_ceil(4) * 16) as usize;
            for r in 0..rows {
                let off = r * pitch;
                assert_eq!(
                    &seen[off..off + active],
                    &expected[off..off + active],
                    "mip {mip} row {r} mismatch after hybrid GPU+CPU ahead upload"
                );
            }
            back.Unmap(0, None);
        }
    }
}
