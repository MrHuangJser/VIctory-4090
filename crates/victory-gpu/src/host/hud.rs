//! Launcher-controlled in-game performance HUD (compact side card, Scheme A)
//! and its pixel-identical WYSIWYG preview renderer for the native Windows
//! launcher GUI.
//!
//! Replaces the legacy F1 settings menu, F2 advisor, and F3 stats panel.
//! Initial visibility, corner docking, per-core CPU display mode, visible
//! sections, and integer pixel scale are configured from the launcher/env
//! (`VICTORY_HUD`, `VICTORY_HUD_POS`, `VICTORY_HUD_CPU_MODE`,
//! `VICTORY_HUD_ITEMS`, `VICTORY_HUD_SCALE`), and visibility can be toggled
//! instantaneously in-game at any time with `F3`.
//!
//! Sampling runs at most once every 500 ms on the presenter thread (using
//! `ntdll!NtQuerySystemInformation(SystemProcessorPerformanceInformation)` for
//! per-core CPU utilisation, monotonic `HUD_CARD_IDLE_US` / `HUD_CPU_SUBMIT_US`
//! counters for per-frame GPU/CPU milliseconds, DXGI for VRAM, and
//! `K32GetProcessMemoryInfo` + `GlobalMemoryStatusEx` for real physical RAM
//! working set, system RAM usage, and commit headroom). The resulting RGB image
//! is encoded into the swap-chain pixel format and blitted with a single
//! `CopyTextureRegion`, adding negligible GPU cost and zero extra shaders.

use std::collections::VecDeque;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

use super::font::{encode_pixel, glyph, pixel_bytes};
use super::{Host, HostList, transition};

const UPDATE_EVERY: Duration = Duration::from_millis(500);
const FIRST_SAMPLE_EVERY: Duration = Duration::from_millis(100);
/// Rolling window used to compute real-time 1% low FPS / frame time.
const LOW_1PCT_WINDOW: Duration = Duration::from_secs(10);
/// Upper bound on stored frame intervals so 1% low sorting stays O(1) memory and <20 us.
const LOW_1PCT_MAX_SAMPLES: usize = 1024;
const UPLOADS: usize = 4;

static HUD_VISIBLE: OnceLock<AtomicBool> = OnceLock::new();
/// Pending live HUD config pushed from `VICTORY_LIVE_CONFIG` (`live_config.rs`).
static HUD_LIVE_CFG: std::sync::Mutex<Option<HudConfig>> = std::sync::Mutex::new(None);

fn visible_flag() -> &'static AtomicBool {
    HUD_VISIBLE.get_or_init(|| AtomicBool::new(HudConfig::from_env().enabled))
}

/// Applies an updated [`HudConfig`] live from the launcher config watcher.
pub(crate) fn apply_live_config(cfg: HudConfig) {
    visible_flag().store(cfg.enabled, Ordering::Release);
    *HUD_LIVE_CFG.lock().unwrap_or_else(|e| e.into_inner()) = Some(cfg);
    tracing::info!(
        enabled = cfg.enabled,
        pos = cfg.position.as_str(),
        cpu_mode = cfg.cpu_mode.as_str(),
        items = %cfg.items.to_csv(),
        "HUD configuration updated live"
    );
}

/// Returns whether the in-game performance HUD is currently visible
/// (initialised from `VICTORY_HUD` and toggled live via `F3`).
pub fn visible() -> bool {
    visible_flag().load(Ordering::Acquire)
}

/// Toggles the in-game performance HUD visibility (`F3` hotkey) and returns
/// the new visibility state.
pub fn toggle_visible() -> bool {
    !visible_flag().fetch_xor(true, Ordering::AcqRel)
}

// Colour palette matching the approved Scheme A compact dark card mockup.
const COL_BG: [u8; 3] = [11, 14, 20];
const COL_BORDER: [u8; 3] = [52, 63, 82];
const COL_DIVIDER: [u8; 3] = [34, 42, 56];
const COL_TILE: [u8; 3] = [21, 27, 38];
const COL_TRACK: [u8; 3] = [32, 39, 52];
const COL_TEXT: [u8; 3] = [243, 246, 251];
const COL_MUTED: [u8; 3] = [148, 163, 184];
const COL_SUB: [u8; 3] = [203, 213, 225];
const COL_GREEN: [u8; 3] = [74, 222, 128];
const COL_CYAN: [u8; 3] = [56, 189, 248];
const COL_MINT: [u8; 3] = [167, 243, 208];
const COL_AMBER: [u8; 3] = [251, 191, 36];
const COL_YELLOW: [u8; 3] = [250, 204, 21];
const COL_RED: [u8; 3] = [248, 113, 113];
const COL_OFF: [u8; 3] = [100, 116, 139];

/// Logical base card width (at 1x logical pixel scale before `scale` multiplier).
/// Sized at `220` (`INNER_W = 210`) so the card stays narrow and unobtrusive
/// while still fitting 16-column 2-digit labels (`cell_w = 13 px`) on 32-thread CPUs.
const CARD_W: u32 = 220;
const PAD: u32 = 5;
const INNER_W: u32 = CARD_W - 2 * PAD;

/// Screen corner where the compact performance card docks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HudPosition {
    #[default]
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

impl HudPosition {
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "top-right" | "topright" | "tr" => Self::TopRight,
            "bottom-left" | "bottomleft" | "bl" => Self::BottomLeft,
            "bottom-right" | "bottomright" | "br" => Self::BottomRight,
            _ => Self::TopLeft,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::TopLeft => "top-left",
            Self::TopRight => "top-right",
            Self::BottomLeft => "bottom-left",
            Self::BottomRight => "bottom-right",
        }
    }
}

/// How per-core CPU utilisation is visualised inside the compact HUD card.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HudCpuMode {
    /// Vertical heat-coloured bars with percentage readout beneath every logical core.
    #[default]
    LogicalBars,
    /// Two-column horizontal progress bars aggregated per physical core.
    PhysicalGrid,
}

impl HudCpuMode {
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "physical" | "phys" | "grid" => Self::PhysicalGrid,
            _ => Self::LogicalBars,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::LogicalBars => "logical",
            Self::PhysicalGrid => "physical",
        }
    }
}

/// Which metric sections are rendered inside the HUD card.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HudItems {
    pub fps: bool,
    pub features: bool,
    pub resolution: bool,
    pub gpu: bool,
    pub memory: bool,
    pub engine: bool,
    pub cpu_cores: bool,
}

impl Default for HudItems {
    fn default() -> Self {
        Self {
            fps: true,
            features: true,
            resolution: true,
            gpu: true,
            memory: true,
            engine: true,
            cpu_cores: true,
        }
    }
}

impl HudItems {
    pub fn parse_csv(csv: &str) -> Self {
        let trimmed = csv.trim();
        if trimmed.is_empty() {
            return Self::default();
        }
        let mut out = Self {
            fps: false,
            features: false,
            resolution: false,
            gpu: false,
            memory: false,
            engine: false,
            cpu_cores: false,
        };
        for tok in trimmed.split(',').map(|s| s.trim().to_ascii_lowercase()) {
            match tok.as_str() {
                "fps" => out.fps = true,
                "features" | "rt" | "dlss" => out.features = true,
                "res" | "resolution" => out.resolution = true,
                "gpu" => out.gpu = true,
                "mem" | "memory" | "ram" | "vram" => out.memory = true,
                "engine" | "cache" | "shaders" | "pso" => out.engine = true,
                "cpu" | "cpu_cores" | "cores" => out.cpu_cores = true,
                "all" => return Self::default(),
                _ => {}
            }
        }
        out
    }

    pub fn to_csv(self) -> String {
        let mut v = Vec::new();
        if self.fps {
            v.push("fps");
        }
        if self.features {
            v.push("features");
        }
        if self.resolution {
            v.push("res");
        }
        if self.gpu {
            v.push("gpu");
        }
        if self.memory {
            v.push("mem");
        }
        if self.engine {
            v.push("engine");
        }
        if self.cpu_cores {
            v.push("cpu");
        }
        v.join(",")
    }

    pub fn any(self) -> bool {
        self.fps
            || self.features
            || self.resolution
            || self.gpu
            || self.memory
            || self.engine
            || self.cpu_cores
    }
}

/// Complete configuration for the in-game performance HUD.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HudConfig {
    pub enabled: bool,
    pub position: HudPosition,
    pub cpu_mode: HudCpuMode,
    pub items: HudItems,
}

impl Default for HudConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            position: HudPosition::TopLeft,
            cpu_mode: HudCpuMode::LogicalBars,
            items: HudItems::default(),
        }
    }
}

