use super::staging_budget_per_frame;

#[test]
fn direct_mesh_grid_limits() {
    use super::direct_mesh_grid;
    assert_eq!(direct_mesh_grid([2047, 2049, 1]), Some(([2047, 2049, 1], 4_194_303)));
    assert_eq!(direct_mesh_grid([2048, 2048, 1]), None);
    assert_eq!(direct_mesh_grid([u32::MAX; 3]), None);
    assert_eq!(direct_mesh_grid([65_536, 1, 1]), Some(([65_535, 1, 1], 65_535)));
    assert_eq!(direct_mesh_grid([4, 0, 2]), Some(([4, 0, 2], 0)));
    assert_eq!(direct_mesh_grid([4, 3, 0]), Some(([4, 3, 0], 0)));
}

#[test]
fn a_frames_pass_runs_share_the_texspk_cap() {
    use super::pass_span_left;
    use std::time::Duration;
    let ms = Duration::from_millis;
    // The first run of a frame: the run's own time, or the cap if less.
    assert_eq!(pass_span_left(ms(16), 8, 0), ms(8));
    assert_eq!(pass_span_left(ms(4), 8, 0), ms(4));
    // Later runs: what the frame has left.
    assert_eq!(pass_span_left(ms(16), 8, 5_000_000), ms(3));
    // Spent: nothing (the run stops at its first slot).
    assert_eq!(pass_span_left(ms(16), 8, 9_000_000), Duration::ZERO);
}

#[test]
fn texspk_cap_scales_with_vram_and_catchup() {
    use super::texspk_cap_ms;
    const GIB: u64 = 1 << 30;
    // 12 GiB baseline keeps 8 ms when calm and scales to 16 ms on foreground catchup.
    assert_eq!(texspk_cap_ms(8, Some(12 * GIB), true, false, false), 8);
    assert_eq!(texspk_cap_ms(8, Some(12 * GIB), true, false, true), 16);
    // >12 GiB (e.g. 16 GiB RTX 5080 / 24 GiB RTX 4090) with room doubles calm cap to 16 ms,
    // and caps foreground catchup at 24 ms (down from 96 ms) so driving stays smooth.
    assert_eq!(texspk_cap_ms(8, Some(16 * GIB), true, false, false), 16);
    assert_eq!(texspk_cap_ms(8, Some(16 * GIB), true, false, true), 24);
    // Full card or host-RAM pressure never expands the cap.
    assert_eq!(texspk_cap_ms(8, Some(16 * GIB), false, false, true), 8);
    assert_eq!(texspk_cap_ms(8, Some(16 * GIB), true, true, true), 8);
    // Clamped at 1000 ms.
    assert_eq!(texspk_cap_ms(600, Some(16 * GIB), true, false, true), 1000);
}

#[test]
fn staging_budget_scales_with_vram_budget() {
    const GIB: u64 = 1 << 30;
    const MIB: u64 = 1 << 20;
    assert_eq!(staging_budget_per_frame(None), 192 * MIB);
    assert_eq!(staging_budget_per_frame(Some(4 * GIB)), 96 * MIB);
    assert_eq!(staging_budget_per_frame(Some(6 * GIB)), 96 * MIB);
    assert_eq!(staging_budget_per_frame(Some(8 * GIB)), 192 * MIB);
    assert_eq!(staging_budget_per_frame(Some(12 * GIB)), 192 * MIB);
    assert_eq!(staging_budget_per_frame(Some(13 * GIB)), 256 * MIB);
    assert_eq!(staging_budget_per_frame(Some(14 * GIB)), 256 * MIB);
    assert_eq!(staging_budget_per_frame(Some(16 * GIB)), 256 * MIB);
    assert_eq!(staging_budget_per_frame(Some(20 * GIB)), 384 * MIB);
    assert_eq!(staging_budget_per_frame(Some(24 * GIB)), 384 * MIB);
    assert_eq!(staging_budget_per_frame(Some(32 * GIB)), 384 * MIB);
}

/// The bake's decoration records: the range at byte 0x78 of its
/// constants, only a plausible one.
#[test]
fn a_bakes_record_range_is_read_at_0x78() {
    use super::bake_record_range;
    let mut constants = vec![0u32; 0x80 / 4];
    assert_eq!(bake_record_range(&constants), None);
    constants[0x78 / 4] = 3;
    constants[0x7c / 4] = 7;
    assert_eq!(bake_record_range(&constants), Some((3, 7)));
    // Empty, reversed, implausibly long, or not there.
    constants[0x7c / 4] = 3;
    assert_eq!(bake_record_range(&constants), None);
    constants[0x7c / 4] = 2;
    assert_eq!(bake_record_range(&constants), None);
    constants[0x7c / 4] = 3 + 257;
    assert_eq!(bake_record_range(&constants), None);
    constants[0x7c / 4] = 3 + 256;
    assert_eq!(bake_record_range(&constants), Some((3, 259)));
    assert_eq!(bake_record_range(&constants[..0x78 / 4 + 1]), None);
}

/// Slot numbers among a bake's words: each once in the order they come,
/// not 0, only those that hold a texture view, at most 1,024.
#[test]
fn bake_candidates_are_texture_slots_once() {
    use super::bake_candidates;
    let words = vec![12, 0, 9, 12, 0x3f80_0000, 5, 9, 7];
    assert_eq!(bake_candidates(words, |w| w < 1000 && w != 7), vec![12, 9, 5]);
    let many: Vec<u32> = (1..3000).rev().collect();
    let got = bake_candidates(many, |_| true);
    assert_eq!(got.len(), 1024);
    assert_eq!(got.first(), Some(&2999));
    assert!(bake_candidates(vec![0, 0], |_| true).is_empty());
}

#[test]
fn predrain_activates_during_loading_and_skips_active_bindless_gameplay() {
    use super::{should_check_predrain, should_predrain_wake};
    // Before any bindless draw has run (loading screen), always check.
    assert!(should_check_predrain(u64::MAX, 0));
    assert!(should_check_predrain(u64::MAX, 500));
    // Active gameplay: draw path woke worker on this or previous frame -> skip.
    assert!(!should_check_predrain(100, 100));
    assert!(!should_check_predrain(100, 101));
    // After 2+ frames without bindless draws (menu/loading transition) -> check again.
    assert!(should_check_predrain(100, 102));

    // Empty heap (0 writes, not noted, 0 pending) never wakes.
    assert!(!should_predrain_wake((0, 0, 0), (0x1000, 0x2000, 0), false, 0, 10, u64::MAX));
    // Missing heap/gpu never wakes.
    assert!(!should_predrain_wake((0, 0, 0), (0, 0x2000, 10), true, 10, 10, u64::MAX));
    // First descriptor writes during loading immediately wake.
    assert!(should_predrain_wake((0, 0, 0), (0x1000, 0x2000, 1), false, 0, 10, u64::MAX));
    // Unchanged writes with no page remaps and no pending due stays quiet.
    assert!(!should_predrain_wake((0x1000, 0x2000, 100), (0x1000, 0x2000, 100), false, 0, 11, 10));
    // New page remap (`noted = true`) wakes immediately even without new descriptor writes.
    assert!(should_predrain_wake((0x1000, 0x2000, 100), (0x1000, 0x2000, 100), true, 0, 11, 10));
    // Pending due slots re-wake every 4 frames when idle.
    assert!(!should_predrain_wake((0x1000, 0x2000, 100), (0x1000, 0x2000, 100), false, 50, 13, 10));
    assert!(should_predrain_wake((0x1000, 0x2000, 100), (0x1000, 0x2000, 100), false, 50, 14, 10));
}

