use super::*;
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_DECOMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_NOACCESS, PAGE_READONLY, PAGE_READWRITE, VirtualAlloc,
    VirtualFree, VirtualProtect,
};

struct Pages(*mut u8, usize);

impl Pages {
    fn new(len: usize) -> Pages {
        // SAFETY: plain allocation.
        let at = unsafe { VirtualAlloc(std::ptr::null(), len, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) };
        assert!(!at.is_null());
        Pages(at.cast(), len)
    }
    fn fill(&self) {
        for i in 0..self.1 {
            // SAFETY: inside the allocation.
            unsafe { self.0.add(i).write((i * 31 + 7) as u8) };
        }
    }
}

impl Drop for Pages {
    fn drop(&mut self) {
        // SAFETY: our allocation.
        unsafe { VirtualFree(self.0.cast(), 0, MEM_RELEASE) };
    }
}

#[test]
fn copies_every_length_and_alignment() {
    assert!(on());
    let (a, b) = (Pages::new(1 << 16), Pages::new(1 << 16));
    a.fill();
    for len in [0usize, 1, 3, 4, 7, 8, 9, 15, 16, 17, 31, 32, 33, 63, 64, 65, 100, 255, 513, 1023, 1024, 1025, 4095, 4096, 4097, 60_000] {
        for (da, sa) in [(0usize, 0usize), (1, 0), (0, 3), (5, 2)] {
            // SAFETY: inside the two allocations.
            unsafe {
                std::ptr::write_bytes(b.0, 0xEE, b.1);
                assert!(copy(b.0.add(da), a.0.add(sa), len));
                let (to, from) = (std::slice::from_raw_parts(b.0, b.1), std::slice::from_raw_parts(a.0, a.1));
                assert_eq!(to[da..da + len], from[sa..sa + len]);
                assert!(to[..da].iter().chain(&to[da + len..]).all(|&x| x == 0xEE));
            }
        }
    }
}

#[test]
fn copy_wc_matches_across_lengths_alignments_and_faults() {
    assert!(on());
    let (a, b) = (Pages::new(1 << 16), Pages::new(1 << 16));
    a.fill();
    for len in [0usize, 1, 7, 15, 31, 32, 33, 127, 128, 255, 256, 257, 300, 513, 1024, 4096, 60_000] {
        for (da, sa) in [(0usize, 0usize), (1, 0), (0, 3), (17, 5), (31, 13)] {
            // SAFETY: inside the two allocations.
            unsafe {
                std::ptr::write_bytes(b.0, 0xCC, b.1);
                assert!(copy_wc(b.0.add(da), a.0.add(sa), len));
                let (to, from) = (std::slice::from_raw_parts(b.0, b.1), std::slice::from_raw_parts(a.0, a.1));
                assert_eq!(to[da..da + len], from[sa..sa + len], "len={len} da={da} sa={sa}");
                assert!(to[..da].iter().chain(&to[da + len..]).all(|&x| x == 0xCC));
            }
        }
    }
    // Fault handling: second page made PAGE_NOACCESS must return false cleanly.
    let src = Pages::new(8192);
    let dst = Pages::new(8192);
    let mut old = 0u32;
    // SAFETY: protecting the second page of our own allocation.
    assert_ne!(unsafe { VirtualProtect(src.0.add(4096).cast(), 4096, PAGE_NOACCESS, &mut old) }, 0);
    // SAFETY: `copy_wc` catches the read fault via `failing_exit`.
    assert!(!unsafe { copy_wc(dst.0.add(7), src.0, 8192 - 7) });
    // Restore protection before `Pages::drop`.
    // SAFETY: restoring previous protection on our allocation.
    let _ = unsafe { VirtualProtect(src.0.add(4096).cast(), 4096, old, &mut old) };
}

