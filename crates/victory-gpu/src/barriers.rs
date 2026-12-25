//! Native D3D12 Enhanced Texture Barriers (`VICTORY_ENHANCED_TEXTURES`, default
//! on; `=0` reverts to legacy `ResourceBarrier` state tracking).
//!
//! When supported (`D3D12_FEATURE_DATA_D3D12_OPTIONS12::EnhancedBarriersSupported`
//! + `ID3D12Device10` + `ID3D12GraphicsCommandList7`) and enabled:
//! - Title textures are created with `CreatePlacedResource2`,
//!   `CreateReservedResource2`, or `CreateCommittedResource3` (`HostTexture::rest() == None`)
//!   and driven exclusively through D3D12 Enhanced Barriers (`ID3D12GraphicsCommandList7::Barrier`).
//! - Layer-owned textures (depth twins, swap-chain back buffers, Streamline/FSR
//!   proxies, HUD/capture/neutral textures) retain legacy `ResourceBarrier`
//!   states (`HostTexture::rest() == Some(legacy_state)`).
//! - No legacy `ResourceBarrier` is ever emitted on an Enhanced title texture;
//!   internal layer reads/writes (present, Streamline/FSR, alias copies,
//!   captures, prelude uploads, depth-twin copies) bracket cleanly via
//!   [`bracket`], [`around`], [`bracket_raw`], [`to_common`]/[`from_common`],
//!   and [`uav_or_legacy`].

use std::borrow::Cow;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use windows::Win32::Graphics::Direct3D12::{
    D3D12_BARRIER_ACCESS, D3D12_BARRIER_GROUP, D3D12_BARRIER_GROUP_0, D3D12_BARRIER_SYNC,
    D3D12_BARRIER_TYPE_BUFFER, D3D12_BARRIER_TYPE_GLOBAL, D3D12_BARRIER_TYPE_TEXTURE,
    D3D12_BUFFER_BARRIER, D3D12_COMMAND_LIST_TYPE_COMPUTE, D3D12_GLOBAL_BARRIER,
    D3D12_RESOURCE_BARRIER, D3D12_RESOURCE_BARRIER_FLAG_NONE, D3D12_RESOURCE_BARRIER_TYPE_UAV,
    D3D12_RESOURCE_STATES, D3D12_RESOURCE_UAV_BARRIER, D3D12_TEXTURE_BARRIER, ID3D12Device10,
    ID3D12GraphicsCommandList, ID3D12GraphicsCommandList7, ID3D12Resource,
};
use windows::core::Interface;

use crate::host::HostList;

// D3D12_BARRIER_SYNC bits.
pub(crate) const SYNC_NONE: u32 = 0;
pub(crate) const SYNC_ALL: u32 = 0x1;
pub(crate) const SYNC_DRAW: u32 = 0x2;
pub(crate) const SYNC_INDEX_INPUT: u32 = 0x4;
pub(crate) const SYNC_VERTEX_SHADING: u32 = 0x8;
pub(crate) const SYNC_PIXEL_SHADING: u32 = 0x10;
pub(crate) const SYNC_DEPTH_STENCIL: u32 = 0x20;
pub(crate) const SYNC_RENDER_TARGET: u32 = 0x40;
pub(crate) const SYNC_COMPUTE_SHADING: u32 = 0x80;
pub(crate) const SYNC_RAYTRACING: u32 = 0x100;
pub(crate) const SYNC_COPY: u32 = 0x200;
pub(crate) const SYNC_RESOLVE: u32 = 0x400;
pub(crate) const SYNC_EXECUTE_INDIRECT: u32 = 0x800;
pub(crate) const SYNC_ALL_SHADING: u32 = 0x1000;
pub(crate) const SYNC_CLEAR_UAV: u32 = 0x8000;
pub(crate) const SYNC_BUILD_RTAS: u32 = 0x80_0000;
pub(crate) const SYNC_COPY_RTAS: u32 = 0x100_0000;
pub(crate) const SYNC_SPLIT: u32 = 0x8000_0000;

// D3D12_BARRIER_ACCESS bits.
pub(crate) const ACCESS_COMMON: u32 = 0;
pub(crate) const ACCESS_CONSTANT_BUFFER: u32 = 0x2;
pub(crate) const ACCESS_RENDER_TARGET: u32 = 0x8;
pub(crate) const ACCESS_UNORDERED_ACCESS: u32 = 0x10;
pub(crate) const ACCESS_DEPTH_STENCIL_WRITE: u32 = 0x20;
pub(crate) const ACCESS_DEPTH_STENCIL_READ: u32 = 0x40;
pub(crate) const ACCESS_SHADER_RESOURCE: u32 = 0x80;
pub(crate) const ACCESS_INDIRECT_ARGUMENT: u32 = 0x200;
pub(crate) const ACCESS_COPY_DEST: u32 = 0x400;
pub(crate) const ACCESS_COPY_SOURCE: u32 = 0x800;
pub(crate) const ACCESS_RESOLVE_DEST: u32 = 0x1000;
pub(crate) const ACCESS_RESOLVE_SOURCE: u32 = 0x2000;
pub(crate) const ACCESS_RTAS_READ: u32 = 0x4000;
pub(crate) const ACCESS_RTAS_WRITE: u32 = 0x8000;
pub(crate) const ACCESS_NO_ACCESS: u32 = 0x8000_0000;

// D3D12_BARRIER_LAYOUT values; 31 is the console display handoff layout.
pub(crate) const LAYOUT_UNDEFINED: u32 = u32::MAX;
pub(crate) const LAYOUT_COMMON: u32 = 0;
pub(crate) const LAYOUT_GENERIC_READ: u32 = 1;
pub(crate) const LAYOUT_RENDER_TARGET: u32 = 2;
pub(crate) const LAYOUT_UNORDERED_ACCESS: u32 = 3;
pub(crate) const LAYOUT_DEPTH_STENCIL_WRITE: u32 = 4;
pub(crate) const LAYOUT_DEPTH_STENCIL_READ: u32 = 5;
pub(crate) const LAYOUT_SHADER_RESOURCE: u32 = 6;
pub(crate) const LAYOUT_COPY_SOURCE: u32 = 7;
pub(crate) const LAYOUT_COPY_DEST: u32 = 8;
pub(crate) const LAYOUT_RESOLVE_SOURCE: u32 = 9;
pub(crate) const LAYOUT_RESOLVE_DEST: u32 = 10;
pub(crate) const LAYOUT_SHADING_RATE_SOURCE: u32 = 11;
pub(crate) const LAYOUT_DIRECT_GENERIC_READ: u32 = 19;
const LAYOUT_DISPLAYED: u32 = 31;

/// `D3D12_BARRIER_FLAG_DISCARD`.
const BARRIER_FLAG_DISCARD: u32 = 1;

const SYNC_IMAGE: u32 = 0x1
    | 0x4
    | 0x8
    | 0x10
    | 0x20
    | 0x40
    | 0x80
    | 0x200
    | 0x400
    | 0x800
    | 0x1000;
const ACCESS_IMAGE: u32 = 0x1
    | 0x2
    | 0x4
    | 0x8
    | 0x10
    | 0x20
    | 0x40
    | 0x80
    | 0x200
    | 0x400
    | 0x800
    | 0x1000
    | 0x2000
    | 0x10000;

/// Access compatibility groups for D3D12 Enhanced Global Barriers (Direct queue).
const LAYOUTS: [u32; 5] = [
    0x80 | 0x400 | 0x800 | 0x10,
    0x80 | 0x800 | 0x40 | 0x2000 | 0x10000,
    0x8,
    0x20 | 0x40,
    0x1000,
];

const MOST_GROUPS: u32 = 256;
const MOST_RECORDS: u32 = 1024;
const GROUP_GLOBAL: u32 = 0;
const GROUP_TEXTURE: u32 = 1;
const GROUP_BUFFER: u32 = 2;
const ALL_SUBRESOURCES: u32 = u32::MAX;

/// Every subresource of a texture, as a `D3D12_BARRIER_SUBRESOURCE_RANGE`.
pub(crate) const WHOLE: [u32; 6] = [ALL_SUBRESOURCES, 0, 0, 0, 0, 0];

/// Whether native Enhanced Texture Barriers are active for title textures
/// (`VICTORY_ENHANCED_TEXTURES`, default on; `=0` reverts to legacy states).
///
/// Requires `D3D12_FEATURE_DATA_D3D12_OPTIONS12::EnhancedBarriersSupported`
/// and `ID3D12Device10` on the live host device.
pub(crate) fn title_enhanced() -> bool {
    if !crate::toggled!("VICTORY_ENHANCED_TEXTURES") {
        return false;
    }
    static CAPABLE: OnceLock<bool> = OnceLock::new();
    let Some(host) = crate::host::host() else {
        return false;
    };
    *CAPABLE.get_or_init(|| {
        let supported =
            host.enhanced_barriers() && host.device.cast::<ID3D12Device10>().is_ok();
        tracing::info!(
            supported,
            "barriers: native Enhanced Texture Barriers (VICTORY_ENHANCED_TEXTURES)"
        );
        supported
    })
}

/// Optional opt-in scoped resting-layout brackets (`VICTORY_SCOPED_BARRIERS=1`).
pub(crate) fn scoped_barriers() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::asked_for!("VICTORY_SCOPED_BARRIERS"))
}

fn barrier_merge_setting(value: Option<&str>) -> bool {
    !matches!(value.map(str::trim), Some("0"))
}

fn barrier_merge_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        barrier_merge_setting(std::env::var("VICTORY_BARRIER_MERGE").ok().as_deref())
    })
}

pub(crate) fn coalesce_list_barriers() -> bool {
    crate::toggled!("VICTORY_COALESCE_LIST_BARRIERS")
}

fn mixed_barriers_enabled() -> bool {
    crate::toggled!("VICTORY_COALESCE_MIXED_BARRIERS")
}

fn transition_runs_enabled() -> bool {
    crate::toggled!("VICTORY_TRANSITION_RUNS")
}

/// Saved per-subresource layouts returned by [`to_common`] and restored by
/// [`from_common`].
#[derive(Clone, Debug, Default)]
pub(crate) struct SavedLayouts {
    entries: Vec<([u32; 6], u32)>,
}

/// `D3D12_BARRIER_GROUP` as the title passes it to `BarrierX`.
#[repr(C)]
struct Group {
    kind: u32,
    count: u32,
    records: *const u8,
}

#[repr(C)]
struct BufferRecord {
    sync: [u32; 2],
    access: [u32; 2],
    resource: usize,
    offset: u64,
    size: u64,
}

#[repr(C)]
struct TextureRecord {
    sync: [u32; 2],
    access: [u32; 2],
    layout: [u32; 2],
    resource: usize,
    sub: [u32; 6],
    flags: u32,
    _pad: u32,
}

/// Native `D3D12_GLOBAL_BARRIER` layout.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) struct Global {
    pub(crate) sync: [u32; 2],
    pub(crate) access: [u32; 2],
}

/// Native `D3D12_BUFFER_BARRIER` layout.
#[repr(C)]
#[derive(Clone, Copy)]
#[allow(dead_code)]
pub(crate) struct Buffer {
    pub(crate) sync: [u32; 2],
    pub(crate) access: [u32; 2],
    pub(crate) resource: *mut core::ffi::c_void,
    pub(crate) offset: u64,
    pub(crate) size: u64,
}

/// Native `D3D12_TEXTURE_BARRIER` layout.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct Texture {
    pub(crate) sync: [u32; 2],
    pub(crate) access: [u32; 2],
    pub(crate) layout: [u32; 2],
    resource: *mut core::ffi::c_void,
    pub(crate) sub: [u32; 6],
    flags: u32,
}

