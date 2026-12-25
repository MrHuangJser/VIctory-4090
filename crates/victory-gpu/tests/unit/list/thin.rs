use super::*;
use std::cell::Cell;

/// The pipeline the tests take for one of the bake's.
pub(super) const BAKE: This = 0x1000 as This;

/// What the tests' translation saw: the value of each `TOPOLOGY` call,
/// and whether the title's thread translated it.
static LOG: Mutex<Vec<(u64, bool)>> = Mutex::new(Vec::new());
static TEST_SERIAL: Mutex<()> = Mutex::new(());
/// Optional synthetic translation cost mode (0 = off, >0 = busy-spin scale ns/unit).
static SIM_COST_SCALE_NS: AtomicU64 = AtomicU64::new(0);
thread_local! { static TITLE: Cell<bool> = const { Cell::new(false) }; }

#[inline]
fn spin_ns(ns: u64) {
    if ns == 0 {
        return;
    }
    let start = std::time::Instant::now();
    let target = std::time::Duration::from_nanos(ns);
    while start.elapsed() < target {
        std::hint::spin_loop();
    }
}

/// [`super::translate`] in the tests: no list is made, the calls are
/// written into [`LOG`].
pub(super) fn translate(_list: This, stream: &[u64]) -> (u64, bool) {
    let scale = SIM_COST_SCALE_NS.load(Relaxed);
    let (mut i, mut calls, mut closed) = (0, 0, false);
    let mut dirty_compute_table = false;
    while i < stream.len() {
        let (op, len) = (stream[i] & 0xffff, (stream[i] >> 16) as usize);
        let w = &stream[i + 1..i + 1 + len];
        i += 1 + len;
        calls += 1;
        if op == RESET {
            dirty_compute_table = false;
            if scale > 0 {
                spin_ns(scale * 3);
            }
        } else if op == SOFT_RESET {
            dirty_compute_table = false;
            if scale > 0 {
                spin_ns(scale / 5);
            }
        } else if op == CLOSE {
            closed = true;
            if scale > 0 {
                spin_ns(scale * 2);
            }
        } else if op == Plain::TOPOLOGY as u64 {
            if scale == 0 {
                held(&LOG).push((w[0], TITLE.get()));
            }
        } else if op == Plain::COMPUTE_TABLE as u64 {
            dirty_compute_table = true;
        } else if scale > 0 {
            let weight = work_op_weight(op, w, dirty_compute_table);
            if weight > 0 {
                if op == Plain::DISPATCH as u64 || op == Plain::DISPATCH_X as u64 {
                    dirty_compute_table = false;
                }
                spin_ns(scale * weight as u64);
            }
        }
    }
    (calls, closed)
}

/// A list that binds a pipeline of the bake is translated at the
/// title's calls from there on, after what it and other lists handed
/// over before, and written down again once it binds another; the
/// other lists are not.
#[test]
fn a_bake_is_translated_at_the_call_after_what_came_before() {
    let _guard = held(&TEST_SERIAL);
    held(&LOG).clear();
    TITLE.set(true);
    let stop = Arc::new(AtomicBool::new(false));
    // A slow thread of ours.
    let worker = {
        let stop = stop.clone();
        std::thread::spawn(move || {
            loop {
                let next = {
                    let ready = held(&READY);
                    let (mut ready, _) = WORK
                        .wait_timeout_while(ready, std::time::Duration::from_millis(10), |r| r.is_empty())
                        .unwrap_or_else(|e| e.into_inner());
                    ready.pop_front()
                };
                match next {
                    Some(r) => {
                        std::thread::sleep(std::time::Duration::from_millis(20));
                        r.run();
                    }
                    None if stop.load(Acquire) => break,
                    None => {}
                }
            }
        })
    };
    let topology = Plain::TOPOLOGY as u64;
    let (mut a, mut b) = (Front::default(), Front::default());
    a.begin_with_defer(0, std::ptr::null(), false);
    b.begin_with_defer(0, std::ptr::null(), false);
    b.put(topology, &[1]);
    b.hand_over();
    a.put(topology, &[2]);
    assert!(held(&LOG).is_empty());
    a.bound(bakes(BAKE));
    {
        let mut log = held(&LOG).clone();
        log.sort();
        assert_eq!(log, [(1, false), (2, false)]);
    }
    a.put(topology, &[3]);
    assert_eq!(held(&LOG).last(), Some(&(3, true)));
    b.put(topology, &[4]);
    a.bound(bakes(std::ptr::null()));
    a.put(topology, &[5]);
    assert_eq!(held(&LOG).len(), 3);
    a.close();
    b.close();
    a.recording.as_ref().unwrap().wait();
    b.recording.as_ref().unwrap().wait();
    let log = held(&LOG).clone();
    assert_eq!(log.len(), 5);
    assert!(log[3..].contains(&(4, false)) && log[3..].contains(&(5, false)));
    stop.store(true, Release);
    worker.join().unwrap();
}

