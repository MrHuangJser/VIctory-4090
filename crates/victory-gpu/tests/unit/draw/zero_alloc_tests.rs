use super::{Few, FreshTable, ReadyReader, host_signature};

#[test]
fn fresh_table_fits_single_cache_line_bucket() {
    const { assert!(std::mem::size_of::<ReadyReader>() <= 24); }
    const { assert!(std::mem::size_of::<FreshTable>() <= 48); }
    const { assert!(std::mem::size_of::<((u64, u32, u64), FreshTable)>() <= 64); }
}

#[test]
fn ready_reader_layout_and_fresh_table_matching_and_clearing() {
    const { assert!(std::mem::size_of::<ReadyReader>() <= 24); }

    let mut table = FreshTable::new(10, false, true);
    assert_eq!(table.ready_capacity(), 0);
    let r = |plan: usize, direct_len: u32, stores: bool, tested_depth: usize| ReadyReader {
        plan,
        tested_depth,
        direct_len,
        stores,
        image_stores: false,
        depth: false,
    };

    let r0 = r(0x1000, 4, false, 0);
    let r1 = r(0x1000, 4, true, 0);
    let r2 = r(0x1000, 5, false, 0);
    let r3 = r(0x1000, 4, false, 0xdead);

    assert_eq!(table.find_ready(1, &r0), None);
    table.note_ready(1, r0, false);
    assert_eq!(table.ready_capacity(), 0);
    assert_eq!(table.find_ready(1, &r0), Some(false));
    assert_eq!(table.find_ready(1, &ReadyReader { depth: true, ..r0 }), Some(false));
    assert_eq!(table.find_ready(1, &r1), None);
    assert_eq!(table.find_ready(1, &r2), None);
    assert_eq!(table.find_ready(1, &r3), None);

    table.note_ready(1, r1, false);
    table.note_ready(1, r2, true);
    table.note_ready(1, r3, true);
    assert_eq!(table.ready_slice().len(), 4);
    assert_eq!(table.find_ready(1, &r2), Some(true));
    assert_eq!(table.find_ready(1, &r3), Some(true));

    // 5th through 16th are retained; 17th+ are capped at 16.
    for i in 4..20usize {
        table.note_ready(1, r(0x2000 + i, 1, false, 0), i % 2 == 0);
    }
    assert_eq!(table.ready_slice().len(), 16);
    assert_eq!(table.find_ready(1, &r(0x2000 + 15, 1, false, 0)), Some(false));
    assert_eq!(table.find_ready(1, &r(0x2000 + 16, 1, false, 0)), None);

    // Advancing epoch clears previous readers while preserving Vec capacity.
    let cap = table.ready_capacity();
    assert_eq!(table.find_ready(2, &r0), None);
    table.note_ready(2, r3, true);
    assert_eq!(table.epoch, 2);
    assert_eq!(table.ready_slice().len(), 1);
    assert_eq!(table.ready_capacity(), cap);
    assert_eq!(table.find_ready(2, &r3), Some(true));
    assert_eq!(table.find_ready(2, &r0), None);
    assert_eq!(table.find_ready(1, &r3), None);
}

