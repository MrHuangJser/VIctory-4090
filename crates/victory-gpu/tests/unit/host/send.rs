use super::{
    COPY_TASK_BYTES, PARALLEL_COPY_MIN_BYTES, PARALLEL_COPY_MIN_RUNS, PARALLEL_COPY_SMALL_BYTES,
    pack_copy_tasks, parallel_copy_work,
};

#[test]
fn parallel_copy_threshold_requires_multiple_tasks() {
    assert!(!parallel_copy_work(
        PARALLEL_COPY_MIN_RUNS,
        COPY_TASK_BYTES as u64,
        false
    ));
    assert!(parallel_copy_work(
        PARALLEL_COPY_MIN_RUNS,
        PARALLEL_COPY_SMALL_BYTES,
        false
    ));
    assert!(!parallel_copy_work(
        PARALLEL_COPY_MIN_RUNS - 1,
        PARALLEL_COPY_SMALL_BYTES,
        false
    ));
    assert!(parallel_copy_work(1, PARALLEL_COPY_MIN_BYTES, false));
    assert!(parallel_copy_work(1, 0, true));
}

#[test]
fn pack_copy_tasks_splits_large_and_groups_small() {
    let moves = vec![
        (0x1000, 0x2000, 4096),
        (0x3000, 0x4000, 8192),
        (0x10_0000, 0x20_0000, COPY_TASK_BYTES * 2 + 5000),
        (0x90_0000, 0xa0_0000, 1024),
    ];
    let (pieces, tasks) = pack_copy_tasks(&moves);
    assert!(tasks.len() >= 3);
    let mut covered = 0usize;
    let mut reconstructed = Vec::new();
    for &(lo, hi) in &tasks {
        assert!(lo < hi);
        assert_eq!(lo, covered);
        covered = hi;
        for &p in &pieces[lo..hi] {
            reconstructed.push(p);
        }
    }
    assert_eq!(covered, pieces.len());
    let expected_bytes: usize = moves.iter().map(|m| m.2).sum();
    let actual_bytes: usize = reconstructed.iter().map(|m| m.2).sum();
    assert_eq!(actual_bytes, expected_bytes);
    // Verify contiguous reconstruction of the large split move
    assert_eq!(reconstructed[2], (0x10_0000, 0x20_0000, COPY_TASK_BYTES));
    assert_eq!(reconstructed[3], (0x10_0000 + COPY_TASK_BYTES, 0x20_0000 + COPY_TASK_BYTES, COPY_TASK_BYTES));
    assert_eq!(reconstructed[4], (0x10_0000 + COPY_TASK_BYTES * 2, 0x20_0000 + COPY_TASK_BYTES * 2, 5000));
}

#[test]
fn pack_copy_tasks_handles_empty_exact_and_zero_length() {
    let (pieces, tasks) = pack_copy_tasks(&[]);
    assert!(pieces.is_empty());
    assert!(tasks.is_empty());

    let (pieces, tasks) = pack_copy_tasks(&[(0x1000, 0x2000, 0), (0x3000, 0x4000, 0)]);
    assert!(pieces.is_empty());
    assert!(tasks.is_empty());

    let (pieces, tasks) = pack_copy_tasks(&[
        (0x1000, 0x2000, 0),
        (0x10_0000, 0x20_0000, COPY_TASK_BYTES),
        (0x30_0000, 0x40_0000, 0),
    ]);
    assert_eq!(pieces, vec![(0x10_0000, 0x20_0000, COPY_TASK_BYTES)]);
    assert_eq!(tasks, vec![(0, 1)]);
}

#[test]
fn streaming_wc_copy_matches_bytewise_across_alignments() {
    let src: Vec<u8> = (0..4096usize).map(|i| ((i * 37 + 13) & 0xff) as u8).collect();
    for dst_off in [0usize, 1, 7, 15, 16, 31, 32] {
        for src_off in [0usize, 3, 17] {
            for len in [0usize, 1, 31, 128, 255, 256, 257, 513, 1024, 1537] {
                let mut dst = vec![0xAAu8; dst_off + len + 64];
                // SAFETY: slices are disjoint and within allocated bounds.
                unsafe {
                    copy_to_send(
                        src.as_ptr().add(src_off),
                        dst.as_mut_ptr().add(dst_off),
                        len,
                        true,
                    );
                }
                flush_wc_stores();
                assert!(dst[..dst_off].iter().all(|&b| b == 0xAA));
                assert_eq!(&dst[dst_off..dst_off + len], &src[src_off..src_off + len]);
                assert!(dst[dst_off + len..].iter().all(|&b| b == 0xAA));
            }
        }
    }
}

use super::*;

