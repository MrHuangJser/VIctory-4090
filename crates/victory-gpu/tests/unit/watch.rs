use super::*;
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree,
};
const MEM_WRITE_WATCH: u32 = 0x20_0000;

#[test]
fn written_pages_are_reported_to_every_asker() {
    let _one = crate::watch::one_view_test();
    // SAFETY: a fresh write-watched allocation, freed at the end.
    let p = unsafe {
        VirtualAlloc(
            std::ptr::null(),
            4 * PAGE,
            MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH,
            PAGE_READWRITE,
        )
    } as usize;
    assert_ne!(p, 0);
    let (start, end) = (p, p + 4 * PAGE);
    // The journal may hold pages of another test's memory that was here.
    let (none, before) = writes(start, end, false).expect("watched");
    assert!(before.iter().all(|&(_, w)| w < none), "{before:?}");
    // SAFETY: committed pages of ours.
    unsafe { ((p + PAGE + 8) as *mut u8).write(1) };
    let (now, after) = writes(start, end, false).expect("watched");
    let new = |w: Vec<(usize, u64)>| w.into_iter().filter(|w| w.1 > none).collect::<Vec<_>>();
    assert_eq!(new(after), [(p / PAGE + 1, now)]);
    // Another asker after the kernel's bit was cleared still sees it.
    let (later, again) = writes(p + PAGE, p + 2 * PAGE, false).expect("watched");
    assert!(later > now);
    assert_eq!(new(again), [(p / PAGE + 1, now)]);
    assert_eq!(writes_since(start, end, false, none).map(|(_, changed)| changed), Some(true));
    assert_eq!(writes_since(start, end, false, now).map(|(_, changed)| changed), Some(false));
    assert_eq!(writes_since(start, p + PAGE, false, none).map(|(_, changed)| changed), Some(false));
    // The summary can be the first observer too, without losing writes
    // that a later list of individual pages still needs.
    unsafe { ((p + 2 * PAGE + 8) as *mut u8).write(2) };
    let (summary, changed) = writes_since(start, end, false, later).expect("watched");
    assert!(changed);
    let (_, after_summary) = writes(start, end, false).expect("watched");
    assert_eq!(after_summary.into_iter().filter(|&(_, w)| w > later).collect::<Vec<_>>(), [(p / PAGE + 2, summary)]);
    let mut plain = vec![0u8; PAGE];
    assert!(
        writes(
            plain.as_mut_ptr() as usize,
            plain.as_ptr() as usize + PAGE,
            true
        )
        .is_none()
    );
    title_memory_freed(p, 4 * PAGE);
    // SAFETY: our allocation.
    unsafe { VirtualFree(p as *mut _, 0, MEM_RELEASE) };
}

/// A kernel read into a guarded view block fails; opened first, it
/// lands and the block counts as written.
#[test]
fn kernel_reads_into_guarded_blocks_after_opening() {
    let _one = crate::watch::one_view_test();
    use std::io::{Read, Seek, Write};
    use windows_sys::Win32::System::Memory::{
        CreateFileMappingW, FILE_MAP_WRITE, MapViewOfFile, UnmapViewOfFile,
    };
    // SAFETY: a pagefile section of two blocks, mapped read-write.
    let view = unsafe {
        let section = CreateFileMappingW(
            -1isize as _,
            std::ptr::null(),
            PAGE_READWRITE,
            0,
            (2 * BLOCK) as u32,
            std::ptr::null(),
        );
        assert!(!section.is_null());
        MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, 2 * BLOCK).Value as usize
    };
    assert_ne!(view, 0);
    assert!(guard(view, view + 2 * BLOCK).is_some()); // now read-only
    let mut file = tempfile::tempfile().unwrap();
    file.write_all(b"from the disk").unwrap();
    // `ReadFile` inside: the kernel writes the view.
    let read = |file: &mut std::fs::File| {
        file.rewind().unwrap();
        // SAFETY: 13 bytes of our view, nothing else refers to them.
        let into = unsafe { std::slice::from_raw_parts_mut((view + 100) as *mut u8, 13) };
        file.read(into).is_ok_and(|n| n == 13)
    };
    assert!(
        !read(&mut file),
        "the kernel does not fault into our handler"
    );
    writing(view + 100, 13);
    assert!(read(&mut file));
    // SAFETY: the bytes just read.
    let landed = unsafe { std::slice::from_raw_parts((view + 100) as *const u8, 13) };
    assert_eq!(landed, b"from the disk");
    assert_eq!(
        guard(view, view + 2 * BLOCK),
        Some((view / PAGE..view / PAGE + 1).collect())
    );
    // Before the view goes, as the runtime does: the address may be
    // another test's the moment it is free.
    title_memory_unmapping(view, 2 * BLOCK);
    // SAFETY: our view.
    unsafe {
        UnmapViewOfFile(
            windows_sys::Win32::System::Memory::MEMORY_MAPPED_VIEW_ADDRESS {
                Value: view as *mut _,
            },
        )
    };
}

/// A placeholder of `blocks` blocks, each its own.
fn placeholder(blocks: usize) -> usize {
    use windows_sys::Win32::System::Memory::{
        MEM_PRESERVE_PLACEHOLDER, MEM_RESERVE_PLACEHOLDER, PAGE_NOACCESS, VirtualAlloc2,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: a fresh placeholder, split.
    unsafe {
        let p = VirtualAlloc2(
            GetCurrentProcess(),
            std::ptr::null(),
            blocks * BLOCK,
            MEM_RESERVE | MEM_RESERVE_PLACEHOLDER,
            PAGE_NOACCESS,
            std::ptr::null_mut(),
            0,
        ) as usize;
        assert_ne!(p, 0);
        for block in 0..blocks - 1 {
            assert_ne!(
                VirtualFree((p + block * BLOCK) as *mut _, BLOCK, MEM_RELEASE | MEM_PRESERVE_PLACEHOLDER),
                0
            );
        }
        p
    }
}

/// Private memory of `protect` in place of the placeholder of one block.
fn private_at(at: usize, protect: u32) {
    use windows_sys::Win32::System::Memory::{MEM_REPLACE_PLACEHOLDER, VirtualAlloc2};
    // SAFETY: our placeholder.
    let got = unsafe {
        VirtualAlloc2(
            windows_sys::Win32::System::Threading::GetCurrentProcess(),
            at as *const _,
            BLOCK,
            MEM_RESERVE | MEM_COMMIT | MEM_REPLACE_PLACEHOLDER,
            protect,
            std::ptr::null_mut(),
            0,
        )
    };
    assert_eq!(got as usize, at);
}

fn protection(at: usize) -> u32 {
    use windows_sys::Win32::System::Memory::{MEMORY_BASIC_INFORMATION, VirtualQuery};
    // SAFETY: plain data the query fills in.
    unsafe {
        let mut info: MEMORY_BASIC_INFORMATION = std::mem::zeroed();
        VirtualQuery(at as *const _, &mut info, size_of_val(&info));
        info.Protect
    }
}

/// A refresh between the opening of a kernel read's destination and the
/// read itself leaves it open: the read lands, and is seen.
#[test]
fn a_refresh_leaves_open_what_the_kernel_is_writing() {
    let _one = crate::watch::one_view_test();
    use std::io::{Read, Seek, Write};
    use windows_sys::Win32::System::Memory::{CreateFileMappingW, FILE_MAP_WRITE, MapViewOfFile, UnmapViewOfFile};
    // SAFETY: a pagefile section of two blocks, mapped read-write.
    let view = unsafe {
        let section = CreateFileMappingW(
            -1isize as _,
            std::ptr::null(),
            PAGE_READWRITE,
            0,
            (2 * BLOCK) as u32,
            std::ptr::null(),
        );
        assert!(!section.is_null());
        MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, 2 * BLOCK)
    };
    let at = view.Value as usize;
    assert_ne!(at, 0);
    let pages = |block: usize| at / PAGE + block..at / PAGE + block + 1;
    assert!(writes(at, at + 2 * BLOCK, true).is_some());
    assert!(published(at, at + 2 * BLOCK));
    let mut file = tempfile::tempfile().unwrap();
    file.write_all(b"from the disk").unwrap();
    file.rewind().unwrap();
    let writing = kernel_writing(at + 100, 13);
    // The refresh: the block being written is new to it every time, and
    // stays open; the other is as it was.
    for _ in 0..2 {
        assert_eq!(guard(at, at + 2 * BLOCK), Some(pages(0).collect()));
        let (now, found) = writes(at, at + BLOCK, true).expect("a view");
        assert!(found.contains(&(at / PAGE, now)));
        assert!(writable(at) && !writable(at + BLOCK));
        assert!(!published(at, at + BLOCK));
    }
    // SAFETY: 13 bytes of our view, nothing else refers to them.
    let into = unsafe { std::slice::from_raw_parts_mut((at + 100) as *mut u8, 13) };
    assert_eq!(file.read(into).expect("the kernel's write lands"), 13);
    assert_eq!(into, b"from the disk");
    drop(writing);
    // Seen by the next refresh, and guarded again.
    assert_eq!(guard(at, at + 2 * BLOCK), Some(pages(0).collect()));
    assert!(!writable(at));
    assert_eq!(guard(at, at + 2 * BLOCK), Some(Vec::new()));
    title_memory_unmapping(at, 2 * BLOCK);
    // SAFETY: our view.
    unsafe { UnmapViewOfFile(view) };
}

/// A hole the kernel is to write is no known hole meanwhile, nor is one
/// the runtime has begun to change; after that it is again.
#[test]
fn what_is_left_alone_is_no_known_hole() {
    let _one = crate::watch::one_view_test();
    let p = placeholder(3);
    let known = |block: usize| published(p + block * BLOCK, p + (block + 1) * BLOCK);
    let ask = || writes(p, p + 3 * BLOCK, true).expect("as a view");
    ask();
    assert!((0..3).all(known));
    let writing = kernel_writing(p + BLOCK + 5, 100);
    for _ in 0..2 {
        assert!(known(0) && !known(1) && known(2));
        let (now, written) = ask();
        assert!(written.contains(&(p / PAGE + 1, now)));
        assert!(written.iter().all(|w| w.0 == p / PAGE + 1 || w.1 < now));
    }
    assert!(!guard_lock(guard_shard(p / BLOCK + 1)).held.contains(p / BLOCK + 1));
    drop(writing);
    ask();
    assert!((0..3).all(known));
    {
        let _changing = title_memory_remapping();
        title_memory_unmapping(p, BLOCK);
        ask();
        assert!(!known(0) && !guard_lock(guard_shard(p / BLOCK)).held.contains(p / BLOCK));
    }
    ask();
    assert!((0..3).all(known));
    title_memory_freed(p, BLOCK);
    assert!(!known(0) && !guard_lock(guard_shard(p / BLOCK)).held.contains(p / BLOCK));
    title_memory_unmapping(p, 3 * BLOCK);
    // SAFETY: our placeholders.
    unsafe {
        for block in 0..3 {
            VirtualFree((p + block * BLOCK) as *mut _, 0, MEM_RELEASE);
        }
    }
}

/// A refresh during a change of mapping guards nothing the runtime has
/// begun to unmap: no note of it stays behind.
#[test]
fn nothing_is_guarded_between_our_forgetting_it_and_its_unmapping() {
    let _one = crate::watch::one_view_test();
    use windows_sys::Win32::System::Memory::{CreateFileMappingW, FILE_MAP_WRITE, MapViewOfFile, UnmapViewOfFile};
    // SAFETY: a pagefile section of a block, mapped read-write.
    let view = unsafe {
        let section =
            CreateFileMappingW(-1isize as _, std::ptr::null(), PAGE_READWRITE, 0, BLOCK as u32, std::ptr::null());
        assert!(!section.is_null());
        MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, BLOCK)
    };
    let at = view.Value as usize;
    assert_ne!(at, 0);
    assert!(writes(at, at + BLOCK, true).is_some());
    let changing = title_memory_remapping();
    title_memory_unmapping(at, BLOCK);
    assert!(writes(at, at + BLOCK, true).is_some());
    {
        let g = guard_lock(guard_shard(at / BLOCK));
        assert!(!g.protected.contains(at / BLOCK) && !g.clean.contains(at / BLOCK));
    }
    assert!(!published(at, at + BLOCK));
    title_memory_unmapping(at, BLOCK);
    // SAFETY: our view.
    unsafe { UnmapViewOfFile(view) };
    drop(changing);
    assert!(!block_left_alone(at / BLOCK));
}

/// Memory at an address where blocks were guarded or absent is not
/// taken for them: code stays code, private memory is not guarded.
#[test]
fn other_memory_at_a_guarded_address_keeps_its_protection() {
    let _one = crate::watch::one_view_test();
    use windows_sys::Win32::System::Memory::{
        CreateFileMappingW, MEM_PRESERVE_PLACEHOLDER, MEM_REPLACE_PLACEHOLDER, MapViewOfFile3, PAGE_EXECUTE_READ,
        PAGE_EXECUTE_READWRITE, UnmapViewOfFile2,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let p = placeholder(3);
    // SAFETY: a section's block in place of the first placeholder.
    let view = unsafe {
        let section =
            CreateFileMappingW(-1isize as _, std::ptr::null(), PAGE_READWRITE, 0, BLOCK as u32, std::ptr::null());
        assert!(!section.is_null());
        MapViewOfFile3(
            section,
            GetCurrentProcess(),
            p as *const _,
            0,
            BLOCK,
            MEM_REPLACE_PLACEHOLDER,
            PAGE_READWRITE,
            std::ptr::null_mut(),
            0,
        )
    };
    assert_eq!(view.Value as usize, p);
    // One block guarded, two absent.
    assert_eq!(guard(p, p + 3 * BLOCK).map(|w| w.len()), Some(3));
    // Not told of what comes: the view goes, code is there; and private
    // memory in the holes.
    // SAFETY: our view.
    assert_ne!(unsafe { UnmapViewOfFile2(GetCurrentProcess(), view, MEM_PRESERVE_PLACEHOLDER) }, 0);
    private_at(p, PAGE_EXECUTE_READ);
    private_at(p + BLOCK, PAGE_READWRITE);
    private_at(p + 2 * BLOCK, PAGE_EXECUTE_READWRITE);
    // (The runtime's allocations it tells of, or the holes stay known.)
    title_memory_allocated(p + BLOCK, 2 * BLOCK);
    let as_made = || {
        assert_eq!(protection(p), PAGE_EXECUTE_READ);
        assert_eq!(protection(p + BLOCK), PAGE_READWRITE);
        assert_eq!(protection(p + 2 * BLOCK), PAGE_EXECUTE_READWRITE);
    };
    let holes = [p / PAGE + 1, p / PAGE + 2];
    for _ in 0..2 {
        let written = guard(p, p + 3 * BLOCK).expect("as a view");
        assert!(holes.iter().all(|page| written.contains(page)), "copied every time");
        as_made();
        assert!(holes.iter().all(|&block| {
            let g = guard_lock(guard_shard(block));
            !g.held.contains(block) && !g.absent.contains(block)
        }));
    }
    writing(p, BLOCK);
    as_made();
    title_memory_unmapping(p, 3 * BLOCK);
    // SAFETY: our allocations.
    unsafe {
        for block in 0..3 {
            VirtualFree((p + block * BLOCK) as *mut _, 0, MEM_RELEASE);
        }
    }
}

/// Memory the title frees leaves no note of its blocks, whether it names
/// its length or the allocation.
#[test]
fn freed_memory_leaves_no_notes() {
    let _one = crate::watch::one_view_test();
    let p = placeholder(3);
    let noted = |block: usize| {
        let block = p / BLOCK + block;
        let g = guard_lock(guard_shard(block));
        g.protected.contains(block) || g.clean.contains(block) || g.absent.contains(block)
    };
    assert!(guard(p, p + 3 * BLOCK).is_some());
    assert!(noted(0) && noted(1) && noted(2));
    // The middle allocation.
    title_memory_freed(p + BLOCK, 0);
    assert!(noted(0) && !noted(1) && noted(2));
    title_memory_freed(p, BLOCK);
    assert!(!noted(0) && noted(2));
    // Nothing noted there: nothing to do, and nothing beside it.
    title_memory_freed(p + BLOCK, 0);
    assert!(noted(2));
    title_memory_freed(p + 2 * BLOCK, 0);
    assert!(!noted(2));
    // SAFETY: our placeholders.
    unsafe {
        for block in 0..3 {
            VirtualFree((p + block * BLOCK) as *mut _, 0, MEM_RELEASE);
        }
    }
}

/// A write between another thread's asking about a range and the second
/// part of a submission's one asking is later than what that thread
/// copied.
#[test]
fn the_rest_of_the_one_asking_has_a_number_of_its_own() {
    let _sub = one_submission_test();
    // SAFETY: a fresh write-watched allocation, freed at the end.
    let p = unsafe {
        VirtualAlloc(std::ptr::null(), 4 * PAGE, MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH, PAGE_READWRITE)
    } as usize;
    assert_ne!(p, 0);
    // One range: `ask_ahead` leaves it.
    let ranges = [(p, p + 4 * PAGE)];
    ask_ahead(&ranges);
    let (copied, _) = writes(p, p + 4 * PAGE, false).expect("watched");
    // SAFETY: committed pages of ours.
    unsafe { ((p + PAGE) as *mut u8).write_volatile(1) };
    ask_rest(&ranges);
    let last = WRITTEN_EPOCHS.get(p / PAGE + 1);
    ask_once_end();
    assert!(last > copied, "{last} is not after {copied}");
    title_memory_freed(p, 4 * PAGE);
    // SAFETY: our allocation.
    unsafe { VirtualFree(p as *mut _, 0, MEM_RELEASE) };
}

/// A touching unwatched or separate reservation next to a write-watched
/// piece must not prevent `ask_rest` from caching the watched piece.
#[test]
fn ask_rest_falls_back_per_piece_when_touching_unwatched_neighbour() {
    let _sub = one_submission_test();
    // SAFETY: a fresh write-watched allocation and optional touching
    // unwatched allocation, freed at the end.
    let p = unsafe {
        VirtualAlloc(std::ptr::null(), 2 * PAGE, MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH, PAGE_READWRITE)
    } as usize;
    assert_ne!(p, 0);
    let q = unsafe {
        VirtualAlloc((p + 2 * PAGE) as *mut _, 2 * PAGE, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE)
    } as usize;
    // Clear initial write-watch bits, then write page 1 of `p`.
    let _ = writes(p, p + 2 * PAGE, false).expect("watched");
    // SAFETY: committed page of `p`.
    unsafe { ((p + PAGE) as *mut u8).write_volatile(7) };
    let ranges = [(p, p + 2 * PAGE), (p + 2 * PAGE, p + 4 * PAGE)];
    ask_once_end();
    ask_rest(&ranges);
    let got = asked(p, p + 2 * PAGE);
    let unwatched = asked(p + 2 * PAGE, p + 4 * PAGE);
    ask_once_end();
    assert!(got.is_some(), "watched piece touching unwatched neighbour was not cached");
    assert!(
        got.unwrap().1.iter().any(|&(page, _)| page == p / PAGE + 1),
        "write to watched piece was not recorded"
    );
    assert!(unwatched.is_none());
    title_memory_freed(p, 2 * PAGE);
    if q != 0 {
        title_memory_freed(q, 2 * PAGE);
    }
    // SAFETY: our allocations.
    unsafe {
        if q != 0 {
            VirtualFree(q as *mut _, 0, MEM_RELEASE);
        }
        VirtualFree(p as *mut _, 0, MEM_RELEASE);
    }
}

#[test]
fn single_pass_ask_once_caches_mixed_clustered_lone_and_unwatched_ranges() {
    let _sub = one_submission_test();
    let a = unsafe {
        VirtualAlloc(std::ptr::null(), 4 * PAGE, MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH, PAGE_READWRITE)
    } as usize;
    let b = unsafe {
        VirtualAlloc(std::ptr::null(), 2 * PAGE, MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH, PAGE_READWRITE)
    } as usize;
    let unwatched = unsafe {
        VirtualAlloc(std::ptr::null(), 2 * PAGE, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE)
    } as usize;
    assert!(a != 0 && b != 0 && unwatched != 0);
    let _ = writes(a, a + 4 * PAGE, false).expect("watched a");
    let _ = writes(b, b + 2 * PAGE, false).expect("watched b");
    unsafe {
        ((a + 2 * PAGE) as *mut u8).write_volatile(3);
        ((b + PAGE) as *mut u8).write_volatile(5);
    }
    let ranges = [
        (a, a + PAGE),
        (a + 2 * PAGE, a + 3 * PAGE),
        (b, b + 2 * PAGE),
        (unwatched, unwatched + 2 * PAGE),
    ];
    ask_once(&ranges);
    assert!(is_kept());
    let got_a = asked(a + 2 * PAGE, a + 3 * PAGE).expect("a cached");
    let got_b = asked(b, b + 2 * PAGE).expect("b cached");
    assert!(got_a.1.iter().any(|&(page, _)| page == a / PAGE + 2));
    assert!(got_b.1.iter().any(|&(page, _)| page == b / PAGE + 1));
    assert!(asked(unwatched, unwatched + 2 * PAGE).is_none());
    ask_once_end();
    assert!(!is_kept());
    title_memory_freed(unwatched, 2 * PAGE);
    title_memory_freed(b, 2 * PAGE);
    title_memory_freed(a, 4 * PAGE);
    unsafe {
        VirtualFree(unwatched as *mut _, 0, MEM_RELEASE);
        VirtualFree(b as *mut _, 0, MEM_RELEASE);
        VirtualFree(a as *mut _, 0, MEM_RELEASE);
    }
}

/// `ahead_contains` agrees between linear and binary search paths,
/// including empty ranges and range boundaries.
#[test]
fn ahead_contains_matches_linear_over_binary_threshold() {
    let raw: Vec<(usize, usize)> = (0..12).map(|i| (i * 10 + 1, i * 10 + 6)).collect();
    let ahead = merged(raw);
    assert!(ahead.len() > 8);
    for &(a, b) in &ahead {
        assert!(ahead_contains(&ahead, a, b));
        assert!(ahead_contains(&ahead, a + 1, b - 1));
        assert!(ahead_contains(&ahead, a, a));
        assert!(ahead_contains(&ahead, b, b));
        assert!(!ahead_contains(&ahead, a - 1, b));
        assert!(!ahead_contains(&ahead, a, b + 1));
        assert!(!ahead_contains(&ahead, b + 1, b + 1));
    }
    assert!(!ahead_contains(&ahead, 0, 0));
    assert!(!ahead_contains(&ahead, 1, 16));
}

/// An asking begun on the thread kept for it is made when it has been
/// waited for, and a range it did not hold is asked for afterwards.
/// (Other tests end the asking that stands at any time: what is looked at
/// here is what the askings noted, which stays.)
#[test]
fn an_asking_begun_first_is_made_and_more_is_asked_for() {
    let _sub = one_submission_test();
    let fresh = || {
        // SAFETY: a fresh write-watched allocation, freed at the end.
        let p = unsafe {
            VirtualAlloc(std::ptr::null(), 4 * PAGE, MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH, PAGE_READWRITE)
        } as usize;
        assert_ne!(p, 0);
        p
    };
    let (p, q) = (fresh(), fresh());
    // SAFETY: committed pages of ours.
    unsafe { ((p + PAGE) as *mut u8).write_volatile(1) };
    ask_first(&[(p, p + 4 * PAGE)]).wait();
    assert!(WRITTEN_EPOCHS.get(p / PAGE + 1) != 0, "the first asking did not note the page written");
    // SAFETY: committed pages of ours.
    unsafe { ((q + 2 * PAGE) as *mut u8).write_volatile(1) };
    assert!(ask_more(&[(p, p + 4 * PAGE), (q, q + 4 * PAGE)]), "a range nobody held was not asked about");
    assert!(WRITTEN_EPOCHS.get(q / PAGE + 2) != 0, "the asking for more did not note the page written");
    ask_once_end();
    // An empty asking is waited for like any other.
    ask_first(&[]).wait();
    ask_once_end();
    title_memory_freed(p, 4 * PAGE);
    title_memory_freed(q, 4 * PAGE);
    // SAFETY: our allocations.
    unsafe {
        VirtualFree(p as *mut _, 0, MEM_RELEASE);
        VirtualFree(q as *mut _, 0, MEM_RELEASE);
    }
}

/// The runtime maps a view and then tells us; a copy's refresh on another
/// thread can guard it in between. Told, it is the title's to write: a
/// block left read-only and forgotten would be an access violation in
/// title code.
#[test]
fn a_block_guarded_before_we_were_told_of_its_view_can_be_written() {
    let _one = crate::watch::one_view_test();
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Memory::{
        CreateFileMappingW, FILE_MAP_WRITE, MapViewOfFile, UnmapViewOfFile,
    };
    // SAFETY: a pagefile section of two blocks, mapped read-write; the
    // view holds it.
    let view = unsafe {
        let section = CreateFileMappingW(
            INVALID_HANDLE_VALUE,
            std::ptr::null(),
            PAGE_READWRITE,
            0,
            (2 * BLOCK) as u32,
            std::ptr::null(),
        );
        assert!(!section.is_null());
        let view = MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, 2 * BLOCK);
        CloseHandle(section);
        view
    };
    let at = view.Value as usize;
    assert_ne!(at, 0);
    // The refresh, then the runtime's word.
    assert!(guard(at, at + 2 * BLOCK).is_some());
    assert!(!writable(at) && !writable(at + BLOCK));
    title_memory_remapped(at, 2 * BLOCK);
    assert!(writable(at) && writable(at + BLOCK));
    // SAFETY: inside the view; a fault would end the process.
    unsafe { ((at + 8) as *mut u8).write_volatile(1) };
    // Looked at again as new, and guarded again.
    assert_eq!(
        guard(at, at + 2 * BLOCK),
        Some((at / PAGE..at / PAGE + 2).collect())
    );
    assert!(!writable(at));
    title_memory_unmapping(at, 2 * BLOCK);
    // SAFETY: our view.
    unsafe { UnmapViewOfFile(view) };
}