#[test]
fn few_dedup_and_eq_preserve_inline_invariant() {
    // Empty and single-element inline dedup.
    let mut a: Few<u32, 4> = Few::default();
    a.dedup();
    assert!(a.is_empty() && a.many.is_empty());
    a.push(9);
    a.dedup();
    assert_eq!(&*a, &[9]);
    assert!(a.many.is_empty());

    // Inline duplicates and exact-boundary inline dedup.
    let mut b: Few<u32, 4> = Few::default();
    for x in [1, 1, 2, 2] {
        b.push(x);
    }
    assert!(b.many.is_empty());
    b.dedup();
    assert_eq!(&*b, &[1, 2]);
    assert!(b.many.is_empty());
    assert_eq!(format!("{b:?}"), "[1, 2]");

    let mut exact: Few<u32, 4> = Few::default();
    for x in [1, 2, 3, 4] {
        exact.push(x);
    }
    assert!(exact.many.is_empty());
    exact.dedup();
    assert_eq!(&*exact, &[1, 2, 3, 4]);
    assert!(exact.many.is_empty());

    // Spilled staying spilled.
    let mut spilled: Few<u32, 4> = Few::default();
    for x in [1, 1, 2, 3, 4, 4, 5] {
        spilled.push(x);
    }
    assert!(!spilled.many.is_empty());
    spilled.dedup();
    assert_eq!(&*spilled, &[1, 2, 3, 4, 5]);
    assert!(!spilled.many.is_empty());

    // Spilled shrinking to exact inline boundary (`len == N`) moves back inline.
    let mut shrink_exact: Few<u32, 4> = Few::default();
    for x in [1, 1, 2, 3, 4] {
        shrink_exact.push(x);
    }
    assert!(!shrink_exact.many.is_empty());
    shrink_exact.dedup();
    assert_eq!(&*shrink_exact, &[1, 2, 3, 4]);
    assert!(shrink_exact.many.is_empty());
    assert_eq!(shrink_exact, exact);
    assert_ne!(shrink_exact, b);
    shrink_exact.push(5);
    assert_eq!(&*shrink_exact, &[1, 2, 3, 4, 5]);
    assert!(!shrink_exact.many.is_empty());
    assert_eq!(shrink_exact, spilled);

    // Spilled all-equal shrinks back inline and stays inline on next push.
    let mut all_eq: Few<u32, 4> = Few::default();
    for _ in 0..7 {
        all_eq.push(7);
    }
    assert!(!all_eq.many.is_empty());
    all_eq.dedup();
    assert_eq!(&*all_eq, &[7]);
    assert!(all_eq.many.is_empty());
    all_eq.push(8);
    assert_eq!(&*all_eq, &[7, 8]);
    assert!(all_eq.many.is_empty());
    assert_ne!(all_eq, b);
}

#[test]
fn host_signature_shares_static_com_pointer_across_threads() {
    use windows::core::Interface;

    if crate::host::host().is_none() {
        return; // no host GPU
    }
    const THREADS: usize = 4;
    const DRAW: u32 = 0;
    const DISPATCH: u32 = 2;

    let barrier = std::sync::Arc::new(std::sync::Barrier::new(THREADS));
    let handles: Vec<_> = (0..THREADS)
        .map(|_| {
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                let draw_first = host_signature(DRAW, 16).expect("draw signature");
                let disp_first = host_signature(DISPATCH, 12).expect("dispatch signature");
                let draw_raw = draw_first.as_raw() as usize;
                let disp_raw = disp_first.as_raw() as usize;
                for _ in 0..32 {
                    let d = host_signature(DRAW, 16).expect("cached draw signature");
                    let c = host_signature(DISPATCH, 12).expect("cached dispatch signature");
                    assert_eq!(d.as_raw() as usize, draw_raw);
                    assert_eq!(c.as_raw() as usize, disp_raw);
                }
                (draw_raw, disp_raw)
            })
        })
        .collect();

    let results: Vec<_> = handles
        .into_iter()
        .map(|h| h.join().expect("worker thread should exit cleanly"))
        .collect();
    let expected = results[0];
    assert_ne!(expected.0, 0);
    assert_ne!(expected.1, 0);
    assert_ne!(expected.0, expected.1);
    for &r in &results[1..] {
        assert_eq!(r, expected);
    }

    // Verify zero COM refcount churn on repeated TLS cache hits.
    let sig = host_signature(DRAW, 16).expect("main thread draw signature");
    assert_eq!(sig.as_raw() as usize, expected.0);
    let refs_before = crate::host::references(sig);
    for _ in 0..64 {
        let hit = host_signature(DRAW, 16).expect("hot draw signature");
        assert_eq!(hit.as_raw() as usize, expected.0);
    }
    assert_eq!(crate::host::references(sig), refs_before);
}