// SAFETY: texture pointers reference free-threaded D3D12 COM resources kept
// alive by the owning `HostList` / `PreludePlan` until GPU completion.
unsafe impl Send for Texture {}
// SAFETY: read-only access across prelude worker threads.
unsafe impl Sync for Texture {}

const _: () = assert!(size_of::<Group>() == 16);
const _: () = assert!(size_of::<BufferRecord>() == 40);
const _: () = assert!(size_of::<TextureRecord>() == 64);
const _: () = assert!(size_of::<Global>() == size_of::<D3D12_GLOBAL_BARRIER>());
const _: () = assert!(size_of::<Buffer>() == size_of::<D3D12_BUFFER_BARRIER>());
const _: () = assert!(size_of::<Texture>() == size_of::<D3D12_TEXTURE_BARRIER>());

pub(crate) const FULL: Global = Global {
    sync: [SYNC_ALL, SYNC_ALL],
    access: [ACCESS_COMMON, ACCESS_COMMON],
};

fn written_layout(layout: u32) -> bool {
    matches!(layout, 2 | 3 | 4 | 8 | 10 | 20 | 23 | 26 | 29)
}

/// Translates one side `(layout, access, sync)` of a title texture barrier to
/// its host Enhanced Barrier equivalent.
pub(crate) fn side(layout: u32, access: u32, sync: u32, depth_unordered: bool) -> (u32, u32, u32) {
    let with_copy = |s: u32| {
        if s & SYNC_ALL != 0 || s == SYNC_NONE {
            s
        } else {
            s | SYNC_COPY
        }
    };
    let (layout, access, sync) = match layout {
        LAYOUT_DISPLAYED => (LAYOUT_COMMON, ACCESS_COMMON, SYNC_ALL),
        LAYOUT_UNORDERED_ACCESS | 20 | 26 if depth_unordered => {
            if access == ACCESS_NO_ACCESS {
                (LAYOUT_COMMON, access, sync)
            } else {
                (LAYOUT_COMMON, ACCESS_COMMON, with_copy(sync))
            }
        }
        LAYOUT_SHADER_RESOURCE | LAYOUT_GENERIC_READ | LAYOUT_DIRECT_GENERIC_READ => {
            let layout = if layout == LAYOUT_SHADER_RESOURCE {
                LAYOUT_GENERIC_READ
            } else {
                layout
            };
            if access != ACCESS_NO_ACCESS && access & ACCESS_SHADER_RESOURCE != 0 {
                (layout, access | ACCESS_COPY_SOURCE, with_copy(sync))
            } else {
                (layout, access, sync)
            }
        }
        _ => (layout, access, sync),
    };
    let sync = if sync & SYNC_ALL != 0 || (sync == SYNC_NONE && access != ACCESS_NO_ACCESS) {
        SYNC_ALL
    } else {
        sync
    };
    (layout, access, sync)
}

/// Initial host Enhanced layout for a title texture created in `layout`.
pub(crate) fn made_in(layout: u32, depth_unordered: bool) -> u32 {
    match side(layout, ACCESS_COMMON, SYNC_ALL, depth_unordered).0 {
        LAYOUT_UNDEFINED => LAYOUT_COMMON,
        l => l,
    }
}

/// Maps a legacy console/D3D12 resource state bitmask to the corresponding
/// D3D12 Enhanced Barrier layout.
pub(crate) fn state_layout(state: u32) -> u32 {
    match crate::host::texture_state(state) {
        0 => LAYOUT_COMMON,
        0x4 => LAYOUT_RENDER_TARGET,
        0x8 => LAYOUT_UNORDERED_ACCESS,
        0x10 => LAYOUT_DEPTH_STENCIL_WRITE,
        0x20 => LAYOUT_DEPTH_STENCIL_READ,
        0x40 | 0x80 | 0xc0 => LAYOUT_SHADER_RESOURCE,
        0x400 => LAYOUT_COPY_DEST,
        0x800 => LAYOUT_COPY_SOURCE,
        0x1000 => LAYOUT_RESOLVE_DEST,
        0x2000 => LAYOUT_RESOLVE_SOURCE,
        0x100_0000 => LAYOUT_SHADING_RATE_SOURCE,
        s if s & 0x20 != 0 => LAYOUT_DIRECT_GENERIC_READ,
        _ => LAYOUT_GENERIC_READ,
    }
}

fn texture_access_mask(layout: u32) -> u32 {
    const COMMON: u32 = ACCESS_SHADER_RESOURCE | ACCESS_COPY_DEST | ACCESS_COPY_SOURCE;
    match layout {
        LAYOUT_COMMON => COMMON,
        18 | 24 => COMMON | ACCESS_UNORDERED_ACCESS,
        LAYOUT_GENERIC_READ | 19 | 25 => ACCESS_SHADER_RESOURCE | ACCESS_COPY_SOURCE,
        LAYOUT_UNORDERED_ACCESS | 20 | 26 => ACCESS_UNORDERED_ACCESS,
        LAYOUT_SHADER_RESOURCE | 21 | 27 => ACCESS_SHADER_RESOURCE,
        LAYOUT_COPY_SOURCE | 22 | 28 => ACCESS_COPY_SOURCE,
        LAYOUT_COPY_DEST | 23 | 29 => ACCESS_COPY_DEST,
        LAYOUT_RENDER_TARGET => ACCESS_RENDER_TARGET,
        LAYOUT_DEPTH_STENCIL_WRITE => ACCESS_DEPTH_STENCIL_WRITE | ACCESS_DEPTH_STENCIL_READ,
        LAYOUT_DEPTH_STENCIL_READ => ACCESS_DEPTH_STENCIL_READ,
        LAYOUT_RESOLVE_SOURCE => ACCESS_RESOLVE_SOURCE,
        LAYOUT_RESOLVE_DEST => ACCESS_RESOLVE_DEST,
        _ => 0,
    }
}

/// Whether `layout` already permits `access` with no layout transition.
pub(crate) fn holds(layout: u32, access: u32) -> bool {
    access != ACCESS_COMMON && texture_access_mask(layout) & access == access
}

/// Whether `D3D12_BARRIER_SUBRESOURCE_RANGE` `sub` covers flattened
/// `subresource` on a texture of `shape = [mips, slices, planes]`.
pub(crate) fn subresource_in_range(shape: [u32; 3], sub: [u32; 6], subresource: u32) -> bool {
    let [mips, slices, planes] = shape;
    let Some(total) = mips
        .checked_mul(slices)
        .and_then(|n| n.checked_mul(planes))
    else {
        return false;
    };
    if subresource >= total {
        return false;
    }
    if sub[1] == 0 {
        return sub[0] == ALL_SUBRESOURCES || sub[0] == subresource;
    }
    let mip = subresource % mips;
    let slice = (subresource / mips) % slices;
    let plane = subresource / (mips * slices);
    mip >= sub[0]
        && mip < sub[0].saturating_add(sub[1])
        && slice >= sub[2]
        && slice < sub[2].saturating_add(sub[3])
        && plane >= sub[4]
        && plane < sub[4].saturating_add(sub[5])
}

/// Resolves the current host layout of flattened `subresource` starting from
/// `initial` and applying barrier `(sub, layout)` entries in recording order.
#[allow(dead_code)]
pub(crate) fn resolve_subresource_layout(
    shape: [u32; 3],
    initial: u32,
    entries: impl IntoIterator<Item = ([u32; 6], u32)>,
    subresource: u32,
) -> Option<u32> {
    let [mips, slices, planes] = shape;
    let total = mips.checked_mul(slices)?.checked_mul(planes)?;
    if subresource >= total {
        return None;
    }
    let mut layout = initial;
    for (sub, stated) in entries {
        if subresource_in_range(shape, sub, subresource) {
            layout = stated;
        }
    }
    Some(layout)
}

fn resting_scope(layout: u32, scoped: bool) -> (u32, u32) {
    match layout {
        LAYOUT_UNDEFINED => (SYNC_NONE, ACCESS_NO_ACCESS),
        _ if !scoped => (SYNC_ALL, ACCESS_COMMON),
        LAYOUT_RENDER_TARGET => (SYNC_RENDER_TARGET, ACCESS_RENDER_TARGET),
        LAYOUT_UNORDERED_ACCESS | 20 | 26 => {
            (SYNC_ALL_SHADING | SYNC_CLEAR_UAV, ACCESS_UNORDERED_ACCESS)
        }
        LAYOUT_DEPTH_STENCIL_WRITE => (
            SYNC_DEPTH_STENCIL,
            ACCESS_DEPTH_STENCIL_WRITE | ACCESS_DEPTH_STENCIL_READ,
        ),
        LAYOUT_DEPTH_STENCIL_READ => (SYNC_DEPTH_STENCIL, ACCESS_DEPTH_STENCIL_READ),
        LAYOUT_SHADER_RESOURCE | 21 | 27 => (SYNC_ALL_SHADING, ACCESS_SHADER_RESOURCE),
        LAYOUT_COPY_SOURCE | 22 | 28 => (SYNC_COPY, ACCESS_COPY_SOURCE),
        LAYOUT_COPY_DEST | 23 | 29 => (SYNC_COPY, ACCESS_COPY_DEST),
        LAYOUT_RESOLVE_SOURCE => (SYNC_RESOLVE, ACCESS_RESOLVE_SOURCE),
        LAYOUT_RESOLVE_DEST => (SYNC_RESOLVE, ACCESS_RESOLVE_DEST),
        _ => (SYNC_ALL, ACCESS_COMMON),
    }
}

fn target_sync_for_access(access: u32, layout: u32) -> u32 {
    if access == ACCESS_COMMON {
        return SYNC_ALL;
    }
    let mut sync = 0u32;
    if access & (ACCESS_COPY_DEST | ACCESS_COPY_SOURCE) != 0 {
        sync |= SYNC_COPY;
    }
    if access & (ACCESS_SHADER_RESOURCE | ACCESS_UNORDERED_ACCESS) != 0 {
        sync |= SYNC_ALL_SHADING;
    }
    if access & (ACCESS_DEPTH_STENCIL_WRITE | ACCESS_DEPTH_STENCIL_READ) != 0
        || matches!(layout, LAYOUT_DEPTH_STENCIL_WRITE | LAYOUT_DEPTH_STENCIL_READ)
    {
        sync |= SYNC_DEPTH_STENCIL;
    }
    if access & ACCESS_RENDER_TARGET != 0 || layout == LAYOUT_RENDER_TARGET {
        sync |= SYNC_RENDER_TARGET;
    }
    if sync == 0 { SYNC_ALL } else { sync }
}

fn target_layout_for_access(access: u32) -> u32 {
    match access {
        ACCESS_COPY_DEST => LAYOUT_COPY_DEST,
        ACCESS_SHADER_RESOURCE => LAYOUT_SHADER_RESOURCE,
        ACCESS_UNORDERED_ACCESS => LAYOUT_UNORDERED_ACCESS,
        ACCESS_DEPTH_STENCIL_WRITE => LAYOUT_DEPTH_STENCIL_WRITE,
        _ if (access & (ACCESS_SHADER_RESOURCE | ACCESS_COPY_SOURCE))
            == (ACCESS_SHADER_RESOURCE | ACCESS_COPY_SOURCE) =>
        {
            LAYOUT_GENERIC_READ
        }
        _ => LAYOUT_COPY_SOURCE,
    }
}