#[test]
fn writes_in_partly_committed_view_blocks_are_reported() {
    let _one = crate::watch::one_view_test();
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Memory::{
        CreateFileMappingW, FILE_MAP_WRITE, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile,
        SEC_RESERVE, UnmapViewOfFile,
    };

    const SIZE: usize = 3 * BLOCK;
    struct View(MEMORY_MAPPED_VIEW_ADDRESS);
    impl Drop for View {
        fn drop(&mut self) {
            title_memory_unmapping(self.0.Value as usize, SIZE);
            // SAFETY: our view is still mapped.
            unsafe { UnmapViewOfFile(self.0) };
        }
    }
    // SAFETY: a new reserved pagefile section. The view holds its own
    // reference after we close the handle, including on assertion failure.
    let view = unsafe {
        let section = CreateFileMappingW(
            INVALID_HANDLE_VALUE,
            std::ptr::null(),
            PAGE_READWRITE | SEC_RESERVE,
            0,
            SIZE as u32,
            std::ptr::null(),
        );
        assert!(!section.is_null());
        let view = MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, SIZE);
        CloseHandle(section);
        assert!(!view.Value.is_null());
        View(view)
    };
    let start = view.0.Value as usize;
    let commit = |at: usize, len| {
        // SAFETY: these pages belong to our reserved view.
        let committed = unsafe { VirtualAlloc(at as _, len, MEM_COMMIT, PAGE_READWRITE) };
        assert_eq!(committed as usize, at);
    };
    let early = start + BLOCK + 3 * KERNEL_PAGE;
    let late = start + 2 * BLOCK + 3 * KERNEL_PAGE;
    commit(start, BLOCK);
    commit(early, KERNEL_PAGE);
    let refresh = || guard(start, start + SIZE).unwrap();
    assert_eq!(refresh(), [start / PAGE, early / PAGE, late / PAGE]);
    // The last block is still entirely reserved.
    assert!(!refresh().contains(&(late / PAGE)));

    commit(late, KERNEL_PAGE); // Ordinary commit, without a runtime mapping notification.
    for at in [early, late] {
        assert!(writable(at));
        // SAFETY: each address is inside its committed read-write page.
        unsafe { (at as *mut u8).write_volatile(1) };
    }
    assert_eq!(refresh(), [early / PAGE, late / PAGE]);
}

/// A range of view memory whose first block is not mapped is a view
/// all the same: its blocks are reported once, then the ones written
/// or mapped since.
#[test]
fn a_range_that_begins_in_an_unmapped_block_is_guarded() {
    let _one = crate::watch::one_view_test();
    use windows_sys::Win32::System::Memory::{
        CreateFileMappingW, MEM_PRESERVE_PLACEHOLDER, MEM_REPLACE_PLACEHOLDER,
        MEM_RESERVE_PLACEHOLDER, MapViewOfFile3, PAGE_NOACCESS, UnmapViewOfFile2,
        VirtualAlloc2,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: a fresh placeholder of three blocks and a pagefile
    // section of three; the middle block is mapped first.
    let (p, section) = unsafe {
        let p = VirtualAlloc2(
            GetCurrentProcess(),
            std::ptr::null(),
            3 * BLOCK,
            MEM_RESERVE | MEM_RESERVE_PLACEHOLDER,
            PAGE_NOACCESS,
            std::ptr::null_mut(),
            0,
        ) as usize;
        assert_ne!(p, 0);
        let section = CreateFileMappingW(
            -1isize as _,
            std::ptr::null(),
            PAGE_READWRITE,
            0,
            (3 * BLOCK) as u32,
            std::ptr::null(),
        );
        assert!(!section.is_null());
        (p, section)
    };
    let map = |block: usize| {
        // SAFETY: splits the placeholder at the block and maps the
        // section's block there.
        let view = unsafe {
            VirtualFree(
                (p + block * BLOCK) as *mut _,
                BLOCK,
                MEM_RELEASE | MEM_PRESERVE_PLACEHOLDER,
            );
            MapViewOfFile3(
                section,
                GetCurrentProcess(),
                (p + block * BLOCK) as *const _,
                (block * BLOCK) as u64,
                BLOCK,
                MEM_REPLACE_PLACEHOLDER,
                PAGE_READWRITE,
                std::ptr::null_mut(),
                0,
            )
        };
        assert_eq!(view.Value as usize, p + block * BLOCK);
        view
    };
    let pages = |block: usize| (p + block * BLOCK) / PAGE..(p + (block + 1) * BLOCK) / PAGE;
    let all: Vec<usize> = (0..3).flat_map(pages).collect();
    // Nothing mapped at all: a view with every block absent.
    assert!(is_view(p, p + 3 * BLOCK));
    let middle = map(1);
    title_memory_remapped(p + BLOCK, BLOCK);
    // The range begins in the placeholder, its middle block is a view.
    assert!(is_view(p, p + 3 * BLOCK));
    assert_eq!(guard(p, p + 3 * BLOCK), Some(all));
    assert_eq!(guard(p, p + 3 * BLOCK), Some(Vec::new()), "nothing written since");
    // SAFETY: inside the mapped middle block.
    unsafe { ((p + BLOCK + 8) as *mut u8).write_volatile(1) };
    assert_eq!(guard(p, p + 3 * BLOCK), Some(pages(1).collect()));
    let first = map(0);
    title_memory_remapped(p, BLOCK);
    assert_eq!(guard(p, p + 3 * BLOCK), Some(pages(0).collect()));
    assert_eq!(guard(p, p + 3 * BLOCK), Some(Vec::new()));
    // Memory of ours that is no view stays none.
    let mut local = [0u8; 16];
    let at = local.as_mut_ptr() as usize;
    assert!(!is_view(at, at + local.len()));
    title_memory_unmapping(p, 3 * BLOCK);
    // SAFETY: our views and placeholder.
    unsafe {
        UnmapViewOfFile2(GetCurrentProcess(), first, MEM_PRESERVE_PLACEHOLDER);
        UnmapViewOfFile2(GetCurrentProcess(), middle, MEM_PRESERVE_PLACEHOLDER);
        for block in 0..3 {
            VirtualFree((p + block * BLOCK) as *mut _, 0, MEM_RELEASE);
        }
        windows_sys::Win32::Foundation::CloseHandle(section);
    }
}

/// Blocks of a placeholder between views are reported once, then not
/// again (they cannot be guarded) until the runtime maps them.
#[test]
fn unmapped_blocks_are_reported_once_until_mapped() {
    let _one = crate::watch::one_view_test();
    use windows_sys::Win32::System::Memory::{
        CreateFileMappingW, MEM_PRESERVE_PLACEHOLDER, MEM_REPLACE_PLACEHOLDER,
        MEM_RESERVE_PLACEHOLDER, MapViewOfFile3, PAGE_NOACCESS, UnmapViewOfFile2,
        VirtualAlloc2,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: a fresh placeholder of three blocks and a pagefile
    // section of two; block 0 shows the section's first block, as the
    // runtime maps physical pages.
    let (p, section) = unsafe {
        let p = VirtualAlloc2(
            GetCurrentProcess(),
            std::ptr::null(),
            3 * BLOCK,
            MEM_RESERVE | MEM_RESERVE_PLACEHOLDER,
            PAGE_NOACCESS,
            std::ptr::null_mut(),
            0,
        ) as usize;
        assert_ne!(p, 0);
        let section = CreateFileMappingW(
            -1isize as _,
            std::ptr::null(),
            PAGE_READWRITE,
            0,
            (2 * BLOCK) as u32,
            std::ptr::null(),
        );
        assert!(!section.is_null());
        (p, section)
    };
    let map = |block: usize| {
        // SAFETY: splits the placeholder at the block and maps the
        // section's block there.
        let view = unsafe {
            VirtualFree(
                (p + block * BLOCK) as *mut _,
                BLOCK,
                MEM_RELEASE | MEM_PRESERVE_PLACEHOLDER,
            );
            MapViewOfFile3(
                section,
                GetCurrentProcess(),
                (p + block * BLOCK) as *const _,
                (block * BLOCK) as u64,
                BLOCK,
                MEM_REPLACE_PLACEHOLDER,
                PAGE_READWRITE,
                std::ptr::null_mut(),
                0,
            )
        };
        assert_eq!(view.Value as usize, p + block * BLOCK);
        view
    };
    let first = map(0);
    let pages = |block: usize| (p + block * BLOCK) / PAGE..(p + (block + 1) * BLOCK) / PAGE;
    let all: Vec<usize> = (0..3).flat_map(pages).collect();
    assert_eq!(guard(p, p + 3 * BLOCK), Some(all));
    assert_eq!(
        guard(p, p + 3 * BLOCK),
        Some(Vec::new()),
        "nothing written since"
    );
    let second = map(1);
    title_memory_remapped(p + BLOCK, BLOCK);
    assert_eq!(guard(p, p + 3 * BLOCK), Some(pages(1).collect()));
    assert_eq!(guard(p, p + 3 * BLOCK), Some(Vec::new()));
    title_memory_unmapping(p, 3 * BLOCK);
    // SAFETY: our views and placeholder.
    unsafe {
        UnmapViewOfFile2(GetCurrentProcess(), first, MEM_PRESERVE_PLACEHOLDER);
        UnmapViewOfFile2(GetCurrentProcess(), second, MEM_PRESERVE_PLACEHOLDER);
        for block in 0..3 {
            VirtualFree((p + block * BLOCK) as *mut _, 0, MEM_RELEASE);
        }
        windows_sys::Win32::Foundation::CloseHandle(section);
    }
}

/// A pagefile section mapped twice: two views of the same physical
/// pages, the second left for the test; the section handle, the two
/// addresses.
fn two_views(bytes: usize) -> (usize, usize, usize) {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Memory::{
        CreateFileMappingW, FILE_MAP_WRITE, MapViewOfFile,
    };
    // SAFETY: a fresh pagefile section, mapped twice; the views keep
    // the section alive and the handle is closed by the caller.
    unsafe {
        let section = CreateFileMappingW(
            INVALID_HANDLE_VALUE,
            std::ptr::null(),
            PAGE_READWRITE,
            0,
            bytes as u32,
            std::ptr::null(),
        );
        assert!(!section.is_null());
        let one = MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, bytes).Value as usize;
        let two = MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, bytes).Value as usize;
        assert_ne!(one, 0);
        assert_ne!(two, 0);
        crate::inplace::title_memory_view(one, bytes, section as usize, 0);
        crate::inplace::title_memory_view(two, bytes, section as usize, 0);
        (section as usize, one, two)
    }
}

/// The section of [`two_views`] is closed and its views unmapped; the
/// guard is told they are gone first.
fn drop_views(section: usize, views: &[usize], bytes: usize) {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Memory::{MEMORY_MAPPED_VIEW_ADDRESS, UnmapViewOfFile};
    for &view in views {
        title_memory_unmapping(view, bytes);
        // SAFETY: a view of the section mapped by `two_views`.
        unsafe {
            UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                Value: view as *mut _,
            })
        };
    }
    // SAFETY: the section's last reference.
    unsafe { CloseHandle(section as *mut std::ffi::c_void) };
}

/// The title wrote the pages of a guarded texture through another view
/// of them: the fault at that view is the guard's to see, and the
/// guarded view's next check reports the pages written.
#[test]
fn a_write_through_another_view_is_reported_at_the_guarded_one() {
    let _one = crate::watch::one_view_test();
    const SIZE: usize = 2 * BLOCK;
    let (section, guarded, other) = two_views(SIZE);
    let pages = |block: usize| (guarded + block * BLOCK) / PAGE;
    // The first check takes it in (and every view of its pages).
    assert_eq!(guard(guarded, guarded + SIZE), Some(vec![pages(0), pages(1)]));
    assert_eq!(guard(guarded, guarded + SIZE), Some(Vec::new()), "nothing written yet");
    // Writing through the other view faults into the handler, which
    // opens that view and the guarded one: the next check sees it.
    // SAFETY: the second view, read-write once the handler has opened it.
    unsafe { ((other + BLOCK + 8) as *mut u8).write(1) };
    assert_eq!(guard(guarded, guarded + SIZE), Some(vec![pages(1)]));
    assert_eq!(guard(guarded, guarded + SIZE), Some(Vec::new()));
    drop_views(section, &[guarded, other], SIZE);
}

/// A view of guarded pages is mapped anew: it is writable, so the
/// guarded view checks its pages again (and guards the new view).
#[test]
fn a_view_mapped_beside_a_guarded_one_makes_it_check_again() {
    let _one = crate::watch::one_view_test();
    const SIZE: usize = 2 * BLOCK;
    let (section, guarded, other) = two_views(SIZE);
    let pages = |block: usize| (guarded + block * BLOCK) / PAGE;
    assert_eq!(guard(guarded, guarded + SIZE), Some(vec![pages(0), pages(1)]));
    assert_eq!(guard(guarded, guarded + SIZE), Some(Vec::new()), "nothing written yet");
    title_memory_remapped(other, SIZE);
    crate::inplace::title_memory_view(other, SIZE, section, 0);
    assert_eq!(guard(guarded, guarded + SIZE), Some(vec![pages(0), pages(1)]));
    assert_eq!(guard(guarded, guarded + SIZE), Some(Vec::new()));
    drop_views(section, &[guarded, other], SIZE);
}

use super::test_books::{IN_BOOKS, books};

/// A view the runtime keeps in its books alone (`VICTORY_SOFT_VIEWS`): a
/// placeholder to the host. It is guarded in the books, on its own and
/// as another view of a guarded page, so that both it and that view come
/// clean; a write told of at it, or through the other view, is reported
/// at both; and made a view of the host's, it and the other view count
/// as written, and it is guarded as any view from then on.
#[test]
fn a_view_in_the_books_alone_is_guarded_there() {
    let _one = crate::watch::one_view_test();
    use windows_sys::Win32::System::Memory::{
        CreateFileMappingW, FILE_MAP_WRITE, MEM_REPLACE_PLACEHOLDER, MEM_RESERVE_PLACEHOLDER, MEMORY_MAPPED_VIEW_ADDRESS,
        MapViewOfFile, MapViewOfFile3, PAGE_NOACCESS, UnmapViewOfFile, VirtualAlloc2,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    const SIZE: usize = 2 * BLOCK;
    books();
    // SAFETY: a fresh placeholder of two blocks, and a pagefile section
    // of two with one view of the host's.
    let (soft, section, real) = unsafe {
        let soft = VirtualAlloc2(
            GetCurrentProcess(),
            std::ptr::null(),
            SIZE,
            MEM_RESERVE | MEM_RESERVE_PLACEHOLDER,
            PAGE_NOACCESS,
            std::ptr::null_mut(),
            0,
        ) as usize;
        assert_ne!(soft, 0);
        let section = CreateFileMappingW(-1isize as _, std::ptr::null(), PAGE_READWRITE, 0, SIZE as u32, std::ptr::null());
        assert!(!section.is_null());
        let real = MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, SIZE).Value as usize;
        assert_ne!(real, 0);
        (soft, section, real)
    };
    // As the runtime tells of them: the one in the books first known as
    // such, then told of as mapped.
    IN_BOOKS.lock().unwrap().push((soft, SIZE, 0));
    title_memory_remapped(soft, SIZE);
    crate::inplace::title_memory_view(soft, SIZE, section as usize, 0);
    title_memory_remapped(real, SIZE);
    crate::inplace::title_memory_view(real, SIZE, section as usize, 0);
    let blocks = |at: usize| vec![at / BLOCK, at / BLOCK + 1];
    let block = |at: usize, k: usize| vec![at / BLOCK + k];
    let none = Some(Vec::new());
    // Guarded in the books: told once, then clean, with the host never
    // asked to protect the placeholder (which it refuses).
    assert_eq!(guard(soft, soft + SIZE), Some(blocks(soft)));
    assert_eq!(guard(soft, soft + SIZE), none);
    assert!((soft / BLOCK..soft / BLOCK + 2).all(|b| !guard_lock(guard_shard(b)).absent.contains(b)), "there, as far as the title goes");
    // The view of the host's comes clean beside it.
    assert_eq!(guard(real, real + SIZE), Some(blocks(real)));
    assert_eq!(guard(real, real + SIZE), none);
    assert_eq!(guard(soft, soft + SIZE), none);
    assert!(!writable(real));
    // A write through the view of the host's: reported at both.
    // SAFETY: the view, read-write once the handler has opened it.
    unsafe { ((real + BLOCK + 8) as *mut u8).write_volatile(1) };
    assert_eq!(guard(soft, soft + SIZE), Some(block(soft, 1)));
    assert_eq!(guard(real, real + SIZE), Some(block(real, 1)));
    assert_eq!(guard(soft, soft + SIZE), none);
    assert_eq!(guard(real, real + SIZE), none);
    // A write the runtime tells of at the view in its books (bytes
    // DirectStorage put into the pages): reported at both.
    writing(soft, BLOCK);
    assert_eq!(guard(real, real + SIZE), Some(block(real, 0)));
    assert_eq!(guard(soft, soft + SIZE), Some(block(soft, 0)));
    assert_eq!(guard(real, real + SIZE), none);
    assert_eq!(guard(soft, soft + SIZE), none);
    // The title's CPU touched it: the runtime maps it, read-write, and
    // tells. Both views count as written, whatever was written.
    // SAFETY: the placeholder takes a view of the section.
    let view = unsafe {
        MapViewOfFile3(section, GetCurrentProcess(), soft as *const _, 0, SIZE, MEM_REPLACE_PLACEHOLDER, PAGE_READWRITE, std::ptr::null_mut(), 0)
    };
    assert_eq!(view.Value as usize, soft);
    IN_BOOKS.lock().unwrap().retain(|view| view.0 != soft);
    title_memory_made_real(soft, SIZE);
    assert!(writable(soft));
    assert_eq!(guard(real, real + SIZE), Some(blocks(real)));
    assert_eq!(guard(soft, soft + SIZE), Some(blocks(soft)));
    assert_eq!(guard(real, real + SIZE), none);
    // A view as any other now: read-only by our hand, and a write
    // through it faults and is reported at both.
    assert!(!writable(soft));
    // SAFETY: the view, read-write once the handler has opened it.
    unsafe { ((soft + 8) as *mut u8).write_volatile(2) };
    assert_eq!(guard(real, real + SIZE), Some(block(real, 0)));
    assert_eq!(guard(soft, soft + SIZE), Some(block(soft, 0)));
    // SAFETY: the bytes went into the section's page.
    assert_eq!(unsafe { ((real + 8) as *const u8).read_volatile() }, 2);
    for at in [soft, real] {
        title_memory_remapped(at, SIZE);
        // SAFETY: our views.
        unsafe { UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: at as *mut _ }) };
    }
    // SAFETY: the section's last reference.
    unsafe { windows_sys::Win32::Foundation::CloseHandle(section) };
}

/// A write of the runtime's own, told at one view of the pages
/// (`writing`): the other views' next checks report the pages written.
#[test]
fn a_write_told_at_one_view_is_reported_at_the_others() {
    let _one = crate::watch::one_view_test();
    const SIZE: usize = 2 * BLOCK;
    let (section, guarded, other) = two_views(SIZE);
    let pages = |block: usize| (guarded + block * BLOCK) / PAGE;
    assert_eq!(guard(guarded, guarded + SIZE), Some(vec![pages(0), pages(1)]));
    assert_eq!(guard(guarded, guarded + SIZE), Some(Vec::new()), "nothing written yet");
    writing(other + BLOCK, BLOCK);
    assert_eq!(guard(guarded, guarded + SIZE), Some(vec![pages(1)]));
    assert_eq!(guard(guarded, guarded + SIZE), Some(Vec::new()));
    // Half a page and the next: both blocks, not just the first's.
    writing(other + BLOCK / 2, BLOCK);
    assert_eq!(guard(guarded, guarded + SIZE), Some(vec![pages(0), pages(1)]));
    drop_views(section, &[guarded, other], SIZE);
}

/// Both views of the pages are checked, each for a copy of its own
/// (the title shows one physical page at several addresses, and each
/// address has its host copy): a write through either is reported at
/// both, whichever is checked first. Guarding the pages for the first
/// view's check must not note the second view clean, or its copy would
/// keep the bytes from before the write.
#[test]
fn a_write_is_reported_at_every_checked_view() {
    let _one = crate::watch::one_view_test();
    const SIZE: usize = 2 * BLOCK;
    let (section, one, two) = two_views(SIZE);
    let pages = |view: usize, block: usize| (view + block * BLOCK) / PAGE;
    assert_eq!(guard(one, one + SIZE), Some(vec![pages(one, 0), pages(one, 1)]));
    assert_eq!(guard(two, two + SIZE), Some(vec![pages(two, 0), pages(two, 1)]), "the second view's first check");
    assert_eq!(guard(one, one + SIZE), Some(Vec::new()), "nothing written yet");
    assert_eq!(guard(two, two + SIZE), Some(Vec::new()), "nothing written yet");
    // SAFETY: the second view, read-write once the handler has opened it.
    unsafe { ((two + BLOCK + 8) as *mut u8).write(1) };
    assert_eq!(guard(one, one + SIZE), Some(vec![pages(one, 1)]));
    assert_eq!(guard(two, two + SIZE), Some(vec![pages(two, 1)]), "written through this view, checked second");
    // SAFETY: the first view, as above.
    unsafe { ((one + 8) as *mut u8).write(1) };
    assert_eq!(guard(two, two + SIZE), Some(vec![pages(two, 0)]));
    assert_eq!(guard(one, one + SIZE), Some(vec![pages(one, 0)]), "written through this view, checked second");
    assert_eq!(guard(one, one + SIZE), Some(Vec::new()));
    assert_eq!(guard(two, two + SIZE), Some(Vec::new()));
    drop_views(section, &[one, two], SIZE);
}

/// A write opens the view it goes through and no other: the others stay
/// read-only, are told as written, and take writes of their own.
#[test]
fn a_write_opens_the_view_it_goes_through() {
    let _one = crate::watch::one_view_test();
    let (section, one, two) = two_views(BLOCK);
    let page = |view: usize| view / PAGE;
    for view in [one, two] {
        assert_eq!(guard(view, view + BLOCK), Some(vec![page(view)]));
    }
    // SAFETY (all): a view, opened by the handler.
    unsafe { ((two + 8) as *mut u8).write(1) };
    assert!(writable(two) && !writable(one));
    unsafe { ((one + 8) as *mut u8).write(1) };
    assert!(writable(two) && writable(one));
    assert_eq!(guard(one, one + BLOCK), Some(vec![page(one)]));
    assert_eq!(guard(two, two + BLOCK), Some(vec![page(two)]));
    // Written at the view that was left as it was, after the other.
    unsafe { ((two + 8) as *mut u8).write(1) };
    assert_eq!(guard(one, one + BLOCK), Some(vec![page(one)]), "not clean, though never opened");
    assert!(!writable(two) && !writable(one));
    assert_eq!(guard(two, two + BLOCK), Some(vec![page(two)]));
    assert_eq!(guard(one, one + BLOCK), Some(Vec::new()));
    // Of a page that was told at one view, a kernel write to the other
    // finds it open.
    unsafe { ((two + 8) as *mut u8).write(1) };
    assert!(!writable(one));
    writing(one, 8);
    assert!(writable(one));
    drop_views(section, &[one, two], BLOCK);
}

/// A block the title has just written is not made read-only, and is told
/// as written at each asking, at every view of it, until it has rested.
#[test]
fn a_block_just_written_rests() {
    let _one = crate::watch::one_view_test();
    let (section, one, two) = two_views(BLOCK);
    let page = one / PAGE;
    let rests = |rests: bool| REST_IN_TEST.set(std::time::Duration::from_secs(if rests { 3600 } else { 0 }));
    assert_eq!(guard(one, one + BLOCK), Some(vec![page]));
    assert_eq!(guard(one, one + BLOCK), Some(Vec::new()));
    rests(true);
    assert_eq!(guard(one, one + BLOCK), Some(Vec::new()), "nothing written: as it was");
    // SAFETY (all): a view, opened by the handler.
    unsafe { ((two + 8) as *mut u8).write(1) };
    for _ in 0..3 {
        assert_eq!(guard(one, one + BLOCK), Some(vec![page]));
        assert!(writable(two), "no fault for the next write");
        assert!(writes(two, two + BLOCK, true).is_some() && !published(two, two + BLOCK) && !published(one, one + BLOCK));
        unsafe { ((two + 8) as *mut u8).write(1) };
    }
    rests(false);
    assert_eq!(guard(one, one + BLOCK), Some(vec![page]));
    assert!(!writable(two) && !writable(one));
    assert_eq!(guard(one, one + BLOCK), Some(Vec::new()));
    drop_views(section, &[one, two], BLOCK);
}

/// A block written again soon after it rested ([`hot`]) rests longer: no
/// fault for its writes meanwhile, told as written at each asking, at
/// every view, and guarded again when that is over.
#[test]
fn a_block_written_again_and_again_rests_longer() {
    let _one = crate::watch::one_view_test();
    const KEEP: std::time::Duration = std::time::Duration::from_millis(300);
    let (section, one, two) = two_views(BLOCK);
    let page = |view: usize| view / PAGE;
    HOT_IN_TEST.set(KEEP);
    for view in [one, two, one, two] {
        assert!(writes(view, view + BLOCK, true).is_some());
    }
    assert_eq!(guard(one, one + BLOCK), Some(Vec::new()));
    // (Not opened lately as far as the guards know: another test's
    // memory may have been at the address.)
    guard_lock(guard_shard(two / BLOCK)).opened.remove(&(two / BLOCK));
    // SAFETY (all): a view, opened by the handler.
    unsafe { ((two + 8) as *mut u8).write(1) };
    // The first time: guarded again at the next asking (no rest here).
    assert_eq!(guard(two, two + BLOCK), Some(vec![page(two)]));
    assert!(!writable(two));
    // Written again: it rests.
    unsafe { ((two + 8) as *mut u8).write(2) };
    for _ in 0..3 {
        assert_eq!(guard(two, two + BLOCK), Some(vec![page(two)]));
        assert_eq!(guard(one, one + BLOCK), Some(vec![page(one)]), "the other view is not clean while it rests");
        assert!(writable(two) && !writable(one), "no fault for the next write");
        unsafe { ((two + 8) as *mut u8).write(3) };
    }
    std::thread::sleep(KEEP + std::time::Duration::from_millis(50));
    HOT_IN_TEST.set(std::time::Duration::ZERO);
    assert_eq!(guard(two, two + BLOCK), Some(vec![page(two)]));
    assert_eq!(guard(one, one + BLOCK), Some(vec![page(one)]));
    assert!(!writable(two) && !writable(one));
    assert_eq!(guard(two, two + BLOCK), Some(Vec::new()));
    assert_eq!(guard(one, one + BLOCK), Some(Vec::new()));
    drop_views(section, &[one, two], BLOCK);
}

