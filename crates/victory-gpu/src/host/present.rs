//! Swap chain, presenter, `present_planes`, frame-time `Meter` / `FrameTimes`,
//! and title-window discovery extracted from `host.rs`.

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, RECT};
use windows::core::{Interface, PCWSTR, w};

use super::*;

/// The number of back buffers in the swap chain.
///
/// 8 buffers prevent buffer starvation in DXGI flip-discard mode when
/// multi-frame generation (up to 6X) presents multiple synthesized frames per
/// engine frame.
pub const BUFFERS: u32 = 8;

/// The swap chain and whether making or resizing it may be tried now: a
/// desktop can become presentable again, and DXGI calls during an outage
/// are throttled to one a second.
#[derive(Default)]
pub(super) struct Presentation {
    pub(super) presenter: Option<Presenter>,
    pub(super) retry: SwapChainRetry,
}

#[derive(Default)]
pub(super) struct SwapChainRetry {
    pub(super) next_attempt: Option<Instant>,
}

impl SwapChainRetry {
    /// `Some(result)` when the call may be made now (a failed call waits a
    /// second before the next), `None` while it may not.
    pub(super) fn attempt<T, E>(
        &mut self,
        now: Instant,
        operation: impl FnOnce() -> Result<T, E>,
    ) -> Option<Result<T, E>> {
        if self.next_attempt.is_some_and(|next| now < next) {
            return None;
        }
        let result = operation();
        self.next_attempt = result.is_err().then(|| now + Duration::from_secs(1));
        Some(result)
    }
}

pub(super) struct Presenter {
    pub(super) swap_chain: IDXGISwapChain3,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) format: DXGI_FORMAT,
    pub(super) copy: HostList,
    /// With presents sent ahead ([`late_free_present`]): a list for each
    /// present in the air, and the submission it last flew as (it is used
    /// again once that one has finished).
    pub(super) ahead: Vec<(HostList, u64)>,
    pub(super) hwnd: HWND,
    pub(super) meter: Meter,
    pub(super) composer: Option<crate::compose::Composer>,
    /// Draws a single packed-float plane into the FP16 swap chain
    /// (R11G11B10_FLOAT, R9G9B9E5); made at the first such present.
    pub(super) single: Option<crate::compose::Composer>,
    /// Launcher-controlled performance HUD overlay (Scheme A compact card).
    pub(super) hud: hud::Hud,
    /// Optional direct GPU back-buffer video recorder (`VICTORY_GPU_RECORD`).
    pub(super) recorder: recorder::GpuRecorder,
    /// The swap chain lets a frame be shown at once ([`tearing`]): its flags, kept for
    /// ResizeBuffers, which may not change them.
    pub(super) tearing: bool,
    /// Presents ask for that; off for the rest of the run once one such present is refused.
    pub(super) presents_tearing: bool,
    /// A refused present was logged.
    pub(super) present_refused: bool,
    /// Two-stage present gate statistics (`VICTORY_PRESENT_GATE`).
    pub(super) gate_stats: crate::frame::GateStats,
    /// Last time `gate_stats.report()` ran.
    pub(super) gate_logged: std::time::Instant,
}

/// Whether the swap chain lets a frame be shown as soon as it is presented, not at the screen's
/// next refresh (`DXGI_FEATURE_PRESENT_ALLOW_TEARING`; `VICTORY_TEARING=0`: not). Without it a
/// window in front, which Windows then shows without its compositor ("independent flip"), had
/// each frame wait for a refresh with two buffers: frame times rounded up to whole refreshes,
/// about 2 fps fewer than the same window behind another (2026-11-28). On a G-SYNC or FreeSync
/// screen nothing tears; on others a frame may.
pub(super) fn tearing(factory: &IDXGIFactory2) -> bool {
    if std::env::var("VICTORY_TEARING").is_ok_and(|v| v.trim() == "0") {
        return false;
    }
    let Ok(factory) = factory.cast::<IDXGIFactory5>() else { return false };
    let mut allowed = windows::core::BOOL(0);
    // SAFETY: a BOOL-sized answer for this feature.
    let asked = unsafe {
        factory.CheckFeatureSupport(
            DXGI_FEATURE_PRESENT_ALLOW_TEARING,
            (&raw mut allowed).cast(),
            size_of_val(&allowed) as u32,
        )
    };
    asked.is_ok() && allowed.as_bool()
}

/// The swap chain's flags for [`tearing`].
pub(super) fn chain_flags(tearing: bool) -> DXGI_SWAP_CHAIN_FLAG {
    if tearing { DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING } else { DXGI_SWAP_CHAIN_FLAG(0) }
}

/// The frame rate, shown in the window's caption every second and logged
/// every few seconds.
/// The frame rate the meter last counted, in tenths of a frame a second (0: none yet): for the
/// line at the top of the picture (`menu.rs`).
pub(crate) static METER_FPS_TENTHS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
pub(crate) static LAST_DXGI_PRESENT_US: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Logs how even the frames since the last line were: the median, the 95th
/// and 99th percentile and the longest interval between presents, and how
/// many took over 50 and over 100 ms (a frame rate of 30 with every frame
/// at 33 ms plays smoothly; one with frames of 20 and 80 ms stutters).
pub(super) fn frame_times_line(intervals: &mut Vec<f32>) -> Option<(usize, f32, f32, f32, f32)> {
    if intervals.is_empty() {
        return None;
    }
    intervals.sort_unstable_by(f32::total_cmp);
    let at = |q: f32| intervals[((intervals.len() - 1) as f32 * q).round() as usize];
    let over = |ms: f32| intervals.iter().filter(|&&t| t > ms).count();
    let count = intervals.len();
    let (p50, p95, p99, max) = (at(0.5), at(0.95), at(0.99), intervals[count - 1]);
    tracing::info!(
        target: "victory_gpu::frame_times",
        "frame times: {} frames, median {:.1} ms, p95 {:.1}, p99 {:.1}, longest {:.1}; {} over 50 ms, {} over 100 ms",
        count,
        p50,
        p95,
        p99,
        max,
        over(50.0),
        over(100.0)
    );
    intervals.clear();
    Some((count, p50, p95, p99, max))
}

pub(super) struct Meter {
    pub(super) frame_log: Option<frame_log::FrameLog>,
    pub(super) frame_view_csv: Option<frame_log::FrameViewCsv>,
    pub(super) since: std::time::Instant,
    pub(super) frames: u32,
    #[cfg(feature = "diagnostics")]
    pub(super) copy_stats_frames: u64,
    /// Every presented frame's length since the last long `frame times` line (diagnostics: for
    /// the percentiles of `scripts\bench.ps1`), taken from [`Meter::intervals`].
    #[cfg(feature = "diagnostics")]
    pub(super) each: FrameTimes,
    pub(super) drawn: u64,
    /// Total draws at the previous presented frame (for 3D world first-frame
    /// `>= 500` draws detection to end loading-phase PSO worker expansion).
    pub(super) drawn_prev: u64,
    /// Previous `SUBMISSION_US[1]` snapshot for per-frame GPU wait delta.
    pub(super) reflex_prev_gpu_us: u64,
    /// Most recent 1 Hz estimated active GPU time per frame (us) for Reflex
    /// CPU-bound auto-pause (`note_reflex_gpu_busy`).
    pub(super) last_gpu_us: Option<u64>,
    pub(super) logged: std::time::Instant,
    /// Presents counted over the same reporting window as failed table binds.
    pub(super) table_slot_frames: u64,
    /// The last present counted, and the intervals between presents since
    /// the last frame-rate line, in ms: what the average hides (stutter).
    pub(super) last: std::time::Instant,
    pub(super) seen_present: bool,
    pub(super) window: u64,
    pub(super) budget: pacing::Window,
    pub(super) samples: Option<Vec<u128>>,
    pub(super) intervals: Vec<f32>,
    /// The caption the window had, once read.
    pub(super) caption: Option<Vec<u16>>,
}

/// The length of each presented frame, in tenths of a millisecond (diagnostics builds):
/// the 5-second line has one second's average, the percentiles need every frame. Frames
/// the title presents, so with frame generation these are the rendered ones. Filled from the
/// intervals the meter measures for [`frame_times_line`], not by a clock of its own.
#[cfg(feature = "diagnostics")]
#[derive(Default)]
pub(super) struct FrameTimes {
    pub(super) since: Option<std::time::Instant>,
    pub(super) each: Vec<u32>,
    /// Frames past [`FrameTimes::MAX`], not kept.
    pub(super) lost: u64,
}

#[cfg(feature = "diagnostics")]
impl FrameTimes {
    pub(super) const MAX: usize = 50_000;

    /// The intervals between presents the meter measured (milliseconds), taken before it
    /// sorts and clears them.
    pub(super) fn add(&mut self, intervals: &[f32]) {
        self.since.get_or_insert_with(std::time::Instant::now);
        for ms in intervals {
            if self.each.len() < Self::MAX {
                // (rounded up to a tenth, as the line says)
                let tenths = (ms * 10.0).ceil().max(0.0);
                self.each.push(tenths as u32);
            } else {
                self.lost += 1;
            }
        }
    }

    /// The `frame times` line of the frames since the last one, and starts again. Read by
    /// `scripts\bench.ps1`: `each (0.1 ms): <lengths in tenths of a millisecond>`.
    pub(super) fn line(&mut self) {
        let each = std::mem::take(&mut self.each);
        let started = self.since.replace(std::time::Instant::now());
        let seconds = started.map_or(0.0, |s| s.elapsed().as_secs_f64());
        let lost = std::mem::take(&mut self.lost);
        if each.is_empty() {
            return;
        }
        let mut sorted = each.clone();
        sorted.sort_unstable();
        let tenth = |i: usize| f64::from(sorted[i]) / 10.0;
        let list: Vec<String> = each.iter().map(u32::to_string).collect();
        tracing::info!(
            target: "victory_gpu::framelog",
            "frame times: {} frames in {seconds:.1} s ({lost} not kept): shortest {:.1} ms, median {:.1}, longest {:.1}; each (0.1 ms): {}",
            each.len(),
            tenth(0),
            tenth(sorted.len() / 2),
            tenth(sorted.len() - 1),
            list.join(" ")
        );
    }
}

impl Drop for Meter {
    fn drop(&mut self) { self.report_budget(); }
}

impl Meter {
    pub(super) fn new() -> Self {
        let now = std::time::Instant::now();
        let drawn = crate::draw::drawn();
        Meter {
            frame_log: frame_log::FrameLog::open(now, drawn),
            frame_view_csv: frame_log::FrameViewCsv::open(now),
            since: now,
            frames: 0,
            #[cfg(feature = "diagnostics")]
            copy_stats_frames: 0,
            #[cfg(feature = "diagnostics")]
            each: FrameTimes::default(),
            drawn,
            drawn_prev: drawn,
            reflex_prev_gpu_us: 0,
            last_gpu_us: None,
            logged: now,
            table_slot_frames: 0,
            last: now,
            seen_present: false,
            window: 0,
            budget: pacing::Window::default(),
            samples: std::env::var_os("VICTORY_FRAME_SAMPLES").filter(|v| v == "1").map(|_| Vec::new()),
            intervals: Vec::with_capacity(512),
            caption: None,
        }
    }

    pub(super) fn report_budget(&mut self) {
        let w = std::mem::take(&mut self.budget);
        if w.attempts == 0 { return; }
        self.window += 1;
        let window = self.window;
        tracing::info!("present budget: window={window} intervals={} elapsed_ns={} over_60hz={} over_30hz={} attempts={} refused_attempts={} retried={} accepted={} status={} failed={}",
            w.intervals, w.elapsed_ns, w.over_60hz, w.over_30hz, w.attempts, w.refused_attempts,
            w.retried, w.accepted, w.status, w.failed);
        if let Some(samples) = &mut self.samples {
            tracing::info!("present intervals ns: window={window} {samples:?}");
            samples.clear();
        }
    }

