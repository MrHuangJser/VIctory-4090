//! Host pipelines are made by workers, not by the title thread that first
//! records a draw with them. Translating a shader and the host driver's
//! compile take from milliseconds to seconds each (structurisation of the
//! biggest compute programs ~0.4 s, some driver compiles 3.4 s), and
//! the title's first world frame wants over 1,200 new pipelines: made
//! on its recording threads, that frame took more than 30 s and the
//! title's GPU watchdog ended the run (decision 0007, "Pipelines made off
//! the title's threads").
//!
//! A first use queues the pipeline and waits for it within a budget per
//! frame, so the cheap ones (menus, one-off passes such as a colour-grading
//! bake) are there at once as before; past the budget a draw or dispatch
//! whose pipeline is not ready is dropped, as an untranslated one is.
//!
//! The default budget is half a second per title frame. A pass the title
//! runs only once and whose pipeline takes longer is lost. Passes over the
//! screen (no vertex input, no depth) have workers and a longer budget of
//! their own ([`screen_budget`]): the title fills its lighting tables with
//! such draws once, at the world's first frame, and behind a world's worth of
//! pipelines they were dropped; that run had no lamps and no diffuse light to
//! its end (run textures-d2, the first after a new translation; Belobug
//! 18e57db8 found the same).

use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;

use super::Shader;
use super::host::{GraphicsState, HostPipeline};

mod loading;

/// What a host pipeline is made from, and the host pipeline once made.
pub(crate) struct Pending {
    shaders: Vec<Arc<Shader>>,
    pub(crate) graphics: Option<Box<GraphicsState>>,
    queue_state: AtomicU8,
    /// Taken by a worker from [`Queue::slow`].
    was_slow: AtomicBool,
    /// Taken by a worker from the early or the slow list ([`keep_free`]).
    was_unasked: AtomicBool,
    /// A compute one taken by a worker from [`Queue::early`] or
    /// [`Queue::slow`] while [`compute_kept`] is on.
    was_early_compute: AtomicBool,
    /// A non-early compute pipeline taken from [`Queue::bg_compute`].
    was_bg_compute: AtomicBool,
    made: OnceLock<Option<HostPipeline>>,
    /// What identifies it across runs (shader containers and state), and
    /// whether a draw or dispatch has requested it yet.
    key: String,
    used: AtomicBool,
    /// A pass over the screen ([`GraphicsState::screen_pass`]) or a confirmed
    /// opening-scene / bake producer that must never sit behind cold RT shaders.
    screen: bool,
    /// Depth-only shadow/z-prepass pipeline prioritized ahead of general draws
    /// (`DexNom/VIctory` pattern).
    depth_only: bool,
    /// Confirmed first-scene / bake producer prepared early even on a cold cache.
    scene_input: bool,
    /// Why this pipeline is intentionally skipped (e.g. RT resolve without BVH).
    left_out: Option<&'static str>,
    /// The worker thread making it now (its Windows thread id, and `1 << 32`
    /// for a worker of passes over the screen alone; 0: none), and how many
    /// draws are waiting for it this moment ([`boost`]).
    maker: AtomicU64,
    waiters: AtomicU32,
    /// One build at a time: a build the memory guard put off leaves `made`
    /// unset (so it is made again), which `OnceLock::get_or_init` alone cannot
    /// do.
    building: Mutex<()>,
    /// Until when (`crate::host::now_ms`) a compile put off for the PC's low
    /// memory is not tried again.
    retry_at: AtomicU64,
    /// The first frame whose draw of this pass over the screen was dropped
    /// after the whole wait (`u64::MAX`: none, or already drawn since).
    screen_dropped: AtomicU64,
    /// Ensures this `Pending` is pushed into [`EVICTABLE`] at most once.
    evict_registered: AtomicBool,
}

fn named(shaders: &[Arc<Shader>], name: &[u8]) -> bool {
    shaders
        .iter()
        .any(|s| s.stage == "compute" && s.container.windows(name.len()).any(|w| w == name))
}

/// Compute shader classes that only feed or walk ray-tracing structures and
/// produce unused work when the structure builder is off and every ray misses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DeadRtKind {
    /// `CSComputeSkinning*`: poses animated meshes solely for BVH input.
    /// Non-RT skinning (`CS_PedStandardSkinning*`, `CS_PosOnlyLodSkinning*`,
    /// `computeclothSkinning`) uses different names and never matches.
    Skin,
    /// `CSGenerateHairVB`: generates hair geometry for BVH input.
    Hair,
    /// `CS_ScreenProbes_TraceRays*_BVH*`: traces screen probes against BVH
    /// (voxel and fallback forms do not walk BVH and must keep running).
    ProbeTraceBvh,
    /// `CS_RaytraceVBuffer*` (non-Voxels, non-Fallback): traces reflections
    /// against BVH.
    RaytraceVBuffer,
    /// `CS_Primary_GatherCopy`: primary probe gather/copy (opt-in skip via
    /// `VICTORY_RT_SKIP_GATHER_COPY=1`).
    PrimaryGatherCopy,
}

fn dead_rt_kind(container: &[u8]) -> Option<DeadRtKind> {
    let has = |needle: &[u8]| container.windows(needle.len()).any(|w| w == needle);
    if has(b"CSComputeSkinning") {
        Some(DeadRtKind::Skin)
    } else if has(b"CSGenerateHairVB") {
        Some(DeadRtKind::Hair)
    } else if has(b"CS_ScreenProbes_TraceRays")
        && has(b"_BVH")
        && !has(b"Voxels")
        && !has(b"Fallback")
    {
        Some(DeadRtKind::ProbeTraceBvh)
    } else if has(b"CS_RaytraceVBuffer") && !has(b"Voxels") && !has(b"Fallback") {
        Some(DeadRtKind::RaytraceVBuffer)
    } else if has(b"CS_Primary_GatherCopy") {
        Some(DeadRtKind::PrimaryGatherCopy)
    } else {
        None
    }
}

/// Configuration for opt-in skipping of ray-tracing compute passes while the
/// structure builder is off. Independently selectable from `VICTORY_BVH_NO_HIT`
/// so miss-only shaders and skipped producers can be A/B compared separately
/// against the same baseline; always off when `VICTORY_BVH_BUILDER=1`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DeadRtPolicy {
    skip_dead: bool,
    skip_gather_copy: bool,
}

impl DeadRtPolicy {
    fn from_env(
        builder_env: Option<&std::ffi::OsStr>,
        skip_dead_env: Option<&std::ffi::OsStr>,
        skip_gather_copy_env: Option<&std::ffi::OsStr>,
    ) -> Self {
        let builder_on = builder_env.is_some_and(|v| v == "1");
        let skip_dead = !builder_on && skip_dead_env.is_some_and(|v| v == "1");
        let skip_gather_copy = !builder_on && skip_gather_copy_env.is_some_and(|v| v == "1");
        Self {
            skip_dead,
            skip_gather_copy,
        }
    }

    fn current() -> Self {
        static POLICY: OnceLock<DeadRtPolicy> = OnceLock::new();
        *POLICY.get_or_init(|| {
            // Hardware RT (`VICTORY_HW_RT=1`) builds the structures these
            // passes feed and walk, as the title's own builder does.
            let builder = if crate::hwrt::requested() { Some(std::ffi::OsString::from("1")) } else { std::env::var_os("VICTORY_BVH_BUILDER") };
            let policy = Self::from_env(
                builder.as_deref(),
                std::env::var_os("VICTORY_RT_SKIP_DEAD").as_deref(),
                std::env::var_os("VICTORY_RT_SKIP_GATHER_COPY").as_deref(),
            );
            if policy.skip_dead || policy.skip_gather_copy {
                tracing::info!(
                    skip_dead = policy.skip_dead,
                    skip_gather_copy = policy.skip_gather_copy,
                    "opt-in ray-tracing compute pass skipping enabled while BVH builder is off"
                );
            }
            policy
        })
    }
}

fn dead_rt_left_out(shaders: &[Arc<Shader>], policy: DeadRtPolicy) -> Option<&'static str> {
    if !policy.skip_dead && !policy.skip_gather_copy {
        return None;
    }
    for shader in shaders {
        if shader.stage != "compute" {
            continue;
        }
        match dead_rt_kind(&shader.container) {
            Some(DeadRtKind::Skin) if policy.skip_dead => {
                return Some("ray-tracing skinning pass without BVH, left out");
            }
            Some(DeadRtKind::Hair) if policy.skip_dead => {
                return Some("ray-tracing hair geometry pass without BVH, left out");
            }
            Some(DeadRtKind::ProbeTraceBvh) if policy.skip_dead => {
                return Some("screen-probe BVH trace pass without BVH, left out");
            }
            Some(DeadRtKind::RaytraceVBuffer) if policy.skip_dead => {
                return Some("ray-tracing vbuffer pass without BVH, left out");
            }
            Some(DeadRtKind::PrimaryGatherCopy) if policy.skip_gather_copy => {
                return Some("primary probe gather-copy pass without BVH, left out");
            }
            _ => {}
        }
    }
    None
}