/// What is put in beside a guard is told at every view, once, and the
/// block stays read-only; until it has had its share.
#[test]
fn what_the_title_puts_in_beside_a_guard_is_told() {
    let _one = crate::watch::one_view_test();
    let (section, one, two) = two_views(BLOCK);
    crate::title_memory_section(section, BLOCK as u64, true);
    let page = |view: usize| view / PAGE;
    for view in [one, two] {
        assert_eq!(guard(view, view + BLOCK), Some(vec![page(view)]));
    }
    assert!(writes(one, one + BLOCK, true).is_some() && writes(two, two + BLOCK, true).is_some());
    put_count(one / BLOCK).store(0, std::sync::atomic::Ordering::Relaxed);
    let put = |byte: u8| loop {
        // SAFETY: a byte of the section's only page.
        let done = put_beside(one / BLOCK, 1, |delta| unsafe { ((one + 100).wrapping_add(delta) as *mut u8).write(byte) });
        // (Other tests hold changes of mapping.)
        if done != Beside::Cannot {
            return done;
        }
    };
    for round in 1..4 {
        assert_eq!(put(round), Beside::Done);
        // SAFETY: the view the title reads it by.
        assert_eq!(unsafe { ((two + 100) as *const u8).read_volatile() }, round);
        assert!(!writable(one) && !writable(two) && !published(one, one + BLOCK) && !published(two, two + BLOCK));
        for view in [two, one] {
            assert_eq!(guard(view, view + BLOCK), Some(vec![page(view)]));
            assert_eq!(guard(view, view + BLOCK), Some(Vec::new()));
        }
    }
    for _ in 0..crate::titlewrite::MOST {
        assert_eq!(put(9), Beside::Done);
    }
    assert_eq!(put(9), Beside::Full);
    // A refresh between gives it its share again.
    assert_eq!(guard(one, one + BLOCK), Some(vec![page(one)]));
    assert_eq!(put(9), Beside::Done);
    // Opened by a fault, it is told by that.
    assert_eq!(guard(one, one + BLOCK), Some(vec![page(one)]));
    // SAFETY: a view, opened by the handler.
    unsafe { ((one + 8) as *mut u8).write(1) };
    assert_eq!(put_beside(one / BLOCK, 1, |_| panic!("it is not guarded")), Beside::Cannot);
    assert_eq!(guard(one, one + BLOCK), Some(vec![page(one)]));
    assert_eq!(guard(one, one + BLOCK), Some(Vec::new()));
    drop_views(section, &[one, two], BLOCK);
    crate::title_memory_section_gone(section);
}

/// Stores that fault, and copies, as the title makes them: what is there
/// after, the block's guard and what the next asking says.
#[test]
fn stores_and_copies_of_the_title_leave_the_guard() {
    let _one = crate::watch::one_view_test();
    use std::sync::atomic::{AtomicU32, Ordering};
    unsafe extern "system-unwind" fn real(to: *mut u8, from: *const u8, n: usize) -> *mut u8 {
        // SAFETY: by the caller.
        unsafe { std::ptr::copy(from, to, n) };
        to
    }
    const SIZE: usize = 2 * BLOCK;
    let (section, one, two) = two_views(SIZE);
    crate::title_memory_section(section, SIZE as u64, true);
    let pages = |view: usize| vec![view / PAGE, view / PAGE + 1];
    assert_eq!(guard(one, one + SIZE), Some(pages(one)));
    assert_eq!(guard(two, two + SIZE), Some(pages(two)));
    let copy = crate::titlewrite::import("memcpy", real as *const () as usize);
    crate::titlewrite::ON_IN_TEST.set(true);
    let copy = if copy == real as *const () as usize {
        crate::titlewrite::copy_for_test(real as *const () as usize)
    } else {
        copy
    };
    // SAFETY: of that signature.
    let copy: unsafe extern "system-unwind" fn(*mut u8, *const u8, usize) -> *mut u8 = unsafe { std::mem::transmute(copy) };
    // No change of mapping meanwhile but the other tests' moments of it:
    // a store that meets one opens the block, as before.
    let mut kept = 0;
    let quiet = || {
        while title_memory_reading_now().is_none() {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    };
    for round in 1..200u32 {
        quiet();
        // SAFETY (all): words of the view.
        unsafe { ((one + 64) as *mut u32).write_volatile(round) };
        let was = unsafe { AtomicU32::from_ptr((two + 64) as *mut u32) }.fetch_sub(1, Ordering::SeqCst);
        assert_eq!((was, unsafe { ((one + 64) as *const u32).read_volatile() }), (round, round - 1));
        let bytes = vec![round as u8; 3000 + round as usize];
        // Over the end of the first block.
        assert_eq!(unsafe { copy((one + BLOCK - 1000) as *mut u8, bytes.as_ptr(), bytes.len()) } as usize, one + BLOCK - 1000);
        let there = unsafe { std::slice::from_raw_parts((two + BLOCK - 1000) as *const u8, bytes.len()) };
        assert!(there == bytes && unsafe { ((two + BLOCK + 2000 + round as usize) as *const u8).read_volatile() } != round as u8);
        kept += usize::from(!writable(one) && !writable(two));
        for view in [one, two] {
            assert_eq!(guard(view, view + SIZE), Some(pages(view)), "round {round}");
            assert_eq!(guard(view, view + SIZE), Some(Vec::new()), "round {round}");
        }
    }
    assert!(kept > 10, "the guard stayed {kept} times: {:?}", crate::titlewrite::DONE);
    // What is there already is not written: nothing to tell.
    for k in 0..10 {
        // SAFETY (all): as above.
        unsafe { ((one + 64) as *mut u32).write_volatile(198) };
        let same = unsafe { std::slice::from_raw_parts((one + BLOCK - 900) as *const u8, 1500) }.to_vec();
        unsafe { copy((one + BLOCK - 900) as *mut u8, same.as_ptr(), same.len()) };
        assert!(!writable(one) && !writable(two), "{k}");
    }
    assert_eq!(guard(one, one + SIZE), Some(Vec::new()));
    // Many stores to a block: it is opened.
    quiet();
    for k in 0..20 {
        unsafe { ((one + 128 + k * 4) as *mut u32).write_volatile(7) };
    }
    assert!(writable(one));
    crate::titlewrite::ON_IN_TEST.set(false);
    drop_views(section, &[one, two], SIZE);
    crate::title_memory_section_gone(section);
}

/// Of a page taken before, what is taken again is the kernel's pages
/// written since; where they are not known, all of it.
#[test]
fn memory_its_owner_tells_of_is_answered_without_the_kernel() {
    // No memory is there: nothing may ask the kernel or read it.
    let start = 0x7e00_0000_0000usize;
    let len = 4 * PAGE;
    assert!(own(start, len));
    let (first, pages) = writes(start, start + len, false).expect("answered from the journal");
    assert!(pages.is_empty());
    assert!(asked(start + PAGE, start + 2 * PAGE).is_some());
    // A copy that took its pages at `first` holds all of it.
    let at_first = [first; 4].map(std::sync::atomic::AtomicU64::new);
    assert!(nothing_new_single(start, start + len, start / PAGE, &at_first, 0));

    // Bytes 0x1100..0x2100 of the second page: its parts 1 and 2.
    owner_wrote(start + PAGE + 0x1100, 0x1000);
    let (second, pages) = writes(start, start + len, false).expect("answered from the journal");
    assert_eq!(pages.len(), 1);
    let (page, write) = pages[0];
    assert_eq!(page, start / PAGE + 1);
    assert!(first < write && write < second);
    assert_eq!(parts_written(&[(page, first)]), [0b110]);
    assert!(!nothing_new_single(start, start + len, start / PAGE, &at_first, 0));
    let at_second = [second; 4].map(std::sync::atomic::AtomicU64::new);
    assert!(nothing_new_single(start, start + len, start / PAGE, &at_second, 0));

    // A write across two pages is told of both; a range that is only
    // partly owned is not owned.
    owner_wrote(start + 3 * PAGE - 4, 8);
    let (_, pages) = writes(start, start + len, false).expect("answered from the journal");
    assert_eq!(pages.iter().map(|p| p.0 - start / PAGE).collect::<Vec<_>>(), [1, 2, 3]);
    assert!(!owned(start / PAGE + 3, start / PAGE + 5));

    disown(start);
    assert!(!owned(start / PAGE, start / PAGE + 1));
}

#[test]
fn what_is_taken_again_is_what_was_written() {
    let _one = crate::watch::one_view_test();
    // SAFETY: a fresh write-watched allocation, freed at the end.
    let p = unsafe {
        VirtualAlloc(std::ptr::null(), 4 * PAGE, MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH, PAGE_READWRITE)
    } as usize;
    assert_ne!(p, 0);
    let write = |at: usize| {
        // SAFETY: committed pages of ours.
        unsafe { ((p + at) as *mut u8).write_volatile(1) }
    };
    let tracked = track(p, 4 * PAGE, false).expect("watched");
    // (Other tests' memory was here.)
    (0..4).for_each(|page| write(page * PAGE + 5));
    assert_eq!(tracked.take(p, p + 4 * PAGE), [(p, p + 4 * PAGE)], "never taken");
    assert!(tracked.take(p, p + 4 * PAGE).is_empty());
    write(PAGE + 5000);
    write(PAGE + 8192);
    write(PAGE + 65535);
    write(2 * PAGE);
    assert_eq!(
        tracked.take(p, p + 4 * PAGE),
        [(p + PAGE + 4096, p + PAGE + 3 * 4096), (p + 2 * PAGE - 4096, p + 2 * PAGE + 4096)]
    );
    write(2 * PAGE + 70);
    // Two askings' writes are in what is taken after both.
    assert!(writes(p, p + 4 * PAGE, false).is_some());
    write(2 * PAGE + 9000);
    assert_eq!(tracked.take(p, p + 4 * PAGE), [(p + 2 * PAGE, p + 2 * PAGE + 4096), (p + 2 * PAGE + 8192, p + 2 * PAGE + 12288)]);
    // SAFETY: our allocation.
    unsafe { VirtualFree(p as *mut _, 0, MEM_RELEASE) };
}

/// The set of blocks against another of the same.
#[test]
fn blocks_are_a_set() {
    let (mut set, mut other) = (Blocks::new(), BTreeSet::new());
    let mut seed = 1u64;
    let mut next = |n: usize| {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (seed >> 33) as usize % n
    };
    for round in 0..40_000 {
        // About the ends of pieces and words.
        let block = [0, 63, Blocks::IN_PIECE, 3 * Blocks::IN_PIECE - 70][next(4)] + next(140);
        if next(3) == 0 {
            assert_eq!(set.remove(block), other.remove(&block));
        } else {
            assert_eq!(set.insert(block), other.insert(block));
        }
        assert_eq!(set.contains(block), other.contains(&block));
        if round % 64 == 0 {
            let a = [0, 63, Blocks::IN_PIECE, 3 * Blocks::IN_PIECE - 70][next(4)] + next(140);
            let b = a + [next(10), next(300), 2 * Blocks::IN_PIECE + next(100)][next(3)];
            assert!(set.range(a..b).eq(other.range(a..b).copied()), "{a}..{b}");
            assert!(set.range(a..).eq(other.range(a..).copied()) && set.range(..).eq(other.iter().copied()));
            assert!(set.range(a..=b).eq(other.range(a..=b).copied()));
            assert_eq!(set.len(), other.len());
        }
    }
    assert_eq!(set.range(5..usize::MAX).next(), other.range(5..).next().copied());
}

/// What is known of a block by its bit is so at every view of its page:
/// the write through one takes the bits of all.
#[test]
fn bits_go_at_every_view() {
    let _one = crate::watch::one_view_test();
    const SIZE: usize = 2 * BLOCK;
    let (section, one, two) = two_views(SIZE);
    let ask = |at: usize| writes(at, at + SIZE, true).expect("a view");
    for at in [one, two, one, two] {
        ask(at);
    }
    assert!(published(one, one + SIZE) && published(two, two + SIZE));
    let (before, _) = ask(two);
    // SAFETY: the first view, opened by the handler.
    unsafe { ((one + BLOCK + 8) as *mut u8).write(1) };
    assert!(published(one, one + BLOCK) && published(two, two + BLOCK), "the other block is as it was");
    assert!(!published(one + BLOCK, one + SIZE) && !published(two + BLOCK, two + SIZE));
    let told = |at: usize| ask(at).1.iter().find(|w| w.0 == (at + BLOCK) / PAGE).map_or(0, |w| w.1);
    assert!(told(two) > before && told(one) > before);
    drop_views(section, &[one, two], SIZE);
}

/// While the kernel writes through one view, the same page at another
/// is told as written at every asking, and the first is not guarded.
#[test]
fn what_the_kernel_writes_through_is_not_guarded_for_another_view() {
    let _one = crate::watch::one_view_test();
    let (section, one, two) = two_views(BLOCK);
    let page = one / PAGE;
    assert_eq!(guard(one, one + BLOCK), Some(vec![page]));
    assert_eq!(guard(one, one + BLOCK), Some(Vec::new()));
    let writing = kernel_writing(two, 100);
    for _ in 0..3 {
        assert_eq!(guard(one, one + BLOCK), Some(vec![page]), "the kernel may be writing it");
        assert!(writable(two));
    }
    drop(writing);
    assert_eq!(guard(one, one + BLOCK), Some(vec![page]));
    assert!(!writable(two));
    assert_eq!(guard(one, one + BLOCK), Some(Vec::new()));
    // SAFETY: opened by the handler.
    unsafe { ((two + 8) as *mut u8).write(1) };
    assert_eq!(guard(one, one + BLOCK), Some(vec![page]));
    drop_views(section, &[one, two], BLOCK);
}

/// What shaders wrote, put in past the guards and told at one view, is
/// told at the others, whose copies have not got it; and so is what we
/// wrote while a submission's one asking stands.
#[test]
fn what_is_put_in_beside_the_guards_is_told_at_every_view() {
    let _one = crate::watch::one_view_test();
    let (section, one, two) = two_views(BLOCK);
    writes(two, two + BLOCK, true).expect("a view");
    let (before, _) = writes(two, two + BLOCK, true).expect("a view");
    assert!(published(two, two + BLOCK));
    landed_beside(&[one / 4096 + 3], &[(one + 3 * 4096, 16)]);
    let (_, told) = writes(two, two + BLOCK, true).expect("a view");
    assert!(told.iter().any(|w| w.0 == two / PAGE && w.1 > before), "{told:?} after {before}");
    drop_views(section, &[one, two], BLOCK);
}

/// A view is cut in two by the runtime: until that is done, its pages
/// count as written wherever else they are shown.
#[test]
fn a_view_being_split_leaves_its_pages_unguarded_elsewhere() {
    let _one = crate::watch::one_view_test();
    const SIZE: usize = 3 * BLOCK;
    let (section, one, two) = two_views(SIZE);
    let pages: Vec<usize> = (0..3).map(|k| one / PAGE + k).collect();
    assert_eq!(guard(one, one + SIZE), Some(pages.clone()));
    assert_eq!(guard(one, one + SIZE), Some(Vec::new()));
    let changing = title_memory_remapping();
    title_memory_splitting(two, SIZE);
    title_memory_unmapping(two, SIZE);
    for _ in 0..2 {
        assert_eq!(guard(one, one + SIZE), Some(pages.clone()), "written through the part that stays");
    }
    // The first and last page stay mapped.
    for k in [0, 2] {
        title_memory_remapped(two + k * BLOCK, BLOCK);
        crate::inplace::title_memory_view(two + k * BLOCK, BLOCK, section, (k * BLOCK) as u64);
    }
    drop(changing);
    assert_eq!(guard(one, one + SIZE), Some(pages));
    assert_eq!(guard(one, one + SIZE), Some(Vec::new()));
    assert!(!writable(two) && writable(two + BLOCK) && !writable(two + 2 * BLOCK));
    drop_views(section, &[one, two], SIZE);
}

/// A page shown in more than `MANY_VIEWS` views is guarded at each by
/// itself: the others stay writable, and nothing looks through them all.
#[test]
fn a_page_of_many_views_is_guarded_one_view_at_a_time() {
    let _one = crate::watch::one_view_test();
    let (section, one, two) = two_views(BLOCK);
    let filler = one + (1 << 45);
    for n in 0..MANY_VIEWS {
        crate::inplace::title_memory_view(filler + n * BLOCK, BLOCK, section, 0);
    }
    assert_eq!(guard(one, one + BLOCK), Some(vec![one / PAGE]));
    assert!(writable(two), "another view of it is left alone");
    // SAFETY: the guarded view, opened by the handler.
    unsafe { ((one + 8) as *mut u8).write(1) };
    assert_eq!(guard(one, one + BLOCK), Some(vec![one / PAGE]));
    title_memory_remapped(filler, MANY_VIEWS * BLOCK);
    drop_views(section, &[one, two], BLOCK);
}

/// A write or mapping that runs past the end of the address space (a
/// title's `fread` with a huge count) covers up to the end; the sum used
/// to overflow. Up there no test has guarded blocks.
#[test]
fn ranges_past_the_address_space_end_do_not_overflow() {
    let _one = crate::watch::one_view_test();
    let top = usize::MAX - 16;
    writing(top, PAGE);
    title_memory_remapped(top, usize::MAX);
}

/// A fault that takes no lock opens the view it came through, and tells
/// the page's other views as written: by their bits at once, and at
/// every asking until the next holder of the guards' lock has settled
/// it, which leaves no bit of it behind. Neither view is guarded again
/// before that.
#[test]
fn a_fault_that_takes_no_lock_is_settled_by_the_next_holder() {
    let _one = crate::watch::one_view_test();
    let (section, one, two) = two_views(BLOCK);
    let block = |view: usize| view / BLOCK;
    for view in [one, two, one, two] {
        assert!(writes(view, view + BLOCK, true).is_some());
    }
    assert!(published(one, one + BLOCK) && published(two, two + BLOCK));
    // SAFETY: a view, opened by the handler.
    unsafe { ((two + 8) as *mut u8).write(1) };
    assert!(writable(two) && !writable(one));
    assert!(!published(one, one + BLOCK) && !published(two, two + BLOCK));
    {
        // Settled by whoever took the lock first: this, or another
        // test's thread.
        let mut m = ShardMask::EMPTY;
        m.set(guard_shard(block(one)));
        m.set(guard_shard(block(two)));
        let set = GuardSet::lock(m, false);
        assert!(!unsettled(block(one), block(one) + 1) && !unsettled(block(two), block(two) + 1));
        assert!(!set.for_block(block(two)).protected.contains(block(two)) && !set.for_block(block(two)).clean.contains(block(two)) && !set.for_block(block(one)).clean.contains(block(one)));
        assert!(set.for_block(block(one)).protected.contains(block(one)) && !PROTECTED.any(block(two), block(two) + 1));
    }
    assert_eq!(guard(one, one + BLOCK), Some(vec![block(one)]));
    assert_eq!(guard(two, two + BLOCK), Some(vec![block(two)]));
    assert!(!writable(two) && !writable(one));
    assert_eq!(guard(one, one + BLOCK), Some(Vec::new()));
    assert_eq!(guard(two, two + BLOCK), Some(Vec::new()));
    drop_views(section, &[one, two], BLOCK);
}

/// A late entry of a fault that found the block already writable must not
/// undo a guard taken since: the block stays read-only with its PROTECTED
/// bit and clean notes, and the title's next write still faults into the
/// handler and is reported at the next asking. The other view the fault
/// told as written keeps its guard notes too.
#[test]
fn a_late_fault_leaves_the_guard_taken_since() {
    let _one = crate::watch::one_view_test();
    let (section, one, two) = two_views(BLOCK);
    let block = |view: usize| view / BLOCK;
    assert_eq!(guard(one, one + BLOCK), Some(vec![block(one)]));
    assert_eq!(guard(two, two + BLOCK), Some(vec![block(two)]));
    assert!(!writable(one) && !writable(two));
    {
        let mut m = ShardMask::EMPTY;
        m.set(guard_shard(block(one)));
        m.set(guard_shard(block(two)));
        let set = GuardSet::lock(m, false);
        assert!(set.for_block(block(one)).protected.contains(block(one)) && set.for_block(block(two)).protected.contains(block(two)));
        assert!(set.for_block(block(one)).clean.contains(block(one)) && set.for_block(block(two)).clean.contains(block(two)));
    }
    assert!(PROTECTED.any(block(one), block(one) + 1) && PROTECTED.any(block(two), block(two) + 1));
    assert!(!OPENING.any(block(two), block(two) + 1) && !unsettled(block(two), block(two) + 1));

    // The entry of a fault that found the block already writable, settled
    // after this guard was taken: its own VirtualProtect did not change
    // the protection, so the memory is still read-only. As `open_unlocked`
    // does, tell the other view as written and mark both views beside a
    // guard, clearing PUBLISHED, before queuing the entry.
    assert!(!OPENING.swap_on(block(two)));
    TOLD.set(block(one));
    BESIDE.set(block(one));
    BESIDE.set(block(two));
    PUBLISHED.clear(block(one));
    PUBLISHED.clear(block(two));
    {
        let os = guard_shard(block(one));
        SHARD_PENDING[os].lock().unwrap().clears.push((block(one), false));
        mark_shard_to_settle(os);
        let bs = guard_shard(block(two));
        SHARD_PENDING[bs].lock().unwrap().opened.push(Opened { block: block(two), at: std::time::Instant::now(), had_others: true, hot: None, took: false });
        mark_shard_to_settle(bs);
    }
    assert!(unsettled(block(one), block(one) + 1));
    assert!(unsettled(block(two), block(two) + 1));
    assert!(!writable(two));
    {
        // Whoever takes the lock next settles it: only this entry's bits
        // go; the guard taken since keeps its notes at both views.
        let mut m = ShardMask::EMPTY;
        m.set(guard_shard(block(one)));
        m.set(guard_shard(block(two)));
        let set = GuardSet::lock(m, false);
        assert!(set.for_block(block(two)).protected.contains(block(two)) && set.for_block(block(two)).clean.contains(block(two)));
        assert!(set.for_block(block(one)).protected.contains(block(one)) && set.for_block(block(one)).clean.contains(block(one)));
        assert!(PROTECTED.any(block(two), block(two) + 1) && PROTECTED.any(block(one), block(one) + 1));
        assert!(!TOLD.any(block(one), block(one) + 1));
        assert!(!unsettled(block(one), block(one) + 1));
        assert!(!OPENING.any(block(two), block(two) + 1) && !unsettled(block(two), block(two) + 1));
    }
    assert!(!writable(one) && !writable(two), "the guard taken since is still there");

    // The block is still ours: a genuine fault opens it, and the next
    // asking reports it once and then nothing.
    // SAFETY: the guarded view, opened by the handler.
    unsafe { ((two + 16) as *mut u8).write(2) };
    assert!(writable(two));
    {
        let g = guard_lock(guard_shard(block(two)));
        assert!(!g.protected.contains(block(two)) && !PROTECTED.any(block(two), block(two) + 1));
    }
    assert_eq!(guard(one, one + BLOCK), Some(vec![block(one)]));
    assert_eq!(guard(one, one + BLOCK), Some(Vec::new()));
    drop_views(section, &[one, two], BLOCK);
}

/// What the holders of the lock do with a block a fault is opening
/// without it, before that is settled: it is told as written and left as
/// it is, and another view of its page is not counted read-only for it,
/// nor noted clean or published. Settled, all is as after a fault.
#[test]
fn an_unsettled_block_is_told_and_left_alone() {
    let _one = crate::watch::one_view_test();
    let (section, one, two) = two_views(BLOCK);
    let block = |view: usize| view / BLOCK;
    assert_eq!(guard(one, one + BLOCK), Some(vec![block(one)]));
    assert_eq!(guard(two, two + BLOCK), Some(vec![block(two)]));
    // As the fault does it, up to where it changes the protection.
    assert!(!OPENING.swap_on(block(two)));
    for view in [one, two] {
        BESIDE.set(block(view));
        PUBLISHED.clear(block(view));
    }
    TOLD.set(block(one));
    for _ in 0..2 {
        assert_eq!(guard(one, one + BLOCK), Some(vec![block(one)]));
        assert_eq!(guard(two, two + BLOCK), Some(vec![block(two)]));
        assert!(writes(one, one + BLOCK, true).is_some() && !published(one, one + BLOCK));
        assert!(writes(two, two + BLOCK, true).is_some() && !published(two, two + BLOCK));
        assert!(!writable(two) && !writable(one), "nothing changed");
    }
    assert!(!protect_alias(&mut guard_lock(guard_shard(block(two))), block(two)), "being opened: no guard for another view");
    // The rest of the fault: the view is writable, and the next holder of
    // the lock settles it.
    let mut old = 0;
    // SAFETY: a block we made read-only.
    unsafe { windows_sys::Win32::System::Memory::VirtualProtect(two as *const _, BLOCK, PAGE_READWRITE, &mut old) };
    {
        let os = guard_shard(block(one));
        SHARD_PENDING[os].lock().unwrap().clears.push((block(one), true));
        mark_shard_to_settle(os);
        let bs = guard_shard(block(two));
        SHARD_PENDING[bs].lock().unwrap().opened.push(Opened { block: block(two), at: std::time::Instant::now(), had_others: true, hot: None, took: true });
        mark_shard_to_settle(bs);
    }
    assert_eq!(guard(one, one + BLOCK), Some(vec![block(one)]));
    // Ensure shard of `two` is also settled even if `one` and `two` are in different shards.
    drop(guard_lock(guard_shard(block(two))));
    assert!(!unsettled(block(one), block(one) + 1) && !unsettled(block(two), block(two) + 1));
    assert_eq!(guard(two, two + BLOCK), Some(vec![block(two)]));
    assert!(!writable(two) && !writable(one));
    assert_eq!(guard(one, one + BLOCK), Some(Vec::new()));
    assert_eq!(guard(two, two + BLOCK), Some(Vec::new()));
    drop_views(section, &[one, two], BLOCK);
}

/// Threads write the same guarded blocks at once, through both views of
/// their pages, most with faults that take no lock: one opens a block, the
/// others go on behind it, and the asking at each view after the writes
/// tells them.
#[test]
fn faults_at_once_on_one_block_all_go_on() {
    let _one = crate::watch::one_view_test();
    const THREADS: usize = 8;
    const ROUNDS: usize = 100;
    let (section, one, two) = two_views(2 * BLOCK);
    let barrier = std::sync::Barrier::new(THREADS + 1);
    let mut missed = None;
    std::thread::scope(|s| {
        for t in 0..THREADS {
            let barrier = &barrier;
            s.spawn(move || {
                for round in 0..ROUNDS {
                    barrier.wait();
                    let view = if (round + t) % 3 == 0 { two } else { one };
                    // SAFETY: a word of a view, this thread's own.
                    unsafe { ((view + round % 2 * BLOCK + t * 8) as *mut u64).write_volatile(round as u64) };
                    barrier.wait();
                }
            });
        }
        let mut last = [[0u64; 2]; 2];
        for round in 0..ROUNDS {
            barrier.wait();
            barrier.wait();
            let k = round % 2;
            for (v, view) in [one, two].into_iter().enumerate() {
                let (now, written) = writes(view, view + 2 * BLOCK, true).expect("a view");
                let number = written.iter().find(|w| w.0 == view / PAGE + k).map_or(0, |w| w.1);
                // (Not asserted here: the writers would wait at the
                // barrier for good.)
                if number <= last[v][k] && missed.is_none() {
                    missed = Some(format!("round {round}, view {v}: {number} is not after {}", last[v][k]));
                }
                last[v] = [now; 2];
            }
        }
    });
    assert_eq!(missed, None);
    drop_views(section, &[one, two], 2 * BLOCK);
}

/// Concurrent out-of-lock `VirtualProtect` (`VICTORY_GUARD_UNLOCKED_VP`),
/// `open_range`, `kernel_writing`, and write faults across aliased multi-block
/// views must never deadlock, leave `PENDING_PROTECT` leaked, or re-protect a
/// block while `kernel_writing` holds it open.
#[test]
fn unlocked_vp_concurrent_guard_open_and_kernel_writing_never_leaks_readonly() {
    let _one = crate::watch::one_view_test();
    const BLOCKS: usize = 8;
    const SIZE: usize = BLOCKS * BLOCK;
    let (section, one, two) = two_views(SIZE);
    let stop = std::sync::atomic::AtomicBool::new(false);
    let kernel_saw_ro = std::sync::atomic::AtomicBool::new(false);

    std::thread::scope(|s| {
        for tid in 0..3 {
            let stop = &stop;
            s.spawn(move || {
                let mut i = 0usize;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    let view = if (i + tid).is_multiple_of(2) { one } else { two };
                    let lo = (i % BLOCKS) * BLOCK;
                    let len = ((i % 4) + 1).min(BLOCKS - (i % BLOCKS)) * BLOCK;
                    let _ = ensure_asked(view + lo, view + lo + len, true);
                    i += 1;
                }
            });
        }
        // Writer thread faulting on both views concurrently with out-of-lock VP.
        {
            let stop = &stop;
            s.spawn(move || {
                let mut i = 0usize;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    let view = if i.is_multiple_of(2) { one } else { two };
                    let off = (i % BLOCKS) * BLOCK + 64;
                    // SAFETY: committed mapped view memory; VEH opens our guards.
                    unsafe { ((view + off) as *mut u64).write_volatile(i as u64) };
                    i += 1;
                }
            });
        }
        // Main thread hammers `kernel_writing` + `open_range` and verifies
        // that blocks stay writable throughout every `kernel_writing` scope.
        for round in 0usize..120 {
            let view = if round.is_multiple_of(2) { one } else { two };
            let b = round % BLOCKS;
            let addr = view + b * BLOCK;
            let _kw = kernel_writing(addr, BLOCK);
            if !writable(addr) {
                kernel_saw_ro.store(true, std::sync::atomic::Ordering::Relaxed);
                break;
            }
            // SAFETY: guaranteed writable while `_kw` is alive.
            unsafe { ((addr + 128) as *mut u64).write_volatile(round as u64) };
            if !writable(addr) {
                kernel_saw_ro.store(true, std::sync::atomic::Ordering::Relaxed);
                break;
            }
            drop(_kw);
            open_range(one, one + SIZE, false);
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
    });

    assert!(!kernel_saw_ro.load(std::sync::atomic::Ordering::Relaxed), "kernel_writing observed PAGE_READONLY");
    open_range(one, one + SIZE, false);
    open_range(two, two + SIZE, false);
    for view in [one, two] {
        let first = view / BLOCK;
        assert!(!PENDING_PROTECT.any(first, first + BLOCKS), "no leaked PENDING_PROTECT bits");
        assert!(!PROTECTED.any(first, first + BLOCKS), "no leaked PROTECTED bits");
        for b in 0..BLOCKS {
            assert!(writable(view + b * BLOCK), "block {b} still read-only after open_range");
        }
    }
    drop_views(section, &[one, two], SIZE);
}

