//! A DXIL vertex, pixel, compute or mesh shader under construction: the module,
//! the `dx.op` declarations it calls, its signatures and bound resources,
//! and the metadata and container that wrap it up (SM 6.6, validator 1.6).

use super::bitcode::{Attr, Md, Module, Ty, V};
use super::container::{self, Binding, Psv, SigElement};

/// Where the shader reads its user data: `b0` in this space.
pub const USER_DATA_SPACE: u32 = 0;
/// Where immediate samplers are bound: `s<n>` in this space.
pub const SAMPLER_SPACE: u32 = 0;
/// Where root CBVs and SRVs are bound: `b<root parameter index>` and
/// `t<root parameter index>` in this space.
pub const ROOT_CBV_SPACE: u32 = 1;
/// Where Tier-3 promoted 1-DWORD root descriptor table SRVs, UAVs, and
/// samplers are bound: `t0..`, `u0..`, `s0..` in this space.
pub const PROMOTED_TABLE_SRV_SPACE: u32 = 2;
/// First shader register (`b<PROMOTED_CBV_BASE>` in [`ROOT_CBV_SPACE`]) used
/// for static table-bound constant buffers promoted to native root CBVs
/// (`VICTORY_PROMOTE_BINDINGS`).
pub const PROMOTED_CBV_BASE: u8 = 128;
/// First shader register (`t<PROMOTED_SRV_BASE>` in [`ROOT_CBV_SPACE`]) used
/// for static read-only raw/structured table buffer SRVs promoted to native
/// root SRVs (`VICTORY_PROMOTE_BINDINGS`).
pub const PROMOTED_SRV_BASE: u8 = 128;

/// The root SRV `t<SLOT_STRIDES>` in [`ROOT_CBV_SPACE`] of a shader that
/// reads buffers through descriptors it picks from the view heap at an
/// index it computes (SM 6.6 dynamic resources): a raw buffer of
/// [`SLOT_STRIDES_COUNT`] dwords the host keeps, dword `i` the bytes per
/// element of the buffer view at heap slot `i` (0: none or not a buffer).
/// The console's descriptor holds that stride and its hardware multiplies
/// the element index by it; the program's code does not say it, and the
/// used-resource list only names what tables hold. A shader that has this
/// root SRV also tells the host that the buffer views of the whole heap
/// must be ready when it runs, not only those its tables name.
pub const SLOT_STRIDES: u8 = 255;
/// The same table of strides and format kinds as [`SLOT_STRIDES`], bound for
/// shaders that only inspect views from descriptor tables (`RootType::Table`).
/// Kept distinct from [`SLOT_STRIDES`] so the host binds the table without
/// running the full bindless heap buffer sweep.
pub const SLOT_TABLE_STRIDES: u8 = 252;
/// Root SRV of guest buffer addresses by resource-heap slot. The first
/// 64-bit entry holds the title slot count, followed by one address per
/// title slot and a zero address for an out-of-range index.
pub const SLOT_VIEW_ADDRESSES: u8 = 250;
/// First root SRV slot in [`ROOT_CBV_SPACE`] reserved for hardware DXR 1.1
/// `RaytracingAccelerationStructure` TLAS bindings (`t232..=t243`,
/// `VICTORY_HW_RT=1` only). dakisback2's tree put them at `t240..=t251`;
/// here `t250` is [`SLOT_VIEW_ADDRESSES`] and `t251`..`t255` belong to the
/// translator's own root views, so the range sits below all of them.
pub const SLOT_TLAS_BASE: u8 = 232;
/// Last root SRV slot in [`ROOT_CBV_SPACE`] reserved for TLAS bindings.
pub const SLOT_TLAS_MAX: u8 = 243;
/// The bits of a [`SLOT_STRIDES`] dword that hold the stride.
pub const VIEW_STRIDE_BITS: u32 = (1 << 29) - 1;
/// In a [`SLOT_STRIDES`] dword: a constant buffer view (`View::Constant`),
/// read through a `CBuffer` handle when raw twins are absent (`raw_views == 0`).
/// A slot with neither a stride nor this bit is null, unmade, or a texture
/// view, so bindless buffer accesses skip it and read zeros instead of
/// dereferencing a mismatched hardware descriptor.
pub const VIEW_CONSTANT: u32 = 1 << 29;
/// In a [`SLOT_STRIDES`] dword: a typed buffer view of an integer format
/// (`UINT` or `SINT`), whose 16-bit typed accesses (`_d16`) pass bits.
/// (After VIctory 4243a96a.)
pub const VIEW_INTEGER: u32 = 1 << 31;
/// With [`VIEW_INTEGER`]: a signed (`SINT`) format.
pub const VIEW_SIGNED: u32 = 1 << 30;
/// Dwords of the [`SLOT_STRIDES`] buffer: heap indices are clamped to it.
pub const SLOT_STRIDES_COUNT: u32 = 1 << 21;

/// Title memory by address (`resource::MEMORY`): console code reads and
/// writes through raw 40-bit addresses it takes from root constants,
/// descriptors and other memory (the ray-tracing structure builder and the
/// programs that walk its structures). The host keeps copies of the title
/// memory shaders use; a shader with such an access finds the copy by the
/// address:
///
/// - the root SRV `t<SLOT_MEMORY>` in [`ROOT_CBV_SPACE`] is a directory of
///   [`MEMORY_PAGES`] entries of two dwords, one per 64 KiB of title
///   address space: the number of the host copy holding that page (0: none
///   yet; with [`MEMORY_READ_ONLY`]: stores there are dropped) and the page's
///   byte offset in that copy;
/// - copy `n` is the raw buffer view at view-heap slot `base + n`, `base`
///   the user-data dword of kind [`USER_MEMORY_BASE`]; slot `base` itself
///   reads zeros and drops writes;
/// - the root UAV `u<SLOT_FAULTS>` takes the page numbers of accesses that
///   found no copy ([`MEMORY_FAULTS`] dwords, dword 0 a sink), which the
///   host reads afterwards to make those copies for the frames to come.
pub const SLOT_MEMORY: u8 = 254;
/// See [`SLOT_MEMORY`].
pub const SLOT_FAULTS: u8 = 253;
/// With `VICTORY_SAMPLED_MARKS=1`: the root UAV `u<SLOT_SAMPLED>` in
/// [`ROOT_CBV_SPACE`], one bit per view heap slot ([`SAMPLED_MARKS`]
/// dwords), set by every texture read or sample through a slot picked from
/// the heap. The host reads from it which of the textures shaders pick by
/// index they use.
pub const SLOT_SAMPLED: u8 = 251;
/// Dwords of the [`SLOT_SAMPLED`] buffer: a bit for each of 2^22 slots
/// (the largest host view heap, raw twins included).
pub const SAMPLED_MARKS: u32 = 1 << 17;
/// Root UAV `u<SLOT_MEET>`: three dwords the face-relocation compute adds to,
/// meetings, wait iterations and wait atomics. Ours, not the title's.
pub const SLOT_MEET: u8 = 252;

/// The root UAV `u<SLOT_PAIR_MISSES>` in [`ROOT_CBV_SPACE`]: where the two
/// host waves of a console wave note a meeting that ran out (one half waited
/// its bound for the other, `lower/pair.rs`). [`PAIR_MISS_ENTRIES`] pairs of
/// dwords: a program's key ([`program_key`] of its container) at entry
/// `key % PAIR_MISS_ENTRIES`, then the number of waves that ran out. The host
/// reads it back and names the programs in its frame log.
pub const SLOT_PAIR_MISSES: u8 = 250;
/// Entries of the [`SLOT_PAIR_MISSES`] buffer (two dwords each).
pub const PAIR_MISS_ENTRIES: u32 = 256;

/// The 32-bit key a translated program notes in [`SLOT_PAIR_MISSES`] by: the
/// FNV-1a hash of its container's bytes, which the host computes the same way
/// for the containers it translates.
pub fn program_key(container: &[u8]) -> u32 {
    container
        .iter()
        .fold(0x811C_9DC5u32, |h, &b| (h ^ u32::from(b)).wrapping_mul(0x0100_0193))
}

/// Entries of the [`SLOT_MEMORY`] directory: title addresses below 128 GiB.
pub const MEMORY_PAGES: u32 = 1 << 21;
/// In a directory entry's first dword: shaders do not store there by address
/// (a title buffer the structure builder has not been given to write).
pub const MEMORY_READ_ONLY: u32 = 1 << 31;
/// Dwords of the [`SLOT_FAULTS`] buffer.
pub const MEMORY_FAULTS: u32 = 4096;
/// `RootType::Other` code of a user-data dword the host computes: the view
/// heap slot of the memory copies' views ([`SLOT_MEMORY`]).
pub const USER_MEMORY_BASE: u32 = 0x100;
/// `RootType::Other` code of a user-data dword the host computes: the low
/// 32 bits of the title address of the buffer view at dword `dword` of the
/// descriptor table of root parameter `slot`; [`USER_VIEW_ADDRESS`] + 1:
/// its bits from 32 up. (Console code reads the address out of a buffer
/// descriptor and uses it as a pointer.)
pub const USER_VIEW_ADDRESS: u32 = 0x101;
/// `RootType::Other` code of a user-data dword the host computes: the
/// bytes (0 to 15) by which the raw view the host binds for the root view
/// of root parameter `slot` begins before the title's address. A raw view
/// begins on 16 bytes of its host buffer; the console's root views begin
/// anywhere (the structure builder's counters sit at addresses ending in
/// 4 and c). The shader adds the dword to every byte offset through that
/// view. Asked for every root UAV.
pub const USER_VIEW_BIAS: u32 = 0x103;
/// `RootType::Other` code of a user-data dword the host computes: the low
/// 32 bits of the title address in the root view of root parameter `slot`;
/// [`USER_ROOT_ADDRESS`] + 1: its bits from 32 up. Programs with a spilled
/// user-data table (the ray-tracing structure builder's) reach what their
/// root views name as title memory by address ([`SLOT_MEMORY`]): a root view
/// has no size, and the host's copy of what it names may end in the middle of
/// it (a structure of megabytes crosses the 4 MiB windows).
pub const USER_ROOT_ADDRESS: u32 = 0x104;
/// `RootType::Other` code of a user-data dword the host sets at a dispatch
/// counted in threads (the console's `DispatchX`): how many of the threads
/// numbered along X run (0: all of every group). The metadata's `dword` is
/// the group's width. Asked for by the structure builder's programs
/// ([`crate::spill::is_spilled`]).
pub const USER_DISPATCH_THREADS_X: u32 = 0x106;
/// `RootType::Other` code of a user-data dword the host sets at a draw of a
/// pixel program translated for the console's sample mask
/// ([`super::with_pixel_mask`]): bit `i` set when pixel `i` of each 2x2 quad
/// is drawn (`i` = x & 1 | (y & 1) << 1 in render-target pixels). The
/// console's `OMSetSampleMaskX` gives 16 sample bits a pixel; a host target of
/// one sample keeps a pixel when its sample 0 bit is set.
pub const USER_PIXEL_MASK: u32 = 0x108;
/// `RootType::Other` code of a user-data dword the host sets: the number of
/// the first thread group in x. The console dispatches any number of groups
/// in one dimension; the host at most 65,535, so a larger dispatch runs in
/// parts, each with the groups before it here. Asked for by one-dimensional
/// compute programs. (`0x104..=0x105` is taken by [`USER_ROOT_ADDRESS`].)
pub const USER_GROUP_BASE: u32 = 0x109;
/// `RootType::Other` code of a user-data dword the host sets to 0. On NVIDIA,
/// every other user-data read of a translated graphics stage, and every read of
/// a table's constant buffer promoted to a root CBV, adds it to its row
/// (`lower.rs` `unknown_row`, `user_zero_wanted`), preventing driver constant
/// folding from returning stale values for root constants or promoted CBVs in
/// graphics pipelines (#3894 / #3920).
pub const USER_ZERO: u32 = 0x10a;
/// `RootType::Other` code of a packed 32-bit user-data dword holding 2-bit
/// `(bias >> 2)` alignment shifts (`0, 4, 8, or 12` bytes) for up to 16
/// promoted static table raw SRVs/UAVs.
pub const USER_PROMOTED_SRV_SHIFTS: u32 = 0x10b;

