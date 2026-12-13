//! What shaders wrote goes into title memory on a few threads
//! (`VICTORY_LAND`, on by default; `=0` merges piece by piece on the thread
//! that lands flights, as before).
//!
//! The relay's thread (`crate::host::relay`) was 58-60 ms of a 104 ms frame
//! landing (run record-1): some 1,500 pieces of 64 KiB, 98 MB, fetched from
//! copies in the card's memory, and each of them searched from both ends,
//! cleared room for, read from title memory, copied, merged and compared
//! again while it was put, one after the other; a lock and a protection
//! call to open the guard of each, and the kernel's fault on the first
//! write to each 4 KiB page of memory just made writable again.
//!
//! Here a piece is merged in one pass ([`crate::safecopy::merge`]): what
//! the card holds is compared with what it held 32 bytes at a time, title
//! memory is read only where they differ, just before the dwords that
//! change are stored. The pieces of a landing are cut into jobs for a few
//! threads kept for it ([`Pool`]).
//!
//! What stays in order: pieces in the same 64 KiB of title memory are in
//! one job, in the order they were given (two copies may hold the same
//! title memory); a landing's copies in the card's memory come before its
//! other copies; a landing is done, whole, before the title is told
//! anything and before the next one starts (`Host::relay_land`).
//!
//! With `VICTORY_LAND_BESIDE` (on by default) title memory that is a view of
//! the title's physical pages is written through a view of our own of the
//! same pages ([`crate::inplace::beside`]). The guards (`crate::watch`) are
//! read-only title views: they stay as they are, no protection changes, and
//! [`crate::watch::landed_beside`] notes the blocks written afterwards, so
//! that the next refresh takes them as before.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock};

/// The unit pieces are cut in (of title memory), and the guards' blocks.
pub(crate) const BLOCK: usize = 64 << 10;
/// The unit title memory is there or not in.
const PAGE: usize = 4096;
/// About this many bytes to a job.
const JOB: usize = 256 << 10;

/// See the file.
pub(crate) fn on() -> bool {
    crate::safecopy::on()
}

/// How many threads land, the relay's own counted (`VICTORY_LAND_THREADS`).
fn threads() -> usize {
    static THREADS: OnceLock<usize> = OnceLock::new();
    *THREADS.get_or_init(|| {
        let asked = std::env::var("VICTORY_LAND_THREADS").ok().and_then(|v| v.trim().parse().ok());
        asked.unwrap_or_else(|| std::thread::available_parallelism().map_or(2, |n| n.get() / 4).clamp(1, 4)).clamp(1, 16)
    })
}

/// Whether pieces an earlier fetch holds as they are now are left out
/// ([`Had`]; `VICTORY_LAND_SKIP=1`, off by default: counted either way).
pub(crate) fn skip_on() -> bool {
    crate::prod_default!("VICTORY_LAND_SKIP")
}

/// Since the last frame-rate line; microseconds first.
pub(crate) mod stat {
    /// Which pieces to fetch; their list recorded and sent.
    pub(crate) const GATHER: usize = 0;
    /// Looking for what shaders wrote to copies in the PC's memory, the part
    /// done while the fetch was on its way.
    pub(crate) const SCAN_BESIDE: usize = 1;
    /// The same, with nothing else to wait for.
    pub(crate) const SCAN: usize = 2;
    /// Merging what was fetched: until the last job is done, and the jobs'
    /// time on all threads.
    pub(crate) const CARD: usize = 3;
    pub(crate) const CARD_ALL: usize = 4;
    /// Merging what the scan found.
    pub(crate) const BACK: usize = 5;
    pub(crate) const BACK_ALL: usize = 6;
    /// In the jobs: waiting for the lock against the title's bytes going in.
    pub(crate) const LOCK: usize = 7;
    /// In the jobs: guards opened before a write, or noted after one.
    pub(crate) const NOTES: usize = 8;
    /// The flights' ranges done with; reading back, resets; what the title
    /// is told; the rest (the line's account).
    pub(crate) const DONE: usize = 9;
    pub(crate) const READ_BACKS: usize = 10;
    pub(crate) const TOLD: usize = 11;
    pub(crate) const REST: usize = 12;
    /// Counts: pieces merged, those with a new byte, their 4 KiB pages,
    /// those with a new byte, blocks of 32 bytes with a new byte, dwords put.
    pub(crate) const PIECES: usize = 13;
    pub(crate) const NEW_PIECES: usize = 14;
    pub(crate) const PAGES: usize = 15;
    pub(crate) const NEW_PAGES: usize = 16;
    pub(crate) const NEW_BLOCKS: usize = 17;
    pub(crate) const DWORDS: usize = 18;
    /// Pieces put through a view of ours, through the title's; pages where
    /// title memory was not there.
    pub(crate) const BESIDE: usize = 19;
    pub(crate) const DIRECT: usize = 20;
    pub(crate) const MISSING: usize = 21;
    /// Bytes asked for twice in a landing (fetched once); pieces and bytes
    /// an earlier fetch held already.
    pub(crate) const TWICE: usize = 22;
    pub(crate) const HAD: usize = 23;
    pub(crate) const HAD_BYTES: usize = 24;
    /// Jobs.
    pub(crate) const JOBS: usize = 25;
    pub(crate) const COUNT: usize = 26;
}

