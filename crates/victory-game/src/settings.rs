//! Hidden engine graphics settings inside the title's `0x6F8`-byte settings
//! block (`frame_settings_mgr_apply` / `frame_settings_mgr_needs_update`).
//!
//! Console builds have no UI menu for the ~88 PC/engine quality fields stored
//! inside the system graphics (`+0x460`), advanced graphics (`+0x4E0`), and
//! video (`+0x628`) sub-blocks. Output resolution (`+0x654/+0x658`) and frame
//! rate (`+0x660`) remain owned by VIctory's launcher, `native_1440p`, and
//! `frame_rate`; this module exposes all 88 remaining title graphics fields
//! with full Larp `settings.ini` compatibility (including all 21 renamed
//! legacy key aliases), curated presets (`Default`, `Performance`, `High`,
//! `Ultra` with inverted-semantics fields set correctly), comment-preserving
//! INI persistence, and safe boot-time + opt-in live hot-reload hooks.

pub mod ini;
pub mod runtime;

/// Byte length of the title's settings block passed to `frame_settings_mgr_apply`.
pub const BLOCK_SIZE: usize = 0x6F8;

/// Storage representation of a field inside the `0x6F8`-byte settings block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldKind {
    /// One byte (`0` or `1`).
    Bool,
    U32,
    I32,
    F32,
}

impl FieldKind {
    /// Width of the field in bytes.
    pub const fn byte_len(self) -> usize {
        match self {
            Self::Bool => 1,
            Self::U32 | Self::I32 | Self::F32 => 4,
        }
    }
}

/// When a live runtime modification takes effect inside the title.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplyWhen {
    /// Applied immediately on the next settings manager update without tearing
    /// down render targets or the alias pool.
    Now,
    /// Triggers the title's frame reset (rebuilding render targets and alias
    /// pool callbacks) if applied mid-run; always applied cleanly at boot.
    Reset,
}

/// Logical section in `settings.ini` (matches Larp's `[picture]` / `[untested]`
/// layout so files can be shared directly between tools).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IniSection {
    Picture,
    Untested,
}

impl IniSection {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Picture => "picture",
            Self::Untested => "untested",
        }
    }
}

/// Functional grouping used by presets, docs, and the GUI launcher.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Category {
    Shadows,
    LightingGi,
    RayTracing,
    Volumetrics,
    Water,
    TexturesLod,
    WorldDetail,
    PostFxDisplay,
    Experimental,
}

impl Category {
    /// All categories in display order.
    pub const ALL: [Self; 9] = [
        Self::Shadows,
        Self::LightingGi,
        Self::RayTracing,
        Self::Volumetrics,
        Self::Water,
        Self::TexturesLod,
        Self::WorldDetail,
        Self::PostFxDisplay,
        Self::Experimental,
    ];
}

/// One selectable value of a hidden graphics setting.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Choice {
    pub text: &'static str,
    pub value: f64,
}

/// Descriptor for one field inside the title's `0x6F8`-byte settings block.
#[derive(Debug, Clone, Copy)]
pub struct GfxSetting {
    /// Canonical INI key (matches Larp's current key naming).
    pub key: &'static str,
    pub section: IniSection,
    pub category: Category,
    pub label: &'static str,
    pub about: &'static str,
    /// Byte offset inside the `0x6F8`-byte settings block.
    pub offset: usize,
    pub kind: FieldKind,
    pub choices: &'static [Choice],
    pub when: ApplyWhen,
    /// True for fields where smaller numbers produce *higher* visual quality
    /// (`decoration_texture_shift`, `lens_flares_screen_res_div_exponent`,
    /// `small_cull_threshold`).
    pub inverted: bool,
}

impl GfxSetting {
    /// Parses a user/INI value string into a choice index:
    /// - `Some(None)` for `"default"` (leave the title's own value)
    /// - `Some(Some(idx))` for a matching choice label or numeric value
    /// - `None` if unrecognised.
    pub fn parse_value(&self, raw: &str) -> Option<Option<usize>> {
        let trimmed = raw.trim();
        if trimmed.eq_ignore_ascii_case("default") || trimmed.is_empty() {
            return Some(None);
        }
        if let Some(i) = self
            .choices
            .iter()
            .position(|c| c.text.eq_ignore_ascii_case(trimmed))
        {
            return Some(Some(i));
        }
        let n = trimmed.parse::<f64>().ok()?;
        if !n.is_finite() {
            return None;
        }
        self.choices
            .iter()
            .position(|c| (c.value - n).abs() < 1e-4)
            .map(Some)
    }

    /// Formats a raw numeric value read from the settings block using the
    /// matching choice text when possible.
    pub fn format_number(&self, value: f64) -> String {
        if let Some(c) = self.choices.iter().find(|c| (c.value - value).abs() < 1e-4) {
            return c.text.to_owned();
        }
        let s = format!("{value:.3}");
        s.trim_end_matches('0').trim_end_matches('.').to_owned()
    }
}

/// Curated quality presets over the hidden engine settings block.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum GfxPreset {
    /// Leave every field at the console build's stock default (only explicit
    /// `settings.ini` entries take effect).
    #[default]
    Default,
    /// Lower shadow, GI, RT, volumetric, water, and LOD distance load to
    /// maximise frame rate on mid-range GPUs.
    Performance,
    /// High PC-grade preset: quality levels at `high`, extended LOD/texture
    /// distances, and full-res decoration/lens-flare targets.
    High,
    /// Maximum PC benchmark preset (RTX 4090 / 5090): quality levels at
    /// `ultra` (keeping `global_illumination_quality` at `high` to avoid flat
    /// turquoise harbour water and 2-frame storefront GI blackouts, and
    /// `volumetrics_raymarch_resolution_unclamped` at `off` to avoid geometry
    /// stretching/character blackout under full-Ultra load), 2048x1024 water
    /// reflections, maximum LOD/texture scales, stock `custom` (`4`) preserved
    /// for `volumetrics_quality`/`water_quality`, and inverted fields set to `0`.
    /// Leaves risky/host-noop switches (`map_msaa`, `async_compute_enabled`,
    /// `transfer_queues_enabled`, `vrs_enabled`, `taa`) at `default`.
    Ultra,
}

impl GfxPreset {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "default" | "stock" | "console" | "custom" => Some(Self::Default),
            "performance" | "perf" | "low" => Some(Self::Performance),
            "high" => Some(Self::High),
            "ultra" | "max" | "extreme" => Some(Self::Ultra),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Performance => "performance",
            Self::High => "high",
            Self::Ultra => "ultra",
        }
    }

    /// Returns `(key, value_text)` pairs defined by this preset.
    pub const fn overrides(self) -> &'static [(&'static str, &'static str)] {
        match self {
            Self::Default => &[],
            Self::Performance => PRESET_PERFORMANCE,
            Self::High => PRESET_HIGH,
            Self::Ultra => PRESET_ULTRA,
        }
    }
}

const fn c(text: &'static str, value: f64) -> Choice {
    Choice { text, value }
}

