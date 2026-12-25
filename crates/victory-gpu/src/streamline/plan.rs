//! What does not need the library: the switches, which DLSS mode a title's
//! render and output sizes call for, the FidelityFX states and flags as the
//! host and Streamline read them, and the camera constants built from what an
//! upscaling names.

use super::abi;

/// `VICTORY_DLSS_MODE`: the render scale asked for (the title's renderer is
/// patched to it, see the app's `native_1440p::prepare_upscaler`), named as
/// DLSS names its modes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Dlaa,
    Quality,
    Balanced,
    Performance,
    UltraPerformance,
}

impl Mode {
    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name.trim().to_ascii_lowercase().as_str() {
            "dlaa" | "native" => Mode::Dlaa,
            "quality" => Mode::Quality,
            "balanced" => Mode::Balanced,
            "performance" => Mode::Performance,
            "ultraperformance" | "ultra-performance" | "ultra_performance" => Mode::UltraPerformance,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Mode::Dlaa => "dlaa",
            Mode::Quality => "quality",
            Mode::Balanced => "balanced",
            Mode::Performance => "performance",
            Mode::UltraPerformance => "ultraperformance",
        }
    }

    /// The render size over the output size (DLSS's ratios).
    pub fn scale(self) -> f32 {
        match self {
            Mode::Dlaa => 1.0,
            Mode::Quality => 2.0 / 3.0,
            Mode::Balanced => 0.58,
            Mode::Performance => 0.5,
            Mode::UltraPerformance => 1.0 / 3.0,
        }
    }

    /// The FidelityFX quality mode of the same ratio (native AA, quality,
    /// balanced, performance, ultra performance), which the title notes.
    pub fn ffx_mode(self) -> u8 {
        match self {
            Mode::Dlaa => 0,
            Mode::Quality => 1,
            Mode::Balanced => 2,
            Mode::Performance => 3,
            Mode::UltraPerformance => 4,
        }
    }

    /// The `sl::DLSSMode` of the same ratio.
    pub fn sl_mode(self) -> u32 {
        match self {
            Mode::Dlaa => abi::DLSS_DLAA,
            Mode::Quality => abi::DLSS_MAX_QUALITY,
            Mode::Balanced => abi::DLSS_BALANCED,
            Mode::Performance => abi::DLSS_MAX_PERFORMANCE,
            Mode::UltraPerformance => abi::DLSS_ULTRA_PERFORMANCE,
        }
    }

    /// The mode the title has room for. Its memory is laid out for its own
    /// scene size (Series S 1280x720, Series X 2560x1440: 2/3 of the output),
    /// and a larger scene does not fit: its allocator fails on a render
    /// target of that size during loading and stops the title at its
    /// fatal-error break (0x80000003 at +0x2219650, #663, with or without
    /// frame generation): 0x882000 bytes for Series S at 1080p, 0x1fe0000
    /// (3840x2176 R11G11B10) for Series X at 2160p. DLAA's scene is the
    /// output's full size, so it runs only where that is no larger than the
    /// title's own (`full_size_fits`: Series X with the 1440p output), and
    /// at Quality's scale (the title's own, 2/3) everywhere else.
    pub fn for_scene(self, full_size_fits: bool) -> Self {
        if !full_size_fits && self == Mode::Dlaa { Mode::Quality } else { self }
    }

    /// The render size the title makes of `output` at this scale (it
    /// truncates, as the title's own sizing code does).
    pub fn render_size(self, output: [u32; 2]) -> [u32; 2] {
        output.map(|v| (v as f32 * self.scale()) as u32)
    }

    /// The mode whose scene for `output` is `size` (within a pixel), if one is.
    pub fn of_size(size: [u32; 2], output: [u32; 2]) -> Option<Self> {
        [Mode::Dlaa, Mode::Quality, Mode::Balanced, Mode::Performance, Mode::UltraPerformance]
            .into_iter()
            .find(|m| m.render_size(output).iter().zip(size).all(|(a, b)| a.abs_diff(b) <= 1))
    }

    /// This mode, or the one the console's title takes in its place: on
    /// Series S, DLAA is quality. The Series S title renders its scene at
    /// 1280x720 for its 1920x1080 picture (quality's scale). With the scene
    /// at DLAA's 1920x1080 it stops on a check during the boot screens
    /// (0x80000003 at +0x2219650), its registers there the same each time
    /// (a 0x882000-byte request, 64 KiB aligned), whether DLSS asked for
    /// that scale or frame generation alone kept the scene at the picture's
    /// size: issues #308, #331, #663, #707 and #710, with and without FSR 3
    /// frame generation (#663's same start at quality went on).
    pub fn on_console(self, series_s: bool) -> Self {
        if series_s && self == Mode::Dlaa { Mode::Quality } else { self }
    }
}

