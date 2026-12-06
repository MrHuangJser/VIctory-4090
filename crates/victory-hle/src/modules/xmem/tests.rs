use super::*;

fn query(address: *const c_void) -> BasicInformation {
    // SAFETY: plain data; zero is a valid value.
    let mut info: BasicInformation = unsafe { std::mem::zeroed() };
    // SAFETY: a pseudo handle needs no closing.
    let process = unsafe { GetCurrentProcess() };
    assert_eq!(XMemVirtualQuery(process, address, &mut info), 1);
    info
}

#[test]
fn title_memory_stays_within_the_by_address_directory() {
    // Every 64-bit request: no field (40 bits on the console), and fields 1..=7.
    for field in 0..8u64 {
        let (lowest, highest) = address_range(field << 12);
        assert_eq!(lowest, 1 << 32);
        assert!(highest < 1 << TITLE_TOP_BITS, "field {field}: highest {highest:#x}");
    }
    // 32-bit requests keep the low 4 GiB.
    assert_eq!(address_range(ADDRESS_32BIT), (0, u32::MAX as usize));
}

#[test]
fn alloc_honours_alignment_and_frees() {
    for (field, align) in [(0, 16), (4, 16), (0xc, 4096), (0x10, 64 * 1024)] {
        let attributes = field << ALIGNMENT_SHIFT | 1 << 29; // a graphics type
        let p = XMemAlloc(100, attributes);
        assert!(!p.is_null());
        assert_eq!(p as usize % align, 0, "field {field:#x}");
        // SAFETY: 100 bytes were allocated.
        unsafe { p.cast::<u8>().write_bytes(0xab, 100) };
        XMemFree(p, attributes);
    }
    let p = XMemAlloc(4096, ALLOC_32BIT);
    assert!(!p.is_null() && (p as usize) < 1 << 32);
    XMemFree(p, ALLOC_32BIT);
}

/// Graphics and physical memory types come from `XMemVirtualAlloc`:
/// aligned, writable, write-watched for the GPU side, within the range
/// the console keeps title memory in, and released by `XMemFreeDefault`;
/// `XALLOC_MEMTYPE_HEAP_CACHEABLE` still comes from the heap.
#[test]
fn graphics_memory_types_are_title_graphics_memory() {
    let reserved = |p: *mut c_void| virtual_blocks().contains(&(p as usize));
    let watched = |p: *mut c_void, size: usize| {
        let (mut found, mut count, mut granularity) = ([0usize; 4], 4, 0);
        // SAFETY: room for `count` addresses.
        let ok = unsafe {
            windows_sys::Win32::System::Memory::GetWriteWatch(
                0,
                p,
                size,
                found.as_mut_ptr().cast(),
                &mut count,
                &mut granularity,
            )
        };
        ok == 0 && count > 0
    };
    // Write-combined, GPU uncached, physical uncached; 16 bytes, 512
    // KiB and 64 KiB aligned; the last in 2 MiB pages.
    for (memory_type, alignment, page_size) in [(0x1, 0x4, 0), (0xA, 0x13, 0), (0x9, 0x10, 2)] {
        let attributes = memory_type << MEMORY_TYPE_SHIFT
            | alignment << ALIGNMENT_SHIFT
            | page_size << PAGE_SIZE_SHIFT;
        let p = XMemAllocDefault(3000, attributes);
        assert!(!p.is_null(), "type {memory_type:#x}");
        assert_eq!(p as usize % (1 << alignment), 0, "type {memory_type:#x}");
        if page_size == 2 {
            assert_eq!(p as usize % (2 * MIB), 0, "2 MiB pages");
        }
        let (lowest, highest) = address_range(GRAPHICS);
        assert!((lowest..highest).contains(&(p as usize)), "{p:p}");
        let info = query(p);
        assert_eq!((info.host.State, info.host.AllocationBase), (MEM_COMMIT, p));
        assert_eq!(info.flags, GRAPHICS);
        // SAFETY: 3000 bytes were allocated.
        unsafe { p.cast::<u8>().write_bytes(0xab, 3000) };
        assert!(watched(p, 3000), "write-watched");
        assert!(reserved(p));
        // Released whatever attributes the free names.
        XMemFreeDefault(p, 0);
        assert!(!reserved(p));
    }
    let heap = XMemAllocDefault(3000, 0x4 << ALIGNMENT_SHIFT);
    assert!(!heap.is_null() && !reserved(heap));
    assert_ne!(query(heap).host.AllocationBase, heap, "inside a heap block");
    XMemFreeDefault(heap, 0x4 << ALIGNMENT_SHIFT);
    // No alignment past 512 KiB is named; past 2 MiB is refused.
    assert!(XMemAllocDefault(16, 1 << MEMORY_TYPE_SHIFT | 0x16 << ALIGNMENT_SHIFT).is_null());
}

#[test]
fn large_default_allocations_honour_write_watch_switch() {
    use windows_sys::Win32::System::Memory::{GetWriteWatch, MEM_FREE};

    let size = MIB + 17;
    let watched = std::env::var_os("VICTORY_WATCH_LARGE_XMEM").is_none_or(|v| v != "0");
    let (lowest, highest) = address_range(0);
    assert!(lowest >= 1 << 32);
    for (field, align) in [(0, 16), (16, 64 << 10), (21, 2 * MIB)] {
        let attributes = field << ALIGNMENT_SHIFT;
        let p = XMemAllocDefault(size, attributes);
        assert!(!p.is_null(), "field {field:#x}");
        assert_eq!(p as usize % align, 0, "field {field:#x}");
        // SAFETY: a block from `XMemAllocDefault` carries this header.
        let header = unsafe { p.cast::<u8>().sub(HEADER).cast::<AllocHeader>().read() };
        assert!(header.layout.align() >= HEADER);
        assert_eq!(header.layout.size() - header.layout.align(), size);
        assert_eq!(header.reservation.is_null(), !watched);

        // SAFETY: the first and last bytes of the allocation.
        unsafe {
            p.cast::<u8>().write(0xab);
            p.cast::<u8>().add(size - 1).write(0xcd);
        }
        if !watched {
            XMemFreeDefault(p, attributes);
            continue;
        }

        let base = query(p).host.AllocationBase;
        assert_eq!(header.reservation, base);
        let reserved = header.layout.size().next_multiple_of(PAGE);
        assert!(base as usize >= lowest && base as usize >= 1 << 32, "field {field:#x} base {base:p}");
        assert!(base as usize + reserved - 1 <= highest, "field {field:#x} base {base:p}");
        assert!(p as usize >= lowest && p as usize + size - 1 <= highest, "field {field:#x} p {p:p}");
        assert!(p as usize - HEADER >= base as usize, "field {field:#x}");
        // Ask over the same 64 KiB boundaries as the GPU's write watch.
        let last = p as usize + size - 1;
        let from = (p as usize) & !(PAGE - 1);
        let to = (last + 1).next_multiple_of(PAGE);
        let (mut found, mut count, mut granularity) = ([0usize; 4], 4, 0);
        // SAFETY: the output has room for `count` addresses.
        let result = unsafe {
            GetWriteWatch(
                0, from as *const _, to - from, found.as_mut_ptr().cast(), &mut count,
                &mut granularity,
            )
        };
        assert_eq!(result, 0, "field {field:#x}");
        let granularity = granularity as usize;
        assert!(granularity.is_power_of_two());
        for at in [p as usize, last] {
            assert!(found[..count].contains(&(at / granularity * granularity)), "field {field:#x}");
        }

        XMemFreeDefault(p, attributes);
        assert_eq!(query(base).host.State, MEM_FREE, "field {field:#x}");
    }
}

#[test]
fn virtual_alloc_meets_console_constraints() {
    const GPU_READ_WRITE: u32 = 0x2000;
    let p = XMemVirtualAlloc(
        std::ptr::null_mut(),
        4 * MIB,
        PAGES_2M | MEM_RESERVE | MEM_COMMIT,
        GRAPHICS | 7 << 12, // 40-bit addresses
        PAGE_READWRITE | GPU_READ_WRITE,
    );
    assert!(!p.is_null());
    assert_eq!(p as usize % (2 * MIB), 0);
    assert!((p as usize) < 1 << 40);
    let info = query(p);
    assert_eq!(info.host.State, MEM_COMMIT);
    assert_eq!(info.host.Protect, PAGE_READWRITE);
    assert_eq!(info.flags & GRAPHICS, GRAPHICS);
    // Write-watched, for the GPU side's copies.
    let (mut found, mut count, mut granularity) = ([0usize; 4], 4, 0);
    // SAFETY: room for `count` addresses.
    let watched = unsafe {
        windows_sys::Win32::System::Memory::GetWriteWatch(
            0,
            p,
            4 * MIB,
            found.as_mut_ptr().cast(),
            &mut count,
            &mut granularity,
        )
    };
    assert_eq!(watched, 0);
    // SAFETY: our own reservation.
    assert_ne!(unsafe { VirtualFree(p, 0, MEM_RELEASE) }, 0);
    assert_eq!(query(p).flags, 0);
    // No address field: above the 32-bit range and below 2^40, where
    // the console keeps it.
    let p = XMemVirtualAlloc(
        std::ptr::null_mut(),
        16 << 30,
        MEM_RESERVE,
        GRAPHICS,
        PAGE_NOACCESS,
    );
    assert!(!p.is_null() && (p as usize) >= 1 << 32, "{p:p}");
    assert!((p as usize) + (16 << 30) <= 1 << 40, "{p:p}");
    // SAFETY: our own reservation.
    assert_ne!(unsafe { VirtualFree(p, 0, MEM_RELEASE) }, 0);
    // `XMEM_2MB_ALIGN` with 4 KiB pages: aligned all the same, each time.
    for _ in 0..8 {
        let p = XMemVirtualAlloc(
            std::ptr::null_mut(),
            64 << 10,
            MEM_RESERVE | MEM_COMMIT,
            GRAPHICS | ALIGN_2M,
            PAGE_READWRITE,
        );
        assert!(!p.is_null());
        assert_eq!(p as usize % (2 * MIB), 0, "{p:p}");
        // SAFETY: our own reservation.
        assert_ne!(unsafe { VirtualFree(p, 0, MEM_RELEASE) }, 0);
    }
}

/// The system's memory status reports the title's limit as the total,
/// as XMem does; a wrong `dwLength` fails, as on the host.
#[test]
fn memory_status_agrees_with_the_working_set() {
    let status = |length: u32| {
        // SAFETY: plain data; zero is a valid value.
        let mut s: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
        s.dwLength = length;
        (GlobalMemoryStatusEx(&mut s), s)
    };
    let size = size_of::<MEMORYSTATUSEX>() as u32;
    assert_eq!(status(size - 8).0, 0, "dwLength is checked");
    // Another test may hand memory to the system meanwhile: read until
    // the limit holds still around the call.
    let agreed = (0..100).any(|_| {
        let (mut before, mut after) = (WorkingSet::default(), WorkingSet::default());
        XMemGetWorkingSetStatistics(0, &mut before);
        let (ok, s) = status(size);
        XMemGetWorkingSetStatistics(0, &mut after);
        assert_eq!(ok, 1);
        assert!(s.ullAvailPhys <= s.ullTotalPhys && s.dwMemoryLoad <= 100);
        assert!(s.ullTotalPageFile >= s.ullTotalPhys);
        assert!(s.ullAvailPageFile <= s.ullTotalPageFile);
        before.title_limit == after.title_limit && s.ullTotalPhys == before.title_limit as u64
    });
    assert!(agreed);

    // SAFETY: as above.
    let mut s: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    s.ullTotalPageFile = 64 << 30;
    s.ullAvailPageFile = 1 << 30;
    title_memory_status(&mut s, 10 << 30, 4 << 30);
    let physical = (s.ullTotalPhys, s.ullAvailPhys, s.dwMemoryLoad);
    assert_eq!(physical, (10 << 30, 6 << 30, 40));
    // The host's page file headroom (1 GB) is below the title's available
    // memory (6 GB): it is not raised.
    let page_file = (s.ullTotalPageFile, s.ullAvailPageFile);
    assert_eq!(page_file, (64 << 30, 1 << 30));
    // A small page file: the total is at least the limit, what is left
    // of it stays the host's.
    s.ullTotalPageFile = 8 << 30;
    s.ullAvailPageFile = 7 << 30;
    title_memory_status(&mut s, 10 << 30, 4 << 30);
    let page_file = (s.ullTotalPageFile, s.ullAvailPageFile);
    assert_eq!(page_file, (10 << 30, 7 << 30));
    // More committed than the limit: nothing available, fully loaded.
    title_memory_status(&mut s, 10 << 30, 27 << 30);
    assert_eq!((s.ullAvailPhys, s.dwMemoryLoad), (0, 100));
}

