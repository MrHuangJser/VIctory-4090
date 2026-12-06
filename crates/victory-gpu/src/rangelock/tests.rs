use super::*;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

#[test]
fn ranges_are_joined_sorted_and_apart() {
    assert_eq!(joined(&[(10, 20), (0, 5), (5, 7), (15, 30), (40, 40)]), vec![(0, 7), (10, 30)]);
    assert!(meets((0, 10), (9, 11)) && !meets((0, 10), (10, 11)));
}

#[test]
fn a_reader_apart_from_the_writer_does_not_wait_and_one_that_meets_it_does() {
    let lock = RangeLock::new();
    let w = lock.write(&[(100, 200)]);
    assert!(lock.try_read((0, 100)).is_some());
    assert!(lock.try_read((200, 300)).is_some());
    assert!(lock.try_read((150, 151)).is_none());
    assert!(lock.try_read((0, 101)).is_none());
    assert!(lock.try_read(ALL).is_none());
    drop(w);
    assert!(lock.try_read((150, 151)).is_some());
}

#[test]
fn a_writer_waits_for_readers_that_meet_it_and_not_for_others() {
    let lock = Arc::new(RangeLock::new());
    let apart = lock.read((0, 50));
    let meeting = lock.read((90, 110));
    let done = Arc::new(AtomicBool::new(false));
    let writer = {
        let (lock, done) = (lock.clone(), done.clone());
        std::thread::spawn(move || {
            let _w = lock.write(&[(100, 200)]);
            done.store(true, Ordering::SeqCst);
        })
    };
    std::thread::sleep(Duration::from_millis(50));
    assert!(!done.load(Ordering::SeqCst), "the writer went on past a reader of its range");
    // While it waits, new readers of its range wait too; others do not.
    assert!(lock.try_read((150, 160)).is_none());
    assert!(lock.try_read((300, 400)).is_some());
    drop(meeting);
    writer.join().unwrap();
    assert!(done.load(Ordering::SeqCst));
    drop(apart);
    assert_eq!(lock.readers(), 0);
}

#[test]
fn writers_come_one_at_a_time_even_apart() {
    let lock = Arc::new(RangeLock::new());
    let inside = Arc::new(AtomicU32::new(0));
    let threads: Vec<_> = (0..4)
        .map(|k| {
            let (lock, inside) = (lock.clone(), inside.clone());
            std::thread::spawn(move || {
                for _ in 0..200 {
                    let _w = lock.write(&[(k * 1000, k * 1000 + 10)]);
                    assert_eq!(inside.fetch_add(1, Ordering::SeqCst), 0);
                    std::hint::spin_loop();
                    inside.fetch_sub(1, Ordering::SeqCst);
                }
            })
        })
        .collect();
    threads.into_iter().for_each(|t| t.join().unwrap());
}

fn xorshift(s: &mut u64) -> u64 {
    *s ^= *s << 13;
    *s ^= *s >> 7;
    *s ^= *s << 17;
    *s
}

/// The case the lock is for: pages that a writer takes away and gives
/// back (here: a page's word set to `GAP` for the moment of the change),
/// readers of random ranges that check every page of theirs twice. No
/// reader ever sees a page in its gap, and readers apart from the change
/// went on during it.
#[test]
fn a_reader_never_sees_a_page_in_the_middle_of_a_change() {
    const PAGES: usize = 64;
    const GAP: u64 = u64::MAX;
    let lock = Arc::new(RangeLock::new());
    let pages: Arc<Vec<AtomicU64>> = Arc::new((0..PAGES).map(|_| AtomicU64::new(0)).collect());
    let stop = Arc::new(AtomicBool::new(false));
    let during = Arc::new(AtomicU64::new(0));
    let changing = Arc::new(AtomicBool::new(false));
    let readers: Vec<_> = (0..6u64)
        .map(|k| {
            let (lock, pages, stop, during, changing) =
                (lock.clone(), pages.clone(), stop.clone(), during.clone(), changing.clone());
            std::thread::spawn(move || {
                let mut s = 0x9e37_79b9_7f4a_7c15u64 ^ (k + 1);
                let next = xorshift;
                let mut reads = 0u64;
                while reads < 100 || !stop.load(Ordering::Relaxed) {
                    let a = (next(&mut s) as usize) % PAGES;
                    let n = 1 + (next(&mut s) as usize) % 8;
                    let r = (a, (a + n).min(PAGES));
                    let _held = if next(&mut s).is_multiple_of(4) {
                        match lock.try_read(r) {
                            Some(held) => held,
                            None => continue,
                        }
                    } else {
                        lock.read(r)
                    };
                    if changing.load(Ordering::SeqCst) {
                        during.fetch_add(1, Ordering::Relaxed);
                    }
                    for _ in 0..2 {
                        for p in r.0..r.1 {
                            assert_ne!(pages[p].load(Ordering::SeqCst), GAP, "page {p} read in its gap");
                        }
                        std::hint::spin_loop();
                    }
                    reads += 1;
                }
                reads
            })
        })
        .collect();
    let writers: Vec<_> = (0..2u64)
        .map(|k| {
            let (lock, pages, changing) = (lock.clone(), pages.clone(), changing.clone());
            std::thread::spawn(move || {
                let mut s = 0x2545_f491_4f6c_dd1du64 ^ (k + 7);
                let next = xorshift;
                let started = Instant::now();
                let mut changes = 0;
                while changes < 3000 && started.elapsed() < Duration::from_secs(20) {
                    // One to three ranges at once, as a group of pages.
                    let ranges: Vec<Range> = (0..1 + next(&mut s) % 3)
                        .map(|_| {
                            let a = (next(&mut s) as usize) % PAGES;
                            (a, (a + 1 + (next(&mut s) as usize) % 4).min(PAGES))
                        })
                        .collect();
                    let _w = lock.write(&ranges);
                    changing.store(true, Ordering::SeqCst);
                    for &(a, b) in &ranges {
                        for p in a..b {
                            pages[p].store(GAP, Ordering::SeqCst);
                        }
                    }
                    for _ in 0..20 {
                        std::hint::spin_loop();
                    }
                    for &(a, b) in &ranges {
                        for p in a..b {
                            pages[p].store(changes + 1, Ordering::SeqCst);
                        }
                    }
                    changing.store(false, Ordering::SeqCst);
                    changes += 1;
                }
            })
        })
        .collect();
    writers.into_iter().for_each(|t| t.join().unwrap());
    stop.store(true, Ordering::Relaxed);
    let reads: u64 = readers.into_iter().map(|t| t.join().unwrap()).sum();
    assert!(reads > 600);
    assert!(during.load(Ordering::Relaxed) > 0, "no read went on during a change apart from it");
    assert_eq!(lock.readers(), 0);
}
