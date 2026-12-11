//! Performance pre-screening harness & Period-2 sawtooth pacing simulator
//! (`#[ignore = "perf-screen"]`).
//!
//! Every candidate CPU/pacing optimization is pre-screened here in `--release`
//! before spending single-rig live benchmark time:
//! 1. **Period-2 Sawtooth & Async-Submit Pacing Simulator**: deterministic
//!    discrete-event simulation of title recording, `victory-submit` (`BEHIND`),
//!    `victory-send`, host GPU, and `VICTORY_ASYNC_SUBMIT` (`frames_most`,
//!    `post_present_floor_us`, `coalesce_folded_us`, adaptive pacing). Calibrated
//!    to the measured PID 16440 `ALL_PLAY` baseline (`30.66 FPS` / `32.62 ms`,
//!    `13.67` 1% Low, `r1 = -0.502`, `r2 = +0.651`, `saw50/28 = 82`,
//!    `alt-sign = 87.8%`, `|d| p95 = 38.5 ms`, `GPU = 19.0 ms`, `BEHIND = 25.0 ms`).
//! 2. **Refresh 88% No-op Pre-Screen**: models the measured `39.6` flushes ×
//!    `22,892` items/frame workload where `87.9%` (`20,126` items) are no-ops
//!    ("known to copy nothing"), comparing full-scan HashMap lookup against
//!    flat-table + dirty-bitset filtering with strict bit-exact correctness checks.
//!
//! Run in `--release` (only when no live `[BENCH-LOCK]` is active):
//! ```text
//! cargo test --release -p victory-gpu --test perf_screen -- --ignored --nocapture
//! ```

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::hint::black_box;
use std::time::Instant;

// ---------------------------------------------------------------------------
// Shared pre-screen statistics & gate helpers
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct BenchStats {
    median_ns: f64,
    p95_ns: f64,
    iqr_ns: f64,
}

impl BenchStats {
    fn from_samples(mut ns: Vec<u128>) -> Self {
        assert!(ns.len() >= 20, "pre-screen requires >= 20 samples");
        ns.sort_unstable();
        let n = ns.len();
        let median_ns = if n % 2 == 1 {
            ns[n / 2] as f64
        } else {
            (ns[n / 2 - 1] as f64 + ns[n / 2] as f64) * 0.5
        };
        let p25 = ns[n / 4] as f64;
        let p75 = ns[(n * 3) / 4] as f64;
        let p95_idx = ((n as f64 * 0.95) as usize).min(n - 1);
        Self {
            median_ns,
            p95_ns: ns[p95_idx] as f64,
            iqr_ns: p75 - p25,
        }
    }
}

fn measure_screen<F: FnMut() -> u64>(warmup: usize, samples: usize, mut f: F) -> (BenchStats, u64) {
    let mut acc = 0u64;
    for _ in 0..warmup {
        acc ^= black_box(f());
    }
    let mut times = Vec::with_capacity(samples);
    for _ in 0..samples {
        let t0 = Instant::now();
        let out = black_box(f());
        let dt = t0.elapsed().as_nanos();
        acc ^= out;
        times.push(dt);
    }
    (BenchStats::from_samples(times), acc)
}

// ---------------------------------------------------------------------------
// Deterministic PRNG (xoshiro256** / splitmix64) for reproducible simulations
// ---------------------------------------------------------------------------

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    #[inline]
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform float in `[0.0, 1.0)`.
    #[inline]
    fn uniform(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 * (1.0 / ((1u64 << 53) as f64))
    }

    /// Approximate standard normal N(0, 1) via Bates/Irwin-Hall (sum of 6 uniforms - 3) * sqrt(2).
    #[inline]
    fn normal(&mut self) -> f64 {
        let s = self.uniform()
            + self.uniform()
            + self.uniform()
            + self.uniform()
            + self.uniform()
            + self.uniform();
        (s - 3.0) * std::f64::consts::SQRT_2
    }
}

// ---------------------------------------------------------------------------
// Frametime & Period-2 sawtooth statistics (matches perf_report.py exactly)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct FrameStats {
    avg_fps: f64,
    low1_fps: f64,
    ft_iqr_ms: f64,
    saw50_28: usize,
    saw_hud6_pct: f64,
    saw_hud10_pct: f64,
    r1: f64,
    r2: f64,
    alt_sign_pct: f64,
    delta_p50_ms: f64,
    delta_p95_ms: f64,
    avg_gpu_gap_ms: f64,
    avg_latency_ms: f64,
}

fn autocorr(arr: &[f64], lag: usize) -> f64 {
    if arr.len() <= lag + 1 {
        return 0.0;
    }
    let mean = arr.iter().sum::<f64>() / arr.len() as f64;
    let var: f64 = arr.iter().map(|&x| (x - mean) * (x - mean)).sum();
    if var <= 1e-12 {
        return 0.0;
    }
    let cov: f64 = (lag..arr.len()).map(|i| (arr[i] - mean) * (arr[i - lag] - mean)).sum();
    cov / var
}

fn compute_frame_stats(dts: &[f64], gpu_gaps: &[f64], latencies: &[f64]) -> FrameStats {
    let n = dts.len();
    assert!(n >= 10);
    let mut s = dts.to_vec();
    s.sort_by(|a, b| a.total_cmp(b));
    let avg_ms = s.iter().sum::<f64>() / n as f64;
    let ft_iqr_ms = s[(n * 3) / 4] - s[n / 4];

    let k1 = ((n as f64 * 0.01).ceil() as usize).max(1);
    let low1_ms = s[n - k1..].iter().sum::<f64>() / k1 as f64;

    let mut saw50_28 = 0usize;
    let mut deltas = Vec::with_capacity(n - 1);
    let mut abs_deltas = Vec::with_capacity(n - 1);
    for i in 1..n {
        let a = dts[i - 1];
        let b = dts[i];
        if (a > 50.0 && b < 28.0) || (a < 28.0 && b > 50.0) {
            saw50_28 += 1;
        }
        let d = b - a;
        deltas.push(d);
        abs_deltas.push(d.abs());
    }
    abs_deltas.sort_by(|a, b| a.total_cmp(b));
    let delta_p50_ms = abs_deltas[abs_deltas.len() / 2];
    let delta_p95_ms = abs_deltas[((abs_deltas.len() as f64 * 0.95) as usize).min(abs_deltas.len() - 1)];

    let mut alt_count = 0usize;
    let mut alt_denom = 0usize;
    let mut saw_hud6 = 0usize;
    let mut saw_hud10 = 0usize;
    for i in 1..deltas.len() {
        let prev = deltas[i - 1];
        let cur = deltas[i];
        if prev != 0.0 && cur != 0.0 {
            alt_denom += 1;
            if (prev > 0.0) != (cur > 0.0) {
                alt_count += 1;
                let mag = prev.abs().min(cur.abs());
                if mag >= 6.0 {
                    saw_hud6 += 1;
                }
                if mag >= 10.0 {
                    saw_hud10 += 1;
                }
            }
        }
    }
    let alt_sign_pct = if alt_denom > 0 { 100.0 * alt_count as f64 / alt_denom as f64 } else { 0.0 };
    let saw_hud6_pct = 100.0 * saw_hud6 as f64 / n as f64;
    let saw_hud10_pct = 100.0 * saw_hud10 as f64 / n as f64;

    FrameStats {
        avg_fps: 1000.0 / avg_ms,
        low1_fps: 1000.0 / low1_ms,
        ft_iqr_ms,
        saw50_28,
        saw_hud6_pct,
        saw_hud10_pct,
        r1: autocorr(dts, 1),
        r2: autocorr(dts, 2),
        alt_sign_pct,
        delta_p50_ms,
        delta_p95_ms,
        avg_gpu_gap_ms: gpu_gaps.iter().sum::<f64>() / gpu_gaps.len().max(1) as f64,
        avg_latency_ms: latencies.iter().sum::<f64>() / latencies.len().max(1) as f64,
    }
}

