#[test]
fn buf_exist_generation_ignores_disjoint_registers_and_bumps_on_overlap_or_unregister() {
    let base_a = 0x7100_0000_0000u64;
    let base_b = 0x7100_1000_0000u64;
    let base_overlap = base_a + 0x1000;
    let res_a = 0xDEAD_1001usize;
    let res_b = 0xDEAD_1002usize;
    let res_ov = 0xDEAD_1003usize;

    crate::shadow::register(res_a, base_a, 0x10_000);
    let layout0 = crate::shadow::buf_layout_generation();
    let exist0 = crate::shadow::buf_exist_generation();

    // Disjoint streaming buffer registration must bump layout generation (for loose windows)
    // without bumping exist generation (for live placed-buffer root SRVs).
    crate::shadow::register(res_b, base_b, 0x10_000);
    assert!(crate::shadow::buf_layout_generation() > layout0);
    assert_eq!(crate::shadow::buf_exist_generation(), exist0);

    // Overlapping registration MUST bump exist generation.
    crate::shadow::register(res_ov, base_overlap, 0x4_000);
    let exist1 = crate::shadow::buf_exist_generation();
    assert!(exist1 > exist0);

    // Unregistering MUST bump exist generation.
    crate::shadow::unregister(res_ov, base_overlap);
    let exist2 = crate::shadow::buf_exist_generation();
    assert!(exist2 > exist1);

    crate::shadow::unregister(res_b, base_b);
    crate::shadow::unregister(res_a, base_a);
}

