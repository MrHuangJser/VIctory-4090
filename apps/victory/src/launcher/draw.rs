//! A double-buffered Win32 device context. Child HWNDs get a slice of the
//! same backing surface before owner-draw (including rounded corners over the
//! skyline). Static content isn't recomputed for hover or keyboard feedback.
//! https://learn.microsoft.com/windows/win32/controls/wm-drawitem

use super::{desktop::wide, layout::*, skyline};
use std::cell::RefCell;
use std::collections::HashMap;
use std::ptr::null_mut;
use windows_sys::Win32::{
    Foundation::{HWND, POINT, RECT},
    Graphics::Gdi::*,
    UI::Controls::{DRAWITEMSTRUCT, ODS_FOCUS, ODS_NOFOCUSRECT, ODS_SELECTED},
};

pub(super) fn px(n: i32, dpi: u32) -> i32 {
    ((i64::from(n) * i64::from(dpi) + 48) / 96) as i32
}

pub(super) fn logical(n: i32, dpi: u32) -> i32 {
    ((i64::from(n) * 96 + i64::from(dpi / 2)) / i64::from(dpi)) as i32
}

pub(super) fn native(r: Rect, dpi: u32) -> RECT {
    RECT { left: px(r.0, dpi), top: px(r.1, dpi), right: px(r.0 + r.2, dpi), bottom: px(r.1 + r.3, dpi) }
}

fn rgb(value: u32) -> u32 {
    (value & 255) << 16 | (value & 65280) | (value >> 16) & 255
}

pub(super) struct ThemeResources {
    dpi: u32,
    dark: bool,
    fonts: RefCell<HashMap<Face, HFONT>>,
    pub brush: HBRUSH,
}

impl ThemeResources {
    pub fn new(dpi: u32, dark: bool) -> Self {
        let mut this = Self { dpi, dark, fonts: RefCell::new(HashMap::new()), brush: null_mut() };
        // SAFETY: we own this brush until the theme is replaced.
        this.brush = unsafe { CreateSolidBrush(this.color(Ink::Well)) };
        this
    }

    pub fn color(&self, ink: Ink) -> u32 {
        use Ink::*;
        let pair = match ink {
            Page => (0xf7f8f9, 0x15191e),
            Rail => (0xedf0f2, 0x0e1116),
            Bar => (0xffffff, 0x101317),
            Well => (0xe6ebef, 0x252b32),
            Key => (0xffffff, 0x3a424b),
            Text => (0x171d22, 0xf4f6f8),
            Muted => (0x52606c, 0xa7b3bf),
            Line => (0xd9e0e4, 0x2e363e),
            Mint => (0xaef66a, 0xaef66a),
            Accent => (0x426d26, 0xaef66a),
            Soft => (0xe4f4d5, 0x222f21),
            Warning => (0x914912, 0xffbd78),
            Info => (0x326287, 0x9cc7e7),
            White => (0xffffff, 0xffffff),
            Night => (0x091420, 0x091420),
            SkyText => (0xdce7ee, 0xdce7ee),
            Good => (0x24724e, 0x94dcb6),
            Hover => (0xdce5ea, 0x313a42),
        };
        rgb(if self.dark { pair.1 } else { pair.0 })
    }

    pub fn font(&self, key: Face) -> HFONT {
        *self.fonts.borrow_mut().entry(key).or_insert_with(|| {
            use Face::*;
            let (height, weight, name) = match key {
                Small => (12, 400, "Microsoft YaHei UI"),
                Body => (14, 400, "Microsoft YaHei UI"),
                Em => (14, 650, "Microsoft YaHei UI"),
                Subhead => (17, 700, "Microsoft YaHei UI"),
                Header => (26, 700, "Microsoft YaHei UI"),
                Hero => (36, 700, "Microsoft YaHei UI"),
                Brand => (20, 900, "Arial Black"),
                Icon => (17, 400, "Segoe MDL2 Assets"),
                Mono => (13, 400, "Consolas"),
                Number => (22, 700, "Segoe UI"),
            };
            // SAFETY: face pointer is valid for the call; handles are kept as
            // long as any UI element using this DPI can draw.
            unsafe {
                CreateFontW(
                    -px(height, self.dpi),
                    0,
                    0,
                    0,
                    weight,
                    (key == Brand) as u32,
                    0,
                    0,
                    DEFAULT_CHARSET.into(),
                    0,
                    0,
                    CLEARTYPE_QUALITY.into(),
                    0,
                    wide(name).as_ptr(),
                )
            }
        })
    }
}

impl Drop for ThemeResources {
    fn drop(&mut self) {
        // SAFETY: the backing DC restores its previous font after each draw.
        unsafe {
            for &font in self.fonts.get_mut().values() {
                DeleteObject(font);
            }
            DeleteObject(self.brush);
        }
    }
}