// ---------------------------------------------------------------------------
// 1. Period-2 Sawtooth & Async-Submit Pacing Simulator
// ---------------------------------------------------------------------------

/// Post-present pacing policy on `victory-submit` (`behind.rs:664-695`).
#[derive(Clone, Copy, Debug)]
enum PacerPolicy {
    /// Fixed floor in ms when `presents == 0` (`VICTORY_PACER_FLOOR_US`, current code).
    FixedFloorWhenEmptyMs(f64),
    /// Fixed floor in ms whenever GPU has backlog (`flights_in_air >= 2`),
    /// removing the `presents == 0 && runs < 18` bypass (`@researcher` #21).
    FixedFloorOnBacklogMs(f64),
    /// `@researcher` #21 proposal: pace whenever GPU has backlog with
    /// `clamp(ema_gpu * scale, min_ms, max_ms)` (never caps below GPU ceiling).
    BacklogAdaptiveGpu { scale: f64, min_ms: f64, max_ms: f64 },
    /// Adaptive floor targeting `ema_dt * scale` whenever GPU has backlog,
    /// damped into `[min_ms, max_ms]`.
    BacklogAdaptiveEma { scale: f64, min_ms: f64, max_ms: f64 },
    /// Adaptive floor targeting `max(ema_gpu, ema_behind_coalesced) * scale`
    /// whenever GPU has backlog.
    BacklogAdaptiveGpuBehind { scale: f64, min_ms: f64, max_ms: f64 },
}

#[derive(Clone, Debug)]
struct PacingConfig {
    name: &'static str,
    /// `VICTORY_SUBMIT_FRAMES` (`frames_most` in `behind.rs`).
    frames_most: usize,
    /// Mean `victory-submit` (`BEHIND`) work when the frame is already buffered
    /// in the lane and submissions coalesce into few joined flushes (ms).
    behind_coalesced_ms: f64,
    /// Extra `BEHIND` work (ms) incurred when `victory-submit` chases a frame
    /// whose submissions trickle in un-coalesced (more flushes, `refreshes_ms`,
    /// `watch_ms`, and `JOIN_STOP` empty/folded misses). Scales down as
    /// `refreshes_ms` / `watch_ms` are optimized.
    uncoalesced_penalty_ms: f64,
    /// Title-side CPU + thin-list recording duration for a frame (ms).
    title_record_ms: f64,
    /// Host GPU execution time per frame (ms).
    gpu_ms: f64,
    /// `victory-send` + DXGI present overhead (ms), overlapped with `BEHIND`.
    send_ms: f64,
    /// `RELAY/LAND` latency after GPU completion before `Late::Signal(f-2)`
    /// releases the title's 2-frame fence (`host.rs:4803-4806`, `#32`).
    relay_land_ms: f64,
    /// `VICTORY_COALESCE_FOLDED_US` micro-wait budget converted to ms.
    coalesce_wait_ms: f64,
    /// Optional Early First-Wave Kick fraction (`0.0` = monolithic single mega-batch;
    /// `0.25` = when GPU is idle or on its last flight `gpu_cursor <= sub_begin + 4ms`,
    /// kick Wave 1 = 25% of frame immediately so GPU starts at `t ~ 3.7ms` while
    /// Wave 2 = 75% overlaps under Wave 1 GPU, `#32`).
    early_wave_frac: f64,
    /// Optional frame-start coalesce hold (ms): when `victory-submit` sees the
    /// first submission of a new frame while `presents == 0` and GPU still has
    /// backlog, wait up to `frame_start_hold_ms` (or until `Present` arrives)
    /// so submissions coalesce into large joined batches instead of chasing
    /// piecemeal trickle-in.
    frame_start_hold_ms: f64,
    /// Tail-spike scale (`1.0` = PID 16440 baseline with 72 PSO-evict reloads +
    /// cell-crossing surges; `0.25` = after `#31`/`#33` PSO-evict fix + `SEND`/
    /// `DESCRIPTOR` surge fixes).
    spike_scale: f64,
    /// Pre-`Job::Present` pacer (`#121` item 4 / `#126`): `Some((ema_alpha,
    /// floor_ratio, min_ms, max_ms))` holds each present until `prev_shown +
    /// clamp(ratio * ema_dt, min, max)` while the GPU has backlog.
    present_pace: Option<(f64, f64, f64, f64)>,
    /// When `true` (`#219` P0), `present_pace` runs on `victory-send` instead of
    /// `victory-submit`, so `victory-submit` overlaps Frame N+1 prep underneath
    /// Frame N's GPU flights instead of sleeping until GPU drains idle.
    pace_on_send: bool,
    /// Post-present pacing policy on `victory-submit`.
    pacer: PacerPolicy,
    /// Number of simulated frames (matches PID 16440 `ALL_PLAY` n=922).
    frames: usize,
    /// Warmup frames discarded before measuring steady-state metrics.
    warmup: usize,
}

impl PacingConfig {
    /// Calibrated to PID 16440 `ALL_PLAY` (n=922):
    /// `30.66 FPS (32.62ms)`, `13.67 1% Low (73.1ms)`, `r1=-0.502`, `r2=+0.651`,
    /// `saw50/28=82`, `alt-sign=87.8%`, `|d| p95=38.5ms`, `GPU=19.0ms`, `BEHIND=25.0ms`.
    fn pid16440_baseline() -> Self {
        Self {
            name: "PID 16440 baseline (frames=2, BEHIND=25ms, floor=18ms)",
            frames_most: 2,
            behind_coalesced_ms: 19.5,
            uncoalesced_penalty_ms: 21.0,
            title_record_ms: 16.5,
            gpu_ms: 19.0,
            send_ms: 6.9,
            relay_land_ms: 8.7,
            coalesce_wait_ms: 0.8,
            early_wave_frac: 0.0,
            frame_start_hold_ms: 0.0,
            spike_scale: 1.0,
            present_pace: None,
            pace_on_send: false,
            pacer: PacerPolicy::FixedFloorWhenEmptyMs(18.0),
            frames: 922,
            warmup: 60,
        }
    }
}

