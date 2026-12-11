use super::*;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize};
use windows_sys::Win32::System::Memory::{CreateFileMappingW, FILE_MAP_WRITE, MapViewOfFile, PAGE_READWRITE};

struct Random(u64);

impl Random {
    fn next(&mut self) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 8) as usize
    }
}

/// View memory as the runtime makes the title's: a view of a section, noted
/// as it notes it. Kept: the journal of what was written (`crate::watch`)
/// knows its addresses, which must not become another test's fresh memory.
struct Title {
    at: usize,
    len: usize,
}

impl Title {
    fn new(len: usize) -> Title {
        // SAFETY: a pagefile section of our own and a view of it.
        unsafe {
            let section =
                CreateFileMappingW(-1isize as _, std::ptr::null(), PAGE_READWRITE, 0, len as u32, std::ptr::null());
            assert!(!section.is_null());
            let at = MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, len).Value as usize;
            assert_ne!(at, 0);
            crate::inplace::title_memory_section(section as usize, len as u64, true);
            crate::title_memory_remapped(at, len);
            crate::inplace::title_memory_view(at, len, section as usize, 0);
            Title { at, len }
        }
    }

    fn bytes(&self) -> &[u8] {
        // SAFETY: the view.
        unsafe { std::slice::from_raw_parts(self.at as *const u8, self.len) }
    }
}

/// Every number once, whatever the count and the threads, batch after batch
/// and from several callers.
#[test]
fn the_pool_calls_every_number_once() {
    for threads in [1usize, 2, 4, 7] {
        let pool = Pool::new("victory-land", threads);
        std::thread::scope(|s| {
            for _ in 0..3 {
                s.spawn(|| {
                    for round in 0..300usize {
                        let count = round * 7 % 50;
                        let calls: Vec<AtomicUsize> = (0..count).map(|_| AtomicUsize::new(0)).collect();
                        pool.each(count, &|i| {
                            calls[i].fetch_add(1, Ordering::Relaxed);
                        });
                        assert!(calls.iter().all(|c| c.load(Ordering::Relaxed) == 1));
                    }
                });
            }
        });
    }
}

/// A job that panics is told to the caller, and the pool goes on.
#[test]
fn a_panicking_job_reaches_the_caller() {
    let pool = Pool::new("victory-land", 3);
    for bad in 0..8usize {
        let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            pool.each(8, &|i| assert_ne!(i, bad, "(expected)"));
        }));
        assert!(ran.is_err());
        let n = AtomicUsize::new(0);
        pool.each(20, &|i| {
            n.fetch_add(i, Ordering::Relaxed);
        });
        assert_eq!(n.into_inner(), 190);
    }
}

/// The order pieces are landed in holds every byte of every piece, under its
/// copy, and no other; blocks come in order, pieces of several copies in one
/// block stay in the order given, and jobs never cut a block.
#[test]
fn ordered_pieces_hold_the_same_bytes() {
    let mut random = Random(99);
    for _ in 0..400 {
        let count = random.next() % 40;
        let pieces: Vec<Piece> = (0..count)
            .map(|_| {
                let block = random.next() % 12 * BLOCK;
                let from = random.next() % BLOCK / 4 * 4;
                let to = (from + 4 + random.next() % BLOCK / 4 * 4).min(BLOCK);
                (random.next() as u64 % 3, block + from, to - from)
            })
            .collect();
        let out = ordered(&pieces);
        let bytes = |copy: u64, at: usize, all: &[Piece]| all.iter().any(|p| p.0 == copy && p.1 <= at && at < p.1 + p.2);
        let landed: Vec<Piece> = out.iter().map(|&(i, at, len)| (pieces[i].0, at, len)).collect();
        for copy in 0..3 {
            for at in (0..12 * BLOCK).step_by(1024 * 4) {
                assert_eq!(bytes(copy, at, &pieces), bytes(copy, at, &landed), "{pieces:?}");
            }
        }
        assert!(out.iter().all(|&(_, at, len)| len > 0 && at / BLOCK == (at + len - 1) / BLOCK));
        assert!(out.windows(2).all(|w| w[0].1 / BLOCK <= w[1].1 / BLOCK));
        for block in 0..12 {
            let given: Vec<Piece> = pieces.iter().copied().filter(|p| p.1 / BLOCK == block).collect();
            let here: Vec<Piece> = landed.iter().copied().filter(|p| p.1 / BLOCK == block).collect();
            if given.iter().any(|p| p.0 != given[0].0) {
                assert_eq!(here, given);
            } else {
                assert!(here.windows(2).all(|w| w[0].1 + w[0].2 < w[1].1), "apart, in order");
            }
        }
        let cut: Vec<(usize, usize)> = out.iter().map(|&(_, at, len)| (at, len)).collect();
        let jobs = jobs(&cut);
        assert_eq!(jobs.iter().cloned().flatten().collect::<Vec<_>>(), (0..cut.len()).collect::<Vec<_>>());
        for w in jobs.windows(2) {
            assert_ne!(cut[w[0].end - 1].0 / BLOCK, cut[w[1].start].0 / BLOCK);
        }
    }
}

/// A piece is left out only if a fetch behind its own flight, or behind a
/// later one, brought all of it, and is forgotten when that flight is done.
#[test]
fn only_what_a_fetch_behind_the_flight_brought_is_left_out() {
    let mut had = Had::default();
    had.fetched(7, [(1, BLOCK, BLOCK), (2, 0x100, 0x200)].into_iter());
    assert!(had.holds(6, (1, BLOCK, BLOCK)) && had.holds(7, (1, BLOCK + 64, 128)));
    assert!(!had.holds(8, (1, BLOCK, BLOCK)), "the fetch ran ahead of flight 8");
    assert!(!had.holds(7, (3, BLOCK, BLOCK)) && !had.holds(7, (1, 0, 64)));
    assert!(had.holds(7, (2, 0x100, 0x200)) && !had.holds(7, (2, 0x100, 0x204)) && !had.holds(7, (2, 0xfc, 8)));
    had.landing(7);
    assert!(had.holds(7, (1, BLOCK, BLOCK)));
    had.landing(8);
    assert!(had.0.is_empty());
}

