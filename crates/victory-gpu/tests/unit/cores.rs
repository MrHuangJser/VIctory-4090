use super::*;

#[test]
fn the_fast_cores_are_those_of_the_best_class_if_there_is_a_worse_one() {
    assert_eq!(fast_of(&[(256, 1), (257, 1), (258, 0)]), [256, 257]);
    assert!(fast_of(&[(256, 0), (257, 0)]).is_empty());
    assert!(fast_of(&[]).is_empty());
    assert_eq!(fast_from(&[(256, 1, 0, 0), (257, 1, 4, 2), (258, 0, 16, 8)], 4), [257]);
    assert_eq!(fast_from(&[(256, 1, 0, 0), (257, 1, 4, 2), (258, 0, 16, 8)], 0), [256, 257]);
    assert!(fast_from(&[(256, 0, 0, 0), (257, 0, 4, 2)], 0).is_empty());
    assert!(!cpu_sets().is_empty());
    std::thread::spawn(|| keep_on_fast_cores("test")).join().unwrap();
    std::thread::spawn(|| {
        hold_on_fast_cores(true);
        hold_on_fast_cores(false);
    })
    .join()
    .unwrap();
}

#[test]
fn the_cores_under_the_larger_cache_are_told_apart() {
    let sets = [(256, 0), (257, 1), (258, 2), (259, 3)];
    assert_eq!(big_cache_of(&sets, &[(0b0011, 96 << 20), (0b1100, 32 << 20)]), [256, 257]);
    assert!(big_cache_of(&sets[..2], &[(0b01, 32 << 20), (0b10, 32 << 20)]).is_empty());
    assert!(big_cache_of(&sets[..2], &[(0b11, 96 << 20)]).is_empty());
    assert!(big_cache_of(&sets, &[]).is_empty());
    assert!(big_cache_of(&[], &[(0b11, 96 << 20)]).is_empty());
    // 16 of 32 or 12 of 24 like logical processors under the larger cache: two halves; 8 of 24 or 8 of 32: none.
    let like = |n: u8| (0..n).map(|i| (256 + u32::from(i), 0u8, i, i / 2)).collect::<Vec<_>>();
    let low = |n: u8| (1usize << n) - 1;
    let two = |big: u8, all: u8| [(low(big), 96 << 20), (low(all) & !low(big), 32 << 20)];
    assert_eq!(split(&like(32), &two(16, 32)).map(|h| (h.0.len(), h.1.len())), Some((16, 16)));
    assert_eq!(split(&like(24), &two(12, 24)).map(|h| (h.0.len(), h.1.len())), Some((12, 12)));
    assert_eq!(split(&like(24), &two(8, 24)), None);
    assert_eq!(split(&like(32), &two(8, 32)), None);
    assert_eq!(split(&like(32), &[(low(32), 32 << 20)]), None);
    let mut hybrid = like(32);
    hybrid[31].1 = 1;
    assert_eq!(split(&hybrid, &two(16, 32)), None);
    let all32 = like(32);
    let (big32, _) = split(&all32, &two(16, 32)).unwrap();
    let (primary, others) = carve_core(&all32, &big32).unwrap();
    assert_eq!(primary, 256);
    assert_eq!(others.len(), 14);
    assert!(!others.contains(&256) && !others.contains(&257));
    // This PC's own, whatever it has: the part found is some of its sets, not all.
    let sets: Vec<(u32, u8)> = cpu_sets().iter().map(|s| (s.0, s.2)).collect();
    let big = big_cache_of(&sets, &last_level_caches());
    assert!(big.len() < sets.len().max(1) && big.iter().all(|id| sets.iter().any(|s| s.0 == *id)));
    println!("{} logical processors, {} under the larger cache, halves: {}", sets.len(), big.len(), halves().is_some());
}

/// With `VICTORY_TEST_PLACE=1`, for the cost tests after it in one process (`--include-ignored
/// --test-threads=1 --exact`, by name): the process placed as in a run of the title.
#[test]
#[ignore]
fn the_process_is_placed_for_later_tests() {
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessDefaultCpuSets};
    if std::env::var_os("VICTORY_TEST_PLACE").is_none_or(|v| v != "1") {
        return;
    }
    place_process();
    let (mut ids, mut count) = ([0u32; 256], 0u32);
    // SAFETY: a query into a buffer of that many ids.
    assert!(unsafe { GetProcessDefaultCpuSets(GetCurrentProcess(), ids.as_mut_ptr(), ids.len() as u32, &mut count) } != 0);
    assert_eq!(ids[..count as usize], *PROCESS_SETS.get().map_or(&[][..], Vec::as_slice));
    println!("placed on {count} of {} logical processors", cpu_sets().len());
}

