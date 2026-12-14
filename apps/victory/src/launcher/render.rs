//! Compose pages from the same preferences used for headless launch. There
//! is no second settings store or demo adapter list. The skyline is generated
//! by our renderer; the HUD preview comes from the actual HUD implementation.

use super::*;
use jobs::Health;
use layout::{Align, Art, Face, Ink, Layout, Rect, Style};

impl App {
    pub(super) fn screen(&self, width: i32, height: i32) -> Layout {
        let t = |z, e| self.t(z, e);
        let mut v = Layout::new(width, height, self.scroll);
        let rail = v.rail();
        v.fill(Rect(0, 0, width, height), Ink::Page, 0);
        v.fill(Rect(0, 0, rail, height), Ink::Rail, 0);
        v.fill(Rect(rail - 1, 0, 1, height), Ink::Line, 0);
        v.bg = Ink::Rail;
        v.art.push(Art::Logo(Rect(if rail > 160 { 24 } else { 14 }, 28, 31, 26)));
        if rail > 90 {
            v.label(Rect(if rail > 160 { 64 } else { 48 }, 17, rail - 50, 46), "VICTORY", Face::Brand, Ink::Text);
        }
        let items = [
            (Page::Home, '\u{e80f}', t("启动台", "Home")),
            (Page::Graphics, '\u{e7f4}', t("图形设置", "Graphics")),
            (Page::Trainer, '\u{e7fc}', t("修改器", "Trainer")),
            (Page::Input, '\u{e765}', t("输入与 HUD", "Input & HUD")),
            (Page::Components, '\u{e896}', t("组件与缓存", "Components")),
        ];
        let step = if height >= 505 { 50 } else { 41 };
        let pad = if rail > 161 { 14 } else { 8 };
        for (n, (page, icon, name)) in items.into_iter().enumerate() {
            v.button(
                Rect(pad, 83 + n as i32 * step, rail - pad * 2, step - 5),
                name,
                Action::Page(page),
                Style::Nav(icon, page == self.page),
                true,
            );
        }
        let bottom = v.bottom();
        v.line(pad, bottom - 108, rail - 2 * pad);
        v.button(
            Rect(pad, bottom - 99, rail - pad * 2, 42),
            t("设置", "Settings"),
            Action::Page(Page::Settings),
            Style::Nav('\u{e713}', self.page == Page::Settings),
            true,
        );
        v.button(
            Rect(pad, bottom - 53, rail - pad * 2, 42),
            t("简体中文", "English"),
            Action::Language,
            Style::Nav('\u{e774}', false),
            true,
        );
        v.body();

        match self.page {
            Page::Home => self.home(&mut v),
            Page::Graphics => self.graphics(&mut v),
            Page::Components => self.components(&mut v),
            Page::Settings => self.settings(&mut v),
            Page::Input => self.input(&mut v),
            Page::Trainer => self.trainer(&mut v),
        }
        v.footer();
        self.footer(&mut v);
        v
    }

    fn adapter_text(&self) -> String {
        self.gpu().trim_start_matches("NVIDIA GeForce ").trim_start_matches("NVIDIA ").to_owned()
    }

    fn scaling(&self) -> String {
        let (mode, auto) = self.cfg.effective_dlss_mode();
        let name = if mode == "off" {
            if self.cfg.is_series_s() || self.cfg.res_preset == "1080to1440" {
                self.t("游戏内缩放", "Game scaling").into()
            } else {
                self.t("原生", "Native").into()
            }
        } else {
            self.options(Field::Upscale)[idx(&DLSS, mode.as_str())].clone()
        };
        if auto || mode != self.cfg.dlss_mode { format!("{} · {name}", self.t("联动", "Auto")) } else { name }
    }

    pub(super) fn hardware_cap(&self) -> Option<u32> {
        if self.amd() {
            return Some(2);
        }
        if self.cfg.mfg_unlocker && self.inventory.mfg == Health::Verified {
            return None;
        }
        victory_hle::streamline::rtx_generation(self.gpu()).and_then(|(series, _)| match series {
            40 => Some(2),
            50 => Some(6),
            _ => None,
        })
    }

    fn fg_summary(&self) -> String {
        let n = self.cfg.framegen_mult;
        if n < 2 {
            return self.t("帧生成关", "FG off").into();
        }
        if self.amd() {
            return format!("{} · 2×", self.options(Field::Generator)[self.selected(Field::Generator)]);
        }
        let kind = if n > 2 { "MFG" } else { "FG" };
        if let Some(max) = self.hardware_cap()
            && n > max
        {
            return format!("{} {n}× · {} {max}×", self.t("请求", "Request"), self.t("原生上限", "Native cap"));
        }
        format!("{kind} {n}× · {}", self.t("请求", "requested"))
    }

    fn hero(&self, v: &mut Layout, title: &str, desc: &str, selector: bool) {
        let x = v.x;
        let y = v.y;
        v.art.push(Art::Skyline(Rect(v.rail(), y, v.width - v.rail(), 96)));
        v.label(Rect(x, y + 13, v.w - 180, 39), title, Face::Header, Ink::White);
        v.label(Rect(x, y + 54, v.w - 160, 26), desc, Face::Body, Ink::SkyText);
        if selector {
            v.button(
                Rect(v.right() - 158, y + 31, 158, 35),
                self.adapter_text(),
                Action::Choose(Field::Adapter),
                Style::Select,
                self.running.is_none(),
            );
        }
        v.y += 96;
    }

    fn home(&self, v: &mut Layout) {
        let t = |z, e| self.t(z, e);
        let (w, h, ..) = self.cfg.compute_resolutions();
        let console = if self.cfg.is_series_s() { "Series S" } else { "Series X" };
        let y = v.y;
        v.art.push(Art::Skyline(Rect(v.rail(), y, v.width - v.rail(), 172)));
        v.label(Rect(v.x, y + 26, 220, 24), t("//  画质方案", "//  GRAPHICS PRESET"), Face::Em, Ink::Mint);
        let preset = self
            .options(Field::Profile)
            .get(self.profile())
            .cloned()
            .unwrap_or_else(|| t("自定义", "Custom").into());
        v.button(Rect(v.x - 4, y + 53, 330, 59), preset, Action::Choose(Field::Profile), Style::Profile, true);
        v.label(
            Rect(v.x, y + 115, v.w - 125, 27),
            format!("{}    /    {console}    /    {w} × {h}", self.adapter_text()),
            Face::Body,
            Ink::SkyText,
        );
        v.y += 189;
        v.link(t("全部图形设置  ›", "All graphics  ›"), Action::Tab(Tab::Display), 140);
        v.section(t("快速设置", "Quick settings"));
        self.resolution(v);
        self.upscale(v);
        self.quick_fg(v);
        v.choice(self, Field::Rt, t("光线追踪", "Ray tracing"), "", true);
        v.y += 15;
        let on = self.training().enabled;
        v.bg = if on { Ink::Soft } else { Ink::Well };
        v.fill(Rect(v.x, v.y, v.w, 62), v.bg, 11);
        let name = if on {
            format!(
                "{}   ›      {:?}   /   LB + ↑",
                t("内置修改器", "Built-in trainer"),
                if pack::BUNDLED { MenuKey::F5 } else { self.cfg.trainer.menu_key }
            )
        } else {
            t("内置修改器   ›", "Built-in trainer   ›").to_owned()
        };
        v.button(Rect(v.x + 9, v.y + 11, 328, 40), name, Action::Page(Page::Trainer), Style::Row(on), true);
        v.text(
            Rect(v.right() - 228, v.y + 12, 150, 38),
            self.training_status(),
            Face::Small,
            Ink::Muted,
            Align::End,
        );
        v.switch(
            Rect(v.right() - 64, v.y + 14, 46, 34),
            self,
            Flag::Trainer,
            t("启用修改器", "Enable trainer"),
            self.running.is_none(),
        );
        v.bg = Ink::Page;
        v.y += 69;
        if !Path::new(&self.cfg.game_exe).is_file() {
            v.explain(
                t(
                    "首次使用：右下角选择游戏程序。存档和缓存使用独立默认位置。",
                    "Choose the game below. Saves and caches have separate defaults.",
                ),
                false,
            );
        }
        let summary = match self.inventory.nvidia {
            Health::Unknown => t("检查中", "Checking"),
            Health::Verified => t("已就绪", "Ready"),
            Health::Bad => t("需修复", "Repair"),
            Health::Missing => t("未安装", "Missing"),
        };
        let hint = format!(
            "DLSS  {summary}    /    MFG Unlocker  {}    /    {}  {:.0} MiB",
            self.addon_status(),
            t("缓存", "Cache"),
            self.inventory.cache as f64 / 1048576.0
        );
        v.y += 13;
        v.line(v.x, v.y, v.w);
        v.y += 12;
        v.link(t("管理组件   ›", "Components   ›"), Action::Page(Page::Components), 135);
        v.label(Rect(v.x, v.y, v.w - 142, 36), hint, Face::Small, Ink::Muted);
        v.y += 38;
    }