/// Synthetic release benchmark measuring same-shard contention throughput and
/// mutex wait time (`glock`) for out-of-lock batched `VirtualProtect`
/// (`VICTORY_GUARD_UNLOCKED_VP=0` vs `1`).
///
/// Run matched A/B in release mode:
/// `$env:VICTORY_PROF_REFRESH="1"; $env:VICTORY_GUARD_UNLOCKED_VP="0"; cargo test --release -p victory-gpu watch::tests::bench_watch_guard_throughput -- --ignored --nocapture`
/// `$env:VICTORY_PROF_REFRESH="1"; $env:VICTORY_GUARD_UNLOCKED_VP="1"; cargo test --release -p victory-gpu watch::tests::bench_watch_guard_throughput -- --ignored --nocapture`
#[test]
#[ignore = "benchmark"]
fn bench_watch_guard_throughput() {
    let _one = crate::watch::one_view_test();
    let unlocked = unlocked_vp();

    const BLOCKS_PER_PAIR: usize = 32;
    const PAIR_BYTES: usize = BLOCKS_PER_PAIR * BLOCK;
    let (section, one, two) = two_views(PAIR_BYTES);
    let _ = wprof_take();
    let _ = pcov_prof_take();

    const ROUNDS: usize = 200;
    const GUARD_THREADS: usize = 4;
    let stop = std::sync::atomic::AtomicBool::new(false);
    let done_guards = std::sync::atomic::AtomicUsize::new(0);
    let writer_ns = std::sync::atomic::AtomicU64::new(0);
    let writer_rounds = std::sync::atomic::AtomicU64::new(0);
    let mut round_us = vec![0u64; ROUNDS];
    let round_us_ptr = round_us.as_mut_ptr() as usize;

    let barrier = std::sync::Barrier::new(GUARD_THREADS);
    std::thread::scope(|s| {
        for w in 0..2usize {
            let stop = &stop;
            let writer_ns = &writer_ns;
            let writer_rounds = &writer_rounds;
            s.spawn(move || {
                let mut iter = 0u64;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    let wt = std::time::Instant::now();
                    let view = if (iter as usize + w).is_multiple_of(2) { one } else { two };
                    for b in (w..BLOCKS_PER_PAIR).step_by(2) {
                        // SAFETY: committed mapped view; VEH opens our read-only guards.
                        unsafe { ((view + b * BLOCK + 64) as *mut u64).write_volatile(iter) };
                    }
                    writer_ns.fetch_add(wt.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
                    writer_rounds.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    iter += 1;
                    std::thread::yield_now();
                }
            });
        }
        for t in 0..GUARD_THREADS {
            let barrier = &barrier;
            let done_guards = &done_guards;
            let stop = &stop;
            s.spawn(move || {
                REST_IN_TEST.set(std::time::Duration::ZERO);
                let slice_lo = one + t * 8 * BLOCK;
                let slice_hi = slice_lo + 8 * BLOCK;
                for r in 0..ROUNDS {
                    barrier.wait();
                    let t0 = std::time::Instant::now();
                    for _ in 0..4 {
                        let _ = ensure_asked(slice_lo, slice_hi, true);
                    }
                    barrier.wait();
                    if t == 0 {
                        // SAFETY: `r < ROUNDS` written exclusively by thread 0.
                        unsafe { *(round_us_ptr as *mut u64).add(r) = t0.elapsed().as_micros() as u64 };
                    }
                }
                if done_guards.fetch_add(1, std::sync::atomic::Ordering::AcqRel) + 1 == GUARD_THREADS {
                    stop.store(true, std::sync::atomic::Ordering::Release);
                }
            });
        }
    });
    let wp = wprof_take();
    let pc = pcov_prof_take();
    round_us.sort_unstable();
    let avg_us = round_us.iter().sum::<u64>() as f64 / ROUNDS as f64;
    let wr = writer_rounds.load(std::sync::atomic::Ordering::Relaxed).max(1);
    let w_us = writer_ns.load(std::sync::atomic::Ordering::Relaxed) as f64 / 1000.0 / wr as f64;
    println!(
        "[A1_same_shard_plain] unlocked_vp={unlocked} | guard_round: avg={avg_us:.1}us p50={}us p95={}us p99={}us | glock={:.1}us/r prot={:.1}us/r pcov_vp={:.1}calls/{:.1}us/r | writer={w_us:.1}us/round ({wr} rounds)",
        round_us[ROUNDS / 2],
        round_us[(ROUNDS * 95) / 100],
        round_us[(ROUNDS * 99) / 100],
        wp[1] as f64 / 1000.0 / ROUNDS as f64,
        wp[2] as f64 / 1000.0 / ROUNDS as f64,
        pc[1] as f64 / ROUNDS as f64,
        pc[2] as f64 / 1000.0 / ROUNDS as f64,
    );
    drop_views(section, &[one, two], PAIR_BYTES);
}

#[test]
fn scoped_hot_diff_rests_only_for_diff_eligible_and_vetoes_on_non_diff_overlap() {
    let _serial = one_view_test();
    let block = 0x7_0000usize;
    let start = block * BLOCK;
    let end = start + BLOCK;
    clear_diff_blocks(block, block + 1);
    assert!(!block_hot_diff_eligible(block));

    // Only pure `can_diff_guarded()` ownership makes a block eligible.
    note_shadow_diff_guarded(start, end, true);
    assert!(block_hot_diff_eligible(block));
    assert!(alias_views_non_diff_free(&[start, start + BLOCK]));

    // 2-fault hysteresis: first fault does NOT trigger hot_diff rest; rapid
    // second fault starts the 50 ms scoped rest.
    let prev = HOT_DIFF_IN_TEST.replace(std::time::Duration::from_millis(50));
    let mut g = Guards::new();
    let t0 = std::time::Instant::now();
    g.opened_at(block, t0, None);
    assert!(!g.rests_for_diff(block, std::time::Duration::ZERO), "single fault must re-protect immediately");
    g.opened_at(block, t0 + std::time::Duration::from_millis(5), None);
    assert!(g.rests_for_diff(block, std::time::Duration::ZERO), "rapid repeat fault must rest for diff_guarded");
    assert!(!g.rests(block, std::time::Duration::ZERO), "standard non-diff rest must remain unaffected");
    HOT_DIFF_IN_TEST.set(prev);

    // Any overlapping non-diff (non-carded or changes_only) shadow vetoes immediately.
    note_shadow_diff_guarded(start, end, false);
    assert!(!block_hot_diff_eligible(block));
    assert!(!alias_views_non_diff_free(&[start + BLOCK, start]));

    // Clearing on remap resets both bitsets cleanly.
    clear_diff_blocks(block, block + 1);
    assert!(!block_hot_diff_eligible(block));
    assert!(alias_views_non_diff_free(&[start]));
}

/// Helper: computes `(median_ns, p95_ns, iqr_ns)` from a slice of sample durations in ns.
fn perf_screen_stats(samples: &mut [u64]) -> (u64, u64, u64) {
    samples.sort_unstable();
    let n = samples.len();
    let q25 = samples[n / 4];
    let q75 = samples[(n * 3) / 4];
    (samples[n / 2], samples[(n * 95) / 100], q75.saturating_sub(q25))
}

/// Pre-screen 1: Multi-stripe (16 MiB = 256 × 64 KiB blocks across 4 stripes)
/// view-memory dirty re-guarding (`guard_and_commit`), modeling PID 16440
/// `WATCH_SUM` (`prot 11.9 ms + glock 4.1 ms`).
#[test]
#[ignore = "perf-screen"]
fn perf_screen_guard_multistripe_dirty() {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Memory::{CreateFileMappingW, FILE_MAP_WRITE, MapViewOfFile, UnmapViewOfFile};

    let _serial = one_view_test();
    REST_IN_TEST.set(std::time::Duration::ZERO);
    const BLOCKS: usize = 256; // 16 MiB across 4 x 4 MiB stripes
    const BYTES: usize = BLOCKS * BLOCK;
    const WARMUP: usize = 10;
    const SAMPLES: usize = 40;

    // SAFETY: pagefile section of 16 MiB mapped read-write, unmapped below.
    let (section, view) = unsafe {
        let section = CreateFileMappingW(
            INVALID_HANDLE_VALUE,
            std::ptr::null(),
            PAGE_READWRITE,
            0,
            BYTES as u32,
            std::ptr::null(),
        );
        assert!(!section.is_null());
        let view = MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, BYTES);
        assert!(!view.Value.is_null());
        (section, view)
    };
    let start = view.Value as usize;
    let end = start + BYTES;
    // Initial guard to register as view and protect all 256 blocks.
    assert!(guard_and_commit(start, end).is_some());

    let mut samples = Vec::with_capacity(SAMPLES);
    for iter in 0..(WARMUP + SAMPLES) {
        // Fault-open every block across all 4 stripes (simulating contiguous dirty buffer).
        for b in 0..BLOCKS {
            // SAFETY: within our 16 MiB mapped view; VEH opens each block cleanly.
            unsafe { ((start + b * BLOCK) as *mut u8).write_volatile((iter & 0xff) as u8) };
        }
        let t0 = std::time::Instant::now();
        let now = std::hint::black_box(guard_and_commit(start, end)).expect("view");
        let ns = t0.elapsed().as_nanos() as u64;
        if iter >= WARMUP {
            samples.push(ns);
        }
        // Correctness: every block must be published, read-only, and have epoch >= now (or <= now and > 0).
        assert!(published(start, end), "range must be published after guard_and_commit");
        assert!(!writable(start) && !writable(end - BLOCK), "blocks must be read-only");
        assert!(WRITTEN_EPOCHS.get(start / PAGE) != 0 && WRITTEN_EPOCHS.get(end / PAGE - 1) != 0);
        assert!(now > 0);
    }

    let (p50, p95, iqr) = perf_screen_stats(&mut samples);
    println!(
        "[perf-screen] guard_multistripe_dirty (16MiB/256blk/4stripes): p50={:.1}us ({:.1}ns/blk) p95={:.1}us iqr={:.1}us",
        p50 as f64 / 1e3,
        p50 as f64 / BLOCKS as f64,
        p95 as f64 / 1e3,
        iqr as f64 / 1e3,
    );

    title_memory_unmapping(start, BYTES);
    // SAFETY: our mapped view and section handle.
    unsafe {
        UnmapViewOfFile(view);
        CloseHandle(section);
    }
}

/// Pre-screen 2: Single-stripe aliased view re-guarding (2 MiB section mapped
/// at two addresses registered in `crate::inplace`), modeling same-shard and
/// cross-shard alias `VirtualProtect` + `guard_lock` overhead.
#[test]
#[ignore = "perf-screen"]
fn perf_screen_guard_aliased_views() {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Memory::{CreateFileMappingW, FILE_MAP_WRITE, MapViewOfFile, UnmapViewOfFile};

    let _serial = one_view_test();
    REST_IN_TEST.set(std::time::Duration::ZERO);
    const BLOCKS: usize = 32; // 2 MiB
    const BYTES: usize = BLOCKS * BLOCK;
    const WARMUP: usize = 10;
    const SAMPLES: usize = 40;

    // SAFETY: 2 MiB pagefile section mapped at two virtual addresses.
    let (section, v1, v2) = unsafe {
        let section = CreateFileMappingW(
            INVALID_HANDLE_VALUE,
            std::ptr::null(),
            PAGE_READWRITE,
            0,
            BYTES as u32,
            std::ptr::null(),
        );
        assert!(!section.is_null());
        let v1 = MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, BYTES);
        let v2 = MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, BYTES);
        assert!(!v1.Value.is_null() && !v2.Value.is_null());
        (section, v1, v2)
    };
    let a1 = v1.Value as usize;
    let a2 = v2.Value as usize;
    crate::inplace::title_memory_view(a1, BYTES, section as usize, 0);
    crate::inplace::title_memory_view(a2, BYTES, section as usize, 0);

    assert!(guard_and_commit(a1, a1 + BYTES).is_some());
    assert!(!writable(a1) && !writable(a2), "both primary and alias must be guarded");

    let mut samples = Vec::with_capacity(SAMPLES);
    for iter in 0..(WARMUP + SAMPLES) {
        // Write through alias `a2` (fault-opening both `a2` and invalidating `a1`),
        // plus write through `a1` so both primary and alias need re-protecting.
        for b in 0..BLOCKS {
            // SAFETY: within our mapped views.
            unsafe {
                ((a2 + b * BLOCK) as *mut u8).write_volatile((iter & 0xff) as u8);
                ((a1 + b * BLOCK) as *mut u8).write_volatile(((iter + 1) & 0xff) as u8);
            }
        }
        let t0 = std::time::Instant::now();
        let now = std::hint::black_box(guard_and_commit(a1, a1 + BYTES)).expect("aliased view");
        let ns = t0.elapsed().as_nanos() as u64;
        if iter >= WARMUP {
            samples.push(ns);
        }
        assert!(now > 0);
        assert!(!writable(a1) && !writable(a2), "both views must be read-only after guard");
        assert!(published(a1, a1 + BYTES), "primary must be published after covering alias");
    }

    let (p50, p95, iqr) = perf_screen_stats(&mut samples);
    println!(
        "[perf-screen] guard_aliased_views (2MiB/32blk, same_shard={}): p50={:.1}us ({:.1}ns/blk) p95={:.1}us iqr={:.1}us",
        guard_shard(a1 / BLOCK) == guard_shard(a2 / BLOCK),
        p50 as f64 / 1e3,
        p50 as f64 / BLOCKS as f64,
        p95 as f64 / 1e3,
        iqr as f64 / 1e3,
    );

    title_memory_unmapping(a1, BYTES);
    title_memory_unmapping(a2, BYTES);
    // SAFETY: our mapped views and section handle.
    unsafe {
        UnmapViewOfFile(v2);
        UnmapViewOfFile(v1);
        CloseHandle(section);
    }
}

/// Pre-screen 3: `published_after_tell` + `lockfree_known_epoch` + `nothing_new_with`
/// hot path over 22,892 items/frame (95% single-page, 5% multi-page), modeling
/// PID 16440's per-frame refresh sifting workload.
#[test]
#[ignore = "perf-screen"]
fn perf_screen_published_and_known_hotpath() {
    let _serial = one_view_test();
    const ITEMS: usize = 22_892;
    const WARMUP: usize = 10;
    const SAMPLES: usize = 40;

    let base_page = 0x10_0000usize;
    let total_pages = 4096usize;
    PUBLISHED.set_range(base_page, base_page + total_pages);
    BESIDE.clear_all(base_page, base_page + total_pages);
    advance_journal_committed(next_asking());
    let committed = JOURNAL_COMMITTED.load(std::sync::atomic::Ordering::Acquire);
    let copied_at: Vec<std::sync::atomic::AtomicU64> =
        (0..total_pages).map(|_| std::sync::atomic::AtomicU64::new(committed)).collect();
    let ahead: Vec<(usize, usize)> = vec![(base_page + total_pages, base_page + total_pages + 1024)];

    let mut ranges = Vec::with_capacity(ITEMS);
    for i in 0..ITEMS {
        let p = base_page + ((i * 37) % (total_pages - 8));
        let len_pages = if i % 20 == 0 { 4 } else { 1 };
        ranges.push((p * PAGE, (p + len_pages) * PAGE));
    }

    let mut samples = Vec::with_capacity(SAMPLES);
    for iter in 0..(WARMUP + SAMPLES) {
        let t0 = std::time::Instant::now();
        let mut hits = 0usize;
        for &(s, e) in &ranges {
            if lockfree_known_epoch(&ahead, s, e).is_some()
                && nothing_new_with(&ahead, s, e, base_page, &copied_at, 0)
            {
                hits += 1;
            }
        }
        let ns = t0.elapsed().as_nanos() as u64;
        assert_eq!(std::hint::black_box(hits), ITEMS);
        if iter >= WARMUP {
            samples.push(ns);
        }
    }

    PUBLISHED.clear_all(base_page, base_page + total_pages);
    let (p50, p95, iqr) = perf_screen_stats(&mut samples);
    println!(
        "[perf-screen] published_and_known_hotpath ({ITEMS} items/f): p50={:.1}us ({:.1}ns/item) p95={:.1}us iqr={:.1}us",
        p50 as f64 / 1e3,
        p50 as f64 / ITEMS as f64,
        p95 as f64 / 1e3,
        iqr as f64 / 1e3,
    );
}

/// Pre-screen 4: `ask_once` input filtering, dedup, region-merging, and
/// `GetWriteWatch` over 2,500 ranges (with 40% adjacent duplicates, 50%
/// published view blocks, 10% write-watched pages).
#[test]
#[ignore = "perf-screen"]
fn perf_screen_ask_once_filtering() {
    let _sub = one_submission_test();
    const WARMUP: usize = 10;
    const SAMPLES: usize = 40;

    // SAFETY: 4 MiB write-watched allocation freed below.
    let ww = unsafe {
        VirtualAlloc(
            std::ptr::null(),
            64 * PAGE,
            MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH,
            PAGE_READWRITE,
        )
    } as usize;
    assert_ne!(ww, 0);
    let _ = writes(ww, ww + 64 * PAGE, false).expect("watched");

    let pub_base = 0x20_0000usize;
    PUBLISHED.set_range(pub_base, pub_base + 512);
    BESIDE.clear_all(pub_base, pub_base + 512);

    let mut ranges = Vec::with_capacity(2500);
    for i in 0..2500 {
        match i % 10 {
            0..=3 => {
                // 40% adjacent duplicates on published view blocks
                let p = pub_base + ((i / 4) % 256);
                ranges.push((p * PAGE, (p + 1) * PAGE));
            }
            4..=8 => {
                // 50% distinct published view blocks
                let p = pub_base + (i % 512);
                ranges.push((p * PAGE, (p + 1) * PAGE));
            }
            _ => {
                // 10% write-watched ranges covering all 64 pages
                let p = ww / PAGE + ((i / 10) % 64);
                ranges.push((p * PAGE, (p + 1) * PAGE));
            }
        }
    }

    let mut samples = Vec::with_capacity(SAMPLES);
    for iter in 0..(WARMUP + SAMPLES) {
        let dirty_idx = iter % 64;
        // SAFETY: committed write-watched page.
        unsafe { ((ww + dirty_idx * PAGE) as *mut u8).write_volatile((iter & 0xff) as u8) };
        let before = WRITTEN_EPOCHS.get(ww / PAGE + dirty_idx);
        let t0 = std::time::Instant::now();
        ask_once(std::hint::black_box(&ranges));
        let ns = t0.elapsed().as_nanos() as u64;
        let after = WRITTEN_EPOCHS.get(ww / PAGE + dirty_idx);
        ask_once_end();
        assert!(after > before, "dirty write-watched page must be recorded");
        if iter >= WARMUP {
            samples.push(ns);
        }
    }

    PUBLISHED.clear_all(pub_base, pub_base + 512);
    // SAFETY: our allocation.
    unsafe { VirtualFree(ww as *mut _, 0, MEM_RELEASE) };

    let (p50, p95, iqr) = perf_screen_stats(&mut samples);
    println!(
        "[perf-screen] ask_once_filtering (2500 ranges): p50={:.1}us p95={:.1}us iqr={:.1}us",
        p50 as f64 / 1e3,
        p95 as f64 / 1e3,
        iqr as f64 / 1e3,
    );
}

/// Pre-screen 5: `ahead_gap` sweep (1 MiB vs 2 MiB vs 4 MiB) on a 64 MiB
/// `MEM_WRITE_WATCH` reservation with 22 dirty clusters spaced 1.5–3 MiB apart
/// (modeling `24124.log` `kok=440/4.21ms` = ~22 calls/submission).
#[test]
#[ignore = "perf-screen"]
fn perf_screen_ahead_gap_tuning() {
    let _sub = one_submission_test();
    const TOTAL_PAGES: usize = 1024; // 64 MiB
    const WARMUP: usize = 8;
    const SAMPLES: usize = 30;

    // SAFETY: 64 MiB write-watched allocation freed below.
    let base = unsafe {
        VirtualAlloc(
            std::ptr::null(),
            TOTAL_PAGES * PAGE,
            MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH,
            PAGE_READWRITE,
        )
    } as usize;
    assert_ne!(base, 0);
    // Clear initial write-watch bits & register watched region.
    let _ = writes(base, base + TOTAL_PAGES * PAGE, false).expect("watched");

    // 22 clusters of 2 pages each spaced ~44 pages (2.75 MiB) apart across 64 MiB.
    let mut pieces: Vec<(usize, usize)> = Vec::new();
    for c in 0..22 {
        let p = base / PAGE + c * 44;
        pieces.push((p, p + 2));
    }
    let regions = WATCHED_REGIONS.read().unwrap_or_else(|e| e.into_inner()).clone();

    for gap_mb in [1usize, 2, 4] {
        let gap_pages = (gap_mb << 20) / PAGE;
        let mut samples = Vec::with_capacity(SAMPLES);
        let mut call_count = 0usize;
        for iter in 0..(WARMUP + SAMPLES) {
            // Dirty 1 page in every cluster.
            for &(p, _) in &pieces {
                // SAFETY: committed write-watched memory.
                unsafe { ((p * PAGE) as *mut u8).write_volatile((iter & 0xff) as u8) };
            }
            let t0 = std::time::Instant::now();
            let mut runs = Vec::new();
            let mut i = 0;
            while i < pieces.len() {
                let first = pieces[i].0;
                let mut last = pieces[i].1;
                let mut k = i + 1;
                while k < pieces.len() && can_merge_ask_run(&regions, first, last, pieces[k].0, pieces[k].1, gap_pages) {
                    last = last.max(pieces[k].1);
                    k += 1;
                }
                runs.push((i, k));
                i = k;
            }
            let mut asked = Vec::new();
            let mut written = Vec::new();
            for &(i, k) in &runs {
                ask_run_all(&pieces[i..k], &mut asked, &mut written);
            }
            let ns = t0.elapsed().as_nanos() as u64;
            call_count = runs.len();
            assert_eq!(std::hint::black_box(written.len()), pieces.len(), "every dirty cluster must be reported");
            if iter >= WARMUP {
                samples.push(ns);
            }
        }
        let (p50, p95, iqr) = perf_screen_stats(&mut samples);
        println!(
            "[perf-screen] ahead_gap={gap_mb}MiB (runs={call_count}/sub): p50={:.1}us p95={:.1}us iqr={:.1}us",
            p50 as f64 / 1e3,
            p95 as f64 / 1e3,
            iqr as f64 / 1e3,
        );
    }

    // SAFETY: our allocation.
    unsafe { VirtualFree(base as *mut _, 0, MEM_RELEASE) };
}

