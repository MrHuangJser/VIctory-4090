//! DXIL emission (decision 0003, step 3): a console vertex, pixel, compute
//! or mesh shader as a PC DXIL container (SM 6.6) that host D3D12 accepts.
//! Compute shaders keep the console's thread-group size; one that depends
//! on the lane layout (cross-lane operations) declares the console's wave
//! size (`WaveSize`), so the host device must support it.
//!
//! What the host binds for a translated shader ([`HostShader`]):
//!
//! * **User data** at `b0, space 0` (32-bit root constants or a constant
//!   buffer, per stage): dword `index` holds a root parameter's value, as
//!   [`UserData`] lists. A root-constant dword is the constant. A
//!   descriptor table is the byte offset of its first descriptor in its
//!   heap: the descriptor index times 32 for CBV/SRV/UAV tables, times 16
//!   for sampler tables (the console's descriptor sizes; the code adds
//!   offsets in those units). The heap bases of dynamic resources are 0
//!   and not listed.
//! * **Descriptors** through SM 6.6 `ResourceDescriptorHeap[]` and
//!   `SamplerDescriptorHeap[]`, at the index the console address gives, so
//!   the host heaps keep the title's descriptor order. The root signature
//!   needs `CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED` and
//!   `SAMPLER_HEAP_DIRECTLY_INDEXED`.
//! * **Immediate samplers** as static samplers `s<n>, space 0`, `n` the
//!   position in [`HostShader::samplers`] (the console sampler words) and
//!   [`HostShader::static_samplers`] (the same decoded into a D3D12 static
//!   sampler description). Comparison sampling (added 2026-11-23): an
//!   immediate sampler it uses has a comparison filter there (bit 0x80);
//!   a heap sampler it uses must be a comparison sampler on the host.
//! * **Root CBVs and root SRVs** (raw buffers) as root descriptors
//!   `b<i>` / `t<i>` in [`ROOT_CBV_SPACE`], `i` the title's root parameter
//!   index ([`HostShader::root_cbvs`], [`HostShader::root_srvs`]); the
//!   address the title sets is the buffer's.
//! * **Vertex fetch** (added 2026-11-23). The title's mesh and
//!   vertex programs fetch vertices themselves with typed-format loads
//!   (`tbuffer_load_format_*`): the format (8_8_8_8 unorm, 16_16 snorm,
//!   2_10_10_10 unorm, 8_8_8_8 and 16_16_16_16 uint...) is in the
//!   instruction, so the translation reads raw bytes and converts them
//!   itself. Their descriptors are built around a root SRV (stride 1, no
//!   record limit): the host binds the root SRV `t<slot>` above with the
//!   address the title sets, nothing more. The vertex index, the stride
//!   and the attribute offset are the shader's own arithmetic on data in
//!   that buffer (per-stream headers), not descriptor fields.
//! * **Buffer views in the heap** are declared by how the shader reads
//!   them: raw (ByteAddressBuffer) for dword loads and stores, atomics and
//!   typed-format loads without an index; structured with the used-resource
//!   entry's stride when indexed; typed with four 32-bit float channels for
//!   `buffer_load_format_*` and `buffer_store_format_*`. The host's view at
//!   that index must be of that kind and start at the console descriptor's
//!   base address (raw: `R32_TYPELESS` with the raw flag), whatever kind the
//!   title's view description says. Typed-format loads from heap
//!   descriptors (1,024 world compute programs, ray-tracing material
//!   resolves) read raw views this way.
//!
//! * **Texture atomics** use a scalar integer UAV. The host binds R32_UINT
//!   for 32-bit operations and R32G32_UINT for 64-bit operations. The latter
//!   require SM 6.6 atomic support on typed and descriptor-heap resources.
//!
//! Entry points: [`translate`] (container bytes as the title passes them
//! at pipeline creation → [`HostShader`]), [`emit`] (the same with the
//! earlier stages already run). The root constants of each stage must
//! cover [`HostShader::user_data_dwords`]. Stability: these types and the
//! binding scheme are what pipeline creation builds on; changes are
//! announced.
//! * **Signatures** as the console container has them (same semantics,
//!   registers and masks), so the input layout and stage linking are the
//!   title's; pixel outputs are plain 32-bit values.
//! * **Mesh shaders** ([`HwStage::Ms`], `ms_6_6`): user data and
//!   descriptors as above (the root constants visible to the mesh stage);
//!   the pipeline is a mesh pipeline (pipeline-state stream, no input
//!   layout) with the title's pixel shader. The thread group is the
//!   console's in lanes (`[numthreads]` in the DXIL), the vertex and
//!   primitive maxima its own, triangles only, no wave size required. The
//!   console numbers groups in x only: the draw path passes the title's
//!   count as `DispatchMesh(x, 1, 1)`. Per-primitive outputs (`PSG1`) are
//!   the console's, without `SV_PrimitiveID` and `SV_CullPrimitive` (the
//!   console never exports them).
//! * **Rectangle lists** ([`rect_list_gs`], `gs_6_6`): the console draws a
//!   rectangle from three vertices; the host has no such topology. A
//!   pipeline the title makes for rectangles (topology type 19) gets a
//!   geometry shader of ours between the translated vertex and pixel
//!   shaders and draws triangle lists with the title's own vertex counts.
//!   It binds nothing.

mod abi;
mod bitcode;
#[cfg(test)]
#[path = "../../tests/unit/emit/census_tests.rs"]
mod census_tests;
mod container;
mod cost;
mod interphigh;
mod meshexact;
#[cfg(all(test, windows))]
#[path = "../../tests/unit/emit/crosslane_tests.rs"]
mod crosslane_tests;
#[cfg(all(test, windows))]
#[path = "../../tests/unit/emit/cube_lod_tests.rs"]
mod cube_lod_tests;
#[cfg(all(test, windows))]
#[path = "../../tests/unit/emit/diff_tests.rs"]
mod diff_tests;
#[cfg(all(test, windows))]
#[path = "../../tests/unit/emit/filter3d_tests.rs"]
mod filter3d_tests;
#[cfg(all(test, windows))]
#[path = "../../tests/unit/emit/intersect_tests.rs"]
mod intersect_tests;
#[cfg(all(windows, any(test, feature = "host")))]
pub mod host;
mod lds;
#[cfg(test)]
#[path = "../../tests/unit/emit/lds_loop_tests.rs"]
mod lds_loop_tests;
mod lower;
#[cfg(all(test, windows))]
#[path = "../../tests/unit/emit/nan_scrub_tests.rs"]
mod nan_scrub_tests;
mod own_bits;
#[cfg(all(test, windows))]
#[path = "../../tests/unit/emit/permlane_tests.rs"]
mod permlane_tests;
mod rect;
mod sampler;
mod shader;
mod threading;
#[cfg(windows)]
pub mod validator;
#[cfg(all(test, windows))]
#[path = "../../tests/unit/emit/probe_tests.rs"]
mod probe_tests;
#[cfg(all(test, windows))]
#[path = "../../tests/unit/emit/size_tests.rs"]
mod size_tests;
#[cfg(all(test, windows))]
#[path = "../../tests/unit/emit/valu_tests.rs"]
mod valu_tests;
#[cfg(all(test, windows))]
#[path = "../../tests/unit/emit/water_tiles_tests.rs"]
mod water_tiles_tests;
#[cfg(all(test, windows))]
#[path = "../../tests/unit/emit/waterfall_tests.rs"]
mod waterfall_tests;
#[cfg(all(test, windows))]
#[path = "../../tests/unit/emit/wave64_tests.rs"]
mod wave64_tests;
#[cfg(all(test, windows))]
#[path = "../../tests/unit/emit/folded_tests.rs"]
mod folded_tests;
mod wave;

use crate::dxbc::{Container, FourCC};
use crate::native::{HwStage, NativeProgram, RootType};
use crate::{ShaderError, io, ir, resource, structure};

pub use bitcode::census;
pub use interphigh::{
    InterpHigh, interp_high_half, interp_high_half_setting, summary as interp_high_half_summary,
};
pub use lower::{
    host_nvidia, host_settings, lds_clamped, lds_clamped_mesh, promote_bindings_enabled,
    root_budget_guard, sampled_marks_on, set_host_max_wave, set_host_nvidia, set_host_rdna,
    with_pixel_mask, with_program, with_promote_cbvs_disabled,
};
pub use meshexact::{MeshExact, mesh_exact, mesh_exact_setting, summary as mesh_exact_summary};
pub use rect::rect_list_gs;
pub use sampler::StaticSampler;
pub use shader::{
    MEMORY_FAULTS, MEMORY_PAGES, MEMORY_READ_ONLY, MESH_REPORT_BUCKETS, MESH_REPORT_DWORDS,
    PAIR_MISS_ENTRIES, PROMOTED_CBV_BASE, PROMOTED_SRV_BASE, PROMOTED_TABLE_SRV_SPACE,
    ROOT_CBV_SPACE, SAMPLED_MARKS, SAMPLER_SPACE, SLOT_FAULTS, SLOT_MEET, SLOT_MEMORY,
    SLOT_PAIR_MISSES, SLOT_SAMPLED, SLOT_STRIDES, SLOT_STRIDES_COUNT, SLOT_TABLE_STRIDES,
    SLOT_TLAS_BASE, SLOT_TLAS_MAX, SLOT_VIEW_ADDRESSES, USER_DATA_SPACE, USER_DISPATCH_THREADS_X,
    USER_GROUP_BASE, USER_MEMORY_BASE, USER_PIXEL_MASK, USER_PROMOTED_SRV_SHIFTS,
    USER_ROOT_ADDRESS, USER_VIEW_ADDRESS, USER_VIEW_BIAS, USER_ZERO, VIEW_CONSTANT, VIEW_INTEGER,
    VIEW_SIGNED, VIEW_STRIDE_BITS, constants_raw, early_depth_recover, heap_cbv_raw,
    mesh_report_cell, mesh_report_slot, mesh_single_emit, needs_null_raw_slot, program_key,
    raw_views, set_raw_views, set_view_heap_limit, spine_handle_cache, tbuf_branchless,
    view_heap_limit,
};

/// The loop limit without an override: 2^20.
pub const DEFAULT_LOOP_LIMIT: u32 = lower::LOOP_LIMIT;

/// The iteration count after which a translated loop is left, per lane and
/// per entry into the loop: [`DEFAULT_LOOP_LIMIT`].
///
/// With the `diagnostics` feature, `VICTORY_SHADER_LOOP_LIMIT` (decimal or
/// `0x` hex, at least 1) sets it instead. A loop that hits the limit in
/// every lane of a full-screen pass still runs for seconds (2^20 times a
/// 4K screen is about 10^13 iterations); a much lower limit shows whether
/// such loops are what makes a frame slow. The value is part of the
/// translation, so the shader cache must key on it (`victory-gpu`'s does).
pub fn loop_limit() -> u32 {
    static LIMIT: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *LIMIT.get_or_init(|| {
        if cfg!(feature = "diagnostics") {
            parse_loop_limit(std::env::var("VICTORY_SHADER_LOOP_LIMIT").ok().as_deref())
        } else {
            lower::LOOP_LIMIT
        }
    })
}

/// Whether a pixel shader's helper lane reads its own value where the console reads the first
/// lane's (`lower.rs` `first_lane`); on unless `VICTORY_HELPER_OWN=0`. Part of the translation:
/// the shader cache keys on it.
pub fn helper_own() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_HELPER_OWN").is_none_or(|v| v != "0"))
}

/// Convergent pixel quad-swizzle widening (`VICTORY_QUAD_HELPER`, default on;
/// set `VICTORY_QUAD_HELPER=0` to disable): widens pure-ALU pixel branches
/// containing quad-local `ds_swizzle_b32` or quad-permute DPP via
/// `structure_wide_host` + SM 6.0+ `QuadReadAcrossX`/`QuadReadAcrossY` so all
/// 4 quad lanes (covered + helper + dithered-out) execute `QuadReadLaneAt` in
/// quad-uniform lockstep (zero helper-lane wave-op UB) with exact RDNA2 `EXEC`
/// predication. Fixes software `ddx`/`ddy` slope-bias stripes in `SV_Depth`
/// local-light shadow-map pixel shaders.
pub fn quad_helper_on() -> bool {
    #[cfg(test)]
    if let Some(v) = QUAD_HELPER_FOR_TESTS.with(std::cell::Cell::get) {
        return v;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_QUAD_HELPER").is_none_or(|v| v != "0"))
}

/// `DB_SHADER_CONTROL.DEPTH_BEFORE_SHADER` of a console pixel program: the
/// depth and stencil tests (and the depth write) run before the program, as
/// HLSL's `[earlydepthstencil]` asks.
pub(crate) const DEPTH_BEFORE_SHADER: u32 = 1 << 12;
/// `DB_SHADER_CONTROL`'s Z_EXPORT_ENABLE, STENCIL_TEST_VAL_EXPORT_ENABLE and
/// STENCIL_OP_VAL_EXPORT_ENABLE: the program writes depth or stencil.
const DEPTH_STENCIL_EXPORT: u32 = 0b111;

#[cfg(test)]
thread_local! {
    /// [`early_depth`] for the tests of one thread.
    static EARLY_DEPTH_FOR_TESTS: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    /// [`quad_helper_on`] for the tests of one thread.
    static QUAD_HELPER_FOR_TESTS: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// `VICTORY_EARLY_DEPTH=1`: a pixel program whose console code tests depth and
/// stencil before it runs ([`DEPTH_BEFORE_SHADER`]) gets D3D12's early
/// depth-stencil test too (DXIL shader flag ForceEarlyDepthStencil). Without
/// it the host tests after the program wherever the program writes to
/// unordered views or discards, and its writes to unordered views land for
/// pixels the depth test then rejects. The title's transparent pass (glass)
/// keeps its nearest depth and motion with 64-bit atomics into a texture that
/// a later full-screen draw writes into the scene depth and motion vectors
/// with the depth test off: glass behind a character's hair took the hair's
/// place there, and the heat-haze and in-scattering pass
/// (731a39171b568298), which picks its effect by each pixel's distance, read
/// those pixels at the glass's (or the world's beyond it) distance. Off by
/// default. Part of the translation: the shader cache keys on it
/// (`victory-gpu`'s does, while it is on).
pub fn early_depth() -> bool {
    #[cfg(test)]
    if let Some(on) = EARLY_DEPTH_FOR_TESTS.with(std::cell::Cell::get) {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        if cfg!(test) {
            std::env::var_os("VICTORY_EARLY_DEPTH").is_some_and(|v| v == "1")
        } else {
            std::env::var_os("VICTORY_EARLY_DEPTH").is_none_or(|v| v != "0")
        }
    })
}

/// Whether `Lower::scrub_nan` scrubs non-finite shader outputs (`VICTORY_NAN_SCRUB`;
/// on by default in production, off unless `=1` in unit tests).
pub fn nan_scrub() -> bool {
    lower::nan_scrub()
}

/// What a pixel program gets of its console code's early depth test.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EarlyDepth {
    /// The console tests after the program (or it is no pixel program).
    NotAsked,
    /// D3D12's early test ([`early_depth`] on).
    Given,
    /// The late test: [`early_depth`] is off.
    Off,
    /// The late test: the program writes depth or stencil, which the early
    /// test would not take.
    Exports,
}

