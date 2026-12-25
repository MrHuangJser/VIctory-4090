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

/// Display language of the native Windows GUI launcher (`victory-launcher.toml`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UiLanguage {
    #[default]
    #[serde(alias = "zh-cn", alias = "zh-CN", alias = "cn")]
    Zh,
    #[serde(alias = "en-us", alias = "en-US")]
    En,
}

impl UiLanguage {
    pub const fn is_en(self) -> bool {
        matches!(self, Self::En)
    }

    pub const fn toggle(self) -> Self {
        match self {
            Self::Zh => Self::En,
            Self::En => Self::Zh,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Zh => "zh",
            Self::En => "en",
        }
    }
}

/// Built-in engine runtime mode selectable in the launcher GUI.
///
/// All proven performance and memory optimizations (`THIN`, `SUBMIT_SPLIT`,
/// `OFF_TITLE_CCD=vcache_all`, `SEND_BAR`/`WC_BAR`, `NARROW_BARRIERS`,
/// `SHADOW_FILE`, `LEAVE_OUT`, `TEXTURE_NO_WAIT`, `WC_NO_BACK`, `FAST_FLOAT=188`,
/// `NAN_SCRUB=1`, `EARLY_DEPTH=1`) are built into production defaults so
/// `Optimal` emits zero engine tuning overrides. `Safe` disables aggressive
/// optimizations for troubleshooting.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RunMode {
    #[default]
    #[serde(alias = "rtx4090", alias = "balanced")]
    Optimal,
    Safe,
}

impl RunMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Optimal => "optimal",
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
    pub show_engine: bool,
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
            show_engine: true,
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
        if self.show_engine {
            items.push("engine");
        }
        if self.show_cpu_cores {
            items.push("cpu");
        }
        items.join(",")
    }
}

/// UI preference only. Never switch the desktop's global Windows theme.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    #[default]
    System,
    Dark,
    Light,
}

/// Opt in to the offline trainer, plus neutral host controls. The original
/// menu owns its preferences and bookmarks, never a configured script path.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TrainerSettings {
    pub enabled: bool,
    /// In a packaged release this is the auxiliary panel only; F5 stays
    /// with the built-in menu and a legacy F5 value maps to Insert.
    pub menu_key: MenuKey,
    pub movement: u8,
    pub throttle: u8,
    pub look: u8,
    pub quiet_pad: bool,
    pub free_look: bool,
    /// None inherits the resolved preset and explicit settings.ini entries.
    pub scene_gamma: Option<u8>,
    pub blur_percent: Option<u8>,
}

impl Default for TrainerSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            menu_key: MenuKey::F5,
            movement: 100,
            throttle: 100,
            look: 100,
            quiet_pad: false,
            free_look: false,
            scene_gamma: None,
            blur_percent: None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum MenuKey {
    #[default]
    F5,
    Insert,
    Home,
}

/// Accept the legacy switch once. Do not retain its path, validate it or
/// silently transfer consent from an external plugin to the built-in menu.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct LegacyRuntime {
    pub enabled: bool,
}

pub fn reserved_override(key: &str) -> bool {
    ["VICTORY_SCRIPT_RUNTIME_DIR", "VICTORY_TRAINER", "VICTORY_LAUNCH_SESSION",
        "VICTORY_LIVE_CONFIG", "VICTORY_MFG_UNLOCKER_DLL", "VICTORY_MFG_UNLOCKER"]
        .iter().any(|name| name.eq_ignore_ascii_case(key.trim()))
}

/// Complete persistent configuration edited by the native Windows launcher GUI.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LauncherConfig {
    // Launcher UI language (`zh` / `en`)
    #[serde(default)]
    pub language: UiLanguage,
    pub theme: Theme,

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
    #[serde(default = "default_true")]
    pub skip_intro: bool,
    #[serde(default)]
    pub ultimate_edition: bool,
    #[serde(default)]
    pub vice_city_pack: bool,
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
    // Hidden engine graphics settings (`settings.ini` + `VICTORY_GFX_PRESET`)
    pub gfx_preset: String,
    pub gfx_live_reset: bool,

    // Optional high-performance GPU back-buffer recording on launch (default off)
    #[serde(default)]
    pub record_video: bool,

    pub trainer: TrainerSettings,
    #[serde(default, rename = "script_runtime", skip_serializing)]
    pub legacy_runtime: Option<LegacyRuntime>,

    // Performance HUD, runtime mode & custom ENV overrides
    pub hud: HudSettings,
    pub run_mode: RunMode,
    pub custom_env: Vec<EnvOverride>,
}