pub(super) struct Buffer {
    dc: HDC,
    bitmap: HBITMAP,
    old: HGDIOBJ,
    width: i32,
    height: i32,
}

impl Buffer {
    pub fn new(window: HWND, w: i32, h: i32) -> anyhow::Result<Self> {
        // SAFETY: create a compatible memory DC, paired with release/delete
        // on every failure path. Save the previous bitmap for Drop.
        unsafe {
            let dc = GetDC(window);
            anyhow::ensure!(!dc.is_null(), "GetDC failed");
            let mem = CreateCompatibleDC(dc);
            let bm = CreateCompatibleBitmap(dc, w, h);
            ReleaseDC(window, dc);
            if mem.is_null() || bm.is_null() {
                if !mem.is_null() {
                    DeleteDC(mem);
                }
                if !bm.is_null() {
                    DeleteObject(bm);
                }
                anyhow::bail!("cannot allocate launcher back buffer");
            }
            let old = SelectObject(mem, bm);
            Ok(Self { dc: mem, bitmap: bm, old, width: w, height: h })
        }
    }

    pub fn blit(&self, to: HDC) {
        // SAFETY: source bitmap covers the whole requested client region.
        unsafe {
            BitBlt(to, 0, 0, self.width, self.height, self.dc, 0, 0, SRCCOPY);
        }
    }

    pub fn render(&self, layout: &Layout, theme: &ThemeResources) {
        let c = Canvas { dc: self.dc, theme };
        let mut saved = 0;
        for art in &layout.art {
            match art {
                Art::Clip(r) => {
                    let rect = native(*r, theme.dpi);
                    // SAFETY: EndClip restores the clip before drawing the action bar.
                    unsafe {
                        saved = SaveDC(self.dc);
                        if saved != 0 {
                            IntersectClipRect(self.dc, rect.left, rect.top, rect.right, rect.bottom);
                        }
                    }
                }
                Art::EndClip => {
                    if saved != 0 {
                        // SAFETY: saved was returned by SaveDC for this DC.
                        unsafe {
                            RestoreDC(self.dc, saved);
                        }
                        saved = 0;
                    }
                }
                Art::Fill(r, ink, radius) => c.fill(*r, *ink, *radius),
                Art::Text(r, text, font, colour, align) => c.text(*r, text, *font, *colour, *align),
                Art::Skyline(r) => {
                    c.image(*r, skyline::WIDTH, skyline::HEIGHT, skyline::pixels().as_ptr().cast(), true)
                }
                Art::Logo(r) => c.logo(*r),
                Art::Hud(r, w, h, bitmap) => {
                    if bitmap.len() == *w as usize * *h as usize * 4 {
                        c.image(*r, *w as i32, *h as i32, bitmap.as_ptr().cast(), false);
                    }
                }
            }
        }
        // Win32 does not guarantee every child is printed before a parent
        // snapshot is taken. Keep the *resting* control faces in the backing
        // surface too. This also turns normal child repaints into a single
        // blit, with no transient blank text while resizing or changing DPI.
        for widget in &layout.widgets {
            if !matches!(widget.role, Role::Click(..)) {
                continue;
            }
            let r = native(widget.rect, theme.dpi);
            // SAFETY: use local control coordinates within the owned bitmap.
            // SaveDC/RestoreDC keep the origin and clip local to this widget.
            unsafe {
                let saved = SaveDC(self.dc);
                if saved == 0 {
                    continue;
                }
                SetViewportOrgEx(self.dc, r.left, r.top, null_mut());
                IntersectClipRect(self.dc, 0, 0, r.right - r.left, r.bottom - r.top);
                let item = DRAWITEMSTRUCT {
                    hDC: self.dc,
                    rcItem: RECT { left: 0, top: 0, right: r.right - r.left, bottom: r.bottom - r.top },
                    ..Default::default()
                };
                self.control(theme, widget, &item, false);
                RestoreDC(self.dc, saved);
            }
        }
        // SAFETY: finish this thread's batch before exposing the surface.
        unsafe {
            GdiFlush();
        }
    }