#[test]
fn heap_texture_prep_workers_and_burst_chaining_scale_with_backlog_and_spill() {
    use super::heap_textures::{async_bg_span_ms, prep_workers_for, should_chain_burst};
    // Explicit override always wins (clamped 1..=8).
    assert_eq!(prep_workers_for(Some(0), 2000, true), 1);
    assert_eq!(prep_workers_for(Some(6), 10, false), 6);
    assert_eq!(prep_workers_for(Some(99), 10, true), 8);
    // Automatic scaling with spill on vs off.
    assert_eq!(prep_workers_for(None, 2000, true), 4);
    assert_eq!(prep_workers_for(None, 2000, false), 3);
    assert_eq!(prep_workers_for(None, 128, true), 3);
    assert_eq!(prep_workers_for(None, 128, false), 2);
    assert_eq!(prep_workers_for(None, 16, true), 2);

    // Async background pass slice duration (tightened to 32 ms catchup / 16 ms normal+burst
    // so `SHADER_HEAPS.read()` yields 2-3x more often during gameplay warps).
    assert_eq!(async_bg_span_ms(true, true, 1024), 32);
    assert_eq!(async_bg_span_ms(false, true, 64), 16);
    assert_eq!(async_bg_span_ms(false, false, 16), 16);
    assert_eq!(async_bg_span_ms(false, false, 8), 16);

    // Priority boost to NORMAL is restricted to initial world-entry loading (`frame < 60 && burst_more`).
    assert!(super::should_boost_async_tex_priority(true, 0));
    assert!(super::should_boost_async_tex_priority(true, 59));
    assert!(!super::should_boost_async_tex_priority(true, 60));
    assert!(!super::should_boost_async_tex_priority(true, 500));
    assert!(!super::should_boost_async_tex_priority(false, 10));

    // Loading catchup chains even if a chunk only cleared Away/Same slots (`progressed_now > 0`).
    assert!(should_chain_burst(true, true, 4000, 0, 256, false, true, true, false));
    // Driving burst chains when real uploads landed.
    assert!(should_chain_burst(false, true, 120, 32, 32, false, true, true, false));
    // No progress stops chaining so worker sleeps instead of spinning.
    assert!(!should_chain_burst(true, true, 4000, 0, 0, false, true, true, false));
    // No room or critical commit pressure stops chaining.
    assert!(!should_chain_burst(true, true, 4000, 64, 64, false, true, false, false));
    assert!(!should_chain_burst(true, true, 4000, 64, 64, false, true, true, true));
}

/// Pre-screen micro-benchmark (`cargo test --release -p victory-gpu --lib tex_prep_pool_perf_screen -- --ignored --nocapture`)
/// comparing per-chunk `std::thread::scope` OS thread spawning against the
/// persistent Condvar work-stealing pool across 64 × 512-slot loading chunks
/// with realistic skewed per-slot prep work.
#[test]
#[ignore = "perf-screen"]
fn tex_prep_pool_perf_screen() {
    use std::hint::black_box;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::Instant;

    const CHUNKS: usize = 32;
    const CHUNK_LEN: usize = 512;
    const WORKERS: usize = 4;
    const SAMPLES: usize = 20;

    // Skewed per-slot work: every 16th slot simulates a large 4K texture (8x cost).
    fn slot_work(idx: u32) -> u64 {
        let iters = if idx.is_multiple_of(16) { 64 } else { 8 };
        let mut h = u64::from(idx).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        for _ in 0..iters {
            h = black_box(h.rotate_left(13).wrapping_mul(0xbf58_476d_1ce4_e5b9));
        }
        h
    }

    let items: Vec<u32> = (0..CHUNK_LEN as u32).collect();
    let expected: u64 = items.iter().map(|&i| slot_work(i)).fold(0u64, u64::wrapping_add);

    // Persistent work-stealing pool matching `TexPrepPool` (8-slot atomic steal).
    struct MiniPool {
        state: Mutex<(u64, usize, usize, Vec<u32>, Arc<AtomicUsize>, u64)>,
        wake: Condvar,
        done: Condvar,
    }
    let pool = Arc::new(MiniPool {
        state: Mutex::new((0, 0, 0, Vec::new(), Arc::new(AtomicUsize::new(0)), 0)),
        wake: Condvar::new(),
        done: Condvar::new(),
    });
    for wi in 0..WORKERS {
        let p = pool.clone();
        std::thread::spawn(move || {
            let mut seen = 0u64;
            loop {
                let (len, ptr, cursor) = {
                    let mut st = p.state.lock().unwrap();
                    while st.0 == seen || wi >= st.1 {
                        st = p.wake.wait(st).unwrap();
                    }
                    seen = st.0;
                    (st.3.len(), st.3.as_ptr(), st.4.clone())
                };
                // SAFETY: `st.3` stays immutable until all workers increment `completed`.
                let slice = unsafe { std::slice::from_raw_parts(ptr, len) };
                let mut acc = 0u64;
                loop {
                    let start = cursor.fetch_add(8, Ordering::Relaxed);
                    if start >= len {
                        break;
                    }
                    let end = (start + 8).min(len);
                    for &v in &slice[start..end] {
                        acc = acc.wrapping_add(slot_work(v));
                    }
                }
                let mut st = p.state.lock().unwrap();
                st.5 = st.5.wrapping_add(acc);
                st.2 += 1;
                if st.2 == st.1 {
                    p.done.notify_one();
                }
            }
        });
    }

    let run_scope = || -> u64 {
        let mut total = 0u64;
        for _ in 0..CHUNKS {
            let per = items.len().div_ceil(WORKERS);
            let sum: u64 = std::thread::scope(|s| {
                let mut hs = Vec::with_capacity(WORKERS);
                for sub in items.chunks(per) {
                    hs.push(s.spawn(move || sub.iter().map(|&v| slot_work(v)).fold(0u64, u64::wrapping_add)));
                }
                hs.into_iter().map(|h| h.join().unwrap()).fold(0u64, u64::wrapping_add)
            });
            assert_eq!(sum, expected);
            total = total.wrapping_add(sum);
        }
        black_box(total)
    };

    let run_pool = || -> u64 {
        let mut total = 0u64;
        for _ in 0..CHUNKS {
            {
                let mut st = pool.state.lock().unwrap();
                st.3.clear();
                st.3.extend_from_slice(&items);
                st.4.store(0, Ordering::Relaxed);
                st.1 = WORKERS;
                st.2 = 0;
                st.5 = 0;
                st.0 += 1;
            }
            pool.wake.notify_all();
            let mut st = pool.state.lock().unwrap();
            while st.2 < st.1 {
                st = pool.done.wait(st).unwrap();
            }
            let sum = st.5;
            st.1 = 0;
            assert_eq!(sum, expected);
            total = total.wrapping_add(sum);
        }
        black_box(total)
    };

    // Warmup
    let _ = run_scope();
    let _ = run_pool();

    let mut scope_us = Vec::with_capacity(SAMPLES);
    let mut pool_us = Vec::with_capacity(SAMPLES);
    for _ in 0..SAMPLES {
        let t0 = Instant::now();
        let _ = run_scope();
        scope_us.push(t0.elapsed().as_micros() as u64);
        let t1 = Instant::now();
        let _ = run_pool();
        pool_us.push(t1.elapsed().as_micros() as u64);
    }
    scope_us.sort_unstable();
    pool_us.sort_unstable();
    let scope_med = scope_us[SAMPLES / 2];
    let scope_p95 = scope_us[(SAMPLES * 95) / 100];
    let pool_med = pool_us[SAMPLES / 2];
    let pool_p95 = pool_us[(SAMPLES * 95) / 100];
    let speedup = scope_med as f64 / pool_med.max(1) as f64;
    println!(
        "tex_prep_pool_perf_screen ({CHUNKS}x{CHUNK_LEN} slots, {WORKERS}w): scope median={scope_med}us p95={scope_p95}us | persistent_pool median={pool_med}us p95={pool_p95}us | speedup={speedup:.2}x"
    );
    assert!(pool_med < scope_med, "persistent pool ({pool_med}us) should beat thread::scope ({scope_med}us)");
}