/// [`EarlyDepth`] of a pixel program with `db_shader_control` and these
/// outputs, with [`early_depth`] `on`. Pure, for testing.
pub(crate) fn early_depth_of(db_shader_control: u32, outputs: &[container::SigElement], on: bool) -> EarlyDepth {
    if db_shader_control & DEPTH_BEFORE_SHADER == 0 {
        EarlyDepth::NotAsked
    } else if db_shader_control & DEPTH_STENCIL_EXPORT != 0
        // SV_Depth, SV_DepthLessEqual, SV_DepthGreaterEqual, SV_StencilRef.
        || outputs.iter().any(|o| (17..=20).contains(&o.kind))
    {
        EarlyDepth::Exports
    } else if on {
        EarlyDepth::Given
    } else {
        EarlyDepth::Off
    }
}

static EARLY_DEPTH_COUNTS: [std::sync::atomic::AtomicU64; 3] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// Pixel programs translated since the start whose console code tests depth
/// before them ([`early_depth`]): given D3D12's early test, left with the
/// late one because the switch is off, left with it because they write
/// depth or stencil. (Translations served from the shader cache are not
/// counted: a first run with the switch on translates every program anew.)
pub fn early_depth_counts() -> [u64; 3] {
    EARLY_DEPTH_COUNTS.each_ref().map(|n| n.load(std::sync::atomic::Ordering::Relaxed))
}

/// Which of a translated program's group barriers wait for the whole
/// group (`GroupMemoryBarrierWithGroupSync`); the others keep their memory
/// fence and lose the wait. A wait that some thread of the group never
/// reaches is undefined on the host, and NVIDIA's wait is for every
/// thread: the group stands until Windows resets the card. (The console's
/// barrier is the wave's, whatever lanes are live, and a wave that ended
/// is not waited for.) `VICTORY_GROUP_SYNC`:
/// - unset or `2`: every barrier waits, as before.
/// - `1`: the title's `s_barrier` waits only in a block every lane runs,
///   in a program no lane can be cut out of at the iteration limit.
/// - `0`: no barrier waits, neither the title's nor the ones the
///   translation adds (wave64 programs in two host waves exchange through
///   them, so such programs compute wrong values). For one run that tells
///   whether a barrier is what stops the card: with it no run can stand in
///   a barrier.
///
/// Part of the translation: the shader cache keys on it (`victory-gpu`'s
/// does).
pub fn group_sync() -> u8 {
    static MODE: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| match std::env::var("VICTORY_GROUP_SYNC").ok().as_deref().map(str::trim) {
        Some("0") => 0,
        Some("1") => 1,
        _ => 2,
    })
}

/// Whether buffer atomics of the ray-tracing structure builder stand between
/// two fences (`VICTORY_BVH_FENCES=0`: they do not). Part of the
/// translation: the shader cache keys on it.
pub fn builder_fences() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_BVH_FENCES").is_none_or(|v| v != "0"))
}

/// Whether a load by address in a program that walks the title's structures
/// takes the copy an earlier load of the same 64 KiB page found, without a
/// look in the directory of its own (`lower.rs` `memory_near`;
/// `VICTORY_MEMORY_NEAR=0`: every load looks). The same bytes are read
/// either way: the switch is for measuring what the looks cost. Part of the
/// translation: the shader cache keys on it.
pub fn memory_near() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_MEMORY_NEAR").is_none_or(|v| v != "0"))
}

/// Whether hardware RT-core raytracing is enabled (`VICTORY_HW_RT=1`): lifts
/// GFX10 BVH traversal loops into SM 6.6 DXIL `RayQuery` instructions backed
/// by native host DXR 1.1 acceleration structures. Part of the translation,
/// so the shader cache keys on it (only when on: `shader_cache.rs`).
pub fn hw_rt() -> bool {
    #[cfg(test)]
    if let Some(on) = lower::TEST_HW_RT.get() {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_HW_RT").is_some_and(|v| v == "1"))
}

/// Runs `f` as with `VICTORY_HW_RT` set to `on`, for this thread only: the
/// tests' way to reach [`hw_rt`] without the process's environment.
#[cfg(test)]
pub(crate) fn with_hw_rt<T>(on: bool, f: impl FnOnce() -> T) -> T {
    let was = lower::TEST_HW_RT.replace(Some(on));
    let out = f();
    lower::TEST_HW_RT.set(was);
    out
}

/// Whether the structure builder's accesses through its root views stay near
/// them, and a size in a structure's header that cannot be one counts as none
/// (`VICTORY_BVH_BOUNDS=0`: neither). Part of the translation: the shader
/// cache keys on it.
pub fn builder_bounds() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_BVH_BOUNDS").is_none_or(|v| v != "0"))
}

/// Whether ray-tracing node tests answer "no hit" and read nothing
/// (opt-in via `VICTORY_BVH_NO_HIT=1`; off by default; never active with
/// `VICTORY_BVH_BUILDER=1`).
/// Part of the translation: the shader cache keys on it (`victory-gpu`'s does).
pub fn bvh_no_hit() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        bvh_no_hit_for(
            std::env::var_os("VICTORY_BVH_NO_HIT").as_deref(),
            std::env::var_os("VICTORY_BVH_BUILDER").as_deref(),
        )
    })
}

/// Whether a ray's node test misses every node: `VICTORY_BVH_MISS=1`, and the
/// title's structure builder off (`VICTORY_BVH_BUILDER=1`, the F1 menu's ray
/// tracing: then the structures are real and the walk is the title's).
/// Part of the translation: the shader cache keys on it (`victory-gpu`'s
/// does), and on this, not on the switch's value alone, which stays what it
/// was when the builder is turned on.
pub fn bvh_miss() -> bool {
    lower::intersect::bvh_miss()
}

/// The name of every `VICTORY_*` switch the translator's source reads (found
/// by `build.rs`; its tests' own among them). For whoever keys a cache on a
/// translation, to notice a switch that is not in the key yet.
pub fn switches() -> impl Iterator<Item = &'static str> {
    env!("VICTORY_SHADER_SWITCHES").split(',').filter(|n| !n.is_empty())
}

/// Pure decision for [`bvh_no_hit`], for testing.
pub(crate) fn bvh_no_hit_for(
    no_hit_env: Option<&std::ffi::OsStr>,
    builder_env: Option<&std::ffi::OsStr>,
) -> bool {
    no_hit_env.is_some_and(|v| v == "1") && builder_env.is_none_or(|v| v != "1")
}

/// The clean-up passes that run over a translated program before it is
/// written (`bitcode::opt`): a set of that module's pass bits. Every pass
/// is exact, so the switch is for telling a translator fault from a
/// clean-up fault, and for measuring what the clean-up is worth.
/// `VICTORY_SHADER_OPT`:
/// - unset: every pass except `WIDE` (`447`).
/// - `0`: none (the module as the lowering made it).
/// - a number (decimal or `0x` hex): those passes; 1 dead code, 2 constants
///   and identities, 4 one instruction for one value, 8 what a branch taken
///   says about its condition, 16 one read for one place within a block,
///   thread-private store forwarding, and non-aliasing local/shared read reuse, 32 a first-lane read of two host
///   waves without the round that asks which half has a lane (where every lane
///   has one), 64 the dwords of one console load read by one call for every
///   four (not on unless asked: `511` is every pass with it), 128 pure
///   loop-invariant code motion, 256 adjacent and read-after-read redundant
///   barrier elimination.
///
/// Part of the translation: the shader cache keys on it (`victory-gpu`'s
/// does).
pub fn shader_opt() -> u32 {
    #[cfg(test)]
    if let Some(passes) = TEST_SHADER_OPT.with(std::cell::Cell::get) {
        return passes & bitcode::opt::ALL;
    }
    static PASSES: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *PASSES.get_or_init(|| parse_shader_opt(std::env::var("VICTORY_SHADER_OPT").ok().as_deref()))
}

#[cfg(test)]
thread_local! {
    static TEST_SHADER_OPT: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) };
}

/// Runs `f` with `shader_opt()` overridden to `passes` on the current thread
/// (tests only; restores the previous override on unwind).
#[cfg(test)]
#[allow(dead_code)]
pub(crate) fn with_shader_opt<R>(passes: u32, f: impl FnOnce() -> R) -> R {
    struct Reset(Option<u32>);
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_SHADER_OPT.with(|c| c.set(self.0));
        }
    }
    let prev = TEST_SHADER_OPT.with(|c| c.replace(Some(passes)));
    let _guard = Reset(prev);
    f()
}

/// On a host whose shaders run on the console's own kind of hardware (AMD
/// RDNA, [`set_host_rdna`]): which of the console's float instructions are
/// written as the one host operation the driver makes the same instruction
/// of, instead of spelled out in operations every host agrees on.
/// `VICTORY_RDNA_FLOAT`: a set of [`rdna`]'s bits (decimal or `0x` hex); all
/// of them when it is unset, `0` none. Nothing on other hosts.
///
/// Measured on an RX 7900 XTX (a frame of the yard, replayed turn by turn with
/// and without): the title's dispatches and draws 18.4 -> 17.6 ms, 0.4 of it
/// without [`rdna::LEGACY`]. Tried and worth nothing there: `v_mad_f32` as one
/// multiply-add, a fast reciprocal, scalar buffer loads of four dwords at once,
/// a wave size for every compute program (32, 64, the console's).
///
/// Part of the translation: the shader cache keys on it ([`host_settings`]).
pub fn rdna_float() -> u32 {
    static BITS: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *BITS.get_or_init(|| {
        let value = std::env::var("VICTORY_RDNA_FLOAT").ok();
        parse_set(value.as_deref(), rdna::ALL, rdna::ALL)
    })
}

/// The bits of [`rdna_float`].
pub mod rdna {
    /// `v_max_f32` and the like: the host's FMax and FMin, without the code
    /// that orders -0 below +0.
    pub const MAX_MIN: u32 = 1;
    /// `v_mul_legacy_f32` and the like (0 times anything is 0): a plain product
    /// where no factor can be an infinity or no number where the other is 0,
    /// and one comparison where it can. A zero may have the other sign.
    pub const LEGACY: u32 = 2;
    /// `v_med3_f32` of a value between two ordered constants: a minimum of a
    /// maximum.
    pub const MED3: u32 = 4;
    /// `v_fract_f32`: the host's Frc as it is.
    pub const FRACT: u32 = 8;
    pub const ALL: u32 = 15;
}

#[cfg(test)]
thread_local! {
    /// Tests only: [`fast_float`] override for this thread.
    static TEST_FAST_FLOAT: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) };
}

/// Host-agnostic PC-HLSL fast-float emission (`VICTORY_FAST_FLOAT`, bitmask in
/// decimal or `0x` hex; `0` when unset so strict bit-exact unit tests stay
/// unchanged). Standard PC DXC `-O3` emits DXIL `fast` flags on non-`precise`
/// float binops, `FMad` for multiply-add, single-instruction `FMax`/`FMin`/
/// `legacyF32ToF16`, and IEEE `fmul`/`fmad` without D3D9 `0 * Inf = 0` guards.
/// Without this, every translated `fadd`/`fsub`/`fmul`/`fdiv` carries zero
/// LLVM fast-math flags (treated as HLSL `precise` by NVIDIA's compiler,
/// preventing `FFMA` fusion and lowering every `v_rcp_f32` to a multi-step
/// software IEEE reciprocal), while `v_mul_legacy_f32`/`v_mad_legacy_f32`
/// expand to 5-6 instructions each across thousands of material-resolve sites.
///
/// Part of the translation: the shader cache keys on it when non-zero.
pub fn fast_float() -> u32 {
    #[cfg(test)]
    if let Some(bits) = TEST_FAST_FLOAT.get() {
        return bits;
    }
    static BITS: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *BITS.get_or_init(|| {
        let value = std::env::var("VICTORY_FAST_FLOAT").ok();
        let unset = if cfg!(test) { 0 } else { fast_float::DEFAULT_PROD };
        parse_set(value.as_deref(), unset, fast_float::ALL)
    })
}

/// Runs `f` with [`fast_float`] set to `bits` on this thread (tests only).
#[cfg(test)]
pub(crate) fn with_fast_float<T>(bits: u32, f: impl FnOnce() -> T) -> T {
    let was = TEST_FAST_FLOAT.replace(Some(bits & fast_float::ALL));
    let out = f();
    TEST_FAST_FLOAT.set(was);
    out
}

/// The bits of [`fast_float`] (`VICTORY_FAST_FLOAT`).
pub mod fast_float {
    /// Emit `nsz arcp` (`0x18`) on regular float `fadd`/`fsub`/`fmul`/`fdiv`
    /// (`v_rcp_f32` -> hardware `MUFU.RCP`) and lower `v_mad_f32`/`v_mac_f32`
    /// directly to DXIL `FMad` (`tertiary.f32 46`). Leaves `NaN`/`Inf`
    /// semantics intact.
    pub const BINOP_SAFE: u32 = 1;
    /// Upgrade regular float `fadd`/`fsub`/`fmul`/`fdiv` to full DXC `-O3`
    /// `fast` (`0x1f`, matching `dxc -T cs_6_6 -O3` default HLSL codegen),
    /// while leaving software `v_div_*` / `f16_*` / `trig_turns` / `f64`
    /// sequences strictly IEEE.
    pub const BINOP_FAST: u32 = 2;
    /// Lower `v_mul_legacy_f32` / `v_mad_legacy_f32` / `v_mac_legacy_f32` to
    /// direct `fmul` / `FMad` only when mathematically proven safe across all
    /// IEEE values (`a == b`, non-zero finite constant factor, or both factors
    /// proven finite via `Module::bounded`), and use the exact `bounded`/`FMin`
    /// single-compare fast path otherwise so `0 * ±Inf = 0` and `0 * NaN = 0`
    /// always hold.
    pub const LEGACY_SAFE: u32 = 4;
    /// Lower all `v_mul_legacy_f32` / `v_mad_legacy_f32` / `v_mac_legacy_f32`
    /// to direct `fmul` / `FMad` (native PC HLSL behaviour).
    pub const LEGACY_ALL: u32 = 8;
    /// Lower `v_max_f32`/`v_min_f32` to `FMax`/`FMin` (skipping `-0/+0` bit
    /// tie-breaks), constant-bounded `v_med3_f32` to `FMax`+`FMin`, and
    /// `v_fract_f32` to `Frc`.
    pub const MINMAX_MED3: u32 = 16;
    /// Lower `v_cvt_pkrtz_f16_f32` directly to `legacyF32ToF16` when the input
    /// is proven bounded within half-float range (`|x| <= 32768`), keeping
    /// `f16_toward_zero` for unbounded HDR values so `> 65504` saturates to
    /// `±65504` instead of overflowing to `±Inf`.
    pub const F16_RTZ: u32 = 32;
    /// Lower `v_mad_f32`/`v_madak_f32`/`v_madmk_f32`/`v_mac_f32` to DXIL `FMad`
    /// (`FFMA`) and mark `v_mad_legacy_f32`/`v_mac_legacy_f32` additions as
    /// `FMad` fusion candidates once `opt.rs` proves their `legacy_mul` safe.
    /// Keeps exact IEEE `v_rcp_f32`/`v_rcp_iflag_f32` so integer division and
    /// `v_div_scale_f32`+`v_rcp_f32`+`v_div_fixup_f32` sequences never lose
    /// precision or corrupt vertex/hair skinning weights.
    pub const FMAD: u32 = 64;
    /// Opt-in: tag `v_rcp_f32` (never `v_rcp_iflag_f32`, which feeds RDNA2
    /// integer division macros) with `ALLOW_RECIPROCAL` (`arcp`). Verified
    /// spotless on NVIDIA in `a124a`/`a124b` (`VICTORY_FAST_FLOAT=180`).
    pub const RCP_ARCP: u32 = 128;
    /// Clamp `v_sqrt_f32` and `v_sqrt_f16` inputs with `FMax(x, 0.0)`
    /// (single-cycle `FMNMX` on NVIDIA): bit-exact for all non-negative inputs
    /// while preventing `FFMA` (`FMAD`) `-5.96e-8` cancellation dips (e.g.
    /// `1 - x*x - y*y` in BC5 normal-map Z reconstruction) from turning into
    /// `NaN`. (`v_rsq_*` and `v_log_*` are intentionally left unclamped:
    /// clamping negative inputs to `0.0` would produce `±Inf` instead of `NaN`.)
    pub const SAFE_DOMAIN: u32 = 256;
    /// Spotless production default (`188` = `0xbc`): omits `BINOP_SAFE`,
    /// `BINOP_FAST`, and `FMAD` to prevent NVIDIA `FFMA` NaN contractions
    /// (verified via Wave 4 visual bisection: `0x1fc` caused flashing black
    /// NaN spots on character skin via unclamped `v_rsq`/`v_log` inputs).
    pub const DEFAULT_PROD: u32 = LEGACY_SAFE | LEGACY_ALL | MINMAX_MED3 | F16_RTZ | RCP_ARCP;
    pub const ALL: u32 = 511;
}