static STATS: [AtomicU64; stat::COUNT] = [const { AtomicU64::new(0) }; stat::COUNT];

/// Per-component profiling of `stat::NOTES` and direct-path landing breakdown
/// when `VICTORY_PROF_REFRESH=1`:
/// 0: open_landing ns, 1: landed_beside ns, 2: copy.landed ns,
/// 3: landed_direct ns, 4: remapped_ranges ns,
/// 5: direct pieces with guarded block, 6: direct pieces unguarded,
/// 7: direct pieces hitting non-view, 8: direct pieces hitting view (non-beside).
static NOTES_PROF: [AtomicU64; 9] = [const { AtomicU64::new(0) }; 9];
/// Coarse 256 MiB address buckets for direct pieces (key = addr >> 28 + 1, count).
static DIRECT_BUCKETS: [(AtomicU64, AtomicU64); 8] = [const { (AtomicU64::new(0), AtomicU64::new(0)) }; 8];

fn record_direct_bucket(addr: usize) {
    let key = ((addr as u64) >> 28) + 1;
    for (k, c) in &DIRECT_BUCKETS {
        let cur = k.load(Ordering::Relaxed);
        if cur == key {
            c.fetch_add(1, Ordering::Relaxed);
            return;
        }
        if cur == 0 && k.compare_exchange(0, key, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
            c.fetch_add(1, Ordering::Relaxed);
            return;
        }
    }
}

pub(crate) fn count(which: usize, n: u64) {
    STATS[which].fetch_add(n, Ordering::Relaxed);
}

/// Adds the microseconds since `from` to `which`; now.
pub(crate) fn spent(which: usize, from: std::time::Instant) -> std::time::Instant {
    let now = std::time::Instant::now();
    count(which, (now - from).as_micros() as u64);
    now
}

/// For the frame-rate line: where landing went, per frame.
pub(crate) fn log(frames: f64) {
    let t: Vec<f64> = TAKEN.iter().map(|t| t.swap(0, Ordering::Relaxed) as f64 / frames).collect();
    if t[0] > 0.0 {
        tracing::info!(
            "blocks landed in beside the guards per frame: {:.0}, {:.0} of them held by the copy they were landed through, which takes \
             them no more",
            t[0],
            t[1],
        );
    }
    let s: Vec<f64> = STATS.iter().map(|s| s.swap(0, Ordering::Relaxed) as f64 / frames).collect();
    if s[stat::PIECES] == 0.0 && s[stat::REST] == 0.0 {
        return;
    }
    let ms = |i: usize| s[i] / 1000.0;
    let mb = |v: f64| v / (1 << 20) as f64;
    tracing::info!(
        "landing per frame ({} threads): which pieces to fetch {:.2} ms, then the fetches (the relay's line); \
         looking through copies in the PC's memory {:.2} ms beside them and {:.2} ms more; merging what was fetched {:.2} ms \
         ({:.2} ms on all threads, {:.0} jobs), merging the others {:.2} ms ({:.2} on all threads); of the threads' time \
         {:.2} ms waiting for the title's bytes going in, {:.2} ms opening or noting guards; then ranges done with {:.2} ms, \
         read-backs and lists {:.2}, the title told {:.2}, the rest {:.2}",
        threads(),
        ms(stat::GATHER),
        ms(stat::SCAN_BESIDE),
        ms(stat::SCAN),
        ms(stat::CARD),
        ms(stat::CARD_ALL),
        s[stat::JOBS],
        ms(stat::BACK),
        ms(stat::BACK_ALL),
        ms(stat::LOCK),
        ms(stat::NOTES),
        ms(stat::DONE),
        ms(stat::READ_BACKS),
        ms(stat::TOLD),
        ms(stat::REST),
    );
    tracing::info!(
        "landed per frame: {:.0} pieces, {:.0} with a new byte; of their {:.0} pages of 4 KiB {:.0} with a new byte ({:.1} MB), \
         {:.1} MB in blocks of 32 bytes with one, {:.2} MB put as dwords; {:.0} pieces through a view of ours, \
         {:.0} through the title's; {:.0} pages not there; asked for twice in a landing {:.1} MB; \
         held already by an earlier fetch {:.0} pieces {:.1} MB (VICTORY_LAND_SKIP={})",
        s[stat::PIECES],
        s[stat::NEW_PIECES],
        s[stat::PAGES],
        s[stat::NEW_PAGES],
        mb(s[stat::NEW_PAGES] * PAGE as f64),
        mb(s[stat::NEW_BLOCKS] * 32.0),
        mb(s[stat::DWORDS] * 4.0),
        s[stat::BESIDE],
        s[stat::DIRECT],
        s[stat::MISSING],
        mb(s[stat::TWICE]),
        s[stat::HAD],
        mb(s[stat::HAD_BYTES]),
        u8::from(skip_on()),
    );
    if crate::watch::prof_refresh() {
        let np: [f64; 9] = std::array::from_fn(|i| NOTES_PROF[i].swap(0, Ordering::Relaxed) as f64 / frames);
        let echo_same = crate::shadow::ECHO[0].swap(0, Ordering::Relaxed) as f64 / (1 << 20) as f64 / frames;
        let echo_diff = crate::shadow::ECHO[1].swap(0, Ordering::Relaxed) as f64 / (1 << 20) as f64 / frames;
        let mut buckets: Vec<(u64, f64)> = DIRECT_BUCKETS
            .iter()
            .filter_map(|(k, c)| {
                let key = k.swap(0, Ordering::Relaxed);
                let cnt = c.swap(0, Ordering::Relaxed);
                (key != 0 && cnt != 0).then(|| ((key - 1) << 28, cnt as f64 / frames))
            })
            .collect();
        buckets.sort_by(|a, b| b.1.total_cmp(&a.1));
        let bstr: String = buckets
            .into_iter()
            .take(4)
            .map(|(addr, cnt)| format!("{addr:#x}:{cnt:.0}"))
            .collect::<Vec<_>>()
            .join(",");
        tracing::info!(
            "land_prof/f: open={:.2} beside_j={:.2} copy_l={:.2} direct_j={:.2} remap={:.2} ms | direct(prot={:.0} unprot={:.0} noview={:.0} view_nobeside={:.0} buckets=[{}]) | echo(same={:.1}MB diff={:.1}MB)",
            np[0] / 1e6,
            np[1] / 1e6,
            np[2] / 1e6,
            np[3] / 1e6,
            np[4] / 1e6,
            np[5],
            np[6],
            np[7],
            np[8],
            bstr,
            echo_same,
            echo_diff,
        );
    }
}

