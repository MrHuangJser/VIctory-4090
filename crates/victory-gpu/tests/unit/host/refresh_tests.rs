//! Refresh batching unit tests, split out from `host.rs` to stay under the
//! asset-policy file-size limit.

use super::Batch;
use crate::shadow::Shadow;
use std::sync::Arc;
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_WRITE, MEM_COMMIT, MEM_RESERVE, MapViewOfFile, PAGE_READWRITE,
    VirtualAlloc,
};

const PAGE: usize = 64 << 10;
const MEM_WRITE_WATCH: u32 = 0x20_0000;

/// Title memory for the tests (never given back: copies of it stay in
/// the guards): write-watched, or a view of a section.
fn title(len: usize, view: bool) -> usize {
    // SAFETY: plain allocations.
    let at = unsafe {
        if view {
            let section =
                CreateFileMappingW(-1isize as _, std::ptr::null(), PAGE_READWRITE, 0, len as u32, std::ptr::null());
            let at = MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, len).Value as usize;
            // As the runtime tells of it.
            crate::title_memory_section(section as usize, len as u64, true);
            crate::title_memory_remapped(at, len);
            crate::title_memory_view(at, len, section as usize, 0);
            at
        } else {
            VirtualAlloc(std::ptr::null(), len, MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH, PAGE_READWRITE) as usize
        }
    };
    assert_ne!(at, 0);
    at
}

/// Title memory of `blocks` pages in a placeholder, one view to a page,
/// and every fourth page not there: as a title that streams has it.
fn with_holes(blocks: usize) -> usize {
    use windows_sys::Win32::System::Memory::{
        MEM_PRESERVE_PLACEHOLDER, MEM_RELEASE, MEM_REPLACE_PLACEHOLDER, MEM_RESERVE_PLACEHOLDER, MapViewOfFile3, PAGE_NOACCESS,
        VirtualAlloc2, VirtualFree,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: a placeholder and a section of our own.
    unsafe {
        let at = VirtualAlloc2(
            GetCurrentProcess(),
            std::ptr::null(),
            blocks * PAGE,
            MEM_RESERVE | MEM_RESERVE_PLACEHOLDER,
            PAGE_NOACCESS,
            std::ptr::null_mut(),
            0,
        ) as usize;
        assert_ne!(at, 0);
        let len = blocks * PAGE;
        let section =
            CreateFileMappingW(-1isize as _, std::ptr::null(), PAGE_READWRITE, (len >> 32) as u32, len as u32, std::ptr::null());
        for block in (0..blocks).filter(|b| b % 4 != 3) {
            let to = at + block * PAGE;
            VirtualFree(to as *mut _, PAGE, MEM_RELEASE | MEM_PRESERVE_PLACEHOLDER);
            let view = MapViewOfFile3(
                section,
                GetCurrentProcess(),
                to as *const _,
                (block * PAGE) as u64,
                PAGE,
                MEM_REPLACE_PLACEHOLDER,
                PAGE_READWRITE,
                std::ptr::null_mut(),
                0,
            );
            assert_eq!(view.Value as usize, to);
            crate::title_memory_remapped(to, PAGE);
        }
        at
    }
}

fn memory(len: usize) -> *mut u8 {
    // SAFETY: a plain allocation.
    unsafe { VirtualAlloc(std::ptr::null(), len, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE).cast() }
}

struct Random(u64);

impl Random {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as usize % n
    }
}

/// One submission's asking at a time in this test process, as in the
/// layer (one thread prepares them): taken by [`submission`] and by the
/// tests that ask as a submission does themselves. (Without it, one
/// test's asking ended another's while a third thread of that one was
/// refreshing: 4 of 40 runs of these tests with `watch::`'s left a copy
/// behind, with every hold of pages, 1 of 40 holding all memory; none
/// in 60 of the test alone.)
fn one_submission() -> std::sync::MutexGuard<'static, ()> {
    crate::watch::one_submission_test()
}

/// Prepares as a submission does: one asking for all the ranges, the
/// refreshes in several flushes, the asking's end.
fn submission(ranges: &[(Arc<Shadow>, usize, usize)], flushes: usize) {
    let _one = one_submission();
    let asked: Vec<(usize, usize)> = ranges.iter().filter(|r| !r.0.unwatched()).map(|r| (r.1, r.1 + r.2)).collect();
    crate::watch::ask_once(&asked);
    let mut batch = Batch::default();
    for part in ranges.chunks(ranges.len().div_ceil(flushes).max(1)) {
        for (shadow, at, len) in part {
            batch.add(shadow, *at, *len);
        }
        batch.flush();
    }
    crate::watch::ask_once_end();
}

/// Whatever is written where, by the title or by us, and whichever
/// copies (of both kinds of memory, over one another, none on a page
/// line) are refreshed in which ranges: a refreshed range holds what
/// title memory holds.
#[test]
fn refreshed_ranges_hold_title_memory() {
    // SAFETY (all blocks): title memory and copies of the test's own,
    // written by this thread and, in `Batch::flush`, by the threads that
    // refresh, which are done when it returns.
    let mut random = Random(0x1234_5678_9ABC_DEF1);
    const LEN: usize = 24 * PAGE;
    let regions = [title(LEN, false), title(LEN, true)];
    let mut copies = Vec::new();
    for &region in &regions {
        for (from, to) in [(0, LEN), (100, LEN - 5000), (3 * PAGE + 777, 9 * PAGE + 10), (8 * PAGE, 8 * PAGE + 300), (PAGE, 20 * PAGE)] {
            let data = memory(to - from);
            copies.push((Shadow::unbacked((region + from) as u64, data, (to - from) as u64, false), data));
        }
    }
    let byte = |at: usize| unsafe { (at as *const u8).read_volatile() };
    for round in 0..600 {
        for _ in 0..random.below(4) {
            let at = regions[random.below(2)] + random.below(LEN - 64);
            let n = 1 + random.below(60);
            if random.below(3) == 0 {
                // What shaders wrote.
                let was: Vec<u8> = (0..n).map(|i| byte(at + i)).collect();
                let now: Vec<u8> = was.iter().map(|b| if random.below(2) == 0 { *b } else { random.below(256) as u8 }).collect();
                Shadow::put(at, &was, &now);
                assert!(now.iter().enumerate().all(|(i, &b)| byte(at + i) == b), "not put");
                continue;
            }
            for i in 0..n {
                unsafe { ((at + i) as *mut u8).write_volatile(random.below(256) as u8) };
            }
        }
        let mut ranges = Vec::new();
        for (shadow, _) in &copies {
            if random.below(3) == 0 {
                continue;
            }
            let (start, len) = shadow.span();
            let (start, len) = (start as usize, len as usize);
            // Often the range of the time before, as a list's is.
            let from = if random.below(2) == 0 { 0 } else { random.below(len) };
            let n = if random.below(2) == 0 { len - from } else { 1 + random.below(len - from) };
            ranges.push((shadow.clone(), start + from, n));
        }
        if ranges.is_empty() {
            continue;
        }
        let flushes = 1 + random.below(3);
        submission(&ranges, flushes);
        for (shadow, at, n) in &ranges {
            let data = copies.iter().find(|c| Arc::ptr_eq(&c.0, shadow)).unwrap().1;
            let start = shadow.span().0 as usize;
            let same = unsafe {
                std::slice::from_raw_parts(*at as *const u8, *n) == std::slice::from_raw_parts(data.add(at - start), *n)
            };
            assert!(same, "round {round}: {at:#x}+{n:#x} of a copy at {start:#x}; first byte {}", byte(*at));
        }
    }
}

/// A submission's asking beside other threads' askings, as the heaps'
/// thread and the helpers' texture refreshes ask while one is prepared:
/// copies of the same title memory refreshed by a submission on one
/// thread and one range at a time on another, while a third asks about
/// other memory without end. Whatever was written before a round, every
/// copy holds what title memory holds after it (an asking that forgot
/// pages another had not yet noted would leave one of them behind).
#[test]
fn askings_of_other_threads_beside_a_submission() {
    const LEN: usize = 32 * PAGE;
    let mut random = Random(0x2468_1357_ACE0_BDF9);
    let regions = [title(LEN, false), title(LEN, true)];
    let elsewhere = title(LEN, false);
    // SAFETY: the test's own memory.
    unsafe {
        for r in regions.into_iter().chain([elsewhere]) {
            std::ptr::write_bytes(r as *mut u8, 1, LEN);
        }
    }
    // The submission's copies, and the other thread's over the same
    // memory, cut elsewhere.
    let cut = |spans: &[(usize, usize)]| -> Vec<(Arc<Shadow>, *mut u8, usize, usize)> {
        regions
            .iter()
            .flat_map(|&region| {
                spans.iter().map(move |&(from, to)| {
                    let data = memory(to - from);
                    (Shadow::unbacked((region + from) as u64, data, (to - from) as u64, false), data, region + from, to - from)
                })
            })
            .collect()
    };
    let ours = cut(&(0..8).map(|i| (i * 4 * PAGE, (i + 1) * 4 * PAGE)).collect::<Vec<_>>());
    let theirs = cut(&[(100, 6 * PAGE + 9), (6 * PAGE + 9, 19 * PAGE), (19 * PAGE, LEN - 3), (3 * PAGE, 4 * PAGE + 1)]);
    let ranges: Vec<(Arc<Shadow>, usize, usize)> = ours.iter().map(|c| (c.0.clone(), c.2, c.3)).collect();
    let same = |c: &(Arc<Shadow>, *mut u8, usize, usize)| unsafe {
        std::slice::from_raw_parts(c.2 as *const u8, c.3) == std::slice::from_raw_parts(c.1, c.3)
    };
    let stop = std::sync::atomic::AtomicBool::new(false);
    // Told to stop however the rounds end (a failed one too: the scope
    // would wait for it without end).
    struct Stop<'a>(&'a std::sync::atomic::AtomicBool);
    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }
    const ROUNDS: usize = 300;
    // (Raw pointers are the test's own memory, used by one thread at a time.)
    struct Sent<T>(T);
    unsafe impl<T> Send for Sent<T> {}
    unsafe impl<T> Sync for Sent<T> {}
    let theirs = Sent(theirs);
    std::thread::scope(|s| {
        // Without end, about memory no copy here holds.
        s.spawn(|| {
            let mut n = 0usize;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                let at = elsewhere + (n * 7 % 31) * PAGE;
                // SAFETY: the test's own memory.
                unsafe { (at as *mut u8).write_volatile(n as u8) };
                let _ = crate::watch::writes(at, at + PAGE, false);
                n += 1;
            }
        });
        let _stop = Stop(&stop);
        for round in 0..ROUNDS {
            for _ in 0..1 + random.below(8) {
                let at = regions[random.below(2)] + random.below(LEN - 64);
                for i in 0..1 + random.below(60) {
                    // SAFETY: the test's own memory.
                    unsafe { ((at + i) as *mut u8).write_volatile(random.below(256) as u8) };
                }
            }
            // One range at a time on another thread, beside the submission.
            std::thread::scope(|s| {
                let theirs = &theirs;
                s.spawn(move || {
                    for c in &theirs.0 {
                        c.0.update(c.2, c.3);
                    }
                });
                submission(&ranges, 1 + random.below(3));
            });
            for c in &ours {
                assert!(same(c), "round {round}: a copy the submission refreshed at {:#x}+{:#x} differs", c.2, c.3);
            }
            for c in &theirs.0 {
                assert!(same(c), "round {round}: a copy refreshed beside it at {:#x}+{:#x} differs", c.2, c.3);
            }
        }
    });
}

/// A copy in the card's memory, with the card's side and the sends to it
/// played by the test.
struct Carded {
    shadow: Arc<Shadow>,
    data: usize,
    start: usize,
    len: usize,
    /// The last send, the last send every fetch to come is behind, and
    /// the card's bytes: the queue's order is the order it is locked in.
    card: std::sync::Mutex<(u64, u64, Vec<u8>)>,
    /// Whether a flight that writes it has not landed.
    flying: std::sync::atomic::AtomicBool,
    /// The dword of each eight its shaders write.
    class: usize,
}

impl Carded {
    fn new(start: usize, len: usize, class: usize) -> Carded {
        let data = memory(len);
        Carded {
            shadow: Shadow::unbacked(start as u64, data, len as u64, true),
            data: data as usize,
            start,
            len,
            card: std::sync::Mutex::new((0, 0, vec![0; len])),
            flying: std::sync::atomic::AtomicBool::new(false),
            class,
        }
    }

    /// What changed on the CPU's side goes up.
    fn send(&self) {
        let mut card = self.card.lock().unwrap();
        card.0 += 1;
        let (number, merged) = (card.0, card.1);
        for (a, b) in self.shadow.send_up(number, merged) {
            // SAFETY: the copy's bytes; nothing writes those that are to
            // go up.
            unsafe { std::ptr::copy_nonoverlapping((self.data + a) as *const u8, card.2[a..b].as_mut_ptr(), b - a) };
        }
    }
}