#[test]
fn tex_prep_pool_parallel_rechecks_match_bit_exact_fingerprints() {
    use super::heap_textures::{RecheckOutcome, TexPrepPool};

    const SLOTS: usize = 64;
    const BUF_LEN: usize = 4096;
    let mut buffers: Vec<Vec<u8>> = (0..SLOTS)
        .map(|i| vec![(i as u8).wrapping_mul(17).wrapping_add(3); BUF_LEN])
        .collect();

    // Compute exact fingerprints before mutating every 8th buffer.
    let mut chunk: Vec<(u32, u64, crate::descriptor::host::Checked)> = Vec::with_capacity(SLOTS);
    for (i, buf) in buffers.iter().enumerate() {
        let addr = buf.as_ptr() as u64;
        let len = buf.len() as u64;
        let print = crate::texture::fingerprint(addr, len);
        chunk.push((i as u32, (i + 1) as u64, (addr, len, print, 0, 10)));
    }
    // Mutate every 8th buffer (indices 0, 8, 16, 24, 32, 40, 48, 56).
    for (i, buf) in buffers.iter_mut().enumerate() {
        if i % 8 == 0 {
            buf[123] ^= 0x5a;
        }
    }

    let pool = TexPrepPool::global(4);
    let results = pool.run_rechecks(&chunk, 4);
    let mut unchanged = Vec::new();
    let mut changed = Vec::new();
    for worker_out in results {
        for outcome in worker_out {
            match outcome {
                RecheckOutcome::Unchanged(idx, write, _) => {
                    assert_eq!(write, u64::from(idx) + 1);
                    unchanged.push(idx);
                }
                RecheckOutcome::Changed(idx, write, _) => {
                    assert_eq!(write, u64::from(idx) + 1);
                    changed.push(idx);
                }
                RecheckOutcome::Stop => panic!("unexpected Stop with BAKE_IN_FLIGHT == 0"),
            }
        }
    }
    unchanged.sort_unstable();
    changed.sort_unstable();
    let want_changed: Vec<u32> = (0..SLOTS as u32).filter(|i| i % 8 == 0).collect();
    let want_unchanged: Vec<u32> = (0..SLOTS as u32).filter(|i| i % 8 != 0).collect();
    assert_eq!(changed, want_changed);
    assert_eq!(unchanged, want_unchanged);
}

#[test]
fn indirect_refresh_cache_coalesces_contiguous_and_invalidates_on_epoch_or_gap() {
    use super::{INDIRECT_ARGS_CACHE_LEN, IndirectArgsCache, record_refresh_entry, refresh_already_covered};
    let mut entries = [(0u64, 0u64, 0u64, 0u64, 0u64); INDIRECT_ARGS_CACHE_LEN];
    // Empty cache never reports coverage.
    assert!(!refresh_already_covered(&entries, 10, 1, 5, 0x1000, 0x1020));

    // Record [0x1000, 0x1020) on (shadow=10, reset_gen=1, write_epoch=5).
    record_refresh_entry(&mut entries, 10, 1, 5, 0x1000, 0x1020);
    assert!(refresh_already_covered(&entries, 10, 1, 5, 0x1000, 0x1020));
    assert!(refresh_already_covered(&entries, 10, 1, 5, 0x1004, 0x1010));
    // Different write_epoch, reset_gen, or shadow_id must miss.
    assert!(!refresh_already_covered(&entries, 10, 1, 6, 0x1000, 0x1020));
    assert!(!refresh_already_covered(&entries, 10, 2, 5, 0x1000, 0x1020));
    assert!(!refresh_already_covered(&entries, 11, 1, 5, 0x1000, 0x1020));

    // Contiguous stride [0x1020, 0x1040) merges into [0x1000, 0x1040).
    record_refresh_entry(&mut entries, 10, 1, 5, 0x1020, 0x1040);
    assert!(refresh_already_covered(&entries, 10, 1, 5, 0x1000, 0x1040));
    assert!(refresh_already_covered(&entries, 10, 1, 5, 0x1018, 0x1028));

    // Non-contiguous range [0x2000, 0x2020) must NOT falsely cover the gap [0x1040, 0x2000).
    record_refresh_entry(&mut entries, 10, 1, 5, 0x2000, 0x2020);
    assert!(refresh_already_covered(&entries, 10, 1, 5, 0x2000, 0x2020));
    assert!(!refresh_already_covered(&entries, 10, 1, 5, 0x1040, 0x1060));
    assert!(!refresh_already_covered(&entries, 10, 1, 5, 0x1000, 0x2020));

    // Generation sync clears cached shadow slots when `shadow_generations` advances.
    let mut cache = IndirectArgsCache::default();
    cache.sync_gens((3, 7));
    assert_eq!(cache.gens, (3, 7));
    cache.sync_gens((4, 7));
    assert_eq!(cache.gens, (4, 7));
    assert!(cache.slots.iter().all(Option::is_none));
}

