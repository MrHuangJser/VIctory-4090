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