/// Deterministic discrete-event simulator of the 3-stage async submit pipeline:
///
/// ```text
/// Title (record + wait_presents(frames_most) + 2-frame GPU swapchain sync)
///    │  pushes K=16 submissions over [t_title_start, t_title_end] + Present
///    ▼
/// Lane (bounded by frames_most presents)
///    │  victory-submit prepares submissions (coalesced if already in Lane,
///    │  otherwise trickle-chasing with uncoalesced_penalty_ms + idle wait)
///    │  then applies post-present pacer when presents == 0
///    ▼
/// victory-send (pipelined) ──► Host GPU (19.0ms ± jitter) ──► Present timestamp
/// ```
fn simulate_pacing(cfg: &PacingConfig, seed: u64) -> FrameStats {
    let mut rng = Rng::new(seed);
    let total = cfg.warmup + cfg.frames;

    // Timestamps indexed by frame number `f`.
    let mut title_start = vec![0.0_f64; total];
    let mut title_present = vec![0.0_f64; total];
    let mut submit_done = vec![0.0_f64; total];
    let mut send_done = vec![0.0_f64; total];
    let mut gpu_done = vec![0.0_f64; total];
    let mut fence_done = vec![0.0_f64; total];

    let mut dts = Vec::with_capacity(cfg.frames);
    let mut gpu_gaps = Vec::with_capacity(cfg.frames);
    let mut latencies = Vec::with_capacity(cfg.frames);

    let mut ema_dt = cfg.behind_coalesced_ms.max(cfg.gpu_ms);
    let mut ema_gpu = cfg.gpu_ms;
    let mut ema_behind = cfg.behind_coalesced_ms;
    let mut prev_present_t = 0.0_f64;
    let mut ema_shown = cfg.gpu_ms;
    let mut submit_cursor = 0.0_f64;
    let mut send_cursor = 0.0_f64;
    let mut gpu_cursor = 0.0_f64;

    // Occasional world-streaming / HWRT / shader-spike disturbances (matches
    // PID 16440 p99/max tail without dominating the median).
    let spike_prob = 0.012;

    for f in 0..total {
        // 1. Title starts recording frame `f` once:
        //    - Previous frame's title Present returned (which waited for
        //      `presents <= frames_most`, i.e. frame `f - frames_most - 1`
        //      completed on `victory-submit`).
        //    - Title's 2-frame-in-flight GPU command-allocator fence cleared
        //      (`fence_done[f - 2] = gpu_done[f - 2] + relay_land_ms`, `#32`).
        let t_prev_title = if f > 0 { title_present[f - 1] } else { 0.0 };
        let t_lane_gate = if f > cfg.frames_most {
            submit_done[f - cfg.frames_most - 1]
        } else {
            0.0
        };
        let t_gpu_gate = if f >= 2 { fence_done[f - 2] } else { 0.0 };
        title_start[f] = t_prev_title.max(t_lane_gate).max(t_gpu_gate);

        let rec_jitter = (rng.normal() * 1.4).clamp(-3.5, 5.0);
        let rec_spike = if rng.uniform() < spike_prob {
            (12.0 + rng.uniform() * 14.0) * cfg.spike_scale
        } else {
            0.0
        };
        let rec_ms = (cfg.title_record_ms + rec_jitter + rec_spike).max(8.0);
        title_present[f] = title_start[f] + rec_ms;

        // 2. `victory-submit` begins frame `f` at `submit_cursor` (after
        //    previous frame's post-present pacer), or when the first submission
        //    of frame `f` arrives (~12% into title recording).
        //    If `frame_start_hold_ms > 0` and `Present(f)` is not yet in the
        //    Lane while GPU still has work (`gpu_cursor > sub_begin`), hold up
        //    to `frame_start_hold_ms` (releasing early at `title_present[f]`)
        //    so submissions coalesce into large joined batches.
        let first_sub_at = title_start[f] + rec_ms * 0.12;
        let mut sub_begin = submit_cursor.max(first_sub_at);
        if cfg.frame_start_hold_ms > 0.0
            && sub_begin < title_present[f]
            && gpu_cursor > sub_begin + 1.0
        {
            sub_begin = (sub_begin + cfg.frame_start_hold_ms).min(title_present[f]);
        }

        // How much of frame `f` is ALREADY buffered in the Lane when
        // `victory-submit` starts it?
        //   buffered_frac = 1.0  => entire frame was already queued (full coalescing!)
        //   buffered_frac = 0.0  => lane was drained dry; chasing trickle-in subs
        let buffered_frac = ((sub_begin - title_start[f]) / rec_ms).clamp(0.0, 1.0);
        // `coalesce_wait_ms` modestly recovers partial coalescing when chasing,
        // up to ~15% at 2ms, at the cost of a small micro-wait.
        let coalesce_help = (cfg.coalesce_wait_ms * 0.08).min(0.18) * (1.0 - buffered_frac);
        let effective_uncoalesced = (1.0 - buffered_frac - coalesce_help).max(0.0);

        // Fragmented (un-coalesced) frames suffer extra flush/refresh/watch work
        // proportional to `effective_uncoalesced`, PLUS cannot finish before
        // `title_present[f]` + tail submission prep.
        let behind_jitter = (rng.normal() * 1.5).clamp(-4.0, 5.5);
        let behind_spike = if rng.uniform() < spike_prob {
            (14.0 + rng.uniform() * 18.0) * cfg.spike_scale
        } else {
            0.0
        };
        let work_ms = (cfg.behind_coalesced_ms
            + effective_uncoalesced * cfg.uncoalesced_penalty_ms
            + behind_jitter
            + behind_spike)
            .max(5.0);

        // Also cannot present frame `f` until title actually queued `Present(f)`
        // plus the final submission's prep slice (~18% of `work_ms`).
        let finish_if_continuous = sub_begin + work_ms;
        let finish_after_title = title_present[f] + work_ms * (0.18 + 0.30 * effective_uncoalesced);
        let sub_end = finish_if_continuous.max(finish_after_title);
        submit_done[f] = sub_end;

        // 3. `victory-send` + Host GPU (pipelined behind `victory-submit`).
        //    When `early_wave_frac > 0` and GPU is idle or on its last flight
        //    (`gpu_cursor <= sub_begin + 4.0`), Wave 1 (`early_wave_frac` of
        //    frame) kicks early so GPU starts running while Wave 2 prepares!
        let send_jitter = (rng.normal() * 0.5).clamp(-1.5, 2.0);
        let send_ms = (cfg.send_ms + send_jitter).max(2.0);
        let gpu_jitter = (rng.normal() * 1.1).clamp(-3.0, 4.0);
        let gpu_ms = (cfg.gpu_ms + gpu_jitter).max(10.0);

        let (s_end, g_gap, g_end) = if cfg.early_wave_frac > 0.0 && gpu_cursor <= sub_begin + 4.0 {
            let w1 = cfg.early_wave_frac;
            let w2 = 1.0 - w1;
            let sub_w1 = sub_begin + (sub_end - sub_begin) * w1;
            let s1_begin = send_cursor.max(sub_w1);
            let s1_end = s1_begin + send_ms * w1;
            let g1_begin = gpu_cursor.max(s1_end);
            let gap1 = (g1_begin - gpu_cursor).max(0.0);
            let g1_end = g1_begin + gpu_ms * w1;

            let s2_begin = s1_end.max(sub_end);
            let s2_end = s2_begin + send_ms * w2;
            let g2_begin = g1_end.max(s2_end);
            let gap2 = (g2_begin - g1_end).max(0.0);
            let g2_end = g2_begin + gpu_ms * w2;
            (s2_end, gap1 + gap2, g2_end)
        } else {
            let s_begin = send_cursor.max(sub_end);
            let s_end = s_begin + send_ms;
            let g_begin = gpu_cursor.max(s_end);
            let g_gap = (g_begin - gpu_cursor).max(0.0);
            let g_end = g_begin + gpu_ms;
            (s_end, g_gap, g_end)
        };
        send_done[f] = s_end;
        send_cursor = s_end;
        gpu_done[f] = g_end;
        gpu_cursor = g_end;
        fence_done[f] = g_end + cfg.relay_land_ms;

        // Observed displayed frametime is `shown[f] - shown[f - 1]`, where
        // `shown = gpu_done` unless the pre-present pacer holds the present.
        let mut shown_t = g_end;
        let mut pace_block = 0.0_f64;
        if let Some((alpha, ratio, min_ms, max_ms)) = cfg.present_pace
            && f > 0
            && gpu_cursor > sub_end + 1.0
        {
            let floor = (ratio * ema_shown).clamp(min_ms, max_ms);
            let target = prev_present_t + floor;
            if target > shown_t {
                pace_block = target - shown_t;
                shown_t = target;
            }
            let _ = alpha;
        }
        if f > 0 {
            let dt = shown_t - prev_present_t;
            let a = cfg.present_pace.map_or(0.15, |p| p.0);
            ema_shown = ema_shown * (1.0 - a) + dt * a;
            ema_dt = ema_dt * 0.85 + dt * 0.15;
            ema_gpu = ema_gpu * 0.85 + gpu_ms * 0.15;
            ema_behind = ema_behind * 0.85 + work_ms * 0.15;
            if f >= cfg.warmup {
                dts.push(dt);
                gpu_gaps.push(g_gap);
                latencies.push(shown_t - title_start[f]);
            }
        }
        prev_present_t = shown_t;

        // 4. Post-present pacer on `victory-submit` (`behind.rs:664-695`):
        //    `gpu_has_backlog` is true whenever `gpu_cursor > sub_end` (host GPU
        //    is still busy with >=1-2 flights in flight).
        let prev_sub = if f > 0 { submit_done[f - 1] } else { 0.0 };
        let sub_elapsed = sub_end - prev_sub;
        let next_title_done_est = title_present[f] + cfg.title_record_ms;
        let lane_nearly_empty = sub_end < next_title_done_est - 2.0;
        let gpu_has_backlog = gpu_cursor > sub_end + 1.0;

        let (apply_pacer, floor_ms, release_early_on_present) = match cfg.pacer {
            PacerPolicy::FixedFloorWhenEmptyMs(ms) => (lane_nearly_empty && gpu_has_backlog, ms, true),
            PacerPolicy::FixedFloorOnBacklogMs(ms) => (gpu_has_backlog, ms, false),
            PacerPolicy::BacklogAdaptiveGpu { scale, min_ms, max_ms } => {
                (gpu_has_backlog, (ema_gpu * scale).clamp(min_ms, max_ms), false)
            }
            PacerPolicy::BacklogAdaptiveEma { scale, min_ms, max_ms } => {
                (gpu_has_backlog, (ema_dt * scale).clamp(min_ms, max_ms), false)
            }
            PacerPolicy::BacklogAdaptiveGpuBehind { scale, min_ms, max_ms } => {
                (gpu_has_backlog, (ema_gpu.max(ema_behind) * scale).clamp(min_ms, max_ms), false)
            }
        };

        if apply_pacer && floor_ms > 0.0 && sub_elapsed < floor_ms {
            let target = prev_sub + floor_ms;
            submit_cursor = if release_early_on_present {
                target.min(next_title_done_est)
            } else {
                target
            };
        } else {
            submit_cursor = sub_end;
        }
        // When `present_pace` runs on `victory-submit` (`!pace_on_send`), the
        // wait blocks `victory-submit` from starting Frame N+1. When offloaded
        // to `victory-send` (`pace_on_send`, `#219` P0), `victory-submit` starts
        // Frame N+1 immediately while `victory-send` paces `Present(N)`.
        if !cfg.pace_on_send {
            submit_cursor += pace_block;
        }
    }

    compute_frame_stats(&dts, &gpu_gaps, &latencies)
}