/// A compiler that drops the embedded root signature must not silently
/// turn submission-owned short uploads into missing writes.
#[test]
#[ignore = "requires a D3D12 adapter and a working helper-shader compiler"]
fn scatter_updates_selected_words_and_keeps_the_rest() {
    let host = host().expect("a real D3D12 host is required");
    let pass = pass(host).expect("the submission-owned scatter shader must be available");
    let initial: [u32; 64] = std::array::from_fn(|i| 0x1234_0000 | i as u32);
    let updates = [(3usize, 0xdead_beefu32), (29, 0x0123_4567), (61, 0x89ab_cdef)];
    let mut expected = initial;
    for &(index, value) in &updates {
        expected[index] = value;
    }
    let (upload, data) = host.upload_buffer(296).expect("upload buffer");
    let output = host.uav_buffer(256).expect("scatter destination");
    let readback = host.read_back_buffer(256).expect("readback buffer");
    let commands = host.new_list().expect("command list");
    // SAFETY: all mappings and copies stay inside their owned buffers.
    // Every resource remains alive until the synchronous submission ends.
    let actual = unsafe {
        data.cast::<u32>().copy_from_nonoverlapping(initial.as_ptr(), initial.len());
        data.add(256).write_bytes(0, 40);
        for (i, &(index, value)) in updates.iter().enumerate() {
            let pair = data.add(272 + i * 8).cast::<u32>();
            pair.write((index * 4) as u32);
            pair.add(1).write(value);
        }
        commands.list.ResourceBarrier(&[transition(
            &output, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST,
        )]);
        commands.list.CopyBufferRegion(&output, 0, &upload, 0, 256);
        commands.list.ResourceBarrier(&[transition(
            &output, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        )]);
        commands.list.SetComputeRootSignature(&pass.root);
        commands.list.SetPipelineState(&pass.pso);
        let constants = [16u32, updates.len() as u32];
        commands.list.SetComputeRoot32BitConstants(0, 2, constants.as_ptr().cast(), 0);
        commands.list.SetComputeRootShaderResourceView(1, upload.GetGPUVirtualAddress() + 256);
        commands.list.SetComputeRootUnorderedAccessView(2, output.GetGPUVirtualAddress());
        commands.list.Dispatch(1, 1, 1);
        commands.list.ResourceBarrier(&[transition(
            &output, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE,
        )]);
        commands.list.CopyBufferRegion(&readback, 0, &output, 0, 256);
        commands.list.Close().expect("close scatter list");
        host.execute_sync_internal(&commands);
        let mut mapped = std::ptr::null_mut();
        readback.Map(0, Some(&D3D12_RANGE { Begin: 0, End: 256 }), Some(&mut mapped))
            .expect("map completed readback");
        let words = *mapped.cast::<[u32; 64]>();
        readback.Unmap(0, Some(&D3D12_RANGE { Begin: 0, End: 0 }));
        host.device.GetDeviceRemovedReason().expect("device remains healthy");
        words
    };
    assert_eq!(actual, expected, "changed words and untouched neighbors");
}