/// A switch's set of bits; `unset` when it is unset or unreadable. Pure, for
/// testing.
fn parse_set(value: Option<&str>, unset: u32, all: u32) -> u32 {
    let parsed = value
        .map(str::trim)
        .and_then(|v| match v.strip_prefix("0x") {
            Some(hex) => u32::from_str_radix(hex, 16).ok(),
            None => v.parse().ok(),
        });
    parsed.map_or(unset, |n| n & all)
}

/// Every `VICTORY_*` switch the translator's sources name (`build.rs`,
/// comma-separated): for a cache's check that each one that changes a
/// translation is in its key (`victory-gpu`'s shader cache).
pub const SWITCHES: &str = env!("VICTORY_SHADER_SWITCHES");

/// Everything a translation depends on besides the container: the
/// translator's own source (hashed at build time), the value of every
/// `VICTORY_*` translation switch it reads (excluding diagnostic/adapter
/// switches and normalising semantic defaults), the host facts the device hands
/// it (widest wave, view heap limit) and the settings above. The shader cache
/// keys on this instead of on the whole executable, so a rebuild that leaves
/// the translator alone keeps its translations. Call it after the device is made.
pub fn translation_fingerprint() -> Vec<u8> {
    // Diagnostic / host-tool switches that never alter emitted DXIL, plus
    // switches hashed by their resolved semantic values below so unset vs
    // explicit default never causes cache misses.
    const SKIP_RAW: &[&str] = &[
        "VICTORY_ADAPTER",
        "VICTORY_WARP",
        "VICTORY_D3D12_DEBUG",
        "VICTORY_DXIL",
        "VICTORY_WAVE_WHY",
        "VICTORY_FOLD_DUMP",
        "VICTORY_DESC_WHY",
        "VICTORY_SHADER_CENSUS",
        "VICTORY_HW_RT_WHY",
        "VICTORY_SHADER_SOURCE_HASH",
        "VICTORY_SHADER_SWITCHES",
        "VICTORY_EARLY_DEPTH",
        "VICTORY_NAN_SCRUB",
        "VICTORY_HW_RT",
        "VICTORY_FAST_FLOAT",
        "VICTORY_SHADER_LOOP_LIMIT",
        "VICTORY_GROUP_SYNC",
        "VICTORY_SHADER_OPT",
        "VICTORY_HEAP_CBV_RAW",
        "VICTORY_TBUF_BRANCHLESS",
        "VICTORY_MESH_SINGLE_EMIT",
        "VICTORY_SPINE_HANDLE_CACHE",
        "VICTORY_MESH_LINK",
        "VICTORY_QUAD_HELPER",
        "VICTORY_EARLY_DEPTH_RECOVER",
        "VICTORY_MESH_EXACT",
        "VICTORY_INTERP_HIGH_HALF",
        "VICTORY_PROMOTE_BINDINGS",
        "VICTORY_UNIFIED_ABI_PLANNER",
        "VICTORY_BUNDLE_TABLE_SRVS",
        "VICTORY_PROMOTE_SAMPLERS",
        "VICTORY_PROMOTE_TABLE_UAVS",
        "VICTORY_PROMOTE_CBVS",
        "VICTORY_PROMOTE_SRVS",
        "VICTORY_PROMOTE_TABLE_SRVS",
        "VICTORY_ROOT_BUDGET_GUARD",
        "VICTORY_JOINED_TABLES",
        "VICTORY_STAGE_WEIGHTS",
        "VICTORY_BOUNDED_ROOT_BYTES",
        "VICTORY_LIGHTING_GATES",
        "VICTORY_WAVE_FAST_SKIP",
        "VICTORY_LOOP_LIGHTING_GATES",
        "VICTORY_PIXEL_WAVE_SKIP",
        "VICTORY_SINK_REMAT",
        "VICTORY_WAVE_UNIFORM_OPT",
    ];
    let mut out = Vec::new();
    out.extend_from_slice(env!("VICTORY_SHADER_SOURCE_HASH").as_bytes());
    out.push(u8::from(cfg!(feature = "diagnostics")));
    out.push(u8::from(cfg!(debug_assertions)));
    for name in SWITCHES.split(',').filter(|n| !n.is_empty() && !SKIP_RAW.contains(n)) {
        out.extend_from_slice(name.as_bytes());
        out.push(b'=');
        if let Some(value) = std::env::var_os(name) {
            out.extend_from_slice(value.as_encoded_bytes());
        }
        out.push(0);
    }
    out.extend_from_slice(&lower::host_max_wave().to_le_bytes());
    out.extend_from_slice(&lower::host_rdna().to_le_bytes());
    out.push(u8::from(early_depth()));
    out.push(u8::from(nan_scrub()));
    out.push(u8::from(hw_rt()));
    let ff = fast_float();
    if ff != 0 {
        out.extend_from_slice(&ff.to_le_bytes());
    }
    out.extend_from_slice(&shader::view_heap_limit().to_le_bytes());
    out.extend_from_slice(&shader::raw_views().to_le_bytes());
    out.extend_from_slice(&loop_limit().to_le_bytes());
    out.push(group_sync());
    out.extend_from_slice(&shader_opt().to_le_bytes());
    out.push(u8::from(shader::heap_cbv_raw()));
    out.push(u8::from(shader::tbuf_branchless()));
    out.push(u8::from(shader::mesh_single_emit()));
    out.push(u8::from(shader::spine_handle_cache()));
    if quad_helper_on() {
        out.extend_from_slice(b"VICTORY_QUAD_HELPER=1\0");
    }
    out.push(u8::from(lower::host_nvidia()));
    out.push(u8::from(shader::early_depth_recover()));
    out.extend_from_slice(meshexact::mesh_exact_setting().0.name().as_bytes());
    out.push(0);
    out.extend_from_slice(interphigh::interp_high_half_setting().0.name().as_bytes());
    out.push(0);
    out.push(u8::from(lower::global_promote_bindings_enabled()));
    out.push(u8::from(abi::unified()));
    out.push(match abi::bundle_mode() {
        abi::Bundle::Off => 0,
        abi::Bundle::Overflow => 1,
        abi::Bundle::All => 2,
    });
    out.push(u8::from(abi::promote_samplers()));
    out.push(u8::from(abi::promote_table_uavs()));
    out.push(u8::from(lower::root_budget_guard()));
    out.push(u8::from(lower::joined_tables_enabled()));
    out.push(u8::from(lower::stage_weights_enabled()));
    out.extend_from_slice(&lower::bounded_root_bytes().to_le_bytes());
    out.push(lower::cbv_promotion_mode_key());
    out.push(lower::srv_promotion_mode_key());
    out.push(lower::table_srv_promotion_mode_key());
    out.push(u8::from(bitcode::opt::guarded::lighting_gates_enabled()));
    out.push(u8::from(bitcode::opt::guarded::wave_fast_skip_enabled()));
    out.push(u8::from(bitcode::opt::guarded::loop_lighting_gates_enabled()));
    out.push(u8::from(bitcode::opt::guarded::pixel_wave_skip_enabled()));
    out.push(bitcode::opt::sink_remat_setting());
    out.push(u8::from(lower::env_switch_on("VICTORY_WAVE_UNIFORM_OPT")));
    out
}

/// `VICTORY_SHADER_OPT`'s value; every pass when it is unset or
/// unreadable. Pure, for testing.
fn parse_shader_opt(value: Option<&str>) -> u32 {
    let parsed = value
        .map(str::trim)
        .and_then(|v| match v.strip_prefix("0x") {
            Some(hex) => u32::from_str_radix(hex, 16).ok(),
            None => v.parse().ok(),
        });
    parsed.map_or(bitcode::opt::DEFAULT, |n| n & bitcode::opt::ALL)
}

/// `VICTORY_SHADER_LOOP_LIMIT`'s value; the default when it is unset,
/// unreadable or 0. Pure, for testing.
fn parse_loop_limit(value: Option<&str>) -> u32 {
    let parsed = value
        .map(str::trim)
        .and_then(|v| match v.strip_prefix("0x") {
            Some(hex) => u32::from_str_radix(hex, 16).ok(),
            None => v.parse().ok(),
        });
    match parsed {
        Some(n) if n > 0 => n,
        _ => lower::LOOP_LIMIT,
    }
}

/// A translated shader and what the host binds for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostShader {
    pub stage: HwStage,
    /// The DXIL container, hashed as D3D12 expects.
    pub dxil: Vec<u8>,
    /// The user-data dwords the shader reads.
    pub user_data: Vec<UserData>,
    /// Immediate samplers: the four sampler words of `s<n>`.
    pub samplers: Vec<[u32; 4]>,
    /// The same samplers decoded, `s<n>` at position n: the static sampler
    /// descriptions the host's root signature declares.
    pub static_samplers: Vec<StaticSampler>,
    /// Root CBVs the shader reads: root parameter indices, each bound as
    /// `b<index>` in [`ROOT_CBV_SPACE`].
    pub root_cbvs: Vec<u8>,
    /// Root SRVs (raw buffers) the shader reads: `t<index>` in
    /// [`ROOT_CBV_SPACE`].
    pub root_srvs: Vec<u8>,
    /// Root UAVs (raw buffers) the shader reads or writes: `u<index>` in
    /// [`ROOT_CBV_SPACE`].
    pub root_uavs: Vec<u8>,
    /// Heap descriptors that can be selected from root state at bind time.
    pub root_indexed_views: Vec<crate::resource::RootIndexedView>,
    /// Root `RaytracingAccelerationStructure` SRVs bound by hardware-RT
    /// `RayQuery` lifting: `(tlas_root_slot, table_root_slot, table_dword)`.
    /// Each `tlas_root_slot` is in `SLOT_TLAS_BASE..=SLOT_TLAS_MAX` (also
    /// listed in [`HostShader::root_srvs`]) and the host binds the native DXR
    /// TLAS GPU VA corresponding to the console TLAS address stored in the
    /// descriptor table entry `(table_root_slot, table_dword)`. Always empty
    /// unless `VICTORY_HW_RT=1` ([`hw_rt`]).
    pub tlas_srvs: Vec<(u8, u8, u32)>,
    /// Static table-bound constant buffers promoted to native root CBVs
    /// (`b<b_reg>` in [`ROOT_CBV_SPACE`]): `(b_reg, table_root_slot, table_entry_index)`.
    pub promoted_cbvs: Vec<(u8, u8, u32)>,
    /// Static read-only constant-offset table buffer SRVs promoted to native root
    /// SRVs (`t<t_reg>` in [`ROOT_CBV_SPACE`]):
    /// `(t_reg, table_root_slot, table_entry_index, max_bytes)`.
    pub promoted_srvs: Vec<(u8, u8, u32, u32)>,
    /// Static read-only table SRVs (dynamic-offset raw buffers and textures/typed buffers)
    /// promoted to 1-DWORD native root descriptor tables (`t<t_reg>` in
    /// [`PROMOTED_TABLE_SRV_SPACE`]):
    /// `(t_reg, table_root_slot, table_entry_index, dxil_shape)` where `dxil_shape` is
    /// `1,2,4,5,6,7,9,10,11` with bit `0x80` set for unsigned-integer typed views.
    pub promoted_table_srvs: Vec<(u8, u8, u32, u8)>,
    /// How many of [`Self::promoted_table_srvs`], counted from its end, share
    /// one root descriptor table (a *bundle*, `VICTORY_BUNDLE_TABLE_SRVS`).
    pub promoted_bundle: u8,
    /// Sampler tables bound as root descriptor tables (`s<s_reg>..` in
    /// [`PROMOTED_TABLE_SRV_SPACE`], `VICTORY_PROMOTE_SAMPLERS`):
    /// `(first_s_reg, table_root_slot, first_entry, count)`.
    pub promoted_samplers: Vec<(u8, u8, u32, u8)>,
    /// Static table UAVs promoted to a 1-DWORD root descriptor table
    /// (`u<u_reg>` in [`PROMOTED_TABLE_SRV_SPACE`], `VICTORY_PROMOTE_TABLE_UAVS`):
    /// `(u_reg, table_root_slot, table_entry_index, dxil_shape)`.
    pub promoted_table_uavs: Vec<(u8, u8, u32, u8)>,
    /// Number of planned raw table SRVs (`t0..t(base-1)`) ahead of any promoted
    /// raw table UAVs in `USER_PROMOTED_SRV_SHIFTS`.
    pub raw_uav_shift_base: u8,
    /// Reserved for ABI parity (always `false` on VIctory-4090 without `SLOT_TABLES`).
    pub packed_shifts: bool,
}

/// The most DWORDs a D3D12 root signature holds.
pub const ROOT_SIGNATURE_DWORDS: u32 = 64;

/// The most root-signature DWORDs one stage's parameters may take while it
/// carries promoted bindings (`VICTORY_ROOT_BUDGET_GUARD`).
pub fn stage_root_cap(stage: HwStage) -> u32 {
    match stage {
        HwStage::Cs => ROOT_SIGNATURE_DWORDS,
        HwStage::Ps => 36,
        _ => 28,
    }
}

/// The root-signature DWORDs of one stage's parameters as `victory-gpu`
/// declares them (`pipeline/host.rs`).
pub fn root_dwords_of(
    user_dwords: u32,
    root_cbvs: &[u8],
    root_srvs: &[u8],
    root_uavs: &[u8],
    tables: u32,
) -> u32 {
    user_dwords
        + 2 * (root_cbvs.len() + root_srvs.len() + root_uavs.len()) as u32
        + tables
}

/// How many of `n` promoted table SRVs a bundle of `bundle` holds.
pub fn bundle_len(n: usize, bundle: u8) -> usize {
    let b = usize::from(bundle).min(n);
    if b >= 2 { b } else { 0 }
}

/// The root descriptor tables the promoted bindings take, a DWORD each.
pub fn promoted_tables_of(
    table_srvs: usize,
    bundle: u8,
    samplers: usize,
    table_uavs: usize,
) -> u32 {
    let bundled = bundle_len(table_srvs, bundle);
    (table_srvs - bundled + usize::from(bundled != 0) + samplers + usize::from(table_uavs != 0))
        as u32
}

impl HostShader {
    /// Size of the user-data buffer the shader declares, in dwords (a
    /// multiple of 4; 0 when it reads none). Root constants must cover it.
    pub fn user_data_dwords(&self) -> u32 {
        let n = self
            .user_data
            .iter()
            .map(|u| u.index + 1)
            .max()
            .unwrap_or(0);
        n.next_multiple_of(4)
    }

