#[test]
fn a_size_copy_goes_behind_its_list_only_when_each_condition_holds() {
    use super::late;
    let yes = || true;
    let no = || false;
    // Switch off.
    assert!(!late(false, 8, false, None, yes));
    // Longer than a size.
    assert!(!late(true, 65, false, None, yes));
    assert!(late(true, 64, false, None, yes));
    // The destination has a host copy (not in place).
    assert!(!late(true, 8, true, None, yes));
    // No source copy: only out of the builder's size pages.
    assert!(!late(true, 8, false, None, no));
    assert!(late(true, 8, false, None, yes));
    // A source copy: the shaders' (written or stores kept), never in place;
    // the size pages are not asked.
    assert!(late(true, 8, false, Some((false, false, true)), no));
    assert!(late(true, 8, false, Some((true, false, false)), no));
    assert!(!late(true, 8, false, Some((false, false, false)), yes));
    assert!(!late(true, 8, false, Some((true, true, true)), yes));
}

#[test]
fn by_address_sources_are_the_shaders_only_when_asked() {
    // (written, in place, stores kept, switch)
    assert!(super::owned(true, false, false, false));
    assert!(!super::owned(true, true, false, false));
    assert!(!super::owned(false, false, true, false));
    assert!(super::owned(false, false, true, true));
    assert!(!super::owned(false, true, true, true));
    assert!(!super::owned(false, false, false, true));
}

#[test]
fn narrow_barriers_submode_parsing() {
    use super::{NARROW_ALL, NARROW_GROUPS, NARROW_LEGACY, NARROW_PLACE, NARROW_SYNC, parse_narrow_barriers};
    assert_eq!(parse_narrow_barriers(None), 0);
    assert_eq!(parse_narrow_barriers(Some("")), 0);
    assert_eq!(parse_narrow_barriers(Some("0")), 0);
    assert_eq!(parse_narrow_barriers(Some("off")), 0);
    assert_eq!(parse_narrow_barriers(Some("none")), 0);
    assert_eq!(parse_narrow_barriers(Some("1")), NARROW_ALL);
    assert_eq!(parse_narrow_barriers(Some("all")), NARROW_ALL);
    assert_eq!(parse_narrow_barriers(Some("place")), NARROW_PLACE);
    assert_eq!(parse_narrow_barriers(Some("groups")), NARROW_GROUPS);
    assert_eq!(parse_narrow_barriers(Some("legacy")), NARROW_LEGACY);
    assert_eq!(parse_narrow_barriers(Some("sync")), NARROW_SYNC);
    assert_eq!(parse_narrow_barriers(Some("place, sync")), NARROW_PLACE | NARROW_SYNC);
    assert_eq!(parse_narrow_barriers(Some("GROUPS+legacy")), NARROW_GROUPS | NARROW_LEGACY);
}

/// What copies with two sides cost to make (ignored: a measurement for
/// `VICTORY_CARD_ALL`): buffers of 64 KiB on the card and in the PC's
/// memory.
#[test]
#[ignore]
fn small_buffers_cost() {
    let Some(host) = super::host() else {
        return;
    };
    const N: usize = 1000;
    let used = || host.video_memory().map_or(0, |m| m[1] >> 20);
    let before = used();
    let t = std::time::Instant::now();
    let card: Vec<_> = (0..N).map(|_| host.uav_buffer(1 << 16)).collect();
    let card_us = t.elapsed().as_micros() as f64 / N as f64;
    let after = used();
    let t = std::time::Instant::now();
    let pc: Vec<_> = (0..N).map(|_| host.shared_buffer(1 << 16)).collect();
    let pc_us = t.elapsed().as_micros() as f64 / N as f64;
    println!(
        "{N} buffers of 64 KiB: on the card {card_us:.0} us each, {} MB of its memory; in the PC's memory {pc_us:.0} us each",
        after.saturating_sub(before)
    );
    drop((card, pc));
}

