//! Logical pixels and typed hit targets. All actionable elements are real
//! focusable Win32 buttons/edits, not coordinate-only hit tests. The footer
//! and rail are pinned; only the workspace scrolls on short displays.

use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Rect(pub i32, pub i32, pub i32, pub i32);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Face {
    Small,
    Body,
    Em,
    Subhead,
    Header,
    Hero,
    Brand,
    Icon,
    Mono,
    Number,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Ink {
    Page,
    Rail,
    Bar,
    Well,
    Key,
    Text,
    Muted,
    Line,
    Mint,
    Accent,
    Soft,
    Warning,
    Info,
    White,
    Night,
    SkyText,
    Good,
    Hover,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Align {
    Start,
    End,
    Centre,
    Wrap,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Style {
    Nav(char, bool),
    Button,
    Link,
    Primary,
    Play,
    Select,
    Seg(bool),
    Tab(bool),
    Switch(bool),
    Chip(bool),
    Factor(bool, &'static str),
    Profile,
    Open(bool),
    Row(bool),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Role {
    Click(Action, Style),
    Edit(Edit),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Widget {
    pub rect: Rect,
    pub role: Role,
    pub text: String,
    pub enabled: bool,
    pub background: Ink,
}

impl Widget {
    /// Buttons remain discoverable by their full name even when a narrow
    /// layout only has room for an icon or a short value.
    pub fn caption(&self, app: &App) -> String {
        let l = app.cfg.language;
        match self.role {
            Role::Click(Action::Explain(i), _) => format!(
                "{} · {} · {}",
                gfx_ui::format_list_row(i, &app.gfx.ini, l),
                gfx_ui::format_meta_line(&SETTINGS[i]),
                gfx_ui::format_timing_line(&SETTINGS[i], l).replace("F6", app.reload_key()).replace("\r\n", " · ")
            ),
            Role::Click(Action::Group(group), _) => format!(
                "{} · {}",
                self.text,
                gfx_ui::filter_option_label(group.map_or(GfxFilter::All, GfxFilter::Category), &app.gfx.ini, l)
            ),
            _ => self.text.clone(),
        }
    }
}

pub(super) enum Art {
    Clip(Rect),
    EndClip,
    Fill(Rect, Ink, i32),
    Text(Rect, String, Face, Ink, Align),
    Skyline(Rect),
    Logo(Rect),
    Hud(Rect, u32, u32, Vec<u8>),
}

pub(super) struct Layout {
    pub width: i32,
    pub art: Vec<Art>,
    pub widgets: Vec<Widget>,
    pub max_scroll: i32,
    pub scroll: i32,
    pub x: i32,
    pub w: i32,
    pub y: i32,
    pub bg: Ink,
    fixed: bool,
    bottom: i32,
    clip_top: i32,
}

impl Layout {
    pub fn new(width: i32, height: i32, scroll: i32) -> Self {
        let rail = if width < 900 {
            66
        } else if width < 970 {
            159
        } else {
            188
        };
        let pad = if width < 956 { 19 } else { 27 };
        Self {
            width,
            x: rail + pad,
            w: width - rail - 2 * pad,
            y: 0,
            art: Vec::new(),
            widgets: Vec::new(),
            max_scroll: 0,
            scroll,
            bg: Ink::Page,
            fixed: true,
            bottom: height - 72,
            clip_top: 0,
        }
    }
    pub fn right(&self) -> i32 {
        self.x + self.w
    }
    pub fn rail(&self) -> i32 {
        self.x - (self.width - self.right())
    }
    pub fn bottom(&self) -> i32 {
        self.bottom
    }

    pub fn body(&mut self) {
        self.fixed = false;
        self.bg = Ink::Page;
        self.y = -self.scroll;
    }

    pub fn footer(&mut self) {
        self.fixed = true;
        self.bg = Ink::Bar;
        self.max_scroll = (self.y + self.scroll + 8 - self.bottom).max(0);
        self.y = self.bottom;
    }

    pub fn pin_list(&mut self) {
        self.clip_top = self.y;
        self.art.push(Art::Clip(Rect(0, self.y, self.width, self.bottom - self.y)));
        self.y -= self.scroll;
    }

    pub fn end_list(&mut self) {
        self.art.push(Art::EndClip);
        self.clip_top = 0;
    }

    pub fn fill(&mut self, r: Rect, colour: Ink, radius: i32) {
        self.art.push(Art::Fill(r, colour, radius));
    }
    pub fn line(&mut self, x: i32, y: i32, w: i32) {
        self.fill(Rect(x, y, w, 1), Ink::Line, 0);
    }
    pub fn text(&mut self, r: Rect, text: impl Into<String>, face: Face, colour: Ink, align: Align) {
        self.art.push(Art::Text(r, text.into(), face, colour, align));
    }
    pub fn label(&mut self, r: Rect, text: impl Into<String>, face: Face, colour: Ink) {
        self.text(r, text, face, colour, Align::Start);
    }
    fn widget(&mut self, r: Rect, text: String, role: Role, enabled: bool) {
        if self.fixed || (r.1 >= self.clip_top && r.1 + r.3 <= self.bottom) {
            self.widgets.push(Widget { rect: r, role, text, enabled, background: self.bg });
        }
    }
    pub fn button(&mut self, r: Rect, text: impl Into<String>, a: Action, style: Style, enabled: bool) {
        self.widget(r, text.into(), Role::Click(a, style), enabled);
    }
    pub fn edit(&mut self, r: Rect, text: impl Into<String>, field: Edit) {
        self.fill(Rect(r.0, r.1 - 5, r.2, r.3 + 10), Ink::Well, 7);
        self.widget(Rect(r.0 + 9, r.1, r.2 - 18, r.3), text.into(), Role::Edit(field), true);
    }

    pub fn section(&mut self, title: &str) {
        self.label(Rect(self.x, self.y, self.w - 150, 39), title, Face::Subhead, Ink::Text);
        self.y += 39;
    }
    pub fn explain(&mut self, msg: impl Into<String>, warn: bool) {
        self.text(
            Rect(self.x, self.y + 8, self.w, 39),
            msg,
            Face::Small,
            if warn { Ink::Warning } else { Ink::Muted },
            Align::Wrap,
        );
        self.y += 46;
    }

    pub fn row(&mut self, name: &str, hint: &str, width: i32) -> Rect {
        let height = if hint.is_empty() { 52 } else { 61 };
        let text_width = self.w - width - 14;
        if hint.is_empty() {
            self.label(Rect(self.x, self.y, text_width, height), name, Face::Body, Ink::Text);
        } else {
            self.label(Rect(self.x, self.y + 6, text_width, 25), name, Face::Em, Ink::Text);
            self.label(Rect(self.x, self.y + 31, text_width, 20), hint, Face::Small, Ink::Muted);
        }
        let r = Rect(self.right() - width, self.y + (height - 34) / 2, width, 34);
        self.y += height;
        self.line(self.x, self.y - 1, self.w);
        r
    }

    pub fn switch(&mut self, r: Rect, a: &App, f: Flag, text: &str, enabled: bool) {
        self.button(Rect(r.0 + r.2 - 46, r.1, 46, r.3), text, Action::Flip(f), Style::Switch(a.on(f)), enabled);
    }
    pub fn toggle(&mut self, a: &App, f: Flag, name: &str, hint: &str, enabled: bool) {
        let r = self.row(name, hint, 46);
        self.switch(r, a, f, name, enabled);
    }
    pub fn segments(&mut self, r: Rect, a: &App, field: Field) {
        let labels = a.options(field);
        let n = labels.len() as i32;
        let on = a.selected(field);
        self.fill(r, Ink::Well, 8);
        let bg = self.bg;
        self.bg = Ink::Well;
        for (i, s) in labels.into_iter().enumerate() {
            let start = r.0 + 2 + (r.2 - 4) * i as i32 / n;
            let end = r.0 + 2 + (r.2 - 4) * (i as i32 + 1) / n;
            let tint = if field == Field::Multiplier { Style::Chip(i == on) } else { Style::Seg(i == on) };
            self.button(
                Rect(start, r.1 + 3, end - start, r.3 - 6),
                s,
                Action::Set(field, i),
                tint,
                !(field == Field::Multiplier && a.amd() && i > 1),
            );
        }
        self.bg = bg;
    }
    pub fn select(&mut self, r: Rect, a: &App, field: Field, enabled: bool) {
        let selected = a.options(field).get(a.selected(field)).cloned().unwrap_or_default();
        self.button(r, selected, Action::Choose(field), Style::Select, enabled);
    }
    pub fn choice(&mut self, a: &App, field: Field, title: &str, hint: &str, enabled: bool) {
        let r = self.row(title, hint, 226);
        if matches!(field, Field::Console | Field::Rt | Field::Mode | Field::Theme) && enabled {
            self.segments(r, a, field);
        } else {
            self.select(r, a, field, enabled);
        }
    }
    pub fn link(&mut self, title: &str, a: Action, w: i32) {
        self.button(Rect(self.right() - w, self.y + 2, w, 34), title, a, Style::Link, true);
    }
}
