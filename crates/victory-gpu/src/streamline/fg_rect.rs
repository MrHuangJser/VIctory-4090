//! The area of the back buffer FSR 3 frame generation works on (FidelityFX's
//! `generationRect`: "the area of the backbuffer that should be used for frame
//! generation in case only a part of the screen is active (e.g. due to movie
//! bars)", `ffx_framegeneration.h`). Off by default: the rectangle is the
//! whole back buffer, as before.
//!
//! - `VICTORY_FG_RECT=<top>,<bottom>`: a fixed rectangle (full width) in
//!   pixels or percent of the display height (`140,940`, `12%,88%`).
//! - `VICTORY_FG_RECT=auto`: the bands at the top and bottom where the
//!   motion vectors are all zero and the depth is one value per row (what a
//!   letterbox leaves in the inputs) are looked for in a copy of both
//!   textures read back two presents later; the rectangle changes only
//!   after [`CONSISTENT`] presents saw the same bands, and goes back to the
//!   whole back buffer at a camera reset.
//! - `VICTORY_FG_BARS_CLEAR=1`: with a rectangle (either), motion vectors
//!   are cleared to zero and depth to far in the rows outside it before the
//!   prepare dispatch (the read-back copy is taken before that).
//!
//! The rectangle is part of the configuration of every present: no context
//! is made again when it changes.

use windows::core::Interface;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

use super::plan::Camera;

/// Presents that must see the same bands before the rectangle follows.
pub(crate) const CONSISTENT: u32 = 8;
/// Rows (of the texture's height, in percent) looked at from each edge.
const SCAN_PERCENT: u32 = 30;
/// Rows of difference two detections may have and still be the same.
const TOLERANCE: u32 = 2;
const SLOTS: usize = 3;

/// Rows `top..bottom` of the display (bottom not included).
pub(crate) type Band = (u32, u32);

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Edge {
    Px(u32),
    Percent(f32),
}