impl HudConfig {
    /// Reads HUD configuration from launcher-injected environment variables.
    pub fn from_env() -> Self {
        let enabled = std::env::var_os("VICTORY_HUD").is_some_and(|v| v == "1");
        let position = std::env::var("VICTORY_HUD_POS")
            .map(|v| HudPosition::parse(&v))
            .unwrap_or_default();
        let cpu_mode = std::env::var("VICTORY_HUD_CPU_MODE")
            .map(|v| HudCpuMode::parse(&v))
            .unwrap_or_default();
        let items = std::env::var("VICTORY_HUD_ITEMS")
            .map(|v| HudItems::parse_csv(&v))
            .unwrap_or_default();
        Self {
            enabled,
            position,
            cpu_mode,
            items,
        }
    }
}

/// Telemetry snapshot rendered into the HUD card (live in-game or simulated in the launcher preview).
#[derive(Clone, Debug)]
pub struct HudSnapshot {
    pub base_fps: f64,
    pub frame_ms: f64,
    /// Rolling 1% low base FPS (mean of the slowest 1% of frames over the last 10 s).
    pub low_1pct_fps: f64,
    /// Rolling 1% low frame time in milliseconds (`1000 / low_1pct_fps`).
    pub low_1pct_ms: f64,
    /// Whether the async GPU back-buffer NVENC recorder is actively capturing.
    pub recording: bool,
    /// Recent frame intervals (ms, oldest->newest, up to 70 bars) for the MangoHud/RTSS-style frametime graph.
    pub frametime_history_ms: Vec<f32>,
    pub fg_fps: Option<f64>,
    pub fg_mult_badge: String,
    pub rt_label: String,
    pub rt_active: bool,
    pub dlss_label: String,
    pub dlss_active: bool,
    pub fg_label: String,
    pub fg_active: bool,
    pub output_res: [u32; 2],
    pub dlss_res: Option<[u32; 2]>,
    pub gpu_util_pct: f64,
    pub gpu_busy_ms: f64,
    /// Per-frame GPU idle gap (time the host queue had nothing queued, ms).
    pub gpu_gap_ms: f64,
    /// Portion of `gpu_gap_ms` while the submitting thread held the lock and worked (ms).
    pub gpu_gap_behind_ms: f64,
    /// Per-frame CPU->GPU transport layer time (title-RAM refreshes, copies, card uploads, ms).
    pub xfer_up_ms: f64,
    /// Per-frame GPU->CPU copy-back transport layer time (relay compare/write-back, ms).
    pub xfer_back_ms: f64,
    /// Per-frame GPU-side transfer list time (card sync + compare lists, ms).
    pub xfer_card_ms: f64,
    pub vram_used_gb: f64,
    pub vram_budget_gb: f64,
    pub vram_shared_gb: f64,
    /// Process real physical RAM usage (`WorkingSetSize`) in GiB.
    pub ram_resident_gb: f64,
    /// System-wide physical RAM currently occupied (`ullTotalPhys - ullAvailPhys`) in GiB.
    pub ram_sys_used_gb: f64,
    /// Process private virtual commit (`PagefileUsage`) in GiB.
    pub ram_used_gb: f64,
    /// Machine total physical RAM (`ullTotalPhys`) in GiB.
    pub ram_total_gb: f64,
    /// Windows OS commit limit (`ullTotalPageFile`) in GiB.
    pub ram_commit_limit_gb: f64,
    /// Windows remaining OS commit headroom (`ullAvailPageFile`) in GiB.
    pub ram_commit_avail_gb: f64,
    /// Translated/kept shader count and combined container + DXIL RAM footprint (MiB).
    pub shader_count: u64,
    pub shader_mb: f64,
    /// Live host PSO count (`loaded + made`) and active pipeline library mapped bytes (MiB).
    pub pso_count: u64,
    pub pso_lib_mb: f64,
    /// Texture pool occupied VRAM (GiB), free block headroom (GiB), and streaming queue `(due, waiting)`.
    pub tex_pool_gb: f64,
    pub tex_free_gb: f64,
    pub tex_due: u64,
    pub tex_waiting: u64,
    /// Buffer mirror VRAM (`buf_card`, GiB), file-backed CPU shadow live bytes (GiB), and HWRT BVH/BLAS VRAM (GiB).
    pub buf_mirror_gb: f64,
    pub shadow_file_gb: f64,
    pub hwrt_bvh_gb: f64,
    /// Per-frame CPU submission/preparation time in milliseconds.
    pub cpu_ms: f64,
    pub cpu_avg_pct: f64,
    /// Per-logical-core utilisation in `0..=100`.
    pub cpu_cores: Vec<u8>,
}

/// Builds a realistic preview snapshot reflecting the launcher's current graphics settings.
pub fn preview_snapshot(
    output_res: [u32; 2],
    dlss_mode: &str,
    dlss_preset: &str,
    fg_mult: u32,
    fg_type: &str,
    rt_mode: &str,
    logical_cores: usize,
) -> HudSnapshot {
    let dlss_norm = dlss_mode.trim().to_ascii_lowercase();
    let dlss_active = !matches!(dlss_norm.as_str(), "" | "off");
    let scale = match dlss_norm.as_str() {
        "quality" => 1.0 / 1.5,
        "balanced" => 1.0 / 1.724,
        "performance" => 0.5,
        "ultraperformance" => 1.0 / 3.0,
        _ => 1.0,
    };
    let dlss_res = dlss_active.then(|| {
        [
            ((output_res[0] as f64) * scale).round() as u32,
            ((output_res[1] as f64) * scale).round() as u32,
        ]
    });
    let dlss_label = if !dlss_active {
        "OFF".to_owned()
    } else {
        let short = match dlss_norm.as_str() {
            "ultraperformance" => "ULTRA P",
            "performance" => "PERF",
            "balanced" => "BAL",
            "quality" => "QUALITY",
            "dlaa" => "DLAA",
            other => other,
        };
        let p = dlss_preset.trim().to_ascii_uppercase();
        if p.len() == 1 {
            format!("{short} {p}")
        } else {
            short.to_owned()
        }
    };
    let (rt_label, rt_active) = match rt_mode.trim().to_ascii_lowercase().as_str() {
        "hwrt" => ("HWRT ON".to_owned(), true),
        "swrt" => ("SW RT".to_owned(), true),
        _ => ("OFF".to_owned(), false),
    };
    let base_fps = match (rt_active, dlss_active) {
        (true, true) => 42.4,
        (true, false) => 38.6,
        (false, true) => 56.2,
        (false, false) => 48.0,
    };
    let fg_active = fg_mult >= 2;
    let fg_fps = fg_active.then_some(base_fps * f64::from(fg_mult));
    let fg_backend = match fg_type.trim().to_ascii_lowercase().as_str() {
        "fsr" => "FSR3",
        "fsr4" => "FSR4",
        _ => "DLSS",
    };
    let fg_label = if fg_active {
        format!("{fg_backend} {fg_mult}X")
    } else {
        "OFF".to_owned()
    };
    let fg_mult_badge = if fg_active {
        format!("{fg_mult}X")
    } else {
        "--".to_owned()
    };
    let n = logical_cores.clamp(4, 32);
    let mut cpu_cores = Vec::with_capacity(n);
    for i in 0..n {
        let v = match i {
            0 => 92,
            1 => 76,
            2..=5 => 64u8.saturating_sub((i as u8) * 3),
            6..=11 => 46u8.saturating_sub(((i - 6) as u8) * 3),
            _ => 26u8.saturating_sub(((i - 12) as u8).min(18)),
        };
        cpu_cores.push(v);
    }
    let cpu_avg_pct = cpu_cores.iter().map(|&c| f64::from(c)).sum::<f64>() / n as f64;
    let frame_ms = 1000.0 / base_fps;
    let low_1pct_fps = base_fps * 0.78;
    let low_1pct_ms = 1000.0 / low_1pct_fps;
    let gpu_util_pct = if rt_active { 89.0 } else { 78.0 };
    let mut frametime_history_ms = Vec::with_capacity(70);
    for i in 0..70u32 {
        let wave = ((i as f64) * 0.45).sin() * 2.1;
        let spike = if i == 22 { 14.5 } else if i == 51 { 9.0 } else { 0.0 };
        frametime_history_ms.push((frame_ms + wave + spike).max(4.0) as f32);
    }
    HudSnapshot {
        base_fps,
        frame_ms,
        low_1pct_fps,
        low_1pct_ms,
        recording: false,
        frametime_history_ms,
        fg_fps,
        fg_mult_badge,
        rt_label,
        rt_active,
        dlss_label,
        dlss_active,
        fg_label,
        fg_active,
        output_res,
        dlss_res,
        gpu_util_pct,
        gpu_busy_ms: frame_ms * (gpu_util_pct / 100.0),
        gpu_gap_ms: frame_ms * (1.0 - gpu_util_pct / 100.0),
        gpu_gap_behind_ms: frame_ms * (1.0 - gpu_util_pct / 100.0) * 0.55,
        xfer_up_ms: if rt_active { 4.8 } else { 3.2 },
        xfer_back_ms: if rt_active { 2.6 } else { 1.8 },
        xfer_card_ms: if rt_active { 0.9 } else { 0.6 },
        vram_used_gb: if rt_active { 14.8 } else { 11.9 },
        vram_budget_gb: 23.6,
        vram_shared_gb: 1.1,
        ram_resident_gb: 18.4,
        ram_sys_used_gb: 24.1,
        ram_used_gb: 26.2,
        ram_total_gb: 32.0,
        ram_commit_limit_gb: 64.0,
        ram_commit_avail_gb: 21.6,
        shader_count: 4280,
        shader_mb: 184.0,
        pso_count: 5720,
        pso_lib_mb: 933.0,
        tex_pool_gb: 9.8,
        tex_free_gb: 0.7,
        tex_due: 12,
        tex_waiting: 240,
        buf_mirror_gb: 5.2,
        shadow_file_gb: 0.6,
        hwrt_bvh_gb: if rt_active { 1.0 } else { 0.0 },
        cpu_ms: if rt_active { 14.2 } else { 10.6 },
        cpu_avg_pct,
        cpu_cores,
    }
}