/// Opt-in release microbenchmark comparing per-draw state paths:
/// baseline (`Vec<u32>` + SipHash + `Arc::clone` + 40-byte tuple) vs
/// optimized (`Few<u32, 16>` + `AddressHash` + borrowed `&Arc` + 24-byte `ReadyReader`).
#[test]
#[ignore]
fn draw_zero_alloc_bench() {
    use std::collections::HashMap;
    use std::hash::BuildHasherDefault;
    use std::hint::black_box;
    use std::sync::Arc;
    use std::time::Instant;

    const DRAWS: usize = 250_000;
    let keys: [(usize, u64); 16] =
        std::array::from_fn(|i| (0x7fff_0000usize, 0x1_0000_0000u64 + (i as u64) * 0x1000));
    let shadows: [Arc<u64>; 16] = std::array::from_fn(|i| Arc::new(i as u64 + 1));

    let mut base_map: HashMap<(usize, u64), (u32, Option<Arc<u64>>)> = HashMap::new();
    let mut fast_map: HashMap<
        (usize, u64),
        (u32, Option<Arc<u64>>),
        BuildHasherDefault<crate::host::AddressHash>,
    > = HashMap::default();
    for (i, (&key, shadow)) in keys.iter().zip(&shadows).enumerate() {
        base_map.insert(key, (i as u32, Some(shadow.clone())));
        fast_map.insert(key, (i as u32, Some(shadow.clone())));
    }

    // Baseline loop
    let mut base_ready: Vec<((usize, usize, bool, usize), bool)> = Vec::new();
    let mut base_acc = 0u64;
    let t_base = Instant::now();
    for i in 0..DRAWS {
        // selected indices in tables
        let mut sel: Vec<u32> = vec![3, 1, 3];
        sel.sort_unstable();
        sel.dedup();
        base_acc = base_acc.wrapping_add(u64::from(*sel.last().unwrap_or(&0)));
        // FreshTable::ready epoch refresh (40-byte tuple)
        let reader = (0x8000usize + (i & 3), 6usize, false, 0x5000usize);
        if i & 7 == 0 {
            base_ready.clear();
        }
        if let Some((_, depth)) = base_ready.iter().find(|(r, _)| *r == reader) {
            base_acc = base_acc.wrapping_add(u64::from(*depth));
        } else if base_ready.len() < 16 {
            base_ready.push((reader, false));
        }
        // root_srv_slots SipHash + Arc::clone hit
        let lookup = black_box(keys[i & 15]);
        if let Some((slot, shadow)) = base_map.get(&lookup) {
            let cloned = shadow.clone();
            base_acc = base_acc
                .wrapping_add(u64::from(*slot))
                .wrapping_add(cloned.as_deref().copied().unwrap_or(0));
        }
    }
    black_box(base_acc);
    let base_ns = t_base.elapsed().as_nanos() as f64;

    // Optimized loop
    let mut fast_table = FreshTable::new(0, false, true);
    let mut fast_acc = 0u64;
    let t_fast = Instant::now();
    for i in 0..DRAWS {
        // selected indices in tables (zero heap alloc)
        let mut sel: Few<u32, 16> = Few::default();
        sel.push(3);
        sel.push(1);
        sel.push(3);
        if sel.len() > 1 {
            sel.sort_unstable();
            sel.dedup();
        }
        fast_acc = fast_acc.wrapping_add(u64::from(*sel.last().unwrap_or(&0)));
        // FreshTable::ready packed 24-byte ReadyReader in Vec<ReadyReader>
        let epoch = (i >> 3) as u64 + 1;
        let reader = ReadyReader {
            plan: 0x8000usize + (i & 3),
            tested_depth: 0x5000usize,
            direct_len: 6,
            stores: false,
            image_stores: false,
            depth: false,
        };
        if let Some(depth) = fast_table.find_ready(epoch, &reader) {
            fast_acc = fast_acc.wrapping_add(u64::from(depth));
        } else {
            fast_table.note_ready(epoch, reader, false);
        }
        // root_srv_slots AddressHash + borrowed Arc hit (zero atomic)
        let lookup = black_box(keys[i & 15]);
        if let Some(&(slot, ref shadow)) = fast_map.get(&lookup) {
            fast_acc = fast_acc
                .wrapping_add(u64::from(slot))
                .wrapping_add(shadow.as_deref().copied().unwrap_or(0));
        }
    }
    black_box(fast_acc);
    assert_eq!(base_acc, fast_acc);
    let fast_ns = t_fast.elapsed().as_nanos() as f64;

    println!(
        "Per-draw state ({DRAWS} draws): baseline(Vec+SipHash+Arc::clone+40B)={:.1} ns/draw | zero_alloc(Few+AddressHash+borrow+24B)={:.1} ns/draw | speedup={:.2}x",
        base_ns / DRAWS as f64,
        fast_ns / DRAWS as f64,
        base_ns / fast_ns
    );
}