    fn footer(&self, v: &mut Layout) {
        let t = |z, e| self.t(z, e);
        let y = v.y;
        let w = v.width;
        let busy = self.job.is_some();
        let start = self.running.is_none() && !busy;
        let target = Path::new(&self.cfg.game_exe).is_file();
        let mut warn = self.error || self.dirty;
        let status = if let Some(job) = &self.job {
            job.text(self.cfg.language)
        } else if self.dirty {
            format!("{}  {}", t("未保存", "Not saved"), self.message)
        } else if !self.message.is_empty() {
            self.message.clone()
        } else if let Some(game) = &self.running {
            let n = game.snapshot[2];
            if n > 0 {
                format!("{} · DLSS {} {n}×", t("运行中", "Running"), t("最近呈现", "last present"))
            } else {
                t("运行中 · 尚无 DLSS 呈现样本", "Running · no DLSS sample").into()
            }
        } else if !target {
            t("请选择游戏程序", "Choose the game executable").into()
        } else {
            warn = false;
            format!(
                "{}    /    {}    /    {}",
                t("启动就绪", "Ready"),
                self.fg_summary(),
                self.cfg.rt_mode.as_str().to_uppercase()
            )
        };
        v.fill(Rect(0, y, w, 72), Ink::Bar, 0);
        v.line(0, y, w);
        v.fill(Rect(25, y + 32, 9, 9), if warn { Ink::Warning } else { Ink::Accent }, 5);
        v.label(Rect(47, y + 8, w - 399, 55), status, Face::Small, if warn { Ink::Warning } else { Ink::Text });
        if self.running.is_some() {
            v.button(
                Rect(w - 193, y + 13, 170, 46),
                t("返回游戏", "Return to game"),
                Action::Foreground,
                Style::Play,
                true,
            );
            return;
        }
        if self.job.as_ref().is_some_and(Job::cancellable) {
            v.button(
                Rect(w - 340, y + 16, 134, 40),
                t("取消下载", "Cancel"),
                Action::Cancel,
                Style::Button,
                true,
            );
        } else {
            v.button(
                Rect(w - 350, y + 16, 149, 40),
                t("预热着色器  ▾", "Preload shaders  ▾"),
                Action::Preload,
                Style::Link,
                start && target,
            );
        }
        let split = self.cfg.trainer.enabled && target;
        let caption = if target { t("启动游戏", "Play") } else { t("选择游戏", "Select game") };
        v.button(
            Rect(w - 193, y + 13, if split { 130 } else { 170 }, 46),
            caption,
            Action::Launch,
            Style::Play,
            start,
        );
        if split {
            v.button(Rect(w - 60, y + 13, 37, 46), "▾", Action::LaunchOptions, Style::Primary, start);
        }
    }

    fn resolution(&self, v: &mut Layout) {
        let title = self.t("输出分辨率", "Resolution");
        if self.cfg.is_series_s() {
            let r = v.row(title, "", 226);
            v.text(r, "1920 × 1080  ·  Series S", Face::Em, Ink::Muted, Align::End);
            return;
        }
        v.choice(self, Field::Resolution, title, "", true);
        if self.cfg.res_preset == "custom" {
            let r = v.row(self.t("自定义尺寸", "Custom dimensions"), "640–7680  ×  360–4320", 226);
            v.edit(Rect(r.0, r.1 + 5, 95, 24), self.cfg.custom_width.to_string(), Edit::Width);
            v.text(Rect(r.0 + 96, r.1, 34, 34), "×", Face::Body, Ink::Muted, Align::Centre);
            v.edit(Rect(r.0 + 131, r.1 + 5, 95, 24), self.cfg.custom_height.to_string(), Edit::Height);
        }
    }
    fn upscale(&self, v: &mut Layout) {
        let (mode, linked) = self.cfg.effective_dlss_mode();
        let extra = if linked || mode != self.cfg.dlss_mode { self.scaling() } else { String::new() };
        v.choice(self, Field::Upscale, self.t("超分辨率", "Upscaling"), &extra, true);
    }
    fn quick_fg(&self, v: &mut Layout) {
        let r = v.row("", "", 328);
        let label = if self.cfg.framegen_mult >= 2 {
            format!("{}   ·   {}    ›", self.t("帧生成", "Frame gen"), self.fg_summary())
        } else {
            self.t("帧生成  MFG    ›", "Frame generation  MFG    ›").into()
        };
        v.button(Rect(v.x, r.1, v.w - 340, r.3), label, Action::Tab(Tab::Frames), Style::Row(false), true);
        v.segments(r, self, Field::Multiplier);
    }
    fn graphics(&self, v: &mut Layout) {
        let t = |z, e| self.t(z, e);
        if self.tab == Tab::Quality && v.bottom() >= 680 {
            // Only scroll results when the full category rail fits.
            v.y = 0;
        }
        let (w, h, ..) = self.cfg.compute_resolutions();
        self.hero(
            v,
            t("图形设置", "Graphics"),
            &format!(
                "{}   /   {w} × {h}   /   {}",
                if self.cfg.is_series_s() { "Series S" } else { "Series X" },
                self.scaling()
            ),
            true,
        );
        let labels = [
            (Tab::Display, t("显示输出", "Display")),
            (Tab::Scaling, t("超分与光追", "Scaling & RT")),
            (Tab::Frames, t("帧生成 · MFG", "FG & MFG")),
            (Tab::Quality, t("高级画质  88", "Advanced  88")),
            (Tab::Config, t("运行与配置", "Config")),
        ];
        let step = (v.w / 5).min(136);
        for (n, (tab, title)) in labels.into_iter().enumerate() {
            v.button(
                Rect(v.x + n as i32 * step, v.y, step - 6, 46),
                title,
                Action::Tab(tab),
                Style::Tab(self.tab == tab),
                true,
            );
        }
        v.line(v.rail(), v.y + 46, v.width - v.rail());
        v.y += 52;
        match self.tab {
            Tab::Display | Tab::Scaling => self.display(v),
            Tab::Frames => self.frames(v),
            Tab::Quality => self.quality(v),
            Tab::Config => self.config(v),
        }
    }

