//! Persistent launcher configuration (`victory-launcher.toml`) shared by the
//! native Windows GUI launcher and launch environment builder.
//!
//! Replaces the legacy `victory-settings.txt` / `VICTORY_MENU_*` settings files
//! and the assorted `.cmd`/`.ps1` launcher scripts.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::policy::{ensure_outside_repo, is_within};

/// Built-in performance tuning presets selectable in the launcher GUI.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PerfPreset {
    #[default]
    Rtx4090,
    Balanced,
    Safe,
}

impl PerfPreset {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Rtx4090 => "rtx4090",
            Self::Balanced => "balanced",
            Self::Safe => "safe",
        }
    }
}

/// Ray tracing mode configured in the launcher GUI.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RtMode {
    #[default]
    HwRt,
    SwRt,
    Off,
}

impl RtMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::HwRt => "hwrt",
            Self::SwRt => "swrt",
            Self::Off => "off",
        }
    }
}

/// A single user-defined `NAME=VALUE` environment variable override.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvOverride {
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub key: String,
    #[serde(default)]
    pub value: String,
}

fn default_true() -> bool {
    true
}

fn default_console() -> String {
    "series-x".to_owned()
}

fn default_res_preset() -> String {
    "2560x1440".to_owned()
}

fn default_custom_w() -> u32 {
    2560
}

fn default_custom_h() -> u32 {
    1440
}

fn default_dlss_mode() -> String {
    "quality".to_owned()
}

fn default_fg_type() -> String {
    "auto".to_owned()
}

fn default_ambient_air() -> String {
    "1.5".to_owned()
}

fn default_ambient() -> String {
    "0.8".to_owned()
}

fn default_hud_pos() -> String {
    "top-left".to_owned()
}

fn default_hud_cpu_mode() -> String {
    "logical".to_owned()
}

/// Launcher-controlled in-game performance HUD settings (Scheme A compact card).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HudSettings {
    pub enabled: bool,
    #[serde(default = "default_hud_pos")]
    pub position: String,
    #[serde(default = "default_hud_cpu_mode")]
    pub cpu_mode: String,
    #[serde(default = "default_true")]
    pub show_fps: bool,
    #[serde(default = "default_true")]
    pub show_features: bool,
    #[serde(default = "default_true")]
    pub show_resolution: bool,
    #[serde(default = "default_true")]
    pub show_gpu: bool,
    #[serde(default = "default_true")]
    pub show_memory: bool,
    #[serde(default = "default_true")]
    pub show_cpu_cores: bool,
}

impl Default for HudSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            position: default_hud_pos(),
            cpu_mode: default_hud_cpu_mode(),
            show_fps: true,
            show_features: true,
            show_resolution: true,
            show_gpu: true,
            show_memory: true,
            show_cpu_cores: true,
        }
    }
}

impl HudSettings {
    pub fn items_csv(&self) -> String {
        let mut items = Vec::new();
        if self.show_fps {
            items.push("fps");
        }
        if self.show_features {
            items.push("features");
        }
        if self.show_resolution {
            items.push("res");
        }
        if self.show_gpu {
            items.push("gpu");
        }
        if self.show_memory {
            items.push("mem");
        }
        if self.show_cpu_cores {
            items.push("cpu");
        }
        items.join(",")
    }
}

/// Engine tuning toggles editable in the launcher GUI.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EngineTuning {
    pub preset: PerfPreset,
    pub thin_lists: bool,
    pub submit_split: bool,
    pub rebar_direct: bool,
    pub narrow_barriers: bool,
    pub shadow_file: bool,
    pub leave_out_passes: bool,
    pub texture_no_wait: bool,
    pub wc_no_back: bool,
}

impl Default for EngineTuning {
    fn default() -> Self {
        Self::for_preset(PerfPreset::Rtx4090)
    }
}

impl EngineTuning {
    pub fn for_preset(preset: PerfPreset) -> Self {
        match preset {
            PerfPreset::Rtx4090 => Self {
                preset,
                thin_lists: true,
                submit_split: true,
                rebar_direct: true,
                narrow_barriers: true,
                shadow_file: true,
                leave_out_passes: true,
                texture_no_wait: true,
                wc_no_back: true,
            },
            PerfPreset::Balanced => Self {
                preset,
                thin_lists: true,
                submit_split: false,
                rebar_direct: false,
                narrow_barriers: true,
                shadow_file: false,
                leave_out_passes: true,
                texture_no_wait: true,
                wc_no_back: true,
            },
            PerfPreset::Safe => Self {
                preset,
                thin_lists: false,
                submit_split: false,
                rebar_direct: false,
                narrow_barriers: false,
                shadow_file: false,
                leave_out_passes: true,
                texture_no_wait: true,
                wc_no_back: false,
            },
        }
    }
}