/// Default shader hashes left out in production unless `VICTORY_LEAVE_OUT` is
/// explicitly overridden (`0`/`none`/`off`/empty disables all exclusions):
/// - `02384a60fda6f2d0`: `CS_DefragHeap_ComputeRelocations` (11.85 ms spin on wave32)
/// - `731a39171b568298`: heat-haze pass (smears under DLSS)
const DEFAULT_LEAVE_OUT: [&str; 2] = ["02384a60fda6f2d0", "731a39171b568298"];

/// Shader hashes whose pipelines are left out in every build
/// (`VICTORY_LEAVE_OUT=<16 hex digits>[,..]`, or `0`/`none`/`off` to run all;
/// `VICTORY_SKIP_PIPELINES` does the same in diagnostics builds only).
fn leave_out() -> &'static [String] {
    static HASHES: OnceLock<Vec<String>> = OnceLock::new();
    HASHES.get_or_init(|| match std::env::var("VICTORY_LEAVE_OUT") {
        Ok(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty()
                || trimmed.eq_ignore_ascii_case("0")
                || trimmed.eq_ignore_ascii_case("none")
                || trimmed.eq_ignore_ascii_case("off")
            {
                Vec::new()
            } else {
                trimmed
                    .split(',')
                    .map(|h| h.trim().to_ascii_lowercase())
                    .filter(|h| h.len() == 16 && h.bytes().all(|b| b.is_ascii_hexdigit()))
                    .collect()
            }
        }
        Err(_) => {
            if cfg!(test) {
                Vec::new()
            } else {
                DEFAULT_LEAVE_OUT.iter().map(|s| (*s).to_owned()).collect()
            }
        }
    })
}

fn left_out(shaders: &[Arc<Shader>], dead_rt: DeadRtPolicy) -> Option<&'static str> {
    if !leave_out().is_empty() && shaders.iter().any(|s| leave_out().contains(&s.hash)) {
        return Some("named in VICTORY_LEAVE_OUT, left out");
    }
    static SKIP_RT_RESOLVE: OnceLock<bool> = OnceLock::new();
    let skip_rt = *SKIP_RT_RESOLVE.get_or_init(|| {
        let builder = std::env::var_os("VICTORY_BVH_BUILDER").is_some_and(|v| v == "1")
            || crate::hwrt::requested();
        if builder {
            return false;
        }
        // Without BVH, ~1,000 CS_RaytracingResolve shaders shade no hits while
        // clogging the cold compiler queue; skip unless VICTORY_RT_RESOLVE=1.
        std::env::var_os("VICTORY_RT_RESOLVE").is_none_or(|v| v == "0")
    });
    if skip_rt && named(shaders, b"CS_RaytracingResolve") {
        return Some("shades ray-tracing hits without BVH, left out");
    }
    // The screen probes' ray activation runs without the structure builder
    // too: left out, the probes kept stale values and surfaces lit mostly by
    // them took a magenta or violet cast (papers on a wall, irises), at no
    // frame-rate gain (bisected and measured by a tester, issue #2 of the
    // public repository, 2026-11-27). `VICTORY_ACTIVATE_RAYS=0`: left out,
    // as before.
    static SKIP_ACTIVATE_RAYS: OnceLock<bool> = OnceLock::new();
    let skip_activate =
        *SKIP_ACTIVATE_RAYS.get_or_init(|| std::env::var_os("VICTORY_ACTIVATE_RAYS").is_some_and(|v| v == "0"));
    if skip_activate && named(shaders, b"CS_ScreenProbes_ActivateRays") {
        return Some("ray activation shader without BVH, left out");
    }
    if let Some(reason) = dead_rt_left_out(shaders, dead_rt) {
        return Some(reason);
    }
    None
}

/// Confirmed first-scene producers. Prepare these at creation even on a cold
/// launch so cutscene lighting, tiling, and bakes never miss their first frame.
///
/// `61e54e90adccaf6a` is the compute program that builds the heads' blend-shape
/// map, which the title dispatches once: a dispatch dropped while its pipeline
/// was still being made left the faces without their skin, eyes and teeth
/// floating (the pipeline was made 29.8 s after its first bind on an RTX 4090,
/// TaynanGT/Vice-Tay#372; avatarmanz/VIctory-7900XTX#166). Made at creation it
/// was ready 48 s before that bind there.
fn scene_input(shaders: &[Arc<Shader>]) -> bool {
    shaders.iter().any(|s| {
        matches!(
            s.hash.as_str(),
            "970c4fbb3b017c0e"
                | "068c90badc86f1fd"
                | "e4a7e088c7780ce8"
                | "ebe4e53f031f5249"
                | "2cc4c197ee29e291"
                | "369cbe906ea72764"
                | HEAD_BLEND_SHAPE_MAP
        ) || crate::draw::BAKE_PIXEL_SHADERS.contains(&s.hash.as_str())
    })
}

/// The compute program that builds the heads' blend-shape map ([`scene_input`]).
const HEAD_BLEND_SHAPE_MAP: &str = "61e54e90adccaf6a";

// SAFETY: D3D12 objects are free-threaded; the graphics state (whose input
// elements point into its own names) is only read after creation.
unsafe impl Send for Pending {}
// SAFETY: as above.
unsafe impl Sync for Pending {}

impl Pending {
    pub(crate) fn new(shaders: Vec<Arc<Shader>>, graphics: Option<Box<GraphicsState>>) -> Pending {
        Self::new_with(shaders, graphics, DeadRtPolicy::current())
    }

    fn new_with(
        shaders: Vec<Arc<Shader>>,
        graphics: Option<Box<GraphicsState>>,
        dead_rt: DeadRtPolicy,
    ) -> Pending {
        let mut key = blake3::Hasher::new();
        for s in &shaders {
            key.update(s.stage.as_bytes());
            key.update(s.hash.as_bytes());
        }
        key.update(graphics.as_ref().map(|g| g.describe()).unwrap_or_default().as_bytes());
        let scene_input = scene_input(&shaders);
        let depth_only = graphics.as_ref().is_some_and(|g| g.depth_only());
        let screen = (graphics.as_ref().is_some_and(|g| g.screen_pass())
            && shaders.iter().all(|s| s.stage != "mesh"))
            || scene_input;
        let left_out = left_out(&shaders, dead_rt);
        Pending {
            screen,
            depth_only,
            scene_input,
            left_out,
            shaders,
            graphics,
            queue_state: AtomicU8::new(NOT_QUEUED),
            was_slow: AtomicBool::new(false),
            was_unasked: AtomicBool::new(false),
            was_early_compute: AtomicBool::new(false),
            was_bg_compute: AtomicBool::new(false),
            screen_dropped: AtomicU64::new(u64::MAX),
            made: OnceLock::new(),
            key: key.finalize().to_hex()[..32].to_owned(),
            used: AtomicBool::new(false),
            maker: AtomicU64::new(0),
            waiters: AtomicU32::new(0),
            building: Mutex::new(()),
            retry_at: AtomicU64::new(0),
            evict_registered: AtomicBool::new(false),
        }
    }

    pub(super) fn key(&self) -> &str {
        &self.key
    }

    pub(super) fn shaders(&self) -> &[Arc<Shader>] {
        &self.shaders
    }

    /// Whether it goes to the screen list and waits up to the screen's
    /// budget.
    fn waits_as_screen(&self) -> bool {
        self.screen && screens_first()
    }

    fn make(&self) {
        self.make_with(|| {
            let began = Instant::now();
            let made = HostPipeline::new(&self.shaders, self.graphics.as_deref());
            super::library::note_time(&self.key, began.elapsed().as_millis() as u64);
            made
        });
    }

    fn make_with(&self, build: impl FnOnce() -> Option<HostPipeline>) {
        {
            let _one = self.building.lock().unwrap_or_else(|e| e.into_inner());
            if self.made.get().is_none() {
                crate::memguard::take_deferred();
                // A failed translation must complete this queue entry and wake its waiters:
                // a panic left `made` empty for ever and the worker thread gone with it.
                let (built, deferred) = match catch_unwind(AssertUnwindSafe(build)) {
                    Ok(pipeline) => (pipeline, crate::memguard::take_deferred()),
                    Err(_) => {
                        tracing::warn!(shaders = ?self.shaders, "host pipeline build panicked");
                        crate::memguard::take_deferred();
                        (None, false)
                    }
                };
                if !settle(&self.made, built, deferred) && self.made.get().is_none() {
                    self.defer();
                }
            }
        }
        let (lock, done) = &DONE;
        let _held = lock.lock().unwrap_or_else(|e| e.into_inner());
        done.notify_all();
    }
}

/// How long a pipeline whose compile the memory guard put off waits before it
/// is tried again.
const RETRY_AFTER_MS: u64 = 1000;

/// Records what a build gave in `slot`, once: true if it was recorded. A build
/// that gave nothing because the memory guard put off its compile (`deferred`)
/// is not recorded: the pipeline is not refused, only not made yet, and the
/// next ask makes it. (A refusal of the host's own is recorded for the run.)
fn settle<T>(slot: &OnceLock<Option<T>>, built: Option<T>, deferred: bool) -> bool {
    if deferred && built.is_none() {
        return false;
    }
    slot.set(built).is_ok()
}

impl Pending {
    /// Whether a compile the memory guard put off waits for its time to be
    /// tried again.
    fn retry_waits(&self) -> bool {
        let at = self.retry_at.load(Ordering::Acquire);
        at != 0 && crate::host::now_ms() < at
    }