fn around_resource_layout(
    resource: *mut core::ffi::c_void,
    sub: [u32; 6],
    from_layout: u32,
    to_layout: u32,
    access: u32,
) -> [Texture; 2] {
    let used = target_sync_for_access(access, to_layout);
    let (sync_back, held) = resting_scope(from_layout, scoped_barriers());
    let before = if from_layout == LAYOUT_UNDEFINED {
        SYNC_NONE
    } else {
        SYNC_ALL
    };
    let to_access = if access == ACCESS_COMMON {
        ACCESS_COMMON
    } else {
        access
    };
    [
        Texture {
            sync: [before, used],
            access: [held, to_access],
            layout: [from_layout, to_layout],
            resource,
            sub,
            flags: 0,
        },
        Texture {
            sync: [used, sync_back],
            access: [to_access, held],
            layout: [to_layout, from_layout],
            resource,
            sub,
            flags: 0,
        },
    ]
}

fn bracket_range(
    resource: *mut core::ffi::c_void,
    sub: [u32; 6],
    layout: u32,
    access: u32,
) -> Option<[Texture; 2]> {
    (!holds(layout, access)).then(|| {
        around_resource_layout(resource, sub, layout, target_layout_for_access(access), access)
    })
}

/// Builds `(before, after)` Enhanced texture barriers bracketing `texture` for
/// `access` (`ACCESS_COPY_SOURCE`, `ACCESS_COPY_DEST`, `ACCESS_SHADER_RESOURCE`,
/// or `ACCESS_SHADER_RESOURCE | ACCESS_COPY_SOURCE`).
pub(crate) fn bracket(
    texture: &crate::resource::HostTexture,
    access: u32,
) -> (Vec<Texture>, Vec<Texture>) {
    let mut there = Vec::new();
    let mut back = Vec::new();
    append_bracket(texture, access, &mut there, &mut back);
    (there, back)
}

/// Appends only required layout transitions for `texture` into `there` / `back`.
pub(crate) fn append_bracket(
    texture: &crate::resource::HostTexture,
    access: u32,
    there: &mut Vec<Texture>,
    back: &mut Vec<Texture>,
) {
    let raw = texture.texture.as_raw();
    for (sub, layout) in texture.layouts() {
        if let Some([to, from]) = bracket_range(raw, sub, layout, access) {
            there.push(to);
            back.push(from);
        }
    }
}

/// Appends first-upload aliasing bracket (`LAYOUT_UNDEFINED -> LAYOUT_COPY_DEST
/// -> resting_layout`) for a freshly placed Enhanced texture in a reused pool
/// block without emitting any legacy `ALIASING` barrier.
pub(crate) fn append_first_upload_bracket(
    texture: &crate::resource::HostTexture,
    there: &mut Vec<Texture>,
    back: &mut Vec<Texture>,
) {
    let raw = texture.texture.as_raw();
    for (sub, layout) in texture.layouts() {
        let (sync_back, held) = resting_scope(layout, scoped_barriers());
        there.push(Texture {
            sync: [SYNC_NONE, SYNC_COPY],
            access: [ACCESS_NO_ACCESS, ACCESS_COPY_DEST],
            layout: [LAYOUT_UNDEFINED, LAYOUT_COPY_DEST],
            resource: raw,
            sub,
            flags: BARRIER_FLAG_DISCARD,
        });
        if layout != LAYOUT_COPY_DEST {
            back.push(Texture {
                sync: [SYNC_COPY, sync_back],
                access: [ACCESS_COPY_DEST, held],
                layout: [LAYOUT_COPY_DEST, layout],
                resource: raw,
                sub,
                flags: 0,
            });
        }
    }
}

/// Whether a prelude upload may be prepended without a separate
/// `ExecuteCommandLists` boundary.
#[allow(dead_code)]
pub(crate) fn can_prepend_upload(back: &[Texture], scoped: bool) -> bool {
    !scoped || back.is_empty()
}

/// Transitions an Enhanced title texture's subresources into `LAYOUT_COMMON`
/// ahead of an external SDK boundary (Streamline / FSR / Cross-Queue) and
/// returns its previous layouts for [`from_common`]. Returns `None` for legacy
/// textures (`!tex.is_enhanced()`).
pub(crate) fn to_common(
    list7: &ID3D12GraphicsCommandList7,
    tex: &crate::resource::HostTexture,
    is_compute: bool,
) -> Option<SavedLayouts> {
    if !tex.is_enhanced() {
        return None;
    }
    let entries = tex.layouts();
    let raw = tex.texture.as_raw();
    let mut barriers = Vec::new();
    for &(sub, layout) in &entries {
        if layout != LAYOUT_COMMON {
            let (sb, ab) = if layout == LAYOUT_UNDEFINED {
                (SYNC_NONE, ACCESS_NO_ACCESS)
            } else {
                (SYNC_ALL, ACCESS_COMMON)
            };
            let t = Texture {
                sync: [sb, SYNC_ALL],
                access: [ab, ACCESS_COMMON],
                layout: [layout, LAYOUT_COMMON],
                resource: raw,
                sub,
                flags: 0,
            };
            barriers.push(if is_compute {
                sanitize_compute_texture(&t)
            } else {
                t
            });
        }
    }
    if !barriers.is_empty() {
        record_textures7(list7, &barriers);
        tex.set_layout(WHOLE, LAYOUT_COMMON);
    }
    Some(SavedLayouts { entries })
}

/// Restores an Enhanced title texture's layouts from `LAYOUT_COMMON` after an
/// external SDK boundary (`to_common`).
pub(crate) fn from_common(
    list7: &ID3D12GraphicsCommandList7,
    tex: &crate::resource::HostTexture,
    saved: SavedLayouts,
    is_compute: bool,
) {
    if !tex.is_enhanced() {
        return;
    }
    let raw = tex.texture.as_raw();
    let mut barriers = Vec::new();
    for &(sub, layout) in &saved.entries {
        if layout != LAYOUT_COMMON {
            let (sa, aa) = if layout == LAYOUT_UNDEFINED {
                (SYNC_NONE, ACCESS_NO_ACCESS)
            } else {
                (SYNC_ALL, ACCESS_COMMON)
            };
            let t = Texture {
                sync: [SYNC_ALL, sa],
                access: [ACCESS_COMMON, aa],
                layout: [LAYOUT_COMMON, layout],
                resource: raw,
                sub,
                flags: 0,
            };
            barriers.push(if is_compute {
                sanitize_compute_texture(&t)
            } else {
                t
            });
        }
    }
    if !barriers.is_empty() {
        record_textures7(list7, &barriers);
    }
    for (sub, layout) in saved.entries {
        tex.set_layout(sub, layout);
    }
}

/// Brackets `body()` by transitioning `tex` into `(layout, access)` and back
/// to its tracked per-subresource layouts via Enhanced Barriers.
pub(crate) fn around(
    list7: &ID3D12GraphicsCommandList7,
    tex: &crate::resource::HostTexture,
    access: u32,
    layout: u32,
    is_compute: bool,
    body: impl FnOnce(),
) {
    let raw = tex.texture.as_raw();
    let mut pre = Vec::new();
    let mut post = Vec::new();
    for (sub, cur) in tex.layouts() {
        if !holds(cur, access) || (access == ACCESS_COMMON && cur != layout) {
            let [mut to, mut from] = around_resource_layout(raw, sub, cur, layout, access);
            if is_compute {
                to = sanitize_compute_texture(&to);
                from = sanitize_compute_texture(&from);
            }
            pre.push(to);
            post.push(from);
        }
    }
    if !pre.is_empty() {
        record_textures7(list7, &pre);
    }
    body();
    if !post.is_empty() {
        record_textures7(list7, &post);
    }
}

fn legacy_state_for_access(access: u32, layout: u32) -> u32 {
    match layout {
        LAYOUT_COPY_SOURCE => 0x800,
        LAYOUT_COPY_DEST => 0x400,
        LAYOUT_UNORDERED_ACCESS => 0x8,
        LAYOUT_RENDER_TARGET => 0x4,
        LAYOUT_DEPTH_STENCIL_WRITE => 0x10,
        LAYOUT_SHADER_RESOURCE => 0x80,
        _ => match access {
            ACCESS_COPY_SOURCE => 0x800,
            ACCESS_COPY_DEST => 0x400,
            ACCESS_UNORDERED_ACCESS => 0x8,
            ACCESS_DEPTH_STENCIL_WRITE => 0x10,
            ACCESS_SHADER_RESOURCE => 0x80,
            _ => 0,
        },
    }
}

/// Brackets `body()` on `resource` using Enhanced Barriers when `resource` is
/// a live Enhanced title texture, or falls back transparently to legacy
/// `ResourceBarrier` transitions (`legacy_before <-> target`) for layer-owned
/// textures or when `VICTORY_ENHANCED_TEXTURES=0`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn bracket_raw(
    list: &ID3D12GraphicsCommandList,
    list7: Option<&ID3D12GraphicsCommandList7>,
    resource: &ID3D12Resource,
    legacy_before: u32,
    access: u32,
    layout: u32,
    is_compute: bool,
    body: impl FnOnce(),
) {
    if let Some(tex) = crate::resource::host_copy_by_raw(resource.as_raw() as usize)
        .filter(|t| t.is_enhanced())
    {
        if let Some(l7) = list7 {
            around(l7, &tex, access, layout, is_compute, body);
            return;
        }
        if let Ok(l7) = list.cast::<ID3D12GraphicsCommandList7>() {
            around(&l7, &tex, access, layout, is_compute, body);
            return;
        }
    }
    let before = crate::host::legal_state(resource, legacy_before);
    let wanted = crate::host::legal_state(resource, legacy_state_for_access(access, layout));
    if before != wanted {
        // SAFETY: open command list and live texture.
        unsafe {
            crate::barstat::rb(
                list,
                &[crate::host::transition(
                    resource,
                    D3D12_RESOURCE_STATES(before as i32),
                    D3D12_RESOURCE_STATES(wanted as i32),
                )],
            );
        }
    }
    body();
    if before != wanted {
        // SAFETY: open command list and live texture.
        unsafe {
            crate::barstat::rb(
                list,
                &[crate::host::transition(
                    resource,
                    D3D12_RESOURCE_STATES(wanted as i32),
                    D3D12_RESOURCE_STATES(before as i32),
                )],
            );
        }
    }
}

/// Brackets `body()` on `tex` during command-list recording using
/// `list.layouts_of_now(tex)` (never reading stale global `tex.layouts()`
/// alone and never mutating `tex.set_layout`), automatically flushing
/// `pending_barriers` and keeping `tex` alive on `list`.
pub(crate) fn around_in_list(
    list: &HostList,
    tex: &crate::resource::HostTexture,
    access: u32,
    layout: u32,
    body: impl FnOnce(),
) {
    list.flush_pending_barriers();
    let raw = tex.texture.as_raw();
    if let Some(arc) = crate::resource::host_copy_by_raw(raw as usize) {
        list.keep_enhanced(&arc);
    }
    let l7_owned;
    let l7 = match list.enhanced_list7() {
        Some(l7) => Some(l7),
        None => {
            l7_owned = list.list.cast::<ID3D12GraphicsCommandList7>().ok();
            l7_owned.as_ref()
        }
    };
    let Some(list7) = l7 else {
        body();
        return;
    };
    let cur_layouts = list.layouts_of_now(tex);
    let mut pre = Vec::new();
    let mut post = Vec::new();
    for (sub, cur) in cur_layouts {
        if !holds(cur, access) || (access == ACCESS_COMMON && cur != layout) {
            let [mut to, mut from] = around_resource_layout(raw, sub, cur, layout, access);
            if list.is_compute {
                to = sanitize_compute_texture(&to);
                from = sanitize_compute_texture(&from);
            }
            pre.push(to);
            post.push(from);
        }
    }
    if !pre.is_empty() {
        record_textures7(list7, &pre);
    }
    body();
    if !post.is_empty() {
        record_textures7(list7, &post);
    }
}