/// The records that differ get their bits and go over those last seen;
/// a page that is not there fails, with the records before it done.
#[test]
fn changed_records_are_found_and_taken() {
    assert!(on());
    let pages = Pages::new(3 << 12);
    pages.fill();
    let records: usize = (3 << 12) / 32;
    // SAFETY: inside the allocation.
    let title = unsafe { std::slice::from_raw_parts(pages.0, pages.1) }.to_vec();
    let mut seen = title.clone();
    let mut differ = Vec::new();
    for n in [0usize, 1, 63, 64, 65, 200, 383] {
        seen[n * 32 + n % 32] ^= 0x11;
        differ.push(n);
    }
    let mut bits = vec![0u64; records.div_ceil(64)];
    // SAFETY: inside the allocation; `seen` and `bits` are ours.
    assert!(unsafe { changed(pages.0, seen.as_mut_ptr(), records, &mut bits) });
    let found: Vec<usize> = (0..records).filter(|n| bits[n / 64] >> (n % 64) & 1 != 0).collect();
    assert_eq!(found, differ);
    assert_eq!(seen, title);
    bits.fill(0);
    // SAFETY: as above.
    assert!(unsafe { changed(pages.0, seen.as_mut_ptr(), records, &mut bits) });
    assert!(bits.iter().all(|&b| b == 0));
    // The second page is not there: records 0 and 200 (on the third) differ.
    for n in [0usize, 200] {
        seen[n * 32] ^= 0x22;
    }
    // SAFETY: a page of our allocation.
    unsafe { VirtualFree(pages.0.add(4096).cast(), 4096, MEM_DECOMMIT) };
    let mut bits = vec![0u64; records.div_ceil(64)];
    // SAFETY: as above; the page that is not there fails the call.
    assert!(!unsafe { changed(pages.0, seen.as_mut_ptr(), records, &mut bits) });
    let found: Vec<usize> = (0..records).filter(|n| bits[n / 64] >> (n % 64) & 1 != 0).collect();
    assert_eq!(found, [0]);
    assert_eq!(seen[..32], title[..32]);
    assert_ne!(seen[200 * 32..201 * 32], title[200 * 32..201 * 32]);
}

#[test]
fn partial_dword_merge_never_clobbers_concurrent_sibling_u16() {
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};

    struct StopGuard<'a>(&'a AtomicBool);
    impl Drop for StopGuard<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    assert!(on());
    let page = Pages::new(4096);
    // SAFETY: zero-initializing our own 4 KiB page.
    unsafe { std::ptr::write_bytes(page.0, 0, 4096) };

    // Layout: each 4-byte dword holds a GPU-owned low `u16` (bytes 0..2) and a
    // CPU-owned high `u16` (bytes 2..4). A concurrent CPU thread monotonically
    // increments every high `u16` while `safecopy::merge` repeatedly merges
    // changes to the low `u16`s. Scoped thread + `StopGuard` guarantees zero
    // UAF even if an assertion panics.
    let stop = AtomicBool::new(false);
    let start = Barrier::new(2);
    let page_addr = page.0 as usize;
    let (expected, iters) = std::thread::scope(|s| {
        let stop_ref = &stop;
        let start_ref = &start;
        let cpu = s.spawn(move || {
            let mut expected = [0u16; 16];
            let mut iters = 0u64;
            start_ref.wait();
            while !stop_ref.load(Ordering::Acquire) {
                for (i, exp) in expected.iter_mut().enumerate() {
                    let slot = (page_addr + i * 4 + 2) as *const AtomicU16;
                    // SAFETY: aligned `u16` inside `page`, which outlives `scope`.
                    let cur = unsafe { (*slot).load(Ordering::Relaxed) };
                    assert_eq!(
                        cur, *exp,
                        "sibling u16 at dword {i} was clobbered by partial-dword merge (iter={iters})"
                    );
                    let next = exp.wrapping_add(1);
                    // SAFETY: same aligned `u16` slot.
                    unsafe { (*slot).store(next, Ordering::Relaxed) };
                    *exp = next;
                }
                iters = iters.wrapping_add(1);
            }
            (expected, iters)
        });

        let _stop_guard = StopGuard(&stop);
        let mut held = [0u8; 64];
        let mut now = [0u8; 64];
        start.wait();
        for step in 1u16..=20_000 {
            for i in 0..16 {
                let bytes = step.to_le_bytes();
                now[i * 4] = bytes[0];
                now[i * 4 + 1] = bytes[1];
                // High `u16` (bytes 2..4) stays equal in `now` and `held` (unchanged by GPU).
            }
            // SAFETY: 64-byte aligned stretch inside `page`, disjoint `now`/`held`.
            let merged = unsafe { merge(page.0, now.as_ptr(), held.as_mut_ptr(), 64, false) };
            assert!(merged.there);
            assert_eq!(merged.new, 2);
            assert!(merged.bytes <= 32);
        }
        drop(_stop_guard);
        cpu.join().expect("CPU writer thread must not observe any clobbered sibling u16")
    });
    assert!(iters > 0, "CPU writer thread should have executed at least one iteration");
    for (i, exp) in expected.iter().enumerate() {
        let slot = (page.0 as usize + i * 4 + 2) as *const AtomicU16;
        // SAFETY: aligned `u16` inside `page`.
        assert_eq!(unsafe { (*slot).load(Ordering::Relaxed) }, *exp);
    }
}