#[test]
fn w14_stack_few_avoids_heap_up_to_8_and_spills_past_8() {
    use super::StackFew;
    let mut inline: StackFew<u32, 8> = StackFew::new();
    for i in 0..8 {
        inline.push(i * 10);
    }
    assert!(matches!(inline, StackFew::Inline { len: 8, .. }));
    assert!(inline.eq_slice(&[0, 10, 20, 30, 40, 50, 60, 70]));
    assert!(!inline.eq_slice(&[0, 10, 20, 30, 40, 50, 60, 71]));
    assert!(!inline.eq_slice(&[0, 10, 20]));
    let mut sum = 0;
    inline.for_each_ref(|&x| sum += x);
    assert_eq!(sum, 280);

    // 9th push spills seamlessly to `Heap` preserving all 8 prior items in order.
    inline.push(80);
    assert!(matches!(inline, StackFew::Heap(_)));
    assert!(inline.eq_slice(&[0, 10, 20, 30, 40, 50, 60, 70, 80]));
    assert_eq!(inline.into_vec(), vec![0, 10, 20, 30, 40, 50, 60, 70, 80]);
}


#[test]
fn distant_window_emissive_ps_matches_pixel_stage_only() {
    use super::{
        DISTANT_WINDOW_EMISSIVE_PS_HASH, distant_window_emissive_global_barrier,
        is_distant_window_emissive_stages,
    };
    use windows::Win32::Graphics::Direct3D12::{
        D3D12_BARRIER_ACCESS_INDIRECT_ARGUMENT, D3D12_BARRIER_ACCESS_SHADER_RESOURCE,
        D3D12_BARRIER_ACCESS_UNORDERED_ACCESS, D3D12_BARRIER_SYNC_COMPUTE_SHADING,
        D3D12_BARRIER_SYNC_DRAW, D3D12_BARRIER_SYNC_EXECUTE_INDIRECT,
    };

    assert!(is_distant_window_emissive_stages([
        ("vertex", "1111111111111111"),
        ("pixel", DISTANT_WINDOW_EMISSIVE_PS_HASH),
    ]));
    assert!(is_distant_window_emissive_stages([(
        "pixel",
        "A09DCF112C9345A7",
    )]));
    assert!(!is_distant_window_emissive_stages([(
        "compute",
        DISTANT_WINDOW_EMISSIVE_PS_HASH,
    )]));
    assert!(!is_distant_window_emissive_stages([(
        "vertex",
        DISTANT_WINDOW_EMISSIVE_PS_HASH,
    )]));
    assert!(!is_distant_window_emissive_stages([
        ("mesh", DISTANT_WINDOW_EMISSIVE_PS_HASH),
        ("pixel", "0000000000000000"),
    ]));

    let b = distant_window_emissive_global_barrier();
    assert_eq!(b.SyncBefore, D3D12_BARRIER_SYNC_COMPUTE_SHADING);
    assert_eq!(
        b.SyncAfter,
        D3D12_BARRIER_SYNC_DRAW | D3D12_BARRIER_SYNC_EXECUTE_INDIRECT
    );
    assert_eq!(b.AccessBefore, D3D12_BARRIER_ACCESS_UNORDERED_ACCESS);
    assert_eq!(
        b.AccessAfter,
        D3D12_BARRIER_ACCESS_INDIRECT_ARGUMENT | D3D12_BARRIER_ACCESS_SHADER_RESOURCE
    );
}

#[test]
fn r2_reconcile_root_epochs_selectively_dirties_static_data_and_rtas_only() {
    use super::{RootConstSlot, reconcile_root_epochs};

    let static_data_params: u64 = (1 << 1) | (1 << 2);
    let rtas_params: u64 = 1 << 5;
    let volatile_params: u64 = (1 << 0) | (1 << 3);

    let mut prev = (10u64, 100u64, 20u32, 30u32);
    let mut va_mask = static_data_params | rtas_params | volatile_params;
    let mut table_mask = 0b1010u64;
    let mut dirty = 0u64;
    let mut consts = [RootConstSlot::default(), RootConstSlot::default()];
    consts[0].len = 4;
    consts[1].len = 2;

    // 1. Unchanged 4-tuple epoch: nothing dirtied or cleared.
    reconcile_root_epochs(
        &mut prev,
        (10, 100, 20, 30),
        static_data_params,
        rtas_params,
        &mut va_mask,
        &mut table_mask,
        &mut dirty,
        &mut consts,
    );
    assert_eq!(dirty, 0);
    assert_eq!(va_mask, static_data_params | rtas_params | volatile_params);
    assert_eq!(table_mask, 0b1010);
    assert_eq!((consts[0].len, consts[1].len), (4, 2));

    // 2. Buffer `write_epoch` bump: ONLY `static_data_params` dirtied (RTAS & volatile untouched).
    reconcile_root_epochs(
        &mut prev,
        (10, 101, 20, 30),
        static_data_params,
        rtas_params,
        &mut va_mask,
        &mut table_mask,
        &mut dirty,
        &mut consts,
    );
    assert_eq!(dirty, static_data_params);
    assert_eq!(dirty & rtas_params, 0);
    assert_eq!(dirty & volatile_params, 0);
    assert_eq!(va_mask, static_data_params | rtas_params | volatile_params);
    assert_eq!(table_mask, 0b1010);

    // Simulate re-binding param 1 (clears bit 1) while param 2 stays dirty.
    dirty &= !(1u64 << 1);
    assert_eq!(dirty, 1u64 << 2);

    // 3. `tlas_epoch` bump: adds ONLY `rtas_params` without disturbing remaining dirty bits or volatile bits.
    reconcile_root_epochs(
        &mut prev,
        (10, 101, 20, 31),
        static_data_params,
        rtas_params,
        &mut va_mask,
        &mut table_mask,
        &mut dirty,
        &mut consts,
    );
    assert_eq!(dirty, (1u64 << 2) | rtas_params);
    assert_eq!(dirty & volatile_params, 0);

    // 4. `tex_write_epoch` bump: dirties `static_data_params` again.
    dirty = 0;
    reconcile_root_epochs(
        &mut prev,
        (10, 101, 21, 31),
        static_data_params,
        rtas_params,
        &mut va_mask,
        &mut table_mask,
        &mut dirty,
        &mut consts,
    );
    assert_eq!(dirty, static_data_params);
    assert_eq!(dirty & rtas_params, 0);

    // 5. `reset_gen` bump (new command list recording): clears all cached masks and constants.
    reconcile_root_epochs(
        &mut prev,
        (11, 101, 21, 31),
        static_data_params,
        rtas_params,
        &mut va_mask,
        &mut table_mask,
        &mut dirty,
        &mut consts,
    );
    assert_eq!(va_mask, 0);
    assert_eq!(table_mask, 0);
    assert_eq!(dirty, 0);
    assert_eq!((consts[0].len, consts[1].len), (0, 0));
    assert_eq!(prev, (11, 101, 21, 31));
}