    /// The root-signature DWORDs this stage's parameters take ([`root_dwords_of`]).
    pub fn root_dwords(&self) -> u32 {
        root_dwords_of(
            self.user_data_dwords(),
            &self.root_cbvs,
            &self.root_srvs,
            &self.root_uavs,
            promoted_tables_of(
                self.promoted_table_srvs.len(),
                self.promoted_bundle,
                self.promoted_samplers.len(),
                self.promoted_table_uavs.len(),
            ),
        )
    }

    /// The entries of [`Self::promoted_table_srvs`] that have a root
    /// descriptor table each, and those of the bundle ([`Self::promoted_bundle`]).
    pub fn table_srv_split(&self) -> (&[(u8, u8, u32, u8)], &[(u8, u8, u32, u8)]) {
        let n = self.promoted_table_srvs.len();
        let bundled = bundle_len(n, self.promoted_bundle);
        self.promoted_table_srvs.split_at(n - bundled)
    }

    /// The bundle's range: its first register and its descriptor count.
    pub fn bundle_range(&self) -> Option<(u8, u8)> {
        let (_, bundled) = self.table_srv_split();
        let (first, last) = (bundled.first()?.0, bundled.last()?.0);
        Some((first, last.checked_sub(first)?.checked_add(1)?))
    }

    /// Whether any binding of the stage was promoted out of its tables.
    pub fn has_promotions(&self) -> bool {
        !(self.promoted_cbvs.is_empty()
            && self.promoted_srvs.is_empty()
            && self.promoted_table_srvs.is_empty()
            && self.promoted_samplers.is_empty()
            && self.promoted_table_uavs.is_empty())
    }
}

/// One dword of user data and the root parameter that fills it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UserData {
    /// Dword in the user-data buffer (the console's user-data index).
    pub index: u32,
    /// Root parameter index in the title's root signature.
    pub slot: u8,
    /// `Constants` or `Table` (see the module notes for the value).
    pub root: RootType,
    /// Dword within the parameter.
    pub dword: u32,
}

/// Translates the vertex, pixel, compute or mesh program of a console
/// shader container.
///
/// A program refused because the first half of an interpolation is read as
/// data is translated once more with first halves evaluated as the pair
/// they start (`lower::with_first_half_pairs`), and only such a program:
/// with that on for every program, 8,551 pixel programs of the title that
/// already translated came out changed (an extra evaluation in each), for
/// the sake of 9 that did not translate.
pub fn translate(container: &[u8]) -> Result<HostShader, ShaderError> {
    // (the key its pair meetings note a run-out by, SLOT_PAIR_MISSES; and whether
    // VICTORY_WAVE_PAIR_NOT keeps the program out of the pair form)
    lower::pair::PROGRAM_KEY.set(program_key(container));
    lower::pair::keep_out(container);
    match translate_plain(container) {
        Err(ShaderError::Unsupported { what, .. }) if what == lower::FIRST_HALF => {
            lower::with_first_half_pairs(|| translate_plain(container))
        }
        other => other,
    }
}

mod mesh_link;
pub use mesh_link::{
    link_mesh, link_pixel, mesh_benefits_from_link, mesh_link_enabled, mesh_requires_link,
};
mod water_tile_append;

fn translate_plain(container: &[u8]) -> Result<HostShader, ShaderError> {
    let c = Container::parse(container)?;
    let dxil = c
        .part(FourCC::DXIL)
        .or(c.part(FourCC::ACCC))
        .ok_or(ShaderError::Malformed("no DXIL part"))?;
    let mut native = crate::native_programs(dxil.data)?
        .into_iter()
        .find(|p| {
            matches!(
                p.stage,
                HwStage::Vs | HwStage::Ps | HwStage::Cs | HwStage::Ms
            )
        })
        .ok_or(ShaderError::Unsupported {
            offset: 0,
            what: "a container without a vertex, pixel, compute or mesh program",
        })?;
    if lower::host_max_wave() == 32 && c.digest == water_tile_append::CONTAINER_ID {
        water_tile_append::rewrite(&mut native)?;
    }
    let p = crate::spill::build(&native)?;
    // Structurisation first: tracing per-lane descriptors needs it (its
    // failure is reported after the earlier stages').
    let st = structure::structure(&p);
    let res = resource::track(&p, &native.layout, native.stage, st.as_ref().ok())?;
    let io = io::raise(&p, &native)?;
    let st = st?;
    emit(&c, &native, &p, &st, &io, &res)
}

/// Meet sites the face-relocation compute emitted, or 0 before it is translated.
pub fn defrag_meet_sites() -> u32 {
    lower::meet_sites()
}

/// Shader LDS reads and writes that received their own half-meet.
pub fn defrag_lds_sites() -> (u32, u32) {
    lower::meet_lds_sites()
}

/// Emits a program whose earlier stages already ran ([`emit_once`]). A wave64 compute program
/// that does not translate with the branches that close or leave its loops taken by each host
/// wave together ([`loops_wave`]) is tried once more without them, as before that step: the
/// underwater picture's program (`926c46bab3b86bd6`) translated before it and no longer did, so
/// its dispatch was dropped and diving showed a field of white flares (#539, #570).
pub fn emit(
    c: &Container,
    native: &NativeProgram,
    p: &ir::Program,
    st: &structure::Structured,
    io: &io::Io,
    res: &resource::Resources,
) -> Result<HostShader, ShaderError> {
    let first = emit_with_loop_retry(c, native, p, st, io, res);
    if matches!(&first, Err(ShaderError::Unsupported { what, .. }) if *what == NO_WAVE32_LOWERING)
        && native.stage == HwStage::Cs
        && native.wave64
        && lower::host_max_wave() == 32
        && matches!(native.io, crate::native::StageIo::Cs(cs) if cs.threads.iter().product::<u32>() == 64)
        && known_write_only_kernel(c.digest)
        && std::env::var_os("VICTORY_LDS_WRITE_ONLY_OK").is_none()
        && let Ok(shader) = lds::with_known_write_only_retry(|| emit_with_loop_retry(c, native, p, st, io, res))
    {
        if std::env::var_os("VICTORY_WAVE_WHY").is_some() {
            eprintln!("WAVE64-RETRY known write-only LDS kernel: wave Some(32)");
        }
        return Ok(shader);
    }
    first
}

const NO_WAVE32_LOWERING: &str = "no wave32 lowering for this wave64 program";

/// These captured compute kernels already emitted Wave32 before the strict
/// LDS analysis. Try that write-only policy only after normal lowering fails.
fn known_write_only_kernel(digest: [u8; 16]) -> bool {
    matches!(
        digest,
              [0x2c, 0xf2, 0x1c, 0x78, 0xc9, 0x05, 0xae, 0xb6, 0xee, 0x3a, 0xe5, 0x6d, 0xed, 0x94, 0xa6, 0xf5] // CS_Classification_Water
            | [0x49, 0x98, 0xaa, 0xd0, 0x74, 0x54, 0x01, 0x59, 0x85, 0x96, 0x0a, 0x4e, 0x1f, 0x56, 0x67, 0x85] // CS_ProjDecalReduceClassification_Scalarized
            | [0xc0, 0xf4, 0xa2, 0x3c, 0xaa, 0xa3, 0xe2, 0x34, 0xdc, 0xac, 0x7c, 0x40, 0x4c, 0x57, 0x48, 0x57] // CS_Tree_BatchCull
            | [0xfa, 0xf2, 0xf5, 0x39, 0xe1, 0x4d, 0x98, 0x63, 0x1b, 0x0b, 0xd8, 0x4a, 0x99, 0xbd, 0x3b, 0x83] // CS_VarianceFilterAlpha
            | [0x6a, 0xc0, 0x3a, 0x0d, 0xa9, 0xb6, 0x80, 0x0d, 0xac, 0x87, 0x42, 0x32, 0x9d, 0x4f, 0x84, 0x82] // CS_Tree_BatchCull_ImposterOnly
            | [0xd3, 0x2c, 0xbc, 0xbf, 0xff, 0x6a, 0x0c, 0x04, 0x80, 0xb5, 0x06, 0xd8, 0xf7, 0xd6, 0x58, 0xf9] // CS_CollisionRaytraced
    )
}

fn emit_with_loop_retry(
    c: &Container,
    native: &NativeProgram,
    p: &ir::Program,
    st: &structure::Structured,
    io: &io::Io,
    res: &resource::Resources,
) -> Result<HostShader, ShaderError> {
    let first = emit_once(c, native, p, st, io, res);
    if !matches!(first, Err(ShaderError::Unsupported { .. })) || !loops_wave(native) {
        return first;
    }
    LOOPS_OFF.with(|off| off.set(true));
    let again = emit_once(c, native, p, st, io, res);
    LOOPS_OFF.with(|off| off.set(false));
    match again {
        Ok(shader) => {
            if std::env::var_os("VICTORY_WAVE_WHY").is_some() {
                eprintln!("WAVE-LOOPS left out: the program translates without them");
            }
            Ok(shader)
        }
        Err(_) => first,
    }
}

