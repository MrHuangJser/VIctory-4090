//! Night Drive: native, offline, per-monitor Win32 shell for victory.exe.
//!
//! The launcher is not the title process. Its DCs, dialogs, SDK checks and
//! jobs stay here. Start a clean child with an explicit configuration and
//! communicate through a per-launch page, not a global flag or an old log.
//! The view is a pure description in logical pixels, so layout, navigation
//! and all 88 option bindings can be checked without a monitor or a title.

use crate::{embedded_trainer as pack, play, session};
use anyhow::{Context, Result, ensure};
use std::path::{Path, PathBuf};
use victory_core::launcher_config::{
    EnvOverride, LauncherConfig, MenuKey, RtMode, RunMode, Theme, TrainerSettings, UiLanguage, reserved_override,
};
use victory_game::settings::{ApplyWhen, Category, GfxPreset, SETTINGS, ini::IniFile};
use victory_hle::hud::{self, HudConfig, HudCpuMode, HudItems, HudPosition};
use windows_sys::Win32::Foundation::HWND;

#[path = "launcher_gfx.rs"]
mod gfx_ui;
use gfx_ui::GfxFilter;

mod desktop;
mod draw;
mod graphics;
mod jobs;
mod layout;
mod render;
mod skyline;
mod tasks;
pub(crate) mod trainer;
use graphics::Graphics;
use jobs::{Component, Inventory, Job, Running};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Page {
    Home,
    Graphics,
    Trainer,
    Input,
    Components,
    Settings,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Tab {
    Display,
    Scaling,
    Frames,
    Quality,
    Config,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Field {
    Profile,
    Console,
    Adapter,
    Resolution,
    Fps,
    Upscale,
    Model,
    Generator,
    Multiplier,
    Rt,
    Quality,
    Type,
    Option(usize),
    Controls,
    Corner,
    Cpu,
    Mode,
    Theme,
    Hotkey,
    Movement,
    Throttle,
    Look,
    Gamma,
    Blur,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Flag {
    Fullscreen,
    Record,
    Movies,
    Addon,
    ResetLive,
    Modified,
    Trainer,
    Hud,
    Mouse,
    Capture,
    Ime,
    SkipIntro,
    Ultimate,
    Pack,
    Fps,
    Features,
    Size,
    Gpu,
    Memory,
    Engine,
    Cores,
    Quiet,
    FreeLook,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Edit {
    Search,
    Width,
    Height,
    Key,
    Value,
    Environment,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Folder {
    Home,
    Cache,
    Data,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Action {
    Page(Page),
    Tab(Tab),
    Language,
    Choose(Field),
    Set(Field, usize),
    Flip(Flag),
    Exe,
    Folder(Folder),
    OpenFolder,
    Reset,
    Launch,
    LaunchOptions,
    SkipTrainer,
    Preload,
    PreloadScope(PreloadScope),
    Scan,
    Fetch(Component),
    Cancel,
    ClearCache,
    Foreground,
    Group(Option<Category>),
    Explain(usize),
    Next(bool),
    Batch,
    Apply(GfxPreset),
    Undo,
    ResetOne(usize),
    ClearSearch,
    Config(bool),
    OpenIni,
    Import,
    Reload,
    Write,
    ResetAll,
    AddEnv,
    EditEnv(usize),
    ToggleEnv(usize),
    DeleteEnv(usize),
    ClearEnv,
    TrainerTab(usize),
    Preview,
    ResetSession,
    HudPreview,
    ClosePreview,
    Details(Component),
}

// Preload button dropdown menu item IDs (returned directly via TPM_RETURNCMD)
const ID_MENU_PRELOAD_SMART: usize = 901;
const ID_MENU_PRELOAD_ALL: usize = 902;

/// Pipeline scope selected from the GUI Preload button's dropdown menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreloadScope {
    /// Default smart preload: warms only pipelines used by earlier runs when a
    /// used-pipeline list is present, or all known pipelines on first run.
    Smart,
    /// Full preload (`--all`): warms every known pipeline regardless of any
    /// recorded used-pipeline list.
    All,
}

fn preload_menu_items(lang: UiLanguage) -> [(usize, &'static str); 2] {
    if lang.is_en() {
        [
            (ID_MENU_PRELOAD_SMART, "Preload Used Pipelines (Default, Fast)"),
            (ID_MENU_PRELOAD_ALL, "Preload All Pipelines (--all, Full / Slower)"),
        ]
    } else {
        [
            (ID_MENU_PRELOAD_SMART, "预热常用管线（默认 · 快速）"),
            (ID_MENU_PRELOAD_ALL, "预热全部管线（--all · 完整但较慢）"),
        ]
    }
}

fn preload_scope_from_menu_id(cmd_id: i32) -> Option<PreloadScope> {
    match usize::try_from(cmd_id).ok()? {
        ID_MENU_PRELOAD_SMART => Some(PreloadScope::Smart),
        ID_MENU_PRELOAD_ALL => Some(PreloadScope::All),
        _ => None,
    }
}

fn build_preload_args(folder: &str, scope: PreloadScope) -> Vec<String> {
    let mut args = vec!["preload".to_owned(), folder.to_owned()];
    if scope == PreloadScope::All {
        args.push("--all".to_owned());
    }
    args
}

#[inline]
const fn tr<'a>(lang: UiLanguage, zh: &'a str, en: &'a str) -> &'a str {
    if lang.is_en() { en } else { zh }
}

// Bilingual option tables: (config value, zh-CN label, en-US label)
const GFX_PRESET_OPTS: &[(&str, &str, &str)] = &[
    ("", "原生主机 / 仅按 settings.ini", "Stock Console / settings.ini Only"),
    ("performance", "性能优先 (Performance)", "Performance (Lower GPU Load)"),
    ("high", "PC 高画质 (High)", "High (PC Quality + Auto Budget)"),
    ("ultra", "PC 极致 (Ultra · 4090/5090)", "Ultra (Max PC Benchmark + Auto Budget)"),
];

fn hud_config_from_launcher(cfg: &LauncherConfig) -> HudConfig {
    HudConfig {
        enabled: cfg.hud.enabled,
        position: HudPosition::parse(&cfg.hud.position),
        cpu_mode: HudCpuMode::parse(&cfg.hud.cpu_mode),
        items: HudItems {
            fps: cfg.hud.show_fps,
            features: cfg.hud.show_features,
            resolution: cfg.hud.show_resolution,
            gpu: cfg.hud.show_gpu,
            memory: cfg.hud.show_memory,
            engine: cfg.hud.show_engine,
            cpu_cores: cfg.hud.show_cpu_cores,
        },
    }
}

const RES: [&str; 5] = ["1920x1080", "2560x1440", "3840x2160", "1080to1440", "custom"];
const CAPS: [u32; 5] = [0, 30, 60, 120, 144];
const DLSS: [&str; 6] = ["off", "dlaa", "quality", "balanced", "performance", "ultraperformance"];
const MODELS: [&str; 6] = ["", "auto", "k", "j", "m", "l"];
const BACKENDS: [&str; 4] = ["auto", "dlss", "fsr", "fsr4"];
const FG: [u32; 6] = [0, 2, 3, 4, 5, 6];
const CONTROLS: [&str; 4] = ["", "keyboard", "gamepad", "dualsense"];
const CORNERS: [&str; 4] = ["top-left", "top-right", "bottom-left", "bottom-right"];
const CPU: [&str; 2] = ["logical", "physical"];
const KEYS: &[MenuKey] = if pack::BUNDLED {
    &[MenuKey::Insert, MenuKey::Home]
} else {
    &[MenuKey::F5, MenuKey::Insert, MenuKey::Home]
};

fn panel_key(key: MenuKey) -> MenuKey {
    if pack::BUNDLED && key == MenuKey::F5 { MenuKey::Insert } else { key }
}
const INPUT: [u8; 4] = [25, 50, 75, 100];
const LOOK: [u8; 6] = [25, 50, 75, 100, 150, 200];

fn idx<T: PartialEq>(items: &[T], value: T) -> usize {
    items.iter().position(|i| *i == value).unwrap_or(0)
}

struct App {
    cfg: LauncherConfig,
    file: PathBuf,
    program: PathBuf,
    adapters: Vec<(String, u64)>,
    page: Page,
    tab: Tab,
    env: bool,
    env_key: String,
    env_val: String,
    gfx: Graphics,
    trainer_tab: usize,
    preview: bool,
    restore_fg: u32,
    inventory: Inventory,
    job: Option<Job>,
    failed_job: Option<Component>,
    details: Option<Component>,
    running: Option<Running>,
    message: String,
    error: bool,
    dirty: bool,
    scroll: i32,
}

impl App {
    fn open(file: PathBuf) -> Result<Self> {
        let program = std::env::current_exe()?.parent().context("no program folder")?.to_owned();
        let mut cfg = LauncherConfig::open_for_gui(&file)?;
        if cfg.game_exe.is_empty() {
            let beside = program.join("game_scarlett_master.exe");
            if beside.is_file() && victory_core::ensure_outside_repo(&beside).is_ok() {
                cfg.game_exe = beside.to_string_lossy().into_owned();
            }
        }
        let mut adapters = victory_hle::streamline::enumerate_adapters();
        if let Some(primary) = victory_hle::streamline::adapter_name()
            && let Some(i) = adapters.iter().position(|(name, _)| name == &primary)
        {
            adapters.swap(0, i);
        }
        let gfx = Graphics::new(&cfg);
        let mut app = Self {
            restore_fg: cfg.framegen_mult.clamp(2, 6),
            cfg,
            file,
            program,
            adapters,
            gfx,
            page: Page::Home,
            tab: Tab::Display,
            env: false,
            env_key: String::new(),
            env_val: String::new(),
            trainer_tab: 0,
            preview: false,
            inventory: Inventory::default(),
            job: None,
            failed_job: None,
            details: None,
            running: None,
            message: String::new(),
            error: false,
            dirty: false,
            scroll: 0,
        };
        if app.amd() && app.cfg.framegen_mult > 2 {
            app.cfg.framegen_mult = 2;
        }
        Ok(app)
    }

    fn t<'a>(&self, zh: &'a str, en: &'a str) -> &'a str {
        tr(self.cfg.language, zh, en)
    }

    fn amd(&self) -> bool {
        matches!(self.cfg.framegen_type.as_str(), "fsr" | "fsr4")
    }

    fn gpu(&self) -> &str {
        if !self.cfg.adapter.is_empty() {
            return &self.cfg.adapter;
        }
        self.adapters.first().map_or(self.t("自动", "Auto"), |(name, _)| name.as_str())
    }

    fn stock_preset(&self) -> GfxPreset {
        GfxPreset::parse(&self.cfg.gfx_preset).unwrap_or_default()
    }

    fn training(&self) -> TrainerSettings {
        let mut t = self.cfg.trainer;
        t.menu_key = panel_key(t.menu_key);
        if let Some(game) = &self.running {
            t.enabled = game.trainer;
            if game.trainer {
                session::unpack(&mut t, game.snapshot[4]);
            }
        }
        t
    }

    fn original_menu(&self) -> bool {
        pack::BUNDLED && self.training().enabled
    }

    fn reload_key(&self) -> &'static str {
        if self.original_menu() { "F2" } else { "F6" }
    }

    fn store_training(&mut self, t: TrainerSettings) {
        if let Some(game) = &mut self.running {
            if game.trainer {
                let word = session::pack(t);
                game.link.page().controls.store(word, std::sync::atomic::Ordering::Release);
                game.snapshot[4] = word;
            }
        } else {
            self.cfg.trainer = t;
        }
    }

    fn note(&mut self, text: impl Into<String>) {
        self.message = text.into();
        self.error = false;
    }

    fn fail(&mut self, e: anyhow::Error) {
        self.message = format!("{e:#}");
        self.error = true;
    }

    fn save(&mut self) -> Result<()> {
        self.dirty = true;
        self.cfg.save(&self.file)?;
        self.dirty = false;
        Ok(())
    }

    fn frame_title(&self) -> &'static str {
        self.t("VIctory  ·  夜航启动器", "VIctory  ·  Night Drive")
    }

    fn text(&mut self, field: Edit, text: String) {
        match field {
            Edit::Search => {
                self.gfx.query = text;
                self.gfx.offset = 0;
                self.gfx.detail = None;
            }
            Edit::Key => self.env_key = text,
            Edit::Value => self.env_val = text,
            Edit::Width | Edit::Height => {
                let Ok(n) = text.trim().parse::<u32>() else { return };
                if field == Edit::Width {
                    self.cfg.custom_width = n.clamp(640, 7680);
                } else {
                    self.cfg.custom_height = n.clamp(360, 4320);
                }
                self.dirty = true;
            }
            Edit::Environment => {}
        }
    }
}

pub(crate) fn run(config: Option<PathBuf>) -> Result<()> {
    let file = match config {
        Some(path) => path,
        None => LauncherConfig::default_path()?,
    };
    desktop::run(std::path::absolute(file)?)
}

#[cfg(test)]
#[path = "../tests/unit/launcher.rs"]
mod tests;