/// Buckets of the mesh count report's buffer ([`mesh_report_slot`]): a
/// group adds to bucket `group id & 63`, which keeps the atomics apart.
pub const MESH_REPORT_BUCKETS: u32 = 64;
/// Dwords of one bucket of the mesh count report: the cells of
/// [`mesh_report_cell`], the rest unused.
pub const MESH_REPORT_DWORDS: u32 = 16;

/// The cells of a bucket of the mesh count report (`VICTORY_MESH_EXACT=report`
/// or `verify`, [`super::mesh_exact`]): dword offsets in the bucket, each a
/// running sum (u32, wrapping) the host reads and differences.
pub mod mesh_report_cell {
    /// Groups of programs with a count plan, thread 0 of each.
    pub const GROUPS: u32 = 0;
    /// The program's own vertex count (clamped to the declared maximum).
    pub const VERTICES: u32 = 1;
    /// The declared maximum vertex count (what the host is told today).
    pub const VERTICES_DECLARED: u32 = 2;
    /// The program's own primitive count (clamped).
    pub const PRIMITIVES: u32 = 3;
    /// The declared maximum primitive count.
    pub const PRIMITIVES_DECLARED: u32 = 4;
    /// Verify: a count above the declared maximum before the clamp.
    pub const OVER_MAX: u32 = 5;
    /// Verify: a host wave whose lanes hold different counts.
    pub const UNEQUAL: u32 = 6;
    /// Verify: a lane at or past the primitive count exported a primitive that is not culled.
    pub const CUT_PRIMITIVES: u32 = 7;
    /// Verify: a lane at or past the vertex count exported a position.
    pub const CUT_VERTICES: u32 = 8;
    /// Verify: a primitive that is not culled names a vertex at or past the vertex count.
    pub const CUT_INDICES: u32 = 9;
    /// Groups of mesh programs without a count plan (the fallback class).
    pub const FALLBACK_GROUPS: u32 = 10;
    /// Cells in use.
    pub const USED: u32 = 11;
}

/// The view-heap slot of the mesh count report's buffer: two past the null
/// slot ([`view_heap_limit`], leaving `+1` for `NULL_RAW_SLOT`).
pub fn mesh_report_slot() -> u32 {
    view_heap_limit() + 2
}

/// `ShaderFlags` bits (metadata) and their `SFI0` feature bits.
pub(crate) mod flags {
    /// ForceEarlyDepthStencil: HLSL's `[earlydepthstencil]` (no `SFI0` bit).
    pub const EARLY_DEPTH_STENCIL: u64 = 1 << 3;
    pub const RAW_BUFFERS: u64 = 1 << 4;
    /// AllResourcesBound (`dxc -all-resources-bound`, `ShaderFlags` bit 8, no `SFI0` bit):
    /// tells the host driver every accessed descriptor slot is bound, enabling
    /// aggressive load scheduling and skipping null-descriptor checks on SM 6.6 heaps.
    pub const ALL_RESOURCES_BOUND: u64 = 1 << 8;
    pub const DOUBLES: u64 = 1 << 2;
    pub const STENCIL_REF: u64 = 1 << 11;
    pub const TYPED_UAV_LOADS: u64 = 1 << 13;
    /// More than 8 UAV slots declared (D3D12 64-UAV feature).
    pub const UAVS_64: u64 = 1 << 15;
    /// Unordered views in a vertex, geometry or mesh program.
    pub const UAVS_EVERY_STAGE: u64 = 1 << 16;
    pub const ROVS: u64 = 1 << 18;
    pub const WAVE_OPS: u64 = 1 << 19;
    pub const BARYCENTRICS: u64 = 1 << 22;
    pub const INT64: u64 = 1 << 20;
    /// DXR 1.1 inline raytracing (`RayQuery`), `ShaderFlags` bit 25 (`SFI0` `0x10_0000`).
    pub const RAYTRACING_TIER_1_1: u64 = 1 << 25;
    pub const ATOMIC_TYPED64: u64 = 1 << 27;
    pub const ATOMIC_HEAP64: u64 = 1 << 32;
    pub const RESOURCE_HEAP: u64 = 1 << 30;
    pub const SAMPLER_HEAP: u64 = 1 << 31;
}

/// Whether DXIL shaders advertise `ShaderFlags::ALL_RESOURCES_BOUND` (bit 8,
/// matching `dxc -all-resources-bound`). On by default (`=0` disables for A/B).
fn all_resources_bound_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_ALL_RESOURCES_BOUND").is_none_or(|v| v != "0"))
}

/// DXIL `dx.op.rayQuery_*` opcodes (SM 6.5/6.6 DXR 1.1).
#[allow(dead_code)]
pub(crate) mod rq_op {
    pub const ALLOCATE: u32 = 178;
    pub const TRACE_INLINE: u32 = 179;
    pub const PROCEED: u32 = 180;
    pub const ABORT: u32 = 181;
    pub const COMMIT_NON_OPAQUE_TRIANGLE: u32 = 182;
    pub const COMMITTED_STATUS: u32 = 184;
    pub const CANDIDATE_TYPE: u32 = 185;
    pub const CANDIDATE_OBJ_TO_WORLD_3X4: u32 = 186;
    pub const CANDIDATE_WORLD_TO_OBJ_3X4: u32 = 187;
    pub const COMMITTED_OBJ_TO_WORLD_3X4: u32 = 188;
    pub const COMMITTED_WORLD_TO_OBJ_3X4: u32 = 189;
    pub const CANDIDATE_TRIANGLE_FRONT_FACE: u32 = 191;
    pub const COMMITTED_TRIANGLE_FRONT_FACE: u32 = 192;
    pub const CANDIDATE_TRIANGLE_BARYCENTRICS: u32 = 193;
    pub const COMMITTED_TRIANGLE_BARYCENTRICS: u32 = 194;
    pub const RAY_FLAGS: u32 = 195;
    pub const WORLD_RAY_ORIGIN: u32 = 196;
    pub const WORLD_RAY_DIR: u32 = 197;
    pub const RAY_T_MIN: u32 = 198;
    pub const CANDIDATE_TRIANGLE_RAY_T: u32 = 199;
    pub const COMMITTED_RAY_T: u32 = 200;
    pub const CANDIDATE_INSTANCE_INDEX: u32 = 201;
    pub const CANDIDATE_INSTANCE_ID: u32 = 202;
    pub const CANDIDATE_GEOMETRY_INDEX: u32 = 203;
    pub const CANDIDATE_PRIMITIVE_INDEX: u32 = 204;
    pub const CANDIDATE_OBJECT_RAY_ORIGIN: u32 = 205;
    pub const CANDIDATE_OBJECT_RAY_DIR: u32 = 206;
    pub const COMMITTED_INSTANCE_INDEX: u32 = 207;
    pub const COMMITTED_INSTANCE_ID: u32 = 208;
    pub const COMMITTED_GEOMETRY_INDEX: u32 = 209;
    pub const COMMITTED_PRIMITIVE_INDEX: u32 = 210;
    pub const COMMITTED_OBJECT_RAY_ORIGIN: u32 = 211;
    pub const COMMITTED_OBJECT_RAY_DIR: u32 = 212;
    pub const CANDIDATE_INSTANCE_CONTRIBUTION: u32 = 214;
    pub const COMMITTED_INSTANCE_CONTRIBUTION: u32 = 215;
}

pub(crate) struct Types {
    pub void: Ty,
    pub i1: Ty,
    pub i32: Ty,
    pub f32: Ty,
    pub handle: Ty,
    pub props: Ty,
    pub bind: Ty,
    pub cbuf_ret: Ty,
    pub res_ret: Ty,
}

/// What a mesh shader declares beyond its thread-group size.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Mesh {
    pub max_vertices: u32,
    pub max_primitives: u32,
    /// 1 lines, 2 triangles.
    pub topology: u8,
}

/// What a geometry shader declares: triangles in, triangle strips out on
/// stream 0, one instance.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Geometry {
    pub max_vertices: u32,
}

/// The null slot every host view heap keeps at its end (0: no limit). Shaders translated while
/// it is set read that slot for any view index at or past it. A read past a heap's end is
/// undefined: a host that caps its heap (NVIDIA at 1 000 000 views; a retail game's heap is
/// larger) hung its GPU (GPU-based validation: "descriptor heap index out of bounds"), and AMD
/// RDNA3 took a page fault and removed the device.
static VIEW_LIMIT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// See [`VIEW_LIMIT`]: `null_slot` is the last slot of the host's view heap, kept null.
pub fn set_view_heap_limit(null_slot: u32) {
    VIEW_LIMIT.store(null_slot, std::sync::atomic::Ordering::Relaxed);
}

/// See [`VIEW_LIMIT`]: the null slot shaders translated now clamp view indices to (0: none).
pub fn view_heap_limit() -> u32 {
    VIEW_LIMIT.load(std::sync::atomic::Ordering::Relaxed)
}

/// Where the host's raw twins of its buffer views start in its view heaps (0: there are none).
///
/// A buffer a shader picks from the heap by an index it computes is read as raw bytes whatever
/// view the title has there, and the index comes from data: a record of a mesh long gone, a list
/// entry nothing wrote. On AMD a raw load through a view that is not raw (typed, structured, a
/// constant buffer's) has no end: it reads whatever lies there, up to 4 GiB on, and loses the
/// device where nothing does; and a texture's descriptor read as a buffer's is a wild address.
/// So the host keeps, for slot `i`, a raw view of the same bytes at this place + `i` (a constant
/// buffer view of a constant buffer in a title slot, a null raw view of everything else), and
/// shaders translated while this is set read picked buffers there, and tables' buffers that they
/// read as raw bytes.
/// A power of two above every slot index.
static RAW_VIEWS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

