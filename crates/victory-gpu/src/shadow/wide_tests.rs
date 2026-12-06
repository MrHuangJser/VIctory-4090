use super::{Job, PIECE, WIDE_JOB, copy_jobs, find_pieces, wide};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

#[cfg(target_arch = "x86_64")]
#[test]
fn streaming_snapshot_preserves_unaligned_edges_and_surrounding_bytes() {
    if !std::is_x86_feature_detected!("avx") {
        return;
    }
    let len = (64 << 10) + 37;
    let src: Vec<u8> = (0..len + 64).map(|i| (i % 251) as u8).collect();
    for offset in [0, 1, 31, 32, 63] {
        let mut dst = vec![0xee; len + 128];
        // SAFETY: AVX is available, and the disjoint slices are valid for len bytes.
        unsafe { super::stream_snapshot(src[3..].as_ptr(), dst[offset..].as_mut_ptr(), len) };
        assert_eq!(&dst[offset..offset + len], &src[3..3 + len]);
        assert!(dst[..offset].iter().chain(&dst[offset + len..]).all(|&b| b == 0xee));
    }
}

#[cfg(target_arch = "x86_64")]
#[test]
#[ignore = "benchmark"]
fn bench_ryzen_snapshot_jobs() {
    if !std::is_x86_feature_detected!("avx") {
        return;
    }
    const SEGMENT: usize = 1 << 20;
    let src = vec![0x5a_u8; 144 * SEGMENT];
    let mut dst = vec![0xa5_u8; src.len()];
    let from = src.as_ptr() as usize;
    let to = dst.as_mut_ptr() as usize;
    let ranges: Vec<_> = (0..src.len()).step_by(SEGMENT).map(|i| (from + i, to + i, SEGMENT)).collect();
    let mut samples = [Vec::new(), Vec::new()];
    for round in 0..12 {
        for mode in [round % 2, 1 - round % 2] {
            let copies = ranges.clone();
            let start = std::time::Instant::now();
            wide(copy_jobs(copies, mode == 1));
            if round > 0 {
                samples[mode].push(start.elapsed());
            }
            std::hint::black_box(&dst);
        }
    }
    assert_eq!(src, dst);
    for (label, mut times) in ["ordinary", "streaming"].into_iter().zip(samples) {
        times.sort_unstable();
        eprintln!("{label}: {:?} per 144 MiB batch (median)", times[times.len() / 2]);
    }
}

/// Waits awake `us` microseconds.
fn busy(us: u64) {
    let began = std::time::Instant::now();
    while (began.elapsed().as_micros() as u64) < us {
        std::hint::spin_loop();
    }
}

#[test]
fn wide_each_scoped_visits_every_index_once_and_handles_nesting() {
    for &(len, grain) in &[(0, 1), (1, 1), (7, 8), (64, 1), (1000, 8), (1003, 13)] {
        let hits: Vec<AtomicUsize> = (0..len).map(|_| AtomicUsize::new(0)).collect();
        super::wide_each_scoped(len, grain, &|lo, hi| {
            for slot in &hits[lo..hi] {
                slot.fetch_add(1, Ordering::Relaxed);
            }
        });
        for (i, slot) in hits.iter().enumerate() {
            assert_eq!(slot.load(Ordering::Relaxed), 1, "len={len} grain={grain} index={i}");
        }
    }
    // Nested calls from multiple outer workers concurrently must all run via
    // the multi-slot `SubPool` without deadlocking or losing any index.
    let nested_hits: Vec<AtomicUsize> = (0..256).map(|_| AtomicUsize::new(0)).collect();
    super::wide_each_scoped(8, 1, &|outer_lo, outer_hi| {
        for outer in outer_lo..outer_hi {
            let base = outer * 32;
            super::wide_each_scoped(32, 2, &|a, b| {
                for slot in &nested_hits[base + a..base + b] {
                    slot.fetch_add(1, Ordering::Relaxed);
                }
            });
        }
    });
    for (i, slot) in nested_hits.iter().enumerate() {
        assert_eq!(slot.load(Ordering::Relaxed), 1, "nested index {i}");
    }
}

/// What a pass costs beyond its work (`VICTORY_PASSES_HOT`): passes of
/// as many pieces as there are threads, each 20 us of work, with 300 us
/// of the submitting thread's own work between them (as between a
/// submission's passes), as before (the helpers asleep between passes)
/// and with the helpers kept awake. Run with `cargo test --release -p
/// victory-gpu -- --ignored --nocapture pass_overhead`.
#[test]
#[ignore = "benchmark"]
fn pass_overhead() {
    const WORK: u64 = 20;
    const PASSES: usize = 400;
    let pieces = super::wide_threads() + 1;
    // `VICTORY_BENCH_LOAD=n`: n threads busy beside, as the title's are.
    let load: usize = std::env::var("VICTORY_BENCH_LOAD").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let busy_threads: Vec<_> = (0..load)
        .map(|_| {
            let stop = stop.clone();
            std::thread::spawn(move || {
                let mut x = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    for i in 0..10_000u64 {
                        x = std::hint::black_box(x.wrapping_mul(31).wrapping_add(i));
                    }
                }
            })
        })
        .collect();
    for (name, hot) in [("as before", 0), ("helpers hot", 2000)] {
        super::set_passes_hot(Some(hot));
        let _hot = super::hot();
        let mut took: Vec<f64> = Vec::with_capacity(PASSES);
        for _ in 0..PASSES {
            busy(300);
            let began = std::time::Instant::now();
            super::wide_each(pieces, |_| busy(WORK));
            took.push(began.elapsed().as_secs_f64() * 1e6 - WORK as f64);
        }
        took.sort_by(f64::total_cmp);
        let mean = took.iter().sum::<f64>() / PASSES as f64;
        println!(
            "{name} ({load} threads busy beside): {pieces} pieces of {WORK} us on {} threads and this one: beyond the work \
             {mean:.1} us a pass in the mean, median {:.1}, p90 {:.1}; for 24 passes {:.2} ms",
            super::wide_threads(),
            took[PASSES / 2],
            took[PASSES * 9 / 10],
            mean * 24.0 / 1000.0
        );
    }
    super::set_passes_hot(None);
    stop.store(true, Ordering::Relaxed);
    busy_threads.into_iter().for_each(|t| t.join().unwrap());
}