/// Everything at once: the title writes its memory on two threads, the
/// submitting thread puts its bytes in under shader writes
/// (`Shadow::merge_under_writes`), refreshes copies that overlap (two in
/// the card's memory, one not), sends up what changed and declares what
/// the next flight's shaders write, and what flights wrote is landed
/// meanwhile (`crate::land`, beside the guards). When all of it stands
/// still and the copies are refreshed once more, each of them, and the
/// card's side of those that have one, hold what title memory holds, and
/// title memory what was written last.
///
/// Into the first copy shaders write besides through a view nobody
/// declared, words the title does not write: nothing that goes up ever
/// puts an older value over those.
///
/// (It fails in the first rounds if `landed_beside` notes nothing, or
/// only takes the block out of the guards' clean ones and leaves its bit,
/// or if a fault leaves the bit; in some thousand rounds,
/// `VICTORY_TEST_ROUNDS`, if what is landed is noted before it is in.)
#[test]
fn landings_title_writes_and_light_refreshes_at_once() {
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    assert!(crate::safecopy::on());
    const LEN: usize = 24 * PAGE;
    let rounds: usize = std::env::var("VICTORY_TEST_ROUNDS").ok().and_then(|v| v.parse().ok()).unwrap_or(120);
    let region = title(LEN, true);
    let dword = |at: usize| unsafe { &*((region + at) as *const AtomicU32) };
    let carded = [Carded::new(region, LEN, 3), Carded::new(region + 4 * PAGE + 1000, LEN - 6 * PAGE - 4, 5)];
    let plain = {
        let (start, len) = (region + 700, LEN - 9000);
        let data = memory(len);
        (Shadow::unbacked(start as u64, data, len as u64, false), start, len, data as usize)
    };
    let stop = AtomicBool::new(false);
    // Also when an assertion fails on one of the threads.
    struct Stop<'a>(&'a AtomicBool);
    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }
    // Held shared by who writes title memory, alone while it is looked at.
    let still = std::sync::RwLock::new(());
    let (fly, flights) = std::sync::mpsc::channel::<(usize, Vec<(usize, usize)>, u32)>();
    std::thread::scope(|s| {
        for t in 0..2usize {
            let (stop, still) = (&stop, &still);
            s.spawn(move || {
                let mut random = Random(0x7777_1234_0000_0001 + t as u64 * 0x1111);
                let mut value = 0u32;
                while !stop.load(Ordering::Relaxed) {
                    {
                        let _moving = still.read().unwrap();
                        for _ in 0..3 {
                            value += 1;
                            // Of each eight dwords, one a thread.
                            let at = random.below(LEN / 32) * 32 + 4 * (1 + t);
                            dword(at).store(value, Ordering::Relaxed);
                        }
                    }
                    std::thread::sleep(std::time::Duration::from_micros(20));
                }
            });
        }
        // Lands flights.
        {
            let (carded, stop) = (&carded, &stop);
            s.spawn(move || {
                let _stop = Stop(stop);
                while let Ok((which, ranges, value)) = flights.recv() {
                    let c = &carded[which];
                    // Fetched: the card's bytes, behind every send so far.
                    let (after, now) = {
                        let card = c.card.lock().unwrap();
                        (card.0, card.2.clone())
                    };
                    // By piece: 64 KiB of title memory.
                    let mut pieces = Vec::new();
                    for &(from, to) in &ranges {
                        let mut at = from;
                        while at < to {
                            let next = ((c.start + at) / PAGE * PAGE + PAGE - c.start).min(to);
                            pieces.push((at, next, now.as_ptr() as usize + at));
                            at = next;
                        }
                    }
                    let parts: Vec<_> = pieces.chunks(3).collect();
                    crate::land::each(parts.len(), &|i| {
                        let mut notes = crate::land::Notes::default();
                        // SAFETY: the bytes of `now`; each piece once.
                        unsafe { c.shadow.land_card(parts[i], after, &mut notes) };
                        notes.flush();
                    });
                    for &(from, to) in &ranges {
                        for at in (from..to).filter(|at| (c.start - region + at) % 32 == 4 * c.class) {
                            // (The next fetch may have brought more.)
                            assert!(dword(c.start - region + at).load(Ordering::Relaxed) >= value, "not landed");
                        }
                    }
                    let done: Vec<_> = ranges.iter().map(|&(a, b)| (c.start + a, c.start + b)).collect();
                    c.shadow.copy_back_done(&done);
                    c.card.lock().unwrap().1 = after;
                    c.flying.store(false, Ordering::Release);
                }
            });
        }
        let _stop = Stop(&stop);
        let mut random = Random(0xABCD_EF01_2345_6789);
        let check = |round: usize, random: &mut Random, quiet: bool| {
            for c in &carded {
                if c.shadow.writes_pending() {
                    let mut runs = usize::MAX;
                    assert!(!c.shadow.merge_under_writes(c.start, c.len, &mut runs), "round {round}");
                }
            }
            let mut ranges = Vec::new();
            for (shadow, start, len) in
                carded.iter().map(|c| (&c.shadow, c.start, c.len)).chain([(&plain.0, plain.1, plain.2)])
            {
                // All of it, or a part; often the same part.
                let (from, n) = match random.below(3) {
                    _ if quiet => (0, len),
                    0 => (0, len),
                    1 => (len / 3 / 4 * 4, len / 2 / 4 * 4),
                    _ => {
                        let from = random.below(len / 4) * 4;
                        (from, (4 + random.below((len - from) / 4) * 4).min(len - from))
                    }
                };
                ranges.push((shadow.clone(), start + from, n));
            }
            submission(&ranges, 1 + random.below(3));
            carded.iter().for_each(Carded::send);
        };
        let mut value = 1u32;
        for round in 0..rounds {
            check(round, &mut random, false);
            // The flight of this submission: its shaders' writes.
            for (which, c) in carded.iter().enumerate() {
                if c.flying.swap(true, Ordering::Acquire) {
                    continue;
                }
                value += 1;
                let mut ranges: Vec<(usize, usize)> = Vec::new();
                let first = random.below(6) * PAGE / 2;
                for k in 0..2 {
                    let from = first + k * 9 * PAGE + 4 * random.below(9000);
                    let to = (from + 4 * (1 + random.below(7 * PAGE / 4))).min(c.len);
                    if from < to {
                        ranges.push((from, to));
                    }
                }
                for &(from, to) in &ranges {
                    c.shadow.writing(c.start + from, to - from);
                }
                {
                    let mut card = c.card.lock().unwrap();
                    for &(from, to) in &ranges {
                        for at in (from..to).filter(|at| (c.start - region + at) % 32 == 4 * c.class) {
                            card.2[at..at + 4].copy_from_slice(&value.to_le_bytes());
                        }
                    }
                }
                fly.send((which, ranges, value)).unwrap();
            }
            if round % 20 != 19 {
                continue;
            }
            // Still: no flight in the air, no title write.
            let _still = still.write().unwrap();
            while carded.iter().any(|c| c.flying.load(Ordering::Acquire)) {
                assert!(!stop.load(Ordering::Relaxed), "the landing thread failed");
                std::thread::yield_now();
            }
            check(round, &mut random, true);
            // SAFETY: the test's own memory, written by nobody now.
            let bytes = |at: usize, len: usize| unsafe { std::slice::from_raw_parts(at as *const u8, len) };
            let first = |a: &[u8], b: &[u8]| a.iter().zip(b).position(|(x, y)| x != y);
            for c in &carded {
                let (held, there) = (bytes(c.data, c.len), bytes(c.start, c.len));
                assert_eq!(first(held, there), None, "round {round}: a card copy's CPU side (class {})", c.class);
                let card = c.card.lock().unwrap();
                assert_eq!(first(&card.2, there), None, "round {round}: a card copy's card side (class {})", c.class);
            }
            assert_eq!(first(bytes(plain.3, plain.2), bytes(plain.1, plain.2)), None, "round {round}: the other copy");
        }
        drop(fly);
    });
}

/// The title's bytes put in under shader writes, for a copy of 174 MB
/// whose shader writes were declared as 40 ranges that overlap, with 12
/// pages written since. Run with `--ignored --nocapture`, and with
/// `VICTORY_LIGHT_REFRESH=0` for the way it was.
#[test]
#[ignore]
fn bytes_under_overlapping_ranges() {
    const BIG: usize = 174 << 20;
    let big = title(BIG, true);
    // SAFETY (both): the test's own memory.
    unsafe { std::ptr::write_bytes(big as *mut u8, 1, BIG) };
    let copy = Shadow::unbacked(big as u64, memory(BIG), BIG as u64, true);
    copy.update(big, BIG);
    copy.take_dirty();
    for i in 0..40 {
        copy.writing(big + i * 5920, BIG - i * 5920);
    }
    let mut best = f64::MAX;
    for round in 0..30 {
        for i in 0..12 {
            unsafe { ((big + (i * 211 + round) % 2700 * PAGE + 64) as *mut u8).write_volatile(round as u8) };
        }
        let started = std::time::Instant::now();
        let mut runs = usize::MAX;
        assert!(!copy.merge_under_writes(big, BIG, &mut runs));
        best = best.min(started.elapsed().as_secs_f64() * 1e3);
        copy.take_dirty();
    }
    println!("bytes_under_overlapping_ranges: best {best:.3} ms");
}

/// A range nothing wrote is known to be as it was, at its ends too, and
/// is so no more once something wrote it.
#[test]
fn unchanged_ranges_are_known() {
    for view in [false, true] {
        let region = title(8 * PAGE, view);
        // (A page read for the first time counts as written.)
        // SAFETY: the test's own memory.
        unsafe { std::ptr::write_bytes(region as *mut u8, 1, 8 * PAGE) };
        let data = memory(8 * PAGE);
        let copy = Shadow::unbacked(region as u64, data, (8 * PAGE) as u64, false);
        // Ends in the middle of pages.
        let (at, len) = (region + 500, 5 * PAGE);
        let look = |expected: bool, what: &str| {
            let _one = one_submission();
            // The submission's one asking, which takes two ranges. (Again
            // if a submission of another test ended it.)
            let mut known = false;
            for _ in 0..100 {
                crate::watch::ask_once(&[(at, at + len), (region + 7 * PAGE, region + 8 * PAGE)]);
                known = copy.nothing_new(at, len);
                if known || !expected {
                    break;
                }
            }
            assert_eq!(known, expected, "view {view}: {what}");
            let copied = copy.update(at, len);
            crate::watch::ask_once_end();
            copied
        };
        assert_eq!(look(false, "never taken"), len);
        assert_eq!(look(true, "taken"), 0);
        assert_eq!(look(true, "taken"), 0);
        // SAFETY: the test's own memory.
        unsafe { ((region + 600) as *mut u8).write_volatile(1) };
        // (The kernel names the 4 KiB, the guards only the block.)
        assert_eq!(look(false, "written at its end"), if view { PAGE } else { 4096 } - 500);
        assert_eq!(look(true, "taken again"), 0);
        // Outside the range, on its last page.
        // SAFETY: as above.
        unsafe { ((region + 5 * PAGE + 600) as *mut u8).write_volatile(1) };
        assert_eq!(look(false, "written on its last page"), 500);
        // A longer range was never taken whole.
        assert!(!copy.nothing_new(region, 6 * PAGE));
    }
}

/// Of a copy in the card's memory only the dwords title memory changed go
/// up, and none beside them, not even between two in 64 bytes; a page
/// never taken goes up whole.
#[test]
fn only_what_differs_goes_up() {
    let region = title(4 * PAGE, true);
    let data = memory(4 * PAGE);
    let copy = Shadow::unbacked(region as u64, data, (4 * PAGE) as u64, true);
    copy.update(region, 4 * PAGE);
    assert_eq!(copy.take_dirty(), [(0, 4 * PAGE)], "all of it, though zeros are no change");
    // What the relay does: shader writes into title memory, and into the
    // CPU's side.
    crate::watch::landing(region + PAGE + 640, 64);
    // SAFETY: the test's own memory.
    unsafe {
        std::ptr::write_bytes((region + PAGE + 640) as *mut u8, 7, 64);
        std::ptr::write_bytes(data.add(PAGE + 640), 7, 64);
    }
    copy.update(region, 4 * PAGE);
    let again = copy.take_dirty();
    // SAFETY: as above.
    unsafe {
        ((region + 2 * PAGE + 129) as *mut u8).write_volatile(9);
        ((region + 2 * PAGE + 136) as *mut u32).write_volatile(9);
        ((region + 2 * PAGE + 140) as *mut u32).write_volatile(9);
        // The value that was there.
        ((region + 2 * PAGE + 132) as *mut u32).write_volatile(0);
    }
    copy.update(region, 4 * PAGE);
    let written = copy.take_dirty();
    if crate::shadow::guard_diff_copy() {
        // 4 KiB AVX2 `page_diff_copy` on guarded carded shadows drops
        // identical landed echoes (`again == []`) and narrows dirty runs
        // to the changed 4 KiB sub-page instead of the full 64 KiB block.
        assert!(again.is_empty(), "identical bytes after relay landing need not be resent: {again:?}");
        assert_eq!(written, [(2 * PAGE, 2 * PAGE + 4096)]);
    } else {
        assert_eq!(again, [(PAGE, 2 * PAGE)]);
        assert_eq!(written, [(2 * PAGE, 3 * PAGE)]);
    }
    // SAFETY: as above.
    assert_eq!(unsafe { data.add(2 * PAGE + 129).read() }, 9);
}