#[cfg(test)]
thread_local! {
    /// For a test's thread alone.
    pub(crate) static RAW_VIEWS_HERE: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) };
}

/// See [`RAW_VIEWS`].
pub fn set_raw_views(first: u32) {
    debug_assert!(first == 0 || first.is_power_of_two());
    RAW_VIEWS.store(first, std::sync::atomic::Ordering::Relaxed);
}

#[cfg(test)]
thread_local! {
    /// For a test's thread alone: [`constants_raw`].
    pub(crate) static CONSTANTS_RAW_HERE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    /// For a test's thread alone: [`heap_cbv_raw`].
    pub(crate) static HEAP_CBV_RAW_HERE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    /// For a test's thread alone: [`tbuf_branchless`].
    pub(crate) static TBUF_BRANCHLESS_HERE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    /// For a test's thread alone: [`mesh_single_emit`].
    pub(crate) static MESH_SINGLE_EMIT_HERE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    /// For a test's thread alone: [`spine_handle_cache`].
    pub(crate) static SPINE_HANDLE_CACHE_HERE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Unify heap-resident `View::Constant` descriptors as in-place `RAW` SRVs on
/// hosts without raw twins (`raw_views() == 0`, NVIDIA), collapsing 4-block
/// divergent `begin_guarded_either` bindless buffer loads into single-block
/// straight-line `select(is_buffer, clamped, NULL_RAW_SLOT)` -> `rawBufferLoad`
/// (opt-in via `VICTORY_HEAP_CBV_RAW=1`, default OFF: Wave 11B `7624` showed
/// converting heap CBVs from Ada `LDC` constant-cache loads to `LDG` regressed
/// `CARDMETER title` by `+0.80ms`).
/// Part of the translation: keyed in `translation_fingerprint()` and `shader_cache`.
pub fn heap_cbv_raw() -> bool {
    #[cfg(test)]
    if let Some(on) = HEAP_CBV_RAW_HERE.get() {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_HEAP_CBV_RAW").is_ok_and(|v| v.trim() == "1"))
}

/// Branchless bindless `tbuffer_load_format_*` on hosts without raw twins
/// (`raw_views() == 0`, NVIDIA): collapses `!uav` typed/vertex format loads
/// (which never read CBVs) from 4-block divergent `begin_guarded_either`
/// diamonds + Phis into single-block straight-line
/// `select(is_buffer, clamped, NULL_RAW_SLOT)` -> `rawBufferLoad`, while
/// keeping all `View::Constant` CBVs on native `cbufferLoadLegacy` (Ada `LDC`).
/// Default ON unless `VICTORY_TBUF_BRANCHLESS=0` (`false` in unit tests unless
/// overridden). Part of the translation: keyed in `translation_fingerprint()`
/// and `shader_cache`.
pub fn tbuf_branchless() -> bool {
    #[cfg(test)]
    if let Some(on) = TBUF_BRANCHLESS_HERE.get() {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        if cfg!(test) {
            false
        } else {
            !std::env::var("VICTORY_TBUF_BRANCHLESS").is_ok_and(|v| v.trim() == "0")
        }
    })
}

/// Whether hosts without raw twins (`raw_views() == 0`) must reserve
/// `NULL_RAW_SLOT = view_heap_limit() + 1` (`null_buffer_view`, `R32_TYPELESS |
/// RAW` SRV) alongside the Texture2D `null_view` at `view_heap_limit()`.
pub fn needs_null_raw_slot() -> bool {
    heap_cbv_raw() || tbuf_branchless()
}

/// Single-pass branchless `emitIndices` in mesh shaders when `threads >=
/// max_primitives` and a single `exp prim` post-dominates `GS_ALLOC_REQ`
/// (`VICTORY_MESH_SINGLE_EMIT`, default ON unless `=0`; `false` in unit tests
/// unless overridden). Skips the prologue zero-cull `emitIndices(flat,0,0,0)`
/// pass and folds the lane `guard` directly into `culled`, cutting 50% of
/// PolyMorph export-ring writes and 2 divergent `CondBr` diamonds per mesh
/// shader. Part of the translation: keyed in `translation_fingerprint()` and
/// `shader_cache`.
pub fn mesh_single_emit() -> bool {
    #[cfg(test)]
    if let Some(on) = MESH_SINGLE_EMIT_HERE.get() {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        if cfg!(test) {
            false
        } else {
            !std::env::var("VICTORY_MESH_SINGLE_EMIT").is_ok_and(|v| v.trim() == "0")
        }
    })
}

/// IR-block dominating-spine caching of `SLOT_STRIDES` (`slot_word`),
/// `slot_buffer_kind`, `handle`, and `raw_heap_handle_or_null` across
/// `begin_guarded` / `begin_guarded_either` join splits within the same IR
/// block (`VICTORY_SPINE_HANDLE_CACHE`, default ON unless `=0`; `false` in
/// unit tests unless overridden). Part of the translation: keyed in
/// `translation_fingerprint()` and `shader_cache`.
pub fn spine_handle_cache() -> bool {
    #[cfg(test)]
    if let Some(on) = SPINE_HANDLE_CACHE_HERE.get() {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        if cfg!(test) {
            false
        } else {
            !std::env::var("VICTORY_SPINE_HANDLE_CACHE").is_ok_and(|v| v.trim() == "0")
        }
    })
}

/// Renderer port 5 (`VICTORY_PORT_CBV=1`; off by default): constant buffers are read as raw
/// bytes, a table's through the raw twin of its slot ([`raw_views`]), a root one as a root SRV,
/// so the host can give the card the title's bytes where they are (16-byte aligned, which a
/// constant buffer view cannot take) instead of a copy made at every submission. The host's
/// views must follow: the twin of every constant buffer's slot a raw view of its bytes. Part of
/// the translation: the shader cache keys on the switch.
pub fn constants_raw() -> bool {
    #[cfg(test)]
    if let Some(on) = CONSTANTS_RAW_HERE.get() {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_PORT_CBV").is_ok_and(|v| v.trim() == "1"))
}

/// See [`RAW_VIEWS`]: where shaders translated now read the buffers they pick (0: in place).
pub fn raw_views() -> u32 {
    #[cfg(test)]
    if let Some(first) = RAW_VIEWS_HERE.get() {
        return first;
    }
    RAW_VIEWS.load(std::sync::atomic::Ordering::Relaxed)
}

/// Mesh/vertex output stores moved to their values ([`Shader::finish`]): on
/// unless `VICTORY_MESH_EARLY_STORES=0` (automatically keyed in the shader
/// cache via `victory-shader/build.rs`).
fn mesh_early_stores() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| !std::env::var("VICTORY_MESH_EARLY_STORES").is_ok_and(|v| v.trim() == "0"))
}

pub(crate) struct Shader {
    pub m: Module,
    pub t: Types,
    pub pixel: bool,
    pub inputs: Vec<SigElement>,
    pub outputs: Vec<SigElement>,
    /// A mesh shader's per-primitive outputs.
    pub prims: Vec<SigElement>,
    /// A mesh shader (`threads` is its thread-group size).
    pub mesh: Option<Mesh>,
    /// A geometry shader (the rectangle stage, `rect.rs`); `pixel` is false.
    pub geometry: Option<Geometry>,
    /// Dwords of user data the shader reads (0: no user-data buffer).
    pub user_data: u32,
    /// Immediate samplers, bound as `s0..` in [`SAMPLER_SPACE`].
    pub samplers: u32,
    /// Bit n: immediate sampler n is a comparison sampler.
    pub cmp_samplers: u64,
    /// Root CBVs read, by root parameter index, with their handles.
    pub root_cbvs: Vec<(u8, V)>,
    /// Root SRVs (raw buffers) read, likewise.
    pub root_srvs: Vec<(u8, V)>,
    /// Root SRVs (`RaytracingAccelerationStructure`) read, bound as
    /// `t<slot>` in [`ROOT_CBV_SPACE`].
    pub root_tlas: Vec<(u8, V)>,
    /// Root UAVs (raw buffers) read or written, likewise.
    pub root_uavs: Vec<(u8, V)>,
    /// Tier-3 promoted descriptor-table SRVs in [`PROMOTED_TABLE_SRV_SPACE`]:
    /// `(t_reg, shape, comp_type, handle)`.
    pub table_srvs: Vec<(u8, u8, u8, V)>,
    /// Promoted descriptor-table samplers in [`PROMOTED_TABLE_SRV_SPACE`]:
    /// `(s_reg, cmp, handle)`.
    pub table_samplers: Vec<(u8, bool, V)>,
    /// Promoted descriptor-table UAVs in [`PROMOTED_TABLE_SRV_SPACE`]:
    /// `(u_reg, shape, comp_type, handle)`.
    pub table_uavs: Vec<(u8, u8, u8, V)>,
    /// True when this pixel shader carries a `USER_PIXEL_MASK` entry discard
    /// (must never recover early depth-stencil testing).
    pub pixel_mask: bool,
    /// True when `mesh_counts_at` emitted a dynamic `v` that may be below
    /// `threads` (`threads > max_vertices`, `VICTORY_MESH_EXACT`): keeps
    /// `hoist_vertex_stores` from hoisting unguarded stores past `v`.
    pub mesh_deferred_counts: bool,
    pub flags: u64,
    /// Heap handles made with a non-uniform index.
    pub nonuniform_handles: u32,
    /// A compute shader with this thread-group size.
    pub threads: Option<[u32; 3]>,
    /// The wave size a compute shader requires (`WaveSize`).
    pub wave_size: Option<u32>,
    /// Thread-group shared memory, in dwords.
    pub lds_dwords: u32,
    /// Of those, the program's own (the first ones; ours follow).
    pub title_lds_dwords: u32,
    lds: Option<V>,
    /// Lazily declared `%dx.types.twoi32 = type { i32, i32 }` for
    /// `dx.op.binaryWithTwoOuts.i32` (`IMul`/`UMul`), created on first use so
    /// shaders without 32x32->64 widening multiply keep unchanged type tables.
    two_i32: Option<Ty>,
    /// Cache `name` (without `"dx.op."`) -> declared [`V::Func`], skipping
    /// `params` vec + `format!` + type interning on repeated intrinsic calls.
    op_funcs: std::collections::HashMap<Box<str>, V>,
    main: V,
    pub entry: usize,
}

