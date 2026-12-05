//! Launcher-controlled in-game performance HUD (compact side card, Scheme A)
//! and its pixel-identical WYSIWYG preview renderer for the native Windows
//! launcher GUI.
//!
//! Replaces the legacy F1 settings menu, F2 advisor, and F3 stats panel:
//! no in-game F1/F2/F3 hotkeys are hooked. Visibility, corner docking, per-core
//! CPU display mode, and visible sections are configured solely from the
//! launcher (`VICTORY_HUD`, `VICTORY_HUD_POS`, `VICTORY_HUD_CPU_MODE`,
//! `VICTORY_HUD_ITEMS`).
//!
//! Sampling runs at most once every 500 ms on the presenter thread (using
//! `ntdll!NtQuerySystemInformation(SystemProcessorPerformanceInformation)` for
//! per-core CPU utilisation, DXGI for VRAM, and `K32GetProcessMemoryInfo` for
//! RAM). The resulting RGB image is encoded into the swap-chain pixel format
//! and blitted with a single `CopyTextureRegion`, adding negligible GPU cost
//! and zero extra shaders.

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

use super::font::{encode_pixel, glyph, pixel_bytes};
use super::{Host, HostList, transition};

const UPDATE_EVERY: Duration = Duration::from_millis(500);
const UPLOADS: usize = 4;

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
const CARD_W: u32 = 276;
const PAD: u32 = 9;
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
            cpu_cores: false,
        };
        for tok in trimmed.split(',').map(|s| s.trim().to_ascii_lowercase()) {
            match tok.as_str() {
                "fps" => out.fps = true,
                "features" | "rt" | "dlss" => out.features = true,
                "res" | "resolution" => out.resolution = true,
                "gpu" => out.gpu = true,
                "mem" | "memory" | "ram" | "vram" => out.memory = true,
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
        if self.cpu_cores {
            v.push("cpu");
        }
        v.join(",")
    }

    pub fn any(self) -> bool {
        self.fps || self.features || self.resolution || self.gpu || self.memory || self.cpu_cores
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
    pub vram_used_gb: f64,
    pub vram_budget_gb: f64,
    pub vram_shared_gb: f64,
    pub ram_used_gb: f64,
    pub ram_total_gb: f64,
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
    let gpu_util_pct = if rt_active { 89.0 } else { 78.0 };
    HudSnapshot {
        base_fps,
        frame_ms,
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
        vram_used_gb: if rt_active { 14.8 } else { 11.9 },
        vram_budget_gb: 23.6,
        vram_shared_gb: 1.1,
        ram_used_gb: 26.2,
        ram_total_gb: 32.0,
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

/// Computes the logical `(width, height)` of the Scheme A card for the given config and core count.
fn card_logical_size(cfg: &HudConfig, logical_core_count: usize) -> (u32, u32) {
    let mut y = PAD;
    let mut sections = 0u32;
    let add_sep = |y: &mut u32, sections: &mut u32| {
        if *sections > 0 {
            *y += 7;
        }
        *sections += 1;
    };

    if cfg.items.fps {
        add_sep(&mut y, &mut sections);
        y += 28; // label row (7) + gap (4) + 2x digits (14) + bottom pad (3)
    }
    if cfg.items.features {
        add_sep(&mut y, &mut sections);
        y += 24; // 3 badge tiles
    }
    if cfg.items.resolution {
        add_sep(&mut y, &mut sections);
        y += 17; // output + dlss res bar
    }
    if cfg.items.gpu {
        add_sep(&mut y, &mut sections);
        y += 14; // label + bar
    }
    if cfg.items.memory {
        if !cfg.items.gpu {
            add_sep(&mut y, &mut sections);
        } else {
            y += 6;
        }
        y += 14 + 6 + 14; // VRAM + gap + RAM
    }
    if cfg.items.cpu_cores {
        add_sep(&mut y, &mut sections);
        y += 11; // CPU header row
        let n = logical_core_count.max(1);
        match cfg.cpu_mode {
            HudCpuMode::LogicalBars => {
                let cols = if n > 24 { 16 } else if n > 16 { 12 } else { 8 };
                let rows = n.div_ceil(cols) as u32;
                y += rows * 28 + (rows.saturating_sub(1)) * 4;
            }
            HudCpuMode::PhysicalGrid => {
                let phys_n = if n <= 8 || !n.is_multiple_of(2) { n } else { n / 2 };
                let rows = phys_n.div_ceil(2) as u32;
                y += rows * 10 + (rows.saturating_sub(1)) * 2;
            }
        }
    }
    if sections == 0 {
        y += 14;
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
            *y += 3;
            c.fill_rect(PAD, *y, INNER_W, 1, COL_DIVIDER);
            *y += 4;
        }
        *sections += 1;
    };

    // 1. Base FPS & FG Shown FPS
    if cfg.items.fps {
        next_section(&mut c, &mut y, &mut sections);
        c.draw_text(PAD, y, "BASE FPS", 1, COL_MUTED);
        c.draw_text_right(CARD_W - PAD, y, "FG SHOWN FPS", 1, COL_MUTED);
        y += 10;

        let base_str = format!("{:.1}", snap.base_fps);
        let base_col = if snap.base_fps >= 38.0 {
            COL_GREEN
        } else if snap.base_fps >= 25.0 {
            COL_YELLOW
        } else {
            COL_RED
        };
        c.draw_text(PAD, y, &base_str, 2, base_col);
        let ms_x = PAD + Canvas::text_width(&base_str, 2) + 5;
        let ms_str = format!("{:.1}MS", snap.frame_ms);
        c.draw_text(ms_x, y + 7, &ms_str, 1, COL_SUB);

        if let Some(fg_fps) = snap.fg_fps {
            let badge_w = Canvas::text_width(&snap.fg_mult_badge, 1) + 6;
            let badge_x = CARD_W - PAD - badge_w;
            c.fill_rect(badge_x, y + 4, badge_w, 10, [18, 45, 64]);
            c.draw_text(badge_x + 3, y + 6, &snap.fg_mult_badge, 1, COL_CYAN);
            let fg_str = format!("{fg_fps:.1}");
            c.draw_text_right(badge_x - 4, y, &fg_str, 2, COL_CYAN);
        } else {
            c.draw_text_right(CARD_W - PAD, y, "OFF", 2, COL_OFF);
        }
        y += 18;
    }

    // 2. Ray Tracing / DLSS / Frame Gen badges
    if cfg.items.features {
        next_section(&mut c, &mut y, &mut sections);
        let gap = 4u32;
        let tile_w = (INNER_W - 2 * gap) / 3;
        let tiles = [
            ("RAY TRACING", snap.rt_label.as_str(), if snap.rt_active { COL_AMBER } else { COL_OFF }),
            ("DLSS", snap.dlss_label.as_str(), if snap.dlss_active { COL_GREEN } else { COL_OFF }),
            ("FRAME GEN", snap.fg_label.as_str(), if snap.fg_active { COL_CYAN } else { COL_OFF }),
        ];
        for (idx, (title, val, col)) in tiles.iter().enumerate() {
            let tx = PAD + (idx as u32) * (tile_w + gap);
            c.fill_rect(tx, y, tile_w, 22, COL_TILE);
            c.draw_text_center(tx, tile_w, y + 3, title, 1, COL_MUTED);
            let shown = if val.len() > 12 { &val[..12] } else { val };
            c.draw_text_center(tx, tile_w, y + 12, shown, 1, *col);
        }
        y += 24;
    }

    // 3. Output & DLSS render resolution
    if cfg.items.resolution {
        next_section(&mut c, &mut y, &mut sections);
        c.fill_rect(PAD, y, INNER_W, 15, COL_TILE);
        let out_str = format!("OUT {}X{}", snap.output_res[0], snap.output_res[1]);
        c.draw_text(PAD + 4, y + 4, &out_str, 1, COL_TEXT);
        let dlss_str = match snap.dlss_res {
            Some([rw, rh]) if snap.output_res[0] > 0 => {
                let pct = ((f64::from(rw) / f64::from(snap.output_res[0])) * 100.0).round() as u32;
                format!("DLSS {rw}X{rh} {pct}%")
            }
            _ => "NATIVE 100%".to_owned(),
        };
        let dlss_col = if snap.dlss_res.is_some() { COL_MINT } else { COL_MUTED };
        c.draw_text_right(CARD_W - PAD - 4, y + 4, &dlss_str, 1, dlss_col);
        y += 17;
    }

    // 4. GPU utilisation & busy ms
    if cfg.items.gpu {
        next_section(&mut c, &mut y, &mut sections);
        let label = format!("GPU {:.1}MS", snap.gpu_busy_ms);
        let pct_str = format!("{:.0}%", snap.gpu_util_pct.clamp(0.0, 100.0));
        let col = if snap.gpu_util_pct >= 96.0 { COL_AMBER } else { COL_GREEN };
        c.draw_text(PAD, y, &label, 1, COL_MUTED);
        c.draw_text_right(CARD_W - PAD, y, &pct_str, 1, col);
        c.draw_progress(PAD, y + 9, INNER_W, 4, snap.gpu_util_pct / 100.0, col);
        y += 14;
    }

    // 5. VRAM & RAM
    if cfg.items.memory {
        if !cfg.items.gpu {
            next_section(&mut c, &mut y, &mut sections);
        } else {
            y += 6;
        }
        let vram_label = if snap.vram_shared_gb >= 0.05 {
            format!("VRAM SH {:.1}G", snap.vram_shared_gb)
        } else {
            "VRAM".to_owned()
        };
        let vram_val = format!("{:.1}/{:.1} GB", snap.vram_used_gb, snap.vram_budget_gb);
        let vram_ratio = if snap.vram_budget_gb > 0.0 {
            snap.vram_used_gb / snap.vram_budget_gb
        } else {
            0.0
        };
        let vram_col = if vram_ratio >= 0.92 { COL_RED } else { COL_CYAN };
        c.draw_text(PAD, y, &vram_label, 1, COL_MUTED);
        c.draw_text_right(CARD_W - PAD, y, &vram_val, 1, COL_TEXT);
        c.draw_progress(PAD, y + 9, INNER_W, 4, vram_ratio, vram_col);
        y += 20;

        let ram_val = format!("{:.1}/{:.1} GB", snap.ram_used_gb, snap.ram_total_gb);
        let ram_ratio = if snap.ram_total_gb > 0.0 {
            snap.ram_used_gb / snap.ram_total_gb
        } else {
            0.0
        };
        let ram_col = load_colour(ram_ratio * 100.0);
        c.draw_text(PAD, y, "RAM COMMIT", 1, COL_MUTED);
        c.draw_text_right(CARD_W - PAD, y, &ram_val, 1, COL_TEXT);
        c.draw_progress(PAD, y + 9, INNER_W, 4, ram_ratio, ram_col);
        y += 14;
    }

    // 6. Per-core CPU utilisation
    if cfg.items.cpu_cores {
        next_section(&mut c, &mut y, &mut sections);
        let (max_idx, max_val) = snap
            .cpu_cores
            .iter()
            .enumerate()
            .max_by_key(|&(_, &v)| v)
            .map_or((0, 0), |(i, &v)| (i, v));
        c.draw_text(PAD, y, "CPU PER-CORE", 1, COL_MUTED);
        let right = format!("AVG {:.0}% MAX C{} {}%", snap.cpu_avg_pct, max_idx, max_val);
        c.draw_text_right(CARD_W - PAD, y, &right, 1, load_colour(f64::from(max_val)));
        y += 11;

        match cfg.cpu_mode {
            HudCpuMode::LogicalBars => {
                let n = snap.cpu_cores.len().max(1);
                let cols = if n > 24 { 16usize } else if n > 16 { 12 } else { 8 };
                let cell_w = INNER_W / (cols as u32);
                let bar_w = cell_w.saturating_sub(3).max(4);
                let bar_h = 18u32;
                for (idx, &pct) in snap.cpu_cores.iter().enumerate() {
                    let row = (idx / cols) as u32;
                    let col_i = (idx % cols) as u32;
                    let cx = PAD + col_i * cell_w;
                    let cy = y + row * 32;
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
                let col_gap = 10u32;
                let half_w = (INNER_W - col_gap) / 2;
                let label_w = 20u32;
                let pct_w = 24u32;
                let bar_w = half_w.saturating_sub(label_w + pct_w + 4).max(12);
                for (idx, &pct) in phys.iter().enumerate() {
                    let row = (idx / 2) as u32;
                    let col_i = (idx % 2) as u32;
                    let x = PAD + col_i * (half_w + col_gap);
                    let ry = y + row * 12;
                    let lbl = format!("C{idx:02}");
                    let col = load_colour(f64::from(pct));
                    c.draw_text(x, ry, &lbl, 1, COL_MUTED);
                    c.draw_progress(x + label_w, ry + 1, bar_w, 5, f64::from(pct) / 100.0, col);
                    let pct_s = format!("{pct:2}%");
                    c.draw_text_right(x + half_w, ry, &pct_s, 1, col);
                }
            }
        }
    }

    if sections == 0 {
        c.draw_text(PAD, y, "HUD: NO ITEMS SELECTED", 1, COL_MUTED);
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

/// Total physical RAM on the machine in bytes.
fn total_ram_bytes() -> u64 {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // SAFETY: plain POD struct zeroed before setting `dwLength`.
    let mut m: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    m.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
    // SAFETY: valid sized pointer.
    unsafe { GlobalMemoryStatusEx(&mut m) };
    m.ullTotalPhys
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

fn hud_scale(height: u32) -> u32 {
    if height >= 2100 {
        3
    } else if height >= 1350 {
        2
    } else {
        1
    }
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

/// Live presenter-owned performance HUD overlay.
pub(super) struct Hud {
    cfg: HudConfig,
    since: Instant,
    frames: u32,
    prev_idle_us: u64,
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
        let prev_cores = if cfg.enabled && cfg.items.cpu_cores {
            query_per_core_times()
        } else {
            Vec::new()
        };
        Self {
            cfg,
            since: Instant::now(),
            frames: 0,
            prev_idle_us: super::CARD_CLOCK_US[0].load(Ordering::Relaxed),
            prev_cores,
            snapshot: None,
            dirty: false,
            output: (0, 0),
            buffers: None,
            failed: false,
        }
    }

    /// Samples frame rate, GPU busy, VRAM/RAM, DLSS/FG/RT state, and per-core CPU
    /// at 2 Hz when enabled by the launcher (`VICTORY_HUD=1`).
    pub(super) fn frame(&mut self, line_due: bool) {
        if !self.cfg.enabled || !self.cfg.items.any() || self.failed {
            return;
        }
        self.frames += 1;
        let elapsed = self.since.elapsed();
        if elapsed < UPDATE_EVERY && !(line_due && elapsed * 2 >= UPDATE_EVERY) {
            return;
        }
        let Some(host) = super::host() else { return };
        let frames = f64::from(self.frames.max(1));
        let ms = elapsed.as_secs_f64() * 1e3 / frames;
        let fps = 1e3 / ms.max(0.001);

        let now_idle_us = super::CARD_CLOCK_US[0].load(Ordering::Relaxed);
        let delta_idle_us = if now_idle_us >= self.prev_idle_us {
            now_idle_us - self.prev_idle_us
        } else {
            now_idle_us
        };
        self.prev_idle_us = now_idle_us;
        let idle_ms = (delta_idle_us as f64 / 1e3 / frames).min(ms);
        let gpu_busy_ms = (ms - idle_ms).max(0.0);
        let gpu_util_pct = (gpu_busy_ms / ms.max(0.001) * 100.0).clamp(0.0, 100.0);

        let gb = |bytes: u64| bytes as f64 / (1u64 << 30) as f64;
        let (_, private) = process_memory();
        let ram_total_gb = gb(total_ram_bytes());
        let [budget, used, _, shared] = host.video_memory().unwrap_or_default();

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
            vram_used_gb: gb(used),
            vram_budget_gb: gb(budget),
            vram_shared_gb: gb(shared),
            ram_used_gb: gb(private),
            ram_total_gb,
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
        if !self.cfg.enabled || !self.cfg.items.any() || self.failed {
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
        let margin = 12 * scale;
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
mod tests {
    use super::*;

    #[test]
    fn hud_items_round_trip_csv() {
        let items = HudItems::parse_csv("fps,features,res,gpu,mem,cpu");
        assert_eq!(items, HudItems::default());
        assert_eq!(items.to_csv(), "fps,features,res,gpu,mem,cpu");
        let subset = HudItems::parse_csv("fps,cpu");
        assert!(subset.fps && subset.cpu_cores && !subset.gpu && !subset.memory);
    }

    #[test]
    fn per_core_delta_computes_exact_busy_percent() {
        let before = [(100, 200), (50, 100), (0, 500)];
        let now = [(150, 300), (50, 200), (500, 1000)];
        // core 0: dt=100, idle=50 -> 50%; core 1: dt=100, idle=0 -> 100%; core 2: dt=500, idle=500 -> 0%
        assert_eq!(core_loads_delta(&before, &now), vec![50, 100, 0]);
    }

    #[test]
    fn preview_renders_both_cpu_modes_and_scales_cleanly() {
        let snap = preview_snapshot([2560, 1440], "quality", "k", 2, "dlss", "hwrt", 24);
        for mode in [HudCpuMode::LogicalBars, HudCpuMode::PhysicalGrid] {
            let cfg = HudConfig {
                enabled: true,
                position: HudPosition::TopLeft,
                cpu_mode: mode,
                items: HudItems::default(),
            };
            let (w, h, bgra) = render_preview_bgra(&cfg, &snap);
            assert_eq!(w, CARD_W);
            assert!(h > 120);
            assert_eq!(bgra.len(), (w as usize) * (h as usize) * 4);
            // Every pixel has opaque alpha.
            assert!(bgra.chunks_exact(4).all(|p| p[3] == 0xFF));
        }
    }

    #[test]
    fn encode_pixel_supports_all_common_swap_chain_formats() {
        let formats = [
            DXGI_FORMAT_R8G8B8A8_UNORM,
            DXGI_FORMAT_B8G8R8A8_UNORM,
            DXGI_FORMAT_R10G10B10A2_UNORM,
            DXGI_FORMAT_R16G16B16A16_FLOAT,
        ];
        for fmt in formats {
            let bpp = pixel_bytes(fmt).expect("supported format");
            let mut out = [0u8; 8];
            encode_pixel(fmt, COL_GREEN, &mut out[..bpp]);
            assert!(out[..bpp].iter().any(|&b| b != 0));
        }
    }
}