/// The one render size DLSS answered for every mode, if it answered the same for all.
/// A driver-side DLSS override (the NVIDIA App's) does that: on an RTX 3060 with the
/// override at ultra performance, 640x360 for a 1920x1080 output, as optimal, minimum
/// and maximum alike, so no other scene size is taken.
pub fn one_size_for_all(sizes: &[(u32, Option<[u32; 2]>)]) -> Option<[u32; 2]> {
    let first = sizes.first()?.1?;
    (sizes.len() > 1 && sizes.iter().all(|s| s.1 == Some(first))).then_some(first)
}

/// `VICTORY_DLSS_PRESET=auto`: not a `sl::DLSSPreset` but a promise to name
/// one per the mode actually taken ([`resolve`]).
pub const AUTO: u32 = u32::MAX;

/// `VICTORY_DLSS_PRESET`: the DLSS Super Resolution model for every mode
/// (`sl::DLSSPreset`), or [`AUTO`] to pick per mode and GPU FP8 capability.
/// Deprecated A–D presets are intentionally rejected.
pub fn preset(name: &str) -> Option<u32> {
    Some(match name.trim().to_ascii_lowercase().as_str() {
        "" | "default" => 0,
        "auto" | "recommended" => AUTO,
        "e" => 5,
        "f" => 6,
        "j" => 10,
        "k" => 11,
        "l" => 12,
        "m" => 13,
        _ => return None,
    })
}

/// Whether an adapter lacks native FP8 tensor acceleration (RTX 20 / RTX 30
/// and older). Only Ada (RTX 40) and Blackwell (RTX 50) have native FP8 where
/// DLSS 4.5 presets `M` and `L` run at full speed.
pub fn without_fp8_adapter(vendor_id: u32, desc: &str) -> bool {
    if vendor_id != 0x10DE {
        return true;
    }
    let lower = desc.trim_end_matches('\0').to_ascii_lowercase();
    if lower.contains("rtx") {
        for word in lower.split_ascii_whitespace() {
            match word {
                "blackwell" | "ada" => return false,
                "quadro" => return true,
                _ => {}
            }
        }
    }
    let compact = lower.replace(' ', "");
    !(compact.contains("rtx40") || compact.contains("rtx50"))
}

/// The model to hand to Streamline for `mode` (`sl::DLSSMode`), taking into
/// account whether the card lacks native FP8 (`without_fp8`):
/// - explicit presets (`asked != AUTO`) are preserved verbatim;
/// - [`AUTO`] on native-FP8 cards (RTX 40/50) selects `M` (13) for Performance,
///   `L` (12) for Ultra Performance, and `K` (11) for Quality / Balanced / DLAA;
/// - [`AUTO`] on pre-FP8 cards (RTX 20/30) locks to `K` (11) to avoid slow FP8
///   emulation on `M`/`L`.
pub fn resolve_for(asked: u32, mode: u32, without_fp8: bool) -> u32 {
    if asked != AUTO {
        return asked;
    }
    if without_fp8 {
        return 11;
    }
    match mode {
        abi::DLSS_MAX_PERFORMANCE => 13,
        abi::DLSS_ULTRA_PERFORMANCE => 12,
        _ => 11,
    }
}