// ---------------------------------------------------------------------------
// 2. Refresh 88% No-op Workload Pre-Screen (PID 16440: 39.6 flushes, 22,892 items)
// ---------------------------------------------------------------------------

#[derive(Default)]
struct AddressHash(u64);

impl Hasher for AddressHash {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = self.0.wrapping_mul(0x9E37_79B9_7F4A_7C15).wrapping_add(b as u64);
        }
    }
    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.0 = (i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }
}

type ByKey<V> = HashMap<usize, V, BuildHasherDefault<AddressHash>>;

#[derive(Clone, Copy)]
struct RefreshItem {
    key: usize,
    span_idx: u32,
    from: usize,
    to: usize,
}

struct RefreshFrameWorkload {
    /// 40 flushes per frame, totalling ~22,892 items (87.9% already clean / no-op).
    flushes: Vec<Vec<RefreshItem>>,
    /// Per-span `ahead` range `(from, to)` covering 87.9% of items.
    ahead_spans: Vec<(usize, usize)>,
    /// Key -> `(from, to)` map mirroring `Batch::ahead`.
    ahead_map: ByKey<(usize, usize)>,
    /// Bitset of dirty spans (12.1% set).
    dirty_bits: Vec<u64>,
    num_spans: usize,
}

fn build_refresh_workload(seed: u64) -> RefreshFrameWorkload {
    let mut rng = Rng::new(seed);
    let num_spans = 4_096usize;
    let flushes_per_frame = 40usize;
    let items_per_flush = 572usize; // 40 * 572 = 22,880 items/frame (PID 16440: 22,892)

    let mut ahead_spans = Vec::with_capacity(num_spans);
    let mut ahead_map = ByKey::with_capacity_and_hasher(num_spans, BuildHasherDefault::default());
    let mut dirty_bits = vec![0u64; num_spans.div_ceil(64)];

    for i in 0..num_spans {
        let key = 0x1000_0000usize + i * 0x1000;
        let is_active = rng.uniform() < 0.121; // 12.1% active, 87.9% no-op
        if is_active {
            ahead_spans.push((usize::MAX, 0));
            dirty_bits[i >> 6] |= 1u64 << (i & 63);
        } else {
            ahead_spans.push((0, 0x10000));
            ahead_map.insert(key, (0, 0x10000));
        }
    }

    let mut flushes = Vec::with_capacity(flushes_per_frame);
    for _ in 0..flushes_per_frame {
        let mut flush = Vec::with_capacity(items_per_flush);
        for _ in 0..items_per_flush {
            let idx = (rng.next_u64() as usize) % num_spans;
            let key = 0x1000_0000usize + idx * 0x1000;
            let from = ((rng.next_u64() as usize) & 0x3F) * 256;
            let len = (((rng.next_u64() as usize) & 0xF) + 1) * 256;
            flush.push(RefreshItem {
                key,
                span_idx: idx as u32,
                from,
                to: from + len,
            });
        }
        flushes.push(flush);
    }

    RefreshFrameWorkload { flushes, ahead_spans, ahead_map, dirty_bits, num_spans }
}