/// With submit-deferred translation (`VICTORY_THIN_AT_SUBMIT=1`), chunks
/// written during recording and `close()` stay queued on the recording and
/// are not translated until submission (`kick`).
#[test]
fn deferred_recording_waits_for_submit_before_translating() {
    let _guard = held(&TEST_SERIAL);
    held(&LOG).clear();
    let before_len = 0;
    let stop = Arc::new(AtomicBool::new(false));
    let worker = {
        let stop = stop.clone();
        std::thread::spawn(move || {
            loop {
                let next = {
                    let ready = held(&READY);
                    let (mut ready, _) = WORK
                        .wait_timeout_while(ready, std::time::Duration::from_millis(5), |r| r.is_empty())
                        .unwrap_or_else(|e| e.into_inner());
                    ready.pop_front()
                };
                match next {
                    Some(r) => r.run(),
                    None if stop.load(Acquire) => break,
                    None => {}
                }
            }
        })
    };
    let topology = Plain::TOPOLOGY as u64;
    let mut f = Front::default();
    f.begin_with_defer(0, std::ptr::null(), true);
    f.put(topology, &[42]);
    f.hand_over();
    f.put(topology, &[99]);
    f.close();
    let rec = f.recording.as_ref().unwrap().clone();
    // Give the worker ample time to pick up work if it were erroneously queued.
    std::thread::sleep(std::time::Duration::from_millis(25));
    assert!(!rec.done(), "deferred recording must not translate before submit");
    assert!(
        !held(&LOG)[before_len..].iter().any(|&(v, _)| v == 42 || v == 99),
        "deferred calls must not run before submit"
    );
    // Submission kicks the recording onto READY.
    rec.kick();
    rec.wait();
    assert!(rec.done());
    let tail: Vec<u64> = held(&LOG)[before_len..].iter().map(|&(v, _)| v).collect();
    assert!(tail.contains(&42) && tail.contains(&99));
    stop.store(true, Release);
    worker.join().unwrap();
}

/// Every method of the tables that records is written down too: what is
/// left in both tables alike records nothing.
#[test]
fn every_recording_method_is_written_down() {
    const NOTHING: [usize; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 28, 29, 33, 34, 73, 99, 124];
    let mine: Vec<usize> = MINE.iter().map(|m| m.0).collect();
    for (slot, _) in METHODS.iter().chain(MORE_METHODS.iter()) {
        assert!(mine.contains(slot) != NOTHING.contains(slot), "slot {slot}");
    }
    for &slot in &mine {
        assert!(
            METHODS.iter().chain(MORE_METHODS.iter()).any(|m| m.0 == slot),
            "slot {slot} is written down and not there"
        );
    }
}

/// Arguments come out of a stream as they went in.
#[test]
fn a_stream_gives_back_what_was_written() {
    let mut f = Front::default();
    f.recording = Some(Arc::new(Recording::new(0, 0)));
    f.put(Plain::DRAW_INDEXED as u64, &[3, 1, 0, Word::word(-7i32), 5]);
    let viewport = [1.0f32, 2.0, 3.0, 4.0, 0.0, 1.0];
    f.put_with(VIEWPORTS, &[1], &[bytes_of(viewport.as_ptr(), 6)]);
    f.put_with(COMPUTE_CONSTANTS, &[4 | 2 << 32, 3], &[bytes_of([7u32, 8, 9].as_ptr(), 3)]);
    let s = std::mem::take(&mut f.words);
    assert_eq!((s[0] & 0xffff, s[0] >> 16), (Plain::DRAW_INDEXED as u64, 5));
    assert_eq!(<i32 as Word>::unword(s[4]), -7);
    let w = &s[6..];
    assert_eq!((w[0] & 0xffff, w[0] >> 16, w[1]), (VIEWPORTS, 4, 1));
    // SAFETY: what was written just now.
    assert_eq!(unsafe { *at::<[f32; 6]>(&w[1..], 1, 1) }, viewport);
    let w = &w[5..];
    assert_eq!((w[0] & 0xffff, w[0] >> 16), (COMPUTE_CONSTANTS, 4));
    // SAFETY: as above.
    assert_eq!(unsafe { *at::<[u32; 3]>(&w[1..], 2, 3) }, [7, 8, 9]);
    assert!(at::<u32>(&w[1..], 2, 0).is_null());
}