/// Complete persistent configuration edited by the native Windows launcher GUI.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LauncherConfig {
    // Paths
    pub game_exe: String,
    pub cache_dir: String,
    pub data_dir: String,
    pub home_dir: String,

    // Console, GPU, window, input
    #[serde(default = "default_console")]
    pub console: String,
    pub adapter: String,
    pub fullscreen: bool,
    pub controls: String,
    pub mnk: bool,
    pub ime_english: bool,
    pub mouse_capture: bool,

    // Resolution, DLSS, frame generation, ray tracing
    #[serde(default = "default_res_preset")]
    pub res_preset: String,
    #[serde(default = "default_custom_w")]
    pub custom_width: u32,
    #[serde(default = "default_custom_h")]
    pub custom_height: u32,
    pub fps_cap: u32,
    #[serde(default = "default_dlss_mode")]
    pub dlss_mode: String,
    pub dlss_preset: String,
    pub framegen_mult: u32,
    #[serde(default = "default_fg_type")]
    pub framegen_type: String,
    pub movie_gate: bool,
    pub mfg_unlocker: bool,
    pub rt_mode: RtMode,
    #[serde(default = "default_ambient")]
    pub ambient: String,
    #[serde(default = "default_ambient_air")]
    pub ambient_air: String,
    pub water_light: bool,
    pub nan_scrub: bool,

    // Performance HUD & engine tuning & custom ENV overrides
    pub hud: HudSettings,
    pub tuning: EngineTuning,
    pub custom_env: Vec<EnvOverride>,
}

impl Default for LauncherConfig {
    fn default() -> Self {
        Self {
            game_exe: String::new(),
            cache_dir: String::new(),
            data_dir: String::new(),
            home_dir: String::new(),
            console: default_console(),
            adapter: String::new(),
            fullscreen: false,
            controls: String::new(),
            mnk: true,
            ime_english: true,
            mouse_capture: false,
            res_preset: default_res_preset(),
            custom_width: default_custom_w(),
            custom_height: default_custom_h(),
            fps_cap: 0,
            dlss_mode: default_dlss_mode(),
            dlss_preset: String::new(),
            framegen_mult: 0,
            framegen_type: default_fg_type(),
            movie_gate: false,
            mfg_unlocker: false,
            rt_mode: RtMode::HwRt,
            ambient: default_ambient(),
            ambient_air: default_ambient_air(),
            water_light: true,
            nan_scrub: true,
            hud: HudSettings::default(),
            tuning: EngineTuning::default(),
            custom_env: vec![
                EnvOverride {
                    enabled: true,
                    key: "VICTORY_HW_RT_TUNE_FLAGS".to_owned(),
                    value: "1".to_owned(),
                },
                EnvOverride {
                    enabled: true,
                    key: "VICTORY_PERF_SUMMARY".to_owned(),
                    value: "1".to_owned(),
                },
            ],
        }
    }
}

impl LauncherConfig {
    /// Default location of `victory-launcher.toml` (`VICTORY_HOME`, else `%LOCALAPPDATA%\victory`).
    pub fn default_path() -> Result<PathBuf> {
        let base = if let Some(home) = crate::config::home_override() {
            home
        } else {
            let local = std::env::var_os("LOCALAPPDATA")
                .or_else(|| std::env::var_os("HOME"))
                .map(PathBuf::from)
                .context("cannot locate user configuration folder (set VICTORY_HOME or LOCALAPPDATA)")?;
            local.join("victory")
        };
        Ok(base.join("victory-launcher.toml"))
    }