#[test]
fn transfers_shrink_the_title_budget() {
    let mut before = WorkingSet::default();
    assert_eq!(XMemGetWorkingSetStatistics(0x2000_0001, &mut before), 1);
    assert!(before.title_used > 0);
    assert_eq!(XMemTransferMemory(0, 128 * MIB - 1), 1);
    assert_eq!(XMemTransferMemory(2, MIB), 0, "no tools memory");
    let standard = victory_gpu::console::current().title_memory().1;
    assert_eq!(XMemTransferMemory(0, standard), 0, "over budget");
    let mut after = WorkingSet::default();
    XMemGetWorkingSetStatistics(0x2000_0001, &mut after);
    assert_eq!(before.title_limit - after.title_limit, 128 * MIB);
}

#[test]
fn statistics_have_the_console_layout() {
    assert_eq!(size_of::<WorkingSet>(), 0x50);
    assert_eq!(size_of::<BasicInformation>(), 0x40);
    assert_eq!(std::mem::offset_of!(WorkingSet, gpu_optimal_limit), 0x28);
}

#[test]
fn commit_limit_report_includes_request_and_system_commit() {
    let error = std::io::Error::from_raw_os_error(ERROR_COMMITMENT_LIMIT as i32);
    let info = PERFORMANCE_INFORMATION {
        CommitTotal: 512,
        CommitLimit: 768,
        PageSize: 4096,
        ..Default::default()
    };
    let report = commit_limit_message(4 * MIB, "physical pages", &error, Some(&info));
    assert!(report.contains("4194304 bytes of physical pages"));
    assert!(report.contains("2 MiB of 3 MiB in use"));
    let fallback = commit_limit_message(4 * MIB, "virtual memory", &error, None);
    assert!(fallback.contains("4194304 bytes of virtual memory"));
    for report in [&report, &fallback] {
        assert!(report.contains("os error 1455"));
        assert!(report.contains("Windows paging file size"));
    }
    assert!(!fallback.contains("System commit:"));
}

#[test]
fn the_32_bit_heap_gets_its_slices_in_address_order() {
    // As the title's heap: a 32-bit reservation of 64 KiB pages, all of
    // its pages from one call, mapped piece by piece in another order.
    // The title's own kind: reserve and 0x40000, no 64 KiB page bits.
    let base = XMemVirtualAlloc(std::ptr::null_mut(), 4 * PAGE, MEM_RESERVE | MEM_RESERVE_PLACEHOLDER, GRAPHICS | ADDRESS_32BIT, PAGE_NOACCESS);
    assert!(!base.is_null() && (base as usize) < 1 << 32);
    assert!(LOW_RESERVATIONS.lock().unwrap().iter().any(|r| r.0 == base as usize), "the reservation is known");
    let pages = allocate(4);
    let index = |number: usize| page_table().pages.get(&number).map(|s| s.index);
    let at = |page: usize| base.wrapping_byte_add(page * PAGE);
    // The last two pages' place first, from the array's start.
    arrange(at(2) as usize, &pages[..2]);
    assert_eq!(XMemMapPhysicalPages(at(2), 2, pages.as_ptr()), at(2));
    arrange(base as usize, &pages[2..]);
    assert_eq!(XMemMapPhysicalPages(base, 2, pages[2..].as_ptr()), base);
    assert_eq!([index(pages[0]), index(pages[1]), index(pages[2]), index(pages[3])], [Some(2), Some(3), Some(0), Some(1)]);
    // Mapped already: nothing moves any more.
    arrange(base as usize, &pages[..2]);
    assert_eq!(index(pages[0]), Some(2));
    // SAFETY: mapped read-write.
    unsafe { at(3).cast::<u32>().write(7) };
    assert_eq!(XMemMapPhysicalPages(base, 4, std::ptr::null()), base);
    assert_eq!(XMemFreePhysicalPages(4, pages.as_ptr()), 1);
}

#[test]
fn low_reservation_claims_at_most_one_native_section_for_port() {
    let mut low = vec![(0x1000_0000usize, 185 * MIB, false), (0x2000_0000usize, 600 * MIB, false)];
    // Disabled port, Wine, non-matching size, or oversized (> 512 MiB) claim nothing.
    assert!(!claim_low_reservation_for_port(&mut low, 185 * MIB, false, false));
    assert!(!claim_low_reservation_for_port(&mut low, 185 * MIB, true, true));
    assert!(!claim_low_reservation_for_port(&mut low, 64 * MIB, true, false));
    assert!(!claim_low_reservation_for_port(&mut low, 600 * MIB, true, false));
    assert!(!low[0].2 && !low[1].2);

    // First matching <= 512 MiB allocation on native Windows claims the reservation once.
    assert!(claim_low_reservation_for_port(&mut low, 185 * MIB, true, false));
    assert!(low[0].2);
    // A second allocation of the same size stays file-backed.
    assert!(!claim_low_reservation_for_port(&mut low, 185 * MIB, true, false));
}

#[test]
fn page_numbers_freed_are_given_again_past_the_title_s_21_bits() {
    let mut table = Pages {
        next_page: PAGE_LIMIT - 2 * FRAMES,
        pages: HashMap::new(),
    };
    // The last numbers that fit, as before.
    assert_eq!(table.take(2), Some(PAGE_LIMIT - 2 * FRAMES));
    assert_eq!(table.next_page, PAGE_LIMIT);
    // Then the lowest free run, still packed into 21 bits.
    assert_eq!(table.take(3), Some(FIRST_PAGE));
    assert_eq!(table.take(usize::MAX), None);
    let f = |k: usize| FIRST_PAGE + k * FRAMES;
    assert_eq!(free_run([f(0), f(1), f(3)], FRAMES), Some(f(2)));
    assert_eq!(free_run([f(0), f(1), f(3)], 2 * FRAMES), Some(f(4)));
    assert_eq!(free_run([], PAGE_LIMIT - FIRST_PAGE), Some(FIRST_PAGE));
    assert_eq!(free_run([f(0)], PAGE_LIMIT - FIRST_PAGE), None);
    assert_eq!(free_run([], PAGE_LIMIT - FIRST_PAGE + FRAMES), None);
    let p = free_run([PAGE_LIMIT - FRAMES], FRAMES).unwrap();
    assert_eq!((p >> 4 & 0x1f_ffff) << 4, p);
}

fn files_in(dir: &Path) -> usize {
    std::fs::read_dir(dir).unwrap().count()
}

#[test]
fn file_backed_pages_alias_data_and_the_last_view_owns_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let section = Arc::new(Section::new(2 * PAGE, 2, Some(dir.path())).unwrap());
    assert!(!section.native_gpu_importable());
    assert_eq!(files_in(dir.path()), 1);

    let slice = Slice {
        section: section.clone(),
        index: 0,
    };
    let mut first = View::map(&slice, 2).unwrap();
    let mut alias = View::map(&slice, 2).unwrap();
    first.bytes()[PAGE + 19] = 0x5a;
    assert_eq!(alias.bytes()[PAGE + 19], 0x5a);

    drop(slice);
    drop(section);
    drop(first);
    assert_eq!(files_in(dir.path()), 1, "the alias still owns the section");
    alias.bytes()[31] = 7;
    drop(alias);
    assert_eq!(files_in(dir.path()), 0, "the final view releases the backing file");
}

#[test]
fn file_backed_cache_pins_active_io_across_eviction() {
    let dir = tempfile::tempdir().unwrap();
    let section = Arc::new(Section::new(48 * PAGE, 48, Some(dir.path())).unwrap());
    let cache = FileWindows::new();
    let budget = 16 * PAGE;
    let lease = |index, n| FileWindows::get(&cache, &section, index, n, budget).unwrap();
    let mut active = PageWindow { view: lease(5, 2), within: PAGE - 2, len: 4 };
    let address = active.view.address();
    assert_eq!(address, lease(4, 4).address() + PAGE);
    active.bytes().copy_from_slice(b"abcd");
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let _replacement = lease(32, 1);
            let wide = lease(0, 32);
            assert_eq!(cache.test_summary(), (1, budget, Some(32)));
            // SAFETY: active is held by the waiting thread. This view covers the same bytes.
            unsafe { ((wide.address() + 6 * PAGE) as *mut u8).write(b'X') };
        }).join().unwrap();
    });
    assert_eq!(active.bytes(), b"abXd");
    assert!(FileWindows::get(&cache, &section, 47, 2, budget).is_none());
    let removed = cache.forget(section.handle as usize);
    assert_eq!(removed.len(), 1);
    assert_eq!(cache.test_summary(), (0, 0, None));
    drop(removed);
    drop(cache);
    drop(section);
    assert_eq!(active.bytes(), b"abXd");
    drop(active);
    assert_eq!(files_in(dir.path()), 0);
}

#[test]
fn parse_section_cache_bytes_handles_auto_numeric_and_unset() {
    const GIB: u64 = 1 << 30;
    assert_eq!(parse_section_cache_bytes(None, Some(32 * GIB)), 0);
    assert_eq!(parse_section_cache_bytes(Some("0"), Some(32 * GIB)), 0);
    assert_eq!(parse_section_cache_bytes(Some("64"), Some(32 * GIB)), 64 * MIB);
    assert_eq!(parse_section_cache_bytes(Some("auto"), Some(16 * GIB)), 1024 * MIB);
    assert_eq!(parse_section_cache_bytes(Some("AUTO"), Some(32 * GIB)), 2560 * MIB);
    assert_eq!(parse_section_cache_bytes(Some("auto"), Some(64 * GIB)), 4096 * MIB);
}

#[test]
fn file_backed_section_remaps_distinct_pages_at_one_title_address() {
    let dir = tempfile::tempdir().unwrap();
    let section = Arc::new(Section::new(2 * PAGE, 2, Some(dir.path())).unwrap());
    let mut alias = View::map(&Slice { section: section.clone(), index: 0 }, 2).unwrap();
    alias.bytes()[0] = 17;
    alias.bytes()[PAGE] = 29;
    // SAFETY: reserve a fresh placeholder, replaced by one file page at a time below.
    let base = unsafe { VirtualAlloc2(GetCurrentProcess(), std::ptr::null(), PAGE,
        MEM_RESERVE | MEM_RESERVE_PLACEHOLDER, PAGE_NOACCESS, std::ptr::null_mut(), 0) };
    assert!(!base.is_null());
    for index in [1, 0, 1] {
        let slice = Slice { section: section.clone(), index };
        assert!(show(base as usize, PAGE, &slice, true));
        // SAFETY: show mapped this exact address read-write. Both views name the same page.
        unsafe {
            assert_eq!(base.cast::<u8>().read(), alias.bytes()[index * PAGE]);
            base.cast::<u8>().write(37 + index as u8);
            assert_eq!(alias.bytes()[index * PAGE], 37 + index as u8);
            assert_ne!(UnmapViewOfFile2(GetCurrentProcess(), MEMORY_MAPPED_VIEW_ADDRESS { Value: base }, MEM_PRESERVE_PLACEHOLDER), 0);
        }
    }
    // SAFETY: the final unmap restored the entire reservation.
    assert_ne!(unsafe { VirtualFree(base, 0, MEM_RELEASE) }, 0);
    drop(alias);
    drop(section);
    assert_eq!(files_in(dir.path()), 0);
}