/// Colour ramp for load percentages (`<60%` green, `60..85%` yellow, `>=85%` red).
fn load_colour(pct: f64) -> [u8; 3] {
    if pct >= 85.0 {
        COL_RED
    } else if pct >= 60.0 {
        COL_YELLOW
    } else {
        COL_GREEN
    }
}

/// Aggregates logical-core samples into physical-core pairs when SMT/HT is present.
fn physical_core_loads(logical: &[u8]) -> Vec<u8> {
    if logical.len() <= 8 || !logical.len().is_multiple_of(2) {
        return logical.to_vec();
    }
    logical
        .chunks_exact(2)
        .map(|pair| {
            // Take the busier thread weighted with the pair average so a pegged single
            // hardware core stands out clearly.
            let max = pair[0].max(pair[1]);
            let avg = ((u16::from(pair[0]) + u16::from(pair[1])) / 2) as u8;
            max.max(avg)
        })
        .collect()
}

/// Simple integer-pixel RGB software canvas for the compact Scheme A HUD card.
struct Canvas {
    w: u32,
    h: u32,
    pixels: Vec<[u8; 3]>,
}

impl Canvas {
    fn new(w: u32, h: u32, bg: [u8; 3]) -> Self {
        Self {
            w,
            h,
            pixels: vec![bg; (w as usize) * (h as usize)],
        }
    }

    fn fill_rect(&mut self, x: u32, y: u32, w: u32, h: u32, col: [u8; 3]) {
        let x1 = x.saturating_add(w).min(self.w);
        let y1 = y.saturating_add(h).min(self.h);
        for py in y..y1 {
            let row = (py as usize) * (self.w as usize);
            for px in x..x1 {
                self.pixels[row + px as usize] = col;
            }
        }
    }

    fn stroke_rect(&mut self, x: u32, y: u32, w: u32, h: u32, col: [u8; 3]) {
        if w == 0 || h == 0 {
            return;
        }
        self.fill_rect(x, y, w, 1, col);
        self.fill_rect(x, y + h - 1, w, 1, col);
        self.fill_rect(x, y, 1, h, col);
        self.fill_rect(x + w - 1, y, 1, h, col);
    }

    fn text_width(s: &str, scale: u32) -> u32 {
        let n = s.chars().count() as u32;
        if n == 0 {
            0
        } else {
            n * 6 * scale - scale
        }
    }

    fn draw_text(&mut self, x: u32, y: u32, s: &str, scale: u32, col: [u8; 3]) {
        let mut cx = x;
        for ch in s.chars() {
            let b = if ch.is_ascii() {
                (ch as u8).to_ascii_uppercase()
            } else {
                b' '
            };
            let rows = glyph(b);
            for (ry, &bits) in rows.iter().enumerate() {
                for rx in 0..5u32 {
                    if (bits >> (4 - rx)) & 1 != 0 {
                        self.fill_rect(cx + rx * scale, y + (ry as u32) * scale, scale, scale, col);
                    }
                }
            }
            cx = cx.saturating_add(6 * scale);
        }
    }

    fn draw_text_right(&mut self, right_x: u32, y: u32, s: &str, scale: u32, col: [u8; 3]) {
        let w = Self::text_width(s, scale);
        self.draw_text(right_x.saturating_sub(w), y, s, scale, col);
    }

    fn draw_text_center(&mut self, box_x: u32, box_w: u32, y: u32, s: &str, scale: u32, col: [u8; 3]) {
        let w = Self::text_width(s, scale);
        let x = box_x + box_w.saturating_sub(w) / 2;
        self.draw_text(x, y, s, scale, col);
    }

    fn draw_progress(&mut self, x: u32, y: u32, w: u32, h: u32, ratio: f64, col: [u8; 3]) {
        self.fill_rect(x, y, w, h, COL_TRACK);
        let fill = ((w as f64) * ratio.clamp(0.0, 1.0)).round() as u32;
        if fill > 0 {
            self.fill_rect(x, y, fill.min(w), h, col);
        }
    }
}

/// Computes the logical `(width, height)` of the Scheme A mini card for the given config and core count.
fn card_logical_size(cfg: &HudConfig, logical_core_count: usize) -> (u32, u32) {
    let mut y = PAD;
    let mut sections = 0u32;
    let add_sep = |y: &mut u32, sections: &mut u32| {
        if *sections > 0 {
            *y += 5;
        }
        *sections += 1;
    };

    if cfg.items.fps {
        add_sep(&mut y, &mut sections);
        y += 33 + 14; // label+digits+1%low (33) + MangoHud-style 12 px frametime sparkline + 2 px gap
    }
    if cfg.items.features {
        add_sep(&mut y, &mut sections);
        y += 20; // 3 badge tiles (19) + pad (1)
    }
    if cfg.items.resolution {
        add_sep(&mut y, &mut sections);
        y += 13; // output + dlss res bar (12) + pad (1)
    }
    if cfg.items.gpu {
        add_sep(&mut y, &mut sections);
        y += 12 + 3 + 12; // GPU + GAP bar (12) + gap (3) + XFER UP/BK transport bar (12)
    }
    if cfg.items.memory {
        if !cfg.items.gpu {
            add_sep(&mut y, &mut sections);
        } else {
            y += 4;
        }
        y += 12 + 3 + 12 + 3 + 12; // VRAM + RAM REAL + COMMIT
    }
    if cfg.items.engine {
        add_sep(&mut y, &mut sections);
        y += 27; // 3 compact rows (SHD/PSO, TEX/QUEUE, BUF/SHW/BVH): 3 * 9 px
    }
    if cfg.items.cpu_cores {
        add_sep(&mut y, &mut sections);
        y += 9; // CPU time + AVG/MAX header row
        let n = logical_core_count.max(1);
        match cfg.cpu_mode {
            HudCpuMode::LogicalBars => {
                let cols = if n > 24 { 16 } else if n > 16 { 12 } else { 8 };
                let rows = n.div_ceil(cols) as u32;
                y += rows * 22 + (rows.saturating_sub(1)) * 3;
            }
            HudCpuMode::PhysicalGrid => {
                let phys_n = if n <= 8 || !n.is_multiple_of(2) { n } else { n / 2 };
                let rows = phys_n.div_ceil(2) as u32;
                y += rows * 9 + (rows.saturating_sub(1)) * 2;
            }
        }
    }
    if sections == 0 {
        y += 12;
    }
    y += PAD;
    (CARD_W, y)
}