/// The model to hand to Streamline for `mode` (`sl::DLSSMode`), assuming a
/// native-FP8 card (`without_fp8 = false`). Callers with adapter info should
/// prefer [`resolve_for`].
pub fn resolve(asked: u32, mode: u32) -> u32 {
    resolve_for(asked, mode, false)
}

/// Reserved parser for independent DLSS Ray Reconstruction presets
/// (`VICTORY_DLSS_RR_PRESET`, consumed by Wave R4 RR integration).
#[allow(dead_code)]
pub fn rr_preset(name: &str) -> Option<u32> {
    Some(match name.trim().to_ascii_lowercase().as_str() {
        "" | "default" | "auto" => 0,
        "d" => 4,
        "e" => 5,
        "f" => 6,
        _ => return None,
    })
}

/// Human-readable name for a DLSS Ray Reconstruction preset number.
#[allow(dead_code)]
pub fn rr_preset_name(asked: u32) -> &'static str {
    match asked {
        0 => "default",
        4 => "d",
        5 => "e",
        6 => "f",
        _ => "?",
    }
}

/// What the log calls a preset number: the letter the variable takes.
pub fn preset_name(asked: u32) -> &'static str {
    match asked {
        0 => "default",
        5 => "e",
        6 => "f",
        10 => "j",
        11 => "k",
        12 => "l",
        13 => "m",
        AUTO => "auto",
        _ => "?",
    }
}

/// The name of a `sl::DLSSMode`.
pub fn sl_mode_name(mode: u32) -> &'static str {
    match mode {
        abi::DLSS_OFF => "off",
        abi::DLSS_MAX_PERFORMANCE => "performance",
        abi::DLSS_BALANCED => "balanced",
        abi::DLSS_MAX_QUALITY => "quality",
        abi::DLSS_ULTRA_PERFORMANCE => "ultra performance",
        abi::DLSS_ULTRA_QUALITY => "ultra quality",
        abi::DLSS_DLAA => "DLAA",
        _ => "?",
    }
}

/// The DLSS modes tried for a render size, largest render size first.
pub const MODES: [u32; 6] = [
    abi::DLSS_DLAA,
    abi::DLSS_ULTRA_QUALITY,
    abi::DLSS_MAX_QUALITY,
    abi::DLSS_BALANCED,
    abi::DLSS_MAX_PERFORMANCE,
    abi::DLSS_ULTRA_PERFORMANCE,
];

/// The DLSS mode for a title that renders `render` for an output of
/// `output`: of the modes whose optimal render size (`optimal`, from the
/// library) holds `render` (DLSS makes its feature for that size and takes
/// smaller ones as a sub-rectangle), the one with the smallest.
pub fn pick_mode(render: [u32; 2], output: [u32; 2], optimal: impl Fn(u32) -> Option<[u32; 2]>) -> Option<u32> {
    if render[0] == 0 || render[1] == 0 || render[0] > output[0] || render[1] > output[1] {
        return None;
    }
    MODES
        .iter()
        .filter_map(|&mode| optimal(mode).map(|size| (mode, size)))
        .filter(|&(_, size)| size[0] >= render[0] && size[1] >= render[1] && size[0] <= output[0] && size[1] <= output[1])
        .min_by_key(|&(_, size)| u64::from(size[0]) * u64::from(size[1]))
        .map(|(mode, _)| mode)
}

// FidelityFX API upscale flags (`FFX_UPSCALE_ENABLE_*`).
pub const FFX_HIGH_DYNAMIC_RANGE: u32 = 1 << 0;
pub const FFX_DISPLAY_RESOLUTION_MOTION_VECTORS: u32 = 1 << 1;
pub const FFX_MOTION_VECTORS_JITTER_CANCELLATION: u32 = 1 << 2;
pub const FFX_DEPTH_INVERTED: u32 = 1 << 3;
pub const FFX_DEPTH_INFINITE: u32 = 1 << 4;
pub const FFX_AUTO_EXPOSURE: u32 = 1 << 5;

