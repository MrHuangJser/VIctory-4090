//! What the driver's shader compiler takes while the title loads, and the
//! number of compiles allowed at once, which follows from it.
//!
//! It sits on the make path (`pipeline::make`, `pipeline::library`) and reads
//! the pressure state of `crate::residency`.
//!
//! The driver compiles inside our process, on the pipeline workers' threads,
//! and a large program takes gigabytes. With a dozen workers compiling
//! together the NVIDIA compiler once found no memory and ended the process
//! (`ptxas fatal: Memory allocation failure`). A compile in a driver library
//! cannot be caught, so it must not *start* unless the memory is there: it
//! starts only when the commit the PC can still promise, less what the
//! compiles already running are expected to take, stays above the commit
//! floor (`crate::memguard`, 4096 MB, the hard limit).
//!
//! The expected cost of a compile is learned. Each compile is measured by the
//! process's private bytes (sampled four times a second while any compile
//! runs, so the peak is seen, not the figure after the compiler has freed its
//! scratch memory) from its start to its end, shared among the compiles that
//! overlapped it. Until a few are measured the guess is 1 GB. The floor of
//! free physical memory (1024 MB) is soft: under it compiles go one at a
//! time and none is refused for that; at least one always runs, so loading
//! progresses. The residency state is read the same way at one point: an
//! allocation that just failed with out-of-memory
//! ([`crate::residency::upload_refused`]) lets no second compile start for
//! its half second.
//!
//! A compile that is not let start is put off, not refused for good: a
//! pipeline worker waits for the ones running (up to 10 s), any other thread
//! at most a second, then the pipeline is made again a second later
//! (`pipeline::make`, `RETRY_AFTER_MS`), and is never recorded as refused.
//!
//! `VICTORY_COMPILE_MEMORY=0` leaves the admission out (compiles are still
//! measured and logged).
//!
//! shortcut: the private bytes of the process are the process's, not the
//! compile's: what a thread allocates for the title while a compile runs is
//! counted in it. That errs towards a dearer compile, the safe side.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, Once, OnceLock};
use std::time::{Duration, Instant};

use crate::memguard::{Figures, Floors, Verdict};

const MB: u64 = 1 << 20;

/// What a compile is expected to take before any is measured.
pub(crate) const FIRST_GUESS: u64 = 1 << 30;
/// The learned figure stays between these.
const LEAST: u64 = 256 * MB;
const MOST: u64 = 6 << 30;
/// Compiles measured before the guess gives way to the measured figure.
const TRUSTED_AFTER: u64 = 4;
/// How often the process's memory is looked at (milliseconds).
const SAMPLE_MS: u64 = 250;
/// The log line comes this often while compiles run or have started.
const LINE_MS: u64 = 5_000;
/// How long a pipeline worker waits to be let start before the compile is
/// put off (the pipeline is made again a second later); any other thread (a
/// draw that cannot wait) waits less.
const WAIT_WORKER: Duration = Duration::from_secs(10);
const WAIT_OTHER: Duration = Duration::from_millis(1000);

/// Logs the compile-memory admission policy once.
fn announce() {
    static SAID: std::sync::Once = std::sync::Once::new();
    SAID.call_once(|| {
        tracing::info!(
            "compile memory: a driver compile starts only while the PC's commit, less what the compiles running are expected to take (first guess {} MB each, then learned), stays over the commit floor; under the soft floor of free memory they go one at a time",
            FIRST_GUESS >> 20
        );
    });
}

/// What compiles are expected to take, from what they took.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Estimator {
    samples: u64,
    /// Running average of the measured figures.
    mean: f64,
    /// The biggest lately: it falls by a twentieth with each new sample.
    peak: f64,
}

impl Estimator {
    pub(crate) fn record(&mut self, bytes: u64) {
        let b = bytes as f64;
        self.samples += 1;
        self.mean = if self.samples == 1 { b } else { self.mean * 0.8 + b * 0.2 };
        self.peak = (self.peak * 0.95).max(b);
    }

    /// Bytes one compile is expected to take.
    pub(crate) fn expected(&self) -> u64 {
        if self.samples < TRUSTED_AFTER {
            // Not trusted yet: the guess, or a bigger one already seen.
            return FIRST_GUESS.max(self.peak as u64).min(MOST);
        }
        ((self.mean * 1.5).max(self.peak * 0.5) as u64).clamp(LEAST, MOST)
    }
}