/// First-upload Enhanced aliasing bracket (`LAYOUT_UNDEFINED -> LAYOUT_COPY_DEST`
/// with `BARRIER_FLAG_DISCARD`, then back to `list.layouts_of_now(tex)`) for
/// synchronous in-list uploads of pooled Enhanced textures (`texture.rs::record_upload`),
/// replacing legacy `D3D12_RESOURCE_BARRIER_TYPE_ALIASING`.
pub(crate) fn first_upload_in_list(
    list: &HostList,
    tex: &crate::resource::HostTexture,
    body: impl FnOnce(),
) {
    list.flush_pending_barriers();
    let raw = tex.texture.as_raw();
    if let Some(arc) = crate::resource::host_copy_by_raw(raw as usize) {
        list.keep_enhanced(&arc);
    }
    let l7_owned;
    let l7 = match list.enhanced_list7() {
        Some(l7) => Some(l7),
        None => {
            l7_owned = list.list.cast::<ID3D12GraphicsCommandList7>().ok();
            l7_owned.as_ref()
        }
    };
    let Some(list7) = l7 else {
        body();
        return;
    };
    let cur_layouts = list.layouts_of_now(tex);
    let mut pre = Vec::with_capacity(cur_layouts.len());
    let mut post = Vec::with_capacity(cur_layouts.len());
    for (sub, layout) in cur_layouts {
        let (sync_back, held) = resting_scope(layout, scoped_barriers());
        let mut to = Texture {
            sync: [SYNC_NONE, SYNC_COPY],
            access: [ACCESS_NO_ACCESS, ACCESS_COPY_DEST],
            layout: [LAYOUT_UNDEFINED, LAYOUT_COPY_DEST],
            resource: raw,
            sub,
            flags: BARRIER_FLAG_DISCARD,
        };
        if list.is_compute {
            to = sanitize_compute_texture(&to);
        }
        pre.push(to);
        if layout != LAYOUT_COPY_DEST {
            let mut from = Texture {
                sync: [SYNC_COPY, sync_back],
                access: [ACCESS_COPY_DEST, held],
                layout: [LAYOUT_COPY_DEST, layout],
                resource: raw,
                sub,
                flags: 0,
            };
            if list.is_compute {
                from = sanitize_compute_texture(&from);
            }
            post.push(from);
        }
    }
    if !pre.is_empty() {
        record_textures7(list7, &pre);
    }
    body();
    if !post.is_empty() {
        record_textures7(list7, &post);
    }
}

/// Transitions an Enhanced title texture into `LAYOUT_COMMON` during command-list
/// recording using `list.layouts_of_now(tex)` without mutating global
/// `tex.set_layout`. Must be paired with [`from_common_in_list`] on the same list.
pub(crate) fn to_common_in_list(
    list: &HostList,
    tex: &crate::resource::HostTexture,
) -> Option<SavedLayouts> {
    if !tex.is_enhanced() {
        return None;
    }
    list.flush_pending_barriers();
    let raw = tex.texture.as_raw();
    if let Some(arc) = crate::resource::host_copy_by_raw(raw as usize) {
        list.keep_enhanced(&arc);
    }
    let l7_owned;
    let list7 = match list.enhanced_list7() {
        Some(l7) => l7,
        None => {
            l7_owned = list.list.cast::<ID3D12GraphicsCommandList7>().ok()?;
            &l7_owned
        }
    };
    let entries = list.layouts_of_now(tex);
    let mut barriers = Vec::new();
    for &(sub, layout) in &entries {
        if layout != LAYOUT_COMMON {
            let (sb, ab) = if layout == LAYOUT_UNDEFINED {
                (SYNC_NONE, ACCESS_NO_ACCESS)
            } else {
                (SYNC_ALL, ACCESS_COMMON)
            };
            let t = Texture {
                sync: [sb, SYNC_ALL],
                access: [ab, ACCESS_COMMON],
                layout: [layout, LAYOUT_COMMON],
                resource: raw,
                sub,
                flags: 0,
            };
            barriers.push(if list.is_compute {
                sanitize_compute_texture(&t)
            } else {
                t
            });
        }
    }
    if !barriers.is_empty() {
        record_textures7(list7, &barriers);
    }
    Some(SavedLayouts { entries })
}

/// Restores an Enhanced title texture from `LAYOUT_COMMON` back to `saved` on
/// `list` (paired with [`to_common_in_list`]) without mutating global `tex.set_layout`.
pub(crate) fn from_common_in_list(
    list: &HostList,
    tex: &crate::resource::HostTexture,
    saved: SavedLayouts,
) {
    if !tex.is_enhanced() {
        return;
    }
    list.flush_pending_barriers();
    let l7_owned;
    let Some(list7) = (match list.enhanced_list7() {
        Some(l7) => Some(l7),
        None => {
            l7_owned = list.list.cast::<ID3D12GraphicsCommandList7>().ok();
            l7_owned.as_ref()
        }
    }) else {
        return;
    };
    let raw = tex.texture.as_raw();
    let mut barriers = Vec::new();
    for &(sub, layout) in &saved.entries {
        if layout != LAYOUT_COMMON {
            let (sa, aa) = if layout == LAYOUT_UNDEFINED {
                (SYNC_NONE, ACCESS_NO_ACCESS)
            } else {
                (SYNC_ALL, ACCESS_COMMON)
            };
            let t = Texture {
                sync: [SYNC_ALL, sa],
                access: [ACCESS_COMMON, aa],
                layout: [LAYOUT_COMMON, layout],
                resource: raw,
                sub,
                flags: 0,
            };
            barriers.push(if list.is_compute {
                sanitize_compute_texture(&t)
            } else {
                t
            });
        }
    }
    if !barriers.is_empty() {
        record_textures7(list7, &barriers);
    }
}

/// List-recording variant of [`bracket_raw`]: routes Enhanced title textures
/// through [`around_in_list`] (using `list.layouts_of_now` and flushing
/// `pending_barriers`), or falls back to legacy `ResourceBarrier` for
/// layer-owned / legacy textures.
pub(crate) fn bracket_raw_in_list(
    list: &HostList,
    resource: &ID3D12Resource,
    legacy_before: u32,
    access: u32,
    layout: u32,
    body: impl FnOnce(),
) {
    list.flush_pending_barriers();
    if let Some(tex) = crate::resource::host_copy_by_raw(resource.as_raw() as usize)
        .filter(|t| t.is_enhanced())
    {
        list.keep_enhanced(&tex);
        around_in_list(list, &tex, access, layout, body);
        return;
    }
    let before = crate::host::legal_state(resource, legacy_before);
    let wanted = crate::host::legal_state(resource, legacy_state_for_access(access, layout));
    if before != wanted {
        // SAFETY: open command list and live texture.
        unsafe {
            crate::barstat::rb(
                &list.list,
                &[crate::host::transition(
                    resource,
                    D3D12_RESOURCE_STATES(before as i32),
                    D3D12_RESOURCE_STATES(wanted as i32),
                )],
            );
        }
    }
    body();
    if before != wanted {
        // SAFETY: open command list and live texture.
        unsafe {
            crate::barstat::rb(
                &list.list,
                &[crate::host::transition(
                    resource,
                    D3D12_RESOURCE_STATES(wanted as i32),
                    D3D12_RESOURCE_STATES(before as i32),
                )],
            );
        }
    }
}

/// List-recording variant of [`uav_or_legacy`]: uses `list.layouts_of_now` for
/// Enhanced title textures (flushing `pending_barriers` and keeping `tex` alive),
/// or emits a legacy per-resource UAV barrier otherwise.
pub(crate) fn uav_or_legacy_in_list(list: &HostList, resource: &ID3D12Resource) {
    list.flush_pending_barriers();
    if let Some(tex) = crate::resource::host_copy_by_raw(resource.as_raw() as usize)
        .filter(|t| t.is_enhanced())
    {
        list.keep_enhanced(&tex);
        let sync = if list.is_compute {
            SYNC_COMPUTE_SHADING
        } else {
            SYNC_ALL_SHADING
        };
        let mut barriers = Vec::new();
        for (sub, cur) in list.layouts_of_now(&tex) {
            let b = Texture {
                sync: [sync, sync],
                access: [ACCESS_UNORDERED_ACCESS, ACCESS_UNORDERED_ACCESS],
                layout: [cur, cur],
                resource: resource.as_raw(),
                sub,
                flags: 0,
            };
            barriers.push(if list.is_compute {
                sanitize_compute_texture(&b)
            } else {
                b
            });
        }
        if let Some(l7) = list.enhanced_list7() {
            record_textures7(l7, &barriers);
            return;
        }
        if let Ok(l7) = list.list.cast::<ID3D12GraphicsCommandList7>() {
            record_textures7(&l7, &barriers);
            return;
        }
    }
    let mut barrier = D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        ..Default::default()
    };
    // SAFETY: live resource for a legacy UAV barrier on an open command list.
    unsafe {
        barrier.Anonymous.UAV = std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
            pResource: std::mem::ManuallyDrop::new(Some(resource.clone())),
        });
        crate::barstat::rb(&list.list, &[barrier]);
    }
}

/// Emits a UAV->UAV barrier on `resource`: uses an Enhanced texture barrier
/// when `resource` is an Enhanced title texture (never touching legacy
/// `ResourceBarrier`), or a legacy per-resource UAV barrier otherwise.
#[allow(dead_code)]
pub(crate) fn uav_or_legacy(
    list: &ID3D12GraphicsCommandList,
    list7: Option<&ID3D12GraphicsCommandList7>,
    resource: &ID3D12Resource,
    is_compute: bool,
) {
    if let Some(tex) = crate::resource::host_copy_by_raw(resource.as_raw() as usize)
        .filter(|t| t.is_enhanced())
    {
        let sync = if is_compute {
            SYNC_COMPUTE_SHADING
        } else {
            SYNC_ALL_SHADING
        };
        let mut barriers = Vec::new();
        for (sub, cur) in tex.layouts() {
            let b = Texture {
                sync: [sync, sync],
                access: [ACCESS_UNORDERED_ACCESS, ACCESS_UNORDERED_ACCESS],
                layout: [cur, cur],
                resource: resource.as_raw(),
                sub,
                flags: 0,
            };
            barriers.push(if is_compute {
                sanitize_compute_texture(&b)
            } else {
                b
            });
        }
        if let Some(l7) = list7 {
            record_textures7(l7, &barriers);
            return;
        }
        if let Ok(l7) = list.cast::<ID3D12GraphicsCommandList7>() {
            record_textures7(&l7, &barriers);
            return;
        }
    }
    let mut barrier = D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        ..Default::default()
    };
    // SAFETY: live resource for a legacy UAV barrier on an open command list.
    unsafe {
        barrier.Anonymous.UAV = std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
            pResource: std::mem::ManuallyDrop::new(Some(resource.clone())),
        });
        crate::barstat::rb(list, &[barrier]);
    }
}