/// Pre-screen 6: Guaranteed same-shard aliased view re-guarding (two 1 MiB views
/// of a 1 MiB section placed inside the SAME 4 MiB aligned placeholder shard),
/// directly measuring Pass-1 same-shard alias VP coalescing (3 locks -> 2 locks).
#[test]
#[ignore = "perf-screen"]
fn perf_screen_guard_same_shard_aliased() {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Memory::{
        CreateFileMappingW, MEM_PRESERVE_PLACEHOLDER, MEM_REPLACE_PLACEHOLDER, MEM_RESERVE_PLACEHOLDER,
        MapViewOfFile3, PAGE_NOACCESS, UnmapViewOfFile2, VirtualAlloc2,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    let _serial = one_view_test();
    REST_IN_TEST.set(std::time::Duration::ZERO);
    const BLOCKS: usize = 16; // 1 MiB
    const BYTES: usize = BLOCKS * BLOCK;
    const SHARD_BYTES: usize = 64 * BLOCK; // 4 MiB
    const WARMUP: usize = 10;
    const SAMPLES: usize = 40;

    // Reserve an 8 MiB placeholder so we can pick a 4 MiB-aligned shard inside it.
    // SAFETY: fresh placeholder & 1 MiB section freed below.
    let (ph, section, a1, a2, v1, v2) = unsafe {
        let ph = VirtualAlloc2(
            GetCurrentProcess(),
            std::ptr::null(),
            2 * SHARD_BYTES,
            MEM_RESERVE | MEM_RESERVE_PLACEHOLDER,
            PAGE_NOACCESS,
            std::ptr::null_mut(),
            0,
        ) as usize;
        assert_ne!(ph, 0);
        let shard_base = (ph + SHARD_BYTES - 1) & !(SHARD_BYTES - 1);
        let a1 = shard_base;
        let a2 = shard_base + BYTES;
        assert_eq!(guard_shard(a1 / BLOCK), guard_shard(a2 / BLOCK), "must share shard");
        // Split placeholder around `a1` and `a2`.
        if a1 > ph {
            assert_ne!(VirtualFree(ph as *mut _, a1 - ph, MEM_RELEASE | MEM_PRESERVE_PLACEHOLDER), 0);
        }
        assert_ne!(VirtualFree(a1 as *mut _, BYTES, MEM_RELEASE | MEM_PRESERVE_PLACEHOLDER), 0);
        assert_ne!(VirtualFree(a2 as *mut _, BYTES, MEM_RELEASE | MEM_PRESERVE_PLACEHOLDER), 0);
        let section = CreateFileMappingW(
            INVALID_HANDLE_VALUE,
            std::ptr::null(),
            PAGE_READWRITE,
            0,
            BYTES as u32,
            std::ptr::null(),
        );
        assert!(!section.is_null());
        let v1 = MapViewOfFile3(section, GetCurrentProcess(), a1 as *const _, 0, BYTES, MEM_REPLACE_PLACEHOLDER, PAGE_READWRITE, std::ptr::null_mut(), 0);
        let v2 = MapViewOfFile3(section, GetCurrentProcess(), a2 as *const _, 0, BYTES, MEM_REPLACE_PLACEHOLDER, PAGE_READWRITE, std::ptr::null_mut(), 0);
        assert_eq!(v1.Value as usize, a1);
        assert_eq!(v2.Value as usize, a2);
        (ph, section, a1, a2, v1, v2)
    };
    crate::inplace::title_memory_view(a1, BYTES, section as usize, 0);
    crate::inplace::title_memory_view(a2, BYTES, section as usize, 0);

    assert!(guard_and_commit(a1, a1 + BYTES).is_some());
    assert!(!writable(a1) && !writable(a2));

    // Honest 8-thread contended A/B: 8 workers concurrently guard 8 disjoint
    // 2-block aliased slices inside the SAME 4 MiB guard shard (modeling 8
    // `victory-wide` threads contending on `GUARDS[s]`).
    const THREADS: usize = 8;
    const SLICE_BLOCKS: usize = BLOCKS / THREADS; // 2 blocks per thread
    const SLICE_BYTES: usize = SLICE_BLOCKS * BLOCK;

    let run_8thr = || -> (u64, u64, u64) {
        let mut samples = Vec::with_capacity(SAMPLES);
        let barrier = std::sync::Barrier::new(THREADS + 1);
        let stop = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|sc| {
            for t in 0..THREADS {
                let barrier = &barrier;
                let stop = &stop;
                sc.spawn(move || {
                    REST_IN_TEST.set(std::time::Duration::ZERO);
                    let lo = a1 + t * SLICE_BYTES;
                    let hi = lo + SLICE_BYTES;
                    loop {
                        barrier.wait();
                        if stop.load(std::sync::atomic::Ordering::Acquire) {
                            break;
                        }
                        let now = std::hint::black_box(guard_and_commit(lo, hi)).expect("same-shard aliased");
                        assert!(now > 0);
                        barrier.wait();
                    }
                });
            }
            for iter in 0..(WARMUP + SAMPLES) {
                for b in 0..BLOCKS {
                    // SAFETY: mapped views; VEH opens cleanly.
                    unsafe {
                        ((a2 + b * BLOCK) as *mut u8).write_volatile((iter & 0xff) as u8);
                        ((a1 + b * BLOCK) as *mut u8).write_volatile(((iter + 1) & 0xff) as u8);
                    }
                }
                let t0 = std::time::Instant::now();
                barrier.wait(); // release all 8 workers concurrently
                barrier.wait(); // wait for all 8 workers to finish
                let ns = t0.elapsed().as_nanos() as u64;
                assert!(!writable(a1) && !writable(a2), "both primary and same-shard alias must be read-only");
                assert!(published(a1, a1 + BYTES), "all blocks must be published");
                if iter >= WARMUP {
                    samples.push(ns);
                }
            }
            stop.store(true, std::sync::atomic::Ordering::Release);
            barrier.wait();
        });
        perf_screen_stats(&mut samples)
    };

    let (p50, p95, iqr) = run_8thr();
    println!(
        "[perf-screen] guard_same_shard_aliased (8-thr contended, 1MiB/16blk, same_shard=true): p50={:.1}us p95={:.1}us iqr={:.1}us",
        p50 as f64 / 1e3,
        p95 as f64 / 1e3,
        iqr as f64 / 1e3,
    );

    title_memory_unmapping(a1, BYTES);
    title_memory_unmapping(a2, BYTES);
    // SAFETY: unmap views and release placeholders + section.
    unsafe {
        UnmapViewOfFile2(GetCurrentProcess(), v1, MEM_PRESERVE_PLACEHOLDER);
        UnmapViewOfFile2(GetCurrentProcess(), v2, MEM_PRESERVE_PLACEHOLDER);
        if a1 > ph {
            VirtualFree(ph as *mut _, 0, MEM_RELEASE);
        }
        VirtualFree(a1 as *mut _, 0, MEM_RELEASE);
        VirtualFree(a2 as *mut _, 0, MEM_RELEASE);
        VirtualFree((a2 + BYTES) as *mut _, 0, MEM_RELEASE);
        CloseHandle(section);
    }
}

/// Pre-screen 7 (Wave 5 `#168`/`#174`): Honest 8-thread `VirtualProtect`-contended
/// A/B comparison of:
/// - **Candidate A**: `GetWriteWatch(0)` shared-lock probe on clean-likely runs
///   (falling back to `GetWriteWatch(RESET)` if `count > 0`) vs unconditional
///   `GetWriteWatch(RESET)` across 22 runs (4 dirty × 16 4KiB pages, 18 clean).
/// - **Candidate B**: Idle-window `victory-ask` pre-drain of hot pages before
///   `ask_first` vs cold `ask_once` resetting all 256 dirty 4KiB pages on the
///   critical path.
#[test]
#[ignore = "perf-screen"]
fn perf_screen_wave5_askw_candidates() {
    use windows_sys::Win32::System::Memory::{GetWriteWatch, PAGE_READONLY, VirtualProtect};
    const WRITE_WATCH_FLAG_RESET: u32 = 1;
    const RUNS: usize = 22;
    const RUN_BYTES: usize = 16 * PAGE; // 1 MiB per run (256 x 4 KiB pages)
    const WARMUP: usize = 8;
    const SAMPLES: usize = 30;

    let _sub = one_submission_test();

    // Allocate 22 independent 1 MiB write-watched runs + 8 private buffers for
    // background `VirtualProtect` working-set lock contention.
    let mut ww_runs: Vec<usize> = Vec::with_capacity(RUNS);
    for _ in 0..RUNS {
        // SAFETY: fresh write-watched allocation freed below.
        let p = unsafe {
            VirtualAlloc(
                std::ptr::null(),
                RUN_BYTES,
                MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH,
                PAGE_READWRITE,
            )
        } as usize;
        assert_ne!(p, 0);
        ww_runs.push(p);
    }
    let mut vp_bufs: Vec<usize> = Vec::with_capacity(8);
    for _ in 0..8 {
        // SAFETY: fresh private allocation freed below.
        let p = unsafe { VirtualAlloc(std::ptr::null(), 4 * PAGE, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) } as usize;
        assert_ne!(p, 0);
        vp_bufs.push(p);
    }

    let stop_vp = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|sc| {
        for &vp_p in &vp_bufs {
            let stop_vp = &stop_vp;
            sc.spawn(move || {
                let mut old = 0u32;
                let mut ro = true;
                while !stop_vp.load(std::sync::atomic::Ordering::Relaxed) {
                    let prot = if ro { PAGE_READONLY } else { PAGE_READWRITE };
                    // SAFETY: our private allocation, toggling RO/RW for WSL contention.
                    unsafe { VirtualProtect(vp_p as *const _, 4 * PAGE, prot, &mut old) };
                    ro = !ro;
                }
                // SAFETY: restore RW before free.
                unsafe { VirtualProtect(vp_p as *const _, 4 * PAGE, PAGE_READWRITE, &mut old) };
            });
        }

        // ---- Candidate A: GetWriteWatch(0) on 18 clean runs vs RESET on all 22 ----
        let mut buf = vec![0usize; 256];
        let mut gran = 0u32;
        let reset_all = |buf: &mut [usize]| {
            let mut g = 0u32;
            for &p in &ww_runs {
                let mut cnt = buf.len();
                // SAFETY: valid write-watched allocation & answer buffer.
                unsafe { GetWriteWatch(WRITE_WATCH_FLAG_RESET, p as *const _, RUN_BYTES, buf.as_mut_ptr().cast(), &mut cnt, &mut g) };
            }
        };
        let dirty_4_runs = |iter: usize| {
            for &r in &[0usize, 5, 11, 17] {
                let p = ww_runs[r];
                for k in 0..16 {
                    // SAFETY: committed write-watched memory.
                    unsafe { ((p + k * KERNEL_PAGE * 8) as *mut u8).write_volatile((iter & 0xff) as u8) };
                }
            }
        };
        let is_hot = |r: usize| matches!(r, 0 | 5 | 11 | 17);

        let mut base_a = Vec::with_capacity(SAMPLES);
        let mut cand_a = Vec::with_capacity(SAMPLES);
        for iter in 0..(WARMUP + SAMPLES) {
            reset_all(&mut buf);
            dirty_4_runs(iter);
            let t0 = std::time::Instant::now();
            let mut found_base = 0usize;
            for &p in &ww_runs {
                let mut cnt = buf.len();
                // SAFETY: valid write-watched range.
                let rc = unsafe {
                    GetWriteWatch(WRITE_WATCH_FLAG_RESET, p as *const _, RUN_BYTES, buf.as_mut_ptr().cast(), &mut cnt, &mut gran)
                };
                assert_eq!(rc, 0);
                found_base += cnt;
            }
            let ns_base = t0.elapsed().as_nanos() as u64;
            assert_eq!(std::hint::black_box(found_base), 64);

            dirty_4_runs(iter + 1);
            let t1 = std::time::Instant::now();
            let mut found_cand = 0usize;
            for (r, &p) in ww_runs.iter().enumerate() {
                if is_hot(r) {
                    let mut cnt = buf.len();
                    // SAFETY: valid write-watched range.
                    let rc = unsafe {
                        GetWriteWatch(WRITE_WATCH_FLAG_RESET, p as *const _, RUN_BYTES, buf.as_mut_ptr().cast(), &mut cnt, &mut gran)
                    };
                    assert_eq!(rc, 0);
                    found_cand += cnt;
                } else {
                    let mut cnt = buf.len();
                    // SAFETY: shared-lock probe without RESET.
                    let rc = unsafe { GetWriteWatch(0, p as *const _, RUN_BYTES, buf.as_mut_ptr().cast(), &mut cnt, &mut gran) };
                    assert_eq!(rc, 0);
                    if cnt > 0 {
                        let mut cnt2 = buf.len();
                        // SAFETY: atomic read+reset fallback if dirty.
                        let rc2 = unsafe {
                            GetWriteWatch(WRITE_WATCH_FLAG_RESET, p as *const _, RUN_BYTES, buf.as_mut_ptr().cast(), &mut cnt2, &mut gran)
                        };
                        assert_eq!(rc2, 0);
                        found_cand += cnt2;
                    }
                }
            }
            let ns_cand = t1.elapsed().as_nanos() as u64;
            assert_eq!(std::hint::black_box(found_cand), 64);

            if iter >= WARMUP {
                base_a.push(ns_base);
                cand_a.push(ns_cand);
            }
        }
        let (ba_p50, ba_p95, ba_iqr) = perf_screen_stats(&mut base_a);
        let (ca_p50, ca_p95, ca_iqr) = perf_screen_stats(&mut cand_a);
        let delta_a = (1.0 - (ca_p50 as f64 / ba_p50 as f64)) * 100.0;
        println!(
            "[perf-screen] Candidate A (GetWriteWatch(0) on 18 clean runs, 8-thr VP contended):\n  baseline(RESET all 22): p50={:.1}us p95={:.1}us iqr={:.1}us\n  cand_A  (0 on 18 cln) : p50={:.1}us p95={:.1}us iqr={:.1}us | delta={:+.1}%",
            ba_p50 as f64 / 1e3, ba_p95 as f64 / 1e3, ba_iqr as f64 / 1e3,
            ca_p50 as f64 / 1e3, ca_p95 as f64 / 1e3, ca_iqr as f64 / 1e3,
            delta_a,
        );

        // ---- Candidate B: Idle-window pre-drain of 256 dirty 4KiB pages before ask_once ----
        let hot_p = ww_runs[0];
        let mut base_b = Vec::with_capacity(SAMPLES);
        let mut cand_b = Vec::with_capacity(SAMPLES);
        for iter in 0..(WARMUP + SAMPLES) {
            // Dirty all 256 4 KiB pages (1 MiB) before ask_once (cold critical path).
            for k in 0..256 {
                // SAFETY: committed write-watched memory.
                unsafe { ((hot_p + k * KERNEL_PAGE) as *mut u8).write_volatile((iter & 0xff) as u8) };
            }
            let t0 = std::time::Instant::now();
            let mut cnt = buf.len();
            // SAFETY: valid write-watched range.
            let rc = unsafe {
                GetWriteWatch(WRITE_WATCH_FLAG_RESET, hot_p as *const _, RUN_BYTES, buf.as_mut_ptr().cast(), &mut cnt, &mut gran)
            };
            let ns_base = t0.elapsed().as_nanos() as u64;
            assert_eq!(rc, 0);
            assert_eq!(std::hint::black_box(cnt), 256);

            // Candidate B: 240 pages written & pre-drained during idle window,
            // 16 late pages written right before ask_once!
            for k in 0..240 {
                // SAFETY: committed write-watched memory.
                unsafe { ((hot_p + k * KERNEL_PAGE) as *mut u8).write_volatile(((iter + 1) & 0xff) as u8) };
            }
            let mut pre_cnt = buf.len();
            // SAFETY: idle-window pre-drain on victory-ask.
            let rc_pre = unsafe {
                GetWriteWatch(WRITE_WATCH_FLAG_RESET, hot_p as *const _, RUN_BYTES, buf.as_mut_ptr().cast(), &mut pre_cnt, &mut gran)
            };
            assert_eq!(rc_pre, 0);
            assert_eq!(pre_cnt, 240);
            for k in 240..256 {
                // SAFETY: late writes after pre-drain.
                unsafe { ((hot_p + k * KERNEL_PAGE) as *mut u8).write_volatile(((iter + 2) & 0xff) as u8) };
            }
            let t1 = std::time::Instant::now();
            let mut late_cnt = buf.len();
            // SAFETY: critical-path ask_once sees only the 16 late pages.
            let rc_late = unsafe {
                GetWriteWatch(WRITE_WATCH_FLAG_RESET, hot_p as *const _, RUN_BYTES, buf.as_mut_ptr().cast(), &mut late_cnt, &mut gran)
            };
            let ns_cand = t1.elapsed().as_nanos() as u64;
            assert_eq!(rc_late, 0);
            assert_eq!(std::hint::black_box(pre_cnt + late_cnt), 256);

            if iter >= WARMUP {
                base_b.push(ns_base);
                cand_b.push(ns_cand);
            }
        }
        let (bb_p50, bb_p95, bb_iqr) = perf_screen_stats(&mut base_b);
        let (cb_p50, cb_p95, cb_iqr) = perf_screen_stats(&mut cand_b);
        let delta_b = (1.0 - (cb_p50 as f64 / bb_p50 as f64)) * 100.0;
        println!(
            "[perf-screen] Candidate B (idle-window pre-drain of 240/256 dirty pages, 8-thr VP contended):\n  baseline(cold 256p): p50={:.1}us p95={:.1}us iqr={:.1}us\n  cand_B  (late  16p): p50={:.1}us p95={:.1}us iqr={:.1}us | delta={:+.1}%",
            bb_p50 as f64 / 1e3, bb_p95 as f64 / 1e3, bb_iqr as f64 / 1e3,
            cb_p50 as f64 / 1e3, cb_p95 as f64 / 1e3, cb_iqr as f64 / 1e3,
            delta_b,
        );

        stop_vp.store(true, std::sync::atomic::Ordering::Relaxed);
    });

    for p in ww_runs {
        // SAFETY: our allocation.
        unsafe { VirtualFree(p as *mut _, 0, MEM_RELEASE) };
    }
    for p in vp_bufs {
        // SAFETY: our allocation.
        unsafe { VirtualFree(p as *mut _, 0, MEM_RELEASE) };
    }
}

/// Pre-screen 8 (Wave 6 `#216`): Honest 8-thread `victory-wide` A/B comparing
/// 32 uncoalesced concurrent `guard_and_commit` calls (modeling `24124.log`
/// `577` guard calls/f = ~29/submission across 8 threads) vs 1 sorted/coalesced
/// `guard_and_commit` pass over the merged contiguous view spans + 8-thread
/// lock-free `published()` hits.
#[test]
#[ignore = "perf-screen"]
fn perf_screen_wave6_coalesced_guard_batch() {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Memory::{CreateFileMappingW, FILE_MAP_WRITE, MapViewOfFile, UnmapViewOfFile};

    let _serial = one_view_test();
    REST_IN_TEST.set(std::time::Duration::ZERO);
    // 4 view heaps of 8 MiB each (128 blocks/heap, 512 blocks = 32 MiB total),
    // sliced into 32 shadows (16 blocks = 1 MiB each) processed by 8 threads.
    const HEAPS: usize = 4;
    const HEAP_BLOCKS: usize = 128;
    const HEAP_BYTES: usize = HEAP_BLOCKS * BLOCK;
    const SHADOWS_PER_HEAP: usize = 8;
    const SHADOW_BYTES: usize = HEAP_BYTES / SHADOWS_PER_HEAP;
    const THREADS: usize = 8;
    const WARMUP: usize = 8;
    const SAMPLES: usize = 30;

    let mut sections = Vec::with_capacity(HEAPS);
    let mut views = Vec::with_capacity(HEAPS);
    let mut bases = Vec::with_capacity(HEAPS);
    for _ in 0..HEAPS {
        // SAFETY: 8 MiB pagefile section mapped read-write, freed below.
        let (sec, view) = unsafe {
            let sec = CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                std::ptr::null(),
                PAGE_READWRITE,
                0,
                HEAP_BYTES as u32,
                std::ptr::null(),
            );
            assert!(!sec.is_null());
            let view = MapViewOfFile(sec, FILE_MAP_WRITE, 0, 0, HEAP_BYTES);
            assert!(!view.Value.is_null());
            (sec, view)
        };
        let base = view.Value as usize;
        assert!(guard_and_commit(base, base + HEAP_BYTES).is_some());
        sections.push(sec);
        views.push(view);
        bases.push(base);
    }

    let mut shadow_ranges: Vec<(usize, usize)> = Vec::with_capacity(HEAPS * SHADOWS_PER_HEAP);
    for &b in &bases {
        for s in 0..SHADOWS_PER_HEAP {
            shadow_ranges.push((b + s * SHADOW_BYTES, b + (s + 1) * SHADOW_BYTES));
        }
    }

    let dirty_all = |iter: usize| {
        for &b in &bases {
            for blk in 0..HEAP_BLOCKS {
                // SAFETY: within our 8 MiB mapped view; VEH opens cleanly.
                unsafe { ((b + blk * BLOCK) as *mut u8).write_volatile((iter & 0xff) as u8) };
            }
        }
    };

    // Baseline: 8 threads concurrently call `guard_and_commit` on 32 separate 1 MiB shadows.
    let mut base_samples = Vec::with_capacity(SAMPLES);
    let barrier = std::sync::Barrier::new(THREADS + 1);
    let stop = std::sync::atomic::AtomicBool::new(false);
    let mode = std::sync::atomic::AtomicUsize::new(0); // 0 = baseline, 1 = coalesced-hit
    let mut cand_samples = Vec::with_capacity(SAMPLES);
    let mut par_samples = Vec::with_capacity(SAMPLES);

    std::thread::scope(|sc| {
        for t in 0..THREADS {
            let barrier = &barrier;
            let stop = &stop;
            let mode = &mode;
            let shadow_ranges = &shadow_ranges;
            let bases_ref = bases.as_slice();
            sc.spawn(move || {
                REST_IN_TEST.set(std::time::Duration::ZERO);
                let chunk = shadow_ranges.len() / THREADS;
                let my_ranges = &shadow_ranges[t * chunk..(t + 1) * chunk];
                loop {
                    barrier.wait();
                    if stop.load(std::sync::atomic::Ordering::Acquire) {
                        break;
                    }
                    if mode.load(std::sync::atomic::Ordering::Acquire) == 0 {
                        for &(lo, hi) in my_ranges {
                            let now = std::hint::black_box(guard_and_commit(lo, hi)).expect("view");
                            assert!(now > 0);
                        }
                    } else if mode.load(std::sync::atomic::Ordering::Acquire) == 1 {
                        for &(lo, hi) in my_ranges {
                            assert!(std::hint::black_box(published(lo, hi)), "pre-guarded span must be published");
                        }
                    } else if t < HEAPS {
                        let b = bases_ref[t];
                        let now = std::hint::black_box(guard_and_commit(b, b + HEAP_BYTES)).expect("parallel merged view");
                        assert!(now > 0);
                    }
                    barrier.wait();
                }
            });
        }

        // Baseline iterations
        mode.store(0, std::sync::atomic::Ordering::Release);
        for iter in 0..(WARMUP + SAMPLES) {
            dirty_all(iter);
            let t0 = std::time::Instant::now();
            barrier.wait();
            barrier.wait();
            let ns = t0.elapsed().as_nanos() as u64;
            for &b in &bases {
                assert!(!writable(b) && published(b, b + HEAP_BYTES));
            }
            if iter >= WARMUP {
                base_samples.push(ns);
            }
        }

        // Candidate: sort + merge contiguous dirty view spans, guard each merged span ONCE,
        // then 8 threads hit `published() == true` lock-free.
        mode.store(1, std::sync::atomic::Ordering::Release);
        let mut merged_spans: Vec<(usize, usize)> = Vec::with_capacity(32);
        for iter in 0..(WARMUP + SAMPLES) {
            dirty_all(iter + 100);
            let t0 = std::time::Instant::now();
            merged_spans.clear();
            for &(lo, hi) in &shadow_ranges {
                if !published_after_tell(lo, hi) {
                    merged_spans.push((lo / BLOCK, hi.div_ceil(BLOCK)));
                }
            }
            merged_spans.sort_unstable();
            let mut m = 0usize;
            for r in 0..merged_spans.len() {
                let (a, b) = merged_spans[r];
                if m > 0 && a <= merged_spans[m - 1].1 {
                    merged_spans[m - 1].1 = merged_spans[m - 1].1.max(b);
                } else {
                    merged_spans[m] = (a, b);
                    m += 1;
                }
            }
            merged_spans.truncate(m);
            for &(a, b) in &merged_spans {
                let now = std::hint::black_box(guard_and_commit(a * BLOCK, b * BLOCK)).expect("merged view");
                assert!(now > 0);
            }
            barrier.wait();
            barrier.wait();
            let ns = t0.elapsed().as_nanos() as u64;
            for &b in &bases {
                assert!(!writable(b) && published(b, b + HEAP_BYTES));
            }
            if iter >= WARMUP {
                cand_samples.push(ns);
            }
        }

        // Candidate 2: parallel coalesced (4 threads guarding 4 merged 8 MiB heaps concurrently)
        mode.store(2, std::sync::atomic::Ordering::Release);
        for iter in 0..(WARMUP + SAMPLES) {
            dirty_all(iter + 200);
            let t0 = std::time::Instant::now();
            barrier.wait();
            barrier.wait();
            let ns = t0.elapsed().as_nanos() as u64;
            for &b in &bases {
                assert!(!writable(b) && published(b, b + HEAP_BYTES));
            }
            if iter >= WARMUP {
                par_samples.push(ns);
            }
        }

        stop.store(true, std::sync::atomic::Ordering::Release);
        barrier.wait();
    });

    let (bp50, bp95, biqr) = perf_screen_stats(&mut base_samples);
    let (cp50, cp95, ciqr) = perf_screen_stats(&mut cand_samples);
    let (pp50, pp95, piqr) = perf_screen_stats(&mut par_samples);
    let delta_ser = (1.0 - (cp50 as f64 / bp50 as f64)) * 100.0;
    let delta_par = (1.0 - (pp50 as f64 / bp50 as f64)) * 100.0;
    println!(
        "[perf-screen] wave6_coalesced_guard_batch (32x1MiB dirty shadows across 4x8MiB heaps, 8-thr):\n  baseline (8-thr 32 guards): p50={:.1}us p95={:.1}us iqr={:.1}us\n  serial   (1-thr  4 guards): p50={:.1}us p95={:.1}us iqr={:.1}us | delta={:+.1}% ({:.2}x)\n  parallel (4-thr  4 guards): p50={:.1}us p95={:.1}us iqr={:.1}us | delta={:+.1}% ({:.2}x)",
        bp50 as f64 / 1e3, bp95 as f64 / 1e3, biqr as f64 / 1e3,
        cp50 as f64 / 1e3, cp95 as f64 / 1e3, ciqr as f64 / 1e3,
        delta_ser, bp50 as f64 / cp50.max(1) as f64,
        pp50 as f64 / 1e3, pp95 as f64 / 1e3, piqr as f64 / 1e3,
        delta_par, bp50 as f64 / pp50.max(1) as f64,
    );

    for i in 0..HEAPS {
        title_memory_unmapping(bases[i], HEAP_BYTES);
        // SAFETY: our views and section handles.
        unsafe {
            UnmapViewOfFile(views[i]);
            CloseHandle(sections[i]);
        }
    }
}