/// The refreshes of a frame as run record-1 had them: 30 submissions, the
/// first with a copy for each of 4,400 ranges, the others with 60 and a
/// big copy that 55 landed pieces and 9 title writes opened, while a
/// thread lands what shaders wrote. Run with `--ignored --nocapture`,
/// and with `VICTORY_LIGHT_REFRESH=0` for the way it was.
#[test]
#[ignore]
fn frame_of_refreshes() {
    let mut random = Random(0x9876_5432_1234_5671);
    const EACH: usize = 224 << 10;
    const BIG: usize = 174 << 20;
    let watched = title(3000 * EACH, false);
    // `VICTORY_BENCH_HOLES=0`: views without holes.
    let holes = std::env::var_os("VICTORY_BENCH_HOLES").is_none_or(|v| v != "0");
    let views = if holes { with_holes(1400 * EACH / PAGE) } else { title(1400 * EACH, true) };
    let there = |at: usize| !holes || (at - views) / PAGE % 4 != 3;
    let big = title(BIG, true);
    // SAFETY: the test's own memory.
    unsafe {
        std::ptr::write_bytes(watched as *mut u8, 1, 3000 * EACH);
        for at in (views..views + 1400 * EACH).step_by(PAGE).filter(|&at| there(at)) {
            std::ptr::write_bytes(at as *mut u8, 1, PAGE);
        }
        std::ptr::write_bytes(big as *mut u8, 1, BIG);
    }
    let mut small = Vec::new();
    for i in 0..4400 {
        let (start, at) = if i < 3000 { (watched, i * EACH) } else { (views, (i - 3000) * EACH) };
        let data = memory(EACH);
        // The range views read, not all of the copy.
        small.push((Shadow::unbacked((start + at) as u64, data, EACH as u64, false), start + at + 4000, EACH - 9000));
    }
    let heap = (Shadow::unbacked(big as u64, memory(BIG), BIG as u64, true), big, BIG);
    // The same memory, as another copy: what is landed is landed through
    // it, and the refreshes are of the first.
    let lands = Shadow::unbacked(big as u64, memory(BIG), BIG as u64, true);
    let (mut best, mut asking) = ([f64::MAX; 2], [0f64; 2]);
    let (mut sum, mut landing) = (0.0, 0.0);
    const FRAMES: usize = 12;
    for frame in 0..FRAMES {
        let mut took = [0f64; 2];
        for i in 0..30 {
            // The title's writes, and the relay's beside the submission.
            for _ in 0..9 {
                let at = views + random.below(1400 * EACH / 8) * 8;
                if there(at) {
                    // SAFETY: the test's own memory.
                    unsafe { (at as *mut u64).write_volatile(frame as u64) };
                }
            }
            for _ in 0..60 {
                let at = watched + random.below(3000 * EACH / 8) * 8;
                // SAFETY: the test's own memory.
                unsafe { (at as *mut u64).write_volatile(frame as u64) };
            }
            let first = random.below(BIG / PAGE - 60);
            let lands = lands.clone();
            let land = std::thread::spawn(move || {
                let now = vec![frame as u8 ^ i as u8 ^ 0x55; PAGE];
                let started = std::time::Instant::now();
                for pieces in (first..first + 55).collect::<Vec<_>>().chunks(4) {
                    let pieces: Vec<_> =
                        pieces.iter().map(|p| (p * PAGE + 8, (p + 1) * PAGE - 8, now.as_ptr() as usize)).collect();
                    let mut notes = crate::land::Notes::default();
                    // SAFETY: the bytes of `now`; nothing else lands here.
                    unsafe { lands.land_card(&pieces, 0, &mut notes) };
                    notes.flush();
                }
                started.elapsed().as_secs_f64() * 1e3
            });
            let ranges: Vec<(Arc<Shadow>, usize, usize)> = if i == 0 {
                small.iter().cloned().chain([heap.clone()]).collect()
            } else {
                (0..60).map(|_| small[random.below(4400)].clone()).chain([heap.clone()]).collect()
            };
            let started = std::time::Instant::now();
            submission(&ranges, 3);
            took[usize::from(i != 0)] += started.elapsed().as_secs_f64() * 1e3;
            let put = land.join().unwrap();
            if frame >= 2 {
                landing += put;
            }
            heap.0.take_dirty();
        }
        if frame >= 2 {
            sum += took[0] + took[1];
            for k in 0..2 {
                best[k] = best[k].min(took[k]);
                asking[k] += took[k];
            }
        }
    }
    println!(
        "frame_of_refreshes: a frame's refreshes {:.2} ms in the mean; the submission of all copies {:.2} (best {:.2}), the 29 \
         others {:.2} (best {:.2}); the landing thread's puts {:.2}",
        sum / (FRAMES - 2) as f64,
        asking[0] / (FRAMES - 2) as f64,
        best[0],
        asking[1] / (FRAMES - 2) as f64,
        best[1],
        landing / (FRAMES - 2) as f64,
    );
    #[cfg(feature = "diagnostics")]
    println!("per frame, as `crate::watch::asks`: {:?}", crate::watch::asks().map(|n| n / FRAMES as u64));
}

#[test]
fn split_giant_spans_aligns_to_4mib_stripes_without_gaps_or_overlap() {
    const STRIPE: usize = 4 << 20;
    let mut spans = vec![
        (0, 0x1000, 0x1000 + (2 << 20)),
        (1, 3 << 20, 13 << 20),
        (2, 16 << 20, 20 << 20),
        (3, (20 << 20) + 0x2000, (32 << 20) + 0x5000),
    ];
    let extra = super::split_giant_spans(&mut spans, STRIPE);
    // Span 0 (2 MiB) untouched; span 1 (3M..13M -> [3..4, 4..8, 8..12, 12..13], +3);
    // span 2 (4 MiB exact) untouched; span 3 (20M+8K..32M+20K -> [20M+8K..24M, 24..28, 28..32, 32..32M+20K], +3).
    assert_eq!(extra, 6);
    assert_eq!(spans.len(), 10);

    // Verify exact partition and single-stripe containment for every split span.
    for (target_idx, want_from, want_to) in [(1, 3 << 20, 13 << 20), (3, (20 << 20) + 0x2000, (32 << 20) + 0x5000)] {
        let mut parts: Vec<(usize, usize)> = spans
            .iter()
            .filter(|&&(i, _, _)| i == target_idx)
            .map(|&(_, a, b)| (a, b))
            .collect();
        parts.sort_unstable();
        assert_eq!(parts.first().unwrap().0, want_from);
        assert_eq!(parts.last().unwrap().1, want_to);
        for w in parts.windows(2) {
            assert_eq!(w[0].1, w[1].0, "contiguous split boundary");
            assert!(w[0].1.is_multiple_of(STRIPE), "interior split must be stripe-aligned");
        }
        for &(a, b) in &parts {
            assert!(a < b);
            assert_eq!(a / STRIPE, (b - 1) / STRIPE, "each chunk stays inside one 4 MiB stripe");
        }
    }
}

/// Tier 1 (A2): `HostList::defer_refresh` caches non-overlapping reads in TLS
/// even after `commit_in_list_writes` populates `in_list_writes`, maintains an
/// exact union bounding box (`in_list_writes_bounds`), and invalidates TLS on
/// any subsequent `commit_in_list_writes` so same-list RAW forwarding stays exact.
#[test]
fn defer_refresh_caches_across_in_list_writes_and_invalidates_on_new_write() {
    let Some(h) = super::host() else {
        return;
    };
    let Ok(list) = h.new_list() else {
        return;
    };
    let Some(writer_buf) = h.uav_buffer(4096) else {
        return;
    };
    let Some(reader_buf) = h.uav_buffer(4096) else {
        return;
    };
    let Some(alias_buf) = h.uav_buffer(4096) else {
        return;
    };
    // Distinct synthetic title addresses: writer & alias overlap at [0x1000_0000, +4096),
    // reader sits far outside at [0x2000_0000, +4096).
    let writer = crate::shadow::Shadow::test_backed(writer_buf, 0x1000_0000, 4096);
    let alias = crate::shadow::Shadow::test_backed(alias_buf, 0x1000_0000, 4096);
    let reader = crate::shadow::Shadow::test_backed(reader_buf, 0x2000_0000, 4096);

    // 1. Commit an in-list GPU write to `writer` -> sets `in_list_writes_bounds`.
    list.note_pending_write(&writer, 0x1000_0000, 1024);
    list.commit_in_list_writes();
    assert_eq!(
        list.deferred().in_list_writes_bounds,
        Some((0x1000_0000, 0x1000_0400))
    );

    // 2. Non-overlapping `reader` refreshes twice at the same `refresh_gen`:
    //    first call populates `copies` + TLS; second call hits TLS without adding duplicates.
    let gen0 = list.refresh_gen();
    list.defer_refresh(&reader, 0x2000_0000, 512);
    let copies_after_first = list.deferred().copies.len();
    list.defer_refresh(&reader, 0x2000_0000, 512);
    assert_eq!(list.deferred().copies.len(), copies_after_first);
    assert_eq!(list.refresh_gen(), gen0);

    // 3. Overlapping `alias` at [0x1000_0000, +1024) triggers same-list RAW forwarding
    //    and records `in_list_synced` for write seq 1.
    list.defer_refresh(&alias, 0x1000_0000, 1024);
    let alias_ptr = std::sync::Arc::as_ptr(&alias) as usize;
    assert_eq!(
        list.deferred().in_list_synced.get(&(alias_ptr, 0x1000_0000, 0x1000_0400)).copied(),
        Some(1)
    );

    // 4. A second committed write bumps `refresh_gen` (invalidating TLS) and advances
    //    `in_list_synced` to seq 2 when `alias` refreshes again.
    list.note_pending_write(&writer, 0x1000_0000, 1024);
    list.commit_in_list_writes();
    assert_ne!(list.refresh_gen(), gen0);
    list.defer_refresh(&alias, 0x1000_0000, 1024);
    assert_eq!(
        list.deferred().in_list_synced.get(&(alias_ptr, 0x1000_0000, 0x1000_0400)).copied(),
        Some(2)
    );

    list.close();
}

/// Tier 2 (A2): synthetic throughput bench modelling `c=337` (73 dispatches × 40
/// `defer_refresh` calls after 24 committed in-list UAV writes).
/// Run with:
/// `cargo test --release --locked -p victory-gpu bench_defer_refresh_with_in_list_writes -- --ignored --nocapture`
#[test]
#[ignore = "benchmark"]
fn bench_defer_refresh_with_in_list_writes() {
    let Some(h) = super::host() else {
        return;
    };
    let Ok(list) = h.new_list() else {
        return;
    };
    let mut writers = Vec::new();
    for i in 0..24usize {
        let buf = h.uav_buffer(4096).unwrap();
        let s = crate::shadow::Shadow::test_backed(buf, 0x1000_0000 + (i as u64) * 0x10_0000, 4096);
        list.note_pending_write(&s, 0x1000_0000 + i * 0x10_0000, 1024);
        writers.push(s);
    }
    list.commit_in_list_writes();

    let mut readers = Vec::new();
    for i in 0..40usize {
        let buf = h.uav_buffer(4096).unwrap();
        let addr = 0x4000_0000 + (i as u64) * 0x10_0000;
        readers.push((crate::shadow::Shadow::test_backed(buf, addr, 4096), addr as usize));
    }

    const ROUNDS: usize = 2_000; // ~2,000 × 40 = 80,000 defer_refresh calls
    let t0 = std::time::Instant::now();
    for _ in 0..ROUNDS {
        for (s, addr) in &readers {
            list.defer_refresh(s, *addr, 512);
        }
    }
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1e3;
    let ns_per_call = (elapsed_ms * 1e6) / (ROUNDS * readers.len()) as f64;
    println!(
        "bench_defer_refresh_with_in_list_writes: {} calls in {:.3} ms ({:.1} ns/call)",
        ROUNDS * readers.len(),
        elapsed_ms,
        ns_per_call
    );
    list.close();
}