    fn display(&self, v: &mut Layout) {
        let t = |z, e| self.t(z, e);
        let (w, h, rw, rh, ratio) = self.cfg.compute_resolutions();
        let output = self.tab == Tab::Display;
        if output {
            v.text(
                Rect(v.right() - 178, v.y, 178, 39),
                t("输出变更需重启", "Restart for output"),
                Face::Small,
                Ink::Muted,
                Align::End,
            );
            v.section(t("显示与帧率", "Display & frame rate"));
        } else {
            v.link(t("管理组件  ›", "Components  ›"), Action::Page(Page::Components), 140);
            v.section(t("超分辨率与抗锯齿", "Upscaling & anti-aliasing"));
        }
        let x = v.x;
        let y = v.y;
        v.fill(Rect(x, y, v.w, 80), Ink::Well, 10);
        v.fill(Rect(x + 1, y + 14, 4, 52), Ink::Accent, 2);
        v.label(Rect(x + 20, y + 9, 181, 22), t("预计内部渲染", "Estimated render"), Face::Small, Ink::Muted);
        v.label(Rect(x + 20, y + 31, 164, 35), format!("{rw} × {rh}"), Face::Number, Ink::Text);
        v.label(Rect(x + 186, y + 28, 94, 25), format!("{:.1}%  →", ratio * 100.0), Face::Small, Ink::Accent);
        v.label(Rect(x + 290, y + 9, 182, 22), t("输出尺寸", "Output"), Face::Small, Ink::Muted);
        v.label(Rect(x + 290, y + 31, 190, 35), format!("{w} × {h}"), Face::Number, Ink::Text);
        v.text(Rect(v.right() - 218, y + 24, 195, 31), self.scaling(), Face::Em, Ink::Text, Align::End);
        v.y += 88;
        if output {
            v.choice(self, Field::Console, t("主机模式", "Console profile"), "", true);
            self.resolution(v);
            v.toggle(self, Flag::Fullscreen, t("无边框全屏", "Borderless fullscreen"), "", true);
            v.choice(
                self,
                Field::Fps,
                t("基础帧率上限", "Base frame cap"),
                t("不含生成帧", "Before generated frames"),
                true,
            );
            v.toggle(self, Flag::Record, t("录制视频", "Record video"), "NVENC · HEVC · 60 FPS · CQ 20", true);
            v.toggle(self, Flag::Hud, t("性能 HUD", "Performance HUD"), "F3", true);
        } else {
            self.upscale(v);
            v.choice(
                self,
                Field::Model,
                t("DLSS 模型", "DLSS model"),
                "",
                self.cfg.effective_dlss_mode().0 != "off",
            );
            let r = v.row(t("帧生成", "Frame generation"), "", 230);
            v.button(r, format!("{}   ›", self.fg_summary()), Action::Tab(Tab::Frames), Style::Link, true);
            v.y += 9;
            v.link(t("光追高级项  ›", "RT quality  ›"), Action::Group(Some(Category::RayTracing)), 146);
            v.section(t("光线追踪与光照", "Ray tracing & lighting"));
            let rt = match self.cfg.rt_mode {
                RtMode::HwRt => t("硬件 DXR 1.1", "Hardware DXR 1.1"),
                RtMode::SwRt => t("软件 BVH", "Software BVH"),
                RtMode::Off => t("环境光估算 · 0.8 / 1.5", "Ambient fallback · 0.8 / 1.5"),
            };
            v.choice(self, Field::Rt, t("光追模式", "Ray tracing"), rt, true);
            let r = v.row(t("反射与全局光照", "Reflections & GI"), "", 172);
            v.button(
                r,
                t("光照高级项   ›", "Lighting quality   ›"),
                Action::Group(Some(Category::LightingGi)),
                Style::Link,
                true,
            );
        }
    }

    fn frames(&self, v: &mut Layout) {
        let t = |z, e| self.t(z, e);
        let n = self.cfg.framegen_mult;
        v.choice(
            self,
            Field::Generator,
            t("帧生成后端", "Frame generator"),
            t("自动选择后端，使用固定倍率", "Auto selects the backend, not a dynamic multiplier"),
            true,
        );
        let cap = self.hardware_cap();
        let y = v.y + 13;
        v.fill(Rect(v.x, y, v.w, 183), Ink::Well, 12);
        v.bg = Ink::Well;
        v.label(
            Rect(v.x + 17, y + 9, 380, 29),
            t("请求倍率  ·  3× 起为多帧生成", "Requested multiplier  ·  3× and up is MFG"),
            Face::Em,
            Ink::Text,
        );
        let limit = cap.map_or(t("上限待确认", "Limit unknown").into(), |m| {
            format!("{} {m}×", t("原生上限参考", "Native limit"))
        });
        v.text(Rect(v.right() - 212, y + 9, 193, 29), limit, Face::Small, Ink::Muted, Align::End);
        let stride = (v.w - 24) / 6;
        for (i, factor) in FG.iter().enumerate() {
            let role = match factor {
                0 => t("不插帧", "Native"),
                2 => "FG",
                _ => "MFG",
            };
            v.button(
                Rect(v.x + 16 + i as i32 * stride, y + 45, stride - 8, 68),
                self.options(Field::Multiplier)[i].clone(),
                Action::Set(Field::Multiplier, i),
                Style::Factor(n == *factor, role),
                !self.amd() || *factor <= 2,
            );
        }
        let summary = if n < 2 {
            t("仅渲染帧", "Rendered frames only").into()
        } else if self.cfg.language.is_en() {
            format!("1 rendered + {} generated", n - 1)
        } else {
            format!("1 帧渲染 + {} 帧生成", n - 1)
        };
        v.label(
            Rect(v.x + 17, y + 123, 308, 18),
            t("目标帧组成", "Requested frame sequence"),
            Face::Small,
            Ink::Muted,
        );
        v.label(Rect(v.x + 17, y + 143, 308, 26), summary, Face::Em, Ink::Text);
        for i in 0..n.clamp(1, 6) {
            let left = v.right() - 17 - (n.clamp(1, 6) - i) as i32 * 50;
            let r = Rect(left, y + 128, 44, 39);
            v.fill(r, if i == 0 { Ink::Soft } else { Ink::Page }, 7);
            v.text(
                r,
                if i == 0 { "R".into() } else { format!("G{i}") },
                Face::Em,
                if i == 0 { Ink::Accent } else { Ink::Info },
                Align::Centre,
            );
        }
        v.bg = Ink::Page;
        v.y = y + 185;
        let warn = cap.is_some_and(|m| n > m);
        let msg = if self.amd() {
            t(
                "FSR 3 / 实验性 FSR 4 仅支持 2×。切回 NVIDIA 可恢复之前的目标倍率。",
                "FSR is limited to 2×. The NVIDIA preference is retained.",
            )
            .into()
        } else if warn {
            format!(
                "{} · {}",
                self.fg_summary(),
                t(
                    "超出原生上限，运行时会按设备能力限制。",
                    "Above the native limit. The runtime clamps to device support."
                )
            )
        } else {
            t(
                "倍率不是实测帧率；设备支持、驱动和运行库共同决定实际呈现。",
                "A request is not measured FPS. Hardware and runtime support determine presentation.",
            )
            .into()
        };
        v.explain(msg, warn);
        v.toggle(self, Flag::Movies, t("过场动画暂停插帧", "Pause FG in cutscenes"), "", true);
        let verified = self.inventory.mfg == Health::Verified;
        let r = v.row("MFG Unlocker", &self.addon_status(), 220);
        let label = if verified {
            t("组件详情  ›", "Details  ›")
        } else {
            t("去下载 / 修复  ›", "Get / repair  ›")
        };
        v.button(Rect(r.0, r.1, 159, 34), label, Action::Page(Page::Components), Style::Link, true);
        if verified {
            v.switch(r, self, Flag::Addon, "MFG Unlocker", self.addon_editable());
        }
        let r = v.row(t("超分联动", "Upscaling"), "", 245);
        v.button(r, format!("{}   ›", self.scaling()), Action::Tab(Tab::Scaling), Style::Link, true);
    }

