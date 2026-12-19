use super::{PIECE, back_piece, changed_runs, dword_runs, put_changed, word_runs};

/// A piece put back takes the GPU's bytes where the copy changed and
/// the title's everywhere else, reads and writes title memory only from
/// the first change to the last, and its scratch holds that stretch and
/// no more: not the 64 KiB per range it once was.
#[test]
fn a_piece_put_back_reads_only_its_stretch() {
    let old: Vec<u8> = (0..PIECE).map(|i| (i * 7 + i / 251) as u8).collect();
    // The title wrote 7 and 40,000 since the snapshot; the GPU wrote 5,
    // 9 and 40,000 (the GPU's byte wins where both wrote).
    let mut title_memory = old.clone();
    title_memory[7] ^= 0x11;
    title_memory[40_000] ^= 0x22;
    let mut host = old.clone();
    for at in [5, 9] {
        host[at] ^= 0x33;
    }
    let gpu = host.clone();
    let mut scratch = Vec::new();
    let (mut mask, mut runs) = (Vec::new(), Vec::new());
    let mut asked = None;
    let read = |first: usize, into: &mut [u8]| {
        asked = Some((first, into.len()));
        into.copy_from_slice(&title_memory[first..first + into.len()]);
        true
    };
    assert_eq!(back_piece(&mut host, &old, &mut scratch, &mut mask, &mut runs, read), Some((5, 5)));
    assert_eq!(asked, Some((5, 5)));
    let mut wanted = title_memory[5..10].to_vec();
    wanted[0] = gpu[5];
    wanted[4] = gpu[9];
    assert_eq!(scratch, wanted);
    assert_eq!(host[5..10], wanted);
    // Only the GPU's two bytes are written back (upstream #2009).
    assert_eq!(runs, [(0, 1), (4, 1)]);
    // The copy outside the stretch is left as it was.
    assert!(host[..5] == gpu[..5] && host[10..] == gpu[10..]);
    assert!(scratch.capacity() < PIECE / 2, "scratch of {} bytes for a stretch of 5", scratch.capacity());

    // Nothing differs: title memory is not read.
    let mut same = old.clone();
    assert_eq!(back_piece(&mut same, &old, &mut scratch, &mut mask, &mut runs, |_, _| unreachable!()), None);
    // Title memory not there: nothing to write, the copy unchanged.
    let mut host = gpu.clone();
    assert_eq!(back_piece(&mut host, &old, &mut scratch, &mut mask, &mut runs, |_, _| false), None);
    assert!(host == gpu);
    // The GPU wrote what the title holds already: nothing to write.
    let mut title_memory = old.clone();
    title_memory[5] = gpu[5];
    title_memory[9] = gpu[9];
    let mut host = gpu.clone();
    let read = |first: usize, into: &mut [u8]| {
        into.copy_from_slice(&title_memory[first..first + into.len()]);
        true
    };
    assert_eq!(back_piece(&mut host, &old, &mut scratch, &mut mask, &mut runs, read), None);
    // A whole piece changed: the scratch grows to it.
    let mut host: Vec<u8> = old.iter().map(|b| !b).collect();
    assert_eq!(back_piece(&mut host, &old, &mut scratch, &mut mask, &mut runs, |_, into| into.len() == PIECE), Some((0, PIECE)));
    assert_eq!(scratch.len(), PIECE);
}

/// A byte the shader and the title both changed while the GPU ran keeps
/// the title's (the shader computed it from the copy's older data); a
/// byte only the shader changed goes back, and only such bytes are in
/// the runs to write (PalmVIDev e0b70476, upstream #2009).
#[test]
fn a_byte_both_changed_keeps_the_titles_and_only_gpu_bytes_are_written() {
    let old = vec![1u8, 2, 3, 4, 5, 6];
    let mut host = old.clone();
    host[1] = 20; // the GPU alone
    host[3] = 40; // both
    host[4] = 50; // the GPU alone
    let mut title_memory = old.clone();
    title_memory[3] = 44;
    title_memory[5] = 66; // the title alone
    let (mut scratch, mut mask, mut runs) = (Vec::new(), Vec::new(), Vec::new());
    let read = |first: usize, into: &mut [u8]| {
        into.copy_from_slice(&title_memory[first..first + into.len()]);
        true
    };
    assert_eq!(back_piece(&mut host, &old, &mut scratch, &mut mask, &mut runs, read), Some((1, 4)));
    assert_eq!(scratch, [20, 3, 44, 50], "the title's byte where both changed");
    assert_eq!(host[1..5], [20, 3, 44, 50], "the copy takes the result");
    assert_eq!(runs, [(0, 1), (3, 1)], "the GPU's bytes only");
}


/// What shaders wrote reaches a page that is away only while the runtime
/// changes a mapping; a page that stays away loses it, and nothing else.
#[test]
fn a_put_waits_for_a_change_of_mapping() {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_NOACCESS, PAGE_READWRITE, VirtualAlloc, VirtualFree,
    };
    // SAFETY: a reservation of ours, nothing of it committed.
    let at = unsafe { VirtualAlloc(std::ptr::null(), 1 << 16, MEM_RESERVE, PAGE_NOACCESS) } as usize;
    assert_ne!(at, 0);
    put_changed(at, &[0; 64], &[3; 64]);
    let (began, wait) = std::sync::mpsc::channel();
    let change = std::thread::spawn(move || {
        let _changing = crate::watch::title_memory_remapping();
        began.send(()).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(50));
        // SAFETY: the reservation's first page.
        assert!(!unsafe { VirtualAlloc(at as _, 4096, MEM_COMMIT, PAGE_READWRITE) }.is_null());
    });
    wait.recv().unwrap();
    put_changed(at, &[0; 64], &[1; 64]);
    change.join().unwrap();
    // SAFETY: committed by now.
    assert_eq!(unsafe { std::slice::from_raw_parts(at as *const u8, 64) }, [1; 64]);
    // SAFETY: our reservation.
    unsafe { VirtualFree(at as _, 0, MEM_RELEASE) };
}

/// Whole dwords around every changed byte and no other, whatever the
/// alignment; small gaps joined only when asked.
#[test]
fn dword_runs_hold_the_dwords_that_changed() {
    let title: Vec<u8> = (0..200u32).map(|i| (i * 7 + 3) as u8).collect();
    for at in [0x1000usize, 0x1001, 0x1002, 0x1003] {
        for changes in [vec![0], vec![199], vec![5, 6], vec![8, 12, 40, 41, 43, 120]] {
            let mut merged = title.clone();
            for &c in &changes {
                merged[c] ^= 0x55;
            }
            let runs = dword_runs(at, &title, &merged, 0);
            let held: Vec<usize> = runs.iter().flat_map(|&(a, n)| a..a + n).collect();
            let mut expect: Vec<usize> = (0..200).filter(|i| changes.iter().any(|c| (at + c) / 4 == (at + i) / 4)).collect();
            expect.dedup();
            assert_eq!(held, expect, "{at:#x} {changes:?}");
            let joined = dword_runs(at, &title, &merged, 32);
            assert!(joined.len() <= runs.len());
            assert!(runs.iter().all(|r| joined.iter().any(|j| j.0 <= r.0 && r.0 + r.1 <= j.0 + j.1)));
        }
    }
    assert!(dword_runs(0, &title, &title, 0).is_empty());
}

/// The runs hold exactly the bytes that differ: putting them into the
/// old bytes gives the new ones, and no run holds an equal byte.
/// What looking at a page that did not change costs, against the look
/// eight bytes at a time that it was (a frame has some 250 of them, on
/// the submitting thread). Run with `--ignored --nocapture`.
#[test]
#[ignore]
fn runs_of_equal_pages() {
    let (a, b) = (vec![7u8; 64 << 10], vec![7u8; 64 << 10]);
    let eights = || {
        let (now, was) = (std::hint::black_box(&a), std::hint::black_box(&b));
        let mut i = 0;
        while i + 8 <= now.len() && now[i..i + 8] == was[i..i + 8] {
            i += 8;
        }
        std::hint::black_box(i);
    };
    let best = |f: &dyn Fn()| {
        (0..500)
            .map(|_| {
                let t = std::time::Instant::now();
                f();
                t.elapsed().as_secs_f64() * 1e6
            })
            .fold(f64::MAX, f64::min)
    };
    let runs = || drop(std::hint::black_box(changed_runs(std::hint::black_box(&a), std::hint::black_box(&b))));
    println!("64 KiB that are the same: {:.1} us by eights, {:.1} us now", best(&eights), best(&runs));
}

#[test]
fn word_runs_are_the_dword_runs() {
    let mut seed = 7u32;
    let mut random = move || {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        seed >> 8
    };
    for round in 0..200 {
        let n = 4 * (random() as usize % 400);
        let was: Vec<u8> = (0..n).map(|_| random() as u8).collect();
        let mut now = was.clone();
        for _ in 0..random() % 200 {
            if n == 0 {
                break;
            }
            let at = random() as usize % n;
            let len = (random() as usize % 24).min(n - at);
            for b in &mut now[at..at + len] {
                *b = random() as u8;
            }
        }
        assert_eq!(word_runs(0x1000, &now, &was), dword_runs(0x1000, &now, &was, 0), "round {round}");
    }
}