    pub fn control(&self, theme: &ThemeResources, widget: &Widget, info: &DRAWITEMSTRUCT, hover: bool) {
        let Role::Click(_, style) = widget.role else { return };
        let Rect(x, y, w, h) = widget.rect;
        let r = Rect(0, 0, w, h);
        let c = Canvas { dc: info.hDC, theme };
        let dpi = theme.dpi;
        let active = info.itemState & ODS_SELECTED != 0;
        let focused = info.itemState & ODS_FOCUS != 0 && info.itemState & ODS_NOFOCUSRECT == 0;
        if info.hDC != self.dc {
            // SAFETY: copy the correctly positioned background and normal face.
            unsafe {
                BitBlt(
                    info.hDC,
                    0,
                    0,
                    info.rcItem.right,
                    info.rcItem.bottom,
                    self.dc,
                    px(x, dpi),
                    px(y, dpi),
                    SRCCOPY,
                );
            }
            if !active && !focused && !hover {
                return;
            }
        }
        use Ink::*;
        use Style::*;
        let enabled = widget.enabled;
        let dim = if enabled { Text } else { Muted };
        let hot = enabled && (hover || active);
        let mut foreground = dim;
        let skin = match style {
            Nav(_, true) | Row(true) => {
                foreground = Accent;
                Some(Soft)
            }
            Nav(_, false) | Link => {
                foreground = Muted;
                hot.then_some(Hover)
            }
            Primary | Play if enabled => {
                foreground = Night;
                Some(if active { Good } else { Mint })
            }
            Chip(true) => {
                foreground = Night;
                Some(Mint)
            }
            Seg(true) => Some(Key),
            Seg(false) | Chip(false) => {
                foreground = Muted;
                Some(if hot { Hover } else { Well })
            }
            Button | Primary | Play | Select => Some(if hot {
                Hover
            } else if widget.background == Well {
                Key
            } else {
                Well
            }),
            Factor(on, _) => {
                if on {
                    foreground = Night;
                    Some(Mint)
                } else if hot {
                    Some(Hover)
                } else if enabled {
                    Some(Key)
                } else {
                    Some(Page)
                }
            }
            Switch(_) | Profile => None,
            _ => hot.then_some(Hover),
        };
        if let Some(bg) = skin {
            c.fill(r, bg, 8);
        }
        let label = &widget.text;
        match style {
            Nav(ch, on) => {
                let space = if w < 85 { w } else { 40 };
                c.text(Rect(0, 0, space, h), &ch.to_string(), Face::Icon, foreground, Align::Centre);
                if w >= 85 {
                    c.text(
                        Rect(space, 0, w - space - 3, h),
                        label,
                        if w < 150 {
                            Face::Small
                        } else if on {
                            Face::Em
                        } else {
                            Face::Body
                        },
                        foreground,
                        Align::Start,
                    );
                }
            }
            Switch(on) => {
                let left = (w - 40) / 2;
                let top = (h - 22) / 2;
                let bg = if !enabled {
                    Line
                } else if on {
                    Mint
                } else {
                    Muted
                };
                c.fill(Rect(left, top, 40, 22), bg, 11);
                c.fill(
                    Rect(left + if on { 21 } else { 3 }, top + 3, 16, 16),
                    if on && enabled {
                        Night
                    } else if !enabled {
                        Muted
                    } else {
                        White
                    },
                    8,
                );
            }
            Select | Row(true) => {
                c.text(Rect(10, 0, w - 31, h), label, Face::Small, foreground, Align::Start);
                c.text(Rect(w - 23, 0, 18, h), "\u{e70d}", Face::Icon, Muted, Align::Centre);
            }
            Open(on) => {
                c.text(
                    Rect(0, 0, 21, h),
                    if on { "\u{e70d}" } else { "\u{e76c}" },
                    Face::Icon,
                    Muted,
                    Align::Centre,
                );
                c.text(Rect(25, 0, w - 25, h), label, Face::Small, foreground, Align::Start);
            }
            Tab(on) => {
                if on {
                    c.fill(Rect(6, h - 3, w - 12, 3), Accent, 3);
                }
                c.text(
                    r,
                    label,
                    if on { Face::Em } else { Face::Body },
                    if on { Text } else { Muted },
                    Align::Centre,
                );
            }
            Factor(on, role) => {
                c.text(Rect(0, 4, w, 36), label, Face::Number, foreground, Align::Centre);
                c.text(Rect(0, 39, w, 20), role, Face::Small, if on { Night } else { Muted }, Align::Centre);
            }
            Profile => {
                c.text(Rect(4, 0, w - 4, h), &format!("{label}  ⌄"), Face::Hero, White, Align::Start);
            }
            Play => c.text(r, &format!("▶  {label}"), Face::Em, foreground, Align::Centre),
            Row(false) => c.text(Rect(8, 0, w - 13, h), label, Face::Body, foreground, Align::Start),
            Link => {
                c.text(Rect(0, 0, w - 4, h), label, Face::Small, if hot { Accent } else { Muted }, Align::End)
            }
            _ => c.text(
                r,
                label,
                if matches!(style, Primary) { Face::Em } else { Face::Small },
                foreground,
                Align::Centre,
            ),
        }
        if focused {
            // SAFETY: borrowed owner-draw DC; the stock brush is never freed.
            unsafe {
                let mut rect = info.rcItem;
                rect.left += 1;
                rect.top += 1;
                rect.bottom -= 1;
                rect.right -= 1;
                let prev =
                    SetDCBrushColor(info.hDC, theme.color(if foreground == Night { Night } else { Accent }));
                FrameRect(info.hDC, &rect, GetStockObject(DC_BRUSH));
                SetDCBrushColor(info.hDC, prev);
            }
        }
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        // SAFETY: deselect before deleting the owned bitmap and DC.
        unsafe {
            SelectObject(self.dc, self.old);
            DeleteObject(self.bitmap);
            DeleteDC(self.dc);
        }
    }
}