    fn quality(&self, v: &mut Layout) {
        let t = |z, e| self.t(z, e);
        let g = &self.gfx;
        self.quick_fg(v);
        let x = v.x;
        let y = v.y + 10;
        v.label(Rect(x, y, 75, 34), t("引擎预设", "Preset"), Face::Body, Ink::Text);
        v.select(Rect(x + 74, y, 111, 34), self, Field::Quality, true);
        v.edit(Rect(x + 194, y + 5, v.w - 449, 24), &g.query, Edit::Search);
        let r = v.right();
        v.button(Rect(r - 252, y, 27, 34), "×", Action::ClearSearch, Style::Button, !g.query.is_empty());
        v.select(Rect(r - 217, y, 106, 34), self, Field::Type, true);
        let n = g.ini.non_default_count();
        v.button(
            Rect(r - 104, y, 104, 34),
            format!("{} {n}", t("已修改", "Edited")),
            Action::Flip(Flag::Modified),
            Style::Seg(g.only),
            true,
        );
        v.y = y + 47;
        if let Some(err) = &g.error {
            v.explain(err, true);
        }
        let nav_y = v.y;
        let list = g.matches();
        let group = if g.query.is_empty() { g.group } else { None };
        let all = group.is_none();
        let col = x + 166;
        let rows_w = r - col;
        let filters = gfx_ui::FILTER_OPTIONS;
        let names = if self.cfg.language.is_en() {
            [
                "Shadows",
                "Lighting & GI",
                "Ray tracing",
                "Volumetrics",
                "Water",
                "Textures & LOD",
                "World detail",
                "Post FX",
                "Experimental",
            ]
        } else {
            [
                "阴影",
                "光照与 GI",
                "光追与 BVH",
                "体积效果",
                "水体与反射",
                "贴图与 LOD",
                "世界细节",
                "后期与显示",
                "实验选项",
            ]
        };
        let icons = [
            '\u{e793}', '\u{e706}', '\u{e7f4}', '\u{e753}', '\u{e9e9}', '\u{ea55}', '\u{e774}', '\u{e790}',
            '\u{e7ba}',
        ];
        v.button(
            Rect(x, v.y, 151, 34),
            t("展开全部   88", "All settings   88"),
            Action::Group(None),
            Style::Seg(all),
            true,
        );
        for (i, filter) in filters.iter().skip(2).enumerate() {
            let GfxFilter::Category(cat) = filter else { continue };
            let count = SETTINGS.iter().filter(|d| d.category == *cat).count();
            let label = format!("{}  {count}", names[i]);
            v.button(
                Rect(x, nav_y + 42 + i as i32 * 38, 151, 34),
                label,
                Action::Group(Some(*cat)),
                Style::Nav(icons[i], group == Some(*cat)),
                true,
            );
        }
        v.fill(Rect(col - 9, v.y, 1, 383), Ink::Line, 0);
        let start = if all { 0 } else { g.offset.min(list.len().saturating_sub(1)) };
        let paged = !all && list.len() > 10;
        let end = if all { list.len() } else { (start + 10).min(list.len()) };
        let title = if !g.query.is_empty() {
            t("搜索结果", "Results")
        } else if g.only {
            t("已修改", "Edited")
        } else {
            group.map_or(t("全部分类", "All settings"), |cat| gfx_ui::category_label(cat, self.cfg.language))
        };
        v.label(
            Rect(col, v.y, rows_w - if paged { 241 } else { 154 }, 33),
            format!("{title}   ·   {}", list.len()),
            Face::Em,
            Ink::Text,
        );
        if paged {
            v.button(Rect(r - 231, v.y, 25, 30), "‹", Action::Next(false), Style::Button, start > 0);
            v.text(
                Rect(r - 204, v.y, 42, 30),
                format!("{}/{}", start / 10 + 1, list.len().div_ceil(10)),
                Face::Small,
                Ink::Muted,
                Align::Centre,
            );
            v.button(Rect(r - 160, v.y, 25, 30), "›", Action::Next(true), Style::Button, end < list.len());
        }
        v.button(Rect(r - 127, v.y, 56, 30), t("撤销", "Undo"), Action::Undo, Style::Link, g.can_undo());
        v.button(
            Rect(r - 68, v.y, 68, 30),
            t("批量 ▾", "Batch ▾"),
            Action::Batch,
            Style::Button,
            !list.is_empty(),
        );
        v.y += 35;
        let pinned = v.bottom() >= 680;
        let top = if pinned { v.y } else { 0 };
        if pinned {
            v.pin_list();
        }
        let mut previous = None;
        for &i in &list[start..end] {
            let d = &SETTINGS[i];
            if all && previous != Some(d.category) {
                v.fill(Rect(col, v.y, rows_w, 30), Ink::Rail, 5);
                v.label(
                    Rect(col + 10, v.y, rows_w - 20, 30),
                    gfx_ui::category_label(d.category, self.cfg.language),
                    Face::Small,
                    Ink::Muted,
                );
                v.y += 31;
                previous = Some(d.category);
            }
            let value = g.value(i, self.stock_preset(), self.cfg.language);
            let changed = gfx_ui::current_choice_index(d, &g.ini) > 0;
            let open = g.detail == Some(i);
            let mut label = gfx_ui::setting_label(d, self.cfg.language).to_owned();
            if d.inverted {
                label.push_str(t(" · 反向", " · Inverse"));
            }
            let width = if rows_w < 540 { 116 } else { 147 };
            v.line(col, v.y, rows_w);
            v.button(
                Rect(col, v.y + 3, rows_w - width - 68, 30),
                label,
                Action::Explain(i),
                Style::Open(open),
                true,
            );
            let now = d.when == ApplyWhen::Now;
            let timing = if now {
                self.reload_key()
            } else if self.cfg.gfx_live_reset {
                if self.original_menu() { "F2*" } else { "F6*" }
            } else {
                t("重启", "Restart")
            };
            if v.y + 3 >= top && v.y + 33 <= v.bottom() {
                v.text(
                    Rect(r - width - 65, v.y + 3, 61, 30),
                    timing,
                    Face::Small,
                    if now { Ink::Info } else { Ink::Warning },
                    Align::Centre,
                );
            }
            v.button(
                Rect(r - width, v.y + 3, width, 30),
                value,
                Action::Choose(Field::Option(i)),
                if changed { Style::Row(true) } else { Style::Select },
                g.error.is_none(),
            );
            v.y += 36;
            if open {
                let content = gfx_ui::setting_about(d, self.cfg.language);
                v.fill(Rect(col, v.y, rows_w, 151), Ink::Rail, 9);
                v.text(
                    Rect(col + 12, v.y + 9, rows_w - 24, 54),
                    content,
                    Face::Small,
                    if d.inverted
                        || matches!(
                            d.key,
                            "vrs_enabled"
                                | "global_illumination_quality"
                                | "volumetrics_raymarch_resolution_unclamped"
                        )
                    {
                        Ink::Warning
                    } else {
                        Ink::Text
                    },
                    Align::Wrap,
                );
                v.label(Rect(col + 12, v.y + 64, rows_w - 24, 21), d.key, Face::Mono, Ink::Accent);
                let alias = victory_game::settings::legacy_alias_for(d.key).unwrap_or("—");
                v.label(
                    Rect(col + 12, v.y + 85, rows_w - 24, 22),
                    format!("[{}]   {:?}   ·   Larp: {alias}", d.section.as_str(), d.kind),
                    Face::Small,
                    Ink::Muted,
                );
                v.label(
                    Rect(col + 12, v.y + 109, rows_w - 150, 28),
                    if now && self.original_menu() {
                        t("启动 + F2 热重载", "Boot + F2 reload")
                    } else if now {
                        t("启动 + F6 热重载", "Boot + F6 reload")
                    } else if self.original_menu() {
                        t("重启生效 · F2* 为实验项", "Restart · F2* experimental")
                    } else {
                        t("重启生效 · F6* 为实验项", "Restart · F6* experimental")
                    },
                    Face::Small,
                    Ink::Muted,
                );
                v.bg = Ink::Rail;
                v.button(
                    Rect(r - 130, v.y + 110, 119, 30),
                    t("撤销单项覆盖", "Clear override"),
                    Action::ResetOne(i),
                    Style::Button,
                    changed,
                );
                v.bg = Ink::Page;
                v.y += 157;
            }
        }
        if list.is_empty() {
            v.label(
                Rect(col, v.y + 17, rows_w, 32),
                t("没有匹配项；可更改筛选或返回全部。", "No matches. Change filters or return to All."),
                Face::Body,
                Ink::Muted,
            );
            v.y += 62;
        }
        let now = list.iter().filter(|&&i| SETTINGS[i].when == ApplyWhen::Now).count();
        v.y += 3;
        v.label(
            Rect(col, v.y, rows_w - 142, 31),
            format!(
                "{}  {now}    /    {}  {}",
                self.reload_key(),
                if !self.cfg.gfx_live_reset { t("需重启", "Restart") } else if self.original_menu() { "F2*" } else { "F6*" },
                list.len() - now
            ),
            Face::Small,
            Ink::Muted,
        );
        v.link("settings.ini  ›", Action::Config(false), 127);
        if pinned {
            v.end_list();
        }
        v.y = (v.y + 34).max(nav_y + 391 - if pinned { v.scroll } else { 0 });
    }