/// Cache-line-isolated atomic counter to prevent false sharing between worker
/// threads claiming work items and the pool's mutexes.
#[repr(align(64))]
struct AlignedAtomic(AtomicUsize);

/// Threads kept for landing, and the work they are at.
struct Pool {
    state: Mutex<State>,
    more: Condvar,
    idle: Condvar,
    /// Lock-free mirror of `State::running` so `spin_for` never contends on `state`.
    running_atomic: AtomicUsize,
    /// Lock-free index of the next work item in the current batch.
    next: AlignedAtomic,
    /// One batch at a time.
    turn: Mutex<()>,
    threads: usize,
}

struct State {
    /// What to do with each number below `count`.
    work: Option<Work>,
    count: usize,
    /// Helpers inside a call.
    running: usize,
    panicked: bool,
}

#[derive(Clone, Copy)]
struct Work(*const (dyn Fn(usize) + Sync));

// SAFETY: the closure may be called from any thread (`Sync`), and
// `Pool::each` keeps it alive until no helper is inside a call.
unsafe impl Send for Work {}

impl Pool {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn new(name: &'static str, threads: usize) -> &'static Pool {
        let pool: &'static Pool = Box::leak(Box::new(Pool {
            state: Mutex::new(State { work: None, count: 0, running: 0, panicked: false }),
            more: Condvar::new(),
            idle: Condvar::new(),
            running_atomic: AtomicUsize::new(0),
            next: AlignedAtomic(AtomicUsize::new(0)),
            turn: Mutex::new(()),
            threads,
        }));
        for i in 1..threads {
            // (A helper that is not there is only missed.)
            let _ = std::thread::Builder::new().name(format!("{name}-{i}")).spawn(move || {
                if name == "victory-land" {
                    crate::cores::keep_background_on_fast_cores(name);
                } else {
                    crate::cores::keep_many_on_fast_cores(name);
                }
                pool.help(name == "victory-land")
            });
        }
        pool
    }

    fn help(&self, background: bool) {
        // (The thread that calls `each` waits for this one's share; keeping
        // `victory-land` helpers at `Priority::background()` avoids oversubscribing
        // CCD1 and slowing `victory-list`/`victory-wide`/`victory-heap-sync` (`#236`).)
        let mut priority = if background {
            crate::cores::Priority::background()
        } else {
            crate::cores::Priority::new()
        };
        let mut state = self.state();
        loop {
            let Some(work) = state.work else {
                state = self.more.wait(state).unwrap_or_else(|e| e.into_inner());
                continue;
            };
            let count = state.count;
            if self.next.0.load(Ordering::Relaxed) >= count {
                state = self.more.wait(state).unwrap_or_else(|e| e.into_inner());
                continue;
            }
            state.running += 1;
            self.running_atomic.store(state.running, Ordering::Release);
            drop(state);
            let mut panicked = false;
            loop {
                let i = self.next.0.fetch_add(1, Ordering::Relaxed);
                if i >= count {
                    break;
                }
                let working = crate::timeline::span("a landing's job");
                // SAFETY: counted in `running`, so `each` has not returned.
                let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe { (*work.0)(i) }));
                working.end();
                if ran.is_err() {
                    panicked = true;
                    break;
                }
            }
            priority.keep();
            state = self.state();
            state.running -= 1;
            self.running_atomic.store(state.running, Ordering::Release);
            state.panicked |= panicked;
            if state.running == 0 && state.work.is_none() {
                self.idle.notify_all();
            }
        }
    }

    /// Calls `f` with every number below `count`, on the pool's threads and
    /// this one, and returns when every call has.
    fn each(&self, count: usize, f: &(dyn Fn(usize) + Sync)) {
        if count < 2 || self.threads < 2 {
            (0..count).for_each(f);
            return;
        }
        let _spread = crate::timeline::span("landing: spread over threads");
        let _turn = self.turn.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: the lifetime is left out only until this call returns, and
        // it does not before no helper is inside `f` and none can enter.
        let work = Work(unsafe { std::mem::transmute::<*const (dyn Fn(usize) + Sync + '_), *const (dyn Fn(usize) + Sync + 'static)>(f) });
        let mut state = self.state();
        self.next.0.store(0, Ordering::Release);
        (state.work, state.count, state.panicked) = (Some(work), count, false);
        drop(state);
        if count > self.threads {
            self.more.notify_all();
        } else {
            (1..count).for_each(|_| self.more.notify_one());
        }
        let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            loop {
                let i = self.next.0.fetch_add(1, Ordering::Relaxed);
                if i >= count {
                    break;
                }
                f(i);
            }
        }));
        // (After a panic here: nothing more is begun.)
        self.next.0.store(count, Ordering::Relaxed);
        let mut state = self.state();
        state.work = None;
        // Awake a little while for the helpers' last calls, if that is asked
        // for (`crate::shadow::wait_spin`): no helper can begin another now,
        // so `running` only falls; the wait below is the one that counts.
        let most = crate::shadow::wait_spin();
        if most > 0 && state.running > 0 {
            drop(state);
            crate::shadow::spin_for(most, || self.running_atomic.load(Ordering::Acquire) == 0);
            state = self.state();
        }
        while state.running > 0 {
            state = self.idle.wait(state).unwrap_or_else(|e| e.into_inner());
        }
        let panicked = state.panicked;
        drop(state);
        if let Err(panic) = ran {
            std::panic::resume_unwind(panic);
        }
        assert!(!panicked, "a job of landing panicked");
    }
}