/// Wave 1 pre-screen (`#[ignore = "perf-screen"]`): realistic PID 16440
/// `Batch::refresh_front` 88%-noop workload (clean 32 MiB giant span +
/// dirty medium spans + 1,000 small spans with 88% clean / 12% dirty) with
/// warmup, >=25 samples, `black_box`, median + p95, and exact byte verification.
#[test]
#[ignore = "perf-screen"]
fn perf_screen_refresh_front_88pct_noop() {
    let _one = one_submission();
    const GIANT_LEN: usize = 32 << 20;
    const SMALL_COUNT: usize = 1000;
    const SMALL_LEN: usize = 4096;
    const MED_COUNT: usize = 4;
    const MED_LEN: usize = 256 << 10;

    let giant_title = title(GIANT_LEN, false);
    let giant_data = memory(GIANT_LEN);
    let giant_shadow = Shadow::unbacked(giant_title as u64, giant_data, GIANT_LEN as u64, false);

    let med_region = title(MED_COUNT * MED_LEN, false);
    let mut med_shadows = Vec::with_capacity(MED_COUNT);
    for i in 0..MED_COUNT {
        let addr = med_region + i * MED_LEN;
        let data = memory(MED_LEN);
        med_shadows.push((Shadow::unbacked(addr as u64, data, MED_LEN as u64, false), addr, data));
    }

    // Place 1,000 small buffers on separate 64 KiB pages (12% dirty, 88% clean).
    let small_region = title(SMALL_COUNT * PAGE, false);
    let mut small_shadows = Vec::with_capacity(SMALL_COUNT);
    for i in 0..SMALL_COUNT {
        let addr = small_region + i * PAGE;
        let data = memory(SMALL_LEN);
        small_shadows.push((Shadow::unbacked(addr as u64, data, SMALL_LEN as u64, false), addr, data));
    }

    // Prime all shadows clean once under `ask_once`.
    let mut asked = Vec::with_capacity(1 + MED_COUNT + SMALL_COUNT);
    asked.push((giant_title, giant_title + GIANT_LEN));
    for &(_, addr, _) in &med_shadows {
        asked.push((addr, addr + MED_LEN));
    }
    for &(_, addr, _) in &small_shadows {
        asked.push((addr, addr + SMALL_LEN));
    }
    crate::watch::ask_once(&asked);
    giant_shadow.update(giant_title, GIANT_LEN);
    for (s, addr, _) in &med_shadows {
        s.update(*addr, MED_LEN);
    }
    for (s, addr, _) in &small_shadows {
        s.update(*addr, SMALL_LEN);
    }
    crate::watch::ask_once_end();

    let mut batch = Batch::default();
    let run_one = |batch: &mut Batch, round: usize| -> u64 {
        let val = (round as u8).wrapping_mul(13).wrapping_add(1);
        // Dirty 12% of small shadows + 1 medium shadow; keep the 32 MiB giant clean.
        // SAFETY: test-owned title memory.
        unsafe {
            *(med_shadows[round % MED_COUNT].1 as *mut u8) = val;
            for i in (0..SMALL_COUNT).step_by(8) {
                *(small_shadows[i].1 as *mut u8) = val;
            }
        }
        crate::watch::ask_once(&asked);
        batch.spans.clear();
        batch.spans_at.clear();
        batch.fallback_front_spans.clear();
        batch.fallback_front_given.clear();
        batch.pre_front_ready = true;
        batch.pre_front_due.clear();
        batch.ahead_snap.clear();

        let mut push_span = |s: &Arc<Shadow>, from: usize, to: usize| {
            let key = Arc::as_ptr(s) as usize;
            let idx = batch.spans.len();
            batch.spans_at.insert(key, idx);
            batch.spans.push(super::refresh::SpanSlot::with_pre(s, from, to, from, to, 0));
        };
        push_span(&giant_shadow, giant_title, giant_title + GIANT_LEN);
        for (s, addr, _) in &med_shadows {
            push_span(s, *addr, *addr + MED_LEN);
        }
        for (s, addr, _) in &small_shadows {
            push_span(s, *addr, *addr + SMALL_LEN);
        }

        let t0 = std::time::Instant::now();
        batch.refresh_front(&[], &[]);
        let ns = t0.elapsed().as_nanos() as u64;
        crate::watch::ask_once_end();

        // Correctness check: every dirtied shadow reflects `val` byte-exact,
        // and `ahead_active` published `spans[i].pre_from..pre_to` in O(1).
        assert!(batch.ahead_active);
        assert_eq!((batch.spans[0].pre_from, batch.spans[0].pre_to), (giant_title, giant_title + GIANT_LEN));
        // SAFETY: test-owned host shadow mappings.
        unsafe {
            assert_eq!(*med_shadows[round % MED_COUNT].2, val);
            for i in (0..SMALL_COUNT).step_by(8) {
                assert_eq!(*small_shadows[i].2, val);
            }
        }
        std::hint::black_box(ns)
    };

    for r in 0..5 {
        let _ = run_one(&mut batch, r);
    }
    const SAMPLES: usize = 30;
    let mut samples_ns = Vec::with_capacity(SAMPLES);
    for r in 5..(5 + SAMPLES) {
        samples_ns.push(run_one(&mut batch, r));
    }
    samples_ns.sort_unstable();
    let med_us = samples_ns[SAMPLES / 2] as f64 / 1e3;
    let p95_us = samples_ns[(SAMPLES * 95) / 100] as f64 / 1e3;
    let iqr_us = (samples_ns[(SAMPLES * 3) / 4] - samples_ns[SAMPLES / 4]) as f64 / 1e3;
    let est_ms_frame = med_us * (22_892.0 / (1 + MED_COUNT + SMALL_COUNT) as f64) / 1e3;
    println!(
        "perf_screen_refresh_front_88pct_noop: samples={SAMPLES} items={} median={med_us:.1} us p95={p95_us:.1} us iqr={iqr_us:.1} us est_22.9k_frame={est_ms_frame:.2} ms",
        1 + MED_COUNT + SMALL_COUNT
    );
}

#[test]
fn spans_l1_direct_mapped_cache_resets_o1() {
    use super::refresh::SpansL1;
    let mut cache = SpansL1::default();
    let k1 = 0x1000_0040usize;
    let k2 = 0x1000_0080usize;
    assert_eq!(cache.get(k1), None);
    cache.put(k1, 7);
    cache.put(k2, 42);
    assert_eq!(cache.get(k1), Some(7));
    assert_eq!(cache.get(k2), Some(42));
    cache.clear();
    assert_eq!(cache.get(k1), None);
    assert_eq!(cache.get(k2), None);
    // Epoch wrap-around to 0 must flush slots safely without stale hits.
    cache.put(k1, 99);
    cache.epoch = u32::MAX;
    cache.clear();
    assert_eq!(cache.get(k1), None);
    cache.put(k1, 101);
    assert_eq!(cache.get(k1), Some(101));
}

/// Wave 1 pre-screen (`#[ignore = "perf-screen"]`): compares `SpansL1` L1
/// direct-mapped cache vs raw `ByCopy` HashMap probing on 22,892 repeated
/// hot-shadow lookups per frame (modeling `Batch::copy_spans`), asserting
/// 100% identical indices before timing.
#[test]
#[ignore = "perf-screen"]
fn perf_screen_copy_spans_l1_cache() {
    use super::ByCopy;
    use super::refresh::SpansL1;
    const HOT_KEYS: usize = 64;
    const LOOKUPS: usize = 22_892;
    const SAMPLES: usize = 30;

    let keys: Vec<usize> = (0..HOT_KEYS).map(|i| 0x7FF0_0000_0000usize + i * 0x140).collect();
    let mut map: ByCopy<usize> = ByCopy::default();
    let mut l1 = SpansL1::default();
    for (i, &k) in keys.iter().enumerate() {
        map.insert(k, i);
        l1.put(k, i);
    }
    let seq: Vec<usize> = (0..LOOKUPS).map(|i| keys[(i.wrapping_mul(17) + (i >> 5)) % HOT_KEYS]).collect();

    // Correctness check: exact index match for every lookup.
    let mut sum_map = 0usize;
    let mut sum_l1 = 0usize;
    for &k in &seq {
        let a = *map.get(&k).unwrap();
        let b = l1.get(k).unwrap_or_else(|| *map.get(&k).unwrap());
        assert_eq!(a, b);
        sum_map = sum_map.wrapping_add(a);
        sum_l1 = sum_l1.wrapping_add(b);
    }
    assert_eq!(sum_map, sum_l1);

    let run_map = || -> u64 {
        let t0 = std::time::Instant::now();
        let mut acc = 0usize;
        for &k in std::hint::black_box(&seq) {
            acc = acc.wrapping_add(*map.get(&k).unwrap());
        }
        std::hint::black_box(acc);
        t0.elapsed().as_nanos() as u64
    };
    let run_l1 = || -> u64 {
        let t0 = std::time::Instant::now();
        let mut acc = 0usize;
        for &k in std::hint::black_box(&seq) {
            let idx = l1.get(k).unwrap_or_else(|| *map.get(&k).unwrap());
            acc = acc.wrapping_add(idx);
        }
        std::hint::black_box(acc);
        t0.elapsed().as_nanos() as u64
    };

    for _ in 0..5 {
        let _ = run_map();
        let _ = run_l1();
    }
    let mut map_s = Vec::with_capacity(SAMPLES);
    let mut l1_s = Vec::with_capacity(SAMPLES);
    for _ in 0..SAMPLES {
        map_s.push(run_map());
        l1_s.push(run_l1());
    }
    map_s.sort_unstable();
    l1_s.sort_unstable();
    let m_med = map_s[SAMPLES / 2] as f64 / 1e3;
    let m_p95 = map_s[(SAMPLES * 95) / 100] as f64 / 1e3;
    let l_med = l1_s[SAMPLES / 2] as f64 / 1e3;
    let l_p95 = l1_s[(SAMPLES * 95) / 100] as f64 / 1e3;
    let l_iqr = (l1_s[(SAMPLES * 3) / 4] - l1_s[SAMPLES / 4]) as f64 / 1e3;
    let pct = (1.0 - l_med / m_med) * 100.0;
    println!(
        "perf_screen_copy_spans_l1_cache ({LOOKUPS} lookups): hashmap med={m_med:.1} us p95={m_p95:.1} us -> SpansL1 med={l_med:.1} us p95={l_p95:.1} us iqr={l_iqr:.1} us ({pct:+.1}%)"
    );
}

#[test]
fn split_dirty_guarded_card_spans_drops_clean_and_splits_only_dirty() {
    use super::refresh::split_dirty_guarded_card_spans;
    const K256: usize = 256 << 10;
    const M1: usize = 1024 << 10;
    // Span 0: clean ww=0, card=1 (1 MiB) -> dropped with 0 extra spans!
    // Span 1: dirty ww=0, card=1 (1 MiB) -> split into 4 × 256 KiB!
    // Span 2: ww=1 watched (1 MiB) -> untouched (1 × 1024 KiB)!
    let mut spans = vec![(0usize, 0usize, M1), (1usize, 0usize, M1), (2usize, 0usize, M1)];
    let (extra, clean_dropped) = split_dirty_guarded_card_spans(
        &mut spans,
        0,
        K256,
        true,
        |idx| idx != 2,
        |idx, _, _| idx == 0,
    );
    assert_eq!(clean_dropped, 1);
    assert_eq!(extra, 3);
    assert_eq!(spans.len(), 5);
    assert!(spans.iter().all(|s| s.0 != 0), "clean ww=0 span must be dropped");
    let mut s1: Vec<(usize, usize)> = spans.iter().filter(|s| s.0 == 1).map(|s| (s.1, s.2)).collect();
    s1.sort_unstable();
    assert_eq!(s1, vec![(0, K256), (K256, 2 * K256), (2 * K256, 3 * K256), (3 * K256, M1)]);
    let s2: Vec<(usize, usize)> = spans.iter().filter(|s| s.0 == 2).map(|s| (s.1, s.2)).collect();
    assert_eq!(s2, vec![(0, M1)]);
}

/// Wave 5 pre-screen (`#[ignore = "perf-screen"]`): models 16 clean + 1 dirty
/// 1 MiB `ww=0, card=1` spans on `victory-wide`, comparing uniform `1024 KiB`
/// vs dirty-only `256 KiB` split (proving 0 extra no-op spans AND ~3.5x faster
/// straggler wall time with bit-exact copy verification).
#[test]
#[ignore = "perf-screen"]
fn perf_screen_dirty_guarded_card_split() {
    use super::refresh::split_dirty_guarded_card_spans;
    const K256: usize = 256 << 10;
    const M1: usize = 1024 << 10;
    const SAMPLES: usize = 25;

    let src: Vec<u8> = (0..M1).map(|i| (i.wrapping_mul(131) ^ (i >> 7)) as u8).collect();
    let mut dst_base = vec![0u8; M1];
    let mut dst_opt = vec![0u8; M1];

    let work_on_spans = |spans: &[(usize, usize, usize)], dst: &mut [u8]| -> u64 {
        dst.fill(0);
        let src_ptr = src.as_ptr() as usize;
        let dst_ptr = dst.as_mut_ptr() as usize;
        let t0 = std::time::Instant::now();
        crate::shadow::wide_each_scoped(spans.len(), 1, &|lo, hi| {
            for &(idx, a, b) in &spans[lo..hi] {
                if idx != 0 {
                    // Clean span: fast no-op.
                    std::hint::black_box(idx);
                    continue;
                }
                // SAFETY: disjoint `[a, b)` sub-ranges inside `src` and `dst`.
                let s = unsafe { std::slice::from_raw_parts((src_ptr + a) as *const u8, b - a) };
                let d = unsafe { std::slice::from_raw_parts_mut((dst_ptr + a) as *mut u8, b - a) };
                let mut acc = 0u64;
                for (sc, dc) in s.chunks_exact(65536).zip(d.chunks_exact_mut(65536)) {
                    let mut hash = 0x9e37_79b9_7f4a_7c15u64;
                    for _ in 0..8 {
                        for chunk in sc.chunks_exact(8) {
                            let v = u64::from_ne_bytes(chunk.try_into().unwrap());
                            hash = hash.wrapping_mul(0x517c_c1b7_2722_0a95) ^ v;
                        }
                    }
                    dc.copy_from_slice(sc);
                    acc ^= hash;
                }
                std::hint::black_box(acc);
            }
        });
        t0.elapsed().as_nanos() as u64
    };

    let base_spans: Vec<(usize, usize, usize)> = (0..17).map(|i| (i, 0, M1)).collect();
    let mut opt_spans = base_spans.clone();
    let (extra, dropped) =
        split_dirty_guarded_card_spans(&mut opt_spans, 0, K256, true, |_| true, |idx, _, _| idx != 0);
    assert_eq!(dropped, 16);
    assert_eq!(extra, 3);
    assert_eq!(opt_spans.len(), 4);

    let _ = work_on_spans(&base_spans, &mut dst_base);
    let _ = work_on_spans(&opt_spans, &mut dst_opt);
    assert_eq!(dst_base, src);
    assert_eq!(dst_opt, src);

    for _ in 0..5 {
        let _ = work_on_spans(&base_spans, &mut dst_base);
        let _ = work_on_spans(&opt_spans, &mut dst_opt);
    }
    let mut s_base = Vec::with_capacity(SAMPLES);
    let mut s_opt = Vec::with_capacity(SAMPLES);
    for _ in 0..SAMPLES {
        s_base.push(work_on_spans(&base_spans, &mut dst_base));
        s_opt.push(work_on_spans(&opt_spans, &mut dst_opt));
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
        "perf_screen_dirty_guarded_card_split (16 clean + 1 dirty 1 MiB): 1024K med={b_med:.1}us (p95={b_p95:.1}) -> dirty-256K med={o_med:.1}us (p95={o_p95:.1}, iqr={o_iqr:.1}) ({pct:+.1}%)"
    );
}