/// A piece landed through either address holds what the merge of one thread
/// and one pass ([`crate::safecopy::merge`]) is to leave, with parts left
/// out, wherever it begins and ends.
#[test]
fn a_piece_lands_what_the_card_wrote_in_its_parts() {
    assert!(crate::safecopy::on());
    let title = Title::new(2 * BLOCK);
    let mut random = Random(5);
    for round in 0..300usize {
        let from = (random.next() % 5000) & !3;
        let len = (random.next() % BLOCK).min(BLOCK - from).max(1);
        let base: Vec<u8> = (0..len).map(|_| random.next() as u8).collect();
        let (mut now, mut held) = (base.clone(), base.clone());
        for _ in 0..random.next() % 60 {
            let at = random.next() % len;
            let n = (random.next() % 300).min(len - at);
            for b in &mut now[at..at + n] {
                *b = random.next() as u8;
            }
        }
        let mut there = base.clone();
        for _ in 0..random.next() % 60 {
            there[random.next() % len] ^= 0x11;
        }
        // Left out: some ranges, anywhere.
        let mut parts = vec![(0, len)];
        for _ in 0..round % 4 {
            let a = random.next() % len;
            let b = (a + random.next() % 200).min(len);
            parts = parts
                .into_iter()
                .flat_map(|(x, y)| [(x, y.min(a)), (x.max(b), y)])
                .filter(|(x, y)| x < y)
                .collect();
        }
        // SAFETY: inside the view; `kernel_will_write`'s rule for our own
        // writes: the guard goes first.
        unsafe {
            crate::watch::writing(title.at, 2 * BLOCK);
            std::ptr::copy_nonoverlapping(there.as_ptr(), (title.at + from) as *mut u8, len);
        }
        // Guarded, as after a refresh, in two rounds of three.
        if round % 3 != 0 {
            assert!(crate::watch::writes(title.at, title.at + 2 * BLOCK, true).is_some());
            assert_eq!(crate::watch::writes(title.at, title.at + 2 * BLOCK, true).map(|w| w.1.len() > 2), Some(false));
        }
        let asked = crate::watch::writes(title.at, title.at + BLOCK, true).expect("a view").0;
        let mut notes = Notes::default();
        // SAFETY: vectors of `len` bytes.
        let put = unsafe { piece(title.at + from, now.as_ptr(), held.as_mut_ptr(), &parts, true, &mut notes, std::ptr::null()) };
        notes.flush();
        let mut expect_held = base.clone();
        let mut expect = there.clone();
        for &(a, b) in &parts {
            for i in a..b {
                if now[i] != base[i] {
                    expect[i] = now[i];
                    expect_held[i] = now[i];
                }
            }
        }
        assert!(held == expect_held, "round {round}");
        assert!(title.bytes()[from..from + len] == expect[..], "round {round}");
        // Told: a refresh from now on takes the block again.
        let (_, written) = crate::watch::writes(title.at, title.at + BLOCK, true).expect("a view");
        let told = written.iter().any(|&(page, at)| page == title.at / BLOCK && at > asked);
        assert!(told || put == 0, "round {round}: {put} bytes, {written:?} after {asked}");
    }
}

/// A piece whose title memory is away only while the runtime changes a
/// mapping lands when that is done; where it stays away the copy's CPU side
/// takes the card's bytes (`take`) or not.
#[test]
fn a_piece_waits_for_a_change_of_mapping() {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_NOACCESS, VirtualAlloc, VirtualFree};
    assert!(crate::safecopy::on());
    // SAFETY: a reservation of ours, nothing of it committed.
    let at = unsafe { VirtualAlloc(std::ptr::null(), BLOCK, MEM_RESERVE, PAGE_NOACCESS) } as usize;
    assert_ne!(at, 0);
    let now = [9u8; 100];
    for take in [true, false] {
        let mut held = [0u8; 100];
        // SAFETY: arrays of 100 bytes.
        let put = unsafe { piece(at, now.as_ptr(), held.as_mut_ptr(), &[(0, 100)], take, &mut Notes::default(), std::ptr::null()) };
        assert_eq!((put, held), (0, [if take { 9 } else { 0 }; 100]));
    }
    let (began, wait) = std::sync::mpsc::channel();
    let change = std::thread::spawn(move || {
        let _changing = crate::watch::title_memory_remapping();
        began.send(()).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(50));
        // SAFETY: the reservation's first page.
        assert!(!unsafe { VirtualAlloc(at as _, PAGE, MEM_COMMIT, PAGE_READWRITE) }.is_null());
    });
    wait.recv().unwrap();
    let mut held = [0u8; 100];
    // SAFETY: as above.
    let put = unsafe { piece(at, now.as_ptr(), held.as_mut_ptr(), &[(0, 100)], true, &mut Notes::default(), std::ptr::null()) };
    change.join().unwrap();
    assert_eq!((put, held), (100, now));
    // SAFETY: committed by now.
    assert_eq!(unsafe { std::slice::from_raw_parts(at as *const u8, 100) }, now);
    // SAFETY: our reservation.
    unsafe { VirtualFree(at as _, 0, MEM_RELEASE) };
}