const SWITCH: &[Choice] = &[c("off", 0.0), c("on", 1.0)];
const QUALITY: &[Choice] = &[
    c("low", 0.0),
    c("medium", 1.0),
    c("high", 2.0),
    c("ultra", 3.0),
];
/// Quality tier plus `custom` (`4`), the stock Series X value for
/// `volumetrics_quality` and `water_quality` (delegating to sub-knobs).
const QUALITY_OR_CUSTOM: &[Choice] = &[
    c("low", 0.0),
    c("medium", 1.0),
    c("high", 2.0),
    c("ultra", 3.0),
    c("custom", 4.0),
];
const STEP_0_3: &[Choice] = &[c("0", 0.0), c("1", 1.0), c("2", 2.0), c("3", 3.0)];
const STEP_0_4: &[Choice] = &[
    c("0", 0.0),
    c("1", 1.0),
    c("2", 2.0),
    c("3", 3.0),
    c("4", 4.0),
];
const SCALE_025_4: &[Choice] = &[
    c("0.25", 0.25),
    c("0.5", 0.5),
    c("0.75", 0.75),
    c("1", 1.0),
    c("1.5", 1.5),
    c("2", 2.0),
    c("4", 4.0),
];
const GAMMA_CHOICES: &[Choice] = &[
    c("0", 0.0), c("1", 1.0), c("2", 2.0), c("3", 3.0), c("4", 4.0), c("5", 5.0),
    c("6", 6.0), c("7", 7.0), c("8", 8.0), c("9", 9.0), c("10", 10.0), c("11", 11.0),
    c("12", 12.0), c("13", 13.0), c("14", 14.0), c("15", 15.0), c("16", 16.0), c("17", 17.0),
    c("18", 18.0), c("19", 19.0), c("20", 20.0), c("21", 21.0), c("22", 22.0), c("23", 23.0),
    c("24", 24.0), c("25", 25.0), c("26", 26.0), c("27", 27.0), c("28", 28.0), c("29", 29.0),
    c("30", 30.0),
];

#[allow(clippy::too_many_arguments)]
const fn setting(
    key: &'static str,
    section: IniSection,
    category: Category,
    label: &'static str,
    about: &'static str,
    offset: usize,
    kind: FieldKind,
    choices: &'static [Choice],
    when: ApplyWhen,
    inverted: bool,
) -> GfxSetting {
    GfxSetting {
        key,
        section,
        category,
        label,
        about,
        offset,
        kind,
        choices,
        when,
        inverted,
    }
}