impl Shader {
    pub fn new(pixel: bool) -> Self {
        let mut m = Module::default();
        if pixel {
            m.set_pixel_stage();
        }
        let void = m.void();
        let i1 = m.int(1);
        let i8 = m.int(8);
        let i32 = m.int(32);
        let f32 = m.float();
        let i8p = m.ptr(i8);
        let handle = m.named_struct("dx.types.Handle", vec![i8p]);
        let props = m.named_struct("dx.types.ResourceProperties", vec![i32, i32]);
        let bind = m.named_struct("dx.types.ResBind", vec![i32, i32, i32, i8]);
        let cbuf_ret = m.named_struct("dx.types.CBufRet.i32", vec![i32, i32, i32, i32]);
        let res_ret = m.named_struct("dx.types.ResRet.f32", vec![f32, f32, f32, f32, i32]);
        let main_ty = m.func_ty(void, vec![]);
        m.ptr(main_ty);
        let main = m.function("main", main_ty, None, true);
        let entry = m.new_block();
        Shader {
            m,
            t: Types {
                void,
                i1,
                i32,
                f32,
                handle,
                props,
                bind,
                cbuf_ret,
                res_ret,
            },
            pixel,
            inputs: Vec::new(),
            outputs: Vec::new(),
            prims: Vec::new(),
            mesh: None,
            geometry: None,
            user_data: 0,
            samplers: 0,
            cmp_samplers: 0,
            root_cbvs: Vec::new(),
            root_srvs: Vec::new(),
            root_tlas: Vec::new(),
            root_uavs: Vec::new(),
            table_srvs: Vec::new(),
            table_samplers: Vec::new(),
            table_uavs: Vec::new(),
            pixel_mask: false,
            mesh_deferred_counts: false,
            flags: 0,
            nonuniform_handles: 0,
            threads: None,
            wave_size: None,
            lds_dwords: 0,
            title_lds_dwords: 0,
            lds: None,
            two_i32: None,
            op_funcs: std::collections::HashMap::new(),
            main,
            entry,
        }
    }

    /// The thread-group shared memory: `[lds_dwords x i32]` in address
    /// space 3.
    pub fn lds(&mut self) -> V {
        if let Some(g) = self.lds {
            return g;
        }
        let arr = self.m.array(self.lds_dwords, self.t.i32);
        let g = self.m.global("lds", arr, 3);
        self.lds = Some(g);
        g
    }

    /// `%dx.types.twoi32 = type { i32, i32 }` return type for
    /// `dx.op.binaryWithTwoOuts.i32` (`IMul` = 41, `UMul` = 42).
    pub fn two_i32(&mut self) -> Ty {
        if let Some(ty) = self.two_i32 {
            return ty;
        }
        let ty = self.m.named_struct("dx.types.twoi32", vec![self.t.i32, self.t.i32]);
        self.two_i32 = Some(ty);
        ty
    }

    /// Calls `dx.op.<name>` (class and overload) with `opcode` and `args`.
    pub fn declare_op(&mut self, name: &str, attr: Attr, ret: Ty, arg_tys: &[Ty]) -> V {
        if let Some(&f) = self.op_funcs.get(name) {
            return f;
        }
        let mut params = Vec::with_capacity(1 + arg_tys.len());
        params.push(self.t.i32);
        params.extend_from_slice(arg_tys);
        let fty = self.m.func_ty(ret, params);
        self.m.ptr(fty);
        let f = self
            .m
            .function(&format!("dx.op.{name}"), fty, Some(attr), false);
        self.op_funcs.insert(name.into(), f);
        f
    }

    pub fn op(
        &mut self,
        block: usize,
        name: &str,
        attr: Attr,
        ret: Ty,
        opcode: u32,
        args: &[V],
    ) -> V {
        let f = if let Some(&f) = self.op_funcs.get(name) {
            f
        } else {
            let mut params = Vec::with_capacity(1 + args.len());
            params.push(self.t.i32);
            params.extend(args.iter().map(|&a| self.m.type_of(a)));
            let fty = self.m.func_ty(ret, params);
            self.m.ptr(fty);
            let f = self
                .m
                .function(&format!("dx.op.{name}"), fty, Some(attr), false);
            self.op_funcs.insert(name.into(), f);
            f
        };
        let mut all = Vec::with_capacity(1 + args.len());
        all.push(self.m.i32(opcode));
        all.extend_from_slice(args);
        self.m.call(block, f, all)
    }

    /// The handle of the user-data constant buffer, made in the entry block.
    pub fn user_data_handle(&mut self) -> V {
        let bind = [
            self.m.i32(0),
            self.m.i32(0),
            self.m.i32(USER_DATA_SPACE),
            self.m.i8(2), // CBV
        ];
        let bind = self.m.aggregate(self.t.bind, &bind);
        let block = self.entry;
        let (i, f) = (self.m.i32(0), self.m.bool(false));
        let h = self.op(
            block,
            "createHandleFromBinding",
            Attr::ReadNone,
            self.t.handle,
            217,
            &[bind, i, f],
        );
        // The size is known in `finish`, which fixes this placeholder.
        self.annotate(block, h, 13, u32::MAX)
    }

    /// The handle of the root CBV of root parameter `slot`, made in the
    /// entry block.
    pub fn root_cbv_handle(&mut self, slot: u8) -> V {
        if let Some(&(_, h)) = self.root_cbvs.iter().find(|r| r.0 == slot) {
            return h;
        }
        let r = self.m.i32(u32::from(slot));
        let bind = [r, r, self.m.i32(ROOT_CBV_SPACE), self.m.i8(2)];
        let bind = self.m.aggregate(self.t.bind, &bind);
        let f = self.m.bool(false);
        let block = self.entry;
        let h = self.op(
            block,
            "createHandleFromBinding",
            Attr::ReadNone,
            self.t.handle,
            217,
            &[bind, r, f],
        );
        let h = self.annotate(block, h, 13, 65536);
        self.root_cbvs.push((slot, h));
        h
    }

    /// The handle of the root SRV (a raw buffer) of root parameter `slot`.
    pub fn root_srv_handle(&mut self, slot: u8) -> V {
        if let Some(&(_, h)) = self.root_srvs.iter().find(|r| r.0 == slot) {
            return h;
        }
        let r = self.m.i32(u32::from(slot));
        let bind = [r, r, self.m.i32(ROOT_CBV_SPACE), self.m.i8(0)];
        let bind = self.m.aggregate(self.t.bind, &bind);
        let f = self.m.bool(false);
        let block = self.entry;
        let h = self.op(
            block,
            "createHandleFromBinding",
            Attr::ReadNone,
            self.t.handle,
            217,
            &[bind, r, f],
        );
        let h = self.annotate(block, h, 11, 0);
        self.flags |= flags::RAW_BUFFERS;
        self.root_srvs.push((slot, h));
        h
    }

    /// The handle of a root `RaytracingAccelerationStructure` SRV at `t<slot>`
    /// in [`ROOT_CBV_SPACE`], made in the entry block.
    #[allow(dead_code)]
    pub fn root_tlas_handle(&mut self, slot: u8) -> V {
        if let Some(&(_, h)) = self.root_tlas.iter().find(|r| r.0 == slot) {
            return h;
        }
        let r = self.m.i32(u32::from(slot));
        let bind = [r, r, self.m.i32(ROOT_CBV_SPACE), self.m.i8(0)];
        let bind = self.m.aggregate(self.t.bind, &bind);
        let f = self.m.bool(false);
        let block = self.entry;
        let h = self.op(
            block,
            "createHandleFromBinding",
            Attr::ReadNone,
            self.t.handle,
            217,
            &[bind, r, f],
        );
        // DXIL ResourceKind::RTAccelerationStructure = 16, props1 = 0.
        let h = self.annotate(block, h, 16, 0);
        self.root_tlas.push((slot, h));
        h
    }

    /// Allocates a DXR 1.1 `RayQuery` handle (`dx.op.allocateRayQuery`).
    #[allow(dead_code)]
    pub fn allocate_ray_query(&mut self, block: usize, const_ray_flags: u32) -> V {
        self.flags |= flags::RAYTRACING_TIER_1_1;
        let f = self.m.i32(const_ray_flags);
        let i32t = self.t.i32;
        self.op(block, "allocateRayQuery", Attr::NoUnwind, i32t, rq_op::ALLOCATE, &[f])
    }

    /// Starts an inline ray traversal (`dx.op.rayQuery_TraceRayInline`).
    #[allow(dead_code, clippy::too_many_arguments)]
    pub fn ray_query_trace_inline(
        &mut self,
        block: usize,
        rq: V,
        tlas: V,
        ray_flags: V,
        instance_mask: V,
        origin: [V; 3],
        tmin: V,
        dir: [V; 3],
        tmax: V,
    ) {
        self.flags |= flags::RAYTRACING_TIER_1_1;
        let void = self.t.void;
        self.op(
            block,
            "rayQuery_TraceRayInline",
            Attr::NoUnwind,
            void,
            rq_op::TRACE_INLINE,
            &[
                rq,
                tlas,
                ray_flags,
                instance_mask,
                origin[0],
                origin[1],
                origin[2],
                tmin,
                dir[0],
                dir[1],
                dir[2],
                tmax,
            ],
        );
    }

    /// Advances an inline ray query (`dx.op.rayQuery_Proceed.i1`); returns `i1`.
    #[allow(dead_code)]
    pub fn ray_query_proceed(&mut self, block: usize, rq: V) -> V {
        self.flags |= flags::RAYTRACING_TIER_1_1;
        let i1t = self.t.i1;
        self.op(block, "rayQuery_Proceed.i1", Attr::NoUnwind, i1t, rq_op::PROCEED, &[rq])
    }

    /// Aborts traversal (`dx.op.rayQuery_Abort`).
    #[allow(dead_code)]
    pub fn ray_query_abort(&mut self, block: usize, rq: V) {
        self.flags |= flags::RAYTRACING_TIER_1_1;
        let void = self.t.void;
        self.op(block, "rayQuery_Abort", Attr::NoUnwind, void, rq_op::ABORT, &[rq]);
    }

    /// Commits the current non-opaque triangle candidate (`dx.op.rayQuery_CommitNonOpaqueTriangleHit`).
    #[allow(dead_code)]
    pub fn ray_query_commit_non_opaque(&mut self, block: usize, rq: V) {
        self.flags |= flags::RAYTRACING_TIER_1_1;
        let void = self.t.void;
        self.op(
            block,
            "rayQuery_CommitNonOpaqueTriangleHit",
            Attr::NoUnwind,
            void,
            rq_op::COMMIT_NON_OPAQUE_TRIANGLE,
            &[rq],
        );
    }

    /// Scalar `i32` state getter (`dx.op.rayQuery_StateScalar.i32`).
    #[allow(dead_code)]
    pub fn ray_query_state_i32(&mut self, block: usize, rq: V, opcode: u32) -> V {
        self.flags |= flags::RAYTRACING_TIER_1_1;
        let i32t = self.t.i32;
        self.op(block, "rayQuery_StateScalar.i32", Attr::ReadOnly, i32t, opcode, &[rq])
    }

    /// Scalar `i1` state getter (`dx.op.rayQuery_StateScalar.i1`).
    #[allow(dead_code)]
    pub fn ray_query_state_i1(&mut self, block: usize, rq: V, opcode: u32) -> V {
        self.flags |= flags::RAYTRACING_TIER_1_1;
        let i1t = self.t.i1;
        self.op(block, "rayQuery_StateScalar.i1", Attr::ReadOnly, i1t, opcode, &[rq])
    }

    /// Scalar `f32` state getter (`dx.op.rayQuery_StateScalar.f32`).
    #[allow(dead_code)]
    pub fn ray_query_state_f32(&mut self, block: usize, rq: V, opcode: u32) -> V {
        self.flags |= flags::RAYTRACING_TIER_1_1;
        let f32t = self.t.f32;
        self.op(block, "rayQuery_StateScalar.f32", Attr::ReadOnly, f32t, opcode, &[rq])
    }

