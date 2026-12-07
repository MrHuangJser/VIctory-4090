use super::*;
use std::cell::Cell;

/// The pipeline the tests take for one of the bake's.
pub(super) const BAKE: This = 0x1000 as This;

/// What the tests' translation saw: the value of each `TOPOLOGY` call,
/// and whether the title's thread translated it.
static LOG: Mutex<Vec<(u64, bool)>> = Mutex::new(Vec::new());
static TEST_SERIAL: Mutex<()> = Mutex::new(());
thread_local! { static TITLE: Cell<bool> = const { Cell::new(false) }; }

/// [`super::translate`] in the tests: no list is made, the calls are
/// written into [`LOG`].
pub(super) fn translate(_list: This, stream: &[u64]) -> (u64, bool) {
    let (mut i, mut calls, mut closed) = (0, 0, false);
    while i < stream.len() {
        let (op, len) = (stream[i] & 0xffff, (stream[i] >> 16) as usize);
        let w = &stream[i + 1..i + 1 + len];
        i += 1 + len;
        calls += 1;
        if op == CLOSE {
            closed = true;
        } else if op == Plain::TOPOLOGY as u64 {
            held(&LOG).push((w[0], TITLE.get()));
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