#[test]
#[ignore = "benchmark"]
fn bench_shared_placed_buf_direct_copy_descriptors() {
    use super::*;
    use std::collections::HashMap;
    use std::sync::{Arc, RwLock};
    use std::time::Instant;

    let Some(host) = host() else {
        eprintln!("no host GPU");
        return;
    };
    let dev = &host.device;
    let step = unsafe { dev.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) } as usize;

    // Create 64 backing buffers simulating distinct placed-buffer shadows.
    let bufs: Arc<Vec<ID3D12Resource>> = Arc::new(
        (0..64)
            .map(|_| host.uav_buffer(1 << 20).expect("uav_buffer"))
            .collect(),
    );
    let make_heap = |n: u32, shader_vis: bool| -> (ID3D12DescriptorHeap, usize) {
        let desc = D3D12_DESCRIPTOR_HEAP_DESC {
            Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
            NumDescriptors: n,
            Flags: if shader_vis {
                D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE
            } else {
                D3D12_DESCRIPTOR_HEAP_FLAG_NONE
            },
            NodeMask: 0,
        };
        let heap: ID3D12DescriptorHeap = unsafe {
            dev.CreateDescriptorHeap(&desc).unwrap_or_else(|e| {
                let msgs = host.log_messages();
                panic!(
                    "heap(n={n}, vis={shader_vis}) failed: {e:?} reason={:?} msgs={msgs:?}",
                    dev.GetDeviceRemovedReason()
                );
            })
        };
        let start = unsafe { heap.GetCPUDescriptorHandleForHeapStart().ptr };
        (heap, start)
    };

    const THREADS: usize = 8;
    const TABLES_PER_THREAD: usize = 160; // 8 * 160 * 16 = 20,480 views/frame!
    const SLOTS_PER_TABLE: usize = 16;
    const FRAMES: usize = 30;

    let (dst_heap, dst_start) = make_heap((THREADS * TABLES_PER_THREAD * SLOTS_PER_TABLE) as u32, true);
    let _keep_dst = dst_heap;

    // Build synthetic placed-buffer requests: (buf_idx, first_elem, num_elems)
    let run_bench = |reuse_pct: usize| {
        let unique_pool = match reuse_pct {
            0 => THREADS * TABLES_PER_THREAD * SLOTS_PER_TABLE * FRAMES,
            _ => ((THREADS * TABLES_PER_THREAD * SLOTS_PER_TABLE) * (100 - reuse_pct) / 100).max(512),
        };

        // 1. Baseline: each thread calls CreateShaderResourceView into its TLS CPU heap + batched CopyDescriptors.
        let tls_heaps: Vec<(ID3D12DescriptorHeap, usize)> = (0..THREADS)
            .map(|_| make_heap((TABLES_PER_THREAD * SLOTS_PER_TABLE) as u32, false))
            .collect();
        let t0 = Instant::now();
        std::thread::scope(|s| {
            for (tid, (_, tls_start)) in tls_heaps.iter().enumerate() {
                let tls_start = *tls_start;
                let bufs = Arc::clone(&bufs);
                s.spawn(move || {
                    let mut srcs = [D3D12_CPU_DESCRIPTOR_HANDLE { ptr: 0 }; SLOTS_PER_TABLE];
                    for f in 0..FRAMES {
                        let base_dst = tid * TABLES_PER_THREAD * SLOTS_PER_TABLE;
                        for tb in 0..TABLES_PER_THREAD {
                            for k in 0..SLOTS_PER_TABLE {
                                let seq = ((f * THREADS + tid) * TABLES_PER_THREAD + tb) * SLOTS_PER_TABLE + k;
                                let id = seq % unique_pool;
                                let bi = id & 63;
                                let first = (((id >> 6) & 0x3FFF) * 4) as u64;
                                let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
                                    Format: DXGI_FORMAT_R32_TYPELESS,
                                    ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                                    Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                                    Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                                        Buffer: D3D12_BUFFER_SRV {
                                            FirstElement: first,
                                            NumElements: 16,
                                            StructureByteStride: 0,
                                            Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                                        },
                                    },
                                };
                                let cpu = D3D12_CPU_DESCRIPTOR_HANDLE {
                                    ptr: tls_start + (tb * SLOTS_PER_TABLE + k) * step,
                                };
                                unsafe { dev.CreateShaderResourceView(&bufs[bi], Some(&desc), cpu) };
                                srcs[k] = cpu;
                            }
                            let dst = D3D12_CPU_DESCRIPTOR_HANDLE {
                                ptr: dst_start + (base_dst + tb * SLOTS_PER_TABLE) * step,
                            };
                            let cnt = SLOTS_PER_TABLE as u32;
                            unsafe {
                                dev.CopyDescriptors(
                                    1,
                                    &dst,
                                    Some(&cnt),
                                    cnt,
                                    srcs.as_ptr(),
                                    None,
                                    D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                                );
                            }
                        }
                    }
                });
            }
        });
        let base_ms = t0.elapsed().as_secs_f64() * 1000.0 / FRAMES as f64;

        // 2. T1-PB: 16-shard shared CPU staging heap + TLS mirror + direct batched CopyDescriptors.
        let (shared_heap, shared_start) = make_heap(65_536, false);
        let _keep_shared = shared_heap;
        let next_slot = std::sync::atomic::AtomicU32::new(0);
        let shards: Vec<RwLock<HashMap<u64, usize>>> = (0..16).map(|_| RwLock::new(HashMap::new())).collect();

        let fb_heaps: Vec<(ID3D12DescriptorHeap, usize)> = (0..THREADS)
            .map(|_| make_heap(SLOTS_PER_TABLE as u32, false))
            .collect();
        let t1 = Instant::now();
        std::thread::scope(|s| {
            for (tid, (_, tls_fb_start)) in fb_heaps.iter().enumerate() {
                let tls_fb_start = *tls_fb_start;
                let bufs = Arc::clone(&bufs);
                let shards = &shards;
                let next_slot = &next_slot;
                s.spawn(move || {
                    let mut tls_map: HashMap<u64, usize> = HashMap::with_capacity(4096);
                    let mut srcs = [D3D12_CPU_DESCRIPTOR_HANDLE { ptr: 0 }; SLOTS_PER_TABLE];
                    for f in 0..FRAMES {
                        let base_dst = tid * TABLES_PER_THREAD * SLOTS_PER_TABLE;
                        for tb in 0..TABLES_PER_THREAD {
                            for k in 0..SLOTS_PER_TABLE {
                                let seq = ((f * THREADS + tid) * TABLES_PER_THREAD + tb) * SLOTS_PER_TABLE + k;
                                let id = seq % unique_pool;
                                let bi = id & 63;
                                let first = (((id >> 6) & 0x3FFF) * 4) as u64;
                                let ckey = (bi as u64) | (first << 8) | ((id as u64) << 24);
                                let ptr = if let Some(&p) = tls_map.get(&ckey) {
                                    p
                                } else {
                                    let sh = &shards[(ckey as usize) & 15];
                                    let hit = sh.read().unwrap().get(&ckey).copied();
                                    let p = if let Some(p) = hit {
                                        p
                                    } else {
                                        let slot = next_slot.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                        let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
                                            Format: DXGI_FORMAT_R32_TYPELESS,
                                            ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                                            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                                            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                                                Buffer: D3D12_BUFFER_SRV {
                                                    FirstElement: first,
                                                    NumElements: 16,
                                                    StructureByteStride: 0,
                                                    Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                                                },
                                            },
                                        };
                                        if slot < 65_536 {
                                            let cpu = D3D12_CPU_DESCRIPTOR_HANDLE {
                                                ptr: shared_start + slot as usize * step,
                                            };
                                            unsafe { dev.CreateShaderResourceView(&bufs[bi], Some(&desc), cpu) };
                                            let mut w = sh.write().unwrap();
                                            *w.entry(ckey).or_insert(cpu.ptr)
                                        } else {
                                            let cpu = D3D12_CPU_DESCRIPTOR_HANDLE {
                                                ptr: tls_fb_start + k * step,
                                            };
                                            unsafe { dev.CreateShaderResourceView(&bufs[bi], Some(&desc), cpu) };
                                            cpu.ptr
                                        }
                                    };
                                    if tls_map.len() < 16_384 {
                                        tls_map.insert(ckey, p);
                                    }
                                    p
                                };
                                srcs[k] = D3D12_CPU_DESCRIPTOR_HANDLE { ptr };
                            }
                            let dst = D3D12_CPU_DESCRIPTOR_HANDLE {
                                ptr: dst_start + (base_dst + tb * SLOTS_PER_TABLE) * step,
                            };
                            let cnt = SLOTS_PER_TABLE as u32;
                            unsafe {
                                dev.CopyDescriptors(
                                    1,
                                    &dst,
                                    Some(&cnt),
                                    cnt,
                                    srcs.as_ptr(),
                                    None,
                                    D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                                );
                            }
                        }
                    }
                });
            }
        });
        let opt_ms = t1.elapsed().as_secs_f64() * 1000.0 / FRAMES as f64;
        eprintln!(
            "[T1-PB RTX bench reuse={reuse_pct}%] baseline={base_ms:.3} ms/f  T1-PB={opt_ms:.3} ms/f  speedup={:.2}x",
            base_ms / opt_ms
        );
    };

    run_bench(85);
    run_bench(50);
    run_bench(0);
}