    /// The build was put off for the PC's low memory: queued again by the next
    /// ask after [`RETRY_AFTER_MS`], not recorded as refused.
    fn defer(&self) {
        static SAID: AtomicU64 = AtomicU64::new(0);
        let n = SAID.fetch_add(1, Ordering::Relaxed) + 1;
        if n == 1 || n.is_power_of_two() {
            tracing::warn!(
                shaders = ?self.shaders,
                so_far = n,
                "host pipeline not made: the PC is short of memory (memory guard); it is tried again {RETRY_AFTER_MS} ms later, its draws are dropped until then"
            );
        }
        self.retry_at.store(crate::host::now_ms() + RETRY_AFTER_MS, Ordering::Release);
        self.queue_state.store(NOT_QUEUED, Ordering::Release);
        // Wake any draw thread currently blocked in `wait()` so a deferred
        // screen pass exits immediately instead of stalling for `VICTORY_SCREEN_WAIT_MS`.
        let _held = DONE.0.lock().unwrap_or_else(|e| e.into_inner());
        DONE.1.notify_all();
    }
}

/// Why a pipeline has no host pipeline (diagnostics): left out on purpose
/// ([`left_out`]), its shaders that do not translate, else "refused" or
/// "being made"; `None` if it has one. (A pipeline left out is never made:
/// it was counted as "being made" in every frame, some 630 indirect
/// ray-tracing resolves a frame in gameplay, while no pipeline was queued.)
#[cfg(feature = "diagnostics")]
pub(crate) fn missing(p: &Pending) -> Option<String> {
    if let Some(why) = p.left_out {
        return Some(format!("left out on purpose: {why}"));
    }
    match p.made.get() {
        Some(Some(_)) => None,
        None => Some("being made".into()),
        Some(None) => {
            let failed: Vec<String> = p
                .shaders
                .iter()
                .filter(|s| matches!(s.translated.get(), Some(None)))
                .map(|s| format!("{} {}", s.stage, s.hash))
                .collect();
            Some(if failed.is_empty() {
                format!("refused {:?}", p.shaders)
            } else {
                failed.join(" + ")
            })
        }
    }
}

/// The hashes of the shaders `p` is made of.
pub(crate) fn hashes(p: &Pending) -> String {
    let hashes: Vec<&str> = p.shaders.iter().map(|s| s.hash.as_str()).collect();
    hashes.join("+")
}

/// Signalled whenever a worker has made a pipeline.
static DONE: (Mutex<()>, Condvar) = (Mutex::new(()), Condvar::new());

/// Waiting allowed per title frame, over all threads.
fn wait_budget() -> Duration {
    static BUDGET: OnceLock<Duration> = OnceLock::new();
    *BUDGET.get_or_init(|| {
        let def = if cfg!(test) { 500 } else { 32 };
        let millis = std::env::var("VICTORY_PIPELINE_WAIT_MS")
            .ok()
            .and_then(|value| value.trim().parse::<u64>().ok())
            .unwrap_or(def);
        tracing::info!(millis, "host pipeline wait budget per frame");
        Duration::from_millis(millis)
    })
}

/// As [`wait_budget`], for passes over the screen (`VICTORY_SCREEN_WAIT_MS`,
/// 10 s; 0: like the others). Below the title's 30 s watchdog.
fn screen_budget() -> Duration {
    static BUDGET: OnceLock<Duration> = OnceLock::new();
    *BUDGET.get_or_init(|| {
        let millis = std::env::var("VICTORY_SCREEN_WAIT_MS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(10_000);
        Duration::from_millis(millis)
    })
}

/// Whether passes over the screen go before the others.
fn screens_first() -> bool {
    !screen_budget().is_zero()
}

/// Pipelines queued and not made yet.
static WAITING: AtomicU64 = AtomicU64::new(0);

/// Draws and dispatches (direct and indirect) asked of a pipeline left out on
/// purpose ([`left_out`]), since the last [`take_left_out`].
static LEFT_OUT: AtomicU64 = AtomicU64::new(0);

/// See [`LEFT_OUT`] (for the frame line).
pub(crate) fn take_left_out() -> u64 {
    LEFT_OUT.swap(0, Ordering::Relaxed)
}

/// Pipelines queued and not made yet (for the frame line).
pub(crate) fn waiting() -> u64 {
    WAITING.load(Ordering::Relaxed)
}

/// The host pipeline if it is made (or is made within the frame's budget);
/// queues it on first use.
pub(crate) fn ready(p: &Arc<Pending>) -> Option<&HostPipeline> {
    if p.left_out.is_some() {
        LEFT_OUT.fetch_add(1, Ordering::Relaxed);
        return None;
    }
    // A still-pending pipeline was requested by the title too. Prewarm it
    // on the next launch, even if this run never got to use it.
    if !p.used.load(Ordering::Relaxed) && !p.used.swap(true, Ordering::Relaxed) {
        super::library::note_used(&p.key);
    }
    if p.made.get().is_none() {
        let frame = crate::frame::current();
        start(p, REQUESTED);
        // (A compile put off for memory is not waited for: nothing makes it
        // until its pause is over.)
        if !p.retry_waits() {
            if p.graphics.is_none() && compute_room(frame) {
                // Made here, or waited for while a worker makes it.
                let began = Instant::now();
                p.make();
                register_evictable(p);
                compute_spent(frame, began.elapsed());
            } else {
                let frame = crate::frame::current();
                wait(p, frame);
                if p.made.get().is_none() {
                    dropped(p, frame);
                }
            }
        }
    }
    if p.screen && p.screen_dropped.load(Ordering::Relaxed) != u64::MAX {
        screen_drawn(p);
    }
    p.made.get()?.as_ref()
}

/// The host pipeline if it is made; otherwise queues it (on first use) and
/// returns `None` at once, for a draw that has another pipeline to fall back
/// on meanwhile.
pub(crate) fn made_or_start(p: &Arc<Pending>) -> Option<&HostPipeline> {
    if p.left_out.is_some() {
        return None;
    }
    if !p.used.load(Ordering::Relaxed) && !p.used.swap(true, Ordering::Relaxed) {
        super::library::note_used(&p.key);
    }
    match p.made.get() {
        Some(made) => made.as_ref(),
        None => {
            start(p, REQUESTED);
            None
        }
    }
}

/// The pipelines a frame's draws were dropped for, logged when the next
/// frame drops one (at most 4 lines a second, `VICTORY_PIPELINE_DROP_LOG=0`:
/// none). A scene can drop hundreds of draws a frame for many frames in a
/// row; these say which pipelines they waited on.
#[derive(Default)]
struct Dropped {
    frame: u64,
    draws: u64,
    pipelines: std::collections::HashSet<usize>,
    keys: Vec<String>,
    logged_at: Option<Instant>,
    lines: u32,
    skipped: u64,
}

fn dropped(p: &Arc<Pending>, frame: u64) {
    static DROPPED: Mutex<Option<Dropped>> = Mutex::new(None);
    let mut d = DROPPED.lock().unwrap_or_else(|e| e.into_inner());
    let d = d.get_or_insert_with(Dropped::default);
    if d.frame != frame {
        if d.draws > 0 {
            let now = Instant::now();
            if d.logged_at.is_none_or(|at| now - at >= Duration::from_secs(1)) {
                d.logged_at = Some(now);
                d.lines = 0;
            }
            if d.lines < 4 {
                d.lines += 1;
                tracing::info!(
                    frame = d.frame,
                    draws = d.draws,
                    pipelines = d.pipelines.len(),
                    frames_not_logged = d.skipped,
                    keys = %d.keys.join(" "),
                    "draws dropped for pipelines not made yet"
                );
                d.skipped = 0;
            } else {
                d.skipped += 1;
            }
        }
        d.frame = frame;
        d.draws = 0;
        d.pipelines.clear();
        d.keys.clear();
    }
    d.draws += 1;
    if d.pipelines.insert(Arc::as_ptr(p) as usize) && d.keys.len() < 16 {
        d.keys.push(p.key.clone());
    }
}

/// Whether a dispatch waits for its compute pipeline until it is made,
/// whatever the frame's budget ([`wait_budget`]); a draw still waits within
/// the budget and is dropped while its pipeline is not there.
///
/// A dropped draw is drawn again in the next frame. A dropped dispatch may
/// not be: the title runs some compute passes once, when a scene changes
/// (a buffer reset or cleared), and what they leave is read for as long as
/// the scene lasts. In the prison corridor a compute program met for the
/// first time took 4.4 s to make on a 16 GB machine; its one dispatch was
/// dropped after the half second of budget, and the windows of the room
/// before stayed blended over the whole picture for minutes (run 195).
/// A wait of seconds once (the pipeline library has it on the next run)
/// against a picture wrong until the scene ends.
/// On by default; `VICTORY_PIPELINE_COMPUTE_WAIT=0`: within the budget, as
/// before.
fn compute_waits_most() -> Duration {
    static MOST: OnceLock<Duration> = OnceLock::new();
    *MOST.get_or_init(|| {
        let ms = std::env::var("VICTORY_PIPELINE_COMPUTE_WAIT_MS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(3000);
        Duration::from_millis(ms)
    })
}

/// The frame [`compute_spent`] counts for, and what its dispatches waited
/// for their compute pipelines so far.
static COMPUTE_SPENT: Mutex<(u64, Duration)> = Mutex::new((u64::MAX, Duration::ZERO));

/// A delayed request or completion must leave a newer frame's budget intact.
fn compute_time_for_frame(spent: &mut (u64, Duration), frame: u64) -> Option<&mut Duration> {
    if spent.0 == u64::MAX || frame > spent.0 {
        *spent = (frame, Duration::ZERO);
    }
    (spent.0 == frame).then_some(&mut spent.1)
}

/// Whether a dispatch of `frame` may still wait for its compute pipeline
/// until it is made: after completed waits reach [`compute_waits_most`]
/// (`VICTORY_PIPELINE_COMPUTE_WAIT_MS`, 3000), later dispatches use the ordinary
/// budget. An inline call can still run over the remaining time. On a first
/// run, with nothing in the pipeline library,
/// one frame of the prologue met dozens of compute programs and made them
/// one after the other for over 30 s; the title's own watchdog ends the game
/// when its frames stop that long (the access violation at
/// `+0x23cf683`, #1031, #1428).
fn compute_room(frame: u64) -> bool {
    let mut spent = COMPUTE_SPENT.lock().unwrap_or_else(|e| e.into_inner());
    compute_time_for_frame(&mut spent, frame).is_some_and(|time| *time < compute_waits_most())
}

/// `took` was waited by a dispatch of `frame` for its compute pipeline.
fn compute_spent(frame: u64, took: Duration) {
    let mut spent = COMPUTE_SPENT.lock().unwrap_or_else(|e| e.into_inner());
    let Some(time) = compute_time_for_frame(&mut spent, frame) else { return };
    *time += took;
    if *time >= compute_waits_most() && *time - took < compute_waits_most() {
        tracing::info!(frame, waited_ms = time.as_millis() as u64, "compute pipelines: this frame waited its most for them; the rest are made by the workers");
    }
}

/// Makes `p` on this thread if it is not made yet (waiting for a worker
/// that is making it); whether it has a host pipeline.
pub(crate) fn now(p: &Arc<Pending>) -> bool {
    if p.left_out.is_some() {
        return false;
    }
    p.make();
    register_evictable(p);
    p.made.get().is_some_and(|made| made.is_some())
}

/// The early list's pipelines by key, made ready from the book of known
/// pipelines (`known::recipes`) before the title creates them, or as the
/// title created them first: one for each key, kept for the run.
static PREFETCHED: Mutex<Option<std::collections::HashMap<String, Arc<Pending>>>> = Mutex::new(None);

/// The pending pipeline for a title pipeline just described: the one made
/// ready for its key if there is one (it may be made already), else `p`.
///
/// Why: the title creates about 900 of the early list's pipelines only when
/// it loads a save, seconds before the world's first frame; loaded from the
/// library then, at 0.2 s each while the title's threads run, 150 were still
/// queued at that frame and the world came in at 3 to 15 fps for 30 to 45 s
/// (RTX 3060). Started from the book at the title's first pipeline, they
/// are loaded during the logos and the menu.
pub(crate) fn adopt(p: Pending) -> Arc<Pending> {
    if !super::library::wanted_early(&p.key) {
        return Arc::new(p);
    }
    let mut map = PREFETCHED.lock().unwrap_or_else(|e| e.into_inner());
    map.get_or_insert_default().entry(p.key.clone()).or_insert_with(|| Arc::new(p)).clone()
}

/// At the title's first pipeline: the early list's pipelines are described
/// from the book and started (once, on a thread of their own).
fn prefetch() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let Some(dir) = super::library::folder() else { return };
        let _ = std::thread::Builder::new().name("victory-pipeline-prefetch".into()).spawn(move || {
            let began = Instant::now();
            let wanted = super::library::early_keys();
            let recipes = super::known::recipes(&dir, &wanted);
            let described = recipes.len();
            let mut started = 0;
            for (shaders, graphics) in recipes {
                let p = adopt(Pending::new(shaders, graphics));
                if p.queue_state.load(Ordering::Relaxed) == NOT_QUEUED && p.made.get().is_none() {
                    started += 1;
                }
                early_start(&p);
            }
            tracing::info!(
                wanted = wanted.len(),
                described,
                started,
                ms = began.elapsed().as_millis() as u64,
                "the early list's pipelines started from the book"
            );
        });
    });
}