/// Renders the Scheme A compact performance card into an RGB pixel buffer at `scale` (1x..=4x).
fn render_hud_rgb(cfg: &HudConfig, snap: &HudSnapshot, scale: u32) -> (u32, u32, Vec<[u8; 3]>) {
    let scale = scale.clamp(1, 4);
    let (lw, lh) = card_logical_size(cfg, snap.cpu_cores.len());
    let mut c = Canvas::new(lw, lh, COL_BG);
    c.stroke_rect(0, 0, lw, lh, COL_BORDER);

    let mut y = PAD;
    let mut sections = 0u32;
    let next_section = |c: &mut Canvas, y: &mut u32, sections: &mut u32| {
        if *sections > 0 {
            *y += 2;
            c.fill_rect(PAD, *y, INNER_W, 1, COL_DIVIDER);
            *y += 3;
        }
        *sections += 1;
    };

    // 1. Base FPS, 1% Low, FG Shown FPS & Frametime Sparkline
    if cfg.items.fps {
        next_section(&mut c, &mut y, &mut sections);
        c.draw_text(PAD, y, "BASE FPS", 1, COL_MUTED);
        if snap.recording {
            let rec_x = PAD + Canvas::text_width("BASE FPS", 1) + 5;
            c.fill_rect(rec_x, y, 22, 7, [75, 18, 22]);
            c.draw_text(rec_x + 2, y, "REC", 1, COL_RED);
        }
        c.draw_text_right(CARD_W - PAD, y, "FG SHOWN", 1, COL_MUTED);
        y += 9;

        let base_str = format!("{:.1}", snap.base_fps);
        let base_col = if snap.base_fps >= 38.0 {
            COL_GREEN
        } else if snap.base_fps >= 25.0 {
            COL_YELLOW
        } else {
            COL_RED
        };
        c.draw_text(PAD, y, &base_str, 2, base_col);
        let ms_x = PAD + Canvas::text_width(&base_str, 2) + 3;
        let ms_str = format!("{:.1}MS", snap.frame_ms);
        c.draw_text(ms_x, y + 7, &ms_str, 1, COL_SUB);

        if let Some(fg_fps) = snap.fg_fps {
            let badge_w = Canvas::text_width(&snap.fg_mult_badge, 1) + 4;
            let badge_x = CARD_W - PAD - badge_w;
            c.fill_rect(badge_x, y + 4, badge_w, 9, [18, 45, 64]);
            c.draw_text(badge_x + 2, y + 5, &snap.fg_mult_badge, 1, COL_CYAN);
            let fg_str = format!("{fg_fps:.1}");
            c.draw_text_right(badge_x - 3, y, &fg_str, 2, COL_CYAN);
        } else if snap.fg_active {
            c.draw_text_right(CARD_W - PAD, y, "WAIT", 2, COL_AMBER);
        } else {
            c.draw_text_right(CARD_W - PAD, y, "OFF", 2, COL_OFF);
        }
        y += 16;

        c.draw_text(PAD, y, "1% LOW", 1, COL_MUTED);
        let low_x = PAD + Canvas::text_width("1% LOW", 1) + 4;
        if snap.low_1pct_fps > 0.05 && snap.low_1pct_ms > 0.0 {
            let low_col = if snap.low_1pct_fps >= 30.0 {
                COL_GREEN
            } else if snap.low_1pct_fps >= 20.0 {
                COL_YELLOW
            } else {
                COL_RED
            };
            let low_str = format!("{:.1} FPS", snap.low_1pct_fps);
            c.draw_text(low_x, y, &low_str, 1, low_col);
            let low_ms_str = format!("{:.1}MS", snap.low_1pct_ms);
            c.draw_text_right(CARD_W - PAD, y, &low_ms_str, 1, COL_SUB);
        } else {
            c.draw_text(low_x, y, "--", 1, COL_OFF);
            c.draw_text_right(CARD_W - PAD, y, "--", 1, COL_OFF);
        }
        y += 9;
        // Compact 12 px color-coded frametime sparkline (last 70 frames, 0..=66.7 ms)
        let graph_h = 12u32;
        c.fill_rect(PAD, y, INNER_W, graph_h, COL_TILE);
        // Subtle 33.3 ms (30 FPS) and 16.7 ms (60 FPS) horizontal guide lines
        c.fill_rect(PAD, y + graph_h / 2, INNER_W, 1, COL_DIVIDER);
        c.fill_rect(PAD, y + (graph_h * 3) / 4, INNER_W, 1, COL_DIVIDER);
        let max_bars = (INNER_W / 3) as usize; // 70 bars @ 3 px pitch (2 px bar + 1 px gap)
        let history = &snap.frametime_history_ms;
        let take = history.len().min(max_bars);
        let slice = &history[history.len() - take..];
        let x_start = PAD + ((max_bars - take) as u32) * 3;
        for (i, &dt) in slice.iter().enumerate() {
            let dt = f64::from(dt).clamp(0.0, 66.7);
            let bar_h = ((dt / 66.7) * f64::from(graph_h)).round().clamp(1.0, f64::from(graph_h)) as u32;
            let bar_col = if dt > 45.0 {
                COL_RED
            } else if dt > 25.0 {
                COL_YELLOW
            } else {
                COL_GREEN
            };
            let bx = x_start + (i as u32) * 3;
            c.fill_rect(bx, y + graph_h - bar_h, 2, bar_h, bar_col);
        }
        y += graph_h + 1;
    }

    // 2. Ray Tracing / DLSS / Frame Gen badges
    if cfg.items.features {
        next_section(&mut c, &mut y, &mut sections);
        let gap = 3u32;
        let tile_w = (INNER_W - 2 * gap) / 3;
        let tiles = [
            ("RAY TRACE", snap.rt_label.as_str(), if snap.rt_active { COL_AMBER } else { COL_OFF }),
            ("DLSS", snap.dlss_label.as_str(), if snap.dlss_active { COL_GREEN } else { COL_OFF }),
            ("FRAME GEN", snap.fg_label.as_str(), if snap.fg_active { COL_CYAN } else { COL_OFF }),
        ];
        for (idx, (title, val, col)) in tiles.iter().enumerate() {
            let tx = PAD + (idx as u32) * (tile_w + gap);
            c.fill_rect(tx, y, tile_w, 19, COL_TILE);
            c.draw_text_center(tx, tile_w, y + 2, title, 1, COL_MUTED);
            let shown = if val.len() > 11 { &val[..11] } else { val };
            c.draw_text_center(tx, tile_w, y + 10, shown, 1, *col);
        }
        y += 20;
    }

    // 3. Output & DLSS render resolution
    if cfg.items.resolution {
        next_section(&mut c, &mut y, &mut sections);
        c.fill_rect(PAD, y, INNER_W, 12, COL_TILE);
        let out_str = format!("OUT {}X{}", snap.output_res[0], snap.output_res[1]);
        c.draw_text(PAD + 3, y + 3, &out_str, 1, COL_TEXT);
        let dlss_str = match snap.dlss_res {
            Some([rw, rh]) if snap.output_res[0] > 0 => {
                let pct = ((f64::from(rw) / f64::from(snap.output_res[0])) * 100.0).round() as u32;
                format!("DLSS {rw}X{rh} {pct}%")
            }
            _ => "NATIVE 100%".to_owned(),
        };
        let dlss_col = if snap.dlss_res.is_some() { COL_MINT } else { COL_MUTED };
        c.draw_text_right(CARD_W - PAD - 3, y + 3, &dlss_str, 1, dlss_col);
        y += 13;
    }

    // 4. GPU utilisation, inter-frame gap & transport layer (XFER UP/BK)
    if cfg.items.gpu {
        next_section(&mut c, &mut y, &mut sections);
        let label = format!("GPU {:.1}MS", snap.gpu_busy_ms);
        let pct_str = format!("{:.0}%", snap.gpu_util_pct.clamp(0.0, 100.0));
        let gap_str = format!("GAP {:.1}MS", snap.gpu_gap_ms);
        let col = if snap.gpu_util_pct >= 96.0 { COL_AMBER } else { COL_GREEN };
        let gap_col = if snap.gpu_gap_ms >= 5.0 {
            COL_RED
        } else if snap.gpu_gap_ms >= 2.0 {
            COL_YELLOW
        } else {
            COL_GREEN
        };
        c.draw_text(PAD, y, &label, 1, COL_SUB);
        let pct_w = Canvas::text_width(&pct_str, 1);
        c.draw_text_right(CARD_W - PAD, y, &pct_str, 1, col);
        c.draw_text_right(CARD_W - PAD - pct_w - 4, y, &gap_str, 1, gap_col);
        c.draw_progress(PAD, y + 8, INNER_W, 3, snap.gpu_util_pct / 100.0, col);
        y += 15;

        let xfer_up_str = format!("XFER UP {:.1}MS", snap.xfer_up_ms);
        let xfer_bk_str = if snap.xfer_card_ms >= 0.05 {
            format!("BK {:.1} C{:.1}", snap.xfer_back_ms, snap.xfer_card_ms)
        } else {
            format!("BK {:.1}MS", snap.xfer_back_ms)
        };
        let xfer_crit = snap.xfer_up_ms.max(snap.xfer_back_ms);
        let xfer_ratio = if snap.frame_ms > 0.001 {
            xfer_crit / snap.frame_ms
        } else {
            0.0
        };
        let up_col = if snap.xfer_up_ms >= 6.0 {
            COL_RED
        } else if snap.xfer_up_ms >= 3.0 {
            COL_YELLOW
        } else {
            COL_GREEN
        };
        let bk_col = if snap.xfer_back_ms >= 6.0 {
            COL_RED
        } else if snap.xfer_back_ms >= 3.0 {
            COL_YELLOW
        } else {
            COL_CYAN
        };
        let bar_col = if xfer_ratio >= 0.40 {
            COL_RED
        } else if xfer_ratio >= 0.20 {
            COL_YELLOW
        } else {
            COL_CYAN
        };
        c.draw_text(PAD, y, &xfer_up_str, 1, up_col);
        c.draw_text_right(CARD_W - PAD, y, &xfer_bk_str, 1, bk_col);
        c.draw_progress(PAD, y + 8, INNER_W, 3, xfer_ratio, bar_col);
        y += 12;
    }

    // 5. VRAM, Real Physical RAM & Process Commit
    if cfg.items.memory {
        if !cfg.items.gpu {
            next_section(&mut c, &mut y, &mut sections);
        } else {
            y += 4;
        }
        let vram_label = if snap.vram_shared_gb >= 0.05 {
            format!("VRAM SH {:.1}G", snap.vram_shared_gb)
        } else {
            "VRAM".to_owned()
        };
        let vram_val = format!("{:.1}/{:.1}G", snap.vram_used_gb, snap.vram_budget_gb);
        let vram_ratio = if snap.vram_budget_gb > 0.0 {
            snap.vram_used_gb / snap.vram_budget_gb
        } else {
            0.0
        };
        let vram_col = if vram_ratio >= 0.92 { COL_RED } else { COL_CYAN };
        c.draw_text(PAD, y, &vram_label, 1, COL_MUTED);
        c.draw_text_right(CARD_W - PAD, y, &vram_val, 1, COL_TEXT);
        c.draw_progress(PAD, y + 8, INNER_W, 3, vram_ratio, vram_col);
        y += 15;

        let ram_real_label = if snap.ram_sys_used_gb >= 0.05 {
            format!("RAM REAL SYS {:.1}G", snap.ram_sys_used_gb)
        } else {
            "RAM REAL".to_owned()
        };
        let ram_real_val = format!("{:.1}/{:.1}G", snap.ram_resident_gb, snap.ram_total_gb);
        let ram_real_ratio = if snap.ram_total_gb > 0.0 {
            snap.ram_resident_gb / snap.ram_total_gb
        } else {
            0.0
        };
        let ram_sys_ratio = if snap.ram_total_gb > 0.0 {
            snap.ram_sys_used_gb / snap.ram_total_gb
        } else {
            0.0
        };
        let ram_real_col = load_colour(ram_real_ratio.max(ram_sys_ratio) * 100.0);
        c.draw_text(PAD, y, &ram_real_label, 1, COL_MUTED);
        c.draw_text_right(CARD_W - PAD, y, &ram_real_val, 1, COL_TEXT);
        c.draw_progress(PAD, y + 8, INNER_W, 3, ram_real_ratio, ram_real_col);
        y += 15;

        let commit_limit = if snap.ram_commit_limit_gb > 0.0 {
            snap.ram_commit_limit_gb
        } else {
            snap.ram_total_gb
        };
        let sys_commit_used = if snap.ram_commit_limit_gb > 0.0 {
            (snap.ram_commit_limit_gb - snap.ram_commit_avail_gb).max(0.0)
        } else {
            snap.ram_used_gb
        };
        // Show Process Private Commit (`P:`), Free headroom (`F:`), AND System Total
        // Commit (`SYS used/limit`, matching Task Manager) so DX12/kernel commit is transparent.
        let commit_label = if snap.ram_commit_limit_gb > 0.0 {
            format!("CMT P:{:.1} F:{:.1}G", snap.ram_used_gb, snap.ram_commit_avail_gb)
        } else {
            format!("CMT P:{:.1}G", snap.ram_used_gb)
        };
        let commit_val = format!("SYS {:.1}/{:.0}G", sys_commit_used, commit_limit);
        let proc_commit_ratio = if commit_limit > 0.0 {
            snap.ram_used_gb / commit_limit
        } else {
            0.0
        };
        let sys_commit_ratio = if commit_limit > 0.0 {
            sys_commit_used / commit_limit
        } else {
            proc_commit_ratio
        };
        let commit_col = load_colour(sys_commit_ratio * 100.0);
        c.draw_text(PAD, y, &commit_label, 1, COL_MUTED);
        c.draw_text_right(CARD_W - PAD, y, &commit_val, 1, COL_TEXT);
        // Dual-layer bar: total system commit in dim tone + process private commit overlaid.
        c.draw_progress(PAD, y + 8, INNER_W, 3, sys_commit_ratio, commit_col);
        let proc_w = ((INNER_W as f64) * proc_commit_ratio.clamp(0.0, 1.0)).round() as u32;
        if proc_w > 0 {
            c.fill_rect(PAD, y + 8, proc_w.min(INNER_W), 3, COL_CYAN);
        }
        y += 12;
    }

    // 5b. Engine / Cache breakdown (Shaders, Pipelines/PSO lib, Textures & Queue, Buffers/Shadows/BVH)
    if cfg.items.engine {
        next_section(&mut c, &mut y, &mut sections);
        let fmt_count = |n: u64| -> String {
            if n >= 1000 {
                format!("{:.1}K", n as f64 / 1000.0)
            } else {
                n.to_string()
            }
        };
        let fmt_mb = |mb: f64| -> String {
            if mb >= 1024.0 {
                format!("{:.1}G", mb / 1024.0)
            } else {
                format!("{:.0}M", mb)
            }
        };
        let shd_str = format!("SHD {} {}", fmt_count(snap.shader_count), fmt_mb(snap.shader_mb));
        let pso_str = format!("PSO {} {}", fmt_count(snap.pso_count), fmt_mb(snap.pso_lib_mb));
        c.draw_text(PAD, y, &shd_str, 1, COL_SUB);
        c.draw_text_right(CARD_W - PAD, y, &pso_str, 1, COL_MINT);
        y += 9;

        let tex_str = format!("TEX {:.1}G F:{:.1}G", snap.tex_pool_gb, snap.tex_free_gb);
        let q_str = format!("Q:{} W:{}", snap.tex_due, snap.tex_waiting);
        let q_col = if snap.tex_due >= 512 {
            COL_RED
        } else if snap.tex_due >= 64 {
            COL_YELLOW
        } else {
            COL_GREEN
        };
        c.draw_text(PAD, y, &tex_str, 1, COL_CYAN);
        c.draw_text_right(CARD_W - PAD, y, &q_str, 1, q_col);
        y += 9;

        let buf_str = format!("BUF {:.1}G SHW {:.1}G", snap.buf_mirror_gb, snap.shadow_file_gb);
        let bvh_str = if snap.hwrt_bvh_gb >= 0.01 {
            format!("BVH {:.1}G", snap.hwrt_bvh_gb)
        } else if snap.rt_active {
            "BVH 0.0G".to_owned()
        } else {
            "RT OFF".to_owned()
        };
        let bvh_col = if snap.hwrt_bvh_gb >= 0.01 { COL_AMBER } else { COL_OFF };
        c.draw_text(PAD, y, &buf_str, 1, COL_SUB);
        c.draw_text_right(CARD_W - PAD, y, &bvh_str, 1, bvh_col);
        y += 9;
    }

    // 6. CPU time & per-core utilisation
    if cfg.items.cpu_cores {
        next_section(&mut c, &mut y, &mut sections);
        let (max_idx, max_val) = snap
            .cpu_cores
            .iter()
            .enumerate()
            .max_by_key(|&(_, &v)| v)
            .map_or((0, 0), |(i, &v)| (i, v));
        let cpu_label = format!("CPU {:.1}MS", snap.cpu_ms);
        let cpu_col = if snap.cpu_ms >= 1.0 && snap.cpu_ms >= snap.gpu_busy_ms * 1.15 {
            COL_AMBER
        } else {
            COL_SUB
        };
        c.draw_text(PAD, y, &cpu_label, 1, cpu_col);
        let right = format!("AVG {:.0}% C{} {}%", snap.cpu_avg_pct, max_idx, max_val);
        c.draw_text_right(CARD_W - PAD, y, &right, 1, load_colour(f64::from(max_val)));
        y += 9;

        match cfg.cpu_mode {
            HudCpuMode::LogicalBars => {
                let n = snap.cpu_cores.len().max(1);
                let cols = if n > 24 { 16usize } else if n > 16 { 12 } else { 8 };
                let cell_w = INNER_W / (cols as u32);
                let grid_x = PAD + (INNER_W - cell_w * (cols as u32)) / 2;
                let bar_w = cell_w.saturating_sub(3).clamp(4, 18);
                let bar_h = 13u32;
                for (idx, &pct) in snap.cpu_cores.iter().enumerate() {
                    let row = (idx / cols) as u32;
                    let col_i = (idx % cols) as u32;
                    let cx = grid_x + col_i * cell_w;
                    let cy = y + row * 25;
                    let bx = cx + cell_w.saturating_sub(bar_w) / 2;
                    c.fill_rect(bx, cy, bar_w, bar_h, COL_TRACK);
                    let fill_h = ((f64::from(bar_h) * f64::from(pct.min(100)) / 100.0).round() as u32)
                        .min(bar_h);
                    let col = load_colour(f64::from(pct));
                    if fill_h > 0 {
                        c.fill_rect(bx, cy + bar_h - fill_h, bar_w, fill_h, col);
                    }
                    let num = format!("{:02}", pct.min(99));
                    let num_col = if pct >= 85 { col } else { COL_SUB };
                    if cell_w >= 13 {
                        c.draw_text_center(cx, cell_w, cy + bar_h + 2, &num, 1, num_col);
                    }
                }
            }
            HudCpuMode::PhysicalGrid => {
                let phys = physical_core_loads(&snap.cpu_cores);
                let col_gap = 8u32;
                let half_w = (INNER_W - col_gap) / 2;
                let label_w = 19u32;
                let pct_w = 24u32;
                let bar_w = half_w.saturating_sub(label_w + pct_w + 2).max(12);
                for (idx, &pct) in phys.iter().enumerate() {
                    let row = (idx / 2) as u32;
                    let col_i = (idx % 2) as u32;
                    let x = PAD + col_i * (half_w + col_gap);
                    let ry = y + row * 11;
                    let lbl = format!("C{idx:02}");
                    let col = load_colour(f64::from(pct));
                    c.draw_text(x, ry, &lbl, 1, COL_MUTED);
                    c.draw_progress(x + label_w, ry + 1, bar_w, 4, f64::from(pct) / 100.0, col);
                    let pct_s = format!("{pct:2}%");
                    c.draw_text_right(x + half_w, ry, &pct_s, 1, col);
                }
            }
        }
    }

    if sections == 0 {
        c.draw_text(PAD, y, "HUD: NO ITEMS", 1, COL_MUTED);
    }

    if scale == 1 {
        return (lw, lh, c.pixels);
    }
    let sw = lw * scale;
    let sh = lh * scale;
    let mut scaled = vec![COL_BG; (sw as usize) * (sh as usize)];
    for sy in 0..lh {
        let src_row = (sy as usize) * (lw as usize);
        for sx in 0..lw {
            let p = c.pixels[src_row + sx as usize];
            let dx0 = (sx * scale) as usize;
            let dy0 = (sy * scale) as usize;
            for oy in 0..scale as usize {
                let dst_row = (dy0 + oy) * (sw as usize) + dx0;
                for ox in 0..scale as usize {
                    scaled[dst_row + ox] = p;
                }
            }
        }
    }
    (sw, sh, scaled)
}