impl Default for LauncherConfig {
    fn default() -> Self {
        Self {
            language: UiLanguage::default(),
            theme: Theme::default(),
            game_exe: String::new(),
            cache_dir: String::new(),
            data_dir: String::new(),
            home_dir: String::new(),
            console: default_console(),
            adapter: String::new(),
            fullscreen: false,
            skip_intro: true,
            ultimate_edition: false,
            vice_city_pack: false,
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
            gfx_preset: String::new(),
            gfx_live_reset: false,
            record_video: false,
            trainer: TrainerSettings::default(),
            legacy_runtime: None,
            hud: HudSettings::default(),
            run_mode: RunMode::Optimal,
            custom_env: Vec::new(),
        }
    }
}

impl LauncherConfig {
    /// The GUI must not overwrite a malformed profile with defaults. Back up an
    /// old opt-in verbatim, outside the source tree, before asking again.
    pub fn open_for_gui(path: &Path) -> Result<Self> {
        ensure_outside_repo(path)?;
        if !path.try_exists()? {
            return Ok(Self::load_or_default(path));
        }
        let mut cfg = Self::load(path)?;
        if cfg.legacy_runtime.is_some() || cfg.custom_env.iter().any(|e| reserved_override(&e.key)) {
            let bytes = std::fs::read(path)?;
            for n in 0.. {
                let backup = path.with_extension(format!("toml.pre-night-{n}.bak"));
                ensure_outside_repo(&backup)?;
                match std::fs::File::create_new(&backup) {
                    Ok(mut out) => {
                        use std::io::Write;
                        out.write_all(&bytes)?;
                        out.sync_all()?;
                        break;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                        if std::fs::read(&backup)? == bytes { break; }
                    }
                    Err(e) => return Err(e).context("backing up legacy launcher settings"),
                }
            }
            cfg.custom_env.retain(|e| !reserved_override(&e.key));
        }
        Ok(cfg)
    }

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
        let mut clean = self.clone();
        clean.custom_env.retain(|item| !reserved_override(&item.key));
        let text = toml::to_string_pretty(&clean).context("serializing launcher config")?;
        // Create a unique sibling before replacing the destination. In particular
        // the live watcher must never see a truncated, half-written configuration.
        use std::io::Write;
        let tmp = path.with_extension(format!("toml.{}.new", std::process::id()));
        ensure_outside_repo(&tmp)?;
        let mut f = std::fs::File::create_new(&tmp)
            .with_context(|| format!("creating {}", tmp.display()))?;
        let result = f.write_all(text.as_bytes()).and_then(|_| f.sync_all());
        drop(f);
        if let Err(e) = result.and_then(|_| std::fs::rename(&tmp, path)) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e).with_context(|| format!("saving {}", path.display()));
        }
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
        ensure_outside_repo(&self.effective_home_dir()?)?;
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

    /// Command-line arguments forwarded to the title executable (after `--`).
    ///
    /// When `skip_intro` is enabled, passes `-skipToIIS` so the title skips
    /// startup logo/intro sequences without stubbing in-game Bink cutscenes or
    /// phone videos (which `VICTORY_SKIP_BINK=1` leaves with uninitialized YUV
    /// planes).
    pub fn title_args(&self) -> Vec<String> {
        if self.skip_intro {
            vec!["-skipToIIS".to_owned()]
        } else {
            Vec::new()
        }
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
        } else if let Some(home) = crate::config::home_override() {
            // launch and GUI children intentionally discard inherited VICTORY_*
            // values. Retain the resolved home used for package checks.
            set("VICTORY_HOME", &home.to_string_lossy());
        }
        if !self.cache_dir.trim().is_empty() {
            set("VICTORY_CACHE_DIR", self.cache_dir.trim());
        }
        if !self.data_dir.trim().is_empty() {
            set("VICTORY_DATA_DIR", self.data_dir.trim());
        }

        // 2. Console, GPU, window, controls (`series-x` is the built-in default)
        if self.is_series_s() {
            set("VICTORY_CONSOLE", "series-s");
        }
        if !self.adapter.trim().is_empty() {
            set("VICTORY_ADAPTER", self.adapter.trim());
        }
        if self.fullscreen {
            set("VICTORY_FULLSCREEN", "1");
        }
        let mut owned = Vec::new();
        if self.ultimate_edition {
            owned.push("9PN4LLBR8RCH");
        }
        if self.vice_city_pack {
            owned.push("9PLVSSH8849X");
        }
        if !owned.is_empty() {
            set("VICTORY_OWNED", &owned.join(","));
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
        let fg_on = self.framegen_mult >= 2;
        let fg_type = self.framegen_type.trim().to_ascii_lowercase();
        let live_standby_asked = self.custom_env.iter().any(|item| {
            item.enabled
                && item.key.trim().eq_ignore_ascii_case("VICTORY_DLSS_LIVE")
                && item.value.trim() == "1"
        });
        let live_standby_disabled = self.custom_env.iter().any(|item| {
            item.enabled
                && item.key.trim().eq_ignore_ascii_case("VICTORY_DLSS_LIVE")
                && item.value.trim() == "0"
        });
        // Only arm Streamline standby hooks when DLSS or FG is enabled at launch
        // (or explicitly requested via `VICTORY_DLSS_LIVE=1`): arming Streamline
        // when both DLSS and FG are OFF disables the title's own native TAA patch
        // and routes frames through raw Halton-jittered `ffxDispatch` bypass,
        // causing visible ±1px spawn/static camera jitter (`b0506a46` regression).
        let can_live_sl = streamline_dir.is_some()
            && !live_standby_disabled
            && !matches!(fg_type.as_str(), "fsr" | "fsr4")
            && (dlss_on || fg_on || live_standby_asked);

        if dlss_on {
            set("VICTORY_DLSS", "1");
            set("VICTORY_DLSS_MODE", &dlss_mode);
            // Native 4K DLAA (3840x2160 render) requires expanding the title's
            // built-in 1440p render-target heap (2,199 MB -> 3,840 MB, the
            // maximum safe size under `xmem_extheap_ctor`'s 32-bit offset limit,
            // demand-committed via `wcdemand`) and scene pool (710 MB -> 2,048 MB),
            // otherwise `run.rs` downgrades 4K DLAA to Quality (2560x1440, 67%).
            if is_4k && !self.is_series_s() && dlss_mode == "dlaa" {
                set("VICTORY_RT_HEAP_MB", "3840");
                set("VICTORY_SCENE_POOL_MB", "2048");
            }
            if !self.dlss_preset.trim().is_empty() {
                set("VICTORY_DLSS_PRESET", self.dlss_preset.trim());
            }
            if let Some(sl) = streamline_dir {
                set("VICTORY_STREAMLINE_DIR", &sl.to_string_lossy());
            }
        } else if can_live_sl {
            // Arm Streamline DLSS in zero-cost bypassed standby so toggling DLSS
            // ON from the launcher takes effect live in-game without restarting
            // (opt out with `VICTORY_DLSS_LIVE=0` in custom_env).
            let standby_mode = if self.is_series_s() || is_4k { "quality" } else { "dlaa" };
            set("VICTORY_DLSS", "1");
            set("VICTORY_DLSS_MODE", standby_mode);
            set("VICTORY_DLSS_START_OFF", "1");
            if !self.dlss_preset.trim().is_empty() {
                set("VICTORY_DLSS_PRESET", self.dlss_preset.trim());
            }
            if let Some(sl) = streamline_dir {
                set("VICTORY_STREAMLINE_DIR", &sl.to_string_lossy());
            }
        }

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
            // Leave `VICTORY_TEXTURE_ROOM_PERCENT` unset so `victory-gpu`
            // scales the FrameGen VRAM reserve dynamically by adapter budget
            // (80% on <=12 GiB, 85% on 16 GiB, budget-2 GiB on >=18 GiB cards)
            // instead of locking 24 GiB GPUs out of >4 GiB of VRAM.
            set("VICTORY_FRAMEGEN_ROOM_RESERVE", "1");
        } else if can_live_sl {
            // Arm Streamline Frame Generation swapchain proxy in standby (`X=0`:
            // DLSSG_OFF, 0 generated frames) so toggling FrameGen ON/OFF in the
            // launcher takes effect immediately on the next Present without restart.
            set("VICTORY_FRAMEGEN", "1");
            set("VICTORY_FRAMEGEN_X", "0");
            if let Some(sl) = streamline_dir {
                set("VICTORY_STREAMLINE_DIR", &sl.to_string_lossy());
            }
        }
        if self.movie_gate {
            set("VICTORY_MOVIE_GATE", "1");
        }
        if self.mfg_unlocker && fg_on && !matches!(fg_type.as_str(), "fsr" | "fsr4") {
            set("VICTORY_MFG_UNLOCKER", "1");
        }
        if self.fps_cap > 0 {
            let us = (1_000_000.0 / f64::from(self.fps_cap.clamp(1, 1000))).round() as u64;
            set("VICTORY_FRAME_INTERVAL_US", &us.to_string());
        } else {
            set("VICTORY_FRAME_INTERVAL_MS", "0");
            set("VICTORY_TITLE_FPS", "59");
        }

        // 4. Ray tracing & lighting
        // Water depth lighting always runs, and `VICTORY_HW_RT_TUNE_FLAGS`,
        // `VICTORY_AMBIENT_SPECULAR`, `VICTORY_NAN_SCRUB`, `VICTORY_EARLY_DEPTH`,
        // and `VICTORY_FAST_FLOAT=188` are built-in production defaults so
        // `victory warm`, `victory run`, and `victory launch` share identical
        // shader cache keys. Under HWRT/SWRT, `ambient` is inactive by default;
        // when ray tracing is off, apply the proven stand-in defaults (`0.8` /
        // air ceiling `1.5`, overridable via `custom_env`).
        match self.rt_mode {
            RtMode::HwRt => {
                set("VICTORY_HW_RT", "1");
            }
            RtMode::SwRt => {
                set("VICTORY_BVH_BUILDER", "1");
            }
            RtMode::Off => {
                set("VICTORY_BVH_MISS", "1");
                set("VICTORY_AMBIENT", "0.8");
                set("VICTORY_AMBIENT_AIR", "1.5");
            }
        }

        // 4b. Hidden engine graphics settings (`settings.ini` + preset)
        let gfx_preset = self.gfx_preset.trim().to_ascii_lowercase();
        if matches!(gfx_preset.as_str(), "performance" | "high" | "ultra") {
            set("VICTORY_GFX_PRESET", &gfx_preset);
            if matches!(gfx_preset.as_str(), "high" | "ultra") {
                set("VICTORY_RT_HEAP_MB", "3840");
                set("VICTORY_SCENE_POOL_MB", "2048");
            }
        }
        if self.gfx_live_reset {
            set("VICTORY_GFX_LIVE_RESET", "1");
        }

        // 5. In-game performance HUD (initial state from launcher; live `F3` hotkey toggle).
        // `HudConfig::from_env()` defaults to off / `top-left` / `logical` / all 7 items,
        // so only emit keys that differ from those defaults.
        if self.hud.enabled {
            set("VICTORY_HUD", "1");
            let pos = self.hud.position.trim();
            if !pos.is_empty() && !pos.eq_ignore_ascii_case("top-left") {
                set("VICTORY_HUD_POS", pos);
            }
            let cpu_mode = self.hud.cpu_mode.trim();
            if !cpu_mode.is_empty() && !cpu_mode.eq_ignore_ascii_case("logical") {
                set("VICTORY_HUD_CPU_MODE", cpu_mode);
            }
            let csv = self.hud.items_csv();
            if !csv.is_empty() && csv != "fps,features,res,gpu,mem,engine,cpu" {
                set("VICTORY_HUD_ITEMS", &csv);
            }
        }

        // 5b. Optional high-performance async GPU NVENC recording (default off).
        if self.record_video
            && let Ok(home) = self.effective_home_dir()
        {
            let videos_dir = home.join("videos");
            set("VICTORY_GPU_RECORD", &videos_dir.to_string_lossy());
            set("VICTORY_GPU_RECORD_CODEC", "hevc");
            set("VICTORY_GPU_RECORD_CQ", "20");
            set("VICTORY_GPU_RECORD_FPS", "60");
        }

        if self.trainer.enabled {
            set("VICTORY_TRAINER", "1");
        }

        // 6. Runtime mode opt-outs.
        // All proven optimal runtime defaults (`THIN`, `SUBMIT_SPLIT`, `OFF_TITLE_CCD=vcache_all`,
        // `SEND_BAR`, `WC_BAR`, `NARROW_BARRIERS`, `SHADOW_FILE`, `LEAVE_OUT`, `TEXTURE_NO_WAIT`,
        // `WC_NO_BACK`, adaptive `WIDE_THREADS` / `PIPELINE_WORKERS`, `FAST_FLOAT=188`) are built
        // into production defaults so `RunMode::Optimal` emits zero engine tuning overrides; only
        // `RunMode::Safe` emits troubleshooting opt-outs.
        if self.run_mode == RunMode::Safe {
            set("VICTORY_THIN", "0");
            set("VICTORY_SUBMIT_SPLIT", "0");
            set("VICTORY_OFF_TITLE_CCD", "0");
            set("VICTORY_SEND_BAR", "0");
            set("VICTORY_WC_BAR", "0");
            set("VICTORY_NARROW_BARRIERS", "0");
            set("VICTORY_WC_NO_BACK", "0");
            set("VICTORY_FAST_FLOAT", "0");
            set("VICTORY_HEAP_HOOKS", "0");
        }

        // 7. User custom overrides always win last.
        for item in &self.custom_env {
            let k = item.key.trim();
            if item.enabled && !k.is_empty() && !reserved_override(k) {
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
#[path = "../tests/unit/launcher_config.rs"]
mod tests;