#[test]
fn file_backed_retained_window_accepts_directstorage_writes() {
    let dir = tempfile::tempdir().unwrap();
    let section = Arc::new(Section::new(2 * PAGE, 2, Some(dir.path())).unwrap());
    let slice = Slice {
        section: section.clone(),
        index: 0,
    };
    let base = section.window(0, 2).expect("retained section window");
    let mut retained = PageWindow {
        view: base,
        within: PAGE - 4,
        len: 8,
    };
    let mut alias = View::map(&slice, 2).unwrap();
    drop(slice);
    drop(section);

    retained.bytes().copy_from_slice(b"storage!");
    assert_eq!(&alias.bytes()[PAGE - 4..PAGE + 4], b"storage!");
    drop(alias);
    assert_eq!(files_in(dir.path()), 1, "the retained DirectStorage window owns the section");
    drop(retained);
    assert_eq!(files_in(dir.path()), 0);
}

#[test]
fn file_backing_lives_until_the_final_page_token() {
    let dir = tempfile::tempdir().unwrap();
    let section = Arc::new(Section::new(PAGE, 1, Some(dir.path())).unwrap());
    let token = Slice {
        section: section.clone(),
        index: 0,
    };
    drop(section);
    assert_eq!(files_in(dir.path()), 1);
    drop(token);
    assert_eq!(files_in(dir.path()), 0);
}

#[test]
fn invalid_backing_directory_fails_without_a_pagefile_retry() {
    let dir = tempfile::tempdir().unwrap();
    let not_a_directory = dir.path().join("regular-file");
    std::fs::write(&not_a_directory, []).unwrap();
    assert!(Section::new(PAGE, 1, Some(&not_a_directory)).is_err());
    assert!(not_a_directory.is_file());
}

#[test]
fn allocator_refusal_report_names_apu_heap_and_system_commit() {
    let info = PERFORMANCE_INFORMATION {
        CommitTotal: 512,
        CommitLimit: 768,
        PageSize: 4096,
        ..Default::default()
    };
    let report = allocator_refusal_message(4 * MIB, Some(&info));
    assert!(report.contains("host allocator refused 4194304 bytes of APU heap memory"));
    assert!(report.contains("System commit: 2 MiB of 3 MiB in use"));
    assert!(report.contains("Windows paging file size"));
    let fallback = allocator_refusal_message(4 * MIB, None);
    assert!(fallback.contains("4194304 bytes of APU heap memory"));
    assert!(!fallback.contains("System commit:"));
}

#[test]
fn physical_pages_map_alias_and_unmap() {
    let mut pages = [0usize; 3];
    let mut n = 3;
    assert_eq!(XMemAllocatePhysicalPages(0, &mut n, pages.as_mut_ptr()), 1);
    assert_eq!(n, 3);
    // Packed into 21 bits as `number >> 4`, as the title keeps them.
    for p in pages {
        assert_eq!((p >> 4 & 0x1f_ffff) << 4, p);
    }
    // Reservations of 64 KiB pages, as titles make them for mapping.
    let reserve = || {
        XMemVirtualAlloc(
            std::ptr::null_mut(),
            3 * PAGE,
            MEM_RESERVE | PAGES_64K,
            0,
            PAGE_READWRITE,
        )
    };
    let (a, b) = (reserve(), reserve());
    assert!(!a.is_null() && !b.is_null());
    let at = |p: *mut c_void, page: usize| p.wrapping_byte_add(page * PAGE);
    assert_eq!(XMemMapPhysicalPages(a, 3, pages.as_ptr()), a);

    // The same page at a second address shows the same bytes.
    assert_eq!(
        XMemMapPhysicalPages(at(b, 1), 1, pages[2..].as_ptr()),
        at(b, 1)
    );
    // SAFETY: both pages are mapped read-write.
    unsafe {
        at(a, 2).cast::<u8>().write(7);
        assert_eq!(at(b, 1).cast::<u8>().read(), 7);
        a.cast::<u8>().write(1);
    }
    // Writes into pages (DirectStorage's) show through their views.
    assert!(write_physical(&pages[2..], 1, &[9]));
    // SAFETY: mapped read-write.
    assert_eq!(unsafe { at(b, 1).cast::<u8>().add(1).read() }, 9);

    // Unmapping the middle page keeps its neighbours.
    assert_eq!(
        XMemMapPhysicalPages(at(a, 1), 1, std::ptr::null()),
        at(a, 1)
    );
    assert_eq!(query(at(a, 1)).host.State, MEM_RESERVE);
    assert_eq!(query(a).host.State, MEM_COMMIT);
    assert_eq!(query(at(a, 2)).host.State, MEM_COMMIT);
    // SAFETY: still mapped.
    assert_eq!(unsafe { at(a, 2).cast::<u8>().read() }, 7);

    // A scattered page lands in the hole.
    let addresses = [at(a, 1)];
    assert_eq!(
        XMemMapPhysicalPagesScatter(addresses.as_ptr(), 1, pages.as_ptr()),
        1
    );
    // SAFETY: page 0 is now mapped at both `a` and `a + PAGE`.
    assert_eq!(unsafe { at(a, 1).cast::<u8>().read() }, 1);
    // Page number 0 unmaps.
    assert_eq!(
        XMemMapPhysicalPagesScatter(addresses.as_ptr(), 1, [0usize].as_ptr()),
        1
    );
    assert_eq!(query(at(a, 1)).host.State, MEM_RESERVE);
    // The GPU's page-mapping copy: what `a + 2 pages` shows, at `b`.
    assert!(map_alias(b as u64, at(a, 2) as u64, PAGE as u64));
    // SAFETY: mapped read-write.
    assert_eq!(unsafe { b.cast::<u8>().read() }, 7);
    assert!(map_alias(b as u64, 0, PAGE as u64));
    assert_eq!(query(b).host.State, MEM_RESERVE);
    assert!(!map_alias(b as u64, at(a, 1) as u64, PAGE as u64));
    assert_eq!(XMemFreePhysicalPages(3, pages.as_ptr()), 1);
    assert_eq!(XMemIsToolsMemAvailable(), 0);
}

/// A remap that cannot be served (a page number not in the table, as one
/// a list kept after `XMemFreePhysicalPages`) changes nothing: the
/// buffer goes on showing what it showed, readable. A page-mapping copy
/// whose source is not all mapped leaves its destination as it was too,
/// and one whose source overlaps its destination keeps the source's pages.
#[test]
fn a_remap_that_cannot_be_served_changes_nothing() {
    let mut pages = [0usize; 3];
    let mut n = 3;
    assert_eq!(XMemAllocatePhysicalPages(0, &mut n, pages.as_mut_ptr()), 1);
    let a = XMemVirtualAlloc(std::ptr::null_mut(), 3 * PAGE, MEM_RESERVE | PAGES_64K, 0, PAGE_READWRITE);
    let b = XMemVirtualAlloc(std::ptr::null_mut(), 3 * PAGE, MEM_RESERVE | PAGES_64K, 0, PAGE_READWRITE);
    assert!(!a.is_null() && !b.is_null());
    let at = |p: *mut c_void, page: usize| p.wrapping_byte_add(page * PAGE);
    assert_eq!(XMemMapPhysicalPages(a, 2, pages.as_ptr()), a);
    // SAFETY: both pages are mapped read-write.
    unsafe {
        a.cast::<u8>().write(11);
        at(a, 1).cast::<u8>().write(22);
    }
    // The second number is unknown: null, and `a` shows what it showed.
    let unknown = 0x7ff_fff0usize;
    let bad = [pages[2], unknown];
    assert!(XMemMapPhysicalPages(a, 2, bad.as_ptr()).is_null());
    assert_eq!(query(a).host.State, MEM_COMMIT);
    assert_eq!(query(at(a, 1)).host.State, MEM_COMMIT);
    // SAFETY: still mapped, as before the call.
    assert_eq!(unsafe { (a.cast::<u8>().read(), at(a, 1).cast::<u8>().read()) }, (11, 22));
    // A copy from a source with a hole (page 2 of `a` is not mapped):
    // false, and what `b` showed stays.
    assert_eq!(XMemMapPhysicalPages(b, 1, pages[2..].as_ptr()), b);
    // SAFETY: mapped read-write.
    unsafe { b.cast::<u8>().write(33) };
    assert!(!map_alias(b as u64, at(a, 1) as u64, 2 * PAGE as u64));
    assert_eq!(query(b).host.State, MEM_COMMIT);
    // SAFETY: still mapped.
    assert_eq!(unsafe { b.cast::<u8>().read() }, 33);
    // A copy onto itself, two pages shifted by one: the source's second
    // page lies in the destination, and survives its unmapping.
    assert!(map_alias(at(a, 1) as u64, a as u64, 2 * PAGE as u64));
    // SAFETY: mapped read-write.
    let shown = unsafe { (a.cast::<u8>().read(), at(a, 1).cast::<u8>().read(), at(a, 2).cast::<u8>().read()) };
    assert_eq!(shown, (11, 11, 22));
    assert_eq!(XMemFreePhysicalPages(3, pages.as_ptr()), 1);
}

/// A source is there when its turn comes if it is mapped now or an
/// earlier entry maps it, and not if an earlier entry unmaps it.
#[test]
fn a_source_counts_as_the_entries_before_it_leave_it() {
    let mapped = |page: usize| page == 0x10000;
    assert_eq!(missing_source(&[(0x30000, Some(0x10000))], mapped), None);
    assert_eq!(missing_source(&[(0x30000, Some(0x20000))], mapped), Some(0x20000));
    assert_eq!(missing_source(&[(0x20000, Some(0x10000)), (0x30000, Some(0x20000))], mapped), None);
    assert_eq!(missing_source(&[(0x10000, None), (0x30000, Some(0x10000))], mapped), Some(0x10000));
}

/// The batched page-mapping copies (`VICTORY_MAP_THREADS` above 1): one
/// whose source is not all mapped changes no destination; one whose
/// source an earlier range of the same call maps is served.
#[test]
fn batched_copies_that_cannot_be_served_change_nothing() {
    if side_by_side() <= 1 {
        return;
    }
    let mut pages = [0usize; 2];
    let mut n = 2;
    assert_eq!(XMemAllocatePhysicalPages(0, &mut n, pages.as_mut_ptr()), 1);
    let a = XMemVirtualAlloc(std::ptr::null_mut(), 3 * PAGE, MEM_RESERVE | PAGES_64K, 0, PAGE_READWRITE);
    let b = XMemVirtualAlloc(std::ptr::null_mut(), 3 * PAGE, MEM_RESERVE | PAGES_64K, 0, PAGE_READWRITE);
    assert!(!a.is_null() && !b.is_null());
    let at = |p: *mut c_void, page: usize| p.wrapping_byte_add(page * PAGE) as u64;
    assert_eq!(XMemMapPhysicalPages(a, 1, pages.as_ptr()), a);
    assert_eq!(XMemMapPhysicalPages(b, 1, pages[1..].as_ptr()), b);
    // SAFETY: both pages are mapped read-write.
    unsafe {
        a.cast::<u8>().write(44);
        b.cast::<u8>().write(55);
    }
    // `a`'s second page is not mapped: neither range is done.
    assert!(!map_aliases(&[(at(b, 1), at(a, 0), PAGE as u64), (at(b, 0), at(a, 1), PAGE as u64)]));
    assert_eq!(query(b).host.State, MEM_COMMIT);
    assert_eq!(query(at(b, 1) as *mut c_void).host.State, MEM_RESERVE);
    // SAFETY: still mapped.
    assert_eq!(unsafe { b.cast::<u8>().read() }, 55);
    // The second range's source is what the first one maps.
    assert!(map_aliases(&[(at(b, 1), at(a, 0), PAGE as u64), (at(b, 2), at(b, 1), PAGE as u64)]));
    // SAFETY: mapped read-write.
    let shown = unsafe { ((at(b, 1) as *const u8).read(), (at(b, 2) as *const u8).read()) };
    assert_eq!(shown, (44, 44));
    assert_eq!(XMemFreePhysicalPages(2, pages.as_ptr()), 1);
}