#[test]
fn place_constant_reads_what_place_copy_wrote() {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree};
    let Some(host) = super::host() else {
        return;
    };
    const LEN: usize = 64 << 10;
    // SAFETY: fresh 64 KiB page-aligned allocation for the test.
    let base = unsafe { VirtualAlloc(std::ptr::null(), LEN, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) } as usize;
    assert!(base != 0);
    // Initialize source bytes outside the destination range.
    let src = base + 4096;
    let dst = base + 8192;
    // SAFETY: `base..base + LEN` is committed read-write memory.
    unsafe {
        for i in 0..512 {
            ((src + i) as *mut u8).write((i.wrapping_mul(37) ^ 0xa5) as u8);
        }
    }
    crate::shadow::register(0x501a_ce01, base as u64, LEN as u64);
    let _shadow = crate::shadow::find(dst as u64, 512).expect("shadow for registered range");
    let list = host.new_list().unwrap();
    assert!(list.place_copy(dst, src, 512));
    // Partial overlap or disjoint ranges must bail out cleanly.
    assert!(list.place_constant(dst - 16, 64).is_none());
    assert!(list.place_constant(dst + 480, 64).is_none());
    assert!(list.place_constant(base + 16384, 64).is_none());
    let (buf1, gpu1) = list.place_constant(dst, 256).expect("first slice inside placed copy");
    let (buf2, gpu2) = list.place_constant(dst + 256, 256).expect("second slice inside placed copy");
    assert_eq!(gpu1 % 256, 0);
    assert_eq!(gpu2 % 256, 0);
    assert!(!list.deferred().copies.iter().any(|s| matches!(s, super::Step::Fill(..))));

    let (out, out_ptr) = host.shared_buffer(512).unwrap();
    // SAFETY: `list` is open; offsets match `gpu1`/`gpu2` inside `buf1`/`buf2`.
    unsafe {
        let off1 = gpu1 - buf1.GetGPUVirtualAddress();
        let off2 = gpu2 - buf2.GetGPUVirtualAddress();
        list.list.CopyBufferRegion(&out, 0, &buf1, off1, 256);
        list.list.CopyBufferRegion(&out, 256, &buf2, off2, 256);
    }
    list.close();
    host.execute(&[&list]);
    assert_eq!(host.log_messages(), None);
    // SAFETY: `out_ptr` is a 512-byte shared buffer mapping, and `src` is inside `base..base + LEN`.
    let got = unsafe { std::slice::from_raw_parts(out_ptr, 512) };
    let expected = unsafe { std::slice::from_raw_parts(src as *const u8, 512) };
    assert_eq!(got, expected);
    crate::shadow::unregister(0x501a_ce01, base as u64);
    // SAFETY: `base` was allocated with `VirtualAlloc` and `list` has finished.
    unsafe {
        VirtualFree(base as *mut _, 0, MEM_RELEASE);
    }
}

#[test]
fn place_constant_recycles_placed_cbv_into_uav_pool() {
    use std::sync::atomic::Ordering;
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree};
    let Some(host) = super::host() else {
        return;
    };
    const LEN: usize = 64 << 10;
    // SAFETY: fresh 64 KiB page-aligned allocation for the test.
    let base = unsafe { VirtualAlloc(std::ptr::null(), LEN, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) } as usize;
    assert!(base != 0);
    let src = base + 4096;
    let dst = base + 8192;
    crate::shadow::register(0x501a_ce02, base as u64, LEN as u64);
    let _shadow = crate::shadow::find(dst as u64, 256).expect("shadow for registered range");

    let list = host.new_list().unwrap();
    assert!(list.place_copy(dst, src, 256));
    let (_buf1, gpu1) = list.place_constant(dst, 256).expect("first placed_cbv");
    list.close();
    assert!(list.deferred().placed_cbv.is_none(), "close() must move placed_cbv into retired_uavs");
    assert!(
        !list.deferred().retired_uavs.is_empty(),
        "close() must queue placed_cbv for UAV_SPARE retirement"
    );
    host.execute(&[&list]);
    list.reset();

    let hits_before = super::uav_pool::UAV_SPARE_STATS[0].load(Ordering::Relaxed);
    assert!(list.place_copy(dst, src, 256));
    let (_buf2, gpu2) = list.place_constant(dst, 256).expect("reused placed_cbv");
    list.close();
    host.execute(&[&list]);
    let hits_after = super::uav_pool::UAV_SPARE_STATS[0].load(Ordering::Relaxed);
    assert!(
        hits_after > hits_before,
        "second place_constant must reuse a pooled UAV buffer (hits {hits_before} -> {hits_after}, gpu1={gpu1:#x}, gpu2={gpu2:#x})"
    );
    assert_eq!(host.log_messages(), None);

    crate::shadow::unregister(0x501a_ce02, base as u64);
    // SAFETY: `base` was allocated with `VirtualAlloc` and `list` has finished.
    unsafe {
        VirtualFree(base as *mut _, 0, MEM_RELEASE);
    }
}