#[test]
#[ignore = "benchmark"]
fn bench_gpu_heap_bw_and_scatter_multi() {
    use windows::Win32::Graphics::Direct3D12::*;
    let host = host().expect("a real D3D12 host is required");
    let freq = unsafe { host.queue.GetTimestampFrequency().expect("ts freq") } as f64;
    let mut qheap: Option<ID3D12QueryHeap> = None;
    unsafe {
        host.device
            .CreateQueryHeap(
                &D3D12_QUERY_HEAP_DESC {
                    Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP,
                    Count: 16,
                    NodeMask: 0,
                },
                &mut qheap,
            )
            .expect("query heap");
    }
    let qheap = qheap.unwrap();
    let qrb = host.read_back_buffer(16 * 8).expect("qrb");

    // --- 1. Heap bandwidth: DEFAULT vs GPU_UPLOAD (ReBAR) vs UPLOAD (Sysmem) ---
    const READ_HLSL: &str = r#"
#define RS "RootConstants(num32BitConstants=2, b0), SRV(t0), UAV(u0)"
cbuffer P : register(b0) { uint mode; uint mask; };
ByteAddressBuffer src : register(t0);
RWByteAddressBuffer dst : register(u0);
[RootSignature(RS)]
[numthreads(256, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    uint4 acc = 0;
    uint base = id.x * 16u;
    if (mode == 0u) {
        [loop]
        for (uint i = 0u; i < 64u; i++) {
            uint off = (base + i * 65536u) & mask;
            acc ^= src.Load4(off);
        }
    } else {
        uint h = id.x * 2654435761u + 0x9e3779b9u;
        [loop]
        for (uint i = 0u; i < 64u; i++) {
            h = h * 1664525u + 1013904223u;
            uint off = (h & mask) & ~15u;
            acc ^= src.Load4(off);
        }
    }
    if (acc.x == 0xdeadbeefu) dst.Store4(0, acc);
}
"#;
    let rcode = crate::hlsl::compile_compute_sm6("heap_bw", READ_HLSL).expect("compile READ_HLSL");
    let (rroot, rpso): (ID3D12RootSignature, ID3D12PipelineState) = unsafe {
        let root: ID3D12RootSignature = host.device.CreateRootSignature(0, &rcode).unwrap();
        let pso: ID3D12PipelineState = host
            .device
            .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                CS: D3D12_SHADER_BYTECODE {
                    pShaderBytecode: rcode.as_ptr().cast(),
                    BytecodeLength: rcode.len(),
                },
                ..Default::default()
            })
            .unwrap();
        (root, pso)
    };
    let buf_bytes: u64 = 128 << 20; // 128 MiB (> 72 MiB L2 on RTX 4090 D)
    let mask_u32 = (buf_bytes as u32) - 1;
    let def_buf = host.uav_buffer_local(buf_bytes).expect("DEFAULT 128M");
    let (bar_buf, bar_ptr) = host.mapped_card_buffer_local(buf_bytes, false).expect("GPU_UPLOAD 128M");
    let (up_buf, up_ptr) = host.upload_buffer(buf_bytes).expect("UPLOAD 128M");
    // --- 0. CPU scattered 4-byte volatile writes (SLOT_STRIDES pattern): UPLOAD vs GPU_UPLOAD BAR ---
    let n_writes = 50_000usize;
    let slot_mask = (1usize << 20) - 1; // 4 MiB span
    for &(label, ptr) in &[("UPLOAD_SYSMEM", up_ptr), ("GPU_UPLOAD_BAR", bar_ptr)] {
        let mut samples = Vec::new();
        for iter in 0..10 {
            let t0 = std::time::Instant::now();
            let mut idx = 0x1234_5678usize;
            for k in 0..n_writes {
                idx = idx.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let off = (idx >> 8) & slot_mask;
                // SAFETY: `off < 1M`, buffer is 128 MiB mapped.
                unsafe { ptr.cast::<u32>().add(off).write_volatile(k as u32) };
            }
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            if iter >= 2 {
                samples.push(ms);
            }
        }
        samples.sort_by(|a, b| a.total_cmp(b));
        println!("CPU_SCATTER_50K_U32 {label:<16} median={:.3} ms ({:.1} ns/write)", samples[samples.len() / 2], samples[samples.len() / 2] * 1e6 / n_writes as f64);
    }
    let sink_buf = host.uav_buffer_local(256).expect("sink");
    let cmd = host.new_list().expect("cmd");
    let groups = 1024u32; // 1024*256*64*16B = 256 MiB read per dispatch
    let bytes_read = f64::from(groups) * 256.0 * 64.0 * 16.0;
    let bufs: [(&str, &ID3D12Resource); 3] = [
        ("DEFAULT_VRAM", &def_buf),
        ("GPU_UPLOAD_BAR", &bar_buf),
        ("UPLOAD_SYSMEM", &up_buf),
    ];
    for (mode, mname) in [(0u32, "SEQ_256MB"), (1u32, "RAND_256MB")] {
        for &(label, buf) in &bufs {
            let mut times_ms = Vec::new();
            for iter in 0..8 {
                let guard = cmd.allocator.lock().unwrap();
                let alloc = &guard.0;
                let list = &cmd.list;
                unsafe {
                    if iter > 0 || mode > 0 || label != "DEFAULT_VRAM" {
                        alloc.Reset().unwrap();
                        list.Reset(alloc, None).unwrap();
                    }
                    list.SetComputeRootSignature(&rroot);
                    list.SetPipelineState(&rpso);
                    let c = [mode, mask_u32];
                    list.SetComputeRoot32BitConstants(0, 2, c.as_ptr().cast(), 0);
                    list.SetComputeRootShaderResourceView(1, buf.GetGPUVirtualAddress());
                    list.SetComputeRootUnorderedAccessView(2, sink_buf.GetGPUVirtualAddress());
                    list.EndQuery(&qheap, D3D12_QUERY_TYPE_TIMESTAMP, 0);
                    list.Dispatch(groups, 1, 1);
                    list.EndQuery(&qheap, D3D12_QUERY_TYPE_TIMESTAMP, 1);
                    list.ResolveQueryData(&qheap, D3D12_QUERY_TYPE_TIMESTAMP, 0, 2, &qrb, 0);
                    list.Close().unwrap();
                }
                host.execute_sync_internal(&cmd);
                let mut ptr = std::ptr::null_mut();
                let ticks: [u64; 2] = unsafe {
                    qrb.Map(0, Some(&D3D12_RANGE { Begin: 0, End: 16 }), Some(&mut ptr)).unwrap();
                    let t = *ptr.cast::<[u64; 2]>();
                    qrb.Unmap(0, Some(&D3D12_RANGE { Begin: 0, End: 0 }));
                    t
                };
                if iter >= 2 {
                    times_ms.push((ticks[1].saturating_sub(ticks[0]) as f64) * 1000.0 / freq);
                }
            }
            times_ms.sort_by(|a, b| a.total_cmp(b));
            let med = times_ms[times_ms.len() / 2];
            let gbs = (bytes_read / (1u64 << 30) as f64) / (med / 1000.0);
            println!("HEAP_BW {mname:<10} {label:<16} median={med:.3} ms  bw={gbs:.1} GB/s");
        }
    }

    // --- 2. SCATTER single-buffer (24 shadows) vs SCATTER_MULTI_SM6 (12 slots) ---
    const SCATTER_MULTI_HLSL: &str = r#"
