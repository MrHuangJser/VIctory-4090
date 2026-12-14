//! UI commands alter one model. Save launch preferences, never session-only
//! changes; preloading shares the graphics configuration but not the add-ons.

use super::*;
use jobs::Health;
use std::collections::BTreeMap;
use std::os::windows::process::CommandExt;
use windows_sys::Win32::UI::WindowsAndMessaging as wm;

impl App {
    pub(super) fn env(&self) -> BTreeMap<String, String> {
        let home = self.cfg.effective_home_dir().ok();
        let nv = play::streamline_dir(&self.program, home.as_deref());
        let amd = play::fidelityfx_dir(&self.program, home.as_deref());
        self.cfg.build_launch_env(nv.as_deref(), amd.as_deref(), None)
    }

    fn launch(&mut self, hwnd: HWND, skip: bool) -> Result<()> {
        ensure!(self.running.is_none() && self.job.is_none(), "已有任务 / Already running");
        let exe = self.cfg.validate_for_launch()?;
        let home = self.cfg.effective_home_dir()?;
        victory_core::ensure_outside_repo(&exe)?;
        victory_core::ensure_outside_repo(&home.join("logs"))?;
        let _ = graphics::path_for(&self.cfg)?;
        let mut env = self.env();
        if env.contains_key("VICTORY_MFG_UNLOCKER") && self.inventory.mfg != Health::Verified {
            if !desktop::confirm(
                hwnd,
                self.t(
                    "MFG Unlocker 未通过检查。仅本次使用原生帧生成？",
                    "MFG Unlocker is not verified. Use native frame generation for this launch?",
                ),
            ) {
                self.page = Page::Components;
                return Ok(());
            }
            env.remove("VICTORY_MFG_UNLOCKER");
        }
        if self.cfg.mnk
            && let Some(file) = play::ensure_mnk_bindings(&home)
        {
            env.entry("VICTORY_MNK_BINDINGS".into()).or_insert_with(|| file.to_string_lossy().into_owned());
        }
        if skip {
            env.remove("VICTORY_TRAINER");
        }
        let trainer = !skip && self.cfg.trainer.enabled;
        self.save()?;
        let link = session::Link::create(self.cfg.trainer)?;
        let log = play::log_file(&home.join("logs"))?;
        let console = if self.cfg.is_series_s() { "series-s" } else { "series-x" };
        let summary = env.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(" ");
        std::fs::write(&log, format!("# console={console} launcher=gui switches: {summary}\n"))?;
        let mut cmd = jobs::clean_command()?;
        cmd.arg("run")
            .arg(&exe)
            .args(["--console", console, "--execute"])
            .envs(env)
            .env("VICTORY_LIVE_CONFIG", &self.file)
            .env("VICTORY_LOG_FILE", log)
            .env(session::ENV, link.name());
        let title_args = self.cfg.title_args();
        if !title_args.is_empty() {
            cmd.arg("--").args(title_args);
        }
        let process = cmd.creation_flags(0x0000_0010).spawn().context("starting the title")?;
        // SAFETY: both the new child's PID and the launcher's HWND are live.
        unsafe {
            wm::AllowSetForegroundWindow(process.id());
            wm::ShowWindow(hwnd, wm::SW_MINIMIZE);
        }
        self.running = Some(Running { process, trainer, snapshot: link.page().snapshot(), link });
        Ok(())
    }

    pub(super) fn profile(&self) -> usize {
        let cfg = &self.cfg;
        if cfg.is_series_s() || cfg.rt_mode != RtMode::HwRt {
            return 4;
        }
        match (cfg.res_preset.as_str(), cfg.dlss_mode.as_str(), cfg.framegen_mult) {
            ("2560x1440", "off", 0) => 0,
            ("3840x2160", "quality", 0) => 1,
            ("2560x1440", "quality", 2) if !self.amd() => 2,
            ("2560x1440", "quality", 0) => 3,
            _ => 4,
        }
    }

