//! Work for a list that a thread of ours does while the title records on:
//! the pass over the heap's buffer views (`crate::draw`), which took 12 to 17
//! ms of one recording thread at the frame's first list that needs it, with
//! the submission of that list, and of those behind it, waiting.
//! `VICTORY_HEAP_PASS_ASIDE=0`: done where it is needed, as before.
//!
//! What it finds are refreshes of host copies, which are steps of the list
//! for its submission, and what it makes are descriptors, which the card
//! reads when the list runs: both are there when the list is closed
//! (`HostList::close` waits, or `Host::submit` with
//! `VICTORY_COMING_AT_SUBMIT=1`), and the refreshes stand at the place in the
//! list's steps where the pass was begun.

use super::*;

/// A host copy, and the title memory of it (from, to).
pub(crate) type Refresh = (std::sync::Arc<crate::shadow::Shadow>, u64, u64);

/// Pre-aggregated bindless heap refresh bundle produced on `victory-aside` and
/// shared via `Arc` so `HostList::take_coming()` attaches all ~10,700 bindless
/// refreshes in O(1) without splicing `Deferred::copies`, cloning `Arc<Shadow>`s,
/// or rebuilding `DeferredSummary` on `victory-submit`.
pub(crate) struct ComingBundle {
    /// Unique `(shadow, from, to, flags)` entries (`flags`: bit 2 = noncarded,
    /// bit 3 = `asked_ahead`, bit 4 = `is_guarded`).
    pub(crate) spans: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize, u8)>,
    /// Pre-filtered `(from, to)` spans of `asked_ahead()` shadows for `ask_first`.
    pub(crate) ask_ranges: Vec<(usize, usize)>,
    /// Shadows whose watched state was still `UNKNOWN` (`(flags & 24) == 0`)
    /// when the bundle was built, so `ask_first` can include any that became
    /// `asked_ahead()` before `Host::submit` without falling back to `ask_more`.
    pub(crate) unknown_ask_spans: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)>,
    /// Precomputed `(min_from, max_to)` bounds across `spans` (`W5-A2`).
    pub(crate) spans_bounds: (usize, usize),
    /// Precomputed 4096-bit non-carded Bloom words matching `NoncardedBloom` (`W5-A2`).
    pub(crate) noncarded_bloom: [u64; 64],
    /// Precomputed `(key, span_idx)` entries for non-carded spans (`W5-A2`).
    pub(crate) noncarded_indices: Vec<(usize, u32)>,
    /// True when every entry in `spans` has a distinct `Arc::as_ptr(shadow)` key,
    /// enabling the zero-`SpansL1`-thrash bulk-load fast path in `Batch::copy_spans`.
    pub(crate) unique_keys: bool,
}

impl Default for ComingBundle {
    fn default() -> Self {
        Self {
            spans: Vec::new(),
            ask_ranges: Vec::new(),
            unknown_ask_spans: Vec::new(),
            spans_bounds: (usize::MAX, 0),
            noncarded_bloom: [0u64; 64],
            noncarded_indices: Vec::new(),
            unique_keys: true,
        }
    }
}