#[test]
fn r2_unified_tables_merges_multistage_entries_dedups_and_preserves_uav_writes() {
    use super::{StageTableInput, UnifiedTables};
    use victory_shader::resource::RootIndexedView;
    use victory_shader::{ResourceType, RootType, UsedResource, WrittenUavs};

    let used_entry = |slot: u8, table_offset_dwords: u32, kind: ResourceType| UsedResource {
        kind,
        root: RootType::Table,
        table_offset_dwords,
        lower_bound: 0,
        stride: 0,
        dwords: 8,
        user_data: 0,
        slot,
    };

    let vs_used = [
        used_entry(0, 0, ResourceType::Cbv),
        used_entry(0, 16, ResourceType::Srv),
    ];
    let ps_used = [
        used_entry(0, 16, ResourceType::Srv), // duplicate of VS entry -> must dedup
        used_entry(0, 16, ResourceType::Uav), // same offset, distinct kind -> must keep separate
        used_entry(0, 40, ResourceType::Uav), // extends max_dword to 40
        used_entry(2, 8, ResourceType::Srv),  // distinct slot
    ];
    let iv_shared = RootIndexedView {
        table_slot: 0,
        constant_slot: 1,
        constant_dword: 0,
        byte_offset: 32,
        shift: 5,
    };
    let iv_ps_only = RootIndexedView {
        table_slot: 2,
        constant_slot: 1,
        constant_dword: 1,
        byte_offset: 0,
        shift: 5,
    };

    // Single-stage pipeline returns None (uses its own per-stage TablePlan).
    let single = [StageTableInput {
        used: &vs_used,
        indexed: &[iv_shared],
        written_uavs: &WrittenUavs::none(),
        stores: false,
        image_stores: false,
        needs_table_strides: false,
    }];
    assert!(UnifiedTables::from_stages(&single).is_none());

    // VS has `stores=false, image_stores=false` even with `WrittenUavs::all()` -> must NOT taint merged UAV writes.
    // PS writes buffer UAV at ps_used[1] and image UAV at ps_used[2].
    let ps_written = WrittenUavs {
        all_buffer_uavs: false,
        all_image_uavs: false,
        buffer_uavs: vec![1],
        image_uavs: vec![2],
        root_buffer_uav_slots: vec![5],
    };
    let unified = UnifiedTables::from_stages(&[
        StageTableInput {
            used: &vs_used,
            indexed: &[iv_shared],
            written_uavs: &WrittenUavs::all(),
            stores: false,
            image_stores: false,
            needs_table_strides: false,
        },
        StageTableInput {
            used: &ps_used,
            indexed: &[iv_shared, iv_ps_only],
            written_uavs: &ps_written,
            stores: true,
            image_stores: true,
            needs_table_strides: true,
        },
    ])
    .expect("multi-stage graphics pipeline must produce UnifiedTables");

    assert!(unified.stores);
    assert!(unified.image_stores);
    assert!(unified.needs_table_strides);
    assert!(!unified.written_uavs.all_buffer_uavs);
    assert!(!unified.written_uavs.all_image_uavs);
    assert_eq!(unified.written_uavs.root_buffer_uav_slots, vec![5]);

    // 2 groups: slot 0 (4 deduplicated entries: cbv@0, srv@16, uav@16, uav@40) and slot 2 (1 entry: srv@8).
    assert_eq!(unified.plan.groups.len(), 2);
    assert_eq!(unified.plan.direct.len(), 5);
    let g0 = &unified.plan.groups[0];
    assert_eq!(g0.slot, 0);
    assert!(g0.has_cbv);
    assert!(g0.has_uav);
    assert_eq!(g0.max_dword, 40);
    assert_eq!(g0.entries.len(), 4);
    assert_eq!(g0.indexed, vec![iv_shared]);
    // Remapped merged indices: [0]=cbv@0, [1]=srv@16, [2]=uav@16 (buf write), [3]=uav@40 (img write).
    assert!(!unified.written_uavs.writes_used_buffer(1));
    assert!(unified.written_uavs.writes_used_buffer(2));
    assert!(!unified.written_uavs.writes_used_image(2));
    assert!(unified.written_uavs.writes_used_image(3));
    let g2 = &unified.plan.groups[1];
    assert_eq!(g2.slot, 2);
    assert_eq!(g2.entries.len(), 1);
    assert_eq!(g2.indexed, vec![iv_ps_only]);
}

#[test]
fn r2_unified_tables_preserves_distinct_dwords_stride_and_lower_bound_at_same_offset() {
    use super::{StageTableInput, UnifiedTables};
    use victory_shader::{ResourceType, RootType, UsedResource, WrittenUavs};

    let entry = |lower_bound: u32, stride: u32, dwords: u8| UsedResource {
        kind: ResourceType::Srv,
        root: RootType::Table,
        table_offset_dwords: 16,
        lower_bound,
        stride,
        dwords,
        user_data: 0,
        slot: 0,
    };

    // MS/VS declares a narrow 4-dword SRV view at `(slot=0, offset=16, Srv)`,
    // while PS declares wider `dwords`, distinct `stride`, and distinct `lower_bound`
    // at the exact same `(slot, offset, kind)`. None may swallow another.
    let stage_a = [entry(0, 0, 4)];
    let stage_b = [
        entry(0, 0, 4),   // exact duplicate -> dedup
        entry(0, 0, 8),   // distinct dwords -> must keep
        entry(0, 16, 4),  // distinct stride -> must keep
        entry(32, 0, 4),  // distinct lower_bound -> must keep
    ];
    let unified = UnifiedTables::from_stages(&[
        StageTableInput {
            used: &stage_a,
            indexed: &[],
            written_uavs: &WrittenUavs::none(),
            stores: false,
            image_stores: false,
            needs_table_strides: false,
        },
        StageTableInput {
            used: &stage_b,
            indexed: &[],
            written_uavs: &WrittenUavs::none(),
            stores: false,
            image_stores: false,
            needs_table_strides: false,
        },
    ])
    .expect("two stages must produce UnifiedTables");

    assert_eq!(unified.plan.groups.len(), 1);
    let g0 = &unified.plan.groups[0];
    assert_eq!(g0.entries.len(), 4);
    assert_eq!(unified.plan.direct.len(), 4);
    assert!(g0.entries.contains(&entry(0, 0, 4)));
    assert!(g0.entries.contains(&entry(0, 0, 8)));
    assert!(g0.entries.contains(&entry(0, 16, 4)));
    assert!(g0.entries.contains(&entry(32, 0, 4)));
}