/// A FidelityFX resource state as the host resource state it means (as the
/// PC backend reads it); `None` for generic read and indirect arguments,
/// which a texture DLSS reads cannot be in. (From DexNom's `fidelityfx.rs`.)
pub fn host_state(state: u32) -> Option<u32> {
    Some(match state {
        0x1 | 0x80 => 0,  // common, present
        0x2 => 0x8,       // unordered access
        0x4 => 0x40,      // compute read
        0x8 => 0x80,      // pixel read
        0xc => 0xc0,      // both
        0x10 => 0x800,    // copy source
        0x20 => 0x400,    // copy destination
        0x100 => 0x4,     // render target
        0x200 => 0x10,    // depth write
        _ => return None, // generic read, indirect arguments
    })
}

/// The host state DLSS is told an input is in: the one the title gave, or,
/// where that cannot be a texture's, shader resource.
pub fn input_state(ffx_state: u32) -> u32 {
    host_state(ffx_state).filter(|&s| s != 0x800 && s != 0x400 && s != 0).unwrap_or(0xc0)
}

/// The host state DLSS is told the output is in: the one the title gave if
/// that is unordered access, else unordered access.
pub fn output_state(ffx_state: u32) -> u32 {
    host_state(ffx_state).filter(|&s| s == 0x8).unwrap_or(0x8)
}

/// What an upscaling says of the camera, and of how to read its inputs.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Camera {
    pub jitter: [f32; 2],
    /// Multiplies the motion vectors into render pixels (FidelityFX).
    pub motion_scale: [f32; 2],
    pub render: [u32; 2],
    pub output: [u32; 2],
    pub near: f32,
    pub far: f32,
    pub fov_y: f32,
    pub reset: bool,
    /// The context's creation flags (`FFX_*` above).
    pub flags: u32,
}

impl Camera {
    pub fn depth_inverted(&self) -> bool {
        self.flags & FFX_DEPTH_INVERTED != 0
    }

    pub fn display_motion_vectors(&self) -> bool {
        self.flags & FFX_DISPLAY_RESOLUTION_MOTION_VECTORS != 0
    }

    /// The camera with its nearer plane as the near one. FidelityFX takes
    /// the two distances in either order (its upscaler reads the smaller as
    /// the near plane and lets the inverted-depth flag say which end of the
    /// depth range it is), and the title, whose depth is inverted, names the
    /// far plane first (near 10000, far 0.15 in the first dispatch of
    /// 2026-11-26). Streamline's constants name them as they are.
    pub fn planes_in_order(&self) -> Camera {
        let mut camera = *self;
        if self.near > self.far && self.far > 0.0 {
            (camera.near, camera.far) = (self.far, self.near);
        }
        camera
    }

    /// The size the motion vectors cover.
    pub fn motion_size(&self) -> [u32; 2] {
        if self.display_motion_vectors() { self.output } else { self.render }
    }

    /// Streamline's motion vector scale: it multiplies by the render size
    /// itself before handing the scale to DLSS, which then gets FidelityFX's
    /// scale back.
    pub fn mvec_scale(&self, multiplier: [f32; 2]) -> [f32; 2] {
        let size = self.motion_size();
        [0, 1].map(|i| self.motion_scale[i] * multiplier[i] / size[i].max(1) as f32)
    }