#define RS "RootConstants(num32BitConstants=2, b0), SRV(t0), UAV(u0), UAV(u1), UAV(u2), UAV(u3), UAV(u4), UAV(u5), UAV(u6), UAV(u7), UAV(u8), UAV(u9), UAV(u10), UAV(u11)"
cbuffer Part : register(b0) { uint at; uint count; };
ByteAddressBuffer pairs : register(t0);
RWByteAddressBuffer dst0 : register(u0);
RWByteAddressBuffer dst1 : register(u1);
RWByteAddressBuffer dst2 : register(u2);
RWByteAddressBuffer dst3 : register(u3);
RWByteAddressBuffer dst4 : register(u4);
RWByteAddressBuffer dst5 : register(u5);
RWByteAddressBuffer dst6 : register(u6);
RWByteAddressBuffer dst7 : register(u7);
RWByteAddressBuffer dst8 : register(u8);
RWByteAddressBuffer dst9 : register(u9);
RWByteAddressBuffer dst10 : register(u10);
RWByteAddressBuffer dst11 : register(u11);
[RootSignature(RS)]
[numthreads(256, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    if (id.x >= count) return;
    uint2 p = pairs.Load2(at + id.x * 8u);
    uint real_off = p.x & 0x0FFFFFFFu;
    uint real_slot = p.x >> 28u;
    switch (real_slot) {
        case 0u: dst0.Store(real_off, p.y); break;
        case 1u: dst1.Store(real_off, p.y); break;
        case 2u: dst2.Store(real_off, p.y); break;
        case 3u: dst3.Store(real_off, p.y); break;
        case 4u: dst4.Store(real_off, p.y); break;
        case 5u: dst5.Store(real_off, p.y); break;
        case 6u: dst6.Store(real_off, p.y); break;
        case 7u: dst7.Store(real_off, p.y); break;
        case 8u: dst8.Store(real_off, p.y); break;
        case 9u: dst9.Store(real_off, p.y); break;
        case 10u: dst10.Store(real_off, p.y); break;
        default: dst11.Store(real_off, p.y); break;
    }
}
"#;
    let single = pass(host).expect("single scatter");
    let mcode = crate::hlsl::compile_compute_sm6("scatter_multi", SCATTER_MULTI_HLSL).expect("compile multi scatter");
    let (mroot, mpso): (ID3D12RootSignature, ID3D12PipelineState) = unsafe {
        let root: ID3D12RootSignature = host.device.CreateRootSignature(0, &mcode).unwrap();
        let pso: ID3D12PipelineState = host
            .device
            .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                CS: D3D12_SHADER_BYTECODE {
                    pShaderBytecode: mcode.as_ptr().cast(),
                    BytecodeLength: mcode.len(),
                },
                ..Default::default()
            })
            .unwrap();
        (root, pso)
    };
    let n_shadows = 24usize;
    let words_per_shadow = 32u32; // ~768 words across 24 shadows x 29 lists/f = ~22k words/f
    let dsts: Vec<ID3D12Resource> = (0..n_shadows)
        .map(|_| host.uav_buffer_local(65536).unwrap())
        .collect();
    let (pairs_single, ps_ptr) = host.mapped_card_buffer_local(1 << 20, false).unwrap();
    let (pairs_multi, pm_ptr) = host.mapped_card_buffer_local(1 << 20, false).unwrap();
    unsafe {
        let ps = ps_ptr.cast::<[u32; 2]>();
        let pm = pm_ptr.cast::<[u32; 2]>();
        for s in 0..n_shadows {
            for w in 0..words_per_shadow {
                let idx = s * words_per_shadow as usize + w as usize;
                let slot = (s % 12) as u32;
                ps.add(idx).write([w * 4, 0x1234_0000 | w]);
                pm.add(idx).write([(slot << 28) | (w * 4), 0x1234_0000 | w]);
            }
        }
    }
    for (multi, label) in [(false, "SCATTER_SINGLE_24x29"), (true, "SCATTER_MULTI_24x29")] {
        let mut times_ms = Vec::new();
        for iter in 0..10 {
            let guard = cmd.allocator.lock().unwrap();
            let alloc = &guard.0;
            let list = &cmd.list;
            unsafe {
                alloc.Reset().unwrap();
                list.Reset(alloc, None).unwrap();
                list.EndQuery(&qheap, D3D12_QUERY_TYPE_TIMESTAMP, 0);
                for _sub in 0..29 {
                    if !multi {
                        list.SetComputeRootSignature(&single.root);
                        list.SetPipelineState(&single.pso);
                        list.SetComputeRootShaderResourceView(1, pairs_single.GetGPUVirtualAddress());
                        for (s, dst) in dsts.iter().enumerate() {
                            list.SetComputeRootUnorderedAccessView(2, dst.GetGPUVirtualAddress());
                            let c = [(s as u32 * words_per_shadow) * 8, words_per_shadow];
                            list.SetComputeRoot32BitConstants(0, 2, c.as_ptr().cast(), 0);
                            list.Dispatch(words_per_shadow.div_ceil(256), 1, 1);
                        }
                    } else {
                        list.SetComputeRootSignature(&mroot);
                        list.SetPipelineState(&mpso);
                        list.SetComputeRootShaderResourceView(1, pairs_multi.GetGPUVirtualAddress());
                        for chunk in 0..2 {
                            for s in 0..12 {
                                list.SetComputeRootUnorderedAccessView(
                                    2 + s as u32,
                                    dsts[chunk * 12 + s].GetGPUVirtualAddress(),
                                );
                            }
                            let c = [(chunk as u32 * 12 * words_per_shadow) * 8, 12 * words_per_shadow];
                            list.SetComputeRoot32BitConstants(0, 2, c.as_ptr().cast(), 0);
                            list.Dispatch((12 * words_per_shadow).div_ceil(256), 1, 1);
                        }
                    }
                }
                list.EndQuery(&qheap, D3D12_QUERY_TYPE_TIMESTAMP, 1);
                list.ResolveQueryData(&qheap, D3D12_QUERY_TYPE_TIMESTAMP, 0, 2, &qrb, 0);
                list.Close().unwrap();
            }
            host.execute_sync_internal(&cmd);
            let mut ptr = std::ptr::null_mut();
            let ticks: [u64; 2] = unsafe {
                qrb.Map(0, Some(&D3D12_RANGE { Begin: 0, End: 16 }), Some(&mut ptr)).unwrap();
                let t = *ptr.cast::<[u64; 2]>();
                qrb.Unmap(0, Some(&D3D12_RANGE { Begin: 0, End: 0 }));
                t
            };
            if iter >= 2 {
                times_ms.push((ticks[1].saturating_sub(ticks[0]) as f64) * 1000.0 / freq);
            }
        }
        times_ms.sort_by(|a, b| a.total_cmp(b));
        let med = times_ms[times_ms.len() / 2];
        println!("{label:<24} median={med:.3} ms/frame");
    }
}