#[test]
fn placed_prepare_direct_nonfree_and_whole_free_skip_redundant_readback() {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree,
    };
    let Some(_host) = super::host() else { return };
    const LEN: usize = 64 << 10;
    // SAFETY: committed RW pages for source & destination.
    let src = unsafe { VirtualAlloc(std::ptr::null(), LEN, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) } as usize;
    let dst = unsafe { VirtualAlloc(std::ptr::null(), LEN, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) } as usize;
    // Reserved-only (uncommitted) region to verify sparse fallback still returns `None`.
    let unmapped = unsafe { VirtualAlloc(std::ptr::null(), LEN, MEM_RESERVE, PAGE_READWRITE) } as usize;
    assert!(src != 0 && dst != 0 && unmapped != 0);
    // SAFETY: `src` is committed RW for `LEN` bytes.
    unsafe {
        for i in 0..LEN {
            ((src + i) as *mut u8).write((i.wrapping_mul(29) ^ 0x5A) as u8);
        }
    }
    crate::shadow::register(0x501a_ce03, dst as u64, LEN as u64);
    let shadow = crate::shadow::find(dst as u64, LEN as u64).expect("shadow");
    let mut upload = vec![0xEEu8; LEN];

    // 1) `!free` with `from = Some(...)`: copies directly into `upload`, leaves `dst` untouched, returns `None`.
    let p = super::Placed { dst, src, len: LEN, shadow: shadow.clone(), from: Some(upload.as_mut_ptr() as usize) };
    assert!(p.prepare(false).is_none());
    // SAFETY: `src` and `dst` are committed RW.
    unsafe {
        assert_eq!(upload.as_slice(), std::slice::from_raw_parts(src as *const u8, LEN));
        assert!(std::slice::from_raw_parts(dst as *const u8, LEN).iter().all(|&b| b == 0));
    }

    // 2) `free = true` with committed `dst`: fast `copy_mapped_whole` returns `Some(bytes)` without readback.
    upload.fill(0xAA);
    let got = p.prepare(true).expect("committed dst returns Some(bytes)");
    // SAFETY: `src` and `dst` are committed RW.
    unsafe {
        let src_slice = std::slice::from_raw_parts(src as *const u8, LEN);
        let dst_slice = std::slice::from_raw_parts(dst as *const u8, LEN);
        assert_eq!(got.as_slice(), src_slice);
        assert_eq!(dst_slice, src_slice);
        assert_eq!(upload.as_slice(), src_slice);
    }

    // 3) `free = true` with uncommitted `dst`: `copy_mapped_whole` returns `false`, fallback returns `None`.
    let p_unmapped = super::Placed { dst: unmapped, src, len: LEN, shadow, from: None };
    assert!(p_unmapped.prepare(true).is_none());

    crate::shadow::unregister(0x501a_ce03, dst as u64);
    // SAFETY: freeing allocations made above.
    unsafe {
        VirtualFree(src as *mut _, 0, MEM_RELEASE);
        VirtualFree(dst as *mut _, 0, MEM_RELEASE);
        VirtualFree(unmapped as *mut _, 0, MEM_RELEASE);
    }
}

