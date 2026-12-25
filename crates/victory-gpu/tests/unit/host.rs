/// A failed call waits a second; a success clears the wait.
#[test]
fn swap_chain_failures_retry_once_per_second_and_success_clears_the_wait() {
    use super::{Duration, Instant, SwapChainRetry};

    let start = Instant::now();
    let mut retry = SwapChainRetry::default();
    let mut attempts = 0;
    // Two seconds at 60 Hz, with a failure on every eligible attempt.
    for frame in 0..120 {
        retry.attempt(start + Duration::from_millis(frame * 1000 / 60), || {
            attempts += 1;
            Err::<(), _>("desktop unavailable")
        });
    }
    assert_eq!(attempts, 2);
    let recovered = start + Duration::from_secs(2);
    assert_eq!(retry.attempt(recovered, || Ok::<_, ()>(42)), Some(Ok(42)));
    assert_eq!(retry.attempt(recovered, || Ok::<_, ()>(43)), Some(Ok(43)));
}

/// A list of ours is found by its name, with the debug layer's note or not.
#[cfg(feature = "diagnostics")]
#[test]
fn a_list_is_found_by_the_number_in_its_name() {
    assert_eq!(super::list_number("victory host list 7"), Some(7));
    assert_eq!(super::list_number("victory host list 158 (debug layer indirect)"), Some(158));
    assert_eq!(super::list_number("victory host list 7x"), None);
    assert_eq!(super::list_number("victory host list 7 x"), None);
    assert_eq!(super::list_number("another list 7"), None);
    assert_eq!(super::list_number(""), None);
}

/// What is there of a range some of whose pages are not: those bytes,
/// counted, and zeros for the rest, whatever the buffer held.
#[test]
fn what_is_there_is_read_and_the_rest_is_zeros() {
    use windows_sys::Win32::System::Memory::*;
    const SIZE: usize = 0x8_0000;
    // SAFETY: a reservation of ours; only committed pages are written.
    unsafe {
        let at = VirtualAlloc(std::ptr::null(), SIZE, MEM_RESERVE, PAGE_NOACCESS).cast::<u8>();
        assert!(!at.is_null());
        // 0-0x1_1000 and 0x3_0000-0x4_0000 are there.
        for (from, len) in [(0, 0x1_1000), (0x3_0000, 0x1_0000)] {
            assert!(!VirtualAlloc(at.add(from).cast(), len, MEM_COMMIT, PAGE_READWRITE).is_null());
            at.add(from).write_bytes(0x5a, len);
        }
        // From an address inside a page, as textures are packed.
        let mut out = vec![0x77u8; SIZE - 0x300];
        assert_eq!(super::read_there(at.add(0x300), &mut out), 0x1_1000 - 0x300 + 0x1_0000);
        for (i, &b) in out.iter().enumerate() {
            let from = i + 0x300;
            let there = from < 0x1_1000 || (0x3_0000..0x4_0000).contains(&from);
            assert_eq!(b, if there { 0x5a } else { 0 }, "byte {from:#x}");
        }
        // All there: one read.
        let mut out = vec![0x77u8; 0x1_0000];
        assert_eq!(super::read_there(at.add(0x1000), &mut out), 0x1_0000);
        assert!(out.iter().all(|&b| b == 0x5a));
        // Nothing there.
        let mut out = vec![0x77u8; 0x1_0000];
        assert_eq!(super::read_there(at.add(0x5_0000), &mut out), 0);
        assert!(out.iter().all(|&b| b == 0));
        assert_ne!(VirtualFree(at.cast(), 0, MEM_RELEASE), 0);
    }
}