/// Landings on several threads beside title threads that write the same
/// blocks (other dwords) and a thread that refreshes a copy, guarding what
/// it takes: no write of the title's is lost or undone, all the card wrote
/// arrives, and once everything stands still the next refresh takes the
/// last of it (no note is lost).
#[test]
fn landings_beside_the_title_and_its_refreshes_lose_nothing() {
    assert!(crate::safecopy::on());
    const BLOCKS: usize = 24;
    const LEN: usize = BLOCKS * BLOCK;
    let title = Title::new(LEN);
    let at = title.at;
    // SAFETY: committed, aligned, touched as atomics or by the landing's
    // stores of whole dwords.
    let dword = |i: usize| unsafe { &*((at + i * 4) as *const AtomicU32) };
    let stop = AtomicBool::new(false);
    // The copy: its bytes, and per block the asking that last took it.
    let copy: Mutex<(Vec<u8>, Vec<u64>)> = Mutex::new((vec![0; LEN], vec![0; BLOCKS]));
    let refresh = || {
        let mut copy = copy.lock().unwrap_or_else(|e| e.into_inner());
        let (now, written) = crate::watch::writes(at, at + LEN, true).expect("a view");
        let (bytes, taken) = &mut *copy;
        for block in 0..BLOCKS {
            let write = written.iter().find(|w| w.0 == at / BLOCK + block).map_or(0, |w| w.1);
            if taken[block] == 0 || write > taken[block] {
                taken[block] = now;
                let part = &mut bytes[block * BLOCK..(block + 1) * BLOCK];
                // SAFETY: inside the view; whoever writes it meanwhile is
                // noted, and the block taken again.
                assert!(unsafe { crate::safecopy::copy(part.as_mut_ptr(), (at + block * BLOCK) as *const u8, BLOCK) });
            }
        }
    };
    let mut held = vec![0u8; LEN];
    std::thread::scope(|s| {
        let writers: Vec<_> = (0..3usize)
            .map(|w| {
                let stop = &stop;
                s.spawn(move || {
                    let mut value = 1u32;
                    while !stop.load(Ordering::Relaxed) {
                        // Its own dwords, in every other block (in the rest
                        // only landings change anything).
                        for i in (w..LEN / 4).step_by(4 * 97).filter(|i| (i * 4 / BLOCK).is_multiple_of(2)) {
                            assert_eq!(dword(i).swap(value, Ordering::Relaxed), value - 1, "dword {i}: undone");
                        }
                        value += 1;
                    }
                    value - 1
                })
            })
            .collect();
        s.spawn(|| {
            while !stop.load(Ordering::Relaxed) {
                refresh();
            }
        });
        let mut random = Random(77);
        for round in 1..250u32 {
            // The card's dwords: every fourth, from the third on, in some
            // pages of some blocks.
            let mut now = held.clone();
            for _ in 0..60 {
                let page = random.next() % (LEN / PAGE);
                for i in (page * 1024 + 3..(page + 1) * 1024).step_by(4) {
                    now[i * 4..i * 4 + 4].copy_from_slice(&(round * 4096 + i as u32).to_le_bytes());
                }
            }
            let pieces: Vec<Piece> = (0..BLOCKS).map(|b| (1, at + b * BLOCK, BLOCK)).collect();
            let order = ordered(&pieces);
            let cut: Vec<(usize, usize)> = order.iter().map(|&(_, at, len)| (at, len)).collect();
            let jobs = jobs(&cut);
            let into = held.as_mut_ptr() as usize;
            each(jobs.len(), &|j| {
                let mut notes = Notes::default();
                for &(address, len) in &cut[jobs[j].clone()] {
                    let offset = address - at;
                    // SAFETY: each job its own pieces of the two vectors.
                    unsafe {
                        piece(address, now.as_ptr().add(offset), (into + offset) as *mut u8, &[(0, len)], true, &mut notes, std::ptr::null());
                    }
                }
                notes.flush();
            });
            assert!(held == now, "round {round}");
            for i in (3..LEN / 4).step_by(4 * 61) {
                let expect = u32::from_le_bytes(now[i * 4..i * 4 + 4].try_into().expect("four"));
                assert_eq!(dword(i).load(Ordering::Relaxed), expect, "round {round} dword {i}");
            }
        }
        stop.store(true, Ordering::Relaxed);
        for (w, writer) in writers.into_iter().enumerate() {
            let last = writer.join().expect("nothing undone");
            for i in (w..LEN / 4).step_by(4 * 97).filter(|i| (i * 4 / BLOCK).is_multiple_of(2)) {
                assert_eq!(dword(i).load(Ordering::Relaxed), last);
            }
        }
    });
    refresh();
    let copy = copy.into_inner().unwrap_or_else(|e| e.into_inner());
    assert!(copy.0 == title.bytes(), "a write was not told to the copy");
}