/// Synthetic `--release` throughput pre-screen for three `bind_tables` CPU
/// optimizations calibrated to `prof-opt54`:
/// 1. `ListViews` 2048-slot L1 direct-mapped index cache + single-probe `Entry`
///    insert + 5-bucket frame ring eviction (vs full 4-frame `placed_buf_keys`
///    linear scan and triple-probing `made` across 80k entries × 8 threads).
/// 2. `SAME_TEX_L1` 1024-slot direct-mapped cache for direct texture slots
///    (40,000 slots/f) ahead of `bseen` + `seen` HashMap probes.
/// 3. `list_cbv_cache` direct CPU descriptor handle caching (eliminating the
///    second `views.cbv_made` HashMap probe on repeat table CBVs).
#[test]
#[ignore = "benchmark"]
fn bench_list_views_and_table_lookups() {
    use std::collections::{HashMap, HashSet};
    use std::hash::BuildHasherDefault;
    use std::time::Instant;

    type FastMap<K, V> = HashMap<K, V, BuildHasherDefault<crate::host::AddressHash>>;
    type FastSet<K> = HashSet<K, BuildHasherDefault<crate::host::AddressHash>>;

    // ---- 1. ListViews L1 + Entry + 5-bucket Ring (8 threads, 100k ops/f) ----
    #[derive(Clone, Copy)]
    #[repr(align(64))]
    struct SimEntry {
        at: u32,
        last_frame: u32,
        placed: bool,
        _pad: [u64; 6],
    }

    const THREADS: usize = 8;
    const FRAMES: usize = 80;
    const HITS_PER_THREAD: usize = 10_000;
    const COLD_PER_THREAD: usize = 2_500;

    // 1A: Baseline (HashMap + double-probe insert + linear 4-frame Vec scan).
    let t_lv_base = Instant::now();
    std::thread::scope(|s| {
        for tid in 0..THREADS {
            s.spawn(move || {
                let mut made: FastMap<u64, u32> = FastMap::with_capacity_and_hasher(32_768, Default::default());
                let mut entries: Vec<Option<SimEntry>> = Vec::with_capacity(32_768);
                let mut free_entries: Vec<u32> = Vec::new();
                let mut placed_keys: Vec<(u64, u32)> = Vec::with_capacity(16_384);
                let mut acc = 0u64;
                // Pre-populate 1,024 static hot keys (e.g. textures/meshes).
                for k in 0..1_024u64 {
                    let key = 0x1000_0000 + ((tid as u64) << 20) + k;
                    let idx = entries.len() as u32;
                    entries.push(Some(SimEntry { at: idx, last_frame: 0, placed: false, _pad: [0; 6] }));
                    made.insert(key, idx);
                }
                for f in 1..=FRAMES as u32 {
                    // Frame rollover linear scan of ALL 4-frame placed_keys.
                    let mut i = 0;
                    while i < placed_keys.len() {
                        let (k, idx) = placed_keys[i];
                        let keep = entries[idx as usize]
                            .as_ref()
                            .is_some_and(|v| v.placed && v.last_frame + 4 >= f);
                        if keep {
                            i += 1;
                        } else {
                            if let Some(rm) = made.remove(&k) {
                                entries[rm as usize] = None;
                                free_entries.push(rm);
                            }
                            placed_keys.swap_remove(i);
                        }
                    }
                    // Cold placed-buffer inserts (miss get_mut -> get -> insert).
                    for c in 0..COLD_PER_THREAD as u64 {
                        let key = 0x8000_0000_0000_0000
                            | ((tid as u64) << 40)
                            | ((f as u64) << 16)
                            | c;
                        if !made.contains_key(&key) {
                            let val = SimEntry { at: c as u32, last_frame: f, placed: true, _pad: [0; 6] };
                            let idx = if let Some(&e) = made.get(&key) {
                                entries[e as usize] = Some(val);
                                e
                            } else {
                                let idx = if let Some(fr) = free_entries.pop() {
                                    entries[fr as usize] = Some(val);
                                    fr
                                } else {
                                    let idx = entries.len() as u32;
                                    entries.push(Some(val));
                                    idx
                                };
                                made.insert(key, idx);
                                idx
                            };
                            placed_keys.push((key, idx));
                            acc = acc.wrapping_add(u64::from(idx));
                        }
                    }
                    // Hot lookups (80% static hot working set of 512 keys, 20% current-frame cold keys).
                    for h in 0..HITS_PER_THREAD as u64 {
                        let key = if (h & 3) != 0 {
                            0x1000_0000 + ((tid as u64) << 20) + ((h * 37) & 511)
                        } else {
                            0x8000_0000_0000_0000
                                | ((tid as u64) << 40)
                                | ((f as u64) << 16)
                                | ((h * 13) % COLD_PER_THREAD as u64)
                        };
                        if let Some(&idx) = made.get(&key)
                            && let Some(e) = entries[idx as usize].as_mut()
                        {
                            e.last_frame = f;
                            acc = acc.wrapping_add(u64::from(e.at));
                        }
                    }
                }
                std::hint::black_box(acc);
            });
        }
    });
    let lv_base_ms = t_lv_base.elapsed().as_secs_f64() * 1000.0 * THREADS as f64 / FRAMES as f64;

    // 1B: Optimized (2048-slot L1 direct-mapped cache + Entry single-probe + 5-bucket ring).
    #[inline]
    fn l1_slot(key: u64) -> usize {
        (key.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 53) as usize
    }
    let t_lv_opt = Instant::now();
    std::thread::scope(|s| {
        for tid in 0..THREADS {
            s.spawn(move || {
                let mut made: FastMap<u64, u32> = FastMap::with_capacity_and_hasher(32_768, Default::default());
                let mut l1 = vec![(0u64, u32::MAX); 2048].into_boxed_slice();
                let mut entries: Vec<Option<SimEntry>> = Vec::with_capacity(32_768);
                let mut free_entries: Vec<u32> = Vec::new();
                let mut ring: [Vec<(u64, u32)>; 5] = std::array::from_fn(|_| Vec::with_capacity(4096));
                let mut acc = 0u64;
                for k in 0..1_024u64 {
                    let key = 0x1000_0000 + ((tid as u64) << 20) + k;
                    let idx = entries.len() as u32;
                    entries.push(Some(SimEntry { at: idx, last_frame: 0, placed: false, _pad: [0; 6] }));
                    made.insert(key, idx);
                    l1[l1_slot(key)] = (key, idx);
                }
                for f in 1..=FRAMES as u32 {
                    // Drain ONLY the single expired bucket `(f + 1) % 5` (5x fewer checks!).
                    let exp_bucket = ((f as usize) + 1) % 5;
                    let mut expired = std::mem::take(&mut ring[exp_bucket]);
                    for (k, idx) in expired.drain(..) {
                        if let Some(v) = entries[idx as usize].as_ref()
                            && v.placed
                        {
                            if v.last_frame + 4 >= f {
                                ring[(v.last_frame as usize) % 5].push((k, idx));
                            } else {
                                if let Some(rm) = made.remove(&k) {
                                    let sl = l1_slot(k);
                                    if l1[sl].0 == k {
                                        l1[sl].1 = u32::MAX;
                                    }
                                    entries[rm as usize] = None;
                                    free_entries.push(rm);
                                }
                            }
                        }
                    }
                    ring[exp_bucket] = expired;
                    let cur_bucket = (f as usize) % 5;
                    // Cold placed-buffer inserts (single-probe Entry + L1 update).
                    for c in 0..COLD_PER_THREAD as u64 {
                        let key = 0x8000_0000_0000_0000
                            | ((tid as u64) << 40)
                            | ((f as u64) << 16)
                            | c;
                        let sl = l1_slot(key);
                        if l1[sl].0 == key && l1[sl].1 != u32::MAX {
                            continue;
                        }
                        let val = SimEntry { at: c as u32, last_frame: f, placed: true, _pad: [0; 6] };
                        let idx = match made.entry(key) {
                            std::collections::hash_map::Entry::Occupied(o) => {
                                let e = *o.get();
                                entries[e as usize] = Some(val);
                                e
                            }
                            std::collections::hash_map::Entry::Vacant(v) => {
                                let idx = if let Some(fr) = free_entries.pop() {
                                    entries[fr as usize] = Some(val);
                                    fr
                                } else {
                                    let idx = entries.len() as u32;
                                    entries.push(Some(val));
                                    idx
                                };
                                v.insert(idx);
                                ring[cur_bucket].push((key, idx));
                                idx
                            }
                        };
                        l1[sl] = (key, idx);
                        acc = acc.wrapping_add(u64::from(idx));
                    }
                    // Hot lookups (L1 direct-mapped hit skips 32k-entry HashMap completely!).
                    for h in 0..HITS_PER_THREAD as u64 {
                        let key = if (h & 3) != 0 {
                            0x1000_0000 + ((tid as u64) << 20) + ((h * 37) & 511)
                        } else {
                            0x8000_0000_0000_0000
                                | ((tid as u64) << 40)
                                | ((f as u64) << 16)
                                | ((h * 13) % COLD_PER_THREAD as u64)
                        };
                        let sl = l1_slot(key);
                        let idx_opt = if l1[sl].0 == key && l1[sl].1 != u32::MAX {
                            Some(l1[sl].1)
                        } else if let Some(&idx) = made.get(&key) {
                            l1[sl] = (key, idx);
                            Some(idx)
                        } else {
                            None
                        };
                        if let Some(idx) = idx_opt
                            && let Some(e) = entries[idx as usize].as_mut()
                        {
                            e.last_frame = f;
                            acc = acc.wrapping_add(u64::from(e.at));
                        }
                    }
                }
                std::hint::black_box(acc);
            });
        }
    });
    let lv_opt_ms = t_lv_opt.elapsed().as_secs_f64() * 1000.0 * THREADS as f64 / FRAMES as f64;
    eprintln!(
        "[bench_list_views] baseline={lv_base_ms:.2} thread-ms/f  opt_l1_ring={lv_opt_ms:.2} thread-ms/f  speedup={:.2}x",
        lv_base_ms / lv_opt_ms
    );

    // ---- 2. Direct Texture L1 Cache (40,000 direct texture lookups/f) ----
    const DIRECT_ITERS: usize = 40_000 * 100;
    let bseen: FastSet<(u64, u64)> = FastSet::with_capacity_and_hasher(512, Default::default());
    let mut seen: FastMap<(u64, u64, u8, usize, u8), bool> = FastMap::with_capacity_and_hasher(512, Default::default());
    let mut tex_l1 = [(0u64, 0u64, 0u64, 0usize, 0u8); 1024];
    for k in 0..256u64 {
        let handle = 0x2000_0000 + k * 32;
        let dkey = 0x5000_0000 + k;
        seen.insert((handle, dkey, 1, 0x999, 0), false);
        let idx = ((handle >> 5).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 54) as usize;
        tex_l1[idx] = (77, handle, dkey, 0x999, 0);
    }
    let t_dir_base = Instant::now();
    let mut acc = 0u64;
    for i in 0..DIRECT_ITERS as u64 {
        let k = (i * 37) & 255;
        let handle = 0x2000_0000 + k * 32;
        let dkey = 0x5000_0000 + k;
        if bseen.contains(&(handle, dkey)) {
            acc += 1;
        } else if let Some(&d) = seen.get(&(handle, dkey, 1, 0x999, 0)) {
            acc += u64::from(d) + 2;
        }
    }
    std::hint::black_box(acc);
    let dir_base_ms = t_dir_base.elapsed().as_secs_f64() * 1000.0 / 100.0;

    let t_dir_opt = Instant::now();
    let mut acc2 = 0u64;
    for i in 0..DIRECT_ITERS as u64 {
        let k = (i * 37) & 255;
        let handle = 0x2000_0000 + k * 32;
        let dkey = 0x5000_0000 + k;
        let idx = ((handle >> 5).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 54) as usize;
        let e = tex_l1[idx];
        if e.0 == 77 && e.1 == handle && e.2 == dkey && e.3 == 0x999 && (e.4 & !1) == 0 {
            acc2 += u64::from(e.4 & 1) + 2;
        } else if let Some(&d) = seen.get(&(handle, dkey, 1, 0x999, 0)) {
            acc2 += u64::from(d) + 2;
        }
    }
    std::hint::black_box(acc2);
    let dir_opt_ms = t_dir_opt.elapsed().as_secs_f64() * 1000.0 / 100.0;
    eprintln!(
        "[bench_direct_tex_l1] baseline={dir_base_ms:.3} thread-ms/f  opt_tex_l1={dir_opt_ms:.3} thread-ms/f  speedup={:.2}x",
        dir_base_ms / dir_opt_ms
    );

    // ---- 3. list_cbv_cache Direct Handle (25,000 repeat CBV hits/f) ----
    const CBV_ITERS: usize = 25_000 * 100;
    let mut list_cbv_old: FastMap<(u64, u32), (u64, usize)> = FastMap::with_capacity_and_hasher(512, Default::default());
    let mut cbv_made: FastMap<(u64, u32), (u32, usize, u64)> = FastMap::with_capacity_and_hasher(4096, Default::default());
    let mut list_cbv_new: FastMap<(u64, u32), (u64, usize, usize, u64, u64)> = FastMap::with_capacity_and_hasher(512, Default::default());
    for k in 0..256u64 {
        let addr = 0x3000_0000 + k * 256;
        let gpu = 0x4000_0000 + k * 256;
        list_cbv_old.insert((addr, 256), (gpu, 0xBEEF));
        cbv_made.insert((gpu, 256), (k as u32, 0xBEEF, 999));
        list_cbv_new.insert((addr, 256), (gpu, 0xBEEF, 0x7000_0000 + (k as usize) * 32, 42, 999));
    }
    let t_cbv_base = Instant::now();
    let mut c1 = 0usize;
    for i in 0..CBV_ITERS as u64 {
        let k = (i * 29) & 255;
        let addr = 0x3000_0000 + k * 256;
        if let Some(&(gpu, res_raw)) = list_cbv_old.get(&(addr, 256))
            && let Some(&(slot, prev_res, pin)) = cbv_made.get(&(gpu, 256))
            && prev_res == res_raw
            && pin == 999
        {
            c1 = c1.wrapping_add(0x7000_0000 + slot as usize * 32);
        }
    }
    std::hint::black_box(c1);
    let cbv_base_ms = t_cbv_base.elapsed().as_secs_f64() * 1000.0 / 100.0;

    let t_cbv_opt = Instant::now();
    let mut c2 = 0usize;
    for i in 0..CBV_ITERS as u64 {
        let k = (i * 29) & 255;
        let addr = 0x3000_0000 + k * 256;
        if let Some(&(_gpu, _res, h_ptr, epoch, pin)) = list_cbv_new.get(&(addr, 256))
            && epoch == 42
            && pin == 999
        {
            c2 = c2.wrapping_add(h_ptr);
        }
    }
    std::hint::black_box(c2);
    let cbv_opt_ms = t_cbv_opt.elapsed().as_secs_f64() * 1000.0 / 100.0;
    eprintln!(
        "[bench_cbv_direct_handle] baseline={cbv_base_ms:.3} thread-ms/f  opt_direct={cbv_opt_ms:.3} thread-ms/f  speedup={:.2}x",
        cbv_base_ms / cbv_opt_ms
    );
}