/// All 88 hidden graphics settings inside the title's `0x6F8`-byte settings block.
///
/// Output resolution (`+0x654/+0x658`) and frame-rate cap (`+0x660`) are
/// intentionally excluded because VIctory owns them via the launcher,
/// `native_1440p`, and `victory_loader::frame_rate`.
pub const SETTINGS: &[GfxSetting] = &[
    // ---- [picture]: verified renderer settings ----
    setting(
        "scaling_mode",
        IniSection::Picture,
        Category::PostFxDisplay,
        "Render scale (title's)",
        "The title's own render size ratio; ignored while DLSS/FSR upscales.",
        0x594,
        FieldKind::I32,
        &[
            c("1/1", 0.0),
            c("1/2", 1.0),
            c("2/3", 2.0),
            c("3/4", 3.0),
            c("4/5", 4.0),
            c("5/6", 5.0),
            c("7/8", 6.0),
            c("9/10", 7.0),
            c("11/12", 8.0),
            c("14/15", 9.0),
            c("29/30", 10.0),
        ],
        ApplyWhen::Reset,
        false,
    ),
    setting(
        "taa",
        IniSection::Picture,
        Category::PostFxDisplay,
        "Temporal anti-aliasing",
        "The title's own temporal AA (0 off, 1-2 on). Leave at default under DLSS.",
        0x4CC,
        FieldKind::I32,
        &[c("0", 0.0), c("1", 1.0), c("2", 2.0)],
        ApplyWhen::Reset,
        false,
    ),
    setting(
        "motion_blur",
        IniSection::Picture,
        Category::PostFxDisplay,
        "Motion blur",
        "Enables or disables the title's camera/object motion blur.",
        0x56C,
        FieldKind::Bool,
        SWITCH,
        ApplyWhen::Reset,
        false,
    ),
    setting(
        "motion_blur_limit",
        IniSection::Picture,
        Category::PostFxDisplay,
        "Motion blur limit",
        "Maximum blur trail length in pixels (stock default: 16).",
        0x570,
        FieldKind::F32,
        &[
            c("4", 4.0),
            c("8", 8.0),
            c("12", 12.0),
            c("16", 16.0),
            c("24", 24.0),
            c("32", 32.0),
        ],
        ApplyWhen::Now,
        false,
    ),
    setting(
        "motion_blur_scale",
        IniSection::Picture,
        Category::PostFxDisplay,
        "Motion blur scale",
        "Strength multiplier on motion blur length (stock default: 1).",
        0x574,
        FieldKind::F32,
        &[
            c("0.25", 0.25),
            c("0.5", 0.5),
            c("0.75", 0.75),
            c("1", 1.0),
            c("1.5", 1.5),
            c("2", 2.0),
        ],
        ApplyWhen::Now,
        false,
    ),
    setting(
        "gamma",
        IniSection::Picture,
        Category::PostFxDisplay,
        "Gamma",
        "Output gamma index (gamma = value * 0.0533 + 1.6; stock default: 15 = 2.4).",
        0x490,
        FieldKind::U32,
        GAMMA_CHOICES,
        ApplyWhen::Now,
        false,
    ),
    setting(
        "sync_interval",
        IniSection::Picture,
        Category::PostFxDisplay,
        "Sync interval",
        "Display refresh divisor (only takes effect when the title's frame cap is 0).",
        0x664,
        FieldKind::U32,
        &[c("1", 1.0), c("2", 2.0), c("3", 3.0), c("4", 4.0)],
        ApplyWhen::Reset,
        false,
    ),
    // ---- [untested]: hidden console/PC engine quality settings ----
    setting(
        "desired_fps",
        IniSection::Untested,
        Category::PostFxDisplay,
        "Desired frame rate",
        "Auxiliary target frame rate kept alongside the frame-rate cap.",
        0x49C,
        FieldKind::U32,
        &[c("30", 30.0), c("40", 40.0), c("60", 60.0)],
        ApplyWhen::Now,
        false,
    ),
    setting(
        "directional_shadow_quality",
        IniSection::Untested,
        Category::Shadows,
        "Sun shadow quality",
        "Quality and cascade resolution of directional sun shadows.",
        0x4A0,
        FieldKind::I32,
        QUALITY,
        ApplyWhen::Reset,
        false,
    ),
    setting(
        "global_illumination_quality",
        IniSection::Untested,
        Category::LightingGi,
        "Global illumination quality",
        "Quality of global illumination (RTGI / diffuse bounce; `ultra` can cause flat turquoise water and storefront GI flicker, `high` recommended).",
        0x4A8,
        FieldKind::I32,
        QUALITY,
        ApplyWhen::Reset,
        false,
    ),
    setting(
        "graphics_quality_preset",
        IniSection::Untested,
        Category::PostFxDisplay,
        "Graphics quality preset",
        "The title's overall quality preset index (0-3).",
        0x4AC,
        FieldKind::F32,
        STEP_0_3,
        ApplyWhen::Now,
        false,
    ),
    setting(
        "lighting_quality",
        IniSection::Untested,
        Category::LightingGi,
        "Lighting quality",
        "Quality of direct and local lighting passes.",
        0x4B4,
        FieldKind::I32,
        QUALITY,
        ApplyWhen::Now,
        false,
    ),
    setting(
        "local_shadow_quality",
        IniSection::Untested,
        Category::Shadows,
        "Local shadow quality",
        "Quality and atlas resolution of local light shadows.",
        0x4B8,
        FieldKind::I32,
        QUALITY,
        ApplyWhen::Reset,
        false,
    ),
    setting(
        "mirror_quality",
        IniSection::Untested,
        Category::LightingGi,
        "Mirror quality",
        "Quality of mirror reflections.",
        0x4BC,
        FieldKind::I32,
        QUALITY,
        ApplyWhen::Reset,
        false,
    ),
    setting(
        "particle_quality",
        IniSection::Untested,
        Category::WorldDetail,
        "Particle quality",
        "Quality and lighting detail of particle effects.",
        0x4C0,
        FieldKind::I32,
        QUALITY,
        ApplyWhen::Now,
        false,
    ),
    setting(
        "reflection_quality",
        IniSection::Untested,
        Category::LightingGi,
        "Reflection quality",
        "Quality and resolution of ray-traced / cubemap reflections.",
        0x4C4,
        FieldKind::I32,
        QUALITY,
        ApplyWhen::Reset,
        false,
    ),
    setting(
        "subsurface_scatter_quality",
        IniSection::Untested,
        Category::LightingGi,
        "Subsurface scattering",
        "Quality of subsurface scattering on skin and translucent materials.",
        0x4C8,
        FieldKind::I32,
        QUALITY,
        ApplyWhen::Reset,
        false,
    ),
    setting(
        "tessellation",
        IniSection::Untested,
        Category::WorldDetail,
        "Tessellation",
        "Mesh/compute surface tessellation level.",
        0x4D0,
        FieldKind::I32,
        QUALITY,
        ApplyWhen::Now,
        false,
    ),
    setting(
        "texture_quality",
        IniSection::Untested,
        Category::TexturesLod,
        "Texture quality",
        "General texture quality level.",
        0x4D4,
        FieldKind::I32,
        QUALITY,
        ApplyWhen::Now,
        false,
    ),
    setting(
        "volumetrics_quality",
        IniSection::Untested,
        Category::Volumetrics,
        "Volumetrics quality",
        "Quality of volumetric fog, clouds, and light shafts (Series X stock is `custom` = 4, using individual volumetric sub-knobs).",
        0x4D8,
        FieldKind::I32,
        QUALITY_OR_CUSTOM,
        ApplyWhen::Now,
        false,
    ),
    setting(
        "water_quality",
        IniSection::Untested,
        Category::Water,
        "Water quality",
        "Overall water shading quality (Series X stock is `custom` = 4, using individual water sub-knobs).",
        0x4DC,
        FieldKind::I32,
        QUALITY_OR_CUSTOM,
        ApplyWhen::Now,
        false,
    ),
    setting(
        "async_compute_enabled",
        IniSection::Untested,
        Category::Experimental,
        "Asynchronous compute",
        "Lets the title schedule work on its async compute queue (leave default unless testing).",
        0x4F0,
        FieldKind::Bool,
        SWITCH,
        ApplyWhen::Now,
        false,
    ),
    setting(
        "alpha_transmission",
        IniSection::Untested,
        Category::LightingGi,
        "Light through thin surfaces",
        "Quality of light transmission through foliage and cloth.",
        0x4F4,
        FieldKind::I32,
        QUALITY,
        ApplyWhen::Now,
        false,
    ),
    setting(
        "bvh_quality",
        IniSection::Untested,
        Category::RayTracing,
        "Ray-tracing structure quality",
        "Detail and range of BVH ray-tracing acceleration structures.",
        0x4F8,
        FieldKind::I32,
        QUALITY,
        ApplyWhen::Now,
        false,
    ),
    setting(
        "damage_models_enabled",
        IniSection::Untested,
        Category::WorldDetail,
        "Damage models",
        "Enables vehicle and object deformation damage models.",
        0x4FC,
        FieldKind::Bool,
        SWITCH,
        ApplyWhen::Now,
        false,
    ),
    setting(
        "decal_quality",
        IniSection::Untested,
        Category::WorldDetail,
        "Decal quality",
        "Quality and density of surface decals.",
        0x500,
        FieldKind::I32,
        QUALITY,
        ApplyWhen::Now,
        false,
    ),
    setting(
        "decoration_texture_shift",
        IniSection::Untested,
        Category::TexturesLod,
        "Decoration texture shift",
        "Power-of-two resolution shift DOWN for decoration textures (INVERTED: 0 = full res / Ultra, 3 = 1/8 res).",
        0x504,
        FieldKind::I32,
        STEP_0_3,
        ApplyWhen::Reset,
        true,
    ),
    setting(
        "deepsurface_quality",
        IniSection::Untested,
        Category::WorldDetail,
        "Deep surface quality",
        "Quality of deformable surfaces (sand, mud, snow).",
        0x508,
        FieldKind::I32,
        QUALITY,
        ApplyWhen::Reset,
        false,
    ),
    setting(
        "directional_screen_space_shadow_quality",
        IniSection::Untested,
        Category::Shadows,
        "Sun screen-space shadows",
        "Quality of sun screen-space contact shadows (set 0 with rt_directional_shadows=low for blocky NVIDIA shadow workaround).",
        0x50C,
        FieldKind::F32,
        STEP_0_3,
        ApplyWhen::Now,
        false,
    ),
    setting(
        "fur_display_quality",
        IniSection::Untested,
        Category::WorldDetail,
        "Fur display quality",
        "Quality of rendered fur shells/strands.",
        0x514,
        FieldKind::I32,
        QUALITY,
        ApplyWhen::Now,
        false,
    ),
    setting(
        "grass_lod",
        IniSection::Untested,
        Category::WorldDetail,
        "Grass detail distance",
        "Distance scale multiplier for grass and ground foliage detail.",
        0x518,
        FieldKind::F32,
        SCALE_025_4,
        ApplyWhen::Now,
        false,
    ),
    setting(
        "hair_gpu_memory_budget",
        IniSection::Untested,
        Category::WorldDetail,
        "Hair memory budget",
        "GPU memory budget tier allocated to strand hair.",
        0x51C,
        FieldKind::I32,
        QUALITY,
        ApplyWhen::Now,
        false,
    ),
    setting(
        "hair_simulation_quality",
        IniSection::Untested,
        Category::WorldDetail,
        "Hair simulation quality",
        "Quality of hair physics simulation.",
        0x520,
        FieldKind::I32,
        QUALITY,
        ApplyWhen::Now,
        false,
    ),
    setting(
        "object_detail_distance",
        IniSection::Untested,
        Category::TexturesLod,
        "Object detail distance",
        "Distance scale multiplier for object geometry LOD (legacy key: lod_scale).",
        0x524,
        FieldKind::F32,
        SCALE_025_4,
        ApplyWhen::Now,
        false,
    ),
    setting(
        "texture_distance_all",
        IniSection::Untested,
        Category::TexturesLod,
        "Texture distance, all",
        "Global texture detail distance scale (legacy key: tex_lod_scale_global).",
        0x528,
        FieldKind::F32,
        SCALE_025_4,
        ApplyWhen::Now,
        false,
    ),
    setting(
        "texture_distance_high_mat",
        IniSection::Untested,
        Category::TexturesLod,
        "Texture distance, high mat.",
        "Texture detail distance scale for high-detail materials (legacy: tex_lod_scale_mat_high).",
        0x52C,
        FieldKind::F32,
        &[
            c("0.0625", 0.0625),
            c("0.125", 0.125),
            c("0.1875", 0.1875),
            c("0.25", 0.25),
            c("0.375", 0.375),
            c("0.5", 0.5),
            c("1", 1.0),
        ],
        ApplyWhen::Now,
        false,
    ),
    setting(
        "texture_distance_medium_mat",
        IniSection::Untested,
        Category::TexturesLod,
        "Texture distance, medium mat.",
        "Texture detail distance scale for medium-detail materials (legacy: tex_lod_scale_mat_med).",
        0x530,
        FieldKind::F32,
        &[
            c("0.125", 0.125),
            c("0.25", 0.25),
            c("0.375", 0.375),
            c("0.5", 0.5),
            c("0.75", 0.75),
            c("1", 1.0),
            c("2", 2.0),
        ],
        ApplyWhen::Now,
        false,
    ),
    setting(
        "texture_distance_low_mat",
        IniSection::Untested,
        Category::TexturesLod,
        "Texture distance, low mat.",
        "Texture detail distance scale for low-detail materials (legacy: tex_lod_scale_mat_low).",
        0x534,
        FieldKind::F32,
        SCALE_025_4,
        ApplyWhen::Now,
        false,
    ),
    setting(
        "texture_distance_buildings",
        IniSection::Untested,
        Category::TexturesLod,
        "Texture distance, buildings",
        "Texture detail distance scale for buildings (legacy: tex_lod_scale_buildings).",
        0x538,
        FieldKind::F32,
        SCALE_025_4,
        ApplyWhen::Now,
        false,
    ),
    setting(
        "texture_distance_objects",
        IniSection::Untested,
        Category::TexturesLod,
        "Texture distance, objects",
        "Texture detail distance scale for props/objects (legacy: tex_lod_scale_objects).",
        0x53C,
        FieldKind::F32,
        SCALE_025_4,
        ApplyWhen::Now,
        false,
    ),
    setting(
        "texture_distance_hd_models",
        IniSection::Untested,
        Category::TexturesLod,
        "Texture distance, HD models",
        "Texture detail distance scale for HD models (legacy: tex_lod_scale_hd).",
        0x540,
        FieldKind::F32,
        SCALE_025_4,
        ApplyWhen::Now,
        false,
    ),
    setting(
        "texture_distance_lone_hd",
        IniSection::Untested,
        Category::TexturesLod,
        "Texture distance, lone HD",
        "Texture detail distance scale for orphan HD models (legacy: tex_lod_scale_orphan_hd).",
        0x544,
        FieldKind::F32,
        SCALE_025_4,
        ApplyWhen::Now,
        false,
    ),
    setting(
        "texture_distance_distant",
        IniSection::Untested,
        Category::TexturesLod,
        "Texture distance, distant",
        "Texture detail distance scale for distant LOD models (legacy: tex_lod_scale_lod).",
        0x548,
        FieldKind::F32,
        &[
            c("0.5", 0.5),
            c("1", 1.0),
            c("1.5", 1.5),
            c("2", 2.0),
            c("3", 3.0),
            c("4", 4.0),
            c("8", 8.0),
        ],
        ApplyWhen::Now,
        false,
    ),
    setting(
        "texture_distance_far_1",
        IniSection::Untested,
        Category::TexturesLod,
        "Texture distance, far 1",
        "Texture detail distance scale for SLOD1 models (legacy: tex_lod_scale_slod1).",
        0x54C,
        FieldKind::F32,
        &[
            c("1", 1.0),
            c("2", 2.0),
            c("3", 3.0),
            c("4", 4.0),
            c("6", 6.0),
            c("8", 8.0),
            c("16", 16.0),
        ],
        ApplyWhen::Now,
        false,
    ),
    setting(
        "texture_distance_far_2",
        IniSection::Untested,
        Category::TexturesLod,
        "Texture distance, far 2",
        "Texture detail distance scale for SLOD2 models (legacy: tex_lod_scale_slod2).",
        0x550,
        FieldKind::F32,
        &[
            c("2", 2.0),
            c("4", 4.0),
            c("6", 6.0),
            c("8", 8.0),
            c("12", 12.0),
            c("16", 16.0),
            c("32", 32.0),
        ],
        ApplyWhen::Now,
        false,
    ),
    setting(
        "texture_distance_far_3",
        IniSection::Untested,
        Category::TexturesLod,
        "Texture distance, far 3",
        "Texture detail distance scale for SLOD3 models (legacy: tex_lod_scale_slod3).",
        0x554,
        FieldKind::F32,
        &[
            c("4", 4.0),
            c("8", 8.0),
            c("12", 12.0),
            c("16", 16.0),
            c("24", 24.0),
            c("32", 32.0),
            c("64", 64.0),
        ],
        ApplyWhen::Now,
        false,
    ),
    setting(
        "texture_distance_far_4",
        IniSection::Untested,
        Category::TexturesLod,
        "Texture distance, far 4",
        "Texture detail distance scale for SLOD4 models (legacy: tex_lod_scale_slod4).",
        0x558,
        FieldKind::F32,
        &[
            c("8", 8.0),
            c("16", 16.0),
            c("24", 24.0),
            c("32", 32.0),
            c("48", 48.0),
            c("64", 64.0),
            c("128", 128.0),
        ],
        ApplyWhen::Now,
        false,
    ),
    setting(
        "small_cull_threshold",
        IniSection::Untested,
        Category::WorldDetail,
        "Small object cull size",
        "Size under which small objects are culled (INVERTED: 0 = draw all / Ultra, 4 = aggressive culling).",
        0x55C,
        FieldKind::F32,
        &[c("0", 0.0), c("0.5", 0.5), c("1", 1.0), c("2", 2.0), c("4", 4.0)],
        ApplyWhen::Now,
        true,
    ),
    setting(
        "texture_upgrades_a_frame",
        IniSection::Untested,
        Category::TexturesLod,
        "Texture upgrades a frame",
        "Maximum texture mip upgrades the streamer performs per frame (legacy: max_tex_upgrades_per_frame).",
        0x560,
        FieldKind::I32,
        &[
            c("1", 1.0),
            c("2", 2.0),
            c("5", 5.0),
            c("10", 10.0),
            c("20", 20.0),
            c("40", 40.0),
        ],
        ApplyWhen::Now,
        false,
    ),
    setting(
        "texture_streaming_quality",
        IniSection::Untested,
        Category::TexturesLod,
        "Texture streaming quality",
        "Overall quality tier of the texture streamer.",
        0x564,
        FieldKind::I32,
        QUALITY,
        ApplyWhen::Now,
        false,
    ),
    setting(
        "lens_flares_screen_res_div_exponent",
        IniSection::Untested,
        Category::PostFxDisplay,
        "Lens flare resolution shift",
        "Screen resolution division exponent 2^n for lens flares (INVERTED: 0 = full res / Ultra, 4 = 1/16 res).",
        0x568,
        FieldKind::I32,
        STEP_0_4,
        ApplyWhen::Now,
        true,
    ),
    setting(
        "people_texture_limit",
        IniSection::Untested,
        Category::TexturesLod,
        "People texture limit",
        "Highest texture quality tier for characters/peds (legacy: ped_max_texture_quality).",
        0x57C,
        FieldKind::I32,
        QUALITY,
        ApplyWhen::Now,
        false,
    ),
    setting(
        "people_props_texture_limit",
        IniSection::Untested,
        Category::TexturesLod,
        "People props texture limit",
        "Highest texture quality tier for character props (legacy: ped_prop_max_texture_quality).",
        0x580,
        FieldKind::I32,
        QUALITY,
        ApplyWhen::Now,
        false,
    ),
    setting(
        "pom_quality",
        IniSection::Untested,
        Category::WorldDetail,
        "Parallax occlusion quality",
        "Quality of parallax occlusion mapping (POM).",
        0x584,
        FieldKind::I32,
        QUALITY,
        ApplyWhen::Now,
        false,
    ),
    setting(
        "rt_directional_shadows",
        IniSection::Untested,
        Category::RayTracing,
        "Ray-traced sun shadows",
        "Quality of ray-traced directional sun shadows.",
        0x588,
        FieldKind::I32,
        QUALITY,
        ApplyWhen::Now,
        false,
    ),
    setting(
        "rt_local_shadows",
        IniSection::Untested,
        Category::RayTracing,
        "Ray-traced local shadows",
        "Quality of ray-traced shadows from local lights.",
        0x58C,
        FieldKind::I32,
        QUALITY,
        ApplyWhen::Now,
        false,
    ),
    setting(
        "rt_lod_light_shadows",
        IniSection::Untested,
        Category::RayTracing,
        "Ray-traced distant lights",
        "Enables ray-traced shadows from distant LOD lights.",
        0x590,
        FieldKind::Bool,
        SWITCH,
        ApplyWhen::Now,
        false,
    ),
    setting(
        "rt_dynamic_shadows",
        IniSection::Untested,
        Category::RayTracing,
        "Ray-traced moving shadows",
        "Enables ray-traced shadows from dynamic moving objects.",
        0x591,
        FieldKind::Bool,
        SWITCH,
        ApplyWhen::Now,
        false,
    ),
    setting(
        "shadow_alpha_shadow_quality",
        IniSection::Untested,
        Category::Shadows,
        "See-through shadow quality",
        "Quality of shadows cast by alpha-tested / see-through surfaces.",
        0x59C,
        FieldKind::I32,
        QUALITY,
        ApplyWhen::Now,
        false,
    ),
    setting(
        "shadow_alpha_tinted_shadows",
        IniSection::Untested,
        Category::Shadows,
        "Tinted see-through shadows",
        "Enables colour-tinted shadows through translucent materials.",
        0x5A0,
        FieldKind::Bool,
        SWITCH,
        ApplyWhen::Now,
        false,
    ),
    setting(
        "shadow_grass_shadows",
        IniSection::Untested,
        Category::Shadows,
        "Grass shadows",
        "Quality of shadows cast by grass.",
        0x5A4,
        FieldKind::I32,
        QUALITY,
        ApplyWhen::Now,
        false,
    ),
    setting(
        "shadow_long_shadows",
        IniSection::Untested,
        Category::Shadows,
        "Long shadows",
        "Enables long low-angle shadows at sunrise and sunset.",
        0x5A8,
        FieldKind::Bool,
        SWITCH,
        ApplyWhen::Now,
        false,
    ),
    setting(
        "shadow_particle_shadows",
        IniSection::Untested,
        Category::Shadows,
        "Particle shadows",
        "Enables shadow casting/receiving on particles.",
        0x5A9,
        FieldKind::Bool,
        SWITCH,
        ApplyWhen::Now,
        false,
    ),
    setting(
        "shadow_soft_shadows",
        IniSection::Untested,
        Category::Shadows,
        "Soft shadows",
        "Quality of soft shadow penumbra filtering.",
        0x5AC,
        FieldKind::I32,
        QUALITY,
        ApplyWhen::Reset,
        false,
    ),
    setting(
        "sharpen_intensity",
        IniSection::Untested,
        Category::PostFxDisplay,
        "Sharpening strength (adv.)",
        "Secondary advanced sharpening intensity (0-2).",
        0x5B4,
        FieldKind::F32,
        &[
            c("0", 0.0),
            c("0.25", 0.25),
            c("0.5", 0.5),
            c("0.75", 0.75),
            c("1", 1.0),
            c("1.25", 1.25),
            c("1.5", 1.5),
            c("2", 2.0),
        ],
        ApplyWhen::Now,
        false,
    ),
    setting(
        "ssro_sample_count",
        IniSection::Untested,
        Category::LightingGi,
        "Screen-space samples",
        "Sample count for screen-space reflection and occlusion (SSRO).",
        0x5B8,
        FieldKind::I32,
        &[c("1", 1.0), c("2", 2.0), c("4", 4.0), c("8", 8.0)],
        ApplyWhen::Now,
        false,
    ),
    setting(
        "transfer_queues_enabled",
        IniSection::Untested,
        Category::Experimental,
        "Transfer queues",
        "Lets the title use dedicated transfer/copy queues (leave default unless testing).",
        0x5C4,
        FieldKind::Bool,
        SWITCH,
        ApplyWhen::Now,
        false,
    ),
    setting(
        "tree_quality",
        IniSection::Untested,
        Category::WorldDetail,
        "Tree quality",
        "Quality of tree foliage and geometry.",
        0x5C8,
        FieldKind::I32,
        QUALITY,
        ApplyWhen::Now,
        false,
    ),
    setting(
        "tree_tessellation_enabled",
        IniSection::Untested,
        Category::WorldDetail,
        "Tree tessellation",
        "Enables trunk/branch tessellation on trees.",
        0x5CC,
        FieldKind::Bool,
        SWITCH,
        ApplyWhen::Now,
        false,
    ),
    setting(
        "imposter_quality",
        IniSection::Untested,
        Category::WorldDetail,
        "Imposter quality",
        "Quality of distant object/tree imposters.",
        0x5D0,
        FieldKind::I32,
        QUALITY,
        ApplyWhen::Now,
        false,
    ),
    setting(
        "vehicle_lod_bias",
        IniSection::Untested,
        Category::WorldDetail,
        "Vehicle detail bias",
        "LOD bias for vehicles (-1 coarser to +1 sharper/farther).",
        0x5D4,
        FieldKind::F32,
        &[c("-1", -1.0), c("-0.5", -0.5), c("0", 0.0), c("0.5", 0.5), c("1", 1.0)],
        ApplyWhen::Now,
        false,
    ),
    setting(
        "vehicle_texture_limit",
        IniSection::Untested,
        Category::TexturesLod,
        "Vehicle texture limit",
        "Highest texture quality tier for vehicles (legacy: vehicle_max_texture_quality).",
        0x5D8,
        FieldKind::I32,
        QUALITY,
        ApplyWhen::Now,
        false,
    ),
    setting(
        "vehicle_hd_count",
        IniSection::Untested,
        Category::WorldDetail,
        "High-detail vehicles",
        "Maximum simultaneous high-detail vehicle models.",
        0x5DC,
        FieldKind::I32,
        &[
            c("0", 0.0),
            c("1", 1.0),
            c("2", 2.0),
            c("3", 3.0),
            c("4", 4.0),
            c("6", 6.0),
            c("8", 8.0),
        ],
        ApplyWhen::Now,
        false,
    ),
    setting(
        "volumetrics_lighting_quality",
        IniSection::Untested,
        Category::Volumetrics,
        "Volumetric lighting quality",
        "Quality of volumetric lighting scattering grids.",
        0x5E0,
        FieldKind::I32,
        QUALITY,
        ApplyWhen::Reset,
        false,
    ),
    setting(
        "volumetrics_raymarch_resolution_unclamped",
        IniSection::Untested,
        Category::Volumetrics,
        "Volumetric full resolution",
        "Runs volumetric ray marching at unclamped resolution (WARNING: triggers stretched geometry/blackout artifacts when combined with Ultra presets; keep off).",
        0x5E8,
        FieldKind::Bool,
        SWITCH,
        ApplyWhen::Reset,
        false,
    ),
    setting(
        "water_lighting_quality",
        IniSection::Untested,
        Category::Water,
        "Water lighting quality",
        "Quality of water lighting and subsurface attenuation.",
        0x5EC,
        FieldKind::I32,
        QUALITY,
        ApplyWhen::Reset,
        false,
    ),
    setting(
        "water_reflection_res_x",
        IniSection::Untested,
        Category::Water,
        "Water reflection width",
        "Horizontal resolution of the planar water reflection target.",
        0x5F0,
        FieldKind::I32,
        &[c("256", 256.0), c("512", 512.0), c("1024", 1024.0), c("2048", 2048.0)],
        ApplyWhen::Now,
        false,
    ),
    setting(
        "water_reflection_res_y",
        IniSection::Untested,
        Category::Water,
        "Water reflection height",
        "Vertical resolution of the planar water reflection target.",
        0x5F4,
        FieldKind::I32,
        &[c("128", 128.0), c("256", 256.0), c("512", 512.0), c("1024", 1024.0)],
        ApplyWhen::Now,
        false,
    ),
    setting(
        "water_reflection_ssr",
        IniSection::Untested,
        Category::Water,
        "Water screen-space reflection",
        "Enables screen-space reflections over water surfaces.",
        0x5F8,
        FieldKind::Bool,
        SWITCH,
        ApplyWhen::Now,
        false,
    ),
    setting(
        "water_simulation_quality",
        IniSection::Untested,
        Category::Water,
        "Water simulation quality",
        "Quality of fluid/shallow-water simulation grids.",
        0x604,
        FieldKind::I32,
        QUALITY,
        ApplyWhen::Reset,
        false,
    ),
    setting(
        "water_surface_wave_sim_quality",
        IniSection::Untested,
        Category::Water,
        "Water wave simulation",
        "Quality of ocean/surface wave simulation.",
        0x608,
        FieldKind::I32,
        QUALITY,
        ApplyWhen::Now,
        false,
    ),
    setting(
        "water_tessellation_quality",
        IniSection::Untested,
        Category::Water,
        "Water tessellation",
        "Quality of water surface mesh tessellation.",
        0x60C,
        FieldKind::I32,
        QUALITY,
        ApplyWhen::Now,
        false,
    ),
    setting(
        "weapon_texture_limit",
        IniSection::Untested,
        Category::TexturesLod,
        "Weapon texture limit",
        "Highest texture quality tier for weapons (legacy: weapon_max_texture_quality).",
        0x610,
        FieldKind::I32,
        QUALITY,
        ApplyWhen::Now,
        false,
    ),
    setting(
        "world_height_shadow_quality",
        IniSection::Untested,
        Category::Shadows,
        "Height-map shadow quality",
        "Quality of large-scale world height-map shadows (0-3).",
        0x614,
        FieldKind::F32,
        STEP_0_3,
        ApplyWhen::Now,
        false,
    ),
    setting(
        "map_msaa",
        IniSection::Untested,
        Category::Experimental,
        "Map multisampling",
        "Enables MSAA on the pause/radar map (experimental on host D3D12).",
        0x618,
        FieldKind::Bool,
        SWITCH,
        ApplyWhen::Now,
        false,
    ),
    setting(
        "vrs_enabled",
        IniSection::Untested,
        Category::Experimental,
        "Variable-rate shading",
        "Title VRS flag (WARNING: although host VRS is a stub, enabling this triggers multi-frame foliage/tree culling dropouts in-title; keep off).",
        0x619,
        FieldKind::Bool,
        SWITCH,
        ApplyWhen::Now,
        false,
    ),
    setting(
        "timecycle_quality",
        IniSection::Untested,
        Category::LightingGi,
        "Time-of-day quality",
        "Quality of timecycle atmospheric/lighting interpolation.",
        0x61C,
        FieldKind::I32,
        QUALITY,
        ApplyWhen::Now,
        false,
    ),
    setting(
        "texture_level_bias",
        IniSection::Untested,
        Category::TexturesLod,
        "Texture level bias",
        "Manual mipmap LOD bias (negative = sharper, positive = blurrier; legacy: manual_mip_bias).",
        0x620,
        FieldKind::F32,
        &[
            c("-2", -2.0),
            c("-1", -1.0),
            c("-0.5", -0.5),
            c("0", 0.0),
            c("0.5", 0.5),
            c("1", 1.0),
        ],
        ApplyWhen::Now,
        false,
    ),
];