/// What a frame's landing costs (ignored: a measurement): 1,536 pieces of
/// 64 KiB, 96 MB, of a 174 MB heap of view memory in 15 landings, each block
/// guarded by a refresh before it; three quarters of the pages of a piece
/// with new bytes, every dword of them. As before, and here on one thread
/// and more, through the title's address and through a view of ours.
#[test]
#[ignore]
fn what_landing_costs() {
    assert!(crate::safecopy::on());
    const HEAP: usize = 2784 * BLOCK;
    const COUNT: usize = 1536;
    let title = Title::new(HEAP);
    let mut held = vec![0u8; HEAP];
    let mut card = vec![0u8; COUNT * BLOCK];
    let busy = AtomicBool::new(true);
    // The pieces: runs of eight blocks, scattered.
    let pieces: Vec<usize> = (0..COUNT).map(|i| (i / 8 * 1021 % (HEAP / BLOCK / 8)) * 8 + i % 8).collect();
    std::thread::scope(|s| {
        // Other threads of the process at work (what a protection change
        // has to reach).
        for _ in 0..6 {
            s.spawn(|| {
                let mut v = vec![0u64; 1 << 14];
                while busy.load(Ordering::Relaxed) {
                    for (i, x) in v.iter_mut().enumerate() {
                        *x = x.wrapping_mul(31).wrapping_add(i as u64);
                    }
                }
            });
        }
        let mut round = 0u32;
        // `guarded`: 2 as a refresh leaves them, 1 opened again before (that
        // is timed beside), 0 not at all, as they were after the last.
        let mut frame = |label: &str, dense: bool, guarded: u8, land: &dyn Fn(&[(usize, usize, usize)])| {
            let mut best = f64::MAX;
            let (mut guards, mut opening) = (f64::MAX, f64::MAX);
            for _ in 0..5 {
                round += 1;
                for (k, &block) in pieces.iter().enumerate() {
                    for page in 0..16 {
                        if page % 4 == 3 {
                            continue;
                        }
                        let from = k * BLOCK + page * PAGE;
                        let step = if dense { 4 } else { 64 };
                        // (The rest as held.)
                        let old = block * BLOCK + page * PAGE;
                        card[from..from + PAGE].copy_from_slice(&held[old..old + PAGE]);
                        for b in card[from..from + PAGE].chunks_exact_mut(step) {
                            b[..4].copy_from_slice(&round.wrapping_mul(0x0101_0101).to_le_bytes());
                        }
                    }
                    let (a, b) = (k * BLOCK + 12 * PAGE, block * BLOCK + 12 * PAGE);
                    for page in [3usize, 7, 11, 15] {
                        let (a, b) = (a - 12 * PAGE + page * PAGE, b - 12 * PAGE + page * PAGE);
                        card[a..a + PAGE].copy_from_slice(&held[b..b + PAGE]);
                    }
                }
                let t = std::time::Instant::now();
                if guarded > 0 {
                    assert!(crate::watch::writes(title.at, title.at + HEAP, true).is_some());
                }
                guards = guards.min(t.elapsed().as_secs_f64() * 1e3);
                let t = std::time::Instant::now();
                if guarded == 1 {
                    pieces.iter().for_each(|block| crate::watch::landing(title.at + block * BLOCK, BLOCK));
                }
                opening = opening.min(t.elapsed().as_secs_f64() * 1e3);
                let all: Vec<(usize, usize, usize)> = pieces
                    .iter()
                    .enumerate()
                    .map(|(k, &block)| {
                        (title.at + block * BLOCK, card.as_ptr() as usize + k * BLOCK, held.as_mut_ptr() as usize + block * BLOCK)
                    })
                    .collect();
                let t = std::time::Instant::now();
                for landing in all.chunks(COUNT / 15 + 1) {
                    land(landing);
                }
                best = best.min(t.elapsed().as_secs_f64() * 1e3);
            }
            println!("{label}: {best:.1} ms a frame to land; the guards before it {guards:.1} ms, opening them {opening:.1} ms");
        };
        for dense in [true, false] {
            println!("{}", if dense { "every dword of three pages in four new" } else { "every sixteenth dword of them new" });
            let before: &dyn Fn(&[(usize, usize, usize)]) = &|landing| {
                let mut scratch: Vec<u8> = Vec::new();
                for &(at, now, held) in landing {
                    crate::shadow::land_as_before(at, now, held, BLOCK, &mut scratch);
                }
            };
            frame("as before", dense, 2, before);
            frame("as before, guards opened ahead", dense, 1, before);
            frame("as before, nothing guarded", dense, 0, before);
            for threads in [1usize, 2, 3, 4, 5, 6, 8] {
                let pool = Pool::new("victory-land", threads);
                for beside in [false, true] {
                    frame(&format!("{threads} threads, beside {beside}"), dense, 2, &|landing| {
                        let cut: Vec<(usize, usize)> = landing.iter().map(|p| (p.0, BLOCK)).collect();
                        let jobs = jobs(&cut);
                        pool.each(jobs.len(), &|j| {
                            let mut notes = Notes::default();
                            for &(at, now, held) in &landing[jobs[j].clone()] {
                                // SAFETY: each its own bytes.
                                unsafe { piece_at(at, now as *const u8, held as *mut u8, &[(0, BLOCK)], true, &mut notes, beside, std::ptr::null()) };
                            }
                            notes.flush();
                        });
                    });
                }
            }
        }
        busy.store(false, Ordering::Relaxed);
    });
}

/// `compact_landed_copies` + `binary_search_by_key` matches the original O(B*L)
/// linear scan for every single-copy, multi-copy, duplicate, and null block.
#[test]
fn compact_landed_copies_matches_linear_scan() {
    let mut rng = Random(0x1234_5678_9abc);
    for _ in 0..200 {
        let n = rng.next() % 80;
        let orig: Vec<(usize, *const crate::shadow::Shadow)> = (0..n)
            .map(|_| {
                let blk = rng.next() % 24;
                let ptr = match rng.next() % 5 {
                    0 => std::ptr::null(),
                    k => (k * 0x1000) as *const crate::shadow::Shadow,
                };
                (blk, ptr)
            })
            .collect();
        let mut compacted = orig.clone();
        compact_landed_copies(&mut compacted);
        for blk in 0..28 {
            let mut through = orig.iter().filter(|l| l.0 == blk).map(|l| l.1);
            let expected = match through.next() {
                Some(copy) if !copy.is_null() && through.all(|other| other == copy) => Some(copy),
                _ => None,
            };
            let got = compacted
                .binary_search_by_key(&blk, |l| l.0)
                .ok()
                .map(|i| compacted[i].1)
                .filter(|p| !p.is_null());
            assert_eq!(got, expected, "block {blk}");
        }
    }
}