/// Renders a pixel-identical 32-bit BGRA preview image (top-down rows) for the
/// native Windows launcher GUI's HUD preview canvas.
pub fn render_preview_bgra(cfg: &HudConfig, snap: &HudSnapshot) -> (u32, u32, Vec<u8>) {
    let (w, h, rgb) = render_hud_rgb(cfg, snap, 1);
    let mut bgra = vec![0u8; (w as usize) * (h as usize) * 4];
    for (i, [r, g, b]) in rgb.into_iter().enumerate() {
        let at = i * 4;
        bgra[at] = b;
        bgra[at + 1] = g;
        bgra[at + 2] = r;
        bgra[at + 3] = 0xFF;
    }
    (w, h, bgra)
}

/// The process's memory in bytes: working set (resident) and committed (private).
pub(super) fn process_memory() -> (u64, u64) {
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut c = PROCESS_MEMORY_COUNTERS {
        cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    // SAFETY: our own process pseudo-handle and correctly sized POD output struct.
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) };
    (c.WorkingSetSize as u64, c.PagefileUsage as u64)
}

/// Machine physical RAM and Windows commit limits in bytes:
/// `(total_phys, avail_phys, total_commit_limit, avail_commit)`.
fn system_memory_bytes() -> (u64, u64, u64, u64) {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // SAFETY: plain POD struct zeroed before setting `dwLength`.
    let mut m: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    m.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
    // SAFETY: valid sized pointer.
    unsafe { GlobalMemoryStatusEx(&mut m) };
    (m.ullTotalPhys, m.ullAvailPhys, m.ullTotalPageFile, m.ullAvailPageFile)
}