#[test]
fn guard_ahead_ranges_coalesces_touching_views_and_preserves_dirty_epochs() {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Memory::{CreateFileMappingW, FILE_MAP_WRITE, MapViewOfFile, UnmapViewOfFile};

    let _serial = one_view_test();
    REST_IN_TEST.set(std::time::Duration::ZERO);
    const BYTES: usize = 8 * BLOCK;
    // SAFETY: 8-block mapped view freed below.
    let (sec, view) = unsafe {
        let sec = CreateFileMappingW(INVALID_HANDLE_VALUE, std::ptr::null(), PAGE_READWRITE, 0, BYTES as u32, std::ptr::null());
        assert!(!sec.is_null());
        let view = MapViewOfFile(sec, FILE_MAP_WRITE, 0, 0, BYTES);
        assert!(!view.Value.is_null());
        (sec, view)
    };
    let base = view.Value as usize;
    let init_now = guard_and_commit(base, base + BYTES).expect("initial view guard");
    // Dirty blocks 0..4 and 4..8 across 4 touching 2-block shadows.
    for b in 0..8 {
        // SAFETY: within our mapped view; VEH opens cleanly.
        unsafe { ((base + b * BLOCK) as *mut u8).write_volatile(b as u8 + 1) };
    }
    let ranges = [
        (base + 4 * BLOCK, base + 6 * BLOCK),
        (base, base + 2 * BLOCK),
        (base + 6 * BLOCK, base + 8 * BLOCK),
        (base + 2 * BLOCK, base + 4 * BLOCK),
    ];
    let merged_runs = guard_ahead_ranges(&ranges);
    assert_eq!(merged_runs, 1, "4 touching 2-block shadows must coalesce into 1 merged guard run");
    assert!(published(base, base + BYTES));
    for b in 0..8 {
        assert!(!writable(base + b * BLOCK));
        assert!(WRITTEN_EPOCHS.get(base / PAGE + b) > init_now, "every dirty block must record a newer epoch");
    }
    // Second call with already-published ranges must do 0 work.
    assert_eq!(guard_ahead_ranges(&ranges), 0);

    title_memory_unmapping(base, BYTES);
    // SAFETY: our view and section handle.
    unsafe {
        UnmapViewOfFile(view);
        CloseHandle(sec);
    }
}

#[test]
fn clean_shard_epoch_invalidates_on_fault_or_journal_write() {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Memory::{CreateFileMappingW, FILE_MAP_WRITE, MapViewOfFile, UnmapViewOfFile};

    let _serial = one_view_test();
    REST_IN_TEST.set(std::time::Duration::ZERO);
    const BYTES: usize = 2 * BLOCK;
    // SAFETY: 2-block mapped view freed below.
    let (sec, view) = unsafe {
        let sec = CreateFileMappingW(INVALID_HANDLE_VALUE, std::ptr::null(), PAGE_READWRITE, 0, BYTES as u32, std::ptr::null());
        assert!(!sec.is_null());
        let view = MapViewOfFile(sec, FILE_MAP_WRITE, 0, 0, BYTES);
        assert!(!view.Value.is_null());
        (sec, view)
    };
    let base = view.Value as usize;
    assert!(guard_and_commit(base, base + BYTES).is_some());
    let (shard, epoch1) = clean_shard_epoch(base, base + BLOCK).expect("single-shard published view");
    assert!(shard_epoch_unchanged(shard, epoch1));

    // A CPU write faults, clears PUBLISHED, and MUST bump SHARD_EPOCH[shard].
    // SAFETY: within our mapped view; VEH opens cleanly.
    unsafe { (base as *mut u8).write_volatile(0x5a) };
    assert!(!shard_epoch_unchanged(shard, epoch1), "CPU fault must invalidate cached shard epoch");
    assert!(clean_shard_epoch(base, base + BLOCK).is_none(), "un-published block must return None");

    // Re-guarding restores published state with a strictly newer epoch.
    assert!(guard_and_commit(base, base + BYTES).is_some());
    let (shard2, epoch2) = clean_shard_epoch(base, base + BLOCK).expect("re-published view");
    assert_eq!(shard2, shard);
    assert!(epoch2 > epoch1);
    assert!(shard_epoch_unchanged(shard2, epoch2));

    // A journal landing (`note_global_page`) without clearing PUBLISHED also bumps SHARD_EPOCH.
    let noted = next_asking();
    note_global_page(base / PAGE, WHOLE, noted);
    assert!(!shard_epoch_unchanged(shard2, epoch2), "journal write must invalidate cached shard epoch");

    title_memory_unmapping(base, BYTES);
    // SAFETY: our view and section handle.
    unsafe {
        UnmapViewOfFile(view);
        CloseHandle(sec);
    }
}

/// Pre-screen 9 (Wave 9 C1b `#301`): Honest `--release` A/B modeling
/// `batch.ranges` concatenated list-by-list (`[A, B, C, A, B, C, ...]` across
/// ~180 lists = 3,000 spans -> 120 unique spans: 100 published/view, 20 watched)
/// comparing old filter-first (3,000 × 4 `SeqCst` probes) vs Wave 9 C1b
/// sort+dedup-first (120 × 4 `SeqCst` probes).
#[test]
#[ignore = "perf-screen"]
fn perf_screen_wave9_ask_once_dedup_first() {
    let _sub = one_submission_test();
    const UNIQUE: usize = 120;
    const LISTS: usize = 25; // 25 * 120 = 3,000 interleaved duplicate spans
    const WARMUP: usize = 10;
    const SAMPLES: usize = 40;

    let pub_base = 0x30_0000usize;
    let view_base = 0x31_0000usize;
    let ww_base = 0x32_0000usize;
    PUBLISHED.set_range(pub_base, pub_base + 80);
    BESIDE.clear_all(pub_base, pub_base + 80);
    VIEW_BLOCKS.set_range(view_base, view_base + 20);

    // Build interleaved list-by-list `ranges` (`[0..120, 0..120, ...]`) so
    // adjacent `prev_span` dedup catches 0% of duplicates (exact live pattern).
    let mut ranges: Vec<(usize, usize)> = Vec::with_capacity(LISTS * UNIQUE);
    for _ in 0..LISTS {
        for i in 0..80 {
            let p = pub_base + i;
            ranges.push((p * PAGE, (p + 1) * PAGE));
        }
        for i in 0..20 {
            let p = view_base + i;
            ranges.push((p * PAGE, (p + 1) * PAGE));
        }
        for i in 0..20 {
            let p = ww_base + i;
            ranges.push((p * PAGE, (p + 1) * PAGE));
        }
    }

    let mut base_samples = Vec::with_capacity(SAMPLES);
    let mut opt_samples = Vec::with_capacity(SAMPLES);
    let mut scratch_base: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    let mut scratch_opt: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());

    for iter in 0..(WARMUP + SAMPLES) {
        // Baseline: filter-first (old `ask_once` loop) then sort+dedup.
        let t0 = std::time::Instant::now();
        scratch_base.clear();
        let mut prev = (usize::MAX, 0usize);
        for &(start, end) in std::hint::black_box(&ranges) {
            if start >= end {
                continue;
            }
            let (first, last) = (start / PAGE, end.div_ceil(PAGE));
            if (first, last) == prev {
                continue;
            }
            prev = (first, last);
            if published_after_tell(start, end) {
                continue;
            }
            if PROTECTED.any(first, last) || VIEW_BLOCKS.any(first, last) {
                continue;
            }
            scratch_base.push((first, last));
        }
        scratch_base.sort_unstable();
        scratch_base.dedup();
        let ns_base = t0.elapsed().as_nanos() as u64;

        // Candidate C1b: sort+dedup FIRST, then filter only the 120 unique spans.
        let t1 = std::time::Instant::now();
        scratch_opt.clear();
        let mut prev2 = (usize::MAX, 0usize);
        for &(start, end) in std::hint::black_box(&ranges) {
            if start >= end {
                continue;
            }
            let span = (start / PAGE, end.div_ceil(PAGE));
            if span != prev2 {
                prev2 = span;
                scratch_opt.push(span);
            }
        }
        scratch_opt.sort_unstable();
        scratch_opt.dedup();
        scratch_opt.retain(|&(first, last)| {
            !published_pages_after_tell(first, last)
                && !PROTECTED.any(first, last)
                && !VIEW_BLOCKS.any(first, last)
        });
        let ns_opt = t1.elapsed().as_nanos() as u64;

        assert_eq!(scratch_base, scratch_opt, "sort+dedup-first must produce bit-exact pieces");
        assert_eq!(std::hint::black_box(scratch_opt.len()), 20);

        if iter >= WARMUP {
            base_samples.push(ns_base);
            opt_samples.push(ns_opt);
        }
    }

    PUBLISHED.clear_all(pub_base, pub_base + 80);
    VIEW_BLOCKS.clear_all(view_base, view_base + 20);

    let (bp50, bp95, biqr) = perf_screen_stats(&mut base_samples);
    let (op50, op95, oiqr) = perf_screen_stats(&mut opt_samples);
    let delta = (1.0 - (op50 as f64 / bp50 as f64)) * 100.0;
    println!(
        "[perf-screen] wave9_ask_once_dedup_first (3000 interleaved ranges -> 120 unique -> 20 watched):\n  baseline(filter-first): p50={:.1}us p95={:.1}us iqr={:.1}us\n  cand_C1b(dedup-first) : p50={:.1}us p95={:.1}us iqr={:.1}us | delta={:+.1}% ({:.2}x)",
        bp50 as f64 / 1e3, bp95 as f64 / 1e3, biqr as f64 / 1e3,
        op50 as f64 / 1e3, op95 as f64 / 1e3, oiqr as f64 / 1e3,
        delta, bp50 as f64 / op50.max(1) as f64,
    );
}

/// Wave 11 Rank #1 Layer 2: Multi-threaded concurrent READ + WRITE + `safecopy`
/// VEH fault test on an aliased `BESIDE` section block marked `PAGE_NOACCESS`
/// via `mark_gpu_resident`, proving:
/// 1. Non-`BESIDE` pages are strictly refused (`mark_gpu_resident == false`).
/// 2. 8 concurrent threads racing on both alias views see ZERO torn reads,
///    ZERO double materialisations (`MATERIALIZE_COUNT == 1`), and `safecopy`
///    materialises cleanly instead of returning `false`.
/// 3. Write faults materialise first, then open the write-guard cleanly.
#[test]
fn gpu_resident_concurrent_read_write_and_safecopy_faults_zero_torn_zero_double_fault() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use windows_sys::Win32::System::Memory::PAGE_NOACCESS;

    let _one = crate::watch::one_view_test();
    REST_IN_TEST.set(std::time::Duration::ZERO);

    // 1. Non-BESIDE private allocation must be refused.
    // SAFETY: fresh private page freed below.
    let plain = unsafe {
        VirtualAlloc(std::ptr::null(), BLOCK, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE)
    } as usize;
    assert_ne!(plain, 0);
    assert!(!mark_gpu_resident(plain), "non-BESIDE page must never be marked PAGE_NOACCESS");
    assert!(!is_gpu_resident(plain));
    // SAFETY: our private allocation.
    unsafe { VirtualFree(plain as *mut _, 0, MEM_RELEASE) };

    // 2. Two aliased views of one 64 KiB BESIDE section.
    let (section, one, two) = two_views(BLOCK);
    crate::title_memory_section(section, BLOCK as u64, true);
    assert!(crate::inplace::beside_page(one).is_some());
    assert!(guard_and_commit(one, one + BLOCK).is_some());
    assert!(!writable(one) && !writable(two));

    static MATERIALIZE_COUNT: AtomicUsize = AtomicUsize::new(0);
    const PATTERN: u32 = 0xA55A_5AA5;
    fn mock_materialize(block_va: usize) {
        MATERIALIZE_COUNT.fetch_add(1, Ordering::AcqRel);
        let (beside_va, _) = crate::inplace::beside_page(block_va).expect("beside page");
        // SAFETY: host RW mapping of the same 64 KiB physical page while title views stay PAGE_NOACCESS.
        let dst = unsafe { std::slice::from_raw_parts_mut(beside_va as *mut u32, BLOCK / 4) };
        for chunk in dst.chunks_mut(1024) {
            chunk.fill(PATTERN);
            std::thread::yield_now();
        }
    }
    MATERIALIZE_COUNT.store(0, Ordering::Release);
    *TEST_GPU_RESIDENT_MATERIALIZER.lock().unwrap_or_else(|e| e.into_inner()) = Some(mock_materialize);

    assert!(mark_gpu_resident(one), "BESIDE view must be marked GPU-resident");
    assert!(mark_gpu_resident(one), "second call must be 0-syscall idempotent");
    assert!(is_gpu_resident(one) && is_gpu_resident(two));
    assert_eq!(protection(one), PAGE_NOACCESS);
    assert_eq!(protection(two), PAGE_NOACCESS);

    const WRITE_OFF_A: usize = 4096;
    const WRITE_OFF_B: usize = 8192;
    const WRITE_VAL_A: u32 = 0xDEAD_BEEF;
    const WRITE_VAL_B: u32 = 0xCAFE_BABE;

    let barrier = std::sync::Barrier::new(8);
    let torn = AtomicUsize::new(0);
    std::thread::scope(|sc| {
        // 4 concurrent reader threads across both alias views (skip writer dwords).
        for t in 0..4 {
            let barrier = &barrier;
            let torn = &torn;
            sc.spawn(move || {
                let va = if t % 2 == 0 { one } else { two };
                barrier.wait();
                // SAFETY: mapped title view; VEH materialises before read completes.
                let words = unsafe { std::slice::from_raw_parts(va as *const u32, BLOCK / 4) };
                for (i, &w) in words.iter().enumerate() {
                    let off = i * 4;
                    if off == WRITE_OFF_A || off == WRITE_OFF_B {
                        continue;
                    }
                    if w != PATTERN {
                        torn.fetch_add(1, Ordering::Relaxed);
                        break;
                    }
                }
            });
        }
        // 2 concurrent `safecopy` reader threads (must materialise instead of failing!).
        for t in 0..2 {
            let barrier = &barrier;
            let torn = &torn;
            sc.spawn(move || {
                let va = if t == 0 { one } else { two };
                let mut buf = vec![0u32; BLOCK / 4];
                barrier.wait();
                // SAFETY: valid destination slice and mapped title view.
                let ok = unsafe { crate::safecopy::copy(buf.as_mut_ptr().cast(), va as *const u8, BLOCK) };
                if !ok {
                    torn.fetch_add(1, Ordering::Relaxed);
                    return;
                }
                for (i, &w) in buf.iter().enumerate() {
                    let off = i * 4;
                    if off == WRITE_OFF_A || off == WRITE_OFF_B {
                        continue;
                    }
                    if w != PATTERN {
                        torn.fetch_add(1, Ordering::Relaxed);
                        break;
                    }
                }
            });
        }
        // 2 concurrent writer threads faulting on `one` and `two`.
        for (va, off, val) in [(one, WRITE_OFF_A, WRITE_VAL_A), (two, WRITE_OFF_B, WRITE_VAL_B)] {
            let barrier = &barrier;
            sc.spawn(move || {
                barrier.wait();
                // SAFETY: mapped title view; VEH materialises then write-guard opens cleanly.
                unsafe { ((va + off) as *mut u32).write_volatile(val) };
            });
        }
    });

    *TEST_GPU_RESIDENT_MATERIALIZER.lock().unwrap_or_else(|e| e.into_inner()) = None;

    assert_eq!(MATERIALIZE_COUNT.load(Ordering::Acquire), 1, "materialiser must run exactly once");
    assert_eq!(torn.load(Ordering::Acquire), 0, "zero torn reads and zero safecopy failures allowed");
    assert!(!is_gpu_resident(one) && !is_gpu_resident(two), "both aliases must be unmasked after promotion");
    // SAFETY: both views are readable and unmasked.
    unsafe {
        assert_eq!(((one + WRITE_OFF_A) as *const u32).read_volatile(), WRITE_VAL_A);
        assert_eq!(((one + WRITE_OFF_B) as *const u32).read_volatile(), WRITE_VAL_B);
        assert_eq!(((two + 16) as *const u32).read_volatile(), PATTERN);
    }

    drop_views(section, &[one, two], BLOCK);
    crate::title_memory_section_gone(section);
}

/// Pre-screen 10 (Wave 11 Rank #1 Layer 2): Steady-state 0-syscall cost of
/// `mark_gpu_resident` on 535 already-resident 64 KiB `BESIDE` blocks vs
/// baseline `VirtualProtect(PAGE_NOACCESS)` syscalls.
#[test]
#[ignore = "perf-screen"]
fn perf_screen_wave11_lazy_gpu_resident_steady_state() {
    use windows_sys::Win32::System::Memory::{PAGE_NOACCESS, VirtualProtect};

    let _one = crate::watch::one_view_test();
    const PIECES: usize = 64; // 4 MiB section (scaled to 535 calls/f via loop)
    const CALLS_PER_FRAME: usize = 535;
    const BYTES: usize = PIECES * BLOCK;
    const WARMUP: usize = 8;
    const SAMPLES: usize = 30;

    let (section, one, two) = two_views(BYTES);
    crate::title_memory_section(section, BYTES as u64, true);
    for p in 0..PIECES {
        assert!(mark_gpu_resident(one + p * BLOCK));
    }

    let mut base_samples = Vec::with_capacity(SAMPLES);
    let mut opt_samples = Vec::with_capacity(SAMPLES);
    for iter in 0..(WARMUP + SAMPLES) {
        // Baseline: unconditional `VirtualProtect(PAGE_NOACCESS)` per flagged piece.
        let t0 = std::time::Instant::now();
        let mut old = 0u32;
        let mut ok_base = 0usize;
        for c in 0..CALLS_PER_FRAME {
            let va = one + (c % PIECES) * BLOCK;
            // SAFETY: our mapped BESIDE view.
            if unsafe { VirtualProtect(va as *const _, BLOCK, PAGE_NOACCESS, &mut old) } != 0 {
                ok_base += 1;
            }
        }
        let ns_base = t0.elapsed().as_nanos() as u64;
        assert_eq!(std::hint::black_box(ok_base), CALLS_PER_FRAME);

        // Candidate: `mark_gpu_resident` 0-syscall steady-state fast path.
        let t1 = std::time::Instant::now();
        let mut ok_opt = 0usize;
        for c in 0..CALLS_PER_FRAME {
            let va = one + (c % PIECES) * BLOCK;
            if std::hint::black_box(mark_gpu_resident(va)) {
                ok_opt += 1;
            }
        }
        let ns_opt = t1.elapsed().as_nanos() as u64;
        assert_eq!(std::hint::black_box(ok_opt), CALLS_PER_FRAME);

        if iter >= WARMUP {
            base_samples.push(ns_base);
            opt_samples.push(ns_opt);
        }
    }

    clear_gpu_resident_range(one, one + BYTES);
    drop_views(section, &[one, two], BYTES);
    crate::title_memory_section_gone(section);

    let (bp50, bp95, biqr) = perf_screen_stats(&mut base_samples);
    let (op50, op95, oiqr) = perf_screen_stats(&mut opt_samples);
    let delta = (1.0 - (op50 as f64 / bp50 as f64)) * 100.0;
    println!(
        "[perf-screen] wave11_lazy_gpu_resident_steady_state ({CALLS_PER_FRAME} pieces/f):\n  baseline(VP PAGE_NOACCESS): p50={:.1}us p95={:.1}us iqr={:.1}us\n  cand    (0-syscall check) : p50={:.1}us p95={:.1}us iqr={:.1}us | delta={:+.1}% ({:.1}x)",
        bp50 as f64 / 1e3, bp95 as f64 / 1e3, biqr as f64 / 1e3,
        op50 as f64 / 1e3, op95 as f64 / 1e3, oiqr as f64 / 1e3,
        delta, bp50 as f64 / op50.max(1) as f64,
    );
}

/// Wave 11B-4: `mark_gpu_resident_blocks` coalesces contiguous 64 KiB `BESIDE`
/// blocks (plus all their alias views) into batched `PAGE_NOACCESS` runs, skips
/// non-`BESIDE` pages, and is 0-syscall idempotent on repeat calls.
#[test]
fn mark_gpu_resident_blocks_coalesces_contiguous_beside_runs() {
    use windows_sys::Win32::System::Memory::PAGE_NOACCESS;

    let _one = crate::watch::one_view_test();
    const COUNT: usize = 8;
    const BYTES: usize = COUNT * BLOCK;

    let (section, one, two) = two_views(BYTES);
    crate::title_memory_section(section, BYTES as u64, true);

    // SAFETY: plain private allocation (non-BESIDE), freed below.
    let plain = unsafe {
        VirtualAlloc(std::ptr::null(), BLOCK, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE)
    } as usize;
    assert_ne!(plain, 0);

    // Unsorted contiguous 8-block slice mixed with a non-BESIDE page and a duplicate.
    let mut input: Vec<usize> = (0..COUNT).rev().map(|i| one + i * BLOCK).collect();
    input.push(plain);
    input.push(one + 3 * BLOCK);

    let marked = mark_gpu_resident_blocks(&input);
    // 8 primary + 8 alias blocks = 16 newly protected blocks.
    assert_eq!(marked, COUNT * 2);
    assert!(!is_gpu_resident(plain), "non-BESIDE page must be skipped");
    assert_eq!(protection(plain), PAGE_READWRITE);
    for i in 0..COUNT {
        assert!(is_gpu_resident(one + i * BLOCK));
        assert!(is_gpu_resident(two + i * BLOCK));
        assert_eq!(protection(one + i * BLOCK), PAGE_NOACCESS);
        assert_eq!(protection(two + i * BLOCK), PAGE_NOACCESS);
    }

    // Second call on already-resident blocks must be a 0-syscall no-op.
    assert_eq!(mark_gpu_resident_blocks(&input), 0);

    clear_gpu_resident_range(one, one + BYTES);
    for i in 0..COUNT {
        assert!(!is_gpu_resident(one + i * BLOCK));
        assert!(!is_gpu_resident(two + i * BLOCK));
        assert_eq!(protection(one + i * BLOCK), PAGE_READWRITE);
        assert_eq!(protection(two + i * BLOCK), PAGE_READWRITE);
    }

    // SAFETY: our private allocation.
    unsafe { VirtualFree(plain as *mut _, 0, MEM_RELEASE) };
    drop_views(section, &[one, two], BYTES);
    crate::title_memory_section_gone(section);
}