/// Whether one more compile may start. `running` compiles are in progress,
/// each expected to take `expected` bytes that the system's free figures may
/// not show yet: they are taken off before the floors are applied. With none
/// running only the floors are asked, so a compile always goes ahead where
/// the PC itself has room. `just_failed`: an allocation failed a moment ago
/// (`residency::upload_refused`): while others run, wait.
pub(crate) fn admit(figures: Option<Figures>, floors: Floors, running: usize, expected: u64, just_failed: bool) -> Verdict {
    let verdict = crate::memguard::decide((running as u64).saturating_mul(expected), figures, floors);
    if verdict == Verdict::Allow && just_failed && running > 0 { Verdict::Throttle } else { verdict }
}

/// One compile in progress.
struct Running {
    id: u64,
    name: String,
    private_at_start: u64,
    peak_private: u64,
    /// The most compiles that ran with this one (itself included).
    overlap: u64,
}

#[derive(Default)]
struct State {
    running: Vec<Running>,
    next_id: u64,
    estimator: Estimator,
    started: u64,
    finished: u64,
    most_at_once: u64,
    /// Compiles that had to wait to be let start, and for how long.
    waited: u64,
    waited_ms: u64,
    /// Compiles put off after waiting (made again later by `pipeline::make`).
    deferred: u64,
    /// The biggest compiles measured: (bytes, program name).
    biggest: Vec<(u64, String)>,
    started_since_line: u64,
}

impl State {
    /// Admits a compile if the rule says so; the figures are the system's now.
    /// Returns the verdict and, if admitted, the compile's id.
    fn try_start(
        &mut self,
        name: &str,
        figures: Option<Figures>,
        floors: Floors,
        private: u64,
        gated: bool,
        just_failed: bool,
    ) -> (Verdict, u64) {
        let mut verdict = if gated {
            admit(figures, floors, self.running.len(), self.estimator.expected(), just_failed)
        } else {
            Verdict::Allow
        };
        // Short of free physical memory (a soft floor): compiles go one at a
        // time, never refused for that alone.
        if verdict == Verdict::Throttle && self.running.is_empty() {
            verdict = Verdict::Allow;
        }
        let id = self.next_id;
        if verdict == Verdict::Allow {
            self.next_id += 1;
            self.started += 1;
            self.started_since_line += 1;
            self.running.push(Running { id, name: name.to_owned(), private_at_start: private, peak_private: private, overlap: 1 });
            let n = self.running.len() as u64;
            self.most_at_once = self.most_at_once.max(n);
            for r in &mut self.running {
                r.overlap = r.overlap.max(n);
            }
        }
        (verdict, id)
    }

    /// A compile ended: what it took is measured and learned. Returns it.
    fn finish(&mut self, id: u64, private_now: u64) -> Option<u64> {
        let at = self.running.iter().position(|r| r.id == id)?;
        let r = self.running.swap_remove(at);
        self.finished += 1;
        let peak = r.peak_private.max(private_now);
        let took = peak.saturating_sub(r.private_at_start) / r.overlap.max(1);
        self.estimator.record(took);
        self.biggest.push((took, r.name));
        self.biggest.sort_by_key(|b| std::cmp::Reverse(b.0));
        self.biggest.truncate(3);
        Some(took)
    }

    fn sample(&mut self, private: u64) {
        for r in &mut self.running {
            r.peak_private = r.peak_private.max(private);
        }
    }
}

struct Gate {
    state: Mutex<State>,
    changed: Condvar,
}

fn gate() -> &'static Gate {
    static GATE: OnceLock<Gate> = OnceLock::new();
    static SAMPLER: Once = Once::new();
    let g = GATE.get_or_init(|| Gate { state: Mutex::new(State::default()), changed: Condvar::new() });
    SAMPLER.call_once(|| {
        if let Err(e) = std::thread::Builder::new().name("victory-compile-memory".into()).spawn(sampler) {
            tracing::warn!(error = %e, "no compile memory sampler");
        }
    });
    g
}

/// A compile that may run; dropping it (the compile is over, made or not)
/// measures it and lets a waiting one start.
pub(crate) struct Permit {
    id: u64,
}

impl Drop for Permit {
    fn drop(&mut self) {
        let g = gate();
        let private = process_memory().private;
        g.state.lock().unwrap_or_else(|e| e.into_inner()).finish(self.id, private);
        g.changed.notify_all();
    }
}

