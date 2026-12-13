use super::*;
use windows::core::Interface;

/// Serializes tests that toggle `TEST_POOL_OVERRIDE` or inspect `READBACK_POOL`.
static POOL_TEST_LOCK: Mutex<()> = Mutex::new(());

struct PoolModeGuard(u8);

impl PoolModeGuard {
    fn set(pooled: bool) -> Self {
        let prev = TEST_POOL_OVERRIDE.swap(if pooled { 2 } else { 1 }, Ordering::SeqCst);
        Self(prev)
    }
}

impl Drop for PoolModeGuard {
    fn drop(&mut self) {
        TEST_POOL_OVERRIDE.store(self.0, Ordering::SeqCst);
    }
}

fn adapter_label(host: &crate::host::Host) -> String {
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory2, DXGI_CREATE_FACTORY_FLAGS, IDXGIAdapter1, IDXGIFactory4};
    // SAFETY: queries the DXGI adapter matching `host.device`'s LUID.
    unsafe {
        let luid = host.device.GetAdapterLuid();
        let Ok(factory) = CreateDXGIFactory2::<IDXGIFactory4>(DXGI_CREATE_FACTORY_FLAGS(0)) else {
            return "unknown D3D12 adapter".into();
        };
        let Ok(adapter) = factory.EnumAdapterByLuid::<IDXGIAdapter1>(luid) else {
            return "unknown D3D12 adapter".into();
        };
        let Ok(desc) = adapter.GetDesc1() else {
            return "unknown D3D12 adapter".into();
        };
        let end = desc.Description.iter().position(|&c| c == 0).unwrap_or(desc.Description.len());
        String::from_utf16_lossy(&desc.Description[..end])
    }
}

#[test]
fn only_readbacks_for_changed_allocations_are_invalidated() {
    let first = track(91, 0x1000, 0x2000);
    let next = track(92, 0x2000, 0x3000);
    let far = track(93, 0x4000, 0x5000);

    remapped(0x0f00, 0x200);
    assert!(!first.valid.load(Ordering::Acquire));
    assert!(next.valid.load(Ordering::Acquire));
    replaced(0x2000);
    assert!(!next.valid.load(Ordering::Acquire));
    assert!(far.valid.load(Ordering::Acquire));

    released(93);
    assert!(!far.valid.load(Ordering::Acquire));
    assert!(track(94, 0x2000, 0x3000).valid.load(Ordering::Acquire));
}

#[test]
fn remapped_and_track_never_block_on_inflight_ticket_landing() {
    use std::sync::{Arc, Barrier, Mutex};
    use std::time::Duration;

    // Simulates the Rank #1 3-thread lock cycle:
    // - Thread B (`texback::land`) holds `ticket.landing` and needs `physical`.
    // - Thread C (`Target::new` -> `track`) calls `TICKETS.write()`.
    // - Thread A (`xmem` remap) holds `physical` and calls `remapped(...)`.
    // Because `TICKETS` is now a pure leaf lock (never held during `land`),
    // Thread A and Thread C complete immediately and release `physical` for B.
    let ticket = track(901, 0x9000_0000, 0x9001_0000);
    let physical = Arc::new(Mutex::new(()));
    let both_locked = Arc::new(Barrier::new(2));

    let t_b = {
        let ticket = ticket.clone();
        let physical = physical.clone();
        let both_locked = both_locked.clone();
        std::thread::spawn(move || {
            let _landing = ticket.landing.lock().unwrap_or_else(|e| e.into_inner());
            both_locked.wait();
            let _phys = physical.lock().unwrap_or_else(|e| e.into_inner());
        })
    };

    let phys_guard = physical.lock().unwrap_or_else(|e| e.into_inner());
    both_locked.wait();

    let t_c = std::thread::spawn(|| {
        let _extra = track(902, 0x9002_0000, 0x9003_0000);
    });
    // Both disjoint and overlapping `remapped` must complete without waiting on `ticket.landing`.
    remapped(0x9005_0000, 0x1000);
    remapped(0x9000_0000, 0x1000);
    assert!(!ticket.valid.load(Ordering::Acquire));
    t_c.join().expect("track() must not block on ticket.landing");

    drop(phys_guard);
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        t_b.join().expect("land thread should complete once physical is released");
        let _ = done_tx.send(());
    });
    done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("no AB-BA or 3-thread RwLock deadlock between physical and TICKETS");
}