/// Lazy views (`VICTORY_LAZY_VIEWS`): mapped in the books, told of, a
/// placeholder of their own on the host until touched; a touch (a read
/// that faults, the GPU side's or the title's own questions) maps them,
/// with the pages' bytes; one never touched goes with no host view, and
/// what stays of a lazy view cut in two stays lazy.
#[test]
fn lazy_views_are_mapped_when_touched() {
    victory_gpu::use_lazy_views(materialize);
    let mut pages = [0usize; 3];
    let mut n = 3;
    assert_eq!(XMemAllocatePhysicalPages(0, &mut n, pages.as_mut_ptr()), 1);
    let reserve = || XMemVirtualAlloc(std::ptr::null_mut(), 3 * PAGE, MEM_RESERVE | PAGES_64K, 0, PAGE_READWRITE);
    let (a, b, c, d) = (reserve(), reserve(), reserve(), reserve());
    let at = |p: *mut c_void, page: usize| p.wrapping_byte_add(page * PAGE);
    let lazy = |p: *mut c_void| lazy_contains(p as usize);
    // What the host has there, not asking the runtime (which maps lazy views).
    let host = |p: *mut c_void| {
        use windows_sys::Win32::System::Memory::VirtualQuery;
        // SAFETY: plain data filled in by the query.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a valid out pointer of the right size.
        unsafe { VirtualQuery(p, &mut info, size_of_val(&info)) };
        info.State
    };
    // The bytes, through a view mapped at once.
    assert_eq!(map_pages(a, 3, pages.as_ptr(), false), a);
    for k in 0..3 {
        // SAFETY: mapped read-write.
        unsafe { at(a, k).cast::<u8>().write(20 + k as u8) };
    }

    // Lazy: in the books, not on the host.
    assert_eq!(map_pages(b, 3, pages.as_ptr(), true), b);
    assert!(lazy(b));
    assert_eq!(host(b), MEM_RESERVE);
    assert_eq!(physical().views.get(&(b as usize)).map(|v| v.0), Some(3 * PAGE));
    // A read faults, and the handler maps it: the pages' bytes.
    // SAFETY: mapped in the title's eyes; the fault handler maps it.
    assert_eq!(unsafe { at(b, 1).cast::<u8>().read_volatile() }, 21);
    assert!(!lazy(b));
    assert_eq!(host(at(b, 2)), MEM_COMMIT);
    // A write through it lands in the pages.
    // SAFETY: mapped now.
    unsafe { at(b, 2).cast::<u8>().write_volatile(42) };
    // SAFETY: mapped.
    assert_eq!(unsafe { at(a, 2).cast::<u8>().read() }, 42);

    // Never touched, let go: no host view was there, and the addresses
    // take a view again.
    assert_eq!(map_pages(c, 3, pages.as_ptr(), true), c);
    assert!(lazy(c));
    assert_eq!(map_pages(c, 3, std::ptr::null(), true), c);
    assert!(!lazy(c));
    assert!(!physical().views.contains_key(&(c as usize)));
    assert_eq!(host(c), MEM_RESERVE);
    assert_eq!(map_pages(c, 3, pages.as_ptr(), false), c);
    // SAFETY: mapped.
    assert_eq!(unsafe { c.cast::<u8>().read() }, 20);

    // Cut in two: the ends stay lazy, the middle is unmapped; asked
    // through the runtime's hook, an end is mapped with its bytes.
    assert_eq!(map_pages(d, 3, pages.as_ptr(), true), d);
    assert_eq!(map_pages(at(d, 1), 1, std::ptr::null(), true), at(d, 1));
    assert!(lazy(d) && lazy(at(d, 2)));
    assert!(!physical().views.contains_key(&(at(d, 1) as usize)));
    assert!(materialize(at(d, 2) as usize, 1));
    assert!(!lazy(at(d, 2)) && lazy(d));
    // SAFETY: mapped now.
    assert_eq!(unsafe { at(d, 2).cast::<u8>().read() }, 42);
    assert_eq!(host(at(d, 1)), MEM_RESERVE);
    // The title's question about a lazy view: committed memory.
    // SAFETY: room for the answer.
    let mut info: BasicInformation = unsafe { std::mem::zeroed() };
    // SAFETY: as above.
    assert_eq!(XMemVirtualQuery(unsafe { GetCurrentProcess() }, d, &mut info), 1);
    assert_eq!(info.host.State, MEM_COMMIT);
    assert!(!lazy(d));
    // Nothing lazy there: the hook says so.
    assert!(!materialize(d as usize, PAGE));

    for p in [a, b, c, d] {
        map_pages(p, 3, std::ptr::null(), true);
    }
    assert_eq!(XMemFreePhysicalPages(3, pages.as_ptr()), 1);
}

/// Views kept in the books alone (`VICTORY_SOFT_VIEWS`), the title's own
/// and the page-mapping copies': the host has a placeholder, the GPU
/// side's reads take the bytes from the pages and are told where such
/// views are; mapped anew or unmapped they change with no view of the
/// host's; a touch of the CPU's maps one with its pages' bytes, and it is
/// a view as any other from then on.
#[test]
fn views_in_the_books_alone_are_read_from_their_pages() {
    use_soft_views();
    let counted = |what: Soft| SOFT_N[what as usize].load(Ordering::Relaxed);
    let before = [Soft::Noted, Soft::NotedPool, Soft::NotedCopies, Soft::Gone, Soft::Real, Soft::FaultOther, Soft::Reads].map(counted);
    let mut pages = [0usize; 4];
    let mut n = 4;
    assert_eq!(XMemAllocatePhysicalPages(0, &mut n, pages.as_mut_ptr()), 1);
    let reserve = || XMemVirtualAlloc(std::ptr::null_mut(), 4 * PAGE, MEM_RESERVE | PAGES_64K, 0, PAGE_READWRITE) as usize;
    let (pool, heap) = (reserve(), reserve());
    let lazy = |at: usize| lazy_contains(at);
    // What the host has there, not asking the runtime.
    let host = |at: usize| {
        use windows_sys::Win32::System::Memory::VirtualQuery;
        // SAFETY: plain data filled in by the query.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a valid out pointer of the right size.
        unsafe { VirtualQuery(at as *const c_void, &mut info, size_of_val(&info)) };
        info.State
    };
    let read = |at: usize, len: usize| {
        let mut out = vec![0xeeu8; len];
        let answer = soft_read(at, out.as_mut_ptr(), len);
        (answer, out)
    };
    let alias = |to: usize, from: usize| alias_as(to as u64, from as u64, PAGE as u64, false, true);
    // The title maps its pool a call a page, DirectStorage fills the
    // pages by number, and the GPU maps them into the heap out of order.
    for k in 0..4 {
        assert_eq!(map_pages((pool + k * PAGE) as *mut c_void, 1, pages[k..].as_ptr(), true) as usize, pool + k * PAGE);
        assert!(write_physical(&pages[k..k + 1], 0, &vec![k as u8 + 1; PAGE]));
    }
    for (to, from) in [(0, 2), (1, 0), (2, 3)] {
        assert!(alias(heap + to * PAGE, pool + from * PAGE));
    }
    for k in 0..4 {
        assert!(lazy(pool + k * PAGE));
        assert_eq!(host(pool + k * PAGE), MEM_RESERVE);
        assert_eq!(lazy(heap + k * PAGE), k < 3);
        assert_eq!(host(heap + k * PAGE), MEM_RESERVE);
    }
    // Where such views are: those that touch as one, cut to the range.
    assert_eq!(soft_runs(heap, 4 * PAGE), [(heap, 3 * PAGE)]);
    assert_eq!(soft_runs(heap + PAGE / 2, PAGE), [(heap + PAGE / 2, PAGE)]);
    assert!(soft_runs(heap + 3 * PAGE, PAGE).is_empty());
    // Their bytes: contiguous soft views inside one 4 MiB shard bucket are
    // served in one batched read (stopping at a 4 MiB bucket boundary if any).
    let read_all_soft = |start: usize, total: usize| {
        let mut out = vec![0xeeu8; total];
        let mut done = 0;
        while done < total {
            let (from_pages, n) = soft_read(start + done, out[done..].as_mut_ptr(), total - done);
            assert!(from_pages, "expected soft view at offset {done:#x}");
            assert!(n > 0);
            done += n;
        }
        out
    };
    let expected: [u8; 3] = [3, 1, 4];
    for k in 0..3 {
        let want_pages = 3 - k;
        let out = read_all_soft(heap + k * PAGE, want_pages * PAGE);
        for p in 0..want_pages {
            let byte = expected[k + p];
            assert!(
                out[p * PAGE..(p + 1) * PAGE].iter().all(|&b| b == byte),
                "start page {k}, sub-page {p}"
            );
        }
    }
    let cross_out = read_all_soft(heap + PAGE - 4, 8);
    assert_eq!(&cross_out[..], &[3, 3, 3, 3, 1, 1, 1, 1][..]);
    // When all 3 pages share one 4 MiB shard bucket, one soft_read covers all 3.
    if (heap >> LAZY_SHARD_SHIFT) == ((heap + 3 * PAGE - 1) >> LAZY_SHARD_SHIFT) {
        let ((from_pages, n), out) = read(heap, 3 * PAGE);
        assert!(from_pages);
        assert_eq!(n, 3 * PAGE);
        assert!(out[..PAGE].iter().all(|&b| b == 3));
        assert!(out[PAGE..2 * PAGE].iter().all(|&b| b == 1));
        assert!(out[2 * PAGE..3 * PAGE].iter().all(|&b| b == 4));
    }
    // No such view there: as much as was asked (or up to the next one,
    // below).
    assert_eq!(read(heap + 3 * PAGE, PAGE).0, (false, PAGE));
    // None of that made a view of the host's.
    assert!((0..3).all(|k| lazy(heap + k * PAGE) && host(heap + k * PAGE) == MEM_RESERVE));
    // Mapped anew in the books: the other page's bytes.
    assert!(alias(heap, pool + PAGE));
    assert!(lazy(heap) && host(heap) == MEM_RESERVE);
    assert_eq!(read(heap, 1), ((true, 1), vec![2]));
    // Unmapped: gone, with no view of the host's ever there.
    assert!(alias_as((heap + PAGE) as u64, 0, PAGE as u64, false, true));
    assert!(!lazy(heap + PAGE) && !physical().views.contains_key(&(heap + PAGE)));
    assert_eq!(soft_runs(heap, 4 * PAGE), [(heap, PAGE), (heap + 2 * PAGE, PAGE)]);
    assert_eq!(read(heap + PAGE, 2 * PAGE).0, (false, PAGE));
    // The CPU touches one: the handler maps it with its page's bytes,
    // and a write through it lands in the page, which the pool's view of
    // it (in the books still) shows.
    // SAFETY: mapped in the title's eyes; the fault handler maps it.
    assert_eq!(unsafe { ((heap + 2 * PAGE) as *const u8).read_volatile() }, 4);
    assert!(!lazy(heap + 2 * PAGE));
    assert_eq!(host(heap + 2 * PAGE), MEM_COMMIT);
    // SAFETY: mapped now.
    unsafe { ((heap + 2 * PAGE) as *mut u8).write_volatile(77) };
    assert_eq!(read(pool + 3 * PAGE, 2), ((true, 2), vec![77, 4]));
    assert_eq!(read(heap + 2 * PAGE, 1).0, (false, 1));
    // The pool lets go of the page: the heap keeps showing it.
    assert_eq!(map_pages((pool + 3 * PAGE) as *mut c_void, 1, std::ptr::null(), true) as usize, pool + 3 * PAGE);
    assert!(!lazy(pool + 3 * PAGE));
    // SAFETY: mapped.
    assert_eq!(unsafe { ((heap + 2 * PAGE) as *const u8).read_volatile() }, 77);
    // Counted (other tests count too: at least these).
    let after = [Soft::Noted, Soft::NotedPool, Soft::NotedCopies, Soft::Gone, Soft::Real, Soft::FaultOther, Soft::Reads].map(counted);
    for (i, least) in [8, 4, 4, 3, 1, 1, 6].into_iter().enumerate() {
        assert!(after[i] - before[i] >= least, "count {i}: {} to {}", before[i], after[i]);
    }
    let line = soft_line(&mut ([0; SOFT_FIELDS], [0; 2]), 10).expect("something to say");
    assert!(line.contains("noted with no view of the host's") && line.contains("by a fault of other code (the last at"), "{line}");
    assert!(alias_as(heap as u64, 0, 4 * PAGE as u64, false, true));
    map_pages(pool as *mut c_void, 4, std::ptr::null(), true);
    assert_eq!(host(heap + 2 * PAGE), MEM_RESERVE);
    assert_eq!(XMemFreePhysicalPages(4, pages.as_ptr()), 1);
}