    fn config(&self, v: &mut Layout) {
        let t = |z, e| self.t(z, e);
        let y = v.y + 6;
        v.button(
            Rect(v.x, y, 174, 34),
            t("画质文件与重载", "INI & reload"),
            Action::Config(false),
            Style::Seg(!self.env),
            true,
        );
        v.button(
            Rect(v.x + 177, y, 174, 34),
            t("运行模式与 ENV", "Run mode & ENV"),
            Action::Config(true),
            Style::Seg(self.env),
            true,
        );
        v.y = y + 47;
        if self.env {
            v.choice(
                self,
                Field::Mode,
                t("运行模式", "Run mode"),
                t("日常使用默认最优，排查问题再切换", "Keep optimal for everyday play"),
                true,
            );
            v.y += 12;
            v.section(t("自定义环境变量", "Environment overrides"));
            let r = v.right();
            v.edit(Rect(v.x, v.y + 6, v.w - 359, 24), &self.env_key, Edit::Key);
            v.edit(Rect(r - 350, v.y + 6, 182, 24), &self.env_val, Edit::Value);
            v.button(
                Rect(r - 161, v.y, 99, 35),
                t("添加 / 更新", "Add / update"),
                Action::AddEnv,
                Style::Button,
                true,
            );
            v.button(Rect(r - 56, v.y, 56, 35), t("清空", "Clear"), Action::ClearEnv, Style::Link, true);
            v.y += 43;
            v.label(
                Rect(v.x, v.y, v.w, 23),
                t(
                    "VICTORY_ 变量名   /   值（留空移除） · 单击条目编辑，手动覆盖优先。",
                    "VICTORY_ key / value (empty to unset). Click an entry to edit. Overrides take precedence.",
                ),
                Face::Small,
                Ink::Muted,
            );
            v.y += 30;
            for (i, item) in self.cfg.custom_env.iter().enumerate() {
                v.button(
                    Rect(v.x, v.y, v.w - 140, 32),
                    format!("{} = {}", item.key, item.value),
                    Action::EditEnv(i),
                    Style::Row(false),
                    true,
                );
                v.button(
                    Rect(r - 130, v.y, 46, 32),
                    t("覆盖", "Override"),
                    Action::ToggleEnv(i),
                    Style::Switch(item.enabled),
                    true,
                );
                v.button(Rect(r - 79, v.y, 76, 32), t("删除", "Remove"), Action::DeleteEnv(i), Style::Link, true);
                v.y += 36;
            }
            v.section(t("合并预览 · 只读", "Effective environment · Read only"));
            let values = self.env().iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("\r\n");
            v.edit(Rect(v.x, v.y + 6, v.w, 176), values, Edit::Environment);
            v.y += 191;
        } else {
            let g = &self.gfx;
            v.link(t("返回高级画质  ›", "Advanced quality  ›"), Action::Tab(Tab::Quality), 170);
            v.section(t("引擎画质配置", "Engine settings"));
            let p = self.stock_preset();
            let fields = SETTINGS
                .iter()
                .filter(|d| {
                    gfx_ui::current_choice_index(d, &g.ini) > 0
                        || victory_game::settings::preset_value_for(p, d.key).is_some()
                })
                .collect::<Vec<_>>();
            let now = fields.iter().filter(|d| d.when == ApplyWhen::Now).count();
            v.fill(Rect(v.x, v.y, v.w, 69), Ink::Well, 9);
            for (i, (name, n)) in [
                (t("有效覆盖", "Effective"), fields.len()),
                (t("手动设置", "Manual"), g.ini.non_default_count()),
                (self.reload_key(), now),
                (t("需重启", "Restart"), fields.len() - now),
            ]
            .into_iter()
            .enumerate()
            {
                let pos = v.x + 20 + i as i32 * (v.w / 4);
                v.label(Rect(pos, v.y + 7, 125, 22), name, Face::Small, Ink::Muted);
                v.label(Rect(pos, v.y + 27, 125, 31), n.to_string(), Face::Number, Ink::Text);
            }
            v.y += 74;
            v.choice(
                self,
                Field::Quality,
                t("全局预设", "Global preset"),
                t("单项覆盖优先于预设", "Explicit choices override presets"),
                true,
            );
            let r = v.row(
                t("写入预设", "Apply preset"),
                t("替换 88 项，操作前会确认", "Confirm before replacing all entries"),
                143,
            );
            v.button(r, t("应用到 INI", "Write to INI"), Action::Write, Style::Button, g.error.is_none());
            let r = v.row(
                "settings.ini",
                t("兼容 Larp INI · 外部编辑后请重新读取", "Reload after external edits"),
                344,
            );
            for (i, (name, act)) in [
                (t("查看 / 编辑", "View / edit"), Action::OpenIni),
                (t("导入 Larp", "Import Larp"), Action::Import),
                (t("重新读取", "Reload"), Action::Reload),
            ]
            .into_iter()
            .enumerate()
            {
                v.button(
                    Rect(r.0 + i as i32 * 116, r.1, 108, 34),
                    name,
                    act,
                    Style::Button,
                    g.error.is_none() || i == 2,
                );
            }
            v.toggle(
                self,
                Flag::ResetLive,
                if self.original_menu() {
                    t("允许 F2 重建资源", "Allow F2 resource reset")
                } else {
                    t("允许 F6 重建资源", "Allow F6 resource reset")
                },
                t("实验功能 · 涉及 17 项，可能停顿", "Experimental · 17 options, may stall"),
                true,
            );
            let r = v.row(
                t("恢复画质默认", "Reset engine quality"),
                t("不会重置分辨率和帧生成", "Preserves display and frame generation"),
                239,
            );
            v.button(Rect(r.0, r.1, 92, 34), t("撤销", "Undo"), Action::Undo, Style::Link, g.can_undo());
            v.button(
                Rect(r.0 + 98, r.1, 141, 34),
                t("全部恢复默认", "Restore defaults"),
                Action::ResetAll,
                Style::Button,
                g.error.is_none(),
            );
            if let Some(err) = &g.error {
                v.explain(err, true);
            }
        }
    }
    fn addon_editable(&self) -> bool {
        self.inventory.mfg == Health::Verified
            && self.inventory.nvidia == Health::Verified
            && self.running.is_none()
            && self.job.is_none()
            && !self.amd()
    }

    fn addon_status(&self) -> String {
        let t = |z, e| self.t(z, e);
        if let Some(job) = &self.job
            && job.what == Component::Mfg
        {
            return job.text(self.cfg.language);
        }
        if self.failed_job == Some(Component::Mfg) && self.inventory.mfg != Health::Verified {
            return t("下载或校验失败 · 可重试", "Download or verification failed").into();
        }
        if let Some(run) = &self.running {
            return match run.snapshot[0] {
                session::SKIPPED => t("本次未加载", "Skipped this session").into(),
                session::MISSING => t("缺少组件", "File missing").into(),
                session::REJECTED => t("校验失败，未加载", "Rejected · not loaded").into(),
                session::LOADED => {
                    if run.snapshot[2] > 0 {
                        format!("{} · {}×", t("已加载 · 最近呈现", "Loaded · last present"), run.snapshot[2])
                    } else {
                        t("已加载 · 倍率待采样", "Loaded · no sample yet").into()
                    }
                }
                session::FAILED => format!("{} · Windows {}", t("加载失败", "Load failed"), run.snapshot[1]),
                _ => t("等待本局回执", "Awaiting receipt").into(),
            };
        }
        match self.inventory.mfg {
            Health::Unknown => t("待检查", "Not checked"),
            Health::Missing => t("未安装 · 可选", "Not installed · optional"),
            Health::Bad => t("校验失败 · 需修复", "Verification failed · repair"),
            Health::Verified if self.amd() => t("FSR 不使用此组件", "Not used with FSR"),
            Health::Verified if !self.cfg.mfg_unlocker => t("已安装 · 未启用", "Installed · off"),
            Health::Verified if self.cfg.framegen_mult < 2 => t("已启用 · 帧生成关", "Enabled · FG off"),
            Health::Verified => t("已启用 · 待启动", "Enabled · pending launch"),
        }
        .into()
    }