#[test]
fn released_waits_for_inflight_ticket_landing_before_returning() {
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    let ticket = track(903, 0x9100_0000, 0x9101_0000);
    let landing_guard = ticket.landing.lock().unwrap_or_else(|e| e.into_inner());
    let returned = Arc::new(AtomicBool::new(false));
    let returned_flag = returned.clone();
    let releaser = std::thread::spawn(move || {
        released(903);
        returned_flag.store(true, Ordering::Release);
    });

    // Wait until `released` has invalidated the ticket, then verify it still blocks on `landing`.
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while ticket.valid.load(Ordering::Acquire) {
        assert!(std::time::Instant::now() < deadline, "released() should invalidate ticket immediately");
        std::thread::yield_now();
    }
    std::thread::sleep(Duration::from_millis(20));
    assert!(
        !returned.load(Ordering::Acquire),
        "released() must wait for an in-flight land() on the same ticket to finish writing"
    );
    drop(landing_guard);
    releaser.join().expect("released() should finish once landing guard drops");
    assert!(returned.load(Ordering::Acquire));
}

#[test]
fn bucket_sizing_caps_and_tiled_scratch_bound_hold() {
    assert_eq!(bucket_capacity(0), Some(4096));
    assert_eq!(bucket_capacity(80), Some(4096));
    assert_eq!(bucket_capacity(4096), Some(4096));
    assert_eq!(bucket_capacity(4097), Some(8192));
    assert_eq!(bucket_capacity(512 << 10), Some(512 << 10));
    assert_eq!(bucket_capacity((512 << 10) + 256), Some(1 << 20));

    assert_eq!(pool_cap(true, false, false), 64 << 20);
    assert_eq!(pool_cap(true, false, true), 32 << 20);
    assert_eq!(pool_cap(true, true, false), POOL_CAP_PRESSURED);
    assert_eq!(pool_cap(false, false, false), 0);

    // Scratch <= 4 MiB stays retained across calls; > 4 MiB is released immediately after use.
    with_tiled_scratch(512 << 10, |s| assert_eq!(s.len(), 512 << 10));
    TILED.with(|c| assert!(c.borrow().capacity() >= 512 << 10 && c.borrow().capacity() <= TILED_CAP_MOST));
    with_tiled_scratch(TILED_CAP_MOST + 4096, |s| assert_eq!(s.len(), TILED_CAP_MOST + 4096));
    TILED.with(|c| assert_eq!(c.borrow().capacity(), 0, "oversized tiling scratch must not stay pinned"));
}

#[test]
fn recycle_reuses_immediately_while_drop_retires_and_footprints_cache() {
    let _serial = POOL_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(host) = crate::host::host() else {
        return;
    };
    let _mode = PoolModeGuard::set(true);
    let cleared = READBACK_POOL.lock().unwrap_or_else(|e| e.into_inner()).clear();
    drop(cleared);

    let rb = host.read_back(80).expect("4 KiB bucket read-back");
    assert_eq!(rb.capacity(), 4096);
    let ptr1 = rb.resource().as_raw();
    let map1 = rb.data();
    rb.recycle();

    let rb2 = host.read_back(2048).expect("reused 4 KiB bucket read-back");
    assert_eq!(rb2.resource().as_raw(), ptr1, "recycle() must return straight to the pool");
    assert_eq!(rb2.data(), map1, "persistent mapping must be preserved across pool reuse");

    // Dropping without `recycle()` routes through `host::retire` rather than immediately
    // re-entering the pool while `bury_lag` holds retired GPU objects.
    drop(rb2);
    let ptr1_in_pool = READBACK_POOL
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .kept
        .iter()
        .any(|b| b.buffer.as_raw() == ptr1);
    if std::env::var("VICTORY_BURY_LAG").ok().and_then(|v| v.parse::<u64>().ok()) != Some(0) {
        assert!(!ptr1_in_pool, "unrecycled Drop must retire rather than race in-flight GPU work");
    }

    // `footprints_of` returns the exact same `Arc<Footprints>` on subsequent calls.
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Width: 256,
        Height: 256,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R32G32_FLOAT,
        SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        ..Default::default()
    };
    let fp1 = footprints_of(&host.device, &desc).expect("footprints 1");
    let fp2 = footprints_of(&host.device, &desc).expect("footprints 2");
    assert!(Arc::ptr_eq(&fp1, &fp2), "GetCopyableFootprints must hit the cache after first sight");
    assert_eq!(fp1.total, 512 << 10);
    trim_read_backs();
}