#[test]
fn merge_reports_exact_written_bytes_for_partial_and_full_dwords() {
    assert!(on());
    let page = Pages::new(4096);
    // SAFETY: zero-initializing our own 4 KiB page.
    unsafe { std::ptr::write_bytes(page.0, 0, 4096) };

    let mut held = [0u8; 64];
    let mut now = [0u8; 64];
    // Partial dword: 1 byte in dword 0, 2 bytes in dword 1, 3 bytes in dword 2, 4 bytes in dword 3 -> 10 bytes total.
    now[0] = 0x11;
    now[4..6].copy_from_slice(&[0x22, 0x23]);
    now[8..11].copy_from_slice(&[0x31, 0x32, 0x33]);
    now[12..16].copy_from_slice(&[0x41, 0x42, 0x43, 0x44]);
    // Pure full-dword block in bytes 32..64: 2 full dwords -> 8 bytes.
    now[32..36].copy_from_slice(&[0x51, 0x52, 0x53, 0x54]);
    now[48..52].copy_from_slice(&[0x61, 0x62, 0x63, 0x64]);

    // SAFETY: 64-byte aligned stretch inside `page`, disjoint `now`/`held`.
    let merged = unsafe { merge(page.0, now.as_ptr(), held.as_mut_ptr(), 64, false) };
    assert!(merged.there);
    assert_eq!(merged.new, 2);
    assert_eq!(merged.bytes, 18, "exact written byte count (10 partial + 8 full)");
}

/// The dwords that changed are stored, and no byte of any other, at
/// every alignment and length; a page that is not there fails.
#[test]
fn only_changed_dwords_are_put() {
    assert!(on());
    let pages = Pages::new(3 << 12);
    for at in [0usize, 1, 2, 3, 4, 13, 4090] {
        for len in [0usize, 1, 3, 4, 5, 31, 32, 33, 64, 100, 1000, 4096] {
            let was: Vec<u8> = (0..len).map(|i| (i * 13 + 1) as u8).collect();
            for step in [1usize, 5, 17, 64, 10_000] {
                let mut now = was.clone();
                for i in (0..len).step_by(step) {
                    now[i] ^= 0x5A;
                }
                // Other threads changed everything meanwhile.
                // SAFETY: inside the allocation.
                unsafe {
                    std::ptr::write_bytes(pages.0, 0xC3, pages.1);
                    assert!(put_changed(pages.0.add(at), &was, &now));
                    let there = std::slice::from_raw_parts(pages.0, pages.1);
                    let base = pages.0.addr();
                    for (k, &byte) in there.iter().enumerate() {
                        let expect = if (at..at + len).contains(&k) {
                            let dword = (base + k) / 4;
                            let changed = (0..len).any(|i| now[i] != was[i] && (base + at + i) / 4 == dword);
                            if changed { now[k - at] } else { 0xC3 }
                        } else {
                            0xC3
                        };
                        if byte != expect {
                            panic!("at {at} len {len} step {step} byte {k}: {byte:#x}, not {expect:#x}");
                        }
                        if k > at + len + 64 {
                            break;
                        }
                    }
                }
            }
        }
    }
    // SAFETY: pages of our allocation.
    unsafe {
        VirtualFree(pages.0.add(4096).cast(), 4096, MEM_DECOMMIT);
        let (was, now) = (vec![0u8; 8192], vec![1u8; 8192]);
        assert!(!put_changed(pages.0, &was, &now));
        // Nothing differs on the page that is not there: nothing fails.
        let mut now = was.clone();
        now[0] = 1;
        assert!(put_changed(pages.0, &was, &now));
    }
}

