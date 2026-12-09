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