/// Views the runtime keeps in its books alone (`VICTORY_SOFT_VIEWS`) are
/// placeholders to the host: their bytes are read from their pages,
/// beside memory read as before and memory that is not there (zeros),
/// and they count as committed.
#[test]
fn views_in_the_books_alone_are_read_from_their_pages() {
    use crate::watch::test_books::{IN_BOOKS, books};
    use windows_sys::Win32::System::Memory::*;
    const K: usize = 64 << 10;
    books();
    let (pages, more) = (vec![0x22u8; K], vec![0x33u8; K]);
    // SAFETY: a reservation of ours, of which the first block is
    // committed and written; the second and the fourth are views in the
    // books, the third is not there.
    unsafe {
        let at = VirtualAlloc(std::ptr::null(), 4 * K, MEM_RESERVE, PAGE_NOACCESS).cast::<u8>();
        assert!(!at.is_null());
        assert!(!VirtualAlloc(at.cast(), K, MEM_COMMIT, PAGE_READWRITE).is_null());
        at.write_bytes(0x11, K);
        let views = [(at as usize + K, K, pages.as_ptr() as usize), (at as usize + 3 * K, K, more.as_ptr() as usize)];
        IN_BOOKS.lock().unwrap().extend(views);
        let expected = |from: usize| match from / K {
            0 => 0x11,
            1 => 0x22,
            3 => 0x33,
            _ => 0,
        };
        // All there, from inside a page into the view in the books.
        let mut out = vec![0xeeu8; 2 * K - 0x300];
        assert!(super::read_into(at.add(0x300), &mut out));
        assert!(out.iter().enumerate().all(|(i, &b)| b == expected(i + 0x300)));
        // Over the block that is not there: no whole read; the copy has
        // zeros there and the bytes around it, the views' from the pages.
        let mut out = vec![0xeeu8; 4 * K];
        assert!(!super::read_into(at, &mut out));
        let mut out = vec![0xeeu8; 4 * K - 54];
        super::copy_mapped(out.as_mut_ptr(), at.add(27), 4 * K - 54, false);
        for (i, &b) in out.iter().enumerate() {
            assert_eq!(b, expected(i + 27), "byte {:#x}", i + 27);
        }
        let mut out = vec![0xeeu8; 4 * K];
        assert_eq!(super::read_there(at, &mut out), 3 * K);
        assert!(out.iter().enumerate().all(|(i, &b)| b == expected(i)));
        // Committed, as far as the title goes; the hole is not.
        assert!(crate::texture::committed(at, 2 * K));
        assert!(crate::texture::committed(at.add(K + 5), K - 5));
        assert!(!crate::texture::committed(at, 3 * K));
        assert!(crate::texture::committed(at.add(3 * K), K));
        IN_BOOKS.lock().unwrap().retain(|view| !views.contains(view));
        assert_ne!(VirtualFree(at.cast(), 0, MEM_RELEASE), 0);
    }
}

/// Zeros for a title destination that went meanwhile are no fault.
#[test]
fn zeros_where_nothing_is_are_lost() {
    use windows_sys::Win32::System::Memory::*;
    // SAFETY: a reservation of ours, its first page committed.
    unsafe {
        let at = VirtualAlloc(std::ptr::null(), 1 << 16, MEM_RESERVE, PAGE_NOACCESS).cast::<u8>();
        assert!(!VirtualAlloc(at.cast(), 4096, MEM_COMMIT, PAGE_READWRITE).is_null());
        at.write_bytes(7, 4096);
        super::zero(at, 4096);
        assert!(std::slice::from_raw_parts(at, 4096).iter().all(|&b| b == 0));
        super::zero(at.add(4096), 4096);
        VirtualFree(at.cast(), 0, MEM_RELEASE);
    }
}