#[test]
fn r3_promoted_stage_cache_blocks_ahead_pending_placeholder_null_and_unready_poisoning() {
    use super::promoted::{
        PromotedCacheEntry, PromotedCacheKey, PromotedStageCache, PromotedSteadyFlags,
    };

    let mut cache = PromotedStageCache::default();
    let key = PromotedCacheKey {
        reset_gen: 7,
        heap_gen: 3,
        heap_id: 1,
        stage_id: 0x1000,
        compute: false,
        param: 5,
        fingerprint: 0x1234_5678_9abc_def0,
    };
    let val = PromotedCacheEntry {
        base_slot: 42,
        shifts: 0x0000_000d,
        sync_targets: Vec::new(),
    };

    // Any single anti-poisoning flag (`ahead::is_pending`, placeholder, null/refused, unready raw)
    // MUST block insertion so subsequent draws re-evaluate once real textures/buffers land.
    let poisoned_cases = [
        PromotedSteadyFlags { ahead_pending: true, ..Default::default() },
        PromotedSteadyFlags { is_placeholder: true, ..Default::default() },
        PromotedSteadyFlags { is_refused_or_null: true, ..Default::default() },
        PromotedSteadyFlags { raw_unready: true, ..Default::default() },
    ];
    for flags in poisoned_cases {
        assert!(!flags.is_steady());
        assert!(!cache.insert_if_steady(key, val.clone(), flags));
        assert!(cache.get(&key).is_none());
        assert_eq!(cache.len(), 0);
    }

    // All flags clear -> steady -> caches cleanly and returns exact entry.
    let steady = PromotedSteadyFlags::default();
    assert!(steady.is_steady());
    assert!(cache.insert_if_steady(key, val.clone(), steady));
    let got = cache.get(&key).expect("steady entry must hit");
    assert_eq!(got.base_slot, val.base_slot);
    assert_eq!(got.shifts, val.shifts);
    assert_eq!(cache.len(), 1);

    // Different `heap_gen` (e.g. texture eviction or TLAS rebuild) misses;
    // `clear()` resets completely.
    let mut key2 = key;
    key2.heap_gen += 1;
    assert!(cache.get(&key2).is_none());
    cache.clear();
    assert_eq!(cache.len(), 0);
}

#[test]
fn r3_promoted_cbv_path_and_shift_packing_match_shader_abi() {
    use super::promoted::{
        PromotedCbvPath, choose_promoted_cbv_path, pack_promoted_root_srv_shift,
        pack_promoted_table_srv_shift, pack_promoted_table_uav_shift,
    };

    // 256B-aligned with >= 256B tail -> DirectShadow regardless of GPU writes.
    assert_eq!(
        choose_promoted_cbv_path(0x1000, 256, 64, false),
        PromotedCbvPath::DirectShadow
    );
    assert_eq!(
        choose_promoted_cbv_path(0x1000, 512, 300, true),
        PromotedCbvPath::DirectShadow
    );

    // Short tail (< align_up(size, 256)) or unaligned VA -> CardConstInList when GPU-written,
    // PreludeSnapshotOrScratch when CPU-filled.
    assert_eq!(
        choose_promoted_cbv_path(0x1000, 128, 64, true),
        PromotedCbvPath::CardConstInList
    );
    assert_eq!(
        choose_promoted_cbv_path(0x1000, 128, 64, false),
        PromotedCbvPath::PreludeSnapshotOrScratch
    );
    assert_eq!(
        choose_promoted_cbv_path(0x1040, 1024, 64, true),
        PromotedCbvPath::CardConstInList
    );
    assert_eq!(
        choose_promoted_cbv_path(0x1040, 1024, 64, false),
        PromotedCbvPath::PreludeSnapshotOrScratch
    );

    // Shift packing must match `victory-shader/src/emit/lower.rs::promoted_raw_shift`:
    // root SRV t128 -> k=0, t129 -> k=1; table SRV t0 -> k=15; table UAV u0 (base=2) -> k=13.
    let mut shifts = 0u32;
    shifts = pack_promoted_root_srv_shift(shifts, victory_shader::emit::PROMOTED_SRV_BASE, 12);
    shifts = pack_promoted_root_srv_shift(shifts, victory_shader::emit::PROMOTED_SRV_BASE + 1, 4);
    shifts = pack_promoted_table_srv_shift(shifts, 0, 8);
    shifts = pack_promoted_table_uav_shift(shifts, 2, 0, 12);

    assert_eq!((shifts & 3) << 2, 12); // k=0
    assert_eq!(shifts & 12, 4); // k=1
    assert_eq!((shifts >> (2 * 15 - 2)) & 12, 8); // k=15
    assert_eq!((shifts >> (2 * 13 - 2)) & 12, 12); // k=13
}

#[test]
fn r3_host_word_handles_user_zero_group_base_and_promoted_shifts() {
    let state = super::State::default();
    assert_eq!(
        state.host_word(false, victory_shader::emit::USER_ZERO, 0, 0, None, 0xdead_beef),
        0
    );
    assert_eq!(
        state.host_word(true, victory_shader::emit::USER_GROUP_BASE, 0, 0, None, 0xdead_beef),
        0
    );
    assert_eq!(
        state.host_word(
            false,
            victory_shader::emit::USER_PROMOTED_SRV_SHIFTS,
            0,
            0,
            None,
            0xc000_0007
        ),
        0xc000_0007
    );
}