/// A reader of title memory in place (holding the runtime's reading
/// lock, as the GPU side's texture refresh does) that faults into a lazy
/// view gets it mapped while a mapping call waits for that lock: the
/// call takes the lock before the views, so neither waits for the other
/// for good.
#[test]
fn a_reader_in_place_faults_into_a_lazy_view_while_a_mapping_waits() {
    victory_gpu::use_lazy_views(materialize);
    let mut pages = [0usize; 2];
    let mut n = 2;
    assert_eq!(XMemAllocatePhysicalPages(0, &mut n, pages.as_mut_ptr()), 1);
    let reserve = || XMemVirtualAlloc(std::ptr::null_mut(), 2 * PAGE, MEM_RESERVE | PAGES_64K, 0, PAGE_READWRITE) as usize;
    let (a, b, c) = (reserve(), reserve(), reserve());
    assert_eq!(map_pages(a as *mut c_void, 2, pages.as_ptr(), false) as usize, a);
    // SAFETY: mapped read-write.
    unsafe { (a as *mut u8).write(9) };
    assert_eq!(map_pages(b as *mut c_void, 2, pages.as_ptr(), true) as usize, b);
    let (reading, read) = (std::sync::Barrier::new(2), std::sync::atomic::AtomicU8::new(0));
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let _reading = victory_gpu::title_memory_reading();
            reading.wait();
            // Let the mapping call below begin to wait for the lock.
            std::thread::sleep(std::time::Duration::from_millis(50));
            // SAFETY: mapped in the title's eyes; the fault handler maps it.
            read.store(unsafe { (b as *const u8).read_volatile() }, std::sync::atomic::Ordering::Relaxed);
        });
        reading.wait();
        assert_eq!(map_pages(c as *mut c_void, 2, pages.as_ptr(), true) as usize, c);
    });
    assert_eq!(read.load(std::sync::atomic::Ordering::Relaxed), 9);
    for p in [a, b, c] {
        map_pages(p as *mut c_void, 2, std::ptr::null(), true);
    }
    assert_eq!(XMemFreePhysicalPages(2, pages.as_ptr()), 1);
}

/// A page-mapping copy of pages that are consecutive pages of one
/// allocation shows the same bytes through one view as through a view a
/// page, and a single page of it unmapped later leaves the others.
#[test]
fn a_copy_of_consecutive_pages_shows_them_through_one_view() {
    let mut pages = [0usize; 4];
    let mut n = 4;
    assert_eq!(XMemAllocatePhysicalPages(0, &mut n, pages.as_mut_ptr()), 1);
    let reserve = || XMemVirtualAlloc(std::ptr::null_mut(), 4 * PAGE, MEM_RESERVE | PAGES_64K, 0, PAGE_READWRITE);
    let (a, b, c) = (reserve(), reserve(), reserve());
    let at = |p: *mut c_void, page: usize| p.wrapping_byte_add(page * PAGE);
    // Pages 0-2 in one call and page 3 in another: still one run of
    // four consecutive section pages.
    let order = [pages[0], pages[1], pages[2]];
    assert_eq!(XMemMapPhysicalPages(a, 3, order.as_ptr()), a);
    assert_eq!(XMemMapPhysicalPages(at(a, 3), 1, pages[3..].as_ptr()), at(a, 3));
    for k in 0..4 {
        // SAFETY: mapped read-write.
        unsafe { at(a, k).cast::<u8>().write(10 + k as u8) };
    }
    let runs = {
        let physical = physical();
        let slices: Vec<Slice> = (0..4).map(|k| physical.slice_at(at(a, k) as usize).unwrap()).collect();
        runs_of(&slices)
    };
    assert_eq!(runs, vec![4]);
    for (to, in_one) in [(b, false), (c, true)] {
        assert!(alias_as(to as u64, a as u64, 4 * PAGE as u64, in_one, false));
        for k in 0..4 {
            // SAFETY: mapped read-write.
            assert_eq!(unsafe { at(to, k).cast::<u8>().read() }, 10 + k as u8);
        }
    }
    assert_eq!(physical().views.get(&(c as usize)).map(|v| v.0), Some(4 * PAGE));
    assert_eq!(physical().views.get(&(b as usize)).map(|v| v.0), Some(PAGE));
    // Mapped again in one view where four views of a page were: their
    // holes are joined into one placeholder. (Pages that show what is
    // asked already are left alone, `VICTORY_REMAP_SAME`: one page of `b`
    // shows another first.)
    assert!(map_alias(b as u64, at(a, 1) as u64, PAGE as u64));
    assert!(alias_as(b as u64, a as u64, 4 * PAGE as u64, true, false));
    assert_eq!(physical().views.get(&(b as usize)).map(|v| v.0), Some(4 * PAGE));
    for k in 0..4 {
        // SAFETY: mapped read-write.
        assert_eq!(unsafe { at(b, k).cast::<u8>().read() }, 10 + k as u8);
    }
    // One page of the run unmapped: the rest stay, with their bytes.
    assert!(map_alias(at(c, 1) as u64, 0, PAGE as u64));
    assert_eq!(query(at(c, 1)).host.State, MEM_RESERVE);
    for k in [0, 2, 3] {
        // SAFETY: still mapped.
        assert_eq!(unsafe { at(c, k).cast::<u8>().read() }, 10 + k as u8);
    }
    // A source page not mapped: nothing is changed, the destination
    // shows what it showed (before, the pages ahead of the missing one
    // were mapped and the rest left a hole).
    assert!(XMemMapPhysicalPages(at(a, 2), 1, std::ptr::null()) == at(a, 2));
    assert!(!alias_as(c as u64, a as u64, 4 * PAGE as u64, true, false));
    assert_eq!(query(at(c, 1)).host.State, MEM_RESERVE);
    for k in [0, 2, 3] {
        assert_eq!(query(at(c, k)).host.State, MEM_COMMIT);
        // SAFETY: still mapped.
        assert_eq!(unsafe { at(c, k).cast::<u8>().read() }, 10 + k as u8);
    }
    for p in [a, b, c] {
        XMemMapPhysicalPages(p, 4, std::ptr::null());
    }
    assert_eq!(XMemFreePhysicalPages(4, pages.as_ptr()), 1);
}

/// A remap that cannot serve every page number leaves the title's memory
/// as it was: the pages it showed stay mapped, with their bytes. A title's
/// list can hold a number `XMemFreePhysicalPages` has already taken (or a
/// page whose allocation was late); it keeps the buffer it showed on a
/// remap that failed.
#[test]
fn a_remap_with_an_unknown_page_leaves_the_pages_it_showed() {
    let mut pages = [0usize; 2];
    let mut n = 2;
    assert_eq!(XMemAllocatePhysicalPages(0, &mut n, pages.as_mut_ptr()), 1);
    let a = XMemVirtualAlloc(
        std::ptr::null_mut(),
        2 * PAGE,
        MEM_RESERVE | PAGES_64K,
        0,
        PAGE_READWRITE,
    );
    assert!(!a.is_null());
    assert_eq!(XMemMapPhysicalPages(a, 2, pages.as_ptr()), a);
    // SAFETY: both pages are mapped read-write.
    unsafe {
        a.cast::<u8>().write(0x5a);
        a.wrapping_byte_add(PAGE).cast::<u8>().write(0xa5);
    }
    // The second number is no longer a physical page.
    assert_eq!(XMemFreePhysicalPages(1, pages[1..].as_ptr()), 1);
    // The first page is one this call could map; the second cannot be
    // served, so nothing is mapped and the call fails.
    assert!(XMemMapPhysicalPages(a, 2, pages.as_ptr()).is_null());
    assert_eq!(query(a).host.State, MEM_COMMIT);
    assert_eq!(query(a.wrapping_byte_add(PAGE)).host.State, MEM_COMMIT);
    // SAFETY: both pages are still the ones mapped above; a title reads
    // the buffer it kept after the failure.
    unsafe {
        assert_eq!(a.cast::<u8>().read(), 0x5a);
        assert_eq!(a.wrapping_byte_add(PAGE).cast::<u8>().read(), 0xa5);
    }
    assert_eq!(XMemMapPhysicalPages(a, 2, std::ptr::null()), a);
    assert_eq!(XMemFreePhysicalPages(1, pages[..1].as_ptr()), 1);
}

/// A GPU page-mapping copy (`map_alias`) whose source page is not mapped
/// physical memory fails without taking away what the destination showed:
/// the title keeps its pool page and reads it after the failure.
#[test]
fn a_failed_alias_leaves_the_destination_it_showed() {
    let mut pages = [0usize; 1];
    let mut n = 1;
    assert_eq!(XMemAllocatePhysicalPages(0, &mut n, pages.as_mut_ptr()), 1);
    let a = XMemVirtualAlloc(
        std::ptr::null_mut(),
        PAGE,
        MEM_RESERVE | PAGES_64K,
        0,
        PAGE_READWRITE,
    );
    let b = XMemVirtualAlloc(
        std::ptr::null_mut(),
        PAGE,
        MEM_RESERVE | PAGES_64K,
        0,
        PAGE_READWRITE,
    );
    // Reserved and never mapped: it shows no page at all.
    let empty = XMemVirtualAlloc(
        std::ptr::null_mut(),
        PAGE,
        MEM_RESERVE | PAGES_64K,
        0,
        PAGE_READWRITE,
    );
    assert!(!a.is_null() && !b.is_null() && !empty.is_null());
    assert_eq!(XMemMapPhysicalPages(a, 1, pages.as_ptr()), a);
    assert_eq!(XMemMapPhysicalPages(b, 1, pages.as_ptr()), b);
    // SAFETY: both pages are mapped read-write.
    unsafe {
        a.cast::<u8>().write(0x11);
        b.cast::<u8>().write(0x77);
    }
    // The source is not mapped physical memory: the copy cannot find it.
    assert!(!map_alias(b as u64, empty as u64, PAGE as u64));
    assert_eq!(query(b).host.State, MEM_COMMIT);
    // SAFETY: still the page mapped above.
    assert_eq!(unsafe { b.cast::<u8>().read() }, 0x77);
    assert_eq!(XMemMapPhysicalPages(a, 1, std::ptr::null()), a);
    assert_eq!(XMemMapPhysicalPages(b, 1, std::ptr::null()), b);
    assert_eq!(XMemFreePhysicalPages(1, pages.as_ptr()), 1);
}

/// An alias of a page over itself is the copy the GPU's page mapping makes
/// when the pool page and the target are the same page: it keeps the page
/// it showed, where the unmap used to take it away first.
#[test]
fn an_alias_of_a_page_over_itself_keeps_it() {
    let mut pages = [0usize; 1];
    let mut n = 1;
    assert_eq!(XMemAllocatePhysicalPages(0, &mut n, pages.as_mut_ptr()), 1);
    let a = XMemVirtualAlloc(
        std::ptr::null_mut(),
        PAGE,
        MEM_RESERVE | PAGES_64K,
        0,
        PAGE_READWRITE,
    );
    assert!(!a.is_null());
    assert_eq!(XMemMapPhysicalPages(a, 1, pages.as_ptr()), a);
    // SAFETY: mapped read-write.
    unsafe { a.cast::<u8>().write(0x5a) };
    assert!(map_alias(a as u64, a as u64, PAGE as u64));
    assert_eq!(query(a).host.State, MEM_COMMIT);
    // SAFETY: still mapped.
    assert_eq!(unsafe { a.cast::<u8>().read() }, 0x5a);
    assert_eq!(XMemMapPhysicalPages(a, 1, std::ptr::null()), a);
    assert_eq!(XMemFreePhysicalPages(1, pages.as_ptr()), 1);
}