/// Work of ours written down in a stream is taken out of it once: run
/// on the list the stream is translated on, or dropped unrun when the
/// recording was let go of (or there is no host list).
#[test]
fn external_work_is_taken_out_once() {
    use std::sync::atomic::AtomicUsize;
    struct Counted(Arc<AtomicUsize>);
    impl Drop for Counted {
        fn drop(&mut self) {
            self.0.fetch_add(1, Relaxed);
        }
    }
    let dropped = Arc::new(AtomicUsize::new(0));
    let ran = Arc::new(AtomicUsize::new(0));
    let make = || -> super::super::External {
        let guard = Counted(dropped.clone());
        let ran = ran.clone();
        Box::new(move |_| {
            let _kept = &guard;
            ran.fetch_add(1, Relaxed);
            true
        })
    };
    let mut f = Front::default();
    f.recording = Some(Arc::new(Recording::new(0, 0)));
    f.put(EXTERNAL, &[Box::into_raw(Box::new(make())) as u64]);
    f.put(Plain::TOPOLOGY as u64, &[4]);
    f.put(EXTERNAL, &[Box::into_raw(Box::new(make())) as u64]);
    let s = std::mem::take(&mut f.words);
    let (calls, closed) = super::translate(std::ptr::null(), &s, || true);
    assert_eq!((calls, closed), (3, false));
    assert_eq!((ran.load(Relaxed), dropped.load(Relaxed)), (0, 2));
    // Not let go of, but without a host list behind it: dropped unrun.
    f.put(EXTERNAL, &[Box::into_raw(Box::new(make())) as u64]);
    let s = std::mem::take(&mut f.words);
    assert_eq!(super::translate(std::ptr::null(), &s, || false), (1, false));
    assert_eq!((ran.load(Relaxed), dropped.load(Relaxed)), (0, 3));
    f.recording = None;
}