#[test]
fn word_runs_and_update_matches_word_runs_and_copies_exactly() {
    let mut seed = 19u32;
    let mut random = move || {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        seed >> 8
    };
    let check = |at: usize, title: &[u8], was: &[u8], tag: &str| {
        let expected_runs = word_runs(at, title, was);
        let mut held = was.to_vec();
        let got_runs = super::word_runs_and_update(at, title, &mut held);
        assert_eq!(got_runs, expected_runs, "runs mismatch ({tag})");
        assert_eq!(held, title, "updated bytes mismatch ({tag})");
    };
    for round in 0..200 {
        let n = 4 * (random() as usize % 512);
        let was: Vec<u8> = (0..n).map(|_| random() as u8).collect();
        let mut title = was.clone();
        for _ in 0..random() % 200 {
            if n == 0 {
                break;
            }
            let at = random() as usize % n;
            let len = (random() as usize % 32).min(n - at);
            for b in &mut title[at..at + len] {
                *b = random() as u8;
            }
        }
        check(0x1000, &title, &was, &format!("aligned round {round}"));
    }
    // Fallback path: unaligned `at` and odd lengths.
    for &(at, n) in &[(0x1001, 0), (0x1001, 1), (0x1001, 19), (0x1003, 275), (0x1000, 37)] {
        let was: Vec<u8> = (0..n).map(|i| (i * 7 + 3) as u8).collect();
        let title: Vec<u8> = was.iter().enumerate().map(|(i, &b)| if i % 3 == 0 { b ^ 0x5a } else { b }).collect();
        check(at, &title, &was, &format!("fallback at={at:#x} n={n}"));
    }
    // All-differ (exercises 64-word `first + count >= 64` break) and none-differ.
    for &n in &[0usize, 4, 256, 512, 772] {
        let was: Vec<u8> = (0..n).map(|i| i as u8).collect();
        let all_diff: Vec<u8> = was.iter().map(|&b| b ^ 0xff).collect();
        check(0x1000, &all_diff, &was, &format!("all-differ n={n}"));
        check(0x1000, &was, &was, &format!("none-differ n={n}"));
    }
}

#[test]
fn changed_runs_are_exactly_the_bytes_that_differ() {
    let was: Vec<u8> = (0..300u32).map(|i| (i * 13 + 5) as u8).collect();
    for changes in [vec![], vec![0], vec![299], vec![7, 8, 9], vec![7, 9], vec![15, 16, 17, 23, 24, 64, 65, 66, 67, 68, 69, 70, 71, 72, 298, 299]] {
        let mut now = was.clone();
        for &at in &changes {
            now[at] ^= 0x41;
        }
        let runs = changed_runs(&now, &was);
        let mut put = was.clone();
        let mut held = Vec::new();
        for &(at, n) in &runs {
            assert!(n > 0);
            put[at..at + n].copy_from_slice(&now[at..at + n]);
            held.extend(at..at + n);
        }
        assert_eq!(put, now, "{changes:?}");
        assert_eq!(held, changes, "{changes:?}");
        // Runs do not touch: two that did would be one.
        assert!(runs.windows(2).all(|w| w[0].0 + w[0].1 < w[1].0), "{changes:?}");
    }
    assert!(changed_runs(&[], &[]).is_empty());
}

#[test]
fn word_runs_and_update_into_matches_and_never_bridges_gaps() {
    use super::{Shadow, word_runs, word_runs_and_update_into};

    // Single unchanged dword between two dirty dwords MUST remain two separate
    // runs (never bridge gaps — GPU shaders may concurrently write the middle dword).
    let was = vec![0x11u8; 512];
    let mut title = was.clone();
    title[64..68].fill(0xAA);
    title[72..76].fill(0xBB);
    let mut held = was.clone();
    let mut out = Vec::new();
    word_runs_and_update_into(0x1000, &title, &mut held, 0x100, &mut out);
    assert_eq!(out, vec![(0x100 + 64, 4), (0x100 + 72, 4)]);
    assert_eq!(held, title);

    // Multi-sub-span accumulation with all-differ 256 B (`u64::MAX` fast path)
    // and scattered tail, matching `word_runs` + offset shift bit-for-bit.
    let mut held_a = vec![0x22u8; 2048];
    let mut title_a = held_a.clone();
    title_a[0..512].fill(0xCC);
    title_a[1024..1028].fill(0xDD);
    title_a[1536..1552].fill(0xEE);
    let mut out_into = Vec::new();
    for &(off, len) in &[(0usize, 512usize), (1024, 256), (1536, 256)] {
        let exp = word_runs(0x2000 + off, &title_a[off..off + len], &held_a[off..off + len]);
        let before = out_into.len();
        word_runs_and_update_into(
            0x2000 + off,
            &title_a[off..off + len],
            &mut held_a[off..off + len],
            off,
            &mut out_into,
        );
        let got: Vec<(usize, usize)> = out_into[before..].iter().map(|&(r, m)| (r - off, m)).collect();
        assert_eq!(got, exp);
        assert_eq!(&held_a[off..off + len], &title_a[off..off + len]);
    }

    // `ranged_lockfree` returns 0 immediately when `ranged_seq == 0`.
    let shadow = Shadow::unbacked(0x3000_0000, std::ptr::null_mut(), 65536, false);
    assert_eq!(shadow.ranged_lockfree(0x3000_0000, 0x3000_1000), 0);
}

/// Wave 1 pre-screen (`#[ignore = "perf-screen"]`): models PID 16440
/// `under_flights` workload (177 dirty 64 KiB pages, 4 dirty 4 KiB sub-spans
/// per page = 708 sub-spans with ~163 scattered 4–16 B runs/page = ~28,851
/// runs/frame) comparing baseline `word_runs_and_update` + secondary merge
/// vs zero-alloc `word_runs_and_update_into`, plus 22,892 `ranged_lockfree`
/// queries/frame (`ranged_seq == 0` fast return).
#[test]
#[ignore = "perf-screen"]
fn perf_screen_word_runs_and_ranged_lockfree() {
    use super::{Shadow, word_runs_and_update, word_runs_and_update_into};

    const PAGES: usize = 177;
    const SUBS: usize = 4;
    const SUB_LEN: usize = 4096;
    const RUNS_PER_SUB: usize = 41;
    let mut titles: Vec<Vec<u8>> = Vec::with_capacity(PAGES);
    let mut held_init: Vec<Vec<u8>> = Vec::with_capacity(PAGES);
    for p in 0..PAGES {
        let base: Vec<u8> = (0..PIECE).map(|i| ((i.wrapping_mul(31) ^ p) & 0xff) as u8).collect();
        let mut t = base.clone();
        for s in 0..SUBS {
            let sub_off = s * 16384;
            for r in 0..RUNS_PER_SUB {
                let off = sub_off + ((r * 96) & !3).min(SUB_LEN - 16);
                let len = 4 + (r % 4) * 4;
                for b in 0..len {
                    t[off + b] ^= 0x5A;
                }
            }
        }
        titles.push(t);
        held_init.push(base);
    }

    // Correctness check: baseline and zero-alloc candidate produce bit-identical
    // `all_runs` and updated `held` bytes on every page before timing.
    let mut h_base = held_init.clone();
    let mut h_opt = held_init.clone();
    for p in 0..PAGES {
        let mut runs_base = Vec::new();
        let mut runs_opt = Vec::new();
        for s in 0..SUBS {
            let off = s * 16384;
            let sub_runs = word_runs_and_update(
                off,
                &titles[p][off..off + SUB_LEN],
                &mut h_base[p][off..off + SUB_LEN],
            );
            for (r, m) in sub_runs {
                runs_base.push((off + r, m));
            }
            word_runs_and_update_into(
                off,
                &titles[p][off..off + SUB_LEN],
                &mut h_opt[p][off..off + SUB_LEN],
                off,
                &mut runs_opt,
            );
        }
        assert_eq!(runs_base, runs_opt, "runs mismatch on page {p}");
        assert_eq!(h_base[p], h_opt[p], "held bytes mismatch on page {p}");
    }

    let run_baseline = |held_work: &mut [Vec<u8>]| -> u64 {
        for (dst, src) in held_work.iter_mut().zip(&held_init) {
            dst.copy_from_slice(src);
        }
        let t0 = std::time::Instant::now();
        let mut total_runs = 0usize;
        for p in 0..PAGES {
            let mut all_runs: Vec<(usize, usize)> = Vec::new();
            for s in 0..SUBS {
                let off = s * 16384;
                let runs = word_runs_and_update(
                    off,
                    std::hint::black_box(&titles[p][off..off + SUB_LEN]),
                    &mut held_work[p][off..off + SUB_LEN],
                );
                for (r, m) in runs {
                    let r_abs = off + r;
                    match all_runs.last_mut() {
                        Some((pr, pm)) if *pr + *pm == r_abs => *pm += m,
                        _ => all_runs.push((r_abs, m)),
                    }
                }
            }
            total_runs += all_runs.len();
            std::hint::black_box(&all_runs);
        }
        std::hint::black_box(total_runs);
        t0.elapsed().as_nanos() as u64
    };

    let run_opt = |held_work: &mut [Vec<u8>]| -> u64 {
        for (dst, src) in held_work.iter_mut().zip(&held_init) {
            dst.copy_from_slice(src);
        }
        let t0 = std::time::Instant::now();
        let mut total_runs = 0usize;
        for p in 0..PAGES {
            let mut all_runs: Vec<(usize, usize)> = Vec::new();
            for s in 0..SUBS {
                let off = s * 16384;
                word_runs_and_update_into(
                    off,
                    std::hint::black_box(&titles[p][off..off + SUB_LEN]),
                    &mut held_work[p][off..off + SUB_LEN],
                    off,
                    &mut all_runs,
                );
            }
            total_runs += all_runs.len();
            std::hint::black_box(&all_runs);
        }
        std::hint::black_box(total_runs);
        t0.elapsed().as_nanos() as u64
    };

    let mut held_work = held_init.clone();
    for _ in 0..5 {
        let _ = run_baseline(&mut held_work);
        let _ = run_opt(&mut held_work);
    }
    const SAMPLES: usize = 30;
    let mut base_s = Vec::with_capacity(SAMPLES);
    let mut opt_s = Vec::with_capacity(SAMPLES);
    for _ in 0..SAMPLES {
        base_s.push(run_baseline(&mut held_work));
        opt_s.push(run_opt(&mut held_work));
    }
    base_s.sort_unstable();
    opt_s.sort_unstable();
    let b_med = base_s[SAMPLES / 2] as f64 / 1e3;
    let b_p95 = base_s[(SAMPLES * 95) / 100] as f64 / 1e3;
    let o_med = opt_s[SAMPLES / 2] as f64 / 1e3;
    let o_p95 = opt_s[(SAMPLES * 95) / 100] as f64 / 1e3;
    let o_iqr = (opt_s[(SAMPLES * 3) / 4] - opt_s[SAMPLES / 4]) as f64 / 1e3;
    let pct = (1.0 - o_med / b_med) * 100.0;

    let shadow = Shadow::unbacked(0x1000_0000, std::ptr::null_mut(), 65536, false);
    let mut rl_samples = Vec::with_capacity(SAMPLES);
    for _ in 0..5 {
        let mut acc = 0u64;
        for _ in 0..22_892 {
            acc = acc.wrapping_add(shadow.ranged_lockfree(0x1000_0000, 0x1000_1000));
        }
        std::hint::black_box(acc);
    }
    for _ in 0..SAMPLES {
        let t0 = std::time::Instant::now();
        let mut acc = 0u64;
        for _ in 0..22_892 {
            acc = acc.wrapping_add(shadow.ranged_lockfree(0x1000_0000, 0x1000_1000));
        }
        std::hint::black_box(acc);
        rl_samples.push(t0.elapsed().as_nanos() as u64);
    }
    rl_samples.sort_unstable();
    let rl_med_us = rl_samples[SAMPLES / 2] as f64 / 1e3;
    let rl_p95_us = rl_samples[(SAMPLES * 95) / 100] as f64 / 1e3;
    let rl_iqr_us = (rl_samples[(SAMPLES * 3) / 4] - rl_samples[SAMPLES / 4]) as f64 / 1e3;
    println!(
        "perf_screen_word_runs_and_ranged_lockfree: word_runs_into(177p*4sub) base={b_med:.1}us (p95={b_p95:.1}) -> opt={o_med:.1}us (p95={o_p95:.1}, iqr={o_iqr:.1}) ({pct:+.1}%) | ranged_lockfree(22.9k) med={rl_med_us:.1}us p95={rl_p95_us:.1}us iqr={rl_iqr_us:.1}us"
    );
}