/// `--release` A/B pre-screen measuring legacy `Placed::prepare` (intermediate
/// `vec![0u8; len]` + double memcpy on `!free`, and second `vec` + `read_into`
/// and memcmp on `free`) vs Wave 9 C3 (`copy_mapped` direct on `!free` and
/// `copy_mapped_whole` zero-readback on `free`) across 64 copies/frame.
///
/// Run: `cargo test --release -p victory-gpu --lib perf_screen_wave9_placed_prepare -- --ignored --nocapture --test-threads=1`
#[test]
#[ignore = "perf-screen"]
fn perf_screen_wave9_placed_prepare() {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree,
    };
    let Some(_host) = super::host() else { return };
    const LEN: usize = 128 << 10; // 128 KiB representative placed copy
    const COPIES_PER_FRAME: usize = 64; // 32 !free + 32 free
    const WARMUP: usize = 5;
    const SAMPLES: usize = 25;

    // SAFETY: committed RW pages.
    let src = unsafe { VirtualAlloc(std::ptr::null(), LEN, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) } as usize;
    let dst = unsafe { VirtualAlloc(std::ptr::null(), LEN, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) } as usize;
    assert!(src != 0 && dst != 0);
    // SAFETY: committed RW.
    unsafe {
        for i in 0..LEN {
            ((src + i) as *mut u8).write((i.wrapping_mul(17) ^ 0x3C) as u8);
        }
    }
    crate::shadow::register(0x501a_ce04, dst as u64, LEN as u64);
    let shadow = crate::shadow::find(dst as u64, LEN as u64).expect("shadow");
    let mut upload = vec![0u8; LEN];
    let p = super::Placed { dst, src, len: LEN, shadow, from: Some(upload.as_mut_ptr() as usize) };

    let mut base_us = Vec::with_capacity(SAMPLES);
    let mut cand_us = Vec::with_capacity(SAMPLES);

    // Legacy baseline reproducing pre-Wave-9 `Placed::prepare`.
    let legacy_prepare = |p: &super::Placed, free: bool| -> Option<Vec<u8>> {
        if !free && p.from.is_none() {
            return None;
        }
        let mut bytes = vec![0u8; p.len];
        super::copy_mapped(bytes.as_mut_ptr(), p.src as *const u8, p.len, false);
        if let Some(to) = p.from {
            // SAFETY: valid `upload` slice of `p.len` bytes.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), to as *mut u8, p.len) };
        }
        if !free {
            return None;
        }
        super::copy_mapped(p.dst as *mut u8, bytes.as_ptr(), p.len, true);
        crate::watch::wrote(p.dst, p.len);
        let mut there = vec![0u8; p.len];
        (super::read_into(p.dst as *const u8, &mut there) && there == bytes).then_some(bytes)
    };

    for iter in 0..(WARMUP + SAMPLES) {
        let t0 = std::time::Instant::now();
        let mut acc = 0usize;
        for i in 0..COPIES_PER_FRAME {
            if let Some(v) = legacy_prepare(&p, (i & 1) == 0) {
                acc = acc.wrapping_add(v[0] as usize);
            }
        }
        std::hint::black_box(acc);
        let us = t0.elapsed().as_secs_f64() * 1e6;
        if iter >= WARMUP {
            base_us.push(us);
        }
    }

    for iter in 0..(WARMUP + SAMPLES) {
        let t0 = std::time::Instant::now();
        let mut acc = 0usize;
        for i in 0..COPIES_PER_FRAME {
            if let Some(v) = p.prepare((i & 1) == 0) {
                acc = acc.wrapping_add(v[0] as usize);
            }
        }
        std::hint::black_box(acc);
        let us = t0.elapsed().as_secs_f64() * 1e6;
        if iter >= WARMUP {
            cand_us.push(us);
        }
    }

    crate::shadow::unregister(0x501a_ce04, dst as u64);
    // SAFETY: freeing allocations made above.
    unsafe {
        VirtualFree(src as *mut _, 0, MEM_RELEASE);
        VirtualFree(dst as *mut _, 0, MEM_RELEASE);
    }

    let stats = |v: &mut Vec<f64>| -> (f64, f64, f64) {
        v.sort_by(|a, b| a.total_cmp(b));
        (v[v.len() / 2], v[(v.len() * 95) / 100], v[(v.len() * 3) / 4] - v[v.len() / 4])
    };
    let (b_med, b_p95, b_iqr) = stats(&mut base_us);
    let (c_med, c_p95, c_iqr) = stats(&mut cand_us);
    eprintln!(
        "perf_screen_wave9_placed_prepare (64x128 KiB, 32 !free + 32 free): baseline med={b_med:.1} us p95={b_p95:.1} us iqr={b_iqr:.1} us | candidate med={c_med:.1} us p95={c_p95:.1} us iqr={c_iqr:.1} us | speedup={:.2}x",
        b_med / c_med.max(1e-9),
    );
}