    /// Whether the next frame counted makes the frame-rate line.
    pub(super) fn line_due(&self) -> bool {
        self.since.elapsed() >= std::time::Duration::from_secs(1)
    }

    /// Counts a presented frame.
    pub(super) fn frame(&mut self, hwnd: HWND, first: i32, retry: Option<i32>) {
        crate::pipeline::presented();
        #[cfg(feature = "diagnostics")]
        tracing::debug!(target: "victory_gpu::frame", token = crate::frame::current(), "present");
        #[cfg(feature = "diagnostics")]
        crate::copystat::presented();
        // Launch time as the player sees it: from the process's creation,
        // which is before anything of ours runs.
        static FIRST: std::sync::Once = std::sync::Once::new();
        FIRST.call_once(|| {
            use windows_sys::Win32::Foundation::FILETIME;
            use windows_sys::Win32::System::SystemInformation::GetSystemTimeAsFileTime;
            use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
            let zero = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
            let (mut created, mut exited, mut kernel, mut user, mut now) = (zero, zero, zero, zero, zero);
            // SAFETY: our own process and valid out pointers.
            let ok = unsafe {
                GetSystemTimeAsFileTime(&mut now);
                GetProcessTimes(GetCurrentProcess(), &mut created, &mut exited, &mut kernel, &mut user)
            } != 0;
            let ticks = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
            if ok {
                let ms = ticks(now).saturating_sub(ticks(created)) / 10_000;
                tracing::info!(ms, "first frame presented");
            }
        });
        self.frames += 1;
        crate::cardmeter::collect();
        self.table_slot_frames += 1;
        #[cfg(feature = "diagnostics")]
        {
            self.copy_stats_frames += 1;
        }
        let now = std::time::Instant::now();
        let cur_drawn = crate::draw::drawn();
        if cur_drawn.saturating_sub(self.drawn_prev) >= 500 {
            crate::pipeline::end_loading_phase();
        }
        self.drawn_prev = cur_drawn;
        if let Some(log) = &mut self.frame_log
            && let Err(error) = log.present(now, cur_drawn)
        {
            tracing::warn!(%error, "stopped writing frame CSV");
            self.frame_log = None;
        }
        if let Some(csv) = &mut self.frame_view_csv
            && let Err(error) = csv.present(now)
        {
            tracing::warn!(%error, "stopped writing VICTORY_FRAME_CSV");
            self.frame_view_csv = None;
        }
        let elapsed_frame = now - self.last;
        let interval = self.seen_present.then_some(elapsed_frame);
        if self.seen_present {
            let frame_us = elapsed_frame.as_micros() as u64;
            let sub_gpu_now = SUBMISSION_US[1].load(Ordering::Relaxed);
            let gpu_wait_us = sub_gpu_now.saturating_sub(self.reflex_prev_gpu_us);
            self.reflex_prev_gpu_us = sub_gpu_now;
            let gpu_us = self.last_gpu_us.unwrap_or(gpu_wait_us);
            let busy_pct = (gpu_us.saturating_mul(100) / frame_us.max(1)).min(100);
            crate::streamline::note_reflex_gpu_busy(busy_pct, gpu_wait_us);
        }
        self.seen_present = true;
        self.budget.observe(interval, first, retry);
        if let (Some(dt), Some(samples)) = (interval, &mut self.samples) {
            samples.push(dt.as_nanos());
        }
        self.intervals.push(elapsed_frame.as_secs_f32() * 1000.0);
        self.last = now;
        let elapsed = self.since.elapsed();
        if elapsed < std::time::Duration::from_secs(1) {
            return;
        }
        #[cfg(feature = "diagnostics")]
        self.each.add(&self.intervals);
        let ft = frame_times_line(&mut self.intervals);
        self.report_budget();
        static TRACE_MEMORY: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
            std::env::var_os("VICTORY_MEMORY_TRACE").is_some_and(|v| v == "1")
        });
        if *TRACE_MEMORY {
            let (resident, committed) = hud::process_memory();
            tracing::info!(
                process_resident_mib = resident >> 20,
                process_commit_mib = committed >> 20,
                physical_free_mib = crate::residency::physical_free() >> 20,
                "frame memory sample"
            );
            if let Some(host) = host() {
                host.log_video_memory("with the frame memory sample");
            }
        }
        let drawn = crate::draw::drawn();
        let frames = f64::from(self.frames);
        let fps = frames / elapsed.as_secs_f64();
        let ms = elapsed.as_secs_f64() * 1000.0 / frames;
        METER_FPS_TENTHS.store((fps * 10.0).round() as u32, Ordering::Relaxed);
        let draws = (drawn - self.drawn) as f64 / frames;
        (self.since, self.frames, self.drawn) = (std::time::Instant::now(), 0, drawn);
        // Of a frame, ms preparing submissions and ms waiting for the GPU.
        let [cpu, gpu] = [0, 1].map(|i| {
            SUBMISSION_US[i].swap(0, Ordering::Relaxed) as f64 / 1000.0 / frames
        });
        self.reflex_prev_gpu_us = 0;
        let [copy_ms, copy_mb, texture_ms, texture_mb] = [0, 1, 2, 3].map(|i| {
            let scale = if i % 2 == 0 { 1e3 } else { 1e6 };
            PREPARING[i].swap(0, Ordering::Relaxed) as f64 / scale / frames
        });
        let [back_ms, back_mb] = [0, 1].map(|i| {
            COPY_BACK[i].swap(0, Ordering::Relaxed) as f64 / [1e3, 1e6][i] / frames
        });
        let dropped = crate::draw::take_dropped() as f64 / frames;
        let indirect = crate::list::take_indirect() as f64 / frames;
        let left_out = crate::pipeline::take_left_out() as f64 / frames;
        let mesh_largest = MESH_GROUPS[0].swap(0, Ordering::Relaxed);
        let mesh_groups = MESH_GROUPS[1].swap(0, Ordering::Relaxed) as f64 / frames;
        let refused = BUDGET_NOTES[0].swap(0, Ordering::Relaxed) as f64 / frames;
        let biggest = BUDGET_NOTES[1].swap(0, Ordering::Relaxed);
        tracing::info!(
            "indirect mesh dispatches: the largest group count asked for {mesh_largest} (run: at most 65535), {mesh_groups:.0} groups asked per frame; {refused:.2} indirect records a frame ran empty for want of their list's budget (2^27), the largest cost of one {biggest} (0: under 2^22)"
        );
        crate::shadow::exact_line(frames);
        crate::descriptor::sync_line(frames);
        late_line(frames);
        crate::queue::behind_line(frames);
        crate::streamline::line(frames);
        crate::resource::slot_evict_line();
        let cc = card_clock_line(frames, ms);
        let gpu_gap_ms = cc.gpu_gap_ms;
        let gpu_gap_behind_ms = cc.gpu_gap_behind_ms;
        let card_gpu_ms = crate::cardmeter::line(frames);
        let est_gpu_ms = card_gpu_ms.unwrap_or_else(|| (ms - gpu_gap_ms).max(0.0));
        self.last_gpu_us = Some((est_gpu_ms * 1000.0).round() as u64);
        crate::shadow::back_line(frames);
        let (cpu_submit_ms, refreshes_ms, card_copies_ms) = submit_split_line(frames);
        if let Some(csv) = &mut self.frame_view_csv {
            let vram_used_mb = host()
                .and_then(|h| h.video_memory())
                .map_or(0, |[_, used, ..]| used >> 20);
            let (_, commit_bytes) = hud::process_memory();
            csv.update_telemetry(
                card_gpu_ms.unwrap_or(f64::NAN),
                cpu_submit_ms,
                vram_used_mb,
                commit_bytes >> 20,
            );
        }
        let xfer_up_ms = refreshes_ms + card_copies_ms;
        if let Some((n, p50, p95, p99, max)) = ft {
            let gpu_busy_str = card_gpu_ms.map_or_else(|| "n/a".to_owned(), |v| format!("{v:.1}"));
            let gpu_util_str = match card_gpu_ms {
                Some(eff_gpu_ms) if p50 > 0.0 => {
                    format!("{:.0}", ((eff_gpu_ms / f64::from(p50)) * 100.0).min(100.0))
                }
                _ => "n/a".to_owned(),
            };
            let bottleneck = match card_gpu_ms {
                Some(eff_gpu_ms) if cpu_submit_ms >= eff_gpu_ms * 1.15 => "cpu_submit",
                Some(eff_gpu_ms) if eff_gpu_ms >= cpu_submit_ms * 1.15 => "gpu",
                Some(_) => "balanced",
                None => "unknown",
            };
            tracing::info!(
                target: "victory_gpu::perf",
                frames = n,
                fps = format_args!("{fps:.1}"),
                ft_p50_ms = format_args!("{p50:.1}"),
                ft_p95_ms = format_args!("{p95:.1}"),
                ft_p99_ms = format_args!("{p99:.1}"),
                ft_max_ms = format_args!("{max:.1}"),
                cpu_submit_ms = format_args!("{cpu_submit_ms:.1}"),
                refreshes_ms = format_args!("{refreshes_ms:.1}"),
                card_copies_ms = format_args!("{card_copies_ms:.1}"),
                xfer_up_ms = format_args!("{xfer_up_ms:.1}"),
                cpu_back_ms = format_args!("{back_ms:.1}"),
                gpu_busy_ms = %gpu_busy_str,
                gpu_gap_ms = format_args!("{gpu_gap_ms:.1}"),
                gpu_gap_behind_ms = format_args!("{gpu_gap_behind_ms:.1}"),
                dxgi_present_ms = format_args!("{:.2}", cc.dxgi_present_ms),
                gpu_gap_fg_present_overlap_ms = format_args!("{:.2}", cc.gpu_gap_fg_present_overlap_ms),
                gpu_gap_behind_fg_overlap_ms = format_args!("{:.2}", cc.gpu_gap_behind_fg_overlap_ms),
                gpu_wait_ms = format_args!("{gpu:.1}"),
                gpu_util_pct = %gpu_util_str,
                bottleneck,
                "perf summary"
            );
        }
        fresh_open_line(frames);
        crate::mesh_rest::line(frames);
        crate::heap_marks::line(frames);
        #[cfg(feature = "diagnostics")]
        split_line(frames);
        {
            let [passes, pieces, compares] = [0, 1, 2].map(|i| CARD_PASSES[i].swap(0, Ordering::Relaxed) as f64 / frames);
            let wc_left = crate::shadow::WC_LEFT.swap(0, Ordering::Relaxed) as f64 / 1e6 / frames;
            let gpu_ro_left = crate::shadow::GPU_RO_LEFT.swap(0, Ordering::Relaxed) as f64 / 1e6 / frames;
            if passes + compares + wc_left + gpu_ro_left > 0.0 {
                tracing::info!(
                    "our passes over copies in the card's memory per frame: {passes:.0} hash passes over {pieces:.0} pieces after \
                     ranges were sent up (VICTORY_CARD_REHASH_RUNS=1 joins them: now {}), {compares:.0} compare passes; \
                     {wc_left:.1} MB declared written in write-combined memory left on the card (VICTORY_WC_NO_BACK); \
                     {gpu_ro_left:.1} MB declared written in GPU-read-only memory clipped",
                    if rehash_runs() { "on" } else { "off" }
                );
            }
        }
        {
            let [own, asking, still, all] =
                [0, 1, 2, 3].map(|i| crate::texture::REFRESH_WAITS[i].swap(0, Ordering::Relaxed) as f64 / 1000.0 / frames);
            if all >= 1.0 {
                tracing::info!(
                    "texture refreshes per frame, all threads: {all:.1} ms, of them {own:.1} ms waiting for a texture another thread \
                     is refreshing, {asking:.1} ms asking the write watch and the guards, {still:.1} ms waiting for title memory to \
                     hold still (the runtime remapping it); the rest is reading, hashing and detiling"
                );
            }
            let [cpu_us, cpu_bytes, cpu_textures] =
                [0, 1, 2].map(|i| crate::texture::DETILED[i].swap(0, Ordering::Relaxed) as f64 / frames);
            let modes: Vec<String> = crate::texture::BY_MODE
                .iter()
                .enumerate()
                .filter_map(|(mode, bytes)| {
                    let mb = bytes.swap(0, Ordering::Relaxed) as f64 / frames / 1e6;
                    (mb >= 0.05).then(|| format!("{} {mb:.1}", victory_formats::texture::Swizzle(mode as u32).name()))
                })
                .collect();
            if cpu_bytes > 0.0 {
                tracing::info!(
                    "texture detiling per frame: on the PC {:.2} ms for {:.1} MB ({cpu_textures:.1} textures); \
                     MB by swizzle mode: {}",
                    cpu_us / 1e3,
                    cpu_bytes / 1e6,
                    modes.join(", ")
                );
            }
            let [through, left, filled, short] =
                [0, 1, 2, 3].map(|i| crate::texture::UNLOCKED[i].swap(0, Ordering::Relaxed) as f64 / frames);
            if through + left + filled > 0.0 {
                tracing::info!(
                    "texture refreshes that did not wait for title memory to hold still, per frame (VICTORY_TEXTURE_NO_WAIT=1): \
                     {through:.1} read through the kernel, {left:.1} left for the next refresh (a page was not there), \
                     {filled:.1} first fillings from the pages there, {short:.1} of them \
                     with less than was mapped (looked at again)"
                );
            }
            let [read, waited] =
                [0, 1].map(|i| crate::texture::EXACT_UNLOCKED[i].swap(0, Ordering::Relaxed) as f64 / frames);
            if read + waited > 0.0 {
                tracing::info!(
                    "exact texture refreshes (uploads before a bake) that found title memory being remapped, per frame: \
                     {read:.1} read whole through the kernel without waiting, {waited:.1} waited (a page was not there)"
                );
            }
        }
        {
            let [copies, joined] = [0, 1].map(|i| COPIES_JOINED[i].swap(0, Ordering::Relaxed) as f64 / frames);
            if copies > 0.0 {
                tracing::info!(
                    "title buffer copies recorded per frame: {copies:.0}, of them {joined:.0} continue the one before \
                     (VICTORY_JOIN_COPIES=1 makes those one copy with it: now {})",
                    if join_copies() { "on" } else { "off" }
                );
            }
        }
        // Passes over the heap's buffer views for shaders that pick them by index.
        let picked = crate::draw::HEAP_BUFFER_PASSES.swap(0, Ordering::Relaxed) as f64 / frames;
        let picked_ms =
            crate::draw::HEAP_BUFFER_MICROS.swap(0, Ordering::Relaxed) as f64 / 1e3 / frames;
        // Copies between depth textures and their colour twins, each way.
        let [twin_to_depth, twin_to_colour] =
            [2, 3].map(|i| crate::resource::TWINS[i].swap(0, Ordering::Relaxed) as f64 / frames);
        // Depth planes drawn from their twins.
        let planes = crate::resource::PLANES[0].swap(0, Ordering::Relaxed) as f64 / frames;
        // Copies in the card's memory (`crate::shadow::cards`).
        let card = crate::shadow::card_stats();
        #[cfg(feature = "diagnostics")]
        let slow = crate::watch::slow_asks();
        // Over the same frames as the counts above.
        #[cfg(feature = "diagnostics")]
        let drops = crate::pipeline::take_drops();
        if self.logged.elapsed() >= std::time::Duration::from_secs(5) {
            self.logged = std::time::Instant::now();
            #[cfg(feature = "diagnostics")]
            self.each.line();
            crate::procmem::line();
            crate::hostmem::second();
            let table_slot_drops = crate::draw::take_table_slot_drops();
            let table_slot_frames = std::mem::take(&mut self.table_slot_frames);
            let table_slot_drops_per_frame = table_slot_drops as f64 / table_slot_frames as f64;
            tracing::info!(
                "placed texture views: {} writes of another view of the texture a slot showed (it kept the old view until the new was made)",
                crate::descriptor::host::KEPT_VIEWS.load(Ordering::Relaxed)
            );
            crate::tiles::status();
            {
                let [queued, due, away, partly, oldest, again] =
                    [0, 1, 2, 3, 4, 5].map(|i| crate::draw::HEAP_TEXTURES_QUEUE[i].load(Ordering::Relaxed));
                let [same, parts, tails] =
                    [0, 1, 2].map(|i| crate::draw::HEAP_TEXTURES_PARTLY[i].load(Ordering::Relaxed));
                tracing::info!(
                    "textures picked by index, the queue: {queued} slots, {due} of them due (the oldest not uploaded yet written \
                     {oldest} frames ago), {away} waiting for their memory, {partly} uploaded in part, {again} uploaded whole and \
                     waiting to be looked at again; since the start: {} slots found uploaded already by \
                     the draws that read them through tables, {} writes of tables' slots (due some frames later), {} slots taken out \
                     as read through a table, {parts} uploads of textures not all mapped ({tails} of them without their first page), \
                     {same} looks that found no more mapped; {} slots made stale by a newer view of other memory there, \
                     {} ranges of memory mapped, unmapped or written under texture views ({} evicted from history), {} slots made due by them, \
                     {} made slots found unmapped and made null",
                    crate::draw::HEAP_TEXTURES_TABLED.load(Ordering::Relaxed),
                    crate::descriptor::host::TABLED_WRITES[0].load(Ordering::Relaxed),
                    crate::descriptor::host::TABLED_WRITES[1].load(Ordering::Relaxed),
                    crate::descriptor::host::STALE[0].load(Ordering::Relaxed),
                    crate::descriptor::host::STALE[1].load(Ordering::Relaxed),
                    crate::descriptor::host::STALE[2].load(Ordering::Relaxed),
                    crate::descriptor::host::STALE[3].load(Ordering::Relaxed),
                    crate::descriptor::host::STALE[4].load(Ordering::Relaxed)
                );
                // What the queue's room test (`crate::resource::room`) weighs.
                if let Some([budget, used, blocks, buffers, targets, line, effective, filled]) =
                    crate::resource::room_terms(host().and_then(|h| h.video_memory()))
                {
                    let weighed = used.saturating_sub(blocks) + buffers + targets;
                    tracing::info!(
                        "the texture queue's room: {used} MB in use - {blocks} MB free in texture blocks + {buffers} MB kept for \
                         card copies of title buffers + {targets} MB kept for render targets = {weighed} MB against a line of \
                         {line} MB ({:.1} % of a budget of {budget} MB; {effective} MB after face headroom, {filled} MB in texture \
                         copies): {}",
                        line as f64 * 100.0 / budget.max(1) as f64,
                        if weighed < effective { "room" } else { "no room, new textures wait" }
                    );
                }
                let first_full = crate::draw::HEAP_TEXTURES_FIRST_FULL.swap(0, Ordering::Relaxed);
                let [allow, explicit, no_memory, allowance_off, filled, whole] =
                    crate::resource::first_upload_reasons();
                tracing::info!(
                    "first host textures admitted just over the room line in the last 5 seconds: {first_full}; \
                     first-upload room decisions: {allow} allowed, {explicit} refused by an explicit byte limit, {no_memory} without memory info, \
                     {allowance_off} with the allowance off, {filled} at the texture-copy ceiling, {whole} at the whole-card budget"
                );
                tracing::info!("{}", crate::draw::first_upload_refusal_line());
                if let Some(census) = crate::resource::creation_flag_census_line() {
                    tracing::info!("{census}");
                }
                let [looks, mapped, same, staged, all, made, views] =
                    [0, 1, 2, 3, 4, 5, 6].map(|i| crate::draw::HEAP_TEXTURE_NANOS[i].swap(0, Ordering::Relaxed) / 1_000_000);
                let rest = all.saturating_sub(looks + mapped + same + staged + made + views);
                let parts = crate::draw::HEAP_TEXTURE_REST.each_ref().map(|n| n.swap(0, Ordering::Relaxed) / 1_000_000);
                let waits = crate::descriptor::LOCK_WAITS.each_ref().map(|n| n.swap(0, Ordering::Relaxed) / 1_000_000);
                let passes = crate::draw::HEAP_TEXTURE_PASSES.each_ref().map(|n| n.swap(0, Ordering::Relaxed));
                let slots = crate::draw::HEAP_TEXTURE_SLOTS.each_ref().map(|n| n.swap(0, Ordering::Relaxed));
                if all > 0 {
                    tracing::info!(
                        "the pass over textures picked by index, in the last 5 seconds: {all} ms in all, of them {looks} ms looking \
                         again at slots uploaded whole, {mapped} ms asking what of a texture's memory is mapped, {same} ms asking \
                         whether a host copy holds what memory holds, {made} ms making host copies (creation and residency), \
                         {views} ms making the slots' views, {staged} ms staging uploads, {} ms the rest; uploaded since the start: \
                         {} textures, {} MB",
                        all.saturating_sub(looks + mapped + same + staged + made + views),
                        crate::draw::HEAP_TEXTURES.load(Ordering::Relaxed),
                        crate::draw::HEAP_TEXTURE_BYTES.load(Ordering::Relaxed) >> 20
                    );
                }
                let served = crate::descriptor::host::SERVED.each_ref().map(|n| n.swap(0, Ordering::Relaxed));
                if served[0] + served[3] > 0 {
                    tracing::info!(
                        "textures picked by index served for the first time in the last 5 seconds: {} at their first look, \
                         {:.1} frames after they were due ({} at most: the pass's own lateness), {} after their memory was \
                         found not there, {:.1} frames after their write ({} at most)",
                        served[0],
                        served[1] as f64 / served[0].max(1) as f64,
                        served[2],
                        served[3],
                        served[4] as f64 / served[3].max(1) as f64,
                        served[5]
                    );
                }
                if all > 0 || parts[7] > 0 {
                    let [queue, records, prints, ahead, shown, whole, checks, before] = parts;
                    let [n_frame, n_early, n_bake, t_frame, t_early, t_bake, at_time, at_bytes] = passes;
                    tracing::info!(
                        "the pass over textures picked by index, its rest in the last 5 seconds: {queue} ms telling the queue \
                         what came of each slot, {records} ms reading the slots' records, {prints} ms fingerprints after uploads \
                         and looks that found the host copy the same, {ahead} ms handing first uploads to the copy queue ahead, \
                         {shown} ms slots shown after their upload, flipped or made at once, {whole} ms asking whether a staged \
                         texture's memory is all there, {checks} ms other checks, {} ms not told apart; waited for locks: the \
                         queue's {} ms by the pass ({} ms by other threads), the views' {} ms by the pass ({} ms by other threads); \
                         {before} ms before the passes' loops (not in the line above); passes: {n_frame} the frame's ({} ms), \
                         {n_early} early ({} ms), {n_bake} before bakes ({} ms), {at_time} stopped at their time, {at_bytes} at their \
                         bytes; slots taken {}: {} looked at again and unchanged, {} memory not there, {} no more of it there, \
                         {} nothing to bring up to date, {} held back for room, {} the same as their host copy, {} uploaded \
                         ahead, {} uploaded in the pass's list, {} read through tables",
                        rest.saturating_sub(queue + records + prints + ahead + shown + whole + checks),
                        waits[0],
                        waits[1],
                        waits[2],
                        waits[3],
                        t_frame / 1_000_000,
                        t_early / 1_000_000,
                        t_bake / 1_000_000,
                        slots[0],
                        slots[1],
                        slots[2],
                        slots[3],
                        slots[4],
                        slots[5],
                        slots[6],
                        slots[7],
                        slots[8],
                        slots[9],
                    );
                }
                let shown = crate::draw::HEAP_TEXTURE_SHOWN.each_ref().map(|n| n.swap(0, Ordering::Relaxed));
                let nothing = crate::draw::HEAP_TEXTURE_NOTHING.each_ref().map(|n| n.swap(0, Ordering::Relaxed));
                let ahead_of = crate::draw::HEAP_TEXTURE_BEFORE.each_ref().map(|n| n.swap(0, Ordering::Relaxed) / 1_000_000);
                if all > 0 || parts[7] > 0 {
                    let [made_ns, after_ns, flipped_ns, made, after, flipped] = shown;
                    let [due_by_memory, remade, due_list] = ahead_of;
                    tracing::info!(
                        "the pass over textures picked by index, its parts in the last 5 seconds: slots shown: {} ms made at \
                         once ({made}), {} ms shown after their upload ({after}), {} ms flipped ({flipped}); nothing to bring \
                         up to date: {} views of textures the host writes, {} without a texture, {} the host's own texture, {} of \
                         them made at once; before the loops: {due_by_memory} ms making slots due, {remade} ms views made again \
                         and slots flipped, {due_list} ms taking the slots due, {} ms the rest",
                        made_ns / 1_000_000,
                        after_ns / 1_000_000,
                        flipped_ns / 1_000_000,
                        nothing[0],
                        nothing[1],
                        nothing[2],
                        nothing[3],
                        parts[7].saturating_sub(due_by_memory + remade + due_list),
                    );
                }
                if crate::descriptor::host::show_new_later() {
                    tracing::info!(
                        "slots of textures made while lists sent before them ran, shown once those had run \
                         (VICTORY_SHOW_NEW_LATER=1), since the start: {}",
                        crate::descriptor::host::NEW_LATER.load(Ordering::Relaxed)
                    );
                }
                // The queue's lock by place (`crate::descriptor::queue_site`).
                let lock = crate::descriptor::QUEUE_LOCK.each_ref().map(|row| row.each_ref().map(|n| n.swap(0, Ordering::Relaxed)));
                let [taken, waited, held, skipped] = lock;
                if taken.iter().sum::<u64>() + skipped.iter().sum::<u64>() > 0 {
                    let ms = |ns: u64| ns / 1_000_000;
                    tracing::info!(
                        "the texture queue's lock in the last 5 seconds: taken {} times ({} by the pass asking of or telling of a \
                         slot, {} taking the slots due, {} making slots due, {} noting a slot's record, {} by table reads, {} for \
                         stale views, {} else); waited for {} ms ({}, {}, {}, {}, {}, {}, {} ms by the same places); held {} ms \
                         taking the slots due, {} ms making slots due, {} ms for stale views; not taken {} times, as nothing would \
                         have changed ({} noting a slot's record, {} by table reads, {} for stale views); since the start, {} slots \
                         taken out by a table read after the first of their frame (VICTORY_TABLED_REREAD=1), {} records of textures \
                         the host writes left out of the queue (VICTORY_QUEUE_HOST_TEXTURES=0)",
                        taken.iter().sum::<u64>(),
                        taken[0],
                        taken[1],
                        taken[2],
                        taken[3],
                        taken[4],
                        taken[5],
                        taken[6],
                        ms(waited.iter().sum::<u64>()),
                        ms(waited[0]),
                        ms(waited[1]),
                        ms(waited[2]),
                        ms(waited[3]),
                        ms(waited[4]),
                        ms(waited[5]),
                        ms(waited[6]),
                        ms(held[1]),
                        ms(held[2]),
                        ms(held[5]),
                        skipped.iter().sum::<u64>(),
                        skipped[3],
                        skipped[4],
                        skipped[5],
                        crate::descriptor::host::TABLED_WRITES[2].load(Ordering::Relaxed),
                        crate::descriptor::host::HOST_TEXTURES_LEFT_OUT.load(Ordering::Relaxed),
                    );
                }
            }
            if crate::resource::held_only() {
                let [copies, bytes, grown, whole] = [0, 1, 2, 3].map(|i| crate::resource::HELD[i].load(Ordering::Relaxed));
                let [flipped, missed] = [0, 1].map(|i| crate::descriptor::host::FLIPPED[i].load(Ordering::Relaxed));
                tracing::info!(
                    "textures from the first level viewed, since the start: {copies} host copies of the \
                     levels viewed alone ({} MB on the card, {} MB of title memory whole), {grown} replaced by one with more levels, \
                     {flipped} slots made from their new view after its upload had run ({missed} written again first); {} uploads left \
                     out as the host copy held those bytes; {} MB of texture blocks free; \
                     {} looks for textures to let go, {:.2} ms each, the longest {:.1}",
                    bytes >> 20,
                    whole >> 20,
                    crate::draw::HEAP_TEXTURES_SAME.load(Ordering::Relaxed),
                    crate::pool::texture_room() >> 20,
                    crate::resource::SWEPT_US[0].load(Ordering::Relaxed),
                    crate::resource::SWEPT_US[1].load(Ordering::Relaxed) as f64
                        / 1e3
                        / crate::resource::SWEPT_US[0].load(Ordering::Relaxed).max(1) as f64,
                    crate::resource::SWEPT_US[2].load(Ordering::Relaxed) as f64 / 1e3
                );
            }
            // `SLOT_EVICT` and `SLOT_STATE` were counted but never said: whether
            // the memory stack's eviction frees anything on a small card was not
            // to be seen.
            if crate::resource::slot_evict_on() {
                let e = crate::resource::SLOT_EVICT.each_ref().map(|a| a.load(Ordering::Relaxed));
                let s = crate::resource::SLOT_STATE.each_ref().map(|a| a.load(Ordering::Relaxed));
                tracing::info!(
                    "textures let go with their slots under pressure (VICTORY_SLOT_EVICT), since the start: {} textures ({} MB), \
                     {} slots put back to waiting, {} made again ({} of them within 2 s, away {:.1} s on average), {} given up \
                     as a draw used them meanwhile; the last look: {}, of {} idle-looking textures {} kept as a table showed \
                     them lately and {} not to be taken (a slot shaders pick by index shows them)",
                    e[0],
                    e[1] >> 20,
                    e[2],
                    e[3],
                    e[4],
                    e[5] as f64 / 10.0 / e[3].max(1) as f64,
                    e[6],
                    if s[0] != 0 { "evicting" } else { "not evicting" },
                    s[3],
                    s[1],
                    s[2]
                );
            }
            {
                let mode = crate::watch::page_writes();
                let [writes, bytes, guarded, plain] = [0, 1, 2, 3].map(|i| crate::watch::WRITTEN[i].load(Ordering::Relaxed));
                let [kept, dropped, slots, uploaded] =
                    [0, 1, 2, 3].map(|i| crate::descriptor::host::PAGE_WRITES[i].load(Ordering::Relaxed));
                tracing::info!(
                    "writes behind the guards, since the start: {writes} DirectStorage writes into physical pages at addresses the                      title had mapped ({} MB); {guarded} guarded 64 KiB blocks of host copies lay under them ({}); {plain} reads to                      plain addresses finished ({}); {kept} ranges under texture views kept for the texture pass ({dropped} dropped);                      {slots} slots of placed textures held their bytes, {uploaded} of them uploaded before the write ({})                      (VICTORY_PAGE_WRITES: unset or guards opens the guarded blocks, 0 counts only, 1, slots, all)",
                    bytes >> 20,
                    if mode & 1 != 0 { "opened, taken again" } else { "left as they were" },
                    if mode & 4 != 0 { "told as well" } else { "counted only" },
                    if mode & 2 != 0 { "made due again" } else { "left as they were" }
                );
            }
            #[cfg(feature = "diagnostics")]
            tracing::info!(
                "write-watch askings of a millisecond or more: {:.1} a frame, {:.1} ms a frame; the longest asking {:.1} ms",
                slow[0] as f64 / frames,
                slow[1] as f64 / 1e3 / frames,
                slow[2] as f64 / 1e3
            );
            if crate::shadow::cards() {
                let per_frame = |i: usize| card[i] as f64 / frames;
                tracing::info!(
                    "host copies in the card's memory: {} copies {} MB, their bytes from before {} MB; per frame: \
                     {:.1} MB sent up in {:.0} ranges, {:.0} pieces compared on the card, {:.0} of them fetched \
                     ({:.1} MB) with {:.1} more waits for the card ({:.1} ms)",
                    card[7],
                    card[8] >> 20,
                    card[9] >> 20,
                    per_frame(0) / 1e6,
                    per_frame(1),
                    per_frame(2),
                    per_frame(3),
                    per_frame(4) / 1e6,
                    per_frame(5),
                    per_frame(6) / 1e3
                );
            }
            let [raw_srv, raw_uav] = crate::descriptor::host::raw_view_counts();
            tracing::info!(
                "{fps:.1} fps, {ms:.1} ms/frame ({cpu:.1} preparing: copies {copy_ms:.1} ms \
                 {copy_mb:.1} MB, textures {texture_ms:.1} ms {texture_mb:.1} MB; {gpu:.1} on the \
                 GPU; {back_ms:.1} copying back {back_mb:.1} MB), {draws:.0} draws/frame, \
                 dropped {dropped:.0} draws or dispatches ({making} being made) and \
                 {indirect:.0} indirect ({left_out:.0} of all these left out on purpose: \
                 ray-tracing passes without the structure builder); heap buffers {picked:.1} passes {picked_ms:.1} ms;                  texture slots written so far: {placed} placed, {objects} of objects; \
                 textures picked by index: {picked_textures} uploaded so far ({picked_mb} MB), \
                 {picked_waiting} waiting, {picked_away} passed over unmapped; depth textures with                  unordered access: {du0} made, bound as depth {du1}x, cleared as depth {du2}x,                  unordered views refused {du3}x; buffer views left null as the host would refuse them: {refused}; \
                 raw view clamp (past end, shortened, sub-dword, unaligned) since start: SRV {raw_srv:?}, UAV {raw_uav:?}; \
                 binds dropped for lack of contiguous slots for fresh descriptor tables: {table_slot_drops_per_frame:.2}/frame \
                 ({table_slot_drops} direct and indirect in this interval)",
                picked_textures = crate::draw::HEAP_TEXTURES.load(Ordering::Relaxed),
                picked_mb = crate::draw::HEAP_TEXTURE_BYTES.load(Ordering::Relaxed) >> 20,
                picked_waiting = crate::draw::HEAP_TEXTURES_WAITING.load(Ordering::Relaxed),
                picked_away = crate::draw::HEAP_TEXTURES_AWAY.load(Ordering::Relaxed),
                du0 = crate::resource::DEPTH_UNORDERED[0].load(Ordering::Relaxed),
                du1 = crate::resource::DEPTH_UNORDERED[1].load(Ordering::Relaxed),
                du2 = crate::resource::DEPTH_UNORDERED[2].load(Ordering::Relaxed),
                du3 = crate::resource::DEPTH_UNORDERED[3].load(Ordering::Relaxed),
                refused = format!(
                    "{} ({} copies made of views off their buffer's elements); depth twins: {} alive, {} depth textures left without one; twin copies per frame: {twin_to_depth:.1} into depth textures, {twin_to_colour:.1} into twins; depth planes: {planes:.1} drawn from their twins per frame, {} times not given back to a twin, {} times used before the pass",
                    crate::descriptor::host::REFUSED_VIEWS.load(Ordering::Relaxed),
                    crate::shadow::OWN_MADE.load(Ordering::Relaxed),
                    crate::resource::TWINS[0].load(Ordering::Relaxed),
                    crate::resource::TWINS[1].load(Ordering::Relaxed),
                    crate::resource::PLANES[1].load(Ordering::Relaxed),
                    crate::resource::PLANES[2].load(Ordering::Relaxed)
                ),
                making = crate::pipeline::making(),
                placed = crate::descriptor::host::PLACED_TEXTURE_SLOTS.load(Ordering::Relaxed),
                objects = crate::descriptor::host::OBJECT_TEXTURE_SLOTS.load(Ordering::Relaxed)
            );
            let (defrag_dispatches, defrag_groups, defrag_indirect) = crate::draw::defrag_counts();
            if defrag_dispatches > 0 || defrag_indirect > 0 {
                tracing::info!(
                    dispatches = defrag_dispatches,
                    groups = defrag_groups,
                    indirect = defrag_indirect,
                    sites = victory_shader::emit::defrag_meet_sites(),
                    lds_reads = victory_shader::emit::defrag_lds_sites().0,
                    lds_writes = victory_shader::emit::defrag_lds_sites().1,
                    "CS_DefragHeap_ComputeRelocations since start"
                );
            }
            #[cfg(feature = "diagnostics")]
            {
                let put = [0, 1, 2, 3].map(|i| crate::shadow::PUT[i].swap(0, Ordering::Relaxed) as f64 / frames);
                tracing::info!(
                    "what shaders wrote put into title memory per frame: {:.0} pieces in {:.0} writes, {:.1} MB; {:.0} pieces joined over gaps",
                    put[0],
                    put[1],
                    put[2] / 1e6,
                    put[3]
                );
                traffic::line(self.copy_stats_frames as f64);
                crate::copystat::log(std::mem::take(&mut self.copy_stats_frames) as f64);
                for (why, n) in drops.iter().take(40) {
                    tracing::info!(
                        "dropped {:.1}/frame without a host pipeline: {why}",
                        *n as f64 / frames
                    );
                }
            }
        }
        if self.caption.is_none() {
            // The window's own text, read without a message.
            let mut buffer = vec![0u16; 512];
            // SAFETY: a window handle and a buffer of that length.
            let n = unsafe { InternalGetWindowText(hwnd, &mut buffer) };
            buffer.truncate(n.max(0) as usize);
            self.caption = Some(buffer);
        }
        let Some(caption) = &self.caption else { return };
        // With frame generation showing more frames than are rendered, both rates.
        let text = match crate::streamline::shown_per_frame() {
            1 => format!(" | VIctory-NVIDIA {fps:.0} fps {ms:.1} ms/frame {draws:.0} draws/frame"),
            per => format!(" | VIctory-NVIDIA {fps:.0} fps (frame gen {:.0} fps) {ms:.1} ms/frame {draws:.0} draws/frame", fps * f64::from(per)),
        };
        let mut text: Vec<u16> = caption.iter().copied().chain(text.encode_utf16()).collect();
        text.push(0);
        // Setting the text waits for the window's thread (a title thread,
        // which may not pump for a while), so a thread of ours does it and
        // presenting never waits; it takes the newest text when free.
        static PENDING: Mutex<Option<(usize, Vec<u16>)>> = Mutex::new(None);
        static SETTER: std::sync::Once = std::sync::Once::new();
        *PENDING.lock().unwrap_or_else(|e| e.into_inner()) = Some((hwnd.0 as usize, text));
        SETTER.call_once(|| {
            let _ = std::thread::Builder::new()
                .name("victory-caption".into())
                .spawn(|| {
                    loop {
                        let next = PENDING.lock().unwrap_or_else(|e| e.into_inner()).take();
                        match next {
                            // SAFETY: a window handle and a NUL-terminated text.
                            Some((hwnd, text)) => unsafe {
                                let _ = SetWindowTextW(HWND(hwnd as *mut _), PCWSTR(text.as_ptr()));
                            },
                            None => std::thread::sleep(std::time::Duration::from_millis(100)),
                        }
                    }
                });
        });
    }
}