#[test]
fn list_worker_priority_drops_below_normal_only_when_placed_or_overridden() {
    use windows_sys::Win32::System::Threading::THREAD_PRIORITY_BELOW_NORMAL;
    // When not placed on one CCD, preserve `VICTORY_HELPER_PRIORITY` behaviour.
    assert_eq!(list_priority_for(false, None, None), None);
    assert_eq!(list_priority_for(false, None, Some(1)), Some(1));
    assert_eq!(list_priority_for(false, Some("-1"), Some(1)), Some(-1));
    // When placed on one V-Cache CCD, drop below normal unless explicitly overridden.
    assert_eq!(list_priority_for(true, None, Some(1)), Some(THREAD_PRIORITY_BELOW_NORMAL));
    assert_eq!(list_priority_for(true, None, None), Some(THREAD_PRIORITY_BELOW_NORMAL));
    assert_eq!(list_priority_for(true, Some("0"), Some(1)), Some(0));
    assert_eq!(list_priority_for(true, Some("9"), Some(1)), Some(2));
    assert_eq!(list_priority_for(true, Some("-9"), Some(1)), Some(-2));
    assert_eq!(list_priority_for(true, Some("bad"), Some(1)), Some(THREAD_PRIORITY_BELOW_NORMAL));
}

#[test]
fn submit_core_alone_picks_last_vcache_core_and_leaves_all_other_cores_free() {
    // 12C/24T dual-CCD (e.g. Ryzen 9 7900X3D): CCD0 cores 0..6 (LPs 0..12),
    // CCD1 cores 6..12 (LPs 12..24).
    let sets: Vec<(u32, u8, u8, u8)> = (0..24u8)
        .map(|lp| (256 + u32::from(lp), 0, lp, lp / 2))
        .collect();
    let big: Vec<u32> = (0..12u32).map(|lp| 256 + lp).collect();
    let (core, id, mask, others) = pick_submit_core_alone(&sets, Some(&big)).expect("carved");
    // Last physical core on CCD0 (core 5, primary LP 10, avoiding core 0 interrupts).
    assert_eq!(core, 5);
    assert_eq!(id, 256 + 10);
    assert_eq!(mask, 1usize << 10);
    // All 11 other physical cores (22 LPs across CCD0 + CCD1) stay free.
    assert_eq!(others.len(), 22);
    assert!(!others.contains(&(256 + 10)));
    assert!(!others.contains(&(256 + 11)));
    // Uniform CPU (no V-Cache split) falls back to last physical core (core 11).
    let (u_core, u_id, u_mask, u_others) = pick_submit_core_alone(&sets, None).expect("carved");
    assert_eq!(u_core, 11);
    assert_eq!(u_id, 256 + 22);
    assert_eq!(u_mask, 1usize << 22);
    assert_eq!(u_others.len(), 22);
}

#[test]
fn vcache_submit_keeps_memory_sweepers_on_vcache_ccd() {
    for name in ["victory-wide", "victory-wide-sub", "victory-land", "victory-relay"] {
        assert!(stays_on_title_vcache(OffTitleCcd::VcacheSubmit, name), "{name}");
        assert!(!stays_on_title_vcache(OffTitleCcd::VcacheAll, name), "{name}");
        assert!(!stays_on_title_vcache(OffTitleCcd::WorkerCcd, name), "{name}");
    }
    for name in ["victory-list", "victory-ask", "victory-send", "victory-heap-sync", "victory-heap-textures"] {
        assert!(!stays_on_title_vcache(OffTitleCcd::VcacheSubmit, name), "{name}");
    }
}

#[test]
fn streaming_spill_is_enabled_by_default_and_disabled_only_by_zero() {
    assert!(streaming_spill_for(None));
    assert!(streaming_spill_for(Some("1")));
    assert!(streaming_spill_for(Some("true")));
    assert!(!streaming_spill_for(Some("0")));
    assert!(!streaming_spill_for(Some(" 0 ")));
}

#[test]
fn submit_sibling_is_disabled_by_default_and_enabled_only_by_one() {
    assert!(!submit_sibling_for(None));
    assert!(!submit_sibling_for(Some("0")));
    assert!(!submit_sibling_for(Some("true")));
    assert!(submit_sibling_for(Some("1")));
    assert!(submit_sibling_for(Some(" 1 ")));
}