/// Wave 5 pre-screen (`#[ignore = "perf-screen"]`): compares per-4-KiB-page
/// `AtomicU64::fetch_and` vs word-level `slot.fetch_and(!clear_mask, AcqRel)`
/// (used in `Shadow::take_landed_into`) across 4,096 pages (16 MiB), asserting
/// 100% bit-identical cleared bits and extracted `(from, to, noted)` runs.
#[test]
#[ignore = "perf-screen"]
fn perf_screen_word_level_take_landed_bitmap() {
    use std::sync::atomic::{AtomicU64, Ordering};
    const WORDS: usize = 64; // 64 * 64 = 4,096 × 4 KiB pages = 16 MiB
    const SAMPLES: usize = 30;
    const KP: usize = 4096;
    const PG: usize = 65536;

    // Seed sparse+clustered noted bits (~25% noted across 64 words).
    let init_words: Vec<u64> = (0..WORDS)
        .map(|w| match w % 4 {
            0 => 0,
            1 => 0x0000_FFFF_0000_00FF,
            2 => 0xAAAA_5555_00FF_FF00,
            _ => u64::MAX,
        })
        .collect();

    let run_per_page = |bits: &[AtomicU64]| -> Vec<(usize, usize, bool)> {
        let mut runs: Vec<(usize, usize, bool)> = Vec::new();
        let mut at = 0usize;
        let to = WORDS * 64 * KP;
        while at < to {
            let next = at + KP;
            let page = at / KP;
            let mask = 1u64 << (page % 64);
            let noted = (bits[page / 64].fetch_and(!mask, Ordering::AcqRel) & mask) != 0;
            match runs.last_mut() {
                Some(last) if last.2 == noted && (!noted || next - last.0 <= PG) => last.1 = next,
                _ => runs.push((at, next, noted)),
            }
            at = next;
        }
        runs
    };

    let run_word_level = |bits: &[AtomicU64]| -> Vec<(usize, usize, bool)> {
        let mut runs: Vec<(usize, usize, bool)> = Vec::new();
        let push_run = |runs: &mut Vec<(usize, usize, bool)>, r_from: usize, r_to: usize, noted: bool| {
            if !noted {
                match runs.last_mut() {
                    Some(last) if !last.2 && last.1 == r_from => last.1 = r_to,
                    _ => runs.push((r_from, r_to, false)),
                }
            } else {
                let mut a = r_from;
                while a < r_to {
                    let step = if let Some(last) = runs.last_mut()
                        && last.2
                        && last.1 == a
                        && last.1 - last.0 < PG
                    {
                        let take = (PG - (last.1 - last.0)).min(r_to - a);
                        last.1 += take;
                        take
                    } else {
                        let take = PG.min(r_to - a);
                        runs.push((a, a + take, true));
                        take
                    };
                    a += step;
                }
            }
        };
        for w in 0..WORDS {
            let cur = bits[w].load(Ordering::Acquire);
            if cur == 0 {
                push_run(&mut runs, w * 64 * KP, (w + 1) * 64 * KP, false);
                continue;
            }
            let prev = bits[w].fetch_and(0, Ordering::AcqRel);
            let mut bit = 0usize;
            while bit < 64 {
                let rem = prev >> bit;
                let is_noted = (rem & 1) != 0;
                let run_bits = if is_noted { rem.trailing_ones() as usize } else { rem.trailing_zeros() as usize };
                let end_bit = (bit + run_bits).min(64);
                push_run(&mut runs, (w * 64 + bit) * KP, (w * 64 + end_bit) * KP, is_noted);
                bit = end_bit;
            }
        }
        runs
    };

    let bits_a: Vec<AtomicU64> = init_words.iter().map(|&v| AtomicU64::new(v)).collect();
    let bits_b: Vec<AtomicU64> = init_words.iter().map(|&v| AtomicU64::new(v)).collect();
    let ra = run_per_page(&bits_a);
    let rb = run_word_level(&bits_b);
    assert_eq!(ra, rb, "word-level runs must match per-page runs bit-for-bit");
    assert!(bits_b.iter().all(|b| b.load(Ordering::Relaxed) == 0));

    let reset = |bits: &[AtomicU64]| {
        for (slot, &v) in bits.iter().zip(&init_words) {
            slot.store(v, Ordering::Relaxed);
        }
    };
    for _ in 0..5 {
        reset(&bits_a);
        std::hint::black_box(run_per_page(&bits_a));
        reset(&bits_b);
        std::hint::black_box(run_word_level(&bits_b));
    }
    let mut s_base = Vec::with_capacity(SAMPLES);
    let mut s_opt = Vec::with_capacity(SAMPLES);
    for _ in 0..SAMPLES {
        reset(&bits_a);
        let t0 = std::time::Instant::now();
        std::hint::black_box(run_per_page(&bits_a));
        s_base.push(t0.elapsed().as_nanos() as u64);
        reset(&bits_b);
        let t1 = std::time::Instant::now();
        std::hint::black_box(run_word_level(&bits_b));
        s_opt.push(t1.elapsed().as_nanos() as u64);
    }
    s_base.sort_unstable();
    s_opt.sort_unstable();
    let b_med = s_base[SAMPLES / 2] as f64 / 1e3;
    let b_p95 = s_base[(SAMPLES * 95) / 100] as f64 / 1e3;
    let o_med = s_opt[SAMPLES / 2] as f64 / 1e3;
    let o_p95 = s_opt[(SAMPLES * 95) / 100] as f64 / 1e3;
    let o_iqr = (s_opt[(SAMPLES * 3) / 4] - s_opt[SAMPLES / 4]) as f64 / 1e3;
    let pct = (1.0 - o_med / b_med) * 100.0;
    println!(
        "perf_screen_word_level_take_landed_bitmap (16 MiB / 4096 pages): per-page med={b_med:.1}us (p95={b_p95:.1}) -> word-level med={o_med:.1}us (p95={o_p95:.1}, iqr={o_iqr:.1}) ({pct:+.1}%)"
    );
}

#[test]
fn clean_stripe_epochs_hits_subspans_and_1mib_stripes_and_invalidates_on_pending() {
    use super::Shadow;
    use std::sync::atomic::Ordering;
    // Allocate a 2 MiB shadow covering two 1 MiB stripe slots.
    const TWO_MIB: usize = 2 << 20;
    let mut title = vec![0u8; TWO_MIB];
    let mut host_mem = vec![0u8; TWO_MIB];
    let start = title.as_mut_ptr() as usize;
    let shadow = Shadow::unbacked(start as u64, host_mem.as_mut_ptr(), TWO_MIB as u64, true);
    let base_stripe = start >> 20;
    let expected_stripes = ((start + TWO_MIB - 1) >> 20) - base_stripe + 1;
    assert_eq!(shadow.clean_stripe_epochs.len(), expected_stripes);
    let stripe0_end = ((base_stripe + 1) << 20).min(start + TWO_MIB);
    assert!(!shadow.clean_stripes_unchanged(start, stripe0_end));

    // Simulate stripe 0 stamped with a live epoch matching shard 0's current epoch
    // (using `shard_epoch_unchanged` oracle): slot 0 hits for both full VA stripe 0
    // and a sub-span inside it, while unstamped slot 1 misses!
    let ep0 = (1..=64u64).find(|&e| crate::watch::shard_epoch_unchanged(0, e)).unwrap_or(0);
    if ep0 != 0 {
        shadow.clean_stripe_epochs[0].store(ep0 & 0x0000_FFFF_FFFF_FFFF, Ordering::Release);
        assert!(shadow.clean_stripes_unchanged(start, stripe0_end));
        assert!(shadow.clean_stripes_unchanged(start, (start + 0x10000).min(stripe0_end)));
        assert!(!shadow.watch_clean_stripes_unchanged(start, stripe0_end), "GUARDED stamp must not match WATCHED");
        assert!(!shadow.clean_stripes_unchanged(stripe0_end, start + TWO_MIB));
        assert!(!shadow.clean_stripes_unchanged(start, start + TWO_MIB));
        // Clearing stripes on pending GPU write invalidates slot 0 immediately.
        shadow.clear_clean_stripes();
        assert!(!shadow.clean_stripes_unchanged(start, stripe0_end));
    }

    // Verify BIT63-tagged `MEM_WRITE_WATCH` (`watched == 1`) clean-stripe round-trip.
    let (idx, wep) = crate::watch::watch_stripe_epoch(base_stripe);
    let wep48 = wep & 0x0000_FFFF_FFFF_FFFF;
    shadow.commit_watch_stripes_if_unchanged(&[(0, idx, wep48)]);
    assert!(shadow.watch_clean_stripes_unchanged(start, stripe0_end));
    assert!(!shadow.clean_stripes_unchanged(start, stripe0_end), "WATCHED BIT63 stamp must not match GUARDED");
    assert!(!shadow.watch_clean_stripes_unchanged(stripe0_end, start + TWO_MIB));
    shadow.clear_clean_stripes();
    assert!(!shadow.watch_clean_stripes_unchanged(start, stripe0_end));
}