/// `SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION` from Winternl.h (48 bytes per logical CPU).
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ProcPerfInfo {
    idle_time: i64,
    kernel_time: i64, // includes idle_time
    user_time: i64,
    dpc_time: i64,
    interrupt_time: i64,
    interrupt_count: u32,
    _pad: u32,
}

const _: () = assert!(size_of::<ProcPerfInfo>() == 48);

/// Queries per-logical-core cumulative idle and total ticks via `ntdll!NtQuerySystemInformation`.
fn query_per_core_times() -> Vec<(u64, u64)> {
    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtQuerySystemInformation(
            class: u32,
            info: *mut core::ffi::c_void,
            len: u32,
            ret_len: *mut u32,
        ) -> i32;
    }
    const SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION: u32 = 8;
    let count = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .clamp(1, 256);
    let mut buf = vec![ProcPerfInfo::default(); count];
    let mut returned = 0u32;
    // SAFETY: `buf` holds `count` properly aligned `ProcPerfInfo` structs matching
    // Windows' `SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION` layout.
    let status = unsafe {
        NtQuerySystemInformation(
            SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION,
            buf.as_mut_ptr().cast(),
            (buf.len() * size_of::<ProcPerfInfo>()) as u32,
            &mut returned,
        )
    };
    if status < 0 {
        return Vec::new();
    }
    let valid = (returned as usize / size_of::<ProcPerfInfo>()).min(buf.len());
    buf[..valid]
        .iter()
        .map(|p| {
            let idle = p.idle_time.max(0) as u64;
            let total = p.kernel_time.max(0) as u64 + p.user_time.max(0) as u64;
            (idle, total)
        })
        .collect()
}

/// Computes per-core utilisation percentages (`0..=100`) from two `(idle, total)` snapshots.
fn core_loads_delta(before: &[(u64, u64)], now: &[(u64, u64)]) -> Vec<u8> {
    before
        .iter()
        .zip(now.iter())
        .map(|(&(b_idle, b_tot), &(n_idle, n_tot))| {
            let dt = n_tot.saturating_sub(b_tot);
            if dt == 0 {
                return 0;
            }
            let di = n_idle.saturating_sub(b_idle).min(dt);
            let busy = dt - di;
            ((busy as f64 / dt as f64) * 100.0).round().clamp(0.0, 100.0) as u8
        })
        .collect()
}

fn hud_scale_for(height: u32, env_override: Option<u32>) -> u32 {
    if let Some(s) = env_override {
        return s.clamp(1, 4);
    }
    // Keep the mini card compact even at 4K (2x -> 440 px wide instead of 828 px).
    if height >= 1350 {
        2
    } else {
        1
    }
}

fn hud_scale(height: u32) -> u32 {
    static OVERRIDE: OnceLock<Option<u32>> = OnceLock::new();
    let forced = *OVERRIDE.get_or_init(|| {
        std::env::var("VICTORY_HUD_SCALE")
            .ok()
            .and_then(|v| v.trim().parse::<u32>().ok())
            .filter(|&n| (1..=4).contains(&n))
    });
    hud_scale_for(height, forced)
}

struct GpuBuffers {
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    pitch: u32,
    uploads: Vec<(ID3D12Resource, *mut u8)>,
    card: ID3D12Resource,
    turn: usize,
    fresh: bool,
}

// SAFETY: D3D12 resources are free-threaded; upload pointers are only written under the presenter mutex.
unsafe impl Send for GpuBuffers {}

impl GpuBuffers {
    fn new(host: &Host, width: u32, height: u32, format: DXGI_FORMAT) -> Option<Self> {
        let bpp = pixel_bytes(format)? as u32;
        let pitch = (width * bpp).next_multiple_of(256);
        let bytes = u64::from(pitch) * u64::from(height);
        let uploads = (0..UPLOADS)
            .map(|_| host.upload_buffer(bytes))
            .collect::<Option<Vec<_>>>()?;
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: bytes,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let mut card: Option<ID3D12Resource> = None;
        // SAFETY: creating a plain default-heap buffer sized for the HUD image.
        unsafe {
            host.device
                .CreateCommittedResource(
                    &heap,
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    D3D12_RESOURCE_STATE_COMMON,
                    None,
                    &mut card,
                )
                .ok()?;
        }
        Some(Self {
            width,
            height,
            format,
            pitch,
            uploads,
            card: card?,
            turn: 0,
            fresh: false,
        })
    }

    fn upload_rgb(&mut self, rgb: &[[u8; 3]]) {
        let Some(bpp) = pixel_bytes(self.format) else {
            return;
        };
        let pitch = self.pitch as usize;
        let mut staging = vec![0u8; pitch * self.height as usize];
        for y in 0..self.height as usize {
            let src_row = y * self.width as usize;
            let dst_row = y * pitch;
            for x in 0..self.width as usize {
                let dst = dst_row + x * bpp;
                encode_pixel(self.format, rgb[src_row + x], &mut staging[dst..dst + bpp]);
            }
        }
        self.turn = (self.turn + 1) % UPLOADS;
        // SAFETY: persistently mapped upload buffer with exact capacity `pitch * height`.
        unsafe {
            std::ptr::copy_nonoverlapping(staging.as_ptr(), self.uploads[self.turn].1, staging.len());
        }
        self.fresh = true;
    }