/// Baseline: per-item HashMap probe into `ahead_map` + per-flush `HashMap` merge.
fn refresh_baseline(w: &RefreshFrameWorkload) -> Vec<(usize, usize, usize)> {
    let mut merged: Vec<(usize, usize, usize)> = Vec::new();
    let mut index: ByKey<usize> = ByKey::default();
    let mut out = Vec::with_capacity(3_000);
    for flush in &w.flushes {
        merged.clear();
        index.clear();
        for item in flush {
            if let Some(&(af, at)) = w.ahead_map.get(&item.key)
                && af <= item.from
                && at >= item.to
            {
                continue;
            }
            if let Some(&pos) = index.get(&item.key) {
                let e = &mut merged[pos];
                e.1 = e.1.min(item.from);
                e.2 = e.2.max(item.to);
            } else {
                index.insert(item.key, merged.len());
                merged.push((item.key, item.from, item.to));
            }
        }
        out.extend_from_slice(&merged);
    }
    out
}

/// Candidate: dense bitset pre-filter + flat `span_idx` merge table (zero per-item
/// HashMap hashing on the 87.9% no-op path, zero allocations across flushes).
fn refresh_bitset_flat(
    w: &RefreshFrameWorkload,
    slot_pos: &mut [u32],
    touched: &mut Vec<u32>,
    merged: &mut Vec<(usize, usize, usize)>,
) -> Vec<(usize, usize, usize)> {
    let mut out = Vec::with_capacity(3_000);
    for flush in &w.flushes {
        merged.clear();
        touched.clear();
        for item in flush {
            let idx = item.span_idx as usize;
            // Single L1 bit-test eliminates 87.9% of items before touching any map.
            if (w.dirty_bits[idx >> 6] & (1u64 << (idx & 63))) == 0 {
                let (af, at) = w.ahead_spans[idx];
                if af <= item.from && at >= item.to {
                    continue;
                }
            }
            let pos = slot_pos[idx];
            if pos != u32::MAX {
                let e = &mut merged[pos as usize];
                e.1 = e.1.min(item.from);
                e.2 = e.2.max(item.to);
            } else {
                slot_pos[idx] = merged.len() as u32;
                touched.push(item.span_idx);
                merged.push((item.key, item.from, item.to));
            }
        }
        for &idx in touched.iter() {
            slot_pos[idx as usize] = u32::MAX;
        }
        out.extend_from_slice(merged);
    }
    out
}

// ---------------------------------------------------------------------------
// Fast CI sanity tests (non-ignored, <5ms)
// ---------------------------------------------------------------------------

#[test]
fn pacing_simulator_reproduces_period2_sawtooth_baseline() {
    let base = simulate_pacing(&PacingConfig::pid16440_baseline(), 0x16440);
    // Must reproduce PID 16440's qualitative & quantitative Period-2 sawtooth:
    // Avg ~28..35 FPS, negative lag-1 r1 < -0.25, positive lag-2 r2 > +0.25,
    // high alternating-sign ratio > 70%, and non-trivial saw50/28 count.
    assert!(base.avg_fps > 26.0 && base.avg_fps < 36.0, "unexpected baseline avg_fps={:.2}", base.avg_fps);
    assert!(base.r1 < -0.25, "expected negative r1 Period-2 signature, got {:.3}", base.r1);
    assert!(base.r2 > 0.25, "expected positive r2 Period-2 signature, got {:.3}", base.r2);
    assert!(base.alt_sign_pct > 70.0, "expected alt_sign > 70%, got {:.1}%", base.alt_sign_pct);
    assert!(base.saw50_28 > 20, "expected saw50/28 > 20, got {}", base.saw50_28);
}

#[test]
fn refresh_noop_prescreen_candidate_is_bit_exact() {
    let w = build_refresh_workload(0xC0FFEE);
    let expected = refresh_baseline(&w);
    let mut slot_pos = vec![u32::MAX; w.num_spans];
    let mut touched = Vec::with_capacity(512);
    let mut merged = Vec::with_capacity(512);
    let actual = refresh_bitset_flat(&w, &mut slot_pos, &mut touched, &mut merged);
    assert_eq!(expected, actual, "optimized refresh filter must be 100% bit-exact");
    assert!(slot_pos.iter().all(|&p| p == u32::MAX), "scratch table must reset cleanly");
}

// ---------------------------------------------------------------------------
// Release Pre-Screen Suites (`#[ignore = "perf-screen"]`)
// ---------------------------------------------------------------------------