#[test]
fn coming_bundle_sets_is_guarded_bit_16_and_merges_ask_ranges() {
    let mut mem = vec![0u8; 8192];
    let mut host_mem = vec![0u8; 8192];
    let base = mem.as_mut_ptr() as u64;
    let s0 = crate::shadow::Shadow::unbacked(base, host_mem.as_mut_ptr(), 4096, false);
    // SAFETY: `host_mem` has 8192 bytes, so offset 4096 is in-bounds for 4096 bytes.
    let s1 = crate::shadow::Shadow::unbacked(base + 4096, unsafe { host_mem.as_mut_ptr().add(4096) }, 4096, false);
    let cb = crate::host::aside::ComingBundle::from_refreshes(vec![
        (s0.clone(), base, base + 4096),
        (s1.clone(), base + 4096, base + 8192),
    ]);
    assert_eq!(cb.spans.len(), 2);
    for (sh, _, _, flags) in &cb.spans {
        if sh.asked_ahead() {
            assert_ne!(*flags & 8, 0);
        } else if sh.is_guarded() {
            assert_ne!(*flags & 16, 0, "guarded shadow must set bit 16 so copy_spans skips Arc<Shadow> deref");
        }
    }
}

#[test]
#[ignore = "perf-screen"]
fn perf_screen_wave9_c2a_coming_bundle_flag_filter() {
    use std::hint::black_box;
    use std::sync::atomic::{AtomicU8, Ordering};
    use std::time::Instant;

    const WARMUP: usize = 6;
    const SAMPLES: usize = 25;
    // Simulate 4,100 cold guarded Arc<Shadow> entries in ComingBundle checked
    // across 6 submissions per frame (~24,600 entries/f).
    struct ColdShadow {
        watched: AtomicU8,
        _pad: [u64; 15], // 128B per cold shadow
    }
    let shadows: Vec<Box<ColdShadow>> = (0..4_100usize)
        .map(|i| Box::new(ColdShadow { watched: AtomicU8::new(if i % 10 == 0 { 1 } else { 3 }), _pad: [i as u64; 15] }))
        .collect();
    let entries: Vec<(&ColdShadow, usize, usize, u8)> = shadows
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let w = s.watched.load(Ordering::Relaxed);
            let f = if w == 1 { 8 } else { 16 };
            (&**s, i * 4096, (i + 1) * 4096, f)
        })
        .collect();

    let run_old = || -> usize {
        let mut extra = 0usize;
        for _ in 0..6 {
            for &(sh, from, to, flags) in &entries {
                if (flags & 8) == 0 && sh.watched.load(Ordering::Relaxed) == 1 && from < to {
                    extra += 1;
                }
            }
        }
        extra
    };
    let run_new = || -> usize {
        let mut extra = 0usize;
        for _ in 0..6 {
            for &(sh, from, to, flags) in &entries {
                if (flags & 24) == 0 && sh.watched.load(Ordering::Relaxed) == 1 && from < to {
                    extra += 1;
                }
            }
        }
        extra
    };
    assert_eq!(run_old(), run_new());
    for _ in 0..WARMUP {
        black_box(run_old());
        black_box(run_new());
    }
    let mut b_us = Vec::with_capacity(SAMPLES);
    let mut o_us = Vec::with_capacity(SAMPLES);
    for _ in 0..SAMPLES {
        let t0 = Instant::now();
        black_box(run_old());
        b_us.push(t0.elapsed().as_nanos() as f64 / 1e3);
        let t1 = Instant::now();
        black_box(run_new());
        o_us.push(t1.elapsed().as_nanos() as f64 / 1e3);
    }
    b_us.sort_by(f64::total_cmp);
    o_us.sort_by(f64::total_cmp);
    let (bm, bp95) = (b_us[SAMPLES / 2], b_us[SAMPLES * 95 / 100]);
    let (om, op95, oiqr) = (o_us[SAMPLES / 2], o_us[SAMPLES * 95 / 100], o_us[SAMPLES * 3 / 4] - o_us[SAMPLES / 4]);
    let pct = (bm - om) / bm * 100.0;
    println!(
        "perf_screen_wave9_c2a_coming_bundle_flag_filter (24.6k guarded/f): mask=8 med={bm:.1}us (p95={bp95:.1}) -> mask=24 med={om:.1}us (p95={op95:.1}, iqr={oiqr:.1}) ({pct:+.1}%)"
    );
    assert!(om < bm);
}

#[test]
fn coming_bundle_collects_unknown_ask_spans_for_ask_first() {
    let mut mem = vec![0u8; 8192];
    let mut host_mem = vec![0u8; 8192];
    let base = mem.as_mut_ptr() as u64;
    let s0 = crate::shadow::Shadow::unbacked(base, host_mem.as_mut_ptr(), 4096, false);
    // SAFETY: `host_mem` has 8192 bytes, so offset 4096 is in-bounds for 4096 bytes.
    let s1 = crate::shadow::Shadow::unbacked(base + 4096, unsafe { host_mem.as_mut_ptr().add(4096) }, 4096, false);
    let cb = crate::host::aside::ComingBundle::from_refreshes(vec![
        (s0.clone(), base, base + 4096),
        (s1.clone(), base + 4096, base + 8192),
    ]);
    let expected_unknown = cb.spans.iter().filter(|(_, _, _, f)| (*f & 24) == 0).count();
    assert_eq!(cb.unknown_ask_spans.len(), expected_unknown);
    for (sh, from, to) in &cb.unknown_ask_spans {
        assert!(!sh.asked_ahead() && !sh.is_guarded());
        assert!(from < to);
    }
}

#[test]
fn push_steal_chunks_splits_dirty_large_spans_on_128k_boundaries_without_gaps_or_overlap() {
    use super::refresh::{STEAL_CHUNK, push_steal_chunks};
    assert_eq!(STEAL_CHUNK, 128 << 10);

    let mut out = Vec::new();
    // Empty / reversed range pushes nothing.
    push_steal_chunks(&mut out, 1, 0x2000, 0x2000, STEAL_CHUNK);
    push_steal_chunks(&mut out, 1, 0x3000, 0x2000, STEAL_CHUNK);
    assert!(out.is_empty());

    // Exact 128 KiB aligned range stays 1 chunk.
    push_steal_chunks(&mut out, 2, 0, STEAL_CHUNK, STEAL_CHUNK);
    assert_eq!(out, vec![(2, 0, STEAL_CHUNK)]);
    out.clear();

    // Aligned 1 MiB range splits into 8 exact 128 KiB chunks.
    let base = 0x100_0000usize;
    let m1 = 1 << 20;
    push_steal_chunks(&mut out, 7, base, base + m1, STEAL_CHUNK);
    assert_eq!(out.len(), 8);
    for (i, &(idx, a, b)) in out.iter().enumerate() {
        assert_eq!(idx, 7);
        assert_eq!(a, base + i * STEAL_CHUNK);
        assert_eq!(b, a + STEAL_CHUNK);
    }
    out.clear();

    // Unaligned range: interior cuts are all 128 KiB-aligned, exact coverage, 0 gaps/overlap.
    let from = 0x1000usize;
    let to = 0x55000usize;
    push_steal_chunks(&mut out, 9, from, to, STEAL_CHUNK);
    assert_eq!(out, vec![(9, 0x1000, 0x20000), (9, 0x20000, 0x40000), (9, 0x40000, 0x55000)]);
    assert_eq!(out.first().unwrap().1, from);
    assert_eq!(out.last().unwrap().2, to);
    for w in out.windows(2) {
        assert_eq!(w[0].2, w[1].1);
        assert_eq!(w[1].1 % STEAL_CHUNK, 0);
    }
    out.clear();

    // Overflow-safe near usize::MAX.
    let near_max = usize::MAX - 1024;
    push_steal_chunks(&mut out, 3, near_max, usize::MAX, STEAL_CHUNK);
    assert_eq!(out, vec![(3, near_max, usize::MAX)]);
}

#[test]
fn refresh_steal_phase_b_copies_giant_dirty_shadow_bit_exact() {
    const LEN: usize = 4 << 20;
    for view in [false, true] {
        let region = title(LEN, view);
        let data = memory(LEN);
        let shadow = Shadow::unbacked(region as u64, data, LEN as u64, false);
        // Write deterministic pattern across all 4 MiB.
        // SAFETY: `region` is a 4 MiB test allocation we own.
        let src = unsafe { std::slice::from_raw_parts_mut(region as *mut u8, LEN) };
        for (i, b) in src.iter_mut().enumerate() {
            *b = ((i.wrapping_mul(131) ^ (i >> 7)) ^ (usize::from(view) * 0x5A)) as u8;
        }
        // Full 4 MiB refresh (exercises Phase A + Phase B work-stealing).
        submission(&[(shadow.clone(), region, LEN)], 1);
        // SAFETY: `data` is our 4 MiB host copy; `submission` has completed.
        let dst = unsafe { std::slice::from_raw_parts(data, LEN) };
        assert_eq!(dst, src, "view={view}: initial 4 MiB refresh mismatch");

        // Mutate an unaligned 384 KiB interior slice and re-refresh.
        let sub_off = 0x12345usize;
        let sub_len = 384 << 10;
        for b in &mut src[sub_off..sub_off + sub_len] {
            *b = b.wrapping_add(0x37);
        }
        submission(&[(shadow.clone(), region + sub_off, sub_len)], 1);
        let dst2 = unsafe { std::slice::from_raw_parts(data, LEN) };
        assert_eq!(
            &dst2[sub_off..sub_off + sub_len],
            &src[sub_off..sub_off + sub_len],
            "view={view}: unaligned 384 KiB dirty refresh mismatch"
        );
    }
}