impl ComingBundle {
    pub(crate) fn from_refreshes(refreshes: Vec<Refresh>) -> std::sync::Arc<Self> {
        let mut spans = Vec::with_capacity(refreshes.len());
        let mut ask_ranges = Vec::with_capacity(refreshes.len());
        let mut unknown_ask_spans = Vec::new();
        let mut spans_min = usize::MAX;
        let mut spans_max = 0usize;
        let mut noncarded_bloom = [0u64; 64];
        let mut noncarded_indices = Vec::new();
        let mut seen_keys: std::collections::HashSet<usize, std::hash::BuildHasherDefault<AddressHash>> =
            std::collections::HashSet::with_capacity_and_hasher(refreshes.len(), Default::default());
        let mut unique_keys = true;
        for (shadow, from_u64, to_u64) in refreshes {
            let (from, to) = (from_u64 as usize, to_u64 as usize);
            if from >= to {
                continue;
            }
            let key = std::sync::Arc::as_ptr(&shadow) as usize;
            if unique_keys && !seen_keys.insert(key) {
                unique_keys = false;
            }
            let idx = spans.len() as u32;
            let mut f = 0u8;
            if !shadow.carded() && !shadow.in_place() {
                f |= 4;
                noncarded_indices.push((key, idx));
                let (w, bit) = super::refresh::noncarded_bloom_word_bit(key);
                noncarded_bloom[w] |= bit;
            }
            if shadow.asked_ahead() {
                f |= 8;
                ask_ranges.push((from, to));
            } else if shadow.is_guarded() {
                f |= 16;
            } else {
                unknown_ask_spans.push((shadow.clone(), from, to));
            }
            spans_min = spans_min.min(from);
            spans_max = spans_max.max(to);
            spans.push((shadow, from, to, f));
        }
        if ask_ranges.len() > 1 {
            ask_ranges.sort_unstable();
            let mut out = 0usize;
            for i in 1..ask_ranges.len() {
                let (lo, hi) = ask_ranges[i];
                if lo <= ask_ranges[out].1 {
                    ask_ranges[out].1 = ask_ranges[out].1.max(hi);
                } else {
                    out += 1;
                    ask_ranges[out] = (lo, hi);
                }
            }
            ask_ranges.truncate(out + 1);
        }
        std::sync::Arc::new(Self {
            spans,
            ask_ranges,
            unknown_ask_spans,
            spans_bounds: (spans_min, spans_max),
            noncarded_bloom,
            noncarded_indices,
            unique_keys,
        })
    }
}

/// What is being found, until it is.
pub(crate) struct Coming(Mutex<Option<std::sync::Arc<ComingBundle>>>, std::sync::Condvar);

/// Since the last frame line: microseconds lists waited at their close (or submission).
pub(crate) static WAITED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

impl Coming {
    /// What was found.
    pub(crate) fn wait(&self) -> std::sync::Arc<ComingBundle> {
        let began = std::time::Instant::now();
        let _waiting = crate::timeline::span("a list waits for the heap's views");
        let mut found = self.0.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(found) = found.take() {
                WAITED.fetch_add(began.elapsed().as_micros() as u64, Ordering::Relaxed);
                return found;
            }
            found = self.1.wait(found).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn found(&self, what: std::sync::Arc<ComingBundle>) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(what);
        self.1.notify_all();
    }
}

type Job = Box<dyn FnOnce() + Send>;

/// `work` begins on the thread for it, one after another; here and now if
/// there is no such thread.
pub(crate) fn begin(work: impl FnOnce() -> std::sync::Arc<ComingBundle> + Send + 'static) -> std::sync::Arc<Coming> {
    static THREAD: OnceLock<Option<Mutex<std::sync::mpsc::Sender<Job>>>> = OnceLock::new();
    let coming = std::sync::Arc::new(Coming(Mutex::new(None), std::sync::Condvar::new()));
    let told = coming.clone();
    let job: Job = Box::new(move || {
        // (However it ends, the list that waits goes on.)
        let _aside = crate::timeline::span("beside: the heap's views");
        let found = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work))
            .unwrap_or_else(|_| std::sync::Arc::new(ComingBundle::default()));
        told.found(found);
        // Run periodic placeholder-hole probing AFTER waking `victory-submit`
        // so `VirtualQuery` never sits on `take_coming()`'s critical path.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(crate::watch::look_at_holes));
    });
    let thread = THREAD.get_or_init(|| {
        let (send, jobs) = std::sync::mpsc::channel::<Job>();
        std::thread::Builder::new()
            .name("victory-aside".into())
            .spawn(move || {
                let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    use windows_sys::Win32::System::Threading::{
                        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
                    };
                    crate::cores::keep_on_fast_cores("victory-aside");
                    // SAFETY: this thread's own priority; `victory-submit` blocks on
                    // `take_coming()`, so `victory-aside` must preempt list workers.
                    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL) };
                    // (The submitting thread waits for its pass at the lists' close.)
                    let mut priority = crate::cores::Priority::new();
                    jobs.into_iter().for_each(|job| {
                        priority.keep();
                        job()
                    });
                }));
                if ended.is_err() {
                    fail(format_args!("the aside helper thread panicked (victory-aside)"));
                }
            })
            .ok()
            .map(|_| Mutex::new(send))
    });
    match thread {
        Some(send) => {
            if let Err(job) = send.lock().unwrap_or_else(|e| e.into_inner()).send(job) {
                (job.0)();
            }
        }
        None => job(),
    }
    coming
}

#[cfg(test)]
#[path = "../../tests/unit/host/aside.rs"]
mod tests;