    /// The common constants of a frame. The title names no camera matrices:
    /// the projection is made of the field of view, the aspect and the depth
    /// range it gives; camera motion is in the motion vectors, so the
    /// clip-to-previous-clip matrices stay the identity and the camera stands
    /// at the origin looking down +z.
    pub fn constants(&self, jitter_multiplier: [f32; 2], mvec_multiplier: [f32; 2]) -> abi::Constants {
        let aspect = self.render[0].max(1) as f32 / self.render[1].max(1) as f32;
        let view_to_clip = projection(self.near, self.far, self.fov_y, aspect, self.depth_inverted());
        let clip_to_view = invert(&view_to_clip).unwrap_or(IDENTITY);
        abi::Constants {
            base: abi::BaseStructure::new(abi::CONSTANTS, 2),
            camera_view_to_clip: view_to_clip,
            clip_to_camera_view: clip_to_view,
            clip_to_lens_clip: IDENTITY,
            clip_to_prev_clip: IDENTITY,
            prev_clip_to_clip: IDENTITY,
            jitter_offset: [self.jitter[0] * jitter_multiplier[0], self.jitter[1] * jitter_multiplier[1]],
            mvec_scale: self.mvec_scale(mvec_multiplier),
            camera_pinhole_offset: [0.0, 0.0],
            camera_pos: [0.0, 0.0, 0.0],
            camera_up: [0.0, 1.0, 0.0],
            camera_right: [1.0, 0.0, 0.0],
            camera_fwd: [0.0, 0.0, 1.0],
            camera_near: self.near,
            camera_far: self.far,
            camera_fov: self.fov_y,
            camera_aspect_ratio: aspect,
            motion_vectors_invalid_value: 0.0,
            depth_inverted: abi::boolean(self.depth_inverted()),
            camera_motion_included: abi::TRUE,
            motion_vectors_3d: abi::FALSE,
            reset: abi::boolean(self.reset),
            orthographic_projection: abi::FALSE,
            motion_vectors_dilated: abi::FALSE,
            motion_vectors_jittered: abi::boolean(self.flags & FFX_MOTION_VECTORS_JITTER_CANCELLATION != 0),
            min_relative_linear_depth_object_separation: 40.0,
        }
    }
}

pub const IDENTITY: abi::Float4x4 = [[1.0, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0], [0.0, 0.0, 0.0, 1.0]];

/// A left-handed perspective projection in Streamline's layout (row vectors,
/// rows as stored): depth 0 at `near` and 1 at `far`, or reversed; a far
/// plane past 1e30 (or not finite) is at infinity. Degenerate inputs give
/// the identity.
pub fn projection(near: f32, far: f32, fov_y: f32, aspect: f32, inverted: bool) -> abi::Float4x4 {
    if !(near > 0.0 && fov_y > 0.0 && fov_y < std::f32::consts::PI && aspect > 0.0) || near.is_nan() {
        return IDENTITY;
    }
    let y = 1.0 / (fov_y * 0.5).tan();
    let x = y / aspect;
    let infinite = !far.is_finite() || far > 1e30 || far <= near;
    let (a, b) = match (infinite, inverted) {
        (false, false) => (far / (far - near), -near * far / (far - near)),
        (false, true) => (near / (near - far), far * near / (far - near)),
        (true, false) => (1.0, -near),
        (true, true) => (0.0, near),
    };
    [[x, 0.0, 0.0, 0.0], [0.0, y, 0.0, 0.0], [0.0, 0.0, a, 1.0], [0.0, 0.0, b, 0.0]]
}

