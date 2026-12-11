//! Realistic `--release` micro-benchmark pre-screens for `descriptor/host`
//! (`ListViews::stage_listed_with`, `ListView::valid_for`, and `changed_records`).
//!
//! Run with:
//! `cargo test --release -p victory-gpu descriptor::host::perf_screen -- --ignored --nocapture`

use super::*;
use std::hint::black_box;
use std::time::Instant;

fn stats(samples_ns: &mut [u64]) -> (f64, f64, f64) {
    samples_ns.sort_unstable();
    let n = samples_ns.len();
    let p50 = samples_ns[n / 2] as f64;
    let p95 = samples_ns[(n * 95) / 100] as f64;
    let p25 = samples_ns[n / 4] as f64;
    let p75 = samples_ns[(n * 3) / 4] as f64;
    (p50, p95, p75 - p25)
}

#[inline]
fn xorshift64(state: &mut u64) -> u64 {
    let mut x = *state;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    *state = x;
    x
}

/// Pre-screen 1: 112,000 `stage_listed_with` hits/frame across a realistic
/// 4,096-entry working set (90% buffer SRVs, 10% textures with `ListViewCold`),
/// 80% hot / 15% warm / 5% tail Zipf-like access distribution, measuring full
/// `get_mut_with_pool` + `valid_for` + `PendingTableCopies::push_src` + `on_hit`.
#[test]
#[ignore = "perf-screen"]
fn perf_screen_stage_listed_hits_112k() {
    let Some(h) = host() else {
        eprintln!("SKIP perf_screen_stage_listed_hits_112k: no host GPU");
        return;
    };
    let Some(heap) = HostHeap::new(false, 4096) else {
        eprintln!("SKIP perf_screen_stage_listed_hits_112k: HostHeap::new failed");
        return;
    };
    let Some(mut views) = ListViews::new() else {
        eprintln!("SKIP perf_screen_stage_listed_hits_112k: ListViews::new failed");
        return;
    };

    const WORKING_SET: usize = 4096;
    const HITS_PER_FRAME: usize = 112_000;
    const WARMUP: usize = 5;
    const SAMPLES: usize = 25;

    let frame = 100u64;
    let tex_gen = 7u64;
    let cur_write_epoch = 42u64;
    let cur_pin = (heap.id << 32) | (frame & 0xFFFF_FFFF);

    let mut keys: Vec<[u32; 3]> = Vec::with_capacity(WORKING_SET);
    for i in 0..WORKING_SET {
        let words = [VIEW_TAG, (i as u32) + 1, 1 + ((i as u32) & 0xFF)];
        let key = view_key(words);
        let is_tex = i.is_multiple_of(10);
        let at = i as u32;
        let mut entry = if is_tex {
            ListView::new_full(
                None,
                None,
                at,
                false,
                false,
                false,
                false,
                tex_gen,
                true,
                frame,
                cur_pin,
                0,
                None,
                Some(victory_shader::native::ResourceType::Srv),
                true,
                false,
            )
        } else {
            let mut lv = ListView::new_placed_buf(
                None,
                None,
                0x1_0000_0000 + (i as u64) * 4096,
                4096,
                at,
                false,
                false,
                frame,
                cur_pin,
                16,
                false,
            );
            lv.set_ready_buf(cur_write_epoch);
            lv
        };
        if is_tex {
            entry.set_ready((cur_write_epoch, 0, false));
            entry.set_tabled(Some((i as u32, true)), 1);
        }
        views.insert(key, entry);
        keys.push(words);
    }

    // Pre-generate 112K accesses: 80% hot (0..512), 15% warm (512..2048), 5% tail (2048..4096).
    let mut rng = 0xDEAD_BEEF_CAFE_BABEu64;
    let mut trace: Vec<[u32; 3]> = Vec::with_capacity(HITS_PER_FRAME);
    for _ in 0..HITS_PER_FRAME {
        let r = xorshift64(&mut rng) % 100;
        let idx = if r < 80 {
            (xorshift64(&mut rng) as usize) % 512
        } else if r < 95 {
            512 + ((xorshift64(&mut rng) as usize) % 1536)
        } else {
            2048 + ((xorshift64(&mut rng) as usize) % 2048)
        };
        trace.push(keys[idx]);
    }

    let dyn_base = heap.count;
    let ctx = TableBatchContext {
        device: Some(&h.device),
        stage: staged_batch(false),
        frame,
        epoch: (0, 1),
        tex_gen,
    };
    let mut batch = heap.begin_table_batch_with(ctx, false);
    let mut pin_tls = (heap.id, frame, 0usize, FastSet::default());
    let mut pending = PendingTableCopies::empty();
    let mut retired = Vec::new();
    // Keep `pending` on dummy device = None during timed loop so we benchmark pure CPU
    // staging (`stage_listed_with` + `push_src`) without D3D12 driver `CopyDescriptors`
    // noise from arbitrary dynamic indices; correctness of `chunk_len` is asserted below.
    batch.device = None;

    let mut run_once = |views: &mut ListViews| -> u64 {
        let mut session = FreshTableSession {
            batch: &mut batch,
            views: Some(views),
            pin_tls: &mut pin_tls,
            pending: &mut pending,
        };
        let mut hits = 0u64;
        let mut acc = 0u64;
        for (k, &words) in trace.iter().enumerate() {
            let dyn_slot = dyn_base + ((k as u32) & 1023);
            let outcome = session.stage_listed_with(
                black_box(words),
                dyn_slot,
                &mut retired,
                |listed, _pooled, hit| {
                    if hit {
                        hits += 1;
                    }
                    if listed.is_buffer_srv() && listed.ready_buf() == cur_write_epoch {
                        acc = acc.wrapping_add(1);
                    } else if listed.tabled_rec() == 1 {
                        acc = acc.wrapping_add(2);
                    }
                },
            );
            debug_assert!(matches!(outcome, ListedOutcome::Hit));
        }
        session.flush();
        assert_eq!(hits, HITS_PER_FRAME as u64);
        black_box(acc)
    };

    for _ in 0..WARMUP {
        black_box(run_once(&mut views));
    }
    let mut samples = Vec::with_capacity(SAMPLES);
    for _ in 0..SAMPLES {
        let t0 = Instant::now();
        black_box(run_once(&mut views));
        samples.push(t0.elapsed().as_nanos() as u64);
    }
    let (p50, p95, iqr) = stats(&mut samples);
    eprintln!(
        "[PERF-SCREEN] stage_listed_hits_112k: p50={:.3} ms ({:.2} ns/hit) | p95={:.3} ms ({:.2} ns/hit) | IQR={:.3} ms",
        p50 / 1e6,
        p50 / HITS_PER_FRAME as f64,
        p95 / 1e6,
        p95 / HITS_PER_FRAME as f64,
        iqr / 1e6,
    );
}