#[test]
fn clean_sub_seqlock_hits_sub_1mib_spans_and_invalidates_on_stripe_bump_and_writing() {
    use super::{GUARDED, Shadow};
    use std::sync::atomic::Ordering;
    const TWO_MIB: usize = 2 << 20;
    const WATCH_TAG: u64 = 1u64 << 63;
    const EP48_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;
    const ID12_MASK: u64 = 0x0FFF;

    let mut title = vec![0u8; TWO_MIB];
    let mut host_mem = vec![0u8; TWO_MIB];
    let start = title.as_mut_ptr() as usize;
    let shadow = Shadow::unbacked(start as u64, host_mem.as_mut_ptr(), TWO_MIB as u64, true);

    // Pick a sub-1 MiB span strictly inside one 1 MiB VA stripe.
    let aligned_stripe = ((start >> 20) + 1) << 20;
    let sub_from = aligned_stripe + (64 << 10);
    let sub_to = aligned_stripe + (256 << 10);
    assert!(sub_to <= start + TWO_MIB);
    assert_eq!(sub_from >> 20, (sub_to - 1) >> 20);

    // 1. MEM_WRITE_WATCH (`watched == 1`) sub-stripe commit, exact/narrow hit, outside miss, tag isolation.
    let (idx, wep) = crate::watch::watch_stripe_epoch(sub_from >> 20);
    let packed_w = WATCH_TAG | (((idx as u64) & ID12_MASK) << 48) | (wep & EP48_MASK);
    shadow.commit_clean_sub_if_unchanged(sub_from, sub_to, packed_w);
    assert!(shadow.clean_sub_unchanged(sub_from, sub_to, 1, true));
    assert!(shadow.clean_sub_unchanged(sub_from + (64 << 10), sub_to - (64 << 10), 1, true));
    assert!(!shadow.clean_sub_unchanged(sub_from - 4096, sub_to, 1, true), "wider range must miss");
    assert!(!shadow.clean_sub_unchanged(sub_from, sub_to, 1, false), "uncovered watch span must miss");
    assert!(!shadow.clean_sub_unchanged(sub_from, sub_to, GUARDED, false), "WATCHED tag must not match GUARDED");

    // 2. Shadow::writing (`clear_clean_stripes` -> `clear_clean_sub`) invalidates immediately,
    // and `commit_clean_sub_if_unchanged` refuses to commit while `has_pending == true`.
    shadow.writing(sub_from, sub_to - sub_from);
    assert!(!shadow.clean_sub_unchanged(sub_from, sub_to, 1, true), "Shadow::writing must clear clean_sub");
    assert!(shadow.has_pending.load(Ordering::Acquire));
    shadow.commit_clean_sub_if_unchanged(sub_from, sub_to, packed_w);
    assert!(!shadow.clean_sub_unchanged(sub_from, sub_to, 1, true), "must not commit clean_sub while has_pending");

    // 3. After pending clears, bumping `WATCH_STRIPE_EPOCHS` invalidates `clean_sub` immediately.
    shadow.has_pending.store(false, Ordering::Release);
    shadow.commit_clean_sub_if_unchanged(sub_from, sub_to, packed_w);
    assert!(shadow.clean_sub_unchanged(sub_from, sub_to, 1, true));
    // Bump the 1 MiB watch stripe epoch via a simulated CPU write in that stripe.
    let (_, before_ep) = crate::watch::watch_stripe_epoch(sub_from >> 20);
    crate::watch::landed_direct_range(sub_from, 4096);
    let (_, after_ep) = crate::watch::watch_stripe_epoch(sub_from >> 20);
    assert_ne!(before_ep, after_ep, "landed_direct_range must bump watch stripe epoch");
    assert!(!shadow.clean_sub_unchanged(sub_from, sub_to, 1, true), "stripe epoch bump must invalidate clean_sub");

    // 4. GUARDED sub-stripe round-trip and tag isolation.
    let ep0 = (1..=64u64).find(|&e| crate::watch::shard_epoch_unchanged(0, e)).unwrap_or(0);
    if ep0 != 0 {
        let packed_g = ep0 & EP48_MASK;
        shadow.commit_clean_sub_if_unchanged(sub_from, sub_to, packed_g);
        assert!(shadow.clean_sub_unchanged(sub_from, sub_to, GUARDED, false));
        assert!(!shadow.clean_sub_unchanged(sub_from, sub_to, 1, true), "GUARDED tag must not match WATCHED");
        shadow.clear_clean_stripes();
        assert!(!shadow.clean_sub_unchanged(sub_from, sub_to, GUARDED, false));
    }
}

#[test]
#[ignore = "perf-screen"]
fn perf_screen_wave8_clean_stripe_epochs() {
    use super::Shadow;
    use std::hint::black_box;
    use std::sync::atomic::Ordering;
    use std::time::Instant;

    const WARMUP: usize = 6;
    const SAMPLES: usize = 25;
    const ONE_MIB: usize = 1 << 20;
    const LOOKUPS: usize = 20_000;
    let mut title = vec![0u8; ONE_MIB];
    let mut host_mem = vec![0u8; ONE_MIB];
    let start = title.as_mut_ptr() as usize;
    let shadow = Shadow::unbacked(start as u64, host_mem.as_mut_ptr(), ONE_MIB as u64, false);
    // Simulate per-page `copied` scan (16 × 64 KiB pages per 1 MiB stripe) vs
    // single `AtomicU64` `clean_stripe_epochs` check across 20,000 no-op spans/f.
    for p in shadow.copied.iter() {
        p.store(42, Ordering::Relaxed);
    }
    let ep0 = (1..=64u64).find(|&e| crate::watch::shard_epoch_unchanged(0, e)).unwrap_or(1);
    shadow.clean_stripe_epochs[0].store(ep0 & 0x00FF_FFFF_FFFF_FFFF, Ordering::Release);

    let run_per_page = || -> usize {
        let mut hits = 0usize;
        for _ in 0..LOOKUPS {
            let mut ok = true;
            for p in shadow.copied.iter() {
                if p.load(Ordering::Acquire) < 42 {
                    ok = false;
                    break;
                }
            }
            hits += usize::from(ok);
        }
        hits
    };
    let run_stripe = || -> usize {
        let mut hits = 0usize;
        for _ in 0..LOOKUPS {
            let packed = shadow.clean_stripe_epochs[0].load(Ordering::Acquire);
            let ok = packed != 0 && (packed & 0x00FF_FFFF_FFFF_FFFF) == ep0;
            hits += usize::from(ok);
        }
        hits
    };
    assert_eq!(run_per_page(), LOOKUPS);
    assert_eq!(run_stripe(), LOOKUPS);
    for _ in 0..WARMUP {
        black_box(run_per_page());
        black_box(run_stripe());
    }
    let mut b_us = Vec::with_capacity(SAMPLES);
    let mut o_us = Vec::with_capacity(SAMPLES);
    for _ in 0..SAMPLES {
        let t0 = Instant::now();
        black_box(run_per_page());
        b_us.push(t0.elapsed().as_nanos() as f64 / 1e3);
        let t1 = Instant::now();
        black_box(run_stripe());
        o_us.push(t1.elapsed().as_nanos() as f64 / 1e3);
    }
    b_us.sort_by(f64::total_cmp);
    o_us.sort_by(f64::total_cmp);
    let (bm, bp95) = (b_us[SAMPLES / 2], b_us[SAMPLES * 95 / 100]);
    let (om, op95, oiqr) = (o_us[SAMPLES / 2], o_us[SAMPLES * 95 / 100], o_us[SAMPLES * 3 / 4] - o_us[SAMPLES / 4]);
    let pct = (bm - om) / bm * 100.0;
    println!(
        "perf_screen_wave8_clean_stripe_epochs (20k 1MiB no-ops/f): per-page(16p) med={bm:.1}us (p95={bp95:.1}) -> stripe-atomic med={om:.1}us (p95={op95:.1}, iqr={oiqr:.1}) ({pct:+.1}%)"
    );
    assert!(om < bm);
}