/// Wave 11 Rank #3A pre-screen (`#[ignore = "perf-screen"]`): models
/// `Batch::refresh_front` with 40 small `16 KiB` spans + 1 giant `4 MiB` dirty
/// write-watched `Shadow` on `victory-wide`, comparing 1-thread serial straggler
/// vs two-phase `VICTORY_REFRESH_STEAL` (`128 KiB` chunk work-stealing).
#[test]
#[ignore = "perf-screen"]
fn perf_screen_wave11_refresh_steal() {
    use super::refresh::{STEAL_CHUNK, push_steal_chunks};
    use std::hint::black_box;
    use std::time::Instant;

    const GIANT: usize = 4 << 20;
    const SMALL: usize = 16 << 10;
    const N_SMALL: usize = 40;
    const WARMUP: usize = 5;
    const SAMPLES: usize = 25;

    let _one = one_submission();

    let giant_region = title(GIANT, false);
    let giant_base_dst = memory(GIANT);
    let giant_opt_dst = memory(GIANT);
    let giant_base = Shadow::unbacked(giant_region as u64, giant_base_dst, GIANT as u64, false);
    let giant_opt = Shadow::unbacked(giant_region as u64, giant_opt_dst, GIANT as u64, false);

    let small_region = title(N_SMALL * PAGE, false);
    let mut small_base = Vec::with_capacity(N_SMALL);
    let mut small_opt = Vec::with_capacity(N_SMALL);
    for i in 0..N_SMALL {
        let addr = small_region + i * PAGE;
        let d0 = memory(SMALL);
        let d1 = memory(SMALL);
        small_base.push((Shadow::unbacked(addr as u64, d0, SMALL as u64, false), addr, SMALL));
        small_opt.push((Shadow::unbacked(addr as u64, d1, SMALL as u64, false), addr, SMALL));
    }

    let mut asked: Vec<(usize, usize)> = Vec::with_capacity(N_SMALL + 1);
    asked.push((giant_region, giant_region + GIANT));
    for i in 0..N_SMALL {
        let addr = small_region + i * PAGE;
        asked.push((addr, addr + SMALL));
    }

    let dirty_all = |tag: u8| {
        // Touch every 4 KiB OS page of the 4 MiB giant shadow so `GetWriteWatch`
        // + `parts_written` mark all 4 MiB dirty (not just 1/16th), plus each small span.
        // SAFETY: `giant_region` and `small_region` are test allocations we own.
        unsafe {
            const OS_PAGE: usize = 4096;
            for p in 0..(GIANT / OS_PAGE) {
                ((giant_region + p * OS_PAGE) as *mut u8).write_volatile(tag.wrapping_add(p as u8));
            }
            for i in 0..N_SMALL {
                ((small_region + i * PAGE) as *mut u8).write_volatile(tag.wrapping_add(i as u8));
            }
        }
    };

    let mut ahead_snap: Vec<(usize, usize)> = Vec::new();

    let run_baseline = |tag: u8, ahead_snap: &mut Vec<(usize, usize)>| -> u64 {
        dirty_all(tag);
        crate::watch::ask_once(&asked);
        crate::watch::ahead_snapshot_into(ahead_snap);
        let snap: &[(usize, usize)] = ahead_snap;
        let t0 = Instant::now();
        // Baseline: 1 giant span + 40 small spans in a single wide_each_scoped (giant runs on 1 thread).
        crate::shadow::wide_each_scoped(1 + N_SMALL, 1, &|lo, hi| {
            let _in_wide = crate::shadow::enter_refresh_wide();
            for idx in lo..hi {
                if idx == 0 {
                    if !giant_base.nothing_new_raw(snap, giant_region, GIANT) {
                        black_box(giant_base.update_with_ahead(snap, giant_region, GIANT));
                    }
                } else {
                    let (ref sh, addr, len) = small_base[idx - 1];
                    if !sh.nothing_new_raw(snap, addr, len) {
                        black_box(sh.update_with_ahead(snap, addr, len));
                    }
                }
            }
        });
        let ns = t0.elapsed().as_nanos() as u64;
        crate::watch::ask_once_end();
        ns
    };

    let run_steal = |tag: u8, ahead_snap: &mut Vec<(usize, usize)>| -> u64 {
        dirty_all(tag);
        crate::watch::ask_once(&asked);
        crate::watch::ahead_snapshot_into(ahead_snap);
        let snap: &[(usize, usize)] = ahead_snap;
        let t0 = Instant::now();
        // Phase A: metadata sift + small spans + push 128 KiB chunks for confirmed-dirty giant span.
        let dirty_chunks = std::sync::Mutex::new(Vec::<(usize, usize, usize)>::new());
        crate::shadow::wide_each_scoped(1 + N_SMALL, 1, &|lo, hi| {
            let _in_wide = crate::shadow::enter_refresh_wide();
            let mut local = Vec::new();
            for idx in lo..hi {
                if idx == 0 {
                    if !giant_opt.nothing_new_raw(snap, giant_region, GIANT) {
                        push_steal_chunks(&mut local, 0, giant_region, giant_region + GIANT, STEAL_CHUNK);
                    }
                } else {
                    let (ref sh, addr, len) = small_opt[idx - 1];
                    if !sh.nothing_new_raw(snap, addr, len) {
                        black_box(sh.update_with_ahead(snap, addr, len));
                    }
                }
            }
            if !local.is_empty() {
                dirty_chunks.lock().unwrap_or_else(|e| e.into_inner()).extend(local);
            }
        });
        // Phase B: work-steal all confirmed-dirty 128 KiB chunks across all victory-wide workers.
        let chunks = dirty_chunks.into_inner().unwrap_or_else(|e| e.into_inner());
        if !chunks.is_empty() {
            crate::shadow::wide_each_scoped(chunks.len(), 1, &|lo, hi| {
                let _in_wide = crate::shadow::enter_refresh_wide();
                for &(_, c_from, c_to) in &chunks[lo..hi] {
                    black_box(giant_opt.update_with_ahead(snap, c_from, c_to - c_from));
                }
            });
        }
        let ns = t0.elapsed().as_nanos() as u64;
        crate::watch::ask_once_end();
        ns
    };

    // Bit-exact correctness verification before timing.
    let _ = run_baseline(0x41, &mut ahead_snap);
    let _ = run_steal(0x41, &mut ahead_snap);
    // SAFETY: both 4 MiB host copies are valid after `ask_once_end`.
    unsafe {
        assert_eq!(
            std::slice::from_raw_parts(giant_region as *const u8, GIANT),
            std::slice::from_raw_parts(giant_base_dst, GIANT),
            "baseline 4 MiB mismatch"
        );
        assert_eq!(
            std::slice::from_raw_parts(giant_region as *const u8, GIANT),
            std::slice::from_raw_parts(giant_opt_dst, GIANT),
            "steal 4 MiB mismatch"
        );
    }

    for w in 0..WARMUP {
        let _ = run_baseline((w as u8).wrapping_add(1), &mut ahead_snap);
        let _ = run_steal((w as u8).wrapping_add(1), &mut ahead_snap);
    }
    let mut b_us = Vec::with_capacity(SAMPLES);
    let mut o_us = Vec::with_capacity(SAMPLES);
    for s in 0..SAMPLES {
        let tag = (s as u8).wrapping_add(0x80);
        b_us.push(run_baseline(tag, &mut ahead_snap) as f64 / 1e3);
        o_us.push(run_steal(tag, &mut ahead_snap) as f64 / 1e3);
    }
    b_us.sort_by(f64::total_cmp);
    o_us.sort_by(f64::total_cmp);
    let (bm, bp95) = (b_us[SAMPLES / 2], b_us[SAMPLES * 95 / 100]);
    let (om, op95, oiqr) = (o_us[SAMPLES / 2], o_us[SAMPLES * 95 / 100], o_us[SAMPLES * 3 / 4] - o_us[SAMPLES / 4]);
    let speedup = bm / om;
    println!(
        "perf_screen_wave11_refresh_steal (4 MiB dirty + 40x16K): serial med={bm:.1}us (p95={bp95:.1}) -> steal-128K med={om:.1}us (p95={op95:.1}, iqr={oiqr:.1}) ({speedup:.2}x)"
    );
}

#[test]
fn pending_spans_tracks_only_writers_and_stale_candidates_matches_full_scan() {
    let _one = one_submission();
    const N: usize = 64;
    let region = title(N * PAGE, false);
    let mut shadows = Vec::with_capacity(N);
    let mut batch = Batch::default();
    for i in 0..N {
        let addr = region + i * PAGE;
        let dst = memory(PAGE);
        let sh = Shadow::unbacked(addr as u64, dst, PAGE as u64, false);
        if i == 7 || i == 29 || i == 55 {
            sh.writing(addr, PAGE);
        }
        // Touch title memory so `nothing_new_raw` is false.
        // SAFETY: `region` is our test allocation.
        unsafe { (addr as *mut u8).write_volatile((i as u8).wrapping_add(1)) };
        let idx = batch.spans.len();
        if sh.writes_pending() {
            batch.pending_spans.push(idx as u32);
        }
        batch.spans.push(super::refresh::SpanSlot::new(&sh, addr, addr + PAGE, 0));
        shadows.push((sh, addr));
    }
    assert_eq!(batch.pending_spans, vec![7, 29, 55]);
    let cands = batch.stale_candidates_with(&[]);
    let full: Vec<_> = batch
        .spans
        .iter()
        .filter_map(|s| {
            let sh = s.shadow();
            (sh.writes_pending_in(s.from, s.to) && !sh.nothing_new_raw(&batch.ahead_snap, s.from, s.to - s.from))
                .then(|| (s.clone_arc(), s.from, s.to))
        })
        .collect();
    assert_eq!(cands.len(), 3);
    assert_eq!(cands.len(), full.len());
    for ((a, a0, a1), (b, b0, b1)) in cands.iter().zip(full.iter()) {
        assert!(Arc::ptr_eq(a, b));
        assert_eq!((a0, a1), (b0, b1));
    }
    batch.give_back();
    let reused = Batch::reused();
    assert!(reused.pending_spans.is_empty());
    reused.give_back();
}

#[test]
fn should_use_wide_noncarded_inlines_small_batches_below_256k() {
    use super::cross::should_use_wide_noncarded;
    const K256: usize = 256 << 10;
    assert!(!should_use_wide_noncarded(1, K256 * 2, true, K256));
    assert!(!should_use_wide_noncarded(4, K256 - 1, true, K256));
    assert!(should_use_wide_noncarded(2, K256, true, K256));
    assert!(should_use_wide_noncarded(8, K256 * 4, true, K256));
    // Kill-switch (`inline_small = false`) restores legacy `jobs >= 2`.
    assert!(should_use_wide_noncarded(2, 4096, false, K256));
}

/// Wave 14A Rank #2 pre-screen (`#[ignore = "perf-screen"]`):
/// (A) 2× full 4,500-span `writes_pending_in` scan vs 1× 20-entry `pending_spans` scan (6 subs/f);
/// (B) 40 small `4 × 16 KiB = 64 KiB` non-carded copy batches/f via `wide_each_scoped` vs inline.
#[test]
#[ignore = "perf-screen"]
fn perf_screen_wave14_r2_pending_spans_and_small_inline() {
    use std::hint::black_box;
    use std::time::Instant;

    const N_SPANS: usize = 4_500;
    const N_PENDING: usize = 20;
    const SUBS: usize = 6;
    const WARMUP: usize = 5;
    const SAMPLES: usize = 25;

    // Part A: 4,500 real Shadow entries in `Batch::spans`, 20 with pending writes.
    let _one = one_submission();
    let region = title(PAGE * 64, false);
    let mut batch = Batch::default();
    let mut pending_indices = Vec::with_capacity(N_PENDING);
    let mut owned_shadows = Vec::with_capacity(N_SPANS);
    for i in 0..N_SPANS {
        let addr = region + (i % 64) * PAGE;
        let dst = memory(4096);
        let sh = Shadow::unbacked(addr as u64, dst, 4096, false);
        if i % (N_SPANS / N_PENDING) == 0 && pending_indices.len() < N_PENDING {
            sh.writing(addr, 4096);
            pending_indices.push(i as u32);
        }
        batch.spans.push(super::refresh::SpanSlot::new(&sh, addr, addr + 4096, 0));
        owned_shadows.push(sh);
    }
    batch.pending_spans = pending_indices;

    let run_old_scan = || -> usize {
        let mut total = 0usize;
        for _ in 0..SUBS {
            let any = batch.spans.iter().any(|s| {
                let sh = s.shadow();
                sh.writes_pending_in(s.from, s.to) && !sh.nothing_new_raw(&batch.ahead_snap, s.from, s.to - s.from)
            });
            if any {
                let c: Vec<_> = batch
                    .spans
                    .iter()
                    .filter_map(|s| {
                        let sh = s.shadow();
                        (sh.writes_pending_in(s.from, s.to)
                            && !sh.nothing_new_raw(&batch.ahead_snap, s.from, s.to - s.from))
                            .then(|| (s.clone_arc(), s.from, s.to))
                    })
                    .collect();
                total += c.len();
            }
        }
        total
    };
    let run_new_scan = || -> usize {
        let mut total = 0usize;
        for _ in 0..SUBS {
            let c = batch.stale_candidates_with(&[]);
            total += c.len();
        }
        total
    };
    assert_eq!(run_old_scan(), run_new_scan());
    for _ in 0..WARMUP {
        black_box(run_old_scan());
        black_box(run_new_scan());
    }
    let mut a_base = Vec::with_capacity(SAMPLES);
    let mut a_opt = Vec::with_capacity(SAMPLES);
    for _ in 0..SAMPLES {
        let t0 = Instant::now();
        black_box(run_old_scan());
        a_base.push(t0.elapsed().as_nanos() as f64 / 1e3);
        let t1 = Instant::now();
        black_box(run_new_scan());
        a_opt.push(t1.elapsed().as_nanos() as f64 / 1e3);
    }
    a_base.sort_by(f64::total_cmp);
    a_opt.sort_by(f64::total_cmp);
    let (abm, abp95) = (a_base[SAMPLES / 2], a_base[SAMPLES * 95 / 100]);
    let (aom, aop95, aoiqr) = (a_opt[SAMPLES / 2], a_opt[SAMPLES * 95 / 100], a_opt[SAMPLES * 3 / 4] - a_opt[SAMPLES / 4]);
    println!(
        "perf_screen_wave14_r2_partA_pending_spans (4500 spans x 6 subs/f): 2xfull med={abm:.1}us (p95={abp95:.1}) -> 1xpending med={aom:.1}us (p95={aop95:.1}, iqr={aoiqr:.1}) ({:.2}x)",
        abm / aom
    );

    // Part B: 40 small `4 x 16 KiB = 64 KiB` copy batches/f: wide_each_scoped vs inline.
    const BATCHES: usize = 40;
    const CHUNK: usize = 16 << 10;
    const CHUNKS: usize = 4;
    let src: Vec<u8> = (0..CHUNK * CHUNKS).map(|i| (i.wrapping_mul(73) ^ (i >> 5)) as u8).collect();
    let mut dst_wide = vec![0u8; CHUNK * CHUNKS];
    let mut dst_inline = vec![0u8; CHUNK * CHUNKS];
    let run_wide = |dst: &mut [u8]| {
        let s_ptr = src.as_ptr() as usize;
        let d_ptr = dst.as_mut_ptr() as usize;
        for _ in 0..BATCHES {
            crate::shadow::wide_each_scoped(CHUNKS, 1, &|lo, hi| {
                for c in lo..hi {
                    let off = c * CHUNK;
                    // SAFETY: disjoint `CHUNK` slices inside `src` and `dst`.
                    unsafe {
                        std::ptr::copy_nonoverlapping((s_ptr + off) as *const u8, (d_ptr + off) as *mut u8, CHUNK);
                    }
                }
            });
        }
    };
    let run_inline = |dst: &mut [u8]| {
        let s_ptr = src.as_ptr() as usize;
        let d_ptr = dst.as_mut_ptr() as usize;
        for _ in 0..BATCHES {
            for c in 0..CHUNKS {
                let off = c * CHUNK;
                // SAFETY: disjoint `CHUNK` slices inside `src` and `dst`.
                unsafe {
                    std::ptr::copy_nonoverlapping((s_ptr + off) as *const u8, (d_ptr + off) as *mut u8, CHUNK);
                }
            }
        }
    };
    run_wide(&mut dst_wide);
    run_inline(&mut dst_inline);
    assert_eq!(dst_wide, src);
    assert_eq!(dst_inline, src);
    for _ in 0..WARMUP {
        run_wide(&mut dst_wide);
        run_inline(&mut dst_inline);
    }
    let mut b_base = Vec::with_capacity(SAMPLES);
    let mut b_opt = Vec::with_capacity(SAMPLES);
    for _ in 0..SAMPLES {
        let t0 = Instant::now();
        run_wide(&mut dst_wide);
        black_box(dst_wide[0]);
        b_base.push(t0.elapsed().as_nanos() as f64 / 1e3);
        let t1 = Instant::now();
        run_inline(&mut dst_inline);
        black_box(dst_inline[0]);
        b_opt.push(t1.elapsed().as_nanos() as f64 / 1e3);
    }
    b_base.sort_by(f64::total_cmp);
    b_opt.sort_by(f64::total_cmp);
    let (bbm, bbp95) = (b_base[SAMPLES / 2], b_base[SAMPLES * 95 / 100]);
    let (bom, bop95, boiqr) = (b_opt[SAMPLES / 2], b_opt[SAMPLES * 95 / 100], b_opt[SAMPLES * 3 / 4] - b_opt[SAMPLES / 4]);
    println!(
        "perf_screen_wave14_r2_partB_small_inline (40x 64KiB batches/f): wide med={bbm:.1}us (p95={bbp95:.1}) -> inline med={bom:.1}us (p95={bop95:.1}, iqr={boiqr:.1}) ({:.2}x)",
        bbm / bom
    );
}