    fn components(&self, v: &mut Layout) {
        let t = |z, e| self.t(z, e);
        let busy = self.job.is_some();
        let can = !busy && self.running.is_none();
        let inv = &self.inventory;
        let verified = inv.mfg == Health::Verified;
        let name = |c: Component| c.name(self.cfg.language);
        let cap = if self.amd() {
            String::new()
        } else {
            match victory_hle::streamline::rtx_generation(self.gpu()) {
                Some((40, _)) => t("原生上限 2×", "Native cap 2×").into(),
                Some((50, _)) => t("最高 6×，以运行库为准", "Up to 6×, runtime dependent").into(),
                _ => t("倍率待确认", "Capability unknown").into(),
            }
        };
        let info = if cap.is_empty() || self.cfg.framegen_mult >= 2 { self.fg_summary() } else { cap };
        self.hero(
            v,
            t("组件与缓存", "Components & cache"),
            &format!("{}    /    {info}", self.adapter_text()),
            false,
        );
        v.y += 13;
        v.link(t("帧生成设置   ›", "Frame settings   ›"), Action::Tab(Tab::Frames), 155);
        v.section(t("帧生成组件", "Frame generation"));
        let x = v.x;
        let r = v.right();
        let version = play::pin(play::FETCH_DLSS, "$StreamlineTag").unwrap_or("–");
        let status = |state: Health| match state {
            Health::Unknown => t("待检查", "Unknown"),
            Health::Missing => t("未安装", "Missing"),
            Health::Bad => t("需修复", "Repair"),
            Health::Verified => t("已就绪", "Ready"),
        };
        let y = v.y;
        v.button(
            Rect(x, y, v.w - 274, 30),
            format!("{}   ·   {}   ⌄", name(Component::Nvidia), t("官方", "Official")),
            Action::Details(Component::Nvidia),
            Style::Row(false),
            true,
        );
        v.label(
            Rect(x + 9, y + 30, v.w - 239, 22),
            format!("Streamline {version}   ·   {}/8   {}", inv.files, t("签名有效", "signatures valid")),
            Face::Small,
            Ink::Muted,
        );
        v.text(
            Rect(r - 254, y + 13, 105, 34),
            status(inv.nvidia),
            Face::Body,
            if inv.nvidia == Health::Verified { Ink::Good } else { Ink::Muted },
            Align::End,
        );
        v.button(
            Rect(r - 134, y + 13, 134, 35),
            if inv.nvidia == Health::Verified {
                t("获取 / 修复", "Get / repair")
            } else {
                t("下载修复", "Install / repair")
            },
            Action::Fetch(Component::Nvidia),
            Style::Button,
            can,
        );
        v.y += 67;
        if self.details == Some(Component::Nvidia) {
            v.explain(
                if inv.native_notes.is_empty() {
                    "sl.dlss_g.dll   /   nvngx_dlssg.dll".into()
                } else {
                    inv.native_notes.join("    ")
                },
                !inv.native_notes.is_empty(),
            );
        }

        let y = v.y;
        v.bg = Ink::Well;
        v.fill(Rect(x, y, v.w, 158), Ink::Well, 12);
        v.label(Rect(x + 17, y + 13, 31, 38), "\u{ea86}", Face::Icon, Ink::Accent);
        v.button(
            Rect(x + 47, y + 8, 321, 32),
            t("MFG Unlocker    ·   第三方可选  ⌄", "MFG Unlocker    ·   Optional mod  ⌄"),
            Action::Details(Component::Mfg),
            Style::Row(false),
            true,
        );
        let line = if verified {
            t("SHA-256 已通过", "SHA-256 verified")
        } else {
            t("约 5 MB  ·  SHA-256", "~5 MB  ·  SHA-256")
        };
        v.label(
            Rect(x + 56, y + 38, v.w - 333, 20),
            format!("v{}   ·   {line}", jobs::mfg_version()),
            Face::Small,
            Ink::Muted,
        );
        v.text(
            Rect(r - 259, y + 17, 96, 34),
            if verified { t("已安装", "Installed") } else { status(inv.mfg) },
            Face::Body,
            if verified {
                Ink::Good
            } else if inv.mfg == Health::Bad {
                Ink::Warning
            } else {
                Ink::Muted
            },
            Align::End,
        );
        let (install, task) = match inv.mfg {
            Health::Verified => (t("重新校验", "Recheck"), Action::Scan),
            Health::Bad => (t("修复组件", "Repair"), Action::Fetch(Component::Mfg)),
            _ if self.failed_job == Some(Component::Mfg) => {
                (t("重新下载", "Retry"), Action::Fetch(Component::Mfg))
            }
            _ => (t("下载并安装", "Get & install"), Action::Fetch(Component::Mfg)),
        };
        if self.job.as_ref().is_some_and(Job::cancellable) {
            v.button(
                Rect(r - 150, y + 17, 134, 36),
                t("取消下载", "Cancel"),
                Action::Cancel,
                Style::Button,
                true,
            );
        } else {
            v.button(
                Rect(r - 150, y + 17, 134, 36),
                install,
                task,
                if verified { Style::Seg(true) } else { Style::Primary },
                !busy && (verified || can),
            );
        }
        v.line(x + 16, y + 70, v.w - 32);
        v.label(Rect(x + 17, y + 77, 95, 35), t("随游戏启用", "At launch"), Face::Small, Ink::Muted);
        v.switch(Rect(x + 105, y + 78, 46, 34), self, Flag::Addon, "MFG Unlocker", self.addon_editable());
        v.label(
            Rect(x + 163, y + 78, 85, 34),
            if self.cfg.mfg_unlocker { t("已启用", "Enabled") } else { t("未启用", "Off") },
            Face::Em,
            Ink::Text,
        );
        v.label(Rect(x + 256, y + 78, 93, 34), t("本次运行", "Session"), Face::Small, Ink::Muted);
        v.label(Rect(x + 345, y + 78, v.w - 363, 34), self.addon_status(), Face::Em, Ink::Text);
        let hint = if inv.nvidia != Health::Verified {
            t("请先检查 NVIDIA 帧生成文件。", "Check the NVIDIA frame generation files first.")
        } else if !verified {
            t(
                "可选组件，不影响原生帧生成。安装后默认关闭。",
                "Not required for native FG. Off after installation.",
            )
        } else if self.amd() {
            t("当前选择 FSR，第三方兼容组件不会加载。", "FSR selected. The add-on will not be loaded.")
        } else if self.cfg.mfg_unlocker && self.cfg.framegen_mult < 2 {
            t("启用后仍需在帧生成设置中选择倍率。", "Select a multiplier in Frame settings to request FG.")
        } else {
            t(
                "加载成功不代表已生成额外帧。实际倍率以运行反馈为准。",
                "A successful load is not a presentation measurement.",
            )
        };
        v.label(Rect(x + 17, y + 115, v.w - 34, 31), hint, Face::Small, Ink::Muted);
        v.bg = Ink::Page;
        v.y += 161;
        if self.details == Some(Component::Mfg) {
            v.explain(
                format!("dashdogy/MFG-Unlocker   ·   MFGUnlocker.dll    {}", inv.mfg_reason),
                inv.mfg == Health::Bad,
            );
        }
        v.y += 8;
        v.button(
            Rect(r - 148, v.y + 3, 148, 34),
            t("重新检查  ↻", "Check again"),
            Action::Scan,
            Style::Link,
            !busy,
        );
        v.section(t("其他组件", "Other components"));
        for (c, ok, hint) in
            [(Component::D3d, inv.d3d, "Agility SDK"), (Component::Amd, inv.amd, "FSR Frame Generation")]
        {
            let right = v.row(name(c), hint, 254);
            let state = if ok {
                t("已就绪", "Ready")
            } else if c == Component::D3d {
                t("系统默认", "System")
            } else {
                t("未安装", "Missing")
            };
            v.text(
                Rect(right.0, right.1, 105, 34),
                state,
                Face::Body,
                if ok { Ink::Good } else { Ink::Muted },
                Align::End,
            );
            v.button(
                Rect(r - 134, right.1, 134, 34),
                t("获取 / 更新", "Get / update"),
                Action::Fetch(c),
                Style::Button,
                can,
            );
        }
        let c = v.row(t("着色器缓存", "Shader cache"), &format!("{:.1} MiB", inv.cache as f64 / 1048576.0), 359);
        for (i, (label, action)) in [
            (t("清理缓存", "Clear cache"), Action::ClearCache),
            (t("预热已用", "Preload used"), Action::PreloadScope(PreloadScope::Smart)),
            (t("预热全部", "Preload all"), Action::PreloadScope(PreloadScope::All)),
        ]
        .into_iter()
        .enumerate()
        {
            v.button(Rect(c.0 + i as i32 * 122, c.1, 115, 34), label, action, Style::Button, can);
        }
    }