#[test]
#[ignore = "perf-screen"]
fn perf_screen_wave9_c2b_take_into_tile() {
    use std::hint::black_box;
    use std::time::Instant;

    const WARMUP: usize = 6;
    const SAMPLES: usize = 25;
    // 1 MiB changes_only refresh: 1 MiB BULK L3 bounce vs 16 KiB L1d tile.
    const LEN: usize = 1 << 20;
    const PAGE: usize = 64 << 10;
    const TILE: usize = 16 << 10;
    let src: Vec<u8> = (0..LEN).map(|i| (i.wrapping_mul(31) & 0xFF) as u8).collect();
    let mut held_base = src.clone();
    let mut held_opt = src.clone();
    // Mutate ~1% of dwords so word_runs_and_update_into finds real diffs.
    for i in (0..LEN).step_by(512) {
        held_base[i] ^= 0x55;
        held_opt[i] ^= 0x55;
    }
    let mut title_bulk = vec![0u8; LEN];
    let mut title_tile = vec![0u8; TILE];
    let mut runs_base: Vec<(usize, usize)> = Vec::new();
    let mut runs_opt: Vec<(usize, usize)> = Vec::new();
    let mut page_runs_b: Vec<(usize, usize)> = Vec::new();
    let mut page_runs_o: Vec<(usize, usize)> = Vec::new();

    // Bit-exact verification first (restore mutated dwords on each run).
    let mut run_bulk = |held: &mut [u8], out: &mut Vec<(usize, usize)>| {
        out.clear();
        title_bulk.copy_from_slice(&src);
        let mut at = 0usize;
        while at < LEN {
            let n = PAGE.min(LEN - at);
            page_runs_b.clear();
            super::word_runs_and_update_into(at, &title_bulk[at..at + n], &mut held[at..at + n], 0, &mut page_runs_b);
            for &(a, l) in &page_runs_b {
                out.push((at + a, at + a + l));
            }
            at += n;
        }
    };
    let mut run_tile = |held: &mut [u8], out: &mut Vec<(usize, usize)>| {
        out.clear();
        let mut at = 0usize;
        while at < LEN {
            let n = TILE.min(LEN - at);
            title_tile[..n].copy_from_slice(&src[at..at + n]);
            page_runs_o.clear();
            super::word_runs_and_update_into(at, &title_tile[..n], &mut held[at..at + n], 0, &mut page_runs_o);
            for &(a, l) in &page_runs_o {
                out.push((at + a, at + a + l));
            }
            at += n;
        }
    };
    run_bulk(&mut held_base, &mut runs_base);
    run_tile(&mut held_opt, &mut runs_opt);
    assert_eq!(runs_base, runs_opt, "16 KiB L1d tile must match 1 MiB BULK bit-exact");
    assert_eq!(held_base, held_opt);

    let reset_diffs = |held: &mut [u8]| {
        for i in (0..LEN).step_by(512) {
            held[i] ^= 0x55;
        }
    };
    for _ in 0..WARMUP {
        reset_diffs(&mut held_base);
        run_bulk(&mut held_base, &mut runs_base);
        black_box(runs_base.len());
        reset_diffs(&mut held_opt);
        run_tile(&mut held_opt, &mut runs_opt);
        black_box(runs_opt.len());
    }
    let mut b_us = Vec::with_capacity(SAMPLES);
    let mut o_us = Vec::with_capacity(SAMPLES);
    for _ in 0..SAMPLES {
        reset_diffs(&mut held_base);
        let t0 = Instant::now();
        run_bulk(&mut held_base, &mut runs_base);
        b_us.push(t0.elapsed().as_nanos() as f64 / 1e3);
        black_box(runs_base.len());

        reset_diffs(&mut held_opt);
        let t1 = Instant::now();
        run_tile(&mut held_opt, &mut runs_opt);
        o_us.push(t1.elapsed().as_nanos() as f64 / 1e3);
        black_box(runs_opt.len());
    }
    b_us.sort_by(f64::total_cmp);
    o_us.sort_by(f64::total_cmp);
    let (bm, bp95) = (b_us[SAMPLES / 2], b_us[SAMPLES * 95 / 100]);
    let (om, op95, oiqr) = (o_us[SAMPLES / 2], o_us[SAMPLES * 95 / 100], o_us[SAMPLES * 3 / 4] - o_us[SAMPLES / 4]);
    let pct = (bm - om) / bm * 100.0;
    println!(
        "perf_screen_wave9_c2b_take_into_tile (1 MiB changes_only): 1MiB-bulk med={bm:.1}us (p95={bp95:.1}) -> 16KiB-L1tile med={om:.1}us (p95={op95:.1}, iqr={oiqr:.1}) ({pct:+.1}%)"
    );
}

#[test]
fn page_runs_inline_and_heap_preserve_full_64k_runs_exact() {
    use super::PageRuns;
    let empty = PageRuns::from_usize_runs(&[]);
    assert!(empty.is_empty());
    assert_eq!(empty.as_slice(), &[]);

    // Full 64 KiB page run (len == 65536) must not truncate.
    let full = PageRuns::from_usize_runs(&[(0, 65536)]);
    assert_eq!(full.len(), 1);
    assert_eq!(full.as_slice(), &[(0, 65536)]);

    let four = PageRuns::from_usize_runs(&[(0, 64), (256, 128), (4096, 512), (61440, 4096)]);
    assert_eq!(four.len(), 4);
    assert_eq!(four.as_slice(), &[(0, 64), (256, 128), (4096, 512), (61440, 4096)]);

    let spilled_src: Vec<(usize, usize)> = (0..10).map(|i| (i * 512, 64)).collect();
    let spilled = PageRuns::from_usize_runs(&spilled_src);
    assert_eq!(spilled.len(), 10);
    let expected: Vec<(u32, u32)> = spilled_src.iter().map(|&(r, m)| (r as u32, m as u32)).collect();
    assert_eq!(spilled.as_slice(), expected.as_slice());
}

#[test]
#[ignore = "perf-screen"]
fn perf_screen_wave10_p3_page_merge_runs() {
    use std::hint::black_box;
    use std::time::Instant;
    use super::{PAGE, PageRuns, word_runs_and_update_into};

    const WARMUP: usize = 6;
    const SAMPLES: usize = 25;
    const PAGES: usize = 168;
    const SUB_LEN: usize = 4096; // 1 dirty 4 KiB sub-page per 64 KiB page
    let src: Vec<u8> = (0..PAGES * PAGE).map(|i| (i.wrapping_mul(31) ^ (i >> 7)) as u8).collect();
    let mut held_old = src.clone();
    let mut held_new = src.clone();
    let reset_diffs = |held: &mut [u8]| {
        for p in 0..PAGES {
            let base = p * PAGE;
            held[base + 64] ^= 0x55;
            held[base + 1024] ^= 0xAA;
        }
    };

    let mut title_old = vec![0u8; PAGE];
    let mut title_new = vec![0u8; PAGE];
    let mut scratch_runs: Vec<(usize, usize)> = Vec::new();
    let use_safecopy = crate::watch::soft().is_none() && crate::safecopy::on();

    let mut run_old = |held: &mut [u8]| -> Vec<Vec<(usize, usize)>> {
        let mut done = Vec::with_capacity(PAGES);
        for p in 0..PAGES {
            let base = p * PAGE;
            let s_lo = unsafe { src.as_ptr().add(base) };
            let title_slice = &mut title_old[..SUB_LEN];
            assert!(crate::host::read_into(s_lo, title_slice));
            let mut all_runs: Vec<(usize, usize)> = Vec::new();
            word_runs_and_update_into(base, title_slice, &mut held[base..base + SUB_LEN], 0, &mut all_runs);
            done.push(all_runs);
        }
        done
    };
    let mut run_new = |held: &mut [u8]| -> Vec<PageRuns> {
        let mut done = Vec::with_capacity(PAGES);
        for p in 0..PAGES {
            let base = p * PAGE;
            let s_lo = unsafe { src.as_ptr().add(base) };
            let title_slice = &mut title_new[..SUB_LEN];
            // SAFETY: `title_slice` and `s_lo` are valid for `SUB_LEN` bytes.
            let fast_ok = use_safecopy && unsafe { crate::safecopy::copy(title_slice.as_mut_ptr(), s_lo, SUB_LEN) };
            assert!(fast_ok || crate::host::read_into(s_lo, title_slice));
            scratch_runs.clear();
            word_runs_and_update_into(base, title_slice, &mut held[base..base + SUB_LEN], 0, &mut scratch_runs);
            done.push(PageRuns::from_usize_runs(&scratch_runs));
        }
        done
    };

    // Bit-exact verification first.
    reset_diffs(&mut held_old);
    reset_diffs(&mut held_new);
    let out_old = run_old(&mut held_old);
    let out_new = run_new(&mut held_new);
    assert_eq!(held_old, held_new);
    assert_eq!(out_old.len(), out_new.len());
    for (o, n) in out_old.iter().zip(out_new.iter()) {
        let o32: Vec<(u32, u32)> = o.iter().map(|&(r, m)| (r as u32, m as u32)).collect();
        assert_eq!(o32.as_slice(), n.as_slice());
    }

    for _ in 0..WARMUP {
        reset_diffs(&mut held_old);
        black_box(run_old(&mut held_old).len());
        reset_diffs(&mut held_new);
        black_box(run_new(&mut held_new).len());
    }
    let mut b_us = Vec::with_capacity(SAMPLES);
    let mut o_us = Vec::with_capacity(SAMPLES);
    for _ in 0..SAMPLES {
        reset_diffs(&mut held_old);
        let t0 = Instant::now();
        black_box(run_old(&mut held_old));
        b_us.push(t0.elapsed().as_nanos() as f64 / 1e3);

        reset_diffs(&mut held_new);
        let t1 = Instant::now();
        black_box(run_new(&mut held_new));
        o_us.push(t1.elapsed().as_nanos() as f64 / 1e3);
    }
    b_us.sort_by(f64::total_cmp);
    o_us.sort_by(f64::total_cmp);
    let (bm, bp95) = (b_us[SAMPLES / 2], b_us[SAMPLES * 95 / 100]);
    let (om, op95, oiqr) = (o_us[SAMPLES / 2], o_us[SAMPLES * 95 / 100], o_us[SAMPLES * 3 / 4] - o_us[SAMPLES / 4]);
    let pct = (bm - om) / bm * 100.0;
    println!(
        "perf_screen_wave10_p3_page_merge_runs (168 pages x 4KiB): read_into+Vec med={bm:.1}us (p95={bp95:.1}) -> safecopy+PageRuns med={om:.1}us (p95={op95:.1}, iqr={oiqr:.1}) ({pct:+.1}%)"
    );
}