/// Wave 15 Rank #4: `WATCH_STRIPE_EPOCHS` invalidates monotonically on every
/// `note_global_page` (including out-of-order asking epochs), and
/// `is_covered_by_ahead_lockfree` matches `ahead_contains`.
#[test]
fn watch_stripe_epoch_invalidates_on_note_global_page_and_out_of_order_epochs() {
    const EP48: u64 = 0x0000_FFFF_FFFF_FFFF;
    let va_stripe = 0x400usize; // 1 GiB aligned 1 MiB stripe
    let page = va_stripe << 4; // 64 KiB page inside `va_stripe`
    let (idx, ep0) = watch_stripe_epoch(va_stripe);
    assert!(watch_stripe_epoch_unchanged(idx, ep0 & EP48));

    let now_hi = next_asking().saturating_add(10);
    note_global_page(page, WHOLE, now_hi);
    assert!(
        !watch_stripe_epoch_unchanged(idx, ep0 & EP48),
        "note_global_page must invalidate cached 1 MiB watch stripe epoch"
    );

    let (idx1, ep1) = watch_stripe_epoch(va_stripe);
    assert_eq!(idx1, idx);
    assert!(watch_stripe_epoch_unchanged(idx1, ep1 & EP48));

    // Even an older asking epoch arriving out-of-order must still invalidate!
    note_global_page(page + 1, WHOLE, now_hi.saturating_sub(5).max(1));
    assert!(
        !watch_stripe_epoch_unchanged(idx1, ep1 & EP48),
        "out-of-order older asking epoch must still invalidate watch stripe epoch"
    );

    let ahead = vec![(page, page + 32)];
    assert!(is_covered_by_ahead_lockfree(&ahead, page * PAGE, (page + 16) * PAGE));
    assert!(!is_covered_by_ahead_lockfree(&ahead, page * PAGE, (page + 33) * PAGE));
}

/// Pre-screen 11 (Wave 15 Rank #4 `#462`): Models `11072.log` `MEM_WRITE_WATCH`
/// (`watched == 1`) clean-check cost on a 174 MiB heap (`2,784` × 64 KiB pages,
/// `174` × 1 MiB stripes) checked across 200 spans/frame (mix of 1–16 MiB
/// sub-spans + whole-heap checks), comparing:
/// - Baseline: `watch::nothing_new_with` walking `PageEpochs` + `copied[]` per page
/// - Candidate R4: `is_covered_by_ahead_lockfree` + 1 MiB `BIT63`-tagged
///   `WATCH_STRIPE_EPOCHS` short-circuit.
#[test]
#[ignore = "perf-screen"]
fn perf_screen_wave15_r4_watch_clean_stripes() {
    use std::sync::atomic::{AtomicU64, Ordering};

    const WATCH_TAG: u64 = 1u64 << 63;
    const EP48_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;
    const ID12_MASK: u64 = 0x0FFF;
    const STRIPES: usize = 174; // 174 MiB heap
    const PAGES: usize = STRIPES * 16; // 2,784 x 64 KiB pages
    const WARMUP: usize = 10;
    const SAMPLES: usize = 40;

    let base_va_stripe = 0x500usize;
    let base_page = base_va_stripe << 4;
    let start = base_page * PAGE;
    let ahead = vec![(base_page, base_page + PAGES)];

    // Touch every page once in `WRITTEN_EPOCHS` so `PageEpochs` leaves exist
    // (matching live 174 MiB heap), then mark all pages copied at `committed`.
    let init_now = next_asking();
    for p in 0..PAGES {
        note_global_page(base_page + p, WHOLE, init_now);
    }
    advance_journal_committed(init_now);
    let committed = JOURNAL_COMMITTED.load(Ordering::Acquire);
    let prev_ahead_asked = AHEAD_ASKED.swap(committed, Ordering::AcqRel);
    let prev_kept = KEPT.swap(true, Ordering::AcqRel);
    let copied: Vec<AtomicU64> = (0..PAGES).map(|_| AtomicU64::new(committed)).collect();
    let clean_stripe_epochs: Vec<AtomicU64> = (0..STRIPES)
        .map(|s| {
            let (idx, ep) = watch_stripe_epoch(base_va_stripe + s);
            AtomicU64::new(WATCH_TAG | (((idx as u64) & ID12_MASK) << 48) | (ep & EP48_MASK))
        })
        .collect();

    // 200 spans/frame: 14 whole-heap checks (174 MiB) + 186 sub-spans (1..8 MiB).
    let mut spans: Vec<(usize, usize)> = Vec::with_capacity(200);
    for i in 0..200 {
        if i % 14 == 0 {
            spans.push((start, start + PAGES * PAGE));
        } else {
            let s0 = (i * 13) % (STRIPES - 8);
            let len_stripes = 1 + (i % 8);
            spans.push((start + s0 * (1 << 20), start + (s0 + len_stripes) * (1 << 20)));
        }
    }

    let mut base_samples = Vec::with_capacity(SAMPLES);
    let mut opt_samples = Vec::with_capacity(SAMPLES);
    for iter in 0..(WARMUP + SAMPLES) {
        let t0 = std::time::Instant::now();
        let mut hits_base = 0usize;
        for &(from, to) in std::hint::black_box(&spans) {
            if nothing_new_with(&ahead, from, to, base_page, &copied, 0) {
                hits_base += 1;
            }
        }
        let ns_base = t0.elapsed().as_nanos() as u64;
        assert_eq!(std::hint::black_box(hits_base), spans.len());

        let t1 = std::time::Instant::now();
        let mut hits_opt = 0usize;
        for &(from, to) in std::hint::black_box(&spans) {
            if is_covered_by_ahead_lockfree(&ahead, from, to) {
                let s0 = (from >> 20) - base_va_stripe;
                let s1 = ((to - 1) >> 20) - base_va_stripe;
                let mut ok = true;
                for s in s0..=s1 {
                    let packed = clean_stripe_epochs[s].load(Ordering::Acquire);
                    if (packed & WATCH_TAG) == 0
                        || !watch_stripe_epoch_unchanged(((packed >> 48) & ID12_MASK) as u16, packed & EP48_MASK)
                    {
                        ok = false;
                        break;
                    }
                }
                if ok {
                    hits_opt += 1;
                }
            }
        }
        let ns_opt = t1.elapsed().as_nanos() as u64;
        assert_eq!(std::hint::black_box(hits_opt), spans.len());

        if iter >= WARMUP {
            base_samples.push(ns_base);
            opt_samples.push(ns_opt);
        }
    }

    // Correctness check: dirtying 1 page in stripe 42 immediately invalidates stripe 42.
    let dirty_now = next_asking();
    note_global_page(base_page + 42 * 16 + 3, WHOLE, dirty_now);
    let p42 = clean_stripe_epochs[42].load(Ordering::Acquire);
    assert!(!watch_stripe_epoch_unchanged(((p42 >> 48) & ID12_MASK) as u16, p42 & EP48_MASK));

    AHEAD_ASKED.store(prev_ahead_asked, Ordering::Release);
    KEPT.store(prev_kept, Ordering::Release);

    let (bp50, bp95, biqr) = perf_screen_stats(&mut base_samples);
    let (op50, op95, oiqr) = perf_screen_stats(&mut opt_samples);
    let delta = (1.0 - (op50 as f64 / bp50 as f64)) * 100.0;
    println!(
        "[perf-screen] wave15_r4_watch_clean_stripes (174 MiB heap, 200 spans/f):\n  baseline(PageEpochs walk): p50={:.1}us p95={:.1}us iqr={:.1}us\n  cand_R4 (1MiB stripe ep) : p50={:.1}us p95={:.1}us iqr={:.1}us | delta={:+.1}% ({:.1}x)",
        bp50 as f64 / 1e3, bp95 as f64 / 1e3, biqr as f64 / 1e3,
        op50 as f64 / 1e3, op95 as f64 / 1e3, oiqr as f64 / 1e3,
        delta, bp50 as f64 / op50.max(1) as f64,
    );
}

#[test]
fn kernel_watch_lock_serializes_concurrent_write_watch_and_walk_prof_tracks_top5() {
    let _one = crate::watch::one_view_test();
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree,
    };
    const MEM_WRITE_WATCH: u32 = 0x0020_0000;

    const THREADS: usize = 4;
    const PAGES_PER_THREAD: usize = 8;
    const BYTES: usize = PAGES_PER_THREAD * PAGE;

    let mut allocs = Vec::with_capacity(THREADS);
    for _ in 0..THREADS {
        // SAFETY: OS allocates private MEM_WRITE_WATCH pages for this test.
        let p = unsafe { VirtualAlloc(std::ptr::null(), BYTES, MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH, PAGE_READWRITE) };
        assert!(!p.is_null(), "VirtualAlloc(MEM_WRITE_WATCH) failed");
        allocs.push(p as usize);
    }

    // Drain initial zero-fill dirty state before concurrent rounds.
    for &base in &allocs {
        let mut out = Vec::new();
        assert!(kernel_written_into(base / PAGE, base / PAGE + PAGES_PER_THREAD, &mut out));
    }

    let barrier = std::sync::Barrier::new(THREADS);
    std::thread::scope(|s| {
        for (tid, &base) in allocs.iter().enumerate() {
            let barrier = &barrier;
            s.spawn(move || {
                let first = base / PAGE;
                let last = first + PAGES_PER_THREAD;
                let mut out = Vec::new();
                for round in 0..32usize {
                    let target_page = (round + tid) % PAGES_PER_THREAD;
                    // SAFETY: within our committed VirtualAlloc range.
                    unsafe { *((base + target_page * PAGE + 128) as *mut u64) = (round as u64) ^ (tid as u64) };
                    barrier.wait();
                    out.clear();
                    assert!(kernel_written_into(first, last, &mut out));
                    assert!(
                        out.iter().any(|&(p, _)| p == first + target_page),
                        "thread {tid} round {round}: missed dirty page {}",
                        first + target_page
                    );
                    barrier.wait();
                }
            });
        }
    });

    for base in allocs {
        title_memory_freed(base, BYTES);
        // SAFETY: releasing our own VirtualAlloc reservation.
        unsafe { VirtualFree(base as *mut _, 0, MEM_RELEASE) };
    }

    // Verify WalkProf aggregation and top-5 distinct widest span tracking.
    let mut wp = WalkProf::empty();
    wp.record(0x1000_0000, 2 << 20, 512, 16, 100, Some((0x1000_0000, 64 << 20)));
    wp.record(0x1000_0000, 8 << 20, 2048, 32, 200, Some((0x1000_0000, 64 << 20)));
    wp.record(0x2000_0000, 4 << 20, 1024, 8, 50, Some((0x2000_0000, 32 << 20)));
    wp.record(0x3000_0000, 16 << 20, 4096, 4, 50, Some((0x2000_0000, 32 << 20)));
    wp.record(0x4000_0000, 1 << 20, 256, 2, 0, None);
    wp.record(0x5000_0000, 12 << 20, 3072, 6, 0, None);
    wp.record(0x6000_0000, 6 << 20, 1536, 10, 0, None);
    assert_eq!(wp.kok_calls, 7);
    assert_eq!(wp.walked_bytes, (2 + 8 + 4 + 16 + 1 + 12 + 6) << 20);
    assert_eq!(wp.walked_kpages, 512 + 2048 + 1024 + 4096 + 256 + 3072 + 1536);
    assert_eq!(wp.dirty_kpages, 16 + 32 + 8 + 4 + 2 + 6 + 10);
    assert_eq!(wp.lock_wait_ns, 400);
    assert_eq!(wp.regions.len(), 2);
    wp.top5.sort_unstable_by_key(|a| std::cmp::Reverse(a.0));
    let top_mb: Vec<usize> = wp.top5.iter().map(|e| e.0 >> 20).collect();
    assert_eq!(top_mb, vec![16, 12, 8, 6, 4]);
}

#[test]
fn cold_ww_promotion_drains_pre_ro_writes_and_veh_reopens_on_post_ro_write() {
    let _one = crate::watch::one_view_test();
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree,
    };
    const MEM_WRITE_WATCH: u32 = 0x0020_0000;

    if !cold_ww_guard_on() {
        return;
    }
    const BLOCKS: usize = 4;
    const BYTES: usize = BLOCKS * PAGE;
    // SAFETY: private MEM_WRITE_WATCH allocation freed before returning.
    let base = unsafe { VirtualAlloc(std::ptr::null(), BYTES, MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH, PAGE_READWRITE) } as usize;
    assert_ne!(base, 0);
    let first = base / PAGE;
    let last = first + BLOCKS;
    for b in first..last {
        cold_ww_reset_streak_and_cooldown(b);
    }

    // Drain initial zero-fill dirty state, then run COLD_STREAK clean askings.
    ask_once(&[(base, base + BYTES)]);
    for _ in 0..COLD_STREAK {
        ask_once(&[(base, base + BYTES)]);
    }
    ask_once_end();
    assert!(
        COLD_WW_PROTECTED.all(first, last),
        "all 4 clean MEM_WRITE_WATCH blocks should promote after COLD_STREAK clean asks"
    );

    // CPU reads on PAGE_READONLY succeed at native speed with 0 faults.
    // SAFETY: committed memory inside our allocation.
    let read_back = unsafe { (base as *const u64).read_volatile() };
    assert_eq!(read_back, 0);
    assert!(COLD_WW_PROTECTED.all(first, last), "reads must not clear COLD_WW_PROTECTED");

    // Pre-RO race-drain check: reopen block 0, set streak = COLD_STREAK - 1,
    // write a dirty byte, and call promote_cold_ww directly with empty `written`.
    // The post-VP GetWriteWatch(RESET) drain MUST capture the dirty page!
    open_cold_ww_range(first, first + 1, false);
    assert!(!COLD_WW_PROTECTED.has_acquire(first));
    cold_ww_set_streak_for_test(first, COLD_STREAK - 1);
    // SAFETY: block 0 was just reopened to PAGE_READWRITE.
    unsafe { *((base + 64) as *mut u64) = 0xDEAD_BEEF };
    let mut drained = Vec::new();
    promote_cold_ww(&[(0, 1, first, first + 1)], &mut drained);
    assert!(COLD_WW_PROTECTED.has_acquire(first), "block 0 should be promoted");
    assert!(
        drained.iter().any(|&(p, _)| p == first),
        "pre-RO dirty write must be drained into `written` by post-VP GetWriteWatch(RESET)"
    );

    // Post-RO write triggers VEH (`handle_cold_ww_fault`): reopens RW, clears bit,
    // stamps cooldown, and the next `ask_once` sees the dirty page in WRITTEN_EPOCHS.
    let epoch_before = next_asking();
    let faults_before = COLD_WW_FAULTS.load(std::sync::atomic::Ordering::Relaxed);
    // SAFETY: VEH reopens COLD_WW_PROTECTED block 1 to PAGE_READWRITE cleanly.
    unsafe { *((base + PAGE + 256) as *mut u64) = 0xCAFE_1234 };
    assert!(!COLD_WW_PROTECTED.has_acquire(first + 1), "VEH must clear COLD_WW_PROTECTED on write");
    assert!(
        COLD_WW_FAULTS.load(std::sync::atomic::Ordering::Relaxed) > faults_before,
        "cold fault counter must increment"
    );
    assert!(
        cold_ww_in_cooldown(first + 1, cold_ww_cur_frame()),
        "faulted block must enter cooldown"
    );
    ask_once(&[(base, base + BYTES)]);
    ask_once_end();
    assert!(
        WRITTEN_EPOCHS.any_after(first + 1, first + 2, epoch_before),
        "next ask_once must observe the post-RO write in WRITTEN_EPOCHS"
    );
    // Remaining untouched blocks stay cold; block 1 stays out of cold during cooldown.
    assert!(COLD_WW_PROTECTED.has_acquire(first));
    assert!(!COLD_WW_PROTECTED.has_acquire(first + 1));
    assert!(COLD_WW_PROTECTED.all(first + 2, last));

    title_memory_freed(base, BYTES);
    assert!(!COLD_WW_PROTECTED.any(first, last), "title_memory_freed must clear COLD_WW_PROTECTED");
    // SAFETY: releasing our own VirtualAlloc reservation.
    unsafe { VirtualFree(base as *mut _, 0, MEM_RELEASE) };
}

#[test]
fn cold_ww_splits_partial_spans_breaks_ahead_gap_and_publishes_all_cold_ahead() {
    let _one = crate::watch::one_view_test();
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree,
    };
    const MEM_WRITE_WATCH: u32 = 0x0020_0000;

    if !cold_ww_guard_on() {
        return;
    }
    const BLOCKS: usize = 6;
    const BYTES: usize = BLOCKS * PAGE;
    // SAFETY: private MEM_WRITE_WATCH allocation freed before returning.
    let base = unsafe { VirtualAlloc(std::ptr::null(), BYTES, MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH, PAGE_READWRITE) } as usize;
    assert_ne!(base, 0);
    let first = base / PAGE;
    let last = first + BLOCKS;
    for b in first..last {
        cold_ww_reset_streak_and_cooldown(b);
    }

    // Promote only middle blocks 2..4 to COLD_WW_PROTECTED while keeping 0..2 and 4..6 hot.
    ask_once(&[(base, base + BYTES)]);
    for _ in 0..COLD_STREAK {
        // Touch blocks 0, 1, 4, 5 every round so only 2..4 stay clean.
        for &b in &[0usize, 1, 4, 5] {
            // SAFETY: hot blocks remain PAGE_READWRITE.
            unsafe { *((base + b * PAGE + 16) as *mut u64) = 1 };
        }
        ask_once(&[(base, base + BYTES)]);
    }
    ask_once_end();
    assert!(!COLD_WW_PROTECTED.any(first, first + 2));
    assert!(COLD_WW_PROTECTED.all(first + 2, first + 4));
    assert!(!COLD_WW_PROTECTED.any(first + 4, last));

    // 1. Partial span [0..6): splits into hot [0..2), cold [2..4), hot [4..6) and publishes full [0..6) in j.ahead.
    ask_once(&[(base, base + BYTES)]);
    assert!(KEPT.load(std::sync::atomic::Ordering::Acquire));
    {
        let j = journal();
        assert!(ahead_contains(&j.ahead, first, last), "merged j.ahead must cover full split span");
    }
    ask_once_end();

    // 2. All-cold submission [2..4): must STILL publish j.ahead + KEPT = true!
    ask_once(&[(base + 2 * PAGE, base + 4 * PAGE)]);
    assert!(KEPT.load(std::sync::atomic::Ordering::Acquire), "all-cold ask_once must set KEPT");
    {
        let j = journal();
        assert!(ahead_contains(&j.ahead, first + 2, first + 4), "all-cold ask_once must publish j.ahead");
    }
    ask_once_end();

    // 3. `ensure_asked` on all-cold and partial-cold ranges.
    let (ep_cold, via_guard) = ensure_asked(base + 2 * PAGE, base + 4 * PAGE, true).expect("all-cold ensure_asked");
    assert!(!via_guard);
    assert!(ep_cold > 0);
    // Write to hot block 0, then call ensure_asked across [0..4) (mixed hot + cold).
    // SAFETY: block 0 is hot PAGE_READWRITE.
    unsafe { *((base + 32) as *mut u64) = 0x55AA };
    let (ep_mix, via_guard_mix) = ensure_asked(base, base + 4 * PAGE, true).expect("mixed ensure_asked");
    assert!(!via_guard_mix);
    assert!(WRITTEN_EPOCHS.any_after(first, first + 1, ep_cold), "mixed ensure_asked must report hot write");
    assert!(ep_mix > ep_cold);
    assert!(COLD_WW_PROTECTED.all(first + 2, first + 4), "cold blocks must stay protected");

    title_memory_freed(base, BYTES);
    // SAFETY: releasing our own VirtualAlloc reservation.
    unsafe { VirtualFree(base as *mut _, 0, MEM_RELEASE) };
}

#[test]
fn cold_ww_skipped_non_promotable_blocks_enter_cooldown_and_never_starve_higher_blocks() {
    let _one = crate::watch::one_view_test();
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree,
    };
    const MEM_WRITE_WATCH: u32 = 0x0020_0000;

    if !cold_ww_guard_on() {
        return;
    }
    const BLOCKS: usize = 3;
    const BYTES: usize = BLOCKS * PAGE;
    // Reserve 3 blocks (192 KiB) with MEM_WRITE_WATCH; commit only 4 KiB of block 0
    // (partial 4 KiB edge!) and commit all of blocks 1..3.
    // SAFETY: private MEM_WRITE_WATCH reservation freed before returning.
    let base = unsafe { VirtualAlloc(std::ptr::null(), BYTES, MEM_RESERVE | MEM_WRITE_WATCH, PAGE_READWRITE) } as usize;
    assert_ne!(base, 0);
    // SAFETY: committing 4 KiB of block 0 and all 128 KiB of blocks 1..3 inside our reservation.
    assert!(!unsafe { VirtualAlloc(base as *const _, KERNEL_PAGE, MEM_COMMIT, PAGE_READWRITE) }.is_null());
    assert!(!unsafe { VirtualAlloc((base + PAGE) as *const _, 2 * PAGE, MEM_COMMIT, PAGE_READWRITE) }.is_null());

    let first = base / PAGE;
    for b in first..(first + BLOCKS) {
        cold_ww_reset_streak_and_cooldown(b);
    }

    ask_once(&[(base, base + BYTES)]);
    for _ in 0..COLD_STREAK {
        ask_once(&[(base, base + BYTES)]);
    }
    ask_once_end();

    assert!(
        !COLD_WW_PROTECTED.has_acquire(first),
        "partially-committed block 0 must not be marked COLD_WW_PROTECTED"
    );
    assert!(
        cold_ww_in_cooldown(first, cold_ww_cur_frame()),
        "skipped partial block 0 must enter cooldown so it cannot starve higher blocks"
    );
    assert!(
        COLD_WW_PROTECTED.all(first + 1, first + BLOCKS),
        "higher-VA committed blocks 1..3 must still promote cleanly"
    );

    title_memory_freed(base, BYTES);
    // SAFETY: releasing our own VirtualAlloc reservation.
    unsafe { VirtualFree(base as *mut _, 0, MEM_RELEASE) };
}

#[test]
fn nothing_new_covered_matches_written_epochs_without_ahead_probe() {
    use std::sync::atomic::AtomicU64;
    let base_page = 0x2000_0000usize / PAGE;
    let start = base_page * PAGE;
    let end = start + 4 * PAGE;
    let now = next_asking();
    let copied: Vec<AtomicU64> = (0..4).map(|_| AtomicU64::new(now)).collect();

    // Even with no `ahead` window active, `nothing_new_covered` returns true when
    // WRITTEN_EPOCHS <= copied_at.
    assert!(nothing_new_covered(start, end, base_page, &copied, 0));

    // Recording a newer write on page 2 immediately makes `nothing_new_covered` return false.
    let newer = next_asking();
    note_global_page(base_page + 2, WHOLE, newer);
    assert!(!nothing_new_covered(start, end, base_page, &copied, 0));
    assert!(nothing_new_covered(start, start + 2 * PAGE, base_page, &copied, 0));

    // Once `ranged >= newer`, `nothing_new_covered` returns true again.
    assert!(nothing_new_covered(start, end, base_page, &copied, newer));
}

/// Pre-screen micro-benchmark for Wave 18 Step 2A (`COLD_WW_PROTECTED`):
/// models the `PID 30636` `wcdemand` workload (128 MiB `MEM_WRITE_WATCH` region:
/// 124 MiB cold + 4 MiB hot, 64 spans/ask) comparing `ask_once` without vs with
/// `COLD_WW_PROTECTED`.
#[test]
#[ignore = "perf-screen"]
fn perf_screen_wave18_cold_ww_ask_once() {
    let _one = crate::watch::one_view_test();
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree,
    };
    const MEM_WRITE_WATCH: u32 = 0x0020_0000;

    const TOTAL_BLOCKS: usize = 2048; // 128 MiB
    const HOT_BLOCKS: usize = 64; // 4 MiB hot, 124 MiB cold
    const BYTES: usize = TOTAL_BLOCKS * PAGE;
    // SAFETY: private MEM_WRITE_WATCH allocation freed before returning.
    let base = unsafe { VirtualAlloc(std::ptr::null(), BYTES, MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH, PAGE_READWRITE) } as usize;
    assert_ne!(base, 0);
    let first = base / PAGE;
    let last = first + TOTAL_BLOCKS;
    for b in first..last {
        cold_ww_reset_streak_and_cooldown(b);
    }

    // Build 64 realistic spans covering the 128 MiB region (2 MiB each).
    let spans: Vec<(usize, usize)> = (0..64)
        .map(|i| (base + i * 32 * PAGE, base + (i + 1) * 32 * PAGE))
        .collect();

    // Baseline: drain initial dirty state, keep blocks unpromoted (reset streak each iter).
    ask_once(&spans);
    ask_once_end();
    const WARMUP: usize = 5;
    const SAMPLES: usize = 25;
    let mut base_samples = Vec::with_capacity(SAMPLES);
    for iter in 0..(WARMUP + SAMPLES) {
        // Keep streak < COLD_STREAK so baseline walks the full 128 MiB via GetWriteWatch.
        for b in first..last {
            cold_ww_clear_streak(b);
        }
        // Dirty 4 pages in the hot 4 MiB region.
        for h in 0..4usize {
            // SAFETY: committed hot blocks.
            unsafe { *((base + h * PAGE + 64) as *mut u64) = iter as u64 };
        }
        let t0 = std::time::Instant::now();
        ask_once(std::hint::black_box(&spans));
        ask_once_end();
        let ns = t0.elapsed().as_nanos() as u64;
        if iter >= WARMUP {
            base_samples.push(ns);
        }
    }

    // Candidate: promote the 124 MiB cold tail via normal `ask_once` streak accumulation.
    for b in (first + HOT_BLOCKS)..last {
        cold_ww_set_streak_for_test(b, COLD_STREAK - 1);
    }
    for round in 0..16usize {
        for h in 0..HOT_BLOCKS {
            // SAFETY: committed hot blocks.
            unsafe { *((base + h * PAGE + 64) as *mut u64) = round as u64 };
        }
        ask_once(&spans);
        ask_once_end();
        if COLD_WW_PROTECTED.all(first + HOT_BLOCKS, last) {
            break;
        }
    }
    assert!(COLD_WW_PROTECTED.all(first + HOT_BLOCKS, last), "124 MiB cold tail must be promoted");
    assert!(!COLD_WW_PROTECTED.any(first, first + HOT_BLOCKS), "4 MiB hot head must stay RW");

    let mut opt_samples = Vec::with_capacity(SAMPLES);
    for iter in 0..(WARMUP + SAMPLES) {
        for h in 0..4usize {
            // SAFETY: committed hot blocks.
            unsafe { *((base + h * PAGE + 64) as *mut u64) = (1000 + iter) as u64 };
        }
        let t0 = std::time::Instant::now();
        ask_once(std::hint::black_box(&spans));
        ask_once_end();
        let ns = t0.elapsed().as_nanos() as u64;
        if iter >= WARMUP {
            opt_samples.push(ns);
        }
    }

    title_memory_freed(base, BYTES);
    // SAFETY: releasing our own VirtualAlloc reservation.
    unsafe { VirtualFree(base as *mut _, 0, MEM_RELEASE) };

    let (bp50, bp95, biqr) = perf_screen_stats(&mut base_samples);
    let (op50, op95, oiqr) = perf_screen_stats(&mut opt_samples);
    let delta = (1.0 - (op50 as f64 / bp50 as f64)) * 100.0;
    println!(
        "[perf-screen] wave18_cold_ww_ask_once (128 MiB MEM_WRITE_WATCH: 124 MiB cold + 4 MiB hot):\n  baseline(full walk)  : p50={:.1}us p95={:.1}us iqr={:.1}us\n  cand_2A (COLD_WW_RO) : p50={:.1}us p95={:.1}us iqr={:.1}us | delta={:+.1}% ({:.1}x)",
        bp50 as f64 / 1e3, bp95 as f64 / 1e3, biqr as f64 / 1e3,
        op50 as f64 / 1e3, op95 as f64 / 1e3, oiqr as f64 / 1e3,
        delta, bp50 as f64 / op50.max(1) as f64,
    );
}