/// At the title's creation of a pipeline: starts it at once if an earlier
/// run drew with it (during loading, so the world's first frames find it),
/// or if it is a confirmed opening-scene / bake producer.
pub(crate) fn early(p: &Arc<Pending>) {
    prefetch();
    early_start(p);
}

/// If `host` has a pixel shader whose sample-masked (`-mask`) variant is in
/// the early list from an earlier run, adopts and starts it at pipeline
/// creation so masked draws during gameplay find it already loaded from the
/// pipeline library instead of compiling/loading mid-frame.
pub(crate) fn early_masked(host: &Pending) -> Option<Arc<Pending>> {
    let ps = host.shaders.iter().position(|s| s.stage == "pixel")?;
    let mut key = blake3::Hasher::new();
    for (i, s) in host.shaders.iter().enumerate() {
        key.update(s.stage.as_bytes());
        key.update(s.hash.as_bytes());
        if i == ps {
            key.update(b"-mask");
        }
    }
    key.update(host.graphics.as_ref().map(|g| g.describe()).unwrap_or_default().as_bytes());
    let masked_key = &key.finalize().to_hex()[..32];
    if !super::library::wanted_early(masked_key) {
        return None;
    }
    let mut shaders = host.shaders.clone();
    shaders[ps] = shaders[ps].masked();
    let graphics = host.graphics.as_deref().map(|g| Box::new(g.clone()));
    let masked = adopt(Pending::new(shaders, graphics));
    early_start(&masked);
    Some(masked)
}

/// Whether non-early compute pipelines are warmed at lowest background priority
/// once a warm pipeline library is serving (`VICTORY_EAGER_COMPUTE=0`: off).
/// Keeps newly encountered area/NPC compute shaders from stalling recording
/// threads (`victory-list-*`) inline for 20-380 ms on first dispatch.
fn eager_compute() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        if cfg!(test) {
            std::env::var_os("VICTORY_EAGER_COMPUTE").is_some_and(|v| v == "1")
        } else {
            std::env::var_os("VICTORY_EAGER_COMPUTE").is_none_or(|v| v != "0")
        }
    })
}

fn early_start(p: &Arc<Pending>) {
    if p.left_out.is_some() || p.shaders.is_empty() {
        return;
    }
    if p.scene_input || super::library::wanted_early(&p.key) {
        super::library::EARLY.fetch_add(1, Ordering::Relaxed);
        start(p, if p.scene_input { REQUESTED } else { EARLY });
    } else if p.graphics.is_none() && eager_compute() {
        start(p, BG_COMPUTE);
    }
}

/// Workers raised to the title's priority for a waiting draw, since the start.
static BOOSTED: AtomicU64 = AtomicU64::new(0);

/// A worker's own priority between boosts.
fn base_priority(screens_only: bool) -> i32 {
    use windows_sys::Win32::System::Threading::{THREAD_PRIORITY_BELOW_NORMAL, THREAD_PRIORITY_LOWEST};
    let lowest = !screens_only
        && if cfg!(test) {
            std::env::var_os("VICTORY_PIPELINE_LOWEST").is_none_or(|v| v != "0")
        } else {
            std::env::var_os("VICTORY_PIPELINE_LOWEST").is_some_and(|v| v == "1")
        };
    if lowest { THREAD_PRIORITY_LOWEST } else { THREAD_PRIORITY_BELOW_NORMAL }
}

/// Sets the priority of the worker making `p`, if one is: the title's own
/// (`up`) or the worker's base again.
fn boost(p: &Pending, up: bool) {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenThread, SetThreadPriority, THREAD_PRIORITY_NORMAL, THREAD_SET_LIMITED_INFORMATION,
    };
    let maker = p.maker.load(Ordering::SeqCst);
    if maker == 0 {
        return;
    }
    let (id, screens_only) = (maker as u32, maker >> 32 != 0);
    // SAFETY: a thread of this process by id; the handle is closed here. A
    // worker that moved on meanwhile takes its base again at its next
    // pipeline.
    unsafe {
        let thread = OpenThread(THREAD_SET_LIMITED_INFORMATION, 0, id);
        if thread.is_null() {
            return;
        }
        let priority = if up { THREAD_PRIORITY_NORMAL } else { base_priority(screens_only) };
        if SetThreadPriority(thread, priority) != 0 && up {
            BOOSTED.fetch_add(1, Ordering::Relaxed);
        }
        CloseHandle(thread);
    }
}

/// When a frame last reached our window, in microseconds from [`EPOCH`]
/// plus one (0: none yet), for [`held_room`].
static PRESENTED_US: AtomicU64 = AtomicU64::new(0);
static EPOCH: OnceLock<Instant> = OnceLock::new();
/// The present whose held frame was told of (one line per held frame).
static HELD_TOLD: AtomicU64 = AtomicU64::new(0);

fn since_epoch_us() -> u64 {
    EPOCH.get_or_init(Instant::now).elapsed().as_micros() as u64
}

/// A frame reached our window.
pub(crate) fn presented() {
    if held_limit().is_some() {
        PRESENTED_US.store(since_epoch_us() + 1, Ordering::Relaxed);
    }
}