struct Canvas<'a> {
    dc: HDC,
    theme: &'a ThemeResources,
}
impl Canvas<'_> {
    fn fill(&self, r: Rect, colour: Ink, radius: i32) {
        let rect = native(r, self.theme.dpi);
        let d = px(radius, self.theme.dpi) * 2;
        // SAFETY: only stock pens/brushes are used and the DC state is restored.
        unsafe {
            let saved = SaveDC(self.dc);
            let brush = GetStockObject(DC_BRUSH);
            SetDCBrushColor(self.dc, self.theme.color(colour));
            if d == 0 {
                FillRect(self.dc, &rect, brush);
            } else {
                SelectObject(self.dc, brush);
                SelectObject(self.dc, GetStockObject(NULL_PEN));
                RoundRect(self.dc, rect.left, rect.top, rect.right + 1, rect.bottom + 1, d, d);
            }
            RestoreDC(self.dc, saved);
        }
    }

    fn text(&self, r: Rect, text: &str, font: Face, ink: Ink, align: Align) {
        if text.is_empty() || r.2 <= 0 {
            return;
        }
        let mut rect = native(r, self.theme.dpi);
        let flags = DT_NOPREFIX
            | DT_END_ELLIPSIS
            | match align {
                Align::Wrap => DT_WORDBREAK,
                Align::Start => DT_VCENTER | DT_SINGLELINE,
                Align::Centre => DT_VCENTER | DT_SINGLELINE | DT_CENTER,
                Align::End => DT_VCENTER | DT_SINGLELINE | DT_RIGHT,
            };
        let text = wide(text);
        // SAFETY: text is NUL terminated, the font is in scope and the caller
        // retains the DC. DT_MODIFYSTRING is never set.
        unsafe {
            let saved = SaveDC(self.dc);
            SelectObject(self.dc, self.theme.font(font));
            SetBkMode(self.dc, TRANSPARENT as i32);
            SetTextColor(self.dc, self.theme.color(ink));
            DrawTextW(self.dc, text.as_ptr(), -1, &mut rect, flags);
            RestoreDC(self.dc, saved);
        }
    }

    fn image(&self, r: Rect, width: i32, height: i32, bits: *const std::ffi::c_void, stretch: bool) {
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..Default::default()
            },
            ..Default::default()
        };
        let rect = native(r, self.theme.dpi);
        let (dw, dh) = if stretch { (rect.right - rect.left, rect.bottom - rect.top) } else { (width, height) };
        // SAFETY: both callers supply a complete width * height BGRX image;
        // height is negative only in the DIB header to select top-down rows.
        unsafe {
            let saved = SaveDC(self.dc);
            SetStretchBltMode(self.dc, HALFTONE);
            SetBrushOrgEx(self.dc, 0, 0, null_mut());
            let crop = if stretch { (width * dh / dw.max(1)).clamp(1, height) } else { height };
            StretchDIBits(
                self.dc,
                rect.left,
                rect.top,
                dw,
                dh,
                0,
                (height - crop) / 2,
                width,
                crop,
                bits,
                &info,
                DIB_RGB_COLORS,
                SRCCOPY,
            );
            RestoreDC(self.dc, saved);
        }
    }

    fn logo(&self, Rect(x, y, w, h): Rect) {
        let points = [(0, 0), (24, 0), (38, 55), (75, 0), (100, 0), (40, 100), (28, 100)].map(|(a, b)| POINT {
            x: px(x + w * a / 100, self.theme.dpi),
            y: px(y + h * b / 100, self.theme.dpi),
        });
        // SAFETY: seven valid points and stock GDI resources.
        unsafe {
            let save = SaveDC(self.dc);
            SelectObject(self.dc, GetStockObject(DC_BRUSH));
            SelectObject(self.dc, GetStockObject(NULL_PEN));
            SetDCBrushColor(self.dc, self.theme.color(Ink::Accent));
            Polygon(self.dc, points.as_ptr(), points.len() as i32);
            RestoreDC(self.dc, save);
        }
    }
}