#[test]
#[ignore = "perf-screen"]
fn screen_period2_pacing_matrix() {
    let base = PacingConfig::pid16440_baseline();
    let scenarios: Vec<PacingConfig> = vec![
        base.clone(),
        PacingConfig {
            name: "A1: frames_most = 1 (tighter cap)",
            frames_most: 1,
            ..base.clone()
        },
        PacingConfig {
            name: "A2: frames_most = 3 (deeper queue)",
            frames_most: 3,
            ..base.clone()
        },
        PacingConfig {
            name: "B1: Pacer OFF (floor = 0ms)",
            pacer: PacerPolicy::FixedFloorWhenEmptyMs(0.0),
            ..base.clone()
        },
        PacingConfig {
            name: "B2: Empty-only floor = 24ms",
            pacer: PacerPolicy::FixedFloorWhenEmptyMs(24.0),
            ..base.clone()
        },
        PacingConfig {
            name: "B3: Backlog floor = 24ms (no empty bypass)",
            pacer: PacerPolicy::FixedFloorOnBacklogMs(24.0),
            ..base.clone()
        },
        PacingConfig {
            name: "B4: Backlog floor = 27ms (no empty bypass)",
            pacer: PacerPolicy::FixedFloorOnBacklogMs(27.0),
            ..base.clone()
        },
        PacingConfig {
            name: "B5: #21 Backlog GPU*0.92 [18..23.5ms]",
            pacer: PacerPolicy::BacklogAdaptiveGpu { scale: 0.92, min_ms: 18.0, max_ms: 23.5 },
            ..base.clone()
        },
        PacingConfig {
            name: "B6: Backlog Adaptive EMA*0.85 [16..28ms]",
            pacer: PacerPolicy::BacklogAdaptiveEma { scale: 0.85, min_ms: 16.0, max_ms: 28.0 },
            ..base.clone()
        },
        PacingConfig {
            name: "B7: Backlog max(GPU,BEHIND)*1.05 [16..28]",
            pacer: PacerPolicy::BacklogAdaptiveGpuBehind { scale: 1.05, min_ms: 16.0, max_ms: 28.0 },
            ..base.clone()
        },
        PacingConfig {
            name: "C1: Coalesce folded wait = 2.0ms",
            coalesce_wait_ms: 2.0,
            ..base.clone()
        },
        PacingConfig {
            name: "C2: Frame-start coalesce hold = 8ms",
            frame_start_hold_ms: 8.0,
            ..base.clone()
        },
        PacingConfig {
            name: "C3: Frame-start coalesce hold = 12ms",
            frame_start_hold_ms: 12.0,
            ..base.clone()
        },
        PacingConfig {
            name: "D1: Cut BEHIND -4ms (25 -> 21ms, pen 17ms)",
            behind_coalesced_ms: 16.5,
            uncoalesced_penalty_ms: 17.0,
            ..base.clone()
        },
        PacingConfig {
            name: "D2: Cut BEHIND -8ms, pen still 13ms",
            behind_coalesced_ms: 13.5,
            uncoalesced_penalty_ms: 13.0,
            ..base.clone()
        },
        PacingConfig {
            name: "D3: Cut BEHIND -8ms + NO flush-split pen(4ms)",
            behind_coalesced_ms: 13.5,
            uncoalesced_penalty_ms: 4.0,
            ..base.clone()
        },
        PacingConfig {
            name: "D4: Cut BEHIND -8ms + pen=4ms + hold=8ms",
            behind_coalesced_ms: 13.5,
            uncoalesced_penalty_ms: 4.0,
            frame_start_hold_ms: 8.0,
            ..base.clone()
        },
        PacingConfig {
            name: "D5: Cut BEHIND -10ms + pen=3ms + title -3ms",
            behind_coalesced_ms: 11.5,
            uncoalesced_penalty_ms: 3.0,
            title_record_ms: 13.5,
            ..base.clone()
        },
        PacingConfig {
            name: "E1: #32 Early First-Wave Kick (25%) alone",
            early_wave_frac: 0.25,
            ..base.clone()
        },
        PacingConfig {
            name: "E2: D3 (BEHIND-8,pen4) + Early-Wave 25%",
            behind_coalesced_ms: 13.5,
            uncoalesced_penalty_ms: 4.0,
            early_wave_frac: 0.25,
            ..base.clone()
        },
        PacingConfig {
            name: "E3: E2 + SEND 6.9->3.8 + RELAY 8.7->4.5",
            behind_coalesced_ms: 13.5,
            uncoalesced_penalty_ms: 4.0,
            send_ms: 3.8,
            relay_land_ms: 4.5,
            early_wave_frac: 0.25,
            ..base.clone()
        },
        PacingConfig {
            name: "E4: E3 + PSO/Surge spikes -75% (#31/#32)",
            behind_coalesced_ms: 13.5,
            uncoalesced_penalty_ms: 4.0,
            send_ms: 3.8,
            relay_land_ms: 4.5,
            early_wave_frac: 0.25,
            spike_scale: 0.25,
            ..base.clone()
        },
        PacingConfig {
            name: "E5: E4 + title -3ms (Full Wave 1+2 target)",
            behind_coalesced_ms: 11.5,
            uncoalesced_penalty_ms: 3.0,
            title_record_ms: 13.5,
            send_ms: 3.8,
            relay_land_ms: 4.5,
            early_wave_frac: 0.25,
            spike_scale: 0.25,
            ..base.clone()
        },
    ];

    println!("\n=== Period-2 Sawtooth & Async-Submit Pacing Pre-Screen (n={} frames, 3 seeds avg) ===", base.frames);
    println!(
        "{:<45} | {:>6} | {:>6} | {:>5} | {:>6} | {:>6} | {:>5} | {:>6} | {:>5} | {:>5}",
        "Scenario", "AvgFPS", "1%Low", "saw50", "r1", "r2", "alt%", "|d|p95", "gapms", "latms"
    );
    println!("{}", "-".repeat(122));

    let seeds = [0x16440_u64, 0x26440_u64, 0x36440_u64];
    for sc in &scenarios {
        let runs: Vec<FrameStats> = seeds.iter().map(|&s| simulate_pacing(sc, s)).collect();
        let k = runs.len() as f64;
        let avg_fps = runs.iter().map(|r| r.avg_fps).sum::<f64>() / k;
        let low1_fps = runs.iter().map(|r| r.low1_fps).sum::<f64>() / k;
        let saw50 = runs.iter().map(|r| r.saw50_28 as f64).sum::<f64>() / k;
        let r1 = runs.iter().map(|r| r.r1).sum::<f64>() / k;
        let r2 = runs.iter().map(|r| r.r2).sum::<f64>() / k;
        let alt = runs.iter().map(|r| r.alt_sign_pct).sum::<f64>() / k;
        let dp95 = runs.iter().map(|r| r.delta_p95_ms).sum::<f64>() / k;
        let gap = runs.iter().map(|r| r.avg_gpu_gap_ms).sum::<f64>() / k;
        let lat = runs.iter().map(|r| r.avg_latency_ms).sum::<f64>() / k;
        println!(
            "{:<45} | {:>6.2} | {:>6.2} | {:>5.1} | {:>+6.3} | {:>+6.3} | {:>4.1}% | {:>6.1} | {:>5.1} | {:>5.1}",
            sc.name, avg_fps, low1_fps, saw50, r1, r2, alt, dp95, gap, lat
        );
    }
}