    fn settings(&self, v: &mut Layout) {
        let t = |z, e| self.t(z, e);
        let can = self.running.is_none() && self.job.is_none();
        self.hero(
            v,
            t("设置", "Settings"),
            t("偏好自动保存 · 游戏独立运行", "Autosaved preferences · Independent game process"),
            false,
        );
        v.y += 10;
        v.choice(self, Field::Theme, t("主题", "Theme"), "", true);
        let r = v.row(t("游戏程序", "Game executable"), &self.cfg.game_exe, 140);
        v.button(r, t("选择程序", "Choose file"), Action::Exe, Style::Button, can);
        for (name, path, folder) in [
            (t("数据与存档", "Saves & data"), self.cfg.effective_data_dir(), Folder::Data),
            (t("缓存", "Cache"), self.cfg.effective_cache_dir(), Folder::Cache),
            ("VICTORY_HOME", self.cfg.effective_home_dir(), Folder::Home),
        ] {
            let desc = path.map_or_else(|e| e.to_string(), |p| p.display().to_string());
            let r = v.row(name, &desc, 140);
            v.button(r, t("更改位置", "Choose folder"), Action::Folder(folder), Style::Button, can);
        }
        v.toggle(self, Flag::SkipIntro, t("跳过开场动画", "Skip intro movies"), "", true);
        v.toggle(self, Flag::Ultimate, t("终极版", "Ultimate edition"), "", true);
        v.toggle(self, Flag::Pack, t("罪恶城内容包", "Vice City pack"), "", true);
        v.link(t("运行模式与 ENV   ›", "Run mode & ENV   ›"), Action::Config(true), 188);
        v.section(t("高级配置", "Advanced settings"));
        v.button(
            Rect(v.x, v.y, 166, 36),
            t("打开配置目录", "Open data folder"),
            Action::OpenFolder,
            Style::Button,
            true,
        );
        v.button(
            Rect(v.right() - 165, v.y, 165, 36),
            t("恢复偏好默认值", "Reset preferences"),
            Action::Reset,
            Style::Button,
            can,
        );
        v.y += 45;
    }