#[test]
fn r3_direct_dispatch_splits_over_65535_via_user_group_base_without_clamping() {
    use super::promoted::{DIRECT_DISPATCH_MAX_DIM, plan_direct_dispatch_chunks};

    // Within 65,535 -> single chunk, base 0, not clamped.
    assert_eq!(
        plan_direct_dispatch_chunks([1024, 8, 1], true),
        (vec![(0, [1024, 8, 1])], false)
    );

    // X > 65,535 with USER_GROUP_BASE -> exact non-overlapping chunks covering all 200,000 groups.
    let (chunks, clamped) = plan_direct_dispatch_chunks([200_000, 4, 2], true);
    assert!(!clamped);
    assert_eq!(
        chunks,
        vec![
            (0, [DIRECT_DISPATCH_MAX_DIM, 4, 2]),
            (DIRECT_DISPATCH_MAX_DIM, [DIRECT_DISPATCH_MAX_DIM, 4, 2]),
            (2 * DIRECT_DISPATCH_MAX_DIM, [DIRECT_DISPATCH_MAX_DIM, 4, 2]),
            (3 * DIRECT_DISPATCH_MAX_DIM, [200_000 - 3 * DIRECT_DISPATCH_MAX_DIM, 4, 2]),
        ]
    );
    let total_x: u32 = chunks.iter().map(|c| c.1[0]).sum();
    assert_eq!(total_x, 200_000);

    // Without USER_GROUP_BASE -> falls back to clamping.
    let (clamped_chunks, clamped) = plan_direct_dispatch_chunks([200_000, 1, 1], false);
    assert!(clamped);
    assert_eq!(clamped_chunks, vec![(0, [DIRECT_DISPATCH_MAX_DIM, 1, 1])]);
}

#[test]
fn r3_promoted_stage_cache_isolates_distinct_stages_and_compute_flag_for_same_param_and_handles() {
    use super::promoted::{
        PromotedCacheEntry, PromotedCacheKey, PromotedStageCache, PromotedSteadyFlags,
    };

    let mut cache = PromotedStageCache::default();
    let steady = PromotedSteadyFlags::default();

    let stage_a = PromotedCacheKey {
        reset_gen: 1,
        heap_gen: 3,
        heap_id: 9,
        stage_id: 0xaaaa_0000,
        compute: false,
        param: 4,
        fingerprint: 0xfeed_face,
    };
    let stage_b = PromotedCacheKey { stage_id: 0xbbbb_0000, ..stage_a };
    let stage_a_compute = PromotedCacheKey { compute: true, ..stage_a };

    let entry_a = PromotedCacheEntry {
        base_slot: 10,
        shifts: 0x0000_0003,
        sync_targets: Vec::new(),
    };
    let entry_b = PromotedCacheEntry {
        base_slot: 20,
        shifts: 0xc000_0000,
        sync_targets: Vec::new(),
    };
    let entry_c = PromotedCacheEntry {
        base_slot: 30,
        shifts: 0x0000_000c,
        sync_targets: Vec::new(),
    };

    assert!(cache.insert_if_steady(stage_a, entry_a.clone(), steady));
    assert!(cache.get(&stage_b).is_none(), "distinct stage must not hit stage_a cache");
    assert!(cache.get(&stage_a_compute).is_none(), "compute side must not hit graphics cache");

    assert!(cache.insert_if_steady(stage_b, entry_b.clone(), steady));
    assert!(cache.insert_if_steady(stage_a_compute, entry_c.clone(), steady));

    assert_eq!(cache.get(&stage_a).map(|e| (e.base_slot, e.shifts)), Some((10, 0x0000_0003)));
    assert_eq!(cache.get(&stage_b).map(|e| (e.base_slot, e.shifts)), Some((20, 0xc000_0000)));
    assert_eq!(
        cache.get(&stage_a_compute).map(|e| (e.base_slot, e.shifts)),
        Some((30, 0x0000_000c))
    );
}