    /// Vector `f32` component state getter (`dx.op.rayQuery_StateVector.f32`).
    #[allow(dead_code)]
    pub fn ray_query_state_vec_f32(&mut self, block: usize, rq: V, opcode: u32, comp: u8) -> V {
        self.flags |= flags::RAYTRACING_TIER_1_1;
        let f32t = self.t.f32;
        let c = self.m.i8(comp);
        self.op(block, "rayQuery_StateVector.f32", Attr::ReadOnly, f32t, opcode, &[rq, c])
    }

    /// Matrix `f32` (3x4) element state getter (`dx.op.rayQuery_StateMatrix.f32`).
    #[allow(dead_code)]
    pub fn ray_query_state_matrix_f32(
        &mut self,
        block: usize,
        rq: V,
        opcode: u32,
        row: u8,
        col: u8,
    ) -> V {
        self.flags |= flags::RAYTRACING_TIER_1_1;
        let f32t = self.t.f32;
        let r = self.m.i32(u32::from(row));
        let c = self.m.i8(col);
        self.op(block, "rayQuery_StateMatrix.f32", Attr::ReadOnly, f32t, opcode, &[rq, r, c])
    }

    /// The handle of the root UAV (a raw buffer) of root parameter `slot`:
    /// `u<slot>` in [`ROOT_CBV_SPACE`].
    pub fn root_uav_handle(&mut self, slot: u8) -> V {
        if let Some(&(_, h)) = self.root_uavs.iter().find(|r| r.0 == slot) {
            return h;
        }
        let r = self.m.i32(u32::from(slot));
        let bind = [r, r, self.m.i32(ROOT_CBV_SPACE), self.m.i8(1)];
        let bind = self.m.aggregate(self.t.bind, &bind);
        let f = self.m.bool(false);
        let block = self.entry;
        let h = self.op(
            block,
            "createHandleFromBinding",
            Attr::ReadNone,
            self.t.handle,
            217,
            &[bind, r, f],
        );
        let h = self.annotate(block, h, 11 | 0x1000, 0);
        self.flags |= flags::RAW_BUFFERS;
        self.root_uavs.push((slot, h));
        h
    }

    /// The handle of a Tier-3 promoted 1-DWORD descriptor-table SRV `t<slot>` in
    /// [`PROMOTED_TABLE_SRV_SPACE`], annotated with `props`, made in the entry block.
    pub fn table_srv_handle(&mut self, slot: u8, props: (u32, u32)) -> V {
        let shape = (props.0 & 0xFF) as u8;
        let comp_type = if shape == 11 {
            0u8
        } else {
            (props.1 & 0xFF) as u8
        };
        if let Some(&(_, _, _, h)) = self
            .table_srvs
            .iter()
            .find(|r| r.0 == slot && r.1 == shape && r.2 == comp_type)
        {
            return h;
        }
        let r = self.m.i32(u32::from(slot));
        let bind = [r, r, self.m.i32(PROMOTED_TABLE_SRV_SPACE), self.m.i8(0)];
        let bind = self.m.aggregate(self.t.bind, &bind);
        let f = self.m.bool(false);
        let block = self.entry;
        let h = self.op(
            block,
            "createHandleFromBinding",
            Attr::ReadNone,
            self.t.handle,
            217,
            &[bind, r, f],
        );
        let h = self.annotate(block, h, props.0, props.1);
        if shape == 11 {
            self.flags |= flags::RAW_BUFFERS;
        }
        self.table_srvs.push((slot, shape, comp_type, h));
        h
    }

    /// The handle of promoted table sampler `s<reg>` in [`PROMOTED_TABLE_SRV_SPACE`].
    pub fn table_sampler_handle(&mut self, reg: u8, cmp: bool) -> V {
        if let Some(&(_, _, h)) = self.table_samplers.iter().find(|r| r.0 == reg && r.1 == cmp) {
            return h;
        }
        let r = self.m.i32(u32::from(reg));
        let bind = [r, r, self.m.i32(PROMOTED_TABLE_SRV_SPACE), self.m.i8(3)];
        let bind = self.m.aggregate(self.t.bind, &bind);
        let f = self.m.bool(false);
        let block = self.entry;
        let h = self.op(
            block,
            "createHandleFromBinding",
            Attr::ReadNone,
            self.t.handle,
            217,
            &[bind, r, f],
        );
        let h = self.annotate(block, h, 14 | if cmp { 0x8000 } else { 0 }, 0);
        self.table_samplers.push((reg, cmp, h));
        h
    }

    /// The handle of promoted table UAV `u<reg>` in [`PROMOTED_TABLE_SRV_SPACE`].
    pub fn table_uav_handle(&mut self, reg: u8, props: (u32, u32)) -> V {
        let shape = (props.0 & 0xFF) as u8;
        let comp_type = (props.1 & 0xFF) as u8;
        if let Some(&(_, _, _, h)) = self
            .table_uavs
            .iter()
            .find(|r| r.0 == reg && r.1 == shape && r.2 == comp_type)
        {
            return h;
        }
        let r = self.m.i32(u32::from(reg));
        let bind = [r, r, self.m.i32(PROMOTED_TABLE_SRV_SPACE), self.m.i8(1)];
        let bind = self.m.aggregate(self.t.bind, &bind);
        let f = self.m.bool(false);
        let block = self.entry;
        let h = self.op(
            block,
            "createHandleFromBinding",
            Attr::ReadNone,
            self.t.handle,
            217,
            &[bind, r, f],
        );
        let h = self.annotate(block, h, props.0 | 0x1000, props.1);
        if shape == 11 {
            self.flags |= flags::RAW_BUFFERS;
        }
        self.table_uavs.push((reg, shape, comp_type, h));
        h
    }

    /// The mesh count report's buffer ([`mesh_report_slot`]) as a writable
    /// raw buffer, made in `block`.
    pub fn mesh_report_handle(&mut self, block: usize) -> V {
        let slot = self.m.i32(mesh_report_slot());
        let (s, n) = (self.m.bool(false), self.m.bool(false));
        let h = self.op(block, "createHandleFromHeap", Attr::ReadNone, self.t.handle, 218, &[slot, s, n]);
        let h = self.annotate(block, h, 11 | 0x1000, 0);
        self.flags |= flags::RESOURCE_HEAP | flags::RAW_BUFFERS;
        h
    }

    /// The handle of immediate sampler `n` (a comparison sampler when its
    /// bit in `cmp_samplers` is set).
    pub fn sampler_handle(&mut self, block: usize, n: u32) -> V {
        let bind = [
            self.m.i32(n),
            self.m.i32(n),
            self.m.i32(SAMPLER_SPACE),
            self.m.i8(3), // sampler
        ];
        let bind = self.m.aggregate(self.t.bind, &bind);
        let (i, f) = (self.m.i32(n), self.m.bool(false));
        let h = self.op(
            block,
            "createHandleFromBinding",
            Attr::ReadNone,
            self.t.handle,
            217,
            &[bind, i, f],
        );
        let cmp = if self.cmp_samplers >> n & 1 != 0 {
            0x8000
        } else {
            0
        };
        self.annotate(block, h, 14 | cmp, 0)
    }

    pub fn annotate(&mut self, block: usize, h: V, props0: u32, props1: u32) -> V {
        let p = [self.m.i32(props0), self.m.i32(props1)];
        let p = self.m.aggregate(self.t.props, &p);
        self.op(
            block,
            "annotateHandle",
            Attr::ReadNone,
            self.t.handle,
            216,
            &[h, p],
        )
    }

    /// A descriptor heap handle, annotated with `props`; `nonuniform` when
    /// the index may differ between lanes (`NonUniformResourceIndex`).
    pub fn heap_handle(
        &mut self,
        block: usize,
        index: V,
        sampler: bool,
        nonuniform: bool,
        props: (u32, u32),
    ) -> V {
        self.heap_handle_at(block, index, sampler, nonuniform, props, false)
    }

    /// [`Shader::heap_handle`]; `bounded`: the index is inside the host's heap already
    /// ([`raw_views`]).
    pub fn heap_handle_at(
        &mut self,
        block: usize,
        index: V,
        sampler: bool,
        nonuniform: bool,
        props: (u32, u32),
        bounded: bool,
    ) -> V {
        // a view index past the host heap (`set_view_heap_limit`) reads its null slot instead
        // (the raw twins of buffer views lie past it: such an index comes bounded)
        let limit = if bounded { 0 } else { VIEW_LIMIT.load(std::sync::atomic::Ordering::Relaxed) };
        // (as `dx.op.binary` UMin: a compare and select emitted here made the bitcode invalid)
        let index = if !sampler && limit != 0 {
            let null = self.m.i32(limit);
            let i32t = self.t.i32;
            let v = self.op(block, "binary.i32", Attr::ReadNone, i32t, 40, &[index, null]);
            self.m.tag(v, super::bitcode::Tag::Clamp);
            v
        } else if sampler {
            // A sampler heap has at most 2,048 samplers on any host: an
            // index past that (a number read from memory the host has not
            // got yet) stays inside the largest heap there is.
            // shortcut: not the bound heap's own count, which a title
            // heap smaller than 2,048 would need.
            let last = self.m.i32(2047);
            let i32t = self.t.i32;
            let v = self.op(block, "binary.i32", Attr::ReadNone, i32t, 40, &[index, last]);
            self.m.tag(v, super::bitcode::Tag::Clamp);
            v
        } else {
            index
        };
        self.flags |= if sampler {
            flags::SAMPLER_HEAP
        } else {
            flags::RESOURCE_HEAP
        };
        self.nonuniform_handles += u32::from(nonuniform);
        let (s, n) = (self.m.bool(sampler), self.m.bool(nonuniform));
        let h = self.op(
            block,
            "createHandleFromHeap",
            Attr::ReadNone,
            self.t.handle,
            218,
            &[index, s, n],
        );
        self.annotate(block, h, props.0, props.1)
    }