/// [`merge`] against what it is to do, byte by byte, for every kind of
/// start, end and change: the bytes the card changed arrive in title
/// memory and in what it held, no dword without one is stored.
#[test]
fn a_merge_puts_what_the_card_changed_and_nothing_else() {
    assert!(on());
    let pages = Pages::new(1 << 12);
    let mut seed = 1u32;
    let mut random = move || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed
    };
    for round in 0..4000u32 {
        let at = random() as usize % 100;
        let len = random() as usize % 300;
        let (from, to) = (at, (at + len).min(400));
        let n = to - from;
        let base: Vec<u8> = (0..512).map(|_| random() as u8).collect();
        let was: Vec<u8> = base[from..to].to_vec();
        let mut held = was.clone();
        let mut now = was.clone();
        let mut title = base.clone();
        // The card's writes: dwords and single bytes; the title's: some
        // in the same dwords, some the same values.
        for _ in 0..random() % 12 {
            if n > 0 {
                let i = random() as usize % n;
                now[i] = random() as u8;
            }
            let i = random() as usize % 512;
            title[i] = if (from..to).contains(&i) && round % 3 == 0 { now[i - from] } else { random() as u8 };
        }
        if round % 7 == 0 {
            now.iter_mut().for_each(|b| *b = b.wrapping_add(1));
        }
        // SAFETY: inside the allocation and the vectors.
        let done = unsafe {
            std::ptr::copy_nonoverlapping(title.as_ptr(), pages.0, 512);
            merge(pages.0.add(from), now.as_ptr(), held.as_mut_ptr(), n, round % 2 == 0)
        };
        assert!(done.there);
        // SAFETY: inside the allocation.
        let there = unsafe { std::slice::from_raw_parts(pages.0, 512) };
        for i in 0..512 {
            let wrote = (from..to).contains(&i) && now[i - from] != was[i - from];
            let expect = if wrote { now[i - from] } else { title[i] };
            assert_eq!(there[i], expect, "round {round} byte {i} of {from}..{to}");
        }
        assert_eq!(held, now, "round {round}");
        assert_eq!(done.new == 0, was == now);
        // Found merged already.
        // SAFETY: as above.
        let again = unsafe { merge(pages.0.add(from), now.as_ptr(), held.as_mut_ptr(), n, false) };
        assert_eq!(again, Merged { new: 0, bytes: 0, there: true });
    }
}