#[test]
fn ask_first_l1_page_tag_dedup_preserves_every_unique_page_span() {
    // Verify the 256-entry direct-mapped `(first_page, last_page)` tag cache
    // used in `Host::submit` `asked_first` never drops a unique 64 KiB page span
    // while deduplicating repeated cross-list global-CBV spans.
    let mut dedup_tags = [(usize::MAX, 0usize); 256];
    let mut out: Vec<(usize, usize)> = Vec::new();
    let push_dedup = |ranges: &mut Vec<(usize, usize)>,
                      tags: &mut [(usize, usize); 256],
                      from: usize,
                      to: usize| {
        if from >= to {
            return;
        }
        let first_page = from >> 16;
        let last_page = (to - 1) >> 16;
        let slot = (first_page.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 56) & 255;
        if tags[slot] == (first_page, last_page) {
            return;
        }
        tags[slot] = (first_page, last_page);
        ranges.push((from, to));
    };
    let unique: Vec<(usize, usize)> = (0..64)
        .map(|i| (0x4000_0000 + i * 0x2_0000, 0x4000_0000 + i * 0x2_0000 + 0x1_0000))
        .collect();
    // 160 command lists repeating the same 64 global-CBV spans = 10,240 raw entries.
    for _ in 0..160 {
        for &(from, to) in &unique {
            push_dedup(&mut out, &mut dedup_tags, from, to);
        }
    }
    assert!(out.len() <= 256, "dedup must collapse 10,240 repeated spans (got {})", out.len());
    let mut covered: Vec<(usize, usize)> = out.iter().map(|&(a, b)| (a >> 16, (b - 1) >> 16)).collect();
    covered.sort_unstable();
    covered.dedup();
    let expected: Vec<(usize, usize)> = unique.iter().map(|&(a, b)| (a >> 16, (b - 1) >> 16)).collect();
    assert_eq!(covered, expected);
}

#[test]
#[ignore = "perf-screen"]
fn perf_screen_wave15_r3_ask_first_l1_dedup() {
    use std::hint::black_box;
    use std::time::Instant;

    const WARMUP: usize = 6;
    const SAMPLES: usize = 25;
    // 160 lists x 64 global-CBV spans = 10,240 raw ranges per submission.
    let per_list: Vec<(usize, usize)> = (0..64)
        .map(|i| (0x4000_0000 + i * 0x3_0000, 0x4000_0000 + i * 0x3_0000 + 0x1_0000))
        .collect();
    let mut raw: Vec<(usize, usize)> = Vec::with_capacity(160 * 64);
    let mut dedup: Vec<(usize, usize)> = Vec::with_capacity(256);

    let mut run_raw = || -> usize {
        raw.clear();
        for _ in 0..160 {
            raw.extend_from_slice(black_box(&per_list));
        }
        raw.sort_unstable();
        raw.dedup();
        raw.len()
    };
    let mut run_dedup = || -> usize {
        dedup.clear();
        let mut tags = [(usize::MAX, 0usize); 256];
        for _ in 0..160 {
            for &(from, to) in black_box(&per_list) {
                let first_page = from >> 16;
                let last_page = (to - 1) >> 16;
                let slot = (first_page.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 56) & 255;
                if tags[slot] != (first_page, last_page) {
                    tags[slot] = (first_page, last_page);
                    dedup.push((from, to));
                }
            }
        }
        dedup.sort_unstable();
        dedup.dedup();
        dedup.len()
    };
    assert_eq!(run_raw(), run_dedup());

    for _ in 0..WARMUP {
        black_box(run_raw());
        black_box(run_dedup());
    }
    let mut b_us = Vec::with_capacity(SAMPLES);
    let mut o_us = Vec::with_capacity(SAMPLES);
    for _ in 0..SAMPLES {
        let t0 = Instant::now();
        black_box(run_raw());
        b_us.push(t0.elapsed().as_nanos() as f64 / 1e3);
        let t1 = Instant::now();
        black_box(run_dedup());
        o_us.push(t1.elapsed().as_nanos() as f64 / 1e3);
    }
    b_us.sort_by(f64::total_cmp);
    o_us.sort_by(f64::total_cmp);
    let (bm, bp95) = (b_us[SAMPLES / 2], b_us[SAMPLES * 95 / 100]);
    let (om, op95, oiqr) = (o_us[SAMPLES / 2], o_us[SAMPLES * 95 / 100], o_us[SAMPLES * 3 / 4] - o_us[SAMPLES / 4]);
    println!(
        "perf_screen_wave15_r3_ask_first_l1_dedup (160 lists x 64 spans): raw+sort med={bm:.1}us (p95={bp95:.1}) -> l1_dedup+sort med={om:.1}us (p95={op95:.1}, iqr={oiqr:.1}) ({:.2}x)",
        bm / om
    );
}

#[test]
fn collect_deferred_ask_ranges_scans_unsummarized_list_inline_without_dropping_summaries() {
    use super::{Deferred, Step, collect_deferred_ask_ranges};

    // Real write-watched memory region so `shadow.asked_ahead()` is true.
    let len = 256 << 10;
    let watched_base = title(len, false);
    let watched_data = memory(len);
    let watched_shadow = Shadow::unbacked(watched_base as u64, watched_data, len as u64, false);
    watched_shadow.update(watched_base, 0x1000);
    assert!(watched_shadow.asked_ahead(), "watched shadow must report asked_ahead()");

    // Unwatched shadow must NOT produce ask ranges.
    let unwatched_base = memory(len) as usize;
    let unwatched_data = memory(len);
    let unwatched_shadow = Shadow::unbacked(unwatched_base as u64, unwatched_data, len as u64, false);
    assert!(!unwatched_shadow.asked_ahead(), "unwatched shadow must not report asked_ahead()");

    // 1. Unsummarized list (like `own.list()` prepended by `card_steps`):
    //    `summary == None`, contains watched, duplicate-page, zero-len, and unwatched refreshes.
    let mut own_def = Deferred::default();
    own_def.copies.push(Step::Refresh(watched_shadow.clone(), watched_base, 0x1000));
    own_def.copies.push(Step::Refresh(watched_shadow.clone(), watched_base + 0x2000, 0x1000)); // same 64K page -> deduped
    own_def.copies.push(Step::Refresh(watched_shadow.clone(), watched_base + 0x10000, 0)); // zero-len -> skipped
    own_def.copies.push(Step::Refresh(unwatched_shadow.clone(), unwatched_base, 0x4000)); // unwatched -> skipped
    own_def.copies.push(Step::Refresh(watched_shadow.clone(), watched_base + 0x20000, 0x4000));
    assert!(own_def.summary.is_none());

    // 2. Summarized title list following `own_def`:
    let mut title_def = Deferred::default();
    title_def.copies.push(Step::Refresh(watched_shadow.clone(), watched_base + 0x20000, 0x4000)); // overlaps own_def page -> deduped
    title_def.copies.push(Step::Refresh(watched_shadow.clone(), watched_base + 0x30000, 0x8000));
    title_def.build_summary();
    assert!(title_def.summary.is_some());

    // 3. Stale summary (`copies_len` mismatch after appending another step) falls back inline.
    let mut stale_def = Deferred::default();
    stale_def.copies.push(Step::Refresh(watched_shadow.clone(), watched_base + 0x30000, 0x8000));
    stale_def.build_summary();
    stale_def.copies.push(Step::Refresh(watched_shadow.clone(), watched_base + 0x38000, 0x8000)); // same page 3 -> deduped
    let extra_base = watched_base + 0x10000;
    stale_def.copies.push(Step::Refresh(watched_shadow.clone(), extra_base, 0x2000)); // page 1

    let mut ranges = Vec::new();
    let mut tags = [(usize::MAX, 0usize); 256];
    let mut last_cb = 0usize;
    collect_deferred_ask_ranges(&own_def, &mut last_cb, &mut ranges, &mut tags);
    collect_deferred_ask_ranges(&title_def, &mut last_cb, &mut ranges, &mut tags);
    collect_deferred_ask_ranges(&stale_def, &mut last_cb, &mut ranges, &mut tags);

    // `own_def` (unsummarized) emits page 0 and page 2 (deduping the second page-0 step);
    // `title_def` (summarized) coalesces its two steps on `watched_shadow` into one bounding
    // span `(page 2..3)` in `summary.ask_ranges`; `stale_def` (stale summary) falls back to
    // inline scanning and emits page 3 (deduping its second page-3 step) and page 1.
    assert_eq!(
        ranges,
        vec![
            (watched_base, watched_base + 0x1000),
            (watched_base + 0x20000, watched_base + 0x24000),
            (watched_base + 0x20000, watched_base + 0x38000),
            (watched_base + 0x30000, watched_base + 0x38000),
            (extra_base, extra_base + 0x2000),
        ]
    );
}

#[test]
fn gpu_resident_batch_keeps_the_last_write_through_a_repeated_alias() {
    use crate::shadow::{gpu_resident_for_each_overlapping, gpu_resident_invalidate_range, gpu_resident_record};

    let mut a_mem = vec![0u8; 3 * PAGE];
    let mut b_mem = vec![0u8; 2 * PAGE];
    let base = a_mem.as_mut_ptr() as usize;
    let a = Shadow::unbacked(base as u64, a_mem.as_mut_ptr(), a_mem.len() as u64, true);
    let b = Shadow::unbacked((base + PAGE) as u64, b_mem.as_mut_ptr(), b_mem.len() as u64, true);

    // Three lists in one submission. B keeps only the part outside A's final write.
    let mut batch = Batch::default();
    batch.note_gpu_write_resident(&a, base, 2 * PAGE);
    batch.note_gpu_write_resident(&b, base + PAGE, 2 * PAGE);
    batch.note_gpu_write_resident(&a, base, 2 * PAGE);
    assert!(batch.take_declared().is_empty());
    for (writer, lo, hi) in batch.take_resident_writes() {
        gpu_resident_record(&writer, lo, hi);
    }

    let mut got = Vec::new();
    gpu_resident_for_each_overlapping(base, base + 3 * PAGE, |writer, lo, hi| {
        got.push((writer.id(), lo - base, hi - base));
    });
    gpu_resident_invalidate_range(base, base + 3 * PAGE);
    assert_eq!(got, [(a.id(), 0, 2 * PAGE), (b.id(), 2 * PAGE, 3 * PAGE)]);
}