#[test]
fn sparse_copies_preserve_islands_and_observe_remaps() {
    use windows_sys::Win32::System::Memory::*;
    const N: usize = 5 << 16;
    // SAFETY: we reserve a private region, commit selected pages inside it,
    // and only directly access the pages while they are writable.
    unsafe {
        let base = VirtualAlloc(std::ptr::null(), N, MEM_RESERVE, PAGE_NOACCESS).cast::<u8>();
        assert!(!base.is_null());
        let mut expected = vec![0; N];
        for (offset, value) in [(0, 9), (2 << 16, 37), (N - 4096, 85)] {
            let at = base.add(offset);
            assert_eq!(VirtualAlloc(at.cast(), 4096, MEM_COMMIT, PAGE_READWRITE), at.cast());
            at.write_bytes(value, 4096);
            expected[offset..offset + 4096].fill(value);
        }
        for remap in [false, true] {
            if remap {
                let mut old = 0;
                assert_ne!(VirtualProtect(base.cast(), 4096, PAGE_NOACCESS, &mut old), 0);
                expected[..4096].fill(0);
                let at = base.add(1 << 16);
                assert_eq!(VirtualAlloc(at.cast(), 4096, MEM_COMMIT, PAGE_READWRITE), at.cast());
                at.write_bytes(0xc7, 4096);
                expected[1 << 16..(1 << 16) + 4096].fill(0xc7);
            }
            let mut out = vec![0xee; N];
            super::copy_mapped(out.as_mut_ptr().add(27), base.add(27), N - 54, false);
            assert_eq!(out[27..N - 27], expected[27..N - 27]);
            assert!(out[..27].iter().chain(&out[N - 27..]).all(|&v| v == 0xee));
        }
        assert_ne!(VirtualFree(base.cast(), 0, MEM_RELEASE), 0);
    }
}

use super::*;

#[test]
fn reset_error_preserves_the_operation_and_hresult() {
    use windows::Win32::Foundation::{E_INVALIDARG, E_OUTOFMEMORY};
    use windows::core::Error;
    let oom = reset_error("allocator", &Error::from_hresult(E_OUTOFMEMORY));
    assert!(oom.starts_with("a host command allocator did not reset"));
    assert!(oom.contains("0x8007000E"));
    let invalid = Error::from_hresult(E_INVALIDARG);
    assert_eq!(reset_error("list", &invalid), format!("a host command list did not reset ({invalid})"));
}

#[test]
#[ignore = "requires a D3D12 adapter with DXGI memory budgets"]
fn reset_error_reports_live_memory_budgets() {
    let device = host().expect("D3D12 adapter");
    // SAFETY: the adapter belongs to the live device.
    let desc = unsafe { device.adapter.as_ref().expect("DXGI adapter").GetDesc1() }.unwrap();
    let n = desc.Description.iter().position(|&c| c == 0).unwrap_or(desc.Description.len());
    eprintln!("D3D12 adapter: {}", String::from_utf16_lossy(&desc.Description[..n]));
    let error = windows::core::Error::from_hresult(windows::Win32::Foundation::E_OUTOFMEMORY);
    let report = reset_error("list", &error);
    eprintln!("{report}");
    for field in ["available RAM ", "available commit ", "DXGI usage/budget: local ", "non-local "] {
        assert!(report.contains(field), "{report}");
    }
}

#[test]
fn warp_adapter_accepts_only_software() {
    // This probes DXGI without creating a D3D12 device or running a title.
    // SAFETY: plain DXGI adapter queries.
    let raw = unsafe {
        let Ok(factory) = CreateDXGIFactory2::<IDXGIFactory4>(DXGI_CREATE_FACTORY_FLAGS(0))
        else {
            return;
        };
        factory.EnumWarpAdapter::<IDXGIAdapter>()
    };
    let Ok(raw) = raw else { return };
    // SAFETY: EnumWarpAdapter returns a DXGI adapter, which implements
    // IDXGIAdapter1; `raw` owns that interface.
    let desc = unsafe { raw.cast::<IDXGIAdapter1>().unwrap().GetDesc1().unwrap() };
    eprintln!(
        "EnumWarpAdapter: vendor={:#x}, flags={:#x}",
        desc.VendorId, desc.Flags
    );
    assert_eq!(
        warp_adapter().is_ok(),
        desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0,
    );
}