/// Immutable per-present policy captured BEFORE publishing onto `victory-send`
/// (`P0-A1`/`P0-A6`): once published asynchronously, `victory-send` MUST NOT
/// re-poll `screenshot::take()`, resize/create swap chains, or fall back to
/// synchronous `execute()` / `execute_own()` / `settle_now()`.
pub(crate) struct PresentOptions {
    pub(crate) async_published: bool,
    pub(crate) fg_inputs: crate::streamline::PresentInputMode,
}

impl PresentOptions {
    pub(crate) fn synchronous() -> Self {
        Self {
            async_published: false,
            fg_inputs: crate::streamline::PresentInputMode::SynchronousLookup,
        }
    }
}

/// Production routing decision for present-frame readbacks (`P0-A1`/`P1-10`).
/// Separates screenshot polling, diagnostics capture ownership (`record_capture`),
/// synchronous drain (`read_now`), and `p.ahead` ring selection (`use_ahead_slot`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PresentReadbackPlan {
    #[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
    pub(super) record_capture: bool,
    pub(super) read_now: bool,
    pub(super) use_ahead_slot: bool,
}

/// Production policy (`P0-A1`): once an async Present is published onto
/// `victory-send`, late screenshots arriving on another thread are NOT polled
/// here (they stay pending for the next synchronous Present).
#[inline]
pub(super) fn should_poll_late_screenshot(async_published: bool) -> bool {
    !async_published
}