/// Title memory that is not there: what the card wrote stays to be
/// looked at again, or is taken, as asked; a page that only cannot be
/// written counts the same.
#[test]
fn a_merge_into_missing_memory_fails() {
    assert!(on());
    let pages = Pages::new(1 << 13);
    let mut old = 0;
    for (missing, take) in [(true, false), (true, true), (false, false), (false, true)] {
        for (at, len) in [(0usize, 4096usize), (4, 64), (7, 1), (40, 100)] {
            let was = vec![1u8; len];
            let mut now = was.clone();
            now[len - 1] = 9;
            let mut held = was.clone();
            // SAFETY: our allocation.
            let done = unsafe {
                if missing {
                    VirtualFree(pages.0.cast(), 4096, MEM_DECOMMIT);
                } else {
                    VirtualProtect(pages.0.cast(), 4096, PAGE_READONLY, &mut old);
                }
                let done = merge(pages.0.add(at), now.as_ptr(), held.as_mut_ptr(), len, take);
                VirtualAlloc(pages.0.cast(), 4096, MEM_COMMIT, PAGE_READWRITE);
                VirtualProtect(pages.0.cast(), 4096, PAGE_READWRITE, &mut old);
                done
            };
            assert!(!done.there);
            assert_eq!(held, if take { now.clone() } else { was.clone() }, "{missing} {take} {at} {len}");
            // Nothing to put: nothing fails.
            let mut held = now.clone();
            // SAFETY: as above; the addresses are no one's.
            let done = unsafe { merge(std::ptr::without_provenance_mut(0x1000 + at), now.as_ptr(), held.as_mut_ptr(), len, take) };
            assert!(done.there && done.new == 0);
        }
    }
}

/// [`merge`] beside threads that write other dwords of the same memory:
/// none of their writes is lost or undone.
#[test]
fn merges_undo_no_write_of_other_threads() {
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    assert!(on());
    let pages = Pages::new(1 << 12);
    let base = pages.0 as usize;
    // SAFETY: committed, aligned memory, only touched as atomics or by
    // the merge's stores of whole dwords.
    let dword = |i: usize| unsafe { &*((base + i * 4) as *const AtomicU32) };
    let stop = AtomicBool::new(false);
    std::thread::scope(|s| {
        let writers: Vec<_> = (0..2usize)
            .map(|w| {
                let stop = &stop;
                s.spawn(move || {
                    let mut value = 1u32;
                    while !stop.load(Ordering::Relaxed) {
                        for i in (w..1024).step_by(4) {
                            // This thread's own dword: nobody else's value.
                            assert_eq!(dword(i).load(Ordering::Relaxed), value - 1, "dword {i}");
                            dword(i).store(value, Ordering::Relaxed);
                        }
                        value += 1;
                    }
                })
            })
            .collect();
        // The card's dwords: every fourth, from the third on.
        let mut held = vec![0u8; 4096];
        for round in 1..3000u32 {
            let mut now = held.clone();
            for i in (2..1024).step_by(4) {
                if i * 7 % 5 != round as usize % 5 {
                    now[i * 4..i * 4 + 4].copy_from_slice(&(round + i as u32).to_le_bytes());
                }
            }
            // SAFETY: the allocation, whole.
            let done = unsafe { merge(base as *mut u8, now.as_ptr(), held.as_mut_ptr(), 4096, false) };
            assert!(done.there);
            for i in (2..1024).step_by(4) {
                let expect = u32::from_le_bytes(now[i * 4..i * 4 + 4].try_into().unwrap());
                assert_eq!(dword(i).load(Ordering::Relaxed), expect);
            }
            for i in (3..1024).step_by(4) {
                assert_eq!(dword(i).load(Ordering::Relaxed), 0);
            }
        }
        stop.store(true, Ordering::Relaxed);
        for w in writers {
            w.join().expect("no write was undone");
        }
    });
}

#[test]
fn differences_are_seen_wherever_they_are() {
    for len in [0usize, 1, 31, 32, 33, 127, 128, 129, 200] {
        let a = vec![7u8; len];
        // SAFETY: the vectors' bytes.
        assert!(!unsafe { differ(a.as_ptr(), a.clone().as_ptr(), len) });
        for at in 0..len {
            let mut b = a.clone();
            b[at] = 8;
            // SAFETY: as above.
            assert!(unsafe { differ(a.as_ptr(), b.as_ptr(), len) }, "{len} {at}");
        }
    }
}