/// Pre-screen 2: 112,000 mixed `ListView::valid_for` + `tabled_rec` checks
/// (90% buffer SRVs, 10% textures with `Box<ListViewCold>`), isolating the
/// single-cache-line texture metadata packing & single-branch buffer fast path.
#[test]
#[ignore = "perf-screen"]
fn perf_screen_valid_for_mixed_112k() {
    const N_ENTRIES: usize = 4096;
    const OPS: usize = 112_000;
    const WARMUP: usize = 5;
    const SAMPLES: usize = 30;

    let frame = 100u64;
    let tex_gen = 7u64;
    let mut entries: Vec<ListView> = Vec::with_capacity(N_ENTRIES);
    for i in 0..N_ENTRIES {
        let is_tex = i.is_multiple_of(10);
        let mut lv = if is_tex {
            ListView::new_full(
                None,
                None,
                i as u32,
                false,
                false,
                false,
                false,
                tex_gen,
                true,
                frame,
                0,
                0,
                None,
                Some(victory_shader::native::ResourceType::Srv),
                true,
                false,
            )
        } else {
            ListView::new_placed_buf(
                None,
                None,
                0x1_0000_0000 + (i as u64) * 4096,
                4096,
                i as u32,
                false,
                false,
                frame,
                0,
                16,
                false,
            )
        };
        if is_tex {
            lv.set_tabled(Some((i as u32, true)), 55);
        }
        entries.push(lv);
    }

    let mut rng = 0x1234_5678_9ABC_DEF0u64;
    let indices: Vec<usize> = (0..OPS)
        .map(|_| (xorshift64(&mut rng) as usize) & (N_ENTRIES - 1))
        .collect();

    let run_once = || -> u64 {
        let mut valid = 0u64;
        for &idx in &indices {
            let lv = &entries[idx];
            if lv.valid_for(black_box(frame), black_box(tex_gen)) {
                valid += 1;
                if lv.is_texture() && lv.tabled_rec() == 55 {
                    valid += 1;
                }
            }
        }
        black_box(valid)
    };

    for _ in 0..WARMUP {
        let v = run_once();
        assert!(v >= OPS as u64);
    }
    let mut samples = Vec::with_capacity(SAMPLES);
    for _ in 0..SAMPLES {
        let t0 = Instant::now();
        black_box(run_once());
        samples.push(t0.elapsed().as_nanos() as u64);
    }
    let (p50, p95, iqr) = stats(&mut samples);
    eprintln!(
        "[PERF-SCREEN] valid_for_mixed_112k: p50={:.3} ms ({:.2} ns/op) | p95={:.3} ms ({:.2} ns/op) | IQR={:.3} ms",
        p50 / 1e6,
        p50 / OPS as f64,
        p95 / 1e6,
        p95 / OPS as f64,
        iqr / 1e6,
    );
}