impl Edge {
    fn rows(self, height: u32) -> u32 {
        match self {
            Edge::Px(p) => p.min(height),
            Edge::Percent(p) => ((p / 100.0) * height as f32).round().clamp(0.0, height as f32) as u32,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Mode {
    Off,
    Manual(Edge, Edge),
    Auto,
}

fn edge(text: &str) -> Result<Edge, String> {
    let text = text.trim();
    if let Some(p) = text.strip_suffix('%') {
        let v: f32 = p.trim().parse().map_err(|_| format!("'{text}' is not a percentage"))?;
        if !(0.0..=100.0).contains(&v) {
            return Err(format!("'{text}' is outside 0..100%"));
        }
        Ok(Edge::Percent(v))
    } else {
        text.parse().map(Edge::Px).map_err(|_| format!("'{text}' is not a row count"))
    }
}

/// `VICTORY_FG_RECT`: empty, `0`, `off`: off; `auto`; `<top>,<bottom>`.
pub(crate) fn parse(text: &str) -> Result<Mode, String> {
    let text = text.trim();
    if text.is_empty() || text == "0" || text.eq_ignore_ascii_case("off") {
        return Ok(Mode::Off);
    }
    if text.eq_ignore_ascii_case("auto") {
        return Ok(Mode::Auto);
    }
    let (top, bottom) = text.split_once(',').ok_or("expected auto or <top>,<bottom>")?;
    Ok(Mode::Manual(edge(top)?, edge(bottom)?))
}

/// The band of a manual rectangle on a display `height` rows high; `None`
/// (the whole back buffer) when it is empty or the whole.
pub(crate) fn manual_band(top: Edge, bottom: Edge, height: u32) -> Option<Band> {
    let (t, b) = (top.rows(height), bottom.rows(height));
    (t < b && (t, b) != (0, height)).then_some((t, b))
}

/// Rows of the run of bar rows from the first (or last) row of a texture
/// `height` rows high, looking at most `cap` rows deep. A run that reaches
/// the cap is no bar (the whole picture is as still and flat), and a run of
/// one row is noise.
pub(crate) fn bar_run(is_bar: impl Fn(u32) -> bool, height: u32, from_end: bool, cap: u32) -> u32 {
    let mut n = 0;
    while n < cap.min(height) && is_bar(if from_end { height - 1 - n } else { n }) {
        n += 1;
    }
    if n >= cap || n < 2 { 0 } else { n }
}

/// The detected band, in display rows, from the bar rows found at each edge
/// of the depth and of the motion vectors (each as a count of its texture's
/// rows); both must hold, and rows are rounded in, so the band never takes
/// in a bar row.
pub(crate) fn detected(top: [(u32, u32); 2], bottom: [(u32, u32); 2], display: u32) -> Option<Band> {
    let frac = |runs: [(u32, u32); 2]| runs.iter().map(|&(n, h)| n as f32 / h.max(1) as f32).fold(f32::MAX, f32::min);
    let t = (frac(top) * display as f32).ceil() as u32;
    let b = display.saturating_sub((frac(bottom) * display as f32).ceil() as u32);
    (t < b && (t, b) != (0, display)).then_some((t, b))
}

fn same(a: Option<Band>, b: Option<Band>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => a.0.abs_diff(b.0) <= TOLERANCE && a.1.abs_diff(b.1) <= TOLERANCE,
        _ => false,
    }
}

/// The band in use, which follows what is detected only after it has been
/// the same for [`CONSISTENT`] presents in a row.
#[derive(Default)]
pub(crate) struct Hysteresis {
    active: Option<Band>,
    candidate: Option<Band>,
    seen: u32,
}

impl Hysteresis {
    pub(crate) fn active(&self) -> Option<Band> {
        self.active
    }

    /// One present's detection (`None`: no bars). Whether the band in use changed.
    pub(crate) fn feed(&mut self, seen: Option<Band>) -> bool {
        if same(seen, self.active) {
            self.seen = 0;
            return false;
        }
        if self.seen > 0 && same(seen, self.candidate) {
            self.seen += 1;
        } else {
            self.candidate = seen;
            self.seen = 1;
        }
        if self.seen >= CONSISTENT {
            self.active = self.candidate;
            self.seen = 0;
            return true;
        }
        false
    }

    /// A camera reset: the whole back buffer again, until the bands are seen again.
    pub(crate) fn reset(&mut self) -> bool {
        let changed = self.active.is_some();
        *self = Hysteresis::default();
        changed
    }
}

/// How a texture's texels are read here: bytes per texel, and whether a
/// float's sign bit is to be ignored (-0 is zero).
#[derive(Clone, Copy, Debug, PartialEq)]
enum Texel {
    Half2,
    Snorm2,
    Float2,
    Half4,
    Depth32,
    /// Depth with a stencil plane (D32_FLOAT_S8X24): the depth plane's texels are 4 or 8 bytes
    /// (the footprint says), the depth in the first four.
    Depth32Stencil,
    Depth16,
}

impl Texel {
    /// Bytes of a depth texel that hold the depth.
    fn depth_bytes(self) -> u32 {
        if self == Texel::Depth16 { 2 } else { 4 }
    }
}

fn motion_texel(f: DXGI_FORMAT) -> Option<(Texel, u32)> {
    Some(match f {
        DXGI_FORMAT_R16G16_FLOAT => (Texel::Half2, 4),
        DXGI_FORMAT_R16G16_SNORM | DXGI_FORMAT_R16G16_SINT => (Texel::Snorm2, 4),
        DXGI_FORMAT_R32G32_FLOAT => (Texel::Float2, 8),
        DXGI_FORMAT_R16G16B16A16_FLOAT => (Texel::Half4, 8),
        _ => return None,
    })
}

fn depth_texel(f: DXGI_FORMAT) -> Option<(Texel, u32)> {
    Some(match f {
        DXGI_FORMAT_D32_FLOAT | DXGI_FORMAT_R32_TYPELESS | DXGI_FORMAT_R32_FLOAT => (Texel::Depth32, 4),
        DXGI_FORMAT_R32G8X24_TYPELESS | DXGI_FORMAT_D32_FLOAT_S8X24_UINT | DXGI_FORMAT_R32_FLOAT_X8X24_TYPELESS => (Texel::Depth32Stencil, 4),
        DXGI_FORMAT_D16_UNORM | DXGI_FORMAT_R16_TYPELESS | DXGI_FORMAT_R16_UNORM => (Texel::Depth16, 2),
        _ => return None,
    })
}

fn motion_row_zero(row: &[u8], texel: Texel, bpp: u32) -> bool {
    let u16s = |i: usize| u16::from_le_bytes([row[i], row[i + 1]]);
    let u32s = |i: usize| u32::from_le_bytes([row[i], row[i + 1], row[i + 2], row[i + 3]]);
    row.chunks_exact(bpp as usize).enumerate().all(|(n, _)| {
        let at = n * bpp as usize;
        match texel {
            Texel::Half2 | Texel::Half4 => u16s(at) & 0x7fff == 0 && u16s(at + 2) & 0x7fff == 0,
            Texel::Snorm2 => u16s(at) == 0 && u16s(at + 2) == 0,
            Texel::Float2 => u32s(at) & 0x7fff_ffff == 0 && u32s(at + 4) & 0x7fff_ffff == 0,
            _ => false,
        }
    })
}

/// One value along the whole row: the first `compare` bytes of every texel of `stride` bytes are the same.
fn row_uniform(row: &[u8], stride: u32, compare: u32) -> bool {
    let (stride, compare) = (stride as usize, (compare as usize).min(stride as usize));
    row.len() >= stride && compare > 0 && row.chunks_exact(stride).all(|c| c[..compare] == row[..compare])
}

fn align(v: u64, to: u64) -> u64 {
    v.div_ceil(to) * to
}

/// What one read-back slot holds.
#[derive(Clone, Copy)]
struct Layout {
    depth: (u32, u32, u64, u32, Texel, u32),
    motion: (u32, u32, u64, u32, Texel, u32),
    // (width, height, offset, row pitch, texel, bytes per texel)
    display_height: u32,
}

struct Slot {
    buffer: ID3D12Resource,
    size: u64,
    layout: Option<Layout>,
}

/// The state of the rectangle (in `Live`).
pub(crate) struct Bars {
    mode: Mode,
    clear: bool,
    hysteresis: Hysteresis,
    slots: Vec<Slot>,
    /// Resources replaced while a list may still use them.
    kept: Vec<ID3D12Resource>,
    zero: Option<(ID3D12Resource, u64)>,
    frame: u64,
    /// The band last given, and the one last logged.
    band: Option<Band>,
    logged: Option<Option<Band>>,
}

impl Bars {
    pub(crate) fn new() -> Self {
        let mode = match std::env::var("VICTORY_FG_RECT") {
            Ok(text) => parse(&text).unwrap_or_else(|why| {
                tracing::warn!(value = %text, "VICTORY_FG_RECT ignored: {why}");
                Mode::Off
            }),
            Err(_) => Mode::Off,
        };
        let clear = std::env::var("VICTORY_FG_BARS_CLEAR").is_ok_and(|v| v.trim() == "1");
        if mode != Mode::Off || clear {
            tracing::info!(?mode, clear, "FSR 3 frame generation: generation rectangle switches");
        }
        Bars { mode, clear, hysteresis: Hysteresis::default(), slots: Vec::new(), kept: Vec::new(), zero: None, frame: 0, band: None, logged: None }
    }

    /// The band the configuration names (`None`: the whole back buffer).
    pub(crate) fn band(&self) -> Option<Band> {
        self.band
    }

    /// Logs a change of the band (and the first time, with the texture sizes).
    pub(crate) fn note(&mut self, size: [u32; 2], depth: [u32; 2], motion: [u32; 2]) {
        if self.logged != Some(self.band) {
            let first = self.logged.is_none();
            self.logged = Some(self.band);
            let (top, bottom) = self.band.unwrap_or((0, size[1]));
            tracing::info!(
                depth_size = ?depth,
                motion_size = ?motion,
                back_buffer = ?size,
                generation_rect = ?[0, top, size[0], bottom - top],
                first,
                "FSR 3 frame generation: generation rectangle (left, top, width, height)"
            );
        }
    }

    /// Before the prepare dispatch of a present, into `list`: the band for
    /// the configuration, a copy of the inputs taken for the detection, and
    /// the clearing of the rows outside the band. The textures are in the
    /// D3D12 states given and are left in them.
    pub(crate) fn before_prepare(
        &mut self,
        list: &ID3D12GraphicsCommandList,
        camera: &Camera,
        display: [u32; 2],
        depth: (&ID3D12Resource, u32),
        motion: (&ID3D12Resource, u32),
    ) {
        let Some(host) = crate::host::host() else { return };
        match self.mode {
            Mode::Off => return,
            Mode::Manual(top, bottom) => self.band = manual_band(top, bottom, display[1]),
            Mode::Auto => {
                if camera.reset {
                    self.hysteresis.reset();
                    // (What was copied before the cut says nothing of after it.)
                    self.slots.iter_mut().for_each(|s| s.layout = None);
                } else if let Some(seen) = self.read(display[1]) {
                    self.hysteresis.feed(seen);
                }
                self.band = self.hysteresis.active();
                self.copy(host, list, display[1], camera.depth_inverted(), depth, motion);
            }
        }
        if self.clear && self.band.is_some() {
            self.clear_rows(host, list, display[1], camera.depth_inverted(), depth, motion);
        }
    }

    /// The detection of the copy taken two presents ago: `Some(bands)` (maybe none), or
    /// `None` when there is nothing to read.
    fn read(&mut self, display: u32) -> Option<Option<Band>> {
        let slot = self.slots.get((self.frame as usize + 1) % SLOTS)?;
        let layout = slot.layout?;
        let mut data = std::ptr::null_mut();
        // SAFETY: a read-back buffer; the copy was recorded two presents ago
        // (a copy still running only gives a torn picture, which the
        // hysteresis does not follow).
        let mapped = unsafe { slot.buffer.Map(0, None, Some(&mut data)) };
        if mapped.is_err() || data.is_null() {
            return None;
        }
        // SAFETY: the buffer is `size` bytes and was mapped whole.
        let bytes = unsafe { std::slice::from_raw_parts(data.cast::<u8>(), slot.size as usize) };
        let (dw, dh, doff, dpitch, dtexel, dbpp) = layout.depth;
        let (mw, mh, moff, mpitch, mtexel, mbpp) = layout.motion;
        let depth_row = |y: u32| {
            let at = (doff + u64::from(y) * u64::from(dpitch)) as usize;
            &bytes[at..at + (dw * dbpp) as usize]
        };
        let motion_row = |y: u32| {
            let at = (moff + u64::from(y) * u64::from(mpitch)) as usize;
            &bytes[at..at + (mw * mbpp) as usize]
        };
        let cap = |h: u32| h * SCAN_PERCENT / 100;
        let runs = |from_end: bool| {
            [
                (bar_run(|y| row_uniform(depth_row(y), dbpp, dtexel.depth_bytes()), dh, from_end, cap(dh)), dh),
                (bar_run(|y| motion_row_zero(motion_row(y), mtexel, mbpp), mh, from_end, cap(mh)), mh),
            ]
        };
        let result = detected(runs(false), runs(true), layout.display_height.max(display));
        // SAFETY: mapped above.
        unsafe { slot.buffer.Unmap(0, None) };
        Some(result)
    }

    fn copy(
        &mut self,
        host: &crate::host::Host,
        list: &ID3D12GraphicsCommandList,
        display: u32,
        _inverted: bool,
        depth: (&ID3D12Resource, u32),
        motion: (&ID3D12Resource, u32),
    ) {
        // SAFETY: live textures.
        let (dd, md) = unsafe { (depth.0.GetDesc(), motion.0.GetDesc()) };
        let (Some((dtexel, dbpp_nominal)), Some((mtexel, mbpp))) = (depth_texel(dd.Format), motion_texel(md.Format)) else {
            let (what, format) = if depth_texel(dd.Format).is_none() { ("depth", dd.Format.0) } else { ("motion vector", md.Format.0) };
            once!(warn, depth_format = dd.Format.0, motion_format = md.Format.0, "FSR 3 frame generation: the generation rectangle cannot be looked for: the {what} format {format} is not supported");
            return;
        };
        let layout_of = |desc: &D3D12_RESOURCE_DESC, base: u64| {
            let mut footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
            let (mut total, mut row_bytes) = (0u64, 0u64);
            // SAFETY: a description of a live texture and out values.
            unsafe { host.device.GetCopyableFootprints(desc, 0, 1, base, Some(&mut footprint), None, Some(&mut row_bytes), Some(&mut total)) };
            (footprint, total, row_bytes)
        };
        let (dfoot, dend, drow) = layout_of(&dd, 0);
        let (mfoot, mend, _) = layout_of(&md, align(dend, 512));
        // (The depth plane of a depth-stencil format is 4 bytes a texel in the buffer, or 8: what the footprint says.)
        let dbpp = if dd.Width > 0 && drow >= dd.Width { (drow / dd.Width) as u32 } else { dbpp_nominal };
        let size = align(mend, 512);
        let index = self.frame as usize % SLOTS;
        if self.slots.get(index).is_none_or(|s| s.size != size) {
            let Some(buffer) = host.read_back_buffer(size) else { return };
            let fresh = Slot { buffer, size, layout: None };
            if index < self.slots.len() {
                let old = std::mem::replace(&mut self.slots[index], fresh);
                self.kept.push(old.buffer);
            } else {
                self.slots.resize_with(index, || Slot { buffer: fresh.buffer.clone(), size: 0, layout: None });
                self.slots.push(fresh);
            }
        }
        self.frame += 1;
        let slot = &mut self.slots[index];
        let list7: Option<ID3D12GraphicsCommandList7> = list.cast().ok();
        for (texture, state_u32, foot) in [(depth.0, depth.1, dfoot), (motion.0, motion.1, mfoot)] {
            crate::barriers::bracket_raw(
                list,
                list7.as_ref(),
                texture,
                state_u32,
                crate::barriers::ACCESS_COPY_SOURCE,
                crate::barriers::LAYOUT_COPY_SOURCE,
                false,
                || {
                    // SAFETY: an open list, live resources borrowed for the copy.
                    unsafe {
                        let to = D3D12_TEXTURE_COPY_LOCATION {
                            pResource: std::mem::transmute_copy(&slot.buffer),
                            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: foot },
                        };
                        let from = D3D12_TEXTURE_COPY_LOCATION {
                            pResource: std::mem::transmute_copy(texture),
                            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
                        };
                        list.CopyTextureRegion(&to, 0, 0, 0, &from, None);
                    }
                },
            );
        }
        let entry = |desc: &D3D12_RESOURCE_DESC, f: &D3D12_PLACED_SUBRESOURCE_FOOTPRINT, texel, bpp| {
            (desc.Width as u32, desc.Height, f.Offset, f.Footprint.RowPitch, texel, bpp)
        };
        slot.layout = Some(Layout { depth: entry(&dd, &dfoot, dtexel, dbpp), motion: entry(&md, &mfoot, mtexel, mbpp), display_height: display });
    }

    /// Motion vectors to zero (copied from a buffer nobody wrote) and depth to
    /// far, in the rows outside the band.
    fn clear_rows(
        &mut self,
        host: &crate::host::Host,
        list: &ID3D12GraphicsCommandList,
        display: u32,
        inverted: bool,
        depth: (&ID3D12Resource, u32),
        motion: (&ID3D12Resource, u32),
    ) {
        let Some((top, bottom)) = self.band else { return };
        // SAFETY: live textures.
        let (dd, md) = unsafe { (depth.0.GetDesc(), motion.0.GetDesc()) };
        // Rows of a texture for the display's rows (outward: all of the bar).
        let scale = |h: u32, row: u32, up: bool| {
            let v = u64::from(row) * u64::from(h);
            (if up { v.div_ceil(u64::from(display)) } else { v / u64::from(display) }) as u32
        };
        let tr = |h: u32| (scale(h, top, true), scale(h, bottom, false));
        // Motion vectors.
        if let Some((_, bpp)) = motion_texel(md.Format) {
            let (t, b) = tr(md.Height);
            let (w, h) = (md.Width as u32, md.Height);
            let pitch = align(u64::from(w * bpp), 256);
            let rows = t.max(h - b.min(h)).max(1);
            let need = pitch * u64::from(rows);
            if self.zero.as_ref().is_none_or(|(_, size)| *size < need) {
                if let Some((old, _)) = self.zero.take() {
                    self.kept.push(old);
                }
                self.zero = host.upload_buffer(need).map(|(buffer, _)| (buffer, need));
            }
            if let Some((zero, _)) = &self.zero {
                let src = |rows: u32| D3D12_TEXTURE_COPY_LOCATION {
                    // SAFETY: borrowed for the call.
                    pResource: unsafe { std::mem::transmute_copy(zero) },
                    Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                        PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                            Offset: 0,
                            Footprint: D3D12_SUBRESOURCE_FOOTPRINT { Format: md.Format, Width: w, Height: rows, Depth: 1, RowPitch: pitch as u32 },
                        },
                    },
                };
                let dst = D3D12_TEXTURE_COPY_LOCATION {
                    // SAFETY: borrowed for the call.
                    pResource: unsafe { std::mem::transmute_copy(motion.0) },
                    Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
                };
                let list7: Option<ID3D12GraphicsCommandList7> = list.cast().ok();
                crate::barriers::bracket_raw(
                    list,
                    list7.as_ref(),
                    motion.0,
                    motion.1,
                    crate::barriers::ACCESS_COPY_DEST,
                    crate::barriers::LAYOUT_COPY_DEST,
                    false,
                    || {
                        // SAFETY: an open list; locations of live resources.
                        unsafe {
                            for (y, n) in [(0, t), (b, h - b.min(h))] {
                                if n > 0 {
                                    let from = src(n);
                                    let area = D3D12_BOX { left: 0, top: 0, front: 0, right: w, bottom: n, back: 1 };
                                    list.CopyTextureRegion(&dst, 0, y, 0, &from, Some(&area));
                                }
                            }
                        }
                    },
                );
            }
        }
        // Depth (a depth view of it, when it can be one).
        let view = match dd.Format {
            DXGI_FORMAT_D32_FLOAT | DXGI_FORMAT_R32_TYPELESS => Some(DXGI_FORMAT_D32_FLOAT),
            DXGI_FORMAT_R32G8X24_TYPELESS | DXGI_FORMAT_D32_FLOAT_S8X24_UINT => Some(DXGI_FORMAT_D32_FLOAT_S8X24_UINT),
            DXGI_FORMAT_D16_UNORM | DXGI_FORMAT_R16_TYPELESS => Some(DXGI_FORMAT_D16_UNORM),
            _ => None,
        };
        match view {
            Some(format) if dd.Flags.contains(D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL) => {
                let (t, b) = tr(dd.Height);
                let mut rects = Vec::new();
                if t > 0 {
                    rects.push(RECT { left: 0, top: 0, right: dd.Width as i32, bottom: t as i32 });
                }
                if b < dd.Height {
                    rects.push(RECT { left: 0, top: b as i32, right: dd.Width as i32, bottom: dd.Height as i32 });
                }
                let desc = D3D12_DEPTH_STENCIL_VIEW_DESC {
                    Format: format,
                    ViewDimension: D3D12_DSV_DIMENSION_TEXTURE2D,
                    Flags: D3D12_DSV_FLAG_NONE,
                    Anonymous: D3D12_DEPTH_STENCIL_VIEW_DESC_0 { Texture2D: D3D12_TEX2D_DSV { MipSlice: 0 } },
                };
                let handle = host.dsv(depth.0, Some(&desc));
                let list7: Option<ID3D12GraphicsCommandList7> = list.cast().ok();
                crate::barriers::bracket_raw(
                    list,
                    list7.as_ref(),
                    depth.0,
                    depth.1,
                    crate::barriers::ACCESS_DEPTH_STENCIL_WRITE,
                    crate::barriers::LAYOUT_DEPTH_STENCIL_WRITE,
                    false,
                    || {
                        // SAFETY: an open list; a live depth texture and a view just made.
                        unsafe {
                            if !rects.is_empty() {
                                list.ClearDepthStencilView(
                                    handle,
                                    D3D12_CLEAR_FLAG_DEPTH,
                                    if inverted { 0.0 } else { 1.0 },
                                    0,
                                    Some(&rects),
                                );
                            }
                        }
                    },
                );
            }
            _ => once!(warn, format = dd.Format.0, "FSR 3 frame generation: the depth rows outside the rectangle are not cleared (no depth view possible)"),
        }
        let _ = display;
    }
}

#[cfg(test)]
#[path = "../../tests/unit/streamline/fg_rect.rs"]
mod tests;