    pub(super) fn selected(&self, field: Field) -> usize {
        use Field::*;
        let c = &self.cfg;
        let t = self.training();
        match field {
            Profile => self.profile(),
            Console => usize::from(c.is_series_s()),
            Adapter => self.adapters.iter().position(|(n, _)| n == &c.adapter).map_or(0, |i| i + 1),
            Resolution => match c.res_preset.as_str() {
                "4k" => 2,
                "1440p" => 1,
                "1080p" => 0,
                other => idx(&RES, other),
            },
            Fps => idx(&CAPS, c.fps_cap),
            Upscale => idx(&DLSS, c.dlss_mode.as_str()),
            Model => idx(&MODELS, c.dlss_preset.as_str()),
            Generator => idx(&BACKENDS, c.framegen_type.as_str()),
            Multiplier => idx(&FG, c.framegen_mult),
            Rt => idx(&[RtMode::Off, RtMode::SwRt, RtMode::HwRt], c.rt_mode),
            Quality => GFX_PRESET_OPTS.iter().position(|(key, _, _)| key == &c.gfx_preset).unwrap_or(0),
            Type => self.gfx.filter,
            Option(i) => gfx_ui::current_choice_index(&SETTINGS[i], &self.gfx.ini),
            Controls => idx(&CONTROLS, c.controls.as_str()),
            Corner => idx(&CORNERS, c.hud.position.as_str()),
            Cpu => idx(&CPU, c.hud.cpu_mode.as_str()),
            Mode => usize::from(c.run_mode == RunMode::Safe),
            Theme => match c.theme {
                super::Theme::System => 0,
                super::Theme::Dark => 1,
                super::Theme::Light => 2,
            },
            Hotkey => idx(KEYS, t.menu_key),
            Movement => idx(&INPUT, t.movement),
            Throttle => idx(&INPUT, t.throttle),
            Look => idx(&LOOK, t.look),
            Gamma => idx(&session::GAMMA, t.scene_gamma),
            Blur => idx(&session::BLUR, t.blur_percent),
        }
    }

    pub(super) fn options(&self, field: Field) -> Vec<String> {
        use Field::*;
        let l = self.cfg.language;
        let values = match field {
            Profile => self.t(
                "原生 1440p|4K 画质优先|1440p 高帧率|1440p 画质优先",
                "Native 1440p|4K Quality|1440p Smooth|1440p Quality",
            ),
            Console => "Series X|Series S",
            Adapter => {
                return std::iter::once(self.t("自动选择", "Automatic").to_owned())
                    .chain(self.adapters.iter().map(|(n, ram)| format!("{n} · {} GB", ram >> 30)))
                    .collect();
            }
            Resolution => self.t(
                "1920 × 1080|2560 × 1440|3840 × 2160|1080p → 1440p|自定义",
                "1920 × 1080|2560 × 1440|3840 × 2160|1080p → 1440p|Custom",
            ),
            Fps => self.t("不限制|30 FPS|60 FPS|120 FPS|144 FPS", "Uncapped|30 FPS|60 FPS|120 FPS|144 FPS"),
            Upscale => self.t(
                "关闭 · 原生|DLAA|DLSS · 质量|DLSS · 平衡|DLSS · 性能|DLSS · 超高性能",
                "Off · Native|DLAA|DLSS · Quality|DLSS · Balanced|DLSS · Performance|DLSS · Ultra Perf.",
            ),
            Model => self.t(
                "驱动默认|自动 · K / M / L|Preset K|Preset J|Preset M|Preset L",
                "Driver default|Auto · K / M / L|Preset K|Preset J|Preset M|Preset L",
            ),
            Generator => {
                self.t("自动|NVIDIA DLSS|AMD FSR 3|FSR 4 · 实验", "Auto|NVIDIA DLSS|AMD FSR 3|FSR 4 · Beta")
            }
            Multiplier => self.t("关闭|2×|3×|4×|5×|6×", "Off|2×|3×|4×|5×|6×"),
            Rt => self.t("关闭|软件|硬件", "Off|Software|Hardware"),
            Quality => self.t("主机默认|性能|高画质|极致", "Stock|Performance|High|Ultra"),
            Type if self.original_menu() => self.t("全部类型|F2 可重载|需重启|反向参数", "All types|F2 live|Restart|Inverted"),
            Type => self.t("全部类型|F6 可重载|需重启|反向参数", "All types|F6 live|Restart|Inverted"),
            Option(i) => {
                let d = &SETTINGS[i];
                let mut choices = gfx_ui::choice_labels(d, l);
                if let Some(pick) = victory_game::settings::preset_value_for(self.stock_preset(), d.key) {
                    choices[0] =
                        format!("{} · {}", tr(l, "随预设", "Use preset"), graphics::local_value(pick, l));
                }
                for (label, ch) in choices.iter_mut().skip(1).zip(d.choices) {
                    if !(d.inverted && ch.text == "0") {
                        *label = graphics::local_value(ch.text, l).into();
                    }
                }
                return choices;
            }
            Controls => {
                self.t("自动检测|键盘与鼠标|仅手柄|DualSense 原生", "Auto|Keyboard & mouse|Gamepad|DualSense")
            }
            Corner => self.t("左上|右上|左下|右下", "Top left|Top right|Bottom left|Bottom right"),
            Cpu => self.t("逻辑核心|物理核心", "Logical cores|Physical cores"),
            Mode => self.t("默认最优|安全兼容", "Optimal|Safe"),
            Theme => self.t("跟随系统|深色|浅色", "System|Dark|Light"),
            Hotkey if pack::BUNDLED => "Insert|Home",
            Hotkey => "F5|Insert|Home",
            Movement | Throttle => "25%|50%|75%|100%",
            Look => "25%|50%|75%|100%|150%|200%",
            Gamma | Blur => {
                let (values, suffix) = if field == Gamma { (&session::GAMMA, "") } else { (&session::BLUR, "%") };
                return values
                    .iter()
                    .map(|v| {
                        v.map_or_else(
                            || self.t("跟随画质方案", "Use profile").to_owned(),
                            |x| format!("{x}{suffix}"),
                        )
                    })
                    .collect();
            }
        };
        values.split('|').map(str::to_owned).collect()
    }