    fn input(&self, v: &mut Layout) {
        let t = |z, e| self.t(z, e);
        self.hero(
            v,
            t("输入与 HUD", "Input & HUD"),
            if self.original_menu() {
                t("F3 性能面板   /   F2 画质重载   /   F11 载具镜头", "F3 HUD   /   F2 graphics reload   /   F11 vehicle camera")
            } else {
                t("F3 性能面板   /   F6 画质重载   /   F8 载具镜头", "F3 HUD   /   F6 graphics reload   /   F8 vehicle camera")
            },
            false,
        );
        v.y += 9;
        if self.preview {
            v.link(t("返回设置   ‹", "Back   ‹"), Action::ClosePreview, 136);
            v.section(t("HUD 像素预览", "HUD pixel preview"));
            let (ow, oh, ..) = self.cfg.compute_resolutions();
            if self.cfg.hud.enabled {
                let c = hud_config_from_launcher(&self.cfg);
                let sample = hud::preview_snapshot(
                    [ow, oh],
                    &self.cfg.effective_dlss_mode().0,
                    &self.cfg.dlss_preset,
                    self.cfg.framegen_mult,
                    &self.cfg.framegen_type,
                    self.cfg.rt_mode.as_str(),
                    std::thread::available_parallelism().map_or(16, |n| n.get()).clamp(4, 32),
                );
                let (w, h, bitmap) = hud::render_preview_bgra(&c, &sample);
                let height = (v.w * 9 / 16).max(h as i32 + 24);
                v.fill(Rect(v.x, v.y, v.w, height), Ink::Night, 9);
                let pos = &self.cfg.hud.position;
                let dx = if pos.ends_with("right") { v.right() - w as i32 - 12 } else { v.x + 12 };
                let dy = if pos.starts_with("bottom") { v.y + height - h as i32 - 12 } else { v.y + 12 };
                v.art.push(Art::Hud(Rect(dx, dy, w as i32, h as i32), w, h, bitmap));
                v.y += height + 8;
                v.explain(
                    t("示例数据 · 使用游戏内 HUD 的实际绘制函数", "Sample data · actual in-game HUD renderer"),
                    false,
                );
            } else {
                v.explain(t("性能面板已关闭。", "HUD is disabled."), false)
            }
            return;
        }
        v.choice(self, Field::Controls, t("输入设备", "Input device"), "", true);
        v.toggle(self, Flag::Mouse, t("启用键盘和鼠标", "Enable keyboard and mouse"), "", true);
        v.toggle(self, Flag::Capture, t("自动捕获鼠标", "Capture mouse automatically"), "", true);
        v.toggle(self, Flag::Ime, t("游戏内使用英文输入法", "Use English IME in game"), "", true);
        self.panel_shortcut(v);
        let r = v.row(t("性能 HUD", "Performance HUD"), "", 218);
        v.button(
            Rect(r.0, r.1, 148, 34),
            t("查看预览   ›", "Preview   ›"),
            Action::HudPreview,
            Style::Link,
            true,
        );
        v.switch(r, self, Flag::Hud, "HUD", true);
        v.choice(self, Field::Corner, t("停靠位置", "HUD position"), "", self.cfg.hud.enabled);
        v.choice(self, Field::Cpu, t("CPU 核心视图", "CPU view"), "", self.cfg.hud.enabled);
        let tags = [
            (Flag::Fps, "FPS"),
            (Flag::Features, t("功能", "Features")),
            (Flag::Size, t("分辨率", "Resolution")),
            (Flag::Gpu, "GPU"),
            (Flag::Memory, t("内存", "Memory")),
            (Flag::Engine, t("引擎", "Engine")),
            (Flag::Cores, "CPU"),
        ];
        v.y += 12;
        for (i, (tag, text)) in tags.into_iter().enumerate() {
            let step = v.w / 7;
            v.button(
                Rect(v.x + i as i32 * step, v.y, step - 5, 34),
                text,
                Action::Flip(tag),
                Style::Seg(self.on(tag)),
                self.cfg.hud.enabled,
            );
        }
        v.y += 38;
    }
    fn training_status(&self) -> &'static str {
        if let Some(run) = &self.running {
            if !run.trainer {
                return self.t("本局未启用", "Off this session");
            }
            if pack::BUNDLED {
                return match run.snapshot[5] {
                    session::LOADED => self.t("菜单已就绪", "Menu ready"),
                    session::STARTED => self.t("运行库已加载", "Runtime started"),
                    session::REJECTED => self.t("版本不支持", "Unsupported"),
                    session::FAILED => self.t("加载失败", "Failed to load"),
                    _ => self.t("正在加载", "Loading"),
                };
            }
            return match run.snapshot[3] {
                session::LOADED => self.t("已连接", "Connected"),
                session::HOST_ONLY => self.t("仅输入控制", "Input only"),
                session::FAILED => self.t("辅助启动失败", "Panel failed"),
                _ => self.t("等待连接", "Connecting"),
            };
        }
        if self.cfg.trainer.enabled { self.t("已启用", "On") } else { self.t("关闭", "Off") }
    }

    fn panel_shortcut(&self, v: &mut Layout) {
        let hint = if pack::BUNDLED {
            self.t("原版菜单固定使用 F5 或 LB + ↑", "Original menu: F5 or LB + ↑")
        } else {
            "LB + ↑"
        };
        v.choice(self, Field::Hotkey, self.t("辅助面板快捷键", "Host panel key"), hint, self.running.is_none());
    }

    fn trainer(&self, v: &mut Layout) {
        let t = |z, e| self.t(z, e);
        let full = pack::BUNDLED;
        let host = !full || self.trainer_tab == pack::TABS.len();
        let title = if full { t("内置修改器", "Built-in trainer") } else { t("输入与画面辅助", "Host controls") };
        let detail = if full {
            format!("{}   /   VISE 0.4.0   /   v13   ·   {}", self.training_status(), t("6 页，50 项", "6 tabs, 50 items"))
        } else {
            format!("{}   /   {}", self.training_status(), t("开发构建 · 未打包原版菜单", "Source build · no bundled menu"))
        };
        self.hero(v, title, &detail, false);
        v.y += 9;
        if self.preview {
            v.link(t("关闭预览   ‹", "Back   ‹"), Action::ClosePreview, 145);
            v.section(if host { t("辅助面板预览", "Host panel preview") } else { t("原版菜单与操作", "Original menu & controls") });
        } else {
            v.toggle(
                self,
                Flag::Trainer,
                t("随游戏启用", "Enable at launch"),
                if pack::ON_DEMAND {
                    t("离线单机。首次启用自动获取并校验缺少的 VISE 版本数据，之后可离线。", "Single-player. Missing VISE profiles download once, then work offline.")
                } else if full {
                    t("仅限离线单机。首次运行会沿用本机旧书签和已开选项，可在启动时跳过。", "Offline only. Keeps local bookmarks and switches. Use Play to skip once.")
                } else {
                    t("此构建只含宿主辅助，请使用单文件发行版打开原菜单。", "Use the packaged release for the original trainer.")
                },
                self.running.is_none(),
            );
            let r = v.row(
                if full { t("F5  或  LB + ↑    ·    打开原版菜单", "F5  /  LB + ↑    ·    Original menu") } else { t("辅助面板", "Host controls") },
                if full {
                    t("F6 自由镜头     F8 快照     Q / E 或 LB / RB 切页", "F6 Freecam    F8 Snapshot    Q / E or LB / RB Tabs")
                } else {
                    t("方向键 / 十字键调节，Esc / B 关闭", "Arrows / D-pad to adjust, Esc / B to close")
                },
                150,
            );
            v.button(Rect(r.0, r.1, 150, 34), t("预览菜单", "Preview menu"), Action::Preview, Style::Button, true);
        }
        v.y += 12;
        if full {
            let tabs = [
                t("玩家", "Player"), t("载具", "Vehicle"), t("世界", "World"),
                t("传送", "Teleport"), t("视角", "Camera"), t("设置", "Settings"), t("辅助", "Host"),
            ];
            let width = (v.w + 5) / tabs.len() as i32;
            for (i, name) in tabs.iter().enumerate() {
                v.button(
                    Rect(v.x + i as i32 * width, v.y, width - 5, 39),
                    *name, Action::TrainerTab(i), Style::Tab(i == self.trainer_tab), true,
                );
            }
            v.y += 53;
        }
        if host {
            self.host_controls(v);
        } else if let Some(rows) = pack::TABS.get(self.trainer_tab) {
            self.menu_contents(v, rows);
        }
    }

    // These are the reviewed menu's actual labels, not independent
    // launcher-side implementations or controls that pretend to queue actions.
    fn menu_contents(&self, v: &mut Layout, rows: &[(&str, &str)]) {
        let t = |zh, en| self.t(zh, en);
        let lang = self.cfg.language;
        let half = (v.w - 12) / 2;
        let side = rows.len().div_ceil(2);
        let count = rows.len();
        let lead = if self.trainer_tab == 3 {
            t("游戏内操作   ·   12 个持久书签", "In-game controls   ·   12 saved bookmarks")
        } else {
            t("在游戏内操作", "In-game controls")
        };
        v.label(Rect(v.x, v.y, v.w - 120, 32), lead, Face::Em, Ink::Text);
        v.text(Rect(v.right() - 120, v.y, 120, 32), format!("{count}  /  50"), Face::Mono, Ink::Accent, Align::End);
        v.y += 38;
        for (i, &(zh, en)) in rows.iter().enumerate() {
            let x = v.x + (i / side) as i32 * (half + 12);
            let y = v.y + (i % side) as i32 * 39;
            v.fill(Rect(x, y, half, 35), Ink::Well, 6);
            v.label(Rect(x + 11, y, 31, 35), format!("{:02}", i + 1), Face::Mono, Ink::Accent);
            v.label(Rect(x + 45, y, half - 54, 35), tr(lang, zh, en), Face::Body, Ink::Text);
        }
        v.y += side as i32 * 39 + 5;
        if self.preview {
            for (action, shortcut) in [
                (t("打开 / 关闭菜单", "Open / close menu"), "F5  /  LB + ↑"),
                (t("切换分页", "Change tabs"), "Q · E  /  LB · RB"),
                (t("移动与调节", "Navigate & change"), t("方向键 · WASD  /  十字键", "Arrows · WASD  /  D-pad")),
                (t("确认 / 返回", "Confirm / back"), "Enter · Esc  /  A · B"),
                (t("恢复全部默认值", "Restore defaults"), "F  /  Y"),
                (t("自由镜头 / 快照", "Freecam / snapshot"), "F6  /  F8"),
                (t("画质重载 / 镜头回正（启用时）", "Graphics / recentre (trainer on)"), "F2  /  F11"),
            ] {
                v.label(Rect(v.x + 6, v.y, v.w - 296, 30), action, Face::Small, Ink::Muted);
                v.text(Rect(v.right() - 286, v.y, 278, 30), shortcut, Face::Em, Ink::Text, Align::End);
                v.y += 30;
            }
        } else {
            v.explain(t(
                "方向键或十字键调节，Enter / A 确认，Esc / B 返回。输入与画面调节在「辅助」中。",
                "Arrows or D-pad to adjust, Enter / A to confirm, Esc / B to return. Use Host for input and picture controls.",
            ), false);
        }
    }

    fn host_controls(&self, v: &mut Layout) {
        let t = |z, e| self.t(z, e);
        let edit = self.running.as_ref()
            .is_none_or(|r| r.trainer && matches!(r.snapshot[3], session::LOADED | session::HOST_ONLY));
        let picture = edit && self.running.as_ref().is_none_or(|r| r.snapshot[3] == session::LOADED);
        if self.preview {
            trainer::panel(v, v.x, v.y, self.training(), self.cfg.language, 0, picture);
            v.y += trainer::HEIGHT;
            return;
        }
        self.panel_shortcut(v);
        v.choice(self, Field::Movement, t("步行输入强度", "Movement input"), "", edit);
        v.choice(self, Field::Throttle, t("驾驶油门上限", "Driving throttle limit"), "", edit);
        v.choice(self, Field::Look, t("摇杆镜头灵敏度", "Stick camera sensitivity"), "", edit);
        v.toggle(self, Flag::Quiet, t("关闭手柄震动", "Mute vibration"), "", edit);
        v.toggle(self, Flag::FreeLook, t("禁用载具镜头自动回正", "Prevent camera auto-centre"), "", edit);
        v.choice(self, Field::Gamma, t("场景亮度 · Gamma", "Scene gamma"), "", picture);
        v.choice(self, Field::Blur, t("镜头动态模糊强度", "Motion blur scale"),
            t("仅在动态模糊已开启时有效。", "Only visible when motion blur is enabled."), picture);
        if self.running.as_ref().is_some_and(|r| r.trainer) {
            v.link(t("还原本局", "Reset session"), Action::ResetSession, 154);
            v.label(Rect(v.x, v.y, v.w - 159, 35),
                t("本局辅助调节不会写回预设。", "Session overrides are not saved."), Face::Small, Ink::Muted);
            v.y += 40;
        }
    }
}