    /// The finished container.
    pub fn finish(mut self) -> Vec<u8> {
        if self.pixel {
            // Reading a per-vertex value with attributeAtVertex needs a
            // constant input, even when the source declaration was smooth.
            // D3D requires all components packed into the same register to
            // share a mode, including the ones the shader never reads.
            for index in 0..self.inputs.len() {
                let unused = &self.inputs[index];
                if unused.kind != 0 || unused.usage != 0 || unused.row.is_none() {
                    continue;
                }
                let mut modes = self.inputs.iter()
                    .filter(|e| e.row == unused.row && e.usage != 0)
                    .map(|e| e.interp);
                if let Some(mode) = modes.next()
                    && (mode == 1 || unused.comp == 9)
                    && modes.all(|other| other == mode)
                {
                    self.inputs[index].interp = mode;
                }
            }
        }
        let ud_size = (self.user_data * 4).next_multiple_of(16);
        self.fix_user_data_size(ud_size);
        // Protect strict outputs (`SV_Position`, `SV_Depth*`, `Clip`/`Cull`,
        // `RT`/`VP` index) from fast-math / FMad contraction (#1141).
        let strict_outputs: Vec<u32> = self
            .outputs
            .iter()
            .enumerate()
            .filter(|(_, el)| matches!(el.kind, 3 | 4 | 5 | 6 | 7 | 17 | 18 | 19))
            .map(|(id, _)| id as u32)
            .collect();
        self.m.set_strict_outputs(strict_outputs);
        self.m.set_fast_fp(
            super::fast_float() & (super::fast_float::BINOP_SAFE | super::fast_float::BINOP_FAST) != 0,
        );
        if self.root_uavs.len() + self.table_uavs.len() > 8 {
            self.flags |= flags::UAVS_64;
        }
        // The clean-up, before anything is declared about the code: a
        // feature whose last use it removed must not be declared (the
        // validator compares the flags with what the code uses).
        let passes = super::shader_opt() & super::bitcode::opt::MODULE;
        if passes != 0 {
            self.m.threads = self.threads;
            self.m.wave_size = self.wave_size;
            self.m.optimise(passes);
            if (self.threads.is_some() || self.pixel)
                && self.mesh.is_none()
                && self.geometry.is_none()
            {
                self.m.guard_material_work();
            }
        }
        // Vertex outputs stored where their values are made, not at the
        // console's export ([`super::bitcode::Module::hoist_vertex_stores`]);
        // only where every lane is a vertex (mesh `t[0] <= max_vertices` with
        // `numVertices >= t[0]` — including `meshexact` `v_live = UMax(v, t[0])`
        // since `hoist_vertex_stores` dominates from `setMeshOutputCounts` — or
        // vertex stage), so a lane writes only its own in-bounds vertex after
        // `setMeshOutputCounts`.
        // `VICTORY_MESH_EARLY_STORES=0` keeps the stores at the export.
        let early_stores_moved = if let (Some(mesh), Some(t)) = (self.mesh, self.threads)
            && t[0] <= mesh.max_vertices
            && !self.mesh_deferred_counts
            && mesh_early_stores()
        {
            self.m.hoist_vertex_stores()
        } else if self.mesh.is_none()
            && self.geometry.is_none()
            && self.threads.is_none()
            && !self.pixel
            && mesh_early_stores()
        {
            self.m.hoist_vs_output_stores()
        } else {
            0
        };
        #[cfg(test)]
        LAST_EARLY_STORES_MOVED.set(early_stores_moved);
        if early_stores_moved > 0 && passes & super::bitcode::opt::DEAD != 0 {
            self.m.drop_dead();
        }
        if passes != 0 {
            let used = self.m.usage();
            for (flag, used) in [
                (flags::ROVS, used.rovs),
                (flags::WAVE_OPS, used.wave_ops),
                (flags::INT64, used.int64),
                (flags::TYPED_UAV_LOADS, used.typed_uav_loads),
                (flags::RESOURCE_HEAP, used.heap_views),
                (flags::SAMPLER_HEAP, used.heap_samplers),
                (flags::ATOMIC_TYPED64 | flags::ATOMIC_HEAP64, used.atomic64),
                (flags::RAYTRACING_TIER_1_1, used.raytracing_tier_1_1),
            ] {
                if !used {
                    self.flags &= !flag;
                }
            }
            if used.wave_ops {
                self.flags |= flags::WAVE_OPS;
            }
            if self.can_recover_early_depth(&used) && early_depth_recover() {
                self.flags |= flags::EARLY_DEPTH_STENCIL;
            }
        }
        // Unordered views outside pixel and compute programs (memory by
        // address), as DXC counts them: ranges declared below, not views
        // picked from the heap (VIctory a1a2077a).
        let compute = self.threads.is_some() && self.mesh.is_none() && self.geometry.is_none();
        if (!self.root_uavs.is_empty() || !self.table_uavs.is_empty()) && !self.pixel && !compute {
            self.flags |= flags::UAVS_EVERY_STAGE;
        }
        let mut resources = None;
        let mut bindings = Vec::new();
        let i32c = |s: &mut Self, v: u32| {
            let c = s.m.i32(v);
            s.m.md_value(c)
        };
        if self.user_data > 0
            || self.samplers > 0
            || !self.root_cbvs.is_empty()
            || !self.root_srvs.is_empty()
            || !self.root_tlas.is_empty()
            || !self.root_uavs.is_empty()
            || !self.table_srvs.is_empty()
            || !self.table_samplers.is_empty()
            || !self.table_uavs.is_empty()
        {
            let empty = self.m.md_str("");
            let mut cbvs = None;
            let mut cbv_list = Vec::new();
            if self.user_data > 0 {
                let arr = self.m.array(self.user_data.next_multiple_of(4), self.t.i32);
                let ty = self.m.named_struct("UserData", vec![arr]);
                let p = self.m.ptr(ty);
                let u = self.m.undef(p);
                let ops = vec![
                    Some(i32c(&mut self, 0)),
                    Some(self.m.md_value(u)),
                    Some(empty),
                    Some(i32c(&mut self, USER_DATA_SPACE)),
                    Some(i32c(&mut self, 0)),
                    Some(i32c(&mut self, 1)),
                    Some(i32c(&mut self, ud_size)),
                    None,
                ];
                cbv_list.push(Some(self.m.md_node(ops)));
                bindings.push(Binding {
                    kind: 2,
                    space: USER_DATA_SPACE,
                    register: 0,
                    dxil_kind: 13,
                });
            }
            let blob = self.m.array(16384, self.t.i32);
            let ty = self.m.named_struct("RootCbv", vec![blob]);
            let p = self.m.ptr(ty);
            let u = self.m.undef(p);
            for (slot, _) in self.root_cbvs.clone() {
                let ops = vec![
                    Some(i32c(&mut self, cbv_list.len() as u32)),
                    Some(self.m.md_value(u)),
                    Some(empty),
                    Some(i32c(&mut self, ROOT_CBV_SPACE)),
                    Some(i32c(&mut self, u32::from(slot))),
                    Some(i32c(&mut self, 1)),
                    Some(i32c(&mut self, 65536)),
                    None,
                ];
                cbv_list.push(Some(self.m.md_node(ops)));
                bindings.push(Binding {
                    kind: 2,
                    space: ROOT_CBV_SPACE,
                    register: u32::from(slot),
                    dxil_kind: 13,
                });
            }
            if !cbv_list.is_empty() {
                cbvs = Some(self.m.md_node(cbv_list));
            }
            let mut srvs = None;
            if !self.root_srvs.is_empty() || !self.root_tlas.is_empty() || !self.table_srvs.is_empty() {
                let mut list = Vec::new();
                let raw_u = if !self.root_srvs.is_empty()
                    || self.table_srvs.iter().any(|t| t.1 == 11)
                {
                    let ty = self
                        .m
                        .named_struct("struct.ByteAddressBuffer", vec![self.t.i32]);
                    let p = self.m.ptr(ty);
                    Some(self.m.undef(p))
                } else {
                    None
                };
                if let Some(u) = raw_u {
                    for (slot, _) in self.root_srvs.clone() {
                        let id = list.len() as u32;
                        let ops = vec![
                            Some(i32c(&mut self, id)),
                            Some(self.m.md_value(u)),
                            Some(empty),
                            Some(i32c(&mut self, ROOT_CBV_SPACE)),
                            Some(i32c(&mut self, u32::from(slot))),
                            Some(i32c(&mut self, 1)),
                            Some(i32c(&mut self, 11)),
                            Some(i32c(&mut self, 0)),
                            None,
                        ];
                        list.push(Some(self.m.md_node(ops)));
                        bindings.push(Binding {
                            kind: 4,
                            space: ROOT_CBV_SPACE,
                            register: u32::from(slot),
                            dxil_kind: 11,
                        });
                    }
                }
                if !self.root_tlas.is_empty() {
                    let ty = self
                        .m
                        .named_struct("struct.RaytracingAccelerationStructure", vec![self.t.i32]);
                    let p = self.m.ptr(ty);
                    let u = self.m.undef(p);
                    // Extra tag 0 (ElementType) = 4 (I32), matching DXC.
                    let e0 = Some(i32c(&mut self, 0));
                    let e4 = Some(i32c(&mut self, 4));
                    let elem_ty = self.m.md_node(vec![e0, e4]);
                    for (slot, _) in self.root_tlas.clone() {
                        let id = list.len() as u32;
                        let ops = vec![
                            Some(i32c(&mut self, id)),
                            Some(self.m.md_value(u)),
                            Some(empty),
                            Some(i32c(&mut self, ROOT_CBV_SPACE)),
                            Some(i32c(&mut self, u32::from(slot))),
                            Some(i32c(&mut self, 1)),
                            Some(i32c(&mut self, 16)),
                            Some(i32c(&mut self, 0)),
                            Some(elem_ty),
                        ];
                        list.push(Some(self.m.md_node(ops)));
                        bindings.push(Binding {
                            kind: 4,
                            space: ROOT_CBV_SPACE,
                            register: u32::from(slot),
                            dxil_kind: 16,
                        });
                    }
                }
                for (slot, shape, comp_type, _) in self.table_srvs.clone() {
                    let id = list.len() as u32;
                    let (u, extra, psv_kind) = if shape == 11 {
                        (raw_u.expect("raw_u created for shape 11"), None, 4u32)
                    } else {
                        let elem = if comp_type == 5 { self.t.i32 } else { self.t.f32 };
                        let vec4 = self.m.vector(4, elem);
                        let cname = match (shape, comp_type) {
                            (1, 5) => "class.Texture1D<vector<uint, 4> >",
                            (1, _) => "class.Texture1D<vector<float, 4> >",
                            (2, 5) => "class.Texture2D<vector<uint, 4> >",
                            (2, _) => "class.Texture2D<vector<float, 4> >",
                            (4, 5) => "class.Texture3D<vector<uint, 4> >",
                            (4, _) => "class.Texture3D<vector<float, 4> >",
                            (5, 5) => "class.TextureCube<vector<uint, 4> >",
                            (5, _) => "class.TextureCube<vector<float, 4> >",
                            (6, 5) => "class.Texture1DArray<vector<uint, 4> >",
                            (6, _) => "class.Texture1DArray<vector<float, 4> >",
                            (7, 5) => "class.Texture2DArray<vector<uint, 4> >",
                            (7, _) => "class.Texture2DArray<vector<float, 4> >",
                            (9, 5) => "class.TextureCubeArray<vector<uint, 4> >",
                            (9, _) => "class.TextureCubeArray<vector<float, 4> >",
                            (10, 5) => "class.Buffer<vector<uint, 4> >",
                            _ => "class.Buffer<vector<float, 4> >",
                        };
                        let ty = self.m.named_struct(cname, vec![vec4]);
                        let p = self.m.ptr(ty);
                        let extra = vec![
                            Some(i32c(&mut self, 0)),
                            Some(i32c(&mut self, u32::from(comp_type))),
                        ];
                        (self.m.undef(p), Some(self.m.md_node(extra)), 3u32)
                    };
                    let ops = vec![
                        Some(i32c(&mut self, id)),
                        Some(self.m.md_value(u)),
                        Some(empty),
                        Some(i32c(&mut self, PROMOTED_TABLE_SRV_SPACE)),
                        Some(i32c(&mut self, u32::from(slot))),
                        Some(i32c(&mut self, 1)),
                        Some(i32c(&mut self, u32::from(shape))),
                        Some(i32c(&mut self, 0)),
                        extra,
                    ];
                    list.push(Some(self.m.md_node(ops)));
                    bindings.push(Binding {
                        kind: psv_kind,
                        space: PROMOTED_TABLE_SRV_SPACE,
                        register: u32::from(slot),
                        dxil_kind: u32::from(shape),
                    });
                }
                srvs = Some(self.m.md_node(list));
            }
            let mut uavs = None;
            if !self.root_uavs.is_empty() || !self.table_uavs.is_empty() {
                let no = self.m.bool(false);
                let no = self.m.md_value(no);
                let mut list = Vec::new();
                for (reg, shape, comp_type, _) in self.table_uavs.clone() {
                    let id = list.len() as u32;
                    let (u, extra, psv_kind) = if shape == 11 {
                        let ty = self
                            .m
                            .named_struct("struct.RWByteAddressBuffer", vec![self.t.i32]);
                        let p = self.m.ptr(ty);
                        (self.m.undef(p), None, 7u32)
                    } else {
                        let elem = if comp_type == 5 { self.t.i32 } else { self.t.f32 };
                        let vec4 = self.m.vector(4, elem);
                        let cname = match (shape, comp_type) {
                            (1, 5) => "class.RWTexture1D<vector<uint, 4> >",
                            (1, _) => "class.RWTexture1D<vector<float, 4> >",
                            (4, 5) => "class.RWTexture3D<vector<uint, 4> >",
                            (4, _) => "class.RWTexture3D<vector<float, 4> >",
                            (6, 5) => "class.RWTexture1DArray<vector<uint, 4> >",
                            (6, _) => "class.RWTexture1DArray<vector<float, 4> >",
                            (7, 5) => "class.RWTexture2DArray<vector<uint, 4> >",
                            (7, _) => "class.RWTexture2DArray<vector<float, 4> >",
                            (10, 5) => "class.RWBuffer<vector<uint, 4> >",
                            (10, _) => "class.RWBuffer<vector<float, 4> >",
                            (_, 5) => "class.RWTexture2D<vector<uint, 4> >",
                            _ => "class.RWTexture2D<vector<float, 4> >",
                        };
                        let ty = self.m.named_struct(cname, vec![vec4]);
                        let p = self.m.ptr(ty);
                        let extra = vec![
                            Some(i32c(&mut self, 0)),
                            Some(i32c(&mut self, u32::from(comp_type))),
                        ];
                        (self.m.undef(p), Some(self.m.md_node(extra)), 6u32)
                    };
                    let ops = vec![
                        Some(i32c(&mut self, id)),
                        Some(self.m.md_value(u)),
                        Some(empty),
                        Some(i32c(&mut self, PROMOTED_TABLE_SRV_SPACE)),
                        Some(i32c(&mut self, u32::from(reg))),
                        Some(i32c(&mut self, 1)),
                        Some(i32c(&mut self, u32::from(shape))),
                        Some(no),
                        Some(no),
                        Some(no),
                        extra,
                    ];
                    list.push(Some(self.m.md_node(ops)));
                    bindings.push(Binding {
                        kind: psv_kind,
                        space: PROMOTED_TABLE_SRV_SPACE,
                        register: u32::from(reg),
                        dxil_kind: u32::from(shape),
                    });
                }
                if !self.root_uavs.is_empty() {
                    let ty = self
                        .m
                        .named_struct("struct.RWByteAddressBuffer", vec![self.t.i32]);
                    let p = self.m.ptr(ty);
                    let u = self.m.undef(p);
                    let first = list.len();
                    for (n, (slot, _)) in self.root_uavs.clone().into_iter().enumerate() {
                        let n = first + n;
                        // Id, variable, name, space, lower bound, range size,
                        // shape (11: raw buffer), globally coherent, counter,
                        // rasterizer ordered, no extra properties.
                        let ops = vec![
                            Some(i32c(&mut self, n as u32)),
                            Some(self.m.md_value(u)),
                            Some(empty),
                            Some(i32c(&mut self, ROOT_CBV_SPACE)),
                            Some(i32c(&mut self, u32::from(slot))),
                            Some(i32c(&mut self, 1)),
                            Some(i32c(&mut self, 11)),
                            Some(no),
                            Some(no),
                            Some(no),
                            None,
                        ];
                        list.push(Some(self.m.md_node(ops)));
                        bindings.push(Binding {
                            kind: 7,
                            space: ROOT_CBV_SPACE,
                            register: u32::from(slot),
                            dxil_kind: 11,
                        });
                    }
                }
                uavs = Some(self.m.md_node(list));
            }
            let mut samplers = None;
            if self.samplers > 0 || !self.table_samplers.is_empty() {
                let ty = self.m.named_struct("struct.SamplerState", vec![self.t.i32]);
                let p = self.m.ptr(ty);
                let u = self.m.undef(p);
                let mut list = Vec::new();
                for n in 0..self.samplers {
                    let kind = (self.cmp_samplers >> n & 1) as u32;
                    let ops = vec![
                        Some(i32c(&mut self, n)),
                        Some(self.m.md_value(u)),
                        Some(empty),
                        Some(i32c(&mut self, SAMPLER_SPACE)),
                        Some(i32c(&mut self, n)),
                        Some(i32c(&mut self, 1)),
                        // Sampler kind: 1 comparison.
                        Some(i32c(&mut self, kind)),
                        None,
                    ];
                    list.push(Some(self.m.md_node(ops)));
                    bindings.push(Binding {
                        kind: 1,
                        space: SAMPLER_SPACE,
                        register: n,
                        dxil_kind: 14,
                    });
                }
                let mut declared: Vec<u8> = Vec::new();
                for (reg, cmp, _) in self.table_samplers.clone() {
                    if declared.contains(&reg) {
                        continue;
                    }
                    declared.push(reg);
                    let id = list.len() as u32;
                    let ops = vec![
                        Some(i32c(&mut self, id)),
                        Some(self.m.md_value(u)),
                        Some(empty),
                        Some(i32c(&mut self, PROMOTED_TABLE_SRV_SPACE)),
                        Some(i32c(&mut self, u32::from(reg))),
                        Some(i32c(&mut self, 1)),
                        Some(i32c(&mut self, u32::from(cmp))),
                        None,
                    ];
                    list.push(Some(self.m.md_node(ops)));
                    bindings.push(Binding {
                        kind: 1,
                        space: PROMOTED_TABLE_SRV_SPACE,
                        register: u32::from(reg),
                        dxil_kind: 14,
                    });
                }
                samplers = Some(self.m.md_node(list));
            }
            resources = Some(self.m.md_node(vec![srvs, uavs, cbvs, samplers]));
            // PSV0 lists them as the module does: CBVs, samplers, SRVs, UAVs.
            bindings.sort_by_key(|b| match b.kind {
                2 => 0,
                1 => 1,
                6 | 7 => 3,
                _ => 2,
            });
        }
        if let Some(r) = resources {
            self.m.named_md("dx.resources", vec![r]);
        }

        let graphics = self.threads.is_none() || self.mesh.is_some();
        if graphics {
            // shortcut: every output is declared to depend on every input; the
            // exact sets need a dependence pass. Drivers read this state.
            let scalars = |els: &[SigElement]| {
                els.iter()
                    .filter_map(|e| e.row.map(|r| r * 4 + u32::from(e.col + e.cols)))
                    .max()
                    .unwrap_or(0)
            };
            let (ni, no) = (scalars(&self.inputs), scalars(&self.outputs));
            let mut view = vec![ni, no];
            // Mesh shaders have no inputs: then the primitive outputs' count.
            if self.mesh.is_some() {
                view.push(scalars(&self.prims));
            }
            for _ in 0..ni {
                for k in 0..no.div_ceil(32) {
                    let bits = (no - 32 * k).min(32);
                    view.push(if bits == 32 {
                        u32::MAX
                    } else {
                        (1 << bits) - 1
                    });
                }
            }
            // A geometry shader lists four streams: the other three have
            // no outputs.
            if self.geometry.is_some() {
                view.extend([0, 0, 0]);
            }
            let arr = self.m.array(view.len() as u32, self.t.i32);
            let elems: Vec<V> = view.iter().map(|&v| self.m.i32(v)).collect();
            let arr = self.m.aggregate(arr, &elems);
            let arr = self.m.md_value(arr);
            let view_node = self.m.md_node(vec![Some(arr)]);
            self.m.named_md("dx.viewIdState", vec![view_node]);
        }

        // DXIL requires every signature element packed into the same row to
        // share one interpolation mode. Integer / SV_IsFrontFace elements must
        // stay constant (1); otherwise a read element's mode wins over unread
        // siblings in the same row.
        if self.pixel {
            reconcile_row_interp(&mut self.inputs);
        } else if graphics {
            reconcile_row_interp(&mut self.outputs);
        }

        let sigs = if graphics {
            let ins = self.signature_md(self.inputs.clone());
            let outs = self.signature_md(self.outputs.clone());
            let prims = self.signature_md(self.prims.clone());
            Some(self.m.md_node(vec![ins, outs, prims]))
        } else {
            None
        };
        // A pixel shader with an SV_StencilRef output (as DXC collects it).
        if self.pixel && self.outputs.iter().any(|o| o.kind == 20) {
            self.flags |= flags::STENCIL_REF;
        }
        if all_resources_bound_on() {
            self.flags |= flags::ALL_RESOURCES_BOUND;
        }
        // Entry properties: shader flags (tag 0), geometry state (1),
        // thread-group size (4), wave size (11).
        let mut props = Vec::new();
        #[cfg(test)]
        LAST_FINISH_FLAGS.set(self.flags);
        if self.flags != 0 {
            props.push(i32c(&mut self, 0));
            let i64t = self.m.int(64);
            let f = self.m.int_const(i64t, self.flags as i64);
            props.push(self.m.md_value(f));
        }
        if let Some(g) = self.geometry {
            // Input primitive (3: triangles), maximum vertices, stream
            // mask, output topology (5: triangle strips), instances.
            props.push(i32c(&mut self, 1));
            let state = [3, g.max_vertices, 1, 5, 1].map(|n| Some(i32c(&mut self, n)));
            props.push(self.m.md_node(state.to_vec()));
        }
        if let Some(threads) = self.threads {
            let t = threads.map(|n| Some(i32c(&mut self, n)));
            let t = self.m.md_node(t.to_vec());
            match self.mesh {
                // Mesh state (tag 9): threads, maximum vertices and
                // primitives, topology, payload bytes.
                Some(mesh) => {
                    props.push(i32c(&mut self, 9));
                    let state = [
                        mesh.max_vertices,
                        mesh.max_primitives,
                        mesh.topology.into(),
                        0,
                    ]
                    .map(|n| Some(i32c(&mut self, n)));
                    let mut node = vec![Some(t)];
                    node.extend(state);
                    props.push(self.m.md_node(node));
                }
                None => {
                    props.push(i32c(&mut self, 4));
                    props.push(t);
                }
            }
        }
        if let Some(n) = self.wave_size {
            props.push(i32c(&mut self, 11));
            let n = Some(i32c(&mut self, n));
            props.push(self.m.md_node(vec![n]));
        }
        let props =
            (!props.is_empty()).then(|| self.m.md_node(props.into_iter().map(Some).collect()));
        let main = self.m.md_value(self.main);
        let name = self.m.md_str("main");
        let entry = self
            .m
            .md_node(vec![Some(main), Some(name), sigs, resources, props]);

        let ident = self.m.md_str("victory");
        let ident = self.m.md_node(vec![Some(ident)]);
        self.m.named_md("llvm.ident", vec![ident]);
        let one = i32c(&mut self, 1);
        let six = i32c(&mut self, 6);
        let version = self.m.md_node(vec![Some(one), Some(six)]);
        self.m.named_md("dx.version", vec![version]);
        self.m.named_md("dx.valver", vec![version]);
        // Program kinds: 0 pixel, 1 vertex, 2 geometry, 5 compute, 13 mesh.
        let (name, kind) = match (self.threads, self.pixel) {
            _ if self.mesh.is_some() => ("ms", 13u32),
            _ if self.geometry.is_some() => ("gs", 2),
            (Some(_), _) => ("cs", 5u32),
            (None, true) => ("ps", 0),
            (None, false) => ("vs", 1),
        };
        let name = self.m.md_str(name);
        let sm = self.m.md_node(vec![Some(name), Some(six), Some(six)]);
        self.m.named_md("dx.shaderModel", vec![sm]);
        self.m.named_md("dx.entryPoints", vec![entry]);

        self.m.single_latches();
        let bitcode = self.m.write();
        super::bitcode::census::note(&self.m, &bitcode);
        let mut dxil = Vec::with_capacity(24 + bitcode.len());
        dxil.extend((kind << 16 | 0x66).to_le_bytes());
        dxil.extend((((24 + bitcode.len()) / 4) as u32).to_le_bytes());
        dxil.extend(b"DXIL");
        dxil.extend(0x106u32.to_le_bytes());
        dxil.extend(16u32.to_le_bytes());
        dxil.extend((bitcode.len() as u32).to_le_bytes());
        dxil.extend(&bitcode);

        let mut features = 0u64;
        if self.flags & flags::DOUBLES != 0 {
            features |= 0x1;
        }
        if self.flags & flags::UAVS_EVERY_STAGE != 0 {
            features |= 0x4;
        }
        if self.flags & flags::UAVS_64 != 0 {
            features |= 0x8;
        }
        if self.flags & flags::STENCIL_REF != 0 {
            features |= 0x200;
        }
        if self.flags & flags::TYPED_UAV_LOADS != 0 {
            features |= 0x800;
        }
        if self.flags & flags::ROVS != 0 {
            features |= 0x1000;
        }
        if self.flags & flags::WAVE_OPS != 0 {
            features |= 0x4000;
        }
        if self.flags & flags::INT64 != 0 {
            features |= 0x8000;
        }
        if self.flags & flags::BARYCENTRICS != 0 {
            features |= 0x2_0000;
        }
        if self.flags & flags::RAYTRACING_TIER_1_1 != 0 {
            features |= 0x10_0000;
        }
        if self.flags & flags::RESOURCE_HEAP != 0 {
            features |= 0x200_0000;
        }
        if self.flags & flags::SAMPLER_HEAP != 0 {
            features |= 0x400_0000;
        }
        if self.flags & flags::ATOMIC_TYPED64 != 0 {
            features |= 0x40_0000;
        }
        if self.flags & flags::ATOMIC_HEAP64 != 0 {
            features |= 0x1000_0000;
        }
        let sfi0 = features.to_le_bytes();
        let isg1 = container::signature(&self.inputs, true);
        let osg1 = container::signature(&self.outputs, false);
        let flag = if self.pixel {
            self.outputs.iter().any(|o| (17..=19).contains(&o.kind))
        } else {
            self.outputs.iter().any(|o| o.kind == 3)
        };
        let psv0 = container::psv(&Psv {
            stage: kind as u8,
            flag: flag && self.threads.is_none(),
            inputs: &self.inputs,
            outputs: &self.outputs,
            prims: &self.prims,
            mesh: self.mesh.map(|m| (m, self.lds_dwords * 4)),
            geometry: self.geometry.map(|g| g.max_vertices),
            bindings: &bindings,
            threads: self.threads.unwrap_or_default(),
            wave_size: self.wave_size,
        });
        let hash = [0u8; 20];
        let psg1 = container::signature(&self.prims, false);
        let mut parts: Vec<(&[u8; 4], &[u8])> =
            vec![(b"SFI0", &sfi0), (b"ISG1", &isg1), (b"OSG1", &osg1)];
        if self.mesh.is_some() {
            parts.push((b"PSG1", &psg1));
        }
        parts.extend([(b"PSV0", &psv0[..]), (b"HASH", &hash), (b"DXIL", &dxil)]);
        container::build(&parts)
    }