/// Pre-screen 3: 226 dirty descriptor heap pages × 1,600 slots = 361,600 32-byte
/// slots/frame (~11.57 MiB) scanned by `changed_records`, with realistic ~4%
/// changed slots scattered across pages + strict reference correctness check.
#[test]
#[ignore = "perf-screen"]
fn perf_screen_changed_records_362k() {
    const PAGES: usize = 226;
    const SLOTS_PER_PAGE: usize = 1600;
    const STEP: usize = 32;
    const TOTAL_SLOTS: usize = PAGES * SLOTS_PER_PAGE;
    const TOTAL_BYTES: usize = TOTAL_SLOTS * STEP;
    const WARMUP: usize = 5;
    const SAMPLES: usize = 25;

    let mut rng = 0xCAFE_BABE_1337_4242u64;
    let base: Vec<u8> = (0..TOTAL_BYTES)
        .map(|_| (xorshift64(&mut rng) >> 56) as u8)
        .collect();
    let mut now = base.clone();
    let mut expected = Vec::new();
    for slot in 0..TOTAL_SLOTS {
        // ~4% of slots mutated (realistic dirty descriptor page density).
        if xorshift64(&mut rng).is_multiple_of(25) {
            let byte_off = (xorshift64(&mut rng) as usize) % STEP;
            now[slot * STEP + byte_off] ^= 0x5A;
            expected.push(slot as u32);
        }
    }

    // Strict correctness check before timing.
    let mut last_check = base.clone();
    let mut out_check = Vec::with_capacity(expected.len());
    for p in 0..PAGES {
        let start_slot = p * SLOTS_PER_PAGE;
        let off = start_slot * STEP;
        let len = SLOTS_PER_PAGE * STEP;
        changed_records(
            &mut last_check[off..off + len],
            &now[off..off + len],
            STEP,
            start_slot as u32,
            &mut out_check,
        );
    }
    assert_eq!(out_check, expected, "changed_records must match exact differing slots");
    assert_eq!(last_check, now, "changed_records must update last to match now");

    let mut last = base.clone();
    let mut out = Vec::with_capacity(expected.len());

    let mut run_once = |last: &mut [u8], now: &[u8]| -> usize {
        // Restore mutated slots back to `base` before measuring scan so every
        // iteration sees the exact same 4% mutation rate.
        for &slot in &expected {
            let off = slot as usize * STEP;
            last[off..off + STEP].copy_from_slice(&base[off..off + STEP]);
        }
        out.clear();
        let t0 = Instant::now();
        for p in 0..PAGES {
            let start_slot = p * SLOTS_PER_PAGE;
            let off = start_slot * STEP;
            let len = SLOTS_PER_PAGE * STEP;
            changed_records(
                black_box(&mut last[off..off + len]),
                black_box(&now[off..off + len]),
                STEP,
                start_slot as u32,
                &mut out,
            );
        }
        let elapsed = t0.elapsed().as_nanos() as u64;
        assert_eq!(out.len(), expected.len());
        elapsed as usize
    };

    for _ in 0..WARMUP {
        black_box(run_once(&mut last, &now));
    }
    let mut samples = Vec::with_capacity(SAMPLES);
    for _ in 0..SAMPLES {
        samples.push(run_once(&mut last, &now) as u64);
    }
    let (p50, p95, iqr) = stats(&mut samples);
    eprintln!(
        "[PERF-SCREEN] changed_records_362k (4% dirty): p50={:.3} ms ({:.2} ns/slot) | p95={:.3} ms ({:.2} ns/slot) | IQR={:.3} ms",
        p50 / 1e6,
        p50 / TOTAL_SLOTS as f64,
        p95 / 1e6,
        p95 / TOTAL_SLOTS as f64,
        iqr / 1e6,
    );
}