/// Legacy Larp key names mapped to their canonical names so older Larp
/// `settings.ini` files (such as Issue #1's reference log) load seamlessly.
pub const LEGACY_ALIASES: &[(&str, &str)] = &[
    ("lod_scale", "object_detail_distance"),
    ("tex_lod_scale_global", "texture_distance_all"),
    ("tex_lod_scale_mat_high", "texture_distance_high_mat"),
    ("tex_lod_scale_mat_med", "texture_distance_medium_mat"),
    ("tex_lod_scale_mat_low", "texture_distance_low_mat"),
    ("tex_lod_scale_buildings", "texture_distance_buildings"),
    ("tex_lod_scale_objects", "texture_distance_objects"),
    ("tex_lod_scale_hd", "texture_distance_hd_models"),
    ("tex_lod_scale_orphan_hd", "texture_distance_lone_hd"),
    ("tex_lod_scale_lod", "texture_distance_distant"),
    ("tex_lod_scale_slod1", "texture_distance_far_1"),
    ("tex_lod_scale_slod2", "texture_distance_far_2"),
    ("tex_lod_scale_slod3", "texture_distance_far_3"),
    ("tex_lod_scale_slod4", "texture_distance_far_4"),
    ("max_tex_upgrades_per_frame", "texture_upgrades_a_frame"),
    ("decoration_resolution_shift", "decoration_texture_shift"),
    ("manual_mip_bias", "texture_level_bias"),
    ("ped_max_texture_quality", "people_texture_limit"),
    ("ped_prop_max_texture_quality", "people_props_texture_limit"),
    ("vehicle_max_texture_quality", "vehicle_texture_limit"),
    ("weapon_max_texture_quality", "weapon_texture_limit"),
];