/// How long the title may go without a present before pipeline waits stop
/// (`VICTORY_HELD_FRAME_MS`, off by default). The title's GPU watchdog (the
/// thread at image+0x2215a60) counts 30 one-second looks at the frame tick
/// and then writes to address 0. Budgets are per title frame, so on a cold
/// library one frame that is held can still wait a whole budget for each of
/// several passes and stay held past 30 s.
fn held_limit() -> Option<Duration> {
    static LIMIT: OnceLock<Option<Duration>> = OnceLock::new();
    *LIMIT.get_or_init(|| {
        let millis = std::env::var("VICTORY_HELD_FRAME_MS")
            .ok()?
            .trim()
            .parse::<u64>()
            .ok()?;
        tracing::info!(millis, "pipeline waits stop once a frame is held this long");
        (millis > 0).then(|| Duration::from_millis(millis))
    })
}

/// What is left of [`held_limit`] since the last present (`None`: no limit,
/// or nothing presented yet). Past it, says so once for that present.
fn held_room() -> Option<Duration> {
    let limit = held_limit()?;
    let at = PRESENTED_US.load(Ordering::Relaxed);
    if at == 0 {
        return None;
    }
    let held = Duration::from_micros(since_epoch_us().saturating_sub(at - 1));
    let room = limit.saturating_sub(held);
    if room.is_zero() && HELD_TOLD.swap(at, Ordering::Relaxed) != at {
        tracing::warn!(
            held_ms = held.as_millis() as u64,
            still_being_made = waiting(),
            "a frame held past VICTORY_HELD_FRAME_MS: its draws do not wait for pipelines until the next present"
        );
    }
    Some(room)
}

/// Whether a draw waits only for a pipeline a worker can make now: one
/// Waits for `p` while frame `frame` has budget left.
fn wait(p: &Pending, frame: u64) {
    if p.retry_waits() {
        return;
    }
    let screen = p.waits_as_screen();
    let budget = if screen { screen_budget() } else { wait_budget() };
    let room = held_room();
    if budget.is_zero() || room.is_some_and(|r| r.is_zero()) {
        return;
    }
    // The frame the budget belongs to, and what was waited of it (or is
    // taken by a thread waiting now); of the passes over the screen too.
    static SPENT: [Mutex<(u64, Duration)>; 2] = [const { Mutex::new((u64::MAX, Duration::ZERO)) }; 2];
    let spent_of = &SPENT[usize::from(screen)];
    let left = {
        let mut spent = spent_of.lock().unwrap_or_else(|e| e.into_inner());
        if spent.0 != frame {
            *spent = (frame, Duration::ZERO);
        }
        let left = budget
            .saturating_sub(spent.1)
            .min(room.unwrap_or(Duration::MAX));
        spent.1 += left;
        left
    };
    if left.is_zero() {
        return;
    }
    let started = Instant::now();
    // A draw waits: the worker making it runs at the title's priority
    // meanwhile ([`boost`]).
    if p.waiters.fetch_add(1, Ordering::SeqCst) == 0 {
        boost(p, true);
    }
    let (lock, done) = &DONE;
    let mut held = lock.lock().unwrap_or_else(|e| e.into_inner());
    while p.made.get().is_none() && !p.retry_waits() {
        let rest = left.saturating_sub(started.elapsed());
        if rest.is_zero() {
            break;
        }
        let _span = crate::timeline::span("wait for demanded pipeline");
        held = done.wait_timeout(held, rest).unwrap_or_else(|e| e.into_inner()).0;
    }
    drop(held);
    if p.waiters.fetch_sub(1, Ordering::SeqCst) == 1 && p.made.get().is_none() {
        boost(p, false);
    }
    let waited = started.elapsed().min(left);
    if screen && waited > Duration::from_millis(500) {
        tracing::info!(
            ms = waited.as_millis() as u64,
            made = p.made.get().is_some(),
            frame,
            formats = ?target_formats(p),
            shaders = ?p.shaders,
            "a pass over the screen was waited for (VICTORY_SCREEN_WAIT_MS=0: dropped past half a second a frame)"
        );
    }
    if screen && p.made.get().is_none() {
        let _ = p.screen_dropped.compare_exchange(u64::MAX, frame, Ordering::Relaxed, Ordering::Relaxed);
    }
    {
        let mut spent = spent_of.lock().unwrap_or_else(|e| e.into_inner());
        // A frame that began meanwhile has its own budget.
        if spent.0 == frame {
            spent.1 = spent.1.saturating_sub(left - waited);
        }
    }
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(
        crate::copystat::C::PipelineWaitUs,
        started.elapsed().as_micros() as u64,
    );
}

/// The formats a draw with `p` draws into.
fn target_formats(p: &Pending) -> &[DXGI_FORMAT] {
    p.graphics.as_ref().map_or(&[], |g| &g.targets.RTFormats[..g.targets.NumRenderTargets.min(8) as usize])
}

/// Logs the first draw of a pass over the screen that finds its pipeline
/// made after a frame had dropped it: whether the title draws such a pass
/// again or only once (a lighting table filled once and never again).
#[cold]
fn screen_drawn(p: &Pending) {
    if p.made.get().is_none_or(Option::is_none) {
        return;
    }
    let first = p.screen_dropped.swap(u64::MAX, Ordering::Relaxed);
    if first != u64::MAX {
        tracing::info!(
            dropped_at = first,
            frame = crate::frame::current(),
            formats = ?target_formats(p),
            shaders = ?p.shaders,
            "a pass over the screen dropped after its wait is drawn"
        );
    }
}

const NOT_QUEUED: u8 = 0;
const BG_COMPUTE: u8 = 1;
const EARLY: u8 = 2;
const REQUESTED: u8 = 3;
const MAKING: u8 = 4;

/// Maximum concurrent workers warming non-early compute pipelines in the
/// background (`Queue::bg_compute`), keeping CPU overhead minimal on CCD1.
const BG_COMPUTE_CAP: usize = 2;

/// How many workers may make pipelines at once that are known to take long
/// and that no draw has asked for: a quarter of them. On a fresh cache (a
/// change of the translator or the driver) the early list begins with
/// programs that take tens of seconds each: all 16 workers were in them
/// through the whole of the title's loading, 97 pipelines made in 20 s, and
/// the first minute and a half of the world ran at 0.5 to 1.6 s a frame,
/// dropping up to 2,900 draws a frame (run shaders-1).
/// `VICTORY_PIPELINE_SLOW=0`: in the order the title creates them, as before.
///
/// Not while a warm library serves the run ([`serving`]): the slow list only
/// grows (a pipeline once slow to make stays on it), and from a library the
/// slow ones load as quickly as the others. Keeping them throttled at a
/// quarter of the workers and lowest priority lets hundreds of cached early
/// pipelines spill into world entry, where draws wait up to 500 ms for them.
/// The limit still holds for cold starts (no library or rejected library),
/// until the library is open, and while the run makes many pipelines afresh.
/// `VICTORY_PIPELINE_SLOW=1`: the limit with a warm library too, as before.
fn slow_limit() -> usize {
    static COLD: OnceLock<usize> = OnceLock::new();
    let cold = *COLD.get_or_init(|| (worker_count(None, std::thread::available_parallelism().map_or(2, |n| n.get())) / 4).max(1));
    static ASKED: OnceLock<Option<bool>> = OnceLock::new();
    let asked = *ASKED.get_or_init(|| match std::env::var_os("VICTORY_PIPELINE_SLOW") {
        Some(v) if v == "0" => Some(false),
        Some(v) if v == "1" => Some(true),
        _ => None,
    });
    slow_limit_for(asked, serving(), cold)
}

/// Whether a warm library serves this run: it is one an earlier run saved
/// and the host took, and at most one pipeline in four of those that came in
/// so far was made afresh by the driver.
fn serving() -> bool {
    use super::library::{LOADED, MADE};
    super::library::warm() && MADE.load(Ordering::Relaxed) * 4 <= LOADED.load(Ordering::Relaxed)
}

/// [`slow_limit`] for the switch (`Some(false)`: no limit, `Some(true)`: the
/// limit always), a warm library or not, and the limit of a cold start.
fn slow_limit_for(asked: Option<bool>, warm: bool, cold: usize) -> usize {
    match asked {
        Some(false) => usize::MAX,
        Some(true) => cold,
        None if warm => usize::MAX,
        None => cold,
    }
}

/// `VICTORY_PIPELINE_KEEP_FREE=n`: early and slow pipelines, which no draw
/// has asked for, take at most all workers but `n`, so a pipeline a draw asks
/// for finds a free worker. On a cold driver cache early ones held every
/// worker in the minute before the world, 6 s each, and the ones the world
/// asked for queued behind them: every frame then waited its 500 ms in vain
/// for 25 s. Off (0) by default.
fn keep_free() -> usize {
    static N: OnceLock<usize> = OnceLock::new();
    *N.get_or_init(|| {
        let n = std::env::var("VICTORY_PIPELINE_KEEP_FREE").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0);
        n.min(GENERAL_WORKERS.load(Ordering::Relaxed).saturating_sub(1))
    })
}

/// How long nothing but known slow pipelines must have been queued before
/// [`quiet_slow_limit`] holds.
const QUIET: Duration = Duration::from_secs(2);