#[test]
fn a_release_forgets_interior_watch_and_diff_flags_even_when_the_base_was_never_watched() {
    use windows_sys::Win32::System::Memory::{MEM_RESERVE, MEM_RELEASE, PAGE_NOACCESS, VirtualAlloc, VirtualFree};
    let _one = one_view_test();
    // SAFETY: private reservation used solely as an address range in this test.
    let ptr = unsafe { VirtualAlloc(std::ptr::null(), 4 * BLOCK, MEM_RESERVE, PAGE_NOACCESS) };
    assert!(!ptr.is_null());
    let base = ptr as usize;
    let block = base / BLOCK + 2;
    WATCHED_BLOCKS.set_range(block, block + 1);
    note_shadow_diff_guarded(block * BLOCK, (block + 1) * BLOCK, true);
    title_memory_freed(base, 0);
    let stale = WATCHED_BLOCKS.any(block, block + 1) || DIFF_ELIGIBLE_BLOCKS.any(block, block + 1);
    WATCHED_BLOCKS.clear_all(block, block + 1);
    clear_diff_blocks(block, block + 1);
    // SAFETY: release the reservation above at its original base.
    assert_ne!(unsafe { VirtualFree(ptr, 0, MEM_RELEASE) }, 0);
    assert!(!stale);
}

#[test]
fn releasing_the_middle_reservation_preserves_both_wc_neighbours() {
    let _one = one_view_test();
    let p = placeholder(3);
    for i in 0..3 {
        crate::shadow::title_memory_write_combined(p + i * BLOCK, BLOCK);
    }
    let parts = || crate::shadow::split_wc_subranges(p as u64, (3 * BLOCK) as u64, 1);
    let before = parts();
    title_memory_freed(p + BLOCK, 0);
    let after = parts();
    for i in 0..3 {
        let at = p + i * BLOCK;
        crate::shadow::write_combined_freed(at, BLOCK);
        // SAFETY: release each placeholder at its own allocation base.
        assert_ne!(unsafe { VirtualFree(at as *mut _, 0, MEM_RELEASE) }, 0);
    }
    let a = p as u64;
    let b = BLOCK as u64;
    assert_eq!(before, Some((vec![], vec![(a, a + 3 * b)])));
    assert_eq!(after, Some((vec![(a + b, a + 2 * b)], vec![(a, a + b), (a + 2 * b, a + 3 * b)])));
}

#[test]
fn decommit_clears_diff_flags_only_for_whole_blocks() {
    let _one = one_view_test();
    // SAFETY: private reservation. We exercise the notification before VirtualFree.
    let ptr = unsafe { VirtualAlloc(std::ptr::null(), 3 * BLOCK, MEM_RESERVE, PAGE_READWRITE) };
    assert!(!ptr.is_null());
    let p = ptr as usize;
    let first = p / BLOCK;
    note_shadow_diff_guarded(p, p + 3 * BLOCK, true);
    note_shadow_diff_guarded(p, p + 3 * BLOCK, false);
    // Start 4 KiB into block 0 and stop 4 KiB before the end of block 2:
    // only block 1 is fully covered; blocks 0 and 2 are partially covered and
    // must keep their diff flags intact.
    title_memory_freed(p + KERNEL_PAGE, 3 * BLOCK - 2 * KERNEL_PAGE);
    let flags = |block| (DIFF_ELIGIBLE_BLOCKS.has(block), NON_DIFF_BLOCKS.has(block));
    let observed = [flags(first), flags(first + 1), flags(first + 2)];
    clear_diff_blocks(first, first + 3);
    // SAFETY: release the reservation at its original base.
    assert_ne!(unsafe { VirtualFree(ptr, 0, MEM_RELEASE) }, 0);
    assert_eq!(observed, [(true, true), (false, false), (true, true)]);
}

#[test]
fn zero_length_release_invalidates_interior_gpu_resident_map_entries() {
    use windows_sys::Win32::System::Memory::{MEM_RELEASE, MEM_RESERVE, PAGE_NOACCESS, VirtualAlloc, VirtualFree};
    let _one = one_view_test();
    // SAFETY: private reservations used solely as distinct VA ranges in this test.
    let ptr = unsafe { VirtualAlloc(std::ptr::null(), 4 * BLOCK, MEM_RESERVE, PAGE_NOACCESS) };
    let other_ptr = unsafe { VirtualAlloc(std::ptr::null(), 2 * BLOCK, MEM_RESERVE, PAGE_NOACCESS) };
    assert!(!ptr.is_null() && !other_ptr.is_null());
    let base = ptr as usize;
    let other = other_ptr as usize;
    let inner_lo = base + 2 * BLOCK;
    let inner_hi = base + 3 * BLOCK;

    let writer_a = crate::shadow::Shadow::unbacked(base as u64, std::ptr::null_mut(), (4 * BLOCK) as u64, true);
    let writer_b = crate::shadow::Shadow::unbacked(other as u64, std::ptr::null_mut(), (2 * BLOCK) as u64, true);
    crate::shadow::gpu_resident_record(&writer_a, inner_lo, inner_hi);
    crate::shadow::gpu_resident_record(&writer_b, other, other + BLOCK);

    let count_overlaps = |lo: usize, hi: usize| -> usize {
        let mut hits = 0usize;
        crate::shadow::gpu_resident_for_each_overlapping(lo, hi, |_, _, _| hits += 1);
        hits
    };
    assert_eq!(count_overlaps(inner_lo, inner_hi), 1);
    assert_eq!(count_overlaps(other, other + BLOCK), 1);

    // Whole-reservation release at `base` with `len == 0` must invalidate the
    // interior `GPU_RESIDENT_MAP` entry without disturbing `other`.
    title_memory_freed(base, 0);
    let stale_inner = count_overlaps(inner_lo, inner_hi);
    let live_other = count_overlaps(other, other + BLOCK);

    title_memory_freed(other, 0);
    crate::shadow::gpu_resident_invalidate_range(inner_lo, inner_hi);
    crate::shadow::gpu_resident_invalidate_range(other, other + BLOCK);
    // SAFETY: release both reservations at their original allocation bases.
    assert_ne!(unsafe { VirtualFree(ptr, 0, MEM_RELEASE) }, 0);
    assert_ne!(unsafe { VirtualFree(other_ptr, 0, MEM_RELEASE) }, 0);
    assert_eq!(stale_inner, 0, "interior GPU_RESIDENT_MAP entry must be invalidated on MEM_RELEASE");
    assert_eq!(live_other, 1, "unrelated reservation's GPU_RESIDENT_MAP entry must remain intact");
}

#[test]
fn partial_4k_mixed_wcdemand_block_promotes_faults_and_drains_cleanly() {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, MEMORY_BASIC_INFORMATION, PAGE_READONLY, PAGE_READWRITE, VirtualAlloc,
        VirtualFree, VirtualQuery,
    };
    const MEM_WRITE_WATCH: u32 = 0x0020_0000;

    let _one = one_view_test();
    assert_eq!(COLD_WC_RESERVE_MIN_BLOCKS, 4);

    // SAFETY: private 64 KiB `MEM_WRITE_WATCH` reservation owned exclusively by this test.
    let ptr = unsafe { VirtualAlloc(std::ptr::null(), BLOCK, MEM_RESERVE | MEM_WRITE_WATCH, PAGE_READWRITE) };
    assert!(!ptr.is_null());
    let base = ptr as usize;
    let block = base / BLOCK;

    // Commit only 2 non-contiguous 4 KiB sub-pages (sub-pages 0 and 5), leaving
    // the remaining 14 sub-pages `MEM_RESERVE` (mirroring `wcdemand` 4 KiB holes).
    // SAFETY: committing two 4 KiB sub-pages inside our reservation.
    unsafe {
        let p0 = VirtualAlloc(base as *const _, KERNEL_PAGE, MEM_COMMIT, PAGE_READWRITE);
        let p5 = VirtualAlloc((base + 5 * KERNEL_PAGE) as *const _, KERNEL_PAGE, MEM_COMMIT, PAGE_READWRITE);
        assert!(!p0.is_null() && !p5.is_null());
        (base as *mut u8).write_volatile(0xA5);
    }

    // Drain initial write-watch bit before promotion.
    let mut initial = Vec::new();
    assert!(kernel_written_into(block, block + 1, &mut initial));
    assert_eq!(initial, vec![(block, 1u16 << 0)]);

    install();
    cold_ww_reset_streak_and_cooldown(block);
    let mut drained = Vec::new();
    let promoted = promote_cold_ww_partial_block(block, cold_ww_cur_frame(), &mut drained);
    assert!(promoted, "mixed 4 KiB committed/reserved block must promote cleanly");
    assert!(COLD_WW_PROTECTED.has_acquire(block));

    // Verify sub-pages 0 and 5 are `MEM_COMMIT && PAGE_READONLY`, while sub-page 1
    // remained `MEM_RESERVE` (never committed or touched by `VirtualProtect`).
    let query_state = |addr: usize| -> (u32, u32) {
        // SAFETY: plain out struct filled by `VirtualQuery`.
        let mut mbi: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: querying inside our live reservation.
        let n = unsafe { VirtualQuery(addr as *const _, &mut mbi, size_of_val(&mbi)) };
        assert_ne!(n, 0);
        (mbi.State, mbi.Protect)
    };
    assert_eq!(query_state(base), (MEM_COMMIT, PAGE_READONLY));
    assert_eq!(query_state(base + KERNEL_PAGE).0, MEM_RESERVE);
    assert_eq!(query_state(base + 5 * KERNEL_PAGE), (MEM_COMMIT, PAGE_READONLY));

    // Writing to committed sub-page 5 must fault through `handle_cold_ww_fault`,
    // reopen sub-pages 0 and 5 to `PAGE_READWRITE`, keep sub-page 1 `MEM_RESERVE`,
    // and record dirty bit 5 in `GetWriteWatch`.
    // SAFETY: sub-page 5 is committed and VEH reopens it to `PAGE_READWRITE`.
    let readback = unsafe {
        ((base + 5 * KERNEL_PAGE) as *mut u8).write_volatile(0x5A);
        ((base + 5 * KERNEL_PAGE) as *const u8).read_volatile()
    };
    assert_eq!(readback, 0x5A);
    assert!(!COLD_WW_PROTECTED.has_acquire(block));
    assert_eq!(query_state(base), (MEM_COMMIT, PAGE_READWRITE));
    assert_eq!(query_state(base + KERNEL_PAGE).0, MEM_RESERVE);
    assert_eq!(query_state(base + 5 * KERNEL_PAGE), (MEM_COMMIT, PAGE_READWRITE));

    let mut after = Vec::new();
    assert!(kernel_written_into(block, block + 1, &mut after));
    assert!(
        after.iter().any(|&(p, m)| p == block && (m & (1u16 << 5)) != 0),
        "dirty bit 5 must not be lost after VEH reopen; got {after:?}"
    );

    forget_cold_ww_range(block, block + 1, false);
    // SAFETY: release our private reservation.
    assert_ne!(unsafe { VirtualFree(ptr, 0, MEM_RELEASE) }, 0);
}

#[test]
fn promote_cold_ww_self_heals_evicted_watched_region() {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree};
    const MEM_WRITE_WATCH: u32 = 0x0020_0000;

    let _one = one_view_test();
    // SAFETY: private 2-block `MEM_WRITE_WATCH` reservation owned exclusively by this test.
    let ptr = unsafe { VirtualAlloc(std::ptr::null(), 2 * BLOCK, MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH, PAGE_READWRITE) };
    assert!(!ptr.is_null());
    let base = ptr as usize;
    let b0 = base / BLOCK;

    let mut written = Vec::new();
    assert!(kernel_written_into(b0, b0 + 2, &mut written));
    assert!(WATCHED_BLOCKS.has_acquire(b0));
    assert!(WATCHED_BLOCKS.has_acquire(b0 + 1));

    // Simulate a partial `MEM_COMMIT`/`MEM_DECOMMIT` evicting the entire reservation
    // from `WATCHED_REGIONS` while block `b0 + 1` keeps `WATCHED_BLOCKS == 1`.
    WATCHED_BLOCKS.clear_all(b0, b0 + 1);
    forget_watched_regions(b0, b0 + 1);
    {
        let regs = WATCHED_REGIONS.read().unwrap_or_else(|e| e.into_inner());
        assert!(watched_region_of(&regs, b0 + 1).is_none());
    }

    // Prime block `b0 + 1` to promote on the next `promote_cold_ww` call.
    cold_ww_reset_streak_and_cooldown(b0 + 1);
    cold_ww_set_streak_for_test(b0 + 1, COLD_STREAK - 1);
    let mut drain = Vec::new();
    promote_cold_ww(&[(0, 0, b0 + 1, b0 + 2)], &mut drain);

    let healed = {
        let regs = WATCHED_REGIONS.read().unwrap_or_else(|e| e.into_inner());
        watched_region_of(&regs, b0 + 1).is_some()
    };
    let promoted = COLD_WW_PROTECTED.has_acquire(b0 + 1);

    forget_cold_ww_range(b0, b0 + 2, true);
    WATCHED_BLOCKS.clear_all(b0, b0 + 2);
    forget_watched_regions(b0, b0 + 2);
    // SAFETY: release our private reservation.
    assert_ne!(unsafe { VirtualFree(ptr, 0, MEM_RELEASE) }, 0);

    assert!(healed, "promote_cold_ww must self-heal evicted WATCHED_REGIONS");
    assert!(promoted, "self-healed cold block must promote cleanly to COLD_WW_PROTECTED");
}

#[test]
fn cold_ww_meta_has_zero_alias_across_16gib_stride_and_skips_unwatched_open() {
    // Use high synthetic block indices in distinct 4 GiB / 16 GiB VA chunks
    // (never colliding with real process allocations).
    let b_a = (0x200usize << 16) + 7; // chunk 512
    let b_b = b_a + (1 << 18); // +16 GiB stride (chunk 516)
    let b_unwatched = (0x208usize << 16) + 11; // chunk 520 (never watched)

    cold_ww_reset_streak_and_cooldown(b_a);
    cold_ww_reset_streak_and_cooldown(b_b);
    cold_ww_set_streak_for_test(b_a, 77);
    assert_eq!(
        COLD_WW_META
            .slot_existing(b_a)
            .map(|s| (s.load(std::sync::atomic::Ordering::Acquire) >> COLD_COOLDOWN_STREAK_SHIFT) as u8),
        Some(77)
    );
    // Stamping cooldown at +16 GiB stride must NEVER clobber `b_a`'s streak or cooldown.
    cold_ww_stamp_explicit_cooldown(b_b, 100);
    assert!(cold_ww_in_cooldown(b_b, 100));
    assert!(!cold_ww_in_cooldown(b_a, 100));
    assert_eq!(
        COLD_WW_META
            .slot_existing(b_a)
            .map(|s| (s.load(std::sync::atomic::Ordering::Acquire) >> COLD_COOLDOWN_STREAK_SHIFT) as u8),
        Some(77)
    );

    // Calling `open_cold_ww_range` on an unwatched, unprotected range (like a
    // `MEM_MAPPED` view heap) must fast-skip with ZERO piece allocation.
    assert!(!WATCHED_BLOCKS.has_acquire(b_unwatched));
    assert!(!COLD_WW_PROTECTED.has_acquire(b_unwatched));
    open_cold_ww_range(b_unwatched, b_unwatched + 16, true);
    assert!(
        COLD_WW_META.slot_existing(b_unwatched).is_none(),
        "unwatched open_cold_ww_range must not allocate a ColdWwPiece"
    );

    cold_ww_reset_streak_and_cooldown(b_a);
    cold_ww_reset_streak_and_cooldown(b_b);
}

#[test]
fn cold_ww_meta_cooldown_wrap_and_veh_no_alloc_slot_existing() {
    // 1. Wrap-safe 23-bit `until_frame` arithmetic across `COLD_COOLDOWN_FRAME_MASK`.
    let near_wrap = COLD_COOLDOWN_FRAME_MASK - 10;
    let until = cold_ww_until_for(near_wrap, COLD_COOLDOWN_EXPLICIT);
    assert_ne!(until, 0);
    assert!(cold_ww_until_active(until, near_wrap));
    assert!(cold_ww_until_active(until, COLD_COOLDOWN_FRAME_MASK));
    assert!(cold_ww_until_active(until, 0));
    assert!(cold_ww_until_active(until, until - 1));
    assert!(!cold_ww_until_active(until, until));
    assert!(!cold_ww_until_active(until, until + 1));
    // Exact wrap to 0 maps to 1 (0 is reserved for "no cooldown").
    assert_eq!(cold_ww_until_for(COLD_COOLDOWN_FRAME_MASK - 9, 10), 1);
    assert!(!cold_ww_until_active(0, 0));

    // 2. VEH path (`cold_ww_stamp_cooldown_veh`) uses `slot_existing` and NEVER allocates.
    let b_fresh = (0x210usize << 16) + 3; // chunk 528 (never allocated)
    assert!(COLD_WW_META.slot_existing(b_fresh).is_none());
    cold_ww_stamp_cooldown_veh(b_fresh, 500);
    assert!(
        COLD_WW_META.slot_existing(b_fresh).is_none(),
        "VEH cooldown stamp must stay strictly allocation-free"
    );

    // 3. When the piece already exists (as guaranteed for promoted blocks), VEH
    //    escalates tier 0 -> 1 (180 frames) -> 2 (600 frames) and clears streak.
    let b_alloc = (0x211usize << 16) + 5; // chunk 529
    cold_ww_set_streak_for_test(b_alloc, COLD_STREAK);
    cold_ww_stamp_cooldown_veh(b_alloc, near_wrap);
    let p1 = COLD_WW_META
        .slot_existing(b_alloc)
        .unwrap()
        .load(std::sync::atomic::Ordering::Acquire);
    assert_eq!((p1 >> COLD_COOLDOWN_STREAK_SHIFT) as u8, 0);
    assert_eq!((p1 >> COLD_COOLDOWN_TIER_SHIFT) & COLD_COOLDOWN_TIER_MASK, 1);
    assert!(cold_ww_in_cooldown(b_alloc, near_wrap));
    assert!(cold_ww_in_cooldown(b_alloc, 0));
    cold_ww_stamp_cooldown_veh(b_alloc, near_wrap);
    let p2 = COLD_WW_META
        .slot_existing(b_alloc)
        .unwrap()
        .load(std::sync::atomic::Ordering::Acquire);
    assert_eq!((p2 >> COLD_COOLDOWN_TIER_SHIFT) & COLD_COOLDOWN_TIER_MASK, 2);
    cold_ww_reset_streak_and_cooldown(b_alloc);
}

#[test]
fn vp_permit_respects_limit_and_serializes_concurrent_callers() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    // limit=0: unlimited no-op.
    assert!(matches!(acquire_vp_permit_with(0), VpPermit::None));

    // limit=1 and limit=2: verify max simultaneous active callers never exceeds `limit`.
    for limit in [1usize, 2] {
        let active = Arc::new(AtomicUsize::new(0));
        let max_seen = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(std::sync::Barrier::new(6));
        let mut handles = Vec::new();
        for _ in 0..6 {
            let active = active.clone();
            let max_seen = max_seen.clone();
            let barrier = barrier.clone();
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                for _ in 0..40 {
                    let _permit = acquire_vp_permit_with(limit);
                    let now = active.fetch_add(1, Ordering::AcqRel) + 1;
                    max_seen.fetch_max(now, Ordering::AcqRel);
                    std::thread::yield_now();
                    active.fetch_sub(1, Ordering::AcqRel);
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        assert!(
            max_seen.load(Ordering::Acquire) <= limit,
            "limit={limit}: observed {} simultaneous holders",
            max_seen.load(Ordering::Acquire)
        );
    }
}

#[test]
fn small_cold_bridge_merges_le_4_blocks_and_preserves_large_deserts() {
    let regions = [(100usize, 1000usize)];
    // Pieces separated by a 4-block cold gap (101..105) and then a 5-block cold desert (106..111).
    let pieces = [(100, 101), (105, 106), (111, 112)];
    let is_cold = |lo: usize, hi: usize| (lo == 101 && hi == 105) || (lo == 106 && hi == 111);

    // With `small_cold_bridge = 4` inside confirmed region: 4-block cold gap merges, 5-block desert breaks!
    let mut out = Vec::new();
    build_ask_runs(&pieces, &regions, 16, Some(4), |_, _| false, is_cold, &mut out);
    assert_eq!(out, vec![(0, 2, 100, 106), (2, 3, 111, 112)]);

    // With `small_cold_bridge = 0`: both cold gaps break.
    out.clear();
    build_ask_runs(&pieces, &regions, 16, Some(0), |_, _| false, is_cold, &mut out);
    assert_eq!(out, vec![(0, 1, 100, 101), (1, 2, 105, 106), (2, 3, 111, 112)]);

    // Outside any confirmed region (`regions = []`): small cold gap MUST NOT bridge.
    out.clear();
    build_ask_runs(&pieces, &[], 16, Some(4), |_, _| false, is_cold, &mut out);
    assert_eq!(out, vec![(0, 1, 100, 101), (1, 2, 105, 106), (2, 3, 111, 112)]);

    // Protected/view block in the 4-block gap MUST NEVER be bridged.
    out.clear();
    build_ask_runs(&pieces, &regions, 16, Some(4), |lo, hi| lo < 103 && hi > 102, is_cold, &mut out);
    assert_eq!(out, vec![(0, 1, 100, 101), (1, 2, 105, 106), (2, 3, 111, 112)]);
}

#[test]
fn w12_vp_permit_dekker_zero_lost_wakeups_under_contention() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    // High-contention Dekker stress: 8 threads x 80 acquires on limit=2 must
    // complete cleanly with zero lost wakeups and zero waiter leak.
    let active = Arc::new(AtomicUsize::new(0));
    let max_seen = Arc::new(AtomicUsize::new(0));
    let barrier = Arc::new(std::sync::Barrier::new(8));
    let mut handles = Vec::new();
    for _ in 0..8 {
        let active = active.clone();
        let max_seen = max_seen.clone();
        let barrier = barrier.clone();
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            for _ in 0..80 {
                let _p = acquire_vp_permit_with(2);
                let cur = active.fetch_add(1, Ordering::AcqRel) + 1;
                max_seen.fetch_max(cur, Ordering::AcqRel);
                // Hold briefly to force both spin and Condvar waiter paths.
                std::thread::yield_now();
                active.fetch_sub(1, Ordering::AcqRel);
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    assert!(max_seen.load(Ordering::Acquire) <= 2);
    assert_eq!(VP_SEM_ACTIVE.load(Ordering::SeqCst), 0);
    assert_eq!(VP_SEM_WAITERS.load(Ordering::SeqCst), 0);
}

#[test]
fn w15_written_beside_word_and_guards_all_match_per_block_semantics() {
    // Use high synthetic blocks in a dedicated word far from real process VAs.
    let word = 0x220usize << 10; // chunk 544, word 0
    let b0 = word * 64 + 3;
    let b1 = word * 64 + 17;
    let b2 = word * 64 + 62;
    let mask = (1u64 << 3) | (1u64 << 17) | (1u64 << 62);

    // 1. `guards_all` fast-path (`PROTECTED.all`) + fallback (`PENDING_PROTECT`).
    PROTECTED.clear_all(b0, b0 + 4);
    PENDING_PROTECT.clear_all(b0, b0 + 4);
    assert!(!guards_all(b0, b0 + 4));
    PROTECTED.set_range(b0, b0 + 4);
    assert!(guards_all(b0, b0 + 4));
    PROTECTED.clear(b0 + 2);
    assert!(!guards_all(b0, b0 + 4));
    PENDING_PROTECT.set(b0 + 2);
    assert!(guards_all(b0, b0 + 4));
    PROTECTED.clear_all(b0, b0 + 4);
    PENDING_PROTECT.clear_all(b0, b0 + 4);

    // 2. `written_beside_word` sets `BESIDE`, clears `PUBLISHED`, and bumps `SHARD_EPOCH`.
    BESIDE.clear_word_mask(word, mask);
    PUBLISHED.set_range(b0, b0 + 1);
    PUBLISHED.set_range(b1, b1 + 1);
    PUBLISHED.set_range(b2, b2 + 1);
    let shard = word & (GUARD_SHARDS - 1);
    let epoch_before = SHARD_EPOCH[shard].0.load(std::sync::atomic::Ordering::Acquire);

    written_beside_word(word, mask);

    assert!(BESIDE.has(b0) && BESIDE.has(b1) && BESIDE.has(b2));
    assert!(!PUBLISHED.0.any(b0, b0 + 1));
    assert!(!PUBLISHED.0.any(b1, b1 + 1));
    assert!(!PUBLISHED.0.any(b2, b2 + 1));
    assert!(
        SHARD_EPOCH[shard].0.load(std::sync::atomic::Ordering::Acquire) > epoch_before,
        "written_beside_word must bump SHARD_EPOCH"
    );
    BESIDE.clear_word_mask(word, mask);
}