/// Write-combined callers never get write-back chunks, while write-back
/// callers prefer write-back chunks and reuse write-combined fallback ones.
#[test]
fn spare_pool_separates_streaming_and_reuses_wb_fallbacks() {
    let mut spare: Spare<(u32, bool)> = Spare::new();
    assert!(spare.give((1, false), 4096, 65536).is_none());
    assert!(spare.give((2, true), 4096, 65536).is_none());
    // Write-combined request skips the newer write-back entry.
    assert_eq!(take_spare_wb(&mut spare, 4096, false, |x| x.1), Some((1, false)));
    // Write-combined request never receives the remaining write-back entry.
    assert_eq!(take_spare_wb(&mut spare, 4096, false, |x| x.1), None);
    // Write-back request prefers write-back when both exist.
    assert!(spare.give((3, false), 4096, 65536).is_none());
    assert_eq!(take_spare_wb(&mut spare, 4096, true, |x| x.1), Some((2, true)));
    // After a fallback, write-back still reuses the kept write-combined chunk.
    assert_eq!(take_spare_wb(&mut spare, 4096, true, |x| x.1), Some((3, false)));
}

#[test]
fn host_fence_completion_rejects_removed_device() {
    assert!(!fence_reached(u64::MAX, 1));
    assert!(!fence_reached(6, 7));
    assert!(fence_reached(7, 7));
    assert!(fence_reached(8, 7));
}

#[test]
fn a_lost_device_is_named_not_its_fence_value() {
    let lost = fence_short("relay", u64::MAX, 312_701);
    assert!(lost.starts_with("relay: the device was lost before fence value 312701"), "{lost}");
    assert!(!lost.contains("18446744073709551615"), "{lost}");
    assert_eq!(fence_short("relay", 6, 7), "relay: fence 6 did not reach 7");
}

#[test]
fn promote_one_refresh_preserves_ties_and_all_other_jobs() {
    for n in 0..65 {
        let mut jobs: Vec<_> = (0..n).map(|i| (i, (i * 13) % 7)).collect();
        let mut expected = jobs.clone();
        if let Some(max) = expected.iter().map(|x| x.1).max() {
            let at = expected.iter().position(|x| x.1 == max).unwrap();
            let first = expected.remove(at);
            expected.insert(0, first);
        }
        largest_first(&mut jobs, |x| x.1);
        assert_eq!(jobs, expected);
    }
}

