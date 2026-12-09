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
        title_memory_remapped(view, bytes);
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