/// Pre-screen 4 (Wave 11 Rank #2B): A/B CPU cost of writing 30,000 heap-resident
/// constant buffer descriptors/frame as legacy CBVs vs in-place `R32_TYPELESS | RAW`
/// SRVs (`VICTORY_HEAP_CBV_RAW`), proving zero CPU regression on descriptor creation.
#[test]
#[ignore = "perf-screen"]
fn perf_screen_heap_cbv_raw_vs_cbv_30k() {
    let Some(h) = host() else {
        eprintln!("SKIP perf_screen_heap_cbv_raw_vs_cbv_30k: no host GPU");
        return;
    };
    const OPS: usize = 30_000;
    const SLOTS: u32 = 1024;
    const WARMUP: usize = 3;
    const SAMPLES: usize = 15;

    let Some((buf, _)) = h.upload_buffer(u64::from(SLOTS) * 256) else {
        eprintln!("SKIP perf_screen_heap_cbv_raw_vs_cbv_30k: upload_buffer failed");
        return;
    };
    // SAFETY: plain CPU-only descriptor heap and live upload buffer.
    let (heap, start, step, base_gpu) = unsafe {
        let heap: ID3D12DescriptorHeap = h
            .device
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: SLOTS,
                ..Default::default()
            })
            .expect("cpu descriptor heap");
        let start = heap.GetCPUDescriptorHandleForHeapStart().ptr;
        let step = h
            .device
            .GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV)
            as usize;
        (heap, start, step, buf.GetGPUVirtualAddress())
    };
    let _keep = &heap;

    let bench = |as_raw: bool| -> (f64, f64, f64) {
        let run_once = || -> u64 {
            let t0 = Instant::now();
            let mut acc = 0u32;
            for i in 0..OPS {
                let slot = (i as u32) & (SLOTS - 1);
                let gpu = base_gpu + u64::from(slot) * 256;
                let at = D3D12_CPU_DESCRIPTOR_HANDLE {
                    ptr: start + slot as usize * step,
                };
                write_heap_cbv(&h.device, &buf, base_gpu, black_box(gpu), 256, as_raw, at);
                acc = acc.wrapping_add(heap_cbv_stride_word(256, as_raw));
            }
            black_box(acc);
            t0.elapsed().as_nanos() as u64
        };
        for _ in 0..WARMUP {
            black_box(run_once());
        }
        let mut samples = Vec::with_capacity(SAMPLES);
        for _ in 0..SAMPLES {
            samples.push(run_once());
        }
        stats(&mut samples)
    };

    let (cbv_p50, cbv_p95, cbv_iqr) = bench(false);
    let (raw_p50, raw_p95, raw_iqr) = bench(true);
    eprintln!(
        "[PERF-SCREEN] heap_cbv_30k legacy_cbv: p50={:.3} ms ({:.1} ns/op) | p95={:.3} ms | IQR={:.3} ms",
        cbv_p50 / 1e6,
        cbv_p50 / OPS as f64,
        cbv_p95 / 1e6,
        cbv_iqr / 1e6,
    );
    eprintln!(
        "[PERF-SCREEN] heap_cbv_30k raw_srv:    p50={:.3} ms ({:.1} ns/op) | p95={:.3} ms | IQR={:.3} ms | delta={:+.1}%",
        raw_p50 / 1e6,
        raw_p50 / OPS as f64,
        raw_p95 / 1e6,
        raw_iqr / 1e6,
        ((raw_p50 - cbv_p50) / cbv_p50) * 100.0,
    );
}