#[test]
fn gpu_resident_replacing_a_prefix_keeps_the_same_writers_live_tail() {
    use super::{Shadow, gpu_resident_for_each_overlapping, gpu_resident_invalidate_range, gpu_resident_record};

    let mut a_mem = vec![0u8; 2 * PIECE];
    let mut b_mem = vec![0u8; PIECE];
    let base = a_mem.as_mut_ptr() as usize;
    let mid = base + PIECE;
    let end = mid + PIECE;
    let a = Shadow::unbacked(base as u64, a_mem.as_mut_ptr(), a_mem.len() as u64, true);
    let b = Shadow::unbacked(base as u64, b_mem.as_mut_ptr(), b_mem.len() as u64, true);

    // A owns both pieces, B overwrites the first, then A reclaims just that piece.
    gpu_resident_record(&a, base, end);
    gpu_resident_record(&b, base, mid);
    gpu_resident_record(&a, base, mid);

    let mut got = Vec::new();
    gpu_resident_for_each_overlapping(base, end, |writer, lo, hi| {
        got.push((writer.id(), lo - base, hi - base));
    });
    gpu_resident_invalidate_range(base, end);
    assert_eq!(got, [(a.id(), 0, 2 * PIECE)]);
}

#[test]
fn gpu_resident_map_record_override_invalidate_and_drop_cleanup() {
    use super::{
        Shadow, gpu_resident_for_each_overlapping, gpu_resident_invalidate_range, gpu_resident_record,
    };
    let mut buf_a = vec![0u8; 256 << 10];
    let mut buf_b = vec![0u8; 256 << 10];
    let base = 0x7000_0000_0000usize;
    let sa = Shadow::unbacked(base as u64, buf_a.as_mut_ptr(), 256 << 10, true);
    let sb = Shadow::unbacked((base + (64 << 10)) as u64, buf_b.as_mut_ptr(), 128 << 10, true);

    gpu_resident_record(&sa, base, base + (128 << 10));
    // Adjacent same-writer merges cleanly.
    gpu_resident_record(&sa, base + (128 << 10), base + (192 << 10));
    // Newer writer B overrides middle [64K, 128K).
    gpu_resident_record(&sb, base + (64 << 10), base + (128 << 10));

    let mut got: Vec<(u64, usize, usize)> = Vec::new();
    gpu_resident_for_each_overlapping(base, base + (256 << 10), |s, lo, hi| {
        got.push((s.id(), lo - base, hi - base));
    });
    assert_eq!(
        got,
        vec![
            (sa.id(), 0, 64 << 10),
            (sb.id(), 64 << 10, 128 << 10),
            (sa.id(), 128 << 10, 192 << 10),
        ]
    );

    // Partial invalidation clips the range.
    gpu_resident_invalidate_range(base + (32 << 10), base + (96 << 10));
    got.clear();
    gpu_resident_for_each_overlapping(base, base + (256 << 10), |s, lo, hi| {
        got.push((s.id(), lo - base, hi - base));
    });
    assert_eq!(
        got,
        vec![
            (sa.id(), 0, 32 << 10),
            (sb.id(), 96 << 10, 128 << 10),
            (sa.id(), 128 << 10, 192 << 10),
        ]
    );

    // Cleanup for test isolation.
    gpu_resident_invalidate_range(base, base + (256 << 10));
    got.clear();
    gpu_resident_for_each_overlapping(base, base + (256 << 10), |s, lo, hi| {
        got.push((s.id(), lo - base, hi - base));
    });
    assert!(got.is_empty());
}

#[test]
fn learned_pieces_filters_disjoint_pending_writes_and_resets_on_expansion() {
    use super::{PIECE, Shadow};
    let len = 32u64 << 20; // 32 MiB (>= 16 MiB threshold) -> 512 pieces
    let base = 0x5000_0000usize;
    let s = Shadow::unbacked(base as u64, std::ptr::null_mut(), len, true);
    // Declare a wide 24 MiB UAV pending range [0..384 pieces).
    s.writing(base, 24 << 20);
    // Before 4 completed flights, must stay 100% conservative everywhere in pending.
    assert!(s.writes_pending_in(base + 10 * PIECE, base + 11 * PIECE));
    assert!(s.writes_pending_in(base + 100 * PIECE, base + 101 * PIECE));

    // Shaders only modify pieces 100 and 101 across 4 completed flights.
    s.note_gpu_written_piece(100);
    s.note_gpu_written_piece(101);
    for _ in 0..4 {
        s.note_card_plan_completed();
    }
    // Written pieces + +/- 1 halo (99, 100, 101, 102) MUST stay pending!
    assert!(s.writes_pending_in(base + 99 * PIECE, base + 100 * PIECE));
    assert!(s.writes_pending_in(base + 100 * PIECE, base + 101 * PIECE));
    assert!(s.writes_pending_in(base + 101 * PIECE, base + 102 * PIECE));
    assert!(s.writes_pending_in(base + 102 * PIECE, base + 103 * PIECE));
    // Disjoint constant-ring pieces (0..99, 103..384) skip under_flights!
    assert!(!s.writes_pending_in(base + 10 * PIECE, base + 11 * PIECE));
    assert!(!s.writes_pending_in(base + 98 * PIECE, base + 99 * PIECE));
    assert!(!s.writes_pending_in(base + 103 * PIECE, base + 104 * PIECE));
    assert!(!s.writes_pending_in(base + 300 * PIECE, base + 301 * PIECE));

    // Expanding the declared UAV envelope resets warmup -> conservative again!
    s.writing(base, 28 << 20);
    assert!(s.writes_pending_in(base + 10 * PIECE, base + 11 * PIECE));
}

#[test]
fn push_effective_pending_exact_partition_across_word_boundaries() {
    use super::{PIECE, Shadow};
    let len = 32u64 << 20; // 512 pieces (8 u64 words)
    let base = 0x5200_0000usize;
    let s = Shadow::unbacked(base as u64, std::ptr::null_mut(), len, true);
    s.writing(base, 24 << 20);
    // Pieces 63 and 64 straddle a 64-bit word boundary; 200 is isolated.
    s.note_gpu_written_piece(63);
    s.note_gpu_written_piece(64);
    s.note_gpu_written_piece(200);
    // Before warmup: full pending range returned untouched.
    let mut busy = Vec::new();
    s.push_effective_pending(base, base + (24 << 20), &mut busy);
    assert_eq!(busy, vec![(base, base + (24 << 20))]);

    for _ in 0..4 {
        s.note_card_plan_completed();
    }
    busy.clear();
    s.push_effective_pending(base, base + (24 << 20), &mut busy);
    // 63..=64 with +/-1 halo => pieces 62..=65; 200 with +/-1 halo => pieces 199..=201.
    assert_eq!(
        busy,
        vec![
            (base + 62 * PIECE, base + 66 * PIECE),
            (base + 199 * PIECE, base + 202 * PIECE),
        ]
    );
    // Partial query clipping at sub-piece offsets.
    busy.clear();
    s.push_effective_pending(base + 62 * PIECE + 128, base + 63 * PIECE + 256, &mut busy);
    assert_eq!(busy, vec![(base + 62 * PIECE + 128, base + 63 * PIECE + 256)]);
}

#[test]
#[ignore = "perf-screen"]
fn perf_screen_wave12a_effective_pending_narrowing() {
    use std::hint::black_box;
    use std::time::Instant;
    use super::{PIECE, Shadow};

    const WARMUP: usize = 6;
    const SAMPLES: usize = 25;
    let len = 174u64 << 20;
    let base = 0x6200_0000usize;
    let s_base = Shadow::unbacked(base as u64, std::ptr::null_mut(), len, true);
    let s_opt = Shadow::unbacked(base as u64, std::ptr::null_mut(), len, true);
    s_base.writing(base, 131 << 20);
    s_opt.writing(base, 131 << 20);
    // 160 contiguous skinning-output pieces in [1000..1160) on `s_opt`.
    for p in 1000..1160u32 {
        s_opt.note_gpu_written_piece(p);
    }
    for _ in 0..4 {
        s_opt.note_card_plan_completed();
    }
    let mut out_base = Vec::new();
    let mut out_opt = Vec::new();
    s_base.push_effective_pending(base, base + (174 << 20), &mut out_base);
    s_opt.push_effective_pending(base, base + (174 << 20), &mut out_opt);
    let pages_base: usize = out_base.iter().map(|&(a, b)| (b - a) / PIECE).sum();
    let pages_opt: usize = out_opt.iter().map(|&(a, b)| (b - a) / PIECE).sum();
    assert_eq!(pages_base, 2096);
    assert_eq!(pages_opt, 162, "160 skinning pieces + +/-1 halo = 162 pieces (92.3% reduction!)");

    for _ in 0..WARMUP {
        out_base.clear();
        s_base.push_effective_pending(black_box(base), black_box(base + (174 << 20)), &mut out_base);
        black_box(out_base.len());
        out_opt.clear();
        s_opt.push_effective_pending(black_box(base), black_box(base + (174 << 20)), &mut out_opt);
        black_box(out_opt.len());
    }
    let mut b_ns = Vec::with_capacity(SAMPLES);
    let mut o_ns = Vec::with_capacity(SAMPLES);
    for _ in 0..SAMPLES {
        let t0 = Instant::now();
        for _ in 0..100 {
            out_base.clear();
            s_base.push_effective_pending(black_box(base), black_box(base + (174 << 20)), &mut out_base);
            black_box(out_base.len());
        }
        b_ns.push(t0.elapsed().as_nanos() as f64 / 100.0);

        let t1 = Instant::now();
        for _ in 0..100 {
            out_opt.clear();
            s_opt.push_effective_pending(black_box(base), black_box(base + (174 << 20)), &mut out_opt);
            black_box(out_opt.len());
        }
        o_ns.push(t1.elapsed().as_nanos() as f64 / 100.0);
    }
    b_ns.sort_by(f64::total_cmp);
    o_ns.sort_by(f64::total_cmp);
    println!(
        "perf_screen_wave12a_effective_pending_narrowing (174 MiB heap): under_flights_pages {pages_base} -> {pages_opt} (-{:.1}%) | narrow_cost base med={:.0}ns -> opt med={:.0}ns (p95={:.0}ns, iqr={:.0}ns)",
        (pages_base - pages_opt) as f64 / pages_base as f64 * 100.0,
        b_ns[SAMPLES / 2],
        o_ns[SAMPLES / 2],
        o_ns[SAMPLES * 95 / 100],
        o_ns[SAMPLES * 3 / 4] - o_ns[SAMPLES / 4],
    );
}