/// Larp layer-level keys that VIctory manages in `victory-launcher.toml` / CLI
/// instead of `settings.ini`. Recognized politely on import so dropping a Larp
/// `settings.ini` produces one informative notice instead of unknown-key noise.
pub const LAUNCHER_MANAGED_KEYS: &[&str] = &[
    "resolution",
    "frame_rate",
    "upscaler",
    "upscaler_mode",
    "upscaler_sharpening",
    "frame_generation",
    "frame_generator",
    "reflex",
    "texture_detail",
    "nvapi_cvv",
    "adaptive_triggers",
    "light_bar_effects",
    "dualsense_haptics",
    "first_person",
    "language",
    "smooth_shader_compile",
    "exposure",
    "hud_placement",
    "hud_scale",
    "pipeline_cache_dir",
    "keep_graphics_pipelines",
];

/// Resolves a canonical or legacy Larp key name to its canonical key in [`SETTINGS`].
pub fn canonical_key(key: &str) -> &str {
    let trimmed = key.trim();
    LEGACY_ALIASES
        .iter()
        .find(|(old, _)| old.eq_ignore_ascii_case(trimmed))
        .map_or(trimmed, |&(_, new)| new)
}

/// Looks up a setting by canonical or legacy key name (ASCII case-insensitive).
pub fn find_setting(key: &str) -> Option<(usize, &'static GfxSetting)> {
    let canon = canonical_key(key);
    SETTINGS
        .iter()
        .enumerate()
        .find(|(_, s)| s.key.eq_ignore_ascii_case(canon))
}