/// A 4x4 inverse by cofactors; `None` if singular.
pub fn invert(m: &abi::Float4x4) -> Option<abi::Float4x4> {
    let a: [f64; 16] = std::array::from_fn(|i| f64::from(m[i / 4][i % 4]));
    let mut inv = [0f64; 16];
    inv[0] = a[5] * a[10] * a[15] - a[5] * a[11] * a[14] - a[9] * a[6] * a[15] + a[9] * a[7] * a[14] + a[13] * a[6] * a[11]
        - a[13] * a[7] * a[10];
    inv[4] = -a[4] * a[10] * a[15] + a[4] * a[11] * a[14] + a[8] * a[6] * a[15] - a[8] * a[7] * a[14] - a[12] * a[6] * a[11]
        + a[12] * a[7] * a[10];
    inv[8] = a[4] * a[9] * a[15] - a[4] * a[11] * a[13] - a[8] * a[5] * a[15] + a[8] * a[7] * a[13] + a[12] * a[5] * a[11]
        - a[12] * a[7] * a[9];
    inv[12] = -a[4] * a[9] * a[14] + a[4] * a[10] * a[13] + a[8] * a[5] * a[14] - a[8] * a[6] * a[13] - a[12] * a[5] * a[10]
        + a[12] * a[6] * a[9];
    inv[1] = -a[1] * a[10] * a[15] + a[1] * a[11] * a[14] + a[9] * a[2] * a[15] - a[9] * a[3] * a[14] - a[13] * a[2] * a[11]
        + a[13] * a[3] * a[10];
    inv[5] = a[0] * a[10] * a[15] - a[0] * a[11] * a[14] - a[8] * a[2] * a[15] + a[8] * a[3] * a[14] + a[12] * a[2] * a[11]
        - a[12] * a[3] * a[10];
    inv[9] = -a[0] * a[9] * a[15] + a[0] * a[11] * a[13] + a[8] * a[1] * a[15] - a[8] * a[3] * a[13] - a[12] * a[1] * a[11]
        + a[12] * a[3] * a[9];
    inv[13] = a[0] * a[9] * a[14] - a[0] * a[10] * a[13] - a[8] * a[1] * a[14] + a[8] * a[2] * a[13] + a[12] * a[1] * a[10]
        - a[12] * a[2] * a[9];
    inv[2] = a[1] * a[6] * a[15] - a[1] * a[7] * a[14] - a[5] * a[2] * a[15] + a[5] * a[3] * a[14] + a[13] * a[2] * a[7]
        - a[13] * a[3] * a[6];
    inv[6] = -a[0] * a[6] * a[15] + a[0] * a[7] * a[14] + a[4] * a[2] * a[15] - a[4] * a[3] * a[14] - a[12] * a[2] * a[7]
        + a[12] * a[3] * a[6];
    inv[10] = a[0] * a[5] * a[15] - a[0] * a[7] * a[13] - a[4] * a[1] * a[15] + a[4] * a[3] * a[13] + a[12] * a[1] * a[7]
        - a[12] * a[3] * a[5];
    inv[14] = -a[0] * a[5] * a[14] + a[0] * a[6] * a[13] + a[4] * a[1] * a[14] - a[4] * a[2] * a[13] - a[12] * a[1] * a[6]
        + a[12] * a[2] * a[5];
    inv[3] = -a[1] * a[6] * a[11] + a[1] * a[7] * a[10] + a[5] * a[2] * a[11] - a[5] * a[3] * a[10] - a[9] * a[2] * a[7]
        + a[9] * a[3] * a[6];
    inv[7] = a[0] * a[6] * a[11] - a[0] * a[7] * a[10] - a[4] * a[2] * a[11] + a[4] * a[3] * a[10] + a[8] * a[2] * a[7]
        - a[8] * a[3] * a[6];
    inv[11] = -a[0] * a[5] * a[11] + a[0] * a[7] * a[9] + a[4] * a[1] * a[11] - a[4] * a[3] * a[9] - a[8] * a[1] * a[7]
        + a[8] * a[3] * a[5];
    inv[15] = a[0] * a[5] * a[10] - a[0] * a[6] * a[9] - a[4] * a[1] * a[10] + a[4] * a[2] * a[9] + a[8] * a[1] * a[6]
        - a[8] * a[2] * a[5];
    let det = a[0] * inv[0] + a[1] * inv[4] + a[2] * inv[8] + a[3] * inv[12];
    if det.abs() < 1e-30 || !det.is_finite() {
        return None;
    }
    Some(std::array::from_fn(|r| std::array::from_fn(|c| (inv[r * 4 + c] / det) as f32)))
}

/// `"x,y"` as two multipliers (`VICTORY_DLSS_JITTER`, `VICTORY_DLSS_MV`):
/// what a run may have to flip; unset or malformed is `[1, 1]`.
pub fn pair(value: Option<&str>) -> [f32; 2] {
    let Some(value) = value else { return [1.0, 1.0] };
    let mut parts = value.split(',').map(|p| p.trim().parse::<f32>());
    match (parts.next(), parts.next(), parts.next()) {
        (Some(Ok(x)), Some(Ok(y)), None) if x.is_finite() && y.is_finite() => [x, y],
        _ => [1.0, 1.0],
    }
}

#[cfg(test)]
#[path = "../../tests/unit/streamline/plan.rs"]
mod tests;