#[test]
#[ignore = "perf-screen"]
fn screen_refresh_88pct_noop_workload() {
    let w = build_refresh_workload(0xC0FFEE);
    let mut slot_pos = vec![u32::MAX; w.num_spans];
    let mut touched = Vec::with_capacity(512);
    let mut merged = Vec::with_capacity(512);

    // Correctness check before timing.
    let exp = refresh_baseline(&w);
    let act = refresh_bitset_flat(&w, &mut slot_pos, &mut touched, &mut merged);
    assert_eq!(exp, act, "refresh candidate must be 100% bit-exact");

    let (base_st, base_chk) = measure_screen(5, 30, || {
        let out = refresh_baseline(black_box(&w));
        out.len() as u64 ^ out.first().map_or(0, |x| x.1 as u64)
    });
    let (opt_st, opt_chk) = measure_screen(5, 30, || {
        let out = refresh_bitset_flat(black_box(&w), &mut slot_pos, &mut touched, &mut merged);
        out.len() as u64 ^ out.first().map_or(0, |x| x.1 as u64)
    });
    assert_eq!(base_chk, opt_chk);

    let speedup_pct = (1.0 - opt_st.median_ns / base_st.median_ns) * 100.0;
    println!("\n=== Refresh 88% No-op Pre-Screen (40 flushes x 572 = 22,880 items/frame) ===");
    println!(
        "Baseline (HashMap probe): median = {:7.1} us/f | p95 = {:7.1} us/f | IQR = {:5.1} us",
        base_st.median_ns / 1000.0,
        base_st.p95_ns / 1000.0,
        base_st.iqr_ns / 1000.0
    );
    println!(
        "Bitset + flat table:      median = {:7.1} us/f | p95 = {:7.1} us/f | IQR = {:5.1} us",
        opt_st.median_ns / 1000.0,
        opt_st.p95_ns / 1000.0,
        opt_st.iqr_ns / 1000.0
    );
    println!(
        "Speedup: {:.1}% ({:.2}x) => {}",
        speedup_pct,
        base_st.median_ns / opt_st.median_ns,
        if speedup_pct >= 15.0 { "[PRE-SCREEN PASS]" } else { "[PRE-SCREEN REJECT]" }
    );
    assert!(speedup_pct >= 15.0, "expected >= 15% speedup, got {:.1}%", speedup_pct);
}

/// PID 24124 (`wave3a-fix`, native 1440p HWRT) calibration target:
/// `29.45 FPS`, `12.83` 1% Low, `r1 = -0.71`, `saw50/28 = 229`, `|d| p95 = 49 ms`,
/// `gpu_busy = 22.5 ms`, `BEHIND = 23.1 ms`, `gap_behind = 5.6 ms`.
fn pid24124_baseline() -> PacingConfig {
    PacingConfig {
        name: "W4 baseline (24124-like, no present pacer)",
        behind_coalesced_ms: 16.0,
        uncoalesced_penalty_ms: 10.0,
        title_record_ms: 15.5,
        gpu_ms: 22.5,
        send_ms: 6.8,
        relay_land_ms: 8.7,
        spike_scale: 0.5,
        ..PacingConfig::pid16440_baseline()
    }
}

#[test]
#[ignore = "perf-screen"]
fn screen_present_pacer_matrix() {
    let base = pid24124_baseline();
    let mut scenarios = vec![base.clone()];
    for &alpha in &[0.10_f64, 0.25] {
        for &ratio in &[0.82_f64, 0.88, 0.92, 0.97] {
            scenarios.push(PacingConfig {
                name: Box::leak(format!("P: alpha={alpha:.2} ratio={ratio:.2} clamp[16,28]").into_boxed_str()),
                present_pace: Some((alpha, ratio, 16.0, 28.0)),
                ..base.clone()
            });
        }
    }
    scenarios.push(PacingConfig {
        name: "P: alpha=0.10 ratio=0.92 clamp[16,24]",
        present_pace: Some((0.10, 0.92, 16.0, 24.0)),
        ..base.clone()
    });
    // Same pacer on top of the -4 ms BEHIND / -3 ms SEND wave-4 target.
    let faster = PacingConfig {
        behind_coalesced_ms: 13.0,
        uncoalesced_penalty_ms: 7.0,
        send_ms: 4.5,
        ..base.clone()
    };
    scenarios.push(PacingConfig { name: "F: faster CPU, no pacer", ..faster.clone() });
    scenarios.push(PacingConfig {
        name: "F: faster CPU + pacer a=0.10 r=0.92",
        present_pace: Some((0.10, 0.92, 16.0, 28.0)),
        ..faster
    });

    println!("\n=== Pre-Present Pacer Pre-Screen (24124-like, n={} frames, 3 seeds avg) ===", base.frames);
    println!(
        "{:<44} | {:>6} | {:>6} | {:>5} | {:>6} | {:>6} | {:>6} | {:>5}",
        "Scenario", "AvgFPS", "1%Low", "saw50", "r1", "r2", "|d|p95", "latms"
    );
    println!("{}", "-".repeat(104));
    let seeds = [0x24124_u64, 0x34124_u64, 0x44124_u64];
    for sc in &scenarios {
        let runs: Vec<FrameStats> = seeds.iter().map(|&s| simulate_pacing(sc, s)).collect();
        let k = runs.len() as f64;
        let m = |f: fn(&FrameStats) -> f64| runs.iter().map(f).sum::<f64>() / k;
        println!(
            "{:<44} | {:>6.2} | {:>6.2} | {:>5.1} | {:>+6.3} | {:>+6.3} | {:>6.1} | {:>5.1}",
            sc.name,
            m(|r| r.avg_fps),
            m(|r| r.low1_fps),
            m(|r| r.saw50_28 as f64),
            m(|r| r.r1),
            m(|r| r.r2),
            m(|r| r.delta_p95_ms),
            m(|r| r.avg_latency_ms)
        );
    }
}