thread_local! {
    /// [`emit`]'s second try: [`loops_wave`] off.
    static LOOPS_OFF: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// One try of [`emit`].
fn emit_once(
    c: &Container,
    native: &NativeProgram,
    p: &ir::Program,
    st: &structure::Structured,
    io: &io::Io,
    res: &resource::Resources,
) -> Result<HostShader, ShaderError> {
    let strict = emit_strict(c, native, p, st, io, res);
    // A wave64 program left at 64 lanes on a 32-lane host is dropped: try it once more with
    // the LDS write-only shortcut, the rule before #43 ([`lds::with_last_resort`]).
    let refused = |r: &Result<HostShader, ShaderError>| {
        matches!(r, Err(ShaderError::Unsupported { what, .. }) if *what == "no wave32 lowering for this wave64 program")
            && lower::host_max_wave() == 32
    };
    // First the wave-wide form ([`widen`]), which the listed scene kernels already take: tried
    // only for a program that would be dropped, so none that translates changes.
    let strict = if refused(&strict) && wide_fallback_on() && !lower::wide_fallback_skipped() && std::env::var_os("VICTORY_WAVE_WIDE").is_none() {
        let wide = with_wide_fallback(|| emit_strict(c, native, p, st, io, res));
        if wide.is_ok() { wide } else { strict }
    } else {
        strict
    };
    if refused(&strict) && lower::last_resort_wanted() {
        return match lds::with_last_resort(|| emit_strict(c, native, p, st, io, res)) {
            Ok(shader) => Ok(shader),
            Err(_) => strict,
        };
    }
    strict
}

thread_local! {
    /// The wave-wide form as the last resort ([`with_wide_fallback`]).
    static WIDE_FALLBACK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Runs `f` (a translation) with the wave-wide form on, as `VICTORY_WAVE_WIDE=1` has it for
/// every program.
fn with_wide_fallback<T>(f: impl FnOnce() -> T) -> T {
    let before = WIDE_FALLBACK.replace(true);
    let out = f();
    WIDE_FALLBACK.set(before);
    out
}

/// `VICTORY_WAVE_WIDE_FALLBACK=0`: a wave64 compute program no other form lowers on a 32-lane
/// host is dropped. On (the default), it is tried in the wave-wide form, as the listed scene
/// kernels are: 77 of the 79 the title's set had refused translate so (the screen probes and
/// their gather, the shadow and decal classification, the TAA and reflection resolves, the
/// particles; 2026-11-28). Unlike `VICTORY_WAVE_WIDE=1`, the programs that translate without it
/// are left as they are (that switch lost the card on two of those).
fn wide_fallback_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_WAVE_WIDE_FALLBACK").is_none_or(|v| v != "0"))
}

fn emit_strict(
    c: &Container,
    native: &NativeProgram,
    p: &ir::Program,
    st: &structure::Structured,
    io: &io::Io,
    res: &resource::Resources,
) -> Result<HostShader, ShaderError> {
    // (what an earlier program's lowering on this thread left behind)
    lower::take_needs();
    let original = emit_program(c, native, p, st, io, res);
    // A console wave64 compute program on a host of 32-lane waves that
    // still needs 64 lanes, or whose cross-lane code sits where not every
    // lane runs: once more with its early-outs left out
    // ([`ir::without_early_outs`]), which is what usually keeps the whole
    // body from being a block every lane runs.
    let stuck = match &original {
        Ok((_, wave)) => *wave == Some(64),
        Err(ShaderError::Unsupported { what, .. }) => lower::needs_every_lane(what),
        Err(_) => false,
    };
    // (a mask with lanes elsewhere is only helped by the exact forms: not by each half-wave
    // on its own)
    let exact_only = matches!(&original, Err(ShaderError::Unsupported { what, .. }) if *what == lower::MASK_ELSEWHERE);
    if stuck && native.stage == HwStage::Cs && native.wave64 && lower::host_max_wave() == 32 {
        let why = std::env::var_os("VICTORY_WAVE_WHY").is_some();
        if why {
            // (the digest names the program in `scene_kernel` below)
            eprintln!("WAVE64-SHADER digest={:02x?}", c.digest);
        }
        let report = |what: &str, r: &Result<(HostShader, Option<u32>), ShaderError>| {
            if why {
                match r {
                    Ok((_, wave)) => eprintln!("WAVE64-RETRY {what}: wave {wave:?}"),
                    Err(e) => eprintln!("WAVE64-RETRY {what}: {e}"),
                }
            }
        };
        let done = |r: &Result<(HostShader, Option<u32>), ShaderError>| matches!(r, Ok((_, wave)) if *wave != Some(64));
        // Two console lanes per host lane (`crate::fold`), exact wherever the rewrite
        // covers the program (`VICTORY_WAVE_FOLDED=0`: not).
        if crate::fold::enabled() && fold_named(c) {
            let r = folded(c, native, why);
            match r {
                Ok(shader) => {
                    if why {
                        eprintln!("WAVE64-RETRY folded: wave Some(32)");
                    }
                    return Ok(shader);
                }
                Err(e) => {
                    if why {
                        eprintln!("WAVE64-RETRY folded: {e}");
                    }
                }
            }
        }
        // Each host wave as a wave of its own (`lower::with_local_waves`),
        // for programs still stopped where not every lane runs.
        let local_on = std::env::var_os("VICTORY_WAVE_LOCAL").is_none_or(|v| v != "0");
        // Where the wave operations are the allocation idiom
        // ([`lower::wave_local`]) that is exact. Other programs are taken
        // the same way last of all, each half-wave giving its own results
        // (approximate: a tile-wide result becomes two half-tile ones);
        // `VICTORY_WAVE_LOCAL=idiom` refuses those instead.
        let strict = std::env::var_os("VICTORY_WAVE_LOCAL").is_some_and(|v| v == "idiom");
        let idiom = |p: &ir::Program, st: &structure::Structured| match lower::wave_local(p, st) {
            Ok(()) => true,
            Err((offset, what)) => {
                if why {
                    eprintln!("WAVE64-RETRY local waves: not the allocation idiom at {offset:#x}: {what}");
                }
                false
            }
        };
        // The program in two other forms: without its early-outs, and
        // without any branch that only skips code no lane is left for.
        let form = |label: &str, p: Option<ir::Program>| {
            let Some(p) = p else {
                if why {
                    eprintln!("WAVE64-FORM {label}: ir returned None");
                }
                return None;
            };
            let st = match structure::structure(&p) {
                Ok(st) => st,
                Err(e) => {
                    if why {
                        eprintln!("WAVE64-FORM {label}: structure failed: {e}");
                    }
                    return None;
                }
            };
            let io = match io::raise(&p, native) {
                Ok(io) => io,
                Err(e) => {
                    if why {
                        eprintln!("WAVE64-FORM {label}: io::raise failed: {e}");
                    }
                    return None;
                }
            };
            let res = match resource::track(&p, &native.layout, native.stage, Some(&st)) {
                Ok(res) => res,
                Err(e) => {
                    if why {
                        eprintln!("WAVE64-FORM {label}: resource::track failed: {e}");
                    }
                    return None;
                }
            };
            Some((p, st, io, res))
        };
        let forms = [
            ("without early-outs", form("without early-outs", ir::without_early_outs(p))),
            ("without skips", form("without skips", ir::without_skips(p, false))),
        ];
        for (name, f) in &forms {
            if let Some((p, st, io, res)) = f {
                let again = emit_program(c, native, p, st, io, res);
                report(name, &again);
                if done(&again) {
                    return again.map(|(shader, _)| shader);
                }
            }
        }
        // Off unless asked for (`VICTORY_WAVE_WIDE=1`), for a console wave run as two host
        // waves: this form puts group barriers inside branches and loops, and runs 121-124
        // lost the card in a submission of two programs that had just moved to it
        // (`ptfx_CS_lightAtlas_Sprite` and `_Trail`). The 32-lane programs' form below, which
        // has no barrier, stays on.
        let wide_option = std::env::var_os("VICTORY_WAVE_WIDE");
        // Both archived kernels use one logical wave per group and have
        // validated wave32 PSOs on RTX. Explicit policy wins.
        // The volumetric light's two tiled programs (`CS_TransmissionVolumetrics_Tiled`
        // and `_Tiled_LocalLights`, the game, build 1.0.2.1) are of that shape too: groups of 64,
        // an LDS read and write in one lane-branch region, so no other form translates
        // them on 32-lane hosts and their dispatches were dropped (no volumetric light
        // or fog on NVIDIA). Widened, they translate (4 and 7 branches taken wave-wide).
        // The underwater one (`CS_TransmissionVolumetricsSubmerged`) likewise (29 branches).
        // The triangle clip's heap defragmentation (`vfx_triangleClip:CS_DefragHeap_
        // ComputeRelocations`, groups of 128) holds two console waves, which walk the heap
        // each its own way: their host waves meet per console wave ([`widen`]). (Its
        // `CS_CollectTriangles_Meshlets`, groups of 1024, does not fit that way: its own LDS
        // is the host group's whole 32 KiB.)
        let threads = match &native.io {
            crate::native::StageIo::Cs(cs) => cs.threads.iter().product::<u32>(),
            _ => 0,
        };
        let scene_kernel = wide_by_default(&c.digest, threads);
        // The preferred build validates this one additional 64-thread water
        // lighting program with its wave-wide route. Keep it isolated for a
        // matched trial on this renderer, where the lowering has diverged.
        let water_portals = std::env::var_os("VICTORY_WATER_VOLUME_PORTALS").is_some_and(|v| v == "1")
            && c.digest == [0x4f, 0xa5, 0x83, 0x20, 0xd7, 0x61, 0xbf, 0x55, 0x81, 0x20, 0xf9, 0x2c, 0x19, 0xd3, 0x84, 0xaa]
            && threads == 64;
        let wide_on = WIDE_FALLBACK.get() || wide_option.as_ref().map_or(scene_kernel || water_portals, |v| v == "1");
        // CS_DefragHeap_ComputeRelocations: a group of two console waves. Its
        // divergent LDS is read and written in one region, so it only lowers
        // once that region is taken by both halves of a wave. The other wave
        // of the group does not wait (`with_half_meets`). Not the global switch.
        // `VICTORY_DEFRAG=0` leaves this compute untranslated, so its dispatches
        // are dropped and a run can be compared with one where it executes.
        let defrag_off = std::env::var_os("VICTORY_DEFRAG").is_some_and(|v| v == "0");
        let defrag = !defrag_off
            && c.digest
                == [
                    0x50, 0xcf, 0x28, 0x32, 0x8b, 0x58, 0x05, 0x3d, 0xa8, 0x9a, 0x8d, 0xa0, 0x1a,
                    0xa1, 0x23, 0xc6,
                ];
        // A single guest wave can iterate an active-lane loop until both host
        // halves have finished. The precise latch and convergence conditions
        // for the driver compute route are checked by widen().
        let driver_loop = wide_option.is_none()
            && c.part(FourCC::DXIL).is_none()
            && c.part(FourCC::ACCC).is_some()
            && matches!(&original, Err(ShaderError::Unsupported { what, .. })
                if *what == lower::DIVERGENT_MASK_EXCHANGE);
        // Single-wave64 compute groups (`threads == 64`): widening forward
        // branches that are outside any divergent (per-lane) loop never puts a
        // barrier inside a divergent loop and keeps both 32-lane halves in
        // lockstep. This prevents critical 64-lane shaders such as
        // `CS_GenerateShaderBinOffsets` and `CS_IrradianceCache_IntegrateIrradianceSH`
        // from falling back to `local waves (APPROXIMATE, any mask)`, which
        // breaks cross-half prefix sums, LDS reductions, and lane-63 broadcasts.
        // `VICTORY_SAFE_SINGLE_WAVE=0` leaves these to the forms before #1006 (a test while
        // foliage flickered in the combined build only, 2026-11-28).
        let safe_single_wave = wide_option.is_none()
            && std::env::var_os("VICTORY_SAFE_SINGLE_WAVE").is_none_or(|v| v != "0")
            && !wide_on
            && !driver_loop
            && matches!(native.io, crate::native::StageIo::Cs(cs) if cs.threads.iter().product::<u32>() == 64);
        // Large zero-LDS compute shaders (`vgprs >= 64`, `code >= 16 KiB`, whole console
        // wave groups): folding doubles VGPRs (often 146..202+) and bloats DXIL/textures
        // ~8x. Because they have no shader LDS accesses, trying exact `deep` / `widen`
        // under `WidenMode::SafeSingleWave` (with `pair_meetings` for multi-wave groups)
        // before falling back to `folded (after wave-wide)` is mathematically deadlock-free
        // and avoids LDS ordering risks completely.
        let zero_lds_safe_wide = wide_option.is_none()
            && std::env::var_os("VICTORY_SAFE_SINGLE_WAVE").is_none_or(|v| v != "0")
            && !wide_on
            && !driver_loop
            && !defrag
            && native.vgprs >= ZERO_LDS_DEFER_FOLD_MIN_VGPRS
            && native.code.len() >= ZERO_LDS_DEFER_FOLD_MIN_CODE_BYTES
            && matches!(native.io, crate::native::StageIo::Cs(cs) if {
                let t = cs.threads.iter().product::<u32>();
                t >= 64 && t % 64 == 0 && (t == 64 || lower::pair::pair_allowed())
            })
            && !cs_uses_lds(native, p);
        // exact first: each host wave on its own where that is exact (the idiom, every
        // form; no barriers), then the other exact forms; then approximate
        for exact in [true, false] {
            if !exact {
                // Before the forms that cost group barriers (deep skips, wave-wide branches)
                // and the approximate ones, the program folded: foliage flickered from an
                // empty shader cache with folding off and those forms taken (v2026.11.29.02).
                // `VICTORY_WAVE_FOLDED=0` leaves this out.
                // However, folding doubles console VGPRs (`2 * vgprs + 2`): when a compute
                // shader already uses >112 console VGPRs (e.g. 129 VGPRs -> 260 folded VGPRs,
                // exceeding NVIDIA's 255-VGPR physical ceiling), folding triggers massive
                // local-memory register spilling (up to ~49 ms/frame on RTX 4090 D, verified
                // in run a67a: gpu_busy 44.58 -> 21.33 ms, FPS 20.70 -> 27.59). Defer
                // folding those high-VGPR shaders until after exact `deep` / `widen` forms
                // (still folding them before any approximate form if exact widening fails).
                let defer_fold = native.vgprs > FOLD_BEFORE_WIDE_MAX_VGPRS || zero_lds_safe_wide;
                if !defer_fold && !crate::fold::enabled() && crate::fold::last_resort() && fold_named(c) {
                    let r = folded(c, native, why);
                    if why {
                        match &r {
                            Ok(_) => eprintln!("WAVE64-RETRY folded (before wave-wide): wave Some(32)"),
                            Err(e) => eprintln!("WAVE64-RETRY folded (before wave-wide): {e}"),
                        }
                    }
                    if let Ok(shader) = r {
                        return Ok(shader);
                    }
                }
                // Before anything approximate, the exact forms that cost group barriers.
                // Every skip left out that the code after it cannot see
                // ([`ir::without_skips`], `deep`): most of the body is then code every
                // lane runs, where the two host waves can exchange.
                // (`VICTORY_WAVE_DEEP_SKIPS=0` and `VICTORY_WAVE_WIDE=0` turn the two off.)
                let deep_on = std::env::var_os("VICTORY_WAVE_DEEP_SKIPS").is_none_or(|v| v != "0");
                let deep = if deep_on { form("without skips, scalars followed", ir::without_skips(p, true)) } else { None };
                if let Some((p, st, io, res)) = &deep {
                    let again = emit_program(c, native, p, st, io, res);
                    report("without skips, scalars followed", &again);
                    if done(&again) {
                        return again.map(|(shader, _)| shader);
                    }
                }
                // Still stopped where not every lane runs: the per-lane branches around
                // those places taken as the console takes them, by the whole wave at once
                // ([`widen`]), at two group barriers per such branch.
                if wide_on || driver_loop || defrag || safe_single_wave || zero_lds_safe_wide {
                    let bases = [
                        deep.as_ref().map(|f| &f.0),
                        forms[1].1.as_ref().map(|f| &f.0),
                        forms[0].1.as_ref().map(|f| &f.0),
                        Some(p),
                    ];
                    if let Some(base) = bases.into_iter().flatten().next() {
                        let mode = if wide_on || defrag {
                            WidenMode::All
                        } else if driver_loop {
                            WidenMode::DriverLoop
                        } else {
                            WidenMode::SafeSingleWave
                        };
                        let groups = wide_on || zero_lds_safe_wide;
                        let again = if defrag {
                            lower::with_half_meets(|| widen(c, native, base, why, mode, groups))
                        } else if zero_lds_safe_wide
                            && matches!(native.io, crate::native::StageIo::Cs(cs) if cs.threads.iter().product::<u32>() > 64)
                            && std::env::var_os("VICTORY_ZERO_LDS_HALF_MEETS").is_none_or(|v| v != "0")
                        {
                            // Multi-wave zero-LDS shaders widened only over forward
                            // `s_cbranch_execz` branches: prefer `with_half_meets` so
                            // group-uniform blocks emit 1-cycle hardware group barriers
                            // with `batch_exchange_barriers` / `prune_exchange_barriers`
                            // and only the widened branches use lightweight per-wave
                            // meets, falling back to `pair_meetings` if refused.
                            let half = lower::with_half_meets(|| widen(c, native, base, why, mode, false));
                            if done(&half) {
                                half
                            } else {
                                widen(c, native, base, why, mode, groups)
                            }
                        } else {
                            widen(c, native, base, why, mode, groups)
                        };
                        report("wave-wide branches", &again);
                        if done(&again) {
                            let widened_barriers = LAST_GROUP_BARRIERS.get();
                            // Selective fold for barrier-crushed `zero_lds_safe_wide`
                            // shaders (e.g. 72 console VGPRs, 89 barriers -> folded:
                            // 146 VGPRs, 2 barriers): when folding stays safely below
                            // NVIDIA's 255-VGPR physical ceiling (`vgprs <= 80`) and
                            // `widen` emitted >= 16 group barriers, prefer `folded`
                            // (`VICTORY_FOLD_HEAVY_BARRIERS=0` disables).
                            if zero_lds_safe_wide
                                && native.vgprs <= 80
                                && !crate::fold::enabled()
                                && crate::fold::last_resort()
                                && fold_named(c)
                                && std::env::var_os("VICTORY_FOLD_HEAVY_BARRIERS").is_none_or(|v| v != "0")
                                && widened_barriers >= 16
                            {
                                let r = folded(c, native, why);
                                if why {
                                    match &r {
                                        Ok(_) => eprintln!(
                                            "WAVE64-RETRY folded (heavy-barrier override: widened bar={} -> folded bar={}, vgprs={}): wave Some(32)",
                                            widened_barriers, LAST_GROUP_BARRIERS.get(), native.vgprs
                                        ),
                                        Err(e) => eprintln!("WAVE64-RETRY folded (heavy-barrier override): {e}"),
                                    }
                                }
                                if let Ok(shader) = r {
                                    return Ok(shader);
                                }
                            }
                            return again.map(|(shader, _)| shader);
                        }
                    }
                }
                // Deferred shaders (high-VGPR or large zero-LDS) that could not be lowered
                // by exact `deep` or `widen` still fold here before approximate local waves.
                if defer_fold && !crate::fold::enabled() && crate::fold::last_resort() && fold_named(c) {
                    let r = folded(c, native, why);
                    if why {
                        match &r {
                            Ok(_) => eprintln!("WAVE64-RETRY folded (after wave-wide): wave Some(32)"),
                            Err(e) => eprintln!("WAVE64-RETRY folded (after wave-wide): {e}"),
                        }
                    }
                    if let Ok(shader) = r {
                        return Ok(shader);
                    }
                }
                if strict {
                    break;
                }
            }
            if !local_on || exact_only {
                continue;
            }
            for (name, f) in &forms {
                if let Some((p, st, io, res)) = f
                    && idiom(p, st) == exact
                {
                    let local = lower::with_local_waves(|| emit_program(c, native, p, st, io, res));
                    report(&format!("local waves ({}), {name}", if exact { "idiom" } else { "APPROXIMATE" }), &local);
                    if done(&local) {
                        return local.map(|(shader, _)| shader);
                    }
                }
            }
            if idiom(p, st) == exact {
                let local = lower::with_local_waves(|| emit_program(c, native, p, st, io, res));
                report(if exact { "local waves (idiom)" } else { "local waves (APPROXIMATE)" }, &local);
                if done(&local) {
                    return local.map(|(shader, _)| shader);
                }
            }
        }
        if local_on && !exact_only {
            // Last: every mask and lane read per host wave.
            if !strict {
                for (name, f) in &forms {
                    if let Some((p, st, io, res)) = f {
                        let local = lower::with_local_waves_any(|| emit_program(c, native, p, st, io, res));
                        report(&format!("local waves (APPROXIMATE, any mask), {name}"), &local);
                        if done(&local) {
                            return local.map(|(shader, _)| shader);
                        }
                    }
                }
                let local = lower::with_local_waves_any(|| emit_program(c, native, p, st, io, res));
                report("local waves (APPROXIMATE, any mask)", &local);
                if done(&local) {
                    return local.map(|(shader, _)| shader);
                }
            }
        }
        // Last of all, for a program of several console waves to a group that no other form
        // takes: the wave-wide branches with the two host waves of each console wave meeting on
        // their own ([`lower::pair`]), which is what lets the group's other console waves take
        // those branches another way. Only here (the digests above and `VICTORY_WAVE_WIDE=1`
        // keep their place): every form that translated before comes out as it did, and a
        // program reaches this one only when none does. `VICTORY_WAVE_PAIR=0` leaves it out,
        // and so does `VICTORY_WAVE_WIDE=0`, which turns the wave-wide forms off.
        let several = matches!(native.io, crate::native::StageIo::Cs(cs)
            if cs.threads.iter().product::<u32>() > 64 && cs.threads.iter().product::<u32>() % 64 == 0);
        let wide_off = wide_option.as_ref().is_some_and(|v| v == "0");
        if several && !wide_on && !wide_off && lower::pair::pair_allowed() {
            let deep_on = std::env::var_os("VICTORY_WAVE_DEEP_SKIPS").is_none_or(|v| v != "0");
            let deep = if deep_on { form("without skips, scalars followed", ir::without_skips(p, true)) } else { None };
            let bases = [
                deep.as_ref().map(|f| &f.0),
                forms[1].1.as_ref().map(|f| &f.0),
                forms[0].1.as_ref().map(|f| &f.0),
                Some(p),
            ];
            if let Some(base) = bases.into_iter().flatten().next() {
                let again = widen(c, native, base, why, WidenMode::All, true);
                report("wave-wide branches, halves meeting on their own", &again);
                if done(&again) {
                    return again.map(|(shader, _)| shader);
                }
            }
        }
        // Folding is off by default for what it costs in card time, but a program no
        // other form takes was left untranslated and its dispatches dropped (three
        // compute programs in v2026.11.29.02, and foliage flickered from an empty
        // shader cache). Those few are folded after all; `VICTORY_WAVE_FOLDED=0`
        // leaves them out.
        if !crate::fold::enabled() && crate::fold::last_resort() && fold_named(c) {
            let r = folded(c, native, why);
            if why {
                match &r {
                    Ok(_) => eprintln!("WAVE64-RETRY folded (last resort): wave Some(32)"),
                    Err(e) => eprintln!("WAVE64-RETRY folded (last resort): {e}"),
                }
            }
            if let Ok(shader) = r {
                return Ok(shader);
            }
        }
    }
    // SCC of a mask operation joined with a scalar test behind a per-lane skip (the 32-lane
    // trace programs): right once the wave takes that skip together ([`widen`]; the
    // lowering has named the skipped blocks).
    let original = match original {
        Err(ShaderError::Unsupported { what, .. })
            if native.stage == HwStage::Cs
                && what == lower::LANE_MASK
                && std::env::var_os("VICTORY_WAVE_WIDE").is_none_or(|v| v != "0") =>
        {
            let again = widen(c, native, p, std::env::var_os("VICTORY_WAVE_WHY").is_some(), WidenMode::All, false);
            match again {
                Ok(_) => again,
                Err(_) => emit_program(c, native, p, st, io, res),
            }
        }
        other => other,
    };
    let supported = |(shader, wave): (HostShader, Option<u32>)| {
        if too_wide(wave) {
            Err(ShaderError::Unsupported {
                offset: 0,
                what: NO_WAVE32_LOWERING,
            })
        } else {
            Ok(shader)
        }
    };
    let original = original.and_then(supported);
    // Retry unsupported programs only. Threading can separate an unknown
    // register value from its apparent use on a mutually exclusive path.
    if !matches!(original, Err(ShaderError::Unsupported { .. })) {
        return original;
    }
    let edges = threading::constant_edges(p, st);
    if edges.is_empty() {
        return original;
    }
    let p = ir::thread_edges(p, &edges)?;
    let st = structure::structure(&p)?;
    let io = io::raise(&p, native)?;
    let res = resource::track(&p, &native.layout, native.stage, Some(&st))?;
    emit_program(c, native, &p, &st, &io, &res).and_then(supported)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WidenMode {
    /// Any branch (explicit `VICTORY_WAVE_WIDE=1`, `scene_kernel`, or 32-lane `LANE_MASK`).
    All,
    /// Single-wave64 group: only widen forward branches, and only when every
    /// natural loop enclosing a block in `needs` or `more` has strictly
    /// uniform back-edges and exits (so both 32-lane halves execute the exact
    /// same iterations and can never deadlock at a group barrier).
    SafeSingleWave,
    /// Driver compute route: only a single active-lane loop latch.
    DriverLoop,
}

/// Console VGPR ceiling above which `folded (before wave-wide)` defers to exact
/// `deep` / `widen` forms. At `> 112` console VGPRs, folding allocates
/// `2 * vgprs + 2 >= 228` VGPRs, hitting or exceeding NVIDIA's 255-VGPR
/// physical limit and spilling to local memory inside compute loops (run a67a:
/// `gpu_busy 44.58 -> 21.33 ms`, `+33.3%` FPS).
const FOLD_BEFORE_WIDE_MAX_VGPRS: u16 = 112;

/// Minimum console VGPR count and code size for zero-LDS compute shaders to try
/// exact `deep` / `SafeSingleWave` widening (including multi-wave `pair_meetings`)
/// before falling back to `folded (after wave-wide)`.
const ZERO_LDS_DEFER_FOLD_MIN_VGPRS: u16 = 64;
const ZERO_LDS_DEFER_FOLD_MIN_CODE_BYTES: usize = 16_384;

/// Whether a compute shader uses group-shared memory (excluding wave-only
/// swizzle/permute operations that never touch LDS).
fn cs_uses_lds(native: &NativeProgram, p: &ir::Program) -> bool {
    let crate::native::StageIo::Cs(cs) = native.io else {
        return false;
    };
    cs.lds_bytes() > 0
        || p.blocks.iter().flat_map(|b| &b.insts).any(|i| {
            matches!(i.fields, crate::gfx10::Fields::Ds { .. })
                && !(i.name().starts_with("ds_swizzle") || i.name().contains("permute"))
        })
}

/// Checks whether widening `more` for exchanges in `needs` is deadlock-free for
/// a single-wave64 group (`threads == 64`):
/// 1. Every branch in `more` is strictly forward in RPO (never widens a loop latch).
/// 2. Every natural loop (defined by a back-edge `latch -> header` with
///    `rpo[header] <= rpo[latch]`) that contains any block in `needs`, `wide`, or
///    `more` is reducible and every exit or back-edge is either strictly uniform
///    (`Atom::Uniform` only, no `wave_any`, no `End`/`Indirect`) or itself a
///    forward widened branch in `wide` / `more` (which exchanges ballots across
///    both 32-lane halves so both halves exit or stay in lockstep; `lower::wave_wide`
///    separately requires `all_lanes(u)` before lowering succeeds).
fn safe_single_wave_widen(
    p: &ir::Program,
    st: &structure::Structured,
    rpo: &[usize],
    needs: &[usize],
    wide: &std::collections::HashSet<usize>,
    more: &[usize],
    why: bool,
) -> bool {
    let n = p.blocks.len();
    // 1. Reject any widened branch that is a back-edge.
    for &b in more {
        if matches!(
            p.blocks[b].exit,
            ir::Exit::Branch { taken, not_taken } if rpo[taken] <= rpo[b] || rpo[not_taken] <= rpo[b]
        ) {
            if why {
                eprintln!("WAVE64-WIDE stopped: back-edge branch B{b} in safe single-wave mode");
            }
            return false;
        }
    }

    // Build adjacency + reverse adjacency + collect back-edges.
    let mut succ = vec![Vec::new(); n];
    let mut pred = vec![Vec::new(); n];
    let mut back_edges = Vec::new();
    for (b, blk) in p.blocks.iter().enumerate() {
        if rpo[b] == usize::MAX {
            continue;
        }
        match blk.exit {
            ir::Exit::Jump(t) => {
                succ[b].push(t);
                pred[t].push(b);
                if rpo[t] <= rpo[b] {
                    back_edges.push((b, t));
                }
            }
            ir::Exit::Branch { taken, not_taken } => {
                succ[b].push(taken);
                succ[b].push(not_taken);
                pred[taken].push(b);
                pred[not_taken].push(b);
                if rpo[taken] <= rpo[b] {
                    back_edges.push((b, taken));
                }
                if rpo[not_taken] <= rpo[b] {
                    back_edges.push((b, not_taken));
                }
            }
            ir::Exit::End | ir::Exit::Indirect => {}
        }
    }

    if back_edges.is_empty() {
        return true;
    }

    let is_strictly_uniform = |u: usize| -> bool {
        match st.exits[u] {
            structure::LaneExit::Jump(_) => true,
            structure::LaneExit::Branch { when, .. } => {
                st.wave_any[u].is_none()
                    && st
                        .bools
                        .support(when)
                        .iter()
                        .all(|a| matches!(a, structure::Atom::Uniform(_)))
            }
            structure::LaneExit::End | structure::LaneExit::Indirect => false,
        }
    };

    // 2. For every back-edge `latch -> header`, compute its natural loop body.
    //    If it contains any block of `needs` or `more`, require reducibility
    //    and strictly uniform back-edges / exits.
    let mut in_loop = vec![false; n];
    let mut stack = Vec::new();
    for &(latch, header) in &back_edges {
        in_loop.fill(false);
        in_loop[header] = true;
        stack.clear();
        if !in_loop[latch] {
            in_loop[latch] = true;
            stack.push(latch);
        }
        while let Some(v) = stack.pop() {
            for &pr in &pred[v] {
                if !in_loop[pr] {
                    in_loop[pr] = true;
                    stack.push(pr);
                }
            }
        }
        let touches = needs.iter().chain(wide.iter()).chain(more.iter()).any(|&b| in_loop[b]);
        if !touches {
            continue;
        }
        // Check every block in this natural loop.
        for u in 0..n {
            if !in_loop[u] {
                continue;
            }
            // No irreducible entry from outside the loop into a non-header block.
            if u != header && pred[u].iter().any(|&pr| !in_loop[pr]) {
                if why {
                    eprintln!("WAVE64-WIDE stopped: irreducible loop H=B{header} entry at B{u}");
                }
                return false;
            }
            // No early program end / indirect exit inside the loop.
            if matches!(st.exits[u], structure::LaneExit::End | structure::LaneExit::Indirect) {
                if why {
                    eprintln!("WAVE64-WIDE stopped: end/indirect inside loop H=B{header} at B{u}");
                }
                return false;
            }
            // Any block exiting the loop or taking a back-edge must be strictly
            // uniform or itself a forward wave-wide branch (`wide` / `more`, which
            // Step 1 already guarantees contains no back-edges).
            let exits_or_back = succ[u].iter().any(|&t| !in_loop[t] || rpo[t] <= rpo[u]);
            if exits_or_back && !(is_strictly_uniform(u) || wide.contains(&u) || more.contains(&u)) {
                if why {
                    let nm = p.blocks[u].insts.last().map_or("?", |i| i.name());
                    eprintln!(
                        "WAVE64-WIDE stopped: non-uniform loop control at B{u}({nm}) in loop H=B{header}..B{latch}"
                    );
                }
                return false;
            }
        }
    }
    true
}

/// Whether a console wave64 compute program with container digest `digest` and `threads`
/// threads to a group has its per-lane branches taken wave-wide ([`widen`]) when no other form
/// translates it, with `VICTORY_WAVE_WIDE` unset. Off for every other program: that form puts
/// group barriers inside branches and loops (see [`emit_once`]).
fn wide_by_default(digest: &[u8; 16], threads: u32) -> bool {
    const GROUPS_OF_64: [[u8; 16]; 17] = [
        [0x58, 0x1d, 0xab, 0x2c, 0xd8, 0xbc, 0xf2, 0x2e, 0x5c, 0x96, 0x4b, 0x98, 0xe9, 0x03, 0x48, 0xd1],
        [0x24, 0x31, 0xbb, 0xe7, 0xdc, 0x15, 0x4a, 0xd7, 0x59, 0xd2, 0x0b, 0xc9, 0x54, 0x82, 0x9c, 0x1c],
        [0x24, 0x12, 0x6c, 0x14, 0xdc, 0x76, 0x19, 0xb0, 0x82, 0xef, 0x57, 0x12, 0x96, 0x03, 0x88, 0x90],
        [0x70, 0x99, 0xa5, 0x7f, 0xde, 0xd1, 0x42, 0x61, 0x3b, 0x44, 0xf4, 0x10, 0x46, 0x3d, 0x6b, 0xe6],
        [0xf1, 0xf1, 0x61, 0xe4, 0x7e, 0xef, 0xa3, 0x64, 0x69, 0x18, 0x39, 0xfd, 0x72, 0x06, 0xcc, 0xf6],
        // Four more programs of that shape, refused on RTX runs of 1.0.2.1
        // ("no wave32 lowering", pipeline hashes 5e3dd99e0f067aee,
        // ae0deeafe219c15c, a10179ab7eda0dc3, 57f1b81de55c2842): groups of 64,
        // an LDS read and write in one lane-branch region; widened they
        // translate (4, 5, 15 and 15 branches taken wave-wide).
        [0xb3, 0x0a, 0x8c, 0x4e, 0xe5, 0x8b, 0x40, 0x88, 0x85, 0x61, 0xd5, 0x2b, 0x15, 0xa8, 0x0a, 0xe2],
        [0x27, 0x7f, 0x65, 0x9e, 0x06, 0xf0, 0x2b, 0xa2, 0x68, 0x5a, 0xff, 0x1d, 0x0d, 0xf0, 0x3f, 0x5e],
        [0x4f, 0xa5, 0x83, 0x20, 0xd7, 0x61, 0xbf, 0x55, 0x81, 0x20, 0xf9, 0x2c, 0x19, 0xd3, 0x84, 0xaa],
        [0xe4, 0x91, 0x94, 0x2b, 0xdc, 0xb5, 0x01, 0x47, 0x3a, 0x9a, 0x4a, 0x00, 0xa0, 0xbd, 0x59, 0x33],
        // CS_CollisionRaytraced
        [0xd3, 0x2c, 0xbc, 0xbf, 0xff, 0x6a, 0x0c, 0x04, 0x80, 0xb5, 0x06, 0xd8, 0xf7, 0xd6, 0x58, 0xf9],
        // The trees' instance culling (`InstanceCulling:CS_Tree_BatchCull`, its
        // `_ImposterOnly`, `_ValidateInst` and `_ValidateInstInv`; pipeline hashes
        // 55679a0547649d0b, 89d08e561897d4e5, 7c9a6a83826cdfac, 21f7ad7863620328),
        // of the same shape. Refused, their dispatches were dropped in nearly every
        // ten seconds of world (9, 1, and ~0 a frame; an RTX 5070 Ti, 2026-11-28)
        // and trees and bushes showed only up close, and went again farther
        // off. Widened they translate, validate and make RTX pipelines (7 and 8
        // loop branches taken by each host wave together).
        [0xc0, 0xf4, 0xa2, 0x3c, 0xaa, 0xa3, 0xe2, 0x34, 0xdc, 0xac, 0x7c, 0x40, 0x4c, 0x57, 0x48, 0x57],
        [0x6a, 0xc0, 0x3a, 0x0d, 0xa9, 0xb6, 0x80, 0x0d, 0xac, 0x87, 0x42, 0x32, 0x9d, 0x4f, 0x84, 0x82],
        [0xcc, 0x6a, 0x32, 0x5b, 0xc3, 0x17, 0xec, 0x87, 0x16, 0xde, 0xe7, 0x3f, 0x03, 0xd0, 0x2d, 0xf8],
        [0xa2, 0xa8, 0x3b, 0x0c, 0x51, 0x01, 0xd1, 0xfe, 0x9e, 0xd2, 0x14, 0xd3, 0x3f, 0xb6, 0x76, 0xff],
        // `CS_IrradianceCache_IntegrateIrradianceSH_cb05754f` (`#0a5d4f9047b3dce4`,
        // groups of 64) performs a 5-stage LDS tree reduction across all 64 lanes
        // followed by a bounded (<= 6 iterations) SH ringing-suppression loop
        // (`002b68..002c98`) where `exec == -1` and every lane evaluates the exact
        // same wave64-reduced scalar minimum and loop counter `v45`. Without
        // wave-wide lowering it falls back to `local waves (APPROXIMATE, any mask)`,
        // dropping the cross-half LDS barrier and masking `v_readlane(..., 32)` to
        // lane 0, corrupting the 3D IrradianceCache SH buffer.
        [0xeb, 0x1c, 0x06, 0x2c, 0xf6, 0xb4, 0x91, 0xb7, 0xf4, 0xaf, 0xa6, 0x5b, 0xd8, 0x1f, 0x0e, 0x48],
        // Two of the ray-tracing structure builder's 53 programs (pipeline hashes
        // 28918b7150a7aad5 and caa78b8ca62bc3d6; local run 2026-11-28, 32ecacfa): groups of
        // 64, per-lane loops writing LDS that other lanes read, inside per-lane skips
        // (`s_cbranch_execz`). Refused on 32-lane hosts, so the builder stayed off; widened
        // they translate for waves of 32 (3 branches taken wave-wide each). One console wave
        // is the whole group, so the group barriers meet exactly its two host waves.
        [0xba, 0x30, 0x55, 0x38, 0xe2, 0x8d, 0x41, 0x4c, 0xaf, 0x39, 0xa5, 0x1a, 0x4b, 0xc2, 0xf3, 0x08],
        [0xd6, 0x35, 0x3b, 0xf6, 0xdf, 0x15, 0xff, 0x8e, 0xc4, 0xaa, 0xae, 0xc1, 0x0d, 0xbf, 0x39, 0x74],
    ];
    const GROUPS_OF_128: [[u8; 16]; 1] =
        [[0x50, 0xcf, 0x28, 0x32, 0x8b, 0x58, 0x05, 0x3d, 0xa8, 0x9a, 0x8d, 0xa0, 0x1a, 0xa1, 0x23, 0xc6]];
    // The builder's third (pipeline hash e63d22c4def9ba6a): eight console waves to a group,
    // eight rounds of a 4-bit ballot that the first lane of each console wave counts
    // (`s_bcnt1`) inside a skip; 8 branches taken wave-wide, its host waves meeting per console
    // wave, the ballots exchanged with the whole group where every thread of it is
    // (`lower::once_per_thread`).
    const GROUPS_OF_512: [[u8; 16]; 1] =
        [[0xcf, 0xde, 0x86, 0x1e, 0x43, 0xde, 0x13, 0x88, 0xac, 0x25, 0xea, 0x24, 0xdf, 0xce, 0xdc, 0xd8]];
    match threads {
        64 => GROUPS_OF_64.contains(digest),
        128 => GROUPS_OF_128.contains(digest),
        512 => GROUPS_OF_512.contains(digest),
        _ => false,
    }
}

/// Whether a folded program's instruction relies on the console wave's lanes running
/// together: an LDS access (not a lane swizzle or permute, which no memory carries) or a
/// group barrier.
fn shares_lanes(i: &ir::Inst) -> bool {
    let n = i.name();
    n == "s_barrier"
        || matches!(i.fields, crate::gfx10::Fields::Ds { .. }) && !(n.starts_with("ds_swizzle") || n.contains("permute"))
}

/// The branches a folded program takes wave-wide (see `folded`): every branch on a lane mask
/// when the program uses LDS or group barriers, else none.
pub(crate) fn wave_wide_branches(p: &ir::Program, st: &structure::Structured) -> std::collections::HashSet<usize> {
    if !p.blocks.iter().flat_map(|b| &b.insts).any(shares_lanes) {
        return std::collections::HashSet::new();
    }
    (0..p.blocks.len()).filter(|&b| st.wave_any.get(b).copied().flatten().is_some()).collect()
}

/// Whether the console code sets EXEC to every lane (`s_or_saveexec_b64 s[0:1], -1`,
/// `s_mov_b64 exec, -1`): lanes that left come back.
fn widens_exec(native: &NativeProgram) -> bool {
    use crate::gfx10::{Fields, Operand};
    let code = native.patched_code();
    let Ok(list) = crate::gfx10::decode(&code) else { return false };
    list.iter().any(|i| {
        let Some(name) = i.name() else { return false };
        let Fields::Sop { dst, src, .. } = i.fields(true) else { return false };
        // (-1 is the inline constant 193)
        src.iter().any(|s| matches!(s, Operand::Const(193)))
            && (name.contains("saveexec") || matches!(dst, Some(Operand::Scalar { code: 126, .. })))
    })
}

/// For finding which folded program does what: `VICTORY_WAVE_FOLDED_ONLY=<text>,<text>...`
/// folds only containers holding one of the texts (a program name, `CS_ShadowRender`...),
/// `VICTORY_WAVE_FOLDED_SKIP=<text>,...` none that hold one.
fn fold_named(c: &Container) -> bool {
    type Texts = std::sync::OnceLock<Option<Vec<String>>>;
    static ONLY: Texts = std::sync::OnceLock::new();
    static SKIP: Texts = std::sync::OnceLock::new();
    let texts = |name: &str| {
        std::env::var(name)
            .ok()
            .map(|v| v.split(',').map(str::trim).filter(|t| !t.is_empty()).map(String::from).collect::<Vec<_>>())
    };
    let holds = |list: &Vec<String>| {
        list.iter().any(|t| {
            let t = t.as_bytes();
            c.parts.iter().any(|p| p.data.windows(t.len()).any(|w| w == t))
        })
    };
    let only = ONLY.get_or_init(|| texts("VICTORY_WAVE_FOLDED_ONLY"));
    let skip = SKIP.get_or_init(|| texts("VICTORY_WAVE_FOLDED_SKIP"));
    only.as_ref().is_none_or(holds) && !skip.as_ref().is_some_and(holds)
}

/// `native` (a console wave64 compute program) folded for a host of 32-lane waves
/// ([`crate::fold`]): the wave32 program the rewrite makes, through every stage as any
/// wave32 program goes (its own retries included).
fn folded(c: &Container, native: &NativeProgram, why: bool) -> Result<HostShader, ShaderError> {
    let (f, info) = crate::fold::fold(native).map_err(|(offset, what)| ShaderError::Unsupported { offset, what })?;
    if why {
        eprintln!(
            "WAVE64-FOLD {} console VGPRs, {} host threads per group, {} bytes of code",
            info.console_vgprs,
            info.host_threads,
            f.code.len()
        );
    }
    // `VICTORY_FOLD_DUMP=<folder>` (with `VICTORY_WAVE_WHY`): the folded code as text
    if why && let Some(dir) = std::env::var_os("VICTORY_FOLD_DUMP") {
        let mut text = String::new();
        for i in crate::gfx10::decode(&f.code).unwrap_or_default() {
            let words: Vec<String> = i.words.iter().map(|w| format!("{w:08X}")).collect();
            text.push_str(&format!("{:06x}: {:<28} {}
", i.offset, words.join(" "), i.text(false)));
        }
        let name = c.digest.iter().take(8).map(|b| format!("{b:02x}")).collect::<String>();
        let _ = std::fs::write(std::path::Path::new(&dir).join(format!("{name}.fold.txt")), text);
    }
    let p = crate::spill::build(&f)?;
    // The folded code's EXEC branches (`s_cbranch_execz` / `_execnz` on the console wave's
    // EXEC), which the wave takes together where it must (`structure_wide`), as the console
    // does: one host wave is one console wave.
    let exec_branches: std::collections::HashSet<usize> = p
        .blocks
        .iter()
        .enumerate()
        .filter(|(_, b)| {
            matches!(b.exit, ir::Exit::Branch { .. })
                && b.insts.last().is_some_and(|i| matches!(i.name(), "s_cbranch_execz" | "s_cbranch_execnz"))
        })
        .map(|(i, _)| i)
        .collect();
    // ... and, in a program with LDS or barriers, every other branch on a lane mask too (SCC
    // of a mask operation, VCC), which that structure names
    let wide_exec = |what: &str| {
        if why {
            eprintln!("WAVE64-FOLD {what}: {} EXEC branches taken wave-wide", exec_branches.len());
        }
        match structure::structure_wide(&p, &exec_branches) {
            Ok(st) => {
                let more = wave_wide_branches(&p, &st);
                if more.is_subset(&exec_branches) {
                    Ok(st)
                } else {
                    let all: std::collections::HashSet<usize> = exec_branches.union(&more).copied().collect();
                    if why {
                        eprintln!("WAVE64-FOLD LDS or barriers: {} lane-mask branches taken wave-wide", all.len());
                    }
                    structure::structure_wide(&p, &all)
                }
            }
            e => e,
        }
    };
    // A lane that an EXEC branch takes elsewhere per lane (`v_cmpx`, then `s_cbranch_execz` to
    // the end) is gone for the rest of the host's program; a console wave that sets EXEC to
    // every lane again (`s_or_saveexec_b64 s[0:1], -1` before a wave OR, `CS_HairTileClassify`)
    // runs it on and reads it (`v_readlane_b32 s4, v2, 0`): such a program takes its EXEC
    // branches wave-wide. So does one whose lanes would decide them on conditions over both
    // halves' compares too large to follow.
    let st = if widens_exec(native) {
        wide_exec("EXEC set to every lane again")
    } else {
        match structure::structure(&p) {
            Err(ShaderError::Isa { reason: "lane conditions too large", .. }) => wide_exec("lane conditions too large"),
            // Branches on lane masks are the wave's on the console: all 64 lanes write LDS before
            // any reads it, and every thread of the group reaches a group barrier. Taken per lane
            // the host may run divergent paths of one wave at different times (LDS exchanged
            // between them races) and keeps a barrier in a per-lane region as a fence only.
            // A program that uses LDS or barriers takes every branch on a lane mask wave-wide,
            // which one host wave per console wave makes exact. (Only the branches around
            // barriers: in game the opening cutscene's lights went dark.)
            Ok(st) => {
                let wide = wave_wide_branches(&p, &st);
                if wide.is_empty() {
                    Ok(st)
                } else {
                    if why {
                        eprintln!("WAVE64-FOLD LDS or barriers: {} lane-mask branches taken wave-wide", wide.len());
                    }
                    structure::structure_wide(&p, &wide)
                }
            }
            Err(e) => Err(e),
        }
    };
    let res = resource::track(&p, &f.layout, f.stage, st.as_ref().ok())?;
    let io = io::raise(&p, &f)?;
    let st = st?;
    lower::with_folded(|| emit(c, &f, &p, &st, &io, &res))
}

/// `p` (a console wave64 compute program on a host of 32-lane waves) with the per-lane
/// branches around its cross-lane code taken wave-wide ([`structure::structure_wide`]): the
/// lowering names the blocks where the two host waves must meet and could not
/// (`lower::take_needs`), the branches whose regions hold them are widened, and so on until
/// it translates or a branch cannot be widened. Where a thread group is several console
/// waves, those decide differently and a group barrier inside such a branch would wait for
/// threads that never come: the host waves of each console wave meet on their own there
/// ([`lower::with_pair_meetings`]; whole console waves only), when `groups` allows it.
fn widen(
    c: &Container,
    native: &NativeProgram,
    p: &ir::Program,
    why: bool,
    mode: WidenMode,
    groups: bool,
) -> Result<(HostShader, Option<u32>), ShaderError> {
    const NOT: ShaderError = ShaderError::Unsupported {
        offset: 0,
        what: "wave-wide branches in a thread group of several console waves",
    };
    match native.io {
        // (a program whose waves are the host's meets no one: no barrier, any group)
        crate::native::StageIo::Cs(_) if !(native.wave64 && lower::host_max_wave() == 32) => {}
        crate::native::StageIo::Cs(cs) if cs.threads.iter().product::<u32>() == 64 => {}
        crate::native::StageIo::Cs(cs)
            if groups && lower::pair::pair_allowed() && cs.threads.iter().product::<u32>() % 64 == 0
                || lower::half_meets() && cs.threads.iter().product::<u32>() % 64 == 0 => {}
        crate::native::StageIo::Cs(cs) => {
            if why {
                eprintln!("WAVE64-WIDE not tried: thread groups of {:?}", cs.threads);
            }
            return Err(NOT);
        }
        _ => return Err(NOT),
    }
    // (several console waves to a group, each two host waves)
    let pairs = native.wave64
        && lower::host_max_wave() == 32
        && !lower::half_meets()
        && matches!(native.io, crate::native::StageIo::Cs(cs) if cs.threads.iter().product::<u32>() > 64);
    let rpo = (mode == WidenMode::SafeSingleWave).then(|| {
        let order = ir::reverse_postorder(&p.blocks);
        let mut idx = vec![usize::MAX; p.blocks.len()];
        for (i, &b) in order.iter().enumerate() {
            idx[b] = i;
        }
        idx
    });
    let mut wide: std::collections::HashSet<usize> = std::collections::HashSet::new();
    loop {
        let st = structure::structure_wide(p, &wide)?;
        let io = io::raise(p, native)?;
        let res = resource::track(p, &native.layout, native.stage, Some(&st))?;
        lower::take_needs();
        let r = if pairs {
            lower::with_pair_meetings(|| emit_program(c, native, p, &st, &io, &res))
        } else {
            emit_program(c, native, p, &st, &io, &res)
        };
        let needs = lower::take_needs();
        // (or translated for 64-lane waves still: shared memory read and written where not
        // every lane runs, whose blocks the lowering names too)
        let stuck = matches!(&r, Err(ShaderError::Unsupported { what, .. })
                if lower::needs_every_lane(what) || *what == lower::LANE_MASK && !needs.is_empty())
            || matches!(&r, Ok((_, Some(64)))) && !needs.is_empty();
        if !stuck {
            if why {
                let order = ir::reverse_postorder(&p.blocks);
                let mut rpo = vec![0usize; p.blocks.len()];
                for (i, &b) in order.iter().enumerate() {
                    rpo[b] = i;
                }
                let mut sorted: Vec<usize> = wide.iter().copied().collect();
                sorted.sort_unstable();
                let desc: Vec<String> = sorted
                    .iter()
                    .map(|&b| {
                        let back = matches!(p.blocks[b].exit, ir::Exit::Branch { taken, not_taken } if rpo[taken] <= rpo[b] || rpo[not_taken] <= rpo[b]);
                        let nm = p.blocks[b].insts.last().map_or("?", |i| i.name());
                        format!("B{b}({nm}{})", if back { ",BACK" } else { "" })
                    })
                    .collect();
                eprintln!("WAVE64-WIDE {} branches taken wave-wide: [{}]", wide.len(), desc.join(", "));
            }
            return r;
        }
        let around = || lower::branches_around(&st, &needs);
        let more: Vec<usize> = if pairs { lower::with_pair_meetings(around) } else { around() }
            .unwrap_or_default()
            .into_iter()
            .filter(|b| !wide.contains(b))
            .collect();
        if more.is_empty() {
            if why {
                eprintln!("WAVE64-WIDE stopped with {} branches wave-wide: a branch around it cannot be", wide.len());
            }
            return r;
        }
        if let Some(rpo) = &rpo
            && !safe_single_wave_widen(p, &st, rpo, &needs, &wide, &more, why)
        {
            return r;
        }
        if mode == WidenMode::DriverLoop {
            // Only a single backward branch on the SCC just set by
            // s_andn2_wrexec_b64. This instruction restricts EXEC to the
            // unfinished lanes. The guest repeats the loop if *either*
            // half still has work, while individual vector writes retain
            // their EXEC predicates.
            let [latch] = more.as_slice() else {
                return r;
            };
            let block = &p.blocks[*latch];
            let [.., update, branch] = block.insts.as_slice() else {
                return r;
            };
            if !wide.is_empty()
                || update.name() != "s_andn2_wrexec_b64"
                || branch.name() != "s_cbranch_scc1"
                || !matches!(
                    block.exit,
                    ir::Exit::Branch { taken, not_taken } if taken <= *latch && not_taken > *latch
                )
            {
                return r;
            }
        }
        wide.extend(more);
    }
}

/// Whether a translation asks for wider waves than the host's: 64 lanes on a host of
/// 32-lane waves, which [`emit_once`] refuses.
fn too_wide(wave: Option<u32>) -> bool {
    wave == Some(64) && lower::host_max_wave() == 32
}

/// The translated program, and the wave size it requires of the host.
/// Which programs get the branches that close or leave their loops taken by each host wave
/// together where cross-lane code depends on the wave ([`emit_program`]):
/// - unset or `1`: console wave64 compute programs on a host of 32-lane waves;
/// - `2`: every compute program;
/// - `0`: none, as before.
fn loops_wave(native: &NativeProgram) -> bool {
    if native.stage != HwStage::Cs || LOOPS_OFF.with(std::cell::Cell::get) {
        return false;
    }
    match std::env::var("VICTORY_LOOPS_WAVE").ok().as_deref().map(str::trim) {
        Some("0") => false,
        Some("2") => true,
        _ => native.wave64 && lower::host_max_wave() == 32,
    }
}

thread_local! {
    /// Group barrier count recorded by the most recent [`lower::lower`] call on
    /// this thread (used by the selective heavy-barrier fold heuristic).
    static LAST_GROUP_BARRIERS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// [`emit_program_plain`]; a program that comes out depending on the host's waves is
/// translated once more with the per-lane branches that close or leave its loops taken by
/// each host wave together ([`structure::structure_wide_host`]), and that translation is the
/// one given if it needs no wider waves and the host has waves that wide ([`too_wide`]).
/// One that still asks for 64 lanes on a host of 32 is no better than the first, and the
/// first keeps the blocks its lowering named ([`lower::take_needs`]), around which
/// [`widen`] takes the per-lane branches wave-wide. Taken with the retry, `widen` saw none
/// and stopped at waves of 64: [`emit_once`] went on to its approximate forms, and the
/// program was refused ("no wave32 lowering for this wave64 program") unless it also
/// translates with no loop branches taken together ([`emit`]'s second try).
/// `02384a60fda6f2d0` (`CS_DefragHeap_ComputeRelocations`) did not (main at 8fc2254).
///
/// Why: the lowering turns the console's wave loops into loops each lane leaves on its own,
/// and takes the code behind a loop as code the whole wave runs together. On NVIDIA the lanes
/// that left a loop early run on as a wave of their own, so a ballot, a first-lane read or an
/// exchange between the halves of a console wave behind the loop saw a part of the wave.
/// Seen in `water_shading:CS_TransmissionVolumetrics_GenerateTiles` (the game, build 1.0.2.1, capture
/// water2): the tiles with local lights never counted themselves in (the lanes without one
/// arrived later and wrote "no lane" over their ballot), their list stayed empty and those
/// tiles of the water kept no light: dark rectangles beside lit objects.
fn emit_program(
    c: &Container,
    native: &NativeProgram,
    p: &ir::Program,
    st: &structure::Structured,
    io: &io::Io,
    res: &resource::Resources,
) -> Result<(HostShader, Option<u32>), ShaderError> {
    if native.stage == HwStage::Ps && quad_helper_on() && st.host_wide.is_empty() {
        let quad_branches = lower::pixel_quad_host_branches(p, st);
        if !quad_branches.is_empty()
            && let Ok(st_wide) = structure::structure_wide_host(p, &st.wide, &quad_branches)
            && let Ok(res_wide) = resource::track(p, &native.layout, native.stage, Some(&st_wide))
            && let Ok(done) = emit_program_plain(c, native, p, &st_wide, io, &res_wide)
        {
            return Ok(done);
        }
    }
    let first = emit_program_plain(c, native, p, st, io, res);
    let Ok((_, Some(wave))) = &first else {
        return first;
    };
    if !loops_wave(native) || !st.host_wide.is_empty() {
        return first;
    }
    let loops = lower::loop_branches(p, st);
    if loops.is_empty() {
        return first;
    }
    let needs = lower::take_needs();
    let again = structure::structure_wide_host(p, &st.wide, &loops).and_then(|st| {
        let res = resource::track(p, &native.layout, native.stage, Some(&st))?;
        emit_program_plain(c, native, p, &st, io, &res)
    });
    let why = std::env::var_os("VICTORY_WAVE_WHY").is_some();
    match again {
        Ok((shader, Some(w))) if w <= *wave && !too_wide(Some(w)) => {
            if why {
                eprintln!("WAVE-LOOPS {} loop branches taken by each host wave together", loops.len());
            }
            lower::take_needs();
            Ok((shader, Some(w)))
        }
        other => {
            if why {
                let what = match &other {
                    Ok((_, w)) => format!("wave {w:?}"),
                    Err(e) => e.to_string(),
                };
                eprintln!("WAVE-LOOPS not taken ({} loop branches): {what}", loops.len());
            }
            lower::set_needs(needs);
            first
        }
    }
}

fn emit_program_plain(
    c: &Container,
    native: &NativeProgram,
    p: &ir::Program,
    st: &structure::Structured,
    io: &io::Io,
    res: &resource::Resources,
) -> Result<(HostShader, Option<u32>), ShaderError> {
    let sig = |fourcc| -> Result<Vec<container::SigElement>, ShaderError> {
        match c.part(fourcc) {
            Some(part) => signature(part.data),
            None => Ok(Vec::new()),
        }
    };
    let pixel = native.stage == HwStage::Ps;
    let mut inputs = sig(FourCC::ISG1)?;
    let mut outputs = sig(FourCC::OSG1)?;
    // Interpolation as DXC declares it by default; pixel inputs that are
    // read get the mode their barycentrics say.
    let interpolated = if pixel { &mut inputs } else { &mut outputs };
    for e in interpolated {
        e.interp = match (e.kind, e.comp) {
            (3, _) => 4,
            // Constant, as DXC declares it (the AMD compiler crashed on a
            // front face without a mode).
            (13, _) => 1,
            // Until a read says which mode (`lower`).
            (28, _) => 2,
            (0 | 6 | 7, 9) => 2,
            (0, _) => 1,
            _ => 0,
        };
    }
    // (DexNom/VIctory 5f4c3df4.)
    if native.stage == HwStage::Vs
        && let Some(psv) = c.part(FourCC::PSV0)
    {
        vertex_output_interpolation(psv.data, &mut outputs)?;
    }
    // With a conservative depth output (SV_DepthLessEqual, GreaterEqual) DXIL
    // wants the position centroid (or per sample), as DXC declares it then.
    if pixel && outputs.iter().any(|e| matches!(e.kind, 18 | 19)) {
        for e in inputs.iter_mut().filter(|e| e.kind == 3) {
            e.interp = 5;
        }
    }
    // Per-primitive outputs are constant. The console never exports a
    // primitive id or cull flag a mesh shader writes (it culls with the
    // primitive export), so those rows are left out.
    let mut prims = sig(FourCC::PSG1)?;
    prims.retain(|e| !matches!(e.kind, 10 | 30));
    for e in &mut prims {
        e.interp = 1;
    }
    // A mesh group's id arrives multiplied by max(threads, vertices,
    // primitives) (the code divides by that); the thread count is in PSV0
    // from runtime info version 2 on.
    // shortcut: older containers fall back to the group's lane count, right
    // when the HLSL group fills its waves (the title's do).
    let mesh_stride = match &native.io {
        crate::native::StageIo::Ms(ms) => {
            let psv = c.part(FourCC::PSV0).map(|p| p.data);
            let threads = psv
                .filter(|d| crate::dxbc::u32_at(d, 0).is_ok_and(|n| n >= 48))
                .and_then(|d| crate::dxbc::u32_at(d, 4 + 36).ok());
            let lanes = ms.threads.next_multiple_of(if native.wave64 { 64 } else { 32 });
            threads.map_or(lanes, |t| {
                t.max(ms.max_vertices).max(ms.max_primitives)
            })
        }
        _ => 0,
    };
    // (as `lower` decides it, counted for a program that translates)
    let early = match &native.io {
        crate::native::StageIo::Ps { db_shader_control, .. } => {
            early_depth_of(*db_shader_control, &outputs, early_depth())
        }
        _ => EarlyDepth::NotAsked,
    };
    let hash = u64::from_le_bytes(c.digest[0..8].try_into().unwrap());
    interphigh::scan(hash, native.stage, p);
    let l = lower::lower(&lower::Parts {
        native,
        p,
        st,
        io,
        res,
        inputs,
        outputs,
        prims,
        mesh_stride,
    })?;
    LAST_GROUP_BARRIERS.set(l.group_barriers);
    let counted = match early {
        EarlyDepth::NotAsked => None,
        EarlyDepth::Given => Some(0),
        EarlyDepth::Off => Some(1),
        EarlyDepth::Exports => Some(2),
    };
    if let Some(n) = counted {
        EARLY_DEPTH_COUNTS[n].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    let wave_size = l.wave_size;
    let shader = HostShader {
        stage: native.stage,
        dxil: l.dxil,
        user_data: l.user_data,
        static_samplers: l
            .samplers
            .iter()
            .enumerate()
            .map(|(n, &w)| {
                let mut s = StaticSampler::from_words(w);
                if l.cmp_samplers >> n & 1 != 0 {
                    s.filter |= 0x80;
                }
                s
            })
            .collect(),
        samplers: l.samplers,
        root_cbvs: l.root_cbvs,
        root_srvs: l.root_srvs,
        root_uavs: l.root_uavs,
        root_indexed_views: res.root_indexed_views.clone(),
        tlas_srvs: l.tlas_srvs,
        promoted_cbvs: l.promoted_cbvs,
        promoted_srvs: l.promoted_srvs,
        promoted_table_srvs: l.promoted_table_srvs,
        promoted_bundle: l.promoted_bundle,
        promoted_samplers: l.promoted_samplers,
        promoted_table_uavs: l.promoted_table_uavs,
        raw_uav_shift_base: l.raw_uav_shift_base,
        packed_shifts: l.packed_shifts,
    };
    Ok((shader, wave_size))
}

/// The title's vertex output interpolation lives in PSV0. A float packed
/// beside an integer can be explicitly constant, as can a float on its own.
/// OSG1 supplies the physical rows and columns used to match both tables.
fn vertex_output_interpolation(
    mut data: &[u8],
    outputs: &mut [container::SigElement],
) -> Result<(), ShaderError> {
    const TRUNCATED: ShaderError =
        ShaderError::Malformed("truncated vertex pipeline validation data");
    fn take<'a>(data: &mut &'a [u8], len: usize) -> Result<&'a [u8], ShaderError> {
        let (head, tail) = data.split_at_checked(len).ok_or(TRUNCATED)?;
        *data = tail;
        Ok(head)
    }
    fn size(data: &mut &[u8]) -> Result<usize, ShaderError> {
        Ok(u32::from_le_bytes(take(data, 4)?.try_into().unwrap()) as usize)
    }
    let info_size = size(&mut data)?;
    let info = take(&mut data, info_size)?;
    // PSVRuntimeInfo0 has no signature. PSVRuntimeInfo1 and later share
    // these stage and signature count fields.
    if info.len() < 36 || info[24] != 1 || info[29] == 0 {
        return Ok(());
    }
    let resources = size(&mut data)?;
    if resources != 0 {
        let stride = size(&mut data)?;
        take(&mut data, resources.checked_mul(stride).ok_or(TRUNCATED)?)?;
    }
    let strings = size(&mut data)?;
    take(&mut data, strings)?;
    let indices = size(&mut data)?;
    take(&mut data, indices.checked_mul(4).ok_or(TRUNCATED)?)?;
    let stride = size(&mut data)?;
    if stride < 16 {
        return Err(TRUNCATED);
    }
    let count = usize::from(info[28]) + usize::from(info[29]);
    let elements = take(&mut data, count.checked_mul(stride).ok_or(TRUNCATED)?)?;
    for record in elements.chunks_exact(stride).skip(usize::from(info[28])) {
        let packed = record[10];
        if packed & 0x40 == 0 {
            continue;
        }
        if record[13] > 7 {
            return Err(ShaderError::Malformed("invalid vertex output interpolation"));
        }
        let first = u32::from(record[9]);
        let rows = first..first + u32::from(record[8]);
        for output in outputs.iter_mut().filter(|e| {
            e.row.is_some_and(|r| rows.contains(&r))
                && e.col == ((packed >> 4) & 3)
                && e.cols == (packed & 15)
                && e.kind == record[11]
        }) {
            output.interp = record[13];
        }
    }
    Ok(())
}

/// The rows of an `ISG1`/`OSG1` part.
fn signature(part: &[u8]) -> Result<Vec<container::SigElement>, ShaderError> {
    use crate::dxbc::u32_at;
    let count = u32_at(part, 0)? as usize;
    let base = u32_at(part, 4)? as usize;
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let at = base + 32 * i;
        let name_at = u32_at(part, at + 4)? as usize;
        let name = part
            .get(name_at..)
            .and_then(|s| s.split(|&b| b == 0).next())
            .ok_or(ShaderError::Malformed("signature name out of bounds"))?;
        let mask = *part
            .get(at + 24)
            .ok_or(ShaderError::Malformed("truncated"))?;
        if u32_at(part, at + 28)? != 0 {
            return Err(ShaderError::Unsupported {
                offset: 0,
                what: "a minimum-precision signature element",
            });
        }
        if u32_at(part, at)? != 0 {
            return Err(ShaderError::Unsupported {
                offset: 0,
                what: "a signature element of another stream",
            });
        }
        let kind = match u32_at(part, at + 12)? {
            0 => 0,
            1 => 3,
            2 => 6,
            3 => 7,
            4 => 4,
            5 => 5,
            6 => 1,
            7 => 10,
            8 => 2,
            9 => 13,
            10 => 12,
            64 => 16,
            65 => 17,
            66 => 14,
            67 => 19,
            68 => 18,
            69 => 20,
            70 => 15,
            23 => 28, // barycentrics
            25 => 30, // cull primitive
            _ => {
                return Err(ShaderError::Unsupported {
                    offset: 0,
                    what: "a system value in the signature",
                });
            }
        };
        // 16-bit elements are declared 32-bit; reading or writing one
        // converts (16-bit values travel packed on the console).
        let raw = u32_at(part, at + 16)?;
        let comp = match (kind, raw) {
            // DXIL declares the front face a uint (the validator insists).
            (13, _) => 5,
            (_, 1 | 4) => 5,
            (_, 2 | 5) => 4,
            (_, 3 | 6) => 9,
            (_, c) => {
                return Err(ShaderError::Unsupported {
                    offset: 0,
                    what: match c {
                        0 => "a signature element of unknown type",
                        _ => "a 64-bit signature element",
                    },
                });
            }
        };
        let register = u32_at(part, at + 20)?;
        out.push(container::SigElement {
            name: String::from_utf8_lossy(name).into_owned(),
            index: u32_at(part, at + 8)?,
            kind,
            comp,
            interp: 0,
            row: (register != u32::MAX).then_some(register),
            col: mask.trailing_zeros().min(3) as u8,
            cols: mask.count_ones().max(1) as u8,
            usage: 0,
            half: (4..=6).contains(&raw),
        });
    }
    Ok(out)
}

#[cfg(test)]
#[path = "../../tests/unit/emit/mod.rs"]
mod tests;

#[cfg(test)]
#[path = "../../tests/unit/emit/atomic_tests.rs"]
mod atomic_tests;

#[cfg(test)]
#[path = "../../tests/unit/emit/barycentric_tests.rs"]
mod barycentric_tests;