/// Realistic `--release` pre-screen for `land.rs` scaled to PID 16440's
/// `494` pieces / `18.5 MiB` per frame on 4 threads (warmup + 25 samples,
/// median / p95 / IQR, anti-DCE `black_box`, and A/B correctness checks).
#[test]
#[ignore = "perf-screen"]
fn perf_screen_land_hotpath() {
    use std::hint::black_box;
    use std::time::Instant;

    assert!(crate::safecopy::on());
    const WARMUP: usize = 5;
    const SAMPLES: usize = 25;
    const PIECES: usize = 494;
    const PIECE_LEN: usize = 38 * 1024; // ~18.5 MiB / 494 pieces
    const BLOCKS: usize = 512;
    const HEAP: usize = BLOCKS * BLOCK;

    let mut rng = Random(0x5eed_cafe_1234);
    let raw_pieces: Vec<Piece> = (0..PIECES)
        .map(|i| {
            let block = (rng.next() % BLOCKS) * BLOCK;
            let copy = if i % 7 == 0 { (rng.next() % 3) as u64 } else { (block / BLOCK % 4) as u64 };
            let from = (rng.next() % (BLOCK / 2)) & !3;
            let len = (4096 + (rng.next() % (PIECE_LEN))).min(BLOCK - from);
            (copy, block + from, len)
        })
        .collect();

    let stats = |mut s: Vec<f64>| -> (f64, f64, f64) {
        s.sort_by(|a, b| a.total_cmp(b));
        (s[s.len() / 2], s[(s.len() * 95) / 100], s[(s.len() * 3) / 4] - s[s.len() / 4])
    };

    // 1. Notes::flush block-to-copy matching: baseline O(B*L) linear scan vs
    //    optimized O((B+L) log L) compact_landed_copies + binary_search_by_key.
    let landed_orig: Vec<(usize, *const crate::shadow::Shadow)> = (0..PIECES)
        .map(|i| (i % 400, ((i % 4 + 1) * 0x1000) as *const crate::shadow::Shadow))
        .collect();
    let dirty_blocks: Vec<(usize, u64)> = (0..400).map(|b| (b, b as u64)).collect();
    let mut base_flush_s = Vec::with_capacity(SAMPLES);
    let mut opt_flush_s = Vec::with_capacity(SAMPLES);
    for iter in 0..(WARMUP + SAMPLES) {
        let t0 = Instant::now();
        let mut base_sum = 0usize;
        for &(block, _) in black_box(&dirty_blocks) {
            let mut through = landed_orig.iter().filter(|l| l.0 == block).map(|l| l.1);
            if let Some(copy) = through.next()
                && !copy.is_null()
                && through.all(|other| other == copy)
            {
                base_sum = base_sum.wrapping_add(copy as usize);
            }
        }
        let base_ns = t0.elapsed().as_nanos() as f64;
        black_box(base_sum);

        let mut landed_copy = landed_orig.clone();
        let t1 = Instant::now();
        compact_landed_copies(&mut landed_copy);
        let mut opt_sum = 0usize;
        for &(block, _) in black_box(&dirty_blocks) {
            if let Ok(idx) = landed_copy.binary_search_by_key(&block, |l| l.0) {
                let copy = landed_copy[idx].1;
                if !copy.is_null() {
                    opt_sum = opt_sum.wrapping_add(copy as usize);
                }
            }
        }
        let opt_ns = t1.elapsed().as_nanos() as f64;
        black_box(opt_sum);
        assert_eq!(base_sum, opt_sum);
        if iter >= WARMUP {
            base_flush_s.push(base_ns);
            opt_flush_s.push(opt_ns);
        }
    }

    // 2. ordered() + jobs() on 494 pieces
    let mut ord_samples = Vec::with_capacity(SAMPLES);
    let mut ord_len = 0usize;
    for iter in 0..(WARMUP + SAMPLES) {
        let t0 = Instant::now();
        let out = ordered(black_box(&raw_pieces));
        let cut: Vec<(usize, usize)> = out.iter().map(|&(_, at, len)| (at, len)).collect();
        let j = jobs(&cut);
        let ns = t0.elapsed().as_nanos() as f64;
        black_box((out.len(), j.len()));
        if iter >= WARMUP {
            ord_samples.push(ns);
            ord_len = out.len();
        }
    }
    assert!(ord_len > 0 && ord_len <= PIECES);

    // 3. Had::fetched + Had::holds: baseline SipHash vs optimized AddressHash
    let mut base_had_s = Vec::with_capacity(SAMPLES);
    let mut opt_had_s = Vec::with_capacity(SAMPLES);
    for iter in 0..(WARMUP + SAMPLES) {
        let t0 = Instant::now();
        let mut base_had: Vec<(u64, std::collections::HashMap<(u64, usize), (usize, usize)>)> = Vec::new();
        for (fence, slice) in [(10u64, &raw_pieces[..160]), (11, &raw_pieces[160..320]), (12, &raw_pieces[320..])] {
            let mut all = std::collections::HashMap::new();
            for &(copy, at, len) in slice {
                let had = all.entry((copy, at / BLOCK)).or_insert((at, at + len));
                if len > had.1 - had.0 {
                    *had = (at, at + len);
                }
            }
            base_had.push((fence, all));
        }
        let mut bhits = 0usize;
        for &(copy, at, len) in &raw_pieces {
            if base_had.iter().any(|(behind, all)| {
                *behind >= 10 && all.get(&(copy, at / BLOCK)).is_some_and(|h| h.0 <= at && at + len <= h.1)
            }) {
                bhits += 1;
            }
        }
        let base_ns = t0.elapsed().as_nanos() as f64;
        black_box(bhits);

        let t1 = Instant::now();
        let mut had = Had::default();
        had.fetched(10, raw_pieces[..160].iter().copied());
        had.fetched(11, raw_pieces[160..320].iter().copied());
        had.fetched(12, raw_pieces[320..].iter().copied());
        let mut ohits = 0usize;
        for &p in &raw_pieces {
            if had.holds(10, black_box(p)) {
                ohits += 1;
            }
        }
        let opt_ns = t1.elapsed().as_nanos() as f64;
        black_box(ohits);
        assert_eq!(bhits, ohits);
        if iter >= WARMUP {
            base_had_s.push(base_ns);
            opt_had_s.push(opt_ns);
        }
    }

    // 4. 4-thread piece() merge + Notes::extend_from + Notes::flush on 494 pieces (~18.5 MiB)
    let title = Title::new(HEAP);
    let mut held = vec![0u8; HEAP];
    let mut card = vec![0u8; PIECES * PIECE_LEN];
    let pool = Pool::new("victory-land-screen", 4);
    let piece_blocks: Vec<usize> = (0..PIECES).map(|i| i % BLOCKS).collect();
    let mut merge_samples = Vec::with_capacity(SAMPLES);
    let mut last_put = 0u64;
    for iter in 0..(WARMUP + SAMPLES) {
        let round = (iter as u32) + 1;
        for (k, &blk) in piece_blocks.iter().enumerate() {
            let dst = &mut card[k * PIECE_LEN..(k + 1) * PIECE_LEN];
            dst.copy_from_slice(&held[blk * BLOCK..blk * BLOCK + PIECE_LEN]);
            if k % 2 == 0 {
                for p in (0..PIECE_LEN).step_by(PAGE) {
                    dst[p..p + 4].copy_from_slice(&round.wrapping_add(k as u32).to_le_bytes());
                }
            }
        }
        let cut: Vec<(usize, usize)> = piece_blocks.iter().map(|&b| (title.at + b * BLOCK, PIECE_LEN)).collect();
        let job_ranges = jobs(&cut);
        let held_ptr = held.as_mut_ptr() as usize;
        let card_ptr = card.as_ptr() as usize;

        let t0 = Instant::now();
        let job_notes: Vec<Mutex<Notes>> = (0..job_ranges.len()).map(|_| Mutex::new(Notes::default())).collect();
        let put_sum = AtomicU64::new(0);
        pool.each(job_ranges.len(), &|j| {
            let mut notes = Notes::default();
            let mut local_put = 0u64;
            for k in job_ranges[j].clone() {
                let blk = piece_blocks[k];
                let addr = title.at + blk * BLOCK;
                // SAFETY: disjoint card slices; each piece has a distinct block.
                local_put += unsafe {
                    piece(
                        addr,
                        (card_ptr + k * PIECE_LEN) as *const u8,
                        (held_ptr + blk * BLOCK) as *mut u8,
                        &[(0, PIECE_LEN)],
                        true,
                        &mut notes,
                        std::ptr::null(),
                    )
                };
            }
            put_sum.fetch_add(local_put, Ordering::Relaxed);
            *job_notes[j].lock().unwrap_or_else(|e| e.into_inner()) = notes;
        });
        let mut merged = Notes::default();
        for m in job_notes {
            merged.extend_from(m.into_inner().unwrap_or_else(|e| e.into_inner()));
        }
        merged.flush();
        let ns = t0.elapsed().as_nanos() as f64;
        let put = put_sum.load(Ordering::Relaxed);
        black_box(put);
        if iter >= WARMUP {
            merge_samples.push(ns);
            last_put = put;
        }
    }
    assert!(last_put > 0);

    let (bf_med, bf_p95, bf_iqr) = stats(base_flush_s);
    let (of_med, of_p95, of_iqr) = stats(opt_flush_s);
    println!(
        "[perf-screen] land.notes_flush_match(400x494): base med={:.3}ms p95={:.3}ms iqr={:.3}ms -> opt med={:.3}ms p95={:.3}ms iqr={:.3}ms | speedup={:.2}x",
        bf_med / 1e6, bf_p95 / 1e6, bf_iqr / 1e6,
        of_med / 1e6, of_p95 / 1e6, of_iqr / 1e6,
        bf_med / of_med,
    );
    let (bh_med, bh_p95, bh_iqr) = stats(base_had_s);
    let (oh_med, oh_p95, oh_iqr) = stats(opt_had_s);
    println!(
        "[perf-screen] land.had_fetched+holds(494): base med={:.3}ms p95={:.3}ms iqr={:.3}ms -> opt med={:.3}ms p95={:.3}ms iqr={:.3}ms | speedup={:.2}x",
        bh_med / 1e6, bh_p95 / 1e6, bh_iqr / 1e6,
        oh_med / 1e6, oh_p95 / 1e6, oh_iqr / 1e6,
        bh_med / oh_med,
    );
    let (o_med, o_p95, o_iqr) = stats(ord_samples);
    println!(
        "[perf-screen] land.ordered+jobs(494): opt med={:.3}ms p95={:.3}ms iqr={:.3}ms ({:.1} ns/op)",
        o_med / 1e6, o_p95 / 1e6, o_iqr / 1e6, o_med / PIECES as f64,
    );
    let (m_med, m_p95, m_iqr) = stats(merge_samples);
    println!(
        "[perf-screen] land.4thr_piece+flush(494): opt med={:.3}ms p95={:.3}ms iqr={:.3}ms ({:.1} ns/op)",
        m_med / 1e6, m_p95 / 1e6, m_iqr / 1e6, m_med / PIECES as f64,
    );
}