/// An alias that overlaps its own source (a shift by a page) still uses
/// the pages shown before the call, even though the unmap took their
/// views away.
#[test]
fn an_alias_that_shifts_over_its_source_keeps_both_pages() {
    let mut pages = [0usize; 2];
    let mut n = 2;
    assert_eq!(XMemAllocatePhysicalPages(0, &mut n, pages.as_mut_ptr()), 1);
    let a = XMemVirtualAlloc(
        std::ptr::null_mut(),
        3 * PAGE,
        MEM_RESERVE | PAGES_64K,
        0,
        PAGE_READWRITE,
    );
    assert!(!a.is_null());
    assert_eq!(XMemMapPhysicalPages(a, 2, pages.as_ptr()), a);
    // SAFETY: mapped read-write.
    unsafe {
        a.cast::<u8>().write(0x11);
        a.wrapping_byte_add(PAGE).cast::<u8>().write(0x22);
    }
    // Pages 0 and 1, one page higher: page 1's source lies inside the
    // range the call replaces.
    assert!(map_alias(
        a.wrapping_byte_add(PAGE) as u64,
        a as u64,
        (2 * PAGE) as u64
    ));
    // SAFETY: mapped read-write.
    unsafe {
        assert_eq!(a.wrapping_byte_add(PAGE).cast::<u8>().read(), 0x11);
        assert_eq!(a.wrapping_byte_add(2 * PAGE).cast::<u8>().read(), 0x22);
    }
    assert_eq!(XMemMapPhysicalPages(a, 3, std::ptr::null()), a);
    assert_eq!(XMemFreePhysicalPages(2, pages.as_ptr()), 1);
}

/// A thread that reads a mapped page in place, as the GPU side reads a
/// texture, never meets the moment in which the runtime has taken the
/// page's view away to map it again: mapping the same pages at the same
/// address unmaps the view and maps a new one, and without the lock the
/// reader faults on a page "reserved, never committed" (the crashes of
/// runs 71 and 74).
#[test]
fn a_read_in_place_never_meets_the_gap_of_a_remapping() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let mut pages = [0usize; 3];
    let mut n = 3;
    assert_eq!(XMemAllocatePhysicalPages(0, &mut n, pages.as_mut_ptr()), 1);
    let a = XMemVirtualAlloc(
        std::ptr::null_mut(),
        3 * PAGE,
        MEM_RESERVE | PAGES_64K,
        0,
        PAGE_READWRITE,
    );
    assert!(!a.is_null());
    assert_eq!(XMemMapPhysicalPages(a, 3, pages.as_ptr()), a);
    // SAFETY: mapped read-write.
    unsafe {
        a.cast::<u8>().write(1);
        a.wrapping_byte_add(PAGE).cast::<u8>().write(1);
    }
    let first = a as usize;
    // The same pages at the same address are left alone
    // (`VICTORY_REMAP_SAME`), so the remappings below swap two pages,
    // which both begin with the byte the reader looks for.
    let (swapped, swapped_again) = ([pages[1], pages[0], pages[2]], [pages[0], pages[2], pages[1]]);
    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let reader = {
        let stop = stop.clone();
        std::thread::spawn(move || {
            let mut reads = 0u64;
            // (Once at least: the mapping thread may be done before this
            // one's first turn.)
            while reads == 0 || !stop.load(Ordering::Relaxed) {
                let _reading = victory_gpu::title_memory_reading();
                // SAFETY: the page is mapped whenever no change of
                // mapping is under way, and none is while `_reading`
                // is held.
                assert_eq!(unsafe { (first as *const u8).read_volatile() }, 1);
                reads += 1;
            }
            reads
        })
    };
    for _ in 0..2000 {
        // The view goes and comes back, with the same first byte.
        assert_eq!(XMemMapPhysicalPages(a, 3, swapped.as_ptr()), a);
        assert_eq!(XMemMapPhysicalPages(a, 3, swapped_again.as_ptr()), a);
    }
    stop.store(true, Ordering::Relaxed);
    assert!(reader.join().expect("the reader never faulted") > 0);
    assert_eq!(XMemMapPhysicalPages(a, 3, std::ptr::null()), a);
    assert_eq!(XMemFreePhysicalPages(3, pages.as_ptr()), 1);
}

/// `VICTORY_RANGE_LOCK`: a read in place of one view never waits for
/// the remapping of another, and a read of the view being remapped
/// never meets its gap.
#[test]
fn a_read_by_range_waits_only_for_a_remapping_that_meets_it() {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    // Runs in a child process of its own so parallel xmem tests that take
    // full-range `title_memory_remapping()` do not block `apart`.
    const CHILD: &str = "VICTORY_XMEM_RANGE_LOCK_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let exe = std::env::current_exe().unwrap();
        let out = std::process::Command::new(exe)
            .args([
                "--exact",
                "modules::xmem::tests::a_read_by_range_waits_only_for_a_remapping_that_meets_it",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "child failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        return;
    }
    victory_gpu::set_range_lock(true);
    let mut pages = [0usize; 6];
    let mut n = 6;
    assert_eq!(XMemAllocatePhysicalPages(0, &mut n, pages.as_mut_ptr()), 1);
    let a = XMemVirtualAlloc(std::ptr::null_mut(), 6 * PAGE, MEM_RESERVE | PAGES_64K, 0, PAGE_READWRITE);
    assert!(!a.is_null());
    let (x, y) = (a as usize, a as usize + 3 * PAGE);
    // Two views: one call each.
    assert_eq!(XMemMapPhysicalPages(x as *mut c_void, 3, pages.as_ptr()) as usize, x);
    assert_eq!(XMemMapPhysicalPages(y as *mut c_void, 3, pages[3..].as_ptr()) as usize, y);
    // SAFETY: both mapped read-write.
    unsafe {
        (x as *mut u8).write(1);
        ((y + PAGE + 5) as *mut u8).write(2);
    }
    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let refused = std::sync::Arc::new(AtomicU64::new(0));
    let apart = {
        let (stop, refused) = (stop.clone(), refused.clone());
        std::thread::spawn(move || {
            let mut reads = 0u64;
            while reads == 0 || !stop.load(Ordering::Relaxed) {
                let Some(_reading) = victory_gpu::title_memory_reading_of_now(x, 3 * PAGE) else {
                    refused.fetch_add(1, Ordering::Relaxed);
                    continue;
                };
                // SAFETY: the view is never changed.
                assert_eq!(unsafe { (x as *const u8).read_volatile() }, 1);
                reads += 1;
            }
            reads
        })
    };
    let meeting = {
        let stop = stop.clone();
        std::thread::spawn(move || {
            let mut reads = 0u64;
            while reads == 0 || !stop.load(Ordering::Relaxed) {
                let _reading = victory_gpu::title_memory_reading_of(y + PAGE + 5, 1);
                // SAFETY: mapped whenever no change of it is under way.
                assert_eq!(unsafe { ((y + PAGE + 5) as *const u8).read_volatile() }, 2);
                reads += 1;
            }
            reads
        })
    };
    for _ in 0..2000 {
        assert_eq!(XMemMapPhysicalPages(y as *mut c_void, 3, pages[3..].as_ptr()) as usize, y);
    }
    stop.store(true, Ordering::Relaxed);
    assert!(apart.join().expect("the reader apart never faulted") > 0);
    assert!(meeting.join().expect("the reader of the remapped view never faulted") > 0);
    assert_eq!(refused.load(Ordering::Relaxed), 0, "a read apart from the remapping had to wait");
    assert_eq!(XMemMapPhysicalPages(a, 6, std::ptr::null()), a);
    assert_eq!(XMemFreePhysicalPages(6, pages.as_ptr()), 1);
}

/// A title thread that reads and writes a page of a view while other
/// pages of the view are unmapped and mapped again, as the console lets
/// it: the page was never given up.
#[test]
fn a_title_thread_goes_on_using_the_rest_of_a_view() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let pages = allocate(4);
    for _ in 0..200 {
        // A new reservation each time: the pieces of a view cut up stay
        // cut up.
        let a = XMemVirtualAlloc(
            std::ptr::null_mut(),
            4 * PAGE,
            MEM_RESERVE | PAGES_64K,
            0,
            PAGE_READWRITE,
        );
        assert!(!a.is_null());
        assert_eq!(XMemMapPhysicalPages(a, 4, pages.as_ptr()), a);
        let (first, stop) = (a as usize, AtomicBool::new(false));
        // SAFETY: mapped read-write.
        unsafe { (first as *mut u64).write_volatile(0) };
        std::thread::scope(|s| {
            let title = s.spawn(|| {
                let mut n = 0u64;
                // SAFETY (the block): the first page is the title's all
                // the time; a fault would end the process.
                unsafe {
                    while !stop.load(Ordering::Relaxed) {
                        assert_eq!((first as *const u64).read_volatile(), n);
                        n += 1;
                        (first as *mut u64).write_volatile(n);
                    }
                }
                n
            });
            // SAFETY: as above.
            while !title.is_finished() && unsafe { (first as *const u64).read_volatile() } < 100 {}
            for page in [3, 2, 1] {
                let at = a.wrapping_byte_add(page * PAGE);
                assert_eq!(XMemMapPhysicalPages(at, 1, std::ptr::null()), at);
                assert_eq!(XMemMapPhysicalPages(at, 1, pages[page..].as_ptr()), at);
            }
            stop.store(true, Ordering::Relaxed);
            assert!(title.join().expect("the title's thread never faulted") > 0);
        });
        assert_eq!(XMemMapPhysicalPages(a, 4, std::ptr::null()), a);
    }
    assert_eq!(XMemFreePhysicalPages(4, pages.as_ptr()), 1);
}

/// Many pages in one call: mapped, moved over each other's addresses,
/// given twice in one list, copied by the GPU's mappings and unmapped.
#[test]
fn a_scatter_of_many_pages_is_what_one_after_the_other_is() {
    const N: usize = 200;
    let pages = allocate(N);
    let a = XMemVirtualAlloc(std::ptr::null_mut(), 2 * N * PAGE, MEM_RESERVE | PAGES_64K, 0, PAGE_READWRITE) as usize;
    let at = |k: usize| (a + k * PAGE) as *mut c_void;
    let first = |k: usize| at(k).cast::<u64>();
    for round in 0..4_usize {
        // Every address shows another page each round.
        let to: Vec<*mut c_void> = (0..N).map(|i| at((i + 7 * round) % N)).collect();
        assert_eq!(XMemMapPhysicalPagesScatter(to.as_ptr(), N, pages.as_ptr()), 1);
        for i in 0..N {
            // SAFETY: mapped read-write.
            unsafe {
                if round > 0 {
                    assert_eq!(first((i + 7 * round) % N).read(), (1000 * (round - 1) + i) as u64);
                }
                first((i + 7 * round) % N).write((1000 * round + i) as u64);
            }
        }
    }
    // The GPU's copies of the mappings, in ranges and one by one; a page
    // mapped from one the same call has mapped shows the same.
    let half = (N / 2 * PAGE) as u64;
    let (from, to) = (a as u64, at(N) as u64);
    assert!(map_aliases(&[(to, from, half), (to + half, to, half)]));
    for k in 0..N / 2 {
        // SAFETY: mapped read-write.
        unsafe {
            assert_eq!(first(N + k).read(), first(k).read());
            assert_eq!(first(N + N / 2 + k).read(), first(k).read());
            first(N + k).write(5);
            assert_eq!(first(k).read(), 5);
        }
    }
    // An address twice: the last one counts; page 0 unmaps.
    let to = [at(0), at(1), at(0), at(2), at(3), at(0)];
    let what = [pages[5], pages[6], 0, 0, pages[7], pages[8]];
    assert_eq!(XMemMapPhysicalPagesScatter(to.as_ptr(), 6, what.as_ptr()), 1);
    assert_eq!(query(at(2)).host.State, MEM_RESERVE);
    // SAFETY: mapped read-write; the same page at both.
    unsafe {
        first(0).write(77);
        assert_eq!(XMemMapPhysicalPagesScatter([at(2), at(4), at(6)].as_ptr(), 3, [pages[8]; 3].as_ptr()), 1);
        assert_eq!((first(2).read(), first(4).read(), first(6).read()), (77, 77, 77));
    }
    // A page the title does not own.
    assert_eq!(XMemMapPhysicalPagesScatter([at(0), at(1)].as_ptr(), 2, [pages[0], 1].as_ptr()), 0);
    // All gone, also parts of a larger view.
    assert_eq!(XMemMapPhysicalPages(at(0), 4, std::ptr::null()), at(0));
    // SAFETY: placeholders of ours, nothing mapped in them.
    unsafe { VirtualFree(at(0), 4 * PAGE, MEM_RELEASE | 1 /* MEM_COALESCE_PLACEHOLDERS */) };
    assert_eq!(XMemMapPhysicalPages(at(0), 4, pages.as_ptr()), at(0));
    assert!(map_aliases(&[(a as u64, 0, (2 * N * PAGE) as u64)]));
    assert!((0..2 * N).all(|k| query(at(k)).host.State == MEM_RESERVE));
    assert!(physical().views.range(a..a + 2 * N * PAGE).next().is_none());
    assert_eq!(XMemFreePhysicalPages(N, pages.as_ptr()), 1);
}