/// Returns the legacy Larp key alias for a canonical setting key, if any.
pub fn legacy_alias_for(canonical: &str) -> Option<&'static str> {
    LEGACY_ALIASES
        .iter()
        .find(|(_, new)| new.eq_ignore_ascii_case(canonical))
        .map(|&(old, _)| old)
}

/// Returns the preset value text for `key` under `preset`, or `None` if the
/// preset leaves `key` at the title's stock `default`.
pub fn preset_value_for(preset: GfxPreset, key: &str) -> Option<&'static str> {
    let canon = canonical_key(key);
    preset
        .overrides()
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(canon))
        .map(|&(_, v)| v)
}

/// Returns true if `key` is a known Larp layer/launcher key managed elsewhere in VIctory.
pub fn is_launcher_managed(key: &str) -> bool {
    let trimmed = key.trim();
    LAUNCHER_MANAGED_KEYS
        .iter()
        .any(|k| k.eq_ignore_ascii_case(trimmed))
}

// ---------------------------------------------------------------------------
// Curated Presets
// ---------------------------------------------------------------------------

const PRESET_PERFORMANCE: &[(&str, &str)] = &[
    ("directional_shadow_quality", "low"),
    ("global_illumination_quality", "low"),
    ("graphics_quality_preset", "0"),
    ("lighting_quality", "low"),
    ("local_shadow_quality", "low"),
    ("mirror_quality", "low"),
    ("particle_quality", "low"),
    ("reflection_quality", "low"),
    ("subsurface_scatter_quality", "low"),
    ("tessellation", "low"),
    ("texture_quality", "medium"),
    ("volumetrics_quality", "low"),
    ("water_quality", "low"),
    ("alpha_transmission", "low"),
    ("bvh_quality", "low"),
    ("decal_quality", "low"),
    ("decoration_texture_shift", "2"),
    ("deepsurface_quality", "low"),
    ("directional_screen_space_shadow_quality", "0"),
    ("fur_display_quality", "low"),
    ("grass_lod", "0.5"),
    ("hair_gpu_memory_budget", "low"),
    ("hair_simulation_quality", "low"),
    ("object_detail_distance", "0.5"),
    ("texture_distance_all", "0.5"),
    ("small_cull_threshold", "2"),
    ("texture_upgrades_a_frame", "5"),
    ("texture_streaming_quality", "medium"),
    ("lens_flares_screen_res_div_exponent", "2"),
    ("pom_quality", "low"),
    ("rt_directional_shadows", "low"),
    ("rt_local_shadows", "low"),
    ("rt_lod_light_shadows", "off"),
    ("rt_dynamic_shadows", "off"),
    ("shadow_alpha_shadow_quality", "low"),
    ("shadow_alpha_tinted_shadows", "off"),
    ("shadow_grass_shadows", "low"),
    ("shadow_long_shadows", "off"),
    ("shadow_particle_shadows", "off"),
    ("shadow_soft_shadows", "low"),
    ("ssro_sample_count", "1"),
    ("tree_quality", "low"),
    ("tree_tessellation_enabled", "off"),
    ("imposter_quality", "low"),
    ("vehicle_lod_bias", "-0.5"),
    ("vehicle_hd_count", "2"),
    ("volumetrics_lighting_quality", "low"),
    ("volumetrics_raymarch_resolution_unclamped", "off"),
    ("water_lighting_quality", "low"),
    ("water_reflection_res_x", "512"),
    ("water_reflection_res_y", "256"),
    ("water_reflection_ssr", "off"),
    ("water_simulation_quality", "low"),
    ("water_surface_wave_sim_quality", "low"),
    ("water_tessellation_quality", "low"),
    ("world_height_shadow_quality", "0"),
    ("timecycle_quality", "medium"),
];