/// [`slow_limit`] while the title queues nothing else
/// (`VICTORY_PIPELINE_SLOW_QUIET`). `=all`: every worker; `=3/4`: three
/// quarters of them; unset or `=0`: a quarter at all times, as before. Once
/// the early list runs out, a quarter of the workers can sit on hundreds of
/// slow ones while the rest idle, and a drive later asks for them all at once.
fn quiet_slow_limit() -> usize {
    static LIMIT: OnceLock<usize> = OnceLock::new();
    *LIMIT.get_or_init(|| {
        let workers = worker_count(None, std::thread::available_parallelism().map_or(2, |n| n.get()));
        quiet_limit(std::env::var("VICTORY_PIPELINE_SLOW_QUIET").ok().as_deref(), workers, slow_limit())
    })
}

fn quiet_limit(asked: Option<&str>, workers: usize, slow: usize) -> usize {
    match asked.map(str::trim) {
        Some("all") => workers.max(slow),
        Some("3/4") => (workers * 3 / 4).max(slow),
        _ => slow,
    }
}

const LONG_MS: u64 = 10_000;

struct Queue {
    /// Requested passes over the screen: before all others, and the only ones
    /// [`SCREEN_WORKERS`] take.
    screen: VecDeque<Arc<Pending>>,
    early: VecDeque<Arc<Pending>>,
    /// Those of the early ones known to take long, and how many of them are
    /// being made ([`slow_limit`]).
    slow: VecDeque<Arc<Pending>>,
    slow_now: usize,
    promotions_since_sweep: usize,
    requested: VecDeque<Arc<Pending>>,
    /// Early and slow pipelines being made ([`keep_free`]).
    unasked_now: usize,
    /// When a pipeline last went into a list other than the slow one.
    others_at: Option<Instant>,
    /// Compute ones being made that no draw asked for, and how many may be
    /// ([`compute_kept`]).
    early_compute_now: usize,
    early_compute_cap: usize,
    /// Non-early compute pipelines warmed strictly after `screen`/`requested`/
    /// `early`/`slow` drain, only while a warm library serves and host memory is
    /// not pressured.
    bg_compute: VecDeque<Arc<Pending>>,
    bg_compute_now: usize,
}

impl Queue {
    const fn new() -> Self {
        Self {
            screen: VecDeque::new(),
            early: VecDeque::new(),
            slow: VecDeque::new(),
            slow_now: 0,
            promotions_since_sweep: 0,
            requested: VecDeque::new(),
            unasked_now: 0,
            others_at: None,
            early_compute_now: 0,
            early_compute_cap: usize::MAX,
            bg_compute: VecDeque::new(),
            bg_compute_now: 0,
        }
    }

    /// How many slow pipelines may be made at once now.
    fn slow_cap(&self) -> usize {
        if self.others_at.is_none_or(|at| at.elapsed() >= QUIET) { quiet_slow_limit() } else { slow_limit() }
    }

    /// Queues an unrequested pipeline or promotes one queued at creation.
    /// Returns whether it is new to the queue, or `None` if nothing changed.
    fn push(&mut self, p: &Arc<Pending>, priority: u8) -> Option<bool> {
        let slow = slow_limit() != usize::MAX && super::library::slow(&p.key);
        self.push_as(p, priority, slow)
    }

    fn push_as(&mut self, p: &Arc<Pending>, priority: u8, slow: bool) -> Option<bool> {
        let prev = p.queue_state.load(Ordering::Relaxed);
        if prev >= priority {
            return None;
        }
        p.queue_state.store(priority, Ordering::Relaxed);
        if priority == REQUESTED || (priority == EARLY && !slow) {
            self.others_at = Some(Instant::now());
        }
        if priority == REQUESTED && p.waits_as_screen() {
            self.screen.push_back(p.clone());
        } else if priority == REQUESTED && p.depth_only {
            self.requested.push_front(p.clone());
        } else if priority == REQUESTED {
            self.requested.push_back(p.clone());
        } else if priority == BG_COMPUTE {
            self.bg_compute.push_back(p.clone());
        } else if slow {
            self.slow.push_back(p.clone());
        } else {
            self.early.push_back(p.clone());
        }
        if prev == EARLY || prev == BG_COMPUTE {
            self.promotions_since_sweep += 1;
        }
        Some(prev == NOT_QUEUED)
    }

    #[allow(dead_code)]
    fn pop(&mut self, screens_only: bool, slow_limit: usize) -> Option<Arc<Pending>> {
        self.pop_in(screens_only, false, slow_limit)
    }

    /// As [`Queue::pop`]; `asked_only`: of what draws are waiting on alone
    /// ([`asked_workers`]), never the early, slow, or background compute lists.
    fn pop_in(&mut self, screens_only: bool, asked_only: bool, slow_limit: usize) -> Option<Arc<Pending>> {
        let allow_bg = serving() && !crate::residency::pressured();
        self.pop_with_bg(screens_only, asked_only, slow_limit, allow_bg)
    }

    fn pop_with_bg(
        &mut self,
        screens_only: bool,
        asked_only: bool,
        slow_limit: usize,
        allow_bg: bool,
    ) -> Option<Arc<Pending>> {
        // Requested work can keep stale early/bg entries behind an unclaimed one.
        // Sweep on a worker, only after enough promotions to pay for this scan.
        let lower_slots = self.early.len() + self.slow.len() + self.bg_compute.len();
        if self.promotions_since_sweep != 0 && self.promotions_since_sweep >= lower_slots.div_ceil(2) {
            let early = |p: &Arc<Pending>| p.queue_state.load(Ordering::Relaxed) == EARLY;
            let bg = |p: &Arc<Pending>| p.queue_state.load(Ordering::Relaxed) == BG_COMPUTE;
            self.early.retain(early);
            self.slow.retain(early);
            self.bg_compute.retain(bg);
            self.promotions_since_sweep = 0;
        }
        // An early entry can have been promoted and claimed already.
        // While early compute ones hold all they may, a graphics one only.
        let compute_free = self.early_compute_now < self.early_compute_cap;
        let unclaimed = |list: &mut VecDeque<Arc<Pending>>| {
            if compute_free {
                return std::iter::from_fn(|| list.pop_front()).find(|p| p.queue_state.load(Ordering::Relaxed) == EARLY);
            }
            let at = list.iter().position(|p| p.graphics.is_some() && p.queue_state.load(Ordering::Relaxed) == EARLY)?;
            list.remove(at)
        };
        let mut p = self.screen.pop_front();
        let mut unasked = false;
        if p.is_none() && !screens_only {
            p = self.requested.pop_front();
            let free = keep_free() == 0 || self.unasked_now + keep_free() < GENERAL_WORKERS.load(Ordering::Relaxed);
            let mut early = p.is_none() && free && !asked_only;
            if early {
                p = unclaimed(&mut self.early);
                unasked = p.is_some();
            }
            if p.is_none() && free && !asked_only && self.slow_now < slow_limit {
                p = unclaimed(&mut self.slow);
                if let Some(p) = &p {
                    p.was_slow.store(true, Ordering::Relaxed);
                    self.slow_now += 1;
                    unasked = true;
                }
            }
            early &= p.is_some();
            if let Some(p) = p.as_ref().filter(|p| early && p.graphics.is_none() && self.early_compute_cap != usize::MAX) {
                p.was_early_compute.store(true, Ordering::Relaxed);
                self.early_compute_now += 1;
            }
            if p.is_none()
                && free
                && !asked_only
                && allow_bg
                && compute_free
                && self.bg_compute_now < BG_COMPUTE_CAP
            {
                p = std::iter::from_fn(|| self.bg_compute.pop_front())
                    .find(|p| p.queue_state.load(Ordering::Relaxed) == BG_COMPUTE);
                if let Some(p) = &p {
                    p.was_bg_compute.store(true, Ordering::Relaxed);
                    self.bg_compute_now += 1;
                    unasked = true;
                }
            }
        }
        let p = p?;
        if unasked && keep_free() > 0 {
            p.was_unasked.store(true, Ordering::Relaxed);
            self.unasked_now += 1;
        }
        p.queue_state.store(MAKING, Ordering::Relaxed);
        Some(p)
    }
}

static QUEUE: Mutex<Queue> = Mutex::new(Queue::new());
static AVAILABLE: Condvar = Condvar::new();

/// Start or promote work for a draw without waiting behind the entire early
/// list. Queue changes and worker claims happen under the same lock.
fn start(p: &Arc<Pending>, priority: u8) {
    if p.queue_state.load(Ordering::Relaxed) >= priority || p.retry_waits() {
        return;
    }
    if !workers() {
        if p.queue_state.swap(MAKING, Ordering::Relaxed) == NOT_QUEUED {
            p.make();
            register_evictable(p);
        }
        return;
    }
    let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(new) = queue.push(p, priority) {
        if new {
            PEAK.fetch_max(WAITING.fetch_add(1, Ordering::Relaxed) + 1, Ordering::Relaxed);
        }
        // (One woken could be a worker that takes passes over the screen
        // alone: it would leave the pipeline to nobody.)
        AVAILABLE.notify_all();
    }
}