/// A GPU page-mapping copy of many ranges (the batched path of
/// `map_aliases`, taken with `VICTORY_MAP_THREADS` over 1) whose source
/// page is not mapped physical memory fails before it unmaps any of its
/// destinations, the group before that page's included: the title keeps
/// the buffer it showed, as after one copy alone
/// (`a_failed_alias_leaves_the_destination_it_showed`).
#[test]
fn a_batched_copy_with_an_unknown_source_leaves_every_destination_it_showed() {
    let physical_pages = allocate(4);
    let reserve = |n: usize| {
        XMemVirtualAlloc(
            std::ptr::null_mut(),
            n * PAGE,
            MEM_RESERVE | PAGES_64K,
            0,
            PAGE_READWRITE,
        )
    };
    // The pool page the copy would show, three destination pages of its
    // own, and a reservation no page was ever mapped at.
    let (pool, heap, empty) = (reserve(1), reserve(3), reserve(1));
    assert!(!pool.is_null() && !heap.is_null() && !empty.is_null());
    assert_eq!(XMemMapPhysicalPages(pool, 1, physical_pages[..1].as_ptr()), pool);
    assert_eq!(XMemMapPhysicalPages(heap, 3, physical_pages[1..].as_ptr()), heap);
    let at = |k: usize| heap.wrapping_byte_add(k * PAGE);
    // SAFETY: mapped read-write.
    unsafe {
        pool.cast::<u8>().write(0x5a);
        at(0).cast::<u8>().write(0x11);
        at(1).cast::<u8>().write(0x22);
        at(2).cast::<u8>().write(0x33);
    }
    // The pages of the batched path, in order: the second is mapped from
    // the first (a group would take away the page it is mapped from, so
    // the two are changed in two groups), the third's source is not
    // mapped physical memory.
    let pages = [
        (heap as usize, Some(pool as usize)),
        (at(1) as usize, Some(heap as usize)),
        (at(2) as usize, Some(empty as usize)),
    ];
    assert!(!map_aliases_by_page(&pages));
    // Neither the group before the source the copy cannot serve nor its
    // own page was unmapped: every destination still holds exactly the
    // bytes it showed.
    for k in 0..3 {
        assert_eq!(query(at(k)).host.State, MEM_COMMIT);
        // SAFETY: still mapped, as after a copy that failed.
        assert_eq!(unsafe { at(k).cast::<u8>().read() }, [0x11, 0x22, 0x33][k]);
    }
    assert_eq!(XMemMapPhysicalPages(heap, 3, std::ptr::null()), heap);
    assert_eq!(XMemMapPhysicalPages(pool, 1, std::ptr::null()), pool);
    assert_eq!(XMemFreePhysicalPages(4, physical_pages.as_ptr()), 1);
}

/// Pages keep what they hold however often they are mapped, moved and
/// unmapped without a commit or a split of their own.
#[test]
fn pages_mapped_again_hold_what_they_held() {
    let pages = allocate(3);
    let a = XMemVirtualAlloc(std::ptr::null_mut(), 8 * PAGE, MEM_RESERVE | PAGES_64K, 0, PAGE_READWRITE);
    assert!(!a.is_null());
    let at = |k: usize| a.wrapping_byte_add(k * PAGE);
    for round in 0..6_usize {
        for (k, page) in pages.iter().enumerate() {
            let to = at((round + 2 * k) % 8);
            assert_eq!(XMemMapPhysicalPages(to, 1, page), to);
            let first = to.cast::<u64>();
            // SAFETY: mapped read-write; the far end of the page too.
            unsafe {
                if round > 0 {
                    assert_eq!(first.read(), (round * 16 + k - 16) as u64);
                    assert_eq!(first.add(PAGE / 8 - 1).read(), k as u64);
                }
                first.write((round * 16 + k) as u64);
                first.add(PAGE / 8 - 1).write(k as u64);
            }
        }
        for k in 0..pages.len() {
            let to = at((round + 2 * k) % 8);
            assert_eq!(XMemMapPhysicalPages(to, 1, std::ptr::null()), to);
            assert_eq!(query(to).host.State, MEM_RESERVE);
        }
        // The title joins what it unmapped: the next view splits it anew.
        if round == 3 {
            // SAFETY: placeholders of ours, nothing mapped in them.
            unsafe {
                VirtualFree(a, 8 * PAGE, MEM_RELEASE | 1 /* MEM_COALESCE_PLACEHOLDERS */)
            };
        }
    }
    assert_eq!(XMemFreePhysicalPages(3, pages.as_ptr()), 1);
}

#[test]
fn mapping_no_pages_changes_nothing() {
    let pages = allocate(2);
    let a = XMemVirtualAlloc(
        std::ptr::null_mut(),
        2 * PAGE,
        MEM_RESERVE | PAGES_64K,
        0,
        PAGE_READWRITE,
    );
    assert!(!a.is_null());
    assert_eq!(XMemMapPhysicalPages(a, 2, pages.as_ptr()), a);
    // SAFETY: both pages are mapped read-write.
    unsafe { a.cast::<u8>().write(5) };
    let second = a.wrapping_byte_add(PAGE);

    // A count of 0 at the start of a view, inside it and past it: with
    // pages, without (an unmap), and as the GPU's page-mapping copy.
    for at in [a, second, a.wrapping_byte_add(2 * PAGE)] {
        assert_eq!(XMemMapPhysicalPages(at, 0, pages.as_ptr()), at);
        assert_eq!(XMemMapPhysicalPages(at, 0, std::ptr::null()), at);
        assert!(map_alias(at as u64, a as u64, 0));
        assert!(map_alias(at as u64, 0, 0));
    }

    // The view is still the one view it was.
    let view = physical().views.get(&(a as usize)).map(|v| v.0);
    assert_eq!(view, Some(2 * PAGE));
    assert_eq!(query(a).host.State, MEM_COMMIT);
    assert_eq!(query(second).host.State, MEM_COMMIT);
    // SAFETY: still mapped.
    assert_eq!(unsafe { a.cast::<u8>().read() }, 5);

    // A count of 1 still unmaps that page alone.
    assert_eq!(XMemMapPhysicalPages(second, 1, std::ptr::null()), second);
    assert_eq!(query(second).host.State, MEM_RESERVE);
    assert_eq!(query(a).host.State, MEM_COMMIT);
    assert_eq!(XMemMapPhysicalPages(a, 1, std::ptr::null()), a);
    assert_eq!(XMemFreePhysicalPages(2, pages.as_ptr()), 1);
}

/// What a title that maps and unmaps pages all the time costs the
/// workers that write others: 24 threads look pages up, fill one and
/// tell of it, as a request does, while one maps.
/// `cargo test --release -p victory-hle --lib map_bench -- --ignored --nocapture`
#[test]
#[ignore = "a benchmark"]
fn map_bench() {
    use std::sync::atomic::AtomicU64;
    use std::time::{Duration, Instant};
    let pages = allocate(1024);
    let a = XMemVirtualAlloc(std::ptr::null_mut(), 1024 * PAGE, MEM_RESERVE | PAGES_64K, 0, PAGE_READWRITE) as usize;
    for mapping in [false, true] {
        let (done, waited, worst, maps) =
            (AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0));
        let until = Instant::now() + Duration::from_secs(3);
        std::thread::scope(|s| {
            if mapping {
                s.spawn(|| {
                    let at: Vec<*mut c_void> = (0..256).map(|i| (a + i * PAGE) as *mut c_void).collect();
                    while Instant::now() < until {
                        assert_eq!(XMemMapPhysicalPagesScatter(at.as_ptr(), 256, pages.as_ptr()), 1);
                        assert_eq!(XMemMapPhysicalPagesScatter(at.as_ptr(), 256, std::ptr::null()), 1);
                        maps.fetch_add(512, Ordering::Relaxed);
                    }
                });
            }
            for t in 0..24 {
                let (pages, done, waited, worst) = (&pages, &done, &waited, &worst);
                s.spawn(move || {
                    let mut i = 256 + t * 16;
                    while Instant::now() < until {
                        let page = &pages[i..=i];
                        i = if i == 256 + t * 16 + 15 { 256 + t * 16 } else { i + 1 };
                        let began = Instant::now();
                        assert!(pages_known(page, 0, PAGE));
                        let mut window = page_window(page, 0, PAGE).unwrap();
                        let looked = began.elapsed();
                        window.bytes().fill(t as u8);
                        let began = Instant::now();
                        pages_written(page, 0, PAGE);
                        let took = (looked + began.elapsed()).as_nanos() as u64;
                        waited.fetch_add(took, Ordering::Relaxed);
                        worst.fetch_max(took, Ordering::Relaxed);
                        done.fetch_add(1, Ordering::Relaxed);
                    }
                });
            }
        });
        let n = done.load(Ordering::Relaxed).max(1);
        println!(
            "mapping {mapping}: {:.0} requests/s, {:.1} us of each on lookups and notices (worst {:.1} ms); {:.0} maps/s",
            n as f64 / 3.0,
            waited.load(Ordering::Relaxed) as f64 / n as f64 / 1e3,
            worst.load(Ordering::Relaxed) as f64 / 1e6,
            maps.load(Ordering::Relaxed) as f64 / 3.0
        );
    }
    assert_eq!(XMemFreePhysicalPages(1024, pages.as_ptr()), 1);
}

/// `n` pages of one new allocation.
fn allocate(n: usize) -> Vec<usize> {
    let (mut pages, mut given) = (vec![0; n], n);
    assert_eq!(
        XMemAllocatePhysicalPages(0, &mut given, pages.as_mut_ptr()),
        1
    );
    assert_eq!(given, n);
    pages
}

/// The bytes of one page, through a view of our own.
fn page_bytes(page: usize) -> Vec<u8> {
    let slice = page_table().pages.get(&page).cloned().expect("known page");
    View::map(&slice, 1).expect("mapped").bytes().to_vec()
}

/// The protection of the memory at `at`, as Windows says.
fn protection(at: *mut c_void) -> u32 {
    use windows_sys::Win32::System::Memory::VirtualQuery;
    // SAFETY: plain data filled in by the query.
    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: a valid out pointer of the right size.
    assert!(unsafe { VirtualQuery(at, &mut info, size_of_val(&info)) } != 0);
    info.Protect
}