#[test]
fn card_clock_streaming_present_window_handles_all_geometries_and_over_64_idles() {
    let mut st = super::CardClockState::new();
    let t0 = std::time::Instant::now();

    // 1. Register an in-flight Present window [1000, 100_000] and stream 100
    //    short idle stretches inside it (> 64, proving zero cap truncation).
    st.begin_present();
    let p1_bounds = Some(super::PresentBounds {
        start_us: 1000,
        worked_at_start: 100,
        end_us: None,
        worked_at_end: None,
    });
    let mut total_idle = 0u64;
    let mut total_behind = 0u64;
    let mut w = 100u64;
    for i in 0..100u64 {
        st.sent += 1;
        let target = st.sent;
        let idle_start = 1100 + i * 500;
        let idle_end = idle_start + 200;
        assert!(st.on_queue_empty(target, t0, idle_start, w));
        w += 75;
        let closed = st.finish_active_idle_after_signal(200, idle_end, w, p1_bounds);
        assert_eq!(closed, Some((200, 75)));
        total_idle += 200;
        total_behind += 75;
    }
    let win = st.end_present(1000, 100, 100_000, w);
    assert_eq!(win.dxgi_present_us, 99_000);
    st.commit_present(win, true);

    let drained = st.take_totals();
    assert_eq!(drained.idle_us, total_idle);
    assert_eq!(drained.behind_us, total_behind);
    assert_eq!(drained.dxgi_present_us, 99_000);
    assert_eq!(drained.fg_present_overlap_us, total_idle);
    assert_eq!(drained.behind_fg_overlap_us, total_behind);
    // Atomic drain resets all 6 counters together.
    assert_eq!(st.take_totals(), super::CardClockTotals::default());

    // 2. Left straddle: idle starts before Present [200_000, 200_500], closes during Present [200_200, 200_800].
    st.sent += 1;
    let t_left = st.sent;
    assert!(st.on_queue_empty(t_left, t0, 200_000, 10_000));
    st.begin_present();
    let p_left = Some(super::PresentBounds {
        start_us: 200_200,
        worked_at_start: 10_080,
        end_us: None,
        worked_at_end: None,
    });
    assert_eq!(st.finish_active_idle_after_signal(500, 200_500, 10_200, p_left), Some((500, 200)));
    let w_left = st.end_present(200_200, 10_080, 200_800, 10_300);
    st.commit_present(w_left, true);
    let d_left = st.take_totals();
    assert_eq!(d_left.idle_us, 500);
    assert_eq!(d_left.fg_present_overlap_us, 300);
    assert_eq!(d_left.behind_fg_overlap_us, 120);

    // 3. Present strictly inside an open idle that closes AFTER commit_present.
    st.sent += 1;
    let t_open = st.sent;
    assert!(st.on_queue_empty(t_open, t0, 300_000, 20_000));
    st.begin_present();
    let w_open = st.end_present(300_200, 20_100, 300_600, 20_250);
    st.commit_present(w_open, true);
    // Idle has not closed yet: dxgi_present_us is recorded, FG overlap defers until idle closes.
    let mid = st.take_totals();
    assert_eq!(mid.dxgi_present_us, 400);
    assert_eq!(mid.idle_us, 0);
    assert_eq!(mid.fg_present_overlap_us, 0);
    assert_eq!(st.finish_active_idle_after_signal(1000, 301_000, 20_400, None), Some((1000, 400)));
    let after = st.take_totals();
    assert_eq!(after.idle_us, 1000);
    assert_eq!(after.fg_present_overlap_us, 400);
    assert_eq!(after.behind_fg_overlap_us, 150);

    // 4. Open idle closes BETWEEN end_present and commit_present -> overlap still flushed cleanly.
    st.sent += 1;
    let t_race = st.sent;
    assert!(st.on_queue_empty(t_race, t0, 400_200, 30_000));
    st.begin_present();
    let w_race = st.end_present(400_000, 29_950, 400_500, 30_120);
    // Idle closes before commit_present arrives!
    assert_eq!(st.finish_active_idle_after_signal(600, 400_800, 30_200, None), Some((600, 200)));
    st.commit_present(w_race, true);
    let d_race = st.take_totals();
    assert_eq!(d_race.idle_us, 600);
    assert_eq!(d_race.dxgi_present_us, 500);
    assert_eq!(d_race.fg_present_overlap_us, 300);
    assert_eq!(d_race.behind_fg_overlap_us, 120);
}

/// Codex Round-2 P1-05/06: lock-free publication of `present_end_us` immediately
/// after `Present()` returns clamps concurrent `card_sent()` idle closure strictly
/// to `[present_start_us, present_end_us]`, and an idle closing before
/// `present_start_us` is published contributes zero overlap.
#[test]
fn card_clock_present_end_publication_clamps_concurrent_idle_closure() {
    let mut st = super::CardClockState::new();
    let t0 = std::time::Instant::now();

    // Case A: Present slot registered, but `present_start_us` not yet published -> 0 overlap.
    st.sent += 1;
    let t1 = st.sent;
    assert!(st.on_queue_empty(t1, t0, 500, 10));
    st.begin_present();
    assert_eq!(st.finish_active_idle_after_signal(100, 600, 40, None), Some((100, 30)));
    let w0 = st.end_present(700, 50, 900, 80);
    st.commit_present(w0, true);
    let d0 = st.take_totals();
    assert_eq!(d0.dxgi_present_us, 200);
    assert_eq!(d0.fg_present_overlap_us, 0);
    assert_eq!(d0.behind_fg_overlap_us, 0);

    // Case B: Present [1200, 1500] already returned and published `end_us = Some(1500)`
    // lock-free before acquiring `CardClock::state`; meanwhile `card_sent()` closes
    // idle [1000, 2000] with post-Present work [250 -> 450]. Overlap MUST clamp to
    // [1200, 1500] (300 us wall, 100 us behind), NOT [1200, 2000] (800 us / 300 us)!
    st.sent += 1;
    let t2 = st.sent;
    assert!(st.on_queue_empty(t2, t0, 1000, 100));
    st.begin_present();
    let published_bounds = Some(super::PresentBounds {
        start_us: 1200,
        worked_at_start: 150,
        end_us: Some(1500),
        worked_at_end: Some(250),
    });
    assert_eq!(
        st.finish_active_idle_after_signal(1000, 2000, 450, published_bounds),
        Some((1000, 350))
    );
    let w1 = st.end_present(1200, 150, 1500, 250);
    st.commit_present(w1, true);
    let d1 = st.take_totals();
    assert_eq!(d1.dxgi_present_us, 300);
    assert_eq!(d1.idle_us, 1000);
    assert_eq!(d1.behind_us, 350);
    assert_eq!(d1.fg_present_overlap_us, 300);
    assert_eq!(d1.behind_fg_overlap_us, 100);
}