/// Realistic `--release` pre-screen for `draw/table_cache.rs` + `draw/bind.rs`
/// hot paths scaled to PID 16440's 68.2K calls / 153 lists per frame
/// (warmup + 25 samples, median / p95 / IQR, anti-DCE `black_box`, correctness checks).
#[test]
#[ignore = "perf-screen"]
fn perf_screen_draw_table_hotpath() {
    use super::RecordHash;
    use std::hint::black_box;
    use std::time::Instant;

    const WARMUP: usize = 5;
    const SAMPLES: usize = 25;
    // Per-frame workload scaled to 68.2K calls across 153 lists (~40K fresh-table checks,
    // avg 16 slots/table, ~68.2K direct L1 checks + FreshTable::find_ready checks).
    const FRESH_TABLES_PER_FRAME: usize = 40_000;
    const SLOTS_PER_TABLE: usize = 16;
    const CALLS_PER_FRAME: usize = 68_200;

    // Simulated descriptor heap memory: 32 bytes per slot (64 tables * 16 slots).
    let mut heap_mem = vec![[0u32; 8]; 64 * SLOTS_PER_TABLE];
    for (i, slot) in heap_mem.iter_mut().enumerate() {
        slot[0] = 0x5649_4557; // VIEW_TAG
        slot[1] = (i as u32).wrapping_mul(2654435761);
        slot[2] = (i as u32) & 0xff;
    }
    let base_ptr = heap_mem.as_ptr() as u64;

    // 1. Fresh-table key hashing: baseline (768B MaybeUninit stack spill + serial RecordHash::add)
    //    vs optimized (2-lane RecordHash::hash_slots with zero stack spill).
    let mut base_hash_samples = Vec::with_capacity(SAMPLES);
    let mut opt_hash_samples = Vec::with_capacity(SAMPLES);
    let mut base_checksum = 0u64;
    let mut opt_checksum = 0u64;
    for iter in 0..(WARMUP + SAMPLES) {
        let t0 = Instant::now();
        let mut acc = 0u64;
        for f in 0..FRESH_TABLES_PER_FRAME {
            let table = black_box(base_ptr + ((f & 63) * SLOTS_PER_TABLE * 32) as u64);
            let n = black_box(SLOTS_PER_TABLE as u32);
            let mut rec_words = [const { std::mem::MaybeUninit::<[u32; 3]>::uninit() }; 64];
            let stack_n = (n as usize).min(rec_words.len());
            let mut h = RecordHash::default();
            for (k, dst) in rec_words.iter_mut().enumerate().take(stack_n) {
                let at = table + (k as u64) * 32;
                // SAFETY: `heap_mem` holds 64 * SLOTS_PER_TABLE 32-byte slots.
                let w = unsafe { (at as *const [u32; 3]).read_unaligned() };
                dst.write(w);
                h.add(w);
            }
            acc ^= h.0;
        }
        let base_ns = t0.elapsed().as_nanos() as f64;
        black_box(acc);

        let t1 = Instant::now();
        let mut opt_acc = 0u64;
        for f in 0..FRESH_TABLES_PER_FRAME {
            let table = black_box(base_ptr + ((f & 63) * SLOTS_PER_TABLE * 32) as u64);
            let n = black_box(SLOTS_PER_TABLE as u32);
            // SAFETY: `heap_mem` holds 64 * SLOTS_PER_TABLE 32-byte slots.
            opt_acc ^= unsafe { RecordHash::hash_slots(table, n) };
        }
        let opt_ns = t1.elapsed().as_nanos() as f64;
        black_box(opt_acc);

        if iter >= WARMUP {
            base_hash_samples.push(base_ns);
            opt_hash_samples.push(opt_ns);
            base_checksum = acc;
            opt_checksum = opt_acc;
        }
    }
    assert_ne!(base_checksum, 0);
    assert_ne!(opt_checksum, 0);

    // 2. Direct-table L1 hit path: baseline (4 nested TLS RefCell borrows + 2x watch::changes)
    //    vs optimized (2 L1 TLS RefCell borrows + 1x watch::changes + hoisted TESTED_DEPTH).
    let mut base_l1_samples = Vec::with_capacity(SAMPLES);
    let mut opt_l1_samples = Vec::with_capacity(SAMPLES);
    let mut base_l1_hits = 0u64;
    let mut opt_l1_hits = 0u64;
    for iter in 0..(WARMUP + SAMPLES) {
        let mut l1_buf = [(0u64, 0u64, 0u64); 512];
        let mut l1_tex = [(0u64, 0u64, 0u64, 0usize, 0u8); 1024];
        let watch_hi = crate::watch::changes().rotate_left(32);
        let cur_epoch = 1u64.wrapping_add(watch_hi);
        let cur_w_epoch = 1u64.wrapping_add(watch_hi);
        for slot in 0..64u64 {
            let handle = base_ptr + slot * 32;
            let dkey = (slot << 32) | slot;
            if slot & 1 == 0 {
                l1_buf[super::direct_l1_idx(handle)] = (cur_w_epoch, handle, dkey);
            } else {
                l1_tex[super::direct_tex_l1_idx(handle)] = (cur_epoch, handle, dkey, 0, 0);
            }
        }
        super::SAME_BUF_L1.with_borrow_mut(|dst| *dst = l1_buf);
        super::SAME_TEX_L1.with_borrow_mut(|dst| *dst = l1_tex);

        // Baseline: 4 nested RefCell borrows + 2x watch::changes per draw
        let t0 = Instant::now();
        let mut bhits = 0u64;
        for c in 0..(CALLS_PER_FRAME / 4) {
            let e0 = 1u64.wrapping_add(crate::watch::changes().rotate_left(32));
            let w0 = 1u64.wrapping_add(crate::watch::changes().rotate_left(32));
            super::SAME_BUF_L1.with_borrow_mut(|l1| {
                super::SAME_TEX_L1.with_borrow_mut(|l1t| {
                    super::SAME_ENTRIES.with_borrow_mut(|_| {
                        super::SAME_BUF_ENTRIES.with_borrow_mut(|_| {
                            for k in 0..4u64 {
                                let slot = ((c as u64) * 4 + k) & 63;
                                let handle = black_box(base_ptr + slot * 32);
                                let dkey = black_box((slot << 32) | slot);
                                if l1[super::direct_l1_idx(handle)] == (w0, handle, dkey) {
                                    bhits += 1;
                                    continue;
                                }
                                let te = l1t[super::direct_tex_l1_idx(handle)];
                                if te.0 == e0 && te.1 == handle && te.2 == dkey {
                                    let db = super::TESTED_DEPTH.get();
                                    if te.3 == db.0 {
                                        bhits += 1;
                                    }
                                }
                            }
                        });
                    });
                });
            });
        }
        let base_ns = t0.elapsed().as_nanos() as f64;
        black_box(bhits);

        // Optimized: 2 L1 RefCell borrows + 1x watch::changes + hoisted TESTED_DEPTH
        let t1 = Instant::now();
        let mut ohits = 0u64;
        for c in 0..(CALLS_PER_FRAME / 4) {
            let whi = crate::watch::changes().rotate_left(32);
            let e0 = 1u64.wrapping_add(whi);
            let w0 = 1u64.wrapping_add(whi);
            let db = super::TESTED_DEPTH.get();
            super::SAME_BUF_L1.with_borrow_mut(|l1| {
                super::SAME_TEX_L1.with_borrow_mut(|l1t| {
                    for k in 0..4u64 {
                        let slot = ((c as u64) * 4 + k) & 63;
                        let handle = black_box(base_ptr + slot * 32);
                        let dkey = black_box((slot << 32) | slot);
                        if l1[super::direct_l1_idx(handle)] == (w0, handle, dkey) {
                            ohits += 1;
                            continue;
                        }
                        let te = l1t[super::direct_tex_l1_idx(handle)];
                        if te.0 == e0 && te.1 == handle && te.2 == dkey && te.3 == db.0 {
                            ohits += 1;
                        }
                    }
                });
            });
        }
        let opt_ns = t1.elapsed().as_nanos() as f64;
        black_box(ohits);
        assert_eq!(bhits, ohits);

        if iter >= WARMUP {
            base_l1_samples.push(base_ns);
            opt_l1_samples.push(opt_ns);
            base_l1_hits = bhits;
            opt_l1_hits = ohits;
        }
    }
    assert_eq!(base_l1_hits, opt_l1_hits);
    assert!(opt_l1_hits > 0);

    // 3. FreshTable::find_ready + note_ready hot path (68.2K calls/frame, 95% One-reader hit)
    let mut ft_samples = Vec::with_capacity(SAMPLES);
    let mut ft_hits = 0u64;
    for iter in 0..(WARMUP + SAMPLES) {
        let mut tables: Vec<FreshTable> = (0..64).map(|i| FreshTable::new(i * 16, i & 1 == 0, true)).collect();
        let t0 = Instant::now();
        let mut hits = 0u64;
        for c in 0..CALLS_PER_FRAME {
            let epoch = (c >> 7) as u64 + 1;
            let tbl = &mut tables[c & 63];
            let reader = ReadyReader {
                plan: black_box(0x10000 + (c & 3) * 64),
                tested_depth: 0,
                direct_len: 4,
                stores: false,
                image_stores: false,
                depth: false,
            };
            if let Some(d) = tbl.find_ready(epoch, &reader) {
                hits += 1 + u64::from(d);
            } else {
                tbl.note_ready(epoch, reader, (c & 15) == 0);
            }
        }
        let ns = t0.elapsed().as_nanos() as f64;
        black_box(hits);
        if iter >= WARMUP {
            ft_samples.push(ns);
            ft_hits = hits;
        }
    }
    assert!(ft_hits > 0);

    let stats = |mut s: Vec<f64>| -> (f64, f64, f64) {
        s.sort_by(|a, b| a.total_cmp(b));
        (s[s.len() / 2], s[(s.len() * 95) / 100], s[(s.len() * 3) / 4] - s[s.len() / 4])
    };
    let (bh_med, bh_p95, bh_iqr) = stats(base_hash_samples);
    let (oh_med, oh_p95, oh_iqr) = stats(opt_hash_samples);
    println!(
        "[perf-screen] draw.fresh_hash(40K*16): base med={:.3}ms p95={:.3}ms iqr={:.3}ms ({:.1} ns/op) -> opt med={:.3}ms p95={:.3}ms iqr={:.3}ms ({:.1} ns/op) | speedup={:.2}x",
        bh_med / 1e6, bh_p95 / 1e6, bh_iqr / 1e6, bh_med / FRESH_TABLES_PER_FRAME as f64,
        oh_med / 1e6, oh_p95 / 1e6, oh_iqr / 1e6, oh_med / FRESH_TABLES_PER_FRAME as f64,
        bh_med / oh_med,
    );
    let (bl_med, bl_p95, bl_iqr) = stats(base_l1_samples);
    let (ol_med, ol_p95, ol_iqr) = stats(opt_l1_samples);
    println!(
        "[perf-screen] draw.direct_l1(68.2K): base med={:.3}ms p95={:.3}ms iqr={:.3}ms ({:.1} ns/op) -> opt med={:.3}ms p95={:.3}ms iqr={:.3}ms ({:.1} ns/op) | speedup={:.2}x",
        bl_med / 1e6, bl_p95 / 1e6, bl_iqr / 1e6, bl_med / CALLS_PER_FRAME as f64,
        ol_med / 1e6, ol_p95 / 1e6, ol_iqr / 1e6, ol_med / CALLS_PER_FRAME as f64,
        bl_med / ol_med,
    );
    let (ft_med, ft_p95, ft_iqr) = stats(ft_samples);
    println!(
        "[perf-screen] draw.find_ready(68.2K): opt med={:.3}ms p95={:.3}ms iqr={:.3}ms ({:.1} ns/op)",
        ft_med / 1e6, ft_p95 / 1e6, ft_iqr / 1e6, ft_med / CALLS_PER_FRAME as f64,
    );
}