/// Production readback planner called directly by [`Host::present_placed_with`]
/// (`P0-A1`/`P1-10`):
/// - `record_capture` is true ONLY for diagnostics capture requests
///   (`capture_wanted || capture_listed`), never merely because a screenshot ran;
/// - `capture_wanted && capture_ahead` keeps `read_now = false` and runs on
///   `p.ahead` so `capture::save_after(..., sub.flight_number)` stays live;
/// - `async_published` NEVER sets `read_now = true` and ALWAYS requires an
///   `ahead` slot.
pub(super) fn plan_present_readback(
    async_published: bool,
    late_free_present: bool,
    capture_wanted: bool,
    capture_ahead: bool,
    capture_listed: bool,
    present_seen_wanted: bool,
    shot_taken: bool,
) -> PresentReadbackPlan {
    let effective_shot = should_poll_late_screenshot(async_published) && shot_taken;
    let capture_read_now = !async_published && ((capture_wanted && !capture_ahead) || capture_listed);
    let capture_async_ahead = capture_wanted && capture_ahead;
    let record_capture = capture_read_now || capture_async_ahead;
    let read_now = !async_published && (capture_read_now || present_seen_wanted || effective_shot);
    let use_ahead_slot = async_published || (late_free_present && !read_now);
    PresentReadbackPlan {
        record_capture,
        read_now,
        use_ahead_slot,
    }
}