/// Barriers taking an Enhanced depth texture from `LAYOUT_COMMON` into
/// `LAYOUT_DEPTH_STENCIL_WRITE` and back around a plane-copy graphics pass.
#[allow(dead_code)]
pub(crate) fn depth_written(texture: &crate::resource::HostTexture) -> [Texture; 2] {
    let resource = texture.texture.as_raw();
    [
        Texture {
            sync: [SYNC_ALL, SYNC_DEPTH_STENCIL],
            access: [ACCESS_COMMON, ACCESS_DEPTH_STENCIL_WRITE],
            layout: [LAYOUT_COMMON, LAYOUT_DEPTH_STENCIL_WRITE],
            resource,
            sub: WHOLE,
            flags: 0,
        },
        Texture {
            sync: [SYNC_DEPTH_STENCIL, SYNC_ALL],
            access: [ACCESS_DEPTH_STENCIL_WRITE, ACCESS_COMMON],
            layout: [LAYOUT_DEPTH_STENCIL_WRITE, LAYOUT_COMMON],
            resource,
            sub: WHOLE,
            flags: 0,
        },
    ]
}

/// Diagnostic helper: returns Enhanced barriers around a copy out of
/// subresource 0 of `texture` when the list's last title use required a
/// non-copyable layout.
#[cfg(feature = "diagnostics")]
#[allow(dead_code)]
pub(crate) fn read_first(texture: &ID3D12Resource, last: u32, depth: bool) -> Option<[Texture; 2]> {
    let layout = match last {
        0x4 => LAYOUT_RENDER_TARGET,
        0x8 if !depth => LAYOUT_UNORDERED_ACCESS,
        0x10 => LAYOUT_DEPTH_STENCIL_WRITE,
        _ => return None,
    };
    Some(around_resource_layout(
        texture.as_raw(),
        [0, 0, 0, 0, 0, 0],
        layout,
        LAYOUT_COPY_SOURCE,
        ACCESS_COPY_SOURCE,
    ))
}

/// Emits `barriers` into `list` via `ID3D12GraphicsCommandList7::Barrier`,
/// automatically sanitizing for `COMPUTE` queues when needed.
pub(crate) fn record_textures(list: &ID3D12GraphicsCommandList, barriers: &[Texture]) {
    if barriers.is_empty() {
        return;
    }
    let Ok(list7) = list.cast::<ID3D12GraphicsCommandList7>() else {
        return;
    };
    // SAFETY: plain queue-type query on a live command list.
    let compute = unsafe { list7.GetType() } == D3D12_COMMAND_LIST_TYPE_COMPUTE;
    if compute {
        let sanitized: Vec<_> = barriers.iter().map(sanitize_compute_texture).collect();
        record(&list7, &[], &sanitized);
    } else {
        record(&list7, &[], barriers);
    }
}

pub(crate) fn record_textures7(list7: &ID3D12GraphicsCommandList7, barriers: &[Texture]) {
    if !barriers.is_empty() {
        record(list7, &[], barriers);
    }
}

impl Global {
    pub(crate) fn orders_indirect(&self) -> bool {
        self.sync[1] & (SYNC_ALL | SYNC_EXECUTE_INDIRECT) != 0
            && (self.access[1] == ACCESS_COMMON || self.access[1] & ACCESS_INDIRECT_ARGUMENT != 0)
    }

    fn global_takes(&self) -> bool {
        let [before, after] = self.access;
        if before == ACCESS_COMMON || after == ACCESS_COMMON {
            return after == ACCESS_COMMON && before != ACCESS_NO_ACCESS;
        }
        if before == ACCESS_NO_ACCESS || after == ACCESS_NO_ACCESS {
            return false;
        }
        let all_tex = LAYOUTS.iter().fold(0u32, |all, l| all | l);
        let textures = (before | after) & all_tex;
        LAYOUTS.iter().any(|layout| textures & !layout == 0)
    }

    fn known(&self) -> bool {
        let access = |a: u32| a == ACCESS_NO_ACCESS || a & !ACCESS_IMAGE == 0;
        self.sync.iter().all(|&s| s & !SYNC_IMAGE == 0) && self.access.iter().all(|&a| access(a))
    }
}

impl Texture {
    fn discards_contents(&self) -> bool {
        self.flags & BARRIER_FLAG_DISCARD != 0 || self.layout.contains(&LAYOUT_UNDEFINED)
    }

    fn ordering_boundary(&self) -> bool {
        self.flags != 0
            || self.layout.contains(&LAYOUT_UNDEFINED)
            || self.access.contains(&ACCESS_NO_ACCESS)
            || self.sync.iter().any(|s| s & SYNC_SPLIT != 0)
    }
}

fn layout_touches_twin(layout: u32) -> bool {
    matches!(
        layout,
        LAYOUT_COMMON | LAYOUT_UNORDERED_ACCESS | 18 | 20 | 24 | 26
    )
}

fn twin_barrier_actions(from: u32, to: u32, flags: u32) -> (bool, Option<bool>) {
    let emit_global = layout_touches_twin(from) || layout_touches_twin(to);
    let discarded = (flags & BARRIER_FLAG_DISCARD) != 0;
    let is_uav = |l: u32| matches!(l, LAYOUT_UNORDERED_ACCESS | 20 | 26);
    let copy = if is_uav(to) && !discarded && !is_uav(from) && from != LAYOUT_UNDEFINED {
        Some(true)
    } else if is_uav(from) && !discarded && !is_uav(to) && to != LAYOUT_UNDEFINED {
        Some(false)
    } else {
        None
    };
    (emit_global, copy)
}

fn has_split(g: Global) -> bool {
    g.sync.iter().any(|&s| s & SYNC_SPLIT != 0)
}

fn expand_sync(s: u32) -> u32 {
    let mut bits = s;
    if s & SYNC_DRAW != 0 {
        bits |= SYNC_INDEX_INPUT
            | SYNC_VERTEX_SHADING
            | SYNC_PIXEL_SHADING
            | SYNC_DEPTH_STENCIL
            | SYNC_RENDER_TARGET;
    }
    if s & SYNC_ALL_SHADING != 0 {
        bits |= SYNC_VERTEX_SHADING | SYNC_PIXEL_SHADING | SYNC_COMPUTE_SHADING;
    }
    bits
}

fn sync_covers(a: u32, b: u32) -> bool {
    a & SYNC_ALL != 0 || expand_sync(a) & expand_sync(b) == expand_sync(b)
}

fn access_covers(a: u32, b: u32) -> bool {
    a == b
        || (a == ACCESS_COMMON && b != ACCESS_NO_ACCESS)
        || (a != ACCESS_NO_ACCESS && b != ACCESS_NO_ACCESS && b != ACCESS_COMMON && a & b == b)
}

fn merge_access(a: u32, b: u32) -> Option<u32> {
    if a == ACCESS_NO_ACCESS || b == ACCESS_NO_ACCESS {
        return None;
    }
    Some(if a == ACCESS_COMMON || b == ACCESS_COMMON {
        ACCESS_COMMON
    } else {
        a | b
    })
}

fn dedup_globals(kept: &mut Vec<Global>) {
    if kept.len() > 1 {
        dedup_globals_with(kept, barrier_merge_enabled());
    }
}

/// Deduplicates, same-sync merges, and subsumption-prunes `Global` barriers
/// in place while preserving split barrier pairing and `D3D12` validity.
pub(crate) fn dedup_globals_with(kept: &mut Vec<Global>, merge_enabled: bool) {
    if merge_enabled && kept.len() > 1 {
        if kept.contains(&FULL) {
            kept.retain(|&g| has_split(g));
            kept.insert(0, FULL);
            return;
        }
        let mut merged = Vec::with_capacity(kept.len());
        for &g in kept.iter() {
            if has_split(g) {
                merged.push(g);
                continue;
            }
            let mut combined = false;
            for prev in &mut merged {
                if has_split(*prev) {
                    continue;
                }
                if prev.sync == g.sync
                    && let (Some(a0), Some(a1)) = (
                        merge_access(prev.access[0], g.access[0]),
                        merge_access(prev.access[1], g.access[1]),
                    )
                {
                    let candidate = Global {
                        sync: prev.sync,
                        access: [a0, a1],
                    };
                    if candidate.global_takes() {
                        *prev = candidate;
                        combined = true;
                        break;
                    }
                }
            }
            if !combined {
                merged.push(g);
            }
        }
        let covers = |a: Global, b: Global| {
            sync_covers(a.sync[0], b.sync[0])
                && sync_covers(a.sync[1], b.sync[1])
                && access_covers(a.access[0], b.access[0])
                && access_covers(a.access[1], b.access[1])
        };
        kept.clear();
        for (i, &g) in merged.iter().enumerate() {
            let covered = !has_split(g)
                && merged.iter().enumerate().any(|(j, &other)| {
                    i != j
                        && !has_split(other)
                        && covers(other, g)
                        && !(i < j && covers(g, other))
                });
            if !covered {
                kept.push(g);
            }
        }
        return;
    }
    if kept.len() <= 1 {
        return;
    }
    if kept.contains(&FULL) {
        kept.retain(|&g| has_split(g));
        kept.insert(0, FULL);
        return;
    }
    let mut write = 0;
    for read in 0..kept.len() {
        let g = kept[read];
        if !kept[..write].contains(&g) {
            kept[write] = g;
            write += 1;
        }
    }
    kept.truncate(write);
}

fn compute_sync(sync: u32) -> u32 {
    const VALID: u32 = SYNC_ALL
        | SYNC_COMPUTE_SHADING
        | SYNC_RAYTRACING
        | SYNC_COPY
        | SYNC_EXECUTE_INDIRECT
        | 0x4000
        | SYNC_CLEAR_UAV
        | SYNC_BUILD_RTAS
        | SYNC_COPY_RTAS
        | SYNC_SPLIT;
    // `SYNC_ALL_SHADING` (0x1000) and `SYNC_NON_PIXEL_SHADING` (0x2000) include
    // graphics shader stages forbidden on a `COMPUTE` command list; narrow both
    // to `SYNC_COMPUTE_SHADING | SYNC_RAYTRACING`.
    const GRAPHICS_SHADING: u32 = SYNC_ALL_SHADING | 0x2000;
    if sync == SYNC_NONE || sync == SYNC_ALL {
        return sync;
    }
    let mut kept = sync & VALID;
    if kept & SYNC_ALL != 0 {
        return SYNC_ALL;
    }
    if sync & GRAPHICS_SHADING != 0 {
        kept |= SYNC_COMPUTE_SHADING | SYNC_RAYTRACING;
    }
    if sync & !(VALID | GRAPHICS_SHADING) != 0 {
        kept | SYNC_COMPUTE_SHADING
    } else {
        kept
    }
}

fn compute_global_side(sync: u32, access: u32) -> (u32, u32) {
    let sync = compute_sync(sync);
    if sync == SYNC_NONE || access == ACCESS_NO_ACCESS {
        return (sync, ACCESS_NO_ACCESS);
    }
    const VALID: u32 = ACCESS_CONSTANT_BUFFER
        | ACCESS_UNORDERED_ACCESS
        | ACCESS_SHADER_RESOURCE
        | ACCESS_INDIRECT_ARGUMENT
        | ACCESS_COPY_DEST
        | ACCESS_COPY_SOURCE
        | ACCESS_RTAS_READ
        | ACCESS_RTAS_WRITE;
    if access == ACCESS_COMMON {
        return (sync, ACCESS_COMMON);
    }
    let kept = access & VALID;
    if kept == 0 {
        (SYNC_NONE, ACCESS_NO_ACCESS)
    } else {
        (sync, kept)
    }
}