    fn blit(
        &mut self,
        list: &ID3D12GraphicsCommandList,
        back: &ID3D12Resource,
        at: (u32, u32),
        (sw, sh): (u32, u32),
    ) {
        if at.0 >= sw || at.1 >= sh {
            return;
        }
        // SAFETY: open command list, live resources, copy box clamped within both surfaces.
        unsafe {
            if std::mem::take(&mut self.fresh) {
                list.CopyResource(&self.card, &self.uploads[self.turn].0);
                crate::barstat::rb(
                    list,
                    &[transition(
                        &self.card,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                        D3D12_RESOURCE_STATE_COPY_SOURCE,
                    )],
                );
            }
            let from = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&self.card),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                        Offset: 0,
                        Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                            Format: self.format,
                            Width: self.width,
                            Height: self.height,
                            Depth: 1,
                            RowPitch: self.pitch,
                        },
                    },
                },
            };
            let to = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(back),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            };
            let part = D3D12_BOX {
                left: 0,
                top: 0,
                front: 0,
                right: self.width.min(sw - at.0),
                bottom: self.height.min(sh - at.1),
                back: 1,
            };
            list.CopyTextureRegion(&to, at.0, at.1, 0, &from, Some(&part));
        }
    }
}

/// Computes `(low_1pct_fps, low_1pct_ms)` as the mean of the slowest 1% of
/// frame intervals (`ceil(n * 0.01)` longest frames). Returns `None` when no
/// finite positive frame intervals are available yet.
fn compute_one_percent_low(samples_ms: &[f64]) -> Option<(f64, f64)> {
    let mut valid: Vec<f64> = samples_ms
        .iter()
        .copied()
        .filter(|t| t.is_finite() && *t > 0.0)
        .collect();
    if valid.is_empty() {
        return None;
    }
    valid.sort_unstable_by(f64::total_cmp);
    let tail_n = valid.len().div_ceil(100);
    let tail = &valid[valid.len() - tail_n..];
    let avg_slow_ms = tail.iter().sum::<f64>() / tail.len() as f64;
    let low_fps = 1e3 / avg_slow_ms.max(0.001);
    Some((low_fps, avg_slow_ms))
}

/// Live presenter-owned performance HUD overlay.
pub(super) struct Hud {
    cfg: HudConfig,
    was_visible: bool,
    since: Instant,
    frames: u32,
    last_frame: Option<Instant>,
    recent_ms: VecDeque<(Instant, f64)>,
    prev_idle_us: u64,
    prev_idle_behind_us: u64,
    prev_cpu_us: u64,
    prev_xfer_up_ns: u64,
    prev_xfer_back_us: u64,
    prev_xfer_card_us: u64,
    prev_cores: Vec<(u64, u64)>,
    snapshot: Option<HudSnapshot>,
    dirty: bool,
    output: (u32, u32),
    buffers: Option<GpuBuffers>,
    failed: bool,
}

impl Hud {
    pub(super) fn new() -> Self {
        let cfg = HudConfig::from_env();
        let initial_visible = visible();
        let prev_cores = if initial_visible && cfg.items.cpu_cores {
            query_per_core_times()
        } else {
            Vec::new()
        };
        Self {
            cfg,
            was_visible: initial_visible,
            since: Instant::now(),
            frames: 0,
            last_frame: None,
            recent_ms: VecDeque::with_capacity(512),
            prev_idle_us: super::HUD_CARD_IDLE_US.load(Ordering::Relaxed),
            prev_idle_behind_us: super::HUD_CARD_IDLE_BEHIND_US.load(Ordering::Relaxed),
            prev_cpu_us: super::HUD_CPU_SUBMIT_US.load(Ordering::Relaxed),
            prev_xfer_up_ns: super::HUD_XFER_UP_NS.load(Ordering::Relaxed),
            prev_xfer_back_us: super::HUD_XFER_BACK_US.load(Ordering::Relaxed),
            prev_xfer_card_us: crate::cardmeter::hud_xfer_card_us(),
            prev_cores,
            snapshot: None,
            dirty: false,
            output: (0, 0),
            buffers: None,
            failed: false,
        }
    }

    /// Samples frame rate, 1% low FPS, GPU busy, CPU submission ms, VRAM/RAM,
    /// DLSS/FG/RT state, and per-core CPU at 2 Hz while the HUD is visible
    /// (`VICTORY_HUD` / `F3` toggle).
    pub(super) fn frame(&mut self, line_due: bool) {
        // Record every presented frame interval even while hidden so toggling
        // F3 on mid-gameplay shows an immediately populated 10 s 1% low readout.
        let now = Instant::now();
        if let Some(prev) = self.last_frame {
            let dt_ms = now.saturating_duration_since(prev).as_secs_f64() * 1e3;
            if dt_ms.is_finite() && dt_ms > 0.0 {
                self.recent_ms.push_back((now, dt_ms));
                while self.recent_ms.len() > LOW_1PCT_MAX_SAMPLES {
                    self.recent_ms.pop_front();
                }
            }
        }
        self.last_frame = Some(now);

        let now_visible = visible();
        if let Some(live_cfg) = HUD_LIVE_CFG.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let need_cores = live_cfg.items.cpu_cores && !self.cfg.items.cpu_cores;
            self.cfg = live_cfg;
            self.dirty = true;
            if need_cores {
                self.prev_cores = query_per_core_times();
            }
        }
        if !now_visible || !self.cfg.items.any() || self.failed {
            self.was_visible = false;
            return;
        }
        if !self.was_visible {
            // Reset sampling baseline on hidden -> visible transitions so
            // toggling F3 back on after being hidden never computes a bogus
            // low-FPS spike across the hidden interval.
            self.was_visible = true;
            self.since = Instant::now();
            self.frames = 0;
            self.prev_idle_us = super::HUD_CARD_IDLE_US.load(Ordering::Relaxed);
            self.prev_idle_behind_us = super::HUD_CARD_IDLE_BEHIND_US.load(Ordering::Relaxed);
            self.prev_cpu_us = super::HUD_CPU_SUBMIT_US.load(Ordering::Relaxed);
            self.prev_xfer_up_ns = super::HUD_XFER_UP_NS.load(Ordering::Relaxed);
            self.prev_xfer_back_us = super::HUD_XFER_BACK_US.load(Ordering::Relaxed);
            self.prev_xfer_card_us = crate::cardmeter::hud_xfer_card_us();
            if self.cfg.items.cpu_cores {
                self.prev_cores = query_per_core_times();
            }
            if self.snapshot.is_some() {
                return;
            }
        }
        self.frames += 1;
        let elapsed = self.since.elapsed();
        let min_window = if self.snapshot.is_none() {
            FIRST_SAMPLE_EVERY
        } else {
            UPDATE_EVERY
        };
        if elapsed < min_window && !(self.snapshot.is_some() && line_due && elapsed * 2 >= UPDATE_EVERY) {
            return;
        }
        let Some(host) = super::host() else { return };
        let frames = f64::from(self.frames.max(1));
        let ms = elapsed.as_secs_f64() * 1e3 / frames;
        let fps = 1e3 / ms.max(0.001);

        while self
            .recent_ms
            .front()
            .is_some_and(|&(ts, _)| now.saturating_duration_since(ts) > LOW_1PCT_WINDOW)
        {
            self.recent_ms.pop_front();
        }
        let samples_ms: Vec<f64> = self.recent_ms.iter().map(|&(_, dt)| dt).collect();
        let (low_1pct_fps, low_1pct_ms) =
            compute_one_percent_low(&samples_ms).unwrap_or((fps, ms));
        let hist_take = samples_ms.len().min(70);
        let frametime_history_ms: Vec<f32> = samples_ms[samples_ms.len() - hist_take..]
            .iter()
            .map(|&v| v as f32)
            .collect();
        let recording = super::recorder::is_recording();

        let now_idle_us = super::HUD_CARD_IDLE_US.load(Ordering::Relaxed);
        let delta_idle_us = now_idle_us.saturating_sub(self.prev_idle_us);
        self.prev_idle_us = now_idle_us;
        let idle_ms = (delta_idle_us as f64 / 1e3 / frames).min(ms);
        let gpu_busy_ms = (ms - idle_ms).max(0.0);
        let gpu_util_pct = (gpu_busy_ms / ms.max(0.001) * 100.0).clamp(0.0, 100.0);

        let now_idle_behind_us = super::HUD_CARD_IDLE_BEHIND_US.load(Ordering::Relaxed);
        let delta_idle_behind_us = now_idle_behind_us.saturating_sub(self.prev_idle_behind_us);
        self.prev_idle_behind_us = now_idle_behind_us;
        let gpu_gap_behind_ms = (delta_idle_behind_us as f64 / 1e3 / frames).min(idle_ms);

        let now_cpu_us = super::HUD_CPU_SUBMIT_US.load(Ordering::Relaxed);
        let delta_cpu_us = now_cpu_us.saturating_sub(self.prev_cpu_us);
        self.prev_cpu_us = now_cpu_us;
        let cpu_ms = (delta_cpu_us as f64 / 1e3 / frames).max(0.0);