/// `VICTORY_COMPUTE_KEEP=N`: compute pipelines no draw has asked for (early
/// and slow ones) take all workers but N, so that a compute one a dispatch
/// waits for finds a worker free; at least one stays open to them. In a cold
/// run the world stayed black for 245 s: early compute creates of 7 to 25 s
/// held every worker while CS_DepthCopy, a 1 ms create its dispatch asked
/// for, waited behind them. Off (0) by default.
fn compute_kept() -> usize {
    static N: OnceLock<usize> = OnceLock::new();
    *N.get_or_init(|| std::env::var("VICTORY_COMPUTE_KEEP").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0))
}

/// Workers that make passes over the screen alone, besides the others.
const SCREEN_WORKERS: usize = 2;

/// Workers that take any pipeline (not passes over the screen alone).
static GENERAL_WORKERS: AtomicUsize = AtomicUsize::new(0);

/// `VICTORY_PIPELINE_ASKED_WORKERS=n` (0 to 8, default 0): n workers more
/// that make only what a draw is waiting on (passes over the screen first,
/// then the rest asked for), never the early or slow lists. A pass over the
/// screen had waited 184.6 s behind 2,111 slow-list jobs that held every
/// worker, 15 to 41 s each.
fn asked_workers() -> usize {
    static N: OnceLock<usize> = OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("VICTORY_PIPELINE_ASKED_WORKERS")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(0)
            .min(8)
    })
}

fn next(screens_only: bool, asked_only: bool) -> Arc<Pending> {
    let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        let quiet = quiet_slow_limit() > slow_limit();
        let cap = if quiet { queue.slow_cap() } else { slow_limit() };
        if let Some(p) = queue.pop_in(screens_only, asked_only, cap) {
            return p;
        }
        if quiet || (!screens_only && !asked_only && !queue.bg_compute.is_empty()) {
            // (Woken again after QUIET: slow limit, serving(), or memory pressure may have cleared.)
            queue = AVAILABLE.wait_timeout(queue, QUIET).unwrap_or_else(|e| e.into_inner()).0;
        } else {
            queue = AVAILABLE.wait(queue).unwrap_or_else(|e| e.into_inner());
        }
    }
}

/// How many workers make pipelines: `asked` (`VICTORY_PIPELINE_WORKERS`, 1 to
/// 64), else two thirds of the logical processors, 2 to 16. They run below the
/// title's own threads, and a cold cache queues hundreds at once.
fn worker_count(asked: Option<usize>, processors: usize) -> usize {
    worker_count_for(asked, processors, false)
}

fn worker_count_for(asked: Option<usize>, processors: usize, limited_ram: bool) -> usize {
    match asked {
        Some(n) => n.clamp(1, 64),
        None if limited_ram => (processors * 3 / 4).clamp(2, 8),
        None => (processors * 2 / 3).clamp(2, 16),
    }
}

/// Starts the workers ([`worker_count`]) on first use.
fn workers() -> bool {
    static RUNNING: OnceLock<bool> = OnceLock::new();
    *RUNNING.get_or_init(|| {
        let mut running = false;
        crate::indirect::early();
        let workers = worker_count_for(
            std::env::var("VICTORY_PIPELINE_WORKERS")
                .ok()
                .and_then(|v| v.trim().parse().ok()),
            std::thread::available_parallelism().map_or(2, |n| n.get()),
            crate::residency::limited_host_ram(),
        );
        tracing::info!(workers, "pipeline workers");
        GENERAL_WORKERS.store(workers, Ordering::Relaxed);
        if compute_kept() > 0 {
            let cap = workers.saturating_sub(compute_kept()).max(1);
            tracing::info!(cap, "workers for compute pipelines no draw asked for (VICTORY_COMPUTE_KEEP)");
            QUEUE.lock().unwrap_or_else(|e| e.into_inner()).early_compute_cap = cap;
        }
        let screens = if screens_first() { SCREEN_WORKERS } else { 0 };
        for i in 0..workers + screens + asked_workers() {
            let screens_only = (workers..workers + screens).contains(&i);
            let asked_only = i >= workers + screens;
            let spawned = std::thread::Builder::new()
                .name(format!("victory-pipelines-{i}"))
                .spawn(move || {
                    use windows_sys::Win32::System::Threading::{
                        GetCurrentThread, GetCurrentThreadId, SetThreadPriority, THREAD_PRIORITY_NORMAL,
                    };
                    // Below the title's own threads (loading, recording),
                    // and the streaming one, which is below normal itself
                    // (`VICTORY_PIPELINE_LOWEST=0`: level with it, as before),
                    // except while a draw waits ([`boost`]).
                    if !screens_only {
                        crate::cores::keep_off_the_frames_cores("victory-pipelines");
                    }
                    // A worker for what draws wait on alone is never at the
                    // lowest: its maker word says so, as a screen worker's does.
                    let not_lowest = screens_only || asked_only;
                    let base = base_priority(not_lowest);
                    // SAFETY: plain calls on our own thread.
                    let me = unsafe { u64::from(GetCurrentThreadId()) } | (u64::from(not_lowest) << 32);
                    let set = |priority| {
                        // SAFETY: a plain call on our own thread.
                        unsafe { SetThreadPriority(GetCurrentThread(), priority) };
                    };
                    loop {
                        let p = next(screens_only, asked_only);
                        // Set at every pipeline: a waiting draw may have
                        // raised this thread during the last one ([`boost`]).
                        p.maker.store(me, Ordering::SeqCst);
                        let waited = p.waiters.load(Ordering::SeqCst) > 0;
                        if waited {
                            BOOSTED.fetch_add(1, Ordering::Relaxed);
                        }
                        set(if waited { THREAD_PRIORITY_NORMAL } else { base });
                        // (`LONG_MS` is the slow-list time for a worker to be held on the fast cores.)
                        let hold = crate::cores::hold_long_on_fast_cores()
                            && p.was_slow.load(Ordering::Relaxed)
                            && super::library::slow_ms(&p.key) >= LONG_MS;
                        if hold {
                            crate::cores::hold_on_fast_cores(true);
                        }
                        p.make();
                        register_evictable(&p);
                        p.maker.store(0, Ordering::SeqCst);
                        if hold {
                            crate::cores::hold_on_fast_cores(false);
                        }
                        let slow = p.was_slow.swap(false, Ordering::Relaxed);
                        let unasked = p.was_unasked.swap(false, Ordering::Relaxed);
                        let early_compute = p.was_early_compute.swap(false, Ordering::Relaxed);
                        let bg_compute = p.was_bg_compute.swap(false, Ordering::Relaxed);
                        if slow || unasked || early_compute || bg_compute {
                            let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
                            queue.slow_now -= usize::from(slow);
                            queue.unasked_now -= usize::from(unasked);
                            queue.early_compute_now -= usize::from(early_compute);
                            queue.bg_compute_now -= usize::from(bg_compute);
                            AVAILABLE.notify_all();
                        }
                        if WAITING.fetch_sub(1, Ordering::Relaxed) == 1 {
                            drained();
                        } else {
                            super::library::save_while_busy();
                        }
                    }
                });
            if let Err(e) = spawned {
                tracing::warn!(error = %e, "no pipeline worker");
            } else {
                running = true;
            }
        }
        let extra = loading::extra_workers(workers);
        if extra > 0 && running {
            crate::drivercache::note_loading_active(true);
            let mut spawned_extra = 0usize;
            for j in 0..extra {
                let res = std::thread::Builder::new()
                    .name(format!("victory-pipelines-load-{j}"))
                    .spawn(move || {
                        use windows_sys::Win32::System::Threading::{
                            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
                        };
                        // SAFETY: lowers only this temporary loading worker's priority.
                        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
                        while loading::still_loading() {
                            let has_room = crate::ram::sample().is_some_and(|s| {
                                loading::has_headroom(s.avail_phys, s.avail_commit)
                            });
                            let next_p = {
                                let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
                                if !loading::still_loading() {
                                    break;
                                }
                                if !has_room {
                                    let _ = AVAILABLE
                                        .wait_timeout(queue, Duration::from_millis(50));
                                    continue;
                                }
                                let cap = slow_limit();
                                match queue.pop_in(false, false, cap) {
                                    Some(p) => Some(p),
                                    None => {
                                        let _ = AVAILABLE
                                            .wait_timeout(queue, Duration::from_millis(50));
                                        continue;
                                    }
                                }
                            };
                            let Some(p) = next_p else {
                                continue;
                            };
                            p.make();
                            register_evictable(&p);
                            let slow = p.was_slow.swap(false, Ordering::Relaxed);
                            let unasked = p.was_unasked.swap(false, Ordering::Relaxed);
                            let early_compute = p.was_early_compute.swap(false, Ordering::Relaxed);
                            let bg_compute = p.was_bg_compute.swap(false, Ordering::Relaxed);
                            if slow || unasked || early_compute || bg_compute {
                                let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
                                queue.slow_now -= usize::from(slow);
                                queue.unasked_now -= usize::from(unasked);
                                queue.early_compute_now -= usize::from(early_compute);
                                queue.bg_compute_now -= usize::from(bg_compute);
                                AVAILABLE.notify_all();
                            }
                            if WAITING.fetch_sub(1, Ordering::Relaxed) == 1 {
                                drained();
                            }
                        }
                    });
                if res.is_ok() {
                    spawned_extra += 1;
                }
            }
            if spawned_extra > 0 {
                tracing::info!(
                    base = workers,
                    extra = spawned_extra,
                    "loading-phase PSO worker expansion active (VICTORY_LOADING_PSO_BOOST=1; shrinks on first gameplay frame)"
                );
            }
        }
        if let Some(every) = save_timer() {
            tracing::info!(secs = every.as_secs(), "pipeline library also saved on a timer");
            let saver = std::thread::Builder::new().name("victory-pipelines-save".into()).spawn(move || loop {
                std::thread::sleep(every);
                super::library::save(false);
            });
            if let Err(e) = saver {
                tracing::warn!(error = %e, "no pipeline library saver");
            }
        }
        running
    })
}