impl Host {
    /// Shows `texture`, which is in `state` (a host state) and stays in it,
    /// as frame `frame` (saved if captures are on). `None` if nothing was
    /// shown; else, in diagnostics builds, whether the frame was black.
    #[allow(dead_code)]
    pub(crate) fn present(&self, texture: &ID3D12Resource, state: u32, frame: u64) -> Option<bool> {
        self.present_planes(texture, state, None, frame, false)
    }

    /// Shows `texture`, optionally alpha-compositing a second `overlay` plane
    /// over it (Series S two-plane presentation), and returns them to their
    /// states. Each is shown whole over the whole screen. `video` is the movie
    /// class decided at the title's Present; it travels through composer
    /// fallbacks and frame generation unchanged.
    pub(crate) fn present_planes(
        &self,
        texture: &ID3D12Resource,
        state: u32,
        overlay: Option<(&ID3D12Resource, u32)>,
        frame: u64,
        video: bool,
    ) -> Option<bool> {
        self.present_placed(texture, state, overlay, [crate::compose::Placement::WHOLE; 2], frame, video)
    }

    /// [`Host::present_planes`] with each plane's source rectangle and place
    /// on the screen (`placement`: the base plane's, the overlay's). A base
    /// plane shown whole with no overlay is copied as it is; anything else
    /// is drawn by the composer.
    pub(crate) fn present_placed(
        &self,
        texture: &ID3D12Resource,
        state: u32,
        overlay: Option<(&ID3D12Resource, u32)>,
        placement: [crate::compose::Placement; 2],
        frame: u64,
        video: bool,
    ) -> Option<bool> {
        self.present_placed_with(
            texture,
            state,
            overlay,
            placement,
            frame,
            video,
            PresentOptions::synchronous(),
        )
    }