#[test]
#[ignore = "perf-screen"]
fn screen_wave6_send_pacer() {
    // Calibrated to PID 12668 (`wave5b`, strict IEEE 0xbc):
    // `30.65 FPS`, `16.40` 1% Low, `saw50/28=17`, `gpu_busy=22.1ms`, `PREP=21.9ms`,
    // `gpu_gap_behind=6.14ms`, `VICTORY_PRESENT_PACE` running on `victory-submit` (`max=28ms`).
    let w5b = PacingConfig {
        name: "W5B base: submit-pacer [16,28ms] (12668)",
        behind_coalesced_ms: 17.0,
        uncoalesced_penalty_ms: 9.0,
        title_record_ms: 15.0,
        gpu_ms: 21.5,
        send_ms: 6.5,
        relay_land_ms: 8.5,
        spike_scale: 0.35,
        present_pace: Some((0.10, 0.90, 16.0, 28.0)),
        pace_on_send: false,
        ..PacingConfig::pid16440_baseline()
    };
    let scenarios = vec![
        w5b.clone(),
        PacingConfig {
            name: "W6-A: send-pacer [16,28ms] (offload submit)",
            pace_on_send: true,
            ..w5b.clone()
        },
        PacingConfig {
            name: "W6-B: send-pacer [16,23.5ms] (#219 P0)",
            present_pace: Some((0.10, 0.90, 16.0, 23.5)),
            pace_on_send: true,
            ..w5b.clone()
        },
        PacingConfig {
            name: "W6-C: W6-B + idle-GPU lead-off (2p/8l=12%)",
            present_pace: Some((0.10, 0.90, 16.0, 23.5)),
            pace_on_send: true,
            early_wave_frac: 0.12,
            ..w5b.clone()
        },
        PacingConfig {
            name: "W6-D: W6-C + BEHIND -3.5ms (#218/#219 P3)",
            behind_coalesced_ms: 13.5,
            uncoalesced_penalty_ms: 6.0,
            present_pace: Some((0.10, 0.90, 16.0, 23.5)),
            pace_on_send: true,
            early_wave_frac: 0.12,
            ..w5b.clone()
        },
        PacingConfig {
            name: "W6-E: W6-D + GPU 21.5->19.0ms (SAFE_FMAD+P1)",
            behind_coalesced_ms: 13.5,
            uncoalesced_penalty_ms: 6.0,
            gpu_ms: 19.0,
            present_pace: Some((0.10, 0.90, 16.0, 23.5)),
            pace_on_send: true,
            early_wave_frac: 0.12,
            ..w5b.clone()
        },
        PacingConfig {
            name: "W6-F: W6-E + RELAY 8.5->5.5ms + SEND 4.8ms",
            behind_coalesced_ms: 13.5,
            uncoalesced_penalty_ms: 6.0,
            gpu_ms: 19.0,
            send_ms: 4.8,
            relay_land_ms: 5.5,
            present_pace: Some((0.10, 0.90, 16.0, 23.5)),
            pace_on_send: true,
            early_wave_frac: 0.12,
            ..w5b
        },
    ];

    println!("\n=== Wave 6 #219 P0 Send-Pacer & Lead-Off Pre-Screen (n=922 frames, 3 seeds avg) ===");
    println!(
        "{:<46} | {:>6} | {:>6} | {:>5} | {:>6} | {:>6} | {:>5} | {:>5}",
        "Scenario", "AvgFPS", "1%Low", "saw50", "r1", "|d|p95", "gapms", "latms"
    );
    println!("{}", "-".repeat(106));
    let seeds = [0x12668_u64, 0x22668_u64, 0x32668_u64];
    for sc in &scenarios {
        let runs: Vec<FrameStats> = seeds.iter().map(|&s| simulate_pacing(sc, s)).collect();
        let k = runs.len() as f64;
        let m = |f: fn(&FrameStats) -> f64| runs.iter().map(f).sum::<f64>() / k;
        println!(
            "{:<46} | {:>6.2} | {:>6.2} | {:>5.1} | {:>+6.3} | {:>6.1} | {:>5.1} | {:>5.1}",
            sc.name,
            m(|r| r.avg_fps),
            m(|r| r.low1_fps),
            m(|r| r.saw50_28 as f64),
            m(|r| r.r1),
            m(|r| r.delta_p95_ms),
            m(|r| r.avg_gpu_gap_ms),
            m(|r| r.avg_latency_ms)
        );
    }
}

#[test]
#[ignore = "perf-screen"]
fn screen_wave7_flat_pacer() {
    // Compare MAX_US (28, 36, 45, 50 ms) x ratio (0.90, 0.95, 0.98, 1.00) across:
    //  - Regime A (`23036`-like 31 FPS driving: 28ms / 38-48ms teeth)
    //  - Regime B (`160222`-like 25 FPS heavy driving: 27.5ms / 58-68ms teeth)
    //  - Regime C (`40 FPS` fast regime: verify zero FPS ratcheting!)
    let reg_a = PacingConfig {
        name: "A-base (31 FPS, cap=28ms, r=0.90)",
        behind_coalesced_ms: 17.0,
        uncoalesced_penalty_ms: 9.5,
        title_record_ms: 15.0,
        gpu_ms: 21.5,
        send_ms: 6.5,
        relay_land_ms: 8.5,
        spike_scale: 0.35,
        present_pace: Some((0.10, 0.90, 16.0, 28.0)),
        pace_on_send: false,
        ..PacingConfig::pid16440_baseline()
    };
    let reg_b = PacingConfig {
        name: "B-base (25 FPS, cap=28ms, r=0.90)",
        behind_coalesced_ms: 21.5,
        uncoalesced_penalty_ms: 16.0,
        title_record_ms: 16.5,
        gpu_ms: 24.5,
        send_ms: 7.5,
        relay_land_ms: 9.5,
        spike_scale: 0.50,
        present_pace: Some((0.10, 0.90, 16.0, 28.0)),
        pace_on_send: false,
        ..PacingConfig::pid16440_baseline()
    };
    let reg_c = PacingConfig {
        name: "C-base (40 FPS, cap=28ms, r=0.90)",
        behind_coalesced_ms: 12.5,
        uncoalesced_penalty_ms: 5.0,
        title_record_ms: 13.0,
        gpu_ms: 18.0,
        send_ms: 4.5,
        relay_land_ms: 5.0,
        spike_scale: 0.25,
        present_pace: Some((0.10, 0.90, 16.0, 28.0)),
        pace_on_send: false,
        ..PacingConfig::pid16440_baseline()
    };

    let mut scenarios = Vec::new();
    for (tag, base) in [("A(31fps)", &reg_a), ("B(25fps)", &reg_b), ("C(40fps)", &reg_c)] {
        scenarios.push(PacingConfig {
            name: Box::leak(format!("{tag} NO pacer").into_boxed_str()),
            present_pace: None,
            ..base.clone()
        });
        for &(max_ms, ratio) in &[
            (28.0, 0.90),
            (45.0, 0.90),
            (45.0, 0.95),
            (45.0, 0.98),
            (45.0, 1.00),
            (50.0, 0.96),
        ] {
            scenarios.push(PacingConfig {
                name: Box::leak(format!("{tag} cap={max_ms:.0}ms r={ratio:.2}").into_boxed_str()),
                present_pace: Some((0.10, ratio, 16.0, max_ms)),
                ..base.clone()
            });
        }
    }

    println!("\n=== Wave 7 Flat-Line HUD Sawtooth Pre-Screen (n=922 frames, 3 seeds avg) ===");
    println!(
        "{:<30} | {:>6} | {:>6} | {:>5} | {:>6} | {:>6} | {:>5} | {:>6} | {:>6}",
        "Scenario", "AvgFPS", "1%Low", "iqr", "hud6%", "hud10%", "r1", "|d|p50", "|d|p95"
    );
    println!("{}", "-".repeat(102));
    let seeds = [0x23036_u64, 0x33036_u64, 0x43036_u64];
    for sc in &scenarios {
        let runs: Vec<FrameStats> = seeds.iter().map(|&s| simulate_pacing(sc, s)).collect();
        let k = runs.len() as f64;
        let m = |f: fn(&FrameStats) -> f64| runs.iter().map(f).sum::<f64>() / k;
        println!(
            "{:<30} | {:>6.2} | {:>6.2} | {:>5.1} | {:>5.1}% | {:>5.1}% | {:>+5.2} | {:>6.1} | {:>6.1}",
            sc.name,
            m(|r| r.avg_fps),
            m(|r| r.low1_fps),
            m(|r| r.ft_iqr_ms),
            m(|r| r.saw_hud6_pct),
            m(|r| r.saw_hud10_pct),
            m(|r| r.r1),
            m(|r| r.delta_p50_ms),
            m(|r| r.delta_p95_ms),
        );
    }
}