    fn set(&mut self, field: Field, i: usize) -> Result<()> {
        use Field::*;
        ensure!(i < self.options(field).len(), "invalid option");
        let mut t = self.training();
        let cfg = &mut self.cfg;
        match field {
            Profile => {
                cfg.console = "series-x".into();
                cfg.rt_mode = RtMode::HwRt;
                cfg.res_preset = RES[if i == 1 { 2 } else { 1 }].into();
                cfg.dlss_mode = DLSS[if i == 0 { 0 } else { 2 }].into();
                cfg.framegen_mult = if i == 2 { 2 } else { 0 };
                if i == 2 {
                    cfg.framegen_type = "auto".into();
                    self.restore_fg = 2;
                }
            }
            Console => cfg.console = ["series-x", "series-s"][i].into(),
            Adapter => cfg.adapter = if i == 0 { String::new() } else { self.adapters[i - 1].0.clone() },
            Resolution => cfg.res_preset = RES[i].into(),
            Fps => cfg.fps_cap = CAPS[i],
            Upscale => cfg.dlss_mode = DLSS[i].into(),
            Model => cfg.dlss_preset = MODELS[i].into(),
            Generator => {
                let was_amd = matches!(cfg.framegen_type.as_str(), "fsr" | "fsr4");
                if cfg.framegen_mult >= 2 {
                    if !was_amd && i >= 2 {
                        self.restore_fg = cfg.framegen_mult;
                        cfg.framegen_mult = 2;
                    } else if was_amd && i < 2 {
                        cfg.framegen_mult = self.restore_fg;
                    }
                }
                cfg.framegen_type = BACKENDS[i].into();
            }
            Multiplier => {
                ensure!(i <= 1 || !matches!(cfg.framegen_type.as_str(), "fsr" | "fsr4"), "FSR: 2×");
                cfg.framegen_mult = FG[i];
            }
            Rt => cfg.rt_mode = [RtMode::Off, RtMode::SwRt, RtMode::HwRt][i],
            Quality => cfg.gfx_preset = GFX_PRESET_OPTS[i].0.into(),
            Type => {
                self.gfx.filter = i;
                self.gfx.group = None;
                self.gfx.offset = 0;
            }
            Option(idx) => {
                self.gfx.set(idx, i)?;
                if matches!(
                    (SETTINGS[idx].key, i),
                    ("global_illumination_quality", 4)
                        | ("vrs_enabled" | "volumetrics_raymarch_resolution_unclamped", 2)
                ) {
                    self.gfx.detail = Some(idx);
                }
            }
            Controls => cfg.controls = CONTROLS[i].into(),
            Corner => cfg.hud.position = CORNERS[i].into(),
            Cpu => cfg.hud.cpu_mode = CPU[i].into(),
            Mode => cfg.run_mode = [RunMode::Optimal, RunMode::Safe][i],
            Theme => cfg.theme = [super::Theme::System, super::Theme::Dark, super::Theme::Light][i].clone(),
            Hotkey => cfg.trainer.menu_key = KEYS[i],
            Movement | Throttle | Look | Gamma | Blur => {
                match field {
                    Movement => t.movement = INPUT[i],
                    Throttle => t.throttle = INPUT[i],
                    Gamma => t.scene_gamma = session::GAMMA[i],
                    Blur => t.blur_percent = session::BLUR[i],
                    _ => t.look = LOOK[i],
                }
                self.store_training(t);
            }
        }
        Ok(())
    }