fn compute_layout(layout: u32) -> u32 {
    match layout {
        LAYOUT_UNDEFINED
        | LAYOUT_COMMON
        | LAYOUT_GENERIC_READ
        | LAYOUT_UNORDERED_ACCESS
        | LAYOUT_SHADER_RESOURCE
        | LAYOUT_COPY_SOURCE
        | LAYOUT_COPY_DEST
        | 24..=29 => layout,
        // Direct-only layouts (including `18..=23`) are bridged to `LAYOUT_COMMON`
        // on `DIRECT` before `d2c_fence`; keep `LayoutBefore` matching `COMMON`.
        _ => LAYOUT_COMMON,
    }
}

fn compute_texture_side(sync: u32, access: u32, layout: u32) -> (u32, u32, u32) {
    let layout = compute_layout(layout);
    if layout == LAYOUT_UNDEFINED {
        return (SYNC_NONE, ACCESS_NO_ACCESS, LAYOUT_UNDEFINED);
    }
    let sync = compute_sync(sync);
    if sync == SYNC_NONE || access == ACCESS_NO_ACCESS {
        return (sync, ACCESS_NO_ACCESS, layout);
    }
    let layout_mask = texture_access_mask(layout);
    let is_common_layout = matches!(layout, LAYOUT_COMMON | 24);
    let kept = if access == ACCESS_COMMON && !is_common_layout {
        layout_mask
    } else {
        access & layout_mask
    };
    if kept == 0 && !is_common_layout {
        return (SYNC_NONE, ACCESS_NO_ACCESS, layout);
    }
    let mut sync = sync;
    if !matches!(sync, SYNC_ALL | SYNC_SPLIT) {
        if kept & (ACCESS_COPY_SOURCE | ACCESS_COPY_DEST) != 0 {
            sync |= SYNC_COPY;
        }
        const SHADING: u32 = SYNC_COMPUTE_SHADING | SYNC_RAYTRACING;
        if (kept & ACCESS_SHADER_RESOURCE != 0 && sync & (SHADING | SYNC_BUILD_RTAS) == 0)
            || (kept & ACCESS_UNORDERED_ACCESS != 0 && sync & (SHADING | 0x4000 | SYNC_CLEAR_UAV) == 0)
        {
            sync |= SYNC_COMPUTE_SHADING;
        }
    }
    (sync, kept, layout)
}

/// Sanitizes an Enhanced Global Barrier for a `D3D12_COMMAND_LIST_TYPE_COMPUTE` queue.
pub(crate) fn sanitize_compute_global(b: &Global) -> Global {
    let (sb, ab) = compute_global_side(b.sync[0], b.access[0]);
    let (sa, aa) = compute_global_side(b.sync[1], b.access[1]);
    Global {
        sync: [sb, sa],
        access: [ab, aa],
    }
}

/// Sanitizes an Enhanced Texture Barrier for a `D3D12_COMMAND_LIST_TYPE_COMPUTE` queue.
pub(crate) fn sanitize_compute_texture(b: &Texture) -> Texture {
    let (sb, ab, lb) = compute_texture_side(b.sync[0], b.access[0], b.layout[0]);
    let (sa, aa, la) = compute_texture_side(b.sync[1], b.access[1], b.layout[1]);
    Texture {
        sync: [sb, sa],
        access: [ab, aa],
        layout: [lb, la],
        ..*b
    }
}

fn adjacent_range(a: [u32; 6], b: [u32; 6]) -> Option<[u32; 6]> {
    if a[4..] != b[4..] || a[5] == 0 {
        return None;
    }
    let mut joined = a;
    let mut extended = false;
    for i in [0, 2] {
        let (x, n, y, m) = (a[i], a[i + 1], b[i], b[i + 1]);
        if n == 0 || m == 0 {
            return None;
        }
        if (x, n) == (y, m) {
            continue;
        }
        if extended || x.checked_add(n)? != y {
            return None;
        }
        y.checked_add(m)?;
        joined[i + 1] = n.checked_add(m)?;
        extended = true;
    }
    extended.then_some(joined)
}

fn adjacent_transition(a: &Texture, b: &Texture) -> Option<Texture> {
    if a.resource != b.resource
        || a.sync != b.sync
        || a.layout != b.layout
        || a.access != b.access
        || a.ordering_boundary()
        || b.flags != 0
    {
        return None;
    }
    Some(Texture {
        sub: adjacent_range(a.sub, b.sub)?,
        ..*a
    })
}

/// Merges consecutive identical-state adjacent mip/slice texture transitions.
pub(crate) fn transition_runs(textures: &[Texture], enabled: bool) -> Cow<'_, [Texture]> {
    if !enabled {
        return Cow::Borrowed(textures);
    }
    let Some(start) = textures
        .windows(2)
        .position(|w| adjacent_transition(&w[0], &w[1]).is_some())
    else {
        return Cow::Borrowed(textures);
    };
    let mut runs = Vec::with_capacity(textures.len());
    runs.extend_from_slice(&textures[..=start]);
    for &texture in &textures[start + 1..] {
        let mut next = texture;
        while let Some(joined) = runs.last().and_then(|tail| adjacent_transition(tail, &next)) {
            runs.pop();
            next = joined;
        }
        runs.push(next);
    }
    Cow::Owned(runs)
}

fn record(list7: &ID3D12GraphicsCommandList7, globals: &[Global], textures: &[Texture]) {
    record_ordered(globals, textures, 0, |groups| {
        // SAFETY: open command list; callers hold all referenced texture resources.
        unsafe { list7.Barrier(groups) };
        if crate::barstat::on() {
            crate::barstat::enhanced(globals.len(), 0, textures.len());
            for g in globals {
                crate::barstat::note_enhanced_global_sync(
                    g.sync[0] == SYNC_ALL,
                    g.sync[1] == SYNC_ALL,
                );
            }
        }
    });
}

fn record_ordered(
    globals: &[Global],
    textures: &[Texture],
    prefix: usize,
    emit: impl FnOnce(&[D3D12_BARRIER_GROUP]),
) {
    let enabled = textures.len() > 1 && transition_runs_enabled();
    let (before, after) = textures.split_at(prefix);
    let before = transition_runs(before, enabled);
    let after = transition_runs(after, enabled);
    let texture_group = |run: &[Texture]| D3D12_BARRIER_GROUP {
        Type: D3D12_BARRIER_TYPE_TEXTURE,
        NumBarriers: run.len() as u32,
        Anonymous: D3D12_BARRIER_GROUP_0 {
            pTextureBarriers: run.as_ptr().cast(),
        },
    };
    let mut groups = [D3D12_BARRIER_GROUP::default(); 3];
    let mut count = 0;
    if !before.is_empty() {
        groups[count] = texture_group(&before);
        count += 1;
    }
    if !globals.is_empty() {
        groups[count] = D3D12_BARRIER_GROUP {
            Type: D3D12_BARRIER_TYPE_GLOBAL,
            NumBarriers: globals.len() as u32,
            Anonymous: D3D12_BARRIER_GROUP_0 {
                pGlobalBarriers: globals.as_ptr().cast(),
            },
        };
        count += 1;
    }
    if !after.is_empty() {
        groups[count] = texture_group(&after);
        count += 1;
    }
    if count > 0 {
        emit(&groups[..count]);
    }
}

fn subresources_overlap(a: [u32; 6], b: [u32; 6]) -> bool {
    if a[1] == 0 || b[1] == 0 {
        return a[1] != b[1]
            || a[0] == ALL_SUBRESOURCES
            || b[0] == ALL_SUBRESOURCES
            || a[0] == b[0];
    }
    let valid = |r: [u32; 6]| {
        [0, 2, 4]
            .into_iter()
            .all(|i| r[i + 1] != 0 && r[i].checked_add(r[i + 1]).is_some())
    };
    !valid(a)
        || !valid(b)
        || [0, 2, 4]
            .into_iter()
            .all(|i| a[i] < b[i] + b[i + 1] && b[i] < a[i] + a[i + 1])
}

fn ordering_boundary(globals: &[Global], textures: &[Texture]) -> bool {
    globals
        .iter()
        .any(|&g| g == FULL || has_split(g) || g.access.contains(&ACCESS_NO_ACCESS))
        || textures.iter().any(Texture::ordering_boundary)
}

fn mixed_hazard(textures: &[Texture], globals: &[Global]) -> bool {
    const BUFFER_ONLY: u32 = 0x1 | ACCESS_CONSTANT_BUFFER | 0x4 | ACCESS_INDIRECT_ARGUMENT;
    const READS: u32 = BUFFER_ONLY
        | ACCESS_DEPTH_STENCIL_READ
        | ACCESS_SHADER_RESOURCE
        | ACCESS_COPY_SOURCE
        | ACCESS_RESOLVE_SOURCE
        | 0x10000;
    let read = |access: u32| access != ACCESS_COMMON && access & !READS == 0;
    globals.iter().any(|g| {
        if g.access
            .iter()
            .all(|&a| a != ACCESS_COMMON && a & !BUFFER_ONLY == 0)
        {
            return false;
        }
        !read(g.access[0]) || textures.iter().any(|t| !read(t.access[1]))
    })
}

/// Coalesced Enhanced Barriers from one or more consecutive title calls.
#[derive(Clone, Default)]
pub(crate) struct Batch {
    globals: Vec<Global>,
    textures: Vec<Texture>,
    prefix: usize,
}

impl Batch {
    pub(crate) fn is_empty(&self) -> bool {
        self.globals.is_empty() && self.textures.is_empty()
    }

    pub(crate) fn clear(&mut self) {
        self.globals.clear();
        self.textures.clear();
        self.prefix = 0;
        if self.globals.capacity() > MOST_RECORDS as usize {
            self.globals = Vec::new();
        }
        if self.textures.capacity() > MOST_RECORDS as usize {
            self.textures = Vec::new();
        }
    }

    pub(crate) fn full(&self) -> bool {
        self.textures.is_empty() && self.globals == [FULL]
    }

    pub(crate) fn try_merge(&mut self, globals: &[Global], textures: &[Texture]) -> bool {
        self.try_merge_with(globals, textures, mixed_barriers_enabled())
    }

    pub(crate) fn try_merge_with(
        &mut self,
        globals: &[Global],
        textures: &[Texture],
        mixed: bool,
    ) -> bool {
        if globals.is_empty() && textures.is_empty() {
            return true;
        }
        if !self.is_empty() {
            if self.full() && globals == [FULL] && textures.is_empty() {
                return true;
            }
            if ordering_boundary(&self.globals, &self.textures)
                || ordering_boundary(globals, textures)
                || textures.iter().any(|b| {
                    self.textures
                        .iter()
                        .any(|a| a.resource == b.resource && subresources_overlap(a.sub, b.sub))
                })
            {
                return false;
            }
            if !self.textures.is_empty() && !globals.is_empty() {
                if !mixed
                    || (!self.globals.is_empty() && self.prefix != self.textures.len())
                    || mixed_hazard(&self.textures, globals)
                {
                    return false;
                }
                self.prefix = self.textures.len();
            }
        }
        if !globals.is_empty() {
            let had_globals = !self.globals.is_empty();
            self.globals.extend_from_slice(globals);
            if had_globals {
                dedup_globals(&mut self.globals);
            }
        }
        self.textures.extend_from_slice(textures);
        true
    }

    pub(crate) fn record(&self, list7: &ID3D12GraphicsCommandList7) {
        if !self.is_empty() {
            record_ordered(&self.globals, &self.textures, self.prefix, |groups| {
                // SAFETY: open command list; textures kept alive by originating `HostList`.
                unsafe { list7.Barrier(groups) };
                if crate::barstat::on() {
                    crate::barstat::enhanced(self.globals.len(), 0, self.textures.len());
                    for g in &self.globals {
                        crate::barstat::note_enhanced_global_sync(
                            g.sync[0] == SYNC_ALL,
                            g.sync[1] == SYNC_ALL,
                        );
                    }
                }
            });
        }
    }
}