/// Asks to start a driver compile of the program `name` (its hash). `None`:
/// not now, for the PC's memory (the maker is told through `crate::memguard`
/// and makes the pipeline again later). `Some`: go ahead, and hold the
/// permit for the compile's length.
pub(crate) fn begin(name: &str) -> Option<Permit> {
    let g = gate();
    let floors = crate::memguard::floors();
    announce();
    let worker = std::thread::current().name().is_some_and(|n| n.starts_with("victory-pipelines-"));
    let patience = if worker { WAIT_WORKER } else { WAIT_OTHER };
    let began = Instant::now();
    let mut waited = false;
    let mut state = g.state.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        let figures = crate::memguard::figures_now();
        let private = process_memory().private;
        let (verdict, id) = state.try_start(name, figures, floors, private, true, crate::residency::upload_refused());
        if verdict == Verdict::Allow {
            if waited {
                state.waited += 1;
                state.waited_ms += began.elapsed().as_millis() as u64;
            }
            return Some(Permit { id });
        }
        // Under the soft floor of free physical memory a compile waits for
        // the ones running (there is one: with none it is let start) and is
        // not put off, if on a pipeline worker. Over the commit floor, with
        // none running there is nothing whose end would free memory: the PC
        // is short of it for other reasons, and the compile is put off.
        // A thread other than the pipeline workers (one the title may be
        // waiting on) does not wait past its patience under the soft floor
        // either: its compile is put off and made again later instead of
        // holding that thread.
        let impatient = !worker && began.elapsed() >= patience;
        if (verdict.refuses() && (state.running.is_empty() || began.elapsed() >= patience)) || impatient {
            if waited {
                state.waited += 1;
                state.waited_ms += began.elapsed().as_millis() as u64;
            }
            state.deferred += 1;
            drop(state);
            crate::memguard::refuse_compile(name, verdict, figures);
            return None;
        }
        waited = true;
        // Woken when a compile ends; looked at again after a short while in
        // any case (other programs on the PC come and go).
        state = g.changed.wait_timeout(state, Duration::from_millis(200)).unwrap_or_else(|e| e.into_inner()).0;
    }
}

/// The process's memory: private bytes (committed, ours alone) and the
/// working set.
#[derive(Clone, Copy, Default)]
pub(crate) struct Process {
    pub(crate) private: u64,
    pub(crate) working: u64,
}

pub(crate) fn process_memory() -> Process {
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut c = PROCESS_MEMORY_COUNTERS_EX { cb: size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32, ..Default::default() };
    // SAFETY: our own process and a sized structure (the extended one starts
    // with the plain one, which the call takes by pointer and size).
    let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), (&raw mut c).cast(), c.cb) } != 0;
    if ok { Process { private: c.PrivateUsage as u64, working: c.WorkingSetSize as u64 } } else { Process::default() }
}

/// Looks at the process's memory while compiles run, and says in the log what
/// the compiles take.
fn sampler() {
    let mut last_line = Instant::now();
    loop {
        std::thread::sleep(Duration::from_millis(SAMPLE_MS));
        let g = gate();
        let private = process_memory().private;
        g.state.lock().unwrap_or_else(|e| e.into_inner()).sample(private);
        if last_line.elapsed() >= Duration::from_millis(LINE_MS) {
            last_line = Instant::now();
            line(g);
        }
    }
}

static LINES: AtomicU64 = AtomicU64::new(0);

fn line(g: &Gate) {
    let p = process_memory();
    let sys = crate::memguard::figures_now();
    let text = {
        let mut s = g.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.running.is_empty() && s.started_since_line == 0 {
            return;
        }
        s.started_since_line = 0;
        let biggest: Vec<String> = s.biggest.iter().map(|(b, n)| format!("{n} {} MB", b >> 20)).collect();
        format!(
            "{} running (most at once {}), {} started, {} finished, {} waited to start ({} ms in all), {} put off after waiting; \
             one is expected to take {} MB (first guess {} MB; learned from {}: the mean {} MB, the biggest lately {} MB); \
             biggest measured: {}",
            s.running.len(),
            s.most_at_once,
            s.started,
            s.finished,
            s.waited,
            s.waited_ms,
            s.deferred,
            s.estimator.expected() >> 20,
            FIRST_GUESS >> 20,
            s.estimator.samples,
            (s.estimator.mean as u64) >> 20,
            (s.estimator.peak as u64) >> 20,
            if biggest.is_empty() { "none yet".to_owned() } else { biggest.join(", ") },
        )
    };
    let mb = |b: u64| b >> 20;
    let n = LINES.fetch_add(1, Ordering::Relaxed) + 1;
    tracing::info!(
        n,
        pressured = crate::residency::pressured(),
        "compile memory: process {} MB private, {} MB in memory; the PC has {} MB free and {} MB left to commit; buffer mirror card {} MB / pc {} MB, texture staging {} MB; compiles: {text}",
        mb(p.private),
        mb(p.working),
        sys.map_or(0, |f| mb(f.free_physical)),
        sys.map_or(0, |f| mb(f.free_commit)),
        mb(crate::shadow::live_span_bytes()),
        mb(crate::shadow::pc_span_bytes()),
        mb(crate::texture::live_staging_bytes()),
    );
}

#[cfg(test)]
#[path = "../tests/unit/compilemem.rs"]
mod tests;