#[test]
fn vcache_carve_excludes_both_submit_core_and_send_sibling_from_streaming_spill() {
    // 12C/24T dual-CCD (e.g. Ryzen 9 7900X3D): CCD0 LPs 0..12, CCD1 LPs 12..24.
    let sets: Vec<(u32, u8, u8, u8)> = (0..24u8)
        .map(|lp| (256 + u32::from(lp), 0, lp, lp / 2))
        .collect();
    let big: Vec<u32> = (0..12u32).map(|lp| 256 + lp).collect();
    let rest: Vec<u32> = (12..24u32).map(|lp| 256 + lp).collect();
    let (sub_id, sub_mask, title_sets, title_mask) = carve_last_core(&sets, &big).expect("carved");
    let (sib_id, sib_mask) = submit_sibling_of(&sets, &big).expect("sibling");
    let workers_mask = sets
        .iter()
        .filter(|s| rest.contains(&s.0))
        .fold(0usize, |m, s| m | (1usize << s.2));
    let spill_mask = title_mask | workers_mask;
    // Submit core (LP 10) and victory-send/ask/heap-sync sibling (LP 11) are strictly excluded.
    assert_eq!(sub_id, 256 + 10);
    assert_eq!(sib_id, 256 + 11);
    assert_eq!(spill_mask & sub_mask, 0);
    assert_eq!(spill_mask & sib_mask, 0);
    assert!(!title_sets.contains(&sub_id));
    assert!(!title_sets.contains(&sib_id));
    assert_eq!(spill_mask.count_ones(), 22);
}

/// Stand-ins for the title's threads beside the cost tests after this one: `VICTORY_TEST_LOAD=<n>` (none
/// without), each through 4 MB of its own; prints their passes a second and one more thread's time for 256.
#[test]
#[ignore]
fn the_tests_after_this_have_busy_threads_beside_them() {
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::time::{Duration, Instant};
    use windows_sys::Win32::System::Threading::GetCurrentProcessorNumber;
    static RAN_ON: AtomicUsize = AtomicUsize::new(0);
    static PASSES: AtomicU64 = AtomicU64::new(0);
    fn pass(words: &mut [u64], sum: &mut u64) {
        for word in words {
            *word = word.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(*sum);
            *sum ^= *word >> 7;
        }
        std::hint::black_box(*sum);
    }
    let Some(threads) = std::env::var("VICTORY_TEST_LOAD").ok().and_then(|v| v.trim().parse::<usize>().ok()) else { return };
    for t in 0..threads {
        std::thread::spawn(move || {
            let (mut words, mut sum) = (vec![t as u64; 4 << 17], 0u64);
            loop {
                pass(&mut words, &mut sum);
                PASSES.fetch_add(1, Ordering::Relaxed);
                // SAFETY: a plain query.
                RAN_ON.fetch_or(1 << unsafe { GetCurrentProcessorNumber() }, Ordering::Relaxed);
            }
        });
    }
    std::thread::sleep(Duration::from_millis(250));
    let (began, before) = (Instant::now(), PASSES.load(Ordering::Relaxed));
    std::thread::sleep(Duration::from_secs(1));
    let rate = (PASSES.load(Ordering::Relaxed) - before) as f64 / began.elapsed().as_secs_f64();
    let (mut words, mut sum, began) = (vec![1u64; 4 << 17], 0u64, Instant::now());
    for _ in 0..256 {
        pass(&mut words, &mut sum);
    }
    let one = began.elapsed().as_secs_f64() * 1e3;
    let on = RAN_ON.load(Ordering::Relaxed);
    println!("{threads} busy threads, on logical processors {on:#x}: {rate:.0} passes a second; one more thread: 256 passes in {one:.1} ms");
}

#[test]
fn ask_core_mode_parses_sibling_core_ccd1_and_defaults_sibling() {
    assert_eq!(ask_core_mode_for(None), AskCore::Sibling);
    assert_eq!(ask_core_mode_for(Some("")), AskCore::Sibling);
    assert_eq!(ask_core_mode_for(Some("sibling")), AskCore::Sibling);
    assert_eq!(ask_core_mode_for(Some(" SIB ")), AskCore::Sibling);
    assert_eq!(ask_core_mode_for(Some("1")), AskCore::Sibling);
    assert_eq!(ask_core_mode_for(Some("core")), AskCore::Core);
    assert_eq!(ask_core_mode_for(Some("CCD1_CORE")), AskCore::Core);
    assert_eq!(ask_core_mode_for(Some("ccd1")), AskCore::Ccd1);
    assert_eq!(ask_core_mode_for(Some("off")), AskCore::Ccd1);
    assert_eq!(ask_core_mode_for(Some("0")), AskCore::Ccd1);
}