#[derive(Default)]
struct Read {
    kept: Vec<Global>,
    orders_indirect: bool,
    textures: Vec<Texture>,
    copies: Vec<std::sync::Arc<crate::resource::HostTexture>>,
    says: Vec<(usize, bool)>,
    twins: Vec<(bool, usize, std::sync::Arc<crate::resource::Twin>, [u32; 6])>,
}

impl Read {
    fn clear(&mut self) {
        self.kept.clear();
        self.orders_indirect = false;
        self.textures.clear();
        self.copies.clear();
        self.says.clear();
        self.twins.clear();
    }

    fn keep(&mut self, g: Global) {
        self.orders_indirect |= g.orders_indirect();
        self.kept.push(g);
    }

    fn take(&mut self, g: Global) {
        if !g.known() {
            self.keep(FULL);
        } else if g.sync[0] != SYNC_NONE && g.sync[1] != SYNC_NONE {
            self.keep(g);
        }
    }

    fn widen(&mut self) {
        for g in &mut self.kept {
            if g.sync[1] & SYNC_EXECUTE_INDIRECT != 0 {
                g.sync[1] |= SYNC_COMPUTE_SHADING;
            }
            if g.access[1] & ACCESS_INDIRECT_ARGUMENT != 0 {
                g.access[1] |= ACCESS_SHADER_RESOURCE;
            }
            if !g.global_takes() {
                g.access = [ACCESS_COMMON, ACCESS_COMMON];
            }
        }
    }

    fn texture(&mut self, r: &TextureRecord) {
        let res = r.resource as crate::object::This;
        if crate::barstat::on() {
            crate::barstat::note_raw_texture_barrier(r.layout[0], r.flags);
        }
        let Some((copy, twin)) = (!res.is_null())
            .then(|| crate::resource::host_side(res))
            .flatten()
        else {
            return;
        };
        if !copy.is_enhanced() {
            return;
        }
        let depth_unordered = crate::resource::depth_and_unordered(res);
        let raw = copy.texture.as_raw();
        if !self
            .copies
            .last()
            .is_some_and(|last| std::sync::Arc::ptr_eq(last, &copy))
        {
            self.copies.push(copy);
        }
        let at = self.copies.len() - 1;
        if let Some(twin) = twin {
            let [from, to] = r.layout;
            let (emit_global, copy_dir) = twin_barrier_actions(from, to, r.flags);
            if emit_global {
                self.take(Global {
                    sync: r.sync,
                    access: r.access,
                });
            }
            if let Some(into_twin) = copy_dir {
                self.twins.push((into_twin, at, twin, r.sub));
            }
        }
        let [before, after] =
            [0, 1].map(|i| side(r.layout[i], r.access[i], r.sync[i], depth_unordered));
        self.textures.push(Texture {
            sync: [before.2, after.2],
            access: [before.1, after.1],
            layout: [before.0, after.0],
            resource: raw,
            sub: r.sub,
            flags: r.flags,
        });
        self.says.push((at, written_layout(r.layout[1])));
    }

    fn prepare_for_list(&mut self, compute: bool) {
        self.widen();
        dedup_globals(&mut self.kept);
        if compute {
            for global in &mut self.kept {
                *global = sanitize_compute_global(global);
            }
            for texture in &mut self.textures {
                *texture = sanitize_compute_texture(texture);
            }
        }
    }

    fn publish_layouts(&self, mut publish: impl FnMut(usize, [u32; 6], [u32; 2], bool)) -> bool {
        let mut entries = self
            .textures
            .iter()
            .zip(&self.says)
            .map(|(t, &(at, written))| (at, t, written));
        let Some((mut at, first, mut written)) = entries.next() else {
            return false;
        };
        let mut discard = first.discards_contents();
        let mut sub = first.sub;
        let mut layout = first.layout;
        for (next_at, next, next_written) in entries {
            discard |= next.discards_contents();
            if at == next_at && layout == next.layout {
                if sub == next.sub {
                    written |= next_written;
                    continue;
                }
                if let Some(joined) = adjacent_range(sub, next.sub) {
                    sub = joined;
                    written |= next_written;
                    continue;
                }
            }
            publish(at, sub, layout, written);
            (at, sub, layout, written) = (next_at, next.sub, next.layout, next_written);
        }
        publish(at, sub, layout, written);
        discard
    }
}

fn read_groups(count: u32, groups: *const u8, read: &mut Read) {
    read.clear();
    if groups.is_null() || count > MOST_GROUPS {
        read.keep(FULL);
        return;
    }
    // SAFETY: title passes `count` valid `Group` headers.
    let groups = unsafe { std::slice::from_raw_parts(groups.cast::<Group>(), count as usize) };
    for group in groups {
        if group.records.is_null() || group.count == 0 || group.count > MOST_RECORDS {
            read.keep(FULL);
            continue;
        }
        match group.kind {
            GROUP_GLOBAL => {
                // SAFETY: `group.count` global barrier records.
                let records = unsafe {
                    std::slice::from_raw_parts(
                        group.records.cast::<Global>(),
                        group.count as usize,
                    )
                };
                for r in records {
                    read.take(*r);
                }
            }
            GROUP_BUFFER => {
                // SAFETY: `group.count` buffer barrier records.
                let records = unsafe {
                    std::slice::from_raw_parts(
                        group.records.cast::<BufferRecord>(),
                        group.count as usize,
                    )
                };
                for r in records {
                    read.take(Global {
                        sync: r.sync,
                        access: r.access,
                    });
                }
            }
            GROUP_TEXTURE => {
                // SAFETY: `group.count` texture barrier records.
                let records = unsafe {
                    std::slice::from_raw_parts(
                        group.records.cast::<TextureRecord>(),
                        group.count as usize,
                    )
                };
                for r in records {
                    read.texture(r);
                }
            }
            _ => read.keep(FULL),
        }
    }
}

/// Copies a live title `BarrierX(count, groups)` payload into a flat byte
/// buffer for deferred thin-list replay (`list/thin.rs`). Returns `false` if
/// the payload is malformed or exceeds bounds (caller emits a `FULL` fallback).
pub(crate) fn serialize_groups(count: u32, groups: *const u8, out: &mut Vec<u8>) -> bool {
    if groups.is_null() || count == 0 || count > MOST_GROUPS {
        return false;
    }
    // SAFETY: title passed `count` valid `Group` headers (`count <= MOST_GROUPS`).
    let slice = unsafe { std::slice::from_raw_parts(groups.cast::<Group>(), count as usize) };
    out.extend_from_slice(&count.to_le_bytes());
    for group in slice {
        if group.records.is_null() || group.count == 0 || group.count > MOST_RECORDS {
            return false;
        }
        let rec_bytes = match group.kind {
            GROUP_GLOBAL => size_of::<Global>(),
            GROUP_TEXTURE => size_of::<TextureRecord>(),
            GROUP_BUFFER => size_of::<BufferRecord>(),
            _ => return false,
        };
        let total = group.count as usize * rec_bytes;
        out.extend_from_slice(&group.kind.to_le_bytes());
        out.extend_from_slice(&group.count.to_le_bytes());
        // SAFETY: `group.records` holds `group.count` records of `rec_bytes` bytes.
        let raw = unsafe { std::slice::from_raw_parts(group.records, total) };
        out.extend_from_slice(raw);
    }
    true
}

fn read_serialized_groups(bytes: &[u8], read: &mut Read) {
    read.clear();
    if bytes.len() < 4 {
        read.keep(FULL);
        return;
    }
    let count = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    if count == 0 || count > MOST_GROUPS {
        read.keep(FULL);
        return;
    }
    let mut off = 4usize;
    for _ in 0..count {
        if off + 8 > bytes.len() {
            read.keep(FULL);
            return;
        }
        let kind = u32::from_le_bytes([bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]]);
        let rec_count = u32::from_le_bytes([
            bytes[off + 4],
            bytes[off + 5],
            bytes[off + 6],
            bytes[off + 7],
        ]);
        off += 8;
        if rec_count == 0 || rec_count > MOST_RECORDS {
            read.keep(FULL);
            return;
        }
        match kind {
            GROUP_GLOBAL => {
                let need = rec_count as usize * size_of::<Global>();
                if off + need > bytes.len() {
                    read.keep(FULL);
                    return;
                }
                for i in 0..rec_count as usize {
                    // SAFETY: bounds checked above; `read_unaligned` handles arbitrary byte offsets.
                    let r = unsafe {
                        bytes.as_ptr().add(off + i * size_of::<Global>()).cast::<Global>().read_unaligned()
                    };
                    read.take(r);
                }
                off += need;
            }
            GROUP_BUFFER => {
                let need = rec_count as usize * size_of::<BufferRecord>();
                if off + need > bytes.len() {
                    read.keep(FULL);
                    return;
                }
                for i in 0..rec_count as usize {
                    // SAFETY: bounds checked above; `read_unaligned` handles arbitrary byte offsets.
                    let r = unsafe {
                        bytes
                            .as_ptr()
                            .add(off + i * size_of::<BufferRecord>())
                            .cast::<BufferRecord>()
                            .read_unaligned()
                    };
                    read.take(Global {
                        sync: r.sync,
                        access: r.access,
                    });
                }
                off += need;
            }
            GROUP_TEXTURE => {
                let need = rec_count as usize * size_of::<TextureRecord>();
                if off + need > bytes.len() {
                    read.keep(FULL);
                    return;
                }
                for i in 0..rec_count as usize {
                    // SAFETY: bounds checked above; `read_unaligned` handles arbitrary byte offsets.
                    let r = unsafe {
                        bytes
                            .as_ptr()
                            .add(off + i * size_of::<TextureRecord>())
                            .cast::<TextureRecord>()
                            .read_unaligned()
                    };
                    read.texture(&r);
                }
                off += need;
            }
            _ => {
                read.keep(FULL);
                return;
            }
        }
    }
}

fn finish_title_groups(list: &HostList, list7: &ID3D12GraphicsCommandList7, read: &mut Read) -> bool {
    read.prepare_for_list(list.is_compute);
    // Invalidate `SyncedTwins` before `twin_out` for any discarded texture so
    // stale sync state cannot suppress subsequent twin copies.
    if read.textures.iter().any(Texture::discards_contents) {
        for (t, &(at, _)) in read.textures.iter().zip(&read.says) {
            if t.discards_contents() {
                list.invalidate_twin_for(read.copies[at].texture.as_raw() as usize);
            }
        }
    }
    if !read.twins.is_empty() {
        list.flush_pending_barriers();
    }
    // Run UAV-exit `twin_out` BEFORE recording the title's barrier and BEFORE
    // `publish_layouts` updates `enhanced_stated`, so `around_in_list` inside
    // `twin_copy` / `pass_plane` observes the true pre-barrier GPU layout.
    for (_, at, twin, sub) in read.twins.iter().filter(|t| !t.0) {
        list.twin_out(&read.copies[*at], twin, *sub);
    }
    if !(read.kept.is_empty() && read.textures.is_empty()) {
        list.record_op(
            crate::host::list_ops::OP_BARRIER,
            read.kept.len() as u64,
            read.textures.len() as u64,
        );
        if read.twins.is_empty() && coalesce_list_barriers() {
            list.queue_barriers(&read.kept, &read.textures);
        } else {
            record(list7, &read.kept, &read.textures);
        }
        if !read.kept.is_empty() {
            // `#2095` (`P0-3`): global barriers order buffer/CBV visibility;
            // advance `root_bind_epoch` so `DATA_STATIC_WHILE_SET_AT_EXECUTE`
            // root CBVs start a fresh execution window on the next draw.
            list.bump_root_bind_epoch();
        }
        list.changed_something();
    }
    // Publish post-barrier layouts AFTER `record` (and BEFORE `twin_in`) so
    // `twin_in -> around_in_list` sees the post-barrier GPU layout; invalidate
    // `SyncedTwins` on any discard or non-UAV write transition.
    let invalidates_twin = read.publish_layouts(|at, sub, layout, written| {
        list.stated(&read.copies[at], sub, layout, written);
        if written && !matches!(layout[1], LAYOUT_UNORDERED_ACCESS | 20 | 26) {
            list.invalidate_twin_for(read.copies[at].texture.as_raw() as usize);
        }
    });
    if invalidates_twin {
        for (t, &(at, _)) in read.textures.iter().zip(&read.says) {
            if t.discards_contents() {
                list.invalidate_twin_for(read.copies[at].texture.as_raw() as usize);
            }
        }
    }
    for (_, at, twin, sub) in read.twins.iter().filter(|t| t.0) {
        list.twin_in(&read.copies[*at], twin, *sub);
    }
    let orders = read.orders_indirect;
    read.clear();
    orders
}