#[test]
fn bar_room_allows_up_to_90pct_with_reserve_on_high_vram_gpus() {
    const GIB: u64 = 1 << 30;
    const MIB: u64 = 1 << 20;
    let alloc = 32 * MIB;
    // 21.1 GiB budget (RTX 4090) at 18.8 GiB used (~89.1%, 2.3 GiB free): allowed.
    let budget_4090 = 21 * GIB + 100 * MIB;
    assert!(bar_room_for(Some([budget_4090, 18 * GIB + 800 * MIB, 0, 0]), 64 * MIB, alloc));
    // Over 90% or under 1.5 GiB reserve: refused.
    assert!(!bar_room_for(Some([budget_4090, 19 * GIB + 200 * MIB, 0, 0]), 64 * MIB, alloc));
    // 15 GiB budget (16 GiB GPU) at 13.4 GiB used (1.6 GiB free, < 90%): allowed; at 13.6 GiB (1.4 GiB < 1.5 GiB reserve): refused.
    assert!(bar_room_for(Some([15 * GIB, 13 * GIB + 400 * MIB, 0, 0]), 0, alloc));
    assert!(!bar_room_for(Some([15 * GIB, 13 * GIB + 600 * MIB, 0, 0]), 0, alloc));
    // Smaller (< 14 GiB) GPU keeps 82% cap.
    assert!(bar_room_for(Some([10 * GIB, 8 * GIB, 0, 0]), 0, alloc));
    assert!(!bar_room_for(Some([10 * GIB, 8 * GIB + 300 * MIB, 0, 0]), 0, alloc));
    // Pool cap still enforced regardless of VRAM headroom.
    assert!(!bar_room_for(Some([24 * GIB, 4 * GIB, 0, 0]), BAR_POOL_MOST, alloc));
}

#[test]
fn short_scatter_folds_aligned_runs_up_to_512_bytes() {
    assert_eq!(DEFAULT_SHORT, 512);
    assert!(short_for(0, 256, DEFAULT_SHORT));
    assert!(short_for(4, 384, DEFAULT_SHORT));
    assert!(short_for(128, 512, DEFAULT_SHORT));
    assert!(!short_for(0, 516, DEFAULT_SHORT));
    // Unaligned offset or length must still use CopyBufferRegion.
    assert!(!short_for(2, 128, DEFAULT_SHORT));
    assert!(!short_for(0, 130, DEFAULT_SHORT));
    // Disabling (limit = 0) routes all non-zero runs to CopyBufferRegion.
    assert!(!short_for(0, 4, 0));
}