/// Mapping the pages a view shows already, at its address, is left
/// alone (a protection set on the view survives, which a new view would
/// not); other pages, or a page moved, are mapped as before.
#[test]
fn a_mapping_of_the_same_pages_is_left_alone() {
    use windows_sys::Win32::System::Memory::{PAGE_READONLY, VirtualProtect};
    let pages = allocate(3);
    let a = XMemVirtualAlloc(std::ptr::null_mut(), 3 * PAGE, MEM_RESERVE | PAGES_64K, 0, PAGE_READWRITE);
    assert!(!a.is_null());
    let saved = REMAP_SAVED[0].load(Ordering::Relaxed);
    assert_eq!(XMemMapPhysicalPages(a, 2, pages.as_ptr()), a);
    assert!(REMAP_SAVED[0].load(Ordering::Relaxed) >= saved, "a first mapping is a mapping");
    let mut old = 0;
    // SAFETY: the view we just mapped.
    assert!(unsafe { VirtualProtect(a, 2 * PAGE, PAGE_READONLY, &mut old) } != 0);
    // The same call again: nothing happens, the guard stays.
    assert_eq!(XMemMapPhysicalPages(a, 2, pages.as_ptr()), a);
    assert_eq!(protection(a), PAGE_READONLY);
    assert!(REMAP_SAVED[0].load(Ordering::Relaxed) > saved, "and was counted");
    // The same page at the same address, as a scatter and as a page mapping copy.
    assert_eq!(XMemMapPhysicalPagesScatter([a].as_ptr(), 1, pages.as_ptr()), 1);
    assert_eq!(protection(a), PAGE_READONLY);
    let b = XMemVirtualAlloc(std::ptr::null_mut(), 3 * PAGE, MEM_RESERVE | PAGES_64K, 0, PAGE_READWRITE);
    assert!(map_alias(b as u64, a as u64, 2 * PAGE as u64));
    // SAFETY: the views just mapped, a page each.
    assert!(unsafe { VirtualProtect(b, PAGE, PAGE_READONLY, &mut old) } != 0);
    assert!(map_alias(b as u64, a as u64, 2 * PAGE as u64));
    assert_eq!(protection(b), PAGE_READONLY);
    // Other pages at the address: mapped anew, read-write again.
    assert_eq!(XMemMapPhysicalPages(a, 2, pages[1..].as_ptr()), a);
    assert_eq!(protection(a), PAGE_READWRITE);
    // One page of the call differs: the whole call maps.
    // SAFETY: mapped.
    assert!(unsafe { VirtualProtect(b, PAGE, PAGE_READONLY, &mut old) } != 0);
    assert_eq!(XMemMapPhysicalPages(b, 2, [pages[0], pages[2]].as_ptr()), b);
    assert_eq!(protection(b), PAGE_READWRITE);
    // SAFETY: mapped.
    assert_eq!(unsafe { b.wrapping_byte_add(PAGE).cast::<u8>().read() }, page_bytes(pages[2])[0]);
    // A page that is not known is no mapping to leave alone.
    assert!(XMemMapPhysicalPages(b, 1, [usize::MAX].as_ptr()).is_null());
    for at in [a, b] {
        assert_eq!(XMemMapPhysicalPages(at, 3, std::ptr::null()), at);
    }
    assert_eq!(XMemFreePhysicalPages(3, pages.as_ptr()), 1);
}

#[test]
fn runs_group_consecutive_pages_of_one_allocation() {
    let (a, b) = (allocate(3), allocate(1));
    let lengths = |pages: &[usize], offset, len| {
        runs(pages, offset, len).map(|r| r.iter().map(|&(_, n)| n).collect::<Vec<_>>())
    };
    assert_eq!(lengths(&a, 0, 3 * PAGE), Some(vec![3]));
    // Only the pages the bytes reach.
    assert_eq!(lengths(&a, PAGE + 5, 10), Some(vec![1]));
    assert_eq!(lengths(&a, PAGE - 1, 2), Some(vec![2]));
    assert_eq!(lengths(&a, 0, 0), Some(vec![]));
    // Out of order, or across allocations: one run each.
    assert_eq!(
        lengths(&[a[0], a[2], a[1]], 0, 3 * PAGE),
        Some(vec![1, 1, 1])
    );
    assert_eq!(lengths(&[a[1], a[2], b[0]], 0, 3 * PAGE), Some(vec![2, 1]));
    // A slice that follows on in another section starts a run.
    assert_eq!(lengths(&[b[0], a[1]], 0, 2 * PAGE), Some(vec![1, 1]));
    // Too few pages for the bytes, or an unknown one.
    assert_eq!(lengths(&a, 0, 3 * PAGE + 1), None);
    assert_eq!(lengths(&[a[0], 0x10], 0, 2 * PAGE), None);
    assert_eq!(lengths(&a, usize::MAX, 2), None);
    assert_eq!(XMemFreePhysicalPages(3, a.as_ptr()), 1);
    assert_eq!(XMemFreePhysicalPages(1, b.as_ptr()), 1);
}

#[test]
fn writes_cross_runs_and_allocations() {
    let (a, b) = (allocate(2), allocate(1));
    let pages = [a[0], a[1], b[0]];
    let data: Vec<u8> = (0..2 * PAGE + 64).map(|i| (i * 7 % 251) as u8).collect();
    let offset = PAGE - 32;
    // Past the third page: the second run is too short.
    assert!(!write_physical(&pages, offset, &data));
    assert!(write_physical(&pages, offset, &data[..2 * PAGE]));
    let seen: Vec<u8> = pages.iter().flat_map(|&p| page_bytes(p)).collect();
    assert!(seen[..offset].iter().all(|&b| b == 0), "before the offset");
    assert_eq!(seen[offset..offset + 2 * PAGE], data[..2 * PAGE]);
    assert!(seen[offset + 2 * PAGE..].iter().all(|&b| b == 0), "after");
    assert!(
        !write_physical(&[a[0], 0x10], 0, &data[..PAGE + 1]),
        "unknown page"
    );
    assert_eq!(XMemFreePhysicalPages(2, a.as_ptr()), 1);
    assert_eq!(XMemFreePhysicalPages(1, b.as_ptr()), 1);
}

/// Pages say where the title has them mapped, byte for byte (after
/// fork PR #571's test; its runs are whole pages).
#[test]
fn pages_say_where_they_are_mapped() {
    let pages = allocate(3);
    let reserve = |n: usize| {
        let at = XMemVirtualAlloc(std::ptr::null_mut(), n * PAGE, MEM_RESERVE | PAGES_64K, 0, PAGE_READWRITE);
        assert!(!at.is_null());
        at
    };
    // `b` keeps a page unmapped at either end, so that no run at `b`
    // ever touches one at `a`, wherever the host puts the two.
    let (a, b) = (reserve(3), reserve(4));
    assert!(shown_at(&pages, 0, 3 * PAGE).is_empty(), "mapped nowhere");
    // All three at `a`; the last two at `b`, from its second page on.
    assert_eq!(XMemMapPhysicalPages(a, 3, pages.as_ptr()), a);
    let second = b.wrapping_byte_add(PAGE);
    assert_eq!(XMemMapPhysicalPages(second, 2, pages[1..].as_ptr()), second);
    let (a, second) = (a as usize, second as usize);
    let sorted = |mut runs: Vec<(usize, usize)>| {
        runs.sort_unstable();
        runs
    };
    assert_eq!(shown_at(&pages, 0, PAGE), vec![(a, PAGE)]);
    // A request for part of a page names those bytes alone.
    assert_eq!(shown_at(&pages, 0x4000, 0x3000), vec![(a + 0x4000, 0x3000)]);
    // Across two pages, shown at two addresses each: one run at each.
    assert_eq!(
        shown_at(&pages, PAGE + 1, PAGE),
        sorted(vec![(a + PAGE + 1, PAGE), (second + 1, PAGE)])
    );
    // A page unmapped in the middle of a view: the rest still shows.
    let middle = (a + PAGE) as *mut c_void;
    assert_eq!(XMemMapPhysicalPages(middle, 1, std::ptr::null()), middle);
    assert_eq!(
        shown_at(&pages, 0, 3 * PAGE),
        sorted(vec![(a, PAGE), (a + 2 * PAGE, PAGE), (second, 2 * PAGE)])
    );
    // Too few pages for the bytes: nothing (the write fails too).
    assert!(shown_at(&pages, 0, 3 * PAGE + 1).is_empty());
    for (at, n) in [(a, 3), (second, 2)] {
        let at = at as *mut c_void;
        assert_eq!(XMemMapPhysicalPages(at, n, std::ptr::null()), at);
    }
    assert!(shown_at(&pages, 0, 3 * PAGE).is_empty());
    assert_eq!(XMemFreePhysicalPages(3, pages.as_ptr()), 1);
}

#[test]
fn mapping_is_busy_from_a_quarter_of_the_time_to_a_twentieth() {
    let ms = std::time::Duration::from_millis;
    assert!(!busy_after(false, ms(60), ms(250)) && busy_after(false, ms(70), ms(250)));
    assert!(busy_after(true, ms(15), ms(250)) && !busy_after(true, ms(12), ms(250)));
    // A window without a call, then one short one.
    assert!(!busy_after(true, ms(5), ms(4000)));
}

#[test]
fn page_windows_cover_one_run_in_place() {
    let (a, b) = (allocate(3), allocate(1));
    let mut window = page_window(&a, PAGE + 3, PAGE).expect("one run");
    assert_eq!(window.bytes().len(), PAGE);
    window.bytes().fill(0x5a);
    drop(window);
    let (second, third) = (page_bytes(a[1]), page_bytes(a[2]));
    assert!(second[..3].iter().all(|&b| b == 0));
    assert!(second[3..].iter().all(|&b| b == 0x5a));
    assert!(third[..3].iter().all(|&b| b == 0x5a));
    assert!(third[3..].iter().all(|&b| b == 0));
    // Several runs, or an unknown page: no window.
    assert!(page_window(&[a[0], b[0]], 0, PAGE + 1).is_none());
    assert!(page_window(&[a[1], a[0]], 0, PAGE + 1).is_none());
    assert!(page_window(&[0x10], 0, 1).is_none());
    // One page of several is still one run.
    assert!(page_window(&[a[0], b[0]], 0, PAGE).is_some());
    assert_eq!(XMemFreePhysicalPages(3, a.as_ptr()), 1);
    assert_eq!(XMemFreePhysicalPages(1, b.as_ptr()), 1);
}

#[test]
fn gpu_protection_page_alignment() {
    assert_eq!(page_aligned_range(0, 0x1000), None);
    assert_eq!(page_aligned_range(0x1_0000, 0), None);
    assert_eq!(page_aligned_range(0x1_0000, 0x1000), Some((0x1_0000, 0x1000)));
    // Sub-page offset expands to the whole 4 KiB page.
    assert_eq!(page_aligned_range(0x1_0123, 1), Some((0x1_0000, 0x1000)));
    // Span crossing a 4 KiB boundary covers both pages.
    assert_eq!(page_aligned_range(0x1_0f00, 0x200), Some((0x1_0000, 0x2000)));
    // Overflow returns None instead of wrapping.
    assert_eq!(page_aligned_range(usize::MAX - 0x10, 0x100), None);
}

#[test]
fn gpu_protection_clears_ro_on_rw_or_plain_protect() {
    assert_eq!(classify_gpu_protection(PAGE_READWRITE | PAGE_GRAPHICS_READONLY), GpuProtection::ReadOnly);
    assert_eq!(classify_gpu_protection(PAGE_READWRITE | PAGE_GRAPHICS_EXECUTE_READ), GpuProtection::ReadOnly);
    assert_eq!(classify_gpu_protection(PAGE_READWRITE | PAGE_GRAPHICS_READWRITE), GpuProtection::Clear);
    assert_eq!(classify_gpu_protection(PAGE_READWRITE | PAGE_GRAPHICS_EXECUTE_READWRITE), GpuProtection::Clear);
    // Mixed RO + RW bits must conservatively clear RO.
    assert_eq!(
        classify_gpu_protection(PAGE_READWRITE | PAGE_GRAPHICS_READONLY | PAGE_GRAPHICS_READWRITE),
        GpuProtection::Clear
    );
    // Plain CPU protection (no PAGE_GRAPHICS_* bits) conservatively clears RO.
    assert_eq!(classify_gpu_protection(PAGE_READWRITE), GpuProtection::Clear);
    // Placeholder reservation (PAGE_NOACCESS | PAGE_GRAPHICS_NOACCESS) neither marks RO nor clears.
    assert_eq!(classify_gpu_protection(PAGE_NOACCESS | PAGE_GRAPHICS_NOACCESS), GpuProtection::Keep);
}