    /// [`Host::present_placed`] with explicit [`PresentOptions`] (async
    /// published ticket vs synchronous path + pre-captured FG inputs).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn present_placed_with(
        &self,
        texture: &ID3D12Resource,
        state: u32,
        overlay: Option<(&ID3D12Resource, u32)>,
        placement: [crate::compose::Placement; 2],
        frame: u64,
        video: bool,
        opts: PresentOptions,
    ) -> Option<bool> {
        // SAFETY: a live resource.
        let desc = unsafe { texture.GetDesc() };
        let base_view = crate::compose::view(&desc);
        let over = overlay.and_then(|(over, over_state)| {
            // SAFETY: a live overlay resource.
            let over_desc = unsafe { over.GetDesc() };
            Some((over, D3D12_RESOURCE_STATES(over_state as i32), crate::compose::view(&over_desc)?))
        });
        // The composer's work: the base plane's view format, and the overlay
        // if there is one (both must be views a shader can read).
        let planes = match (base_view, over) {
            (Some(base_fmt), Some(over)) => Some((base_fmt, Some(over))),
            (Some(base_fmt), None) if !placement[0].is_whole(desc.Width, desc.Height) => Some((base_fmt, None)),
            _ => None,
        };
        // A single plane the swap chain cannot take as it is (a sampleable
        // R11G11B10_FLOAT or R9G9B9E5) is drawn by the compositor, alone, in
        // its view format.
        let single = (planes.is_none() && swap_format(desc.Format).is_none())
            .then(|| crate::compose::view(&desc))
            .flatten();
        // The scene's own format, with or without the interface over it: an
        // 8-bit back buffer under a 10-bit or float scene bands its gradients.
        // A scene the swap chain cannot take as it is (R9G9B9E5) still composes,
        // into half floats.
        let format = swap_format(desc.Format)
            .or((planes.is_some() || single.is_some()).then_some(DXGI_FORMAT_R16G16B16A16_FLOAT));
        let Some(format) = format else {
            tracing::warn!(format = desc.Format.0, "cannot present this format");
            return None;
        };
        // `P0-A2`: any non-async path (direct present, resize, format change,
        // screenshot, fallback) MUST drain `victory-send` BEFORE acquiring
        // `self.presenter` to prevent ABBA deadlock with `victory-send`.
        if !opts.async_published {
            wait_published_sent();
        }
        crate::hang_watch::ensure_started();
        crate::hang_watch::set_present(crate::hang_watch::PresentStage::WaitPresentLock);
        let (width, height) = (desc.Width as u32, desc.Height);
        let mut presentation = self.presenter.lock().unwrap_or_else(|e| e.into_inner());
        let Presentation { presenter, retry } = &mut *presentation;
        if presenter.is_none() {
            if opts.async_published {
                tracing::warn!(frame, "async present skipped: swap chain not yet initialized");
                return None;
            }
            *presenter = match retry.attempt(Instant::now(), || self.presenter(width, height, format))? {
                Ok(p) => Some(p),
                Err(e) => {
                    tracing::warn!(error = %e, width, height, format = format.0, "no swap chain");
                    return None;
                }
            };
        }
        let state_u32 = state;
        let p = presenter.as_mut()?;
        if planes.is_some() && p.composer.as_ref().is_none_or(|c| c.format() != format) {
            if opts.async_published {
                tracing::warn!(frame, "async present skipped: composer not ready for format");
                return None;
            }
            // `P0-3 (A2)`: before dropping/replacing an existing composer on a
            // format change, settle the direct queue so no in-flight `ahead`
            // present list still references the old PSO / root signature / heap.
            if p.composer.is_some() {
                settle_now(WHY_SYNC);
                p.composer = None;
            }
            match crate::compose::Composer::new(self, format).map_err(|e| e.to_string()) {
                Ok(c) => p.composer = Some(c),
                Err(e) => {
                    tracing::warn!(error = %e, "two-plane composer not made; showing base plane only");
                    // The mutex goes back first: the fallback present locks it again.
                    drop(presentation);
                    return self.present_planes(texture, state_u32, None, frame, video);
                }
            }
        }
        if (p.width, p.height, p.format) != (width, height, format) {
            if opts.async_published {
                tracing::warn!(frame, width, height, "async present skipped: swap chain dimensions/format changed");
                return None;
            }
            // Presents sent ahead hold back buffers until they have run.
            settle_now(WHY_SYNC);
            crate::streamline::resizing();
            crate::streamline::fsr::resizing();
            let resized = retry.attempt(Instant::now(), || {
                // SAFETY: no back buffer is held; every submission was waited for.
                unsafe {
                    p.swap_chain
                        .ResizeBuffers(BUFFERS, width, height, format, chain_flags(p.tearing))
                }
            })?;
            match resized {
                Ok(()) => {
                    if p.format != format {
                        p.composer = None;
                    }
                    (p.width, p.height, p.format) = (width, height, format);
                    tracing::info!(
                        width,
                        height,
                        format = format.0,
                        frame,
                        "the swap chain's buffers were made again for another size or format"
                    );
                    self.log_video_memory("right after the swap chain's buffers were made again");
                }
                Err(e) => {
                    tracing::warn!(error = %e, width, height, "swap chain not resized");
                    return None;
                }
            }
        }
        if planes.is_some() && p.composer.is_none() {
            match crate::compose::Composer::new(self, format) {
                Ok(c) => p.composer = Some(c),
                Err(e) => {
                    tracing::warn!(error = %e, "two-plane composer not made after resize; showing base plane only");
                    // The mutex goes back first: the fallback present locks it again.
                    drop(presentation);
                    return self.present_planes(texture, state_u32, None, frame, video);
                }
            }
        }
        if single.is_some() && p.single.is_none() {
            if opts.async_published {
                tracing::warn!(frame, "async present skipped: single-plane composer not ready");
                return None;
            }
            match crate::compose::Composer::single(self, format) {
                Ok(c) => p.single = Some(c),
                // The plane cannot be copied into this swap chain.
                Err(e) => {
                    tracing::warn!(error = %e, format = desc.Format.0, "cannot present this format without the compositor");
                    return None;
                }
            }
        }
        READY_PRESENT[0].store(p.width, Ordering::Release);
        READY_PRESENT[1].store(p.height, Ordering::Release);
        READY_PRESENT[2].store(p.format.0 as u32, Ordering::Release);
        let composer_bits = u32::from(p.composer.is_some())
            | (u32::from(p.single.is_some()) << 1)
            | (u32::from(p.ahead.len() >= 3) << 2);
        READY_PRESENT[3].store(composer_bits, Ordering::Release);
        super::live_config::poll();
        let state = D3D12_RESOURCE_STATES(state_u32 as i32);
        // SAFETY: our swap chain, list and live source texture(s).
        unsafe {
            let index = p.swap_chain.GetCurrentBackBufferIndex();
            let Ok(back) = p.swap_chain.GetBuffer::<ID3D12Resource>(index) else {
                return None;
            };
            // Sent ahead ([`late_free_present`]) unless the frame is to be
            // read back at once (a saved or listed frame): then a list of
            // its own, one whose last flight has finished or a new one.
            // `P0-A1`/`P1-10`: an already-published async Present NEVER re-polls
            // `screenshot::take()` (leaving any late screenshot pending for
            // the next synchronous Present), NEVER falls back to `&p.copy` +
            // synchronous `self.execute()`, and separates `capture` ownership
            // from immediate `read_now`.
            #[cfg(feature = "diagnostics")]
            let (capture_wanted, capture_ahead, capture_listed) = (
                crate::capture::wanted(frame),
                crate::capture::ahead(),
                crate::capture::listed(frame),
            );
            #[cfg(not(feature = "diagnostics"))]
            let (capture_wanted, capture_ahead, capture_listed) = (false, false, false);
            #[cfg(test)]
            let present_seen_wanted = present_seen::wanted();
            #[cfg(not(test))]
            let present_seen_wanted = false;
            let shot = should_poll_late_screenshot(opts.async_published)
                .then(crate::screenshot::take)
                .flatten();
            let readback_plan = plan_present_readback(
                opts.async_published,
                late_free_present(),
                capture_wanted,
                capture_ahead,
                capture_listed,
                present_seen_wanted,
                shot.is_some(),
            );
            debug_assert!(!opts.async_published || !readback_plan.read_now);
            let slot = if readback_plan.use_ahead_slot {
                let finished = FINISHED.load(Ordering::Acquire);
                p.ahead.iter().position(|(_, flown)| *flown <= finished).or_else(|| {
                    let list = self.new_list().ok()?;
                    list.close();
                    p.ahead.push((list, 0));
                    Some(p.ahead.len() - 1)
                })
            } else {
                None
            };
            if opts.async_published && slot.is_none() {
                tracing::warn!(frame, "async present cancelled safely: no ahead command list available");
                return None;
            }
            let copy = match slot {
                Some(i) => &p.ahead[i].0,
                None => &p.copy,
            };
            copy.reset();
            copy.keep(texture);
            #[cfg(feature = "diagnostics")]
            let wbi_tok = copy.wbi_begin(|| {
                format!("present_copy frame={frame} planes={}", planes.is_some())
            });
            let list = &copy.list;
            let tex_enh = crate::resource::host_copy_by_raw(texture.as_raw() as usize)
                .filter(|c| c.is_enhanced());
            let over_enh = planes
                .and_then(|(_, over)| over)
                .and_then(|(over, _, _)| crate::resource::host_copy_by_raw(over.as_raw() as usize))
                .filter(|c| c.is_enhanced());
            let copy_list7 = copy.enhanced_list7();
            let cm_compose = crate::cardmeter::NamedSpanGuard::begin(list, "present_copy_compose");
            let composed = if let Some((base_fmt, over)) = planes {
                if let Some((over, ..)) = over {
                    copy.keep(over);
                }
                if let Some(composer) = p.composer.as_mut() {
                    let mut pre = Vec::with_capacity(3);
                    if tex_enh.is_none() && state != D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE {
                        pre.push(transition(texture, state, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE));
                    }
                    if over_enh.is_none()
                        && let Some((over, over_state, _)) = over
                        && over_state != D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE
                    {
                        pre.push(transition(over, over_state, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE));
                    }
                    pre.push(transition(&back, D3D12_RESOURCE_STATE_PRESENT, D3D12_RESOURCE_STATE_RENDER_TARGET));
                    crate::barstat::rb(list, &pre);
                    let mut enh_pre = Vec::new();
                    let mut enh_post = Vec::new();
                    if let Some(t) = tex_enh.as_ref() {
                        crate::barriers::append_bracket(
                            t,
                            crate::barriers::ACCESS_SHADER_RESOURCE,
                            &mut enh_pre,
                            &mut enh_post,
                        );
                    }
                    if let Some(o) = over_enh.as_ref() {
                        crate::barriers::append_bracket(
                            o,
                            crate::barriers::ACCESS_SHADER_RESOURCE,
                            &mut enh_pre,
                            &mut enh_post,
                        );
                    }
                    if let Some(l7) = copy_list7 {
                        crate::barriers::record_textures7(l7, &enh_pre);
                    }
                    let compose_slot = slot.map_or(0, |i| i + 1);
                    if let Err(err) = composer.record(
                        self,
                        compose_slot,
                        list,
                        (texture, base_fmt, placement[0]),
                        over.map(|(over, _, over_fmt)| (over, over_fmt, placement[1])),
                        &back,
                        (width, height),
                    ) {
                        cm_compose.finish();
                        #[cfg(feature = "diagnostics")]
                        copy.wbi_end(wbi_tok);
                        copy.close();
                        crate::cardmeter::cancel_list(&copy.list);
                        drop(back);
                        if opts.async_published {
                            tracing::warn!(%err, frame, "async present cancelled safely: could not record display composite");
                            return None;
                        }
                        // The mutex goes back first: the fallback present locks it again.
                        drop(presentation);
                        tracing::warn!(%err, "could not record display composite; presenting the base plane");
                        return self.present_planes(texture, state_u32, None, frame, video);
                    }
                    // Once for two planes, once for one plane placed.
                    static ONCE: [std::sync::atomic::AtomicBool; 2] = [const { std::sync::atomic::AtomicBool::new(false) }; 2];
                    if !ONCE[usize::from(over.is_none())].swap(true, Ordering::Relaxed) {
                        tracing::info!(
                            frame,
                            width,
                            height,
                            base_format = base_fmt.0,
                            overlay_format = over.map(|(_, _, f)| f.0),
                            ?placement,
                            "display output: compositing the planes (an overlay, or part of a plane or a place on the screen)"
                        );
                    }
                    let mut post = Vec::with_capacity(3);
                    if tex_enh.is_none() && state != D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE {
                        post.push(transition(texture, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, state));
                    }
                    if over_enh.is_none()
                        && let Some((over, over_state, _)) = over
                        && over_state != D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE
                    {
                        post.push(transition(over, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, over_state));
                    }
                    post.push(transition(
                        &back,
                        D3D12_RESOURCE_STATE_RENDER_TARGET,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                    ));
                    crate::barstat::rb(list, &post);
                    if let Some(l7) = copy_list7 {
                        crate::barriers::record_textures7(l7, &enh_post);
                    }
                    true
                } else {
                    false
                }
            } else if let (Some(view), Some(composer)) = (single, p.single.as_mut()) {
                let mut pre = Vec::with_capacity(2);
                if tex_enh.is_none() && state != D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE {
                    pre.push(transition(texture, state, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE));
                }
                pre.push(transition(&back, D3D12_RESOURCE_STATE_PRESENT, D3D12_RESOURCE_STATE_RENDER_TARGET));
                list.ResourceBarrier(&pre);
                let (enh_pre, enh_post) = tex_enh.as_ref().map_or_else(
                    || (Vec::new(), Vec::new()),
                    |t| crate::barriers::bracket(t, crate::barriers::ACCESS_SHADER_RESOURCE),
                );
                if let Some(l7) = copy_list7 {
                    crate::barriers::record_textures7(l7, &enh_pre);
                }
                if let Err(err) = composer.record(
                    self,
                    slot.map_or(0, |i| i + 1),
                    list,
                    (texture, view, crate::compose::Placement::WHOLE),
                    None,
                    &back,
                    (width, height),
                ) {
                    cm_compose.finish();
                    #[cfg(feature = "diagnostics")]
                    copy.wbi_end(wbi_tok);
                    copy.close();
                    crate::cardmeter::cancel_list(&copy.list);
                    tracing::warn!(%err, format = desc.Format.0, "could not record the single-plane draw; frame not shown");
                    return None;
                }
                let mut post = Vec::with_capacity(2);
                if tex_enh.is_none() && state != D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE {
                    post.push(transition(texture, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, state));
                }
                post.push(transition(&back, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_DEST));
                list.ResourceBarrier(&post);
                if let Some(l7) = copy_list7 {
                    crate::barriers::record_textures7(l7, &enh_post);
                }
                true
            } else {
                false
            };
            let mut enh_copy_post = Vec::new();
            if !composed {
                let mut pre = Vec::with_capacity(2);
                if tex_enh.is_none() && state != D3D12_RESOURCE_STATE_COPY_SOURCE {
                    pre.push(transition(texture, state, D3D12_RESOURCE_STATE_COPY_SOURCE));
                }
                pre.push(transition(
                    &back,
                    D3D12_RESOURCE_STATE_PRESENT,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                ));
                crate::barstat::rb(list, &pre);
                if let Some(t) = tex_enh.as_ref() {
                    let (enh_pre, post_vec) = crate::barriers::bracket(t, crate::barriers::ACCESS_COPY_SOURCE);
                    if let Some(l7) = copy_list7 {
                        crate::barriers::record_textures7(l7, &enh_pre);
                    }
                    enh_copy_post = post_vec;
                }
                list.CopyResource(&back, texture);
            }
            cm_compose.finish();
            // (`readback_plan.record_capture`: decided once per frame, cleanly
            // separated from screenshot `read_now` so `capture::ahead()` uses
            // `p.ahead` + `capture::save_after` while synchronous capture uses
            // `&p.copy` + `capture::save_read_back`.)
            #[cfg(feature = "diagnostics")]
            let capture = readback_plan
                .record_capture
                .then(|| {
                    if composed {
                        crate::barstat::rb(list, &[transition(
                            &back,
                            D3D12_RESOURCE_STATE_COPY_DEST,
                            D3D12_RESOURCE_STATE_COPY_SOURCE,
                        )]);
                        let res = crate::capture::read_back(&self.device, list, &back);
                        crate::barstat::rb(list, &[transition(
                            &back,
                            D3D12_RESOURCE_STATE_COPY_SOURCE,
                            D3D12_RESOURCE_STATE_COPY_DEST,
                        )]);
                        res
                    } else {
                        crate::capture::read_back(&self.device, list, texture)
                    }
                })
                .flatten();
            // What is shown: the composed back buffer, or the texture just
            // copied into it whole.
            let shot = shot.and_then(|path| {
                let read = if composed {
                    list.ResourceBarrier(&[transition(
                        &back,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                        D3D12_RESOURCE_STATE_COPY_SOURCE,
                    )]);
                    let read = crate::screenshot::read_back(&self.device, list, &back, 0);
                    list.ResourceBarrier(&[transition(
                        &back,
                        D3D12_RESOURCE_STATE_COPY_SOURCE,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                    )]);
                    read
                } else {
                    crate::screenshot::read_back(&self.device, list, texture, 0)
                };
                if read.is_none() {
                    tracing::warn!("screenshot not taken: no read-back buffer");
                }
                read.map(|(buffer, footprint)| (path, buffer, footprint))
            });
            #[cfg(feature = "diagnostics")]
            let probe = if slot.is_some() || composed {
                None
            } else {
                crate::capture::probe(&self.device, list, texture)
            };
            #[cfg(feature = "diagnostics")]
            let watched = if composed {
                if crate::popwatch::on() {
                    crate::barstat::rb(list, &[transition(
                        &back,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                        D3D12_RESOURCE_STATE_COPY_SOURCE,
                    )]);
                    let taken = crate::popwatch::take(&self.device, list, &back);
                    crate::barstat::rb(list, &[transition(
                        &back,
                        D3D12_RESOURCE_STATE_COPY_SOURCE,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                    )]);
                    taken
                } else {
                    None
                }
            } else {
                crate::popwatch::take(&self.device, list, texture)
            };
            #[cfg(test)]
            present_seen::read(&self.device, list, &back);
            crate::hang_watch::set_present(crate::hang_watch::PresentStage::OverlayDraw);
            {
                let _cm_hud = crate::cardmeter::NamedSpanGuard::begin(list, "hud_draw");
                p.hud.draw(self, copy, &back, (width, height), format);
            }
            let gpu_rec = p.recorder.record_frame(&self.device, list, &back, (width, height), format);
            #[cfg(not(feature = "diagnostics"))]
            let _ = frame;
            if composed {
                crate::barstat::rb(list, &[transition(
                    &back,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    D3D12_RESOURCE_STATE_PRESENT,
                )]);
            } else {
                let mut post = Vec::with_capacity(2);
                if tex_enh.is_none() && state != D3D12_RESOURCE_STATE_COPY_SOURCE {
                    post.push(transition(texture, D3D12_RESOURCE_STATE_COPY_SOURCE, state));
                }
                post.push(transition(
                    &back,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    D3D12_RESOURCE_STATE_PRESENT,
                ));
                crate::barstat::rb(list, &post);
                if let Some(l7) = copy_list7 {
                    crate::barriers::record_textures7(l7, &enh_copy_post);
                }
            }
            // Bridge Enhanced title planes into `LAYOUT_COMMON` only when an
            // external Legacy SDK (`FSR 3` or dual-plane `DLSS-G`) will read
            // them, restoring original layouts via `from_common` after `FSR 3`
            // so the title's cross-frame tracked layouts are never mutated.
            let dlss_fg_dual = crate::streamline::dlss_fg_active() && composed && overlay.is_some();
            let need_sdk_common = crate::streamline::fsr_fg_active() || dlss_fg_dual;
            let saved_tex = if need_sdk_common
                && let (Some(l7), Some(t)) = (copy_list7, tex_enh.as_ref())
            {
                crate::barriers::to_common(l7, t, false)
            } else {
                None
            };
            let saved_over = if need_sdk_common
                && composed
                && overlay.is_some()
                && let (Some(l7), Some(o)) = (copy_list7, over_enh.as_ref())
            {
                crate::barriers::to_common(l7, o, false)
            } else {
                None
            };
            let sdk_base_state = if tex_enh.is_some() { 0 } else { state_u32 };
            let sdk_overlay = overlay
                .filter(|_| composed)
                .map(|(o, s)| (o, if over_enh.is_some() { 0 } else { s }));
            // Sampled-slot bitmask readback + GPU clear (once every SWEEP_EVERY frames).
            let sampled_copied = crate::sampled::on_present(self, list, frame);
            // FSR 3 frame generation: this frame's prepare dispatch, last in
            // the list before the Present (its own descriptor heaps). `video`
            // is the class decided at this title present, not one sampled
            // again here or by the async present worker.
            crate::streamline::fsr::before_present(
                &self.device,
                &p.swap_chain,
                list,
                [width, height],
                format,
                (texture, sdk_base_state),
                composed && overlay.is_some(),
                video,
            );
            if !dlss_fg_dual && let Some(l7) = copy_list7 {
                if let (Some(t), Some(saved)) = (tex_enh.as_ref(), saved_tex) {
                    crate::barriers::from_common(l7, t, saved, false);
                }
                if let (Some(o), Some(saved)) = (over_enh.as_ref(), saved_over) {
                    crate::barriers::from_common(l7, o, saved, false);
                }
            }
            #[cfg(feature = "diagnostics")]
            copy.wbi_end(wbi_tok);
            copy.close();
            let sub = match slot {
                Some(i) => {
                    let Some(sub) = self.execute_own_direct(copy, opts.async_published) else {
                        // `P1-9 (A1)`: async present copy was cancelled (e.g.
                        // command list cast failed); do not update `p.ahead`,
                        // record/readback, or call `swap_chain.Present()`.
                        return None;
                    };
                    p.ahead[i].1 = sub.flight_number;
                    sub
                }
                None => {
                    debug_assert!(!opts.async_published);
                    self.execute(&[copy]);
                    PresentSubmission::default()
                }
            };
            if let Some(pending) = gpu_rec {
                p.recorder.submitted(pending, sub.direct_fence);
            }
            if sampled_copied {
                crate::sampled::sent(sub.direct_fence, frame);
            }
            #[cfg(feature = "diagnostics")]
            if let Some(taken) = watched {
                crate::popwatch::sent(taken, sub.flight_number, frame);
            }
            // The list was run and waited for (`read_now`): the rows are there.
            if let Some((path, buffer, footprint)) = shot {
                crate::screenshot::save(path, &buffer, &footprint);
            }
            #[cfg(feature = "diagnostics")]
            if let Some((buffer, footprint)) = capture {
                if slot.is_some() {
                    crate::capture::save_after(frame, buffer, footprint, sub.flight_number);
                } else {
                    crate::capture::save_read_back(frame, &buffer, &footprint);
                }
            }
            #[cfg(feature = "diagnostics")]
            crate::replay::record::present(texture, state);
            let mut showing = crate::timeline::span("the host's Present");
            // Frame generation: the frame's markers, constants and tags.
            let _marker_present = markers::scoped_queue(&self.queue, "Present");
            crate::hang_watch::set_present(crate::hang_watch::PresentStage::StreamlinePre);
            let presenting = crate::streamline::present_begins_with(
                frame,
                crate::streamline::Planes {
                    base: (texture, sdk_base_state),
                    overlay: sdk_overlay,
                    size: [width, height],
                },
                video,
                opts.fg_inputs,
            );
            crate::hang_watch::set_present(crate::hang_watch::PresentStage::StreamlinePresent);
            let called = crate::streamline::present_called(&presenting);
            #[cfg(feature = "diagnostics")]
            wbi::check_sync_point(&self.device, &self.queue, "before_present", None);
            crate::hang_watch::set_present(crate::hang_watch::PresentStage::SwapchainPresent);
            let gate_arrival = if crate::frame::pacing_owns_cap() {
                crate::frame::take_gate().and_then(crate::frame::Gate::wait)
            } else {
                None
            };
            let gate_entry = std::time::Instant::now();
            let p1_start = self.begin_present_window();
            let shown = p.swap_chain.Present(0, if p.presents_tearing { DXGI_PRESENT_ALLOW_TEARING } else { DXGI_PRESENT(0) });
            let p1_win = self.end_present_window(p1_start);
            if crate::watch::prof_refresh() {
                LAST_DXGI_PRESENT_US.store(p1_win.dxgi_present_us, Ordering::Relaxed);
            }
            #[cfg(feature = "diagnostics")]
            wbi::check_sync_point(&self.device, &self.queue, "after_present", None);
            let mut retry = None;
            let mut present_succeeded = shown.is_ok();
            let final_win = if shown.is_err() && p.presents_tearing {
                // Failed tearing present: commit its DXGI wall time with 0 FG overlap,
                // then measure the retry `Present()` strictly by itself (excluding the warning log).
                self.commit_present_window(p1_win, false);
                // A white window on an RTX 5070 at 1440p (2026-11-28): presents that may tear
                // were not shown. The rest of the run presents at the next refresh.
                tracing::warn!(code = %shown, frame, "a present shown at once was refused; presenting at the next refresh for the rest of the run");
                p.presents_tearing = false;
                let p2_start = self.begin_present_window();
                let r = p.swap_chain.Present(0, DXGI_PRESENT(0));
                let p2_win = self.end_present_window(p2_start);
                present_succeeded = r.is_ok();
                retry = Some(r.0);
                p2_win
            } else {
                if shown.is_err() && !p.present_refused {
                    p.present_refused = true;
                    tracing::warn!(code = %shown, frame, "a present was refused (logged once)");
                }
                p1_win
            };
            crate::streamline::present_returned(called);
            let fg_status = crate::streamline::present_ends(presenting, sub.direct_fence);
            let fg_active = fg_status.is_interpolating()
                || crate::streamline::dlss_fg_active()
                || crate::streamline::fsr_fg_active();
            crate::frame::set_generation_active(fg_active);
            crate::frame::note_last_present_accepted(present_succeeded);
            if let Some(arrival) = gate_arrival {
                arrival.finish(gate_entry, present_succeeded, &mut p.gate_stats);
            }
            if p.gate_logged.elapsed() >= std::time::Duration::from_secs(5) {
                p.gate_stats.report();
                p.gate_logged = std::time::Instant::now();
            }
            self.commit_present_window(final_win, present_succeeded && fg_status.is_interpolating());
            crate::streamline::fsr::presented(&p.swap_chain, frame);
            crate::hang_watch::set_present(crate::hang_watch::PresentStage::Done);
            crate::hang_watch::note_present();
            showing.next("the frame meter");
            p.hud.frame(p.meter.line_due());
            p.meter.frame(p.hwnd, shown.0, retry);
            showing.end();
            #[cfg(feature = "diagnostics")]
            let black = probe.is_some_and(|b| crate::capture::black(&b));
            // `P1-A9`: explicitly release `self.presenter` BEFORE waking sampled
            // slots (`sampled.rs:147-149` lock order contract) or predraining
            // async heap textures!
            drop(presentation);
            // Low-frequency (1 Hz) memory & shader-cache maintenance hooks
            // strictly outside `self.presenter`.
            {
                static MAINT_EPOCH: OnceLock<std::time::Instant> = OnceLock::new();
                static NEXT_MAINT_MS: std::sync::atomic::AtomicU64 =
                    std::sync::atomic::AtomicU64::new(0);
                let now_ms = MAINT_EPOCH
                    .get_or_init(std::time::Instant::now)
                    .elapsed()
                    .as_millis() as u64;
                let due = NEXT_MAINT_MS.load(Ordering::Relaxed);
                if now_ms >= due
                    && NEXT_MAINT_MS
                        .compare_exchange(
                            due,
                            now_ms.saturating_add(1_000),
                            Ordering::Relaxed,
                            Ordering::Relaxed,
                        )
                        .is_ok()
                {
                    crate::drivercache::trim_if_needed();
                    crate::ram::on_pressure_tick();
                }
            }
            crate::sampled::wake_pending();
            crate::draw::predrain_async_heap_textures();
            crate::hang_watch::set_present(crate::hang_watch::PresentStage::Idle);
            #[cfg(feature = "diagnostics")]
            return Some(black);
            #[cfg(not(feature = "diagnostics"))]
            Some(false)
        }
    }

    /// Lets the swap chain and what presents with it go, once everything
    /// sent has run (`victory upscaler-check`: before Streamline is shut
    /// down; nothing presents afterwards).
    pub(crate) fn drop_presenter(&self) {
        wait_published_sent();
        settle_now(WHY_SYNC);
        *self.presenter.lock().unwrap_or_else(|e| e.into_inner()) = Presentation::default();
    }

    /// DXGI's own present counters for the live swap chain (`victory
    /// upscaler-check --validate-framegen`): `GetLastPresentCount`, and
    /// `GetFrameStatistics`' present and refresh counts when DXGI has them.
    /// Through Streamline's proxy these are the native swap chain's, so they
    /// include presents frame generation made, unlike the SDK's own count.
    pub(crate) fn present_counts(&self) -> Option<(u32, Option<(u32, u32)>)> {
        let presentation = self.presenter.lock().unwrap_or_else(|e| e.into_inner());
        let p = presentation.presenter.as_ref()?;
        // SAFETY: plain queries on our live swap chain.
        unsafe {
            let last = p.swap_chain.GetLastPresentCount().ok()?;
            let mut stats = DXGI_FRAME_STATISTICS::default();
            let frame = p.swap_chain.GetFrameStatistics(&mut stats).ok().map(|()| (stats.PresentCount, stats.PresentRefreshCount));
            Some((last, frame))
        }
    }

    /// Whether the window we present to is the foreground window. DLSS
    /// Frame Generation makes no frames while it is not ("DLSS-G disabled:
    /// window not focused" in Streamline's log), with status 0.
    pub(crate) fn present_window_focused(&self) -> Option<bool> {
        let presentation = self.presenter.lock().unwrap_or_else(|e| e.into_inner());
        let hwnd = presentation.presenter.as_ref()?.hwnd;
        // SAFETY: a plain query.
        Some(unsafe { GetForegroundWindow() } == hwnd)
    }

    /// The foreground window's process id and class, and ours, for the FG
    /// probe's report of where focus went.
    pub(crate) fn foreground_owner(&self) -> String {
        let ours = self.presenter.lock().unwrap_or_else(|e| e.into_inner()).presenter.as_ref().map(|p| p.hwnd);
        // SAFETY: plain queries; the buffer outlives the call.
        unsafe {
            let front = GetForegroundWindow();
            let mut pid = 0;
            GetWindowThreadProcessId(front, Some(&mut pid));
            let mut class = [0u16; 128];
            let n = GetClassNameW(front, &mut class).max(0) as usize;
            format!(
                "foreground={front:?} pid={pid} class={} ours={ours:?} our_pid={}",
                String::from_utf16_lossy(&class[..n]),
                std::process::id()
            )
        }
    }

    /// Brings the window we present to to the foreground (`victory
    /// upscaler-check --validate-framegen` only). Windows grants this only
    /// to a process allowed the foreground (started from the foreground
    /// window, or after the user's input); otherwise the taskbar button
    /// flashes and the user clicks the window. Says whether it is in front.
    pub(crate) fn focus_present_window(&self) -> Option<bool> {
        let hwnd = self.presenter.lock().unwrap_or_else(|e| e.into_inner()).presenter.as_ref()?.hwnd;
        // SAFETY: plain calls on our own live window.
        unsafe {
            if IsIconic(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            }
            let _ = SetForegroundWindow(hwnd);
            Some(GetForegroundWindow() == hwnd)
        }
    }

    pub(super) fn presenter(
        &self,
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
    ) -> windows::core::Result<Presenter> {
        let hwnd = match title_window() {
            Some(hwnd) => hwnd,
            None => window(width, height)?,
        };
        self.log_video_memory("right before the swap chain is made");
        // SAFETY: plain object creation for our window.
        unsafe {
            let factory: IDXGIFactory2 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))?;
            let tearing = tearing(&factory);
            tracing::info!(tearing, "swap chain: frames shown as soon as presented (VICTORY_TEARING=0: at the next refresh)");
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: width,
                Height: height,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: BUFFERS,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                Flags: chain_flags(tearing).0 as u32,
                ..Default::default()
            };
            // FSR 3 frame generation (where DLSS Frame Generation does not
            // run): FidelityFX's frame interpolation swap chain.
            let fsr = crate::streamline::fsr::swap_chain(&factory, &self.device, &self.queue, hwnd, &desc);
            // With frame generation, through Streamline's factory proxy and
            // on its queue proxy: the swap chain is its proxy.
            let proxied = if fsr.is_some() { None } else { crate::streamline::swap_chain_factory(&factory) }.map(|(proxy, queue)| {
                proxy
                    .CreateSwapChainForHwnd(&queue, hwnd, &desc, None, None)
                    .and_then(|s| s.cast::<IDXGISwapChain3>())
            });
            let swap_chain = if let Some(swap_chain) = fsr { swap_chain } else { match proxied {
                Some(Ok(swap_chain)) => {
                    crate::streamline::swap_chain_made(true, None);
                    swap_chain
                }
                Some(Err(e)) => {
                    crate::streamline::swap_chain_made(false, Some(&e));
                    factory.CreateSwapChainForHwnd(&self.queue, hwnd, &desc, None, None)?.cast::<IDXGISwapChain3>()?
                }
                // (`VICTORY_STREAMLINE_PRESENT=1`, DLSS without frame
                // generation: Streamline's proxy of it, for its present hook.)
                None => crate::streamline::present_hooked(
                    factory.CreateSwapChainForHwnd(&self.queue, hwnd, &desc, None, None)?.cast::<IDXGISwapChain3>()?,
                ),
            } };
            no_alt_enter(&swap_chain, hwnd);
            let copy = self.new_list()?;
            copy.close();
            // Pre-allocate 3 ahead present lists so steady-state async Present
            // (`P0-A1`/`P1-9`) never needs to allocate D3D12 lists on `victory-send`
            // and never silently ignores allocation failures while advertising readiness.
            let mut ahead = Vec::with_capacity(3);
            for _ in 0..3 {
                let list = self.new_list()?;
                list.close();
                ahead.push((list, 0));
            }
            tracing::info!(width, height, format = format.0, "presenting to a window");
            self.log_video_memory("right after the swap chain is made");
            Ok(Presenter {
                swap_chain,
                width,
                height,
                format,
                copy,
                ahead,
                hwnd,
                meter: Meter::new(),
                composer: None,
                single: None,
                hud: hud::Hud::new(),
                recorder: recorder::GpuRecorder::new(&self.device, &self.fence),
                tearing,
                presents_tearing: tearing,
                present_refused: false,
                gate_stats: crate::frame::GateStats::default(),
                gate_logged: std::time::Instant::now(),
            })
        }
    }
}