const PRESET_HIGH: &[(&str, &str)] = &[
    ("directional_shadow_quality", "high"),
    ("global_illumination_quality", "high"),
    ("graphics_quality_preset", "2"),
    ("lighting_quality", "high"),
    ("local_shadow_quality", "high"),
    ("mirror_quality", "high"),
    ("particle_quality", "high"),
    ("reflection_quality", "high"),
    ("subsurface_scatter_quality", "high"),
    ("tessellation", "high"),
    ("texture_quality", "high"),
    // `volumetrics_quality` & `water_quality` stay at stock `custom` (4) so sub-knobs apply.
    ("alpha_transmission", "high"),
    ("bvh_quality", "high"),
    ("damage_models_enabled", "on"),
    ("decal_quality", "high"),
    ("decoration_texture_shift", "0"),
    ("deepsurface_quality", "high"),
    ("directional_screen_space_shadow_quality", "2"),
    ("fur_display_quality", "high"),
    ("grass_lod", "1.5"),
    ("hair_gpu_memory_budget", "high"),
    ("hair_simulation_quality", "high"),
    ("object_detail_distance", "1.5"),
    ("texture_distance_all", "1.5"),
    ("texture_distance_high_mat", "0.5"),
    ("texture_distance_medium_mat", "1"),
    ("texture_distance_low_mat", "1.5"),
    ("texture_distance_buildings", "1.5"),
    ("texture_distance_objects", "1.5"),
    ("texture_distance_hd_models", "1.5"),
    ("texture_distance_lone_hd", "1.5"),
    ("texture_distance_distant", "3"),
    ("texture_distance_far_1", "6"),
    ("texture_distance_far_2", "12"),
    ("texture_distance_far_3", "24"),
    ("texture_distance_far_4", "48"),
    ("small_cull_threshold", "0.5"),
    ("texture_upgrades_a_frame", "20"),
    ("texture_streaming_quality", "high"),
    ("lens_flares_screen_res_div_exponent", "0"),
    // Series X stock already sets ped/prop/vehicle texture limits to `ultra`; keep `ultra` so High never downgrades.
    ("people_texture_limit", "ultra"),
    ("people_props_texture_limit", "ultra"),
    ("pom_quality", "high"),
    ("rt_directional_shadows", "high"),
    ("rt_local_shadows", "high"),
    ("rt_lod_light_shadows", "on"),
    ("rt_dynamic_shadows", "on"),
    ("shadow_alpha_shadow_quality", "high"),
    ("shadow_alpha_tinted_shadows", "on"),
    ("shadow_grass_shadows", "high"),
    ("shadow_long_shadows", "on"),
    ("shadow_particle_shadows", "on"),
    ("shadow_soft_shadows", "high"),
    ("ssro_sample_count", "4"),
    ("tree_quality", "high"),
    ("tree_tessellation_enabled", "on"),
    ("imposter_quality", "high"),
    ("vehicle_lod_bias", "0.5"),
    ("vehicle_texture_limit", "ultra"),
    ("vehicle_hd_count", "6"),
    ("volumetrics_lighting_quality", "high"),
    ("volumetrics_raymarch_resolution_unclamped", "off"),
    ("water_lighting_quality", "high"),
    ("water_reflection_res_x", "1024"),
    ("water_reflection_res_y", "512"),
    ("water_reflection_ssr", "on"),
    ("water_simulation_quality", "high"),
    ("water_surface_wave_sim_quality", "high"),
    ("water_tessellation_quality", "high"),
    ("weapon_texture_limit", "high"),
    ("world_height_shadow_quality", "2"),
    ("timecycle_quality", "high"),
];