/// Verifies `SCATTER_MULTI` (`Store4` quads + scalar `Store` tails across 12
/// distinct UAV buffers in a single `Dispatch`) produces 100% bit-exact output.
#[test]
fn scatter_multi_store4_and_scalar_updates_multiple_buffers_bit_exact() {
    let Some(host) = host() else { return };
    let pass = pass(host).expect("scatter pass must compile");
    let (m_root, m_pso) = pass.multi.as_ref().expect("SCATTER_MULTI must compile");

    const N_BUFS: usize = 12;
    const WORDS: usize = 128; // 512 bytes per buffer
    const BYTES: u64 = (WORDS * 4) as u64;

    let mut targets = Vec::with_capacity(N_BUFS);
    let mut readbacks = Vec::with_capacity(N_BUFS);
    let mut expected: Vec<[u32; WORDS]> = Vec::with_capacity(N_BUFS);
    let mut init_bytes: Vec<u32> = Vec::with_capacity(N_BUFS * WORDS);
    for b in 0..N_BUFS {
        targets.push(host.uav_buffer(BYTES).expect("uav target"));
        readbacks.push(host.read_back_buffer(BYTES).expect("readback"));
        let arr: [u32; WORDS] = std::array::from_fn(|i| 0xA000_0000 | ((b as u32) << 16) | i as u32);
        expected.push(arr);
        init_bytes.extend_from_slice(&arr);
    }

    // Build upload buffer holding initial data + quads + pairs + group_table.
    let (init_up, init_ptr) = host.upload_buffer((init_bytes.len() * 4) as u64).expect("init upload");
    // SAFETY: `init_ptr` has room for `init_bytes`.
    unsafe {
        std::ptr::copy_nonoverlapping(init_bytes.as_ptr().cast::<u8>(), init_ptr, init_bytes.len() * 4);
    }

    let (mem_buf, mem_ptr) = host.upload_buffer(64 << 10).expect("scatter mem");
    let mut cursor = 0usize;
    let mut groups: Vec<[u32; 2]> = Vec::new();
    for (b, exp) in expected.iter_mut().enumerate() {
        // 3 Store4 quads at varied 4-byte-aligned offsets (including non-16B-aligned!)
        let q_off = cursor;
        let q_starts = [4usize, 36usize, 80usize];
        for &w_idx in &q_starts {
            let v = [
                0x1100_0000 | ((b as u32) << 12) | (w_idx as u32),
                0x2200_0000 | ((b as u32) << 12) | (w_idx as u32 + 1),
                0x3300_0000 | ((b as u32) << 12) | (w_idx as u32 + 2),
                0x4400_0000 | ((b as u32) << 12) | (w_idx as u32 + 3),
            ];
            exp[w_idx..w_idx + 4].copy_from_slice(&v);
            let rec: [u32; 5] = [(w_idx * 4) as u32, v[0], v[1], v[2], v[3]];
            // SAFETY: within 64 KiB `mem_ptr`.
            unsafe {
                std::ptr::copy_nonoverlapping(rec.as_ptr().cast::<u8>(), mem_ptr.add(cursor), 20);
            }
            cursor += 20;
        }
        groups.push([q_off as u32, (3u32 << 6) | (1 << 5) | (b as u32)]);
        cursor = cursor.next_multiple_of(16);

        // 2 scalar Store words at disjoint offsets.
        let p_off = cursor;
        for &w_idx in &[1usize, 127usize] {
            let val = 0xDEAD_0000 | ((b as u32) << 8) | (w_idx as u32);
            exp[w_idx] = val;
            let rec: [u32; 2] = [(w_idx * 4) as u32, val];
            // SAFETY: within 64 KiB `mem_ptr`.
            unsafe {
                std::ptr::copy_nonoverlapping(rec.as_ptr().cast::<u8>(), mem_ptr.add(cursor), 8);
            }
            cursor += 8;
        }
        groups.push([p_off as u32, (2u32 << 6) | (b as u32)]);
        cursor = cursor.next_multiple_of(16);
    }
    let table_off = cursor as u32;
    // SAFETY: within 64 KiB `mem_ptr`.
    unsafe {
        std::ptr::copy_nonoverlapping(groups.as_ptr().cast::<u8>(), mem_ptr.add(cursor), groups.len() * 8);
    }

    let cmd = host.new_list().expect("cmd list");
    // SAFETY: valid D3D12 buffers and transitions, executed synchronously.
    unsafe {
        let l = &cmd.list;
        for (b, tgt) in targets.iter().enumerate() {
            l.CopyBufferRegion(tgt, 0, &init_up, (b * WORDS * 4) as u64, BYTES);
        }
        let to_uav: Vec<_> = targets
            .iter()
            .map(|t| transition(t, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_UNORDERED_ACCESS))
            .collect();
        l.ResourceBarrier(&to_uav);

        l.SetComputeRootSignature(m_root);
        l.SetPipelineState(m_pso);
        l.SetComputeRootShaderResourceView(1, mem_buf.GetGPUVirtualAddress());
        let pad = targets[0].GetGPUVirtualAddress();
        for s in 0..SCATTER_MULTI_SLOTS {
            let gpu = targets.get(s).map_or(pad, |t| t.GetGPUVirtualAddress());
            l.SetComputeRootUnorderedAccessView(2 + s as u32, gpu);
        }
        l.SetComputeRoot32BitConstants(0, 1, (&table_off as *const u32).cast(), 0);
        l.Dispatch(groups.len() as u32, 1, 1);

        let to_src: Vec<_> = targets
            .iter()
            .map(|t| transition(t, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE))
            .collect();
        l.ResourceBarrier(&to_src);
        for (tgt, rb) in targets.iter().zip(&readbacks) {
            l.CopyBufferRegion(rb, 0, tgt, 0, BYTES);
        }
        l.Close().expect("close");
    }
    host.execute_sync_internal(&cmd);

    for (b, (rb, exp)) in readbacks.iter().zip(&expected).enumerate() {
        let mut ptr = std::ptr::null_mut();
        // SAFETY: GPU finished copying into `rb`.
        let actual: [u32; WORDS] = unsafe {
            rb.Map(0, Some(&D3D12_RANGE { Begin: 0, End: BYTES as usize }), Some(&mut ptr))
                .expect("map rb");
            let mut out = [0u32; WORDS];
            std::ptr::copy_nonoverlapping(ptr.cast::<u32>(), out.as_mut_ptr(), WORDS);
            rb.Unmap(0, Some(&D3D12_RANGE { Begin: 0, End: 0 }));
            out
        };
        assert_eq!(actual, *exp, "SCATTER_MULTI mismatch on buffer slot {b}");
    }
}