/// With the helpers kept awake ([`super::hot`]), every job still runs
/// once, and `wide` returns only when all have.
#[test]
fn hot_helpers_run_every_job() {
    super::set_passes_hot(Some(2000));
    let hot = super::hot();
    for n in [2usize, 3, 7, 40, 1000] {
        let done = Arc::new(AtomicUsize::new(0));
        let seen = done.clone();
        super::wide_each(n, move |_| {
            seen.fetch_add(1, Ordering::Relaxed);
        });
        assert_eq!(done.load(Ordering::Relaxed), n);
    }
    drop(hot);
    super::set_passes_hot(None);
}

/// Every job runs once, however many there are, and `wide` returns
/// only when all have.
#[test]
fn all_jobs_run_before_wide_returns() {
    for n in [0usize, 1, 2, 7, 300] {
        let ran = Arc::new(AtomicUsize::new(0));
        let jobs: Vec<Job> = (0..n)
            .map(|i| {
                let ran = ran.clone();
                Box::new(move || {
                    ran.fetch_add(i + 1, Ordering::Relaxed);
                }) as Job
            })
            .collect();
        wide(jobs);
        assert_eq!(ran.load(Ordering::Relaxed), n * (n + 1) / 2, "{n} jobs");
    }
}

/// Copies cut into jobs copy every byte once: long ones, short ones
/// and empty ones.
#[test]
fn copies_cut_into_jobs_copy_the_same_bytes() {
    let len = 3 * WIDE_JOB + 12345;
    let src: Vec<u8> = (0..len).map(|i| (i * 31 + i / 977) as u8).collect();
    let mut dst = vec![0u8; len];
    let (s, d) = (src.as_ptr() as usize, dst.as_mut_ptr() as usize);
    // Ranges of the buffer, each to the same offsets of the other.
    let cuts = [0, 1, 1, 4096, 70_000, WIDE_JOB + 3, 2 * WIDE_JOB + 3, 2 * WIDE_JOB + 9, len];
    let copies: Vec<(usize, usize, usize)> = cuts.windows(2).map(|w| (s + w[0], d + w[0], w[1] - w[0])).collect();
    let jobs = copy_jobs(copies, false);
    assert!(jobs.len() >= 3);
    wide(jobs);
    assert!(src == dst);
}

/// The pieces found on several threads are the ones a walk piece by
/// piece finds, for copies that start anywhere in a 64 KiB piece of
/// title memory and ranges that start and end anywhere.
#[test]
fn pieces_found_wide_are_those_found_one_by_one() {
    let len = 5 * WIDE_JOB / 2 + 777;
    let old: Vec<u8> = (0..len).map(|i| (i * 7 + i / 513) as u8).collect();
    let mut now = old.clone();
    // Changes: single bytes at piece edges, a run across two pieces,
    // the last byte, and nothing in between.
    for at in [0usize, 1, PIECE - 1, PIECE, 3 * PIECE + 5, WIDE_JOB - 1, WIDE_JOB, WIDE_JOB + PIECE / 2, 2 * WIDE_JOB + 9, len - 1] {
        now[at] ^= 0x5a;
    }
    for byte in &mut now[9 * PIECE - 40..9 * PIECE + 40] {
        *byte ^= 0x01;
    }
    let (data, before) = (now.as_ptr() as usize, old.as_ptr() as usize);
    let mut scans = Vec::new();
    let mut wanted = Vec::new();
    for start in [0usize, 4096, PIECE - 16, 0xd_b790_df00] {
        for (from, to) in [(0, len), (0, 1), (1, 2), (PIECE - 1, PIECE + 1), (3 * PIECE, 3 * PIECE), (12345, len - 1), (WIDE_JOB - 3, 2 * WIDE_JOB + 10)] {
            scans.push((data, before, start, from, to));
            let mut pieces = Vec::new();
            let mut at = from;
            while at < to {
                let n = (PIECE - (start + at) % PIECE).min(to - at);
                if now[at..at + n] != old[at..at + n] {
                    pieces.push((at, n));
                }
                at += n;
            }
            wanted.push(pieces);
        }
    }
    // A scan of nothing (a range whose snapshot is gone).
    scans.push((0, 0, 0, 0, 0));
    wanted.push(Vec::new());
    assert_eq!(find_pieces(scans), wanted);
}