/// End-to-end GPU verification and 50-iteration A/B benchmark (`VICTORY_READBACK_POOL=0`
/// vs `VICTORY_READBACK_POOL=1`) for both `texback` (`256x256` `R32G32_FLOAT` 512 KiB
/// ocean displacement texture) and `read_backs` (`5x1` `R32G32B32A32_FLOAT` exposure
/// metering rows).
#[test]
fn gpu_texback_and_read_backs_bit_exact_and_pool_benchmark() {
    use victory_formats::texture::{Dimension, Swizzle, Texture, TextureDesc};
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_FORMAT_R32G32_FLOAT, DXGI_FORMAT_R32G32B32A32_FLOAT, DXGI_SAMPLE_DESC,
    };
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree};

    let _serial = POOL_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(host) = crate::host::host() else {
        return;
    };
    let adapter = adapter_label(host);

    // 1. Create 256x256 R32G32_FLOAT (512 KiB) displacement texture + 5x2 R32G32B32A32_FLOAT exposure texture on GPU.
    const W: u32 = 256;
    const H: u32 = 256;
    const DISP_PITCH: usize = (W as usize) * 8; // 2048 bytes/row (256-aligned)
    const DISP_BYTES: usize = DISP_PITCH * (H as usize); // 512 KiB
    const EXP_W: u32 = 5;
    const EXP_ROWS: usize = 2;
    const EXP_ROW_BYTES: usize = (EXP_W as usize) * 16; // 80 bytes/row
    const EXP_SRC_PITCH: usize = 256;
    const EXP_DST_PITCH: usize = 128;

    let default_heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
    let make_tex = |width: u64, height: u32, format| -> ID3D12Resource {
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: width,
            Height: height,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
            ..Default::default()
        };
        let mut tex: Option<ID3D12Resource> = None;
        // SAFETY: committed GPU texture creation for test.
        unsafe {
            host.device
                .CreateCommittedResource(&default_heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_COPY_DEST, None, &mut tex)
                .expect("test GPU texture");
        }
        tex.unwrap()
    };
    let disp_tex = make_tex(u64::from(W), H, DXGI_FORMAT_R32G32_FLOAT);
    let exp_tex = make_tex(u64::from(EXP_W), EXP_ROWS as u32, DXGI_FORMAT_R32G32B32A32_FLOAT);

    // Deterministic f32x2 displacement field + exposure metering floats.
    let mut expected_disp = vec![0u8; DISP_BYTES];
    for y in 0..H as usize {
        for x in 0..W as usize {
            let u = ((x as f32) * 0.125 - 16.0) + (y as f32) * 0.03125;
            let v = ((y as f32) * -0.25 + 8.5) - (x as f32) * 0.015625;
            let off = y * DISP_PITCH + x * 8;
            expected_disp[off..off + 4].copy_from_slice(&u.to_le_bytes());
            expected_disp[off + 4..off + 8].copy_from_slice(&v.to_le_bytes());
        }
    }
    let mut expected_exp = vec![0u8; EXP_SRC_PITCH * EXP_ROWS];
    for r in 0..EXP_ROWS {
        for c in 0..(EXP_ROW_BYTES / 4) {
            let val = (r as f32) * 10.0 + (c as f32) * 0.5 + 1.25;
            let off = r * EXP_SRC_PITCH + c * 4;
            expected_exp[off..off + 4].copy_from_slice(&val.to_le_bytes());
        }
    }

    // Upload both textures on the GPU and transition to COPY_SOURCE.
    {
        let init_list = host.new_list().expect("init list");
        let (up_disp, up_disp_ptr) = host.upload_buffer(DISP_BYTES as u64).expect("disp upload");
        let (up_exp, up_exp_ptr) = host.upload_buffer((EXP_SRC_PITCH * EXP_ROWS) as u64).expect("exp upload");
        // SAFETY: mapped upload buffers sized to exact slices; open command list.
        unsafe {
            std::ptr::copy_nonoverlapping(expected_disp.as_ptr(), up_disp_ptr, DISP_BYTES);
            std::ptr::copy_nonoverlapping(expected_exp.as_ptr(), up_exp_ptr, EXP_SRC_PITCH * EXP_ROWS);
            let disp_src = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&up_disp),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                        Offset: 0,
                        Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                            Format: DXGI_FORMAT_R32G32_FLOAT,
                            Width: W,
                            Height: H,
                            Depth: 1,
                            RowPitch: DISP_PITCH as u32,
                        },
                    },
                },
            };
            let disp_dst = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&disp_tex),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            };
            init_list.list.CopyTextureRegion(&disp_dst, 0, 0, 0, &disp_src, None);

            let exp_src = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&up_exp),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                        Offset: 0,
                        Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                            Format: DXGI_FORMAT_R32G32B32A32_FLOAT,
                            Width: EXP_W,
                            Height: EXP_ROWS as u32,
                            Depth: 1,
                            RowPitch: EXP_SRC_PITCH as u32,
                        },
                    },
                },
            };
            let exp_dst = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&exp_tex),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            };
            init_list.list.CopyTextureRegion(&exp_dst, 0, 0, 0, &exp_src, None);

            let barriers = [
                crate::host::transition(&disp_tex, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE),
                crate::host::transition(&exp_tex, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE),
            ];
            init_list.list.ResourceBarrier(&barriers);
        }
        init_list.close();
        host.execute(&[&init_list]);
        init_list.reset();
    }

    let console_tex = Texture::new(&TextureDesc {
        dimension: Dimension::Tex2d,
        width: W,
        height: H,
        depth_or_array: 1,
        mips: 1,
        format: DXGI_FORMAT_R32G32_FLOAT.0 as u32,
        samples: 1,
        swizzle: Swizzle::SW_4KB_S,
    })
    .expect("console SW_4KB_S layout for 256x256 R32G32_FLOAT");
    let layout = console_tex.planes[0].layout.clone();
    let tiled_size = console_tex.size as usize;
    assert_eq!(tiled_size, DISP_BYTES);

    let exp_title_size = EXP_DST_PITCH * EXP_ROWS;
    let alloc_bytes = tiled_size + 4096 + exp_title_size;
    // SAFETY: committed readable/writable title memory for the duration of the test.
    let title_mem = unsafe { VirtualAlloc(std::ptr::null(), alloc_bytes, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) }.cast::<u8>();
    assert!(!title_mem.is_null());

    const ITERS: usize = 50;
    let run_mode = |pooled: bool| -> (Vec<f64>, Vec<f64>, u64, u64) {
        let _guard = PoolModeGuard::set(pooled);
        trim_read_backs();
        let list = host.new_list().expect("bench list");
        let disp_at = title_mem as usize;
        let disp_end = disp_at + tiled_size;
        // SAFETY: within `alloc_bytes`.
        let exp_dst = unsafe { title_mem.add(tiled_size + 4096) };

        let record_once = |host_list: &crate::host::HostList| {
            let ticket = track(0xdead_beef, disp_at, disp_end);
            let back = record_texture(host, &host_list.list, &disp_tex, layout.clone(), ticket).expect("texback record");
            host_list.defer_texture_back(back);

            let exp_rb = host.read_back((EXP_SRC_PITCH * EXP_ROWS) as u64).expect("exp read_back");
            // SAFETY: open command list; `exp_tex` is in COPY_SOURCE and `exp_rb` in COPY_DEST.
            unsafe {
                let to = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(exp_rb.resource()),
                    Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                        PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                            Offset: 0,
                            Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                                Format: DXGI_FORMAT_R32G32B32A32_FLOAT,
                                Width: EXP_W,
                                Height: EXP_ROWS as u32,
                                Depth: 1,
                                RowPitch: EXP_SRC_PITCH as u32,
                            },
                        },
                    },
                };
                let from = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(&exp_tex),
                    Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
                };
                host_list.list.CopyTextureRegion(&to, 0, 0, 0, &from, None);
            }
            host_list.defer_read_back(exp_rb, exp_dst, [EXP_ROW_BYTES, EXP_ROWS, EXP_DST_PITCH]);
        };

        // Warmup 3 iterations so steady-state pool/driver state is measured cleanly.
        for _ in 0..3 {
            record_once(&list);
            list.close();
            host.execute(&[&list]);
            list.reset();
        }

        let hits_before = POOL_HITS.load(Ordering::Relaxed);
        let made_before = POOL_MADE.load(Ordering::Relaxed);
        let mut total_samples_us = Vec::with_capacity(ITERS);
        let mut cpu_samples_us = Vec::with_capacity(ITERS);

        for iter in 0..ITERS {
            if iter == ITERS - 1 {
                // Poison title memory before the final iteration to prove bit-exact overwrite.
                // SAFETY: within `alloc_bytes`.
                unsafe {
                    title_mem.write_bytes(0xcd, tiled_size);
                    exp_dst.write_bytes(0xfe, exp_title_size);
                }
            }
            let t0 = std::time::Instant::now();
            record_once(&list);
            list.close();
            let t_rec = t0.elapsed();

            host.execute(&[&list]);

            let t_rst0 = std::time::Instant::now();
            list.reset();
            let t_rst = t_rst0.elapsed();

            total_samples_us.push(t0.elapsed().as_secs_f64() * 1e6);
            cpu_samples_us.push((t_rec + t_rst).as_secs_f64() * 1e6);
        }
        let hits = POOL_HITS.load(Ordering::Relaxed) - hits_before;
        let made = POOL_MADE.load(Ordering::Relaxed) - made_before;

        // Bit-exact verification of tiled 256x256 R32G32_FLOAT displacement map in title memory.
        // SAFETY: `tiled_size` bytes at `title_mem` were written by `texback::land`.
        let landed_tiled = unsafe { std::slice::from_raw_parts(title_mem, tiled_size) };
        let mut detiled = vec![0u8; DISP_BYTES];
        layout.detile(landed_tiled, 0, 0, &mut detiled, DISP_PITCH, DISP_BYTES).expect("detile landed output");
        assert_eq!(detiled, expected_disp, "bit-exact 256x256 R32G32_FLOAT texback mismatch (pooled={pooled})");

        // Bit-exact verification of pitched `read_backs` rows + untouched padding between rows.
        // SAFETY: `exp_title_size` bytes at `exp_dst`.
        let landed_exp = unsafe { std::slice::from_raw_parts(exp_dst, exp_title_size) };
        for r in 0..EXP_ROWS {
            let row_slice = &landed_exp[r * EXP_DST_PITCH..r * EXP_DST_PITCH + EXP_ROW_BYTES];
            assert_eq!(row_slice, &expected_exp[r * EXP_SRC_PITCH..r * EXP_SRC_PITCH + EXP_ROW_BYTES]);
            assert!(
                landed_exp[r * EXP_DST_PITCH + EXP_ROW_BYTES..(r + 1) * EXP_DST_PITCH].iter().all(|&b| b == 0xfe),
                "inter-row title padding must remain untouched"
            );
        }

        (total_samples_us, cpu_samples_us, hits, made)
    };

    let (mut unpooled_total, mut unpooled_cpu, unpooled_hits, unpooled_made) = run_mode(false);
    let (mut pooled_total, mut pooled_cpu, pooled_hits, pooled_made) = run_mode(true);
    trim_read_backs();

    // SAFETY: freeing test VirtualAlloc block after GPU & CPU work has settled.
    unsafe {
        assert_ne!(VirtualFree(title_mem.cast(), 0, MEM_RELEASE), 0);
    }

    assert_eq!((unpooled_hits, unpooled_made), (0, (ITERS * 2) as u64));
    assert_eq!((pooled_hits, pooled_made), ((ITERS * 2) as u64, 0));

    unpooled_total.sort_by(f64::total_cmp);
    pooled_total.sort_by(f64::total_cmp);
    unpooled_cpu.sort_by(f64::total_cmp);
    pooled_cpu.sort_by(f64::total_cmp);

    let sum_ms = |v: &[f64]| v.iter().sum::<f64>() / 1e3;
    let med_us = |v: &[f64]| v[v.len() / 2];
    let p95_us = |v: &[f64]| v[(v.len() * 95) / 100];

    println!(
        "[{adapter}] {ITERS} iterations (256x256 R32G32_FLOAT 512 KiB texback + 5x2 RGBA32F read_backs):\n  \
         VICTORY_READBACK_POOL=0: total {:.2} ms (median {:.1} us, p95 {:.1} us) | record+reset CPU total {:.2} ms (median {:.1} us)\n  \
         VICTORY_READBACK_POOL=1: total {:.2} ms (median {:.1} us, p95 {:.1} us) | record+reset CPU total {:.2} ms (median {:.1} us)\n  \
         Speedup: {:.2}x end-to-end ({:.2}x median), {:.2}x record+reset CPU ({:.2}x median)",
        sum_ms(&unpooled_total),
        med_us(&unpooled_total),
        p95_us(&unpooled_total),
        sum_ms(&unpooled_cpu),
        med_us(&unpooled_cpu),
        sum_ms(&pooled_total),
        med_us(&pooled_total),
        p95_us(&pooled_total),
        sum_ms(&pooled_cpu),
        med_us(&pooled_cpu),
        sum_ms(&unpooled_total) / sum_ms(&pooled_total),
        med_us(&unpooled_total) / med_us(&pooled_total),
        sum_ms(&unpooled_cpu) / sum_ms(&pooled_cpu),
        med_us(&unpooled_cpu) / med_us(&pooled_cpu),
    );
    assert_eq!(host.log_messages(), None);
}