/// [`Pool::each`] on the threads kept for landing.
pub(crate) fn each(count: usize, f: &(dyn Fn(usize) + Sync)) {
    static POOL: OnceLock<&'static Pool> = OnceLock::new();
    POOL.get_or_init(|| Pool::new("victory-land", threads())).each(count, f);
}

/// [`Pool::each`] on threads kept for the title's bytes under flights' writes
/// (`VICTORY_UNDER_THREADS`, 6 with this one).
pub(crate) fn each_under(count: usize, f: &(dyn Fn(usize) + Sync)) {
    static POOL: OnceLock<&'static Pool> = OnceLock::new();
    POOL.get_or_init(|| {
        let threads = std::env::var("VICTORY_UNDER_THREADS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(6usize);
        Pool::new("victory-under", threads.clamp(1, 16))
    })
    .each(count, f);
}

/// Calls `f` with every number below `count`, on this thread and on threads
/// kept for making descriptors (`VICTORY_VIEW_THREADS`, 4 with this one, 6 for records; 1:
/// on this one alone). Those for `records`, the heaps' records copied as
/// bytes, are others than those for the views picked by index: submissions
/// wait for the first, lists for the second, and each kept the other waiting.
pub(crate) fn each_view(records: bool, count: usize, f: &(dyn Fn(usize) + Sync)) {
    static POOLS: [OnceLock<&'static Pool>; 2] = [const { OnceLock::new() }; 2];
    POOLS[usize::from(records)]
        .get_or_init(|| {
            let threads = std::env::var("VICTORY_VIEW_THREADS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(if records { 6usize } else { 4 });
            Pool::new(if records { "victory-records" } else { "victory-views" }, threads.clamp(1, 16))
        })
        .each(count, f);
}

/// A piece to land: the copy's number, the title address, its bytes.
pub(crate) type Piece = (u64, usize, usize);

/// `pieces` in the order they are landed: by the 64 KiB block of title
/// memory they lie in, those in one block in the order given (each is
/// within one block). Where one copy alone has pieces in a block, those
/// that overlap or touch are one piece: a landing's flights declare parts
/// of the same memory, and what overlapped came down and was merged twice.
/// Each with the number of the piece given that it begins with.
pub(crate) fn ordered(pieces: &[Piece]) -> Vec<(usize, usize, usize)> {
    let mut order: Vec<usize> = (0..pieces.len()).collect();
    order.sort_by_key(|&i| pieces[i].1 / BLOCK);
    let mut out: Vec<(usize, usize, usize)> = Vec::with_capacity(order.len());
    for group in order.chunk_by_mut(|&a, &b| pieces[a].1 / BLOCK == pieces[b].1 / BLOCK) {
        let alone = group.len() > 1 && group.iter().all(|&i| pieces[i].0 == pieces[group[0]].0);
        if !alone {
            out.extend(group.iter().map(|&i| (i, pieces[i].1, pieces[i].2)));
            continue;
        }
        group.sort_unstable_by_key(|&i| (pieces[i].1, i));
        let begun = out.len();
        for &i in group.iter() {
            let (_, at, len) = pieces[i];
            match out[begun..].last_mut() {
                Some(last) if at <= last.1 + last.2 => {
                    let end = (last.1 + last.2).max(at + len);
                    count(stat::TWICE, (last.2 + len - (end - last.1)) as u64);
                    last.2 = end - last.1;
                }
                _ => out.push((i, at, len)),
            }
        }
    }
    out
}

/// Adaptive per-job byte target so typical `~1.3 MB` landings split into
/// enough 64 KiB block jobs to balance all landing threads (`2x threads`)
/// without creating 2x tail stragglers, while huge landings still cap at [`JOB`].
#[inline]
pub(crate) fn job_target_bytes(total_bytes: usize, worker_threads: usize) -> usize {
    let want = worker_threads.saturating_mul(2).max(1);
    (total_bytes / want).clamp(BLOCK, JOB)
}

/// Pieces (title address, bytes; in [`ordered`]'s order) as jobs: runs of
/// about [`job_target_bytes`] bytes that end where a block ends.
pub(crate) fn jobs(pieces: &[(usize, usize)]) -> Vec<std::ops::Range<usize>> {
    let total: usize = pieces.iter().map(|&(_, len)| len).sum();
    jobs_with_target(pieces, job_target_bytes(total, threads()))
}

pub(crate) fn jobs_with_target(pieces: &[(usize, usize)], target: usize) -> Vec<std::ops::Range<usize>> {
    let mut out: Vec<std::ops::Range<usize>> = Vec::new();
    let (mut from, mut bytes) = (0, 0);
    for (i, &(at, len)) in pieces.iter().enumerate() {
        let new_block = i == 0 || pieces[i - 1].0 / BLOCK != at / BLOCK;
        if bytes >= target && new_block {
            out.push(from..i);
            (from, bytes) = (i, 0);
        }
        bytes += len;
    }
    if from < pieces.len() {
        out.push(from..pieces.len());
    }
    out
}

/// What earlier fetches brought, for as long as a flight they ran behind
/// has not landed: per fetch, the value the host's fence had been given
/// behind the last flight sent before it, and by copy (its number) and
/// piece the offsets it brought.
///
/// A fetch on the drawing queue runs behind everything sent before it, so
/// it brings what those flights' shaders wrote too, and the merge of it put
/// that into title memory. Their own landings flag the same pieces and
/// fetched them again, to find every byte merged. A piece that a fetch held
/// whole, behind the flight that flags it, has nothing more of that flight.
/// (Bytes left out of that merge, the title's that went up behind the
/// fetch, went up behind that flight too, and stand over what it wrote.)
type HadMap = std::collections::HashMap<
    (u64, usize),
    (usize, usize),
    std::hash::BuildHasherDefault<crate::host::AddressHash>,
>;

#[derive(Default)]
pub(crate) struct Had(Vec<(u64, HadMap)>);

impl Had {
    /// Flights from the one behind which `fence` is signalled on are landed
    /// next: what is of no use to them is dropped.
    pub(crate) fn landing(&mut self, fence: u64) {
        self.0.retain(|had| had.0 >= fence);
    }

    /// A fetch that ran behind every flight up to `fence` brought (copy,
    /// title address, bytes) `pieces`. They are merged before the next ask.
    pub(crate) fn fetched(&mut self, fence: u64, pieces: impl Iterator<Item = Piece>) {
        let mut all = HadMap::with_capacity_and_hasher(pieces.size_hint().0, Default::default());
        for (copy, at, len) in pieces {
            // (Two parts of a block that do not touch: the longer one.)
            let had = all.entry((copy, at / BLOCK)).or_insert((at, at + len));
            if len > had.1 - had.0 {
                *had = (at, at + len);
            }
        }
        self.0.push((fence, all));
    }

    /// Whether a fetch behind the flight of `fence` brought all of the
    /// piece.
    pub(crate) fn holds(&self, fence: u64, (copy, at, len): Piece) -> bool {
        self.0.iter().any(|(behind, all)| {
            *behind >= fence && all.get(&(copy, at / BLOCK)).is_some_and(|had| had.0 <= at && at + len <= had.1)
        })
    }
}

/// Whether a piece is put through a view of ours while the runtime changes
/// a mapping too (`VICTORY_LAND_ANYTIME=0`: through the title's address, as
/// before).
///
/// While the world streams a change is under way nearly all the time (pages
/// are mapped in groups, eight threads side by side: 28 of 1,620 pieces a
/// frame went through a view of ours in run textures-4, 630 in run n03). Put
/// through the title's address a piece opens the guards of its blocks, 5,000
/// changes of protection a frame, which wait for the address-space lock the
/// mapping wants as well, and every refresh guards them again: the frame went
/// from 105 to 140 ms. The record names a run of a section only while it is
/// mapped there (it is taken out before a view goes and put in when one is
/// there), so the change is one of other memory, or one the title makes of
/// memory its shaders are writing at that moment, which it may not (its
/// fences are signalled after the landing).
/// Per-job/landing batched counters accumulated in [`Notes`] and flushed once
/// to [`STATS`] and `crate::shadow::PUT` instead of executing 10+ cross-core
/// `lock xadd` instructions per piece across 4 worker threads.
#[derive(Default)]
struct NotesStats {
    pieces: u64,
    beside: u64,
    direct: u64,
    new_pieces: u64,
    pages: u64,
    new_pages: u64,
    new_blocks: u64,
    dwords: u64,
    missing: u64,
    put_pieces: u64,
    put_bytes: u64,
    open_us: u64,
}

impl NotesStats {
    fn add_from(&mut self, other: &mut Self) {
        self.pieces += other.pieces;
        self.beside += other.beside;
        self.direct += other.direct;
        self.new_pieces += other.new_pieces;
        self.pages += other.pages;
        self.new_pages += other.new_pages;
        self.new_blocks += other.new_blocks;
        self.dwords += other.dwords;
        self.missing += other.missing;
        self.put_pieces += other.put_pieces;
        self.put_bytes += other.put_bytes;
        self.open_us += other.open_us;
        *other = Self::default();
    }

    fn flush(&mut self) {
        if self.pieces == 0 && self.pages == 0 && self.open_us == 0 {
            return;
        }
        if self.pieces > 0 {
            count(stat::PIECES, self.pieces);
        }
        if self.beside > 0 {
            count(stat::BESIDE, self.beside);
        }
        if self.direct > 0 {
            count(stat::DIRECT, self.direct);
        }
        if self.new_pieces > 0 {
            count(stat::NEW_PIECES, self.new_pieces);
        }
        if self.pages > 0 {
            count(stat::PAGES, self.pages);
        }
        if self.new_pages > 0 {
            count(stat::NEW_PAGES, self.new_pages);
        }
        if self.new_blocks > 0 {
            count(stat::NEW_BLOCKS, self.new_blocks);
        }
        if self.dwords > 0 {
            count(stat::DWORDS, self.dwords);
        }
        if self.missing > 0 {
            count(stat::MISSING, self.missing);
        }
        if self.open_us > 0 {
            count(stat::NOTES, self.open_us);
        }
        if self.put_pieces > 0 {
            crate::shadow::PUT[0].fetch_add(self.put_pieces, Ordering::Relaxed);
        }
        if self.put_bytes > 0 {
            crate::shadow::PUT[2].fetch_add(self.put_bytes, Ordering::Relaxed);
        }
        *self = Self::default();
    }
}

/// What a job wrote into title memory, to be noted ([`Notes::flush`]).
#[derive(Default)]
pub(crate) struct Notes {
    /// Pages of 4 KiB written beside the guards, by number.
    pages: Vec<usize>,
    /// Per beside piece, from the first such page to the last: address, bytes.
    spans: Vec<(usize, usize)>,
    /// Per piece put beside the guards, all of it: its 64 KiB block and the
    /// copy it was landed through (which the job holds until the flush).
    landed: Vec<(usize, *const crate::shadow::Shadow)>,
    /// Pages of 4 KiB written directly through the title's own address, by number.
    direct_pages: Vec<usize>,
    /// Per direct piece, from the first written page to the last: address, bytes.
    direct_spans: Vec<(usize, usize)>,
    /// Per-piece counters flushed once in `flush` (or on `Drop`).
    stats: NotesStats,
}

// SAFETY: the pointers are used by the job that has the notes, in `flush`.
unsafe impl Send for Notes {}

impl Drop for Notes {
    fn drop(&mut self) {
        self.stats.flush();
    }
}

/// Whether a copy a landing went through is noted as up to date with it
/// (`VICTORY_LAND_TAKEN=0`: it is not, and the next refresh copies the 64
/// KiB again and sends them up to the card, as before).
///
/// What a landing puts into title memory the copy holds already: the card
/// wrote it there, and a copy in the card's memory was given it on the CPU's
/// side by the same merge. But the block counted as written, for that copy
/// as for every other one, so the next refresh copied the whole block, sent
/// it up and had the card hash it again: some 900 blocks a frame landed
/// beside the guards, of the 103 MB a frame that went up (run record-1).
///
/// Why it may be left out ([`crate::shadow::Shadow::landed`]): the copy held
/// title memory's bytes of the block before the landing, if it had taken it
/// after the block's last noted write and no write was to be noted (the
/// block's bit, `crate::watch::block_published`), and the landing put the
/// same bytes into both. Only where one copy alone landed in the block.
/// Since the last frame-rate line: blocks landed in beside the guards, and
/// those of them the copy was noted as up to date with.
static TAKEN: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Sorts `landed` by 64 KiB block and collapses duplicate blocks in-place:
/// a block retains its `*const Shadow` only when every landed entry for that
/// block names the exact same non-null copy; otherwise its pointer becomes null.
fn compact_landed_copies(landed: &mut Vec<(usize, *const crate::shadow::Shadow)>) {
    if landed.len() <= 1 {
        return;
    }
    landed.sort_unstable_by_key(|l| l.0);
    let mut write = 0usize;
    for read in 1..landed.len() {
        let (blk, copy) = landed[read];
        if blk == landed[write].0 {
            if landed[write].1 != copy {
                landed[write].1 = std::ptr::null();
            }
        } else {
            write += 1;
            landed[write] = (blk, copy);
        }
    }
    landed.truncate(write + 1);
}

/// Notifies each shadow copy that uniquely landed a beside-guarded block in
/// O(B log L) instead of O(B * L).
fn note_taken_blocks(
    blocks: &[(usize, u64)],
    landed: &mut Vec<(usize, *const crate::shadow::Shadow)>,
    now: u64,
) {
    if blocks.is_empty() || landed.is_empty() {
        return;
    }
    compact_landed_copies(landed);
    let mut taken = 0u64;
    for &(block, before) in blocks {
        let Ok(idx) = landed.binary_search_by_key(&block, |l| l.0) else {
            continue;
        };
        let copy = landed[idx].1;
        if !copy.is_null() {
            // SAFETY: the job/landing holds its copies until this is done.
            let copy = unsafe { &*copy };
            taken += u64::from(copy.landed(block, before, now));
        }
    }
    if taken > 0 {
        TAKEN[1].fetch_add(taken, Ordering::Relaxed);
    }
}

impl Notes {
    /// Merges another job's recorded writes into `self` so an entire landing
    /// can flush once under a single `JOURNAL` write lock and `REMAPPED` lock.
    pub(crate) fn extend_from(&mut self, mut other: Notes) {
        self.pages.append(&mut other.pages);
        self.spans.append(&mut other.spans);
        self.landed.append(&mut other.landed);
        self.direct_pages.append(&mut other.direct_pages);
        self.direct_spans.append(&mut other.direct_spans);
        self.stats.add_from(&mut other.stats);
    }

    /// At the end of a job or landing: what it wrote (beside the guards or
    /// directly into title memory) is noted in the journal.
    pub(crate) fn flush(&mut self) {
        self.stats.flush();
        if self.pages.is_empty() && self.direct_pages.is_empty() {
            return;
        }
        let prof = crate::watch::prof_refresh();
        let noting = std::time::Instant::now();
        if !self.pages.is_empty() && !self.direct_pages.is_empty() {
            let t0 = prof.then(std::time::Instant::now);
            let (now, blocks) =
                crate::watch::landed_batch(&self.pages, &self.spans, &self.direct_pages, &self.direct_spans);
            if let Some(t) = t0 {
                NOTES_PROF[1].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
            }
            TAKEN[0].fetch_add(blocks.len() as u64, Ordering::Relaxed);
            let t1 = prof.then(std::time::Instant::now);
            note_taken_blocks(&blocks, &mut self.landed, now);
            if let Some(t) = t1 {
                NOTES_PROF[2].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
            }
            self.pages.clear();
            self.spans.clear();
            self.landed.clear();
            self.direct_pages.clear();
            self.direct_spans.clear();
        } else if !self.pages.is_empty() {
            let t0 = prof.then(std::time::Instant::now);
            let (now, blocks) = crate::watch::landed_beside(&self.pages, &self.spans);
            if let Some(t) = t0 {
                NOTES_PROF[1].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
            }
            TAKEN[0].fetch_add(blocks.len() as u64, Ordering::Relaxed);
            let t1 = prof.then(std::time::Instant::now);
            note_taken_blocks(&blocks, &mut self.landed, now);
            if let Some(t) = t1 {
                NOTES_PROF[2].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
            }
            self.pages.clear();
            self.spans.clear();
            self.landed.clear();
        } else if !self.direct_pages.is_empty() {
            let t0 = prof.then(std::time::Instant::now);
            crate::watch::landed_direct(&self.direct_pages, &self.direct_spans);
            if let Some(t) = t0 {
                NOTES_PROF[3].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
            }
            let t1 = prof.then(std::time::Instant::now);
            crate::descriptor::host::remapped_ranges(self.direct_spans.iter().copied());
            if let Some(t) = t1 {
                NOTES_PROF[4].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
            }
            self.direct_pages.clear();
            self.direct_spans.clear();
        }
        spent(stat::NOTES, noting);
    }
}

/// Lands one piece: `parts` (offsets from and to) of the bytes at `now`,
/// which the card wrote, go into title memory from `title` on and into
/// `held` ([`crate::safecopy::merge`] says how, and what `take` is). The
/// piece lies in one 64 KiB block of title memory. Returns the bytes put.
///
/// # Safety
/// `now` and `held` are ours from 0 to the last part's end, and nothing but
/// the card writes `now` there, nothing but this call `held`.
pub(crate) unsafe fn piece(
    title: usize,
    now: *const u8,
    held: *mut u8,
    parts: &[(usize, usize)],
    take: bool,
    notes: &mut Notes,
    copy: *const crate::shadow::Shadow,
) -> u64 {
    // SAFETY: the caller's.
    unsafe { piece_at(title, now, held, parts, take, notes, true, copy) }
}

/// [`piece`], and whether a view of ours is looked for.
///
/// # Safety
/// [`piece`]'s.
#[allow(clippy::too_many_arguments)]
unsafe fn piece_at(
    title: usize,
    now: *const u8,
    held: *mut u8,
    parts: &[(usize, usize)],
    take: bool,
    notes: &mut Notes,
    beside: bool,
    copy: *const crate::shadow::Shadow,
) -> u64 {
    let Some(end) = parts.last().map(|p| p.1) else {
        return 0;
    };
    // From here until the piece is put the runtime changes no mapping in
    // `[title, title + end)`: our view's address stays where the title sees
    // `title`. Never use `inplace::beside` without holding `reading` (if a
    // remap of this range is in flight, fall back to the title VA where VEH
    // guards against unmapped pages).
    let reading = beside.then(|| crate::watch::title_memory_reading_of_now(title, end)).flatten();
    let beside = if reading.is_some() { crate::inplace::beside(title, end) } else { None };
    notes.stats.pieces += 1;
    if beside.is_some() {
        notes.stats.beside += 1;
    } else {
        notes.stats.direct += 1;
    }
    // The pages that differ, before any is written: none, and the guard
    // stays; else it is opened once for the piece.
    let mut differing = [true; BLOCK / PAGE + 1];
    let base = title / PAGE;
    if beside.is_none() {
        drop(reading);
        // Fast path: when no 64 KiB block in `[title, title + end)` is guarded
        // (two lock-free bitset loads), `open_landing` is a no-op — skip the
        // `safecopy::differ` pre-pass and merge in a single pass. Any rare race
        // with a concurrent guard is still handled transparently by `watch::on_write`.
        if crate::watch::guards_any(title, end) {
            differing.fill(false);
            let mut scanned_pages = 0u64;
            for_pages(title, parts, |from, n| {
                scanned_pages += 1;
                // SAFETY: the caller's.
                if unsafe { crate::safecopy::differ(now.add(from), held.add(from), n) } {
                    differing[(title + from) / PAGE - base] = true;
                }
            });
            let Some(first) = differing.iter().position(|&d| d) else {
                notes.stats.pages += scanned_pages;
                return 0;
            };
            let last = differing.iter().rposition(|&d| d).unwrap_or(first);
            let (from, to) = (((base + first) * PAGE).max(title), ((base + last + 1) * PAGE).min(title + end));
            let prof = crate::watch::prof_refresh();
            if prof {
                record_direct_bucket(title);
                NOTES_PROF[5].fetch_add(1, Ordering::Relaxed);
                let is_view = crate::inplace::shown_bytes(title, end).is_some();
                NOTES_PROF[if is_view { 8 } else { 7 }].fetch_add(1, Ordering::Relaxed);
            }
            let opening = std::time::Instant::now();
            crate::watch::open_landing(from, to - from);
            let open_ns = opening.elapsed().as_nanos() as u64;
            if prof {
                NOTES_PROF[0].fetch_add(open_ns, Ordering::Relaxed);
            }
            notes.stats.open_us += open_ns / 1000;
        } else if crate::watch::prof_refresh() {
            record_direct_bucket(title);
            NOTES_PROF[6].fetch_add(1, Ordering::Relaxed);
            let is_view = crate::inplace::shown_bytes(title, end).is_some();
            NOTES_PROF[if is_view { 8 } else { 7 }].fetch_add(1, Ordering::Relaxed);
        }
    }
    let into = beside.unwrap_or(title);
    let since = crate::watch::changes();
    let (mut pages, mut new_pages, mut blocks, mut put_bytes, mut missing) = (0, 0u64, 0, 0, 0);
    let mut span: Option<(usize, usize)> = None;
    for_pages(title, parts, |from, n| {
        pages += 1;
        if !differing[(title + from) / PAGE - base] {
            return;
        }
        // SAFETY: the caller's; title memory, by an address that shows it
        // (`beside`) or the title's own.
        let merge = |take| unsafe { crate::safecopy::merge(into.wrapping_add(from) as *mut u8, now.add(from), held.add(from), n, take) };
        let mut done = merge(take && beside.is_some());
        if !done.there && beside.is_none() {
            // Away only while the runtime changes a mapping beside it: the
            // rest of it when that is done. What is still not there then is
            // taken as the caller says.
            let mut put = done.bytes;
            let again = crate::watch::again_after_change(since, || {
                done = merge(false);
                put += done.bytes;
                done.there
            });
            if !again && take {
                done = merge(true);
                put += done.bytes;
            }
            done.bytes = put;
            // (What was new to the first try was new.)
            done.new = done.new.max(1);
        }
        blocks += done.new;
        put_bytes += done.bytes;
        missing += u64::from(!done.there);
        if done.new > 0 {
            new_pages += 1;
            let page = (title + from) / PAGE;
            if beside.is_some() {
                // (Two parts in one page.)
                if notes.pages.last() != Some(&page) {
                    notes.pages.push(page);
                }
                let s = span.get_or_insert((title + from, title + from + n));
                s.1 = title + from + n;
            } else {
                if notes.direct_pages.last() != Some(&page) {
                    notes.direct_pages.push(page);
                }
                let s = span.get_or_insert((title + from, title + from + n));
                s.1 = title + from + n;
            }
        }
    });
    if let Some((from, to)) = span {
        if beside.is_some() {
            notes.spans.push((from, to - from));
            // Not through a copy that is not to be noted, if that is asked: the
            // block then has two.
            let through = if missing == 0 { copy } else { std::ptr::null() };
            notes.landed.push((title / BLOCK, through));
        } else {
            notes.direct_spans.push((from, to - from));
        }
    }
    notes.stats.new_pieces += u64::from(new_pages > 0);
    notes.stats.pages += pages;
    notes.stats.new_pages += new_pages;
    notes.stats.new_blocks += blocks;
    notes.stats.dwords += put_bytes.div_ceil(4);
    notes.stats.missing += missing;
    notes.stats.put_pieces += u64::from(put_bytes > 0);
    notes.stats.put_bytes += put_bytes;
    put_bytes
}

/// `parts` of a piece that begins at `title`, cut where 4 KiB pages of title
/// memory end: offset and bytes.
fn for_pages(title: usize, parts: &[(usize, usize)], mut f: impl FnMut(usize, usize)) {
    for &(from, to) in parts {
        let mut at = from;
        while at < to {
            let n = (PAGE - (title + at) % PAGE).min(to - at);
            f(at, n);
            at += n;
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/land.rs"]
mod tests;