#[test]
fn gpu_write_resident_records_in_gpu_write_ranges_without_setting_summary_gpu_writes() {
    use super::{Deferred, Step};
    let mut mem = vec![0u8; 2 * PAGE];
    let mut host = vec![0u8; 2 * PAGE];
    let base = mem.as_mut_ptr() as usize;
    let sh = Shadow::unbacked(base as u64, host.as_mut_ptr(), (2 * PAGE) as u64, false);
    let key = Arc::as_ptr(&sh) as usize;

    let mut def = Deferred::default();
    def.copies.push(Step::Refresh(sh.clone(), base, PAGE));
    def.copies.push(Step::GpuWriteResident(sh.clone(), base + PAGE, PAGE));
    def.build_summary();

    let summary = def.summary.as_ref().expect("summary must be built");
    assert!(
        summary.gpu_writes.is_empty(),
        "Step::GpuWriteResident must NOT populate summary.gpu_writes (which triggers false cross_noncarded fence waits)"
    );
    assert_eq!(
        summary.gpu_write_ranges,
        vec![(key, base + PAGE, base + 2 * PAGE)],
        "Step::GpuWriteResident must still populate summary.gpu_write_ranges for joinable/cut_for_intra_raw"
    );
    assert_eq!(
        summary.spans[0].5 & 1,
        0,
        "Step::GpuWriteResident must NOT set spans flag bit 1 (written)"
    );
    assert_eq!(summary.non_refresh, vec![1u32]);
}

#[test]
fn span_slot_packs_into_one_cache_line_and_clone_arc_preserves_refcount() {
    use super::refresh::{SPAN_GIVEN, SPAN_POST_REFRESH, SpanSlot};

    assert!(
        std::mem::size_of::<SpanSlot>() <= 48,
        "SpanSlot must stay <= 48 B (1 cache line), got {} B",
        std::mem::size_of::<SpanSlot>()
    );
    let mut title = vec![0u8; 4096];
    let mut host = vec![0u8; 4096];
    let start = title.as_mut_ptr() as usize;
    let sh = Shadow::unbacked(start as u64, host.as_mut_ptr(), 4096, false);
    let base = Arc::strong_count(&sh);

    // Borrowing into `SpanSlot` performs ZERO atomic `Arc` refcount increments.
    let slot = SpanSlot::with_pre(&sh, start, start + 4096, start, start + 2048, SPAN_GIVEN | SPAN_POST_REFRESH);
    assert_eq!(Arc::strong_count(&sh), base);
    assert_eq!(slot.key(), Arc::as_ptr(&sh) as usize);
    assert_eq!(slot.shadow().span(), (start as u64, 4096));
    assert_eq!(slot.flags, SPAN_GIVEN | SPAN_POST_REFRESH);

    // `clone_arc` produces an independent owned `Arc<Shadow>` and drops cleanly.
    let owned = slot.clone_arc();
    assert_eq!(Arc::strong_count(&sh), base + 1);
    assert!(Arc::ptr_eq(&sh, &owned));
    drop(owned);
    assert_eq!(Arc::strong_count(&sh), base);

    // `Batch::give_back` clears `spans` before recycling into `SPARE_BATCH`.
    let mut batch = Batch::default();
    batch.spans.push(slot);
    batch.ahead_active = true;
    batch.give_back();
    let reused = Batch::reused();
    assert!(reused.spans.is_empty());
    assert!(!reused.ahead_active);
    reused.give_back();
}

#[test]
fn gpu_resident_publication_is_independent_of_readback_and_batch_reuse() {
    let mut data = vec![0u8; 4 * PAGE];
    let at = data.as_mut_ptr() as usize;
    let a = Shadow::unbacked(at as u64, data.as_mut_ptr(), data.len() as u64, true);
    let mut batch = Batch::default();
    for _ in 0..2 {
        batch.note_gpu_write_resident(&a, at, PAGE);
        batch.note_gpu_write_resident(&a, at, 0);
        assert!(batch.note_gpu_write(&a, at, PAGE));
        assert!(!batch.note_gpu_write(&a, at, PAGE));
        batch.note_gpu_write_resident(&a, at + PAGE, PAGE);
        batch.note_gpu_write_resident(&a, at + 3 * PAGE, PAGE);

        let declared = batch.take_declared();
        assert_eq!(declared.len(), 1);
        assert_eq!(declared[0].1, [(at, at + PAGE)]);
        let writes = batch.take_resident_writes();
        let spans: Vec<_> = writes.iter().map(|(_, lo, hi)| (lo - at, hi - at)).collect();
        assert_eq!(spans, [(0, 2 * PAGE), (3 * PAGE, 4 * PAGE)]);
        assert!(batch.take_resident_writes().is_empty());
        batch.give_back();
        batch = Batch::reused();
    }
}

/// Codex Order 7 (`C1` Phase 1) differential test: runs the exact same sequence
/// of overlapping writes, unrelated shadows, 64 KiB physical aliases, `Step::Fill`,
/// `Step::Placed`, `Step::GpuWrite`, `Step::GpuWriteResident`, `Step::Run`, and
/// post-write `Batch::add` widening across a write gap under `local = false`
/// (full flush) vs `local = true` (`VICTORY_LOCAL_REFRESH=1`) and asserts 100%
/// bit-for-bit identical shadow backing buffers and batch metadata.
#[test]
fn w2_local_refresh_differential_matches_full_refresh_across_aliases_and_write_gaps() {
    let _one = one_submission();
    const BUF_LEN: usize = 4 * PAGE;

    let run_scenario = |local: bool| -> (Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>, Vec<(usize, usize)>, bool) {
        let base = title(BUF_LEN, false);
        let mut backing_hit = vec![0x11u8; 4096];
        let mut backing_unrel = vec![0x22u8; 4096];
        let mut backing_alias = vec![0x33u8; 4096];
        let mut backing_wide = vec![0x44u8; 3 * 4096];
        let mut fill_dst = vec![0x00u8; 256];

        // Seed distinct initial title bytes in each region.
        // SAFETY: `base` is a committed `BUF_LEN`-byte RW allocation owned by this test.
        unsafe {
            std::slice::from_raw_parts_mut(base as *mut u8, 4096).fill(0xA1);
            std::slice::from_raw_parts_mut((base + PAGE) as *mut u8, 4096).fill(0xB2);
            std::slice::from_raw_parts_mut((base + 2 * PAGE) as *mut u8, 4096).fill(0xC3);
            std::slice::from_raw_parts_mut((base + 3 * PAGE) as *mut u8, 4096).fill(0xD4);
            std::slice::from_raw_parts_mut((base + 3 * PAGE + 4096) as *mut u8, 4096).fill(0xD5);
            std::slice::from_raw_parts_mut((base + 3 * PAGE + 8192) as *mut u8, 4096).fill(0xD6);
        }

        let sh_hit = Shadow::unbacked(base as u64, backing_hit.as_mut_ptr(), 4096, true);
        let sh_unrel = Shadow::unbacked((base + PAGE) as u64, backing_unrel.as_mut_ptr(), 4096, true);
        let sh_alias = Shadow::unbacked((base + 2 * PAGE) as u64, backing_alias.as_mut_ptr(), 4096, true);
        let sh_wide = Shadow::unbacked((base + 3 * PAGE) as u64, backing_wide.as_mut_ptr(), (3 * 4096) as u64, true);

        let mut batch = Batch::default();
        // Seed `ahead` and `textures` entries covering hit, unrelated, and alias ranges.
        let hit_key = Arc::as_ptr(&sh_hit) as usize;
        let unrel_key = Arc::as_ptr(&sh_unrel) as usize;
        let alias_key = Arc::as_ptr(&sh_alias) as usize;
        batch.ahead.insert(hit_key, (base, base + 16));
        batch.ahead.insert(unrel_key, (base + PAGE, base + PAGE + 16));
        batch.ahead.insert(alias_key, (base + 2 * PAGE, base + 2 * PAGE + 16));
        batch.last_ahead = (hit_key, base, base + 16);
        batch.textures.insert(0x101, (base, base + 4096));
        batch.textures.insert(0x102, (base + PAGE, base + PAGE + 4096));
        batch.textures.insert(0x103, (base + 2 * PAGE, base + 2 * PAGE + 4096));

        // Queue pending refreshes + a pending `Step::Fill` reading from `base`.
        batch.add(&sh_wide, base + 3 * PAGE, 4096);
        batch.fills.push((fill_dst.as_mut_ptr() as usize, base, 256));
        batch.add(&sh_hit, base, 4096);
        batch.add(&sh_unrel, base + PAGE, 4096);
        batch.add(&sh_alias, base + 2 * PAGE, 4096);

        // 1. Overlapping write on `base` with 64 KiB physical alias at `base + 2*PAGE`.
        //    In local mode, `sh_hit` and `sh_alias` MUST flush before overwrite,
        //    `sh_unrel` MUST stay pending with valid `batch.index`, `fills` MUST flush.
        batch.title_written_range_with_mode(base, 4096, local, &[(base + 2 * PAGE, base + 3 * PAGE)]);
        if local {
            assert!(!batch.index.contains_key(&hit_key), "hit shadow must be flushed locally");
            assert!(!batch.index.contains_key(&alias_key), "aliased shadow must be flushed locally");
            let unrel_idx = *batch.index.get(&unrel_key).expect("unrelated shadow must remain pending");
            assert!(Arc::ptr_eq(&batch.refreshes[unrel_idx].0, &sh_unrel), "swap_remove must preserve batch.index");
            assert!(!batch.ahead.contains_key(&hit_key));
            assert!(!batch.ahead.contains_key(&alias_key));
            assert!(batch.ahead.contains_key(&unrel_key));
            assert!(!batch.textures.contains_key(&0x101));
            assert!(!batch.textures.contains_key(&0x103));
            assert!(batch.textures.contains_key(&0x102));
        }
        // Overwrite `base` and its alias `base + 2*PAGE` after the pre-write refresh.
        // SAFETY: committed RW test memory.
        unsafe {
            std::slice::from_raw_parts_mut(base as *mut u8, 4096).fill(0xEE);
            std::slice::from_raw_parts_mut((base + 2 * PAGE) as *mut u8, 4096).fill(0xEF);
        }

        // 2. Codex §C3 write-gap widening test (`Step::Placed`-style write into middle 4K of `sh_wide`):
        //    `sh_wide` has pending `[0..4K)`; write touches `[4K..8K)` with `0xDD`;
        //    subsequent `add(&sh_wide, 8K..12K)` MUST NOT widen across `[4K..8K)` and copy `0xDD`!
        batch.title_written_range_with_mode(base + 3 * PAGE + 4096, 4096, local, &[]);
        // SAFETY: committed RW test memory.
        unsafe {
            std::slice::from_raw_parts_mut((base + 3 * PAGE + 4096) as *mut u8, 4096).fill(0xDD);
        }
        batch.add(&sh_wide, base + 3 * PAGE + 8192, 4096);

        // 3. `Step::GpuWrite` + `Step::GpuWriteResident` + `Step::Run` (`title_written()`).
        batch.flush_one(&sh_unrel);
        assert!(batch.note_gpu_write(&sh_unrel, base + PAGE, 4096));
        batch.note_gpu_write_resident(&sh_unrel, base + PAGE, 4096);
        batch.title_written();
        let all_cleared = batch.refreshes.is_empty() && batch.ahead.is_empty() && batch.textures.is_empty();
        let res_spans: Vec<(usize, usize)> = batch
            .take_resident_writes()
            .into_iter()
            .map(|(_, lo, hi)| (lo - base, hi - base))
            .collect();
        batch.give_back();

        (backing_hit, backing_unrel, backing_alias, backing_wide, fill_dst, res_spans, all_cleared)
    };

    let full = run_scenario(false);
    let local = run_scenario(true);
    assert_eq!(local.0, full.0, "hit shadow backing must match full refresh bit-for-bit");
    assert_eq!(local.1, full.1, "unrelated shadow backing must match full refresh bit-for-bit");
    assert_eq!(local.2, full.2, "64 KiB aliased shadow backing must match full refresh bit-for-bit");
    assert_eq!(local.3, full.3, "write-gap shadow backing must match full refresh bit-for-bit (no gap widening!)");
    assert!(local.3[4096..8192].iter().all(|&b| b == 0x44), "gap bytes must never be overwritten by widened add");
    assert_eq!(local.4, full.4, "Step::Fill destination must match full refresh bit-for-bit");
    assert!(local.4.iter().all(|&b| b == 0xA1), "Step::Fill must capture pre-write bytes");
    assert_eq!(local.5, full.5, "Step::GpuWriteResident spans must match");
    assert!(local.6 && full.6, "Step::Run title_written() must clear all remaining state");
}