/// What the copies cost (ignored: a measurement): 64 KiB pieces of
/// scattered memory into a buffer the card reads, by the kernel and here.
#[test]
#[ignore]
fn copy_costs() {
    use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    assert!(on());
    let Some(host) = crate::host::host() else { return };
    const N: usize = 128 << 20;
    let from = Pages::new(N);
    from.fill();
    let (_buffer, shared) = host.shared_buffer(N as u64).expect("a shared buffer");
    let plain = Pages::new(N);
    plain.fill();
    for (what, to) in [("a buffer the card reads", shared), ("plain memory", plain.0)] {
        for piece in [64usize, 256, 1 << 10, 4 << 10, 64 << 10] {
            let count = (N / piece).min(4096);
            // A different, scattered piece each time.
            let at = |i: usize| (i * 7919 % (N / piece)) * piece;
            let time = |f: &dyn Fn(usize) -> bool| {
                let mut best = f64::MAX;
                for _ in 0..5 {
                    let t = std::time::Instant::now();
                    for i in 0..count {
                        assert!(f(at(i)));
                    }
                    best = best.min(t.elapsed().as_secs_f64());
                }
                (best * 1e6 / count as f64, count as f64 * piece as f64 / best / 1e9)
            };
            // SAFETY: inside the buffers.
            let kernel = time(&|o| unsafe {
                let mut done = 0;
                ReadProcessMemory(GetCurrentProcess(), from.0.add(o).cast(), to.add(o).cast(), piece, &mut done) != 0
            });
            // SAFETY: as above.
            let here = time(&|o| unsafe { copy(to.add(o), from.0.add(o), piece) });
            // SAFETY: as above.
            let std_copy = time(&|o| unsafe {
                std::ptr::copy_nonoverlapping(from.0.add(o), to.add(o), piece);
                true
            });
            println!(
                "{piece:>6} bytes into {what}: kernel {:.2} us ({:.1} GB/s), rep movsb {:.2} us ({:.1} GB/s), memcpy {:.2} us ({:.1} GB/s)",
                kernel.0, kernel.1, here.0, here.1, std_copy.0, std_copy.1
            );
        }
    }
}

/// Missing, forbidden and read-only pages: the copy fails, at any byte,
/// and the process goes on.
#[test]
fn faults_are_failures() {
    assert!(on());
    let (a, b) = (Pages::new(3 << 12), Pages::new(3 << 12));
    a.fill();
    let mut old = 0;
    // SAFETY: pages of our allocations.
    unsafe {
        assert!(copy(b.0, a.0, b.1));
        VirtualProtect(a.0.add(4096).cast(), 4096, PAGE_NOACCESS, &mut old);
        assert!(!copy(b.0, a.0, b.1));
        assert!(copy(b.0, a.0, 4096));
        assert!(!copy(b.0, a.0.add(8191), 1));
        // Small copies (SSE2 moves) that run into the forbidden page fail too.
        assert!(!copy(b.0, a.0.add(4096 - 20), 40));
        assert!(!copy(b.0, a.0.add(4096 - 3), 8));
        assert!(copy(b.0, a.0.add(4096 - 40), 40));
        assert!(copy(b.0, a.0.add(8192), 4096));
        VirtualProtect(a.0.add(4096).cast(), 4096, PAGE_READWRITE, &mut old);
        VirtualFree(a.0.add(8192).cast(), 4096, MEM_DECOMMIT);
        assert!(!copy(b.0, a.0, b.1));
        VirtualProtect(b.0.add(4096).cast(), 4096, PAGE_READONLY, &mut old);
        assert!(!copy(b.0, a.0, 8192));
        assert!(!copy(std::ptr::without_provenance_mut(0x10), a.0, 4));
        assert!(!copy(b.0, std::ptr::without_provenance(usize::MAX - 7), 4));
        VirtualProtect(b.0.add(4096).cast(), 4096, PAGE_READWRITE, &mut old);
    }
    // Many faults, on several threads at once.
    let at = a.0 as usize;
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(move || {
                let mut to = [0u8; 64];
                for _ in 0..500 {
                    // SAFETY: a decommitted page and our own buffer.
                    assert!(!unsafe { copy(to.as_mut_ptr(), (at + 8192) as *const u8, 64) });
                }
            });
        }
    });
}