/// The system's own Alt+Enter (a switch to exclusive full screen) is not
/// taken for `hwnd`, whichever way its swap chain was made: it hangs the
/// FidelityFX frame interpolation swap chain, and Streamline wants frame
/// generation off across a windowed/full-screen change (guide, 12.0). Our
/// window procedure turns Alt+Enter into borderless full screen instead.
/// `MakeWindowAssociation` goes to the factory that made the swap chain
/// (its parent), after the swap chain exists.
pub(super) fn no_alt_enter(swap_chain: &IDXGISwapChain3, hwnd: HWND) {
    // SAFETY: the live swap chain's own parent factory.
    unsafe {
        match swap_chain.GetParent::<IDXGIFactory1>() {
            Ok(parent) => {
                if let Err(e) = parent.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER) {
                    tracing::warn!(error = %e, "MakeWindowAssociation(NO_ALT_ENTER) failed");
                }
            }
            Err(e) => tracing::warn!(error = %e, "swap chain has no parent factory; Alt+Enter not taken from DXGI"),
        }
    }
}

/// The property our hook of the title's window procedure puts on the
/// windows the title makes (`TITLE_PROC` in `victory_hle::modules::lifecycle`).
pub(super) const TITLE_HOOK: PCWSTR = w!("victory.wndproc");