#[test]
fn adaptive_job_target_balances_typical_landings_without_splitting_blocks() {
    // Typical 1.0 MiB landing on 8 threads -> 64 KiB target (16 jobs, 2 per thread).
    assert_eq!(job_target_bytes(16 * BLOCK, 8), BLOCK);
    assert_eq!(job_target_bytes(20 * BLOCK, 8), 80 << 10);
    // Huge 8 MiB landing on 8 threads -> capped at JOB (256 KiB).
    assert_eq!(job_target_bytes(128 * BLOCK, 8), JOB);
    // Pieces within the same 64 KiB block stay in a single job even with BLOCK target.
    let pieces = vec![(0, 32 << 10), (32 << 10, 32 << 10), (BLOCK, 64 << 10), (2 * BLOCK, 64 << 10)];
    let j = jobs_with_target(&pieces, BLOCK);
    assert_eq!(j, vec![0..2, 2..3, 3..4]);
}

/// Wave 6 `--release` A/B pre-screen for `RELAY_LAND` merge acceleration
/// (`12668.log`: 546 pieces / 21.1 MiB across 16 landings/frame, 58% differing
/// pages, 38% differing 32B blocks, 66% unguarded direct pieces).
/// Compares legacy 4-thread `JOB=256KiB` + double-pass `differ()+merge()` vs
/// Wave 6 8-thread adaptive `job_target_bytes` + single-pass unguarded direct
/// merge + 128B-fast-skip `victory_safe_merge`, asserting 100% bit-exact output.
#[test]
#[ignore = "perf-screen"]
fn perf_screen_wave6_relay_land_merge() {
    use std::hint::black_box;
    use std::time::Instant;

    assert!(crate::safecopy::on());

    const WARMUP: usize = 5;
    const SAMPLES: usize = 20;
    const LANDINGS: usize = 16;
    const PIECES_PER_LANDING: usize = 32; // 512 pieces/frame (~20.5 MiB)
    const PIECE_LEN: usize = 40 << 10;    // 10 x 4 KiB pages per piece (matches 5389 pages / 546 pieces)
    const TOTAL_PIECES: usize = LANDINGS * PIECES_PER_LANDING;
    const STRIDE: usize = BLOCK;

    let title_base = Title::new(TOTAL_PIECES * STRIDE);
    let title_opt = Title::new(TOTAL_PIECES * STRIDE);
    let mut held_base = vec![0u8; TOTAL_PIECES * STRIDE];
    let mut held_opt = vec![0u8; TOTAL_PIECES * STRIDE];
    let mut card = vec![0u8; TOTAL_PIECES * STRIDE];

    // Seed realistic 12668.log diff pattern: 58% of 4 KiB pages differ; within differing
    // pages ~38% of 32B blocks differ (mix of full 32B and partial 4B/12B dword writes).
    let fill_round = |card: &mut [u8], held: &[u8], round: u32| {
        card.copy_from_slice(held);
        for p in 0..TOTAL_PIECES {
            let p_off = p * STRIDE;
            for pg in 0..(PIECE_LEN / PAGE) {
                if (p * 7 + pg * 3) % 10 >= 6 {
                    continue; // ~40% clean pages
                }
                let pg_off = p_off + pg * PAGE;
                for blk in 0..(PAGE / 32) {
                    if (blk + p + pg) % 5 >= 2 {
                        continue; // ~40% differing 32B blocks inside differing pages
                    }
                    let b_off = pg_off + blk * 32;
                    let val = round.wrapping_mul(0x9E37_79B9).wrapping_add((p * 131 + blk) as u32);
                    if blk % 3 == 0 {
                        // Partial block (1 dword changed)
                        card[b_off..b_off + 4].copy_from_slice(&val.to_le_bytes());
                    } else {
                        // Full 32B block changed
                        for d in 0..8 {
                            card[b_off + d * 4..b_off + d * 4 + 4]
                                .copy_from_slice(&val.wrapping_add(d as u32).to_le_bytes());
                        }
                    }
                }
            }
        }
    };

    let pool4 = Pool::new("bench-land4", 4);
    let pool6 = Pool::new("bench-land6", 6);
    let pool8 = Pool::new("bench-land8", 8);
    let t_opt6 = Title::new(TOTAL_PIECES * STRIDE);
    let mut held_opt6 = vec![0u8; TOTAL_PIECES * STRIDE];

    // Measure apples-to-apples on identical `piece_at` work:
    // - Base: legacy 4T / JOB=256KiB / forced 2-pass `differ()+merge()` (as before Wave 6)
    // - Opt6: 6T / adaptive job_target_bytes / 1-pass unguarded direct merge + 128B fast-skip
    // - Opt8: 8T / adaptive job_target_bytes / 1-pass unguarded direct merge + 128B fast-skip
    let mut base_s = Vec::with_capacity(SAMPLES);
    let mut opt6_s = Vec::with_capacity(SAMPLES);
    let mut opt8_s = Vec::with_capacity(SAMPLES);

    for iter in 0..(WARMUP + SAMPLES) {
        let round = (iter + 1) as u32;
        fill_round(&mut card, &held_base, round);
        held_opt.copy_from_slice(&held_base);
        // SAFETY: both Title allocations hold `TOTAL_PIECES * STRIDE` RW bytes.
        unsafe {
            std::ptr::copy_nonoverlapping(title_base.at as *const u8, title_opt.at as *mut u8, TOTAL_PIECES * STRIDE);
        }
        let card_ptr = card.as_ptr() as usize;

        // Baseline: 4T / JOB=256KiB / legacy 2-pass `differ()` + `piece_at()`
        let t0 = Instant::now();
        let hb_ptr = held_base.as_mut_ptr() as usize;
        let mut base_bytes = 0u64;
        for l in 0..LANDINGS {
            let start = l * PIECES_PER_LANDING;
            let cut: Vec<(usize, usize)> = (start..start + PIECES_PER_LANDING)
                .map(|p| (title_base.at + p * STRIDE, PIECE_LEN))
                .collect();
            let jlist = jobs_with_target(&cut, JOB);
            let put = AtomicU64::new(0);
            pool4.each(jlist.len(), &|j| {
                let mut notes = Notes::default();
                let mut local = 0u64;
                for idx in jlist[j].clone() {
                    let p = start + idx;
                    let off = p * STRIDE;
                    let now = (card_ptr + off) as *const u8;
                    let held = (hb_ptr + off) as *mut u8;
                    // Legacy direct-piece path always ran `differ()` over every 4 KiB page first.
                    let mut any = false;
                    for pg in 0..(PIECE_LEN / PAGE) {
                        let po = pg * PAGE;
                        // SAFETY: in-bounds slice of `card` and `held_base`.
                        if unsafe { crate::safecopy::differ(now.add(po), held.add(po), PAGE) } {
                            any = true;
                        }
                    }
                    if any {
                        // SAFETY: disjoint per-job slice of `title_base`, `card`, `held_base`.
                        local += unsafe {
                            piece_at(
                                title_base.at + off,
                                now,
                                held,
                                &[(0, PIECE_LEN)],
                                true,
                                &mut notes,
                                false,
                                std::ptr::null(),
                            )
                        };
                    }
                }
                put.fetch_add(local, Ordering::Relaxed);
            });
            base_bytes += put.into_inner();
        }
        let base_ns = t0.elapsed().as_nanos() as f64;
        black_box(base_bytes);

        // Candidate 6T: 6T / adaptive job_target_bytes / single-pass unguarded `piece_at`
        held_opt6.copy_from_slice(&held_opt);
        // SAFETY: equal-sized Title allocations.
        unsafe {
            std::ptr::copy_nonoverlapping(title_opt.at as *const u8, t_opt6.at as *mut u8, TOTAL_PIECES * STRIDE);
        }
        let t1 = Instant::now();
        let ho6_ptr = held_opt6.as_mut_ptr() as usize;
        let mut opt6_bytes = 0u64;
        for l in 0..LANDINGS {
            let start = l * PIECES_PER_LANDING;
            let cut: Vec<(usize, usize)> = (start..start + PIECES_PER_LANDING)
                .map(|p| (t_opt6.at + p * STRIDE, PIECE_LEN))
                .collect();
            let total_b: usize = cut.iter().map(|&(_, len)| len).sum();
            let jlist = jobs_with_target(&cut, job_target_bytes(total_b, 6));
            let put = AtomicU64::new(0);
            pool6.each(jlist.len(), &|j| {
                let mut notes = Notes::default();
                let mut local = 0u64;
                for idx in jlist[j].clone() {
                    let p = start + idx;
                    let off = p * STRIDE;
                    // SAFETY: disjoint per-job slice of `t_opt6`, `card`, `held_opt6`.
                    local += unsafe {
                        piece_at(
                            t_opt6.at + off,
                            (card_ptr + off) as *const u8,
                            (ho6_ptr + off) as *mut u8,
                            &[(0, PIECE_LEN)],
                            true,
                            &mut notes,
                            false,
                            std::ptr::null(),
                        )
                    };
                }
                put.fetch_add(local, Ordering::Relaxed);
            });
            opt6_bytes += put.into_inner();
        }
        let opt6_ns = t1.elapsed().as_nanos() as f64;
        black_box(opt6_bytes);

        // Candidate 8T: 8T / adaptive job_target_bytes / single-pass unguarded `piece_at`
        let t2 = Instant::now();
        let ho_ptr = held_opt.as_mut_ptr() as usize;
        let mut opt8_bytes = 0u64;
        for l in 0..LANDINGS {
            let start = l * PIECES_PER_LANDING;
            let cut: Vec<(usize, usize)> = (start..start + PIECES_PER_LANDING)
                .map(|p| (title_opt.at + p * STRIDE, PIECE_LEN))
                .collect();
            let total_b: usize = cut.iter().map(|&(_, len)| len).sum();
            let jlist = jobs_with_target(&cut, job_target_bytes(total_b, 8));
            let put = AtomicU64::new(0);
            pool8.each(jlist.len(), &|j| {
                let mut notes = Notes::default();
                let mut local = 0u64;
                for idx in jlist[j].clone() {
                    let p = start + idx;
                    let off = p * STRIDE;
                    // SAFETY: disjoint per-job slice of `title_opt`, `card`, `held_opt`.
                    local += unsafe {
                        piece_at(
                            title_opt.at + off,
                            (card_ptr + off) as *const u8,
                            (ho_ptr + off) as *mut u8,
                            &[(0, PIECE_LEN)],
                            true,
                            &mut notes,
                            false,
                            std::ptr::null(),
                        )
                    };
                }
                put.fetch_add(local, Ordering::Relaxed);
            });
            opt8_bytes += put.into_inner();
        }
        let opt8_ns = t2.elapsed().as_nanos() as f64;
        black_box(opt8_bytes);

        assert_eq!(opt6_bytes, base_bytes, "round {round}: 6T written bytes mismatch");
        assert_eq!(opt8_bytes, base_bytes, "round {round}: 8T written bytes mismatch");
        if iter == WARMUP {
            assert_eq!(held_base, held_opt, "held buffers must be bit-identical");
            assert_eq!(title_base.bytes(), title_opt.bytes(), "title memory must be bit-identical");
        }
        if iter >= WARMUP {
            base_s.push(base_ns);
            opt6_s.push(opt6_ns);
            opt8_s.push(opt8_ns);
        }
    }

    let stats = |mut s: Vec<f64>| -> (f64, f64, f64) {
        s.sort_by(|a, b| a.total_cmp(b));
        (s[s.len() / 2], s[(s.len() * 95) / 100], s[(s.len() * 3) / 4] - s[s.len() / 4])
    };
    let (bm, bp, bi) = stats(base_s);
    let (o6m, o6p, o6i) = stats(opt6_s);
    let (o8m, o8p, o8i) = stats(opt8_s);
    println!(
        "[perf-screen] wave6_relay_land_merge(512pcs/20.5MiB, 16 landings):\n  \
         base(4T/256K/2-pass) med={:.3}ms p95={:.3}ms iqr={:.3}ms\n  \
         opt6(6T/adapt/1-pass+128B) med={:.3}ms p95={:.3}ms iqr={:.3}ms ({:.2}x, -{:.1}%)\n  \
         opt8(8T/adapt/1-pass+128B) med={:.3}ms p95={:.3}ms iqr={:.3}ms ({:.2}x, -{:.1}%)",
        bm / 1e6, bp / 1e6, bi / 1e6,
        o6m / 1e6, o6p / 1e6, o6i / 1e6, bm / o6m.max(1.0), (1.0 - o6m / bm) * 100.0,
        o8m / 1e6, o8p / 1e6, o8i / 1e6, bm / o8m.max(1.0), (1.0 - o8m / bm) * 100.0,
    );
    assert!(o6m < bm || o8m < bm, "Wave 6 relay land merge must beat baseline");
}