/// `VICTORY_LIBRARY_SAVE_TIMER_S=N`: the library is also saved every N
/// seconds (5 to 3600) on a thread of its own. The workers save only after a
/// pipeline is made, and the save when the queue runs dry is skipped inside
/// the 20 s window of the one before, so the last pipelines of a burst wait
/// for the next pipeline to be saved; with none made before the process ends
/// without an exit save, they are lost. A save with nothing added writes
/// nothing. Unset (the default): no timer.
fn save_timer() -> Option<Duration> {
    save_timer_from(std::env::var("VICTORY_LIBRARY_SAVE_TIMER_S").ok().as_deref())
}

fn save_timer_from(v: Option<&str>) -> Option<Duration> {
    let secs: u64 = v?.trim().parse().ok()?;
    (secs > 0).then(|| Duration::from_secs(secs.clamp(5, 3600)))
}

/// The most pipelines waiting at once since the workers last ran out.
static PEAK: AtomicU64 = AtomicU64::new(0);

/// Ends loading-phase PSO worker expansion when the first 3D world frame is
/// presented (`>= 500` draws) and wakes any parked temporary workers to exit.
pub(super) fn end_loading_phase() {
    if loading::mark_ended() {
        let _guard = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
        AVAILABLE.notify_all();
    }
}

/// The workers ran out of work: logged after a batch of 10 or more, and
/// the cache saved (at most every 20 s).
fn drained() {
    use super::library::{EARLY, LOADED, MADE};
    if PEAK.swap(0, Ordering::Relaxed) >= 10 {
        tracing::info!(
            made = MADE.load(Ordering::Relaxed),
            loaded = LOADED.load(Ordering::Relaxed),
            started_early = EARLY.load(Ordering::Relaxed),
            boosted = BOOSTED.load(Ordering::Relaxed),
            "host pipelines all made"
        );
    }
    super::refused::summary(false);
    super::library::save(false);
}

/// Pipelines backed by the on-disk `ID3D12PipelineLibrary` whose host
/// `ID3D12PipelineState` COM objects can be released when idle and reloaded on
/// demand (`VICTORY_PSO_EVICT`, default on).
static EVICTABLE: Mutex<Vec<std::sync::Weak<Pending>>> = Mutex::new(Vec::new());

fn register_evictable(p: &Arc<Pending>) {
    if !super::host::pso_evict_enabled() {
        return;
    }
    let Some(Some(host)) = p.made.get() else {
        return;
    };
    if !host.is_evictable() || p.evict_registered.swap(true, Ordering::Relaxed) {
        return;
    }
    EVICTABLE.lock().unwrap_or_else(|e| e.into_inner()).push(Arc::downgrade(p));
}

fn pso_idle_base_secs() -> u64 {
    static SECS: OnceLock<u64> = OnceLock::new();
    *SECS.get_or_init(|| {
        std::env::var("VICTORY_PSO_IDLE_S")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map_or(120, |s| s.clamp(15, 3600))
    })
}

/// Pure `(drawn_idle_ms, unasked_idle_ms)` eviction thresholds by host RAM
/// pressure zone: early-preloaded pipelines never actually drawn are released
/// far sooner than actively-drawn pipelines, and `Yellow`/`Red` RAM pressure
/// tightens both windows automatically.
pub(super) fn pso_idle_thresholds_ms(zone: crate::host::MemoryZone, base_idle_s: u64) -> (u64, u64) {
    let base_s = base_idle_s.clamp(15, 3600);
    match zone {
        crate::host::MemoryZone::Green => (base_s * 1_000, (base_s / 4).clamp(20, 45) * 1_000),
        crate::host::MemoryZone::Yellow => ((base_s / 2).clamp(20, 45) * 1_000, 15_000),
        crate::host::MemoryZone::Red => (15_000, 5_000),
    }
}

/// Pure eviction gate: returns `(evict_drawn, evict_unasked)` deciding which
/// idle disk-backed PSOs `evict_idle_psos()` should release this sweep.
///
/// On `>= 16 GiB`-class GPUs (DXGI budget `>= 14 GiB`) unless VRAM hits true
/// `VramZone::Red` (`>= 94%` used) or host commit is exhausted (`critical_commit`),
/// keeps 100% of `drawn` PSOs pinned (`evict_drawn = false` -> zero 60-74 ms
/// driving/panning reload hitches even during soft `VramZone::Yellow` 86% dips!),
/// while ALWAYS allowing `unasked` (never-drawn startup preloaded) PSOs to evict
/// (`evict_unasked = true`, reclaiming ~4,200 idle startup PSOs = `-1.1 to -1.3 GB`
/// System Commit and `-115 to -200 MB` VRAM). If a never-seen PSO is later
/// encountered, `LoadPipeline` reloads it once in ~3 ms and sets `drawn = true`
/// so it stays pinned thereafter.
pub(super) fn should_evict_psos(
    zone: crate::host::MemoryZone,
    explicit_idle_s: bool,
    critical_commit: bool,
    vram_budget_bytes: Option<u64>,
    vram_zone: crate::host::VramZone,
) -> (bool, bool) {
    const HIGH_VRAM_BUDGET: u64 = 14 << 30;
    if explicit_idle_s || critical_commit || vram_zone == crate::host::VramZone::Red {
        return (true, true);
    }
    if vram_budget_bytes.is_some_and(|b| b >= HIGH_VRAM_BUDGET) {
        return (false, true);
    }
    (zone != crate::host::MemoryZone::Green, true)
}

/// Releases up to `256` idle disk-backed `ID3D12PipelineState` COM objects per
/// 1 s host sweep, keeping startup/world-entry preloads warm for the first 10 s
/// of world play. Inspired by `larp`'s disk-backed PSO eviction & drawn-set
/// residency design.
pub(crate) fn evict_idle_psos() {
    const MAX_PER_SWEEP: usize = 256;
    const WORLD_GRACE: Duration = Duration::from_secs(10);
    const UNASKED_HIGH_VRAM_IDLE_MS: u64 = 15_000;
    if !super::host::pso_evict_enabled() {
        return;
    }
    if crate::world_since().is_none_or(|since| since.elapsed() < WORLD_GRACE) {
        return;
    }
    let (zone, _) = crate::host::ram_watermark();
    let vram = crate::host::host().and_then(|h| h.video_memory());
    let vram_budget = vram.map(|[budget, ..]| budget);
    let vram_zone = crate::host::vram_zone(vram);
    let critical = crate::residency::critical_commit();
    let (evict_drawn, evict_unasked) = should_evict_psos(
        zone,
        std::env::var_os("VICTORY_PSO_IDLE_S").is_some(),
        critical,
        vram_budget,
        vram_zone,
    );
    if !evict_drawn && !evict_unasked {
        return;
    }
    let (mut drawn_idle_ms, mut unasked_idle_ms) = pso_idle_thresholds_ms(zone, pso_idle_base_secs());
    if !evict_drawn {
        drawn_idle_ms = u64::MAX;
        unasked_idle_ms = UNASKED_HIGH_VRAM_IDLE_MS;
    }
    if !evict_unasked {
        unasked_idle_ms = u64::MAX;
    }
    let now_ms = crate::host::now_ms();
    let mut list = EVICTABLE.lock().unwrap_or_else(|e| e.into_inner());
    if list.is_empty() {
        return;
    }
    let mut evicted_now = 0usize;
    let mut i = 0usize;
    while i < list.len() {
        let Some(p) = list[i].upgrade() else {
            list.swap_remove(i);
            continue;
        };
        if evicted_now < MAX_PER_SWEEP
            && let Some(Some(host)) = p.made.get()
            && host.try_evict(now_ms, drawn_idle_ms, unasked_idle_ms)
        {
            evicted_now += 1;
        }
        i += 1;
    }
    drop(list);
    if evicted_now > 0 {
        let total = super::library::EVICTED.load(Ordering::Relaxed);
        static LOGGED_AT: AtomicU64 = AtomicU64::new(0);
        let prev = LOGGED_AT.load(Ordering::Relaxed);
        if (prev == 0 || total >= prev.saturating_add(500))
            && LOGGED_AT.compare_exchange(prev, total, Ordering::Relaxed, Ordering::Relaxed).is_ok()
        {
            tracing::info!(
                evicted_now,
                evicted_total = total,
                resident = super::library::RESIDENT.load(Ordering::Relaxed),
                reloaded = super::library::RELOADED.load(Ordering::Relaxed),
                zone = ?zone,
                "idle disk-backed PSOs released to pipeline library (VICTORY_PSO_EVICT=1)"
            );
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/pipeline/make.rs"]
mod tests;