#[test]
fn page_diff_copy_matches_and_handles_faults() {
    assert!(on());
    let (a, b) = (Pages::new(2 << 12), Pages::new(2 << 12));
    a.fill();
    // SAFETY: both allocations are 8 KiB readable/writable.
    unsafe {
        std::ptr::copy_nonoverlapping(a.0, b.0, 8192);
        // Identical page: returns (true, false), leaves `b` intact.
        assert_eq!(page_diff_copy(a.0, b.0, 4096), (true, false));
        // Differ at various offsets across the 4 KiB page (first, middle, last byte).
        for pos in [0usize, 1, 31, 32, 95, 127, 128, 129, 2047, 2048, 3967, 3968, 4095] {
            std::ptr::copy_nonoverlapping(a.0, b.0, 4096);
            a.0.add(pos).write(a.0.add(pos).read().wrapping_add(1));
            a.0.add(4095).write(a.0.add(4095).read().wrapping_add(3));
            assert_eq!(page_diff_copy(a.0, b.0, 4096), (true, true));
            assert_eq!(
                std::slice::from_raw_parts(a.0, 4096),
                std::slice::from_raw_parts(b.0, 4096),
            );
        }
        // Fault on the second page before any diff: returns (false, false).
        let mut old = 0;
        VirtualProtect(a.0.add(4096).cast(), 4096, PAGE_NOACCESS, &mut old);
        std::ptr::copy_nonoverlapping(a.0, b.0, 4096);
        assert_eq!(page_diff_copy(a.0, b.0, 8192), (false, false));
        // Fault on the second page AFTER a diff on the first page: returns (false, true).
        a.0.add(64).write(a.0.add(64).read().wrapping_add(7));
        assert_eq!(page_diff_copy(a.0, b.0, 8192), (false, true));
        assert_eq!(
            std::slice::from_raw_parts(a.0, 4096),
            std::slice::from_raw_parts(b.0, 4096),
        );
        VirtualProtect(a.0.add(4096).cast(), 4096, PAGE_READWRITE, &mut old);
    }
}

#[test]
fn changed_avx2_4x32_fast_skip_covers_all_alignments_every_byte_and_page_faults() {
    assert!(on());
    let (a, b) = (Pages::new(2 << 12), Pages::new(2 << 12));
    a.fill();
    // SAFETY: both allocations are 8 KiB readable/writable.
    unsafe {
        // 1. Every byte position 0..128 changed individually at 128B-aligned and
        //    32/64/96B-unaligned starts across 0..=17 records.
        for start_rec in 0..4usize {
            let start_off = start_rec * 32;
            for count in [0usize, 1, 2, 3, 4, 5, 7, 8, 9, 12, 17] {
                let bytes = count * 32;
                std::ptr::copy_nonoverlapping(a.0.add(start_off), b.0.add(start_off), bytes);
                let mut bits = vec![0u64; count.div_ceil(64).max(1)];
                assert!(changed(a.0.add(start_off), b.0.add(start_off), count, &mut bits));
                assert!(bits.iter().all(|&w| w == 0), "identical range must report zero changed bits");
            }
            // Test every single byte offset in a 4-record (128B) window inside an 8-record span.
            let count = 8usize;
            for byte_pos in 0..128usize {
                std::ptr::copy_nonoverlapping(a.0.add(start_off), b.0.add(start_off), count * 32);
                let abs = start_off + byte_pos;
                let orig = a.0.add(abs).read();
                a.0.add(abs).write(orig ^ 0x5A);
                let mut bits = [0u64; 1];
                assert!(changed(a.0.add(start_off), b.0.add(start_off), count, &mut bits));
                let expect_rec = byte_pos / 32;
                assert_eq!(
                    bits[0],
                    1u64 << expect_rec,
                    "start_rec={start_rec} byte_pos={byte_pos}: wrong bitmask"
                );
                assert_eq!(
                    std::slice::from_raw_parts(a.0.add(start_off), count * 32),
                    std::slice::from_raw_parts(b.0.add(start_off), count * 32),
                );
                a.0.add(abs).write(orig);
            }
        }
        // 2. Multiple simultaneous diffs within a single 4x32B aligned group.
        std::ptr::copy_nonoverlapping(a.0, b.0, 256);
        for rec in [0usize, 2, 3, 5] {
            a.0.add(rec * 32 + 17).write(a.0.add(rec * 32 + 17).read() ^ 0xFF);
        }
        let mut bits = [0u64; 1];
        assert!(changed(a.0, b.0, 8, &mut bits));
        assert_eq!(bits[0], (1 << 0) | (1 << 2) | (1 << 3) | (1 << 5));
        assert_eq!(std::slice::from_raw_parts(a.0, 256), std::slice::from_raw_parts(b.0, 256));

        // 3. Page-boundary fault: page 0 is readable (128 records = 4096 B), page 1 is PAGE_NOACCESS.
        let mut old = 0;
        std::ptr::copy_nonoverlapping(a.0, b.0, 4096);
        a.0.add(127 * 32 + 5).write(a.0.add(127 * 32 + 5).read() ^ 0x3C);
        VirtualProtect(a.0.add(4096).cast(), 4096, PAGE_NOACCESS, &mut old);
        let mut bits = [0u64; 4];
        assert!(!changed(a.0, b.0, 140, &mut bits), "must fault cleanly on page 1");
        assert_eq!(bits[0], 0);
        assert_eq!(bits[1], 1u64 << 63, "last record on page 0 must be committed before page 1 fault");
        assert_eq!(bits[2], 0, "no bits on faulting page 1 may be set");
        VirtualProtect(a.0.add(4096).cast(), 4096, PAGE_READWRITE, &mut old);
    }
}