/// Real-GPU `--release` A/B pre-screen measuring RTX GPU timestamp duration of
/// legacy per-shadow scalar `SCATTER` (`80` dispatches/frame, `64,000` words)
/// vs batched `SCATTER_MULTI` (`Store4` quads + 28-slot `Dispatch`, `5` dispatches/frame).
///
/// Run: `cargo test --release -p victory-gpu --lib perf_screen_scatter_multi_gpu -- --ignored --nocapture --test-threads=1`
#[test]
#[ignore = "perf-screen"]
fn perf_screen_scatter_multi_gpu() {
    let Some(host) = host() else { return };
    let pass = pass(host).expect("scatter pass");
    let (m_root, m_pso) = pass.multi.as_ref().expect("SCATTER_MULTI pass");

    // 5 submissions x 16 shadows = 80 per-shadow scalar dispatches/frame,
    // 800 words/shadow = 64,000 words/frame (matches 12668.log: 85 dispatches, 65k words).
    const SUBS: usize = 5;
    const SHADOWS: usize = 16;
    const WORDS_PER_SHADOW: usize = 800; // 200 Store4 quads
    const BUF_BYTES: u64 = 64 << 10;
    const WARMUP: usize = 5;
    const SAMPLES: usize = 25;

    let targets: Vec<_> = (0..SHADOWS)
        .map(|_| host.uav_buffer(BUF_BYTES).expect("uav"))
        .collect();

    // Legacy scalar pair buffer: 16 * 800 * 8 = 102,400 bytes.
    let (scalar_mem, scalar_ptr) = host.upload_buffer(256 << 10).expect("scalar mem");
    for s in 0..SHADOWS {
        for w in 0..WORDS_PER_SHADOW {
            let rec: [u32; 2] = [(w * 4) as u32, (s as u32) ^ (w as u32)];
            // SAFETY: within 256 KiB.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    rec.as_ptr().cast::<u8>(),
                    scalar_ptr.add((s * WORDS_PER_SHADOW + w) * 8),
                    8,
                );
            }
        }
    }

    // Multi Store4 buffer: 16 * 200 * 20 = 64,000 bytes + 16 * 8 = 128 bytes table.
    let (multi_mem, multi_ptr) = host.upload_buffer(256 << 10).expect("multi mem");
    let mut groups: Vec<[u32; 2]> = Vec::with_capacity(SHADOWS);
    for s in 0..SHADOWS {
        let base_off = s * (WORDS_PER_SHADOW / 4) * 20;
        for q in 0..(WORDS_PER_SHADOW / 4) {
            let w = q * 4;
            let rec: [u32; 5] = [
                (w * 4) as u32,
                (s as u32) ^ (w as u32),
                (s as u32) ^ (w as u32 + 1),
                (s as u32) ^ (w as u32 + 2),
                (s as u32) ^ (w as u32 + 3),
            ];
            // SAFETY: within 256 KiB.
            unsafe {
                std::ptr::copy_nonoverlapping(rec.as_ptr().cast::<u8>(), multi_ptr.add(base_off + q * 20), 20);
            }
        }
        groups.push([base_off as u32, ((WORDS_PER_SHADOW as u32 / 4) << 6) | (1 << 5) | (s as u32)]);
    }
    let table_off = (SHADOWS * (WORDS_PER_SHADOW / 4) * 20).next_multiple_of(16) as u32;
    // SAFETY: within 256 KiB.
    unsafe {
        std::ptr::copy_nonoverlapping(
            groups.as_ptr().cast::<u8>(),
            multi_ptr.add(table_off as usize),
            groups.len() * 8,
        );
    }

    let mut qheap: Option<ID3D12QueryHeap> = None;
    // SAFETY: valid query heap creation.
    unsafe {
        host.device
            .CreateQueryHeap(
                &D3D12_QUERY_HEAP_DESC {
                    Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP,
                    Count: 2,
                    NodeMask: 0,
                },
                &mut qheap,
            )
            .expect("query heap");
    }
    let qheap = qheap.unwrap();
    let qrb = host.read_back_buffer(16).expect("qrb");
    // SAFETY: valid queue frequency query.
    let freq = unsafe { host.queue.GetTimestampFrequency().expect("freq") } as f64;

    let mut base_us = Vec::with_capacity(SAMPLES);
    let mut cand_us = Vec::with_capacity(SAMPLES);
    let pad = unsafe { targets[0].GetGPUVirtualAddress() };

    for (is_multi, out_vec) in [(false, &mut base_us), (true, &mut cand_us)] {
        for iter in 0..(WARMUP + SAMPLES) {
            let cmd = host.new_list().expect("cmd");
            // SAFETY: valid dispatches and timestamp queries.
            unsafe {
                let l = &cmd.list;
                l.EndQuery(&qheap, D3D12_QUERY_TYPE_TIMESTAMP, 0);
                for _ in 0..SUBS {
                    if is_multi {
                        l.SetComputeRootSignature(m_root);
                        l.SetPipelineState(m_pso);
                        l.SetComputeRootShaderResourceView(1, multi_mem.GetGPUVirtualAddress());
                        for s in 0..SCATTER_MULTI_SLOTS {
                            let gpu = targets.get(s).map_or(pad, |t| t.GetGPUVirtualAddress());
                            l.SetComputeRootUnorderedAccessView(2 + s as u32, gpu);
                        }
                        l.SetComputeRoot32BitConstants(0, 1, (&table_off as *const u32).cast(), 0);
                        l.Dispatch(groups.len() as u32, 1, 1);
                    } else {
                        l.SetComputeRootSignature(&pass.root);
                        l.SetPipelineState(&pass.pso);
                        l.SetComputeRootShaderResourceView(1, scalar_mem.GetGPUVirtualAddress());
                        for (s, tgt) in targets.iter().enumerate() {
                            l.SetComputeRootUnorderedAccessView(2, tgt.GetGPUVirtualAddress());
                            let c = [(s * WORDS_PER_SHADOW * 8) as u32, WORDS_PER_SHADOW as u32];
                            l.SetComputeRoot32BitConstants(0, 2, c.as_ptr().cast(), 0);
                            l.Dispatch((WORDS_PER_SHADOW as u32).div_ceil(256), 1, 1);
                        }
                    }
                }
                l.EndQuery(&qheap, D3D12_QUERY_TYPE_TIMESTAMP, 1);
                l.ResolveQueryData(&qheap, D3D12_QUERY_TYPE_TIMESTAMP, 0, 2, &qrb, 0);
                l.Close().expect("close");
            }
            host.execute_sync_internal(&cmd);
            let mut ptr = std::ptr::null_mut();
            // SAFETY: GPU finished writing timestamps.
            let ticks: [u64; 2] = unsafe {
                qrb.Map(0, Some(&D3D12_RANGE { Begin: 0, End: 16 }), Some(&mut ptr)).unwrap();
                let t = *ptr.cast::<[u64; 2]>();
                qrb.Unmap(0, Some(&D3D12_RANGE { Begin: 0, End: 0 }));
                t
            };
            if iter >= WARMUP {
                out_vec.push((ticks[1].saturating_sub(ticks[0]) as f64) * 1e6 / freq);
            }
        }
    }
    let stats = |v: &mut Vec<f64>| -> (f64, f64, f64) {
        v.sort_by(|a, b| a.total_cmp(b));
        (v[v.len() / 2], v[(v.len() * 95) / 100], v[(v.len() * 3) / 4] - v[v.len() / 4])
    };
    let (b_med, b_p95, b_iqr) = stats(&mut base_us);
    let (c_med, c_p95, c_iqr) = stats(&mut cand_us);
    eprintln!(
        "perf_screen_scatter_multi_gpu (80 -> 5 dispatches, 64k words): baseline(scalar) med={b_med:.1} us p95={b_p95:.1} us iqr={b_iqr:.1} us | candidate(SCATTER_MULTI+Store4) med={c_med:.1} us p95={c_p95:.1} us iqr={c_iqr:.1} us | speedup={:.2}x",
        b_med / c_med.max(1e-9),
    );
}