    /// Whether this pixel shader can safely recover `EARLY_DEPTH_STENCIL`
    /// after bitcode optimisation (`VICTORY_EARLY_DEPTH_RECOVER`): no sample
    /// mask discard, no surviving `discard`, no surviving UAV writes or ROVs,
    /// and no coverage / depth / stencil-ref exports.
    pub(crate) fn can_recover_early_depth(&self, used: &super::bitcode::opt::Usage) -> bool {
        self.pixel
            && !self.pixel_mask
            && !used.discard
            && !used.uav_writes
            && !used.rovs
            && !self.outputs.iter().any(|o| matches!(o.kind, 14 | 17 | 18 | 19 | 20))
    }

    /// The user-data buffer's annotation carries its size, known only now.
    fn fix_user_data_size(&mut self, size: u32) {
        let old = [self.m.i32(13), self.m.i32(u32::MAX)];
        let old = self.m.aggregate(self.t.props, &old);
        let new = [self.m.i32(13), self.m.i32(size)];
        let new = self.m.aggregate(self.t.props, &new);
        self.m.replace_const(old, new);
    }

    fn signature_md(&mut self, elements: Vec<SigElement>) -> Option<Md> {
        if elements.is_empty() {
            return None;
        }
        let mut list = Vec::new();
        for (id, e) in elements.iter().enumerate() {
            let c32 = |s: &mut Self, v: u32| {
                let c = s.m.i32(v);
                Some(s.m.md_value(c))
            };
            let c8 = |s: &mut Self, v: u8| {
                let c = s.m.i8(v);
                Some(s.m.md_value(c))
            };
            let idx = c32(self, e.index);
            let indices = Some(self.m.md_node(vec![idx]));
            let usage = if e.usage != 0 {
                let (tag, mask) = (c32(self, 3), c32(self, u32::from(e.usage)));
                Some(self.m.md_node(vec![tag, mask]))
            } else {
                None
            };
            let ops = vec![
                c32(self, id as u32),
                Some(self.m.md_str(&e.name)),
                c8(self, e.comp),
                c8(self, e.kind),
                indices,
                c8(self, e.interp),
                c32(self, 1),
                c8(self, e.cols),
                c32(self, e.row.unwrap_or(u32::MAX)),
                c8(self, if e.row.is_some() { e.col } else { u8::MAX }),
                usage,
            ];
            list.push(Some(self.m.md_node(ops)));
        }
        Some(self.m.md_node(list))
    }
}