#[test]
fn card_clock_failed_or_unmeasured_present_records_dxgi_without_fg_overlap() {
    let mut st = super::CardClockState::new();
    let t0 = std::time::Instant::now();
    st.sent += 1;
    let t1 = st.sent;
    assert!(st.on_queue_empty(t1, t0, 1000, 50));
    st.begin_present();
    let p_bounds = Some(super::PresentBounds {
        start_us: 1100,
        worked_at_start: 80,
        end_us: None,
        worked_at_end: None,
    });
    assert_eq!(st.finish_active_idle_after_signal(500, 1500, 200, p_bounds), Some((500, 150)));
    let win = st.end_present(1100, 80, 1900, 220);
    // Failed Present, FG off, or unmeasured FSR (`fg_frames_actually_presented == None`):
    // dxgi_present_us is accumulated, while FG overlap stays strictly 0.
    st.commit_present(win, false);
    let drained = st.take_totals();
    assert_eq!(drained.dxgi_present_us, 800);
    assert_eq!(drained.idle_us, 500);
    assert_eq!(drained.fg_present_overlap_us, 0);
    assert_eq!(drained.behind_fg_overlap_us, 0);
}

#[test]
fn working_clock_snapshot_is_monotonic_without_tearing() {
    let mut w = super::WorkingClock::new();
    assert_eq!(w.read(100), 0);
    assert!(!w.set(true, 100));
    assert_eq!(w.read(150), 50);
    assert!(w.set(false, 220));
    assert_eq!(w.read(300), 120);
    assert!(!w.set(true, 300));
    assert_eq!(w.read(340), 160);
    assert!(w.set(true, 340));
    assert_eq!(w.read(400), 220);
}

#[test]
fn w1_async_present_policy_matrix_and_inflight_cap() {
    use super::{AsyncPresentGate, async_present_policy, max_inflight_async_presents};

    let base = AsyncPresentGate {
        split_send: true,
        late_free_present: true,
        async_present_on: true,
        dlss_fg: false,
        fsr_fg: false,
        async_present_fg_on: false,
        async_compute_on: false,
        gpu_record_on: false,
        sampled_marks_on: false,
        screenshot_pending: false,
    };
    // Non-FG baseline allowed; pending screenshot blocks.
    assert!(async_present_policy(base));
    assert!(!async_present_policy(AsyncPresentGate { screenshot_pending: true, ..base }));
    // FSR 3/4 ALWAYS stays synchronous even with `VICTORY_ASYNC_PRESENT_FG=1`.
    assert!(!async_present_policy(AsyncPresentGate { fsr_fg: true, async_present_fg_on: true, ..base }));
    // DLSS-G requires opt-in `VICTORY_ASYNC_PRESENT_FG=1`.
    assert!(!async_present_policy(AsyncPresentGate { dlss_fg: true, ..base }));
    assert!(async_present_policy(AsyncPresentGate { dlss_fg: true, async_present_fg_on: true, ..base }));
    // DLSS-G async Present excludes async compute (`P0-A3`/`P0-A4`) and prudently
    // gates off GPU recording & sampled marks (`P0-A8`).
    assert!(!async_present_policy(AsyncPresentGate {
        dlss_fg: true,
        async_present_fg_on: true,
        async_compute_on: true,
        ..base
    }));
    assert!(!async_present_policy(AsyncPresentGate {
        dlss_fg: true,
        async_present_fg_on: true,
        gpu_record_on: true,
        ..base
    }));
    assert!(!async_present_policy(AsyncPresentGate {
        dlss_fg: true,
        async_present_fg_on: true,
        sampled_marks_on: true,
        ..base
    }));
    // In-flight cap: 1 under DLSS-G, 2 without FG.
    assert_eq!(max_inflight_async_presents(true), 1);
    assert_eq!(max_inflight_async_presents(false), 2);
}