#[test]
fn spare_bar_pick_index_and_trim_floors_protect_warm_pools() {
    let sizes = [1u64 << 20, 32 << 20, 16 << 20];
    // 2 MiB request (max_reuse = 8 MiB): when `can_alloc_bar = true`, must NOT pick 16/32 MiB.
    assert_eq!(spare_bar_pick_index_by(&sizes, |&s| s, 2 << 20, 8 << 20, true), None);
    // When `!can_alloc_bar` (VRAM >= 90% or pool cap), falls back to smallest `>= size` (16 MiB @ idx 2).
    assert_eq!(spare_bar_pick_index_by(&sizes, |&s| s, 2 << 20, 8 << 20, false), Some(2));
    // Exact/bounded fit still wins regardless of `can_alloc_bar`.
    assert_eq!(spare_bar_pick_index_by(&sizes, |&s| s, 12 << 20, 64 << 20, true), Some(2));
    assert_eq!(spare_bar_pick_index_by(&sizes, |&s| s, 20 << 20, 64 << 20, true), Some(1));
    assert_eq!(spare_bar_pick_index_by(&sizes, |&s| s, 64 << 20, 256 << 20, false), None);

    // Host-RAM `critical_commit()` keeps warm SysRAM floor (32 MiB on >=24 GiB, 16 MiB on small)
    // and NEVER wipes discrete-VRAM `SPARE_BAR` while VRAM has room (`room_lately = true`).
    assert_eq!(trim_floors(true, false, 192 << 20, false, true), (32 << 20, None));
    assert_eq!(trim_floors(true, false, 192 << 20, true, true), (16 << 20, None));
    // Under VRAM pressure (`room_lately = false`), `SPARE_BAR` trims down to a 64 MiB warm floor.
    assert_eq!(trim_floors(true, false, 192 << 20, false, false), (32 << 20, Some(64 << 20)));
    assert_eq!(trim_floors(false, false, 192 << 20, false, true), (64 << 20, None));
    assert_eq!(trim_floors(false, true, 192 << 20, false, true), (192 << 20, None));

    // When `floor > 0`, never evict the last resident warm buffer down to 0
    // (e.g. `[32, 16]` vs `16 MiB` keeps `[32]`; `[128]` vs `64 MiB` keeps `[128]`).
    assert!(should_evict_spare(48 << 20, 16 << 20, 2));
    assert!(!should_evict_spare(32 << 20, 16 << 20, 1));
    assert!(!should_evict_spare(128 << 20, 64 << 20, 1));
    assert!(should_evict_spare(32 << 20, 0, 1));
    assert!(!should_evict_spare(0, 0, 0));
}