    /// Strictly loads and parses a launcher TOML file from `path`.
    pub fn load(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("reading launcher config {}", path.display()))?;
        toml::from_str::<LauncherConfig>(&raw)
            .with_context(|| format!("parsing launcher config {}", path.display()))
    }

    /// Loads `victory-launcher.toml` if present, otherwise returns defaults pre-populated
    /// with any discovered `game_scarlett_master.exe` beside the launcher or in `Config`.
    pub fn load_or_default(path: &Path) -> Self {
        let mut cfg = match std::fs::read_to_string(path) {
            Ok(text) => toml::from_str::<LauncherConfig>(&text).unwrap_or_default(),
            Err(_) => Self::default(),
        };
        // Pre-fill empty paths from existing environment / victory.toml if available.
        if let Ok(base_cfg) = crate::Config::load() {
            if cfg.game_exe.trim().is_empty()
                && let Some(dir) = base_cfg.game_dir
            {
                let candidate = dir.join("game_scarlett_master.exe");
                if candidate.is_file() {
                    cfg.game_exe = candidate.to_string_lossy().into_owned();
                }
            }
            if cfg.cache_dir.trim().is_empty() {
                cfg.cache_dir = base_cfg.cache_dir.to_string_lossy().into_owned();
            }
            if cfg.data_dir.trim().is_empty() {
                cfg.data_dir = base_cfg.data_dir.to_string_lossy().into_owned();
            }
        }
        if cfg.home_dir.trim().is_empty()
            && let Some(home) = crate::config::home_override()
        {
            cfg.home_dir = home.to_string_lossy().into_owned();
        }
        cfg
    }

    /// Saves the configuration to `path`, enforcing Rule #1 (must lie outside the repository).
    pub fn save(&self, path: &Path) -> Result<()> {
        ensure_outside_repo(path)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        let text = toml::to_string_pretty(self).context("serializing launcher config")?;
        std::fs::write(path, text).with_context(|| format!("writing {}", path.display()))?;
        Ok(())
    }

    /// Validates that configured paths are usable before starting the title.
    pub fn validate_for_launch(&self) -> Result<PathBuf> {
        let exe_s = self.game_exe.trim();
        anyhow::ensure!(!exe_s.is_empty(), "请先选择游戏可执行文件（game_scarlett_master.exe）");
        let exe = PathBuf::from(exe_s);
        anyhow::ensure!(exe.is_file(), "找不到游戏可执行文件：{}", exe.display());

        let cache = self.effective_cache_dir()?;
        let data = self.effective_data_dir()?;
        ensure_outside_repo(&cache)?;
        ensure_outside_repo(&data)?;
        anyhow::ensure!(
            !is_within(&data, &cache)?,
            "数据/存档目录 ({}) 不能位于缓存目录 ({}) 内部",
            data.display(),
            cache.display()
        );
        Ok(exe)
    }

    /// Resolves the active home directory (`home_dir`, else `VICTORY_HOME`, else `%LOCALAPPDATA%\victory`).
    pub fn effective_home_dir(&self) -> Result<PathBuf> {
        if !self.home_dir.trim().is_empty() {
            return Ok(PathBuf::from(self.home_dir.trim()));
        }
        if let Some(home) = crate::config::home_override() {
            return Ok(home);
        }
        let local = std::env::var_os("LOCALAPPDATA")
            .or_else(|| std::env::var_os("HOME"))
            .map(PathBuf::from)
            .context("cannot determine user home folder")?;
        Ok(local.join("victory"))
    }

    /// Resolves the active cache directory.
    pub fn effective_cache_dir(&self) -> Result<PathBuf> {
        if !self.cache_dir.trim().is_empty() {
            return Ok(PathBuf::from(self.cache_dir.trim()));
        }
        Ok(self.effective_home_dir()?.join("cache"))
    }

    /// Resolves the active persistent data/saves directory.
    pub fn effective_data_dir(&self) -> Result<PathBuf> {
        if !self.data_dir.trim().is_empty() {
            return Ok(PathBuf::from(self.data_dir.trim()));
        }
        Ok(self.effective_home_dir()?.join("data"))
    }

    /// Whether the Series S profile is selected.
    pub fn is_series_s(&self) -> bool {
        self.console.trim().eq_ignore_ascii_case("series-s")
    }

    /// Resolves the effective DLSS mode string (`"off"`, `"dlaa"`, `"quality"`, ...)
    /// and whether DLSS was automatically enabled to feed depth/motion vectors into
    /// Frame Generation on Series X.
    ///
    /// On Series X, the title's shipping FidelityFX DLL carries Series S (1080p)
    /// tables only, so `run.rs::upscaler_mode` leaves the FidelityFX path out
    /// unless `VICTORY_DLSS=1` takes over `ffxDispatch`. Without `ffxDispatch`,
    /// Streamline / FSR 3 Frame Generation never receives depth or motion vectors
    /// and stays at 0 generated frames for the entire session. When the user picks
    /// `dlss_mode = "off"` with Frame Generation enabled on Series X, promote to
    /// `dlaa` (100% native resolution) on <=1440p outputs or `quality` on 4K (and
    /// `quality` for FSR 3 FG, which requires upscaling rather than DLAA).
    pub fn effective_dlss_mode(&self) -> (String, bool) {
        let mut mode = self.dlss_mode.trim().to_ascii_lowercase();
        if self.is_series_s() && mode == "dlaa" {
            mode = "quality".to_owned();
        }
        let fg_type = self.framegen_type.trim().to_ascii_lowercase();
        if !self.is_series_s() && self.framegen_mult >= 2 {
            let res_trim = self.res_preset.trim();
            let is_4k = res_trim.eq_ignore_ascii_case("4k") || res_trim.eq_ignore_ascii_case("3840x2160");
            match fg_type.as_str() {
                "fsr4" => {}
                "fsr" => {
                    if matches!(mode.as_str(), "" | "off" | "dlaa") {
                        return ("quality".to_owned(), true);
                    }
                }
                _ => {
                    if matches!(mode.as_str(), "" | "off") {
                        let promoted = if is_4k { "quality" } else { "dlaa" };
                        return (promoted.to_owned(), true);
                    }
                }
            }
        }
        if mode.is_empty() {
            mode = "off".to_owned();
        }
        (mode, false)
    }

    /// Computes `(output_w, output_h, render_w, render_h, scale_ratio)` for display & preview.
    pub fn compute_resolutions(&self) -> (u32, u32, u32, u32, f64) {
        let (ow, oh) = if self.is_series_s() {
            (1920, 1080)
        } else {
            match self.res_preset.trim().to_ascii_lowercase().as_str() {
                "3840x2160" | "4k" => (3840, 2160),
                "1920x1080" | "1080p" => (1920, 1080),
                "1080to1440" => (2560, 1440),
                "custom" => (self.custom_width.clamp(640, 7680), self.custom_height.clamp(360, 4320)),
                _ => (2560, 1440),
            }
        };
        let (dlss, _) = self.effective_dlss_mode();
        let ratio = if self.is_series_s() {
            match dlss.as_str() {
                "balanced" => 626.0 / 1080.0,
                "performance" => 0.5,
                "ultraperformance" => 1.0 / 3.0,
                _ => 720.0 / 1080.0,
            }
        } else if dlss == "off" || dlss.is_empty() {
            if self.res_preset.trim().eq_ignore_ascii_case("1080to1440") {
                0.75
            } else {
                1.0
            }
        } else {
            match dlss.as_str() {
                "dlaa" => 1.0,
                "quality" => 1.0 / 1.5,
                "balanced" => 1.0 / 1.724,
                "performance" => 0.5,
                "ultraperformance" => 1.0 / 3.0,
                _ => 1.0,
            }
        };
        let rw = ((ow as f64) * ratio).round() as u32;
        let rh = ((oh as f64) * ratio).round() as u32;
        (ow, oh, rw, rh, ratio)
    }

    /// Builds the complete `VICTORY_*` environment map injected into `victory.exe run`.
    pub fn build_launch_env(
        &self,
        streamline_dir: Option<&Path>,
        fidelityfx_dir: Option<&Path>,
        bindings_file: Option<&Path>,
    ) -> BTreeMap<String, String> {
        let mut env = BTreeMap::new();
        let mut set = |k: &str, v: &str| {
            env.insert(k.to_owned(), v.to_owned());
        };

        // 1. Paths
        if !self.home_dir.trim().is_empty() {
            set("VICTORY_HOME", self.home_dir.trim());
        }
        if !self.cache_dir.trim().is_empty() {
            set("VICTORY_CACHE_DIR", self.cache_dir.trim());
        }
        if !self.data_dir.trim().is_empty() {
            set("VICTORY_DATA_DIR", self.data_dir.trim());
        }

        // 2. Console, GPU, window, controls
        let console = if self.is_series_s() { "series-s" } else { "series-x" };
        set("VICTORY_CONSOLE", console);
        if !self.adapter.trim().is_empty() {
            set("VICTORY_ADAPTER", self.adapter.trim());
        }
        if self.fullscreen {
            set("VICTORY_FULLSCREEN", "1");
        }
        if !self.controls.trim().is_empty() {
            set("VICTORY_CONTROLS", self.controls.trim());
        }
        if self.mnk {
            set("VICTORY_MNK", "1");
            if let Some(b) = bindings_file {
                set("VICTORY_MNK_BINDINGS", &b.to_string_lossy());
            }
        }
        if self.ime_english {
            set("VICTORY_IME_ENGLISH", "1");
        }
        if self.mouse_capture {
            set("VICTORY_MOUSE_CAPTURE", "1");
        }

        // 3. Resolution, DLSS, frame generation, FPS cap
        let (ow, oh, _, _, _) = self.compute_resolutions();
        let res_trim = self.res_preset.trim();
        let is_4k = res_trim.eq_ignore_ascii_case("4k") || res_trim.eq_ignore_ascii_case("3840x2160");
        if !self.is_series_s() && !is_4k {
            set("VICTORY_NATIVE_1440P", "1");
            set("VICTORY_NATIVE_SIZE", &format!("{ow}x{oh}"));
            if res_trim.eq_ignore_ascii_case("1080to1440") {
                set("VICTORY_RENDER_1080P", "1");
            }
        } else if is_4k {
            set("VICTORY_NATIVE_SIZE", "3840x2160");
        }

        let (dlss_mode, _) = self.effective_dlss_mode();
        let dlss_on = !matches!(dlss_mode.as_str(), "" | "off");
        if dlss_on {
            set("VICTORY_DLSS", "1");
            set("VICTORY_DLSS_MODE", &dlss_mode);
            if !self.dlss_preset.trim().is_empty() {
                set("VICTORY_DLSS_PRESET", self.dlss_preset.trim());
            }
            if let Some(sl) = streamline_dir {
                set("VICTORY_STREAMLINE_DIR", &sl.to_string_lossy());
            }
        }

        let fg_type = self.framegen_type.trim().to_ascii_lowercase();
        if self.framegen_mult >= 2 {
            let mult = self.framegen_mult.clamp(2, 6).to_string();
            match fg_type.as_str() {
                "fsr" => {
                    set("VICTORY_FSR_FRAMEGEN", "1");
                    set("VICTORY_FRAMEGEN_X", "2");
                    if let Some(ffx) = fidelityfx_dir {
                        set("VICTORY_FIDELITYFX_DIR", &ffx.to_string_lossy());
                    }
                }
                "fsr4" => {
                    set("VICTORY_FSR_FRAMEGEN", "4");
                    set("VICTORY_PC_FSR", "1");
                    set("VICTORY_FRAMEGEN_X", "2");
                    if let Some(ffx) = fidelityfx_dir {
                        set("VICTORY_FIDELITYFX_DIR", &ffx.to_string_lossy());
                    }
                }
                "dlss" => {
                    set("VICTORY_FRAMEGEN", "1");
                    set("VICTORY_FRAMEGEN_X", &mult);
                    if let Some(sl) = streamline_dir {
                        set("VICTORY_STREAMLINE_DIR", &sl.to_string_lossy());
                    }
                }
                _ => {
                    // auto: enable Streamline DLSS FG and allow FSR 3 fallback when DLLs exist.
                    set("VICTORY_FRAMEGEN", "1");
                    set("VICTORY_FRAMEGEN_X", &mult);
                    if let Some(sl) = streamline_dir {
                        set("VICTORY_STREAMLINE_DIR", &sl.to_string_lossy());
                    }
                    if dlss_on && dlss_mode != "dlaa" {
                        set("VICTORY_FSR_FRAMEGEN", "1");
                        if let Some(ffx) = fidelityfx_dir {
                            set("VICTORY_FIDELITYFX_DIR", &ffx.to_string_lossy());
                        }
                    }
                }
            }
            set("VICTORY_TEXTURE_ROOM_PERCENT", "80");
            set("VICTORY_FRAMEGEN_ROOM_RESERVE", "1");
        }
        if self.movie_gate {
            set("VICTORY_MOVIE_GATE", "1");
        }
        if self.mfg_unlocker {
            set("VICTORY_MFG_UNLOCKER", "1");
        }
        if self.fps_cap > 0 {
            let us = (1_000_000.0 / f64::from(self.fps_cap.clamp(1, 1000))).round() as u64;
            set("VICTORY_FRAME_INTERVAL_US", &us.to_string());
        } else {
            set("VICTORY_FRAME_INTERVAL_MS", "0");
        }

        // 4. Ray tracing & lighting
        match self.rt_mode {
            RtMode::HwRt => {
                set("VICTORY_HW_RT", "1");
                set("VICTORY_HW_RT_TUNE_FLAGS", "1");
                set("VICTORY_AMBIENT", "0");
            }
            RtMode::SwRt => {
                set("VICTORY_BVH_BUILDER", "1");
                set("VICTORY_AMBIENT", "0");
            }
            RtMode::Off => {
                set("VICTORY_BVH_MISS", "1");
                if !self.ambient.trim().is_empty() {
                    set("VICTORY_AMBIENT", self.ambient.trim());
                }
            }
        }
        if !self.ambient_air.trim().is_empty() {
            set("VICTORY_AMBIENT_AIR", self.ambient_air.trim());
        }
        set("VICTORY_AMBIENT_SPECULAR", "1");
        if self.water_light {
            // default on in shaders; only emit explicit 0 when disabled
        } else {
            set("VICTORY_WATER_LIGHT", "0");
        }
        if self.nan_scrub {
            set("VICTORY_NAN_SCRUB", "1");
        }

        // 5. In-game performance HUD (launcher-only control; no F1/F2/F3 hotkeys)
        set("VICTORY_HUD", if self.hud.enabled { "1" } else { "0" });
        if self.hud.enabled {
            set("VICTORY_HUD_POS", self.hud.position.trim());
            set("VICTORY_HUD_CPU_MODE", self.hud.cpu_mode.trim());
            let csv = self.hud.items_csv();
            if !csv.is_empty() {
                set("VICTORY_HUD_ITEMS", &csv);
            }
        }

        // 6. Core stable runtime defaults + engine tuning switches
        set("VICTORY_RELAY", "2");
        set("VICTORY_RELAY_COPY", "1");
        set("VICTORY_WIDE_BACK", "1");
        set("VICTORY_CARD_REHASH_RUNS", "1");
        set("VICTORY_JOIN_COPIES", "1");
        set("VICTORY_CARD_STEPS", "2");
        set("VICTORY_CARD_BUFFERS_MIN_KB", "64");
        set("VICTORY_INDIRECT_WINDOW", "1");
        set("VICTORY_UPLOAD_AHEAD", "1");
        set("VICTORY_SHOW_AFTER", "1");
        set("VICTORY_MAP_THREADS", "1");
        set("VICTORY_TEXSPK_PASS_MS", "8");
        set("VICTORY_PASSES_HOT", "1");
        set("VICTORY_HELPER_PRIORITY", "1");
        set("VICTORY_SOFT_VIEWS", "1");
        set("VICTORY_TEXTURE_POOL", "1");
        set("VICTORY_RIPE_BLOCKS", "0");
        set("VICTORY_TEXTURE_CATCHUP", "1");
        set("VICTORY_TEXTURE_STAGE_MS", "64");
        set("VICTORY_LEVELS_ON_DEMAND", "auto");
        set("VICTORY_PRELUDE_UPLOADS", "1");
        set("VICTORY_SHOW_NEW_LATER", "1");
        set("VICTORY_POOL_SMALL", "1");
        set("VICTORY_TABLED_REREAD", "1");
        set("VICTORY_QUEUE_HOST_TEXTURES", "0");
        set("VICTORY_HEAP_SYNC_FIRST", "1");
        set("VICTORY_SYNC_IN_PLACE", "1");
        set("VICTORY_SPANS_QUICK", "1");
        set("VICTORY_SYNC_FINE", "1");
        set("VICTORY_HEAP_SYNC_AT_SUBMIT", "1");
        set("VICTORY_EARLY_DEPTH", "1");
        set("VICTORY_PIPELINE_BOOK", "1");
        set("VICTORY_PIPELINE_LOWEST", "0");
        set("VICTORY_PIPELINE_SLOW", "0");
        set("VICTORY_SLOT_EVICT", "1");
        set("VICTORY_ALLOCATOR_TRIM", "1");
        set("VICTORY_BUDGET_PACK", "1");
        set("VICTORY_TITLE_FPS", "59");

        if self.tuning.thin_lists {
            set("VICTORY_THIN", "1");
            set("VICTORY_THIN_THREADS", "8");
            set("VICTORY_THIN_COALESCE", "1");
            set("VICTORY_JOIN_PARTS", "24");
            set("VICTORY_JOIN_LISTS", "128");
        } else {
            set("VICTORY_THIN", "0");
            set("VICTORY_JOIN_PARTS", "8");
        }
        if self.tuning.submit_split {
            set("VICTORY_SUBMIT_SPLIT", "1");
            set("VICTORY_OFF_LINE", "1");
            set("VICTORY_ASK_FIRST", "1");
            set("VICTORY_SUBMIT_CORE_ALONE", "1");
            // Post CPU-13A (`VICTORY_THIN` ~100 thread-ms/f, ~42% CCD1 util): keep
            // the title 100% alone on CCD0's 5 V-Cache cores (`C0..C9`) and
            // `victory-submit` on dedicated V-Cache core `C10`, moving all Rust
            // helpers (`wide`/`wide-sub`/`land`/`relay`/`list`/`send`/`ask`) onto
            // the 5.6 GHz worker CCD with prioritized scheduling.
            set("VICTORY_OFF_TITLE_CCD", "vcache_all");
            set("VICTORY_WIDE_THREADS", "6");
            set("VICTORY_RYZEN_PREP", "1");
            set("VICTORY_CLOSE_LEAN", "2");
            set("VICTORY_DUE_INDEX", "1");
            set("VICTORY_SWEEP_AHEAD", "1");
            set("VICTORY_QUIET_WAITS", "1");
            set("VICTORY_WAIT_SPIN", "250");
            set("VICTORY_WAIT_RESIDENT", "textures");
            set("VICTORY_LAND_SKIP", "1");
            set("VICTORY_WINDOW_TAILS", "1");
            set("VICTORY_SNAP_BESIDE", "1");
            set("VICTORY_TABLE_SAME", "1");
            set("VICTORY_PLACED_FILLS", "1");
            set("VICTORY_CARD_STEPS_JOIN", "256");
            set("VICTORY_CARD_CPU_HEAP", "1");
            set("VICTORY_PIPELINE_WORKERS", "6");
            set("VICTORY_PIPELINE_WAIT_MS", "32");
        }
        if self.tuning.rebar_direct {
            set("VICTORY_SEND_BAR", "1");
            set("VICTORY_WC_BAR", "1");
            set("VICTORY_WINDOW_KB", "1024");
            set("VICTORY_WINDOWS_BAR_MB", "6144");
        }
        if self.tuning.narrow_barriers {
            set("VICTORY_NARROW_BARRIERS", "1");
            set("VICTORY_NARROW_ACCESS", "1");
            set("VICTORY_INDIRECT_BATCH", "3");
        } else {
            set("VICTORY_INDIRECT_BATCH", "2");
        }
        if self.tuning.shadow_file {
            set("VICTORY_SHADOW_FILE", "1");
            set("VICTORY_SHADOW_VIEW_CACHE_MB", "0");
        }
        if self.tuning.leave_out_passes {
            set("VICTORY_LEAVE_OUT", "02384a60fda6f2d0,731a39171b568298");
        }
        if self.tuning.texture_no_wait {
            set("VICTORY_TEXTURE_NO_WAIT", "1");
        }
        if self.tuning.wc_no_back {
            set("VICTORY_WC_NO_BACK", "1");
            set("VICTORY_WC_NO_BACK_MIN_KB", "1024");
        }
        if self.tuning.preset != PerfPreset::Safe {
            // Exact spotless fast-float subset proven across a90c2/a91a/a91b/a118c3/a139a:
            // LEGACY_SAFE(4) | LEGACY_ALL(8) | MINMAX_MED3(16) | F16_RTZ(32) | RCP_ARCP(128).
            // LEGACY_ALL(8) drops DXIL instruction counts by 18-27% across float-heavy
            // compute/pixel shaders (-2.0 to -2.8 ms GPU busy in a139a) with zero NaN
            // blotches when paired with `VICTORY_NAN_SCRUB=1`.
            // Excludes BINOP_SAFE/BINOP_FAST and FMAD(64), all of which let NVIDIA
            // contract unfused mul+add into hardware FFMA and trigger 20x20 black
            // NaN blotches on character skin/clothing shaders (proven in a122d/a123a).
            set("VICTORY_FAST_FLOAT", "188");
        }

        // 7. User custom overrides always win last.
        for item in &self.custom_env {
            let k = item.key.trim();
            if item.enabled && !k.is_empty() {
                if item.value.is_empty() {
                    env.remove(k);
                } else {
                    env.insert(k.to_owned(), item.value.clone());
                }
            }
        }

        env
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launcher_config_toml_round_trip() {
        let mut cfg = LauncherConfig {
            game_exe: r"D:\Games\title\sample_title.exe".to_owned(),
            dlss_mode: "balanced".to_owned(),
            framegen_mult: 2,
            ..Default::default()
        };
        cfg.hud.cpu_mode = "physical".to_owned();
        cfg.custom_env.push(EnvOverride {
            enabled: true,
            key: "VICTORY_LOG".to_owned(),
            value: "info".to_owned(),
        });
        let text = toml::to_string_pretty(&cfg).unwrap();
        let parsed: LauncherConfig = toml::from_str(&text).unwrap();
        assert_eq!(cfg, parsed);
    }

    #[test]
    fn build_launch_env_respects_hwrt_dlss_hud_and_custom_overrides() {
        let mut cfg = LauncherConfig {
            res_preset: "2560x1440".to_owned(),
            dlss_mode: "quality".to_owned(),
            dlss_preset: "k".to_owned(),
            framegen_mult: 2,
            framegen_type: "dlss".to_owned(),
            rt_mode: RtMode::HwRt,
            ..Default::default()
        };
        cfg.hud.enabled = true;
        cfg.hud.position = "top-right".to_owned();
        cfg.hud.cpu_mode = "logical".to_owned();
        cfg.custom_env.push(EnvOverride {
            enabled: true,
            key: "VICTORY_AMBIENT_AIR".to_owned(),
            value: "2.0".to_owned(),
        });
        let env = cfg.build_launch_env(Some(Path::new(r"C:\sl")), None, None);
        assert_eq!(env.get("VICTORY_NATIVE_1440P").map(String::as_str), Some("1"));
        assert_eq!(env.get("VICTORY_NATIVE_SIZE").map(String::as_str), Some("2560x1440"));
        assert_eq!(env.get("VICTORY_HW_RT").map(String::as_str), Some("1"));
        assert_eq!(env.get("VICTORY_DLSS_MODE").map(String::as_str), Some("quality"));
        assert_eq!(env.get("VICTORY_DLSS_PRESET").map(String::as_str), Some("k"));
        assert_eq!(env.get("VICTORY_FRAMEGEN").map(String::as_str), Some("1"));
        assert_eq!(env.get("VICTORY_FRAMEGEN_X").map(String::as_str), Some("2"));
        assert_eq!(env.get("VICTORY_HUD").map(String::as_str), Some("1"));
        assert_eq!(env.get("VICTORY_HUD_POS").map(String::as_str), Some("top-right"));
        assert_eq!(env.get("VICTORY_HUD_CPU_MODE").map(String::as_str), Some("logical"));
        assert_eq!(env.get("VICTORY_FAST_FLOAT").map(String::as_str), Some("188"));
        assert_eq!(env.get("VICTORY_NAN_SCRUB").map(String::as_str), Some("1"));
        // Custom override beats GUI field.
        assert_eq!(env.get("VICTORY_AMBIENT_AIR").map(String::as_str), Some("2.0"));
    }

    #[test]
    fn resolution_math_matches_dlss_modes() {
        let mut cfg = LauncherConfig {
            res_preset: "2560x1440".to_owned(),
            dlss_mode: "quality".to_owned(),
            ..Default::default()
        };
        let (ow, oh, rw, rh, _) = cfg.compute_resolutions();
        assert_eq!((ow, oh, rw, rh), (2560, 1440, 1707, 960));

        cfg.dlss_mode = "off".to_owned();
        let (ow, oh, rw, rh, _) = cfg.compute_resolutions();
        assert_eq!((ow, oh, rw, rh), (2560, 1440, 2560, 1440));
    }

    #[test]
    fn framegen_with_dlss_off_auto_enables_dlss_on_series_x() {
        // 1440p + DLSS off + DLSS FG 2x -> auto-enables DLSS DLAA (100% native)
        let mut cfg = LauncherConfig {
            console: "series-x".to_owned(),
            res_preset: "2560x1440".to_owned(),
            dlss_mode: "off".to_owned(),
            framegen_mult: 2,
            framegen_type: "dlss".to_owned(),
            ..Default::default()
        };
        assert_eq!(cfg.effective_dlss_mode(), ("dlaa".to_owned(), true));
        let env = cfg.build_launch_env(Some(Path::new(r"C:\sl")), None, None);
        assert_eq!(env.get("VICTORY_DLSS").map(String::as_str), Some("1"));
        assert_eq!(env.get("VICTORY_DLSS_MODE").map(String::as_str), Some("dlaa"));
        assert_eq!(env.get("VICTORY_FRAMEGEN").map(String::as_str), Some("1"));
        assert_eq!(env.get("VICTORY_FRAMEGEN_X").map(String::as_str), Some("2"));
        assert_eq!(env.get("VICTORY_STREAMLINE_DIR").map(String::as_str), Some(r"C:\sl"));

        // 4K + DLSS off + DLSS FG 2x -> promotes to Quality (4K full-size exceeds RT heap)
        cfg.res_preset = "3840x2160".to_owned();
        assert_eq!(cfg.effective_dlss_mode(), ("quality".to_owned(), true));
        let env4k = cfg.build_launch_env(Some(Path::new(r"C:\sl")), None, None);
        assert_eq!(env4k.get("VICTORY_DLSS").map(String::as_str), Some("1"));
        assert_eq!(env4k.get("VICTORY_DLSS_MODE").map(String::as_str), Some("quality"));

        // 1440p + DLSS off + FSR 3 FG 2x -> promotes to Quality (FSR 3 FG requires upscaling)
        cfg.res_preset = "2560x1440".to_owned();
        cfg.framegen_type = "fsr".to_owned();
        assert_eq!(cfg.effective_dlss_mode(), ("quality".to_owned(), true));
        let env_fsr = cfg.build_launch_env(Some(Path::new(r"C:\sl")), Some(Path::new(r"C:\ffx")), None);
        assert_eq!(env_fsr.get("VICTORY_DLSS").map(String::as_str), Some("1"));
        assert_eq!(env_fsr.get("VICTORY_DLSS_MODE").map(String::as_str), Some("quality"));
        assert_eq!(env_fsr.get("VICTORY_FSR_FRAMEGEN").map(String::as_str), Some("1"));

        // Series S does NOT force DLSS when user leaves DLSS off
        cfg.console = "series-s".to_owned();
        cfg.framegen_type = "dlss".to_owned();
        assert_eq!(cfg.effective_dlss_mode(), ("off".to_owned(), false));
    }
}