#[test]
fn r3_promoted_view_matches_and_2d_to_2darray_adaptation_enforce_shape_safety() {
    use crate::descriptor::View;
    use crate::descriptor::host::{
        adapt_promoted_array_view, promoted_view_matches, texture_dims_to_dxil_shape,
    };

    let mut tex2d_srv = [0u32; 10];
    tex2d_srv[0] = 28; // R8G8B8A8_UNORM
    tex2d_srv[1] = 4; // D3D12_SRV_DIMENSION_TEXTURE2D
    tex2d_srv[4] = 2; // MostDetailedMip
    tex2d_srv[5] = 6; // MipLevels
    tex2d_srv[6] = 1; // PlaneSlice
    tex2d_srv[7] = 1.5f32.to_bits(); // ResourceMinLODClamp
    let v_tex2d_srv = View::Shader(0x1234, Some(tex2d_srv));

    // Exact match on shape=2 (Texture2D) SRV; rejected as UAV or Texture2DArray (7).
    assert!(promoted_view_matches(&v_tex2d_srv, 2, false));
    assert!(!promoted_view_matches(&v_tex2d_srv, 2, true));
    assert!(!promoted_view_matches(&v_tex2d_srv, 7, false));

    // CBV and Sampler never match SRV or UAV promoted tables.
    assert!(!promoted_view_matches(&View::Constant(0x1000, 256), 11, false));
    assert!(!promoted_view_matches(&View::Sampler([0; 13]), 2, false));

    // 2D -> 1-slice 2DArray SRV adaptation (`shape == 7`) preserves mip, plane, and MinLOD.
    let adapted_srv = adapt_promoted_array_view(&v_tex2d_srv, 7, false)
        .expect("Texture2D SRV must adapt to 1-slice Texture2DArray");
    assert!(promoted_view_matches(&adapted_srv, 7, false));
    let View::Shader(0x1234, Some(w)) = adapted_srv else {
        panic!("expected adapted View::Shader");
    };
    assert_eq!(w[1], 5); // TEXTURE2DARRAY
    assert_eq!(w[4], 2); // MostDetailedMip
    assert_eq!(w[5], 6); // MipLevels
    assert_eq!(w[6], 0); // FirstArraySlice
    assert_eq!(w[7], 1); // ArraySize
    assert_eq!(w[8], 1); // PlaneSlice
    assert_eq!(w[9], 1.5f32.to_bits()); // ResourceMinLODClamp

    // 2D -> 1-slice 2DArray UAV adaptation (`shape == 7`) preserves MipSlice and PlaneSlice.
    let mut tex2d_uav = [0u32; 10];
    tex2d_uav[0] = 28;
    tex2d_uav[1] = 4; // D3D12_UAV_DIMENSION_TEXTURE2D
    tex2d_uav[2] = 3; // MipSlice
    tex2d_uav[3] = 1; // PlaneSlice
    let v_tex2d_uav = View::Unordered(0x5678, 0, Some(tex2d_uav));
    assert!(promoted_view_matches(&v_tex2d_uav, 2, true));
    assert!(!promoted_view_matches(&v_tex2d_uav, 2, false));
    let adapted_uav = adapt_promoted_array_view(&v_tex2d_uav, 7, true)
        .expect("Texture2D UAV must adapt to 1-slice Texture2DArray");
    assert!(promoted_view_matches(&adapted_uav, 7, true));
    let View::Unordered(0x5678, 0, Some(uw)) = adapted_uav else {
        panic!("expected adapted View::Unordered");
    };
    assert_eq!(uw[1], 5); // TEXTURE2DARRAY
    assert_eq!(uw[2], 3); // MipSlice
    assert_eq!(uw[3], 0); // FirstArraySlice
    assert_eq!(uw[4], 1); // ArraySize
    assert_eq!(uw[5], 1); // PlaneSlice

    // Placed buffer SRV matches shape=11 (raw) / shape=10 (typed) and NEVER adapts to 2DArray.
    let mut buf_res = [0u32; 14];
    buf_res[0] = 1; // BUFFER
    let mut raw_buf_desc = [0u32; 16];
    raw_buf_desc[1] = 1; // BUFFER
    raw_buf_desc[8] = 1; // RAW flag
    let v_raw_buf = View::Placed(false, buf_res, raw_buf_desc);
    assert!(promoted_view_matches(&v_raw_buf, 11, false));
    assert!(!promoted_view_matches(&v_raw_buf, 10, false));
    assert!(adapt_promoted_array_view(&v_raw_buf, 7, false).is_none());

    // `#2073`/`#2074`: `texture_dims_to_dxil_shape` resolves default texture shapes
    // directly from `ResourceDesc` dimensions without requiring `made_copy`.
    assert_eq!(texture_dims_to_dxil_shape(2, 1, 1), Some(1)); // Texture1D
    assert_eq!(texture_dims_to_dxil_shape(2, 4, 1), Some(6)); // Texture1DArray
    assert_eq!(texture_dims_to_dxil_shape(3, 1, 1), Some(2)); // Texture2D
    assert_eq!(texture_dims_to_dxil_shape(3, 6, 1), Some(7)); // Texture2DArray
    assert_eq!(texture_dims_to_dxil_shape(3, 1, 4), Some(3)); // Texture2DMS
    assert_eq!(texture_dims_to_dxil_shape(3, 2, 4), Some(8)); // Texture2DMSArray
    assert_eq!(texture_dims_to_dxil_shape(4, 16, 1), Some(4)); // Texture3D
    assert_eq!(texture_dims_to_dxil_shape(1, 1, 1), None); // Buffer

    // `#2075`: Placed texture with omitted explicit `ViewDimension` (`desc[1] == 0`)
    // infers its shape from the packed console resource header and adapts 2D -> 2DArray.
    let mut placed_tex2d_res = [0u32; 14];
    placed_tex2d_res[0] = 3; // D3D12_RESOURCE_DIMENSION_TEXTURE2D
    placed_tex2d_res[7] = 1 | (5 << 16); // DepthOrArraySize=1, MipLevels=5
    placed_tex2d_res[9] = 1; // SampleCount=1
    let mut placed_default_desc = [0u32; 16];
    placed_default_desc[0] = 28; // Format
    placed_default_desc[1] = 0; // Omitted ViewDimension
    let v_placed_default = View::Placed(false, placed_tex2d_res, placed_default_desc);
    assert!(promoted_view_matches(&v_placed_default, 2, false));
    assert!(!promoted_view_matches(&v_placed_default, 7, false));
    let adapted_placed = adapt_promoted_array_view(&v_placed_default, 7, false)
        .expect("default-desc placed Texture2D must adapt to Texture2DArray");
    assert!(promoted_view_matches(&adapted_placed, 7, false));

    // `#2078` (`P0-R3.3-1`): `PROMOTED_CPU_VIEWS` texture entries survive across
    // frames while `tex_gen` matches, whereas buffer entries expire across frames.
    use crate::descriptor::host::promoted_cpu_entry_valid;
    assert!(promoted_cpu_entry_valid(true, 10, 11, 5, 5));
    assert!(!promoted_cpu_entry_valid(true, 10, 10, 5, 6));
    assert!(promoted_cpu_entry_valid(false, 10, 10, 5, 6));
    assert!(!promoted_cpu_entry_valid(false, 10, 11, 5, 5));
}

#[test]
fn r3_promoted_sampler_base_handles_sampler_heap_sentinel_missing_table_and_clamping() {
    use super::promoted::resolve_promoted_sampler_base;

    // `u8::MAX` (`RootType::SamplerHeap` sentinel) addresses the bound sampler
    // heap directly at `first_entry`, ignoring `table_base_idx`.
    assert_eq!(resolve_promoted_sampler_base(u8::MAX, Some(99), 12, 4, 2048), 12);
    assert_eq!(resolve_promoted_sampler_base(u8::MAX, None, 12, 4, 2048), 12);

    // Normal `Root::Table` adds `base + first_entry`.
    assert_eq!(resolve_promoted_sampler_base(3, Some(40), 5, 4, 2048), 45);

    // Missing/unmapped table (`table == 0` -> `None`) falls back to `first_entry`
    // without allocating dynamic slots.
    assert_eq!(resolve_promoted_sampler_base(3, None, 7, 4, 2048), 7);

    // Out-of-range start or span (`idx + count > heap_count`) clamps cleanly to
    // `heap_count.saturating_sub(count)`.
    assert_eq!(resolve_promoted_sampler_base(3, Some(2040), 10, 8, 2048), 2040);
    assert_eq!(resolve_promoted_sampler_base(u8::MAX, None, 2045, 8, 2048), 2040);
    assert_eq!(resolve_promoted_sampler_base(u8::MAX, None, 10, 16, 8), 0);
}

#[test]
fn r2_root_bind_epoch_advances_reconcile_without_mutating_write_epoch() {
    use super::{RootConstSlot, reconcile_root_epochs};

    let static_data_params: u64 = (1 << 1) | (1 << 2);
    let rtas_params: u64 = 1 << 5;
    let volatile_params: u64 = 1 << 0;

    let write_epoch = 100u64;
    let mut root_bind_epoch = 0u64;
    let mut prev = (10u64, write_epoch.wrapping_add(root_bind_epoch), 20u32, 30u32);
    let mut va_mask = static_data_params | rtas_params | volatile_params;
    let mut table_mask = 0b1100u64;
    let mut dirty = 0u64;
    let mut consts = [RootConstSlot::default(), RootConstSlot::default()];

    // `#2095` (`P0-3`): bumping `root_bind_epoch` on a barrier or same-shadow
    // compute UAV write dirties ONLY `static_data_params` (root CBVs) while
    // keeping `write_epoch`, `table_mask`, `rtas_params`, and `volatile_params`
    // untouched.
    root_bind_epoch = root_bind_epoch.wrapping_add(1);
    reconcile_root_epochs(
        &mut prev,
        (10, write_epoch.wrapping_add(root_bind_epoch), 20, 30),
        static_data_params,
        rtas_params,
        &mut va_mask,
        &mut table_mask,
        &mut dirty,
        &mut consts,
    );
    assert_eq!(dirty, static_data_params);
    assert_eq!(dirty & (rtas_params | volatile_params), 0);
    assert_eq!(table_mask, 0b1100);
    assert_eq!(prev.1, 101);
}