const PRESET_ULTRA: &[(&str, &str)] = &[
    ("directional_shadow_quality", "ultra"),
    // Live RTX 4090 D isolation showed `global_illumination_quality=ultra` flattens
    // harbour water reflections to solid turquoise and triggers 2-frame storefront
    // GI blackouts; `high` renders cleanly with zero flicker.
    ("global_illumination_quality", "high"),
    ("graphics_quality_preset", "3"),
    ("lighting_quality", "ultra"),
    ("local_shadow_quality", "ultra"),
    ("mirror_quality", "ultra"),
    ("particle_quality", "ultra"),
    ("reflection_quality", "ultra"),
    ("subsurface_scatter_quality", "ultra"),
    ("tessellation", "ultra"),
    ("texture_quality", "ultra"),
    // `volumetrics_quality` & `water_quality` stay at stock `custom` (4) so all sub-knobs apply.
    ("alpha_transmission", "ultra"),
    ("bvh_quality", "ultra"),
    ("damage_models_enabled", "on"),
    ("decal_quality", "ultra"),
    // Inverted: 0 = full resolution (no power-of-two shift down).
    ("decoration_texture_shift", "0"),
    ("deepsurface_quality", "ultra"),
    ("directional_screen_space_shadow_quality", "3"),
    ("fur_display_quality", "ultra"),
    ("grass_lod", "4"),
    ("hair_gpu_memory_budget", "ultra"),
    ("hair_simulation_quality", "ultra"),
    ("object_detail_distance", "4"),
    ("texture_distance_all", "4"),
    ("texture_distance_high_mat", "1"),
    ("texture_distance_medium_mat", "2"),
    ("texture_distance_low_mat", "4"),
    ("texture_distance_buildings", "4"),
    ("texture_distance_objects", "4"),
    ("texture_distance_hd_models", "4"),
    ("texture_distance_lone_hd", "4"),
    ("texture_distance_distant", "8"),
    ("texture_distance_far_1", "16"),
    ("texture_distance_far_2", "32"),
    ("texture_distance_far_3", "64"),
    ("texture_distance_far_4", "128"),
    // Inverted: 0 = do not cull small objects.
    ("small_cull_threshold", "0"),
    ("texture_upgrades_a_frame", "40"),
    ("texture_streaming_quality", "ultra"),
    // Inverted: 0 = full screen resolution (2^0 = 1).
    ("lens_flares_screen_res_div_exponent", "0"),
    ("people_texture_limit", "ultra"),
    ("people_props_texture_limit", "ultra"),
    ("pom_quality", "ultra"),
    ("rt_directional_shadows", "ultra"),
    ("rt_local_shadows", "ultra"),
    ("rt_lod_light_shadows", "on"),
    ("rt_dynamic_shadows", "on"),
    ("shadow_alpha_shadow_quality", "ultra"),
    ("shadow_alpha_tinted_shadows", "on"),
    ("shadow_grass_shadows", "ultra"),
    ("shadow_long_shadows", "on"),
    ("shadow_particle_shadows", "on"),
    ("shadow_soft_shadows", "ultra"),
    ("ssro_sample_count", "8"),
    ("tree_quality", "ultra"),
    ("tree_tessellation_enabled", "on"),
    ("imposter_quality", "ultra"),
    ("vehicle_lod_bias", "1"),
    ("vehicle_texture_limit", "ultra"),
    ("vehicle_hd_count", "8"),
    ("volumetrics_lighting_quality", "ultra"),
    // Live single-parameter bisection confirmed `on` combined with Ultra presets
    // triggers severe stretched-geometry / character-blackout artifacts (+7.4 ms GPU).
    ("volumetrics_raymarch_resolution_unclamped", "off"),
    ("water_lighting_quality", "ultra"),
    ("water_reflection_res_x", "2048"),
    ("water_reflection_res_y", "1024"),
    ("water_reflection_ssr", "on"),
    ("water_simulation_quality", "ultra"),
    ("water_surface_wave_sim_quality", "ultra"),
    ("water_tessellation_quality", "ultra"),
    ("weapon_texture_limit", "ultra"),
    ("world_height_shadow_quality", "3"),
    ("timecycle_quality", "ultra"),
];

#[cfg(test)]
#[path = "../tests/unit/settings.rs"]
mod tests;