#[test]
#[ignore = "perf-screen"]
fn perf_screen_wave11_r1_learned_pieces_and_resident_map() {
    use std::hint::black_box;
    use std::time::Instant;
    use super::{PIECE, Shadow, gpu_resident_for_each_overlapping, gpu_resident_invalidate_range, gpu_resident_record};

    const WARMUP: usize = 6;
    const SAMPLES: usize = 25;
    let len = 174u64 << 20;
    let base = 0x6000_0000usize;
    let s_base = Shadow::unbacked(base as u64, std::ptr::null_mut(), len, true);
    let s_opt = Shadow::unbacked(base as u64, std::ptr::null_mut(), len, true);
    s_base.writing(base, 131 << 20);
    s_opt.writing(base, 131 << 20);
    // Simulate 160 skinning-output pieces in [1000..1160) on `s_opt`.
    for p in 1000..1160u32 {
        s_opt.note_gpu_written_piece(p);
    }
    for _ in 0..4 {
        s_opt.note_card_plan_completed();
    }
    // 200 disjoint CPU constant-ring writes in [0..500) pieces per frame.
    let queries: Vec<(usize, usize)> = (0..200).map(|i| (base + i * 2 * PIECE, base + i * 2 * PIECE + 4096)).collect();

    let count_base = || -> usize {
        queries.iter().filter(|&&(lo, hi)| s_base.writes_pending_in(black_box(lo), black_box(hi))).count()
    };
    let count_opt = || -> usize {
        queries.iter().filter(|&&(lo, hi)| s_opt.writes_pending_in(black_box(lo), black_box(hi))).count()
    };
    assert_eq!(count_base(), 200);
    assert_eq!(count_opt(), 0, "all 200 disjoint constant-ring writes must skip under_flights");
    assert!(s_opt.writes_pending_in(base + 1000 * PIECE, base + 1001 * PIECE));

    // Also populate 64 entries in GPU_RESIDENT_MAP to measure lookup overhead.
    for i in 0..64usize {
        let lo = base + (2000 + i * 2) * PIECE;
        gpu_resident_record(&s_opt, lo, lo + PIECE);
    }
    for _ in 0..WARMUP {
        black_box(count_base());
        black_box(count_opt());
    }
    let mut b_us = Vec::with_capacity(SAMPLES);
    let mut o_us = Vec::with_capacity(SAMPLES);
    let mut m_ns = Vec::with_capacity(SAMPLES);
    for _ in 0..SAMPLES {
        let t0 = Instant::now();
        black_box(count_base());
        b_us.push(t0.elapsed().as_nanos() as f64 / 1e3);

        let t1 = Instant::now();
        black_box(count_opt());
        o_us.push(t1.elapsed().as_nanos() as f64 / 1e3);

        let t2 = Instant::now();
        let mut hits = 0usize;
        gpu_resident_for_each_overlapping(black_box(base), black_box(base + (2200 * PIECE)), |_, lo, hi| {
            hits += hi - lo;
        });
        black_box(hits);
        m_ns.push(t2.elapsed().as_nanos() as f64);
    }
    gpu_resident_invalidate_range(base, base + (len as usize));
    b_us.sort_by(f64::total_cmp);
    o_us.sort_by(f64::total_cmp);
    m_ns.sort_by(f64::total_cmp);
    println!(
        "perf_screen_wave11_r1_learned_pieces_and_resident_map: false_under_flights 200 -> 0 (-100.0%) | check base med={:.1}us -> opt med={:.1}us (iqr={:.1}us) | resident_map_64_scan med={:.0}ns (p95={:.0}ns)",
        b_us[SAMPLES / 2],
        o_us[SAMPLES / 2],
        o_us[SAMPLES * 3 / 4] - o_us[SAMPLES / 4],
        m_ns[SAMPLES / 2],
        m_ns[SAMPLES * 95 / 100],
    );
}

#[test]
fn write_combined_coalesces_adjacent_intervals_splits_freed_holes_and_clips_subranges() {
    use super::{is_write_combined, split_wc_subranges, title_memory_write_combined, write_combined_freed};
    const K64: usize = 64 << 10;
    // Use a high, unique VA range so concurrent tests never collide.
    let base = 0x5500_0000_0000usize;
    // Register two adjacent 128 KiB WC allocations in reverse order -> must coalesce into 256 KiB.
    title_memory_write_combined(base + 2 * K64, 2 * K64);
    title_memory_write_combined(base, 2 * K64);
    assert!(
        is_write_combined(base as u64, (4 * K64) as u64),
        "LOOSE window spanning two adjacent WC allocations must be recognised as write-combined"
    );

    // Mixed buffer `[base - 64K, base + 5*64K)` splits into non-WC head/tail + 256K WC middle.
    let (non_wc, wc) = split_wc_subranges((base - K64) as u64, (6 * K64) as u64, K64 as u64)
        .expect("must detect 256 KiB WC sub-range");
    assert_eq!(wc, vec![(base as u64, (base + 4 * K64) as u64)]);
    assert_eq!(
        non_wc,
        vec![
            ((base - K64) as u64, base as u64),
            ((base + 4 * K64) as u64, (base + 5 * K64) as u64),
        ]
    );

    // Freeing a middle 64 KiB hole splits `[0, 4*64K)` into `[0, 64K)` and `[2*64K, 4*64K)`.
    write_combined_freed(base + K64, K64);
    assert!(is_write_combined(base as u64, K64 as u64));
    assert!(!is_write_combined((base + K64) as u64, K64 as u64));
    assert!(is_write_combined((base + 2 * K64) as u64, (2 * K64) as u64));
    assert!(!is_write_combined(base as u64, (4 * K64) as u64));

    // With `min_wc = 128 KiB`, only the `[2*64K, 4*64K)` piece qualifies as WC.
    let (non_wc2, wc2) = split_wc_subranges(base as u64, (4 * K64) as u64, (2 * K64) as u64)
        .expect("must detect 128 KiB WC tail");
    assert_eq!(wc2, vec![((base + 2 * K64) as u64, (base + 4 * K64) as u64)]);
    assert_eq!(non_wc2, vec![(base as u64, (base + 2 * K64) as u64)]);

    // Cleanup.
    write_combined_freed(base, 4 * K64);
    assert!(!is_write_combined(base as u64, K64 as u64));
    assert!(split_wc_subranges(base as u64, (4 * K64) as u64, K64 as u64).is_none());
}

#[test]
fn gpu_resident_invalidate_runs_batches_multiple_holes_under_single_lock() {
    use super::{gpu_resident_for_each_overlapping, gpu_resident_invalidate_range, gpu_resident_invalidate_runs, gpu_resident_record};
    let mut mem = vec![0u8; 8 * 4096];
    let mut host = vec![0u8; 8 * 4096];
    let base = mem.as_mut_ptr() as usize;
    let sh = super::Shadow::unbacked(base as u64, host.as_mut_ptr(), (8 * 4096) as u64, false);
    gpu_resident_record(&sh, base, base + 8 * 4096);

    // Punch two holes `[1..2)` and `[4..6)` in one batched call (unsorted input).
    gpu_resident_invalidate_runs(base, base + 8 * 4096, |out| {
        out.push((base + 4 * 4096, base + 5 * 4096));
        out.push((base + 5 * 4096, base + 6 * 4096));
        out.push((base + 4096, base + 2 * 4096));
    });
    let mut remaining = Vec::new();
    gpu_resident_for_each_overlapping(base, base + 8 * 4096, |_, lo, hi| {
        remaining.push((lo - base, hi - base));
    });
    assert_eq!(remaining, vec![(0, 4096), (2 * 4096, 4 * 4096), (6 * 4096, 8 * 4096)]);

    // Non-overlapping range does not disturb remaining entries.
    gpu_resident_invalidate_runs(base + 4096, base + 2 * 4096, |out| {
        out.push((base + 4096, base + 2 * 4096));
    });
    let mut after = Vec::new();
    gpu_resident_for_each_overlapping(base, base + 8 * 4096, |_, lo, hi| {
        after.push((lo - base, hi - base));
    });
    assert_eq!(after, remaining);

    gpu_resident_invalidate_range(base, base + 8 * 4096);
}