#[test]
fn page_range_covers_aligned_and_unaligned_readback_spans() {
    assert_eq!(page_range(0x10000, 0), (0, 0));
    assert_eq!(page_range(0x10000, 1), (0x10, 0x11));
    assert_eq!(page_range(0x10000, 4096), (0x10, 0x11));
    assert_eq!(page_range(0x10000, 4097), (0x10, 0x12));
    assert_eq!(page_range(0x10fff, 2), (0x10, 0x12));
    assert_eq!(page_range(0x1_0000_0000, 512 << 10), (0x10_0000, 0x10_0080));
    assert_eq!(page_range(0x1_0000_0000, 1 << 20), (0x10_0000, 0x10_0100));
}

#[test]
fn linear_2d_render_target_is_wanted_and_lands_bit_exact_on_gpu() {
    use crate::object::guid;
    use crate::resource::{create_committed, linear_rt_test_descriptions};

    struct ResetTestKinds(Option<&'static [(u64, u32, u32)]>);
    impl Drop for ResetTestKinds {
        fn drop(&mut self) {
            TEST_KINDS.set(self.0);
        }
    }
    let _kinds = ResetTestKinds(TEST_KINDS.replace(Some(&[(256, 256, 41)])));

    let resource_iid = guid(
        0x696442be,
        0xa72e,
        0x4059,
        [0xbc, 0x79, 0x5b, 0x5c, 0x98, 0x04, 0x0f, 0xad],
    );
    let release = |o: This| {
        // SAFETY: `o` is a live `victory-gpu` COM-shaped object whose slot 2 is `Release`.
        let vtbl = unsafe { *o.cast::<*const *const ()>() };
        let f: extern "system" fn(This) -> u32 = unsafe { std::mem::transmute(*vtbl.add(2)) };
        f(o)
    };

    // Exact phone-photo capture target geometry: 960x536 R8G8B8A8_UNORM RT, layout 0x100 (Swizzle::LINEAR).
    let (heap, desc) = linear_rt_test_descriptions(0x100);

    let mut linear_rt = std::ptr::null();
    assert_eq!(
        create_committed(std::ptr::null(), &heap, 0, &desc, 0, std::ptr::null(), &resource_iid, &mut linear_rt),
        0
    );
    assert!(wanted_linear(linear_rt), "linear 2D RT (layout 0x100) must be wanted for read-back");
    assert!(!wanted(linear_rt), "UAV-only kinds list must stay isolated from linear RT read-back");

    // Display back buffers (`ALLOW_DISPLAY = 0x20`) must never trigger linear read-back.
    let mut display_rt = std::ptr::null();
    assert_eq!(
        create_committed(std::ptr::null(), &heap, 0x20, &desc, 0, std::ptr::null(), &resource_iid, &mut display_rt),
        0
    );
    assert!(!wanted_linear(display_rt), "display back buffer must not trigger linear read-back");
    release(display_rt);

    // Swizzled 960x536 RT (layout 0x102) must NOT match wanted_linear.
    let (_, swizzled_desc) = linear_rt_test_descriptions(0x102);
    let mut swizzled_rt = std::ptr::null();
    assert_eq!(
        create_committed(std::ptr::null(), &heap, 0, &swizzled_desc, 0, std::ptr::null(), &resource_iid, &mut swizzled_rt),
        0
    );
    assert!(!wanted_linear(swizzled_rt), "swizzled RT must not trigger linear read-back");
    release(swizzled_rt);

    // Explicit `VICTORY_TEXTURE_BACK=0` (empty kinds) disables linear read-back too.
    TEST_KINDS.set(Some(&[]));
    assert!(!wanted_linear(linear_rt), "empty VICTORY_TEXTURE_BACK must disable linear read-back");
    TEST_KINDS.set(Some(&[(256, 256, 41)]));

    // End-to-end GPU check: ClearRenderTargetView on the 960x536 linear RT must land
    // non-zero RGBA8 pixels in title CPU memory after HostList::close() + execute().
    if let Some(host) = crate::host::host() {
        let _serial = POOL_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let host_tex = crate::resource::host_resource(linear_rt).expect("host copy of linear RT");
        let (_, title_at, title_size) = crate::resource::title_texture(linear_rt).expect("title layout");
        // SAFETY: title_at points to committed backing memory of `title_size` bytes.
        unsafe { (title_at as *mut u8).write_bytes(0, title_size) };

        let list = host.new_list().expect("host list");
        let rtv = host.rtv(Some(host_tex), None);
        if let Some((_, before)) = list.transition(linear_rt, 0x4) {
            let b = crate::host::transition(
                host_tex,
                D3D12_RESOURCE_STATES(before as i32),
                D3D12_RESOURCE_STATE_RENDER_TARGET,
            );
            // SAFETY: open list and live texture.
            unsafe { list.list.ResourceBarrier(&[b]) };
        }
        let color = [0.25f32, 0.50, 0.75, 1.0];
        // SAFETY: open list and valid RTV handle.
        unsafe { list.list.ClearRenderTargetView(rtv, &color, None) };
        list.linear_texture_written(linear_rt);
        list.close();
        host.execute(&[&list]);
        list.reset();

        // SAFETY: `title_at` holds the landed linear RGBA8 image of `title_size` bytes.
        let bytes = unsafe { std::slice::from_raw_parts(title_at as *const u8, 960 * 536 * 4) };
        let expected = [64u8, 128, 191, 255];
        for px in [0usize, 959, 960 * 268 + 480, 960 * 535 + 959] {
            let got = &bytes[px * 4..px * 4 + 4];
            for c in 0..4 {
                assert!(
                    got[c].abs_diff(expected[c]) <= 1,
                    "pixel {px} channel {c}: got {got:?}, expected ~{expected:?}"
                );
            }
        }
        assert_eq!(host.log_messages(), None);
    }

    release(linear_rt);
}

#[test]
fn ticket_invalidation_read_fast_path_and_span_coalescing() {
    let t1 = track(0xAA01, 0x10_0000, 0x18_0000);
    let t2 = track(0xAA02, 0x20_0000, 0x24_0000);

    // Disjoint remaps/replacements/releases take the read-only fast path and leave both valid.
    for i in 0..64 {
        remapped(0x80_0000 + i * 0x10000, 0x10000);
    }
    replaced(0x90_0000);
    released(0xFFFF);
    assert!(t1.valid.load(Ordering::Acquire));
    assert!(t2.valid.load(Ordering::Acquire));

    // Boundary touch `[0x18_0000, 0x19_0000)` is disjoint from `[0x10_0000, 0x18_0000)`.
    remapped(0x18_0000, 0x10000);
    assert!(t1.valid.load(Ordering::Acquire));

    // Overlapping remap escalates to write lock and invalidates only `t1`.
    remapped(0x17_F000, 0x2000);
    assert!(!t1.valid.load(Ordering::Acquire));
    assert!(t2.valid.load(Ordering::Acquire));

    // Drop `t1` and ensure a dead Weak matching `t1`'s range no longer triggers escalation.
    drop(t1);
    remapped(0x10_0000, 0x8_0000);
    assert!(t2.valid.load(Ordering::Acquire));

    released(0xAA02);
    assert!(!t2.valid.load(Ordering::Acquire));

    let mut spans = Vec::new();
    push_coalesced_span(&mut spans, 0x10000, 0x10000);
    push_coalesced_span(&mut spans, 0x20000, 0x10000);
    push_coalesced_span(&mut spans, 0x40000, 0x10000);
    push_coalesced_span(&mut spans, 0x50000, 0x08000);
    assert_eq!(spans, vec![(0x10000, 0x20000), (0x40000, 0x18000)]);
}

#[test]
#[ignore = "benchmark"]
fn bench_texback_tickets_contention_vs_read_fast_path() {
    use std::sync::atomic::AtomicBool;
    use std::time::{Duration, Instant};

    // Reproduces Harbor/Rotation streaming: 4 `victory-land` threads holding
    // `TICKETS.read()` across 16x 256 KiB memcpy/frame while 2 CCD0 `xmem`
    // threads fire 25,000 unrelated `remapped(addr, 64K)` invalidations.
    let run_mode = |read_fast_path: bool| -> (f64, f64, u64) {
        let lock = Arc::new(RwLock::new(Vec::<TicketEntry>::new()));
        let mut live = Vec::new();
        for i in 0..16usize {
            let at = 0x1000_0000 + i * 0x10_0000;
            let t = Arc::new(Ticket {
                owner: i + 1,
                at,
                end: at + 0x8_0000,
                valid: AtomicBool::new(true),
                landing: Mutex::new(()),
            });
            lock.write().unwrap().push(TicketEntry { owner: t.owner, at, end: t.end, weak: Arc::downgrade(&t) });
            live.push(t);
        }
        let done = Arc::new(AtomicBool::new(false));
        let max_reader_us = Arc::new(AtomicU64::new(0));
        let reader_ns_sum = Arc::new(AtomicU64::new(0));
        let mut readers = Vec::new();
        for r in 0..4usize {
            let lock = lock.clone();
            let done = done.clone();
            let max_us = max_reader_us.clone();
            let sum_ns = reader_ns_sum.clone();
            readers.push(std::thread::spawn(move || {
                let src = vec![(r as u8).wrapping_add(1); 256 << 10];
                let mut dst = vec![0u8; 256 << 10];
                let mut ops = 0u64;
                while !done.load(Ordering::Relaxed) {
                    let t0 = Instant::now();
                    let _g = lock.read().unwrap();
                    let wait_ns = t0.elapsed().as_nanos() as u64;
                    sum_ns.fetch_add(wait_ns, Ordering::Relaxed);
                    max_us.fetch_max(wait_ns / 1000, Ordering::Relaxed);
                    dst.copy_from_slice(&src);
                    std::hint::black_box(dst[0]);
                    ops += 1;
                }
                ops
            }));
        }
        let t_start = Instant::now();
        let mut writers = Vec::new();
        for w in 0..2usize {
            let lock = lock.clone();
            writers.push(std::thread::spawn(move || {
                for i in 0..12_000usize {
                    let at = 0x8000_0000 + (w * 0x1000_0000) + i * 0x10000;
                    let end = at + 0x10000;
                    if read_fast_path {
                        let hit = {
                            let g = lock.read().unwrap();
                            g.iter().any(|e| at < e.end && e.at < end && e.weak.strong_count() != 0)
                        };
                        if hit {
                            lock.write().unwrap().retain(|e| e.weak.strong_count() != 0);
                        }
                    } else {
                        lock.write().unwrap().retain(|e| {
                            let Some(t) = e.weak.upgrade() else { return false };
                            if at < t.end && t.at < end {
                                t.valid.store(false, Ordering::Release);
                            }
                            true
                        });
                    }
                }
            }));
        }
        for w in writers {
            w.join().unwrap();
        }
        let wall_ms = t_start.elapsed().as_secs_f64() * 1000.0;
        done.store(true, Ordering::Relaxed);
        let reader_ops: u64 = readers.into_iter().map(|h| h.join().unwrap()).sum();
        let avg_wait_us = (reader_ns_sum.load(Ordering::Relaxed) as f64) / (reader_ops.max(1) as f64) / 1000.0;
        let _keep = (live, Duration::ZERO);
        (wall_ms, avg_wait_us, max_reader_us.load(Ordering::Relaxed))
    };

    let (old_ms, old_wait, old_max) = run_mode(false);
    let (new_ms, new_wait, new_max) = run_mode(true);
    eprintln!(
        "texback TICKETS bench (24,000 unrelated remaps + 4x 256KiB readers):\n  \
         OLD (RwLock::write): wall={old_ms:.2} ms, reader_lock_wait_avg={old_wait:.2} us, reader_max_stall={old_max} us\n  \
         NEW (read fastpath): wall={new_ms:.2} ms, reader_lock_wait_avg={new_wait:.2} us, reader_max_stall={new_max} us\n  \
         speedup={:.2}x",
        old_ms / new_ms.max(0.001)
    );
    assert!(new_ms < old_ms, "read fast path must beat exclusive write lock");
}