#[test]
fn w1_late_screenshot_never_polled_on_published_async_present_and_dual_submission_counters() {
    use super::present::{PresentReadbackPlan, plan_present_readback, should_poll_late_screenshot};

    // `P0-A1` + `P2`: directly test production readback planner called by
    // `present_placed_with`. Published async Present NEVER polls late
    // screenshots, NEVER sets `read_now`, and ALWAYS routes to `p.ahead`.
    assert!(!should_poll_late_screenshot(true));
    assert!(should_poll_late_screenshot(false));
    assert_eq!(
        plan_present_readback(true, true, false, false, false, false, true),
        PresentReadbackPlan {
            record_capture: false,
            read_now: false,
            use_ahead_slot: true,
        }
    );

    // `P1-10 (A8)`: synchronous screenshot sets `read_now = true` and uses
    // `&p.copy` (`use_ahead_slot = false`) WITHOUT spuriously recording a
    // diagnostics `capture`!
    assert_eq!(
        plan_present_readback(false, true, false, false, false, false, true),
        PresentReadbackPlan {
            record_capture: false,
            read_now: true,
            use_ahead_slot: false,
        }
    );

    // `P1-10 (A8)`: `capture::wanted && capture::ahead` keeps `record_capture = true`
    // while using `p.ahead` (`read_now = false, use_ahead_slot = true`) so
    // `capture::save_after(..., sub.flight_number)` is live and reachable!
    assert_eq!(
        plan_present_readback(false, true, true, true, false, false, false),
        PresentReadbackPlan {
            record_capture: true,
            read_now: false,
            use_ahead_slot: true,
        }
    );

    // Synchronous capture (`!capture::ahead` or `capture::listed`) drains now.
    assert_eq!(
        plan_present_readback(false, true, true, false, false, false, false),
        PresentReadbackPlan {
            record_capture: true,
            read_now: true,
            use_ahead_slot: false,
        }
    );
    assert_eq!(
        plan_present_readback(false, true, false, true, true, false, false),
        PresentReadbackPlan {
            record_capture: true,
            read_now: true,
            use_ahead_slot: false,
        }
    );

    // `P0-A8`: `flight_number` and `direct_fence` remain independently addressable.
    let sub = super::PresentSubmission {
        flight_number: 42,
        direct_fence: 109,
    };
    assert_eq!(sub.flight_number, 42);
    assert_eq!(sub.direct_fence, 109);
    assert_ne!(sub.flight_number, sub.direct_fence);
    assert_eq!(
        super::PresentSubmission::default(),
        super::PresentSubmission { flight_number: 0, direct_fence: 0 }
    );
}

#[test]
fn r2_synced_twins_selective_invalidation_keeps_unrelated_pairs() {
    let mut synced = super::list_ops::SyncedTwins::default();
    synced.mark_synced(0x1000, 0x2000, true);
    synced.mark_synced(0x3000, 0x4000, false);
    assert_eq!(synced.len(), 2);
    assert!(synced.is_synced(0x1000, 0x2000, true));
    assert!(!synced.is_synced(0x1000, 0x2000, false));
    assert!(synced.is_synced(0x3000, 0x4000, false));

    // Selective invalidation by depth raw handle drops only its pair.
    assert_eq!(synced.invalidate_for(0x1000), 1);
    assert!(!synced.is_synced(0x1000, 0x2000, true));
    assert!(synced.is_synced(0x3000, 0x4000, false));

    // Selective invalidation by colour-twin raw handle drops its pair too.
    assert_eq!(synced.invalidate_for(0x4000), 1);
    assert_eq!(synced.len(), 0);

    // `#2095` (`P0-2`): full clear drops all cached multi-mip/bindless twin
    // proofs so subsequent `twin_out` never skips copying back to depth.
    synced.mark_synced(0x1000, 0x2000, false);
    synced.mark_synced(0x3000, 0x4000, true);
    assert_eq!(synced.len(), 2);
    synced.clear();
    assert_eq!(synced.len(), 0);
    assert!(!synced.is_synced(0x1000, 0x2000, false));
    assert!(!synced.is_synced(0x3000, 0x4000, true));
}