    pub(super) fn on(&self, f: Flag) -> bool {
        use Flag::*;
        let c = &self.cfg;
        match f {
            Fullscreen => c.fullscreen,
            Record => c.record_video,
            Movies => c.movie_gate,
            Addon => c.mfg_unlocker,
            ResetLive => c.gfx_live_reset,
            Modified => self.gfx.only,
            Trainer => self.training().enabled,
            Hud => c.hud.enabled,
            Mouse => c.mnk,
            Capture => c.mouse_capture,
            Ime => c.ime_english,
            SkipIntro => c.skip_intro,
            Ultimate => c.ultimate_edition,
            Pack => c.vice_city_pack,
            Fps => c.hud.show_fps,
            Features => c.hud.show_features,
            Size => c.hud.show_resolution,
            Gpu => c.hud.show_gpu,
            Memory => c.hud.show_memory,
            Engine => c.hud.show_engine,
            Cores => c.hud.show_cpu_cores,
            Quiet => self.training().quiet_pad,
            FreeLook => self.training().free_look,
        }
    }

    fn flip(&mut self, f: Flag) -> Result<()> {
        use Flag::*;
        let v = !self.on(f);
        let c = &mut self.cfg;
        match f {
            Fullscreen => c.fullscreen = v,
            Record => c.record_video = v,
            Movies => c.movie_gate = v,
            Addon => {
                ensure!(self.running.is_none() && self.job.is_none(), "component in use");
                ensure!(!v || self.inventory.mfg == Health::Verified, "MFG Unlocker not verified");
                c.mfg_unlocker = v;
            }
            ResetLive => c.gfx_live_reset = v,
            Modified => {
                self.gfx.only = v;
                self.gfx.offset = 0;
                self.gfx.group = None;
            }
            Trainer => {
                ensure!(self.running.is_none(), "session active");
                c.trainer.enabled = v;
            }
            Hud => c.hud.enabled = v,
            Mouse => c.mnk = v,
            Capture => c.mouse_capture = v,
            Ime => c.ime_english = v,
            SkipIntro => c.skip_intro = v,
            Ultimate => c.ultimate_edition = v,
            Pack => c.vice_city_pack = v,
            Fps => c.hud.show_fps = v,
            Features => c.hud.show_features = v,
            Size => c.hud.show_resolution = v,
            Gpu => c.hud.show_gpu = v,
            Memory => c.hud.show_memory = v,
            Engine => c.hud.show_engine = v,
            Cores => c.hud.show_cpu_cores = v,
            Quiet | FreeLook => {
                let mut t = self.training();
                if f == Quiet {
                    t.quiet_pad = v;
                } else {
                    t.free_look = v;
                }
                self.store_training(t);
            }
        }
        Ok(())
    }

    fn manage_env(&mut self, act: Action) -> Result<()> {
        let list = &mut self.cfg.custom_env;
        match act {
            Action::ClearEnv => {
                self.env_key.clear();
                self.env_val.clear();
            }
            Action::AddEnv => {
                let key = self.env_key.trim().to_ascii_uppercase();
                ensure!(
                    key.starts_with("VICTORY_")
                        && key.len() > 8
                        && !reserved_override(&key)
                        && key.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_'),
                    "请输入非保留 VICTORY_ 变量名 / Expected a non-reserved VICTORY_ key"
                );
                let item = EnvOverride { key: key.clone(), value: self.env_val.trim().to_owned(), enabled: true };
                list.retain(|e| !key.eq_ignore_ascii_case(e.key.trim()));
                list.push(item);
                self.env_key.clear();
                self.env_val.clear();
            }
            Action::DeleteEnv(i) => {
                if i < list.len() {
                    list.remove(i);
                }
            }
            Action::ToggleEnv(i) => {
                if let Some(item) = list.get_mut(i) {
                    item.enabled = !item.enabled;
                }
            }
            Action::EditEnv(i) => {
                if let Some(item) = list.get(i) {
                    self.env_key.clone_from(&item.key);
                    self.env_val.clone_from(&item.value);
                }
            }
            _ => {}
        }
        if !matches!(act, Action::ClearEnv | Action::EditEnv(_))
            && graphics::path_for(&self.cfg).ok() != self.gfx.path
        {
            self.gfx = Graphics::new(&self.cfg);
        }
        Ok(())
    }