#[test]
fn copy_wc_nofence_matches_copy_wc_and_recovers_on_fault() {
    use windows_sys::Win32::System::Memory::{PAGE_NOACCESS, PAGE_READWRITE, VirtualProtect};
    assert!(on());
    let src = Pages::new(16 << 10);
    let dst_wc = Pages::new(16 << 10);
    let dst_nf = Pages::new(16 << 10);
    // SAFETY: initialized owned pages.
    unsafe {
        for i in 0..(16 << 10) {
            src.0.add(i).write(((i.wrapping_mul(37)) ^ (i >> 3)) as u8);
        }
        for &(off, len) in &[(0usize, 128usize), (0, 256), (3, 517), (17, 4096), (0, 8192), (1, 12345)] {
            std::ptr::write_bytes(dst_wc.0, 0xAA, 16 << 10);
            std::ptr::write_bytes(dst_nf.0, 0xAA, 16 << 10);
            assert!(copy_wc(dst_wc.0.add(off), src.0.add(off), len));
            assert!(copy_wc_nofence(dst_nf.0.add(off), src.0.add(off), len));
            std::arch::x86_64::_mm_sfence();
            assert_eq!(
                std::slice::from_raw_parts(dst_wc.0, 16 << 10),
                std::slice::from_raw_parts(dst_nf.0, 16 << 10),
                "off={off} len={len}"
            );
        }
        // Fault recovery via `victory_safe_copy_wc_nofence_failed`: page 1 is PAGE_NOACCESS.
        let mut old = 0;
        VirtualProtect(src.0.add(4096).cast(), 4096, PAGE_NOACCESS, &mut old);
        assert!(!copy_wc_nofence(dst_nf.0, src.0, 8192));
        std::arch::x86_64::_mm_sfence();
        VirtualProtect(src.0.add(4096).cast(), 4096, PAGE_READWRITE, &mut old);

        // Destination write faults in `victory_safe_copy_wc_nofence` must NOT be
        // misclassified as recoverable source read faults.
        let wc_nf_rip = victory_safe_copy_wc_nofence_at as *const () as usize;
        assert!(failing_exit(wc_nf_rip, false).is_some());
        assert!(failing_exit(wc_nf_rip, true).is_none());
    }
}