/// Processes a title `BarrierX(count, groups)` call directly into native
/// Enhanced Texture & Global Barriers on `list`.
pub(crate) fn title_groups(list: &HostList, count: u32, groups: *const u8) -> bool {
    let Some(list7) = list.enhanced_list7() else {
        return false;
    };
    thread_local! {
        static READ: std::cell::RefCell<Read> = Default::default();
    }
    READ.with_borrow_mut(|read| {
        read_groups(count, groups, read);
        finish_title_groups(list, list7, read)
    })
}

/// Replays a thin-list serialized `BarrierX` payload ([`serialize_groups`])
/// directly into native Enhanced Texture & Global Barriers on `list`.
pub(crate) fn title_groups_serialized(list: &HostList, bytes: &[u8]) -> bool {
    let Some(list7) = list.enhanced_list7() else {
        return false;
    };
    thread_local! {
        static READ_SER: std::cell::RefCell<Read> = Default::default();
    }
    READ_SER.with_borrow_mut(|read| {
        read_serialized_groups(bytes, read);
        finish_title_groups(list, list7, read)
    })
}

/// Converts a legacy title `ResourceBarrier(TRANSITION)` targeting an Enhanced
/// title texture into an Enhanced Texture Barrier via [`title_groups`].
pub(crate) fn title_transition(
    list: &HostList,
    resource: usize,
    subresource: u32,
    before: u32,
    after: u32,
) {
    let record = TextureRecord {
        sync: [SYNC_ALL, SYNC_ALL],
        access: [ACCESS_COMMON, ACCESS_COMMON],
        layout: [state_layout(before), state_layout(after)],
        resource,
        sub: [subresource, 0, 0, 0, 0, 0],
        flags: 0,
        _pad: 0,
    };
    let group = Group {
        kind: GROUP_TEXTURE,
        count: 1,
        records: std::ptr::from_ref(&record).cast(),
    };
    title_groups(list, 1, std::ptr::from_ref(&group).cast());
}

/// Whether `layout` is Direct-queue-only and therefore illegal on a
/// `D3D12_COMMAND_LIST_TYPE_COMPUTE` queue (`RTV`, `DSV*`, `RESOLVE*`,
/// `SHADING_RATE_SOURCE`, `DIRECT_QUEUE_*`). Queue-common layouts (`0/1/3/6/7/8`)
/// are directly shareable between Direct and Compute without bridging.
#[inline]
pub(crate) fn is_direct_only_layout(layout: u32) -> bool {
    matches!(layout, 2 | 4 | 5 | 9 | 10 | 11 | 18..=23)
}

/// Whether `layout` is Compute-queue-only (`COMPUTE_QUEUE_*`, `24..=29`).
#[inline]
pub(crate) fn is_compute_only_layout(layout: u32) -> bool {
    matches!(layout, 24..=29)
}

/// Bridges ONLY Direct-queue-only subresources (`2/4/5/9/10/11/18..=23`) of an
/// Enhanced texture to `LAYOUT_COMMON` on the Direct queue prior to `d2c_fence`.
/// Queue-common layouts (`0/1/3/6/7/8`) are left strictly untouched so the
/// title's `BarrierX` `LayoutBefore` matches GPU state exactly.
pub(crate) fn bridge_direct_only_to_common(tex: &crate::resource::HostTexture) -> Vec<Texture> {
    if !tex.is_enhanced() {
        return Vec::new();
    }
    let raw = tex.texture.as_raw();
    let mut out = Vec::new();
    let mut updated = Vec::new();
    for (sub, layout) in tex.layouts() {
        if is_direct_only_layout(layout) {
            out.push(Texture {
                sync: [SYNC_ALL, SYNC_ALL],
                access: [ACCESS_COMMON, ACCESS_COMMON],
                layout: [layout, LAYOUT_COMMON],
                resource: raw,
                sub,
                flags: 0,
            });
            updated.push(sub);
        }
    }
    for sub in updated {
        tex.set_layout(sub, LAYOUT_COMMON);
    }
    out
}

/// Bridges ONLY Compute-queue-only subresources (`24..=29`) of an Enhanced
/// texture to `LAYOUT_COMMON` on the Compute epilogue before `compute_fence`.
/// Queue-common layouts (`0/1/3/6/7/8`) are never overwritten.
pub(crate) fn bridge_compute_only_to_common(tex: &crate::resource::HostTexture) -> Vec<Texture> {
    if !tex.is_enhanced() {
        return Vec::new();
    }
    let raw = tex.texture.as_raw();
    let mut out = Vec::new();
    let mut updated = Vec::new();
    for (sub, layout) in tex.layouts() {
        if is_compute_only_layout(layout) {
            out.push(sanitize_compute_texture(&Texture {
                sync: [SYNC_ALL, SYNC_ALL],
                access: [ACCESS_COMMON, ACCESS_COMMON],
                layout: [layout, LAYOUT_COMMON],
                resource: raw,
                sub,
                flags: 0,
            }));
            updated.push(sub);
        }
    }
    for sub in updated {
        tex.set_layout(sub, LAYOUT_COMMON);
    }
    out
}

/// Builds a single Enhanced layout transition `from -> to` for `tex` (`sub`),
/// sanitized for `COMPUTE` queues when `is_compute` is true.
#[allow(dead_code)]
pub(crate) fn transition_layout(
    tex: &crate::resource::HostTexture,
    sub: [u32; 6],
    from: u32,
    to: u32,
    is_compute: bool,
) -> Texture {
    let (sb, ab) = if from == LAYOUT_UNDEFINED {
        (SYNC_NONE, ACCESS_NO_ACCESS)
    } else {
        (SYNC_ALL, ACCESS_COMMON)
    };
    let (sa, aa) = if to == LAYOUT_UNDEFINED {
        (SYNC_NONE, ACCESS_NO_ACCESS)
    } else {
        (SYNC_ALL, ACCESS_COMMON)
    };
    let t = Texture {
        sync: [sb, sa],
        access: [ab, aa],
        layout: [from, to],
        resource: tex.texture.as_raw(),
        sub,
        flags: 0,
    };
    if is_compute {
        sanitize_compute_texture(&t)
    } else {
        t
    }
}

/// Builds a direct-to-compute or compute-to-direct `LAYOUT_COMMON` bridge
/// texture barrier for an Enhanced title texture across async compute handoff.
#[allow(dead_code)]
pub(crate) fn bridge_to_common(
    tex: &crate::resource::HostTexture,
    is_compute: bool,
) -> Vec<Texture> {
    if !tex.is_enhanced() {
        return Vec::new();
    }
    let raw = tex.texture.as_raw();
    let mut out = Vec::new();
    for (sub, layout) in tex.layouts() {
        if layout != LAYOUT_COMMON {
            let (sb, ab) = if layout == LAYOUT_UNDEFINED {
                (SYNC_NONE, ACCESS_NO_ACCESS)
            } else {
                (SYNC_ALL, ACCESS_COMMON)
            };
            let t = Texture {
                sync: [sb, SYNC_ALL],
                access: [ab, ACCESS_COMMON],
                layout: [layout, LAYOUT_COMMON],
                resource: raw,
                sub,
                flags: 0,
            };
            out.push(if is_compute {
                sanitize_compute_texture(&t)
            } else {
                t
            });
        }
    }
    if !out.is_empty() {
        tex.set_layout(WHOLE, LAYOUT_COMMON);
    }
    out
}

/// Emits a scoped `D3D12_BUFFER_BARRIER` on `list` when Enhanced Barriers are
/// available (`list7`), or falls back to a legacy `ResourceBarrier` transition
/// on `buffer` otherwise (`7e11294` / `17b0a51`). Strips graphics-only sync
/// and access bits automatically when `is_compute` is true.
#[allow(clippy::too_many_arguments)]
pub(crate) fn buffer_barrier(
    list: &ID3D12GraphicsCommandList,
    list7: Option<&ID3D12GraphicsCommandList7>,
    buffer: &ID3D12Resource,
    sync_before: u32,
    sync_after: u32,
    access_before: u32,
    access_after: u32,
    legacy_before: D3D12_RESOURCE_STATES,
    legacy_after: D3D12_RESOURCE_STATES,
    is_compute: bool,
) {
    if let Some(l7) = list7 {
        let (sb, ab) = if is_compute {
            compute_global_side(sync_before, access_before)
        } else {
            (sync_before, access_before)
        };
        let (sa, aa) = if is_compute {
            compute_global_side(sync_after, access_after)
        } else {
            (sync_after, access_after)
        };
        // SAFETY: `buffer` is kept live by the caller across `l7.Barrier`;
        // `ManuallyDrop` borrows without AddRef/Release.
        let res = unsafe {
            std::mem::transmute_copy::<
                ID3D12Resource,
                std::mem::ManuallyDrop<Option<ID3D12Resource>>,
            >(buffer)
        };
        let b = D3D12_BUFFER_BARRIER {
            SyncBefore: D3D12_BARRIER_SYNC(sb as i32),
            SyncAfter: D3D12_BARRIER_SYNC(sa as i32),
            AccessBefore: D3D12_BARRIER_ACCESS(ab as i32),
            AccessAfter: D3D12_BARRIER_ACCESS(aa as i32),
            pResource: res,
            Offset: 0,
            Size: u64::MAX,
        };
        // SAFETY: `l7` is open and `b` stays alive for the duration of `Barrier`.
        unsafe {
            l7.Barrier(&[D3D12_BARRIER_GROUP {
                Type: D3D12_BARRIER_TYPE_BUFFER,
                NumBarriers: 1,
                Anonymous: D3D12_BARRIER_GROUP_0 {
                    pBufferBarriers: &b,
                },
            }]);
        }
    } else if legacy_before != legacy_after {
        // SAFETY: open command list and live buffer resource.
        unsafe {
            crate::barstat::rb(
                list,
                &[crate::host::transition(buffer, legacy_before, legacy_after)],
            );
        }
    }
}

/// One-time diagnostic flag used when `VICTORY_ENHANCED_TEXTURES=1` logs startup.
static _ONCE_NOTE: AtomicBool = AtomicBool::new(false);

#[allow(dead_code)]
pub(crate) fn note_once() {
    let _ = _ONCE_NOTE.load(Ordering::Relaxed);
}

#[cfg(test)]
#[path = "../tests/unit/barriers.rs"]
mod tests;