    pub(super) fn migrate(&mut self, hwnd: HWND) -> Result<()> {
        if let Some(old) = self.cfg.legacy_runtime.take() {
            let question = if pack::ON_DEMAND {
                self.t(
                    "旧配置已备份。是否启用内置原版修改器？\n沿用本机旧书签和选项。缺少的 VISE 版本数据首次使用时从 GitHub 获取并校验。仅限离线单机。",
                    "Profile backed up. Enable the original built-in trainer?\nLocal settings and bookmarks carry over. Missing VISE profiles are fetched from GitHub and verified on first use. Offline single-player only.",
                )
            } else if pack::BUNDLED {
                self.t(
                    "旧配置已备份。是否启用内置原版修改器？\n首次运行会沿用本机旧菜单的书签和已开选项，不加载外部脚本。仅限离线单机。",
                    "Old profile backed up. Enable the built-in original trainer?\nFirst use carries over local bookmarks and enabled options, never external scripts. Offline single-player only.",
                )
            } else {
                self.t(
                    "旧配置已备份。这是未打包原菜单的开发构建。仅启用输入与画面辅助？",
                    "Profile backed up. This source build has no bundled menu. Enable host controls only?",
                )
            };
            self.cfg.trainer.enabled = old.enabled && desktop::confirm(hwnd, question);
            self.save()?;
        }
        Ok(())
    }