#[test]
fn gpu_resident_invalidate_owner_preserves_newer_shadow_at_same_va() {
    use super::{
        Shadow, gpu_resident_for_each_overlapping, gpu_resident_invalidate_owner, gpu_resident_invalidate_range,
        gpu_resident_record,
    };
    let mut mem = vec![0u8; 4 * 4096];
    let mut host_old = vec![0u8; 4 * 4096];
    let mut host_new = vec![0u8; 4 * 4096];
    let base = mem.as_mut_ptr() as usize;
    let old_sh = Shadow::unbacked(base as u64, host_old.as_mut_ptr(), (4 * 4096) as u64, false);
    let new_sh = Shadow::unbacked(base as u64, host_new.as_mut_ptr(), (4 * 4096) as u64, false);

    // Older shadow wrote `[0..4p)`, newer shadow overwrote `[0..2p)`.
    gpu_resident_record(&old_sh, base, base + 4 * 4096);
    gpu_resident_record(&new_sh, base, base + 2 * 4096);

    // Retiring `old_sh` must remove ONLY `old_sh`'s tail `[2p..4p)` and NEVER wipe `new_sh`'s `[0..2p)`.
    gpu_resident_invalidate_owner(old_sh.id(), base, base + 4 * 4096);
    let mut seen = Vec::new();
    gpu_resident_for_each_overlapping(base, base + 4 * 4096, |w, lo, hi| {
        seen.push((w.id(), lo - base, hi - base));
    });
    assert_eq!(seen, vec![(new_sh.id(), 0, 2 * 4096)]);

    gpu_resident_invalidate_range(base, base + 4 * 4096);
}

#[test]
fn gpu_resident_overwrites_and_holes_match_a_byte_oracle() {
    use super::{Shadow, gpu_resident_for_each_overlapping, gpu_resident_invalidate_range, gpu_resident_record};

    let mut data = [0u8; 32];
    let base = data.as_mut_ptr() as usize;
    let copies = [0; 3].map(|_| Shadow::unbacked(base as u64, data.as_mut_ptr(), 32, true));
    let mut expected = [None; 32];
    let mut seed = 943u32;
    for step in 0..1024 {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let lo = (seed >> 16) as usize % 32;
        let hi = lo + (seed >> 8) as usize % (33 - lo);
        let writer = copies.get((seed >> 28) as usize % 4);
        if let Some(w) = writer {
            gpu_resident_record(w, base + lo, base + hi);
        } else {
            gpu_resident_invalidate_range(base + lo, base + hi);
        }
        expected[lo..hi].fill(writer.map(|s| s.id()));
        let mut got = [None; 32];
        let mut last = None;
        gpu_resident_for_each_overlapping(base, base + 32, |w, a, b| {
            assert!(a < b && last.is_none_or(|(end, id)| end < a || (end == a && id != w.id())));
            got[a - base..b - base].fill(Some(w.id()));
            last = Some((b, w.id()));
        });
        assert_eq!(got, expected, "operation {step}");
    }
    gpu_resident_invalidate_range(base, base + 32);
}

#[test]
fn guarded_clean_hits_respect_overlapping_pending_writes() {
    use super::{GUARDED, Shadow};
    use std::sync::atomic::Ordering;

    const LEN: usize = 64 << 10;
    let mut title = vec![0u8; 2 << 20];
    let start = (title.as_mut_ptr() as usize).next_multiple_of(1 << 20);
    let mut host = vec![0u8; LEN];
    for sub_span in [false, true] {
        let shadow = Shadow::unbacked(start as u64, host.as_mut_ptr(), LEN as u64, true);
        shadow.watched.store(GUARDED, Ordering::Relaxed);
        let epoch = crate::watch::test_guard_epoch(0);
        if sub_span {
            shadow.commit_clean_sub_if_unchanged(start, start + 8192, epoch);
        } else {
            shadow.clean_stripe_epochs[0].store(epoch, Ordering::Release);
        }
        assert!(shadow.nothing_new_raw(&[], start, 4096));

        // Model the interval in writing() after publishing the range but
        // before clearing the stripe and sub-span caches.
        {
            let mut pending = shadow.pending.lock().unwrap();
            pending.push((start + 4096, start + 8192));
            shadow.set_has_pending_true();
        }
        assert!(shadow.nothing_new_raw(&[], start, 4096));
        assert!(!shadow.nothing_new_with(&[], start + 4095, 2));
        assert!(
            !shadow.nothing_new_raw(&[], start + 4095, 2),
            "sub_span={sub_span}"
        );
        let mut pending = shadow.pending.lock().unwrap();
        pending.clear();
        shadow.set_has_pending_false();
    }
}

#[test]
fn guarded_diff_does_not_upload_across_unchecked_pages() {
    use super::{KERNEL_PAGE as K, Shadow};

    assert!(crate::safecopy::on());
    let mut title = vec![0u8; 9 * K];
    let base = title.as_mut_ptr() as usize;
    let start = base.next_multiple_of(K);
    let mut seen = vec![0u8; 8 * K];
    let shadow = Shadow::unbacked(start as u64, seen.as_mut_ptr(), seen.len() as u64, true);
    let mut dirty = Vec::new();

    // Page 1 belongs to a different writer. It isn't part of either scan.
    title[start - base..start - base + 4 * K].fill(1);
    shadow.diff_copy_into(start, start + K, &mut dirty);
    shadow.diff_copy_into(start + 2 * K, start + 4 * K, &mut dirty);
    assert_eq!(dirty, [(0, K), (2 * K, 4 * K)]);
    assert!(seen[K..2 * K].iter().all(|&byte| byte == 0));

    // A later, lower offset must not shrink the last dirty run.
    shadow.diff_copy_into(start + K, start + 2 * K, &mut dirty);
    assert_eq!(dirty, [(0, K), (2 * K, 4 * K), (K, 2 * K)]);
    assert!(seen[..4 * K].iter().all(|&byte| byte == 1));

    // Keep the single-command shortcut for a gap checked in this scan.
    dirty.clear();
    title[start - base + 4 * K] = 1;
    title[start - base + 6 * K] = 1;
    shadow.diff_copy_into(start + 4 * K, start + 7 * K, &mut dirty);
    assert_eq!(dirty, [(4 * K, 7 * K)]);
}

#[test]
fn guarded_diff_zeroes_only_the_requested_part_of_a_hole() {
    use super::{KERNEL_PAGE as K, Shadow};
    use windows_sys::Win32::System::Memory::{
        MEM_RELEASE, MEM_RESERVE, PAGE_NOACCESS, VirtualAlloc, VirtualFree,
    };

    assert!(crate::safecopy::on());
    // SAFETY: reserve three inaccessible pages without committing them.
    let hole = unsafe { VirtualAlloc(std::ptr::null(), 3 * K, MEM_RESERVE, PAGE_NOACCESS) };
    assert!(!hole.is_null());
    let start = hole as usize;
    let mut seen = vec![7u8; 3 * K];
    let shadow = Shadow::unbacked(start as u64, seen.as_mut_ptr(), seen.len() as u64, true);
    let mut dirty = Vec::new();
    shadow.diff_copy_into(start + 11, start + 3 * K - 7, &mut dirty);
    assert_eq!(dirty, [(11, 3 * K - 7)]);
    assert_eq!(&seen[..11], &[7; 11]);
    assert!(seen[11..3 * K - 7].iter().all(|&byte| byte == 0));
    assert_eq!(&seen[3 * K - 7..], &[7; 7]);
    dirty.clear();
    shadow.diff_copy_into(start + 11, start + 3 * K - 7, &mut dirty);
    assert!(dirty.is_empty());
    // SAFETY: release exactly the reservation above after the last read.
    assert_ne!(unsafe { VirtualFree(hole, 0, MEM_RELEASE) }, 0);
}

#[test]
#[ignore = "manual timing of guarded fallback and mapped control"]
fn guarded_sparse_micro() {
    use super::{KERNEL_PAGE as K, Shadow};
    use windows_sys::Win32::System::Memory::{
        MEM_RELEASE, MEM_RESERVE, PAGE_NOACCESS, VirtualAlloc, VirtualFree,
    };
    assert!(crate::safecopy::on());
    const N: usize = 96 * K;
    // SAFETY: the reservation stays inaccessible until released below.
    let ptr = unsafe { VirtualAlloc(std::ptr::null(), N, MEM_RESERVE, PAGE_NOACCESS) };
    assert!(!ptr.is_null());
    let mut memory = vec![0u8; N + K];
    let mut seen = vec![0u8; N];
    for (tag, start) in [
        ("hole", ptr as usize),
        ("mapped", (memory.as_mut_ptr() as usize).next_multiple_of(K)),
    ] {
        let shadow = Shadow::unbacked(start as u64, seen.as_mut_ptr(), N as u64, true);
        let mut dirty = Vec::new();
        let mut times = vec![];
        for step in 0..111 {
            let now = std::time::Instant::now();
            shadow.diff_copy_into(start, start + N, &mut dirty);
            if step >= 10 {
                times.push(now.elapsed().as_nanos());
            }
            assert!(dirty.is_empty());
        }
        times.sort();
        println!(
            "{tag} ns p50={} p95={} max={}",
            times[50], times[95], times[100]
        );
    }
    // SAFETY: all reads of this reservation have finished.
    assert_ne!(unsafe { VirtualFree(ptr, 0, MEM_RELEASE) }, 0);
}

#[test]
fn refresh_fragment_retries_once_across_remaps_without_waiting_for_an_even_epoch() {
    use super::Shadow;

    for (first, next, attempts, last_ok) in [(4, 4, 1, false), (4, 6, 2, true), (5, 5, 2, false), (4, 5, 2, false)] {
        let mut epochs = [first, next].into_iter();
        let mut calls = 0;
        let mut bytes = [7u8; 16];
        Shadow::read_refresh_fragment(
            &mut bytes,
            || epochs.next().expect("do not poll the mapping epoch"),
            |buf| {
                calls += 1;
                buf[0] = 9; // Failed reads may leave a prefix behind.
                if calls == 2 && last_ok {
                    buf.fill(3);
                    return true;
                }
                false
            },
        );
        assert_eq!(calls, attempts);
        assert_eq!(bytes, [if last_ok { 3 } else { 0 }; 16]);
    }
}