/// Ensures elements sharing a signature row declare one DXIL interpolation
/// mode. Any integer or `SV_IsFrontFace` element forces the row to `constant`
/// (`1`); otherwise, a used element's mode overrides unread siblings.
fn reconcile_row_interp(elems: &mut [SigElement]) {
    let mut row_mode: std::collections::HashMap<u32, (bool, Option<u8>)> =
        std::collections::HashMap::new();
    for e in elems.iter() {
        let Some(row) = e.row else { continue };
        if e.interp == 0 {
            continue;
        }
        let entry = row_mode.entry(row).or_insert((false, None));
        if e.kind == 13 || e.comp != 9 {
            entry.0 = true;
        } else if e.usage != 0 && entry.1.is_none() {
            entry.1 = Some(e.interp);
        }
    }
    for e in elems.iter_mut() {
        let Some(row) = e.row else { continue };
        if e.interp == 0 {
            continue;
        }
        if let Some(&(force_const, used_mode)) = row_mode.get(&row) {
            if force_const {
                e.interp = 1;
            } else if e.usage == 0
                && let Some(m) = used_mode
            {
                e.interp = m;
            }
        }
    }
}

#[cfg(test)]
thread_local! {
    /// For a test's thread alone: [`early_depth_recover`].
    pub(crate) static EARLY_DEPTH_RECOVER_HERE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    /// Finalised `Shader::flags` from the most recent `Shader::finish()` on this thread.
    static LAST_FINISH_FLAGS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// Number of vertex/VS output stores hoisted during the most recent `Shader::finish()`.
    static LAST_EARLY_STORES_MOVED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn last_finish_flags() -> u64 {
    LAST_FINISH_FLAGS.get()
}

#[cfg(test)]
pub(crate) fn last_early_stores_moved() -> usize {
    LAST_EARLY_STORES_MOVED.get()
}

/// Runs `f` with [`early_depth_recover`] overridden on this thread (tests only).
#[cfg(test)]
#[allow(dead_code)]
pub(crate) fn with_early_depth_recover<R>(on: bool, f: impl FnOnce() -> R) -> R {
    struct Restore(Option<bool>);
    impl Drop for Restore {
        fn drop(&mut self) {
            EARLY_DEPTH_RECOVER_HERE.set(self.0);
        }
    }
    let _restore = Restore(EARLY_DEPTH_RECOVER_HERE.replace(Some(on)));
    f()
}

/// Post-optimisation early depth-stencil recovery (`VICTORY_EARLY_DEPTH_RECOVER`,
/// default ON in production; off in unit tests unless `=1` or overridden so
/// existing late-depth tests keep their baseline).
pub fn early_depth_recover() -> bool {
    #[cfg(test)]
    if let Some(on) = EARLY_DEPTH_RECOVER_HERE.get() {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        if cfg!(test) {
            std::env::var("VICTORY_EARLY_DEPTH_RECOVER").is_ok_and(|v| v.trim() == "1")
        } else {
            super::lower::env_switch_on("VICTORY_EARLY_DEPTH_RECOVER")
        }
    })
}

#[cfg(test)]
#[path = "../../tests/unit/emit/shader.rs"]
mod tests;

#[cfg(test)]
#[path = "../../tests/unit/emit/shader/ray_query_tests.rs"]
mod ray_query_tests;