/// A visible top-level window of this process, as [`title_window`] finds it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Candidate {
    pub(super) hwnd: usize,
    /// Carries [`TITLE_HOOK`]: a window the title made.
    pub(super) hooked: bool,
    /// Its client area is not empty.
    pub(super) sized: bool,
}

/// Which of `candidates` (in z-order, topmost first) is the title's: the
/// one our hook marked, else the first with a client area. Pure, for testing.
pub(super) fn pick_title_window(candidates: &[Candidate]) -> Option<usize> {
    candidates
        .iter()
        .find(|c| c.hooked)
        .or_else(|| candidates.iter().find(|c| c.sized))
        .map(|c| c.hwnd)
}

/// A visible top-level window of this process: the one the title made, if
/// it made one. Not simply the first visible one: started under a
/// pseudoconsole (from Windows Terminal, or by a process that has one), this
/// process also owns a visible `PseudoConsoleWindow` of 0x0 pixels. When
/// that one was above the title's window in z-order, the swap chain was made
/// for it, and the title's window stayed white with no frame ever shown.
pub(super) fn title_window() -> Option<HWND> {
    extern "system" fn visit(hwnd: HWND, found: LPARAM) -> windows::core::BOOL {
        let mut process = 0;
        // SAFETY: a window handle from the enumeration; `found` is ours.
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut process));
            if process == windows::Win32::System::Threading::GetCurrentProcessId()
                && IsWindowVisible(hwnd).as_bool()
            {
                let mut area = RECT::default();
                let sized = GetClientRect(hwnd, &mut area).is_ok() && area.right > area.left && area.bottom > area.top;
                let hooked = !GetPropW(hwnd, TITLE_HOOK).0.is_null();
                (*(found.0 as *mut Vec<Candidate>)).push(Candidate { hwnd: hwnd.0 as usize, hooked, sized });
            }
        }
        true.into()
    }
    let mut found: Vec<Candidate> = Vec::new();
    // SAFETY: the callback only adds to `found`, which outlives the call.
    let _ = unsafe { EnumWindows(Some(visit), LPARAM(&raw mut found as isize)) };
    let picked = pick_title_window(&found);
    if !found.iter().any(|c| c.hooked) {
        tracing::info!(
            windows = found.len(),
            "no window of the title's among ours: presenting to the first with a client area, if any"
        );
    }
    picked.map(|hwnd| HWND(hwnd as *mut _))
}