        let now_xfer_up_ns = super::HUD_XFER_UP_NS.load(Ordering::Relaxed);
        let delta_xfer_up_ns = now_xfer_up_ns.saturating_sub(self.prev_xfer_up_ns);
        self.prev_xfer_up_ns = now_xfer_up_ns;
        let xfer_up_ms = (delta_xfer_up_ns as f64 / 1e6 / frames).max(0.0);

        let now_xfer_back_us = super::HUD_XFER_BACK_US.load(Ordering::Relaxed);
        let delta_xfer_back_us = now_xfer_back_us.saturating_sub(self.prev_xfer_back_us);
        self.prev_xfer_back_us = now_xfer_back_us;
        let xfer_back_ms = (delta_xfer_back_us as f64 / 1e3 / frames).max(0.0);

        let now_xfer_card_us = crate::cardmeter::hud_xfer_card_us();
        let delta_xfer_card_us = now_xfer_card_us.saturating_sub(self.prev_xfer_card_us);
        self.prev_xfer_card_us = now_xfer_card_us;
        let xfer_card_ms = (delta_xfer_card_us as f64 / 1e3 / frames).max(0.0);

        let gb = |bytes: u64| bytes as f64 / (1u64 << 30) as f64;
        let mb = |bytes: u64| bytes as f64 / (1u64 << 20) as f64;
        let (resident, private) = process_memory();
        let (total_phys, avail_phys, total_commit, avail_commit) = system_memory_bytes();
        let ram_total_gb = gb(total_phys);
        let ram_sys_used_gb = gb(total_phys.saturating_sub(avail_phys));
        let ram_commit_limit_gb = gb(total_commit);
        let ram_commit_avail_gb = gb(avail_commit);
        let [budget, used, _, shared] = host.video_memory().unwrap_or_default();

        // Lock-free engine memory & streaming breakdown for the expanded HUD.
        let kept = crate::pipeline::kept();
        let shader_count = kept[0];
        let shader_mb = mb(kept[1].saturating_add(kept[3]));
        let (pso_count, pso_lib_bytes) = crate::pipeline::hud_pipeline_stats();
        let pso_lib_mb = mb(pso_lib_bytes);
        let (tex_held, tex_heap, tex_free) = crate::pool::hud_texture_bytes();
        let tex_pool_gb = gb(tex_held.max(tex_heap.saturating_sub(tex_free)));
        let tex_free_gb = gb(tex_free);
        let tex_due = crate::draw::HEAP_TEXTURES_QUEUE[1].load(Ordering::Relaxed);
        let tex_waiting = crate::draw::HEAP_TEXTURES_QUEUE[2].load(Ordering::Relaxed);
        let [_, buf_card_bytes] = crate::shadow::live_copies();
        let buf_mirror_gb = gb(buf_card_bytes);
        let (shw_live, _) = crate::shadow::file_cpu_hud_bytes();
        let shadow_file_gb = gb(shw_live);
        let (hwrt_bytes, _) = crate::hwrt::hud_bytes();
        let hwrt_bvh_gb = gb(hwrt_bytes);

        let dlss = crate::streamline::upscaled_lately();
        let (dlss_label, dlss_active, dlss_res) = match dlss {
            Some((mode, scene, _, preset)) => {
                let short = match mode {
                    "ultra performance" => "ULTRA P",
                    "performance" => "PERF",
                    "balanced" => "BAL",
                    "quality" => "QUALITY",
                    "dlaa" => "DLAA",
                    other => other,
                };
                let label = match preset {
                    Some(p) => format!("{short} {p}").to_ascii_uppercase(),
                    None => short.to_ascii_uppercase(),
                };
                (label, true, Some(scene))
            }
            None => ("OFF".to_owned(), false, None),
        };

        let (fg_fps, fg_mult_badge, fg_label, fg_active) =
            match crate::streamline::framegen_reading() {
                crate::streamline::FramegenReading::Off => {
                    (None, "--".to_owned(), "OFF".to_owned(), false)
                }
                crate::streamline::FramegenReading::Dlss(None) => {
                    (None, "WAIT".to_owned(), "DLSS WAIT".to_owned(), true)
                }
                crate::streamline::FramegenReading::Dlss(Some(per)) => (
                    Some(fps * f64::from(per)),
                    format!("{per}X"),
                    format!("DLSS {per}X"),
                    true,
                ),
                crate::streamline::FramegenReading::Fsr => (
                    Some(fps * 2.0),
                    "2X".to_owned(),
                    "FSR3 2X".to_owned(),
                    true,
                ),
            };

        let (rt_label, rt_active) = if crate::hwrt::requested() {
            ("HWRT ON".to_owned(), true)
        } else if std::env::var_os("VICTORY_BVH_BUILDER").is_some_and(|v| v == "1") {
            ("SW RT".to_owned(), true)
        } else {
            ("OFF".to_owned(), false)
        };

        let cpu_cores = if self.cfg.items.cpu_cores {
            let now_cores = query_per_core_times();
            let loads = if self.prev_cores.len() == now_cores.len() && !now_cores.is_empty() {
                core_loads_delta(&self.prev_cores, &now_cores)
            } else {
                vec![0u8; now_cores.len()]
            };
            self.prev_cores = now_cores;
            loads
        } else {
            Vec::new()
        };
        let cpu_avg_pct = if cpu_cores.is_empty() {
            0.0
        } else {
            cpu_cores.iter().map(|&v| f64::from(v)).sum::<f64>() / cpu_cores.len() as f64
        };

        self.snapshot = Some(HudSnapshot {
            base_fps: fps,
            frame_ms: ms,
            low_1pct_fps,
            low_1pct_ms,
            recording,
            frametime_history_ms,
            fg_fps,
            fg_mult_badge,
            rt_label,
            rt_active,
            dlss_label,
            dlss_active,
            fg_label,
            fg_active,
            output_res: [self.output.0, self.output.1],
            dlss_res,
            gpu_util_pct,
            gpu_busy_ms,
            gpu_gap_ms: idle_ms,
            gpu_gap_behind_ms,
            xfer_up_ms,
            xfer_back_ms,
            xfer_card_ms,
            vram_used_gb: gb(used),
            vram_budget_gb: gb(budget),
            vram_shared_gb: gb(shared),
            ram_resident_gb: gb(resident),
            ram_sys_used_gb,
            ram_used_gb: gb(private),
            ram_total_gb,
            ram_commit_limit_gb,
            ram_commit_avail_gb,
            shader_count,
            shader_mb,
            pso_count,
            pso_lib_mb,
            tex_pool_gb,
            tex_free_gb,
            tex_due,
            tex_waiting,
            buf_mirror_gb,
            shadow_file_gb,
            hwrt_bvh_gb,
            cpu_ms,
            cpu_avg_pct,
            cpu_cores,
        });
        self.dirty = true;
        self.since = Instant::now();
        self.frames = 0;
    }

    /// Records the HUD blit onto `back` (which must be in `COPY_DEST`).
    pub(super) fn draw(
        &mut self,
        host: &Host,
        list: &HostList,
        back: &ID3D12Resource,
        (width, height): (u32, u32),
        format: DXGI_FORMAT,
    ) {
        self.output = (width, height);
        if !visible() || !self.cfg.items.any() || self.failed {
            return;
        }
        let Some(snap) = &self.snapshot else { return };
        #[cfg(feature = "diagnostics")]
        let _ours = crate::replay::record::unrecorded();

        let scale = hud_scale(height);
        let (rw, rh, rgb) = if !self.dirty
            && let Some(b) = &self.buffers
        {
            (b.width, b.height, Vec::new())
        } else {
            render_hud_rgb(&self.cfg, snap, scale)
        };

        if self
            .buffers
            .as_ref()
            .is_none_or(|b| (b.width, b.height, b.format) != (rw, rh, format))
        {
            std::mem::forget(self.buffers.take());
            self.buffers = GpuBuffers::new(host, rw, rh, format);
            self.failed = self.buffers.is_none();
            self.dirty = true;
        }
        let Some(buffers) = &mut self.buffers else { return };
        if std::mem::take(&mut self.dirty) {
            let rgb = if rgb.is_empty() {
                render_hud_rgb(&self.cfg, snap, scale).2
            } else {
                rgb
            };
            buffers.upload_rgb(&rgb);
        }
        let margin = 8 * scale;
        let at = match self.cfg.position {
            HudPosition::TopLeft => (margin, margin),
            HudPosition::TopRight => (width.saturating_sub(rw + margin), margin),
            HudPosition::BottomLeft => (margin, height.saturating_sub(rh + margin)),
            HudPosition::BottomRight => (
                width.saturating_sub(rw + margin),
                height.saturating_sub(rh + margin),
            ),
        };
        buffers.blit(&list.list, back, at, (width, height));
    }
}

#[cfg(test)]
#[path = "../../tests/unit/host/hud.rs"]
mod tests;