/// A view's record is the one at the call, also if its slot is written
/// again right after.
#[test]
#[allow(unused_assignments)] // slot[1] is written only to show the record keeps what was there at the call
fn a_target_is_the_one_at_the_call() {
    let mut slot = [0x5256_5476u64, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
    let kept = record(slot.as_ptr() as u64);
    std::hint::black_box(&mut slot)[1] = 99;
    assert_eq!(kept[1], 2);
    assert_eq!(record(0), [0; RECORD]);
}

#[test]
fn ready_pool_prefers_home_lane_and_steals_from_fullest() {
    let mut pool = ReadyPool::new();
    pool.ensure_lanes(4);
    let r0a = Arc::new(Recording::new(0, 0));
    let r0b = Arc::new(Recording::new(0, 0));
    let r2a = Arc::new(Recording::new(0, 2));
    pool.push(r0a.clone(), true);
    pool.push(r0b.clone(), true);
    pool.push(r2a.clone(), true);
    // Worker 2 pops its own home recording first.
    let got2 = pool.pop_for(2, true).unwrap();
    assert!(Arc::ptr_eq(&got2, &r2a));
    // Worker 1 (empty home lane) steals from the fullest sibling (lane 0 front).
    let stolen = pool.pop_for(1, true).unwrap();
    assert!(Arc::ptr_eq(&stolen, &r0a));
    // Worker 0 pops its remaining home recording.
    let got0 = pool.pop_for(0, true).unwrap();
    assert!(Arc::ptr_eq(&got0, &r0b));
    assert!(pool.is_empty());
}

#[test]
fn ready_pool_pop_matching_and_small_ahead_respect_weights_and_seq() {
    let mut pool = ReadyPool::new();
    pool.ensure_lanes(4);
    let r_light = Arc::new(Recording::new(0, 0));
    r_light.weight.store(30, Relaxed);
    r_light.submit_seq.store(10, Relaxed);
    let r_heavy = Arc::new(Recording::new(0, 2));
    r_heavy.weight.store(300, Relaxed);
    r_heavy.submit_seq.store(10, Relaxed);
    let r_ahead_small = Arc::new(Recording::new(0, 1));
    r_ahead_small.weight.store(80, Relaxed);
    r_ahead_small.submit_seq.store(12, Relaxed);
    let r_ahead_big = Arc::new(Recording::new(0, 3));
    r_ahead_big.weight.store(500, Relaxed);
    r_ahead_big.submit_seq.store(11, Relaxed);
    pool.push(r_light.clone(), true);
    pool.push(r_heavy.clone(), true);
    pool.push(r_ahead_small.clone(), true);
    pool.push(r_ahead_big.clone(), true);

    // `pop_matching` respects `max_weight` and selects the heaviest eligible blocking recording first.
    let targets = [r_light.clone(), r_heavy.clone()];
    let p_cap = pool.pop_matching(&targets, 80).unwrap();
    assert!(Arc::ptr_eq(&p_cap, &r_light));
    assert!(pool.pop_matching(&targets, 80).is_none());
    let p1 = pool.pop_matching(&targets, usize::MAX).unwrap();
    assert!(Arc::ptr_eq(&p1, &r_heavy));
    assert!(pool.pop_matching(&targets, usize::MAX).is_none());

    // `pop_small_ahead` skips `r_ahead_big` (weight 500 > 120) and picks `r_ahead_small`.
    let p3 = pool.pop_small_ahead(16, 120).unwrap();
    assert!(Arc::ptr_eq(&p3, &r_ahead_small));
    assert!(pool.pop_small_ahead(16, 120).is_none());
    // `r_ahead_big` remains in the pool for normal CCD1 workers.
    assert!(!pool.is_empty());
}

#[test]
fn coalesce_recordings_merges_small_direct_lists_with_soft_reset_and_respects_barriers() {
    let make_rec = |kind: u32, pipeline: u64, ops: usize, barrier_op: Option<u64>, tag: u64| -> Arc<Recording> {
        let mut f = Front::default();
        f.begin_with_defer(kind, pipeline as This, true);
        f.put(Plain::TOPOLOGY as u64, &[tag]);
        if let Some(op) = barrier_op {
            f.put(op, &[0, 0, 0]);
        }
        for _ in 0..ops {
            f.put(Plain::DRAW as u64, &[3, 1, 0, 0]);
        }
        f.close();
        f.submitted = true;
        f.recording.take().unwrap()
    };

    // Case 1: 4 tiny lists (<= 12 ops) separated by a WAIT_VALUE barrier list and a copy-queue list.
    // Lists 0 & 1 merge with SOFT_RESET; list 2 (WAIT_VALUE) is a barrier; lists 3 & 4 merge; list 5 (copy) stays separate.
    let r0 = make_rec(0, 0x10, 4, None, 100);
    let r1 = make_rec(0, 0x20, 5, None, 101);
    let r2 = make_rec(0, 0x30, 2, Some(Plain::WAIT_VALUE as u64), 102);
    let r3 = make_rec(0, 0x40, 3, None, 103);
    let r4 = make_rec(0, 0x50, 4, None, 104);
    let r5 = make_rec(3, 0x60, 2, None, 105);

    let merged = coalesce_recordings(vec![
        (r0, true),
        (r1, true),
        (r2, true),
        (r3, true),
        (r4, true),
        (r5, true),
    ]);
    assert_eq!(merged.len(), 4, "expected [0+1, 2, 3+4, 5]");

    // Inspect exact opcodes & pipeline args of merged[0] (r0 + SOFT_RESET(0x20) + r1 + CLOSE).
    let words0: Vec<u64> = held(&merged[0].inner)
        .chunks
        .iter()
        .flat_map(|c| c.iter().copied())
        .collect();
    let mut seq = Vec::new();
    let mut i = 0;
    while i < words0.len() {
        let (op, len) = (words0[i] & 0xffff, (words0[i] >> 16) as usize);
        let arg0 = if len > 0 { words0[i + 1] } else { 0 };
        seq.push((op, arg0));
        i += 1 + len;
    }
    assert_eq!(seq.first(), Some(&(RESET, 0x10)));
    assert_eq!(seq.last(), Some(&(CLOSE, 0)));
    assert_eq!(seq.iter().filter(|&&(op, _)| op == RESET).count(), 1);
    assert_eq!(seq.iter().filter(|&&(op, _)| op == CLOSE).count(), 1);
    assert!(seq.contains(&(SOFT_RESET, 0x20)), "second list must begin with SOFT_RESET(0x20): {seq:?}");
    let topos: Vec<u64> = seq.iter().filter(|&&(op, _)| op == Plain::TOPOLOGY as u64).map(|&(_, a)| a).collect();
    assert_eq!(topos, vec![100, 101]);

    // Case 2: Parallelism floor — 4 medium lists (25 draws each, > TINY_COST) stay separate
    // when total recordings <= PARALLEL_FLOOR (8) so all cores run them in parallel.
    let med: Vec<(Arc<Recording>, bool)> = (0..4).map(|k| (make_rec(0, k, 25, None, k), true)).collect();
    let kept = coalesce_recordings(med);
    assert_eq!(kept.len(), 4, "4 medium lists should stay parallel when <= PARALLEL_FLOOR");

    // Case 3: 16 small-medium draw lists (20 draws each, total_cost=320 -> adaptive cap=40)
    // exceed PARALLEL_FLOOR (8) and coalesce cleanly into balanced pairs (8 groups).
    let many: Vec<(Arc<Recording>, bool)> = (0..16).map(|k| (make_rec(0, k, 20, None, k), true)).collect();
    let packed = coalesce_recordings(many);
    assert!(packed.len() <= 10 && packed.len() >= 8, "16 draw lists should coalesce to 8..=10 balanced groups, got {}", packed.len());
}

#[test]
fn weighted_coalesce_never_merges_heavy_dispatch_or_indirect_lists() {
    let make_dispatch_list = |dispatches: usize, tag: u64| -> Arc<Recording> {
        let mut f = Front::default();
        f.begin_with_defer(0, tag as This, true);
        for k in 0..dispatches {
            f.put(Plain::COMPUTE_TABLE as u64, &[0, k as u64]);
            f.put(Plain::DISPATCH as u64, &[8, 8, 1]);
        }
        f.close();
        f.submitted = true;
        f.recording.take().unwrap()
    };
    let make_ei_list = |count: usize, tag: u64| -> Arc<Recording> {
        let mut f = Front::default();
        f.begin_with_defer(0, tag as This, true);
        for _ in 0..count {
            f.put(Plain::EXECUTE_INDIRECT as u64, &[0, 1, 0, 0, 0, 0]);
        }
        f.close();
        f.submitted = true;
        f.recording.take().unwrap()
    };

    // 10 lists each with 10 table-switching Dispatches (cost=50 > MAX_SINGLE_COST=30):
    // weighted coalescing MUST keep all 10 separate, whereas opt44 unweighted merged them.
    let disp_lists: Vec<(Arc<Recording>, bool)> = (0..10).map(|k| (make_dispatch_list(10, k), true)).collect();
    let kept_disp = coalesce_recordings_with(disp_lists, CoalescePolicy::WEIGHTED);
    assert_eq!(kept_disp.len(), 10, "heavy Dispatch lists must never be serialized together");

    // 10 lists each with 12 ExecuteIndirect ops (cost=36 > MAX_SINGLE_COST=30): stay separate.
    let ei_lists: Vec<(Arc<Recording>, bool)> = (0..10).map(|k| (make_ei_list(12, k), true)).collect();
    let kept_ei = coalesce_recordings_with(ei_lists, CoalescePolicy::WEIGHTED);
    assert_eq!(kept_ei.len(), 10, "heavy ExecuteIndirect lists must never be serialized together");
}

#[test]
fn ready_pool_steals_heaviest_head_before_longer_tiny_lane() {
    let mut pool = ReadyPool::new();
    pool.ensure_lanes(4);
    let tiny1 = Arc::new(Recording::new(0, 0));
    tiny1.weight.store(4, Relaxed);
    let tiny2 = Arc::new(Recording::new(0, 0));
    tiny2.weight.store(4, Relaxed);
    let tiny3 = Arc::new(Recording::new(0, 0));
    tiny3.weight.store(4, Relaxed);
    let heavy = Arc::new(Recording::new(0, 2));
    heavy.weight.store(400, Relaxed);
    pool.push(tiny1, true);
    pool.push(tiny2, true);
    pool.push(tiny3, true);
    pool.push(heavy.clone(), true);

    // Worker 1 has an empty home lane; lane 0 has 3 tiny items (len=3, weight=4)
    // while lane 2 has 1 heavy monster (len=1, weight=400). Weight-aware stealing
    // must steal the heavy monster first.
    let stolen = pool.pop_for_mode(1, true, true).unwrap();
    assert!(Arc::ptr_eq(&stolen, &heavy), "must steal heaviest head before longer tiny lane");
}

/// Synthetic `--release` pre-screen benchmark comparing `baseline_legacy`,
/// `opt44_unweighted_coal`, `weighted_static_coal`, and `adaptive_weighted_coal`
/// (with head-weight stealing + cost LPT) on an 8-worker `data-road` workload.
#[test]
#[ignore = "benchmark"]
fn bench_thin_scheduler_makespan() {
    let _guard = held(&TEST_SERIAL);
    const THREADS: usize = 8;
    const FRAMES: usize = 50;
    const SCALE_NS: u64 = 2_600;
    SIM_COST_SCALE_NS.store(SCALE_NS, Relaxed);

    #[derive(Clone, Copy)]
    struct Mode {
        name: &'static str,
        coalesce: Option<CoalescePolicy>,
        steal_by_weight: bool,
        sort_by_cost: bool,
    }

    let modes = [
        Mode {
            name: "baseline_legacy",
            coalesce: None,
            steal_by_weight: false,
            sort_by_cost: false,
        },
        Mode {
            name: "opt44_unweighted_coal",
            coalesce: Some(CoalescePolicy::UNWEIGHTED_OPT44),
            steal_by_weight: false,
            sort_by_cost: false,
        },
        Mode {
            name: "adaptive_weighted_coal",
            coalesce: Some(CoalescePolicy::WEIGHTED),
            steal_by_weight: true,
            sort_by_cost: true,
        },
    ];

    let build_list = |kind_idx: usize, seed: usize| -> Arc<Recording> {
        let mut f = Front::default();
        f.begin_with_defer(0, ((seed * 31 + kind_idx) as u64) as This, true);
        match kind_idx {
            // Medium Dispatch/EI list (28 ops, cost ~124: opt44 unweighted accidentally merged these!)
            0 => {
                for k in 0..20 {
                    f.put(Plain::COMPUTE_TABLE as u64, &[0, k as u64]);
                    f.put(Plain::DISPATCH as u64, &[4, 4, 1]);
                }
                for _ in 0..8 {
                    f.put(Plain::EXECUTE_INDIRECT as u64, &[0, 1, 0, 0, 0, 0]);
                }
            }
            // Small draw list (10 Draws, cost=10, ideal for coalescing)
            1 => {
                for _ in 0..10 {
                    f.put(Plain::DRAW as u64, &[3, 1, 0, 0]);
                }
            }
            // Tiny setup/clear/barrier list (2 Draws, cost=2)
            _ => {
                for _ in 0..2 {
                    f.put(Plain::DRAW as u64, &[3, 1, 0, 0]);
                }
            }
        }
        f.close();
        f.submitted = true;
        f.recording.take().unwrap()
    };

    let build_frame_submissions = |frame: usize| -> Vec<Vec<Arc<Recording>>> {
        let mut subs = Vec::with_capacity(10);
        for sub_i in 0..4 {
            let mut s = Vec::new();
            for i in 0..6 { s.push(build_list(0, frame * 1000 + sub_i * 100 + i)); }
            for i in 0..8 { s.push(build_list(2, frame * 1000 + sub_i * 100 + 20 + i)); }
            subs.push(s);
        }
        for sub_i in 4..10 {
            let mut s = Vec::new();
            for i in 0..10 { s.push(build_list(1, frame * 1000 + sub_i * 100 + i)); }
            for i in 0..12 { s.push(build_list(2, frame * 1000 + sub_i * 100 + 20 + i)); }
            subs.push(s);
        }
        subs
    };

    for mode in modes {
        let stop = Arc::new(AtomicBool::new(false));
        let worker_ns = Arc::new(AtomicU64::new(0));
        let max_rec_ns = Arc::new(AtomicU64::new(0));
        held(&READY).ensure_lanes(THREADS);
        let mut workers = Vec::with_capacity(THREADS);
        for wi in 0..THREADS {
            let stop = stop.clone();
            let worker_ns = worker_ns.clone();
            let max_rec_ns = max_rec_ns.clone();
            workers.push(std::thread::spawn(move || {
                loop {
                    let next = {
                        let ready = held(&READY);
                        let (mut ready, _) = WORK
                            .wait_timeout_while(ready, std::time::Duration::from_millis(2), |r| r.is_empty())
                            .unwrap_or_else(|e| e.into_inner());
                        ready.pop_for_mode(wi, true, mode.steal_by_weight)
                    };
                    match next {
                        Some(r) => {
                            let t = std::time::Instant::now();
                            r.run();
                            let dt = t.elapsed().as_nanos() as u64;
                            worker_ns.fetch_add(dt, Relaxed);
                            max_rec_ns.fetch_max(dt, Relaxed);
                        }
                        None if stop.load(Acquire) => break,
                        None => {}
                    }
                }
            }));
        }

        let mut frame_us = Vec::with_capacity(FRAMES);
        let mut total_lists = 0usize;
        for f in 0..(FRAMES + 5) {
            let subs = build_frame_submissions(f);
            if f == 5 {
                worker_ns.store(0, Relaxed);
                max_rec_ns.store(0, Relaxed);
                total_lists = 0;
            }
            let frame_t = std::time::Instant::now();
            for sub in subs {
                let mut staged: Vec<(Arc<Recording>, bool)> = Vec::with_capacity(sub.len());
                for rec in sub {
                    let parts = split_recording(rec);
                    let can_c = mode.coalesce.is_some() && parts.len() == 1;
                    for p in parts {
                        staged.push((p, can_c));
                    }
                }
                let final_recs = if let Some(pol) = mode.coalesce {
                    coalesce_recordings_with(staged, pol)
                } else {
                    staged.into_iter().map(|(r, _)| r).collect()
                };
                if f >= 5 {
                    total_lists += final_recs.len();
                }
                let mut to_sched: Vec<(usize, Arc<Recording>)> = Vec::with_capacity(final_recs.len());
                for r in &final_recs {
                    if let Some(cost_w) = r.mark_ready() {
                        let sort_w = if mode.sort_by_cost { cost_w } else { held(&r.inner).words };
                        to_sched.push((sort_w, r.clone()));
                    }
                }
                if to_sched.len() > 1 {
                    to_sched.sort_unstable_by_key(|a| std::cmp::Reverse(a.0));
                }
                {
                    let mut ready = held(&READY);
                    for (_, r) in to_sched {
                        ready.push(r, true);
                    }
                }
                WORK.notify_all();
                for r in &final_recs {
                    r.wait();
                }
            }
            if f >= 5 {
                frame_us.push(frame_t.elapsed().as_micros() as u64);
            }
        }

        stop.store(true, Release);
        WORK.notify_all();
        for w in workers {
            w.join().unwrap();
        }

        frame_us.sort_unstable();
        let avg_us = frame_us.iter().sum::<u64>() as f64 / frame_us.len() as f64;
        let p50_us = frame_us[frame_us.len() / 2];
        let p95_us = frame_us[(frame_us.len() * 95) / 100];
        let p99_us = frame_us[(frame_us.len() * 99) / 100];
        let avg_lists = total_lists as f64 / FRAMES as f64;
        let avg_worker_ms = worker_ns.load(Relaxed) as f64 / 1_000_000.0 / FRAMES as f64;
        let peak_rec_ms = max_rec_ns.load(Relaxed) as f64 / 1_000_000.0;
        eprintln!(
            "[bench_thin_scheduler] {:24} | makespan avg={:5.2}ms p50={:5.2}ms p95={:5.2}ms p99={:5.2}ms | rec_max={:5.2}ms | lists/f={:5.1} | worker_cpu={:5.2}ms/f",
            mode.name,
            avg_us / 1000.0,
            p50_us as f64 / 1000.0,
            p95_us as f64 / 1000.0,
            p99_us as f64 / 1000.0,
            peak_rec_ms,
            avg_lists,
            avg_worker_ms,
        );
    }

    SIM_COST_SCALE_NS.store(0, Relaxed);
}

#[test]
fn backs_cap_tightens_on_32gb_hosts() {
    assert_eq!(backs_cap_for(true), 192);
    assert_eq!(backs_cap_for(false), 512);
}

#[test]
fn allocator_peak_trigger_detects_spike_above_peak_commands() {
    use crate::host::{ALLOCATOR_PEAK_CMDS, allocator_peak_exceeded};
    assert_eq!(ALLOCATOR_PEAK_CMDS, 8_192);
    assert!(!allocator_peak_exceeded(0, 0));
    assert!(!allocator_peak_exceeded(0, 8_000));
    assert!(!allocator_peak_exceeded(0, ALLOCATOR_PEAK_CMDS));
    assert!(allocator_peak_exceeded(0, ALLOCATOR_PEAK_CMDS + 1));
    // Monotonic title_calls across subsequent lightweight resets stay below threshold.
    assert!(!allocator_peak_exceeded(8_193, 8_193 + 4_000));
    assert!(allocator_peak_exceeded(12_193, 12_193 + 12_000));
}

#[test]
fn ready_pool_prioritizes_older_submission_over_future_home_lane_work() {
    let mut pool = ReadyPool::new();
    pool.ensure_lanes(4);

    let make = |lane: usize, seq: u64, weight: usize| {
        let r = Arc::new(Recording::new(0, lane));
        r.submit_seq.store(seq, Relaxed);
        r.weight.store(weight, Relaxed);
        r
    };

    // Lane 0 (worker 0's home) has a future-frame recording (seq=20, heavy),
    // while lane 2 still has an older submission waiting (seq=10, lighter).
    let future_home = make(0, 20, 500);
    let old_lane2 = make(2, 10, 80);
    let old_lane3 = make(3, 10, 200);
    pool.push(future_home.clone(), true);
    pool.push(old_lane2.clone(), true);
    pool.push(old_lane3.clone(), true);

    // Worker 0 must rescue the oldest submission first (seq=10), preferring the
    // heavier recording within seq=10 (LPT: old_lane3 before old_lane2).
    let first = pool.pop_for(0, true).unwrap();
    assert!(Arc::ptr_eq(&first, &old_lane3));
    let second = pool.pop_for(0, true).unwrap();
    assert!(Arc::ptr_eq(&second, &old_lane2));
    let third = pool.pop_for(0, true).unwrap();
    assert!(Arc::ptr_eq(&third, &future_home));
    assert!(pool.is_empty());
}

#[test]
fn split_recording_splits_compute_lists_preserving_compute_roots() {
    let rec = Arc::new(Recording::new(2, 0));
    let mut stream = Vec::new();
    ShadowState::push_cmd(&mut stream, RESET, &[0x1234]);
    ShadowState::push_cmd(&mut stream, Plain::COMPUTE_TABLE as u64, &[0, 0xAAAA]);
    ShadowState::push_cmd(&mut stream, Plain::COMPUTE_VIEW as u64, &[1, 0xBBBB]);
    for i in 0..420u64 {
        ShadowState::push_cmd(&mut stream, Plain::EXECUTE_INDIRECT as u64, &[1, 1, 2, i * 16, 0, 0]);
    }
    ShadowState::push_cmd(&mut stream, CLOSE, &[]);
    {
        let mut inner = held(&rec.inner);
        inner.words = stream.len();
        inner.chunks.push_back(stream);
        inner.handed = 1;
    }
    let parts = split_recording(rec);
    assert!(parts.len() >= 2, "large compute recording must split, got {}", parts.len());
    for (idx, part) in parts.iter().enumerate() {
        assert_eq!(part.kind, 2);
        let inner = held(&part.inner);
        let words: Vec<u64> = inner.chunks.iter().flatten().copied().collect();
        let mut ops = Vec::new();
        let mut i = 0;
        while i < words.len() {
            let head = words[i];
            let (op, len) = (head & 0xffff, (head >> 16) as usize);
            ops.push((op, words[i + 1..i + 1 + len].to_vec()));
            i += 1 + len;
        }
        assert_eq!(ops.first().unwrap().0, RESET);
        assert_eq!(ops.first().unwrap().1, vec![0x1234]);
        assert_eq!(ops.last().unwrap().0, CLOSE);
        if idx > 0 {
            assert!(ops.iter().any(|(op, w)| *op == Plain::COMPUTE_TABLE as u64 && w == &[0, 0xAAAA]));
            assert!(ops.iter().any(|(op, w)| *op == Plain::COMPUTE_VIEW as u64 && w == &[1, 0xBBBB]));
        }
    }
}

#[test]
fn r1_thin_priority_mode_demand_and_worker_quantum() {
    assert_eq!(WORKER_QUANTUM, 1);
    assert_eq!(demand_mode_for(0, true), PriorityMode::Normal);
    assert_eq!(demand_mode_for(1, true), PriorityMode::Demand);
    assert_eq!(demand_mode_for(3, false), PriorityMode::Normal);
}