#[test]
fn r2_enhanced_keep_deduplicates_repeated_texture_pointers() {
    let mut keep = super::list_ops::EnhancedKeep::default();
    assert!(keep.insert_key_for_test(0x1000));
    // Consecutive duplicate hits `last` fast-path.
    assert!(!keep.insert_key_for_test(0x1000));
    assert!(keep.insert_key_for_test(0x2000));
    assert!(keep.insert_key_for_test(0x3000));
    // Non-consecutive duplicate hits bloom + set path.
    assert!(!keep.insert_key_for_test(0x1000));
    assert!(!keep.insert_key_for_test(0x2000));
    assert_eq!(keep.seen_len(), 3);
    keep.clear();
    assert_eq!(keep.seen_len(), 0);
    assert!(keep.insert_key_for_test(0x1000));
}

#[test]
fn r2_active_compute_hazard_detects_shadow_and_texture_overlaps_without_rar_false_stalls() {
    use super::{ActiveComputeFlight, active_compute_hazard_fence};

    let flights = vec![
        ActiveComputeFlight {
            fence: 10,
            written_textures: vec![0x100],
            read_textures: vec![0x200],
            written_shadows: vec![0x1000],
            read_shadows: vec![0x2000],
        },
        ActiveComputeFlight {
            fence: 12,
            written_textures: vec![0x300],
            read_textures: vec![],
            written_shadows: vec![0x3000],
            read_shadows: vec![0x4000],
        },
    ];

    // Disjoint resources + pure RAR on both texture (0x200) and shadow (0x2000/0x4000) -> 0 (no stall).
    assert_eq!(
        active_compute_hazard_fence(&flights, 0, &[(0x200, false)], &[], &[0x2000, 0x4000]),
        0
    );

    // RAW on compute-written shadow 0x1000 -> waits for fence 10.
    assert_eq!(
        active_compute_hazard_fence(&flights, 0, &[], &[], &[0x1000]),
        10
    );

    // WAR on compute-read shadow 0x4000 -> waits for fence 12.
    assert_eq!(
        active_compute_hazard_fence(&flights, 0, &[], &[0x4000], &[]),
        12
    );

    // WAW on compute-written shadow 0x3000 -> waits for fence 12 (respects higher min_fence too).
    assert_eq!(
        active_compute_hazard_fence(&flights, 10, &[], &[0x3000], &[]),
        12
    );
    assert_eq!(
        active_compute_hazard_fence(&flights, 15, &[], &[0x3000], &[]),
        15
    );

    // Texture RAW on 0x100 -> fence 10; Texture WAR on 0x200 -> fence 10.
    assert_eq!(
        active_compute_hazard_fence(&flights, 0, &[(0x100, false)], &[], &[]),
        10
    );
    assert_eq!(
        active_compute_hazard_fence(&flights, 0, &[(0x200, true)], &[], &[]),
        10
    );
}

#[test]
fn host_nvidia_setting_honours_vendor_and_env_override() {
    use super::host_nvidia_setting;

    assert!(host_nvidia_setting(true, None));
    assert!(!host_nvidia_setting(false, None));
    assert!(host_nvidia_setting(false, Some("1")));
    assert!(host_nvidia_setting(false, Some(" 1 ")));
    assert!(!host_nvidia_setting(true, Some("0")));
    assert!(!host_nvidia_setting(true, Some(" 0 ")));
    assert!(host_nvidia_setting(true, Some("auto")));
    assert!(!host_nvidia_setting(false, Some("")));
}