    pub(super) fn perform(&mut self, hwnd: HWND, action: Action, anchor: (i32, i32)) -> Result<()> {
        let mut action = action;
        let l = self.cfg.language;
        let ask = |zh, en| desktop::confirm(hwnd, tr(l, zh, en));
        let choose =
            |labels: Vec<String>, selected: Option<usize>| desktop::menu(hwnd, &labels, selected, anchor);
        match action {
            Action::Choose(field) => {
                let Some(n) = choose(self.options(field), Some(self.selected(field))) else { return Ok(()) };
                action = Action::Set(field, n);
            }
            Action::LaunchOptions => {
                if choose(vec![self.t("仅本次不启用修改器", "Skip trainer this time").into()], None).is_none()
                {
                    return Ok(());
                }
                action = Action::SkipTrainer;
            }
            Action::Preload => {
                let entries = preload_menu_items(l);
                let Some(n) = choose(entries.iter().map(|(_, t)| t.to_string()).collect(), None) else {
                    return Ok(());
                };
                let Some(scope) = preload_scope_from_menu_id(entries[n].0 as i32) else { return Ok(()) };
                action = Action::PreloadScope(scope);
            }
            Action::Batch => {
                let mut choices = self.options(Field::Quality);
                choices[0] = self.t("清除覆盖", "Clear overrides").into();
                let Some(n) = choose(choices, None) else { return Ok(()) };
                action = Action::Apply(GfxPreset::parse(GFX_PRESET_OPTS[n].0).unwrap_or_default());
            }
            _ => {}
        }

        let before = self.cfg.clone();
        self.note("");
        match action {
            Action::Page(page) => {
                self.page = page;
                self.preview = false;
                self.scroll = 0;
                if page == Page::Components && self.job.is_none() {
                    self.begin(Component::Scan, None)?;
                }
            }
            Action::Tab(tab) => {
                self.page = Page::Graphics;
                self.tab = tab;
                self.scroll = 0;
            }
            Action::TrainerTab(tab) => {
                self.trainer_tab = tab;
                self.scroll = 0;
            }
            Action::Language => self.cfg.language = l.toggle(),
            Action::Config(env) => {
                self.page = Page::Graphics;
                self.tab = Tab::Config;
                self.env = env;
                self.scroll = 0;
            }
            Action::Set(field, i) => self.set(field, i)?,
            Action::Flip(f) => {
                if f == Flag::ResetLive
                    && !self.cfg.gfx_live_reset
                    && !ask(
                        "实验性画质重建可能引起卡顿。允许重建资源？",
                        "Experimental graphics rebuilds may stall. Enable?",
                    )
                {
                    return Ok(());
                }
                self.flip(f)?;
            }
            Action::Exe => {
                let Some(p) = desktop::file(hwnd, false, l) else { return Ok(()) };
                victory_core::ensure_outside_repo(&p)?;
                self.cfg.game_exe = p.to_string_lossy().into_owned();
                self.gfx = Graphics::new(&self.cfg);
            }
            Action::Folder(folder) => {
                ensure!(self.running.is_none() && self.job.is_none(), "任务正在运行 / Busy");
                let Some(p) = desktop::folder(hwnd, l) else { return Ok(()) };
                victory_core::ensure_outside_repo(&p)?;
                let path = p.to_string_lossy().into_owned();
                let mut next = self.cfg.clone();
                match folder {
                    Folder::Home => next.home_dir = path,
                    Folder::Cache => next.cache_dir = path,
                    Folder::Data => next.data_dir = path,
                }
                ensure!(
                    !victory_core::policy::is_within(&next.effective_data_dir()?, &next.effective_cache_dir()?)?,
                    "存档不可位于缓存目录内 / Keep saves outside cache"
                );
                self.cfg = next;
                self.gfx = Graphics::new(&self.cfg);
                self.inventory = Inventory::default();
                self.begin(Component::Scan, None)?;
            }
            Action::OpenFolder => {
                let p = self.cfg.effective_home_dir()?;
                victory_core::ensure_outside_repo(&p)?;
                std::fs::create_dir_all(&p)?;
                std::process::Command::new("explorer.exe").arg(p).spawn()?;
            }
            Action::Reset => {
                ensure!(self.running.is_none() && self.job.is_none(), "任务正在运行 / Busy");
                if ask(
                    "重置启动器偏好？保留游戏、存档和缓存路径以及 settings.ini。",
                    "Reset preferences? Paths and settings.ini are preserved.",
                ) {
                    let c = &self.cfg;
                    self.cfg = LauncherConfig {
                        language: l,
                        game_exe: c.game_exe.clone(),
                        home_dir: c.home_dir.clone(),
                        data_dir: c.data_dir.clone(),
                        cache_dir: c.cache_dir.clone(),
                        ..Default::default()
                    };
                    self.gfx = Graphics::new(&self.cfg);
                    self.restore_fg = 2;
                }
            }
            Action::Launch | Action::SkipTrainer => {
                if !Path::new(&self.cfg.game_exe).is_file() {
                    return self.perform(hwnd, Action::Exe, anchor);
                }
                self.launch(hwnd, action == Action::SkipTrainer)?;
            }
            Action::Foreground => {
                if let Some(game) = &self.running {
                    desktop::foreground(game.process.id())?;
                }
            }
            Action::Scan => self.begin(Component::Scan, None)?,
            Action::ClearCache => {
                if ask(
                    "清空着色器与管线缓存？下次将重新编译。",
                    "Clear shaders and pipelines? They will be rebuilt next time.",
                ) {
                    self.begin(Component::Clear, None)?;
                }
            }
            Action::Fetch(c) => {
                let question = if c == Component::Mfg {
                    format!("dashdogy/MFG-Unlocker · v{} · ~5 MB\n\n{}", jobs::mfg_version(), self.t(
                        "下载第三方组件并检查压缩包和 DLL 的 SHA-256？\n完成后保持关闭。安装并不保证支持更高倍率。",
                        "Download this third-party add-on and verify both SHA-256 hashes?\nIt stays off after installation. Higher multipliers are not guaranteed."))
                } else {
                    format!("{} · {}?", self.t("获取 / 修复", "Get / repair"), c.name(l))
                };
                if desktop::confirm(hwnd, &question) {
                    if c == Component::Mfg {
                        self.cfg.mfg_unlocker = false;
                    }
                    self.begin(c, None)?;
                }
            }
            Action::Details(c) => self.details = (self.details != Some(c)).then_some(c),
            Action::Cancel => {
                if let Some(job) = &self.job
                    && job.cancellable()
                {
                    job.cancel();
                }
            }
            Action::PreloadScope(scope) => {
                self.save()?;
                self.begin(Component::Preload, Some(scope))?;
            }
            Action::Group(group) => {
                self.page = Page::Graphics;
                self.tab = Tab::Quality;
                self.gfx.reset_view(group);
                self.scroll = 0;
            }
            Action::Explain(i) => {
                self.gfx.detail = (self.gfx.detail != Some(i)).then_some(i);
            }
            Action::Next(forward) => {
                self.gfx.offset =
                    if forward { self.gfx.offset.saturating_add(10) } else { self.gfx.offset.saturating_sub(10) };
                self.gfx.detail = None;
            }
            Action::ClearSearch => {
                self.gfx.query.clear();
                self.gfx.offset = 0;
                self.gfx.detail = None;
            }
            Action::Apply(preset) => {
                let ids = self.gfx.matches();
                let mut next = self.gfx.ini.clone();
                let count = gfx_ui::apply_preset_to_indices(&mut next, &ids, preset);
                let q = format!(
                    "{} / {} · {} · {}?",
                    count,
                    ids.len(),
                    preset.as_str(),
                    self.t("对筛选结果批量设置", "Batch edit all filtered pages")
                );
                if count != 0 && desktop::confirm(hwnd, &q) {
                    self.gfx.commit(next)?;
                }
            }
            Action::Undo => {
                if let Some(preset) = self.gfx.undo()? {
                    self.cfg.gfx_preset = preset;
                }
            }
            Action::ResetOne(i) => self.gfx.set(i, 0)?,
            Action::Reload => {
                self.gfx = Graphics::new(&self.cfg);
                if let Some(e) = &self.gfx.error {
                    anyhow::bail!("{e}");
                }
                self.note(self.t("已重新读取 settings.ini", "Reloaded settings.ini"));
            }
            Action::OpenIni => {
                self.gfx.write(self.gfx.ini.clone())?;
                let path = self.gfx.path.as_ref().context("settings.ini unavailable")?;
                std::process::Command::new("notepad.exe").arg(path).spawn()?;
                self.note(self.t("外部编辑完成后请重新读取", "Reload after external edits"));
            }
            Action::Import => {
                if let Some(path) = desktop::file(hwnd, true, l) {
                    let (next, n, skipped, unknown) = self.gfx.import(&path)?;
                    let message = if l.is_en() {
                        format!("Apply {n} values? {skipped} managed keys skipped, {unknown} unknown or invalid.")
                    } else {
                        format!("导入 {n} 项？跳过启动器参数 {skipped}，无效或未知 {unknown}。")
                    };
                    ensure!(n > 0, "{message}");
                    if desktop::confirm(hwnd, &message) {
                        self.gfx.commit(next)?;
                    }
                }
            }
            Action::Write | Action::ResetAll => {
                let reset = action == Action::ResetAll;
                let p = if reset { GfxPreset::Default } else { self.stock_preset() };
                let msg = format!(
                    "{} · {}?",
                    p.as_str(),
                    self.t(
                        "替换全部 88 项的手动设置，未定义的项将恢复默认",
                        "Replace all 88 overrides, resetting unspecified entries"
                    )
                );
                if desktop::confirm(hwnd, &msg) {
                    let mut next = self.gfx.ini.clone();
                    next.apply_preset(p);
                    self.gfx.commit_with_preset(next, reset.then(|| self.cfg.gfx_preset.clone()))?;
                    if reset {
                        self.cfg.gfx_preset.clear();
                    }
                }
            }
            Action::AddEnv
            | Action::EditEnv(_)
            | Action::DeleteEnv(_)
            | Action::ToggleEnv(_)
            | Action::ClearEnv => self.manage_env(action)?,
            Action::Preview | Action::HudPreview => {
                self.preview = true;
                self.scroll = 0;
            }
            Action::ClosePreview => {
                self.preview = false;
                self.scroll = 0;
            }
            Action::ResetSession => {
                ensure!(self.running.as_ref().is_some_and(|r| r.trainer), "No live trainer");
                self.store_training(self.cfg.trainer);
            }
            Action::Batch | Action::LaunchOptions | Action::Choose(_) | Action::Preload => unreachable!(),
        }
        if before != self.cfg || self.dirty {
            self.save()?;
        }
        Ok(())
    }
}
