//! IR to DXIL, one machine instruction at a time (decision 0003).
//!
//! Every register dword is an `i32` (SCC an `i1`); float operations bitcast
//! their operands. Lane masks exist only as the per-lane booleans of
//! structurisation; branches and guards are built from them. A value the
//! emitter cannot express is `Missing` with a reason, and only fails the
//! program when something with an effect (an export, a branch) needs it.

use std::cell::OnceCell;
use std::collections::{BTreeMap, HashMap, HashSet};

use super::UserData;
use super::bitcode::{Attr, Bin, Cast, Rmw, Tag, Term, V, pred};
use super::container::SigElement;
use super::shader::{Shader, flags};
use crate::ShaderError;
use crate::gfx10::{Dpp, Fields, NULL, Operand};
use crate::io::{Barycentric, Export, Input, Interp, Io, Target};
use crate::ir::{EXEC, Exit, Inst, Program, Reg, Value};
use crate::native::{HwStage, NativeProgram, ResourceType, RootType, StageIo, Usage, UsedResource};
use crate::resource::{Address, CODE, MEMORY, Resources, Role, Site, Source};
use crate::structure::{Atom, Bool, BoolExpr, LaneExit, Structured};

#[path = "descriptor_data.rs"]
mod descriptor_data;

/// The ray-tracing node test (`image_bvh_intersect_ray`), a child module so
/// it shares the emitter's state.
#[path = "intersect.rs"]
pub(super) mod intersect;
mod round16;

/// DexNom PR 62's size handle (AMD compiler crash on RDNA 4).
#[path = "lower/amd.rs"]
pub(super) mod amd;
mod memory;
pub(super) mod pair;

mod minmax;

/// Hardware DXR 1.1 `RayQuery` lifting for BVH traversal loops (`VICTORY_HW_RT=1`).
#[path = "rayquery.rs"]
mod rayquery;

/// Exact mesh output counts (`VICTORY_MESH_EXACT`, `super::meshexact`).
#[path = "meshcounts.rs"]
mod meshcounts;

type Why = &'static str;

/// How an interpolation evaluates an input channel.
#[derive(Debug, Clone, Copy)]
enum Eval {
    /// Loaded with this DXIL interpolation mode (1: constant, P0).
    Mode(u8),
    /// From the vertex values of a constant element: P0 when `p0`, plus
    /// i (P1 - P0), plus j (P2 - P0), weights as floats.
    Weights {
        p0: bool,
        i: Option<V>,
        j: Option<V>,
    },
}

#[derive(Debug, Clone, Copy)]
enum Val {
    I32(V),
    Bit(V),
    Missing(Why),
}

pub(crate) struct Lowered {
    pub dxil: Vec<u8>,
    /// Bit n: immediate sampler n is a comparison sampler.
    pub cmp_samplers: u64,
    pub root_cbvs: Vec<u8>,
    pub root_srvs: Vec<u8>,
    pub root_uavs: Vec<u8>,
    /// See [`super::HostShader::tlas_srvs`].
    pub tlas_srvs: Vec<(u8, u8, u32)>,
    /// See [`super::HostShader::promoted_cbvs`].
    pub promoted_cbvs: Vec<(u8, u8, u32)>,
    /// See [`super::HostShader::promoted_srvs`].
    pub promoted_srvs: Vec<(u8, u8, u32, u32)>,
    /// See [`super::HostShader::promoted_table_srvs`].
    pub promoted_table_srvs: Vec<(u8, u8, u32, u8)>,
    /// See [`super::HostShader::promoted_bundle`].
    pub promoted_bundle: u8,
    /// See [`super::HostShader::promoted_samplers`].
    pub promoted_samplers: Vec<(u8, u8, u32, u8)>,
    /// See [`super::HostShader::promoted_table_uavs`].
    pub promoted_table_uavs: Vec<(u8, u8, u32, u8)>,
    /// See [`super::HostShader::raw_uav_shift_base`].
    pub raw_uav_shift_base: u8,
    /// See [`super::HostShader::packed_shifts`].
    pub packed_shifts: bool,
    pub user_data: Vec<UserData>,
    pub samplers: Vec<[u32; 4]>,
    /// The wave size the shader requires of the host, if any.
    pub wave_size: Option<u32>,
    /// A mesh program with `VICTORY_MESH_EXACT` active: `exact`, or why it keeps the maxima.
    pub mesh_class: Option<&'static str>,
    /// A mesh program with `VICTORY_MESH_EXACT=verify`: what verify compares between the forms.
    pub mesh_shape: Option<super::meshexact::Shape>,
    /// Heap handles made with a non-uniform index.
    #[cfg(test)]
    pub nonuniform_handles: u32,
    /// Whether the program uses wave operations.
    #[cfg(test)]
    pub wave_ops: bool,
    /// Whether the program declares D3D12's early depth-stencil test.
    #[cfg(test)]
    pub early_depth: bool,
    /// Group barriers emitted (a wait for every thread of the group).
    pub group_barriers: u32,
    /// Per-wave meets emitted, one wait block each.
    #[cfg(test)]
    pub half_meets: u32,
    /// IR blocks where a group barrier was emitted in place of a meet.
    #[cfg(test)]
    pub group_sync_blocks: Vec<usize>,
    /// Comparisons and selects in the emitted module, for tests of guarded
    /// accesses.
    #[cfg(test)]
    pub cmp_preds: Vec<u8>,
    #[cfg(test)]
    pub selects: usize,
}

pub(crate) struct Parts<'a> {
    pub native: &'a NativeProgram,
    pub p: &'a Program,
    pub st: &'a Structured,
    pub io: &'a Io,
    pub res: &'a Resources,
    pub inputs: Vec<SigElement>,
    pub outputs: Vec<SigElement>,
    pub prims: Vec<SigElement>,
    /// Mesh: what the group id arrives multiplied by.
    pub mesh_stride: u32,
}

enum Stop {
    /// A phi whose incoming value has no DXIL form was read: redo with it missing.
    Retry(Value, Why),
    Fail(ShaderError),
}

pub(crate) fn lower(parts: &Parts) -> Result<Lowered, ShaderError> {
    lower_counted(parts, counted_in_threads(parts))
}

#[cfg(test)]
thread_local! {
    /// Tests only: [`nan_scrub`] override for this thread.
    pub(super) static TEST_NAN_SCRUB: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// `VICTORY_NAN_SCRUB` (on by default in production; off in unit tests unless
/// `=1`, overridable via `=0`): see `Lower::scrub_nan`. Ported from rorodev6's
/// victory-nvidia-megafork.
pub(crate) fn nan_scrub() -> bool {
    #[cfg(test)]
    if let Some(on) = TEST_NAN_SCRUB.get() {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        if cfg!(test) {
            std::env::var_os("VICTORY_NAN_SCRUB").is_some_and(|v| v == "1")
        } else {
            std::env::var_os("VICTORY_NAN_SCRUB").is_none_or(|v| v != "0")
        }
    })
}

/// Whether the title dispatches the program by a count of threads whose last
/// group may be partial: the structure builder's programs of one dimension.
/// Where no group barrier, two-wave exchange, or loop back to the entry
/// block keeps threads together, lanes past the count leave at entry;
/// otherwise they stay (`partial_active`) with memory, LDS, ballot, and
/// wave-op effects masked out.
fn counted_in_threads(parts: &Parts) -> bool {
    let crate::native::StageIo::Cs(cs) = &parts.native.io else {
        return false;
    };
    cs.threads[0] > 1
        && cs.threads[1..] == [1, 1]
        && crate::spill::is_spilled(parts.native)
}

/// [`lower`]; `counted`: enforce `shader.rs` `USER_DISPATCH_THREADS_X` for lanes
/// past the thread count (early return when safe, else `partial_active`).
pub(super) fn lower_counted(parts: &Parts, counted: bool) -> Result<Lowered, ShaderError> {
    let run_once = || -> Result<Lowered, ShaderError> {
        let mut bad = HashMap::new();
        loop {
            match Lower::new(parts, &bad).run(counted) {
                Ok(l) => return Ok(l),
                Err(Stop::Retry(v, why)) => {
                    if bad.insert(v, why).is_some() {
                        return Err(ShaderError::Unsupported {
                            offset: 0,
                            what: "a phi that does not settle",
                        });
                    }
                }
                Err(Stop::Fail(e)) => return Err(e),
            }
        }
    };
    let mut lowered = run_once()?;
    if root_budget_guard()
        && let Some(mut over) = root_overshoot(parts.native.stage, &lowered)
    {
        let mut shrink = 0u32;
        for _ in 0..3 {
            shrink = shrink.saturating_add(over);
            let retry = with_abi_shrink(shrink, run_once)?;
            lowered = retry;
            match root_overshoot(parts.native.stage, &lowered) {
                Some(more) => over = more,
                None => break,
            }
        }
        if root_overshoot(parts.native.stage, &lowered).is_some() {
            lowered = with_promote_cbvs_disabled(run_once)?;
        }
    }
    if !super::meshexact::forced() {
        meshcounts::settled(parts, &lowered);
    }
    Ok(lowered)
}

/// An on-by-default switch: off for `0`, `off` or `false`.
pub(crate) fn env_switch_on(name: &str) -> bool {
    env_switch_value(std::env::var(name).ok().as_deref())
}

/// [`env_switch_on`] of a variable's value (`None`: not set).
pub(crate) fn env_switch_value(value: Option<&str>) -> bool {
    match value.map(str::trim) {
        Some(s) => !(s == "0" || s.eq_ignore_ascii_case("off") || s.eq_ignore_ascii_case("false")),
        None => true,
    }
}

thread_local! {
    static PROMOTE_CBVS_DISABLED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static ABI_SHRINK: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    #[cfg(test)]
    pub(crate) static TEST_PROMOTE_BINDINGS: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    #[cfg(test)]
    pub(crate) static TEST_USER_ZERO: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

fn with_abi_shrink<R>(shrink: u32, f: impl FnOnce() -> R) -> R {
    struct Restore(u32);
    impl Drop for Restore {
        fn drop(&mut self) {
            ABI_SHRINK.set(self.0);
        }
    }
    let _restore = Restore(ABI_SHRINK.replace(shrink));
    f()
}

/// Master switch for promoted direct root-signature bindings
/// (`VICTORY_PROMOTE_BINDINGS`, opt-in `=1` during Wave R3 rollout).
pub fn promote_bindings_enabled() -> bool {
    if PROMOTE_CBVS_DISABLED.get() {
        return false;
    }
    #[cfg(test)]
    if let Some(on) = TEST_PROMOTE_BINDINGS.get() {
        return on;
    }
    global_promote_bindings_enabled()
}

pub(super) fn global_promote_bindings_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("VICTORY_PROMOTE_BINDINGS").ok().is_some_and(|raw| {
            let s = raw.trim();
            s == "1" || s.eq_ignore_ascii_case("on") || s.eq_ignore_ascii_case("true")
        })
    })
}

/// Runs `f` with binding promotion temporarily disabled on this thread.
pub fn with_promote_cbvs_disabled<R>(f: impl FnOnce() -> R) -> R {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            PROMOTE_CBVS_DISABLED.set(self.0);
        }
    }
    let _restore = Restore(PROMOTE_CBVS_DISABLED.replace(true));
    f()
}

/// Runs `f` with [`promote_bindings_enabled`] overridden on this thread (tests only).
#[cfg(test)]
#[allow(dead_code)]
pub(crate) fn with_promote_bindings<R>(on: bool, f: impl FnOnce() -> R) -> R {
    struct Restore(Option<bool>);
    impl Drop for Restore {
        fn drop(&mut self) {
            TEST_PROMOTE_BINDINGS.set(self.0);
        }
    }
    let _restore = Restore(TEST_PROMOTE_BINDINGS.replace(Some(on)));
    f()
}

/// Runs `f` with [`user_zero_wanted`] overridden on this thread (tests only).
#[cfg(test)]
#[allow(dead_code)]
pub(crate) fn with_user_zero<R>(on: bool, f: impl FnOnce() -> R) -> R {
    struct Restore(Option<bool>);
    impl Drop for Restore {
        fn drop(&mut self) {
            TEST_USER_ZERO.set(self.0);
        }
    }
    let _restore = Restore(TEST_USER_ZERO.replace(Some(on)));
    f()
}

/// `VICTORY_ROOT_BUDGET_GUARD` (default on; `0`/`off` disables): a stage whose
/// root parameters come out past its cap with promoted bindings is lowered
/// again with a smaller promotion budget, then with none.
pub fn root_budget_guard() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| env_switch_on("VICTORY_ROOT_BUDGET_GUARD"))
}

pub(super) fn joined_tables_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| env_switch_on("VICTORY_JOINED_TABLES"))
}

pub(super) fn stage_weights_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| env_switch_on("VICTORY_STAGE_WEIGHTS"))
}

pub(super) fn bounded_root_bytes() -> u32 {
    static LIMIT: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *LIMIT.get_or_init(|| {
        std::env::var("VICTORY_BOUNDED_ROOT_BYTES")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(0)
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StagePromoMode {
    Off,
    All,
    Cs,
    Ps,
}

fn parse_stage_promo_mode(name: &str) -> StagePromoMode {
    let Ok(raw) = std::env::var(name) else {
        return StagePromoMode::All;
    };
    let s = raw.trim();
    if s.is_empty() || s == "1" || s.eq_ignore_ascii_case("all") {
        StagePromoMode::All
    } else if s == "0" || s.eq_ignore_ascii_case("off") || s.eq_ignore_ascii_case("false") {
        StagePromoMode::Off
    } else if s.eq_ignore_ascii_case("cs") {
        StagePromoMode::Cs
    } else if s.eq_ignore_ascii_case("ps") {
        StagePromoMode::Ps
    } else {
        StagePromoMode::Off
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TableSrvPromoMode {
    Off,
    All,
    RawOnly,
    TexOnly,
    Cs,
    Ps,
}

fn parse_table_srv_promo_mode() -> TableSrvPromoMode {
    let Ok(raw) = std::env::var("VICTORY_PROMOTE_TABLE_SRVS") else {
        return TableSrvPromoMode::All;
    };
    let s = raw.trim();
    if s.is_empty() || s == "1" || s.eq_ignore_ascii_case("all") {
        TableSrvPromoMode::All
    } else if s == "0" || s.eq_ignore_ascii_case("off") || s.eq_ignore_ascii_case("false") {
        TableSrvPromoMode::Off
    } else if s.eq_ignore_ascii_case("raw") {
        TableSrvPromoMode::RawOnly
    } else if s.eq_ignore_ascii_case("tex") {
        TableSrvPromoMode::TexOnly
    } else if s.eq_ignore_ascii_case("cs") {
        TableSrvPromoMode::Cs
    } else if s.eq_ignore_ascii_case("ps") {
        TableSrvPromoMode::Ps
    } else {
        TableSrvPromoMode::Off
    }
}

fn cbv_promotion_mode() -> StagePromoMode {
    static MODE: std::sync::OnceLock<StagePromoMode> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| parse_stage_promo_mode("VICTORY_PROMOTE_CBVS"))
}

fn srv_promotion_mode() -> StagePromoMode {
    static MODE: std::sync::OnceLock<StagePromoMode> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| parse_stage_promo_mode("VICTORY_PROMOTE_SRVS"))
}

fn table_srv_promotion_mode() -> TableSrvPromoMode {
    static MODE: std::sync::OnceLock<TableSrvPromoMode> = std::sync::OnceLock::new();
    *MODE.get_or_init(parse_table_srv_promo_mode)
}

pub(super) fn cbv_promotion_mode_key() -> u8 {
    match cbv_promotion_mode() {
        StagePromoMode::Off => 0,
        StagePromoMode::All => 1,
        StagePromoMode::Cs => 2,
        StagePromoMode::Ps => 3,
    }
}

pub(super) fn srv_promotion_mode_key() -> u8 {
    match srv_promotion_mode() {
        StagePromoMode::Off => 0,
        StagePromoMode::All => 1,
        StagePromoMode::Cs => 2,
        StagePromoMode::Ps => 3,
    }
}

pub(super) fn table_srv_promotion_mode_key() -> u8 {
    match table_srv_promotion_mode() {
        TableSrvPromoMode::Off => 0,
        TableSrvPromoMode::All => 1,
        TableSrvPromoMode::RawOnly => 2,
        TableSrvPromoMode::TexOnly => 3,
        TableSrvPromoMode::Cs => 4,
        TableSrvPromoMode::Ps => 5,
    }
}

/// What a use in block `b` counts for: one, or with the blocks' loop
/// depths its [`super::abi::use_weight`].
fn use_weight_at(depth: Option<&[u32]>, b: usize) -> u64 {
    depth.map_or(1, |d| super::abi::use_weight(d.get(b).copied().unwrap_or(0)))
}

/// By how many DWORDs the root parameters of the lowered stage `l` pass
/// the cap of `stage`, where it carries promoted bindings to give up.
fn root_overshoot(stage: HwStage, l: &Lowered) -> Option<u32> {
    if l.promoted_cbvs.is_empty()
        && l.promoted_srvs.is_empty()
        && l.promoted_table_srvs.is_empty()
        && l.promoted_samplers.is_empty()
        && l.promoted_table_uavs.is_empty()
    {
        return None;
    }
    let user = l
        .user_data
        .iter()
        .map(|u| u.index + 1)
        .max()
        .unwrap_or(0)
        .next_multiple_of(4);
    let dwords = super::root_dwords_of(
        user,
        &l.root_cbvs,
        &l.root_srvs,
        &l.root_uavs,
        super::promoted_tables_of(
            l.promoted_table_srvs.len(),
            l.promoted_bundle,
            l.promoted_samplers.len(),
            l.promoted_table_uavs.len(),
        ),
    );
    dwords.checked_sub(super::stage_root_cap(stage)).filter(|&over| over > 0)
}

static HOST_NVIDIA: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Tells the translator that the host adapter is an NVIDIA GPU (enables
/// [`super::USER_ZERO`] dynamic CBV row indexing on graphics stages, #3894/#3920).
pub fn set_host_nvidia(on: bool) {
    HOST_NVIDIA.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// Whether the host adapter was reported as NVIDIA ([`set_host_nvidia`]).
pub fn host_nvidia() -> bool {
    HOST_NVIDIA.load(std::sync::atomic::Ordering::Relaxed)
}

/// Whether a program of `stage` adds the host's zero to its user-data and
/// promoted-CBV rows: on NVIDIA, in graphics stages (`super::shader::USER_ZERO`).
pub(super) fn user_zero_wanted(stage: HwStage) -> bool {
    #[cfg(test)]
    if let Some(wanted) = TEST_USER_ZERO.get() {
        return wanted;
    }
    user_zero_for(host_nvidia(), stage)
}

/// Pure decision for [`user_zero_wanted`].
pub(crate) fn user_zero_for(nvidia: bool, stage: HwStage) -> bool {
    nvidia && stage != HwStage::Cs
}

const TWO_PI: f32 = std::f32::consts::TAU;
/// `s_sendmsg` id of a mesh or NGG stage's output allocation request.
const GS_ALLOC_REQ: u16 = 9;
/// `s_sendmsg` id that ends a pixel wave's ordered section.
const ORDERED_PS_DONE: u16 = 7;
/// Hardware register (of `s_setreg_b32`) a pixel wave names its packer in
/// before it waits for the waves it overlaps.
const POPS_PACKER: u16 = 25;
/// The operand `src_pops_exiting_wave_id`.
const POPS_EXITING: u8 = 239;

/// Whether pixel float colour outputs are held to the console's HDR range
/// `[-65024, 65024]` (`VICTORY_HDR_CLAMP=0`: off). From aki-gta6/aki-runtime
/// 01f6f31 via ProjectLeonida/mandy 1411b6c.
fn hdr_clamp() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_HDR_CLAMP").is_none_or(|v| v != "0"))
}

const HDR_MAX: f32 = 65024.0;

/// The instructions inside a pixel program's ordered section
/// (primitive-ordered pixel shading, which the console compiler makes of
/// rasterizer ordered views): from the write of `POPS_PACKER`, along every
/// path, to the message that ends the section or the program's end. The
/// console waits there until the waves holding earlier primitives' samples
/// of the same pixels have left their sections; a host's rasterizer ordered
/// views wait by themselves, at their first access. Empty for a program
/// without such a section.
fn ordered_section(p: &Program) -> HashSet<Site> {
    let starts = |i: &Inst| {
        i.name() == "s_setreg_b32"
            && matches!(i.fields, Fields::Sop { imm: Some(imm), .. } if imm & 0x3F == POPS_PACKER)
    };
    let ends = |i: &Inst| {
        i.name() == "s_sendmsg"
            && matches!(i.fields, Fields::Sopp { imm } if imm & 0xF == ORDERED_PS_DONE)
    };
    let mut section = HashSet::new();
    let mut entered = vec![false; p.blocks.len()];
    let mut work: Vec<Site> = p
        .blocks
        .iter()
        .enumerate()
        .flat_map(|(b, block)| {
            (0..block.insts.len())
                .filter(|&i| starts(&block.insts[i]))
                .map(move |i| (b, i))
        })
        .collect();
    while let Some((b, from)) = work.pop() {
        let block = &p.blocks[b];
        let mut done = false;
        for i in from..block.insts.len() {
            if ends(&block.insts[i]) {
                done = true;
                break;
            }
            section.insert((b, i));
        }
        if done {
            continue;
        }
        for (t, next) in p.blocks.iter().enumerate() {
            if next.preds.contains(&b) && !std::mem::replace(&mut entered[t], true) {
                work.push((t, 0));
            }
        }
    }
    section
}

/// The f16 bits of inline float constant `c` (240..=248: 0.5, -0.5, 1.0,
/// -1.0, 2.0, -2.0, 4.0, -4.0, 1/(2 pi)).
pub(super) fn inline_f16(c: u8) -> u32 {
    [
        0x3800, 0xB800, 0x3C00, 0xBC00, 0x4000, 0xC000, 0x4400, 0xC400, 0x3118,
    ][usize::from(c - 240)]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Numeric {
    Unorm,
    Snorm,
    Uscaled,
    Sscaled,
    Uint,
    Sint,
    Float,
}

/// A GFX10 buffer format (the unified format of typed buffer loads): the
/// channel widths from the lowest bits up, and how the channels convert.
/// Formats are numbered in families (`8`, `16`, `8_8`, ...: AMD names
/// list channels from the highest bits), each with its numeric formats in
/// the order unorm, snorm, uscaled, sscaled, uint, sint, float.
fn buffer_format(format: u8) -> Option<(&'static [u32], Numeric)> {
    use Numeric::*;
    const NORM: &[Numeric] = &[Unorm, Snorm, Uscaled, Sscaled, Uint, Sint];
    const ALL: &[Numeric] = &[Unorm, Snorm, Uscaled, Sscaled, Uint, Sint, Float];
    const WIDE: &[Numeric] = &[Uint, Sint, Float];
    // Numbers and order from LLVM's `UfmtGFX10` (`SIDefines.h`); the GFX10
    // buffer formats have no 5_9_9_9. Channel order from Mesa
    // (`ac_formats.c`): R11G11B10_FLOAT is 10_11_11, and 10_10_10_2 has
    // its 2-bit channel in the lowest bits.
    const FAMILIES: [(&[u32], &[Numeric]); 14] = [
        (&[8], NORM),
        (&[16], ALL),
        (&[8, 8], NORM),
        (&[32], WIDE),
        (&[16, 16], ALL),
        (&[11, 11, 10], ALL),     // 10_11_11
        (&[10, 11, 11], ALL),     // 11_11_10
        (&[2, 10, 10, 10], NORM), // 10_10_10_2
        (&[10, 10, 10, 2], NORM), // 2_10_10_10
        (&[8, 8, 8, 8], NORM),
        (&[32, 32], WIDE),
        (&[16, 16, 16, 16], ALL),
        (&[32, 32, 32], WIDE),
        (&[32, 32, 32, 32], WIDE),
    ];
    let mut n = usize::from(format.checked_sub(1)?);
    for (bits, numerics) in FAMILIES {
        if n < numerics.len() {
            return Some((bits, numerics[n]));
        }
        n -= numerics.len();
    }
    None
}

/// How far a float channel of `width` bits (16, or the unsigned 11- and
/// 10-bit floats of the packed formats) shifts up to be a half:
/// the small floats are a half's exponent (5 bits, biased 15) and the top
/// of its mantissa, without the sign, so `legacyF16ToF32` widens them
/// exactly, denormals, infinities and NaNs included.
fn half_shift(width: u32) -> u32 {
    debug_assert!(matches!(width, 10 | 11 | 16), "{width}-bit float");
    if width == 16 { 0 } else { 15 - width }
}

struct Lower<'a> {
    s: Shader,
    x: &'a Parts<'a>,
    bad: &'a HashMap<Value, Why>,
    lane_fail: HashMap<Value, Why>,
    vals: HashMap<Value, Val>,
    floats: HashMap<Value, V>,
    /// DXIL block per IR block (unreachable: none).
    block: Vec<Option<usize>>,
    cur: usize,
    bools: HashMap<(usize, Bool), V>,
    expr_vals: HashMap<(usize, u32), V>,
    lane_bits: HashMap<Value, V>,
    /// IR phi location by value.
    phi_at: HashMap<Value, (usize, usize)>,
    /// Descriptor dwords with no host value (addresses, formats, all of a constant
    /// buffer's): no program reads them as numbers ([`Self::dead`]).
    stale: HashSet<Value>,
    /// See [`ordered_section`] (pixel programs).
    ordered: HashSet<Site>,
    /// Raw UAV buffers (see [`Lower::entry`]) the program loads from past its
    /// wave's cache (GLC): other groups write what it waits for. On the host
    /// they are globally coherent; a load in a loop that only waits would
    /// be made once otherwise.
    coherent: HashSet<(usize, u32)>,
    /// In the instruction being lowered: the host copy its root view's bytes
    /// are in ([`Lower::root_memory`]).
    root_copy: Option<V>,
    /// Whether the page [`Lower::memory`] last looked for has a copy.
    page_there: Option<V>,
    /// The looks in the directory of title memory that loads of a program
    /// that walks have made so far ([`Lower::memory_near`]), in the order
    /// they were lowered.
    looks: Vec<Look>,
    /// The IR blocks' immediate dominators, once a load asked for them.
    idom: Option<Vec<usize>>,
    mask_phis: HashMap<Value, V>,
    pending_masks: Vec<(V, usize, usize)>,
    data_phis: Vec<(V, usize, usize)>,
    read_phis: HashSet<Value>,
    params: HashMap<Value, (usize, u32)>,
    user_data: Option<V>,
    user_reads: BTreeMap<u32, UserData>,
    /// The [`super::shader::USER_ZERO`] dword once loaded, and whether it is
    /// currently being loaded (to prevent recursion in `user_at`).
    user_zero: Option<V>,
    user_zero_loading: bool,
    /// Promoted static table CBVs: `(table_slot, entry) -> b_reg`.
    promoted_cbvs: BTreeMap<(u8, u32), u8>,
    /// Promoted constant-offset raw table SRVs: `(table_slot, entry) -> (t_reg, max_bytes)`.
    promoted_srvs: BTreeMap<(u8, u32), (u8, u32)>,
    /// Promoted Tier-3 table SRVs: `(table_slot, entry) -> (t_reg, encoded_shape, props1)`.
    promoted_table_srvs: BTreeMap<(u8, u32), (u8, u8, u32)>,
    /// First `t_reg` belonging to the shared SRV bundle, if any.
    bundle_first: Option<u8>,
    /// Promoted table samplers: `(table_slot, entry) -> (s_reg, cmp)`.
    promoted_samplers: BTreeMap<(u8, u32), (u8, bool)>,
    /// Planned sampler descriptor tables: `(first_s_reg, table_slot, first_entry, count)`.
    promoted_sampler_tables: Vec<(u8, u8, u32, u8)>,
    /// Promoted table UAVs: `(table_slot, entry) -> (u_reg, encoded_shape, props1)`.
    promoted_table_uavs: BTreeMap<(u8, u32), (u8, u8, u32)>,
    /// Number of planned raw table SRVs ahead of any promoted raw table UAVs in
    /// `USER_PROMOTED_SRV_SHIFTS`.
    raw_uav_shift_base: u8,
    /// Hardware-RT TLAS root SRVs allocated during lowering:
    /// `(tlas_root_slot, table_root_slot, table_dword)`.
    tlas_srvs: Vec<(u8, u8, u32)>,
    /// Hardware-RT `RayQuery` lifting plan (empty unless `VICTORY_HW_RT=1`).
    rq: rayquery::Plan,
    /// Allocated DXIL `RayQuery` handle per lifted query index.
    rq_handles: HashMap<usize, V>,
    /// Cached post-loop `CommittedStatus(rq) == 1` (`i1`) per lifted query index
    /// whose query header strictly dominates all post-loop single-query attribute loads.
    rq_committed_hit: HashMap<usize, (usize, V)>,
    /// Selector DXIL `i32` PHI per cross-query merge index (`Plan::merged_queries`).
    rq_merge_phis: HashMap<usize, V>,
    /// Cached committed-hit `i1` PHI per cross-query merge index when every
    /// `Some(qi)` predecessor is dominated by `qi`'s cached `rq_committed_hit`.
    rq_merge_hit_phis: HashMap<usize, V>,
    /// Per-block memo of Duff orthonormal basis `(nx, ny, nz, s, a, b)` for
    /// `AttrKind::SynthTriVertex(1)/(2)` keyed by `(rq_handle, candidate, dxil_block)`.
    rq_duff_basis: HashMap<(V, bool, usize), [V; 6]>,
    samplers: Vec<[u32; 4]>,
    descriptors: HashMap<(Site, bool), &'a Source>,
    scalar: HashMap<Site, Address>,
    /// Values a scalar or vector instruction or a phi reads, made on first use
    /// ([`Self::read_as_number`]).
    numbers: OnceCell<HashSet<Value>>,
    /// The instructions reading each value, made on first use ([`Self::computed_with`]).
    readers: OnceCell<HashMap<Value, Vec<&'a Inst>>>,
    exports: HashMap<Site, &'a Export>,
    interps: HashMap<Site, &'a Interp>,
    handles: HashMap<(usize, Site, u8, bool, (u32, u32)), V>,
    /// Per-DXIL-block cache for [`Self::raw_heap_handle_or_null`] (`Source::Loaded`).
    raw_null_handles: HashMap<(usize, Site, u8, V), V>,
    /// Dominating-spine DXIL block of the current IR block (`#1B`): advanced
    /// strictly across `head -> join` of `end_guarded`/`end_guarded_either`
    /// and linear splits so any value emitted while `self.cur == self.spine_block`
    /// dominates the remainder of the current IR block.
    spine_block: usize,
    /// Per-IR-block dominating-spine cache for `SLOT_STRIDES` (`slot_word`).
    spine_strides: HashMap<(Site, u8), V>,
    /// Per-IR-block dominating-spine cache for `slot_buffer_kind`.
    spine_buf_kind: HashMap<(Site, u8), (V, V, V)>,
    /// Per-IR-block dominating-spine cache for `handle` (`Source::Loaded`).
    spine_handles: HashMap<(Site, u8, bool, (u32, u32)), V>,
    /// Per-IR-block dominating-spine cache for `raw_heap_handle_or_null`.
    spine_raw_null_handles: HashMap<(Site, u8, V), V>,
    /// The title's heap index of each texture handle made from the heap,
    /// for [`Lower::mark_sampled`].
    heap_indices: HashMap<V, (V, bool)>,
    /// Texture handles the image instruction being lowered read, marked
    /// after it.
    pending_marks: Vec<V>,
    /// Element strides read from the host's table by heap slot
    /// ([`super::shader::SLOT_STRIDES`]), by block and descriptor load.
    strides: HashMap<(usize, Site, u8), V>,
    /// Blocks splitting the edge from one IR block to another.
    edges: HashMap<(usize, usize), usize>,
    /// Per IR block: a `done` export is behind every lane entering it.
    exported: Vec<bool>,
    /// Reverse-postorder index per IR block.
    rpo: Vec<usize>,
    /// DXIL block each IR block ends in (guarded stores split blocks).
    tail: Vec<Option<usize>>,
    /// SM 6.0 `QuadReadLaneAt`-based 4-bit quad-liveness mask plan for pixel
    /// shaders with divergent `quad_read` sites (`VICTORY_QUAD_HELPER=1`).
    quad_mask_plan: analysis::QuadMaskPlan,
    /// Emitted `(taken_mask, not_taken_mask)` per divergent branch block in
    /// `quad_mask_plan.emit_branches` (each is a 4-bit `i32` quad mask).
    quad_branch_masks: HashMap<usize, (Option<V>, Option<V>)>,
    /// `(ir_block, ir_inst)` sites of `s_barrier` that actually need a global
    /// UAV fence (`UAVFenceGlobal`, bit `2`): both a UAV/global write reaches
    /// the barrier along some CFG path AND a buffer/image/global access is
    /// reachable after it. Pure-LDS barriers outside that set emit `1 | 8`
    /// (`GroupMemoryBarrierWithGroupSync` -> `BAR.SYNC + MEMBAR.CTA`), avoiding
    /// ~200-400 cycle `MEMBAR.GL` L1->L2 drains on NVIDIA Ada.
    uav_barriers: HashSet<(usize, usize)>,
    /// src0 of the current instruction as DPP fetched it.
    src0: Option<V>,
    /// Compute code that reads other lanes: thread ids follow the host
    /// lanes, so lane n is console lane n.
    console_lanes: bool,
    /// Mesh: the thread index in the group (made in the entry block).
    flat: Option<V>,
    /// Mesh: `(block, inst)` of a unique entry-block `s_sendmsg(GS_ALLOC_REQ)`
    /// that dominates all exports and provides exact `(vert_count, prim_count)`
    /// in `M0` for `setMeshOutputCounts`.
    mesh_alloc_site: Option<(usize, usize)>,
    /// Mesh: clamped vertex count from `GS_ALLOC_REQ` (`min(M0[9:0], max_v, threads)`)
    /// used by `emit_indices` to cull triangles referencing unwritten vertices.
    dynamic_mesh_verts: Option<V>,
    /// Mesh (`#1A`): clamped primitive count from `GS_ALLOC_REQ` when a single
    /// `exp prim` post-dominates `GS_ALLOC_REQ` (`passes == 1`), skipping the
    /// prologue `emit_mesh_cull_loop` and emitting one branchless `emitIndices`.
    dynamic_mesh_prims: Option<V>,
    /// Mesh (`VICTORY_MESH_EXACT`): non-entry `GS_ALLOC_REQ` exact count mode,
    /// plan, class, runtime clamped counts, report buffer handle/base, and verify
    /// shape tracking.
    mesh_mode: super::meshexact::MeshExact,
    mesh_plan: Option<super::meshexact::Plan>,
    mesh_class: Option<&'static str>,
    mesh_counts: Option<(V, V)>,
    mesh_report: Option<(V, V)>,
    mesh_call: Option<usize>,
    mesh_writes: Vec<usize>,
    mesh_shape: super::meshexact::Shape,
    /// Mesh: IR blocks whose `s_barrier` is left out.
    no_barrier: HashSet<usize>,
    /// IR blocks whose `s_barrier` not every lane is sure to reach (a lane
    /// branch lies between the entry and the block, or the program has a
    /// loop a lane can be cut out of): the barrier there keeps its fences
    /// and does not wait for the group ([`super::group_sync`]).
    fence_only: HashSet<usize>,
    /// A group barrier before every LDS access (a console wave run as two host waves).
    split_lds: bool,
    /// With `split_lds`, LDS accesses in lane branches: per IR block whether every lane runs
    /// it, and whether the host waves meet at its start and before its exit ([`super::lds::analyze`]).
    lds_meet: Option<(Vec<bool>, Vec<(bool, bool)>)>,
    /// A console wave64 program run as two host waves of 32 that exchange through LDS: the first
    /// of two exchange dwords, whether the group has no upper half (32 threads or fewer), and per
    /// IR block whether every lane runs it (exchanges need both halves there).
    exchange: Option<(u32, bool, Vec<bool>)>,
    /// Extra group-shared dwords used by static half-wave exchange sites.
    private_exchange_dwords: u32,
    /// Candidate trailing LDS-reuse barriers from unique-slot exchanges:
    /// `(store_block, store_inst, barrier_block, barrier_inst)`.
    trailing_exchange_barriers: Vec<(usize, u32, usize, u32)>,
    /// Same-block unique-slot half-wave LDS exchanges eligible for barrier batching.
    exchange_sites: Vec<super::bitcode::ExchangeSite>,
    /// With `exchange`: nothing is exchanged, each host wave acts as a wave
    /// of its own ([`with_local_waves`]).
    local: bool,
    /// The instruction being lowered may read a lane mask as a number under
    /// `local` (a bit count, a first set bit, `v_mbcnt`).
    local_ok: bool,
    /// With `local`: every mask read and lane read is taken per host wave
    /// ([`with_local_waves_any`]).
    local_any: bool,
    /// With `exchange`: VGPR values every lane holds alike ([`lane_uniform`]); a first-lane
    /// read of one needs nothing from the other host wave.
    uniform: HashSet<Value>,
    /// With `exchange`: the wave ORs that only steer a loop over each lane's own bits, which
    /// a host wave takes over its own lanes wherever they stand ([`super::own_bits`]).
    own_bits: super::own_bits::OwnBits,
    /// A folded program ([`with_folded`]): per IR block whether every lane runs it.
    every_lane: Option<Vec<bool>>,
    /// The console lane (0..63) of this thread, made in the entry block.
    clane: Option<V>,
    /// The first exchange dword of this thread's console wave ([`Self::exchange_pair`]).
    pair: Option<V>,
    /// A console wave64 program in host waves of 32: the LDS dword counting the console threads
    /// handed to host waves (`wave_base`), and the base made in the entry block.
    halves: Option<u32>,
    /// A program with console lanes in a group of several host waves (not `halves`): the LDS
    /// dword of `wave_base`'s counter. A host need not give a host wave a wave-aligned run of
    /// flat thread ids (NVIDIA fills 2-D groups from 16 x 2 tiles), so the waves take their
    /// console threads from a counter as with `halves` (fxceless issue #1243, Vice-Tay c125c0c).
    ticket: Option<u32>,
    wave_base: Option<V>,
    /// With `wave_base`: this thread's place among the active lanes of its host wave.
    wave_rank: Option<V>,
    /// The host waves of a console wave meet on their own ([`with_pair_meetings`]): the first
    /// of the LDS dwords that count each console wave's arrivals, and the dword of this
    /// thread's console wave (made in the entry block).
    pairs: Option<u32>,
    meeting: Option<V>,
    /// With `pairs`: the LDS accesses that need no meeting ([`LdsOrder`]).
    lds_unordered: HashSet<(usize, usize)>,
    /// LDS atomics in loops that get no meeting ([`LdsOrder::looped`]).
    lds_looped: HashSet<(usize, usize)>,
    /// With `pairs`: the console waves of the group, and the first of this console wave's
    /// exchange dwords ([`Self::exchange_dword`], made in the entry block).
    pair_waves: u32,
    pair_base: Option<V>,
    /// With `pairs`: per IR block whether every thread of the group runs it, once (no lane
    /// branch, wave-wide branch or loop between it and the entry; no loop a lane can be cut out
    /// of). None without `pairs`, or when not known.
    group_blocks: Option<Vec<bool>>,
    /// With `pairs`: a half that ran out stops writing, and a half that left is not waited
    /// for ([`pair`]); not in a dispatch counted in threads, whose lanes past the count leave
    /// before the counts of lanes that left are made.
    pair_safe: bool,
    /// With `pairs`: whether any `meet_pair()` has already been emitted earlier in RPO.
    /// Before the first `meet_pair()`, no host wave can have early-returned on poll expiry,
    /// so `lds_meeting()` in a `group_blocks` block can safely emit a single hardware
    /// `group_sync` instead of a spin-wait pair meeting.
    had_pair_meet: bool,
    /// Vertex and mesh outputs holding 16-bit values: row, whether two per
    /// dword, and the row packed after it.
    half_outputs: HashMap<u8, (bool, Option<u8>)>,
    /// How lane masks become data.
    mask_data: MaskData,
    /// The instruction being lowered may read lane masks as data.
    mask_ok: bool,
    /// Ballots of masks read as data, by low dword: (low, high).
    ballots: HashMap<Value, (V, V)>,
    /// Masks whose ballot is being built: a mask whose lane bit needs its
    /// own value as a number (an opaque mask keyed by a dword it shares
    /// with another) would otherwise recurse until the stack overflows.
    balloting: HashSet<Value>,
    /// Block writing each value.
    def_block: HashMap<Value, usize>,
    /// IR block being lowered.
    cur_ir: usize,
    /// Whole-wave sections by block and start index.
    sections: HashMap<usize, HashMap<usize, super::wave::Section>>,
    /// Values written in a section that code outside it reads.
    section_out: HashSet<Value>,
    mode16: round16::Mode,
    /// The program's constant table, its first byte from
    /// [`code_table_start`]: global, first byte, dwords.
    code_table: Option<(V, u32, u32)>,
    /// Loop headers' iteration counters (see [`LOOP_LIMIT`]): the phi by
    /// IR block, and its incoming (value, DXIL block) pairs.
    counters: HashMap<usize, (V, Vec<(V, usize)>)>,
    /// The block a loop stopped by [`LOOP_LIMIT`] leaves the program from.
    abort: Option<usize>,
    /// Mesh loops whose latches jump back unconditionally and stop at the
    /// limit through an exit of their own instead of [`Self::abort`]: by
    /// exiting block, the header and the target outside the loop.
    exit_caps: HashMap<usize, (usize, usize)>,
    /// This shader meets the two halves of each console wave on their own.
    half_meet: bool,
    /// First LDS dword of the per-wave meet table, and how many sites fit.
    meet_base: u32,
    meet_cap: u32,
    meet_waves: u32,
    /// First of three LDS dwords: meetings, wait polls, wait atomics.
    meet_tally: u32,
    meets: u32,
    /// Half-meet sites that order a shader LDS read, and those that order a write.
    lds_reads: u32,
    lds_writes: u32,
    /// The counter UAV, made once in the entry.
    meet_uav: Option<V>,
    /// The last LDS access in this block since a meet: used to omit redundant
    /// wave meetings between consecutive reads or consecutive writes of the
    /// exact same constant (e.g. unrolled LDS zero-initialisation runs).
    lds_run: Option<LdsRun>,
    /// Set when a meet cannot be placed; [`Lower::run`] then refuses the shader.
    meet_refuse: Option<&'static str>,
    /// IR blocks both halves of a console wave run ([`all_lane_blocks`]).
    wave_all: Vec<bool>,
    /// IR blocks every thread of the group runs ([`every_thread_blocks`]).
    group_all: Vec<bool>,
    /// The open block after the last half meet, when one split the current block.
    sync_block: usize,
    /// Whether this lane is within the `USER_DISPATCH_THREADS_X` count when
    /// threads past the count stay for barriers or two-wave exchanges instead
    /// of returning at entry.
    partial_active: Option<V>,
    group_barriers: u32,
    #[cfg(test)]
    half_meet_count: u32,
    #[cfg(test)]
    group_sync_blocks: Vec<usize>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LdsRun {
    /// A pure LDS read (`ds_read*`).
    Read,
    /// A pure LDS write (`ds_write*`) whose data operands are all the exact same
    /// compile-time constant (`(0, 0)` for byte-wise zero writes of any width,
    /// `(4, k)` for 32-bit-aligned writes of non-zero dword `k`).
    ConstWrite(u8, u32),
    /// Any other LDS write or atomic.
    Write,
}

/// One look in the directory of title memory ([`Lower::memory_near`]): what
/// a later load of the same 64 KiB page needs in place of a look of its own.
#[derive(Clone, Copy)]
struct Look {
    /// The IR block whose code made it. (Its values are made at the top of
    /// that block's code, in no branch of an instruction's own: they hold in
    /// every block that one dominates.)
    ir: usize,
    /// The address registers' values the load named, before its offset.
    base: (V, V),
    /// The page's number (clamped: its entry in the directory).
    page: V,
    /// The heap slot of the copy's view and the page's first byte in it.
    slot: V,
    start: V,
    /// Whether the page has a copy.
    there: V,
    /// The host block `slot` and `start` are made in (not in a branch of an
    /// instruction's own), and the handle of the view at `slot` if that
    /// block has one.
    home: usize,
    view: Option<V>,
}

/// Iterations after which a loop is left (per entry into it), unless
/// [`super::loop_limit`] says otherwise. The console runs a loop as long as
/// its data says; data the host has not mirrored yet (a null view reads
/// zeros) can make that four billion iterations, which hangs the host GPU
/// until the driver resets it. A lane that reaches the limit leaves the
/// program as killed (a pixel discards).
// shortcut: a genuine loop of more iterations than this is cut short too.
pub(super) const LOOP_LIMIT: u32 = 1 << 20;

/// Lane masks read as numbers (`s_bcnt1`, `s_ff1`, `v_mbcnt`, scalar
/// compares, bit tests) are ballots of the lanes' booleans, taken where the
/// mask is written: structurisation's `active` masks hold only lanes that
/// reach that block, so the ballot misses none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MaskData {
    /// Compute: host lane n is console lane n (the program declares the
    /// console's wave size), so ballots are the console's masks bit for bit
    /// and any use is exact.
    Console,
    /// Pixel and vertex programs: ballots over the host's wave, whatever its
    /// size. Only uses that mean the same on any wave are allowed: counts,
    /// the first lane, the count below a lane, equality (the HLSL wave
    /// operations the console compiler expands). Lane numbers stay host
    /// lanes throughout (`v_mbcnt`, `v_readlane` at a computed lane).
    Host,
    /// Mesh programs: their lanes and waves (LDS per console wave) are the
    /// console's but no host wave size can be declared.
    None,
}

/// What a value holding a lane mask read as a number stops with.
pub(super) const LANE_MASK: Why = "a lane mask read as data";
pub(super) const DIVERGENT_MASK_EXCHANGE: Why = "a lane mask exchanged where not every lane runs";
/// A mask with lanes outside EXEC where it is written, read as a number where the lanes that
/// run that block are not all of the wave.
pub(super) const MASK_ELSEWHERE: Why = "a lane mask holding lanes elsewhere read as data";

// Instructions that read a lane mask (not EXEC implicitly, not a lane's
// bit) as a number.
mod analysis;
pub use analysis::with_program;
pub use analysis::{lds_clamped, lds_clamped_mesh};
pub(super) use analysis::last_resort_wanted;
pub(in crate::emit) use analysis::once_per_thread;
use analysis::{CLAMPED, CLAMPED_MESH, lds_mesh_free};
pub(super) use analysis::{
    LdsOrder, all_lane_blocks, branches_around, lds_init_hoists, lds_order, loop_branches,
    needs_every_lane, pixel_quad_host_branches, set_needs, take_needs, wave_local,
    wide_fallback_skipped,
};
#[cfg(test)]
pub(super) use analysis::{QuadMaskSource, pixel_quad_mask_plan, wave64_why_reasons};
use analysis::{
    all_lane_blocks_of, every_thread_blocks, lane_constant_masks, lane_uniform, lds_analyze,
    lds_bounds, lds_init_hoist_on, log_wave64_why, meeting_mode, need,
};

/// The widest wave the host GPU runs (0: not known – no host-specific forms); see
/// [`set_host_max_wave`].
static HOST_MAX_WAVE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// The host GPU's `WaveLaneCountMax`: 32 lets console wave64 compute programs whose cross-lane
/// code stays inside 32-lane halves run in waves of 32 instead of being refused.
pub fn set_host_max_wave(lanes: u32) {
    HOST_MAX_WAVE.store(lanes, std::sync::atomic::Ordering::Relaxed);
}

thread_local! {
    /// See [`take_needs`].
    static NEEDS: std::cell::RefCell<Vec<usize>> = const { std::cell::RefCell::new(Vec::new()) };
    /// See [`with_local_waves`].
    static LOCAL_WAVES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static FOLDED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// See [`with_local_waves_any`].
    static LOCAL_ANY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// See [`with_pair_meetings`].
    static PAIR_MEETINGS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// See [`with_half_meets`].
    static HALF_MEETS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Runs `f` while a group of two console waves orders its halves with a per-wave meet
/// instead of a group barrier, where not every thread of the group arrives.
pub(super) fn with_half_meets<R>(f: impl FnOnce() -> R) -> R {
    let was = HALF_MEETS.replace(true);
    let r = f();
    HALF_MEETS.set(was);
    r
}

pub(super) fn half_meets() -> bool {
    HALF_MEETS.get()
}

/// Whether `half_meet_at` emits per-meet LDS tally atomics and flushes them to `SLOT_MEET`.
/// Off by default (`VICTORY_DEFRAG_TALLY=1` enables diagnostic tallies).
fn defrag_tally_on() -> bool {
    std::env::var_os("VICTORY_DEFRAG_TALLY").is_some_and(|v| v == "1")
}

/// LDS dwords a host thread group has (D3D12: 32 KiB).
const HOST_LDS_DWORDS: u32 = 8192;

/// 人脸重定位计算产生的会合点数量，整个进程共用一个计数器。
static MEET_SITES: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
/// Of those sites, the ones that order a shader LDS read, and a shader LDS write.
static MEET_LDS_READS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static MEET_LDS_WRITES: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

pub(super) fn meet_sites() -> u32 {
    MEET_SITES.load(std::sync::atomic::Ordering::Relaxed)
}

/// Shader LDS reads and writes that got their own half-meet, or `(0, 0)` before translation.
pub(super) fn meet_lds_sites() -> (u32, u32) {
    (
        MEET_LDS_READS.load(std::sync::atomic::Ordering::Relaxed),
        MEET_LDS_WRITES.load(std::sync::atomic::Ordering::Relaxed),
    )
}

/// Runs `f` with the two host waves of each console wave meeting on their own
/// ([`Lower::meet`]) in console wave64 programs on 32-lane hosts whose thread group holds
/// several console waves, instead of with the whole group. Every console wave of such a group
/// takes its wave-wide branches ([`crate::structure::structure_wide`]) its own way, as the
/// console does: a group barrier inside one would wait for threads that took the other way.
/// The meeting is an LDS counter per console wave that its 64 lanes count up and wait on
/// (spinning, bounded): the host has no barrier for part of a group. Groups of whole console
/// waves only.
pub(super) fn with_pair_meetings<R>(f: impl FnOnce() -> R) -> R {
    let was = PAIR_MEETINGS.replace(true);
    let r = f();
    PAIR_MEETINGS.set(was);
    r
}

/// Polls of a meeting's counter before a host wave goes on without its partner
/// ([`Lower::meet`]): a partner that never comes (lanes cut out of a loop at
/// [`LOOP_LIMIT`]) costs wrong values, not a hung card. A poll is a few hundred
/// nanoseconds; the partner, in the same group on the same unit, is at most a memory
/// fetch behind.
const MEETING_POLLS: u32 = 1 << 12;

/// As [`with_local_waves`], with every other use of a lane mask as a number
/// and every lane read and write taken per host wave too: the program runs
/// as it would on a console of 32-lane waves, lanes numbered 0..31 or
/// 32..63 by half. Right for code that only relies on what HLSL's wave
/// operations promise; a program that takes one wave to be its whole
/// thread group gets per-half results. The last resort for programs that
/// do not translate otherwise.
pub(super) fn with_local_waves_any<R>(f: impl FnOnce() -> R) -> R {
    let was = LOCAL_ANY.replace(true);
    let r = with_local_waves(f);
    LOCAL_ANY.set(was);
    r
}

/// Runs `f` with console wave64 programs on 32-lane hosts lowered with each
/// host wave as a wave of its own ("local"): no exchange between the two
/// halves of a console wave, so no barriers and no need for every lane to
/// reach the code. What HLSL's wave operations promise holds for any
/// division of the threads into waves, and the idiom the title's compute
/// programs use them for does not care which wave a thread is in: count or
/// sum over the wave, the first lane reserves that many slots with an atomic
/// add, every lane takes the base (`WaveReadLaneFirst`) plus its prefix.
/// Each lane still gets a slot of its own; only the order differs.
/// Only that idiom's operations are lowered this way: a lane mask read as
/// a number by anything but a bit count, a first-set-bit or `v_mbcnt`, and
/// lane reads and writes outside whole-wave sections, stop the translation.
/// shortcut: where a count or sum goes is not checked. A program that uses
/// a wave-wide result as data for the whole console wave (a tile's maximum,
/// say, with one wave per thread group) gets its half's result. It is used
/// only for programs that do not translate otherwise.
/// Lowers a folded program (`crate::fold`): one host wave is one console wave, so a mask
/// written in a block every lane runs is a ballot of every console lane's bit, whatever
/// lanes it holds outside EXEC ([`Lower::mask_dword`]).
pub(super) fn with_folded<R>(f: impl FnOnce() -> R) -> R {
    let was = FOLDED.replace(true);
    let r = f();
    FOLDED.set(was);
    r
}

pub(super) fn with_local_waves<R>(f: impl FnOnce() -> R) -> R {
    let was = LOCAL_WAVES.replace(true);
    let r = f();
    LOCAL_WAVES.set(was);
    r
}

/// `VICTORY_F16_NEAREST=1`: the results of 16-bit float operations (`v_add_f16`,
/// `v_mul_f16`, `v_cvt_f16_f32` ...) are rounded to nearest as the console rounds them
/// ([`Lower::f16_nearest`]) instead of as the host's `f32tof16` does (toward zero on NVIDIA:
/// the last place of a result that is not exact is then one lower than the console's).
/// Off by default: it is exact but untried in a game run, and adds instructions to every
/// such operation. The wave sum of 16-bit floats ([`Lower::half_sum`]) is always exact.
fn f16_nearest_on() -> bool {
    #[cfg(test)]
    if let Some(on) = TEST_F16_NEAREST.get() {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_F16_NEAREST").is_some_and(|v| v == "1"))
}

#[cfg(test)]
thread_local! {
    /// A test's choice for [`f16_nearest_on`], for its thread only.
    pub(super) static TEST_F16_NEAREST: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    /// A test's choice for [`filter_3d_on`], for its thread only.
    pub(super) static TEST_FILTER_3D: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// `VICTORY_FILTER_3D=1`: a level-0 sample of a 3D texture with an immediate
/// sampler that filters linearly and clamps (`image_sample_lz`: the colour
/// grading's 33^3 and 64^3 tables in PS_CompositeNMB) is done in the shader:
/// the eight texels around the point are read as they are (`textureLoad`)
/// and weighted by distance, instead of the card's filtered sample.
/// Off by default: an experiment. In some runs the composite's first table
/// came out unfiltered (each pixel exactly one table entry: posterized light
/// in steps of 0.44 stops, green and magenta fringes where the channels step
/// apart), with every static part right: the root signature's sampler
/// linear, the view a Texture3D of the 33^3 RGBA16F texture, its contents
/// smooth, and the card filtering such a texture in a test program. Reads
/// that bypass the sampler say whether the sampling is what fails.
fn filter_3d_on() -> bool {
    #[cfg(test)]
    if let Some(on) = TEST_FILTER_3D.get() {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_FILTER_3D").is_some_and(|v| v == "1"))
}

/// Whether immediate sampler words filter linearly in both directions
/// (any mip filter) without anisotropy, comparison or min/max reduction,
/// and clamp on all three axes: what [`filter_3d_on`] does by hand.
fn linear_clamp_sampler(words: &[u32]) -> bool {
    let Some(&[w0, w1, w2, w3]) = words.get(..4) else {
        return false;
    };
    let s = super::sampler::StaticSampler::from_words([w0, w1, w2, w3]);
    s.filter & !1 == 0x14 && s.address == [3, 3, 3]
}

/// Whether LDS atomics in loops go without a meeting of the host waves ([`LdsOrder::looped`];
/// `VICTORY_LDS_LOOP_ATOMICS=0`: they meet, as before 2026-11-27).
fn loop_atomics_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_LDS_LOOP_ATOMICS").is_none_or(|v| v != "0"))
}

#[cfg(test)]
thread_local! {
    /// A test's choice for [`super::hw_rt`], for its thread only.
    pub(super) static TEST_HW_RT: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// `VICTORY_WAVE_OWN_BITS=0`: a wave OR where not every lane runs is refused as before
/// ([`super::own_bits`]).
fn own_bits_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_WAVE_OWN_BITS").is_none_or(|v| v != "0"))
}

/// `VICTORY_QUAD_DIVERGENT=0`: a pixel quad read inside divergent control flow is refused as
/// before, and the whole program with it. On (the default), it is read with the host's quad
/// operations where it stands. Where its whole quad takes the branch (what the title's
/// programs do: they branch on what a quad shares, a material or a sample) the read is the
/// console's. A lane of the quad that took the other way gives what the host has for it, where
/// the console gives its register or 0. Refusing dropped every draw with one of these programs:
/// about a quarter of the title's shaders.
pub(super) fn quad_divergent_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_QUAD_DIVERGENT").is_none_or(|v| v != "0"))
}

thread_local! {
    /// Whether pixel programs translate for the console's sample mask ([`with_pixel_mask`]).
    static PIXEL_MASK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Runs `f` (a translation) with pixel programs made for draws under the
/// console's sample mask (`OMSetSampleMaskX`): each pixel whose position in
/// its 2x2 quad has its bit clear in the dword the host sets
/// ([`super::USER_PIXEL_MASK`]) is discarded at entry, and the program loses
/// the console's early depth test (a discarded pixel must not write depth).
/// The title fades between the levels of detail of an object this way: the
/// old and the new one drawn with complementary masks, a quarter of each
/// quad more every few frames. Host pipelines have no such per-draw mask,
/// so the host draws these draws with this second translation, and every
/// other draw with the first.
pub fn with_pixel_mask<T>(f: impl FnOnce() -> T) -> T {
    let before = PIXEL_MASK.replace(true);
    let out = f();
    PIXEL_MASK.set(before);
    out
}

#[cfg(test)]
thread_local! {
    /// [`sampled_marks_on`] for a test's thread alone.
    pub(crate) static SAMPLED_MARKS_HERE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// `VICTORY_SAMPLED_MARKS=1` (off by default): texture reads and samples
/// through a slot picked from the heap set that slot's bit in
/// [`super::shader::SLOT_SAMPLED`].
pub fn sampled_marks_on() -> bool {
    #[cfg(test)]
    if let Some(on) = SAMPLED_MARKS_HERE.get() {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_SAMPLED_MARKS").is_some_and(|v| v == "1"))
}

/// What the translator was told of the host, for a cache's key: the widest
/// wave, the view heap's limit, where the raw twins of its views start, and
/// what it writes for the console's own hardware.
pub fn host_settings() -> [u32; 4] {
    [host_max_wave(), super::shader::view_heap_limit(), super::shader::raw_views(), host_rdna()]
}

static HOST_RDNA: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Tells the translator that the host's shaders run on AMD RDNA hardware
/// ([`super::rdna_float`]).
pub fn set_host_rdna(on: bool) {
    HOST_RDNA.store(on, std::sync::atomic::Ordering::Relaxed);
}

#[cfg(test)]
thread_local! {
    /// A test's choice for [`host_rdna`], for its thread only.
    pub(super) static TEST_RDNA: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) };
}

/// The bits of [`super::rdna`] that count on this host.
pub(super) fn host_rdna() -> u32 {
    #[cfg(test)]
    if let Some(bits) = TEST_RDNA.get() {
        return bits;
    }
    if HOST_RDNA.load(std::sync::atomic::Ordering::Relaxed) { super::rdna_float() } else { 0 }
}

/// The refusal of a first half of an interpolation whose result is read
/// as data ([`Lower::interp`]).
pub(super) const FIRST_HALF: &str = "the first half of an interpolation";

thread_local! {
    /// Whether first halves of interpolations are evaluated as the pair
    /// they start ([`with_first_half_pairs`]).
    static FIRST_HALF_PAIRS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Runs `translate` with first halves of interpolations evaluated as the
/// pair they start: the translation of a program refused with
/// [`FIRST_HALF`] (`VICTORY_FIRST_HALF=0`: refused again, as before).
pub(super) fn with_first_half_pairs<R>(translate: impl FnOnce() -> R) -> R {
    let before = FIRST_HALF_PAIRS.replace(true);
    let result = translate();
    FIRST_HALF_PAIRS.set(before);
    result
}

/// Whether programs with console lanes in groups of several host waves take their console
/// threads from a group counter (`ticket`). `VICTORY_THREAD_TICKET=0`: as before.
fn ticket_on() -> bool {
    std::env::var_os("VICTORY_THREAD_TICKET").is_none_or(|v| v != "0")
}

pub(super) fn host_max_wave() -> u32 {
    #[cfg(test)]
    if let Some(lanes) = TEST_HOST_WAVE.get() {
        return lanes;
    }
    HOST_MAX_WAVE.load(std::sync::atomic::Ordering::Relaxed)
}

#[cfg(test)]
thread_local! {
    /// A test's host wave size, for its thread only ([`set_host_max_wave`] is the process's).
    pub(super) static TEST_HOST_WAVE: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) };
}

pub(super) fn reads_mask_as_data(st: &Structured, i: &Inst) -> bool {
    // A scalar select uses the condition of the whole guest wave, even
    // when the preceding mask operation has no scalar-dword consumers.
    if matches!(i.fields, Fields::Sop { .. } | Fields::Valu(_))
        && i.read(Reg::Scc).is_some_and(|s| st.scc_some.contains_key(&s))
    {
        return true;
    }
    let is_mask = |v: Value| st.masks.contains_key(&v) || st.highs.contains_key(&v);
    let ops: Vec<&Operand> = match &i.fields {
        // A mask operation (its result a mask) is no data use.
        Fields::Sop { .. }
            if i.writes
                .iter()
                .any(|&(r, w)| matches!(r, Reg::S(_)) && is_mask(w)) =>
        {
            return false;
        }
        Fields::Sop { src, .. } => src.iter().collect(),
        Fields::Valu(v)
            if !matches!(i.name(), "v_cndmask_b32") && !i.name().contains("_co_ci_") =>
        {
            v.src.iter().collect()
        }
        _ => return false,
    };
    ops.into_iter().any(|op| match *op {
        Operand::Scalar { code, .. } if code != NULL => i.read(Reg::S(code)).is_some_and(is_mask),
        _ => false,
    })
}

/// A select (`v_cndmask_b32`) on a mask the code holds as a number, not one it
/// tracks as lanes (a constant bit pattern, one loaded from memory): the
/// lowering takes this lane's bit of it, which is the console's bit only where
/// host lanes are the console's.
pub(super) fn selects_on_mask_data(st: &Structured, i: &Inst) -> bool {
    let Fields::Valu(v) = &i.fields else {
        return false;
    };
    i.name() == "v_cndmask_b32"
        && matches!(v.src.get(2), Some(&Operand::Scalar { code, .. })
            if i.read(Reg::S(code)).is_some_and(|m| !st.masks.contains_key(&m)))
}

/// The parameters packing 16-bit rows two per dword and where each lays
/// its elements out: (first row, [(dword, register, column, columns)]).
///
/// The console gives every 16-bit element whole dwords. A parameter leads
/// with the first element of its first row, then the first element of its
/// second row. An element that shares a register behind another one (the
/// signature packs a short element into the free columns of an earlier
/// register) is NOT in that row's halves: it follows in the first
/// parameter, in row order, that has whole dwords left.
/// The title's packed pedestrian shaders show both cases: TEXCOORD7 (register 1,
/// columns 2-3, behind the two columns of TEXCOORD0) is exported in dword 3
/// of parameter 0, after TEXCOORD1's two dwords; TEXCOORD6 (register 4,
/// column 3, behind the three columns of TEXCOORD4) in dword 3 of
/// parameter 3, after TEXCOORD5 and TEXCOORD7, while the high half of
/// TEXCOORD4's second dword stays zero.
type PackedLayout = Vec<(u8, Vec<(u8, u8, u8, u8)>)>;

fn packed_layout(elements: &[SigElement], packs: &[(u8, Option<u8>)]) -> PackedLayout {
    let of_row = |r: u8| {
        let mut of: Vec<&SigElement> = elements
            .iter()
            .filter(|e| e.row == Some(u32::from(r)))
            .collect();
        of.sort_by_key(|e| e.col);
        of
    };
    let mut packs = packs.to_vec();
    packs.sort_unstable();
    packs.dedup_by_key(|p| p.0);
    // Per parameter: its first row, the dwords used, the elements.
    let mut layout: Vec<(u8, u8, Vec<(u8, u8, u8, u8)>)> = Vec::new();
    let mut behind = Vec::new();
    for &(a, b) in &packs {
        let mut placed = Vec::new();
        let mut at = 0u8;
        if !of_row(a).is_empty() {
            for r in [Some(a), b].into_iter().flatten() {
                let of = of_row(r);
                let Some((lead, more)) = of.split_first() else {
                    continue;
                };
                placed.push((at, r, lead.col, lead.cols));
                at += lead.cols.div_ceil(2);
                behind.extend(more.iter().map(|e| (r, e.col, e.cols)));
            }
        }
        layout.push((a, at, placed));
    }
    behind.sort_unstable();
    for (r, col, cols) in behind {
        let need = cols.div_ceil(2);
        if let Some(p) = layout.iter_mut().find(|p| p.1 + need <= 4) {
            p.2.push((p.1, r, col, cols));
            p.1 += need;
        }
    }
    layout.into_iter().map(|(a, _, of)| (a, of)).collect()
}

/// Where half `h` (dword h / 2, the high half when odd) of the parameter
/// whose first 16-bit row is `a` comes from: a register and column of
/// `elements`, none for padding ([`packed_layout`]; `packs` lists every
/// parameter packing two 16-bit rows per dword).
fn packed_half(
    elements: &[SigElement],
    packs: &[(u8, Option<u8>)],
    a: u8,
    h: u8,
) -> Option<(u8, u8)> {
    let layout = packed_layout(elements, packs);
    let (_, of) = layout.iter().find(|p| p.0 == a)?;
    of.iter().find_map(|&(dword, row, col, cols)| {
        let k = h.checked_sub(2 * dword)?;
        (k < cols).then_some((row, col + k))
    })
}

/// The pixel inputs packing two 16-bit rows per dword, as (first row,
/// second row) ([`packed_layout`]).
fn input_packs(io: &StageIo, inputs: &[SigElement]) -> Vec<(u8, Option<u8>)> {
    let StageIo::Ps {
        inputs: entries, ..
    } = io
    else {
        return Vec::new();
    };
    let partners = half_input_partners(io, inputs);
    entries
        .iter()
        .filter(|i| i.fp16 && i.pack2)
        .map(|i| {
            let b = if i.row2 != i.row {
                Some(i.row2)
            } else {
                partners.get(&i.row).copied()
            };
            (i.row, b)
        })
        .collect()
}

/// Vertex or mesh outputs of 16-bit values (see [`Lower::half_outputs`]):
/// a packed row's partner is the next 16-bit row of the signature that no
/// output entry names, taken in row order.
fn half_outputs(io: &StageIo, outputs: &[SigElement]) -> HashMap<u8, (bool, Option<u8>)> {
    let entries = match io {
        StageIo::Vs { outputs, .. } => outputs,
        StageIo::Ms(ms) => &ms.outputs,
        _ => return HashMap::new(),
    };
    let per_vertex = || entries.iter().filter(|o| o.param & 0x80 == 0);
    let mut free: Vec<u8> = outputs
        .iter()
        .filter(|e| e.half && e.kind == 0)
        .filter_map(|e| u8::try_from(e.row?).ok())
        .filter(|&r| !per_vertex().any(|o| o.row == r))
        .collect();
    free.sort_unstable();
    free.dedup();
    let mut halves: Vec<_> = per_vertex().filter(|o| o.fp16).collect();
    halves.sort_by_key(|o| o.row);
    halves
        .into_iter()
        .map(|o| {
            let b = o
                .pack2
                .then(|| free.iter().position(|&r| r > o.row))
                .flatten();
            (o.row, (o.pack2, b.map(|i| free.remove(i))))
        })
        .collect()
}

/// Pixel inputs packing two 16-bit rows per dword whose second row the
/// metadata leaves out (`row2` = `row`): as for outputs
/// ([`half_outputs`]), the next 16-bit row of the signature that no input
/// entry names, taken in row order (rows the metadata does give are taken
/// first).
fn half_input_partners(io: &StageIo, inputs: &[SigElement]) -> HashMap<u8, u8> {
    let StageIo::Ps {
        inputs: entries, ..
    } = io
    else {
        return HashMap::new();
    };
    let packed = || entries.iter().filter(|i| i.fp16 && i.pack2);
    let mut free: Vec<u8> = inputs
        .iter()
        .filter(|e| e.half && e.kind == 0)
        .filter_map(|e| u8::try_from(e.row?).ok())
        .filter(|&r| !entries.iter().any(|i| i.row == r))
        .filter(|&r| !packed().any(|i| i.row2 != i.row && i.row2 == r))
        .collect();
    free.sort_unstable();
    free.dedup();
    let mut missing: Vec<_> = packed().filter(|i| i.row2 == i.row).collect();
    missing.sort_by_key(|i| i.row);
    let mut partners = HashMap::new();
    for i in missing {
        if let Some(k) = free.iter().position(|&r| r > i.row) {
            partners.insert(i.row, free.remove(k));
        }
    }
    partners
}

/// Computes the exact `(block, inst)` sites of `s_barrier` that require a
/// global UAV fence (`UAVFenceGlobal`, bit `2`): any `s_barrier` reachable along
/// a CFG path after a live UAV/global store or atomic (including loop back-edges).
///
/// Pure-LDS barriers before any UAV/global write (e.g. LDS reduction / tile
/// staging barriers preceding an epilogue buffer/image write) are excluded,
/// downgrading `AllMemoryBarrierWithGroupSync` (`MEMBAR.GL`) to
/// `GroupMemoryBarrierWithGroupSync` (`BAR.SYNC + MEMBAR.CTA`) bit-exactly while
/// preserving cross-threadgroup visibility fences after stores/atomics.
fn uav_barrier_sites(p: &Program, rq: &rayquery::Plan) -> HashSet<(usize, usize)> {
    let is_uav_write = |i: &Inst| -> bool {
        match i.fields {
            Fields::Image { .. } | Fields::Buffer { .. } | Fields::Smem { .. } => {
                i.name().contains("store") || i.name().contains("atomic")
            }
            Fields::Flat { .. } => {
                (i.name().starts_with("global_") || i.name().starts_with("flat_"))
                    && !i.name().contains("_load_")
            }
            _ => false,
        }
    };
    let n = p.blocks.len();
    if n == 0 {
        return HashSet::new();
    }
    let mut blk_writes = vec![false; n];
    let mut any_barrier = false;
    let mut any_write = false;
    for (b, blk) in p.blocks.iter().enumerate() {
        for (i, inst) in blk.insts.iter().enumerate() {
            if rq.is_eliminated(b, i) {
                continue;
            }
            if matches!(inst.fields, Fields::Sopp { .. }) && inst.name() == "s_barrier" {
                any_barrier = true;
            }
            if is_uav_write(inst) {
                blk_writes[b] = true;
                any_write = true;
            }
        }
    }
    if !any_barrier || !any_write {
        return HashSet::new();
    }
    let succs: Vec<Vec<usize>> = p.blocks.iter().map(|blk| blk.exit.successors()).collect();
    // Forward dataflow: can a UAV write reach entry of block `b`?
    let mut write_in = vec![false; n];
    let mut changed = true;
    while changed {
        changed = false;
        for b in 0..n {
            if write_in[b] || blk_writes[b] {
                for &s in &succs[b] {
                    if !write_in[s] {
                        write_in[s] = true;
                        changed = true;
                    }
                }
            }
        }
    }
    let mut sites = HashSet::new();
    for (b, blk) in p.blocks.iter().enumerate() {
        let mut written_so_far = write_in[b];
        for (i, inst) in blk.insts.iter().enumerate() {
            if rq.is_eliminated(b, i) {
                continue;
            }
            if matches!(inst.fields, Fields::Sopp { .. })
                && inst.name() == "s_barrier"
                && written_so_far
            {
                sites.insert((b, i));
            }
            if is_uav_write(inst) {
                written_so_far = true;
            }
        }
    }
    sites
}

/// Where a program's constant table starts in its code: where its
/// instructions end, unless a load at a fixed offset reads below that (then
/// at `lowest`, the lowest offset any load or descriptor names). The
/// program's constants follow its instructions, and a load at a computed
/// offset reads them, not instruction bytes. A table from offset 0 holds
/// those bytes as constants, and the driver reserves video memory for it in
/// every thread (desplmfao's change, Marvisak/VIctory#2143).
pub(super) fn code_table_start(p: &Program, addresses: &[&Address], lowest: u32) -> u32 {
    let code_end = p
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .map(|i| i.machine.offset + 4 * i.machine.words.len())
        .max()
        .unwrap_or(0) as u32;
    let fixed_below = addresses
        .iter()
        .any(|a| a.dynamic.is_none() && a.offset < code_end);
    if fixed_below {
        lowest
    } else {
        lowest.max(code_end & !3)
    }
}

fn unsupported(offset: usize, what: Why) -> Stop {
    Stop::Fail(ShaderError::Unsupported { offset, what })
}

fn has_memory_or_export_side_effect(inst: &Inst) -> bool {
    let name = inst.name();
    matches!(inst.fields, Fields::Exp { .. })
        || (name == "s_sendmsg" && matches!(inst.fields, Fields::Sopp { imm } if imm & 0xF == GS_ALLOC_REQ))
        || matches!(inst.fields, Fields::Flat { .. }) && !name.starts_with("global_load_")
        || name.contains("store")
        || name.contains("atomic")
        || matches!(inst.fields, Fields::Ds { .. })
            && !(name.starts_with("ds_read") || name.starts_with("ds_swizzle") || name.contains("permute"))
}

fn whole_wave_side_effect(inst: &Inst) -> bool {
    has_memory_or_export_side_effect(inst)
        || inst.name() == "s_barrier"
        || matches!(inst.fields, Fields::Buffer { lds: true, .. } | Fields::Flat { lds: true, .. })
}

/// Whether a program's constant table starts where its instructions end
/// ([`code_table_start`]; `VICTORY_CODE_TABLE_AFTER=1`) instead of at the
/// lowest offset any load or descriptor names. Off by default.
///
/// A table from offset 0 is the whole program (16 to 18 KiB in the lighting
/// computes), which NVIDIA's compiler copies into every thread's local memory:
/// Xid 13 on an RTX 5090, gigabytes of video memory reserved on an RTX 5080.
/// Taken by default, the shorter table cost an RTX 3080 Ti 76 to 224 ms of card
/// time a frame instead of 18 to 19 on the Series X profile, with the picture
/// unchanged (A/B on #550); a computed load below the start reads the last
/// dword there, not the code's bytes. The switch is in the shader cache's key.
pub(super) fn code_table_after() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_CODE_TABLE_AFTER").is_some_and(|v| v == "1"))
}

impl<'a> Lower<'a> {
    fn new(x: &'a Parts<'a>, bad: &'a HashMap<Value, Why>) -> Self {
        let p = x.p;
        let mut phi_at = HashMap::new();
        for (b, block) in p.blocks.iter().enumerate() {
            for (i, phi) in block.phis.iter().enumerate() {
                phi_at.insert(phi.value, (b, i));
            }
        }
        let mut s = Shader::new(x.native.stage == HwStage::Ps);
        s.inputs = x.inputs.clone();
        s.outputs = x.outputs.clone();
        // The console's early depth test, where it asks for one and the
        // switch is on (`VICTORY_EARLY_DEPTH`).
        if let StageIo::Ps { db_shader_control, .. } = &x.native.io
            && super::early_depth_of(*db_shader_control, &s.outputs, super::early_depth())
                == super::EarlyDepth::Given
        {
            s.flags |= flags::EARLY_DEPTH_STENCIL;
        }
        let rq = rayquery::analyze(x);
        let rq_ref = &rq;
        let live_insts = || {
            p.blocks.iter().enumerate().flat_map(move |(b, blk)| {
                blk.insts
                    .iter()
                    .enumerate()
                    .filter(move |&(i, _)| !rq_ref.is_eliminated(b, i))
                    .map(|(_, inst)| inst)
            })
        };
        let insts = || p.blocks.iter().flat_map(|b| &b.insts);
        let uav_barriers = uav_barrier_sites(p, &rq);
        let mut console_lanes = false;
        // LDS accesses get a group barrier each (a console wave split in two host waves)
        let mut split_lds = false;
        // with `split_lds`, LDS accesses in lane branches: the blocks every lane runs, and
        // where the host waves meet around those branches (`lds_analyze`)
        let mut lds_meet: Option<(Vec<bool>, Vec<(bool, bool)>)> = None;
        // a console wave64 program in two host waves of 32 (`exchange`)
        let mut exchange: Option<(u32, bool, Vec<bool>)> = None;
        // a console wave64 program in host waves of 32: the LDS dword of `wave_base`'s counter
        let mut halves: Option<u32> = None;
        // console lanes in a group of several host waves: the LDS dword of `wave_base`'s counter
        let mut ticket: Option<u32> = None;
        // its host waves meet per console wave (`with_pair_meetings`): the first counter's dword
        let mut pairs: Option<u32> = None;
        let mut pair_waves = 0;
        // (and only around the LDS accesses whose order counts)
        let lds_order = {
            let all = if PAIR_MEETINGS.get() || loop_atomics_on() { lds_order(p, x.st) } else { LdsOrder::default() };
            let looped = if loop_atomics_on() { all.looped } else { HashSet::new() };
            if PAIR_MEETINGS.get() {
                LdsOrder { looped, unordered: all.unordered, unstable: all.unstable }
            } else {
                LdsOrder { looped, ..LdsOrder::default() }
            }
        };
        let lds_no_meeting: HashSet<(usize, usize)> =
            lds_order.unordered.union(&lds_order.looped).copied().collect();
        if let StageIo::Cs(cs) = x.native.io {
            s.threads = Some(cs.threads);
            // Lifted `RayQuery` loops (`VICTORY_HW_RT=1`) may have taken every
            // LDS access with them; with the switch off `rq` is empty and this
            // is the console's LDS size as before.
            let has_live_lds = !rq.is_active()
                || live_insts().any(|i| {
                    matches!(i.fields, Fields::Ds { .. })
                        && !(i.name().starts_with("ds_swizzle") || i.name().contains("permute"))
                });
            s.lds_dwords = if has_live_lds { cs.lds_bytes() / 4 } else { 0 };
            s.title_lds_dwords = s.lds_dwords;
            // Code reading other lanes needs the console's wave size and
            // lane order; so do lane masks read as numbers, and LDS shared
            // within one wave, where the console compiler leaves out barriers.
            console_lanes = live_insts().any(|i| {
                let n = i.name();
                n.starts_with("ds_swizzle")
                    || n.contains("permute")
                    || n.starts_with("v_permlane")
                    || n.starts_with("v_mbcnt")
                    || matches!(n, "v_readlane_b32" | "v_writelane_b32")
                    || matches!(&i.fields, Fields::Valu(v) if v.dpp.is_some())
                    || reads_mask_as_data(x.st, i)
                    || selects_on_mask_data(x.st, i)
            }) || (!rq.is_active() && lane_constant_masks(x.st))
                // (a branch the wave takes together asks the wave)
                || !x.st.wide.is_empty();
            let mut wave = if x.native.wave64 { 64 } else { 32 };
            let group = cs.threads.iter().product::<u32>();
            let one_wave = group <= wave;
            // Half-wave operations can run on independent Wave32s. Cross-half operations
            // and LDS sharing across halves need explicit coordination.
            if wave == 64 && host_max_wave() == 32 && (console_lanes || one_wave && s.lds_dwords > 0) {
                let crosses = live_insts().any(|i| {
                    let n = i.name();
                    n.starts_with("v_mbcnt")
                        || matches!(n, "v_readlane_b32" | "v_writelane_b32")
                        || n.starts_with("ds_permute")
                        || reads_mask_as_data(x.st, i)
                }) || (!rq.is_active() && lane_constant_masks(x.st))
                    || !x.st.wide.is_empty();
                if !crosses && (s.lds_dwords == 0 || group <= 32) {
                    wave = 32;
                } else {
                    // (Groups of several console waves too: each console wave is two host
                    // waves, which exchange through their own pair of dwords.)
                    // LDS the console shares within its one wave without barriers: split into
                    // two waves of 32, a group barrier before every LDS access keeps their order
                    // – where every thread of the group gets there (no lane branch around it,
                    // no guard), else a barrier would hang the group
                    // (with console waves meeting on their own, only the accesses whose order
                    // counts: [`LdsOrder`])
                    let lds = |b: usize, k: usize, i: &Inst| {
                        matches!(i.fields, Fields::Ds { .. })
                            && !(i.name().starts_with("ds_swizzle") || i.name().contains("permute"))
                            && !lds_no_meeting.contains(&(b, k))
                    };
                    if let Some(all) = all_lane_blocks(x.st) {
                        let ok = p.blocks.iter().enumerate().all(|(b, blk)| {
                            blk.insts.iter().enumerate().all(|(k, inst)| {
                                rq.is_eliminated(b, k) || !lds(b, k, inst) || all.get(b).copied().unwrap_or(false)
                            })
                        });
                        let mut lds_ok = !(s.lds_dwords > 0 && group > 32) || ok;
                        let mut lds_refusal: Option<super::lds::Refusal> = None;
                        if !lds_ok {
                            match lds_analyze(p, x.st, x.io, x.res, cs, &all, &lds_no_meeting) {
                                Ok(meet) => {
                                    lds_meet = Some((all.clone(), meet));
                                    lds_ok = true;
                                }
                                Err(reason) => {
                                    lds_refusal = Some(reason);
                                }
                            }
                        }
                        if !lds_ok {
                            // (the blocks whose LDS accesses not every lane runs: with the
                            // branches around them taken wave-wide they get their barriers)
                            for (b, blk) in p.blocks.iter().enumerate() {
                                if !all.get(b).copied().unwrap_or(false)
                                    && blk.insts.iter().enumerate().any(|(k, inst)| !rq.is_eliminated(b, k) && lds(b, k, inst))
                                {
                                    need(b);
                                }
                            }
                        }
                        if lds_ok {
                            wave = 32;
                            split_lds = s.lds_dwords > 0 && group > 32;
                            if crosses {
                                // lanes 32..63 are the other host wave: masks, lane reads and lane
                                // numbers go through two exchange dwords past the program's LDS
                                exchange = Some((s.lds_dwords, group <= 32, all));
                                s.lds_dwords += 2 * group.div_ceil(64);
                            }
                        }
                        // `VICTORY_WAVE_WHY=1`: why a program keeps 64-lane waves (one line per reason)
                        if wave == 64 && std::env::var_os("VICTORY_WAVE_WHY").is_some() {
                            log_wave64_why(p, x.st, group, s.lds_dwords > 0, false, lds_refusal);
                        }
                    } else if wave == 64 && std::env::var_os("VICTORY_WAVE_WHY").is_some() {
                        log_wave64_why(p, x.st, group, s.lds_dwords > 0, true, None);
                    }
                }
            }
            if wave == 32 && x.native.wave64 {
                // console threads go to host waves in the order the waves take them (`wave_base`)
                halves = Some(s.lds_dwords);
                s.lds_dwords += 1;
                if PAIR_MEETINGS.get() && group > 64 && group % 64 == 0 && (split_lds || exchange.is_some()) {
                    // a counter per console wave, then two exchange buffers of four dwords each,
                    // then the dwords of [pair]'s area
                    pairs = Some(s.lds_dwords);
                    pair_waves = group / 64;
                    s.lds_dwords += (9 + pair::AREA_DWORDS) * pair_waves;
                }
            } else if console_lanes
                && group > wave
                && ticket_on()
                && (s.lds_dwords < HOST_LDS_DWORDS || cs.threads[1] * cs.threads[2] != 1)
            {
                // the flat id rounded down is not a host wave's base on every host (#1243: NVIDIA
                // fills 2-D groups from 16 x 2 tiles). A group in one dimension whose LDS has no
                // dword left for the counter (`CS_CollectTriangles_Meshlets` folded: 8,192 of its
                // own) does without: its host waves hold 32-aligned runs of flat ids. A 2-D one
                // takes it and is refused past the host's 32 KiB (`run`).
                ticket = Some(s.lds_dwords);
                s.lds_dwords += 1;
            }
            if console_lanes || one_wave && s.lds_dwords > 0 {
                s.wave_size = Some(wave);
            }
        }
        // A loop closed by a plain jump: a lane still in it at the iteration limit leaves the
        // program there (`abort_block`), so no block is sure to see every thread of the group.
        let cut_short = {
            let order = crate::ir::reverse_postorder(&p.blocks);
            let mut place = vec![usize::MAX; p.blocks.len()];
            for (n, &b) in order.iter().enumerate() {
                place[b] = n;
            }
            let back = |from: usize, to: usize| {
                let at = |b: usize| place.get(b).copied().unwrap_or(usize::MAX);
                at(from) != usize::MAX && at(to) <= at(from)
            };
            x.st.exits.iter().enumerate().any(|(b, e)| matches!(*e, LaneExit::Jump(t) if back(b, t)))
        };
        // Room for one dword pair per console wave per meet, behind the program's LDS.
        // Cap at 128 sites (unless `VICTORY_DEFRAG_TALLY=1`) so multi-wave shaders keep
        // high SM occupancy (~2 KiB vs 32 KiB) and leave ample LDS for unique private
        // `wave_exchange_*` slots (`batch_exchange_barriers` / `prune_exchange_barriers`).
        let half_meet = HALF_MEETS.get() && s.wave_size == Some(32);
        let (meet_base, meet_cap, meet_waves, meet_tally, wave_all, group_all) = if half_meet {
            let group = s.threads.map(|t| t.into_iter().product::<u32>()).unwrap_or(0);
            let waves = group.div_ceil(64).max(1);
            // Three dwords past the table count meetings, wait polls and wait atomics.
            let spare = HOST_LDS_DWORDS.saturating_sub(s.lds_dwords).saturating_sub(3);
            let per = 2 * waves;
            let raw_cap = spare.checked_div(per).unwrap_or(0);
            let cap = if defrag_tally_on() { raw_cap } else { raw_cap.min(128) };
            let base = s.lds_dwords;
            s.lds_dwords += cap * per;
            let tally = s.lds_dwords;
            s.lds_dwords += 3;
            let group_blocks_all = if cut_short {
                vec![false; p.blocks.len()]
            } else {
                every_thread_blocks(x.st).unwrap_or_default()
            };
            (
                base,
                cap,
                waves,
                tally,
                all_lane_blocks(x.st).unwrap_or_default(),
                group_blocks_all,
            )
        } else {
            (0, 0, 0, 0, Vec::new(), Vec::new())
        };
        // With console waves meeting on their own: the IR blocks every thread of the group runs
        // once, where a group barrier waits for no one who does not come (as the title's own
        // `s_barrier` there).
        let group_blocks = if pairs.is_some() && !cut_short {
            all_lane_blocks_of(x.st, true)
                .zip(once_per_thread(x.st))
                .map(|(all, once)| all.iter().zip(&once).map(|(&a, &o)| a && o).collect())
        } else {
            None
        };
        let fence_only: HashSet<usize> = if insts().any(|i| i.name() == "s_barrier") {
            // (with console waves meeting on their own, a branch one takes wave-wide may be
            // taken another way by the others)
            let all = all_lane_blocks_of(x.st, pairs.is_some());
            (0..p.blocks.len())
                .filter(|&b| p.blocks[b].insts.iter().any(|i| i.name() == "s_barrier"))
                .filter(|&b| {
                    cut_short
                        || all
                            .as_ref()
                            .is_none_or(|all| !all.get(b).copied().unwrap_or(false))
                })
                .collect()
        } else {
            HashSet::new()
        };
        let mut no_barrier = HashSet::new();
        if let StageIo::Ms(ms) = &x.native.io {
            s.prims = x.prims.clone();
            // The group in whole console waves: a wave64 program sets all
            // its lanes on (`s_mov_b64 exec, -1`) and newer compilers give
            // the upper half of a 32-thread group vertices and primitives
            // to export, while the stage data holds the HLSL count.
            let wave = if x.native.wave64 { 64 } else { 32 };
            s.threads = Some([ms.threads.next_multiple_of(wave), 1, 1]);
            s.lds_dwords = ms.lds_bytes.div_ceil(4);
            s.title_lds_dwords = s.lds_dwords;
            s.mesh = Some(super::shader::Mesh {
                max_vertices: ms.max_vertices,
                max_primitives: ms.max_primitives,
                topology: ms.topology,
            });
            // Barriers order the lanes' LDS accesses; the console's
            // allocation request needs them too, but the host does not. One
            // lane sends that request, and what it dominates (the path for
            // counts out of range) runs in that lane alone, so its barrier
            // would hang the host.
            let order = crate::ir::reverse_postorder(&p.blocks);
            let mut index = vec![usize::MAX; p.blocks.len()];
            for (n, &b) in order.iter().enumerate() {
                index[b] = n;
            }
            let idom = crate::ir::idoms(&p.blocks, &order, &index);
            let alloc: Vec<usize> = (0..p.blocks.len())
                .filter(|&b| {
                    p.blocks[b].insts.iter().any(|i| {
                        i.name() == "s_sendmsg"
                            && matches!(i.fields, Fields::Sopp { imm } if imm & 0xF == GS_ALLOC_REQ)
                    })
                })
                .collect();
            for &b in &order {
                let mut d = b;
                let dominated = loop {
                    if alloc.contains(&d) {
                        break true;
                    }
                    if idom[d] == d || idom[d] == usize::MAX {
                        break false;
                    }
                    d = idom[d];
                };
                if ms.lds_bytes == 0 || dominated {
                    no_barrier.insert(b);
                }
            }
        }
        let (mesh_mode, mesh_plan, mesh_class) = if x.native.stage == HwStage::Ms {
            let mode = super::meshexact::mesh_exact();
            if mode == super::meshexact::MeshExact::Off {
                (mode, None, None)
            } else {
                let export_blocks: HashSet<usize> = x.io.exports.iter().map(|e| e.site.0).collect();
                match super::meshexact::plan(p, &export_blocks, GS_ALLOC_REQ) {
                    Ok(plan) => (mode, Some(plan), Some("exact")),
                    Err(why) => (mode, None, Some(why)),
                }
            }
        } else {
            (super::meshexact::MeshExact::Off, None, None)
        };
        Lower {
            s,
            x,
            bad,
            lane_fail: HashMap::new(),
            vals: HashMap::new(),
            floats: HashMap::new(),
            block: vec![None; p.blocks.len()],
            cur: 0,
            bools: HashMap::new(),
            expr_vals: HashMap::new(),
            lane_bits: HashMap::new(),
            phi_at,
            mask_phis: HashMap::new(),
            pending_masks: Vec::new(),
            data_phis: Vec::new(),
            read_phis: HashSet::new(),
            stale: HashSet::new(),
            coherent: HashSet::new(),
            root_copy: None,
            page_there: None,
            looks: Vec::new(),
            idom: None,
            ordered: if x.native.stage == HwStage::Ps {
                ordered_section(p)
            } else {
                HashSet::new()
            },
            params: x.res.params.iter().map(|&(v, p, d)| (v, (p, d))).collect(),
            user_data: None,
            user_reads: BTreeMap::new(),
            user_zero: None,
            user_zero_loading: false,
            promoted_cbvs: BTreeMap::new(),
            promoted_srvs: BTreeMap::new(),
            promoted_table_srvs: BTreeMap::new(),
            bundle_first: None,
            promoted_samplers: BTreeMap::new(),
            promoted_sampler_tables: Vec::new(),
            promoted_table_uavs: BTreeMap::new(),
            raw_uav_shift_base: 0,
            tlas_srvs: rq.tlas_bindings.clone(),
            rq,
            rq_handles: HashMap::new(),
            rq_committed_hit: HashMap::new(),
            rq_merge_phis: HashMap::new(),
            rq_merge_hit_phis: HashMap::new(),
            rq_duff_basis: HashMap::new(),
            samplers: Vec::new(),
            descriptors: x
                .res
                .descriptors
                .iter()
                .map(|d| ((d.site, d.role == Role::Sampler), &d.source))
                .collect(),
            scalar: x.res.scalar.iter().copied().collect(),
            numbers: OnceCell::new(),
            readers: OnceCell::new(),
            exports: x.io.exports.iter().map(|e| (e.site, e)).collect(),
            interps: {
                let mut m: HashMap<Site, &Interp> = x.io.interps.iter().map(|(s, i)| (*s, i)).collect();
                // A first half whose result is also read as data (an f16 second half keeps
                // the other half of its dst, PS_DeferredTextured): evaluated as the pair it
                // starts. Approximate for those other bits (P0 + i P10 on the console); a
                // first half only the second half reads is gone before lowering.
                // Only in the second translation of a program the first
                // one refused for it ([`with_first_half_pairs`]).
                if FIRST_HALF_PAIRS.get() && std::env::var_os("VICTORY_FIRST_HALF").is_none_or(|v| v != "0") {
                    for (_, i) in &x.io.interps {
                        if let Interp::Interpolated { first, .. } = i {
                            for s in first {
                                m.entry(*s).or_insert(i);
                            }
                        }
                    }
                }
                m
            },
            handles: HashMap::new(),
            raw_null_handles: HashMap::new(),
            spine_block: 0,
            spine_strides: HashMap::new(),
            spine_buf_kind: HashMap::new(),
            spine_handles: HashMap::new(),
            spine_raw_null_handles: HashMap::new(),
            heap_indices: HashMap::new(),
            pending_marks: Vec::new(),
            strides: HashMap::new(),
            edges: HashMap::new(),
            exported: vec![false; p.blocks.len()],
            rpo: vec![usize::MAX; p.blocks.len()],
            tail: vec![None; p.blocks.len()],
            quad_mask_plan: analysis::QuadMaskPlan::default(),
            quad_branch_masks: HashMap::new(),
            uav_barriers,
            src0: None,
            console_lanes,
            mesh_alloc_site: None,
            dynamic_mesh_verts: None,
            dynamic_mesh_prims: None,
            mesh_mode,
            mesh_plan,
            mesh_class,
            mesh_counts: None,
            mesh_report: None,
            mesh_call: None,
            mesh_writes: Vec::new(),
            mesh_shape: super::meshexact::Shape::default(),
            split_lds,
            lds_meet,
            local: exchange.is_some() && LOCAL_WAVES.get(),
            local_ok: false,
            local_any: LOCAL_ANY.get(),
            uniform: match &exchange {
                Some((_, false, all)) if !LOCAL_WAVES.get() => {
                    lane_uniform(p, x.st, all, split_lds && super::group_sync() != 0, &lds_order.unstable)
                }
                _ => HashSet::new(),
            },
            own_bits: match &exchange {
                Some((_, false, _)) if !LOCAL_WAVES.get() && own_bits_on() => {
                    super::own_bits::find(p, x.st, std::env::var_os("VICTORY_WAVE_WHY").is_some())
                }
                _ => Default::default(),
            },
            exchange,
            private_exchange_dwords: 0,
            trailing_exchange_barriers: Vec::new(),
            exchange_sites: Vec::new(),
            clane: None,
            every_lane: if FOLDED.get() { all_lane_blocks(x.st) } else { None },
            pair: None,
            halves,
            ticket,
            wave_base: None,
            wave_rank: None,
            pairs,
            meeting: None,
            lds_unordered: lds_order.unordered.clone(),
            lds_looped: lds_order.looped.clone(),
            pair_waves,
            pair_base: None,
            group_blocks,
            pair_safe: true,
            had_pair_meet: false,
            flat: None,
            no_barrier,
            fence_only,
            half_outputs: half_outputs(&x.native.io, &x.outputs),
            mask_data: match x.native.stage {
                HwStage::Cs => MaskData::Console,
                HwStage::Ps | HwStage::Vs => MaskData::Host,
                _ => MaskData::None,
            },
            mask_ok: false,
            ballots: HashMap::new(),
            balloting: HashSet::new(),
            def_block: p
                .blocks
                .iter()
                .enumerate()
                .flat_map(|(b, block)| {
                    block
                        .insts
                        .iter()
                        .flat_map(move |i| i.writes.iter().map(move |w| (w.1, b)))
                        .chain(block.phis.iter().map(move |phi| (phi.value, b)))
                })
                .collect(),
            cur_ir: 0,
            sections: HashMap::new(),
            section_out: HashSet::new(),
            mode16: round16::Mode::Default,
            code_table: None,
            counters: HashMap::new(),
            abort: None,
            exit_caps: HashMap::new(),
            half_meet,
            meet_base,
            meet_cap,
            meet_waves,
            meet_tally,
            meets: 0,
            lds_reads: 0,
            lds_writes: 0,
            meet_uav: None,
            lds_run: None,
            meet_refuse: None,
            wave_all,
            group_all,
            sync_block: 0,
            group_barriers: 0,
            #[cfg(test)]
            half_meet_count: 0,
            #[cfg(test)]
            group_sync_blocks: Vec::new(),
            partial_active: None,
        }
    }

    /// The dword of the program's code at byte `byte` (a constant table
    /// the compiler appends to the code), as an internal constant array.
    // shortcut: an index outside the table reads its last dword (the
    // console would read whatever memory follows the code).
    fn code_dword(&mut self, byte: V) -> Result<V, Why> {
        let (g, base, len) = match self.code_table {
            Some(t) => t,
            None => {
                let addresses: Vec<&Address> = self
                    .x
                    .res
                    .scalar
                    .iter()
                    .map(|s| &s.1)
                    .chain(self.x.res.descriptors.iter().flat_map(|d| {
                        d.source.leaves().into_iter().filter_map(|l| match l {
                            Source::Built { address, .. } => Some(address),
                            _ => None,
                        })
                    }))
                    .filter(|a| a.param == CODE)
                    .collect();
                let lowest = addresses.iter().map(|a| a.offset & !3).min().ok_or("a code table")?;
                // (A computed index below the start wraps in the unsigned
                // compare below and reads the last dword, like one past the end.)
                let first = if code_table_after() { code_table_start(self.x.p, &addresses, lowest) } else { lowest };
                let code = &self.x.native.code;
                let words: Vec<u32> = code
                    .get(first as usize..)
                    .ok_or("a code table past the code")?
                    .chunks(4)
                    .map(|c| {
                        let mut w = [0u8; 4];
                        w[..c.len()].copy_from_slice(c);
                        u32::from_le_bytes(w)
                    })
                    .collect();
                if words.is_empty() {
                    return Err("a code table past the code");
                }
                let elems: Vec<V> = words.iter().map(|&w| self.s.m.i32(w)).collect();
                let arr = self.s.m.array(words.len() as u32, self.s.t.i32);
                let init = self.s.m.aggregate(arr, &elems);
                let g = self.s.m.constant_global("code", init);
                let t = (g, first, words.len() as u32);
                self.code_table = Some(t);
                t
            }
        };
        let c = self.cur;
        let k = self.s.m.i32(base);
        let rel = self.s.m.bin(c, Bin::Sub, byte, k);
        let two = self.s.m.i32(2);
        let index = self.s.m.bin(c, Bin::LShr, rel, two);
        let last = self.s.m.i32(len - 1);
        let over = self.s.m.cmp(c, pred::IUGT, index, last);
        let index = self.s.m.select(c, over, last, index);
        let at = self.s.m.element(c, g, index);
        Ok(self.s.m.load(c, at))
    }

    /// A global memory load (`global_load_*`): from the program's constant
    /// table, or from a root SRV at the address the title sets.
    fn flat(&mut self, inst: &Inst, b: usize, i: usize) -> Result<(), Why> {
        let Fields::Flat { dst, .. } = &inst.fields else {
            unreachable!()
        };
        self.root_copy = None;
        let name = inst.name();
        if self.scalar.get(&(b, i)).is_some_and(|a| a.param == MEMORY) {
            return self.memory_flat(inst, b, i);
        }
        let rest = name
            .strip_prefix("global_load_")
            .ok_or("a global memory write")?;
        let (n, sub) = match rest {
            "dword" => (1, None),
            "dwordx2" => (2, None),
            "dwordx3" => (3, None),
            "dwordx4" => (4, None),
            "ubyte" => (1, Some((8, false))),
            "sbyte" => (1, Some((8, true))),
            "ushort" => (1, Some((16, false))),
            "sshort" => (1, Some((16, true))),
            _ => return Err(name),
        };
        let a = *self
            .scalar
            .get(&(b, i))
            .ok_or("an untracked global address")?;
        let guard = self.effect_guard(b, i)?;
        let Some(Operand::Vector { reg, .. }) = *dst else {
            return Err("a global load result");
        };
        let c = self.cur;
        let mut off = self.s.m.i32(a.offset);
        for d in [a.dynamic, a.dynamic2].into_iter().flatten() {
            let d = self.i32_of(d)?;
            off = self.s.m.bin(c, Bin::Add, off, d);
        }
        let h = if a.param == CODE {
            None
        } else {
            let src = Source::Built {
                address: a,
                bits: 0,
                words: [0, 0],
            };
            if let Some(bias) = self.root_bias(a.param) {
                off = self.s.m.bin(c, Bin::Add, off, bias);
            }
            match self.root_memory(&src, off, guard, false, None) {
                Some((h, byte)) => {
                    off = byte;
                    Some(h)
                }
                None => Some(self.handle((b, i), &src, false, (11, 0))?),
            }
        };
        let c = self.cur;
        let dword = |l: &mut Self, byte: V| -> Result<V, Why> {
            match h {
                None => l.code_dword(byte),
                Some(h) => {
                    let c = l.cur;
                    let (u, mask, al) = (l.s.m.undef(l.s.t.i32), l.s.m.i8(1), l.s.m.i32(4));
                    let r = l.s.op(
                        c,
                        "rawBufferLoad.f32",
                        Attr::ReadOnly,
                        l.s.t.res_ret,
                        139,
                        &[h, byte, u, mask, al],
                    );
                    let x = l.s.m.extract(c, r, 0);
                    Ok(l.as_int(x))
                }
            }
        };
        if let (Some(h), None) = (h, sub)
            && n > 1
        {
            for (k, x) in self.raw_dwords(h, off, n).into_iter().enumerate() {
                self.write(inst, Reg::V(reg + k as u16), x, guard);
            }
            return Ok(());
        }
        for k in 0..n {
            let x = match sub {
                None => {
                    let four = self.s.m.i32(4 * k);
                    let at = self.s.m.bin(c, Bin::Add, off, four);
                    dword(self, at)?
                }
                Some((width, signed)) => {
                    // shortcut: the field is taken not to cross a dword.
                    let (not3, three) = (self.s.m.i32(!3), self.s.m.i32(3));
                    let at = self.s.m.bin(c, Bin::And, off, not3);
                    let w = dword(self, at)?;
                    let byte = self.s.m.bin(c, Bin::And, off, three);
                    let sh = self.s.m.bin(c, Bin::Shl, byte, three);
                    let x = self.s.m.bin(c, Bin::LShr, w, sh);
                    let left = self.s.m.i32(32 - width);
                    let x = self.s.m.bin(c, Bin::Shl, x, left);
                    self.s
                        .m
                        .bin(c, if signed { Bin::AShr } else { Bin::LShr }, x, left)
                }
            };
            self.write(inst, Reg::V(reg + k as u16), x, guard);
        }
        Ok(())
    }

    /// Finds the whole-wave sections and the values they leave.
    fn find_sections(&mut self) {
        let p = self.x.p;
        let mut inside: HashMap<Value, (usize, usize, usize)> = HashMap::new();
        for b in 0..p.blocks.len() {
            let found = super::wave::sections(p, b);
            for (&start, sec) in &found {
                for i in start + 1..sec.end {
                    for &(_, w) in &p.blocks[b].insts[i].writes {
                        inside.insert(w, (b, start, sec.end));
                    }
                }
            }
            if !found.is_empty() {
                self.sections.insert(b, found);
            }
        }
        if inside.is_empty() {
            return;
        }
        for (b, block) in p.blocks.iter().enumerate() {
            for phi in &block.phis {
                self.section_out
                    .extend(phi.args.iter().filter(|a| inside.contains_key(a)));
            }
            for (i, inst) in block.insts.iter().enumerate() {
                for &(_, r) in &inst.reads {
                    if let Some(&(sb, start, end)) = inside.get(&r)
                        && !(sb == b && i > start && i < end)
                    {
                        self.section_out.insert(r);
                    }
                }
            }
        }
    }

    /// An instruction inside a whole-wave section: the values that leave
    /// the section are made from what the simulation found them to be.
    fn section_inst(&mut self, b: usize, i: usize, start: usize) {
        const UNKNOWN: Why = "a whole-wave section step the simulation does not follow";
        let inst = &self.x.p.blocks[b].insts[i];
        for &(_, w) in &inst.writes {
            let val = if self.section_out.contains(&w) {
                let shape = self.sections[&b][&start].shapes.get(&w).copied();
                let own = self.own_bits.totals.contains(&w);
                match shape.ok_or(UNKNOWN).and_then(|sh| self.shape(sh, own)) {
                    Ok(x) => Val::I32(x),
                    Err(why) => Val::Missing(why),
                }
            } else {
                Val::Missing(UNKNOWN)
            };
            self.vals.insert(w, val);
        }
    }

    /// A value a whole-wave section leaves, as DXIL wave operations over the
    /// host's active lanes: the console's result with console lanes; on
    /// another wave size, what the HLSL wave operation the console compiler
    /// expanded gives on that wave.
    ///
    /// `own`: a wave OR that only steers a loop over each lane's own bits
    /// ([`super::own_bits`]); where two host waves cannot exchange their halves' ORs it is
    /// this host wave's.
    fn shape(&mut self, shape: super::wave::Shape, own: bool) -> Result<V, Why> {
        use super::wave::{Op, Shape};
        let (op, src, mask, ident, prefix) = match shape {
            Shape::K(k) => return Ok(self.s.m.i32(k)),
            Shape::Value(v) => return self.i32_of(v),
            Shape::Active(op, src, mask, ident) => (op, src, mask, ident, None),
            Shape::ActiveF64(lo, hi, mask, high) => {
                return self.active_f64_sum(lo, hi, mask, high);
            }
            Shape::Masked(src, mask, ident) => {
                let c = self.cur;
                let &m = self
                    .x
                    .st
                    .masks
                    .get(&mask)
                    .ok_or("a wave reduction's untracked mask")?;
                let mut on = self.boolean(m, c)?;
                if let Some(active) = self.partial_active
                    && self.x.st.active.contains(&mask)
                {
                    on = self.s.m.bin(c, Bin::And, on, active);
                }
                let x = self.i32_of(src)?;
                let id = self.s.m.i32(ident);
                return Ok(self.s.m.select(c, on, x, id));
            }
            Shape::Prefix(op, src, mask, ident, inclusive) => {
                (op, src, mask, ident, Some(inclusive))
            }
        };
        // Mesh: no host wave size can be declared, so a reduction is over this host wave
        // only. A minimum or maximum is taken that way: the compiler's "next distinct
        // value" loop (the wave's minimum, then the lanes that hold it) serves every
        // lane however the lanes are divided into waves. A sum, a bit reduction or a
        // prefix would be of part of a console wave: still refused.
        if self.mask_data == MaskData::None
            && (prefix.is_some()
                || !matches!(
                    op,
                    Op::MinU | Op::MaxU | Op::MinI | Op::MaxI | Op::MinF | Op::MaxF
                ))
        {
            return Err("a wave reduction in a mesh shader");
        }
        let c = self.cur;
        let &m = self
            .x
            .st
            .masks
            .get(&mask)
            .ok_or("a wave reduction's untracked mask")?;
        let mut on = self.boolean(m, c)?;
        if let Some(active) = self.partial_active
            && self.x.st.active.contains(&mask)
        {
            on = self.s.m.bin(c, Bin::And, on, active);
        }
        let x = self.i32_of(src)?;
        let id = self.s.m.i32(ident);
        let x = self.s.m.select(c, on, x, id);
        self.s.flags |= flags::WAVE_OPS;
        if op == Op::AddH {
            return match prefix {
                Some(_) => Err("a wave prefix of an operation other than a sum"),
                None => self.half_sum(x),
            };
        }
        let float = matches!(op, Op::AddF | Op::MinF | Op::MaxF);
        let (i32t, f32t) = (self.s.t.i32, self.s.t.f32);
        let arg = if float { self.as_float(x) } else { x };
        let ty = if float { f32t } else { i32t };
        let sfx = if float { "f32" } else { "i32" };
        let r = match (op, prefix) {
            (Op::AddU | Op::AddF, Some(inclusive)) => {
                let (k0, k1) = (self.s.m.i8(0), self.s.m.i8(1));
                let r = self.s.op(
                    c,
                    &format!("wavePrefixOp.{sfx}"),
                    Attr::NoUnwind,
                    ty,
                    121,
                    &[arg, k0, k1],
                );
                if inclusive {
                    self.s.m.bin(c, Bin::Add, r, arg)
                } else {
                    r
                }
            }
            (_, Some(_)) => return Err("a wave prefix of an operation other than a sum"),
            (Op::Or | Op::And | Op::Xor, None) => {
                let k = self.s.m.i8(match op {
                    Op::And => 0,
                    Op::Or => 1,
                    _ => 2,
                });
                self.s
                    .op(c, "waveActiveBit.i32", Attr::NoUnwind, i32t, 120, &[arg, k])
            }
            (_, None) => {
                let (code, unsigned) = match op {
                    Op::AddU => (0, 1),
                    Op::AddF => (0, 0),
                    Op::MinU => (2, 1),
                    Op::MaxU => (3, 1),
                    Op::MinI | Op::MinF => (2, 0),
                    _ => (3, 0),
                };
                let (k, u) = (self.s.m.i8(code), self.s.m.i8(unsigned));
                self.s.op(
                    c,
                    &format!("waveActiveOp.{sfx}"),
                    Attr::NoUnwind,
                    ty,
                    119,
                    &[arg, k, u],
                )
            }
        };
        // two host waves of 32 hold the console's 64 lanes: their results combine
        let r = if self.local || self.exchange.as_ref().is_some_and(|e| e.1) {
            // this host wave's own result (and prefix): each wave on its own, or a group of
            // 32 threads or fewer, which one host wave holds whole (combining with the 0 a
            // missing half "gives" broke AND, MIN and signed MAX)
            r
        } else if own && prefix.is_none() && op == Op::Or && !self.all_lanes(self.cur_ir) {
            // each thread walks the bits of this value and works only at its own, which the
            // host wave's OR holds: the same run as with the console wave's OR
            r
        } else if self.exchange.is_some() {
            if !self.all_lanes(self.cur_ir) {
                need(self.cur_ir);
                return Err("a wave reduction where not every lane runs");
            }
            let bits = |l: &mut Self, v: V| if float { l.as_int(v) } else { v };
            let back = |l: &mut Self, v: V| if float { l.as_float(v) } else { v };
            match prefix {
                Some(_) => {
                    // the upper half adds the lower half's total to its prefix
                    let (k0, ku) = (self.s.m.i8(0), self.s.m.i8(u8::from(!float)));
                    let total = self.s.op(c, &format!("waveActiveOp.{sfx}"), Attr::NoUnwind, ty, 119, &[arg, k0, ku]);
                    let tb = bits(self, total);
                    let c = self.cur;
                    let (lo, _) = self.exchange_halves(c, tb)?;
                    let c = self.cur;
                    let lo = back(self, lo);
                    let cl = self.console_lane();
                    let k32 = self.s.m.i32(32);
                    let upper = self.s.m.cmp(c, pred::IUGE, cl, k32);
                    let zero = if float { self.s.m.f32(0) } else { self.s.m.i32(0) };
                    let add = self.s.m.select(c, upper, lo, zero);
                    self.s.m.bin(c, Bin::Add, r, add)
                }
                None => {
                    let rb = bits(self, r);
                    let c = self.cur;
                    let (lo, hi) = self.exchange_halves(c, rb)?;
                    let c = self.cur;
                    let (lo, hi) = (back(self, lo), back(self, hi));
                    match op {
                        Op::AddU | Op::AddF => self.s.m.bin(c, Bin::Add, lo, hi),
                        Op::Or => self.s.m.bin(c, Bin::Or, lo, hi),
                        Op::And => self.s.m.bin(c, Bin::And, lo, hi),
                        Op::Xor => self.s.m.bin(c, Bin::Xor, lo, hi),
                        _ => {
                            // FMax 35, FMin 36, IMax 37, IMin 38, UMax 39, UMin 40
                            let code = match op {
                                Op::MaxF => 35,
                                Op::MinF => 36,
                                Op::MinU => 40,
                                Op::MaxU => 39,
                                Op::MinI => 38,
                                _ => 37,
                            };
                            self.s.op(c, &format!("binary.{sfx}"), Attr::ReadNone, ty, code, &[lo, hi])
                        }
                    }
                }
            }
        } else {
            r
        };
        Ok(if float { self.as_int(r) } else { r })
    }

    /// `WaveActiveSum` of 64-bit floats (`f64(lo, hi)` in active lanes, `+0.0` elsewhere),
    /// returning the low (`!high`) or high (`high`) 32-bit word.
    fn active_f64_sum(
        &mut self,
        lo: Value,
        hi: Value,
        mask: Value,
        high: bool,
    ) -> Result<V, Why> {
        if self.mask_data == MaskData::None {
            return Err("a wave reduction in a mesh shader");
        }
        let c = self.cur;
        let &m = self
            .x
            .st
            .masks
            .get(&mask)
            .ok_or("a wave reduction's untracked mask")?;
        let mut on = self.boolean(m, c)?;
        if let Some(active) = self.partial_active
            && self.x.st.active.contains(&mask)
        {
            on = self.s.m.bin(c, Bin::And, on, active);
        }
        let lo = self.i32_of(lo)?;
        let hi = self.i32_of(hi)?;
        let z = self.s.m.i32(0);
        let lo = self.s.m.select(c, on, lo, z);
        let hi = self.s.m.select(c, on, hi, z);
        self.s.flags |= flags::WAVE_OPS | flags::DOUBLES;
        let f64t = self.s.m.double();
        let i32t = self.s.t.i32;
        let split_ty = self
            .s
            .m
            .named_struct("dx.types.splitdouble", vec![i32t, i32t]);
        let arg = self
            .s
            .op(c, "makeDouble.f64", Attr::ReadNone, f64t, 101, &[lo, hi]);
        let (k0, k0b) = (self.s.m.i8(0), self.s.m.i8(0));
        let sum = self
            .s
            .op(c, "waveActiveOp.f64", Attr::NoUnwind, f64t, 119, &[arg, k0, k0b]);
        let split = self
            .s
            .op(c, "splitDouble.f64", Attr::ReadNone, split_ty, 102, &[sum]);
        let mut r_lo = self.s.m.extract(c, split, 0);
        let mut r_hi = self.s.m.extract(c, split, 1);
        if self.exchange.is_some() {
            if !self.all_lanes(self.cur_ir) {
                need(self.cur_ir);
                return Err("a wave reduction where not every lane runs");
            }
            let (lo0, lo1) = self.exchange_halves(self.cur, r_lo)?;
            let (hi0, hi1) = self.exchange_halves(self.cur, r_hi)?;
            let c = self.cur;
            let d0 = self
                .s
                .op(c, "makeDouble.f64", Attr::ReadNone, f64t, 101, &[lo0, hi0]);
            let d1 = self
                .s
                .op(c, "makeDouble.f64", Attr::ReadNone, f64t, 101, &[lo1, hi1]);
            let total = self.s.m.bin(c, Bin::Add, d0, d1);
            let split = self
                .s
                .op(c, "splitDouble.f64", Attr::ReadNone, split_ty, 102, &[total]);
            r_lo = self.s.m.extract(c, split, 0);
            r_hi = self.s.m.extract(c, split, 1);
        }
        Ok(if high { r_hi } else { r_lo })
    }

    /// The sum of two 16-bit floats (the low halves of `a` and `b`) as the console's
    /// `v_add_f16` gives it: added in f32 and rounded to 16 bits, to nearest
    /// ([`Self::f16_nearest`]).
    fn add_halves(&mut self, a: V, b: V) -> V {
        let c = self.cur;
        let f32t = self.s.t.f32;
        let low = self.s.m.i32(0xFFFF);
        let wide = |l: &mut Self, x: V| {
            let h = l.s.m.bin(c, Bin::And, x, low);
            l.s.op(c, "legacyF16ToF32", Attr::ReadNone, f32t, 131, &[h])
        };
        let (fa, fb) = (wide(self, a), wide(self, b));
        let f = self.s.m.bin(c, Bin::Add, fa, fb);
        self.f16_nearest(f)
    }

    /// `WaveActiveSum` of 16-bit floats (`x`: each lane's term in its low half, +0 in the
    /// lanes outside the mask), bit for bit as the console adds it: every addition rounds to
    /// 16 bits, so the order counts, and the compiler's is the balanced tree over the lanes
    /// in their order (lanes 2k and 2k+1, then pairs, ... then the wave's two halves;
    /// [`super::wave::buddies`]). Each lane adds its partner's partial sum, read from the
    /// lane whose number differs in one bit, step by step; two host waves of 32 then exchange
    /// their halves' sums for the last addition. The high half of the result is lane 0's,
    /// which no `v_add_f16` writes.
    /// On a host wave of 64 lanes where not every lane runs, the lanes that are elsewhere
    /// count as the console's do (it masks them to +0): a partner's partial sum is read from
    /// the first lane there is of the partner's run of lanes, and is +0 without one. Two host
    /// waves of 32 can only exchange where every lane runs: refused elsewhere, in a thread
    /// group that does not fill its waves, and for each half-wave on its own (half a sum is
    /// no sum).
    fn half_sum(&mut self, x: V) -> Result<V, Why> {
        const WHERE: Why = "a wave sum of 16-bit floats where not every lane runs";
        let threads = self.s.threads.ok_or("a wave sum of 16-bit floats outside compute")?;
        if threads.iter().product::<u32>() % 64 != 0 {
            return Err("a wave sum of 16-bit floats in a wave that is not full");
        }
        if self.local {
            return Err("a wave sum of 16-bit floats in a half-wave");
        }
        // two host waves of 32 that exchange, or one host wave of 64 lanes
        let halves = match (&self.exchange, self.s.wave_size) {
            (Some((_, false, _)), _) => true,
            (None, Some(64)) if self.x.p.wave64 => false,
            _ => return Err("a wave sum of 16-bit floats on these waves"),
        };
        let every = if halves {
            self.all_lanes(self.cur_ir)
        } else {
            all_lane_blocks(self.x.st).is_some_and(|all| all.get(self.cur_ir).copied().unwrap_or(false))
        };
        if !every && halves {
            need(self.cur_ir);
            return Err(WHERE);
        }
        let c = self.cur;
        let i32t = self.s.t.i32;
        let lane = self.s.op(c, "waveGetLaneIndex", Attr::ReadOnly, i32t, 111, &[]);
        let (high, low, zero) = (self.s.m.i32(0xFFFF_0000), self.s.m.i32(0xFFFF), self.s.m.i32(0));
        // the lanes that are here, when not all are
        let here = (!every).then(|| {
            self.s.flags |= flags::WAVE_OPS;
            let four = self.s.m.named_struct("dx.types.fouri32", vec![i32t; 4]);
            let yes = self.s.m.bool(true);
            let r = self.s.op(c, "waveActiveBallot", Attr::NoUnwind, four, 116, &[yes]);
            (self.s.m.extract(c, r, 0), self.s.m.extract(c, r, 1))
        });
        // `v` of the first lane here of the `n` (a power of two) lanes from `base`: +0 of none
        let first_of = |l: &mut Self, v: V, base: V, n: u32| {
            let Some((lo, hi)) = here else {
                return l.read_lane(v, base);
            };
            let (k31, k32) = (l.s.m.i32(31), l.s.m.i32(32));
            let lower = l.s.m.cmp(c, pred::IULT, base, k32);
            let word = l.s.m.select(c, lower, lo, hi);
            let shift = l.s.m.bin(c, Bin::And, base, k31);
            let word = l.s.m.bin(c, Bin::LShr, word, shift);
            let run = l.s.m.i32(u32::MAX >> (32 - n));
            let word = l.s.m.bin(c, Bin::And, word, run);
            let any = l.s.m.cmp(c, pred::NE, word, zero);
            let nth = l.s.op(c, "unaryBits.i32", Attr::ReadNone, i32t, 32, &[word]);
            let from = l.s.m.bin(c, Bin::Add, base, nth);
            // (no lane there: this one, which is here; the read is not used)
            let from = l.s.m.select(c, any, from, lane);
            let got = l.read_lane(v, from);
            l.s.m.select(c, any, got, zero)
        };
        let mut sum = x;
        for step in 0..if halves { 5 } else { 6 } {
            let bit = self.s.m.i32(1 << step);
            let mut partner = self.s.m.bin(c, Bin::Xor, lane, bit);
            if !every {
                let run = self.s.m.i32(!((1 << step) - 1));
                partner = self.s.m.bin(c, Bin::And, partner, run);
            }
            let theirs = first_of(self, sum, partner, 1 << step);
            sum = self.add_halves(sum, theirs);
        }
        let first = first_of(self, x, zero, 1);
        let first = self.s.m.bin(c, Bin::And, first, high);
        let sum = self.s.m.bin(c, Bin::And, sum, low);
        let mine = self.s.m.bin(c, Bin::Or, first, sum);
        if !halves {
            return Ok(mine);
        }
        let (lo, hi) = self.exchange_halves(c, mine)?;
        let c = self.cur;
        let total = self.add_halves(lo, hi);
        let total = self.s.m.bin(c, Bin::And, total, low);
        let first = self.s.m.bin(c, Bin::And, lo, high);
        Ok(self.s.m.bin(c, Bin::Or, first, total))
    }

    fn run(mut self, counted: bool) -> Result<Lowered, Stop> {
        let p = self.x.p;
        let round_modes = round16::block_entries(p);
        self.pair_safe = !counted;
        // A host group has 32 KiB of LDS (D3D12): the program's LDS with the meetings' and
        // exchanges' dwords past it must fit (`CS_CollectTriangles_Meshlets` uses all 32 KiB).
        if self.s.lds_dwords > HOST_LDS_DWORDS && std::env::var_os("VICTORY_WAVE_WHY").is_some() {
            // (the program's own LDS, then what the translation adds past it)
            let own = match &self.x.native.io {
                StageIo::Cs(cs) => cs.lds_bytes() / 4,
                _ => 0,
            };
            eprintln!(
                "WAVE64-LDS {} dwords of the host's {HOST_LDS_DWORDS}: the program's own {own}, the translation's {} (exchange {:?}, counter {:?}, meetings {:?})",
                self.s.lds_dwords,
                self.s.lds_dwords.saturating_sub(own),
                self.exchange.as_ref().map(|e| e.0),
                self.halves.or(self.ticket),
                self.pairs,
            );
        }
        if self.pairs.is_some() && self.s.lds_dwords > HOST_LDS_DWORDS {
            return Err(unsupported(0, "LDS for the console waves' meetings past the host's 32 KiB"));
        }
        // Nor any other dword the translation adds (a wave counter, exchange dwords): a module
        // declaring more than 32 KiB of group-shared memory does not validate.
        if self.s.lds_dwords > HOST_LDS_DWORDS {
            return Err(unsupported(0, "LDS past the host's 32 KiB"));
        }
        if self.half_meet {
            // The meet slots start at zero, then the wave counter, both before any thread leaves.
            self.zero_meet_slots();
            let _ = self.wave_base();
            if defrag_tally_on() {
                self.meet_uav = Some(self.s.root_uav_handle(super::shader::SLOT_MEET));
            }
        }
        let order = crate::ir::reverse_postorder(&p.blocks);
        if counted {
            // Before anything else, so that wave counts, reads of the first
            // lane and stores know only the lanes that run (or with barriers,
            // two-wave exchanges, or an entry loop header, threads past the
            // count stay under `partial_active`).
            let original = self.s.entry;
            let width = self.s.threads.expect("compute thread count")[0];
            let limit = self.host_word(RootType::Other(super::shader::USER_DISPATCH_THREADS_X), 0, width);
            let Val::I32(mut group) = self.compute_id("groupId.i32", 94, 0) else {
                unreachable!()
            };
            if self.one_dimensional() {
                let base = self.host_word(RootType::Other(super::shader::USER_GROUP_BASE), 0, 0);
                group = self.s.m.bin(original, Bin::Add, group, base);
            }
            let Val::I32(thread) = self.thread_id(0) else {
                unreachable!()
            };
            let width = self.s.m.i32(width);
            let first = self.s.m.bin(original, Bin::Mul, group, width);
            let x = self.s.m.bin(original, Bin::Add, first, thread);
            let zero = self.s.m.i32(0);
            let all = self.s.m.cmp(original, pred::EQ, limit, zero);
            let inside = self.s.m.cmp(original, pred::IULT, x, limit);
            let runs = self.s.m.bin(original, Bin::Or, all, inside);
            let barrier = p.blocks.iter().enumerate().any(|(b, blk)| {
                !self.no_barrier.contains(&b) && blk.insts.iter().any(|i| i.name() == "s_barrier")
            });
            let leave = self.exchange.is_none()
                && self.halves.is_none()
                && self.ticket.is_none()
                && !self.split_lds
                && !barrier
                && p.blocks[order[0]].preds.is_empty();
            if leave {
                let (body, done) = (self.s.m.new_block(), self.s.m.new_block());
                self.s.m.terminate(original, Term::CondBr(runs, body, done));
                self.s.m.terminate(done, Term::Ret);
                self.s.entry = body;
            } else {
                self.partial_active = Some(runs);
            }
        }
        for (n, &b) in order.iter().enumerate() {
            self.rpo[b] = n;
        }
        self.find_coherent();
        self.plan_abi();
        if self.s.pixel && super::quad_helper_on() {
            self.quad_mask_plan =
                analysis::pixel_quad_mask_plan(p, self.x.st, self.x.res, &order, &self.rpo);
        }
        for (n, &b) in order.iter().enumerate() {
            self.block[b] = Some(if n == 0 {
                self.s.entry
            } else {
                self.s.m.new_block()
            });
        }
        // Loop headers count iterations (`LOOP_LIMIT`).
        // Skip headers of lifted `RayQuery` loops (they are no longer loops in
        // DXIL) and blocks inside skipped BVH loops (callback inner loops get
        // their counters created inside `emit_ray_query`).
        for &b in &order {
            if self.rq.by_header.contains_key(&b) || self.rq.skipped_blocks.contains(&b) {
                continue;
            }
            let header = p.blocks[b]
                .preds
                .iter()
                .any(|&q| self.block[q].is_some() && self.rpo[b] <= self.rpo[q]);
            if header {
                let blk = self.block[b].expect("reachable");
                let phi = self.s.m.phi(blk, self.s.t.i32);
                self.counters.insert(b, (phi, Vec::new()));
            }
        }
        if self.s.mesh.is_some() {
            self.find_exit_caps(&order);
        }
        self.cur = self.s.entry;
        self.hoist_lds_inits();
        self.find_sections();
        self.inputs()?;
        if self.s.pixel && PIXEL_MASK.get() {
            self.pixel_mask().map_err(|w| unsupported(0, w))?;
        }
        if let Some(mesh) = self.s.mesh {
            self.mesh_prologue(mesh).map_err(|w| unsupported(0, w))?;
            self.block[order[0]] = Some(self.cur);
        }
        for &b in &order {
            if self.rq.skipped_blocks.contains(&b) {
                continue;
            }
            self.cur = self.block[b].expect("reachable");
            self.cur_ir = b;
            self.spine_block = self.cur;
            self.spine_strides.clear();
            self.spine_buf_kind.clear();
            self.spine_handles.clear();
            self.spine_raw_null_handles.clear();
            self.lds_run = None;
            let preds: Vec<usize> = p.blocks[b]
                .preds
                .iter()
                .copied()
                .filter(|&q| self.block[q].is_some())
                .collect();
            self.exported[b] = !preds.is_empty() && preds.iter().all(|&q| self.exported_out(q));
            if self.rq.by_header.contains_key(&b) {
                self.emit_ray_query(b)?;
                continue;
            }
            if let Some(mids) = self.rq.merged_by_block.get(&b).cloned() {
                for midx in mids {
                    let v = self.s.m.phi(self.cur, self.s.t.i32);
                    self.rq_merge_phis.insert(midx, v);
                    let mq = &self.rq.merged_queries[midx];
                    let can_cache_hit = !mq.queries.is_empty()
                        && p.blocks[b].preds.iter().enumerate().all(|(n, &q)| {
                            if self.block[q].is_none()
                                || (self.rq.by_header.contains_key(&b) && self.rq.skipped_blocks.contains(&q))
                            {
                                return true;
                            }
                            match mq.pred_query[n] {
                                None => true,
                                Some(qi) => self.rq_committed_hit.get(&qi).is_some_and(|&(hdr, _)| {
                                    hdr == q || rayquery::ir_strictly_dominates(p, hdr, q)
                                }),
                            }
                        });
                    if can_cache_hit {
                        let hv = self.s.m.phi(self.cur, self.s.t.i1);
                        self.rq_merge_hit_phis.insert(midx, hv);
                    }
                }
            }
            for (i, phi) in p.blocks[b].phis.iter().enumerate() {
                let val = match phi.reg {
                    Reg::S(c) if c == EXEC || c == EXEC + 1 => Val::Missing("a lane mask"),
                    _ if self.bad.contains_key(&phi.value) => Val::Missing(self.bad[&phi.value]),
                    Reg::Scc => {
                        let v = self.s.m.phi(self.cur, self.s.t.i1);
                        self.data_phis.push((v, b, i));
                        Val::Bit(v)
                    }
                    _ => {
                        let v = self.s.m.phi(self.cur, self.s.t.i32);
                        self.data_phis.push((v, b, i));
                        Val::I32(v)
                    }
                };
                self.vals.insert(phi.value, val);
            }
            if self.lds_meet.as_ref().is_some_and(|(_, meet)| meet[b].0) {
                self.lds_meeting();
            }
            self.mode16 = round_modes.as_ref().map_or(round16::Mode::Default, |modes| modes[b]);
            let mut i = 0;
            while i < p.blocks[b].insts.len() {
                self.inst(b, i)?;
                if round_modes.is_some() {
                    self.mode16 = round16::after(&p.blocks[b].insts[i], self.mode16);
                }
                if let Some(end) = self.sections.get(&b).and_then(|s| s.get(&i)).map(|s| s.end) {
                    for j in i + 1..end {
                        let inst = &p.blocks[b].insts[j];
                        if whole_wave_side_effect(inst) {
                            return Err(unsupported(inst.machine.offset, "a side effect in a whole-wave section"));
                        }
                        self.section_inst(b, j, i);
                        if round_modes.is_some() {
                            self.mode16 = round16::after(&p.blocks[b].insts[j], self.mode16);
                        }
                    }
                    i = end;
                    continue;
                }
                i += 1;
            }
            if self.mesh_plan.is_some_and(|plan| plan.block == b) {
                self.mesh_counts_at().map_err(|w| unsupported(0, w))?;
            }
            self.mask_ok = self.mask_data == MaskData::Console;
            if self.lds_meet.as_ref().is_some_and(|(_, meet)| meet[b].1) {
                self.lds_meeting();
            }
            self.exit(b)?;
            // After the exit: a meet while the branch is emitted moves the terminator
            // into the continuation, and the joins name that block.
            self.tail[b] = Some(self.cur);
        }
        self.fill_phis()?;
        if nan_scrub() {
            self.s.m.scrub_float_texture_stores(self.s.t.i32, self.s.t.f32);
        }
        if !self.exchange_sites.is_empty() {
            let dropped = self.s.m.batch_exchange_barriers(&self.exchange_sites);
            if !dropped.is_empty() {
                self.trailing_exchange_barriers
                    .retain(|&(_, _, _, b)| !dropped.contains(&b));
            }
        }
        if !self.trailing_exchange_barriers.is_empty() {
            self.s
                .m
                .prune_exchange_barriers(&self.trailing_exchange_barriers);
        }
        #[cfg(test)]
        if let Some(inspect) = tests::INSPECT_OFFSETS.take() {
            inspect(&self.s.m);
        }
        let mesh_shape = self.mesh_shape_now();
        let user_data = self.user_reads.values().copied().collect();
        self.s.samplers = self.samplers.len() as u32;
        let root_cbvs: Vec<u8> = self.s.root_cbvs.iter().map(|r| r.0).collect();
        let mut promoted_cbvs: Vec<(u8, u8, u32)> = self
            .promoted_cbvs
            .iter()
            .filter(|&(_, b_reg)| root_cbvs.contains(b_reg))
            .map(|(&(slot, entry), &b_reg)| (b_reg, slot, entry))
            .collect();
        promoted_cbvs.sort_unstable_by_key(|&(b_reg, _, _)| b_reg);
        let root_srvs: Vec<u8> = self
            .s
            .root_srvs
            .iter()
            .chain(&self.s.root_tlas)
            .map(|r| r.0)
            .collect();
        let mut promoted_srvs: Vec<(u8, u8, u32, u32)> = self
            .promoted_srvs
            .iter()
            .filter(|&(_, &(t_reg, _))| root_srvs.contains(&t_reg))
            .map(|(&(slot, entry), &(t_reg, max_bytes))| (t_reg, slot, entry, max_bytes))
            .collect();
        promoted_srvs.sort_unstable_by_key(|&(t_reg, _, _, _)| t_reg);
        let emitted_table_srvs: HashSet<u8> = self.s.table_srvs.iter().map(|r| r.0).collect();
        let mut promoted_table_srvs: Vec<(u8, u8, u32, u8)> = self
            .promoted_table_srvs
            .iter()
            .filter(|&(_, &(t_reg, _, _))| emitted_table_srvs.contains(&t_reg))
            .map(|(&(slot, entry), &(t_reg, encoded_shape, _))| (t_reg, slot, entry, encoded_shape))
            .collect();
        promoted_table_srvs.sort_unstable_by_key(|&(t_reg, _, _, _)| t_reg);
        let promoted_bundle = self.bundle_first.map_or(0, |first| {
            promoted_table_srvs
                .iter()
                .filter(|e| e.0 >= first)
                .count()
                .min(255) as u8
        });
        let promoted_samplers: Vec<(u8, u8, u32, u8)> = self
            .promoted_sampler_tables
            .iter()
            .copied()
            .filter(|&(first, _, _, count)| {
                self.s.table_samplers.iter().any(|r| {
                    r.0 >= first && u32::from(r.0) < u32::from(first) + u32::from(count)
                })
            })
            .collect();
        let emitted_table_uavs: HashSet<u8> = self.s.table_uavs.iter().map(|r| r.0).collect();
        let mut promoted_table_uavs: Vec<(u8, u8, u32, u8)> = self
            .promoted_table_uavs
            .iter()
            .filter(|&(_, &(u_reg, _, _))| emitted_table_uavs.contains(&u_reg))
            .map(|(&(slot, entry), &(u_reg, encoded_shape, _))| (u_reg, slot, entry, encoded_shape))
            .collect();
        promoted_table_uavs.sort_unstable_by_key(|&(u_reg, _, _, _)| u_reg);
        let root_uavs = self.s.root_uavs.iter().map(|r| r.0).collect();
        let tlas_srvs = std::mem::take(&mut self.tlas_srvs);
        let cmp_samplers = self.s.cmp_samplers;
        let wave_size = self.s.wave_size;
        if let Some(what) = self.meet_refuse {
            return Err(Stop::Fail(ShaderError::Unsupported { offset: 0, what }));
        }
        if self.half_meet {
            MEET_SITES.store(self.meets, std::sync::atomic::Ordering::Relaxed);
            MEET_LDS_READS.store(self.lds_reads, std::sync::atomic::Ordering::Relaxed);
            MEET_LDS_WRITES.store(self.lds_writes, std::sync::atomic::Ordering::Relaxed);
        }
        super::mesh_link::apply(&mut self.s);
        #[cfg(test)]
        let nonuniform_handles = self.s.nonuniform_handles;
        #[cfg(test)]
        let wave_ops = self.s.flags & flags::WAVE_OPS != 0;
        #[cfg(test)]
        let cmp_preds = self.s.m.cmp_preds();
        #[cfg(test)]
        let selects = self.s.m.select_count();
        let dxil = self.s.finish();
        Ok(Lowered {
            wave_size,
            cmp_samplers,
            root_cbvs,
            root_srvs,
            root_uavs,
            tlas_srvs,
            promoted_cbvs,
            promoted_srvs,
            promoted_table_srvs,
            promoted_bundle,
            promoted_samplers,
            promoted_table_uavs,
            raw_uav_shift_base: self.raw_uav_shift_base,
            packed_shifts: false,
            mesh_class: self.mesh_class,
            mesh_shape,
            #[cfg(test)]
            nonuniform_handles,
            #[cfg(test)]
            wave_ops,
            #[cfg(test)]
            early_depth: super::shader::last_finish_flags() & flags::EARLY_DEPTH_STENCIL != 0,
            group_barriers: self.group_barriers,
            #[cfg(test)]
            half_meets: self.half_meet_count,
            #[cfg(test)]
            group_sync_blocks: self.group_sync_blocks,
            #[cfg(test)]
            cmp_preds,
            #[cfg(test)]
            selects,
            dxil,
            user_data,
            samplers: self.samplers,
        })
    }

    fn exported_out(&self, b: usize) -> bool {
        self.exported[b] || self.has_done_export(b)
    }

    fn has_done_export(&self, b: usize) -> bool {
        (0..self.x.p.blocks[b].insts.len())
            .any(|i| self.exports.get(&(b, i)).is_some_and(|e| e.done))
    }

    /// Values of the program's input registers.
    fn inputs(&mut self) -> Result<(), Stop> {
        let io_inputs: HashMap<Value, Input> = self.x.io.inputs.iter().copied().collect();
        for &(reg, v) in &self.x.p.inputs {
            let val = match reg {
                Reg::S(_) if self.params.contains_key(&v) => continue, // loaded on first use
                // Most programs only interpolate with them: loaded on first
                // use as a value (`get`).
                Reg::V(_) if matches!(io_inputs.get(&v), Some(Input::Barycentric { .. })) => {
                    continue;
                }
                Reg::S(n) => match io_inputs.get(&v) {
                    Some(&input) => self.input(input),
                    // Above the SGPRs the hardware initializes, a register
                    // holds what the last wave left, so no program depends
                    // on it: a read the paths only seem to allow (a branch
                    // past the write, taken only with one past the read)
                    // reads zero, as VGPRs do.
                    None if n <= 105 && self.x.io.initialized_sgprs.is_some_and(|k| n >= k) => {
                        Val::I32(self.s.m.i32(0))
                    }
                    // A scalar parked in a VGPR lane (`ir::unspill`), read where the
                    // paths only seem to allow it before any save: the lane of a VGPR
                    // nobody wrote, and VGPRs nobody set read as zero.
                    None if n >= crate::ir::PARKED => Val::I32(self.s.m.i32(0)),
                    // The ordered section's collision id (overlap bit 31 clear,
                    // wave id 1 in bits 16..25, collision id 0 in bits 0..9)
                    // and (`operand`) the exiting wave id (0): wave id !=
                    // collision id so `wave_id + ~collision_id` is 0 rather
                    // than 0xffff_ffff and the wrap-around wait test
                    // (`s_cmp_lt_u32 s5, s0`) exits immediately even if an
                    // inactive lane falls through `s_cbranch_vccnz`; the host's
                    // rasterizer-ordered views order the accesses instead
                    // (see `ordered_section`).
                    None if self.pops_collision(v) => Val::I32(self.s.m.i32(1 << 16)),
                    None => Val::Missing("a hardware SGPR input"),
                },
                Reg::Scc => Val::Missing("SCC on entry"),
                Reg::V(_) => match io_inputs.get(&v) {
                    Some(&input) => self.input(input),
                    // Registers no one set read as zero (the validator
                    // refuses reads of undef).
                    None => Val::I32(self.s.m.i32(0)),
                },
            };
            self.vals.insert(v, val);
        }
        Ok(())
    }

    /// Whether the input SGPR `v` is the POPS collision wave id: a program
    /// with an ordered section only takes its fields apart (bit 31 says
    /// that the wave overlaps another, the others which packer and waves).
    fn pops_collision(&self, v: Value) -> bool {
        if self.ordered.is_empty() {
            return false;
        }
        let mut packer = false;
        for block in &self.x.p.blocks {
            if block.phis.iter().any(|p| p.args.contains(&v)) {
                return false;
            }
            for i in &block.insts {
                if !i.reads.iter().any(|r| r.1 == v) {
                    continue;
                }
                let Fields::Sop { src, .. } = &i.fields else {
                    return false;
                };
                match (i.name(), src.get(1)) {
                    // bits 28 and 29: the packer
                    ("s_bfe_u32", Some(Operand::Literal(0x0002_001C))) => packer = true,
                    ("s_bfe_u32" | "s_lshr_b32", _) => {}
                    _ => return false,
                }
            }
        }
        packer
    }

    fn input(&mut self, input: Input) -> Val {
        let (kind, col) = match input {
            Input::VertexId => (1, 0),
            Input::InstanceId => (2, 0),
            Input::Position(c) => (3, c),
            Input::Attribute { row, channel } => {
                return match self.find_input(row, channel) {
                    Some((id, col)) => self.load_input(id, col),
                    None => Val::Missing("a vertex input the signature lacks"),
                };
            }
            Input::Barycentric { kind, index } => return self.barycentric(kind, index),
            Input::PrimitiveId => return Val::Missing("the primitive id"),
            // The console code tests it against 0 (`v_cmp_ne_u32`), as the
            // host's value can be.
            Input::FrontFace => (13, 0),
            Input::ThreadIdInGroup(c) => return self.thread_id(c),
            Input::GroupId(c) => {
                let id = self.compute_id("groupId.i32", 94, c);
                if c != 0 || !self.one_dimensional() {
                    return id;
                }
                let Val::I32(id) = id else { unreachable!() };
                let base = self.host_word(RootType::Other(super::shader::USER_GROUP_BASE), 0, 0);
                return Val::I32(self.s.m.bin(self.s.entry, Bin::Add, id, base));
            }
            Input::GroupInfo => return Val::Missing("the thread-group info SGPR"),
            Input::MeshGroup => {
                let Val::I32(g) = self.compute_id("groupId.i32", 94, 0) else {
                    unreachable!()
                };
                let n = self.s.m.i32(self.x.mesh_stride);
                return Val::I32(self.s.m.bin(self.s.entry, Bin::Mul, g, n));
            }
            Input::MergedWaveInfo => {
                // shortcut: only the wave index (bits 24-27) is set; the
                // console's other bits (lane counts) are read by no program.
                let f = self.mesh_thread();
                let shift = self.s.m.i32(self.wave().trailing_zeros());
                let w = self.s.m.bin(self.s.entry, Bin::LShr, f, shift);
                let k24 = self.s.m.i32(24);
                return Val::I32(self.s.m.bin(self.s.entry, Bin::Shl, w, k24));
            }
            _ => return Val::Missing("a pixel system input"),
        };
        let free = self
            .s
            .inputs
            .iter()
            .filter_map(|e| e.row)
            .map(|r| r + 1)
            .max()
            .unwrap_or(0);
        let id = match self.s.inputs.iter().position(|e| e.kind == kind) {
            Some(id) => {
                if kind != 3 {
                    self.s.inputs[id].row.get_or_insert(free);
                }
                id
            }
            None if kind >= 3 => return Val::Missing("a pixel system input the signature lacks"),
            None => {
                // The console signature leaves out vertex and instance ids; PC
                // gives them a row after the others.
                let row = self
                    .s
                    .inputs
                    .iter()
                    .filter_map(|e| e.row)
                    .map(|r| r + 1)
                    .max()
                    .unwrap_or(0);
                self.s.inputs.push(SigElement {
                    name: ["", "SV_VertexID", "SV_InstanceID"][kind as usize].into(),
                    index: 0,
                    kind,
                    comp: 5,
                    interp: 0,
                    row: Some(row),
                    col: 0,
                    cols: 1,
                    usage: 0,
                    half: false,
                });
                self.s.inputs.len() - 1
            }
        };
        self.load_input(id, col)
    }

    /// The sample mask's test at entry ([`with_pixel_mask`]): the pixel's
    /// place in its quad from `SV_Position` (an input the program is given
    /// when its signature lacks one), its bit in the host's dword, and a
    /// discard when it is clear.
    fn pixel_mask(&mut self) -> Result<(), Why> {
        self.s.pixel_mask = true;
        self.s.flags &= !flags::EARLY_DEPTH_STENCIL;
        if !self.s.inputs.iter().any(|e| e.kind == 3) {
            let row = self
                .s
                .inputs
                .iter()
                .filter_map(|e| e.row)
                .map(|r| r + 1)
                .max()
                .unwrap_or(0);
            self.s.inputs.push(SigElement {
                name: "SV_Position".into(),
                index: 0,
                kind: 3,
                comp: 9,
                interp: 4,
                row: Some(row),
                col: 0,
                cols: 4,
                usage: 0,
                half: false,
            });
        }
        let entry = self.s.entry;
        let mut quad = Vec::new();
        for c in 0..2 {
            let Val::I32(bits) = self.input(Input::Position(c)) else {
                return Err("the pixel position for the sample mask");
            };
            let f = self.s.m.cast(entry, Cast::Bitcast, bits, self.s.t.f32);
            let i = self.s.m.cast(entry, Cast::FpToUi, f, self.s.t.i32);
            let one = self.s.m.i32(1);
            quad.push(self.s.m.bin(entry, Bin::And, i, one));
        }
        let one = self.s.m.i32(1);
        let y = self.s.m.bin(entry, Bin::Shl, quad[1], one);
        let place = self.s.m.bin(entry, Bin::Or, quad[0], y);
        let mask = self.host_word(RootType::Other(super::shader::USER_PIXEL_MASK), 0, 0);
        let bit = self.s.m.bin(entry, Bin::LShr, mask, place);
        let bit = self.s.m.bin(entry, Bin::And, bit, one);
        let zero = self.s.m.i32(0);
        let kill = self.s.m.cmp(entry, pred::EQ, bit, zero);
        self.s.op(entry, "discard", Attr::NoUnwind, self.s.t.void, 82, &[kill]);
        Ok(())
    }

    /// Whether the program is a compute program that reads its group's number
    /// in x alone, with room for `USER_GROUP_BASE` among its user data.
    fn one_dimensional(&self) -> bool {
        const MOST: u32 = 20;
        let reads = |c| self.x.io.inputs.iter().any(|i| i.1 == Input::GroupId(c));
        let words = self
            .x
            .native
            .layout
            .iter()
            .map(|e| u32::from(e.user_data) + e.sgprs)
            .max()
            .unwrap_or(0);
        matches!(self.x.native.io, StageIo::Cs(_))
            && reads(0)
            && !reads(1)
            && !reads(2)
            && words <= MOST
            && !crate::spill::is_spilled(self.x.native)
    }

    /// A component of a compute thread or group id, read in the entry block.
    fn compute_id(&mut self, name: &str, opcode: u32, c: u8) -> Val {
        let (entry, c) = (self.s.entry, self.s.m.i32(u32::from(c)));
        Val::I32(
            self.s
                .op(entry, name, Attr::ReadNone, self.s.t.i32, opcode, &[c]),
        )
    }

    fn find_input(&self, row: u8, channel: u8) -> Option<(usize, u8)> {
        self.s.inputs.iter().enumerate().find_map(|(id, e)| {
            let r = e.row?;
            // `then`, not `then_some`: the channel is only past `col` when
            // the condition holds.
            (r == u32::from(row) && channel >= e.col && channel < e.col + e.cols)
                .then(|| (id, channel - e.col))
        })
    }

    fn load_input(&mut self, id: usize, col: u8) -> Val {
        if self.s.inputs[id].half {
            // shortcut: 16-bit vertex inputs (the fetch routine's) are not
            // unpacked; pixel inputs are (`interp`).
            return Val::Missing("a 16-bit input");
        }
        self.load_any_input(id, col)
    }

    /// An input element's channel as declared (16-bit ones as 32-bit floats).
    fn load_any_input(&mut self, id: usize, col: u8) -> Val {
        let e = &mut self.s.inputs[id];
        e.usage |= 1 << col;
        let (int, bit) = (e.comp != 9, e.comp == 1);
        let ty = if bit {
            self.s.t.i1
        } else if int {
            self.s.t.i32
        } else {
            self.s.t.f32
        };
        let suffix = if bit {
            ".i1"
        } else if int {
            ".i32"
        } else {
            ".f32"
        };
        let entry = self.s.entry;
        let args = [
            self.s.m.i32(id as u32),
            self.s.m.i32(0),
            self.s.m.i8(col),
            self.s.m.undef(self.s.t.i32),
        ];
        let v = self.s.op(
            entry,
            &format!("loadInput{suffix}"),
            Attr::ReadNone,
            ty,
            4,
            &args,
        );
        if bit {
            let z = self.s.m.cast(entry, Cast::ZExt, v, self.s.t.i32);
            Val::I32(z)
        } else if int {
            Val::I32(v)
        } else {
            Val::I32(self.s.m.cast(entry, Cast::Bitcast, v, self.s.t.i32))
        }
    }

    /// The DXIL form of an IR value.
    fn get(&mut self, v: Value) -> Result<Val, Why> {
        if self.phi_at.contains_key(&v) {
            self.read_phis.insert(v);
        }
        let is_mask = self.x.st.masks.contains_key(&v) || self.x.st.highs.contains_key(&v);
        match self.vals.get(&v) {
            Some(&Val::Missing(_)) | None if self.mask_ok && is_mask => {
                return self.mask_dword(v).map(Val::I32);
            }
            Some(&Val::Missing(w)) => return Err(w),
            Some(&val) => return Ok(val),
            None => {}
        }
        if let Some(&(param, dword)) = self.params.get(&v) {
            let val = self.user(param, dword);
            self.vals.insert(v, val);
            return Ok(val);
        }
        if let Some(loaded) = self.lazy_barycentric(v) {
            loaded?;
            return Ok(self.vals[&v]);
        }
        Err("a value defined after its use")
    }

    /// Loads `v` if it is a barycentric input VGPR not loaded yet (see
    /// `inputs`): `None` if it is not one.
    fn lazy_barycentric(&mut self, v: Value) -> Option<Result<(), Why>> {
        let (kind, index) = self.x.io.inputs.iter().find_map(|&(w, i)| match i {
            Input::Barycentric { kind, index } if w == v => Some((kind, index)),
            _ => None,
        })?;
        let val = self.barycentric(kind, index);
        self.vals.insert(v, val);
        Some(match val {
            Val::Missing(w) => Err(w),
            _ => Ok(()),
        })
    }

    /// Barycentric `index` (0 i, 1 j) of `kind` as a value: a channel of
    /// `SV_Barycentrics` declared with the same interpolation mode.
    ///
    /// GFX10 interpolates P0 + i (P1 - P0) + j (P2 - P0), so i and j are
    /// the weights of vertices 1 and 2. The host's weights (x, y, z) are
    /// those of vertices 0, 1 and 2, vertex 0 being the provoking vertex,
    /// which is the console's P0 (`v_interp_mov` P0 is lowered to a flat
    /// input): i is y and j is z.
    /// shortcut: triangles only; on lines and points the console's i and j
    /// are not checked against the host's weights.
    fn barycentric(&mut self, kind: Barycentric, index: u8) -> Val {
        let Some(mode) = interp_mode(kind) else {
            return Val::Missing("pull-model barycentrics");
        };
        if index > 1 {
            return Val::Missing("pull-model barycentrics");
        }
        // One element per interpolation mode (the console's own, if its
        // signature declares one): DXIL allows two.
        let bary = |e: &SigElement| e.kind == 28;
        let id = match self
            .s
            .inputs
            .iter()
            .position(|e| bary(e) && (e.interp == mode || e.usage == 0))
        {
            Some(id) => id,
            None => {
                let index = self.s.inputs.iter().filter(|e| bary(e)).count() as u32;
                if index >= 2 {
                    return Val::Missing("barycentrics of a third interpolation mode");
                }
                // A system value the validator wants unpacked (packing
                // location -1), like other non-packed system values.
                self.s.inputs.push(SigElement {
                    name: "SV_Barycentrics".into(),
                    index,
                    kind: 28,
                    comp: 9,
                    interp: mode,
                    row: None,
                    col: 0,
                    cols: 3,
                    usage: 0,
                    half: false,
                });
                self.s.inputs.len() - 1
            }
        };
        let e = &mut self.s.inputs[id];
        if e.col != 0 || e.cols < 3 {
            return Val::Missing("a console barycentrics element without i and j");
        }
        e.row = None;
        e.interp = mode;
        self.s.flags |= flags::BARYCENTRICS;
        self.load_any_input(id, index + 1)
    }

    fn i32_of(&mut self, v: Value) -> Result<V, Why> {
        match self.get(v)? {
            Val::I32(x) => Ok(x),
            Val::Bit(x) => Ok(self.s.m.cast(self.cur, Cast::ZExt, x, self.s.t.i32)),
            Val::Missing(w) => Err(w),
        }
    }

    /// The register a 16-bit write leaves one half of. A register the
    /// host has no value for keeps zeros: the 2026 compiler writes a vertex
    /// program's f16 results into v2 (the primitive id, which a host vertex
    /// shader lacks) and masks the kept half off (`v_fma_mixlo_f16`, then
    /// `v_and_b32 0xffff`; "16-bit varyings and front face" in `diff_tests`).
    fn kept_half(&mut self, v: Value) -> Result<V, Why> {
        if let Some(Val::Missing(_)) = self.vals.get(&v) {
            return Ok(self.s.m.i32(0));
        }
        self.i32_of(v)
    }

    /// A user-data dword: a root parameter's value.
    fn user(&mut self, param: usize, dword: u32) -> Val {
        let rp = self.x.native.layout[param];
        match rp.root {
            RootType::ResourceHeap | RootType::SamplerHeap => return Val::I32(self.s.m.i32(0)),
            RootType::Constants | RootType::Table => {}
            _ => return Val::Missing("a root descriptor"),
        }
        let index = u32::from(rp.user_data) + dword - self.user_first();
        self.user_reads.insert(
            index,
            UserData {
                index,
                slot: rp.slot,
                root: rp.root,
                dword,
            },
        );
        Val::I32(self.user_at(index))
    }

    /// The user-data index that is dword 0 of the host's user data: 0, or
    /// 16 for a program with a spilled user-data table, whose parameters
    /// all sit at 16 and above. (The host's root signature has 64 dwords:
    /// a builder stage with constants up to index 45, eight root views,
    /// their biases and the memory directory would not fit with 16 dwords
    /// nothing reads in front.)
    fn user_first(&self) -> u32 {
        if crate::spill::is_spilled(self.x.native) {
            16
        } else {
            0
        }
    }

    /// A user-data dword no register of the console's holds: one the host
    /// computes when it binds (`root` says what, an `Other` code of
    /// `shader.rs`), placed after the layout's own dwords.
    fn host_word(&mut self, root: RootType, slot: u8, dword: u32) -> V {
        let known = self
            .user_reads
            .values()
            .find(|u| u.root == root && u.slot == slot && u.dword == dword)
            .map(|u| u.index);
        let index = match known {
            Some(index) => index,
            None => {
                let first = self.user_first();
                let layout = &self.x.native.layout;
                let mut index = layout
                    .iter()
                    .map(|e| u32::from(e.user_data) + e.sgprs)
                    .max()
                    .unwrap_or(0)
                    .saturating_sub(first);
                while self.user_reads.contains_key(&index) {
                    index += 1;
                }
                self.user_reads.insert(
                    index,
                    UserData {
                        index,
                        slot,
                        root,
                        dword,
                    },
                );
                index
            }
        };
        self.user_at(index)
    }

    /// User-data dword `index`, loaded in the entry block.
    fn user_at(&mut self, index: u32) -> V {
        self.s.user_data = self.s.user_data.max(index + 1);
        let h = match self.user_data {
            Some(h) => h,
            None => {
                let h = self.s.user_data_handle();
                self.user_data = Some(h);
                h
            }
        };
        let entry = self.s.entry;
        let row = self.s.m.i32(index / 4);
        let row = self.unknown_row(entry, row);
        let r = self.s.op(
            entry,
            "cbufferLoadLegacy.i32",
            Attr::ReadOnly,
            self.s.t.cbuf_ret,
            59,
            &[h, row],
        );
        self.s.m.extract(entry, r, index % 4)
    }

    /// Constant-buffer row `row`, plus a dword the host sets to 0 where the
    /// driver must not know the row when it compiles the program
    /// (`USER_ZERO`, #3894/#3920); `row` itself elsewhere, and for the load of
    /// that dword itself.
    fn unknown_row(&mut self, at: usize, row: V) -> V {
        match self.row_zero() {
            Some(zero) => self.s.m.bin(at, Bin::Add, row, zero),
            None => row,
        }
    }

    /// The dword [`Self::unknown_row`] adds, where it adds one.
    fn row_zero(&mut self) -> Option<V> {
        if self.user_zero_loading || !user_zero_wanted(self.x.native.stage) {
            return None;
        }
        Some(match self.user_zero {
            Some(z) => z,
            None => {
                self.user_zero_loading = true;
                let z = self.host_word(RootType::Other(super::shader::USER_ZERO), 0, 0);
                self.user_zero_loading = false;
                self.user_zero = Some(z);
                z
            }
        })
    }

    /// Whether some instruction reads `v` as a number (or may, through a
    /// join), rather than in a descriptor operand.
    fn read_as_number(&self, v: Value) -> bool {
        let numbers = self.numbers.get_or_init(|| {
            let mut read = HashSet::new();
            for b in &self.x.p.blocks {
                read.extend(b.phis.iter().flat_map(|p| p.args.iter().copied()));
                for i in &b.insts {
                    if matches!(i.fields, Fields::Sop { .. } | Fields::Valu(_)) {
                        read.extend(i.reads.iter().map(|r| r.1));
                    }
                }
            }
            read
        });
        numbers.contains(&v)
    }

    /// Whether some instruction computes with `v` (scalar or vector
    /// arithmetic), rather than only naming it in a descriptor operand,
    /// moving it (at most `depth` moves are followed) or comparing it: a
    /// waterfall loop keeps a descriptor's dwords per lane, reads the first
    /// lane's back and compares the lanes' with them.
    fn computed_with(&self, v: Value, depth: u32) -> bool {
        // Indexed: a scan of the whole program per call, again for each move it follows,
        // took 39f0e9aeb156a61c (13890 blocks, 2453 descriptor loads) 25-45 s.
        let readers = self.readers.get_or_init(|| {
            let mut readers: HashMap<Value, Vec<&'a Inst>> = HashMap::new();
            for i in self.x.p.blocks.iter().flat_map(|b| &b.insts) {
                for r in &i.reads {
                    let at = readers.entry(r.1).or_default();
                    if !at.last().is_some_and(|&l| std::ptr::eq(l, i)) {
                        at.push(i);
                    }
                }
            }
            readers
        });
        readers.get(&v).into_iter().flatten().any(|i| {
            let name = i.name();
            let moves = matches!(
                name,
                "s_mov_b32"
                    | "s_mov_b64"
                    | "v_mov_b32"
                    | "v_readfirstlane_b32"
                    | "v_readlane_b32"
                    | "v_writelane_b32"
                    | "v_cndmask_b32"
            );
            match &i.fields {
                Fields::Sop { .. } | Fields::Valu(_) if moves => {
                    depth > 0 && i.writes.iter().any(|w| self.computed_with(w.1, depth - 1))
                }
                Fields::Sop { .. } | Fields::Valu(_) => {
                    !(name.starts_with("v_cmp") || name.starts_with("s_cmp"))
                }
                _ => false,
            }
        })
    }

    /// Whether the image `src` names is one of 32-bit integers (one channel):
    /// the program has an integer atomic on the same table entry, which
    /// takes no other view.
    fn is_counter(&self, src: &Source) -> bool {
        let Some(this) = self.entry(src) else {
            return false;
        };
        self.x.res.descriptors.iter().any(|d| {
            let i = &self.x.p.blocks[d.site.0].insts[d.site.1];
            d.role == Role::Resource
                && matches!(i.fields, Fields::Image { dmask: 1, .. })
                && matches!(
                    i.name(),
                    "image_atomic_add"
                        | "image_atomic_sub"
                        | "image_atomic_and"
                        | "image_atomic_or"
                        | "image_atomic_xor"
                        | "image_atomic_smin"
                        | "image_atomic_smax"
                        | "image_atomic_umin"
                        | "image_atomic_umax"
                )
                && self.entry(&d.source) == Some(this)
        })
    }

    /// Which table entry `src` is loaded from: its root parameter and byte.
    fn entry(&self, src: &Source) -> Option<(usize, u32)> {
        let Source::Loaded { load, first } = src else {
            return None;
        };
        let a = self.scalar.get(load).filter(|a| a.dynamic.is_none())?;
        Some((a.param, a.offset + 4 * u32::from(*first)))
    }

    /// See [`Lower::coherent`].
    fn find_coherent(&mut self) {
        let found: Vec<_> = self
            .x
            .res
            .descriptors
            .iter()
            .filter(|d| {
                let i = &self.x.p.blocks[d.site.0].insts[d.site.1];
                matches!(&i.fields, Fields::Buffer { cache, .. } if cache.glc)
                    && i.name().starts_with("buffer_load_dword")
                    && self.used_kind(&d.source).is_some_and(|u| u.kind == ResourceType::Uav)
            })
            .filter_map(|d| self.entry(&d.source))
            .collect();
        self.coherent.extend(found);
    }

    /// `lo`, `hi` plus the instruction's byte offset `off`, with the carry.
    fn address_plus(&mut self, lo: V, hi: V, off: i32) -> (V, V) {
        if off == 0 {
            return (lo, hi);
        }
        let c = self.cur;
        let i32t = self.s.t.i32;
        let k = self.s.m.i32(off as u32);
        let sum = self.s.m.bin(c, Bin::Add, lo, k);
        // Up: a carry when the sum wrapped below `lo`. Down: a borrow when
        // it wrapped above.
        let wrapped = self
            .s
            .m
            .cmp(c, if off > 0 { pred::IULT } else { pred::IUGT }, sum, lo);
        let one = self.s.m.cast(c, Cast::ZExt, wrapped, i32t);
        let hi = self.s.m.bin(c, if off > 0 { Bin::Add } else { Bin::Sub }, hi, one);
        (sum, hi)
    }

    /// Title memory at the 40-bit address `lo`, `hi` (`shader.rs`
    /// `SLOT_MEMORY`): the handle of the raw view of the host copy holding
    /// it and the byte in that view. A page without a copy reads zeros
    /// (and drops writes) through the null view at the first slot, and its
    /// number is left for the host, for lanes that run (`guard`). Goes on in
    /// another block.
    /// With `store`, a page that is not to be written ([`super::shader::MEMORY_READ_ONLY`])
    /// is the null view.
    fn memory(&mut self, lo: V, hi: V, guard: Option<V>, store: bool) -> (V, V) {
        let page = self.memory_page(lo, hi);
        let (slot, start, there) = self.memory_entry(page, guard, store);
        self.page_there = Some(there);
        self.memory_view(slot, start, lo)
    }

    /// Wave-uniform [`Lower::memory`] for scalar (`s_load_dword*`) reads whose
    /// address lives in SGPRs, emitting a uniform descriptor heap handle
    /// (`nonuniform = false`) instead of a divergent waterfall loop.
    fn memory_uniform(&mut self, lo: V, hi: V, guard: Option<V>, store: bool) -> (V, V) {
        let page = self.memory_page(lo, hi);
        let (slot, start, there) = self.memory_entry(page, guard, store);
        self.page_there = Some(there);
        self.memory_view_with(slot, start, lo, false)
    }

    /// The number of the 64 KiB page of the address `lo`, `hi`: its entry in
    /// the directory.
    fn memory_page(&mut self, lo: V, hi: V) -> V {
        use super::shader::MEMORY_PAGES;
        let c = self.cur;
        let i32t = self.s.t.i32;
        let k = |l: &mut Self, v: u32| l.s.m.i32(v);
        let (k16, k8) = (k(self, 16), k(self, 0xFF));
        let low = self.s.m.bin(c, Bin::LShr, lo, k16);
        let high = self.s.m.bin(c, Bin::And, hi, k8);
        let high = self.s.m.bin(c, Bin::Shl, high, k16);
        let page = self.s.m.bin(c, Bin::Or, low, high);
        // Inside the directory whatever the address (lanes that do not run
        // compute one too); its last entry is never filled.
        let last = k(self, MEMORY_PAGES - 1);
        let page = self
            .s
            .op(c, "binary.i32", Attr::ReadNone, i32t, 40, &[page, last]);
        self.s.m.tag(page, Tag::Clamp);
        page
    }

    /// The look in the directory for `page` ([`Lower::memory_page`]): the heap
    /// slot of the view of the copy that holds it (the null view's without a
    /// copy, and with `store` for a page that is not to be written), the
    /// page's first byte in that view, and whether there is a copy. Leaves
    /// the number of a page without one for the host, for lanes that run
    /// (`guard`). Goes on in another block.
    fn memory_entry(&mut self, page: V, guard: Option<V>, store: bool) -> (V, V, V) {
        use super::shader::{MEMORY_FAULTS, MEMORY_READ_ONLY, SLOT_FAULTS, SLOT_MEMORY, USER_MEMORY_BASE};
        let c = self.cur;
        let (i32t, res) = (self.s.t.i32, self.s.t.res_ret);
        let k = |l: &mut Self, v: u32| l.s.m.i32(v);
        let k3 = k(self, 3);
        let at = self.s.m.bin(c, Bin::Shl, page, k3);
        let directory = self.s.root_srv_handle(SLOT_MEMORY);
        let (iu, both, align) = (self.s.m.undef(i32t), self.s.m.i8(3), k(self, 4));
        let entry = self.s.op(
            c,
            "rawBufferLoad.f32",
            Attr::ReadOnly,
            res,
            139,
            &[directory, at, iu, both, align],
        );
        let (copy, start) = (self.s.m.extract(c, entry, 0), self.s.m.extract(c, entry, 1));
        let (number, start) = (self.as_int(copy), self.as_int(start));
        let mask = k(self, !MEMORY_READ_ONLY);
        let copy = self.s.m.bin(c, Bin::And, number, mask);
        // A page without a copy: its number, at a place by the number. In a
        // branch: the notes lie in the PC's memory, and a store there with
        // every node of every ray would be most of what a trace does.
        let zero = k(self, 0);
        let mut missing = self.s.m.cmp(c, pred::EQ, copy, zero);
        if let Some(g) = guard {
            missing = self.s.m.bin(c, Bin::And, missing, g);
        }
        let places = k(self, MEMORY_FAULTS - 1);
        let faults = self.s.root_uav_handle(SLOT_FAULTS);
        let noting = self.begin_guarded(Some(missing));
        let c = self.cur;
        let place = self.s.m.bin(c, Bin::URem, page, places);
        let one = k(self, 1);
        let place = self.s.m.bin(c, Bin::Add, place, one);
        let k2 = k(self, 2);
        let place = self.s.m.bin(c, Bin::Shl, place, k2);
        let void = self.s.t.void;
        let mask = self.s.m.i8(1);
        self.s.op(
            c,
            "rawBufferStore.i32",
            Attr::NoUnwind,
            void,
            140,
            &[faults, place, iu, page, iu, iu, iu, mask, align],
        );
        self.end_guarded(noting, &[]);
        let c = self.cur;
        let there = self.s.m.cmp(c, pred::NE, copy, zero);
        let copy = if store {
            let closed = self.s.m.cmp(c, pred::SLT, number, zero);
            self.s.m.select(c, closed, zero, copy)
        } else {
            copy
        };
        let base = self.host_word(RootType::Other(USER_MEMORY_BASE), 0, 0);
        let slot = self.s.m.bin(c, Bin::Add, base, copy);
        (slot, start, there)
    }

    /// The raw view at heap slot `slot` and the byte in it of the address
    /// whose low dword is `lo`, for a page that begins at byte `start` there
    /// ([`Lower::memory_entry`]).
    fn memory_view(&mut self, slot: V, start: V, lo: V) -> (V, V) {
        self.memory_view_with(slot, start, lo, true)
    }

    fn memory_view_with(&mut self, slot: V, start: V, lo: V, nonuniform: bool) -> (V, V) {
        let c = self.cur;
        // The builder's threads read what others of the dispatch wrote (a
        // refit climbs from children to parents): globally coherent.
        let coherent = if crate::spill::is_spilled(self.x.native) { 0x4000 } else { 0 };
        let h = self
            .s
            .heap_handle(c, slot, false, nonuniform, (11 | 0x1000 | coherent, 0));
        let k64k = self.s.m.i32(0xFFFF);
        let within = self.s.m.bin(c, Bin::And, lo, k64k);
        let byte = self.s.m.bin(c, Bin::Add, start, within);
        (h, byte)
    }

    /// Whether this program's loads by address share their looks in the
    /// directory ([`Lower::memory_near`]): the programs that walk the
    /// title's structures. Not the structure builder's (they also store, and
    /// are not what a frame's time goes to), and not with
    /// `VICTORY_MEMORY_NEAR=0`.
    fn memory_shares(&self) -> bool {
        super::memory_near() && !crate::spill::is_spilled(self.x.native)
    }

    /// [`Lower::memory`] for a read of a program that walks the title's
    /// structures; `base` is what names the address before the
    /// instruction's offset (its address registers' values).
    ///
    /// A read of the page an earlier read looked up takes that look's copy
    /// and start: no load from the directory, no test for a missing page.
    ///
    /// This form gives a view's handle, for the node test's own loads; it
    /// saves the look but picks the view anew (a handle cannot be joined).
    /// [`Lower::memory_near_words`] reads through the earlier look's view.
    pub(super) fn memory_near(&mut self, lo: V, hi: V, base: (V, V), guard: Option<V>) -> (V, V) {
        if !self.memory_shares() {
            return self.memory(lo, hi, guard, false);
        }
        let page = self.memory_page(lo, hi);
        let (slot, start, there) = match self.look_before(base) {
            None => self.memory_entry(page, guard, false),
            Some(earlier) => {
                let look = self.looks[earlier];
                let head = self.cur;
                let same = self.s.m.cmp(head, pred::EQ, page, look.page);
                let near = self.s.m.bin(head, Bin::And, same, look.there);
                let (far, join) = (self.s.m.new_block(), self.s.m.new_block());
                self.s.m.terminate(head, Term::CondBr(near, join, far));
                self.cur = far;
                let (slot, start, there) = self.memory_entry(page, guard, false);
                let far_end = self.cur;
                self.s.m.terminate(far_end, Term::Br(join));
                self.cur = join;
                self.memory_joined(join, (head, look.slot, look.start, look.there), (far_end, slot, start, there))
            }
        };
        self.page_there = Some(there);
        let (view, byte) = self.memory_view(slot, start, lo);
        self.looks.push(Look {
            ir: self.cur_ir,
            base,
            page,
            slot,
            start,
            there,
            home: self.cur,
            view: Some(view),
        });
        (view, byte)
    }

    /// The slot, the start and "there is a copy" of a look at `join`, from
    /// the earlier look's (coming from block `near.0`) and this read's own
    /// (from `far.0`).
    fn memory_joined(&mut self, join: usize, near: (usize, V, V, V), far: (usize, V, V, V)) -> (V, V, V) {
        let (i32t, i1t) = (self.s.t.i32, self.s.t.i1);
        let mut joined = |ty, a: V, b: V| {
            let phi = self.s.m.phi(join, ty);
            self.s.m.set_phi(phi, vec![(a, near.0), (b, far.0)]);
            phi
        };
        (joined(i32t, near.1, far.1), joined(i32t, near.2, far.2), joined(i1t, near.3, far.3))
    }

    /// `n` dwords at `byte` of the raw view `h`, read by one call.
    fn memory_words(&mut self, h: V, byte: V, n: u8) -> Vec<V> {
        let c = self.cur;
        let (iu, align) = (self.s.m.undef(self.s.t.i32), self.s.m.i32(4));
        let mask = self.s.m.i8((1u8 << n) - 1);
        let r = self.s.op(
            c,
            "rawBufferLoad.f32",
            Attr::ReadOnly,
            self.s.t.res_ret,
            139,
            &[h, byte, iu, mask, align],
        );
        (0..n)
            .map(|k| {
                let x = self.s.m.extract(c, r, u32::from(k));
                self.as_int(x)
            })
            .collect()
    }

    /// The `n` dwords at the address `lo`, `hi` of title memory, for a
    /// program that walks ([`Lower::memory_shares`]); see
    /// [`Lower::memory_near`].
    fn memory_near_words(&mut self, lo: V, hi: V, base: (V, V), guard: Option<V>, n: u8) -> Vec<V> {
        let page = self.memory_page(lo, hi);
        let Some(earlier) = self.look_before(base) else {
            let (slot, start, there) = self.memory_entry(page, guard, false);
            self.page_there = Some(there);
            let (view, byte) = self.memory_view(slot, start, lo);
            self.looks.push(Look {
                ir: self.cur_ir,
                base,
                page,
                slot,
                start,
                there,
                home: self.cur,
                view: Some(view),
            });
            return self.memory_words(view, byte, n);
        };
        let look = self.looks[earlier];
        let head = self.cur;
        let same = self.s.m.cmp(head, pred::EQ, page, look.page);
        let near = self.s.m.bin(head, Bin::And, same, look.there);
        let (short, far, join) = (self.s.m.new_block(), self.s.m.new_block(), self.s.m.new_block());
        self.s.m.terminate(head, Term::CondBr(near, short, far));
        // The earlier look's page: its view, the same start.
        self.cur = short;
        let view = match look.view {
            Some(view) => view,
            None if look.base == base => {
                let view = self.memory_handle(look.home, look.slot);
                self.looks[earlier].view = Some(view);
                view
            }
            None => self.memory_handle(short, look.slot),
        };
        let k64k = self.s.m.i32(0xFFFF);
        let within = self.s.m.bin(short, Bin::And, lo, k64k);
        let byte = self.s.m.bin(short, Bin::Add, look.start, within);
        let near_words = self.memory_words(view, byte, n);
        self.s.m.terminate(short, Term::Br(join));
        // Another page: a look of its own.
        self.cur = far;
        let (slot, start, there) = self.memory_entry(page, guard, false);
        let (view, byte) = self.memory_view(slot, start, lo);
        let far_words = self.memory_words(view, byte, n);
        let far_end = self.cur;
        self.s.m.terminate(far_end, Term::Br(join));
        self.cur = join;
        let i32t = self.s.t.i32;
        let words = near_words
            .iter()
            .zip(&far_words)
            .map(|(&a, &b)| {
                let phi = self.s.m.phi(join, i32t);
                self.s.m.set_phi(phi, vec![(a, short), (b, far_end)]);
                phi
            })
            .collect();
        let (slot, start, there) =
            self.memory_joined(join, (short, look.slot, look.start, look.there), (far_end, slot, start, there));
        self.page_there = Some(there);
        self.looks.push(Look {
            ir: self.cur_ir,
            base,
            page,
            slot,
            start,
            there,
            home: join,
            view: None,
        });
        words
    }

    /// The handle of the raw view of title memory at heap slot `slot`, made
    /// in `block`.
    fn memory_handle(&mut self, block: usize, slot: V) -> V {
        let coherent = if crate::spill::is_spilled(self.x.native) { 0x4000 } else { 0 };
        self.s.heap_handle(block, slot, false, true, (11 | 0x1000 | coherent, 0))
    }

    /// The earlier look (its place in `looks`) a read from `base` in the
    /// block being lowered may take its page from ([`Lower::memory_near`]):
    /// the first one from the same address registers (a record's dwords: its
    /// view serves them all), else the latest.
    fn look_before(&mut self, base: (V, V)) -> Option<usize> {
        if self.looks.is_empty() {
            return None;
        }
        if self.idom.is_none() {
            let p = self.x.p;
            let order = crate::ir::reverse_postorder(&p.blocks);
            self.idom = Some(crate::ir::idoms(&p.blocks, &order, &self.rpo));
        }
        let idom = self.idom.as_ref().expect("made above");
        // This block and those that dominate it, up to the header of the
        // innermost loop around it: a look from before the loop is of
        // another node.
        let mut above = vec![self.cur_ir];
        let mut d = self.cur_ir;
        while !self.counters.contains_key(&d) && idom[d] != d && idom[d] != usize::MAX {
            d = idom[d];
            above.push(d);
        }
        let known = |l: &Look| above.contains(&l.ir);
        let canon = (self.s.m.strip_const_add(base.0), base.1);
        self.looks
            .iter()
            .position(|l| known(l) && (self.s.m.strip_const_add(l.base.0), l.base.1) == canon)
            .or_else(|| self.looks.iter().rposition(known))
    }

    /// The title address in the root view `src` is built around, in a program
    /// with a spilled user-data table (`shader.rs` `USER_ROOT_ADDRESS`).
    fn root_address(&mut self, src: &Source) -> Option<(V, V)> {
        use super::shader::USER_ROOT_ADDRESS;
        let Source::Built { address, .. } = src else {
            return None;
        };
        let rp = *self.x.native.layout.get(address.param)?;
        if rp.root != RootType::Descriptor || !crate::spill::is_spilled(self.x.native) {
            return None;
        }
        let used = self.x.native.used.iter().find(|u| u.user_data == rp.user_data)?;
        if !matches!(used.kind, ResourceType::Srv | ResourceType::Uav) {
            return None;
        }
        let lo = self.host_word(RootType::Other(USER_ROOT_ADDRESS), rp.slot, 0);
        let hi = self.host_word(RootType::Other(USER_ROOT_ADDRESS + 1), rp.slot, 0);
        Some((lo, hi))
    }

    /// For an access through such a root view: the raw view of the host copy
    /// and the byte in it of the view's byte `off` (signed: an offset below
    /// the address stays below it). [`Lower::handle`] gives the same view for
    /// the rest of the instruction. None for any other source. Goes on in
    /// another block. Lanes where `inside` is false touch nothing: their
    /// loads read zeros and their stores are dropped, as the console's
    /// range check does.
    /// shortcut: an access of several dwords is taken not to cross the end
    /// of a host copy (the builder's records lie on their size).
    fn root_memory(
        &mut self,
        src: &Source,
        off: V,
        guard: Option<V>,
        store: bool,
        inside: Option<V>,
    ) -> Option<(V, V)> {
        let (lo, hi) = self.root_address(src)?;
        let c = self.cur;
        let i32t = self.s.t.i32;
        let sum = self.s.m.bin(c, Bin::Add, lo, off);
        let wrapped = self.s.m.cmp(c, pred::IULT, sum, lo);
        let carry = self.s.m.cast(c, Cast::ZExt, wrapped, i32t);
        let k31 = self.s.m.i32(31);
        let sign = self.s.m.bin(c, Bin::AShr, off, k31);
        let hi = self.s.m.bin(c, Bin::Add, hi, carry);
        let mut hi = self.s.m.bin(c, Bin::Add, hi, sign);
        let mut sum = sum;
        let mut guard = guard;
        if let Some(inside) = inside {
            // Address 0 is a page without a copy: it reads zeros and drops
            // writes, and no shader fault is noted for it.
            let zero = self.s.m.i32(0);
            sum = self.s.m.select(c, inside, sum, zero);
            hi = self.s.m.select(c, inside, hi, zero);
            guard = Some(match guard {
                Some(g) => self.s.m.bin(c, Bin::And, g, inside),
                None => inside,
            });
        }
        if super::builder_bounds() {
            // No structure is near 64 MiB (the greatest seen has 14). One
            // whose memory was written over says it has gigabytes, and the
            // builder's copy of it went through all other structures' memory
            // after it and, past 2 GiB, before it. Nothing is there instead.
            let (below, all, zero) = (self.s.m.i32(16 << 20), self.s.m.i32(80 << 20), self.s.m.i32(0));
            let at = self.s.m.bin(c, Bin::Add, off, below);
            let near = self.s.m.cmp(c, pred::IULT, at, all);
            sum = self.s.m.select(c, near, sum, zero);
            hi = self.s.m.select(c, near, hi, zero);
        }
        let (h, byte) = self.memory(sum, hi, guard, store);
        self.root_copy = Some(h);
        Some((h, byte))
    }

    /// `global_load_*`, `global_store_*` and `global_atomic_*` on title
    /// memory by address (`resource::MEMORY`): the address is the VGPR
    /// pair, each lane its own.
    fn memory_flat(&mut self, inst: &Inst, b: usize, i: usize) -> Result<(), Why> {
        let Fields::Flat {
            dst,
            addr,
            data,
            saddr,
            offset,
            lds,
            cache,
        } = &inst.fields
        else {
            unreachable!()
        };
        if *lds || !matches!(saddr, None | Some(Operand::Scalar { code: NULL, .. })) {
            return Err("a global address with a scalar base");
        }
        let Some(Operand::Vector { reg: areg, .. }) = *addr else {
            return Err("a global address not in VGPRs");
        };
        let word = |l: &mut Self, k: u8| -> Result<V, Why> {
            let v = inst.read(Reg::V(areg + u16::from(k))).ok_or("a global address")?;
            l.i32_of(v)
        };
        let base = (word(self, 0)?, word(self, 1)?);
        let (lo, hi) = self.address_plus(base.0, base.1, i32::from(*offset));
        let guard = self.effect_guard(b, i)?;
        let (i32t, res, void) = (self.s.t.i32, self.s.t.res_ret, self.s.t.void);
        let iu = self.s.m.undef(i32t);
        let align = self.s.m.i32(4);
        let name = inst.name();
        let count = |rest: &str| match rest {
            "dword" => Ok(1u8),
            "dwordx2" => Ok(2),
            "dwordx3" => Ok(3),
            "dwordx4" => Ok(4),
            _ => Err(name),
        };
        if let Some(rest) = name.strip_prefix("global_load_") {
            let n = count(rest)?;
            let Some(Operand::Vector { reg, .. }) = *dst else {
                return Err("a global load result");
            };
            if self.memory_shares() {
                let words = self.memory_near_words(lo, hi, base, guard, n);
                for (k, x) in words.into_iter().enumerate() {
                    self.write(inst, Reg::V(reg + k as u16), x, guard);
                }
                return Ok(());
            }
            let (h, byte) = self.memory(lo, hi, guard, false);
            let c = self.cur;
            let mask = self.s.m.i8((1u8 << n) - 1);
            let r = self.s.op(
                c,
                "rawBufferLoad.f32",
                Attr::ReadOnly,
                res,
                139,
                &[h, byte, iu, mask, align],
            );
            for k in 0..n {
                let x = self.s.m.extract(c, r, u32::from(k));
                let x = self.as_int(x);
                self.write(inst, Reg::V(reg + u16::from(k)), x, guard);
            }
            return Ok(());
        }
        if let Some(rest) = name.strip_prefix("global_store_") {
            let n = count(rest)?;
            let d = data.as_ref().ok_or("global store data")?;
            let vals = self.vgprs(inst, d, n)?;
            let (h, byte) = self.memory(lo, hi, guard, true);
            let mut args = vec![h, byte, iu];
            args.extend(&vals);
            args.resize(3 + 4, iu);
            args.push(self.s.m.i8((1u8 << n) - 1));
            args.push(align);
            let at = self.begin_guarded(guard);
            self.s
                .op(self.cur, "rawBufferStore.i32", Attr::NoUnwind, void, 140, &args);
            self.end_guarded(at, &[]);
            return Ok(());
        }
        let Some(op) = name.strip_prefix("global_atomic_") else {
            return Err(name);
        };
        let d = data.as_ref().ok_or("global atomic data")?;
        let v = self.vgprs(inst, d, 1)?[0];
        // With `glc` the value from before comes back, in the result
        // register the instruction names.
        let back = match (*dst, cache.glc) {
            (Some(Operand::Vector { reg, .. }), true) => Some(reg),
            _ => None,
        };
        let old = match back.and_then(|reg| inst.read(Reg::V(reg))) {
            Some(x) => self.i32_of(x)?,
            None => self.s.m.i32(0),
        };
        let (h, byte) = self.memory(lo, hi, guard, true);
        let c = self.cur;
        // DXIL's atomic operations: add 0, and 1, or 2, xor 3, signed
        // minimum 4 and maximum 5, unsigned 6 and 7, exchange 8.
        let simple = match op {
            "add" => Some((0, v)),
            "sub" => {
                let zero = self.s.m.i32(0);
                Some((0, self.s.m.bin(c, Bin::Sub, zero, v)))
            }
            "and" => Some((1, v)),
            "or" => Some((2, v)),
            "xor" => Some((3, v)),
            "smin" => Some((4, v)),
            "smax" => Some((5, v)),
            "umin" => Some((6, v)),
            "umax" => Some((7, v)),
            "swap" => Some((8, v)),
            "fmin" | "fmax" => None,
            _ => return Err(name),
        };
        let at = self.begin_guarded(guard);
        let was = match simple {
            Some((code, x)) => {
                let code = self.s.m.i32(code);
                self.s.op(
                    self.cur,
                    "atomicBinOp.i32",
                    Attr::NoUnwind,
                    i32t,
                    78,
                    &[h, code, byte, iu, iu, x],
                )
            }
            None => {
                // A float minimum or maximum has no atomic operation on
                // the host: the dword is exchanged for the smaller (larger)
                // of itself and the value until no other thread got in
                // between. Each failed pass means another one's succeeded;
                // the limit only keeps a broken card from hanging.
                let head = self.cur;
                let mask = self.s.m.i8(1);
                let first = self.s.op(
                    head,
                    "rawBufferLoad.f32",
                    Attr::ReadOnly,
                    res,
                    139,
                    &[h, byte, iu, mask, align],
                );
                let first = self.s.m.extract(head, first, 0);
                let first = self.as_int(first);
                let (pass, done) = (self.s.m.new_block(), self.s.m.new_block());
                self.s.m.terminate(head, Term::Br(pass));
                self.cur = pass;
                let seen = self.s.m.phi(pass, i32t);
                let n = self.s.m.phi(pass, i32t);
                let (f32t, fv) = (self.s.t.f32, self.as_float(v));
                let fseen = self.as_float(seen);
                // `dx.op.binary`: FMax 35, FMin 36.
                let pick = if op == "fmin" { 36 } else { 35 };
                let wanted = self
                    .s
                    .op(pass, "binary.f32", Attr::ReadNone, f32t, pick, &[fseen, fv]);
                let wanted = self.as_int(wanted);
                let found = self.s.op(
                    pass,
                    "atomicCompareExchange.i32",
                    Attr::NoUnwind,
                    i32t,
                    79,
                    &[h, byte, iu, iu, seen, wanted],
                );
                let one = self.s.m.i32(1);
                let n1 = self.s.m.bin(pass, Bin::Add, n, one);
                let lost = self.s.m.cmp(pass, pred::NE, found, seen);
                let limit = self.s.m.i32(1 << 16);
                let more = self.s.m.cmp(pass, pred::IULT, n1, limit);
                let again = self.s.m.bin(pass, Bin::And, lost, more);
                self.s.m.terminate(pass, Term::CondBr(again, pass, done));
                let zero = self.s.m.i32(0);
                self.s.m.set_phi(seen, vec![(first, head), (found, pass)]);
                self.s.m.set_phi(n, vec![(zero, head), (n1, pass)]);
                self.cur = done;
                found
            }
        };
        let was = self.end_guarded(at, &[(was, old)])[0];
        if let Some(reg) = back {
            self.write(inst, Reg::V(reg), was, None);
        }
        Ok(())
    }

    /// `s_load_dword*` from title memory by address (`resource::MEMORY`):
    /// the SGPR pair plus the instruction's offsets.
    fn memory_smem(&mut self, inst: &Inst) -> Result<(), Why> {
        let Fields::Smem {
            data: Some(Operand::Scalar { code, .. }),
            base: Operand::Scalar { code: base, .. },
            offset,
            soffset,
            ..
        } = inst.fields
        else {
            return Err("a scalar load from memory");
        };
        let count = match inst.name().strip_prefix("s_load_dword") {
            Some("") => 1u8,
            Some("x2") => 2,
            Some("x4") => 4,
            Some("x8") => 8,
            Some("x16") => 16,
            _ => return Err("a scalar memory access by address"),
        };
        let word = |l: &mut Self, k: u8| -> Result<V, Why> {
            let v = inst.read(Reg::S(base + k)).ok_or("an address not in SGPRs")?;
            l.i32_of(v)
        };
        let (mut lo, mut hi) = (word(self, 0)?, word(self, 1)?);
        let c = self.cur;
        let (i32t, res) = (self.s.t.i32, self.s.t.res_ret);
        if !matches!(soffset, Operand::Scalar { code: NULL, .. }) {
            // An offset register counts up from the address.
            let so = self.operand(inst, &soffset)?;
            let sum = self.s.m.bin(c, Bin::Add, lo, so);
            let carry = self.s.m.cmp(c, pred::IULT, sum, lo);
            let carry = self.s.m.cast(c, Cast::ZExt, carry, i32t);
            hi = self.s.m.bin(c, Bin::Add, hi, carry);
            lo = sum;
        }
        let (iu, align) = (self.s.m.undef(i32t), self.s.m.i32(4));
        let (lo0, hi0) = self.address_plus(lo, hi, offset);
        let (h0, byte0) = self.memory_uniform(lo0, hi0, None, false);
        let first_n = count.min(4);
        {
            let c = self.cur;
            let mask = self.s.m.i8((1u8 << first_n) - 1);
            let r = self.s.op(
                c,
                "rawBufferLoad.f32",
                Attr::ReadOnly,
                res,
                139,
                &[h0, byte0, iu, mask, align],
            );
            for k in 0..first_n {
                let x = self.s.m.extract(c, r, u32::from(k));
                let x = self.as_int(x);
                self.write(inst, Reg::S(code + k), x, None);
            }
        }
        if count > 4 {
            // 99.9%+ of scalar `s_load_dwordx8`/`x16` loads stay inside the
            // same 64 KiB page: reuse `(h0, byte0 + 4*first)` without repeating
            // the `SLOT_MEMORY` directory lookup and `SLOT_FAULTS` branch.
            let head = self.cur;
            let k64k = self.s.m.i32(0xFFFF);
            let within0 = self.s.m.bin(head, Bin::And, lo0, k64k);
            let limit = self.s.m.i32(0x10000 - 4 * u32::from(count));
            let same_page = self.s.m.cmp(head, pred::IULE, within0, limit);
            let (fast, slow, join) = (
                self.s.m.new_block(),
                self.s.m.new_block(),
                self.s.m.new_block(),
            );
            self.s.m.terminate(head, Term::CondBr(same_page, fast, slow));

            self.cur = fast;
            let mut fast_vals = Vec::with_capacity(usize::from(count - 4));
            for first in (4..count).step_by(4) {
                let n = (count - first).min(4);
                let delta = self.s.m.i32(4 * u32::from(first));
                let byte = self.s.m.bin(fast, Bin::Add, byte0, delta);
                let mask = self.s.m.i8((1u8 << n) - 1);
                let r = self.s.op(
                    fast,
                    "rawBufferLoad.f32",
                    Attr::ReadOnly,
                    res,
                    139,
                    &[h0, byte, iu, mask, align],
                );
                for k in 0..n {
                    let x = self.s.m.extract(fast, r, u32::from(k));
                    fast_vals.push(self.as_int(x));
                }
            }
            let fast_end = self.cur;
            self.s.m.terminate(fast_end, Term::Br(join));

            self.cur = slow;
            let mut slow_vals = Vec::with_capacity(usize::from(count - 4));
            for first in (4..count).step_by(4) {
                let n = (count - first).min(4);
                let (lo_k, hi_k) = self.address_plus(lo, hi, offset + 4 * i32::from(first));
                let (h, byte) = self.memory_uniform(lo_k, hi_k, None, false);
                let c = self.cur;
                let mask = self.s.m.i8((1u8 << n) - 1);
                let r = self.s.op(
                    c,
                    "rawBufferLoad.f32",
                    Attr::ReadOnly,
                    res,
                    139,
                    &[h, byte, iu, mask, align],
                );
                for k in 0..n {
                    let x = self.s.m.extract(c, r, u32::from(k));
                    slow_vals.push(self.as_int(x));
                }
            }
            let slow_end = self.cur;
            self.s.m.terminate(slow_end, Term::Br(join));

            self.cur = join;
            for (idx, (fv, sv)) in fast_vals.into_iter().zip(slow_vals).enumerate() {
                let phi = self.s.m.phi(join, i32t);
                self.s.m.set_phi(phi, vec![(fv, fast_end), (sv, slow_end)]);
                self.write(inst, Reg::S(code + 4 + idx as u8), phi, None);
            }
        }
        Ok(())
    }

    /// A dword of a lane mask as a number: the ballot of the lanes' bits,
    /// taken in the block that writes the mask (see [`MaskData`]).
    fn mask_dword(&mut self, v: Value) -> Result<V, Why> {
        let (lo, high) = match self.x.st.highs.get(&v) {
            Some(&lo) => (lo, true),
            None => (v, false),
        };
        let &m = self.x.st.masks.get(&lo).ok_or(LANE_MASK)?;
        // A mask that holds lanes outside EXEC where it is written (the complement of one,
        // say) is the ballot of the lanes that are there: all of them, where two exchanging
        // host waves know every lane runs that block.
        let made = self.def_block.get(&lo).copied();
        let whole = self.exchange.is_some() && !self.local && made.is_none_or(|b| self.all_lanes(b))
            || self.every_lane.as_ref().is_some_and(|all| made.is_none_or(|b| all.get(b).copied().unwrap_or(false)));
        if !self.x.st.active.contains(&lo) && !whole {
            if self.exchange.is_some() && !self.local {
                need(made.unwrap_or(0));
            }
            return Err(MASK_ELSEWHERE);
        }
        let (x, y) = match self.ballots.get(&lo) {
            Some(&xy) => xy,
            None => {
                let at = match self.def_block.get(&lo) {
                    // Program inputs (EXEC on entry).
                    None => self.s.entry,
                    Some(&b) if b == self.cur_ir => self.cur,
                    Some(&b) => self.tail[b].ok_or("a lane mask written after its use")?,
                };
                if !self.balloting.insert(lo) {
                    return Err("a lane mask whose lanes depend on its own value");
                }
                let bit = self.boolean(m, at);
                self.balloting.remove(&lo);
                let mut bit = bit?;
                if let Some(active) = self.partial_active
                    && self.x.st.active.contains(&lo)
                {
                    bit = self.s.m.bin(at, Bin::And, bit, active);
                }
                let i32t = self.s.t.i32;
                let four = self.s.m.named_struct("dx.types.fouri32", vec![i32t; 4]);
                let r = self
                    .s
                    .op(at, "waveActiveBallot", Attr::NoUnwind, four, 116, &[bit]);
                self.s.flags |= flags::WAVE_OPS;
                let xy = if self.exchange.is_some() {
                    let lo_word = self.s.m.extract(at, r, 0);
                    // a host wave's ballot is its half's 32 bits: the halves exchange them
                    let b = self.def_block.get(&lo).copied();
                    if self.local {
                        if !self.local_ok && !self.local_any {
                            return Err("a lane mask read as data in a half-wave");
                        }
                    } else if !self.exchange.as_ref().is_some_and(|e| e.1) && !b.is_none_or(|b| self.all_lanes(b)) {
                        // (a group of 32 or fewer has no other half to exchange with)
                        need(b.unwrap_or(0));
                        return Err(DIVERGENT_MASK_EXCHANGE);
                    }
                    self.exchange_halves(at, lo_word)?
                } else {
                    let host = host_max_wave();
                    let lo_word = self.s.m.extract(at, r, 0);
                    let hi_word = if host > 0 && host <= 32 {
                        self.s.m.i32(0)
                    } else {
                        self.s.m.extract(at, r, 1)
                    };
                    (lo_word, hi_word)
                };
                self.ballots.insert(lo, xy);
                xy
            }
        };
        Ok(if high { y } else { x })
    }

    // ---- operands ----

    fn operand(&mut self, inst: &Inst, op: &Operand) -> Result<V, Why> {
        match *op {
            Operand::Scalar { code: NULL, .. } => Ok(self.s.m.i32(0)),
            Operand::Scalar { code, .. } => {
                let v = inst.read(Reg::S(code)).ok_or("an unread operand")?;
                self.i32_of(v)
            }
            Operand::Vector { reg, .. } => {
                let v = inst.read(Reg::V(reg)).ok_or("an unread operand")?;
                self.i32_of(v)
            }
            // src_scc: SCC as 0 or 1 (VIctory upstream 0b35b7f, as the dot
            // products and packed multiply-adds below).
            Operand::Const(253) => {
                let bit = self.scc_in(inst)?;
                Ok(self.s.m.cast(self.cur, Cast::ZExt, bit, self.s.t.i32))
            }
            // Nothing to wait for (see `ordered_section`).
            Operand::Const(POPS_EXITING) if !self.ordered.is_empty() => Ok(self.s.m.i32(0)),
            Operand::Const(c) => crate::resource::inline(c)
                .map(|x| self.s.m.i32(x))
                .ok_or("a special operand (vccz, execz, scc, lds_direct)"),
            Operand::Literal(x) => Ok(self.s.m.i32(x)),
            Operand::Attr { .. } => Err("an attribute operand"),
        }
    }

    /// An operand read as f16 data: GFX10 puts an inline f16 constant in
    /// the low half of the operand (upstream PR #637, checked there against
    /// the instruction encodings; the half-and-half reading taken from PR
    /// #458 gave the high half the constant too).
    fn f16_operand(&mut self, inst: &Inst, op: &Operand) -> Result<V, Why> {
        match *op {
            Operand::Const(c @ 240..=248) => Ok(self.s.m.i32(inline_f16(c))),
            _ => self.operand(inst, op),
        }
    }

    fn as_float(&mut self, x: V) -> V {
        self.s.m.cast(self.cur, Cast::Bitcast, x, self.s.t.f32)
    }

    fn as_int(&mut self, f: V) -> V {
        self.s.m.cast(self.cur, Cast::Bitcast, f, self.s.t.i32)
    }

    /// The SDWA operand selection of source `k`: a byte or word of the
    /// dword, zero- or sign-extended (none: the whole dword).
    fn sdwa_src(inst: &Inst, k: usize) -> Option<(u8, bool)> {
        let Fields::Valu(v) = &inst.fields else {
            return None;
        };
        let s = v.sdwa?;
        let sel = *s.src_sel.get(k)?;
        let sext = s.sext >> k & 1 != 0;
        (sel < 6).then_some((sel, sext))
    }

    /// Bits `sel` (0-3 a byte, 4-5 a word) of `x`, extended.
    fn select_bits(&mut self, x: V, sel: u8, sext: bool) -> V {
        let c = self.cur;
        let (width, at) = if sel < 4 {
            (8, 8 * sel)
        } else {
            (16, 16 * (sel - 4))
        };
        let left = self.s.m.i32(u32::from(32 - width - at));
        let t = self.s.m.bin(c, Bin::Shl, x, left);
        let right = self.s.m.i32(32 - u32::from(width));
        let op = if sext { Bin::AShr } else { Bin::LShr };
        self.s.m.bin(c, op, t, right)
    }

    /// A float source with its abs/neg modifiers.
    fn fsrc(&mut self, inst: &Inst, k: usize) -> Result<V, Why> {
        let Fields::Valu(v) = &inst.fields else {
            unreachable!()
        };
        let op = *v.src.get(k).ok_or("a missing operand")?;
        let selected = Self::sdwa_src(inst, k);
        let mut f = match op {
            _ if selected.is_some() => {
                let (sel, sext) = selected.expect("checked");
                let x = self.operand(inst, &op)?;
                let x = self.select_bits(x, sel, sext);
                self.as_float(x)
            }
            _ if k == 0 && self.src0.is_some() => {
                let x = self.src0.expect("checked");
                self.as_float(x)
            }
            Operand::Vector { .. } | Operand::Scalar { .. }
                if !matches!(op, Operand::Scalar { code: NULL, .. }) =>
            {
                let r = match op {
                    Operand::Vector { reg, .. } => Reg::V(reg),
                    Operand::Scalar { code, .. } => Reg::S(code),
                    _ => unreachable!(),
                };
                let val = inst.read(r).ok_or("an unread operand")?;
                match self.floats.get(&val) {
                    Some(&f) => f,
                    None => {
                        let x = self.i32_of(val)?;
                        self.as_float(x)
                    }
                }
            }
            _ => {
                let x = self.operand(inst, &op)?;
                self.as_float(x)
            }
        };
        if v.abs >> k & 1 != 0 {
            f = self.unary(6, f);
        }
        if v.neg >> k & 1 != 0 {
            let z = self.s.m.f32(0x8000_0000);
            f = self.s.m.bin(self.cur, Bin::Sub, z, f);
        }
        Ok(f)
    }

    fn src(&mut self, inst: &Inst, k: usize) -> Result<V, Why> {
        let Fields::Valu(v) = &inst.fields else {
            unreachable!()
        };
        let op = *v.src.get(k).ok_or("a missing operand")?;
        if v.abs >> k & 1 != 0 || v.neg >> k & 1 != 0 {
            return Err("integer operand modifiers");
        }
        match self.src0 {
            Some(x) if k == 0 => Ok(x),
            _ => {
                let x = self.operand(inst, &op)?;
                Ok(match Self::sdwa_src(inst, k) {
                    Some((sel, sext)) => self.select_bits(x, sel, sext),
                    None => x,
                })
            }
        }
    }

    /// With `VICTORY_NAN_SCRUB=1`, `f` or 0 where it is NaN or an infinity. Used on the
    /// colours pixel shaders write and on float image stores: one such value reaching the
    /// title's bloom, blur or the upscaler spreads into black patches that stay in its
    /// history (black blobs on NVIDIA). Not what the console does, so it is a switch.
    fn scrub_nan(&mut self, f: V) -> V {
        if !nan_scrub() {
            return f;
        }
        // Test |bits| >= 0x7F80_0000 in integer arithmetic (true for both ±Inf
        // and NaN) so host drivers (such as NVIDIA) cannot fold the check away
        // under fast-math.
        let c = self.cur;
        let bits = self.as_int(f);
        let mask = self.s.m.i32(0x7FFF_FFFF);
        let abs = self.s.m.bin(c, Bin::And, bits, mask);
        let inf = self.s.m.i32(0x7F80_0000);
        let bad = self.s.m.cmp(c, pred::IUGE, abs, inf);
        let zero = self.s.m.f32(0);
        self.s.m.select(c, bad, zero, f)
    }

    fn unary(&mut self, op: u32, f: V) -> V {
        self.s.op(
            self.cur,
            "unary.f32",
            Attr::ReadNone,
            self.s.t.f32,
            op,
            &[f],
        )
    }

    fn binary(&mut self, op: u32, a: V, b: V) -> V {
        self.s.op(
            self.cur,
            "binary.f32",
            Attr::ReadNone,
            self.s.t.f32,
            op,
            &[a, b],
        )
    }

    fn ibin(&mut self, op: u32, a: V, b: V) -> V {
        self.s.op(
            self.cur,
            "binary.i32",
            Attr::ReadNone,
            self.s.t.i32,
            op,
            &[a, b],
        )
    }

    fn fmad(&mut self, a: V, b: V, c: V) -> V {
        self.s.op(
            self.cur,
            "tertiary.f32",
            Attr::ReadNone,
            self.s.t.f32,
            46,
            &[a, b, c],
        )
    }

    /// Regular float binary op (`v_add_f32`, `v_sub_f32`, `v_mul_f32`,
    /// `v_rcp_f32`, `v_add_f16`, ...), tagged with DXIL `FastMathFlags` when
    /// `VICTORY_FAST_FLOAT` requests `BINOP_SAFE` or `BINOP_FAST`.
    fn fbin(&mut self, op: Bin, a: V, b: V) -> V {
        let ff = super::fast_float();
        let flags = if ff & super::fast_float::BINOP_FAST != 0 {
            super::bitcode::fmf::FAST
        } else if ff & super::fast_float::BINOP_SAFE != 0 {
            super::bitcode::fmf::SAFE_FAST
        } else {
            0
        };
        if flags != 0 {
            self.s.m.bin_flags(self.cur, op, a, b, flags)
        } else {
            self.s.m.bin(self.cur, op, a, b)
        }
    }

    /// Exact mathematical proof that `v_mul_legacy_f32(a, b)` equals IEEE
    /// `fmul(a, b)` across all IEEE values (including `±0`, `±Inf`, and `NaN`):
    /// either `a == b`, one operand is a non-zero finite constant, or both
    /// operands are proven finite and non-NaN by [`Module::bounded`].
    fn legacy_mul_proven_safe(&self, a: V, b: V) -> bool {
        let not_zero = |x: V| {
            self.s
                .m
                .float_k(x)
                .map(f32::from_bits)
                .is_some_and(|k| k != 0.0 && k.is_finite())
        };
        a == b
            || not_zero(a)
            || not_zero(b)
            || (self.s.m.bounded(a, 12).is_some() && self.s.m.bounded(b, 12).is_some())
    }

    /// Whether `v_mul_legacy_f32` / `v_mad_legacy_f32` / `v_mac_legacy_f32`
    /// may lower directly to IEEE `fmul` / `FMad` under `VICTORY_FAST_FLOAT`.
    fn fast_legacy_ok(&self, a: V, b: V) -> bool {
        let ff = super::fast_float();
        if ff & super::fast_float::LEGACY_ALL != 0 {
            return true;
        }
        if ff & super::fast_float::LEGACY_SAFE != 0 {
            return self.legacy_mul_proven_safe(a, b);
        }
        false
    }

    fn round_half(&mut self, f: V, default_nearest: bool) -> V {
        match self.mode16 {
            round16::Mode::Explicit(0) => self.f16_nearest(f),
            round16::Mode::Explicit(3) => self.f16_toward_zero(f),
            // Keep the fork's existing behavior for modes this path does not model.
            _ if default_nearest => self.f16_nearest(f),
            _ => self.s.op(self.cur, "legacyF32ToF16", Attr::ReadNone, self.s.t.i32, 130, &[f]),
        }
    }

    /// `f` as an f16 in the low bits, rounded toward zero: the nearest-even
    /// conversion, one step back toward zero where it rounded away (which
    /// also turns an overflow to infinity into the largest finite half).
    fn f16_toward_zero(&mut self, f: V) -> V {
        let c = self.cur;
        let i32t = self.s.t.i32;
        let h = self
            .s
            .op(c, "legacyF32ToF16", Attr::ReadNone, i32t, 130, &[f]);
        let back = self
            .s
            .op(c, "legacyF16ToF32", Attr::ReadNone, self.s.t.f32, 131, &[h]);
        let (fa, ba) = (self.unary(6, f), self.unary(6, back));
        // Ordered: never for NaN.
        let away = self.s.m.cmp(c, pred::OGT, ba, fa);
        let one = self.s.m.i32(1);
        let stepped = self.s.m.bin(c, Bin::Sub, h, one);
        self.s.m.select(c, away, stepped, h)
    }

    /// `f` as an f16 in the low bits, rounded to nearest, ties to even, as the console's
    /// 16-bit float operations round, whatever the host's own conversion does: D3D lets
    /// `f32tof16` round toward zero, and the NVIDIA driver's does (measured on an RTX 4070:
    /// `wave64_tests`). The conversion toward zero, or the next half away from zero where
    /// that one is nearer, or as near and the first one odd. Past the largest half the next
    /// one counts as 2^16, the bound IEEE rounds by, so 65520 and up become infinity.
    /// (`f` is an f32 result of two halves here; rounding it again to 16 bits gives the
    /// rounding of the exact result, 24 bits being more than twice 11 and two.)
    fn f16_nearest(&mut self, f: V) -> V {
        let c = self.cur;
        let f32t = self.s.t.f32;
        let lo = self.f16_toward_zero(f);
        let (one, zero) = (self.s.m.i32(1), self.s.m.i32(0));
        let hi = self.s.m.bin(c, Bin::Add, lo, one);
        let size = |l: &mut Self, h: V| {
            let w = l.s.op(c, "legacyF16ToF32", Attr::ReadNone, f32t, 131, &[h]);
            l.unary(6, w)
        };
        let (below, above) = (size(self, lo), size(self, hi));
        let (magnitude, infinity) = (self.s.m.i32(0x7FFF), self.s.m.i32(0x7C00));
        let m = self.s.m.bin(c, Bin::And, hi, magnitude);
        let top = self.s.m.cmp(c, pred::EQ, m, infinity);
        let bound = self.s.m.f32(65536.0f32.to_bits());
        let above = self.s.m.select(c, top, bound, above);
        let fa = self.unary(6, f);
        // (both differences are exact: the three values lie within one half's step)
        let under = self.s.m.bin(c, Bin::Sub, fa, below);
        let over = self.s.m.bin(c, Bin::Sub, above, fa);
        // Ordered: never for NaN, which stays what the conversion made of it.
        let nearer = self.s.m.cmp(c, pred::OLT, over, under);
        let tie = self.s.m.cmp(c, pred::OEQ, over, under);
        let odd = self.s.m.bin(c, Bin::And, lo, one);
        let odd = self.s.m.cmp(c, pred::NE, odd, zero);
        let tie = self.s.m.bin(c, Bin::And, tie, odd);
        let up = self.s.m.bin(c, Bin::Or, nearer, tie);
        self.s.m.select(c, up, hi, lo)
    }

    /// `(a >> off[4:0]) & ((1 << width) - 1)`, sign-extended from the field's
    /// top bit when `signed`; widths from 32 on take every bit (when
    /// `!width_is_5bit`, as in `s_bfe_*`). `v_bfe_*` masks `width` to 5 bits
    /// (`width_is_5bit == true`), matching DXIL `Ibfe` (51) / `Ubfe` (52)
    /// bit-for-bit on all inputs.
    fn bfe(&mut self, a: V, off: V, width: V, signed: bool, width_is_5bit: bool) -> V {
        let c = self.cur;
        if let (Some((_, off_k)), Some((_, w_k))) = (self.s.m.int_k(off), self.s.m.int_k(width)) {
            let off_u = (off_k as u32) & 31;
            let w_u = if width_is_5bit { (w_k as u32) & 31 } else { w_k as u32 };
            if w_u == 0 {
                return self.s.m.i32(0);
            }
            if off_u.saturating_add(w_u) >= 32 {
                if off_u == 0 {
                    return a;
                }
                let shift = if signed { Bin::AShr } else { Bin::LShr };
                let off_v = self.s.m.i32(off_u);
                return self.s.m.bin(c, shift, a, off_v);
            }
            if !signed {
                let shifted = if off_u == 0 {
                    a
                } else {
                    let off_v = self.s.m.i32(off_u);
                    self.s.m.bin(c, Bin::LShr, a, off_v)
                };
                let mask = self.s.m.i32((1u32 << w_u) - 1);
                return self.s.m.bin(c, Bin::And, shifted, mask);
            }
            let w_v = self.s.m.i32(w_u);
            let off_v = self.s.m.i32(off_u);
            return self
                .s
                .op(c, "tertiary.i32", Attr::ReadNone, self.s.t.i32, 51, &[w_v, off_v, a]);
        }
        let op = if signed { 51 } else { 52 };
        let bfe_val = self
            .s
            .op(c, "tertiary.i32", Attr::ReadNone, self.s.t.i32, op, &[width, off, a]);
        if width_is_5bit || self.s.m.max_u32_bound(width, 4) < 32 {
            return bfe_val;
        }
        let k31 = self.s.m.i32(31);
        let k32 = self.s.m.i32(32);
        let off_m = self.s.m.bin(c, Bin::And, off, k31);
        let shift = if signed { Bin::AShr } else { Bin::LShr };
        let full_val = self.s.m.bin(c, shift, a, off_m);
        let full = self.s.m.cmp(c, pred::IUGE, width, k32);
        self.s.m.select(c, full, full_val, bfe_val)
    }

    /// Holds a pixel float colour output to `[-65024, 65024]` (`VICTORY_HDR_CLAMP`).
    /// Prevents >65504 values from becoming `+Inf` in 16-bit float host targets
    /// (which the title's tonemap turns into black blobs/glitter).
    fn clamp_hdr(&mut self, f: V) -> V {
        if !hdr_clamp() {
            return f;
        }
        let c = self.cur;
        let min = self.s.m.f32((-HDR_MAX).to_bits());
        let max = self.s.m.f32(HDR_MAX.to_bits());
        let lo = self.binary(35, f, min); // FMax
        let hi = self.binary(36, lo, max); // FMin
        let nan = self.is_nan_f32(f);
        self.s.m.select(c, nan, max, hi)
    }

    /// Whether an f32 value is NaN, tested in integer arithmetic so host
    /// drivers (such as NVIDIA) do not fold `fcmp uno` away under fast-math.
    fn is_nan_f32(&mut self, f: V) -> V {
        let c = self.cur;
        let bits = self.as_int(f);
        let mask = self.s.m.i32(0x7FFF_FFFF);
        let abs = self.s.m.bin(c, Bin::And, bits, mask);
        let inf = self.s.m.i32(0x7F80_0000);
        self.s.m.cmp(c, pred::IUGT, abs, inf)
    }

    /// `a - floor(a)`, which on the hardware never reaches 1.0: where it
    /// would round to it (a tiny negative `a`), the result is `below_one`,
    /// the largest value under 1.0 in the operation's width. Hosts differ
    /// here (some give 1.0). Comparing against a `threshold` distinct from
    /// `below_one` prevents drivers (observed on NVIDIA) from folding
    /// `r > k ? k : r` into `minNum` (`FMNMX`) and swallowing NaN.
    fn fract(&mut self, a: V, threshold: f32, below_one: f32) -> V {
        let c = self.cur;
        let r = self.unary(22, a);
        if (host_rdna() & super::rdna::FRACT != 0
            || super::fast_float() & super::fast_float::MINMAX_MED3 != 0)
            && below_one == f32::from_bits(0x3F7F_FFFF)
        {
            return r;
        }
        let limit = self.s.m.f32(threshold.to_bits());
        let k = self.s.m.f32(below_one.to_bits());
        let over = self.s.m.cmp(c, pred::OGE, r, limit);
        self.s.m.select(c, over, k, r)
    }

    /// Sine, or cosine, of an angle in turns, as the hardware takes it. The
    /// whole turns are taken off first (`x - round_even(x)`, exact, within
    /// half a turn), so a large angle keeps its fraction; scaling to radians
    /// first rounds it away. A zero passes unreduced (the sine of -0 is -0).
    /// The sine of a half turn and the cosine of a quarter turn are exactly
    /// +0 on the hardware, where the host's function of the rounded angle
    /// gives about 1e-7. Infinities and NaN give NaN.
    /// shortcut: below 2^-12 turns the hardware scales by a slightly
    /// different constant than 2π (a last-place difference).
    fn trig_turns(&mut self, x: V, cosine: bool) -> V {
        let c = self.cur;
        let zero = self.s.m.f32(0);
        let whole = self.unary(26, x);
        let part = self.s.m.bin(c, Bin::Sub, x, whole);
        let is_zero = self.s.m.cmp(c, pred::OEQ, x, zero);
        let part = self.s.m.select(c, is_zero, x, part);
        let k = self.s.m.f32(TWO_PI.to_bits());
        let angle = self.s.m.bin(c, Bin::Mul, part, k);
        let r = self.unary(if cosine { 12 } else { 13 }, angle);
        let at = if cosine { 0.25f32 } else { 0.5 };
        let at = self.s.m.f32(at.to_bits());
        let size = self.unary(6, part);
        let exact = self.s.m.cmp(c, pred::OEQ, size, at);
        self.s.m.select(c, exact, zero, r)
    }

    /// The high dword of a 32 × 32-bit product, using native 32-bit DXIL
    /// `dx.op.binaryWithTwoOuts.i32` (`IMul` = 41, `UMul` = 42) so shaders do
    /// not require `flags::INT64` or 64-bit register pairs.
    fn mul_hi(&mut self, a: V, b: V, signed: bool) -> V {
        let c = self.cur;
        if let (Some((_, ka)), Some((_, kb))) = (self.s.m.int_k(a), self.s.m.int_k(b)) {
            let hi = if signed {
                ((i64::from(ka as u32 as i32) * i64::from(kb as u32 as i32)) >> 32) as u32
            } else {
                ((u64::from(ka as u32) * u64::from(kb as u32)) >> 32) as u32
            };
            return self.s.m.i32(hi);
        }
        let ret = self.s.two_i32();
        let op = if signed { 41 } else { 42 };
        let pair = self
            .s
            .op(c, "binaryWithTwoOuts.i32", Attr::ReadNone, ret, op, &[a, b]);
        // `%dx.types.twoi32` for `IMul`/`UMul`: field 0 is high, field 1 is low
        // (verified on hardware + WARP by `mul_hi_signed_and_unsigned_match_rdna2`).
        self.s.m.extract(c, pair, 0)
    }

    /// Recognizes the standard 9-instruction RDNA2 IEEE `f32` division macro
    /// ending at `v_div_fixup_f32(q1, den, num)` (`v_div_scale_f32` ×2 ->
    /// `v_rcp_f32` -> `v_fma_f32` ×2 -> `v_mul_f32` -> `v_fma_f32` ->
    /// `v_div_fmas_f32` -> `v_div_fixup_f32`) and collapses it to a single
    /// strict IEEE `fdiv f32 %num, %den` (`Bin::SDiv`), letting `drop_dead`
    /// eliminate ~150+ software scaling/fixup instructions. Standalone
    /// `v_div_fixup_f32` instructions that do not match the full sequence fall
    /// back untouched to the full bitwise implementation.
    fn try_fold_ieee_div_f32(&mut self, inst: &Inst, den: V, num: V) -> Option<V> {
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum Key {
            Val(Value),
            Const(u32),
        }

        let Fields::Valu(v) = &inst.fields else {
            return None;
        };
        if v.src.len() != 3
            || v.abs != 0
            || v.neg != 0
            || v.opsel != 0
            || v.sdwa.is_some()
            || v.dpp.is_some()
        {
            return None;
        }
        let dst_val = inst.writes.first()?.1;
        let cur_b = *self.def_block.get(&dst_val)?;
        let cur_i = self.x.p.blocks[cur_b]
            .insts
            .iter()
            .position(|j| j.writes.iter().any(|w| w.1 == dst_val))?;
        let cur_g = self.x.st.guards[cur_b][cur_i];

        let op_key = |j: &Inst, op: &Operand| -> Option<Key> {
            match op {
                Operand::Vector { reg, .. } => j.read(Reg::V(*reg)).map(Key::Val),
                Operand::Scalar { code, .. } => j.read(Reg::S(*code)).map(Key::Val),
                Operand::Const(k) => crate::resource::inline(*k).map(Key::Const),
                Operand::Literal(bits) => Some(Key::Const(*bits)),
                _ => None,
            }
        };
        let is_plain = |f: &crate::gfx10::Valu| -> bool {
            f.abs == 0
                && f.neg == 0
                && !f.clamp
                && f.omod == 0
                && f.opsel == 0
                && f.sdwa.is_none()
                && f.dpp.is_none()
        };
        let def_of = |val: Value| -> Option<&'a Inst> {
            let def_b = *self.def_block.get(&val)?;
            let (def_i, def_inst) = self.x.p.blocks[def_b]
                .insts
                .iter()
                .enumerate()
                .find(|(_, j)| j.writes.iter().any(|w| w.1 == val))?;
            let dg = self.x.st.guards[def_b][def_i];
            if dg.is_some() && dg != cur_g {
                return None;
            }
            Some(def_inst)
        };
        // Follow plain register copies (`v_mov_b32`, `s_mov_b32`, `s_mov_b64`) so
        // spilled `vcc` (`s_mov_b32 vcc_lo, sN`) and interleaved multi-component
        // divisions (`x/w`, `y/w`, `z/w`) match cleanly.
        let peel_key = |mut key: Key| -> Key {
            for _ in 0..4 {
                let Key::Val(val) = key else { break };
                let Some(def_inst) = def_of(val) else { break };
                let next = match &def_inst.fields {
                    Fields::Valu(f)
                        if def_inst.name() == "v_mov_b32" && is_plain(f) && f.src.len() == 1 =>
                    {
                        op_key(def_inst, &f.src[0])
                    }
                    Fields::Sop { src, .. }
                        if matches!(def_inst.name(), "s_mov_b32" | "s_mov_b64")
                            && src.len() == 1 =>
                    {
                        op_key(def_inst, &src[0])
                    }
                    _ => None,
                };
                match next {
                    Some(k) => key = k,
                    None => break,
                }
            }
            key
        };
        let peeled_op_key = |j: &Inst, op: &Operand| -> Option<Key> {
            op_key(j, op).map(&peel_key)
        };
        let match_fma = |j: &Inst| -> Option<(Key, bool, Key, bool, Key, bool)> {
            let Fields::Valu(f) = &j.fields else {
                return None;
            };
            if f.abs != 0
                || f.clamp
                || f.omod != 0
                || f.opsel != 0
                || f.sdwa.is_some()
                || f.dpp.is_some()
            {
                return None;
            }
            match j.name() {
                "v_fma_f32" | "v_fmaak_f32" if f.src.len() == 3 => Some((
                    peeled_op_key(j, &f.src[0])?,
                    f.neg & 1 != 0,
                    peeled_op_key(j, &f.src[1])?,
                    f.neg & 2 != 0,
                    peeled_op_key(j, &f.src[2])?,
                    f.neg & 4 != 0,
                )),
                "v_fmac_f32" if f.src.len() == 2 => {
                    let Some(Operand::Vector { reg, .. }) = f.dst else {
                        return None;
                    };
                    Some((
                        peeled_op_key(j, &f.src[0])?,
                        f.neg & 1 != 0,
                        peeled_op_key(j, &f.src[1])?,
                        f.neg & 2 != 0,
                        peel_key(Key::Val(j.read(Reg::V(reg))?)),
                        false,
                    ))
                }
                _ => None,
            }
        };

        let Key::Val(q_val) = peeled_op_key(inst, &v.src[0])? else {
            return None;
        };
        let den_key = peeled_op_key(inst, &v.src[1])?;
        let num_key = peeled_op_key(inst, &v.src[2])?;

        // 8. `v_div_fmas_f32 q1, rem, r1, q0` (implicit VCC from scale_den).
        let fmas_inst = def_of(q_val)?;
        if fmas_inst.name() != "v_div_fmas_f32" {
            return None;
        }
        let Fields::Valu(fmas_v) = &fmas_inst.fields else {
            return None;
        };
        if !is_plain(fmas_v) || fmas_v.src.len() != 3 {
            return None;
        }
        let Key::Val(rem_val) = peeled_op_key(fmas_inst, &fmas_v.src[0])? else {
            return None;
        };
        let Key::Val(r1_val) = peeled_op_key(fmas_inst, &fmas_v.src[1])? else {
            return None;
        };
        let Key::Val(q0_val) = peeled_op_key(fmas_inst, &fmas_v.src[2])? else {
            return None;
        };

        // 1. `v_div_scale_f32 s_den, vcc, den, den, num`.
        let Key::Val(vcc_val) = peel_key(Key::Val(fmas_inst.read(Reg::S(crate::ir::VCC))?)) else {
            return None;
        };
        let scale_den_inst = def_of(vcc_val)?;
        if scale_den_inst.name() != "v_div_scale_f32" {
            return None;
        }
        let Fields::Valu(sd_v) = &scale_den_inst.fields else {
            return None;
        };
        if !is_plain(sd_v) || sd_v.src.len() != 3 {
            return None;
        }
        if peeled_op_key(scale_den_inst, &sd_v.src[0])? != den_key
            || peeled_op_key(scale_den_inst, &sd_v.src[1])? != den_key
            || peeled_op_key(scale_den_inst, &sd_v.src[2])? != num_key
        {
            return None;
        }
        let Some(Operand::Vector { reg: s_den_reg, .. }) = sd_v.dst else {
            return None;
        };
        let s_den_key = Key::Val(scale_den_inst.write(Reg::V(s_den_reg))?);

        // 6. `v_mul_f32 q0, s_num, r1` (operands commutative).
        let q0_inst = def_of(q0_val)?;
        if q0_inst.name() != "v_mul_f32" {
            return None;
        }
        let Fields::Valu(q0_v) = &q0_inst.fields else {
            return None;
        };
        if !is_plain(q0_v) || q0_v.src.len() != 2 {
            return None;
        }
        let (m0, m1) = (
            peeled_op_key(q0_inst, &q0_v.src[0])?,
            peeled_op_key(q0_inst, &q0_v.src[1])?,
        );
        let r1_key = Key::Val(r1_val);
        let s_num_key = if m0 == r1_key {
            m1
        } else if m1 == r1_key {
            m0
        } else {
            return None;
        };
        let Key::Val(s_num_val) = s_num_key else {
            return None;
        };

        // 2. `v_div_scale_f32 s_num, _, num, den, num`.
        let scale_num_inst = def_of(s_num_val)?;
        if scale_num_inst.name() != "v_div_scale_f32" {
            return None;
        }
        let Fields::Valu(sn_v) = &scale_num_inst.fields else {
            return None;
        };
        if !is_plain(sn_v) || sn_v.src.len() != 3 {
            return None;
        }
        if peeled_op_key(scale_num_inst, &sn_v.src[0])? != num_key
            || peeled_op_key(scale_num_inst, &sn_v.src[1])? != den_key
            || peeled_op_key(scale_num_inst, &sn_v.src[2])? != num_key
        {
            return None;
        }

        // 7. `v_fma_f32 rem, -s_den, q0, s_num`.
        let rem_inst = def_of(rem_val)?;
        let (ra, rna, rb, rnb, rc, rnc) = match_fma(rem_inst)?;
        let q0_key = Key::Val(q0_val);
        if rc != s_num_key
            || rnc
            || !(rna ^ rnb)
            || !((ra == s_den_key && rb == q0_key) || (ra == q0_key && rb == s_den_key))
        {
            return None;
        }

        // 5. `v_fma_f32 r1, e0, r0, r0`.
        let r1_inst = def_of(r1_val)?;
        let (p0, pn0, p1, pn1, pc, pnc) = match_fma(r1_inst)?;
        if pn0 || pn1 || pnc {
            return None;
        }
        let Key::Val(r0_val) = pc else {
            return None;
        };
        let e0_key = if p0 == pc {
            p1
        } else if p1 == pc {
            p0
        } else {
            return None;
        };
        let Key::Val(e0_val) = e0_key else {
            return None;
        };

        // 4. `v_fma_f32 e0, -s_den, r0, 1.0`.
        let e0_inst = def_of(e0_val)?;
        let (ea, ena, eb, enb, ec, enc) = match_fma(e0_inst)?;
        let r0_key = Key::Val(r0_val);
        if ec != Key::Const(1.0f32.to_bits())
            || enc
            || !(ena ^ enb)
            || !((ea == s_den_key && eb == r0_key) || (ea == r0_key && eb == s_den_key))
        {
            return None;
        }

        // 3. `v_rcp_f32 r0, s_den`.
        let r0_inst = def_of(r0_val)?;
        if r0_inst.name() != "v_rcp_f32" {
            return None;
        }
        let Fields::Valu(r0_v) = &r0_inst.fields else {
            return None;
        };
        if !is_plain(r0_v)
            || r0_v.src.len() != 1
            || peeled_op_key(r0_inst, &r0_v.src[0])? != s_den_key
        {
            return None;
        }

        // Strict IEEE `fdiv f32 %num, %den` (no fast-math flags).
        Some(self.s.m.bin(self.cur, Bin::SDiv, num, den))
    }

    /// `0 × anything = 0`, as in D3D9.
    fn legacy_mul(&mut self, a: V, b: V) -> V {
        let c = self.cur;
        if host_rdna() & super::rdna::LEGACY != 0
            || super::fast_float() & super::fast_float::LEGACY_SAFE != 0
        {
            let zero = self.s.m.f32(0);
            // A product is not 0 only where one factor is 0 and the other an
            // infinity or no number: never of a value with itself, nor of two
            // finite ones, and only where the finite one of two is 0.
            let (fa, fb) = (self.s.m.bounded(a, 12).is_some(), self.s.m.bounded(b, 12).is_some());
            let not_zero = |l: &Self, x: V| {
                l.s.m
                    .float_k(x)
                    .map(f32::from_bits)
                    .is_some_and(|k| k != 0.0 && k.is_finite())
            };
            if fa && fb {
                return self.fbin(Bin::Mul, a, b);
            }
            if a == b || not_zero(self, a) || not_zero(self, b) {
                return self.s.m.bin(c, Bin::Mul, a, b);
            }
            // Strict IEEE `fmul` (no `fast`/`nnan`/`ninf` flags): under
            // `BINOP_FAST`, `fmul fast` lets NVIDIA legally optimize away the
            // `select(asked == 0.0, 0.0, m)` zero-guard, turning `0 * Inf/NaN`
            // into NaN (skin/decal blotches).
            let m = self.s.m.bin(c, Bin::Mul, a, b);
            let asked = match (fa, fb) {
                (true, _) => a,
                (_, true) => b,
                _ => {
                    let (a, b) = (self.unary(6, a), self.unary(6, b));
                    self.binary(36, a, b)
                }
            };
            let z = self.s.m.cmp(c, pred::OEQ, asked, zero);
            return self.s.m.select(c, z, zero, m);
        }
        let m = self.s.m.bin(c, Bin::Mul, a, b);
        let zero = self.s.m.f32(0);
        let az = self.s.m.cmp(c, pred::OEQ, a, zero);
        let bz = self.s.m.cmp(c, pred::OEQ, b, zero);
        let z = self.s.m.bin(c, Bin::Or, az, bz);
        self.s.m.select(c, z, zero, m)
    }

    // ---- lane booleans ----

    fn count_bdd_uncached(&self, b: Bool, at: usize, limit: usize) -> usize {
        if b == Bool::TRUE || b == Bool::FALSE || self.bools.contains_key(&(at, b)) {
            return 0;
        }
        let mut seen: HashSet<Bool> = HashSet::new();
        let mut ops = 0usize;
        let mut stack = vec![b];
        while let Some(cur) = stack.pop() {
            if cur == Bool::TRUE
                || cur == Bool::FALSE
                || self.bools.contains_key(&(at, cur))
                || !seen.insert(cur)
            {
                continue;
            }
            let Some((_, lo, hi)) = self.x.st.bools.node(cur) else {
                continue;
            };
            if lo == Bool::FALSE && hi == Bool::TRUE {
                continue;
            }
            ops += 1;
            if ops >= limit {
                return limit;
            }
            if lo != Bool::FALSE && lo != Bool::TRUE {
                stack.push(lo);
            }
            if hi != Bool::FALSE && hi != Bool::TRUE {
                stack.push(hi);
            }
        }
        ops
    }

    fn count_expr_uncached(&self, eid: u32, at: usize, limit: usize) -> usize {
        if self.expr_vals.contains_key(&(at, eid)) {
            return 0;
        }
        let mut seen: HashSet<u32> = HashSet::new();
        let mut ops = 0usize;
        let mut stack = vec![eid];
        while let Some(cur) = stack.pop() {
            if self.expr_vals.contains_key(&(at, cur)) || !seen.insert(cur) {
                continue;
            }
            match self.x.st.bools.expr(cur) {
                BoolExpr::Const(_) | BoolExpr::Atom(_) => {}
                BoolExpr::Not(a) => {
                    ops += 1;
                    if ops >= limit {
                        return limit;
                    }
                    stack.push(a);
                }
                BoolExpr::And(a, b) | BoolExpr::Or(a, b) | BoolExpr::Xor(a, b) => {
                    ops += 1;
                    if ops >= limit {
                        return limit;
                    }
                    stack.push(a);
                    stack.push(b);
                }
                BoolExpr::Ite(c, t, f) => {
                    ops += 1;
                    if ops >= limit {
                        return limit;
                    }
                    stack.push(c);
                    stack.push(t);
                    stack.push(f);
                }
            }
        }
        ops
    }

    fn lower_bool_expr(&mut self, eid: u32, at: usize) -> Result<V, Why> {
        if let Some(&v) = self.expr_vals.get(&(at, eid)) {
            return Ok(v);
        }
        let v = match self.x.st.bools.expr(eid) {
            BoolExpr::Const(k) => self.s.m.bool(k),
            BoolExpr::Atom(atom) => self.atom(atom, at)?,
            BoolExpr::Not(a) => {
                let va = self.lower_bool_expr(a, at)?;
                let t = self.s.m.bool(true);
                self.s.m.bin(at, Bin::Xor, va, t)
            }
            BoolExpr::And(a, b) => {
                let va = self.lower_bool_expr(a, at)?;
                let vb = self.lower_bool_expr(b, at)?;
                self.s.m.bin(at, Bin::And, va, vb)
            }
            BoolExpr::Or(a, b) => {
                let va = self.lower_bool_expr(a, at)?;
                let vb = self.lower_bool_expr(b, at)?;
                self.s.m.bin(at, Bin::Or, va, vb)
            }
            BoolExpr::Xor(a, b) => {
                let va = self.lower_bool_expr(a, at)?;
                let vb = self.lower_bool_expr(b, at)?;
                self.s.m.bin(at, Bin::Xor, va, vb)
            }
            BoolExpr::Ite(c, t, f) => {
                let vc = self.lower_bool_expr(c, at)?;
                let vt = self.lower_bool_expr(t, at)?;
                let vf = self.lower_bool_expr(f, at)?;
                self.s.m.select(at, vc, vt, vf)
            }
        };
        self.expr_vals.insert((at, eid), v);
        Ok(v)
    }

    fn boolean(&mut self, b: Bool, at: usize) -> Result<V, Why> {
        if b == Bool::TRUE || b == Bool::FALSE {
            return Ok(self.s.m.bool(b == Bool::TRUE));
        }
        if let Some(&v) = self.bools.get(&(at, b)) {
            return Ok(v);
        }
        if let Some(eid) = self.x.st.bools.best_expr(b) {
            let bdd_ops = self.count_bdd_uncached(b, at, 1024);
            if bdd_ops > 2 {
                let expr_ops = self.count_expr_uncached(eid, at, bdd_ops);
                if expr_ops < bdd_ops {
                    let v = self.lower_bool_expr(eid, at)?;
                    self.bools.insert((at, b), v);
                    return Ok(v);
                }
            }
        }
        self.boolean_bdd(b, at)
    }

    fn boolean_bdd(&mut self, b: Bool, at: usize) -> Result<V, Why> {
        if b == Bool::TRUE || b == Bool::FALSE {
            return Ok(self.s.m.bool(b == Bool::TRUE));
        }
        if let Some(&v) = self.bools.get(&(at, b)) {
            return Ok(v);
        }
        // Flatten right-associative ROBDD conjunction chains (`a0 & !a1 & a2 & ... & tail`)
        // and disjunction chains (`a0 | !a1 | a2 | ... | tail`) into left-associative
        // prefix chains so shared prefixes (`a0 & !a1 & a2`) CSE across every guard
        // in the block and across dominated blocks via `opt::REUSE`.
        let (atom0, lo0, hi0) = self.x.st.bools.node(b).expect("not a constant");
        if (lo0 == Bool::FALSE && hi0 != Bool::TRUE) || (hi0 == Bool::FALSE && lo0 != Bool::TRUE) {
            let mut terms: Vec<(Atom, bool)> = Vec::new();
            let mut cur = b;
            while let Some((atom, lo, hi)) = self.x.st.bools.node(cur) {
                if lo == Bool::FALSE && hi == Bool::TRUE {
                    terms.push((atom, true));
                    cur = Bool::TRUE;
                    break;
                } else if lo == Bool::TRUE && hi == Bool::FALSE {
                    terms.push((atom, false));
                    cur = Bool::TRUE;
                    break;
                } else if lo == Bool::FALSE {
                    terms.push((atom, true));
                    cur = hi;
                } else if hi == Bool::FALSE {
                    terms.push((atom, false));
                    cur = lo;
                } else {
                    break;
                }
            }
            let mut acc = {
                let (a0, pos0) = terms[0];
                let v0 = self.atom(a0, at)?;
                if pos0 {
                    v0
                } else {
                    let t = self.s.m.bool(true);
                    self.s.m.bin(at, Bin::Xor, v0, t)
                }
            };
            for &(atom, pos) in &terms[1..] {
                let va = self.atom(atom, at)?;
                acc = if pos {
                    self.s.m.bin(at, Bin::And, acc, va)
                } else {
                    let f = self.s.m.bool(false);
                    self.s.m.select(at, va, f, acc)
                };
            }
            if cur != Bool::TRUE {
                let tail = self.boolean(cur, at)?;
                acc = self.s.m.bin(at, Bin::And, acc, tail);
            }
            self.bools.insert((at, b), acc);
            return Ok(acc);
        }
        if (hi0 == Bool::TRUE && lo0 != Bool::FALSE) || (lo0 == Bool::TRUE && hi0 != Bool::FALSE) {
            let mut terms: Vec<(Atom, bool)> = Vec::new();
            let mut cur = b;
            while let Some((atom, lo, hi)) = self.x.st.bools.node(cur) {
                if lo == Bool::FALSE && hi == Bool::TRUE {
                    terms.push((atom, true));
                    cur = Bool::FALSE;
                    break;
                } else if lo == Bool::TRUE && hi == Bool::FALSE {
                    terms.push((atom, false));
                    cur = Bool::FALSE;
                    break;
                } else if hi == Bool::TRUE {
                    terms.push((atom, true));
                    cur = lo;
                } else if lo == Bool::TRUE {
                    terms.push((atom, false));
                    cur = hi;
                } else {
                    break;
                }
            }
            let mut acc = {
                let (a0, pos0) = terms[0];
                let v0 = self.atom(a0, at)?;
                if pos0 {
                    v0
                } else {
                    let t = self.s.m.bool(true);
                    self.s.m.bin(at, Bin::Xor, v0, t)
                }
            };
            for &(atom, pos) in &terms[1..] {
                let va = self.atom(atom, at)?;
                acc = if pos {
                    self.s.m.bin(at, Bin::Or, acc, va)
                } else {
                    let t = self.s.m.bool(true);
                    self.s.m.select(at, va, acc, t)
                };
            }
            if cur != Bool::FALSE {
                let tail = self.boolean(cur, at)?;
                acc = self.s.m.bin(at, Bin::Or, acc, tail);
            }
            self.bools.insert((at, b), acc);
            return Ok(acc);
        }
        let a = self.atom(atom0, at)?;
        let m = &mut self.s.m;
        let v = match (lo0, hi0) {
            (Bool::FALSE, Bool::TRUE) => a,
            (Bool::TRUE, Bool::FALSE) => {
                let t = m.bool(true);
                m.bin(at, Bin::Xor, a, t)
            }
            (l, h) => {
                let l = self.boolean(l, at)?;
                let h = self.boolean(h, at)?;
                self.s.m.select(at, a, h, l)
            }
        };
        self.bools.insert((at, b), v);
        Ok(v)
    }

    fn atom(&mut self, atom: Atom, at: usize) -> Result<V, Why> {
        match atom {
            Atom::Lane(v) => self.lane_bits.get(&v).copied().ok_or_else(|| {
                self.lane_fail
                    .get(&v)
                    .copied()
                    .unwrap_or("a lane mask from a carry")
            }),
            Atom::Uniform(v) => match self.get(v)? {
                Val::Bit(x) => Ok(x),
                Val::I32(x) => {
                    let z = self.s.m.i32(0);
                    Ok(self.s.m.cmp(at, pred::NE, x, z))
                }
                Val::Missing(w) => Err(w),
            },
            Atom::Phi(id) => {
                if let Some(&v) = self.mask_phis.get(&id) {
                    return Ok(v);
                }
                let &(b, i) = self
                    .phi_at
                    .get(&id)
                    .ok_or("a lane-mask join without a phi")?;
                let blk = self.block[b].ok_or("an unreachable join")?;
                let v = self.s.m.phi(blk, self.s.t.i1);
                self.mask_phis.insert(id, v);
                self.pending_masks.push((v, b, i));
                Ok(v)
            }
            // shortcut: "some lane of the quad is set" is taken as true: the
            // lanes it adds only feed derivatives, and exports keep their own
            // masks. Wrong if such a section had a side effect.
            Atom::Quad(_) => Ok(self.s.m.bool(true)),
            // With console lanes, a mask held as a number is the console's:
            // the lane tests its own bit.
            Atom::Opaque(v) if self.console_lanes => {
                let hi = match self.pair_high(v) {
                    Some(h) => Some(self.get(h)?),
                    None => None,
                };
                let lo = self.get(v)?;
                let word = |w: Val| match w {
                    Val::I32(x) => Ok(x),
                    _ => Err("an opaque lane mask"),
                };
                let lo = word(lo)?;
                let hi = hi.map(word).transpose()?;
                Ok(self.lane_bit(at, lo, hi))
            }
            Atom::Constant(k) if self.console_lanes => {
                let lo = self.s.m.i32(k as u32);
                let hi = self.s.m.i32((k >> 32) as u32);
                Ok(self.lane_bit(at, lo, Some(hi)))
            }
            Atom::Opaque(_) => Err("an opaque lane mask"),
            Atom::Constant(_) => Err("a constant lane mask"),
        }
    }

    /// A console wave64 program in host waves of 32: the first console thread of this host wave
    /// (0, 32, 64, ...). A GPU need not give a host wave consecutive thread indices (NVIDIA's
    /// 8 x 8 groups), so each wave takes the next 32 from an LDS counter instead: every thread
    /// zeroes it, the group meets, each wave's first lane adds 32 and the wave takes what it
    /// found. Branch-free, in the entry block, which every thread runs.
    fn wave_base(&mut self) -> Option<V> {
        let slot = self.halves.or(self.ticket)?;
        if let Some(v) = self.wave_base {
            return Some(v);
        }
        let (e, i32t) = (self.s.entry, self.s.t.i32);
        let w = self.s.wave_size.unwrap_or(32);
        let group: u32 = self.s.threads.map_or(w, |t| t.iter().product());
        let lds = self.s.lds();
        let k = self.s.m.i32(slot);
        let ptr = self.s.m.element(e, lds, k);
        let zero = self.s.m.i32(0);
        self.s.m.store(e, ptr, zero);
        if let (Some(first), StageIo::Cs(cs)) = (self.pairs, &self.x.native.io) {
            // the console waves' meeting counters too: thread n zeroes counter n (the last one
            // past them)
            let waves = cs.threads.iter().product::<u32>() / 64;
            let i32t = self.s.t.i32;
            let flat = self.s.op(e, "flattenedThreadIdInGroup.i32", Attr::ReadNone, i32t, 96, &[]);
            let last = self.s.m.i32(waves - 1);
            let past = self.s.m.cmp(e, pred::IUGT, flat, last);
            let n = self.s.m.select(e, past, last, flat);
            let first = self.s.m.i32(first);
            let at = self.s.m.bin(e, Bin::Add, first, n);
            let ptr = self.s.m.element(e, lds, at);
            self.s.m.store(e, ptr, zero);
            self.pair_zero(e);
        }
        self.group_sync(e);
        let one = self.s.m.i32(1);
        let (sum, unsigned) = (self.s.m.i8(0), self.s.m.i8(1));
        let count = self.s.op(e, "waveActiveOp.i32", Attr::NoUnwind, i32t, 119, &[one, sum, unsigned]);
        let rank = self.s.op(e, "wavePrefixOp.i32", Attr::NoUnwind, i32t, 121, &[one, sum, unsigned]);
        let kw = self.s.m.i32(w);
        let full = self.s.m.cmp(e, pred::EQ, count, kw);
        let first = self.s.m.cmp(e, pred::EQ, rank, zero);
        let sixteen = self.s.m.i32(16);
        let high = self.s.m.bin(e, Bin::Shl, count, sixteen);
        let take = self.s.m.select(e, full, kw, high);
        let add = self.s.m.select(e, first, take, zero);
        let ptr = self.s.m.element(e, lds, k);
        let old = self.s.m.atomic(e, Rmw::Add, ptr, add);
        let found = self.s.op(e, "waveReadLaneFirst.i32", Attr::NoUnwind, i32t, 118, &[old]);
        let low_mask = self.s.m.i32(0xffff);
        let low = self.s.m.bin(e, Bin::And, found, low_mask);
        let past = self.s.m.bin(e, Bin::LShr, found, sixteen);
        let blocks = self.s.m.i32(group / w * w);
        let tail = self.s.m.bin(e, Bin::Add, blocks, past);
        let base = self.s.m.select(e, full, low, tail);
        self.s.flags |= flags::WAVE_OPS;
        self.wave_base = Some(base);
        self.wave_rank = Some(rank);
        Some(base)
    }

    /// The console thread index of this thread in the group: `wave_base` plus the host lane
    /// (host waves of 32), else the wave's first thread index rounded down plus the lane.
    fn console_thread(&mut self) -> V {
        let (e, i32t) = (self.s.entry, self.s.t.i32);
        if let Some(base) = self.wave_base() {
            let rank = self.wave_rank.expect("made with the base");
            return self.s.m.bin(e, Bin::Add, base, rank);
        }
        let lane = self.s.op(e, "waveGetLaneIndex", Attr::ReadOnly, i32t, 111, &[]);
        let flat = self.s.op(e, "flattenedThreadIdInGroup.i32", Attr::ReadNone, i32t, 96, &[]);
        let first = self.s.op(e, "waveReadLaneFirst.i32", Attr::NoUnwind, i32t, 118, &[flat]);
        let wave = self.s.wave_size.unwrap_or(32);
        let mask = self.s.m.i32(!(wave - 1));
        let base = self.s.m.bin(e, Bin::And, first, mask);
        self.s.m.bin(e, Bin::Add, base, lane)
    }

    /// This thread's console lane (0..63): its relabelled thread index (`thread_id`), whose host
    /// wave holds a 32-aligned run of console lanes. Without `exchange` or `halves`: the host lane.
    fn console_lane(&mut self) -> V {
        if let Some(v) = self.clane {
            return v;
        }
        let (e, i32t) = (self.s.entry, self.s.t.i32);
        let cl = if self.exchange.is_none() && self.halves.is_none() {
            if self.s.mesh.is_some() {
                self.lane_index()
            } else {
                self.s.flags |= flags::WAVE_OPS;
                self.s.op(e, "waveGetLaneIndex", Attr::ReadOnly, i32t, 111, &[])
            }
        } else {
            let f = self.console_thread();
            let k63 = self.s.m.i32(63);
            self.s.flags |= flags::WAVE_OPS;
            self.s.m.bin(e, Bin::And, f, k63)
        };
        self.clane = Some(cl);
        cl
    }

    /// With console waves meeting on their own: the ballots of the lane masks `inst` reads as
    /// numbers, and "some lane" of the SCC it reads, exchanged before its own code is lowered.
    /// Their meetings start new blocks ([`Self::meet`]), and an instruction's code goes on in
    /// the block it began in; made here, its code finds them made. What fails here fails
    /// again, and is told, where the instruction reads it.
    fn exchange_first(&mut self, inst: &Inst) {
        let needs = NEEDS.with_borrow(|n| n.clone());
        let st = self.x.st;
        let is_mask = |v: Value| st.masks.contains_key(&v) || st.highs.contains_key(&v);
        let ops: Vec<Operand> = match &inst.fields {
            Fields::Sop { src, .. } => src.clone(),
            Fields::Valu(v) => v.src.clone(),
            _ => Vec::new(),
        };
        for op in ops {
            let Operand::Scalar { code, .. } = op else { continue };
            if code == NULL {
                continue;
            }
            for c in [code, code + 1] {
                if let Some(v) = inst.read(Reg::S(c)).filter(|&v| is_mask(v)) {
                    let lo = st.highs.get(&v).copied().unwrap_or(v);
                    if !self.ballots.contains_key(&lo) {
                        let _ = self.mask_dword(v);
                    }
                }
            }
        }
        if let Some(v) = inst.read(Reg::Scc)
            && st.scc_some.contains_key(&v)
            && matches!(self.vals.get(&v), None | Some(Val::Missing(_)))
            && let Ok(x) = self.scc_some(v)
        {
            self.vals.insert(v, Val::Bit(x));
        }
        NEEDS.with_borrow_mut(|n| *n = needs);
    }

    /// The two host waves of this thread's console wave meet: what either wrote to LDS
    /// before is seen by both after. A group barrier with an LDS fence; with
    /// [`with_pair_meetings`], the console wave's own meeting ([`Self::meet_pair`], in
    /// `pair.rs`: the first lane of each host wave counts it in on the console wave's LDS
    /// counter, two a meeting, and the wave reads the counter until it reaches the next even
    /// number, at most [`MEETING_POLLS`] times). (The first form counted each of the 64 lanes
    /// in with an atomic and polled with an atomic per lane: 11.9 ms a frame for
    /// `CS_DefragHeap_ComputeRelocations` alone, run 184458.) The code after it is in a new
    /// block ([`Self::cur`]). With console waves meeting on their own, what comes back says
    /// whether the other half was not met because it had left the program: what it wrote
    /// for this meeting is old ([`Self::zero_if_absent`]).
    fn meet(&mut self) -> Option<V> {
        // Any wave meeting ends an LDS read run: the next access orders again.
        self.lds_run = None;
        if self.pairs.is_none() {
            let c = self.cur;
            self.group_sync(c);
            return None;
        }
        self.meet_pair()
    }
    /// With `pairs`: the LDS dword of this console wave's meeting counter (made in the entry
    /// block).
    fn meeting_index(&mut self) -> V {
        if let Some(v) = self.meeting {
            return v;
        }
        let first = self.pairs.expect("console waves meeting on their own");
        let e = self.s.entry;
        let thread = self.console_thread();
        let six = self.s.m.i32(6);
        let wave = self.s.m.bin(e, Bin::LShr, thread, six);
        let base = self.s.m.i32(first);
        let v = self.s.m.bin(e, Bin::Add, base, wave);
        self.meeting = Some(v);
        v
    }

    /// With `pairs`: the first dword of this console wave's exchange buffer for the next
    /// meeting. Each console wave has two buffers of four dwords past the counters (the lower
    /// half's two, then the upper half's), taken in turn by the count of meetings: a half
    /// writes one only after the meeting that the other half's reads of it came before, so an
    /// exchange is one meeting. (Both halves meet as often; between two of its meetings a half
    /// finds the counter at twice its meetings, or one more.)
    fn exchange_dword(&mut self) -> V {
        let c = self.cur;
        let counter = self.meeting_index();
        let lds = self.s.lds();
        let ptr = self.s.m.element(c, lds, counter);
        let now = self.s.m.load(c, ptr);
        let i32t = self.s.t.i32;
        let now = self.s.op(c, "waveReadLaneFirst.i32", Attr::NoUnwind, i32t, 118, &[now]);
        self.s.flags |= flags::WAVE_OPS;
        let (one, two) = (self.s.m.i32(1), self.s.m.i32(2));
        let met = self.s.m.bin(c, Bin::LShr, now, one);
        let buffer = self.s.m.bin(c, Bin::And, met, one);
        let at = self.s.m.bin(c, Bin::Shl, buffer, two);
        let base = match self.pair_base {
            Some(v) => v,
            None => {
                let (e, waves) = (self.s.entry, self.pair_waves);
                let thread = self.console_thread();
                let (six, three) = (self.s.m.i32(6), self.s.m.i32(3));
                let wave = self.s.m.bin(e, Bin::LShr, thread, six);
                let eight = self.s.m.bin(e, Bin::Shl, wave, three);
                let first = self.s.m.i32(self.pairs.expect("pairs") + waves);
                let v = self.s.m.bin(e, Bin::Add, first, eight);
                self.pair_base = Some(v);
                v
            }
        };
        self.s.m.bin(c, Bin::Add, base, at)
    }

    /// With `pairs`: each host wave gives the values `mine` (each the same in all its lanes,
    /// two at most) for its half; all get (lower half's, upper half's) of each, after one
    /// meeting.
    fn exchange_pairs(&mut self, mine: &[V]) -> Vec<(V, V)> {
        debug_assert!(mine.len() <= 2);
        let at = self.exchange_dword();
        let c = self.cur;
        let cl = self.console_lane();
        let (five, one) = (self.s.m.i32(5), self.s.m.i32(1));
        let half = self.s.m.bin(c, Bin::LShr, cl, five);
        let half = self.s.m.bin(c, Bin::Shl, half, one);
        let own = self.s.m.bin(c, Bin::Add, at, half);
        let lds = self.s.lds();
        for (w, &x) in mine.iter().enumerate() {
            let k = self.s.m.i32(w as u32);
            let dword = self.s.m.bin(c, Bin::Add, own, k);
            let ptr = self.s.m.element(c, lds, dword);
            self.s.m.store(c, ptr, x);
        }
        let absent = self.meet();
        let c = self.cur;
        let two = self.s.m.i32(2);
        let (zero, one) = (self.s.m.i32(0), self.s.m.i32(1));
        (0..mine.len())
            .map(|w| {
                let k = self.s.m.i32(w as u32);
                let lo = self.s.m.bin(c, Bin::Add, at, k);
                let hi = self.s.m.bin(c, Bin::Add, lo, two);
                let (p0, p1) = (self.s.m.element(c, lds, lo), self.s.m.element(c, lds, hi));
                let (lo, hi) = (self.s.m.load(c, p0), self.s.m.load(c, p1));
                // (a half that left before the meeting gives 0, as lanes that left do)
                (self.zero_if_absent(absent, zero, lo), self.zero_if_absent(absent, one, hi))
            })
            .collect()
    }

    /// The LDS dwords a compute program initialises for accumulation ([`lds_init_hoists`]),
    /// stored with their starting values by every thread first thing, then a group barrier:
    /// every thread of the group is still here, before any other LDS access.
    fn hoist_lds_inits(&mut self) {
        let StageIo::Cs(cs) = self.x.native.io else {
            return;
        };
        if self.s.mesh.is_some() || !lds_init_hoist_on() {
            return;
        }
        let inits = lds_init_hoists(self.x.p, cs.lds_bytes() / 4);
        if inits.is_empty() {
            return;
        }
        let e = self.s.entry;
        let lds = self.s.lds();
        for (dword, value) in inits {
            let (at, k) = (self.s.m.i32(dword), self.s.m.i32(value));
            let ptr = self.s.m.element(e, lds, at);
            self.s.m.store(e, ptr, k);
        }
        self.group_sync(e);
    }

    /// A group barrier with an LDS fence in `block`.
    fn group_sync(&mut self, block: usize) {
        self.group_barriers += 1;
        let mode = self.s.m.i32(meeting_mode());
        let void = self.s.t.void;
        self.s.op(block, "barrier", Attr::NoDuplicate, void, 80, &[mode]);
    }

    /// Every thread of the group runs the IR block now being lowered.
    fn reached_by_group(&self) -> bool {
        self.group_all.get(self.cur_ir).copied().unwrap_or(false)
    }

    /// Both halves of each console wave run `block` (a wave-wide branch counts; the other
    /// console wave of the group need not).
    fn both_halves(&self, block: usize) -> bool {
        self.wave_all.get(block).copied().unwrap_or(false)
    }

    /// A group barrier when every thread arrives, otherwise a meet of this console wave's two
    /// halves. A meet in a block a half does not run is refused: the wait would not finish.
    fn order_waves(&mut self, block: usize, everyone: bool) -> usize {
        // A meet or a group barrier ends a run of reads: the next access orders again.
        self.lds_run = None;
        let done = if !self.half_meet || everyone {
            #[cfg(test)]
            self.group_sync_blocks.push(self.cur_ir);
            self.group_sync(block);
            block
        } else if !self.both_halves(self.cur_ir) {
            if self.meet_refuse.is_none() {
                need(self.cur_ir);
                self.meet_refuse = Some("a half-meet where not every lane runs");
            }
            block
        } else {
            self.half_meet_at(block)
        };
        if block == self.cur {
            self.cur = done;
        }
        self.sync_block = done;
        done
    }

    /// 人脸重定位的 128 线程组按每个 32-lane Wave 独立会合；这里生成该 Wave 的等待块。
    /// One visit of this console wave, in its own pair of LDS dwords, with its own wait block.
    /// The first lane of each half publishes the next count; the other half reads that dword
    /// until the count has reached this visit. A later visit of a loop does not reuse the count.
    fn half_meet_at(&mut self, block: usize) -> usize {
        if self.meets >= self.meet_cap {
            if self.meet_refuse.is_none() {
                self.meet_refuse = Some("more half-meets than the group memory holds");
            }
            return block;
        }
        let site = self.meets;
        self.meets += 1;
        #[cfg(test)]
        {
            self.half_meet_count += 1;
        }
        let thread = self.console_thread();
        let sixty3 = self.s.m.i32(63);
        let in_wave = self.s.m.bin(block, Bin::And, thread, sixty3);
        let five = self.s.m.i32(5);
        let half = self.s.m.bin(block, Bin::LShr, in_wave, five);
        let six = self.s.m.i32(6);
        let wave = self.s.m.bin(block, Bin::LShr, thread, six);
        let two = self.s.m.i32(2);
        let at_site = self.s.m.i32(self.meet_base + site * 2 * self.meet_waves);
        let wave_off = self.s.m.bin(block, Bin::Mul, wave, two);
        let at_wave = self.s.m.bin(block, Bin::Add, at_site, wave_off);
        let index = self.s.m.bin(block, Bin::Add, at_wave, half);
        let one = self.s.m.i32(1);
        let flipped = self.s.m.bin(block, Bin::Xor, half, one);
        let other = self.s.m.bin(block, Bin::Add, at_wave, flipped);
        let thirty1 = self.s.m.i32(31);
        let lane_in_half = self.s.m.bin(block, Bin::And, in_wave, thirty1);
        let zero = self.s.m.i32(0);
        let first = self.s.m.cmp(block, pred::EQ, lane_in_half, zero);
        // Release fence (GroupMemoryBarrier, mode 8, NO thread sync): ensure every
        // LDS payload store preceding this half-meet is visible to the partner warp
        // before publishing the arrival count.
        let fence = self.s.m.i32(8);
        let void = self.s.t.void;
        self.s.op(block, "barrier", Attr::NoDuplicate, void, 80, &[fence]);
        // Publish on this half's dword, then wait on the other half's. One lane of the
        // half does each: the other lanes take that lane's value. A plain load waits,
        // so the publisher is the only writer of its dword.
        let (yes, no, join) = (self.s.m.new_block(), self.s.m.new_block(), self.s.m.new_block());
        self.s.m.terminate(block, Term::CondBr(first, yes, no));
        let lds = self.s.lds();
        let mine = self.s.m.element(yes, lds, index);
        let old_yes = self.s.m.atomic(yes, Rmw::Add, mine, one);
        self.s.m.terminate(yes, Term::Br(join));
        self.s.m.terminate(no, Term::Br(join));
        let i32t = self.s.t.i32;
        let old = self.s.m.phi(join, i32t);
        self.s.m.set_phi(old, vec![(old_yes, yes), (zero, no)]);
        let shared = self.s.op(join, "waveReadLaneFirst.i32", Attr::NoUnwind, i32t, 118, &[old]);
        self.s.flags |= flags::WAVE_OPS;
        let generation = self.s.m.bin(join, Bin::Add, shared, one);
        let (wait, done) = (self.s.m.new_block(), self.s.m.new_block());
        self.s.m.terminate(join, Term::Br(wait));
        let tally = self.meet_uav.is_some();
        let polls = tally.then(|| self.s.m.phi(wait, i32t));
        let (lyes, lno, ljoin) = (self.s.m.new_block(), self.s.m.new_block(), self.s.m.new_block());
        self.s.m.terminate(wait, Term::CondBr(first, lyes, lno));
        let theirs = self.s.m.element(lyes, lds, other);
        let seen_yes = self.s.m.load_volatile(lyes, theirs);
        self.s.m.terminate(lyes, Term::Br(ljoin));
        self.s.m.terminate(lno, Term::Br(ljoin));
        let seen_lane = self.s.m.phi(ljoin, i32t);
        self.s.m.set_phi(seen_lane, vec![(seen_yes, lyes), (zero, lno)]);
        let seen = self.s.op(ljoin, "waveReadLaneFirst.i32", Attr::NoUnwind, i32t, 118, &[seen_lane]);
        let ready = self.s.m.cmp(ljoin, pred::IUGE, seen, generation);
        let polled = polls.map(|p| self.s.m.bin(ljoin, Bin::Add, p, one));
        self.s.m.terminate(ljoin, Term::CondBr(ready, done, wait));
        if let (Some(polls), Some(polled)) = (polls, polled) {
            let start = self.s.m.i32(0);
            self.s.m.set_phi(polls, vec![(start, join), (polled, ljoin)]);
        }
        self.cur = done;
        // Acquire fence (GroupMemoryBarrier, mode 8, NO thread sync): prevent subsequent
        // LDS payload reads from being hoisted before the partner warp's arrival.
        self.s.op(done, "barrier", Attr::NoDuplicate, void, 80, &[fence]);
        if let Some(polled) = polled {
            let who = self.tally_lane(done);
            let guarded = self.begin_guarded(Some(who));
            let here = self.cur;
            self.lds_tally(here, 0, one);
            self.lds_tally(here, 1, polled);
            self.end_guarded(guarded, &[]);
        }
        let after = self.cur;
        // The rest of this instruction was aimed at the block the meet closed.
        self.s.m.continues(block, after);
        after
    }

    /// Thread 0 of the group: wave 0, half 0, its first lane.
    fn tally_lane(&mut self, block: usize) -> V {
        let thread = self.console_thread();
        let zero = self.s.m.i32(0);
        self.s.m.cmp(block, pred::EQ, thread, zero)
    }

    /// Thread 0 adds `value` into tally dword `slot` (0 meetings, 1 polls, 2 wait atomics).
    fn lds_tally(&mut self, block: usize, slot: u32, value: V) {
        let lds = self.s.lds();
        let idx = self.s.m.i32(self.meet_tally + slot);
        let ptr = self.s.m.element(block, lds, idx);
        let _ = self.s.m.atomic(block, Rmw::Add, ptr, value);
    }

    /// Adds this group's tally into the counter UAV and clears it, so a second
    /// return from the same group adds nothing.
    fn flush_meet_totals(&mut self) {
        let Some(h) = self.meet_uav else {
            return;
        };
        let who = self.tally_lane(self.cur);
        let guarded = self.begin_guarded(Some(who));
        let block = self.cur;
        let lds = self.s.lds();
        let i32t = self.s.t.i32;
        let iu = self.s.m.undef(i32t);
        let add = self.s.m.i32(0);
        let zero = self.s.m.i32(0);
        for slot in 0..3u32 {
            let idx = self.s.m.i32(self.meet_tally + slot);
            let ptr = self.s.m.element(block, lds, idx);
            let value = self.s.m.load(block, ptr);
            let at = self.s.m.i32(slot * 4);
            self.s.op(
                block,
                "atomicBinOp.i32",
                Attr::NoUnwind,
                i32t,
                78,
                &[h, add, at, iu, iu, value],
            );
            self.s.m.store(block, ptr, zero);
        }
        self.end_guarded(guarded, &[]);
    }

    /// Zeroes the meet table in parallel across all threads of the group, then one
    /// group barrier, before any meet.
    fn zero_meet_slots(&mut self) {
        if self.meet_cap == 0 {
            return;
        }
        let n = self.meet_cap * 2 * self.meet_waves.max(1) + 3;
        let group = self.s.threads.map(|t| t.into_iter().product::<u32>()).unwrap_or(1).max(1);
        let entry = self.s.entry;
        let i32t = self.s.t.i32;
        let flat = self.s.op(entry, "flattenedThreadIdInGroup.i32", Attr::ReadNone, i32t, 96, &[]);
        let last = self.s.m.i32(n);
        let enter = self.s.m.cmp(entry, pred::IULT, flat, last);
        let (head, done) = (self.s.m.new_block(), self.s.m.new_block());
        self.s.m.terminate(entry, Term::CondBr(enter, head, done));
        let i = self.s.m.phi(head, i32t);
        let base = self.s.m.i32(self.meet_base);
        let idx = self.s.m.bin(head, Bin::Add, base, i);
        let lds = self.s.lds();
        let ptr = self.s.m.element(head, lds, idx);
        let zero = self.s.m.i32(0);
        self.s.m.store(head, ptr, zero);
        let stride = self.s.m.i32(group);
        let next = self.s.m.bin(head, Bin::Add, i, stride);
        let more = self.s.m.cmp(head, pred::IULT, next, last);
        self.s.m.terminate(head, Term::CondBr(more, head, done));
        self.s.m.set_phi(i, vec![(flat, entry), (next, head)]);
        self.group_sync(done);
        self.s.entry = done;
    }

    /// `exchange`: each host wave gives `mine` (the same in all its lanes) for its half; both get
    /// (lower half's, upper half's). A group with no upper half gets 0 for it. The halves
    /// meet ([`Self::meet`]): the results are in [`Self::cur`], which may be a new block;
    /// with console waves meeting on their own, only where the code is being lowered
    /// (`at` is [`Self::cur`]).
    fn exchange_halves(&mut self, at: usize, mine: V) -> Result<(V, V), Why> {
        self.sync_block = at;
        let Some((slot, small, _)) = self.exchange.as_ref().map(|(a, b, _)| (*a, *b, ())) else {
            let z = self.s.m.i32(0);
            return Ok((mine, z));
        };
        if small {
            let z = self.s.m.i32(0);
            return Ok((mine, z));
        }
        if self.local {
            // each host wave on its own: its half holds `mine`, the other nothing
            let cl = self.console_lane();
            let (k32, z) = (self.s.m.i32(32), self.s.m.i32(0));
            let upper = self.s.m.cmp(at, pred::IUGE, cl, k32);
            let lo = self.s.m.select(at, upper, z, mine);
            let hi = self.s.m.select(at, upper, mine, z);
            return Ok((lo, hi));
        }
        if self.pairs.is_some() {
            if at == self.cur {
                return Ok(self.exchange_pairs(&[mine])[0]);
            }
            // The meeting would split a block lowered already. Where that block is one every
            // thread of the group runs once ([`Self::group_blocks`]: e.g. a ballot in the block
            // before a skip that only the first lane takes, read there by `s_bcnt1`), every
            // console wave is there: the group barriers of the exchange below wait for no one
            // who does not come, and each console wave has its own pair of dwords.
            let ir = (0..self.tail.len()).find(|&b| self.tail[b] == Some(at));
            let whole_group = ir.is_some_and(|b| self.group_blocks.as_ref().is_some_and(|g| g.get(b).copied().unwrap_or(false)));
            if !whole_group {
                return Err("a lane mask exchanged after its block, in a group of several console waves");
            }
        }
        let everyone = if at == self.cur {
            self.reached_by_group()
        } else if self.half_meet {
            // `at` is an earlier, already-terminated block (e.g. `scc_some` at
            // `self.tail[b]`): splitting it with `half_meet_at` would overwrite
            // its terminator and orphan downstream blocks. Allow only if every
            // thread of the group reaches `at`'s IR block, where `group_sync`
            // inserts a barrier in place without splitting the block.
            let ir = (0..self.tail.len()).find(|&b| self.tail[b] == Some(at));
            let whole_group = at == self.s.entry
                || ir.is_some_and(|b| self.group_all.get(b).copied().unwrap_or(false));
            if !whole_group {
                return Err("a lane mask exchanged after its block, in a group of several console waves");
            }
            true
        } else {
            self.reached_by_group()
        };
        // the pair of dwords of this thread's console wave: its half's, then both
        let (lds, pair, unique) = self.exchange_storage(at, slot, 2);
        let cl = self.console_lane();
        let five = self.s.m.i32(5);
        let half = self.s.m.bin(at, Bin::LShr, cl, five);
        let index = self.s.m.bin(at, Bin::Add, pair, half);
        let ptr = self.s.m.element(at, lds, index);
        self.s.m.store(at, ptr, mine);
        let store_blk = self.s.m.resolved_block(at);
        let store_inst = self.s.m.last_inst(at);
        let at_after = self.order_waves(at, everyone);
        let read_blk = self.s.m.resolved_block(at_after);
        let read_bar = self.s.m.last_inst(at_after);
        let one = self.s.m.i32(1);
        let k1 = self.s.m.bin(at_after, Bin::Add, pair, one);
        let p0 = self.s.m.element(at_after, lds, pair);
        let p1 = self.s.m.element(at_after, lds, k1);
        let lo = self.s.m.load(at_after, p0);
        let hi = self.s.m.load(at_after, p1);
        // the slots are written again only after every thread read them
        let at_trail = self.order_waves(at_after, everyone);
        let trail_blk = self.s.m.resolved_block(at_trail);
        let trail_bar = self.s.m.last_inst(at_trail);
        if unique
            && store_blk == read_blk
            && read_blk == trail_blk
            && let (Some(st), Some(rb), Some(tb)) = (store_inst, read_bar, trail_bar)
        {
            self.trailing_exchange_barriers
                .push((store_blk, st, trail_blk, tb));
            if let (V::Inst(lo_id), V::Inst(hi_id)) = (lo, hi) {
                self.exchange_sites.push(super::bitcode::ExchangeSite {
                    block: store_blk,
                    stores: vec![st],
                    read_barrier: rb,
                    loads: vec![lo_id, hi_id],
                    trail_barrier: tb,
                });
            }
        }
        Ok((lo, hi))
    }

    /// Exchanges two per-half values `(mine0, mine1)` in a single barrier round-trip
    /// using a dedicated 4-dword-per-wave private LDS slot (halving barriers for
    /// guarded `v_readfirstlane_b32`). Falls back to two `exchange_halves` calls if
    /// private LDS is exhausted or `pairs`/`local` mode is active.
    fn exchange_halves_pair(&mut self, at: usize, mine0: V, mine1: V) -> Result<((V, V), (V, V)), Why> {
        if self.pairs.is_some() || self.local {
            let a = self.exchange_halves(at, mine0)?;
            let c = self.cur;
            let b = self.exchange_halves(c, mine1)?;
            return Ok((a, b));
        }
        let Some((slot, small, _)) = self.exchange.as_ref().map(|(a, b, _)| (*a, *b, ())) else {
            let z = self.s.m.i32(0);
            return Ok(((mine0, z), (mine1, z)));
        };
        if small {
            let z = self.s.m.i32(0);
            return Ok(((mine0, z), (mine1, z)));
        }
        let (lds, base4, unique) = self.exchange_storage(at, slot, 4);
        if !unique {
            let a = self.exchange_halves(at, mine0)?;
            let c = self.cur;
            let b = self.exchange_halves(c, mine1)?;
            return Ok((a, b));
        }
        self.sync_block = at;
        let cl = self.console_lane();
        let five = self.s.m.i32(5);
        let one = self.s.m.i32(1);
        let two = self.s.m.i32(2);
        let three = self.s.m.i32(3);
        let half = self.s.m.bin(at, Bin::LShr, cl, five);
        let half2 = self.s.m.bin(at, Bin::Shl, half, one);
        let off0 = self.s.m.bin(at, Bin::Add, base4, half2);
        let off1 = self.s.m.bin(at, Bin::Add, off0, one);
        let ps0 = self.s.m.element(at, lds, off0);
        let ps1 = self.s.m.element(at, lds, off1);
        self.s.m.store(at, ps0, mine0);
        let st0 = self.s.m.last_inst(at);
        self.s.m.store(at, ps1, mine1);
        let st1 = self.s.m.last_inst(at);
        let store_blk = self.s.m.resolved_block(at);
        let at_after = self.order_waves(at, self.reached_by_group());
        let read_blk = self.s.m.resolved_block(at_after);
        let read_bar = self.s.m.last_inst(at_after);
        let k1 = self.s.m.bin(at_after, Bin::Add, base4, one);
        let k2 = self.s.m.bin(at_after, Bin::Add, base4, two);
        let k3 = self.s.m.bin(at_after, Bin::Add, base4, three);
        let p0 = self.s.m.element(at_after, lds, base4);
        let p1 = self.s.m.element(at_after, lds, k1);
        let p2 = self.s.m.element(at_after, lds, k2);
        let p3 = self.s.m.element(at_after, lds, k3);
        let lo0 = self.s.m.load(at_after, p0);
        let lo1 = self.s.m.load(at_after, p1);
        let hi0 = self.s.m.load(at_after, p2);
        let hi1 = self.s.m.load(at_after, p3);
        let at_trail = self.order_waves(at_after, self.reached_by_group());
        let trail_blk = self.s.m.resolved_block(at_trail);
        let trail_bar = self.s.m.last_inst(at_trail);
        if store_blk == read_blk
            && read_blk == trail_blk
            && let (Some(s0), Some(s1), Some(rb), Some(tb)) = (st0, st1, read_bar, trail_bar)
        {
            self.trailing_exchange_barriers
                .push((store_blk, s0, trail_blk, tb));
            if let (V::Inst(l0), V::Inst(l1), V::Inst(h0), V::Inst(h1)) = (lo0, lo1, hi0, hi1) {
                self.exchange_sites.push(super::bitcode::ExchangeSite {
                    block: store_blk,
                    stores: vec![s0, s1],
                    read_barrier: rb,
                    loads: vec![l0, l1, h0, h1],
                    trail_barrier: tb,
                });
            }
        }
        Ok(((lo0, hi0), (lo1, hi1)))
    }

    /// Keep lane reads and reductions at distinct static sites from overwriting one another.
    /// A lane broadcast needs one word per console wave, a pair of partial results needs two,
    /// and a paired `(has, mine)` broadcast needs four.
    /// Returns `(lds_global, index, unique_private_slot)`.
    fn exchange_storage(&mut self, at: usize, slot: u32, words_per_wave: u32) -> (V, V, bool) {
        let pair = self.exchange_pair(slot);
        let threads = self.s.threads.expect("compute exchange").iter().product::<u32>();
        let words = words_per_wave * threads.div_ceil(64);
        if self.s.lds_dwords + self.private_exchange_dwords + words > HOST_LDS_DWORDS {
            return (self.s.lds(), pair, false);
        }
        let ty = self.s.m.array(words, self.s.t.i32);
        let lds = self.s.m.global(&format!("wave_exchange_{}", self.private_exchange_dwords), ty, 3);
        self.private_exchange_dwords += words;
        let base = self.s.m.i32(slot);
        let mut index = self.s.m.bin(at, Bin::Sub, pair, base);
        if words_per_wave == 1 {
            let one = self.s.m.i32(1);
            index = self.s.m.bin(at, Bin::LShr, index, one);
        } else if words_per_wave == 4 {
            let one = self.s.m.i32(1);
            index = self.s.m.bin(at, Bin::Shl, index, one);
        }
        (lds, index, true)
    }

    /// The first of the two exchange dwords of this thread's console wave (made in the entry
    /// block): a group of several console waves has a pair for each.
    fn exchange_pair(&mut self, slot: u32) -> V {
        if let Some(v) = self.pair {
            return v;
        }
        let e = self.s.entry;
        let thread = self.console_thread();
        let six = self.s.m.i32(6);
        let wave = self.s.m.bin(e, Bin::LShr, thread, six);
        let one = self.s.m.i32(1);
        let twice = self.s.m.bin(e, Bin::Shl, wave, one);
        let base = self.s.m.i32(slot);
        let v = self.s.m.bin(e, Bin::Add, base, twice);
        self.pair = Some(v);
        v
    }

    /// The console's decision of the branch closing IR block `b`, which the wave takes
    /// together ([`Structured::wide`]): `when` is the lane's own bit, and the branch is taken
    /// when some lane's `when` holds (`execnz`, `vccnz`, SCC of a mask operation set) or
    /// when every lane's does (`execz`, `vccz`, that SCC clear), [`Structured::wave_any`].
    /// Each host wave asks its lanes and the halves exchange the answers, so both go the
    /// same way and can meet again inside the branch.
    /// SCC of a mask operation as data ([`Structured::scc_some`]): whether some lane of the
    /// console wave has its bit of the result, asked where the operation stands. The lanes
    /// that are elsewhere have no bit (the result is ANDed with EXEC or is EXEC), so with
    /// the console's waves the host wave's answer is the console's; two host waves of 32
    /// exchange theirs, which needs every lane there.
    fn scc_some(&mut self, scc: Value) -> Result<V, Why> {
        let &m = self.x.st.scc_some.get(&scc).ok_or(LANE_MASK)?;
        // (not for a console wave cut into host waves that do not exchange)
        if !self.console_lanes || self.local || self.exchange.is_none() && self.halves.is_some() {
            return Err(LANE_MASK);
        }
        let made = self.def_block.get(&scc).copied();
        let at = match made {
            None => self.s.entry,
            Some(b) if b == self.cur_ir => self.cur,
            Some(b) => self.tail[b].ok_or("a lane mask written after its use")?,
        };
        let mut bit = self.boolean(m, at)?;
        if let Some(active) = self.partial_active {
            bit = self.s.m.bin(at, Bin::And, bit, active);
        }
        let (i1t, i32t) = (self.s.t.i1, self.s.t.i32);
        let some = self.s.op(at, "waveAnyTrue", Attr::NoUnwind, i1t, 113, &[bit]);
        self.s.flags |= flags::WAVE_OPS;
        if !self.exchange.as_ref().is_some_and(|e| !e.1) {
            return Ok(some);
        }
        if !made.is_none_or(|b| self.all_lanes(b)) {
            need(made.unwrap_or(0));
            return Err(DIVERGENT_MASK_EXCHANGE);
        }
        let some = self.s.m.cast(at, Cast::ZExt, some, i32t);
        let (lo, hi) = self.exchange_halves(at, some)?;
        // (the halves met: on in a new block)
        let at = self.sync_block;
        let both = self.s.m.bin(at, Bin::Or, lo, hi);
        let z = self.s.m.i32(0);
        Ok(self.s.m.cmp(at, pred::NE, both, z))
    }

    fn wave_wide(&mut self, b: usize, when: Bool) -> Result<V, Why> {
        const WHY: Why = "a wave-wide branch where not every lane runs";
        let any = self.x.st.wave_any.get(b).copied().flatten().ok_or("a wave-wide branch on a scalar condition")?;
        if self.x.st.host_wide.contains(&b) {
            let c = self.cur;
            let mine = self.boolean(when, c)?;
            self.s.flags |= flags::WAVE_OPS;
            if self.s.pixel {
                // In SM 6.6 pixel shaders (without SM 6.7 WaveOpsIncludeHelperLanes),
                // waveAllTrue / waveAnyTrue exclude helper lanes and return undefined
                // values on them. Reduce across the 2x2 quad with QuadReadAcrossX +
                // QuadReadAcrossY (`dx.op.quadOp.i32`), which includes helper lanes by
                // spec and produces a bit-identical quad-uniform branch condition on
                // all 4 lanes.
                let i32t = self.s.t.i32;
                let mine_i32 = self.s.m.cast(c, Cast::ZExt, mine, i32t);
                let op = if any { Bin::Or } else { Bin::And };
                let across_x = self.s.m.i8(0);
                let rx = self.s.op(c, "quadOp.i32", Attr::NoUnwind, i32t, 123, &[mine_i32, across_x]);
                let qx = self.s.m.bin(c, op, mine_i32, rx);
                let across_y = self.s.m.i8(1);
                let ry = self.s.op(c, "quadOp.i32", Attr::NoUnwind, i32t, 123, &[qx, across_y]);
                let qxy = self.s.m.bin(c, op, qx, ry);
                let zero = self.s.m.i32(0);
                return Ok(self.s.m.cmp(c, pred::NE, qxy, zero));
            }
            // A loop's branch each host wave takes for itself: the host wave's own answer.
            // Its lanes then leave the loop together and are one wave behind it. A host wave
            // whose lanes are all done goes on while the other half of its console wave
            // still loops: the console would run the loop's code with those lanes off, which
            // changes nothing of theirs.
            let i1t = self.s.t.i1;
            let (name, code) = if any { ("waveAnyTrue", 113) } else { ("waveAllTrue", 114) };
            return Ok(self.s.op(c, name, Attr::NoUnwind, i1t, code, &[mine]));
        }
        if self.exchange.is_none() && self.halves.is_none() && self.console_lanes && self.mask_data == MaskData::Console {
            // The host's waves are the console's: the wave's own answer. The lanes that are
            // elsewhere have no bit set, as on the console, so "some lane" needs no one but
            // the lanes here, and "every lane's bit is clear" is true of the others anyway.
            let c = self.cur;
            let mut mine = self.boolean(when, c)?;
            if let Some(active) = self.partial_active {
                mine = if any {
                    self.s.m.bin(c, Bin::And, mine, active)
                } else {
                    let t = self.s.m.bool(true);
                    let off = self.s.m.bin(c, Bin::Xor, active, t);
                    self.s.m.bin(c, Bin::Or, mine, off)
                };
            }
            let i1t = self.s.t.i1;
            self.s.flags |= flags::WAVE_OPS;
            let (name, code) = if any { ("waveAnyTrue", 113) } else { ("waveAllTrue", 114) };
            return Ok(self.s.op(c, name, Attr::NoUnwind, i1t, code, &[mine]));
        }
        if self.local || !self.exchange.as_ref().is_some_and(|e| !e.1) {
            return Err(WHY);
        }
        if !self.all_lanes(b) {
            need(b);
            return Err(WHY);
        }
        let c = self.cur;
        let mine = self.boolean(when, c)?;
        // what the halves exchange is "some lane speaks against" either way (for `any`:
        // some lane's `when` holds; else: some lane's does not), so a half with no lane says
        // nothing
        let mut set = if any {
            mine
        } else {
            let t = self.s.m.bool(true);
            self.s.m.bin(c, Bin::Xor, mine, t)
        };
        if let Some(active) = self.partial_active {
            set = self.s.m.bin(c, Bin::And, set, active);
        }
        let (i1t, i32t) = (self.s.t.i1, self.s.t.i32);
        let some = self.s.op(c, "waveAnyTrue", Attr::NoUnwind, i1t, 113, &[set]);
        self.s.flags |= flags::WAVE_OPS;
        let some = self.s.m.cast(c, Cast::ZExt, some, i32t);
        let (lo, hi) = self.exchange_halves(c, some)?;
        let c = self.cur;
        let both = self.s.m.bin(c, Bin::Or, lo, hi);
        let z = self.s.m.i32(0);
        Ok(self.s.m.cmp(c, if any { pred::NE } else { pred::EQ }, both, z))
    }

    /// Whether every lane runs IR block `b` (always true without `exchange`).
    fn all_lanes(&self, b: usize) -> bool {
        self.exchange.as_ref().is_none_or(|(_, _, all)| all.get(b).copied().unwrap_or(false))
    }

    /// This lane's bit of the mask `lo`, `hi` (wave64).
    fn lane_bit(&mut self, at: usize, lo: V, hi: Option<V>) -> V {
        self.s.flags |= flags::WAVE_OPS;
        let lane = if self.exchange.is_some() || self.halves.is_some() {
            self.console_lane()
        } else {
            self.s.op(at, "waveGetLaneIndex", Attr::ReadOnly, self.s.t.i32, 111, &[])
        };
        let (k31, k32, one, z) = (
            self.s.m.i32(31),
            self.s.m.i32(32),
            self.s.m.i32(1),
            self.s.m.i32(0),
        );
        let word = match hi {
            Some(hi) => {
                let low = self.s.m.cmp(at, pred::IULT, lane, k32);
                self.s.m.select(at, low, lo, hi)
            }
            None => lo,
        };
        let sh = self.s.m.bin(at, Bin::And, lane, k31);
        let t = self.s.m.bin(at, Bin::LShr, word, sh);
        let t = self.s.m.bin(at, Bin::And, t, one);
        self.s.m.cmp(at, pred::NE, t, z)
    }

    /// The value of the high dword of the wave64 register pair whose low
    /// dword holds `lo` (none in wave32).
    fn pair_high(&self, lo: Value) -> Option<Value> {
        if !self.x.native.wave64 {
            return None;
        }
        let p = self.x.p;
        let pick = |reg: Reg| match reg {
            Reg::S(c) => Some(Reg::S(c + 1)),
            _ => None,
        };
        if let Some(&(reg, _)) = p.inputs.iter().find(|i| i.1 == lo) {
            let h = pick(reg)?;
            return p.inputs.iter().find(|i| i.0 == h).map(|i| i.1);
        }
        if let Some(&(b, i)) = self.phi_at.get(&lo) {
            let h = pick(p.blocks[b].phis[i].reg)?;
            return p.blocks[b]
                .phis
                .iter()
                .find(|q| q.reg == h)
                .map(|q| q.value);
        }
        let b = *self.def_block.get(&lo)?;
        let inst = p.blocks[b]
            .insts
            .iter()
            .find(|i| i.writes.iter().any(|w| w.1 == lo))?;
        let &(reg, _) = inst.writes.iter().find(|w| w.1 == lo)?;
        inst.write(pick(reg)?)
    }

    fn guard(&mut self, b: usize, i: usize) -> Result<Option<V>, Why> {
        match self.x.st.guards[b][i] {
            None => Ok(None),
            Some(g) => Ok(Some(self.boolean(g, self.cur)?)),
        }
    }

    /// Guard for instructions with an observable effect (memory, LDS access,
    /// BVH intersection, image or buffer ops): combines [`Self::guard`] with
    /// [`Self::partial_active`] so threads past a `DispatchX` count leave no
    /// effect while staying alive for barriers and two-wave exchanges.
    pub(super) fn effect_guard(&mut self, b: usize, i: usize) -> Result<Option<V>, Why> {
        let g = self.guard(b, i)?;
        Ok(match (g, self.partial_active) {
            (Some(g), Some(a)) => Some(self.s.m.bin(self.cur, Bin::And, g, a)),
            (g, a) => g.or(a),
        })
    }

    // ---- results ----

    fn set(&mut self, v: Option<Value>, val: Val) {
        if let Some(v) = v {
            self.vals.insert(v, val);
        }
    }

    /// Writes VGPR `reg` (or the SGPR of a lane read), under `guard`.
    fn write(&mut self, inst: &Inst, reg: Reg, x: V, guard: Option<V>) {
        let x = match (Self::sdwa_dst(inst), reg) {
            (Some((sel, unused)), Reg::V(_)) => self.place_bits(inst, reg, x, sel, unused),
            _ => x,
        };
        self.write_placed(inst, reg, x, guard);
    }

    /// [`Self::write`] of a dword already placed (SDWA applied).
    fn write_placed(&mut self, inst: &Inst, reg: Reg, x: V, guard: Option<V>) {
        let Some(new) = inst.write(reg) else { return };
        let x = match (guard, reg) {
            (Some(g), Reg::V(_)) => {
                let old = match inst.read(reg).map(|o| self.i32_of(o)) {
                    Some(Ok(o)) => o,
                    // The validator refuses reads of undef.
                    _ => self.s.m.i32(0),
                };
                let v = self.s.m.select(self.cur, g, x, old);
                self.s.m.tag(v, Tag::Guard);
                v
            }
            _ => x,
        };
        self.vals.insert(new, Val::I32(x));
    }

    /// The SDWA destination selection: a byte or word, and what the other
    /// bits get (0 zeros, 1 the sign above the field, 2 the old bits).
    fn sdwa_dst(inst: &Inst) -> Option<(u8, u8)> {
        let Fields::Valu(v) = &inst.fields else {
            return None;
        };
        let s = v.sdwa?;
        (s.dst_sel < 6).then_some((s.dst_sel, s.dst_unused))
    }

    /// The low byte or word of `x` placed at `sel` in VGPR `reg`.
    fn place_bits(&mut self, inst: &Inst, reg: Reg, x: V, sel: u8, unused: u8) -> V {
        let c = self.cur;
        let (width, at) = if sel < 4 {
            (8u32, 8 * u32::from(sel))
        } else {
            (16, 16 * u32::from(sel - 4))
        };
        let left = self.s.m.i32(32 - width);
        let t = self.s.m.bin(c, Bin::Shl, x, left);
        let right = self.s.m.i32(32 - width - at);
        if unused == 1 {
            // Bits below the field shift in as zeros.
            return self.s.m.bin(c, Bin::AShr, t, right);
        }
        let field = self.s.m.bin(c, Bin::LShr, t, right);
        if unused != 2 {
            return field;
        }
        let old = match inst.read(reg).map(|o| self.i32_of(o)) {
            Some(Ok(o)) => o,
            _ => self.s.m.i32(0),
        };
        let keep = self.s.m.i32(!((((1u64 << width) - 1) as u32) << at));
        let old = self.s.m.bin(c, Bin::And, old, keep);
        self.s.m.bin(c, Bin::Or, old, field)
    }

    fn write_f(&mut self, inst: &Inst, f: V, guard: Option<V>) -> Result<(), Why> {
        let Fields::Valu(v) = &inst.fields else {
            unreachable!()
        };
        let mut f = f;
        match v.omod {
            0 => {}
            k => {
                let factor = [1.0f32, 2.0, 4.0, 0.5][usize::from(k)];
                let c = self.s.m.f32(factor.to_bits());
                f = self.s.m.bin(self.cur, Bin::Mul, f, c);
            }
        }
        if v.clamp {
            f = self.unary(7, f);
        }
        let Some(Operand::Vector { reg, .. }) = v.dst else {
            return Err("a float result outside a VGPR");
        };
        let x = self.as_int(f);
        self.write(inst, Reg::V(reg), x, guard);
        if guard.is_none()
            && Self::sdwa_dst(inst).is_none()
            && let Some(new) = inst.write(Reg::V(reg))
        {
            self.floats.insert(new, f);
        }
        Ok(())
    }

    fn write_i(&mut self, inst: &Inst, x: V, guard: Option<V>) -> Result<(), Why> {
        let Fields::Valu(v) = &inst.fields else {
            unreachable!()
        };
        if v.clamp || v.omod != 0 {
            return Err("integer output modifiers");
        }
        match v.dst {
            Some(Operand::Vector { reg, .. }) => self.write(inst, Reg::V(reg), x, guard),
            Some(Operand::Scalar { code, .. }) => self.write(inst, Reg::S(code), x, None),
            _ => return Err("a result without a register"),
        }
        Ok(())
    }

    /// Starts code only the lanes where `guard` holds run (a store under a
    /// lane guard): returns where it started and the join block.
    fn begin_guarded(&mut self, guard: Option<V>) -> Option<(usize, usize)> {
        let g = guard?;
        let (then, join) = (self.s.m.new_block(), self.s.m.new_block());
        self.s.m.terminate(self.cur, Term::CondBr(g, then, join));
        let head = self.cur;
        self.cur = then;
        Some((head, join))
    }

    /// Ends guarded code; each (value inside, value outside) becomes a phi.
    fn end_guarded(&mut self, at: Option<(usize, usize)>, values: &[(V, V)]) -> Vec<V> {
        let Some((head, join)) = at else {
            return values.iter().map(|v| v.0).collect();
        };
        let then = self.cur;
        self.s.m.terminate(then, Term::Br(join));
        self.cur = join;
        if head == self.spine_block {
            self.spine_block = join;
        }
        values
            .iter()
            .map(|&(inside, outside)| {
                let ty = self.s.m.type_of(inside);
                let phi = self.s.m.phi(join, ty);
                self.s.m.set_phi(phi, vec![(inside, then), (outside, head)]);
                phi
            })
            .collect()
    }

    /// Starts a mutually-exclusive `if (cond_a) { ... } else if (cond_b) { ... } else { default }`
    /// chain: lanes taking `cond_a` jump straight to `join`, skipping the second branch and phi.
    fn begin_guarded_either(&mut self, cond_a: V, cond_b: V) -> (usize, usize, usize, usize, V) {
        let head = self.cur;
        let arm_a = self.s.m.new_block();
        let check_b = self.s.m.new_block();
        let arm_b = self.s.m.new_block();
        let join = self.s.m.new_block();
        self.s.m.note_guarded_either(check_b);
        self.s.m.terminate(head, Term::CondBr(cond_a, arm_a, check_b));
        self.cur = arm_a;
        (head, check_b, arm_b, join, cond_b)
    }

    /// Finishes the first arm of [`Self::begin_guarded_either`] and enters the second arm.
    fn else_guarded_either(
        &mut self,
        state: (usize, usize, usize, usize, V),
    ) -> (usize, usize, usize, usize) {
        let (head, check_b, arm_b, join, cond_b) = state;
        let end_a = self.cur;
        self.s.m.terminate(end_a, Term::Br(join));
        self.s.m.terminate(check_b, Term::CondBr(cond_b, arm_b, join));
        self.cur = arm_b;
        (head, end_a, check_b, join)
    }

    /// Finishes the second arm of [`Self::begin_guarded_either`]; each `(a, b, fallback)` becomes
    /// a 3-way phi in `join`.
    fn end_guarded_either(
        &mut self,
        state: (usize, usize, usize, usize),
        values: &[(V, V, V)],
    ) -> Vec<V> {
        let (head, end_a, check_b, join) = state;
        let end_b = self.cur;
        self.s.m.terminate(end_b, Term::Br(join));
        self.cur = join;
        if head == self.spine_block {
            self.spine_block = join;
        }
        values
            .iter()
            .map(|&(va, vb, vd)| {
                let ty = self.s.m.type_of(va);
                let phi = self.s.m.phi(join, ty);
                self.s.m.set_phi(phi, vec![(va, end_a), (vb, end_b), (vd, check_b)]);
                phi
            })
            .collect()
    }

    /// Code that depends on the lane layout: wave operations, and in compute
    /// the console's wave size (lanes are thread ids in group order there).
    /// Pixel lanes match only within a quad.
    fn cross_lane(&mut self, quad: bool) -> Result<(), Why> {
        if self.s.mesh.is_some() {
            // shortcut: no wave size for mesh shaders in SM 6.6, so host
            // lanes cannot follow the console's; emulate through group-shared
            // memory if mesh programs turn out to need these.
            return Err("a cross-lane operation in a mesh shader");
        }
        if self.s.pixel
            && quad
            && !quad_divergent_on()
            && !analysis::all_host_lane_blocks(self.x.st).is_some_and(|all| all[self.cur_ir])
        {
            return Err("a pixel quad read inside divergent control flow");
        }
        if self.s.threads.is_none() && !(quad && self.s.pixel) {
            return Err("a cross-lane operation outside compute");
        }
        debug_assert!(self.s.threads.is_none() || self.console_lanes);
        self.s.flags |= flags::WAVE_OPS;
        Ok(())
    }

    /// Component `c` of the thread id in the group. With console lanes, the
    /// thread is relabelled so that its host lane is its console lane: the
    /// flat id is the wave's first lane's, rounded down to the wave size,
    /// plus the lane index. (A bijection while each host wave holds a
    /// wave-aligned run of flat ids, as the console's waves do.)
    fn thread_id(&mut self, c: u8) -> Val {
        if !self.console_lanes {
            return self.compute_id("threadIdInGroup.i32", 95, c);
        }
        let [x, y, _] = self.s.threads.expect("compute");
        let e = self.s.entry;
        let f = self.console_thread();
        self.s.flags |= flags::WAVE_OPS;
        let (xk, yk, xy) = (self.s.m.i32(x), self.s.m.i32(y), self.s.m.i32(x * y));
        Val::I32(match c {
            0 => self.s.m.bin(e, Bin::URem, f, xk),
            1 => {
                let t = self.s.m.bin(e, Bin::UDiv, f, xk);
                self.s.m.bin(e, Bin::URem, t, yk)
            }
            _ => self.s.m.bin(e, Bin::UDiv, f, xy),
        })
    }

    /// Mesh: the counts and the primitives no lane exports. The console's
    /// counts come from one lane's allocation request, which DXIL cannot
    /// express (one call, dominating every output write).
    // shortcut: the counts are the declared maxima and each lane first culls
    // its primitive (all indices 0, zero area), so primitives past the
    // program's count are culled and vertices past it unused; this costs
    // the host the unused vertex and primitive slots. Pass the program's own
    // counts if that shows in frame time.
    fn mesh_prologue(&mut self, mut mesh: super::shader::Mesh) -> Result<(), Why> {
        let threads = self.s.threads.expect("mesh")[0];
        if mesh.topology != 2 {
            return Err("a mesh shader not drawing triangles");
        }
        if threads > 128 || mesh.max_vertices > 256 || mesh.max_primitives > 256 {
            return Err("a mesh shader beyond the host's limits");
        }
        // D3D12 caps the outputs of the declared maxima at 32 KiB. Lane n
        // writes only vertex n and primitive n, so maxima past the lanes are
        // never reached: they come down to the lane count when the outputs
        // do not fit.
        use super::container::{MESH_OUTPUT_LIMIT, mesh_output_bytes};
        let (outputs, prims) = (&self.s.outputs, &self.s.prims);
        let fits = |m: super::shader::Mesh| {
            mesh_output_bytes(outputs, prims, m.max_vertices, m.max_primitives) <= MESH_OUTPUT_LIMIT
        };
        if !fits(mesh) {
            mesh.max_vertices = mesh.max_vertices.min(threads);
            mesh.max_primitives = mesh.max_primitives.min(threads);
            // shortcut: outputs past the cap even at the lane count are
            // still emitted with the lower maxima (drivers take them);
            // refuse them here if one hangs.
            // Experiment (`VICTORY_MESH_OUTPUT_STRICT=1`): they are refused.
            if !fits(mesh) && std::env::var_os("VICTORY_MESH_OUTPUT_STRICT").is_some() {
                return Err("a mesh shader whose outputs pass the host's 32 KiB");
            }
            self.s.mesh = Some(mesh);
        }
        // When the entry block (`0`) contains the shader's unique
        // `s_sendmsg(GS_ALLOC_REQ)` before any export, every thread in the
        // group executes it unconditionally with the uniform `(verts, prims)`
        // packed in `M0` (`M0[9:0]` verts, `M0[22:12]` prims). Defer
        // `setMeshOutputCounts` to that site so Ada TPC mesh rings allocate
        // only the meshlet's actual counts instead of worst-case maxima.
        let is_gs_alloc = |i: &Inst| {
            i.name() == "s_sendmsg"
                && matches!(i.fields, Fields::Sopp { imm } if imm & 0xF == GS_ALLOC_REQ)
        };
        let other_alloc = self
            .x
            .p
            .blocks
            .iter()
            .skip(1)
            .any(|blk| blk.insts.iter().any(is_gs_alloc));
        if !other_alloc {
            let b0 = &self.x.p.blocks[0].insts;
            let mut found = None;
            let mut multiple = false;
            let mut exp_before = false;
            for (idx, inst) in b0.iter().enumerate() {
                if is_gs_alloc(inst) {
                    if found.is_some() {
                        multiple = true;
                        break;
                    }
                    found = Some(idx);
                } else if found.is_none() && matches!(inst.fields, Fields::Exp { .. }) {
                    exp_before = true;
                }
            }
            if !multiple
                && !exp_before
                && let Some(alloc_i) = found
                && b0[alloc_i].read(Reg::S(crate::ir::M0)).is_some()
            {
                self.mesh_alloc_site = Some((0, alloc_i));
                return Ok(());
            }
        }
        if self.mesh_exact_live() {
            return Ok(());
        }
        let (v, p) = (
            self.s.m.i32(mesh.max_vertices),
            self.s.m.i32(mesh.max_primitives),
        );
        let c = self.cur;
        self.s
            .op(c, "setMeshOutputCounts", Attr::NoUnwind, self.s.t.void, 168, &[v, p]);
        self.mesh_counted(c);
        self.emit_mesh_cull_loop(mesh, p, false);
        if self.mesh_mode.counts() && self.mesh_plan.is_none() {
            self.mesh_fallback_group();
        }
        Ok(())
    }

    fn mesh_alloc_req(&mut self, inst: &Inst) -> Result<(), Why> {
        let mesh = self.s.mesh.expect("mesh_alloc_site set only for mesh");
        let threads = self.s.threads.expect("mesh")[0];
        let Some(m0) = inst.read(Reg::S(crate::ir::M0)).and_then(|v| self.i32_of(v).ok()) else {
            let (v, p) = (
                self.s.m.i32(mesh.max_vertices),
                self.s.m.i32(mesh.max_primitives),
            );
            self.s
                .op(self.cur, "setMeshOutputCounts", Attr::NoUnwind, self.s.t.void, 168, &[v, p]);
            self.emit_mesh_cull_loop(mesh, p, false);
            return Ok(());
        };
        let c = self.cur;
        let i32t = self.s.t.i32;
        let void = self.s.t.void;
        let v_mask = self.s.m.i32(0x3FF);
        let p_shift = self.s.m.i32(12);
        let p_mask = self.s.m.i32(0x7FF);
        let raw_v = self.s.m.bin(c, Bin::And, m0, v_mask);
        let raw_p_hi = self.s.m.bin(c, Bin::LShr, m0, p_shift);
        let raw_p = self.s.m.bin(c, Bin::And, raw_p_hi, p_mask);
        let max_v = self.s.m.i32(mesh.max_vertices);
        let max_p = self.s.m.i32(mesh.max_primitives);
        let v_clamped = self.s.op(c, "binary.i32", Attr::ReadNone, i32t, 40, &[raw_v, max_v]);
        let p = self.s.op(c, "binary.i32", Attr::ReadNone, i32t, 40, &[raw_p, max_p]);
        let dyn_written = if threads < mesh.max_vertices {
            let t_v = self.s.m.i32(threads);
            self.s.op(c, "binary.i32", Attr::ReadNone, i32t, 40, &[v_clamped, t_v])
        } else {
            v_clamped
        };
        self.dynamic_mesh_verts = Some(dyn_written);

        if threads <= mesh.max_vertices {
            // Ensure `numVertices >= threads` whenever primitives are emitted so
            // `Module::hoist_vertex_stores()` can safely hoist `storeVertexOutput`
            // for every lane (`flat_tid < threads <= v_live`), reclaiming 79–143
            // VGPR Ada SM occupancy while preserving dynamic `p` primitive culling.
            let t_v = self.s.m.i32(threads);
            let v_live = self.s.op(c, "binary.i32", Attr::ReadNone, i32t, 39, &[v_clamped, t_v]);
            let has_mem_writes = self.x.p.blocks.iter().flat_map(|b| &b.insts).any(|inst| {
                let name = inst.name();
                (matches!(inst.fields, Fields::Flat { .. }) && !name.starts_with("global_load_"))
                    || (!matches!(inst.fields, Fields::Ds { .. })
                        && (name.contains("store") || name.contains("atomic")))
            });
            let single_emit = self.can_mesh_single_emit(mesh);
            if !has_mem_writes {
                let z = self.s.m.i32(0);
                let has_prims = self.s.m.cmp(c, pred::NE, p, z);
                let v_out = self.s.m.select(c, has_prims, v_live, z);
                self.s
                    .op(c, "setMeshOutputCounts", Attr::NoUnwind, void, 168, &[v_out, p]);
                let live_blk = self.s.m.new_block();
                let empty_ret_blk = self.s.m.new_block();
                self.s.m.terminate(c, Term::CondBr(has_prims, live_blk, empty_ret_blk));
                self.s.m.terminate(empty_ret_blk, Term::Ret);
                self.cur = live_blk;
                if c == self.spine_block {
                    self.spine_block = live_blk;
                }
                if single_emit {
                    self.dynamic_mesh_prims = Some(p);
                } else {
                    self.emit_mesh_cull_loop(mesh, p, true);
                }
                return Ok(());
            }
            self.s
                .op(c, "setMeshOutputCounts", Attr::NoUnwind, void, 168, &[v_live, p]);
            if single_emit {
                self.dynamic_mesh_prims = Some(p);
            } else {
                self.emit_mesh_cull_loop(mesh, p, true);
            }
            return Ok(());
        }
        self.s
            .op(c, "setMeshOutputCounts", Attr::NoUnwind, void, 168, &[v_clamped, p]);
        if self.can_mesh_single_emit(mesh) {
            self.dynamic_mesh_prims = Some(p);
        } else {
            self.emit_mesh_cull_loop(mesh, p, true);
        }
        Ok(())
    }

    /// True when the mesh shader can skip `emit_mesh_cull_loop` (`#1A`) and emit
    /// every primitive `0..p` exactly once in `emit_indices` with the lane guard
    /// folded into `culled`.
    fn can_mesh_single_emit(&self, mesh: super::shader::Mesh) -> bool {
        if !super::shader::mesh_single_emit() {
            return false;
        }
        let Some(threads) = self.s.threads.map(|t| t[0]) else {
            return false;
        };
        if threads < mesh.max_primitives || !self.rq.by_header.is_empty() {
            return false;
        }
        let mut prim_block = None;
        for (&(b, _), e) in &self.exports {
            if e.target == Target::Primitive {
                if prim_block.is_some() {
                    return false;
                }
                prim_block = Some(b);
            }
        }
        let Some(b_exp) = prim_block else {
            return false;
        };
        if self.block.get(b_exp).copied().flatten().is_none() {
            return false;
        }
        // Every loop header must have an `exit_caps` entry so `abort_block`
        // (`Term::Ret`) can never bypass `b_exp`.
        if self
            .counters
            .keys()
            .any(|&h| !self.exit_caps.values().any(|&(eh, _)| eh == h))
        {
            return false;
        }
        let exits = &self.x.st.exits;
        let n = exits.len();
        // Verify `b_exp` post-dominates entry block `0` (no path from `0` to
        // `End`/`Indirect` bypasses `b_exp`).
        if b_exp != 0 {
            let mut seen = vec![false; n];
            let mut stack = vec![0usize];
            seen[0] = true;
            while let Some(u) = stack.pop() {
                match exits[u] {
                    LaneExit::End | LaneExit::Indirect => return false,
                    LaneExit::Jump(t) => {
                        if t != b_exp && t < n && !seen[t] {
                            seen[t] = true;
                            stack.push(t);
                        }
                    }
                    LaneExit::Branch { taken, not_taken, .. } => {
                        for t in [taken, not_taken] {
                            if t != b_exp && t < n && !seen[t] {
                                seen[t] = true;
                                stack.push(t);
                            }
                        }
                    }
                }
            }
        }
        // Verify `b_exp` cannot be revisited (not inside a cycle).
        let mut seen = vec![false; n];
        let mut stack = Vec::new();
        match exits[b_exp] {
            LaneExit::Jump(t) if t < n => stack.push(t),
            LaneExit::Branch { taken, not_taken, .. } => {
                if taken < n {
                    stack.push(taken);
                }
                if not_taken < n {
                    stack.push(not_taken);
                }
            }
            _ => {}
        }
        while let Some(u) = stack.pop() {
            if u == b_exp {
                return false;
            }
            if seen[u] {
                continue;
            }
            seen[u] = true;
            match exits[u] {
                LaneExit::Jump(t) if t < n => stack.push(t),
                LaneExit::Branch { taken, not_taken, .. } => {
                    if taken < n {
                        stack.push(taken);
                    }
                    if not_taken < n {
                        stack.push(not_taken);
                    }
                }
                _ => {}
            }
        }
        true
    }

    /// Zero-culls primitives `0..p` (`emitIndices(index, 0, 0, 0)`) so any
    /// primitive the shader leaves unwritten stays degenerate instead of
    /// reading uninitialized indices.
    fn emit_mesh_cull_loop(
        &mut self,
        mesh: super::shader::Mesh,
        p: V,
        dynamic_p: bool,
    ) {
        let threads = self.s.threads.expect("mesh")[0];
        let void = self.s.t.void;
        let flat = self.mesh_thread();
        let z = self.s.m.i32(0);
        // Every primitive of the declared count starts culled, also those
        // past the lanes (a count of 256 with 128 lanes): lane n culls
        // primitives n, n + lanes, ... The host draws all it was promised,
        // and one never written has whatever indices its memory held: long
        // triangles over the whole target, each pixel of them shaded.
        let passes = mesh.max_primitives.div_ceil(threads.max(1));
        for pass in 0..passes {
            let index = if pass == 0 {
                flat
            } else {
                let past = self.s.m.i32(pass * threads);
                self.s.m.bin(self.cur, Bin::Add, flat, past)
            };
            let guard = (dynamic_p || (pass + 1) * threads > mesh.max_primitives)
                .then(|| self.s.m.cmp(self.cur, pred::IULT, index, p));
            let at = self.begin_guarded(guard);
            self.s.op(
                self.cur,
                "emitIndices",
                Attr::NoUnwind,
                void,
                169,
                &[index, z, z, z],
            );
            self.end_guarded(at, &[]);
        }
    }

    /// Mesh: the thread's index in the group, which is its vertex and
    /// primitive index.
    fn mesh_thread(&mut self) -> V {
        if let Some(f) = self.flat {
            return f;
        }
        let e = self.s.entry;
        let f = self.s.op(
            e,
            "flattenedThreadIdInGroup.i32",
            Attr::ReadNone,
            self.s.t.i32,
            96,
            &[],
        );
        self.flat = Some(f);
        f
    }

    /// The console wave size.
    fn wave(&self) -> u32 {
        if self.x.native.wave64 { 64 } else { 32 }
    }

    fn lane_index(&mut self) -> V {
        if self.s.mesh.is_some() {
            // The console's lane: mesh code reads no other lanes, so host
            // waves need not match the console's.
            let f = self.mesh_thread();
            let m = self.s.m.i32(self.wave() - 1);
            return self.s.m.bin(self.s.entry, Bin::And, f, m);
        }
        self.s.op(
            self.cur,
            "waveGetLaneIndex",
            Attr::ReadOnly,
            self.s.t.i32,
            111,
            &[],
        )
    }

    /// `x` of lane `src` (in this lane's quad) through quad reads, whose
    /// lane must be a constant.
    fn quad_pick(&mut self, x: V, src: V) -> V {
        self.s.flags |= flags::WAVE_OPS;
        let c = self.cur;
        let three = self.s.m.i32(3);
        let q = self.s.m.bin(c, Bin::And, src, three);
        let mut r = x;
        for n in 0..4 {
            let kn = self.s.m.i32(n);
            let read = self.s.op(
                c,
                "quadReadLaneAt.i32",
                Attr::NoUnwind,
                self.s.t.i32,
                122,
                &[x, kn],
            );
            let is = self.s.m.cmp(c, pred::EQ, q, kn);
            r = self.s.m.select(c, is, read, r);
        }
        r
    }

    /// Whether a quad-local read takes its lane with the host's quad
    /// operations: in a pixel program always. Lanes of a quad the primitive
    /// does not cover, or that were discarded, are helpers on the host;
    /// wave reads leave those out (AMD gives 0 from them), quad reads are
    /// what reaches them.
    fn helpers_read(&self, quad: bool) -> bool {
        quad && self.s.pixel
    }

    /// `x` of the lane of this lane's quad that `lanes` names for each of
    /// the quad's four, by the host's quad operations.
    fn quad_read(&mut self, x: V, lanes: [u8; 4]) -> V {
        self.s.flags |= flags::WAVE_OPS;
        let r = self.quad_read_raw(x, lanes);
        self.quad_read_guarded(x, r, lanes)
    }

    fn quad_read_raw(&mut self, x: V, lanes: [u8; 4]) -> V {
        let c = self.cur;
        let i32t = self.s.t.i32;
        if lanes == [0, 1, 2, 3] {
            return x;
        }
        // One lane for all.
        if lanes.iter().all(|&l| l == lanes[0]) {
            let n = self.s.m.i32(lanes[0].into());
            return self.s.op(
                c,
                "quadReadLaneAt.i32",
                Attr::NoUnwind,
                i32t,
                122,
                &[x, n],
            );
        }
        // Else each lane's own, its neighbour across in x (1) or y (2), or
        // the diagonal one (3).
        let across = |i: usize| i as u8 ^ lanes[i];
        let mut r = None;
        for by in 0..4u8 {
            if !(0..4).any(|i| across(i) == by) {
                continue;
            }
            let read = if by == 0 {
                x
            } else {
                // QuadReadAcrossX, Y, Diagonal.
                let kind = self.s.m.i8(by - 1);
                self.s
                    .op(c, "quadOp.i32", Attr::NoUnwind, i32t, 123, &[x, kind])
            };
            r = Some(match r {
                None => read,
                Some(r) => {
                    let mut here = self.s.m.bool(false);
                    let lane = self.lane_index();
                    let three = self.s.m.i32(3);
                    let at = self.s.m.bin(c, Bin::And, lane, three);
                    for i in (0..4).filter(|&i| across(i) == by) {
                        let k = self.s.m.i32(i as u32);
                        let is = self.s.m.cmp(c, pred::EQ, at, k);
                        here = self.s.m.bin(c, Bin::Or, here, is);
                    }
                    self.s.m.select(c, here, read, r)
                }
            });
        }
        r.unwrap_or(x)
    }

    /// Returns the active 4-bit quad-liveness mask for IR block `b`:
    /// - `Some(None)` if all 4 quad lanes (covered + helper) execute `b` (`0b1111`),
    /// - `Some(Some(v))` if an exact SM 6.0 `QuadReadLaneAt` 4-bit mask `v` was
    ///   emitted at `b`'s dominating per-lane branch,
    /// - `None` if `b` must fall back to `waveActiveBallot(true)`.
    fn current_quad_mask(&self, b: usize) -> Option<Option<V>> {
        match self.quad_mask_plan.source.get(b).copied()? {
            analysis::QuadMaskSource::All => Some(None),
            analysis::QuadMaskSource::Branch { branch, taken } => {
                let &(mt, mf) = self.quad_branch_masks.get(&branch)?;
                Some(Some(if taken { mt? } else { mf? }))
            }
            analysis::QuadMaskSource::Fallback => None,
        }
    }

    /// Emits 4-bit SM 6.0 `QuadReadLaneAt` taken / not-taken quad-liveness masks
    /// right before `Term::CondBr(cond, ..)` for quad-uniform top-level branches
    /// in `quad_mask_plan.emit_branches` (`M(b) == 0b1111`, so all 4 lanes of the
    /// quad — covered + helper — are active when `QuadReadLaneAt` executes).
    fn emit_quad_branch_masks(&mut self, b: usize, cond: V, swapped: bool) {
        let Some(&(need_t, need_f)) = self.quad_mask_plan.emit_branches.get(&b) else {
            return;
        };
        // Only emit at quad-uniform branches (`QuadMaskSource::All`) so every
        // `QuadReadLaneAt` executes with all 4 quad lanes active per SM 6.0 spec.
        if self.current_quad_mask(b) != Some(None) {
            return;
        }
        self.s.flags |= flags::WAVE_OPS;
        let c = self.cur;
        let i32t = self.s.t.i32;
        let c_i32 = self.s.m.cast(c, Cast::ZExt, cond, i32t);
        let mut raw_t: Option<V> = None;
        for lane in 0..4u32 {
            let k = self.s.m.i32(lane);
            let bit = self.s.op(c, "quadReadLaneAt.i32", Attr::NoUnwind, i32t, 122, &[c_i32, k]);
            let shifted = if lane == 0 {
                bit
            } else {
                let sh = self.s.m.i32(lane);
                self.s.m.bin(c, Bin::Shl, bit, sh)
            };
            raw_t = Some(match raw_t {
                None => shifted,
                Some(acc) => self.s.m.bin(c, Bin::Or, acc, shifted),
            });
        }
        let m_cond_t = raw_t.expect("4 lanes");
        let need_cond_f = if swapped { need_t } else { need_f };
        let m_cond_f = if need_cond_f {
            let all4 = self.s.m.i32(0b1111);
            Some(self.s.m.bin(c, Bin::Xor, all4, m_cond_t))
        } else {
            None
        };
        let (orig_t, orig_f) = if swapped {
            (need_t.then(|| m_cond_f.expect("computed")), need_f.then_some(m_cond_t))
        } else {
            (need_t.then_some(m_cond_t), need_f.then(|| m_cond_f.expect("computed")))
        };
        self.quad_branch_masks.insert(b, (orig_t, orig_f));
    }

    /// In divergent control flow ([`quad_divergent_on`]), `r` (the quad read of `x`) where the
    /// lane it reads runs this code on the host, else this lane's own `x`. A lane of the quad that
    /// took the other way gives the host's leftover there: as a derivative's other half that was
    /// a garbage normal or mip, and the bloom spread the bright or NaN pixels over the screen
    /// (the sun's glare). Its own value makes that derivative 0.
    ///
    /// Note: blocks inside a pixel `host_wide` branch (`all_host_lane_blocks`, e.g. widened by
    /// `VICTORY_QUAD_HELPER=1` via `structure_wide_host` + `QuadReadAcrossX`/`QuadReadAcrossY`)
    /// execute all 4 quad lanes (covered + helper) in quad-uniform lockstep and skip this guard.
    /// For divergent blocks with a structured single-arm dominating branch chain, uses the SM 6.0
    /// `QuadReadLaneAt` 4-bit quad mask (`current_quad_mask`) which preserves pixel helper lanes
    /// (avoiding `waveActiveBallot(true)` which zeroes helper lanes and causes bogus `mip 0` VT
    /// feedback floods on terrain edges).
    fn quad_read_guarded(&mut self, x: V, r: V, lanes: [u8; 4]) -> V {
        if !self.s.pixel
            || analysis::all_host_lane_blocks(self.x.st).is_some_and(|all| all[self.cur_ir])
        {
            return r;
        }
        let c = self.cur;
        let i32t = self.s.t.i32;
        if let Some(Some(mask)) = self.current_quad_mask(self.cur_ir) {
            let zero = self.s.m.i32(0);
            let ok = if lanes.iter().all(|&l| l == lanes[0]) {
                let bit_mask = self.s.m.i32(1u32 << lanes[0]);
                let masked = self.s.m.bin(c, Bin::And, mask, bit_mask);
                self.s.m.cmp(c, pred::NE, masked, zero)
            } else {
                let host_lane = self.s.op(c, "waveGetLaneIndex", Attr::ReadOnly, i32t, 111, &[]);
                let (three, one) = (self.s.m.i32(3), self.s.m.i32(1));
                let pattern = lanes.iter().enumerate().fold(0u32, |p, (i, &l)| p | u32::from(l) << (2 * i));
                let pattern = self.s.m.i32(pattern);
                let pos = self.s.m.bin(c, Bin::And, host_lane, three);
                let sh = self.s.m.bin(c, Bin::Shl, pos, one);
                let pick = self.s.m.bin(c, Bin::LShr, pattern, sh);
                let pick = self.s.m.bin(c, Bin::And, pick, three);
                let bit = self.s.m.bin(c, Bin::LShr, mask, pick);
                let bit = self.s.m.bin(c, Bin::And, bit, one);
                self.s.m.cmp(c, pred::NE, bit, zero)
            };
            return self.s.m.select(c, ok, r, x);
        }
        let host_lane = self.s.op(c, "waveGetLaneIndex", Attr::ReadOnly, i32t, 111, &[]);
        let (three, one, not3) = (self.s.m.i32(3), self.s.m.i32(1), self.s.m.i32(!3));
        let pattern = lanes.iter().enumerate().fold(0u32, |p, (i, &l)| p | u32::from(l) << (2 * i));
        let pattern = self.s.m.i32(pattern);
        let pos = self.s.m.bin(c, Bin::And, host_lane, three);
        let sh = self.s.m.bin(c, Bin::Shl, pos, one);
        let pick = self.s.m.bin(c, Bin::LShr, pattern, sh);
        let pick = self.s.m.bin(c, Bin::And, pick, three);
        let base = self.s.m.bin(c, Bin::And, host_lane, not3);
        let src = self.s.m.bin(c, Bin::Or, base, pick);
        let four = self.s.m.named_struct("dx.types.fouri32", vec![i32t; 4]);
        let yes = self.s.m.bool(true);
        let ballot = self.s.op(c, "waveActiveBallot", Attr::NoUnwind, four, 116, &[yes]);
        let (lo, hi) = (self.s.m.extract(c, ballot, 0), self.s.m.extract(c, ballot, 1));
        let ok = self.lane_bit_of(c, src, lo, hi);
        self.s.m.select(c, ok, r, x)
    }

    /// `x` in the first lane of this host wave where `guard` holds, and whether it has such a
    /// lane: the console reads the first lane of EXEC, and a lane that got here with EXEC clear
    /// (a guard, not a branch) is not one. With none, `x` of the wave's first lane here.
    ///
    /// A helper lane of a pixel shader takes its own value: the console's whole-quad mode has
    /// helper lanes in EXEC, so a waterfall loop serves them too, and the host's wave operations
    /// leave them out. Once only helper lanes are left in such a loop none of them ever matched:
    /// they ran to the iteration limit, and left with no sample for their quad's derivatives,
    /// along every triangle's edges (upstream #908, the fix of #1733 for this tree's form).
    fn first_lane(&mut self, x: V, guard: Option<V>) -> (V, V) {
        let (first, any) = self.first_live_lane(x, guard);
        if !self.s.pixel || !super::helper_own() {
            return (first, any);
        }
        let helper = self.helper_lane();
        let c = self.cur;
        let yes = self.s.m.bool(true);
        (self.s.m.select(c, helper, x, first), self.s.m.select(c, helper, yes, any))
    }

    /// Whether this lane of a pixel shader is a helper lane.
    fn helper_lane(&mut self) -> V {
        let i1t = self.s.t.i1;
        self.s.op(self.cur, "isHelperLane.i1", Attr::ReadOnly, i1t, 221, &[])
    }

    fn first_live_lane(&mut self, x: V, guard: Option<V>) -> (V, V) {
        let c = self.cur;
        let i32t = self.s.t.i32;
        self.s.flags |= flags::WAVE_OPS;
        let first = self.s.op(c, "waveReadLaneFirst.i32", Attr::NoUnwind, i32t, 118, &[x]);
        let Some(g) = guard else {
            return (first, self.s.m.bool(true));
        };
        let four = self.s.m.named_struct("dx.types.fouri32", vec![i32t; 4]);
        let r = self.s.op(c, "waveActiveBallot", Attr::NoUnwind, four, 116, &[g]);
        let lo = self.s.m.extract(c, r, 0);
        let z = self.s.m.i32(0);
        // FirstbitLo (dx.op 32): the lowest set bit
        let flo = self.s.op(c, "unaryBits.i32", Attr::ReadNone, i32t, 32, &[lo]);
        let in_lo = self.s.m.cmp(c, pred::NE, lo, z);
        let host = host_max_wave();
        let (any, lane) = if host > 0 && host <= 32 {
            (in_lo, flo)
        } else {
            let hi = self.s.m.extract(c, r, 1);
            let k32 = self.s.m.i32(32);
            let fhi = self.s.op(c, "unaryBits.i32", Attr::ReadNone, i32t, 32, &[hi]);
            let fhi = self.s.m.bin(c, Bin::Add, fhi, k32);
            let in_hi = self.s.m.cmp(c, pred::NE, hi, z);
            let any = self.s.m.bin(c, Bin::Or, in_lo, in_hi);
            let lane = self.s.m.select(c, in_lo, flo, fhi);
            (any, lane)
        };
        // no lane in EXEC: read this lane (one that is here); the read is not used
        let me = self.s.op(c, "waveGetLaneIndex", Attr::ReadOnly, i32t, 111, &[]);
        let lane = self.s.m.select(c, any, lane, me);
        let at = self.read_lane(x, lane);
        (self.s.m.select(c, any, at, first), any)
    }

    /// Bit `lane` (host wave lane index 0..63) of the host ballot `lo`, `hi`.
    fn lane_bit_of(&mut self, at: usize, lane: V, lo: V, hi: V) -> V {
        let (k31, k32, one, z) = (
            self.s.m.i32(31),
            self.s.m.i32(32),
            self.s.m.i32(1),
            self.s.m.i32(0),
        );
        let low = self.s.m.cmp(at, pred::IULT, lane, k32);
        let word = self.s.m.select(at, low, lo, hi);
        let sh = self.s.m.bin(at, Bin::And, lane, k31);
        let t = self.s.m.bin(at, Bin::LShr, word, sh);
        let t = self.s.m.bin(at, Bin::And, t, one);
        self.s.m.cmp(at, pred::NE, t, z)
    }

    /// Whether `src` is active under the current `EXEC` mask (`guard` for
    /// straight-line narrowing, plus the host wave's live lanes for
    /// branch-structurised control flow). For pixel quad ops (only lowered in
    /// convergent blocks where `all_lane_blocks` holds), returns `None` when
    /// `guard` is `None` so WQM helper lanes remain active (`waveActiveBallot`
    /// excludes helper lanes in DXIL).
    fn src_lane_active(
        &mut self,
        src: V,
        guard: Option<V>,
        mesh_quad: bool,
        quad_lanes: Option<[u8; 4]>,
    ) -> Option<V> {
        let c = self.cur;
        if self.s.pixel {
            let g = guard?;
            let (one, zero) = (self.s.m.i32(1), self.s.m.i32(0));
            let active_i32 = self.s.m.select(c, g, one, zero);
            let picked = match quad_lanes {
                Some(lanes) => self.quad_read(active_i32, lanes),
                None => self.quad_pick(active_i32, src),
            };
            return Some(self.s.m.cmp(c, pred::NE, picked, zero));
        }
        let bit = guard.unwrap_or_else(|| self.s.m.bool(true));
        let i32t = self.s.t.i32;
        let four = self.s.m.named_struct("dx.types.fouri32", vec![i32t; 4]);
        let ballot = self
            .s
            .op(c, "waveActiveBallot", Attr::NoUnwind, four, 116, &[bit]);
        self.s.flags |= flags::WAVE_OPS;
        let host = host_max_wave();
        let lo = self.s.m.extract(c, ballot, 0);
        let hi = if host > 0 && host <= 32 {
            self.s.m.i32(0)
        } else {
            self.s.m.extract(c, ballot, 1)
        };
        let ballot_lane = if mesh_quad {
            let host_lane = self
                .s
                .op(c, "waveGetLaneIndex", Attr::ReadOnly, i32t, 111, &[]);
            let (not3, three) = (self.s.m.i32(!3), self.s.m.i32(3));
            let base = self.s.m.bin(c, Bin::And, host_lane, not3);
            let q = self.s.m.bin(c, Bin::And, src, three);
            self.s.m.bin(c, Bin::Or, base, q)
        } else {
            src
        };
        Some(self.lane_bit_of(c, ballot_lane, lo, hi))
    }

    fn read_lane(&mut self, x: V, lane: V) -> V {
        self.s.op(
            self.cur,
            "waveReadLaneAt.i32",
            Attr::NoUnwind,
            self.s.t.i32,
            117,
            &[x, lane],
        )
    }

    /// The float value of a register value.
    fn float_of(&mut self, v: Value) -> Result<V, Why> {
        if let Some(&f) = self.floats.get(&v) {
            return Ok(f);
        }
        let x = self.i32_of(v)?;
        Ok(self.as_float(x))
    }

    /// The values of VGPRs `reg..reg + n` as `inst` reads them.
    fn vgprs(&mut self, inst: &Inst, op: &Operand, n: u8) -> Result<Vec<V>, Why> {
        let Operand::Vector { reg, .. } = *op else {
            return Err("a vector operand");
        };
        (0..n)
            .map(|k| {
                let v = inst.read(Reg::V(reg + u16::from(k))).ok_or("an unread operand")?;
                self.i32_of(v)
            })
            .collect()
    }

    /// An LDS write (instruction `i` of block `b`) that is the thread group's set-up of its
    /// shared memory: constants to a constant address, under `v_cmpx_eq_u32 exec, 0, <the
    /// thread's place in its group>`, so by the group's first thread alone. Gives that
    /// thread's test and (byte address, constant) per dword written.
    ///
    /// The console runs it only if the first thread's lane still runs there: a group whose
    /// first thread has left (its pixel is not water, say) starts from what the group before
    /// it left in LDS, which on the console is the neighbouring tile's sane values and on a
    /// PC card is anything. Seen in `water_shading:CS_TransmissionVolumetrics_Tiled`
    /// (the game, build 1.0.2.1, capture water3, RTX 4070 SUPER): it keeps the tile's least and
    /// greatest depth in LDS, set to "none yet" by thread (0,0) after the lanes off the water
    /// have left; of 124 tiles whose first pixel was not water 71 wrote nothing (dark slabs
    /// on the water along the horizon and beside rocks, plants and hulls), of 3,250 others
    /// none. Here the first thread always sets it up (`VICTORY_LDS_FIRST_INIT=0`: as the
    /// console, only if its lane runs): the tile then works from its own depths alone.
    fn first_thread_init(
        &mut self,
        b: usize,
        i: usize,
        addr: Option<&Operand>,
        data: &[Operand],
        elements: &[(u32, u32)],
    ) -> Option<(V, Vec<(u32, u32)>)> {
        if std::env::var("VICTORY_LDS_FIRST_INIT").is_ok_and(|v| v.trim() == "0") {
            return None;
        }
        let StageIo::Cs(cs) = self.x.native.io else { return None };
        let p = self.x.p;
        let insts = &p.blocks[b].insts;
        // the compare that left EXEC as it is at the write
        let j = (0..i).rev().find(|&j| insts[j].write(Reg::S(EXEC)).is_some())?;
        let Fields::Valu(cmp) = &insts[j].fields else { return None };
        if insts[j].name() != "v_cmpx_eq_u32" {
            return None;
        }
        let place = match cmp.src.as_slice() {
            [Operand::Const(128), Operand::Vector { reg, .. }] | [Operand::Vector { reg, .. }, Operand::Const(128)] => {
                insts[j].read(Reg::V(*reg))?
            }
            _ => return None,
        };
        // ... of the thread's place: its x, or x | y (| z), as the program entered with them
        let input = |v: Value| p.inputs.iter().find(|i| i.1 == v).and_then(|i| match i.0 {
            Reg::V(c @ 0..=2) => u8::try_from(c).ok(),
            _ => None,
        });
        let mut parts: Vec<u8> = Vec::new();
        let mut open = vec![place];
        while let Some(v) = open.pop() {
            if let Some(c) = input(v) {
                parts.push(c);
                continue;
            }
            let made = p.blocks.iter().flat_map(|blk| &blk.insts).find(|k| k.writes.iter().any(|w| w.1 == v))?;
            let Fields::Valu(or) = &made.fields else { return None };
            if made.name() != "v_or_b32" || or.sdwa.is_some() || or.dpp.is_some() {
                return None;
            }
            for op in &or.src {
                let Operand::Vector { reg, .. } = op else { return None };
                open.push(made.read(Reg::V(*reg))?);
            }
            if parts.len() + open.len() > 3 {
                return None;
            }
        }
        // (every dimension of the group that has more than one thread is tested)
        if (0..3u8).any(|c| cs.threads[usize::from(c)] > 1 && !parts.contains(&c)) {
            return None;
        }
        // the address and what is written: constants moved in since the compare
        let constant = |op: &Operand| -> Option<u32> {
            let Operand::Vector { reg, .. } = *op else { return None };
            let k = (j + 1..i).rev().find(|&k| insts[k].write(Reg::V(reg)).is_some())?;
            let Fields::Valu(mov) = &insts[k].fields else { return None };
            if insts[k].name() != "v_mov_b32" || mov.sdwa.is_some() || mov.dpp.is_some() {
                return None;
            }
            match mov.src.as_slice() {
                [Operand::Const(c)] => crate::resource::inline(*c),
                [Operand::Literal(x)] => Some(*x),
                _ => None,
            }
        };
        let at = constant(addr?)?;
        let mut out = Vec::new();
        for (e, &(off, w)) in elements.iter().enumerate() {
            if w != 1 {
                return None;
            }
            let bytes = at.checked_add(off)?;
            if bytes % 4 != 0 || bytes / 4 >= cs.lds_bytes() / 4 {
                return None;
            }
            out.push((bytes, constant(data.get(e)?)?));
        }
        // the first thread: every coordinate is 0, so its index in the group is
        let flat = if self.console_lanes {
            self.s.flags |= flags::WAVE_OPS;
            self.console_thread()
        } else {
            let (e, i32t) = (self.s.entry, self.s.t.i32);
            self.s.op(e, "flattenedThreadIdInGroup.i32", Attr::ReadNone, i32t, 96, &[])
        };
        let (c, zero) = (self.cur, self.s.m.i32(0));
        Some((self.s.m.cmp(c, pred::EQ, flat, zero), out))
    }

    /// LDS (thread-group shared memory) and `ds_swizzle`.
    fn ds(&mut self, inst: &Inst, b: usize, i: usize) -> Result<(), Why> {
        let Fields::Ds {
            dst,
            addr,
            data,
            offset0,
            offset1,
            gds,
        } = &inst.fields
        else {
            unreachable!()
        };
        if *gds {
            return Err("GDS");
        }
        let name = inst.name();
        // Lanes past a DispatchX count neither read nor write LDS; a swizzle or
        // permute moves registers only, under its own guard.
        let guard = if name == "ds_swizzle_b32" || name.contains("permute") {
            self.guard(b, i)?
        } else {
            self.effect_guard(b, i)?
        };
        let c = self.cur;
        let offset = u32::from(*offset0) | u32::from(*offset1) << 8;
        let dst_reg = match dst {
            Some(Operand::Vector { reg, .. }) => Some(*reg),
            _ => None,
        };
        if name == "ds_swizzle_b32" {
            // Bit 15 set: each lane of a quad picks a lane of it; else lanes
            // of each group of 32 combine their index with and/or/xor masks.
            let quad = offset & 0x8000 != 0
                || offset & 0x1C == 0x1C && offset & 0x380 == 0 && offset >> 10 & 0x1F < 4;
            // Mesh: host quads are threads 4n..4n+3 of a 1D group, as the
            // console's, so quad-local swizzles read through quad operations.
            let mesh_quad = self.s.mesh.is_some() && quad;
            if !mesh_quad {
                self.cross_lane(quad)?;
            }
            // The source sits in the address field.
            let x = self.vgprs(inst, addr.as_ref().ok_or("a swizzle source")?, 1)?[0];
            let lane = self.lane_index();
            let k = |l: &mut Self, v: u32| l.s.m.i32(v);
            let src = if offset & 0x8000 != 0 {
                let (three, one) = (k(self, 3), k(self, 1));
                let sel = self.s.m.bin(c, Bin::And, lane, three);
                let sh = self.s.m.bin(c, Bin::Shl, sel, one);
                let pattern = k(self, offset & 0xFF);
                let pick = self.s.m.bin(c, Bin::LShr, pattern, sh);
                let pick = self.s.m.bin(c, Bin::And, pick, three);
                let not3 = k(self, !3);
                let base = self.s.m.bin(c, Bin::And, lane, not3);
                self.s.m.bin(c, Bin::Or, base, pick)
            } else {
                let and = k(self, offset & 0x1F | !0x1F);
                let or = k(self, offset >> 5 & 0x1F);
                let xor = k(self, offset >> 10 & 0x1F);
                let t = self.s.m.bin(c, Bin::And, lane, and);
                let t = self.s.m.bin(c, Bin::Or, t, or);
                self.s.m.bin(c, Bin::Xor, t, xor)
            };
            let quad_lanes = self.helpers_read(quad).then(|| {
                if offset & 0x8000 != 0 {
                    [0, 1, 2, 3].map(|i| (offset >> (2 * i) & 3) as u8)
                } else {
                    [0, 1, 2, 3].map(|i| ((i & offset | offset >> 5 & 3) ^ offset >> 10 & 3) as u8 & 3)
                }
            });
            let src_ok = self.src_lane_active(src, guard, mesh_quad, quad_lanes);
            let mut r = if mesh_quad {
                self.quad_pick(x, src)
            } else if let Some(lanes) = quad_lanes {
                self.quad_read(x, lanes)
            } else {
                let safe_src = match src_ok {
                    Some(ok) => self.s.m.select(c, ok, src, lane),
                    None => src,
                };
                self.read_lane(x, safe_src)
            };
            if let Some(ok) = src_ok {
                let zero = k(self, 0);
                r = self.s.m.select(c, ok, r, zero);
            }
            let reg = dst_reg.ok_or("a swizzle result")?;
            self.write(inst, Reg::V(reg), r, guard);
            return Ok(());
        }
        if name == "ds_bpermute_b32" {
            // RDNA2 ISA section 10.4.4: gather within the caller's 32-lane half.
            // An inactive source yields zero.
            self.cross_lane(false)?;
            let at = self.vgprs(inst, addr.as_ref().ok_or("a permute address")?, 1)?[0];
            let x = self.vgprs(inst, data.first().ok_or("a permute source")?, 1)?[0];
            let o = self.s.m.i32(offset);
            let at = self.s.m.bin(c, Bin::Add, at, o);
            let two = self.s.m.i32(2);
            let src = self.s.m.bin(c, Bin::LShr, at, two);
            let mask = self.s.m.i32(31);
            let local = self.s.m.bin(c, Bin::And, src, mask);
            let lane = self.lane_index();
            let zero = self.s.m.i32(0);
            let live = guard.unwrap_or_else(|| self.s.m.bool(true));
            let four = self.s.m.named_struct("dx.types.fouri32", vec![self.s.t.i32; 4]);
            let ballot = self.s.op(c, "waveActiveBallot", Attr::NoUnwind, four, 116, &[live]);
            let low = self.s.m.extract(c, ballot, 0);
            let (source, active) = if self.s.wave_size == Some(64) {
                let half_bit = self.s.m.i32(32);
                let half = self.s.m.bin(c, Bin::And, lane, half_bit);
                let upper = self.s.m.cmp(c, pred::NE, half, zero);
                let high = self.s.m.extract(c, ballot, 1);
                (
                    self.s.m.bin(c, Bin::Or, local, half),
                    self.s.m.select(c, upper, high, low),
                )
            } else {
                (local, low)
            };
            let one = self.s.m.i32(1);
            let bit = self.s.m.bin(c, Bin::Shl, one, local);
            let selected = self.s.m.bin(c, Bin::And, active, bit);
            let active = self.s.m.cmp(c, pred::NE, selected, zero);
            // WaveReadLaneAt requires an active source even when its result is discarded.
            let source = self.s.m.select(c, active, source, lane);
            let value = self.read_lane(x, source);
            let r = self.s.m.select(c, active, value, zero);
            let reg = dst_reg.ok_or("a permute result")?;
            self.write(inst, Reg::V(reg), r, guard);
            return Ok(());
        }
        if self.s.lds_dwords == 0 {
            return Err("LDS the program does not allocate");
        }
        let a = self.vgprs(inst, addr.as_ref().ok_or("an LDS address")?, 1)?[0];
        // shortcut: LDS addresses are taken as dword-aligned.
        // Outside the program's shared memory the console reads 0 and drops writes; group-shared
        // memory of the host is undefined there (and behind the program's dwords lie ours).
        // So: the dword's place, and whether it is inside (`None`: not asked; the place is then
        // taken as inside, as before 2026-11-27, `VICTORY_LDS_BOUNDS=0`). A place outside is
        // given as the last dword inside: reads of it are replaced by 0, writes left out.
        // Seen in `CS_SortRayTiles` (the cloud pass's sort of its ray tiles, 256 threads a group):
        // a counting sort over 256 bins in LDS, the bin a thread clears and reads addressed by
        // its number in the whole dispatch. Of the 32 groups dispatched only the first has
        // entries of its own to sort; the 31 others clear and read at up to 32 KiB behind their
        // 2.5 KiB.
        // (The squares of clear sky that show in clouds for a second or two after a cut are not
        // this: they were there with and without the bounds, captures cloud3 and cloud4 of
        // 2026-11-27. The list those captures hold, 7,200 dwords, is two lists of 3,600 one
        // behind the other, the tiles with cloud in them and those without; all 3,680 tiles of
        // the frame were in it once each in cloud4.)
        let limit = if lds_bounds() && !(self.s.mesh.is_some() && lds_mesh_free()) {
            CLAMPED.set(CLAMPED.get() + 1);
            CLAMPED_MESH.set(self.s.mesh.is_some());
            self.s.title_lds_dwords
        } else {
            0
        };
        let dword_idx = |l: &mut Self, bytes: u32| -> (V, Option<V>) {
            let c = l.cur;
            let o = l.s.m.i32(bytes);
            let at = l.s.m.bin(c, Bin::Add, a, o);
            let two = l.s.m.i32(2);
            let index = l.s.m.bin(c, Bin::LShr, at, two);
            if limit == 0 {
                return (index, None);
            }
            let end = l.s.m.i32(limit);
            let inside = l.s.m.cmp(c, pred::IULT, index, end);
            (index, Some(inside))
        };
        let dword = |l: &mut Self, bytes: u32| -> (V, Option<V>) {
            let (index, inside) = dword_idx(l, bytes);
            let c = l.cur;
            let lds = l.s.lds();
            let Some(inside) = inside else {
                return (l.s.m.element(c, lds, index), None);
            };
            let last = l.s.m.i32(limit - 1);
            let index = l.s.m.select(c, inside, index, last);
            (l.s.m.element(c, lds, index), Some(inside))
        };
        // (a guard and "inside" together; what a read gives outside)
        let both = |l: &mut Self, guard: Option<V>, inside: Option<V>| -> Option<V> {
            match (guard, inside) {
                (Some(g), Some(i)) => Some(l.s.m.bin(l.cur, Bin::And, g, i)),
                (g, None) => g,
                (None, i) => i,
            }
        };
        let read = |l: &mut Self, x: V, inside: Option<V>| -> V {
            match inside {
                Some(i) => {
                    let zero = l.s.m.i32(0);
                    l.s.m.select(l.cur, i, x, zero)
                }
                None => x,
            }
        };
        let width = |n: &str| match n.rsplit('_').next() {
            Some("b64") => 2,
            Some("b96") => 3,
            Some("b128") => 4,
            _ => 1,
        };
        // (byte offset, dwords) per element; read2/write2 scale their two
        // offsets by the element size (×64 for st64).
        let pair = |n: &str| -> Vec<(u32, u32)> {
            let w = width(n);
            let scale = 4 * w * if n.contains("st64") { 64 } else { 1 };
            vec![
                (u32::from(*offset0) * scale, w),
                (u32::from(*offset1) * scale, w),
            ]
        };
        // Bytes and halves: the dword holding them, and their bit position
        // in it (naturally aligned, so they never straddle dwords).
        // `_d16` reads fill a register's low half (`_d16_hi` its high half)
        // and keep the other; `_d16_hi` writes take the data's high half.
        let base = name.trim_end_matches("_hi").trim_end_matches("_d16");
        let sub = match base {
            "ds_read_u8" | "ds_read_i8" | "ds_write_b8" => Some(8u32),
            "ds_read_u16" | "ds_read_i16" | "ds_write_b16" => Some(16),
            _ => None,
        };
        let sub = sub.filter(|_| {
            base == name
                || name.ends_with("_d16") && base.starts_with("ds_read")
                || name.ends_with("_d16_hi")
        });
        if let Some(bits) = sub {
            let o = self.s.m.i32(offset);
            let at = self.s.m.bin(c, Bin::Add, a, o);
            let three = self.s.m.i32(3);
            let byte = self.s.m.bin(c, Bin::And, at, three);
            let sh = self.s.m.bin(c, Bin::Shl, byte, three);
            let mask = self.s.m.i32((1u32 << bits) - 1);
            if name.starts_with("ds_read") {
                let (p, inside) = dword(self, offset);
                let reg = dst_reg.ok_or("an LDS read result")?;
                let w = self.s.m.load(c, p);
                let w = read(self, w, inside);
                let x = self.s.m.bin(c, Bin::LShr, w, sh);
                let x = if base.contains("_i") {
                    let k = self.s.m.i32(32 - bits);
                    let x = self.s.m.bin(c, Bin::Shl, x, k);
                    self.s.m.bin(c, Bin::AShr, x, k)
                } else {
                    self.s.m.bin(c, Bin::And, x, mask)
                };
                let x = if base == name {
                    x
                } else {
                    let old = match inst.read(Reg::V(reg)) {
                        Some(v) => self.kept_half(v)?,
                        None => self.s.m.i32(0),
                    };
                    let half = self.s.m.i32(0xFFFF);
                    let x = self.s.m.bin(c, Bin::And, x, half);
                    let (x, keep) = if name.ends_with("_hi") {
                        let k16 = self.s.m.i32(16);
                        (self.s.m.bin(c, Bin::Shl, x, k16), half)
                    } else {
                        (x, self.s.m.i32(0xFFFF_0000))
                    };
                    let old = self.s.m.bin(c, Bin::And, old, keep);
                    self.s.m.bin(c, Bin::Or, old, x)
                };
                self.write(inst, Reg::V(reg), x, guard);
            } else {
                // Clear, then set: two atomics, so lanes writing other
                // bytes of the dword keep theirs.
                let mut x = self.vgprs(inst, data.first().ok_or("an LDS write")?, 1)?[0];
                if name != base {
                    // The data's high half.
                    let k16 = self.s.m.i32(16);
                    x = self.s.m.bin(c, Bin::LShr, x, k16);
                }
                let x = self.s.m.bin(c, Bin::And, x, mask);
                let x = self.s.m.bin(c, Bin::Shl, x, sh);
                let m = self.s.m.bin(c, Bin::Shl, mask, sh);
                let ones = self.s.m.i32(u32::MAX);
                let keep = self.s.m.bin(c, Bin::Xor, m, ones);
                use super::bitcode::Rmw;
                let (index, inside) = dword_idx(self, offset);
                let guard = both(self, guard, inside);
                let at = self.begin_guarded(guard);
                let lds = self.s.lds();
                let p = self.s.m.element(self.cur, lds, index);
                self.s.m.atomic(self.cur, Rmw::And, p, keep);
                self.s.m.atomic(self.cur, Rmw::Or, p, x);
                self.end_guarded(at, &[]);
            }
            return Ok(());
        }
        if let Some(rest) = name.strip_prefix("ds_read") {
            let elements = if rest.starts_with('2') {
                pair(name)
            } else if matches!(rest, "_b32" | "_b64" | "_b96" | "_b128") {
                vec![(offset, width(name))]
            } else {
                return Err("an LDS read of bytes or halves");
            };
            let reg = dst_reg.ok_or("an LDS read result")?;
            let mut n = 0;
            for (off, w) in elements {
                for k in 0..w {
                    let (p, inside) = dword(self, off + 4 * k);
                    let x = self.s.m.load(self.cur, p);
                    let x = read(self, x, inside);
                    self.write(inst, Reg::V(reg + n), x, guard);
                    n += 1;
                }
            }
            return Ok(());
        }
        if let Some(rest) = name.strip_prefix("ds_write") {
            let elements = if rest.starts_with('2') {
                pair(name)
            } else if matches!(rest, "_b32" | "_b64" | "_b96" | "_b128") {
                vec![(offset, width(name))]
            } else {
                return Err("an LDS write of bytes or halves");
            };
            if let Some((first, constants)) = self.first_thread_init(b, i, addr.as_ref(), data, &elements) {
                // The group's first thread sets shared memory up, whether its lane runs or not.
                let at = self.begin_guarded(Some(first));
                for (bytes, x) in constants {
                    let (index, x) = (self.s.m.i32(bytes / 4), self.s.m.i32(x));
                    let lds = self.s.lds();
                    let ptr = self.s.m.element(self.cur, lds, index);
                    self.s.m.store(self.cur, ptr, x);
                }
                self.end_guarded(at, &[]);
                return Ok(());
            }
            let mut stores = Vec::new();
            for (e, (off, w)) in elements.into_iter().enumerate() {
                let vals = self.vgprs(inst, data.get(e).ok_or("an LDS write")?, w as u8)?;
                for (k, x) in vals.into_iter().enumerate() {
                    stores.push((off + 4 * k as u32, x));
                }
            }
            let at = self.begin_guarded(guard);
            let lds = self.s.lds();
            for (off, x) in stores {
                let (index, inside) = dword_idx(self, off);
                let here = self.begin_guarded(inside);
                let p = self.s.m.element(self.cur, lds, index);
                self.s.m.store(self.cur, p, x);
                self.end_guarded(here, &[]);
            }
            self.end_guarded(at, &[]);
            return Ok(());
        }
        // Atomics: the old value returns with `_rtn`.
        let op = name
            .strip_prefix("ds_")
            .map(|n| n.replace("_rtn", ""))
            .ok_or("an LDS operation")?;
        use super::bitcode::Rmw;
        let rmw = match op.as_str() {
            "add_u32" => Some(Rmw::Add),
            // (a compare-exchange loop below: the card's compiler refuses an atomic
            // subtraction on LDS, and an addition of the negated data too)
            "sub_u32" => None,
            "and_b32" => Some(Rmw::And),
            "or_b32" => Some(Rmw::Or),
            "xor_b32" => Some(Rmw::Xor),
            "min_i32" => Some(Rmw::Min),
            "max_i32" => Some(Rmw::Max),
            "min_u32" => Some(Rmw::UMin),
            "max_u32" => Some(Rmw::UMax),
            "wrxchg_b32" => Some(Rmw::Xchg),
            "cmpst_b32" | "max_f32" | "min_f32" => None,
            _ => return Err("an LDS operation"),
        };
        let v0 = self.vgprs(inst, data.first().ok_or("an LDS atomic")?, 1)?[0];
        let v1 = match data.get(1) {
            Some(d) => Some(self.vgprs(inst, d, 1)?[0]),
            None => None,
        };
        let old_reg = dst_reg.and_then(|r| inst.read(Reg::V(r)).map(|v| (r, v)));
        let outside = match old_reg {
            Some((_, v)) => self.i32_of(v).unwrap_or(self.s.m.i32(0)),
            None => self.s.m.i32(0),
        };
        let (index, inside) = dword_idx(self, offset);
        // (outside the memory nothing is done; a lane that runs gets 0 back, as a read does)
        let outside = match inside {
            Some(i) => {
                let zero = self.s.m.i32(0);
                let missed = match guard {
                    Some(g) => self.s.m.select(self.cur, g, zero, outside),
                    None => zero,
                };
                self.s.m.select(self.cur, i, outside, missed)
            }
            None => outside,
        };
        let guard = both(self, guard, inside);
        let lds = self.s.lds();
        if let Some(max) = match op.as_str() {
            "max_f32" => Some(true),
            "min_f32" => Some(false),
            _ => None,
        } {
            let at = self.begin_guarded(guard);
            let p = self.s.m.element(self.cur, lds, index);
            let r = self.lds_float_min_max(p, v0, max);
            let r = self.end_guarded(at, &[(r, outside)])[0];
            if let Some(reg) = dst_reg {
                self.write(inst, Reg::V(reg), r, None);
            }
            return Ok(());
        }
        let at = self.begin_guarded(guard);
        let p = self.s.m.element(self.cur, lds, index);
        let r = match rmw {
            None if op == "sub_u32" => self.lds_sub(p, v0),
            Some(op) => self.s.m.atomic(self.cur, op, p, v0),
            // Compare with data0, store data1.
            None => self
                .s
                .m
                .cmpxchg(self.cur, p, v0, v1.ok_or("an LDS compare")?),
        };
        let r = self.end_guarded(at, &[(r, outside)])[0];
        if let Some(reg) = dst_reg {
            self.write(inst, Reg::V(reg), r, None);
        }
        Ok(())
    }

    /// `ds_max_f32` (`max`) or `ds_min_f32` on the LDS dword at `p` with
    /// the float bits `data`; the old bits return.
    ///
    /// DXIL has no float atomics on group-shared memory, so this is a
    /// compare-exchange loop around [`Lower::lds_float_pick`], which gives
    /// what RDNA2 writes (measured on gfx1036, reported on the pull
    /// request): an sNaN, data first, then memory, is written quieted;
    /// otherwise a NaN loses to a number (two quiet NaNs give the data);
    /// numbers compare as floats with -0 below +0.
    // shortcut: f32 denormals compare as kept; with the console's MODE
    // flushing them they would order as ±0 first (MODE is not modelled).
    fn lds_float_min_max(&mut self, p: V, data: V, max: bool) -> V {
        let pre = self.cur;
        let init = self.s.m.load(pre, p);
        let (lp, exit) = (self.s.m.new_block(), self.s.m.new_block());
        self.s.m.terminate(pre, Term::Br(lp));
        let i32t = self.s.t.i32;
        let old = self.s.m.phi(lp, i32t);
        self.cur = lp;
        let new = self.lds_float_pick(old, data, max);
        let prev = self.s.m.cmpxchg(lp, p, old, new);
        let done = self.s.m.cmp(lp, pred::EQ, prev, old);
        self.s.m.set_phi(old, vec![(init, pre), (prev, lp)]);
        self.s.m.terminate(lp, Term::CondBr(done, exit, lp));
        self.cur = exit;
        old
    }

    /// What `ds_max_f32` (`max`) or `ds_min_f32` writes over the dword
    /// `mem` with `data` (float bits; see [`Lower::lds_float_min_max`]).
    fn lds_float_pick(&mut self, mem: V, data: V, max: bool) -> V {
        let c = self.cur;
        let k = |l: &mut Self, v: u32| l.s.m.i32(v);
        let (abs_mask, inf, quiet, zero) = (
            k(self, 0x7FFF_FFFF),
            k(self, 0x7F80_0000),
            k(self, 0x40_0000),
            k(self, 0),
        );
        let nan = |l: &mut Self, x: V| {
            let m = l.s.m.bin(c, Bin::And, x, abs_mask);
            l.s.m.cmp(c, pred::IUGT, m, inf)
        };
        let snan = |l: &mut Self, x: V| {
            let n = nan(l, x);
            let q = l.s.m.bin(c, Bin::And, x, quiet);
            let sig = l.s.m.cmp(c, pred::EQ, q, zero);
            l.s.m.bin(c, Bin::And, n, sig)
        };
        // A total order of the numbers as signed integers, -0 below +0:
        // negative floats' magnitude bits reversed.
        let key = |l: &mut Self, x: V| {
            let k31 = l.s.m.i32(31);
            let sign = l.s.m.bin(c, Bin::AShr, x, k31);
            let flip = l.s.m.bin(c, Bin::And, sign, abs_mask);
            l.s.m.bin(c, Bin::Xor, x, flip)
        };
        let (dk, mk) = (key(self, data), key(self, mem));
        let take = self
            .s
            .m
            .cmp(c, if max { pred::SGT } else { pred::SLT }, dk, mk);
        let r = self.s.m.select(c, take, data, mem);
        let (dn, mn) = (nan(self, data), nan(self, mem));
        // One NaN: the number; two quiet NaNs: the data.
        let r = self.s.m.select(c, mn, data, r);
        let both = self.s.m.bin(c, Bin::And, dn, mn);
        let only_data = {
            let t = self.s.m.bool(true);
            let not_both = self.s.m.bin(c, Bin::Xor, both, t);
            self.s.m.bin(c, Bin::And, dn, not_both)
        };
        let r = self.s.m.select(c, only_data, mem, r);
        // Signalling NaNs win, quieted: the data's first.
        let qm = self.s.m.bin(c, Bin::Or, mem, quiet);
        let sm = snan(self, mem);
        let r = self.s.m.select(c, sm, qm, r);
        let qd = self.s.m.bin(c, Bin::Or, data, quiet);
        let sd = snan(self, data);
        self.s.m.select(c, sd, qd, r)
    }

    // ---- instructions ----
    // ---- instructions ----

    fn inst(&mut self, b: usize, i: usize) -> Result<(), Stop> {
        let inst: &'a Inst = &self.x.p.blocks[b].insts[i];
        let offset = inst.machine.offset;
        if let Some(&val) = self.rq.dead_sites.get(&(b, i)) {
            let k = self.s.m.i32(val);
            for &(r, w) in &inst.writes {
                if !matches!(r, Reg::S(c) if c == EXEC || c == EXEC + 1) && r != Reg::Scc {
                    self.vals.insert(w, Val::I32(k));
                }
            }
            return Ok(());
        }
        if self.rq.attr_loads.contains_key(&(b, i)) {
            return self
                .emit_rq_attr_load(b, i)
                .map_err(|w| unsupported(offset, w));
        }
        let name = inst.name();
        self.local_ok = name.starts_with("s_bcnt1_i32_")
            || name.starts_with("s_ff1_i32_")
            || name.starts_with("v_mbcnt_");
        self.mask_ok = match self.mask_data {
            MaskData::Console => true,
            MaskData::Host => {
                name.starts_with("s_bcnt1_i32_")
                    || name.starts_with("s_ff1_i32_")
                    || name.starts_with("v_mbcnt_")
                    || matches!(
                        name,
                        "s_cmp_eq_u32" | "s_cmp_lg_u32" | "s_cmp_eq_u64" | "s_cmp_lg_u64"
                    )
            }
            // Mesh: only "do all lanes hold the first lane's value?" (`uniform_test`), which
            // each host wave answers for itself.
            MaskData::None => self.uniform_test(inst),
        };
        if self.pairs.is_some() && self.mask_ok && reads_mask_as_data(self.x.st, inst) {
            self.exchange_first(inst);
        }
        let effect = has_memory_or_export_side_effect(inst) || name == "s_barrier";
        if self.split_lds
            && matches!(inst.fields, Fields::Ds { .. })
            && !(name.starts_with("ds_swizzle") || name.contains("permute"))
        {
            let run = if name.starts_with("ds_read") {
                LdsRun::Read
            } else if let Some((tag, k)) = self.const_ds_write(inst, b, i) {
                LdsRun::ConstWrite(tag, k)
            } else {
                LdsRun::Write
            };
            let write = run != LdsRun::Read;
            if self.lds_unordered.contains(&(b, i)) {
                if write {
                    self.lds_run = None;
                }
            } else if self.lds_looped.contains(&(b, i)) {
                // (in a loop the host waves take each on its own: a fence, no wait)
                let (fence, void) = (self.s.m.i32(8), self.s.t.void);
                self.s.op(self.cur, "barrier", Attr::NoDuplicate, void, 80, &[fence]);
                if write {
                    self.lds_run = None;
                }
            } else if self.lds_meet.as_ref().is_none_or(|(all, _)| all[b]) {
                // Consecutive reads in one block already saw prior writes at the first read.
                // Consecutive writes of the exact same constant (e.g. unrolled LDS zero-init)
                // have no WAW value hazard regardless of half-wave execution order, and any
                // prior read/write was already ordered by the first write's meeting.
                let owed = match (run, self.lds_run) {
                    (LdsRun::Read, Some(LdsRun::Read)) => false,
                    (LdsRun::ConstWrite(t1, k1), Some(LdsRun::ConstWrite(t2, k2))) if t1 == t2 && k1 == k2 => false,
                    _ => true,
                };
                if self.half_meet {
                    if owed {
                        if !self.reached_by_group() && self.both_halves(self.cur_ir) {
                            if write {
                                self.lds_writes += 1;
                            } else {
                                self.lds_reads += 1;
                            }
                        }
                        let prev = self.cur;
                        self.cur = self.order_waves(prev, self.reached_by_group());
                        if prev == self.spine_block {
                            self.spine_block = self.cur;
                        }
                    }
                    self.lds_run = Some(run);
                } else {
                    if owed {
                        self.lds_meeting();
                    }
                    self.lds_run = Some(run);
                }
            }
        }
        // The structure builder's threads take turns through atomics (a tree
        // built from its leaves up): what one wrote before its atomic is
        // seen by the thread that comes after it. The console's program
        // waits for its writes there, and those waits are not in the code
        // here (after beloooo's 72e748ea, VIctory-Belobug-AMD).
        let ordered = (name.starts_with("buffer_atomic") || name.starts_with("global_atomic"))
            && crate::spill::is_spilled(self.x.native)
            && super::builder_fences();
        if ordered {
            self.memory_fence();
        }
        let r = match &inst.fields {
            Fields::Sop { .. } => self.sop(inst),
            Fields::Sopp { .. } if name == "s_barrier" && self.no_barrier.contains(&b) => Ok(()),
            Fields::Sopp { .. } if name == "s_barrier" => {
                self.lds_run = None;
                // Thread-group sync with a shared-memory fence, adding a global
                // UAV fence (bit 2) only when a UAV write can reach this
                // barrier AND a global/buffer/image access can follow it.
                let needs_uav_fence = self.uav_barriers.contains(&(b, i));
                let mut mode = if needs_uav_fence { 1 | 2 | 8 } else { 1 | 8 };
                // Without the wait for the group (bit 0) where not every
                // lane arrives, or where the switch says so.
                let waits = match super::group_sync() {
                    0 => false,
                    1 => !self.fence_only.contains(&b),
                    _ => true,
                };
                if !waits {
                    mode &= !1;
                }
                if waits && self.half_meet && !self.reached_by_group() {
                    if needs_uav_fence {
                        self.memory_fence();
                    }
                    let prev = self.cur;
                    self.cur = self.order_waves(prev, false);
                    if prev == self.spine_block {
                        self.spine_block = self.cur;
                    }
                } else {
                    let mode = self.s.m.i32(mode);
                    let void = self.s.t.void;
                    self.s
                        .op(self.cur, "barrier", Attr::NoDuplicate, void, 80, &[mode]);
                    if waits {
                        self.group_barriers += 1;
                    }
                }
                Ok(())
            }
            Fields::Sopp { imm }
                if name == "s_sendmsg"
                    && (imm & 0xF) == GS_ALLOC_REQ
                    && self.mesh_alloc_site == Some((b, i)) =>
            {
                self.mesh_alloc_req(inst)
            }
            Fields::Sopp { .. } => Ok(()),
            Fields::Smem { .. } => self.smem(inst, (b, i)),
            Fields::Valu(_) if name.starts_with("v_interp_") => self.interp(inst, (b, i)),
            Fields::Valu(_) => self.valu(inst, b, i),
            Fields::Vintrp { .. } => self.interp(inst, (b, i)),
            // The ray and node test. A failure is a refusal at once: an
            // instruction without a side effect otherwise only stops the
            // program where its results are needed, and two trace programs
            // came out without their test that way.
            Fields::Image { .. } if name.starts_with("image_bvh") => {
                return self
                    .bvh(inst, b, i)
                    .map_err(|why| unsupported(offset, why));
            }
            Fields::Image { .. } => {
                let done = self.image(inst, b, i);
                // After the instruction: `image` emits into the block it
                // began in, and a mark branches.
                for h in std::mem::take(&mut self.pending_marks) {
                    self.mark_sampled(h);
                }
                done
            }
            Fields::Buffer { .. } => self.buffer(inst, b, i),
            Fields::Exp { .. } => self.export(b, i),
            Fields::Ds { .. } => self.ds(inst, b, i),
            Fields::Flat { .. } if name.starts_with("global_") => self.flat(inst, b, i),
            Fields::Flat { .. } => Err("flat memory"),
        };
        if ordered && r.is_ok() {
            self.memory_fence();
        }
        match r {
            Ok(()) => Ok(()),
            Err(why) if effect => Err(unsupported(offset, why)),
            Err(why) => {
                for &(_, v) in &inst.writes {
                    self.vals.insert(v, Val::Missing(why));
                }
                Ok(())
            }
        }
    }

    /// Writes to buffers made before are seen, by every group, before those made after.
    fn memory_fence(&mut self) {
        let (mode, void) = (self.s.m.i32(2), self.s.t.void);
        self.s.op(self.cur, "barrier", Attr::NoDuplicate, void, 80, &[mode]);
    }

    /// Resolves a VGPR SSA value used at `(b, i)` to a compile-time 32-bit constant
    /// for all lanes that pass `(b, i)`'s guard. Handles both unguarded bitcode
    /// constants and `v_mov_b32` constants wrapped in an identical lane guard.
    fn const_vgpr_bits(&self, ssa: Value, b: usize, i: usize) -> Option<u32> {
        if let Some(&Val::I32(v)) = self.vals.get(&ssa)
            && let Some(bits) = self
                .s
                .m
                .int_value(v)
                .map(|x| x as u32)
                .or_else(|| self.s.m.float_k(v))
        {
            return Some(bits);
        }
        let def_b = *self.def_block.get(&ssa)?;
        let (def_i, def_inst) = self.x.p.blocks[def_b]
            .insts
            .iter()
            .enumerate()
            .find(|(_, j)| j.writes.iter().any(|w| w.1 == ssa))?;
        let def_g = self.x.st.guards[def_b][def_i];
        let cur_g = self.x.st.guards[b][i];
        if def_g.is_some() && def_g != cur_g {
            return None;
        }
        let Fields::Valu(f) = &def_inst.fields else {
            return None;
        };
        let plain = def_inst.name() == "v_mov_b32"
            && f.abs == 0
            && f.neg == 0
            && !f.clamp
            && f.omod == 0
            && f.opsel == 0
            && f.sdwa.is_none()
            && f.dpp.is_none();
        if !plain {
            return None;
        }
        match f.src.first()? {
            Operand::Const(c) => crate::resource::inline(*c),
            Operand::Literal(k) => Some(*k),
            Operand::Scalar { code, .. } => {
                let s_ssa = def_inst.read(Reg::S(*code))?;
                let Val::I32(v) = *self.vals.get(&s_ssa)? else {
                    return None;
                };
                self.s
                    .m
                    .int_value(v)
                    .map(|x| x as u32)
                    .or_else(|| self.s.m.float_k(v))
            }
            _ => None,
        }
    }

    /// If `inst` is a plain `ds_write*` whose data operands are all the exact same
    /// compile-time constant, returns `(tag, k)` suitable for [`LdsRun::ConstWrite`]:
    /// `(0, 0)` when every written byte is zero (any width), or `(4, k)` when every
    /// written 32-bit dword equals the same non-zero constant `k`.
    fn const_ds_write(&self, inst: &Inst, b: usize, i: usize) -> Option<(u8, u32)> {
        let Fields::Ds { data, gds: false, .. } = &inst.fields else {
            return None;
        };
        let (elems, dwords, tag) = match inst.name() {
            "ds_write_b8" | "ds_write_b8_d16_hi" => (1usize, 1u8, 1u8),
            "ds_write_b16" | "ds_write_b16_d16_hi" => (1, 1, 2),
            "ds_write_b32" => (1, 1, 4),
            "ds_write2_b32" | "ds_write2st64_b32" => (2, 1, 4),
            "ds_write_b64" => (1, 2, 4),
            "ds_write2_b64" | "ds_write2st64_b64" => (2, 2, 4),
            "ds_write_b96" => (1, 3, 4),
            "ds_write_b128" => (1, 4, 4),
            _ => return None,
        };
        let mut common: Option<u32> = None;
        for e in 0..elems {
            let Operand::Vector { reg, .. } = data.get(e)? else {
                return None;
            };
            for k in 0..dwords {
                let ssa = inst.read(Reg::V(reg.checked_add(u16::from(k))?))?;
                let bits = self.const_vgpr_bits(ssa, b, i)?;
                match common {
                    None => common = Some(bits),
                    Some(prev) if prev == bits => {}
                    Some(_) => return None,
                }
            }
        }
        let bits = common?;
        if bits == 0 {
            Some((0, 0))
        } else if tag == 4 {
            Some((4, bits))
        } else {
            None
        }
    }

    /// The two host waves of a console wave meet (a group barrier with a shared-memory
    /// fence): LDS writes before are seen by reads after.
    fn lds_meeting(&mut self) {
        if self.half_meet {
            let prev = self.cur;
            self.cur = self.order_waves(prev, self.reached_by_group());
            if prev == self.spine_block {
                self.spine_block = self.cur;
            }
        } else if self.pairs.is_some()
            && !self.had_pair_meet
            && self.group_blocks.as_ref().is_some_and(|g| g.get(self.cur_ir).copied().unwrap_or(false))
        {
            // Every thread of the group reaches this block exactly once (no divergent branch
            // or cycle surrounds it) and no earlier `meet_pair()` could have early-returned
            // on poll expiry, so one hardware group barrier orders LDS across both halves
            // without a pair-meeting spin loop or LDS counter atomics.
            self.lds_run = None;
            let c = self.cur;
            self.group_sync(c);
        } else {
            self.meet();
        }
    }

    /// Whether `v` is a register no program reads as a number: a descriptor dword without
    /// a host value ([`Self::stale`]), a lane mask's dword (outside compute, where a ballot
    /// gives the mask as data), or a join of only such values. Compiled code joins numbers
    /// with numbers: where one of these meets numbers at a join, the register is dead on
    /// that path (a variable set in one arm of a branch, its use behind a flag kept in a
    /// VGPR).
    fn dead(&self, v: Value, seen: &mut Vec<Value>) -> bool {
        if self.stale.contains(&v) {
            return true;
        }
        let st = self.x.st;
        if self.mask_data != MaskData::Console
            && (st.masks.contains_key(&v) || st.highs.contains_key(&v))
        {
            return true;
        }
        let Some(&(b, i)) = self.phi_at.get(&v) else {
            return false;
        };
        if seen.contains(&v) {
            return true;
        }
        seen.push(v);
        self.x.p.blocks[b].phis[i]
            .args
            .iter()
            .all(|&a| self.dead(a, seen))
    }

    /// `s_bcnt1_i32_b*` of the lanes that differ from the first lane's value:
    /// `v_readfirstlane_b32 s, v`, `v_cmp_eq_u32 m, s, v`, `s_xor_b* d, m, exec`. The
    /// compiler tests a value for being the same in the whole wave this way, to take a
    /// scalar path; both paths give each lane the same result, so the lanes of a host
    /// wave may ask it of their own first lane, whatever the wave's size.
    fn uniform_test(&self, inst: &Inst) -> bool {
        let p = self.x.p;
        let writer = |v: Value| -> Option<&'a Inst> {
            let b = *self.def_block.get(&v)?;
            p.blocks[b]
                .insts
                .iter()
                .find(|i| i.writes.iter().any(|w| w.1 == v))
        };
        let scalar = |i: &Inst, op: &Operand| match *op {
            Operand::Scalar { code, .. } if code != NULL && code != EXEC => i.read(Reg::S(code)),
            _ => None,
        };
        if !inst.name().starts_with("s_bcnt1_i32_") {
            return false;
        }
        let Fields::Sop { src, .. } = &inst.fields else {
            return false;
        };
        let Some(xor) = src.first().and_then(|o| scalar(inst, o)).and_then(writer) else {
            return false;
        };
        let Fields::Sop { src, .. } = &xor.fields else {
            return false;
        };
        if !matches!(xor.name(), "s_xor_b64" | "s_xor_b32")
            || !src
                .iter()
                .any(|o| matches!(o, Operand::Scalar { code: EXEC, .. }))
        {
            return false;
        }
        let Some(cmp) = src.iter().find_map(|o| scalar(xor, o)).and_then(writer) else {
            return false;
        };
        let Fields::Valu(f) = &cmp.fields else {
            return false;
        };
        if !matches!(cmp.name(), "v_cmp_eq_u32" | "v_cmp_eq_i32") || f.sdwa.is_some() || f.dpp.is_some() {
            return false;
        }
        let lanes = f.src.iter().find_map(|o| match *o {
            Operand::Vector { reg, .. } => cmp.read(Reg::V(reg)),
            _ => None,
        });
        let first = f.src.iter().find_map(|o| scalar(cmp, o)).and_then(writer);
        lanes.is_some()
            && first.is_some_and(|fl| {
                fl.name() == "v_readfirstlane_b32"
                    && matches!(&fl.fields, Fields::Valu(g)
                        if matches!(g.src.first(), Some(&Operand::Vector { reg, .. })
                            if fl.read(Reg::V(reg)) == lanes))
            })
    }

    fn is_mask(&self, v: Option<Value>) -> bool {
        v.is_some_and(|v| self.x.st.masks.contains_key(&v))
    }

    fn sop(&mut self, inst: &Inst) -> Result<(), Why> {
        let Fields::Sop { dst, src, imm } = &inst.fields else {
            unreachable!()
        };
        let name = inst.name();
        let scc = inst.write(Reg::Scc);
        let dst_code = match dst {
            Some(Operand::Scalar { code, .. }) => Some(*code),
            _ => None,
        };
        let lo = dst_code.and_then(|c| inst.write(Reg::S(c)));
        if inst.write(Reg::S(EXEC)).is_some() || self.is_mask(lo) {
            return Err(LANE_MASK);
        }
        if matches!(
            name,
            "s_setreg_imm32_b32" | "s_setreg_b32" | "s_swappc_b64" | "s_version"
        ) || name.starts_with("s_waitcnt")
        {
            // shortcut: the float MODE register is not modelled; s_swappc_b64 is the
            // vertex fetch call, whose results arrive as inputs.
            return Err("a register the emitter does not model");
        }
        if name == "s_getpc_b64" {
            // The address of the next instruction is no number the host has: tables in
            // the code are read by their tracked address. As a number the counter is
            // that instruction's offset in the code, so an address paths join before
            // one load is the byte in the code, whichever table each path took
            // (resource tracking gives such a join as the computed term, with no base).
            let z = self.s.m.i32(0);
            let at = self.s.m.i32(inst.machine.offset as u32 + 4);
            let hi = dst_code.and_then(|c| inst.write(Reg::S(c + 1)));
            self.set(lo, Val::I32(at));
            self.set(hi, Val::I32(z));
            return Ok(());
        }
        let c = self.cur;
        let src32 = |l: &mut Self, k: usize| -> Result<V, Why> {
            // SOPK arithmetic reads its destination as the first source.
            if k == 0 && matches!(name, "s_addk_i32" | "s_mulk_i32") {
                let d = dst.as_ref().ok_or("a missing operand")?;
                return l.operand(inst, d);
            }
            let op = src.get(k).ok_or("a missing operand")?;
            l.operand(inst, op)
        };
        let sext16 = |l: &mut Self| l.s.m.i32(i32::from(imm.unwrap_or(0) as i16) as u32);
        // Dword `h` of 64-bit source `k` (inline constants sign-extend).
        let half = |l: &mut Self, k: usize, h: u8| -> Result<V, Why> {
            match src.get(k) {
                Some(&Operand::Scalar { code, .. }) if code != NULL => {
                    let v = inst.read(Reg::S(code + h)).ok_or("an unread operand")?;
                    l.i32_of(v)
                }
                Some(op) if h == 0 => l.operand(inst, op),
                Some(Operand::Const(k)) => {
                    let x = crate::resource::inline(*k).ok_or("a special operand")?;
                    Ok(l.s.m.i32(if (x as i32) < 0 { u32::MAX } else { 0 }))
                }
                // Of a signed operand, a literal sign-extends too.
                Some(&Operand::Literal(x)) if name.ends_with("_i64") => {
                    Ok(l.s.m.i32(if (x as i32) < 0 { u32::MAX } else { 0 }))
                }
                _ => Ok(l.s.m.i32(0)),
            }
        };
        if let Some(op) = name.strip_prefix("s_bitcmp") {
            // SCC is whether bit src1 (mod 32, or mod 64 for the 64-bit form)
            // of src0 is clear (bitcmp0) or set (bitcmp1).
            let (bit, k31) = (src32(self, 1)?, self.s.m.i32(31));
            let idx = self.s.m.bin(c, Bin::And, bit, k31);
            let word = if op.ends_with("_b64") {
                let (a, b) = (half(self, 0, 0)?, half(self, 0, 1)?);
                let k32 = self.s.m.i32(32);
                let upper = self.s.m.bin(c, Bin::And, bit, k32);
                let z = self.s.m.i32(0);
                let upper = self.s.m.cmp(c, pred::NE, upper, z);
                self.s.m.select(c, upper, b, a)
            } else {
                src32(self, 0)?
            };
            let shifted = self.s.m.bin(c, Bin::LShr, word, idx);
            let one = self.s.m.i32(1);
            let tested = self.s.m.bin(c, Bin::And, shifted, one);
            let want = self.s.m.i32(u32::from(op.starts_with('1')));
            let r = self.s.m.cmp(c, pred::EQ, tested, want);
            self.set(scc, Val::Bit(r));
            return Ok(());
        }
        if let Some(op) = name.strip_prefix("s_cmp_").filter(|o| o.ends_with("_u64")) {
            // eq and lg only: both dwords.
            let mut r = None;
            for h in 0..2 {
                let (a, b) = (half(self, 0, h)?, half(self, 1, h)?);
                let e = self.s.m.cmp(c, pred::EQ, a, b);
                r = Some(match r {
                    Some(x) => self.s.m.bin(c, Bin::And, x, e),
                    None => e,
                });
            }
            let mut r = r.expect("two dwords");
            if op.starts_with("lg") {
                let t = self.s.m.bool(true);
                r = self.s.m.bin(c, Bin::Xor, r, t);
            }
            self.set(scc, Val::Bit(r));
            return Ok(());
        }
        if let Some(op) = name.strip_prefix("s_cmp_").or(name.strip_prefix("s_cmpk_")) {
            let (a, b) = if name.starts_with("s_cmpk_") {
                let b = if op.ends_with("_i32") {
                    sext16(self)
                } else {
                    self.s.m.i32(u32::from(imm.unwrap_or(0)))
                };
                (src32(self, 0)?, b)
            } else {
                if op.ends_with("64") {
                    return Err("a 64-bit scalar compare");
                }
                (src32(self, 0)?, src32(self, 1)?)
            };
            let signed = op.ends_with("_i32");
            let p = match &op[..2] {
                "eq" => pred::EQ,
                "lg" => pred::NE,
                "gt" if signed => pred::SGT,
                "ge" if signed => pred::SGE,
                "lt" if signed => pred::SLT,
                "le" if signed => pred::SLE,
                "gt" => pred::IUGT,
                "ge" => pred::IUGE,
                "lt" => pred::IULT,
                "le" => pred::IULE,
                _ => return Err("a scalar compare"),
            };
            let r = self.s.m.cmp(c, p, a, b);
            self.set(scc, Val::Bit(r));
            return Ok(());
        }
        let wide = name.ends_with("_b64")
            || name.ends_with("_u64")
            || name.ends_with("_i64")
            || name == "s_bitreplicate_b64_b32";
        if wide {
            let hi = dst_code.and_then(|c| inst.write(Reg::S(c + 1)));
            let nonzero = |l: &mut Self, a: V, b: V| {
                let o = l.s.m.bin(c, Bin::Or, a, b);
                let z = l.s.m.i32(0);
                l.s.m.cmp(c, pred::NE, o, z)
            };
            return match name {
                "s_quadmask_b64" => {
                    let (a, b) = (half(self, 0, 0)?, half(self, 0, 1)?);
                    let low = self.quad_mask(a);
                    let high = self.quad_mask(b);
                    let k8 = self.s.m.i32(8);
                    let high = self.s.m.bin(c, Bin::Shl, high, k8);
                    let mask = self.s.m.bin(c, Bin::Or, low, high);
                    let zero = self.s.m.i32(0);
                    self.set(lo, Val::I32(mask));
                    self.set(hi, Val::I32(zero));
                    let nonzero = self.s.m.cmp(c, pred::NE, mask, zero);
                    self.set(scc, Val::Bit(nonzero));
                    Ok(())
                }
                "s_bitreplicate_b64_b32" => {
                    // Every bit of the source twice: bit i of it is bits 2i and
                    // 2i+1 of the result. Each 16-bit half is spread to the
                    // even bits of a dword, then doubled.
                    let a = src32(self, 0)?;
                    let mut halves = Vec::new();
                    for shift in [0, 16] {
                        let (k, m) = (self.s.m.i32(shift), self.s.m.i32(0xFFFF));
                        let x = self.s.m.bin(c, Bin::LShr, a, k);
                        let mut x = self.s.m.bin(c, Bin::And, x, m);
                        for (by, keep) in [(8, 0x00FF_00FF), (4, 0x0F0F_0F0F), (2, 0x3333_3333), (1, 0x5555_5555)] {
                            let (k, m) = (self.s.m.i32(by), self.s.m.i32(keep));
                            let up = self.s.m.bin(c, Bin::Shl, x, k);
                            let both = self.s.m.bin(c, Bin::Or, x, up);
                            x = self.s.m.bin(c, Bin::And, both, m);
                        }
                        let k1 = self.s.m.i32(1);
                        let up = self.s.m.bin(c, Bin::Shl, x, k1);
                        halves.push(self.s.m.bin(c, Bin::Or, x, up));
                    }
                    self.set(lo, Val::I32(halves[0]));
                    self.set(hi, Val::I32(halves[1]));
                    Ok(())
                }
                "s_bfm_b64" => {
                    // ((1 << src0[5:0]) - 1) << src1[5:0].
                    let (a, b) = (src32(self, 0)?, src32(self, 1)?);
                    let i64t = self.s.m.int(64);
                    self.s.flags |= flags::INT64;
                    let k63 = self.s.m.i32(63);
                    let a = self.s.m.bin(c, Bin::And, a, k63);
                    let b = self.s.m.bin(c, Bin::And, b, k63);
                    let a = self.s.m.cast(c, Cast::ZExt, a, i64t);
                    let b = self.s.m.cast(c, Cast::ZExt, b, i64t);
                    let one = self.s.m.int_const(i64t, 1);
                    let m = self.s.m.bin(c, Bin::Shl, one, a);
                    let m = self.s.m.bin(c, Bin::Sub, m, one);
                    let r = self.s.m.bin(c, Bin::Shl, m, b);
                    let k32 = self.s.m.int_const(i64t, 32);
                    let rl = self.s.m.cast(c, Cast::Trunc, r, self.s.t.i32);
                    let rh = self.s.m.bin(c, Bin::LShr, r, k32);
                    let rh = self.s.m.cast(c, Cast::Trunc, rh, self.s.t.i32);
                    self.set(lo, Val::I32(rl));
                    self.set(hi, Val::I32(rh));
                    Ok(())
                }
                "s_bcnt1_i32_b64" => {
                    let (a, b) = (half(self, 0, 0)?, half(self, 0, 1)?);
                    let i32t = self.s.t.i32;
                    let na = self
                        .s
                        .op(c, "unaryBits.i32", Attr::ReadNone, i32t, 31, &[a]);
                    let nb = self
                        .s
                        .op(c, "unaryBits.i32", Attr::ReadNone, i32t, 31, &[b]);
                    let r = self.s.m.bin(c, Bin::Add, na, nb);
                    self.set(lo, Val::I32(r));
                    let z = self.s.m.i32(0);
                    let s = self.s.m.cmp(c, pred::NE, r, z);
                    self.set(scc, Val::Bit(s));
                    Ok(())
                }
                "s_ff1_i32_b64" => {
                    // The lowest set bit; -1 for none (as DXIL's first bit low).
                    let (a, b) = (half(self, 0, 0)?, half(self, 0, 1)?);
                    let i32t = self.s.t.i32;
                    let fa = self
                        .s
                        .op(c, "unaryBits.i32", Attr::ReadNone, i32t, 32, &[a]);
                    let fb = self
                        .s
                        .op(c, "unaryBits.i32", Attr::ReadNone, i32t, 32, &[b]);
                    let (z, k32) = (self.s.m.i32(0), self.s.m.i32(32));
                    let fb32 = self.s.m.bin(c, Bin::Add, fb, k32);
                    let none = self.s.m.cmp(c, pred::EQ, b, z);
                    let fb = self.s.m.select(c, none, fb, fb32);
                    let low = self.s.m.cmp(c, pred::NE, a, z);
                    let r = self.s.m.select(c, low, fa, fb);
                    self.set(lo, Val::I32(r));
                    Ok(())
                }
                "s_and_b64" | "s_or_b64" | "s_xor_b64" | "s_andn2_b64" | "s_orn2_b64"
                | "s_nand_b64" | "s_nor_b64" | "s_xnor_b64" | "s_not_b64" => {
                    let ones = self.s.m.i32(u32::MAX);
                    let mut r = Vec::new();
                    for h in 0..2u8 {
                        let a = half(self, 0, h)?;
                        let x = if name == "s_not_b64" {
                            self.s.m.bin(c, Bin::Xor, a, ones)
                        } else {
                            let mut b = half(self, 1, h)?;
                            if name.contains("n2") {
                                b = self.s.m.bin(c, Bin::Xor, b, ones);
                            }
                            let op = match &name[2..5] {
                                "and" | "nan" => Bin::And,
                                "or_" | "orn" | "nor" => Bin::Or,
                                _ => Bin::Xor,
                            };
                            let x = self.s.m.bin(c, op, a, b);
                            if matches!(name, "s_nand_b64" | "s_nor_b64" | "s_xnor_b64") {
                                self.s.m.bin(c, Bin::Xor, x, ones)
                            } else {
                                x
                            }
                        };
                        r.push(x);
                    }
                    self.set(lo, Val::I32(r[0]));
                    self.set(hi, Val::I32(r[1]));
                    let s = nonzero(self, r[0], r[1]);
                    self.set(scc, Val::Bit(s));
                    Ok(())
                }
                "s_lshl_b64" | "s_lshr_b64" | "s_ashr_i64" => {
                    let (a, b) = (half(self, 0, 0)?, half(self, 0, 1)?);
                    let n = src32(self, 1)?;
                    let i64t = self.s.m.int(64);
                    self.s.flags |= flags::INT64;
                    let a = self.s.m.cast(c, Cast::ZExt, a, i64t);
                    let b = self.s.m.cast(c, Cast::ZExt, b, i64t);
                    let k32 = self.s.m.int_const(i64t, 32);
                    let b = self.s.m.bin(c, Bin::Shl, b, k32);
                    let x = self.s.m.bin(c, Bin::Or, a, b);
                    let k63 = self.s.m.i32(63);
                    let n = self.s.m.bin(c, Bin::And, n, k63);
                    let n = self.s.m.cast(c, Cast::ZExt, n, i64t);
                    let op = match name {
                        "s_lshl_b64" => Bin::Shl,
                        "s_lshr_b64" => Bin::LShr,
                        _ => Bin::AShr,
                    };
                    let r = self.s.m.bin(c, op, x, n);
                    let rl = self.s.m.cast(c, Cast::Trunc, r, self.s.t.i32);
                    let rh = self.s.m.bin(c, Bin::LShr, r, k32);
                    let rh = self.s.m.cast(c, Cast::Trunc, rh, self.s.t.i32);
                    self.set(lo, Val::I32(rl));
                    self.set(hi, Val::I32(rh));
                    let s = nonzero(self, rl, rh);
                    self.set(scc, Val::Bit(s));
                    Ok(())
                }
                "s_mov_b64" => {
                    // Each half by itself: two numbers that travel as a pair (two scalars
                    // parked in neighbouring VGPR lanes, say) need not both have a value.
                    for (h, v) in [(0, lo), (1, hi)] {
                        let val = match half(self, 0, h) {
                            Ok(a) => Val::I32(a),
                            Err(why) => Val::Missing(why),
                        };
                        self.set(v, val);
                    }
                    Ok(())
                }
                "s_cselect_b64" => {
                    let cond = self.scc_in(inst)?;
                    for (h, v) in [(0, lo), (1, hi)] {
                        let (a, b) = (half(self, 0, h)?, half(self, 1, h)?);
                        let r = self.s.m.select(c, cond, a, b);
                        self.set(v, Val::I32(r));
                    }
                    Ok(())
                }
                _ => Err(name),
            };
        }
        let m = &mut self.s.m;
        let _ = m;
        let (r, scc_value): (V, Option<V>) = match name {
            "s_mov_b32" => (src32(self, 0)?, None),
            "s_movk_i32" => (sext16(self), None),
            "s_quadmask_b32" => {
                let pixels = src32(self, 0)?;
                (self.quad_mask(pixels), None)
            }
            "s_cselect_b32" => {
                let cond = self.scc_in(inst)?;
                let (a, b) = (src32(self, 0)?, src32(self, 1)?);
                (self.s.m.select(c, cond, a, b), None)
            }
            "s_brev_b32" => {
                let a = src32(self, 0)?;
                let r = self
                    .s
                    .op(c, "unary.i32", Attr::ReadNone, self.s.t.i32, 30, &[a]);
                (r, None)
            }
            "s_not_b32" => {
                let a = src32(self, 0)?;
                let ones = self.s.m.i32(u32::MAX);
                (self.s.m.bin(c, Bin::Xor, a, ones), None)
            }
            "s_add_u32" | "s_add_i32" | "s_addk_i32" => {
                let a = src32(self, 0)?;
                let b = if name == "s_addk_i32" {
                    sext16(self)
                } else {
                    src32(self, 1)?
                };
                let r = self.s.m.bin(c, Bin::Add, a, b);
                let overflow = if name == "s_add_u32" {
                    self.s.m.cmp(c, pred::IULT, r, a)
                } else {
                    // Signed overflow: the sum's sign differs from both inputs.
                    let ar = self.s.m.bin(c, Bin::Xor, a, r);
                    let br = self.s.m.bin(c, Bin::Xor, b, r);
                    let signs = self.s.m.bin(c, Bin::And, ar, br);
                    let zero = self.s.m.i32(0);
                    self.s.m.cmp(c, pred::SLT, signs, zero)
                };
                (r, Some(overflow))
            }
            "s_sub_u32" | "s_sub_i32" => {
                let (a, b) = (src32(self, 0)?, src32(self, 1)?);
                let r = self.s.m.bin(c, Bin::Sub, a, b);
                let overflow = if name == "s_sub_u32" {
                    self.s.m.cmp(c, pred::IULT, a, b)
                } else {
                    // Signed overflow: the operands differ in sign and the difference flips a's.
                    let ab = self.s.m.bin(c, Bin::Xor, a, b);
                    let ar = self.s.m.bin(c, Bin::Xor, a, r);
                    let signs = self.s.m.bin(c, Bin::And, ab, ar);
                    let zero = self.s.m.i32(0);
                    self.s.m.cmp(c, pred::SLT, signs, zero)
                };
                (r, Some(overflow))
            }
            "s_addc_u32" | "s_subb_u32" => {
                let (a, b) = (src32(self, 0)?, src32(self, 1)?);
                let cin = self.scc_in(inst)?;
                let (r, carry) = self.add_sub_carry(c, name == "s_addc_u32", a, b, Some(cin));
                (r, Some(carry))
            }
            "s_mul_i32" | "s_mulk_i32" => {
                let a = src32(self, 0)?;
                let b = if name == "s_mulk_i32" {
                    sext16(self)
                } else {
                    src32(self, 1)?
                };
                (self.s.m.bin(c, Bin::Mul, a, b), None)
            }
            "s_mul_hi_u32" | "s_mul_hi_i32" => {
                let (a, b) = (src32(self, 0)?, src32(self, 1)?);
                (self.mul_hi(a, b, name.ends_with("i32")), None)
            }
            "s_flbit_i32_b32" | "s_flbit_i32" => {
                // The first bit from the top (differing from the sign for
                // the signed form), -1 for none: DXIL's first-bit-high.
                let a = src32(self, 0)?;
                let op = if name == "s_flbit_i32_b32" { 33 } else { 34 };
                let r = self
                    .s
                    .op(c, "unaryBits.i32", Attr::ReadNone, self.s.t.i32, op, &[a]);
                (r, None)
            }
            "s_ff1_i32_b32" | "s_bcnt1_i32_b32" => {
                // First set bit (-1 for zero, as DXIL's), or the bit count.
                let a = src32(self, 0)?;
                let op = if name == "s_ff1_i32_b32" { 32 } else { 31 };
                let r = self
                    .s
                    .op(c, "unaryBits.i32", Attr::ReadNone, self.s.t.i32, op, &[a]);
                (r, None)
            }
            "s_bfe_u32" | "s_bfe_i32" => {
                // src1: offset in bits 0-4, width in bits 16-22.
                let (a, b) = (src32(self, 0)?, src32(self, 1)?);
                if let Some((_, bk)) = self.s.m.int_k(b) {
                    let off = self.s.m.i32((bk as u32) & 31);
                    let w = self.s.m.i32(((bk as u32) >> 16) & 0x7F);
                    (self.bfe(a, off, w, name == "s_bfe_i32", false), None)
                } else {
                    let (k16, k127) = (self.s.m.i32(16), self.s.m.i32(0x7F));
                    let w = self.s.m.bin(c, Bin::LShr, b, k16);
                    let w = self.s.m.bin(c, Bin::And, w, k127);
                    (self.bfe(a, b, w, name == "s_bfe_i32", false), None)
                }
            }
            "s_and_b32" | "s_or_b32" | "s_xor_b32" | "s_andn2_b32" | "s_orn2_b32"
            | "s_nand_b32" | "s_nor_b32" | "s_xnor_b32" => {
                let (a, mut b) = (src32(self, 0)?, src32(self, 1)?);
                let ones = self.s.m.i32(u32::MAX);
                if name.contains("n2") {
                    b = self.s.m.bin(c, Bin::Xor, b, ones);
                }
                let op = match &name[2..5] {
                    "and" | "nan" => Bin::And,
                    "or_" | "orn" | "nor" => Bin::Or,
                    _ => Bin::Xor,
                };
                let mut r = self.s.m.bin(c, op, a, b);
                if matches!(name, "s_nand_b32" | "s_nor_b32" | "s_xnor_b32") {
                    r = self.s.m.bin(c, Bin::Xor, r, ones);
                }
                (r, None)
            }
            "s_lshl_b32" | "s_lshr_b32" | "s_ashr_i32" => {
                let (a, b) = (src32(self, 0)?, src32(self, 1)?);
                let k31 = self.s.m.i32(31);
                let b = self.s.m.bin(c, Bin::And, b, k31);
                let op = match name {
                    "s_lshl_b32" => Bin::Shl,
                    "s_lshr_b32" => Bin::LShr,
                    _ => Bin::AShr,
                };
                (self.s.m.bin(c, op, a, b), None)
            }
            "s_lshl1_add_u32" | "s_lshl2_add_u32" | "s_lshl3_add_u32" | "s_lshl4_add_u32" => {
                let (a, b) = (src32(self, 0)?, src32(self, 1)?);
                let k = self.s.m.i32(u32::from(name.as_bytes()[6] - b'0'));
                let t = self.s.m.bin(c, Bin::Shl, a, k);
                (self.s.m.bin(c, Bin::Add, t, b), None)
            }
            "s_min_u32" | "s_max_u32" | "s_min_i32" | "s_max_i32" => {
                let (a, b) = (src32(self, 0)?, src32(self, 1)?);
                let p = match name {
                    "s_min_u32" => pred::IULT,
                    "s_max_u32" => pred::IUGT,
                    "s_min_i32" => pred::SLT,
                    _ => pred::SGT,
                };
                // SCC is the comparison, not whether the result is zero.
                let first_wins = self.s.m.cmp(c, p, a, b);
                (self.s.m.select(c, first_wins, a, b), Some(first_wins))
            }
            "s_abs_i32" => {
                let a = src32(self, 0)?;
                let z = self.s.m.i32(0);
                let neg = self.s.m.cmp(c, pred::SLT, a, z);
                let n = self.s.m.bin(c, Bin::Sub, z, a);
                (self.s.m.select(c, neg, n, a), None)
            }
            "s_bitset0_b32" | "s_bitset1_b32" => {
                // Sets (clears) bit src[4:0] of the destination it reads.
                let old = self.operand(inst, dst.as_ref().ok_or("a missing operand")?)?;
                let a = src32(self, 0)?;
                let (k31, one) = (self.s.m.i32(31), self.s.m.i32(1));
                let a = self.s.m.bin(c, Bin::And, a, k31);
                let bit = self.s.m.bin(c, Bin::Shl, one, a);
                if name == "s_bitset1_b32" {
                    (self.s.m.bin(c, Bin::Or, old, bit), None)
                } else {
                    let ones = self.s.m.i32(u32::MAX);
                    let nb = self.s.m.bin(c, Bin::Xor, bit, ones);
                    (self.s.m.bin(c, Bin::And, old, nb), None)
                }
            }
            "s_pack_ll_b32_b16" | "s_pack_lh_b32_b16" | "s_pack_hh_b32_b16" => {
                // Two 16-bit halves in one dword, the first operand's in the
                // low half: both low halves (ll), the first's low and the
                // second's high (lh), or both high halves (hh).
                let (a, b) = (src32(self, 0)?, src32(self, 1)?);
                let (k16, low_half, high_half) =
                    (self.s.m.i32(16), self.s.m.i32(0xFFFF), self.s.m.i32(0xFFFF_0000));
                let low = if name == "s_pack_hh_b32_b16" {
                    self.s.m.bin(c, Bin::LShr, a, k16)
                } else {
                    self.s.m.bin(c, Bin::And, a, low_half)
                };
                let high = if name == "s_pack_ll_b32_b16" {
                    let b = self.s.m.bin(c, Bin::And, b, low_half);
                    self.s.m.bin(c, Bin::Shl, b, k16)
                } else {
                    self.s.m.bin(c, Bin::And, b, high_half)
                };
                (self.s.m.bin(c, Bin::Or, low, high), None)
            }
            "s_bfm_b32" => {
                let (a, b) = (src32(self, 0)?, src32(self, 1)?);
                let k31 = self.s.m.i32(31);
                let one = self.s.m.i32(1);
                let a = self.s.m.bin(c, Bin::And, a, k31);
                let b = self.s.m.bin(c, Bin::And, b, k31);
                let m = self.s.m.bin(c, Bin::Shl, one, a);
                let m = self.s.m.bin(c, Bin::Sub, m, one);
                (self.s.m.bin(c, Bin::Shl, m, b), None)
            }
            _ => return Err(name),
        };
        self.set(lo, Val::I32(r));
        if let Some(scc) = scc {
            let val = match scc_value {
                Some(k) => Val::Bit(k),
                None if matches!(
                    name,
                    "s_mov_b32"
                        | "s_movk_i32"
                        | "s_cselect_b32"
                        | "s_brev_b32"
                        | "s_mul_i32"
                        | "s_mulk_i32"
                        | "s_pack_ll_b32_b16"
                        | "s_pack_lh_b32_b16"
                        | "s_pack_hh_b32_b16"
                ) =>
                {
                    return Ok(());
                }
                None if name.starts_with("s_add") || name.starts_with("s_sub") => {
                    Val::Missing("the carry of a scalar operation")
                }
                None => {
                    let z = self.s.m.i32(0);
                    Val::Bit(self.s.m.cmp(c, pred::NE, r, z))
                }
            };
            self.vals.insert(scc, val);
        }
        Ok(())
    }

    /// Packs whether each consecutive group of four pixels has a set bit.
    fn quad_mask(&mut self, pixels: V) -> V {
        let c = self.cur;
        let one = self.s.m.i32(1);
        let shifted = self.s.m.bin(c, Bin::LShr, pixels, one);
        let mut mask = self.s.m.bin(c, Bin::Or, pixels, shifted);
        // Fold each nibble into its bottom bit, then gather those bits into
        // the low byte in three stages without needing a 64-bit operation.
        for (distance, keep) in [
            (2, 0x1111_1111),
            (3, 0x0303_0303),
            (6, 0x000f_000f),
            (12, 0x0000_00ff),
        ] {
            let distance = self.s.m.i32(distance);
            let shifted = self.s.m.bin(c, Bin::LShr, mask, distance);
            let combined = self.s.m.bin(c, Bin::Or, mask, shifted);
            let keep = self.s.m.i32(keep);
            mask = self.s.m.bin(c, Bin::And, combined, keep);
        }
        mask
    }

    /// `a + b (+ cin)` or `a - b (- cin)` with the carry (borrow) out, as the
    /// scalar and vector add-with-carry instructions set it.
    fn add_sub_carry(&mut self, c: usize, add: bool, a: V, b: V, cin: Option<V>) -> (V, V) {
        let op = if add { Bin::Add } else { Bin::Sub };
        let mut r = self.s.m.bin(c, op, a, b);
        // Without a carry in: a + b wraps below a; a - b borrows when a < b.
        let mut carry = if add {
            self.s.m.cmp(c, pred::IULT, r, a)
        } else {
            self.s.m.cmp(c, pred::IULT, a, b)
        };
        if let Some(cin) = cin {
            let one = self.s.m.cast(c, Cast::ZExt, cin, self.s.t.i32);
            let t = r;
            r = self.s.m.bin(c, op, t, one);
            // The carry in carries on when the partial result is all ones
            // (add) or zero (sub).
            let edge = self.s.m.i32(if add { u32::MAX } else { 0 });
            let at_edge = self.s.m.cmp(c, pred::EQ, t, edge);
            let more = self.s.m.bin(c, Bin::And, cin, at_edge);
            carry = self.s.m.bin(c, Bin::Or, carry, more);
        }
        (r, carry)
    }

    fn scc_in(&mut self, inst: &Inst) -> Result<V, Why> {
        let v = inst.read(Reg::Scc).ok_or("an unread SCC")?;
        if self.x.st.scc_some.contains_key(&v)
            && matches!(self.vals.get(&v), None | Some(Val::Missing(_)))
        {
            let x = self.scc_some(v)?;
            self.vals.insert(v, Val::Bit(x));
            return Ok(x);
        }
        match self.get(v) {
            Ok(Val::Bit(x)) => Ok(x),
            Ok(_) => Err("SCC without a value"),
            // Of a mask operation whose result lies within EXEC: whether
            // some lane is left.
            Err(LANE_MASK) if self.within_exec(v) => self.scc_some(v),
            Err(why) => Err(why),
        }
    }

    /// Whether the mask operation that sets the SCC value `scc` gives no
    /// lane outside EXEC a bit.
    fn within_exec(&self, scc: Value) -> bool {
        let Some(&b) = self.def_block.get(&scc) else {
            return false;
        };
        let by = self.x.p.blocks[b].insts.iter().find(|i| i.write(Reg::Scc) == Some(scc));
        by.is_some_and(|i| {
            i.write(Reg::S(EXEC)).is_some()
                || matches!(&i.fields, Fields::Sop { dst: Some(Operand::Scalar { code, .. }), .. }
                    if i.write(Reg::S(*code)).is_some_and(|lo| self.x.st.active.contains(&lo)))
        })
    }

    /// Whether the dwords of one console load are read by one call for up
    /// to four of them (`bitcode::opt::WIDE` of `VICTORY_SHADER_OPT`), not
    /// by a call each.
    fn wide_loads() -> bool {
        super::shader_opt() & super::bitcode::opt::WIDE != 0
    }

    /// `count` dwords from byte `addr` on of the raw view `h`, as integers,
    /// read in the current block by one call for every four of them
    /// ([`Self::wide_loads`]). They are the dwords of ONE console load,
    /// which the console reads as one (address plus 4, 8, ... without
    /// wrapping at 32 bits): the same bytes as a call a dword reads. Loads
    /// of different console instructions are never joined: the program
    /// computes their offsets in 32-bit registers, and `x - 4` and `x` at
    /// `x = 0` are one dword out of the view and its first one, where one
    /// call from `x - 4` on would read both out of it.
    fn raw_dwords(&mut self, h: V, addr: V, count: u32) -> Vec<V> {
        let c = self.cur;
        let (u, al) = (self.s.m.undef(self.s.t.i32), self.s.m.i32(4));
        let mut out = Vec::with_capacity(count as usize);
        for first in (0..count).step_by(4) {
            let n = (count - first).min(4);
            let off = self.s.m.i32(4 * first);
            let a = self.s.m.bin(c, Bin::Add, addr, off);
            let mask = self.s.m.i8((1u8 << n) - 1);
            let r = self.s.op(
                c,
                "rawBufferLoad.f32",
                Attr::ReadOnly,
                self.s.t.res_ret,
                139,
                &[h, a, u, mask, al],
            );
            for k in 0..n {
                let x = self.s.m.extract(c, r, k);
                out.push(self.as_int(x));
            }
        }
        out
    }

    fn smem(&mut self, inst: &Inst, site: Site) -> Result<(), Why> {
        let Fields::Smem {
            data,
            offset,
            soffset,
            ..
        } = &inst.fields
        else {
            unreachable!()
        };
        self.root_copy = None;
        let name = inst.name();
        if let Some(a) = self.scalar.get(&site).copied().filter(|a| a.param == CODE) {
            return self.code_smem(inst, a);
        }
        if self.scalar.get(&site).is_some_and(|a| a.param == MEMORY) {
            return self.memory_smem(inst);
        }
        let Some(rest) = name.strip_prefix("s_buffer_load_dword") else {
            return self.descriptor_data(inst, site);
        };
        let count = match rest {
            "" => 1,
            "x2" => 2,
            "x4" => 4,
            "x8" => 8,
            "x16" => 16,
            _ => return Err("a scalar buffer load"),
        };
        let Some(Operand::Scalar { code, .. }) = *data else {
            return Err("a scalar buffer load");
        };
        let src = self
            .descriptors
            .get(&(site, false))
            .copied()
            .ok_or("an untracked descriptor")?;
        let kind = self.used_kind(src);
        let c = self.cur;
        let (base, extra) = self.built_offset(src)?;
        let offset = &((*offset as u32).wrapping_add(base) as i32);
        let mut addr = self.s.m.i32(*offset as u32);
        if let Some(x) = extra {
            addr = self.s.m.bin(c, Bin::Add, addr, x);
        }
        if !matches!(soffset, Operand::Scalar { code: NULL, .. }) {
            let so = self.operand(inst, soffset)?;
            addr = self.s.m.bin(c, Bin::Add, addr, so);
        }
        if matches!(src, Source::Built { address, .. } if address.param == CODE) {
            // A descriptor built around a table in the code.
            for k in 0..count {
                let off = self.s.m.i32(4 * k);
                let a = self.s.m.bin(c, Bin::Add, addr, off);
                let x = self.code_dword(a)?;
                self.write(inst, Reg::S(code + k as u8), x, None);
            }
            return Ok(());
        }
        // A buffer the program picks from the view heap by an index it
        // computes (`ResourceHeap`) has no used-resource entry, and the
        // heap holds a buffer view there, not a constant buffer: read as
        // raw bytes, as a table's SRV is below. Read as a constant buffer
        // (the host's validation: "Descriptor Type in Heap: SRV, Register
        // Type: CBV", heap index 17) the loads gave nothing:
        // the title's meshlet culling (BatchCullMeshlets,
        // BatchCullPreSkinnedMeshlets, BatchCullBatchCSMeshlets) reads its
        // batch records, mesh headers and instance transforms this way, so
        // it passed no meshlet and every indirect mesh draw ran empty.
        // The host's table of strides by heap slot tells a buffer view
        // (`stride != 0`) from a constant buffer (`VIEW_CONSTANT`) and from
        // null/unmade/texture slots (neither bit set, which read zeros without
        // dereferencing a mismatched hardware descriptor).
        let picked = match kind {
            None => self.slot_buffer_kind(src)?,
            Some(_) => None,
        };
        if let Some((_, is_buffer, is_cbv)) = picked {
            if super::shader::heap_cbv_raw() && super::shader::raw_views() == 0 {
                let h = self.raw_heap_handle_or_null(src, is_buffer)?;
                let vals = self.raw_dwords(h, addr, count);
                for (k, x) in vals.into_iter().enumerate() {
                    self.write(inst, Reg::S(code + k as u8), x, None);
                }
                return Ok(());
            }
            let zero = self.s.m.i32(0);
            let either = self.begin_guarded_either(is_buffer, is_cbv);
            let h = self.handle(site, src, false, (11, 0))?;
            let mut raw = Vec::new();
            let wide = Self::wide_loads();
            if wide {
                raw.extend(self.raw_dwords(h, addr, count));
            }
            for k in 0..if wide { 0 } else { count } {
                let b = self.cur;
                let off = self.s.m.i32(4 * k);
                let a = self.s.m.bin(b, Bin::Add, addr, off);
                let mask = self.s.m.i8(1);
                let (u, al) = (self.s.m.undef(self.s.t.i32), self.s.m.i32(4));
                let r = self.s.op(
                    b,
                    "rawBufferLoad.f32",
                    Attr::ReadOnly,
                    self.s.t.res_ret,
                    139,
                    &[h, a, u, mask, al],
                );
                let x = self.s.m.extract(b, r, 0);
                let x = self.as_int(x);
                raw.push(x);
            }
            let either = self.else_guarded_either(either);
            // (Renderer port 5: the twin of a constant buffer's slot is a
            // raw view of its bytes, read as one.)
            let as_raw = super::shader::constants_raw() && super::shader::raw_views() != 0;
            let h = if as_raw {
                self.handle(site, src, false, (11, 0))?
            } else {
                self.handle(site, src, false, (13, 0x1_0000))?
            };
            let dwords = if as_raw {
                self.raw_dwords(h, addr, raw.len() as u32)
            } else {
                self.cbuffer_dwords(h, addr, raw.len() as u32)
            };
            let triples: Vec<(V, V, V)> = raw
                .into_iter()
                .zip(dwords)
                .map(|(r, c)| (r, c, zero))
                .collect();
            let both = self.end_guarded_either(either, &triples);
            for (k, x) in both.into_iter().enumerate() {
                self.write(inst, Reg::S(code + k as u8), x, None);
            }
            return Ok(());
        }
        if matches!(kind, Some(u) if u.kind == ResourceType::Srv) {
            // The size in a structure's header (its second dword), which a
            // copy of it loops over.
            let size = *offset == 4
                && count == 1
                && extra.is_none()
                && matches!(soffset, Operand::Scalar { code: NULL, .. })
                && super::builder_bounds();
            let mut root = false;
            let h = match self.root_memory(src, addr, None, false, None) {
                Some((h, byte)) => {
                    addr = byte;
                    root = true;
                    h
                }
                None => {
                    if let Some(shift) = self.promoted_raw_shift(src) {
                        addr = if self.promoted_srv_reg(src).is_some() && matches!(addr, V::Const(_)) {
                            self.s.m.bin(c, Bin::Add, addr, shift)
                        } else {
                            self.shifted_promoted(addr, shift)
                        };
                    }
                    self.handle(site, src, false, (11, 0))?
                }
            };
            if count > 1 && Self::wide_loads() {
                for (k, x) in self.raw_dwords(h, addr, count).into_iter().enumerate() {
                    self.write(inst, Reg::S(code + k as u8), x, None);
                }
                return Ok(());
            }
            let c = self.cur;
            for k in 0..count {
                let off = self.s.m.i32(4 * k);
                let a = self.s.m.bin(c, Bin::Add, addr, off);
                let mask = self.s.m.i8(1);
                let (u, al) = (self.s.m.undef(self.s.t.i32), self.s.m.i32(4));
                let r = self.s.op(
                    c,
                    "rawBufferLoad.f32",
                    Attr::ReadOnly,
                    self.s.t.res_ret,
                    139,
                    &[h, a, u, mask, al],
                );
                let x = self.s.m.extract(c, r, 0);
                let mut x = self.as_int(x);
                if size && root {
                    let (most, zero) = (self.s.m.i32(1 << 20), self.s.m.i32(0));
                    let sane = self.s.m.cmp(c, pred::IULT, x, most);
                    x = self.s.m.select(c, sane, x, zero);
                }
                self.write(inst, Reg::S(code + k as u8), x, None);
            }
            return Ok(());
        }
        let promoted = self.promoted_cbv_reg(src);
        let h = if let Some(b_reg) = promoted {
            self.s.root_cbv_handle(b_reg)
        } else if let Some(h) = self.constants_raw(site, src)? {
            for (k, x) in self.raw_dwords(h, addr, count).into_iter().enumerate() {
                self.write(inst, Reg::S(code + k as u8), x, None);
            }
            return Ok(());
        } else {
            self.handle(site, src, false, (13, 0x1_0000))?
        };
        let constant = match addr {
            V::Const(_)
                if matches!(soffset, Operand::Scalar { code: NULL, .. }) && extra.is_none() =>
            {
                Some(*offset as u32)
            }
            _ => None,
        };
        if let Some(base) = constant {
            let mut rows: HashMap<u32, V> = HashMap::new();
            for k in 0..count {
                let byte = base + 4 * k;
                let row = match rows.get(&(byte >> 4)) {
                    Some(&r) => r,
                    None => {
                        let ri = self.s.m.i32(byte >> 4);
                        let ri = if promoted.is_some() {
                            self.unknown_row(c, ri)
                        } else {
                            ri
                        };
                        let r = self.s.op(
                            c,
                            "cbufferLoadLegacy.i32",
                            Attr::ReadOnly,
                            self.s.t.cbuf_ret,
                            59,
                            &[h, ri],
                        );
                        rows.insert(byte >> 4, r);
                        r
                    }
                };
                let x = self.s.m.extract(c, row, (byte >> 2) & 3);
                self.write(inst, Reg::S(code + k as u8), x, None);
            }
        } else {
            let vals = self.cbuffer_dwords_as(h, addr, count, promoted.is_some());
            for (k, x) in vals.into_iter().enumerate() {
                self.write(inst, Reg::S(code + k as u8), x, None);
            }
        }
        Ok(())
    }

    /// `s_load_dword*` from the program's constant table.
    fn code_smem(&mut self, inst: &Inst, a: Address) -> Result<(), Why> {
        if a.dynamic2.is_some() {
            return Err("an address with two computed terms");
        }
        let Fields::Smem {
            data: Some(Operand::Scalar { code, .. }),
            ..
        } = inst.fields
        else {
            return Err("a scalar load");
        };
        let count = match inst.name().strip_prefix("s_load_dword") {
            Some("") => 1u32,
            Some("x2") => 2,
            Some("x4") => 4,
            Some("x8") => 8,
            Some("x16") => 16,
            _ => return Err("a scalar load from the code"),
        };
        let c = self.cur;
        let mut addr = self.s.m.i32(a.offset);
        if let Some(value) = a.dynamic {
            let mut d = self.i32_of(value)?;
            // A term held per lane reached the address through
            // `v_readfirstlane_b32`: the first lane's.
            let per_lane = self.def_block.get(&value).is_some_and(|&b| {
                let writes = |i: &Inst| i.writes.iter().any(|w| w.1 == value && matches!(w.0, Reg::V(_)));
                self.x.p.blocks[b].insts.iter().any(writes)
            });
            if per_lane {
                self.s.flags |= flags::WAVE_OPS;
                let i32t = self.s.t.i32;
                let first = self.s.op(c, "waveReadLaneFirst.i32", Attr::NoUnwind, i32t, 118, &[d]);
                d = if self.s.pixel && super::helper_own() {
                    let helper = self.helper_lane();
                    self.s.m.select(c, helper, d, first)
                } else {
                    first
                };
            }
            addr = self.s.m.bin(c, Bin::Add, addr, d);
        }
        for k in 0..count {
            let off = self.s.m.i32(4 * k);
            let at = self.s.m.bin(c, Bin::Add, addr, off);
            let x = self.code_dword(at)?;
            self.write(inst, Reg::S(code + k as u8), x, None);
        }
        Ok(())
    }

    /// Renderer port 5 (`VICTORY_PORT_CBV=1`, [`super::shader::constants_raw`]):
    /// the handle a constant buffer `src` is read through as raw bytes, or
    /// `None` to read it as a constant buffer, as before.
    ///
    /// The console takes constant buffers on 16 bytes, the host on 256: the
    /// layer copied each one the title's tables name into upload memory of
    /// its own at every submission (some 23,000 a frame of the city, out of
    /// the title's graphics memory, which renderer port 1 has the card read
    /// in place), and each root one not on 256 bytes (64 KiB each). A raw
    /// view starts on 16 bytes and a root SRV anywhere on 4, so read so the
    /// card can take the title's bytes where they are:
    /// - a table's (or one picked from the view heap): through the raw twin
    ///   of its slot ([`super::shader::raw_views`]), which the host makes a
    ///   raw view of the same bytes; a twin's reads end where the view does,
    ///   as a constant buffer's do;
    /// - a root one: as the root SRV `t<slot>` in [`super::shader::ROOT_CBV_SPACE`],
    ///   which the host binds at the title's address like any root SRV.
    ///
    /// Anything else (a descriptor built otherwise, or chosen between kinds of
    /// parameter) stays a constant buffer.
    fn constants_raw(&mut self, site: Site, src: &Source) -> Result<Option<V>, Why> {
        let port_cbv = super::shader::constants_raw();
        let heap_raw = super::shader::heap_cbv_raw() && super::shader::raw_views() == 0;
        if !port_cbv && !heap_raw {
            return Ok(None);
        }
        if let Source::Built { address, .. } = src {
            if !port_cbv || self.root_copy.is_some() {
                return Ok(None);
            }
            let Some(&rp) = self.x.native.layout.get(address.param) else {
                return Ok(None);
            };
            let kind = self
                .x
                .native
                .used
                .iter()
                .find(|u| u.user_data == rp.user_data)
                .map(|u| u.kind);
            if rp.root == RootType::Descriptor && matches!(kind, Some(ResourceType::Cbv) | None) {
                return Ok(Some(self.s.root_srv_handle(rp.slot)));
            }
            return Ok(None);
        }
        if !heap_raw && super::shader::raw_views() == 0 {
            return Ok(None);
        }
        let x = self.x;
        let scalar = &self.scalar;
        let through_heap = src.leaves().iter().all(|leaf| match leaf {
            Source::Loaded { load, .. } | Source::Fetched { load, .. } => scalar
                .get(load)
                .and_then(|a| x.native.layout.get(a.param))
                .is_some_and(|p| matches!(p.root, RootType::Table | RootType::ResourceHeap)),
            _ => false,
        });
        if !through_heap {
            return Ok(None);
        }
        // (Raw, so `raw_twin` gives the twin's index.)
        Ok(Some(self.handle(site, src, false, (11, 0))?))
    }

    /// Vectorized `count`-dword load from constant buffer `h` starting at byte
    /// address `addr`:
    /// - When bits 2..3 of `addr` are statically known (via [`Module::known_low_bits`]),
    ///   each 16-byte row is loaded once with zero compares/selects.
    /// - When alignment is dynamic and `count >= 2`, loads only `(count + 2)/4 + 1`
    ///   16-byte rows (using `(addr + 16*r) >> 4` for bit-exact 32-bit wraparound)
    ///   and shares 3 equality compares across all `count` dwords.
    fn cbuffer_dwords(&mut self, h: V, addr: V, count: u32) -> Vec<V> {
        self.cbuffer_dwords_as(h, addr, count, false)
    }

    fn cbuffer_dwords_as(&mut self, h: V, addr: V, count: u32, promoted: bool) -> Vec<V> {
        if count == 0 {
            return Vec::new();
        }
        let (known_mask, known_val) = self.s.m.known_low_bits(addr, 5);
        let c = self.cur;
        let four = self.s.m.i32(4);
        let row_zero = if promoted { self.row_zero() } else { None };
        let base_addr = match row_zero {
            Some(zero) => {
                let rows = self.s.m.bin(c, Bin::Shl, zero, four);
                self.s.m.bin(c, Bin::Add, addr, rows)
            }
            None => addr,
        };
        let load_row = |this: &mut Self, r: u32| -> V {
            let ri = if r == 0 {
                this.s.m.bin(c, Bin::LShr, base_addr, four)
            } else {
                let off = this.s.m.i32(16 * r);
                let a = this.s.m.bin(c, Bin::Add, base_addr, off);
                this.s.m.bin(c, Bin::LShr, a, four)
            };
            this.s.op(
                c,
                "cbufferLoadLegacy.i32",
                Attr::ReadOnly,
                this.s.t.cbuf_ret,
                59,
                &[h, ri],
            )
        };
        if (known_mask & 0xC) == 0xC {
            let comp0 = (known_val >> 2) & 3;
            let num_rows = (comp0 + count - 1) / 4 + 1;
            let mut rows = Vec::with_capacity(num_rows as usize);
            for r in 0..num_rows {
                rows.push(load_row(self, r));
            }
            let mut out = Vec::with_capacity(count as usize);
            for k in 0..count {
                let idx = comp0 + k;
                let row = rows[(idx / 4) as usize];
                out.push(self.s.m.extract(c, row, idx & 3));
            }
            return out;
        }
        if count == 1 {
            return vec![self.cbuffer_dword_as(h, addr, promoted)];
        }
        let num_rows = (count + 2) / 4 + 1;
        let mut rows = Vec::with_capacity(num_rows as usize);
        for r in 0..num_rows {
            let row = load_row(self, r);
            rows.push([
                self.s.m.extract(c, row, 0),
                self.s.m.extract(c, row, 1),
                self.s.m.extract(c, row, 2),
                self.s.m.extract(c, row, 3),
            ]);
        }
        let two = self.s.m.i32(2);
        let three = self.s.m.i32(3);
        let comp = self.s.m.bin(c, Bin::LShr, addr, two);
        let comp = self.s.m.bin(c, Bin::And, comp, three);
        let c1 = self.s.m.i32(1);
        let c2 = self.s.m.i32(2);
        let c3 = self.s.m.i32(3);
        let is1 = self.s.m.cmp(c, pred::EQ, comp, c1);
        let is2 = self.s.m.cmp(c, pred::EQ, comp, c2);
        let is3 = self.s.m.cmp(c, pred::EQ, comp, c3);
        let mut out = Vec::with_capacity(count as usize);
        for k in 0..count {
            let e0 = rows[(k / 4) as usize][(k & 3) as usize];
            let e1 = rows[((k + 1) / 4) as usize][((k + 1) & 3) as usize];
            let e2 = rows[((k + 2) / 4) as usize][((k + 2) & 3) as usize];
            let e3 = rows[k.div_ceil(4) as usize][((k + 3) & 3) as usize];
            let mut x = self.s.m.select(c, is1, e1, e0);
            x = self.s.m.select(c, is2, e2, x);
            x = self.s.m.select(c, is3, e3, x);
            out.push(x);
        }
        out
    }

    /// The dword at a computed byte address of a constant buffer.
    fn cbuffer_dword(&mut self, h: V, a: V) -> V {
        self.cbuffer_dword_as(h, a, false)
    }

    /// [`Self::cbuffer_dword`]; when `promoted` is true, adds `USER_ZERO << 4`
    /// to the byte address before selecting the row (#3894/#3920).
    fn cbuffer_dword_as(&mut self, h: V, a: V, promoted: bool) -> V {
        let c = self.cur;
        let four = self.s.m.i32(4);
        let at = match if promoted { self.row_zero() } else { None } {
            Some(zero) => {
                let rows = self.s.m.bin(c, Bin::Shl, zero, four);
                self.s.m.bin(c, Bin::Add, a, rows)
            }
            None => a,
        };
        let ri = self.s.m.bin(c, Bin::LShr, at, four);
        let r = self.s.op(
            c,
            "cbufferLoadLegacy.i32",
            Attr::ReadOnly,
            self.s.t.cbuf_ret,
            59,
            &[h, ri],
        );
        let two = self.s.m.i32(2);
        let three = self.s.m.i32(3);
        let comp = self.s.m.bin(c, Bin::LShr, a, two);
        let comp = self.s.m.bin(c, Bin::And, comp, three);
        let mut x = self.s.m.extract(c, r, 0);
        for j in 1..4 {
            let e = self.s.m.extract(c, r, j);
            let jc = self.s.m.i32(j);
            let is = self.s.m.cmp(c, pred::EQ, comp, jc);
            x = self.s.m.select(c, is, e, x);
        }
        x
    }

    /// Read a byte or halfword through aligned dword loads.
    fn load_subword(
        &mut self,
        byte: V,
        bits: u32,
        signed: bool,
        dword: impl Fn(&mut Self, V) -> V,
    ) -> V {
        let c = self.cur;
        let (three, not3) = (self.s.m.i32(3), self.s.m.i32(!3));
        let within = self.s.m.bin(c, Bin::And, byte, three);
        let aligned = self.s.m.bin(c, Bin::And, byte, not3);
        let shift = self.s.m.bin(c, Bin::Shl, within, three);
        let low = dword(self, aligned);
        let mut x = self.s.m.bin(c, Bin::LShr, low, shift);
        if bits == 16 {
            // Address the dword containing the last byte. This also stays in
            // bounds for a halfword wholly inside the final dword of a CBV.
            let one = self.s.m.i32(1);
            let last = self.s.m.bin(c, Bin::Add, byte, one);
            let last = self.s.m.bin(c, Bin::And, last, not3);
            let high = dword(self, last);
            let eight = self.s.m.i32(8);
            let high = self.s.m.bin(c, Bin::Shl, high, eight);
            let crosses = self.s.m.cmp(c, pred::EQ, within, three);
            let zero = self.s.m.i32(0);
            let high = self.s.m.select(c, crosses, high, zero);
            x = self.s.m.bin(c, Bin::Or, x, high);
        }
        if signed {
            let extend = self.s.m.i32(32 - bits);
            let x = self.s.m.bin(c, Bin::Shl, x, extend);
            self.s.m.bin(c, Bin::AShr, x, extend)
        } else {
            let mask = self.s.m.i32((1 << bits) - 1);
            self.s.m.bin(c, Bin::And, x, mask)
        }
    }

    /// Total bit width of one element of the GFX10 buffer format `format`.
    fn format_total_bits(format: u8) -> Result<u32, Why> {
        let (bits, _) = buffer_format(format).ok_or("a buffer format")?;
        Ok(bits.iter().sum())
    }

    /// `channels` channels of the element at byte `off` of raw buffer `h`,
    /// converted from the GFX10 buffer format `format` as the hardware's
    /// typed loads do (channels past the format's read 0, 0, 0, 1).
    // shortcut: the descriptor's channel swizzle is taken as the identity
    // (it is for raw views and the descriptors code builds), elements of 4
    // bytes or more as dword-aligned.
    fn format_load(&mut self, h: V, off: V, format: u8, channels: u32) -> Result<Vec<V>, Why> {
        let total = Self::format_total_bits(format)?;
        let c = self.cur;
        let (u, align) = (self.s.m.undef(self.s.t.i32), self.s.m.i32(4));
        let load = |l: &mut Self, at: V, n: u32| -> Vec<V> {
            let mask = l.s.m.i8((1u8 << n) - 1);
            let r = l.s.op(
                c,
                "rawBufferLoad.f32",
                Attr::ReadOnly,
                l.s.t.res_ret,
                139,
                &[h, at, u, mask, align],
            );
            (0..n)
                .map(|k| {
                    let x = l.s.m.extract(c, r, k);
                    l.as_int(x)
                })
                .collect()
        };
        let raw_words = if total < 32 {
            let not3 = self.s.m.i32(!3);
            let at = self.s.m.bin(c, Bin::And, off, not3);
            load(self, at, 1)
        } else {
            load(self, off, total / 32)
        };
        self.format_convert(off, format, channels, &raw_words)
    }

    /// Converts pre-loaded raw dwords `raw_words` (1 aligned dword when the
    /// format is narrower than 32 bits, else `total / 32` dwords from `off`)
    /// into `channels` channels of the GFX10 buffer format `format`.
    fn format_convert(
        &mut self,
        off: V,
        format: u8,
        channels: u32,
        raw_words: &[V],
    ) -> Result<Vec<V>, Why> {
        let (bits, numeric) = buffer_format(format).ok_or("a buffer format")?;
        let c = self.cur;
        let total: u32 = bits.iter().sum();
        let words = if total < 32 {
            // A byte or half inside the dword that holds it.
            let three = self.s.m.i32(3);
            let byte = self.s.m.bin(c, Bin::And, off, three);
            let sh = self.s.m.bin(c, Bin::Shl, byte, three);
            vec![self.s.m.bin(c, Bin::LShr, raw_words[0], sh)]
        } else {
            raw_words.to_vec()
        };
        let float = |l: &mut Self, f: V| l.as_int(f);
        let mut out = Vec::new();
        let mut at = 0;
        for &w in bits {
            let word = words[(at / 32) as usize];
            let field = if w == 32 {
                word
            } else {
                let sh = self.s.m.i32(at % 32);
                let t = self.s.m.bin(c, Bin::LShr, word, sh);
                let m = self.s.m.i32((1 << w) - 1);
                self.s.m.bin(c, Bin::And, t, m)
            };
            at += w;
            // Sign-extended from the field's top bit.
            let signed = |l: &mut Self| {
                if w == 32 {
                    return field;
                }
                let k = l.s.m.i32(32 - w);
                let t = l.s.m.bin(c, Bin::Shl, field, k);
                l.s.m.bin(c, Bin::AShr, t, k)
            };
            let f32t = self.s.t.f32;
            // A normalized format's ends are exactly 1.0 and -1.0. The host
            // may divide through a reciprocal and land just below 1.0: RDNA
            // 4 loaded 16_16_UNORM's 65535 as the half 0x3BFF, not 0x3C00.
            let x = match numeric {
                Numeric::Unorm => {
                    let top = (1u64 << w) - 1;
                    let q = if w <= 16 {
                        let q = self.norm_quotient(field, w);
                        self.as_float(q)
                    } else {
                        let f = self.s.m.cast(c, Cast::UiToFp, field, f32t);
                        let max = self.s.m.f32((top as f32).to_bits());
                        self.s.m.bin(c, Bin::SDiv, f, max)
                    };
                    let (high, one) = (self.s.m.i32(top as u32), self.s.m.f32(1.0f32.to_bits()));
                    let at_top = self.s.m.cmp(c, pred::EQ, field, high);
                    let q = self.s.m.select(c, at_top, one, q);
                    float(self, q)
                }
                Numeric::Snorm => {
                    let s = signed(self);
                    let top = (1u32 << (w - 1)) - 1;
                    let q = if w <= 17 {
                        // The magnitude's quotient, signed (codes at and
                        // below -top are -1.0 below).
                        let (zero, sign) = (self.s.m.i32(0), self.s.m.i32(0x8000_0000));
                        let neg = self.s.m.cmp(c, pred::SLT, s, zero);
                        let minus = self.s.m.bin(c, Bin::Sub, zero, s);
                        let m = self.s.m.select(c, neg, minus, s);
                        let q = self.norm_quotient(m, w - 1);
                        let sign = self.s.m.select(c, neg, sign, zero);
                        let q = self.s.m.bin(c, Bin::Or, q, sign);
                        self.as_float(q)
                    } else {
                        let f = self.s.m.cast(c, Cast::SiToFp, s, f32t);
                        let max = self.s.m.f32((top as f32).to_bits());
                        self.s.m.bin(c, Bin::SDiv, f, max)
                    };
                    // The lowest value is -1.0 too, as is the one above it.
                    let (high, one) = (self.s.m.i32(top), self.s.m.f32(1.0f32.to_bits()));
                    let at_top = self.s.m.cmp(c, pred::SGE, s, high);
                    let q = self.s.m.select(c, at_top, one, q);
                    let low = self.s.m.i32(top.wrapping_neg());
                    let minus_one = self.s.m.f32((-1.0f32).to_bits());
                    let at_bottom = self.s.m.cmp(c, pred::SLE, s, low);
                    let q = self.s.m.select(c, at_bottom, minus_one, q);
                    float(self, q)
                }
                Numeric::Uscaled => {
                    let f = self.s.m.cast(c, Cast::UiToFp, field, f32t);
                    float(self, f)
                }
                Numeric::Sscaled => {
                    let s = signed(self);
                    let f = self.s.m.cast(c, Cast::SiToFp, s, f32t);
                    float(self, f)
                }
                Numeric::Uint => field,
                Numeric::Sint => signed(self),
                Numeric::Float if w == 32 => field,
                Numeric::Float => {
                    let h = match half_shift(w) {
                        0 => field,
                        k => {
                            let sh = self.s.m.i32(k);
                            self.s.m.bin(c, Bin::Shl, field, sh)
                        }
                    };
                    let f = self
                        .s
                        .op(c, "legacyF16ToF32", Attr::ReadNone, f32t, 131, &[h]);
                    float(self, f)
                }
            };
            out.push(x);
        }
        let one = match numeric {
            Numeric::Uint | Numeric::Sint => 1,
            _ => 1.0f32.to_bits(),
        };
        for k in out.len() as u32..channels {
            out.push(self.s.m.i32(if k == 3 { one } else { 0 }));
        }
        out.truncate(channels as usize);
        Ok(out)
    }

    /// The bits of the float nearest to `a / d`, `d = 2^w - 1`, for codes
    /// `0 <= a < d` and `w <= 16`: what the console's buffer unit gives for
    /// a normalized code. The host's division is not exact (the RX 6700 XT
    /// returns 8-bit codes one ulp high and some 16-bit codes one ulp low),
    /// and titles truncate `x * d` back to the code (a material index in a
    /// vertex colour's alpha), which a quotient one ulp low turns into the
    /// code below.
    ///
    /// `Q = floor(a * 2^32 / d) = a * K + floor(a * r / d)` with `K =
    /// floor(2^32 / d)` and `r = 2^32 mod d` (no division when `r` is 1:
    /// widths dividing 32). `a / d` is never exact for `0 < a < d` (`d`
    /// odd, `r` coprime to it), so `Q` rounds to 24 bits up exactly when
    /// its highest dropped bit is set, and the result is that integer (at
    /// most 2^24, so its conversion is exact on any host) scaled by a power
    /// of two; `Q` itself when it fits, the quotient's further bits then
    /// lying below half an ulp. That holds for every code of every width but
    /// 11 and 12 (checked for all codes of widths 2 to 16), which take
    /// [`Self::exact_norm`]. The host's conversion of a larger integer is
    /// not relied on: WARP rounds those above 2^31 otherwise.
    fn norm_quotient(&mut self, a: V, w: u32) -> V {
        if matches!(w, 11 | 12) {
            return self.exact_norm(a, w);
        }
        let c = self.cur;
        let d = (1u64 << w) - 1;
        let (kk, r) = ((1u64 << 32) / d, (1u64 << 32) % d);
        let k = |l: &mut Self, v: u64| l.s.m.i32(v as u32);
        let (one, kv) = (k(self, 1), k(self, kk));
        let mut q = self.s.m.bin(c, Bin::Mul, a, kv);
        if r != 1 {
            let (rv, dv) = (k(self, r), k(self, d));
            let t = self.s.m.bin(c, Bin::Mul, a, rv);
            let more = self.s.m.bin(c, Bin::UDiv, t, dv);
            q = self.s.m.bin(c, Bin::Add, q, more);
        }
        // The bits to drop (1 to 8) from the exponent of `q >> 8`, which
        // converts exactly (fewer than 25 bits); none when `q` fits.
        let k8 = k(self, 8);
        let top = self.s.m.bin(c, Bin::LShr, q, k8);
        let top = self.s.m.cast(c, Cast::UiToFp, top, self.s.t.f32);
        let top = self.as_int(top);
        let k23 = k(self, 23);
        let e = self.s.m.bin(c, Bin::LShr, top, k23);
        let bias = k(self, 127 + 15);
        let shift = self.s.m.bin(c, Bin::Sub, e, bias);
        let (zero, b24) = (k(self, 0), k(self, 1 << 24));
        let fits = self.s.m.cmp(c, pred::IULT, q, b24);
        let shift = self.s.m.select(c, fits, zero, shift);
        // Rounded up when the highest dropped bit is set: `a / d` is never
        // exact, so a dropped half is more than half, never a tie.
        let up = self.s.m.bin(c, Bin::Shl, q, one);
        let up = self.s.m.bin(c, Bin::LShr, up, shift);
        let up = self.s.m.bin(c, Bin::And, up, one);
        let m = self.s.m.bin(c, Bin::LShr, q, shift);
        let m = self.s.m.bin(c, Bin::Add, m, up);
        // At most 2^24: exact as a float, and so its scale by 2^(shift - 32).
        let f = self.s.m.cast(c, Cast::UiToFp, m, self.s.t.f32);
        let b95 = k(self, 127 - 32);
        let scale = self.s.m.bin(c, Bin::Add, shift, b95);
        let scale = self.s.m.bin(c, Bin::Shl, scale, k23);
        let scale = self.as_float(scale);
        let f = self.s.m.bin(c, Bin::Mul, f, scale);
        self.as_int(f)
    }

    /// [`Self::norm_quotient`] in integers only, for any width up to 16: `Q`
    /// as there, 8 more bits when that leaves fewer than 25 (codes of wide
    /// formats near 0), then rounded to 24 bits to nearest even with the
    /// remainder as sticky bit, and assembled as float bits.
    fn exact_norm(&mut self, a: V, w: u32) -> V {
        let c = self.cur;
        let d = (1u64 << w) - 1;
        let (kk, r) = ((1u64 << 32) / d, (1u64 << 32) % d);
        let k = |l: &mut Self, v: u64| l.s.m.i32(v as u32);
        let (one, zero, dv, k8) = (k(self, 1), k(self, 0), k(self, d), k(self, 8));
        let kv = k(self, kk);
        let mut q = self.s.m.bin(c, Bin::Mul, a, kv);
        let mut rem = a;
        if r != 1 {
            let rv = k(self, r);
            let t = self.s.m.bin(c, Bin::Mul, a, rv);
            let more = self.s.m.bin(c, Bin::UDiv, t, dv);
            q = self.s.m.bin(c, Bin::Add, q, more);
            rem = self.s.m.bin(c, Bin::URem, t, dv);
        }
        // The exponent's bias less the 32 (or 40) fraction bits of `q`; the
        // shift below is added.
        let mut bias = k(self, 127 + 23 - 32);
        if kk < 1 << 24 {
            // Fewer than 25 bits for the smallest codes: 8 more.
            let t = self.s.m.bin(c, Bin::Shl, rem, k8);
            let more = self.s.m.bin(c, Bin::UDiv, t, dv);
            let rest = self.s.m.bin(c, Bin::URem, t, dv);
            let wide = self.s.m.bin(c, Bin::Shl, q, k8);
            let wide = self.s.m.bin(c, Bin::Or, wide, more);
            let limit = k(self, 1 << 24);
            let small = self.s.m.cmp(c, pred::IULT, q, limit);
            q = self.s.m.select(c, small, wide, q);
            rem = self.s.m.select(c, small, rest, rem);
            let b40 = k(self, 127 + 23 - 40);
            bias = self.s.m.select(c, small, b40, bias);
        }
        // Bits to drop: the bit length less 24, 1 to 8.
        let mut shift = one;
        for bit in 25..32 {
            let at = k(self, 1 << bit);
            let ge = self.s.m.cmp(c, pred::IUGE, q, at);
            let add = self.s.m.select(c, ge, one, zero);
            shift = self.s.m.bin(c, Bin::Add, shift, add);
        }
        let mant = self.s.m.bin(c, Bin::LShr, q, shift);
        let below = self.s.m.bin(c, Bin::Sub, shift, one);
        let half = self.s.m.bin(c, Bin::LShr, q, below);
        let half = self.s.m.bin(c, Bin::And, half, one);
        let low = self.s.m.bin(c, Bin::Shl, one, below);
        let low = self.s.m.bin(c, Bin::Sub, low, one);
        let low = self.s.m.bin(c, Bin::And, q, low);
        let rest = self.s.m.bin(c, Bin::Or, low, rem);
        let sticky = self.s.m.cmp(c, pred::NE, rest, zero);
        let odd = self.s.m.bin(c, Bin::And, mant, one);
        let tie = self.s.m.select(c, sticky, one, odd);
        let up = self.s.m.bin(c, Bin::And, half, tie);
        let mant = self.s.m.bin(c, Bin::Add, mant, up);
        // Rounding up to 2^24 moves to the next exponent.
        let k24 = k(self, 24);
        let carry = self.s.m.bin(c, Bin::LShr, mant, k24);
        let mant = self.s.m.bin(c, Bin::LShr, mant, carry);
        let e = self.s.m.bin(c, Bin::Add, bias, shift);
        let e = self.s.m.bin(c, Bin::Add, e, carry);
        let k23 = k(self, 23);
        let e = self.s.m.bin(c, Bin::Shl, e, k23);
        let fraction = k(self, 0x7F_FFFF);
        let m = self.s.m.bin(c, Bin::And, mant, fraction);
        let bits = self.s.m.bin(c, Bin::Or, e, m);
        let is_zero = self.s.m.cmp(c, pred::EQ, a, zero);
        self.s.m.select(c, is_zero, zero, bits)
    }

    /// Channels of buffer format `format`, as [`Self::format_load`] gives
    /// them, as d16 data: 16 bits each, two per dword, low half first (an
    /// odd last high half 0). Integer formats keep their low 16 bits; the
    /// others become f16.
    fn d16_channels(&mut self, format: u8, channels: Vec<V>) -> Result<Vec<V>, Why> {
        let (_, numeric) = buffer_format(format).ok_or("a buffer format")?;
        let c = self.cur;
        let mut halves = Vec::new();
        for x in channels {
            halves.push(if matches!(numeric, Numeric::Uint | Numeric::Sint) {
                let m = self.s.m.i32(0xFFFF);
                self.s.m.bin(c, Bin::And, x, m)
            } else {
                let (f, i32t) = (self.as_float(x), self.s.t.i32);
                self.s
                    .op(c, "legacyF32ToF16", Attr::ReadNone, i32t, 130, &[f])
            });
        }
        let mut out = Vec::new();
        for pair in halves.chunks(2) {
            out.push(match *pair {
                [lo, hi] => {
                    let k16 = self.s.m.i32(16);
                    let hi = self.s.m.bin(c, Bin::Shl, hi, k16);
                    self.s.m.bin(c, Bin::Or, lo, hi)
                }
                [lo] => lo,
                _ => unreachable!("chunks of one or two"),
            });
        }
        Ok(out)
    }

    /// The byte offset a buffer descriptor built around a root descriptor adds
    /// (constant and computed parts); none for other descriptors.
    fn built_offset(&mut self, src: &Source) -> Result<(u32, Option<V>), Why> {
        match src {
            Source::Built { address, .. } => {
                let mut x = None;
                for term in [address.dynamic, address.dynamic2].into_iter().flatten() {
                    let term = self.i32_of(term)?;
                    x = Some(match x {
                        Some(first) => self.s.m.bin(self.cur, Bin::Add, first, term),
                        None => term,
                    });
                }
                if let Some(bias) = self.root_bias(address.param) {
                    x = Some(match x {
                        Some(d) => self.s.m.bin(self.cur, Bin::Add, d, bias),
                        None => bias,
                    });
                }
                Ok((address.offset, x))
            }
            _ => Ok((0, None)),
        }
    }

    /// For a root view the host binds as a raw view that may begin before
    /// the title's address (`shader.rs` `USER_VIEW_BIAS`): the bytes to add
    /// to offsets through it. Every root UAV (root SRVs keep the views they
    /// have).
    fn root_bias(&mut self, param: usize) -> Option<V> {
        use super::shader::USER_VIEW_BIAS;
        let rp = *self.x.native.layout.get(param)?;
        // (Title memory by address where the user-data table is spilled:
        // [`Lower::root_memory`].)
        if rp.root != RootType::Descriptor || crate::spill::is_spilled(self.x.native) {
            return None;
        }
        let kind = self
            .x
            .native
            .used
            .iter()
            .find(|u| u.user_data == rp.user_data)
            .map(|u| u.kind);
        (kind == Some(ResourceType::Uav)).then(|| self.host_word(RootType::Other(USER_VIEW_BIAS), rp.slot, 0))
    }

    /// The used-resource entry a descriptor loaded from a table falls in.
    fn used_kind(&self, src: &Source) -> Option<&'a UsedResource> {
        if let Source::Phi { args, .. } | Source::Select { args, .. } | Source::Lanes { args, .. } =
            src
        {
            return self.used_kind(args.first()?);
        }
        if let Source::LanePhi { args, .. } = src {
            return args.iter().flatten().find_map(|a| self.used_kind(a));
        }
        if let Source::Built { address, .. } = src {
            let rp = self.x.native.layout.get(address.param)?;
            return self
                .x
                .native
                .used
                .iter()
                .find(|u| u.root == RootType::Descriptor && u.user_data == rp.user_data);
        }
        let (Source::Loaded { load, first } | Source::Fetched { load, first }) = src else {
            return None;
        };
        let a = self.scalar.get(load)?;
        let rp = self.x.native.layout.get(a.param)?;
        if rp.root != RootType::Table {
            return None;
        }
        let dword = (a.offset / 4) + u32::from(*first);
        self.x
            .native
            .used
            .iter()
            .filter(|u| {
                u.root == RootType::Table
                    && u.user_data == rp.user_data
                    && u.table_offset_dwords <= dword
            })
            .max_by_key(|u| u.table_offset_dwords)
    }

    /// [`super::shader::Shader::heap_handle_at`] in the current block; with
    /// [`sampled_marks_on`], a texture's heap index is kept for
    /// [`Lower::mark_sampled`].
    fn heap_handle_noted(&mut self, index: V, sampler: bool, per_lane: bool, props: (u32, u32), bounded: bool) -> V {
        let h = self.s.heap_handle_at(self.cur, index, sampler, per_lane, props, bounded);
        // A texture (kinds 1 to 9) that is read, not written (no UAV bit).
        let texture = matches!(props.0 & 0xff, 1..=9) && props.0 & 0x1000 == 0;
        if !sampler && !bounded && texture && sampled_marks_on() {
            self.heap_indices.insert(h, (index, per_lane));
        }
        h
    }

    /// With [`sampled_marks_on`]: sets the bit of the heap slot that texture
    /// handle `h` was picked from in [`super::shader::SLOT_SAMPLED`]. For
    /// wave-uniform handles (`!per_lane`, the vast majority of texture
    /// samples), only the first active lane in the wave runs (`WaveIsFirstLane`),
    /// cutting shader ALU and L1/L2 traffic by 32x. The dword is read first,
    /// and the atomic OR runs only for a bit not set yet.
    fn mark_sampled(&mut self, h: V) {
        use super::shader::{SAMPLED_MARKS, SLOT_SAMPLED};
        let Some(&(index, per_lane)) = self.heap_indices.get(&h) else {
            return;
        };
        let wave_at = if !per_lane {
            let first = self.s.op(self.cur, "waveIsFirstLane", Attr::NoUnwind, self.s.t.i1, 110, &[]);
            self.s.flags |= flags::WAVE_OPS;
            Some(self.begin_guarded(Some(first)))
        } else {
            None
        };
        let (i32t, res) = (self.s.t.i32, self.s.t.res_ret);
        let marks = self.s.root_uav_handle(SLOT_SAMPLED);
        let c = self.cur;
        let (k5, k31, k2, one) = (self.s.m.i32(5), self.s.m.i32(31), self.s.m.i32(2), self.s.m.i32(1));
        let last = self.s.m.i32(SAMPLED_MARKS - 1);
        let word = self.s.m.bin(c, Bin::LShr, index, k5);
        let word = self.s.m.bin(c, Bin::And, word, last);
        let byte = self.s.m.bin(c, Bin::Shl, word, k2);
        let shift = self.s.m.bin(c, Bin::And, index, k31);
        let bit = self.s.m.bin(c, Bin::Shl, one, shift);
        let (iu, mask, align) = (self.s.m.undef(i32t), self.s.m.i8(1), self.s.m.i32(4));
        let r = self
            .s
            .op(c, "rawBufferLoad.f32", Attr::ReadOnly, res, 139, &[marks, byte, iu, mask, align]);
        let was = self.s.m.extract(c, r, 0);
        let was = self.as_int(was);
        let has = self.s.m.bin(c, Bin::And, was, bit);
        let zero = self.s.m.i32(0);
        let missing = self.s.m.cmp(c, pred::EQ, has, zero);
        let at = self.begin_guarded(Some(missing));
        let or = self.s.m.i32(2);
        self.s
            .op(self.cur, "atomicBinOp.i32", Attr::NoUnwind, i32t, 78, &[marks, or, byte, iu, iu, bit]);
        self.end_guarded(at, &[]);
        if let Some(wave_at) = wave_at {
            self.end_guarded(wave_at, &[]);
        }
    }

    /// `(root_slot, table_dword)` if `src` is loaded from a fixed offset inside
    /// a `RootType::Table` parameter.
    fn table_place(&self, src: &Source) -> Option<(u8, u32)> {
        let Source::Loaded { load, first } = src else {
            return None;
        };
        let a = self.scalar.get(load)?;
        if a.dynamic.is_some() || a.dynamic2.is_some() || !a.offset.is_multiple_of(4) {
            return None;
        }
        let rp = self.x.native.layout.get(a.param)?;
        if rp.root != RootType::Table {
            return None;
        }
        Some((rp.slot, (a.offset / 4) + u32::from(*first)))
    }

    /// `(root_slot, sampler_entry)` for a sampler loaded from a fixed place of
    /// a sampler table (`16` bytes per sampler) or `RootType::SamplerHeap`.
    fn sampler_place(&self, src: &Source) -> Option<(u8, u32)> {
        let Source::Loaded { load, first } = src else {
            return None;
        };
        if self.x.res.waterfall.loads.contains(load) {
            return None;
        }
        let li = &self.x.p.blocks[load.0].insts[load.1];
        let Fields::Smem { soffset, .. } = &li.fields else {
            return None;
        };
        if let Some((slot, dword)) = self.table_place(src) {
            if !matches!(soffset, Operand::Scalar { code: NULL, .. }) {
                return None;
            }
            return dword.is_multiple_of(4).then_some((slot, dword / 4));
        }
        let a = self.scalar.get(load)?;
        if a.dynamic.is_none()
            && a.dynamic2.is_none()
            && self.x.native.layout.get(a.param).map(|p| p.root) == Some(RootType::SamplerHeap)
        {
            let byte_off = a.offset.wrapping_add(4 * u32::from(*first));
            if byte_off.is_multiple_of(16) && byte_off < 0x8000 {
                return Some((u8::MAX, byte_off / 16));
            }
        }
        None
    }

    /// A join (`Select` or `Phi`) whose every arm loads the exact same static
    /// table entry can use that representative for native promoted bindings.
    fn joined_entry<'t>(&self, src: &'t Source, sampler: bool) -> Option<&'t Source> {
        let (Source::Select { args, .. } | Source::Phi { args, .. }) = src else {
            return None;
        };
        if !joined_tables_enabled() {
            return None;
        }
        let place = |arm: &Source| {
            let Source::Loaded { load, .. } = arm else {
                return None;
            };
            let a = self.scalar.get(load)?;
            let Fields::Smem {
                soffset: Operand::Scalar { code: NULL, .. },
                ..
            } = &self.x.p.blocks[load.0].insts[load.1].fields
            else {
                return None;
            };
            if self.x.res.waterfall.loads.contains(load) || !a.offset.is_multiple_of(4) {
                return None;
            }
            let (slot, dword) = self.table_place(arm)?;
            if sampler {
                self.sampler_place(arm)?;
            } else if !dword.is_multiple_of(8) || self.used_kind(arm)?.kind != ResourceType::Srv {
                return None;
            }
            Some((a.param, slot, dword))
        };
        let first = args.first()?;
        let key = place(first)?;
        args[1..].iter().all(|arm| place(arm) == Some(key)).then_some(first)
    }

    /// Whether any dword written by descriptor load `inst` is also read as a
    /// numeric operand (`getDimensions` / buffer size extraction).
    fn descriptor_load_read_as_numbers(&self, inst: &Inst) -> bool {
        inst.writes.iter().any(|&(_, v)| self.read_as_number(v))
    }

    /// Returns the promoted root-CBV register (`>= PROMOTED_CBV_BASE`) if `src`
    /// is a static, wave-uniform table CBV selected for promotion.
    fn promoted_cbv_reg(&self, src: &Source) -> Option<u8> {
        if self.promoted_cbvs.is_empty() {
            return None;
        }
        let Source::Loaded { load, .. } = src else {
            return None;
        };
        if self.x.res.waterfall.loads.contains(load) {
            return None;
        }
        let (slot, dword) = self.table_place(src)?;
        if !dword.is_multiple_of(8) {
            return None;
        }
        self.promoted_cbvs.get(&(slot, dword / 8)).copied()
    }

    /// Returns the promoted root-SRV register (`>= PROMOTED_SRV_BASE`) if `src`
    /// is a static, wave-uniform constant-offset table buffer SRV selected for promotion.
    fn promoted_srv_reg(&self, src: &Source) -> Option<u8> {
        if self.promoted_srvs.is_empty() {
            return None;
        }
        let Source::Loaded { load, .. } = src else {
            return None;
        };
        if self.x.res.waterfall.loads.contains(load) {
            return None;
        }
        let (slot, dword) = self.table_place(src)?;
        if !dword.is_multiple_of(8) {
            return None;
        }
        self.promoted_srvs
            .get(&(slot, dword / 8))
            .map(|&(t_reg, _)| t_reg)
    }

    /// Returns `(t_reg, base_dxil_shape, props1)` if `src` is a static,
    /// wave-uniform table SRV promoted to a Tier-3 1-DWORD root descriptor table
    /// in [`super::shader::PROMOTED_TABLE_SRV_SPACE`].
    fn promoted_table_srv_info(&self, src: &Source) -> Option<(u8, u8, u32)> {
        if self.promoted_table_srvs.is_empty() {
            return None;
        }
        let Source::Loaded { load, .. } = src else {
            return None;
        };
        if self.x.res.waterfall.loads.contains(load) {
            return None;
        }
        let (slot, dword) = self.table_place(src)?;
        if !dword.is_multiple_of(8) {
            return None;
        }
        self.promoted_table_srvs
            .get(&(slot, dword / 8))
            .map(|&(t_reg, encoded_shape, props1)| (t_reg, encoded_shape & 0x7F, props1))
    }

    /// Returns `(u_reg, base_dxil_shape, props1)` if `src` is a static table
    /// UAV promoted to a 1-DWORD root descriptor table.
    fn promoted_table_uav_info(&self, src: &Source) -> Option<(u8, u8, u32)> {
        if self.promoted_table_uavs.is_empty() {
            return None;
        }
        let Source::Loaded { load, .. } = src else {
            return None;
        };
        if self.x.res.waterfall.loads.contains(load) {
            return None;
        }
        let (slot, dword) = self.table_place(src)?;
        if !dword.is_multiple_of(8) {
            return None;
        }
        self.promoted_table_uavs
            .get(&(slot, dword / 8))
            .map(|&(u_reg, encoded_shape, props1)| (u_reg, encoded_shape & 0x7F, props1))
    }

    /// Unpacks the 2-bit alignment shift (`0, 4, 8, or 12` bytes) from
    /// [`super::shader::USER_PROMOTED_SRV_SHIFTS`] for a promoted raw buffer
    /// SRV/UAV; `None` for non-promoted or non-raw resources.
    fn promoted_raw_shift(&mut self, src: &Source) -> Option<V> {
        let k = if let Some(t_reg) = self.promoted_srv_reg(src) {
            u32::from(t_reg - super::shader::PROMOTED_SRV_BASE)
        } else if let Some((t_reg, 11, 0)) = self.promoted_table_srv_info(src) {
            u32::from(15u8.saturating_sub(t_reg))
        } else if let Some((u_reg, 11, 0)) = self.promoted_table_uav_info(src) {
            u32::from(
                15u8.saturating_sub(self.raw_uav_shift_base)
                    .saturating_sub(u_reg),
            )
        } else {
            return None;
        };
        let packed = self.host_word(
            RootType::Other(super::shader::USER_PROMOTED_SRV_SHIFTS),
            0,
            0,
        );
        let c = self.cur;
        let shift = if k == 0 {
            let m3 = self.s.m.i32(3);
            let two = self.s.m.i32(2);
            let lo = self.s.m.bin(c, Bin::And, packed, m3);
            self.s.m.bin(c, Bin::Shl, lo, two)
        } else if k == 1 {
            let m12 = self.s.m.i32(12);
            self.s.m.bin(c, Bin::And, packed, m12)
        } else {
            let s = self.s.m.i32(2 * k - 2);
            let m12 = self.s.m.i32(12);
            let r = self.s.m.bin(c, Bin::LShr, packed, s);
            self.s.m.bin(c, Bin::And, r, m12)
        };
        Some(shift)
    }

    /// Saturating byte offset addition `min(off + shift, u32::MAX)` so an
    /// out-of-bounds console offset never wraps back in bounds.
    fn shifted_promoted(&mut self, off: V, shift: V) -> V {
        let c = self.cur;
        let sum = self.s.m.bin(c, Bin::Add, off, shift);
        let wrapped = self.s.m.cmp(c, pred::IULT, sum, off);
        let max = self.s.m.i32(u32::MAX);
        self.s.m.select(c, wrapped, max, sum)
    }

    /// Runs the unified 64-DWORD ABI planner (or sequential fallback when
    /// `VICTORY_UNIFIED_ABI_PLANNER=0`) before lowering instructions.
    fn plan_abi(&mut self) {
        if !promote_bindings_enabled() {
            return;
        }
        if super::abi::unified() {
            self.plan_unified();
        } else {
            self.promoted_cbvs = self.plan_promoted_cbvs();
            self.promoted_srvs = self.plan_promoted_srvs();
            self.promoted_table_srvs = self.plan_promoted_table_srvs();
        }
    }

    /// Table places reserved by hardware-RT TLAS bindings (`t232..=t243`) so
    /// the ABI planner never promotes them as regular buffer/texture SRVs.
    fn tlas_banned_places(&self) -> HashSet<(u8, u32)> {
        self.tlas_srvs
            .iter()
            .filter(|&&(_, _, dword)| dword.is_multiple_of(8))
            .map(|&(_, slot, dword)| (slot, dword / 8))
            .collect()
    }

    fn cbv_promotion_on(&self) -> bool {
        if !promote_bindings_enabled() {
            return false;
        }
        let stage = self.x.native.stage;
        match cbv_promotion_mode() {
            StagePromoMode::Off => false,
            StagePromoMode::All => {
                matches!(stage, HwStage::Cs | HwStage::Ps | HwStage::Vs | HwStage::Ms)
            }
            StagePromoMode::Cs => stage == HwStage::Cs,
            StagePromoMode::Ps => stage == HwStage::Ps,
        }
    }

    fn srv_promotion_on(&self) -> bool {
        if !promote_bindings_enabled() {
            return false;
        }
        let stage = self.x.native.stage;
        match srv_promotion_mode() {
            StagePromoMode::Off => false,
            StagePromoMode::All => {
                matches!(stage, HwStage::Cs | HwStage::Ps | HwStage::Vs | HwStage::Ms)
            }
            StagePromoMode::Cs => stage == HwStage::Cs,
            StagePromoMode::Ps => stage == HwStage::Ps,
        }
    }

    fn table_srv_promotion(&self) -> Option<(bool, bool)> {
        if !promote_bindings_enabled() {
            return None;
        }
        let stage = self.x.native.stage;
        let any = matches!(stage, HwStage::Cs | HwStage::Ps | HwStage::Vs | HwStage::Ms);
        match table_srv_promotion_mode() {
            TableSrvPromoMode::Off => None,
            TableSrvPromoMode::All => any.then_some((true, true)),
            TableSrvPromoMode::RawOnly => any.then_some((true, false)),
            TableSrvPromoMode::TexOnly => any.then_some((false, true)),
            TableSrvPromoMode::Cs => (stage == HwStage::Cs).then_some((true, true)),
            TableSrvPromoMode::Ps => (stage == HwStage::Ps).then_some((true, true)),
        }
    }

    /// Whether IR site `(b, i)` is reachable and not eliminated by hardware-RT
    /// `RayQuery` lifting, so ABI planning never spends root-signature budget,
    /// bans live bindings, or leaves bundle/UAV register holes from dead BVH
    /// traversal instructions.
    fn is_live_abi_site(&self, b: usize, i: usize) -> bool {
        self.rpo.get(b).copied().unwrap_or(usize::MAX) != usize::MAX
            && !self.rq.is_eliminated(b, i)
    }

    /// Estimated fixed root-signature DWORDs before any promoted bindings.
    fn abi_fixed_dwords(&self) -> u32 {
        let stage = self.x.native.stage;
        let first = self.user_first();
        let ud_raw = self
            .x
            .native
            .layout
            .iter()
            .map(|e| u32::from(e.user_data) + e.sgprs)
            .max()
            .unwrap_or(0)
            .saturating_sub(first);
        // Reserve room inside `b0` for `USER_PROMOTED_SRV_SHIFTS` (1 dword) and,
        // on NVIDIA graphics stages, `USER_ZERO` (1 dword), rounded to 4-dword granularity.
        let extra_ud = 1 + u32::from(user_zero_wanted(stage));
        let ud_with_host = (ud_raw + extra_ud).next_multiple_of(4).min(32);
        let root_desc_dw = self
            .x
            .native
            .layout
            .iter()
            .enumerate()
            .filter(|&(param, e)| {
                e.root == RootType::Descriptor
                    && (self
                        .x
                        .native
                        .used
                        .iter()
                        .any(|u| u.root == RootType::Descriptor && u.user_data == e.user_data)
                        || self.descriptors.iter().any(|(&((b, i), _), s)| {
                            self.is_live_abi_site(b, i)
                                && s.leaves().into_iter().any(|l| {
                                    matches!(l, Source::Built { address, .. } if address.param == param)
                                })
                        }))
            })
            .count() as u32
            * 2;
        let uses_heap_buf = self.x.p.blocks.iter().enumerate().any(|(b, block)| {
            block.insts.iter().enumerate().any(|(i, inst)| {
                self.is_live_abi_site(b, i)
                    && matches!(&inst.fields, Fields::Smem { .. } | Fields::Buffer { .. })
                    && self.descriptors.get(&((b, i), false)).is_some_and(|src| {
                        src.leaves().into_iter().any(|l| {
                            matches!(
                                l,
                                Source::Fetched { .. }
                                    | Source::Lanes { .. }
                                    | Source::LanePhi { .. }
                            )
                        })
                    })
            })
        });
        let sys_dw = if uses_heap_buf { 4 } else { 2 };
        let has_mem = self
            .scalar
            .iter()
            .any(|(&(b, i), a)| self.is_live_abi_site(b, i) && a.param == MEMORY);
        let mem_dw = if has_mem { 4 } else { 0 };
        let rt_dw = (self.tlas_srvs.len() as u32) * 2;
        ud_with_host + root_desc_dw + sys_dw + mem_dw + rt_dw + ABI_SHRINK.get()
    }

    fn cbv_candidates(&self, depth: Option<&[u32]>) -> Vec<((u8, u32), u64)> {
        let mut counts: BTreeMap<(u8, u32), u64> = BTreeMap::new();
        let mut banned = self.tlas_banned_places();
        let ban_leaves = |src: &Source, banned: &mut HashSet<(u8, u32)>| {
            for leaf in src.leaves() {
                if let Some((slot, dword)) = self.table_place(leaf)
                    && dword.is_multiple_of(8)
                {
                    banned.insert((slot, dword / 8));
                }
            }
        };
        for (b, block) in self.x.p.blocks.iter().enumerate() {
            for (i, inst) in block.insts.iter().enumerate() {
                if !self.is_live_abi_site(b, i) {
                    continue;
                }
                let site = (b, i);
                let Some(&src) = self.descriptors.get(&(site, false)) else {
                    continue;
                };
                let cbv_read = match &inst.fields {
                    Fields::Smem { .. } => {
                        self.used_kind(src).is_some_and(|u| u.kind == ResourceType::Cbv)
                    }
                    Fields::Buffer { .. } => {
                        let name = inst.name();
                        let typed = name.contains("_format_");
                        let is_load = name.contains("_load_");
                        !typed
                            && is_load
                            && self.used_kind(src).is_some_and(|u| u.kind == ResourceType::Cbv)
                    }
                    _ => false,
                };
                if cbv_read {
                    if let Source::Loaded { load, .. } = src
                        && !self.x.res.waterfall.loads.contains(load)
                        && let Some((slot, dword)) = self.table_place(src)
                        && dword.is_multiple_of(8)
                    {
                        *counts.entry((slot, dword / 8)).or_insert(0) += use_weight_at(depth, b);
                    } else {
                        ban_leaves(src, &mut banned);
                    }
                } else {
                    ban_leaves(src, &mut banned);
                }
            }
        }
        counts
            .into_iter()
            .filter(|(k, _)| !banned.contains(k))
            .collect()
    }

    fn const_srv_candidates(
        &self,
        mut banned: HashSet<(u8, u32)>,
        depth: Option<&[u32]>,
    ) -> Vec<((u8, u32), (u64, u32))> {
        const MAX_CONST_SRV_BYTES: u32 = 0x1_0000;
        let mut stats: BTreeMap<(u8, u32), (u64, u32)> = BTreeMap::new();
        banned.extend(self.tlas_banned_places());
        let ban_leaves = |src: &Source, banned: &mut HashSet<(u8, u32)>| {
            for leaf in src.leaves() {
                if let Some((slot, dword)) = self.table_place(leaf)
                    && dword.is_multiple_of(8)
                {
                    banned.insert((slot, dword / 8));
                }
            }
        };
        for &load_site in self.scalar.keys() {
            if !self.is_live_abi_site(load_site.0, load_site.1) {
                continue;
            }
            let load_inst = &self.x.p.blocks[load_site.0].insts[load_site.1];
            if self.descriptor_load_read_as_numbers(load_inst) {
                for first in (0u8..16).step_by(4) {
                    let probe = Source::Loaded { load: load_site, first };
                    if let Some((slot, dword)) = self.table_place(&probe)
                        && dword.is_multiple_of(8)
                    {
                        banned.insert((slot, dword / 8));
                    }
                }
            }
        }
        for (b, block) in self.x.p.blocks.iter().enumerate() {
            for (i, inst) in block.insts.iter().enumerate() {
                if !self.is_live_abi_site(b, i) {
                    continue;
                }
                let site = (b, i);
                let Some(&src) = self.descriptors.get(&(site, false)) else {
                    continue;
                };
                let const_srv_end = match &inst.fields {
                    Fields::Smem { offset, soffset, .. }
                        if matches!(soffset, Operand::Scalar { code: NULL, .. })
                            && *offset >= 0
                            && (*offset as u32).is_multiple_of(4)
                            && self.used_kind(src).is_some_and(|u| u.kind == ResourceType::Srv) =>
                    {
                        let count = match inst.name().strip_prefix("s_buffer_load_dword") {
                            Some("") => Some(1u32),
                            Some("x2") => Some(2),
                            Some("x4") => Some(4),
                            Some("x8") => Some(8),
                            Some("x16") => Some(16),
                            _ => None,
                        };
                        count
                            .and_then(|c| (*offset as u32).checked_add(4 * c))
                            .filter(|&end| end > 0 && end <= MAX_CONST_SRV_BYTES)
                    }
                    Fields::Buffer {
                        soffset,
                        offset,
                        offen: false,
                        idxen: false,
                        format: None,
                        lds: false,
                        tfe: false,
                        ..
                    } if matches!(
                        soffset,
                        Operand::Scalar { code: NULL, .. } | Operand::Const(128)
                    ) && u32::from(*offset).is_multiple_of(4)
                        && self.used_kind(src).is_some_and(|u| u.kind == ResourceType::Srv) =>
                    {
                        let count = match inst.name().strip_prefix("buffer_load_dword") {
                            Some("") => Some(1u32),
                            Some("x2") => Some(2),
                            Some("x3") => Some(3),
                            Some("x4") => Some(4),
                            _ => None,
                        };
                        count
                            .and_then(|c| u32::from(*offset).checked_add(4 * c))
                            .filter(|&end| end > 0 && end <= MAX_CONST_SRV_BYTES)
                    }
                    _ => None,
                };
                if let Some(end) = const_srv_end
                    && let Source::Loaded { load, .. } = src
                    && !self.x.res.waterfall.loads.contains(load)
                    && let Some((slot, dword)) = self.table_place(src)
                    && dword.is_multiple_of(8)
                {
                    let e = stats.entry((slot, dword / 8)).or_insert((0, 0));
                    e.0 += use_weight_at(depth, b);
                    e.1 = e.1.max(end);
                } else {
                    ban_leaves(src, &mut banned);
                }
            }
        }
        stats
            .into_iter()
            .filter(|(k, _)| !banned.contains(k))
            .collect()
    }

    fn table_srv_candidates(
        &self,
        mut banned: HashSet<(u8, u32)>,
        depth: Option<&[u32]>,
    ) -> Vec<((u8, u32), (u64, (u8, u32)))> {
        let mut stats: BTreeMap<(u8, u32), (u64, (u8, u32))> = BTreeMap::new();
        banned.extend(self.tlas_banned_places());
        let ban_leaves = |src: &Source, banned: &mut HashSet<(u8, u32)>| {
            for leaf in src.leaves() {
                if let Some((slot, dword)) = self.table_place(leaf)
                    && dword.is_multiple_of(8)
                {
                    banned.insert((slot, dword / 8));
                }
            }
        };
        for &load_site in self.scalar.keys() {
            if !self.is_live_abi_site(load_site.0, load_site.1) {
                continue;
            }
            let load_inst = &self.x.p.blocks[load_site.0].insts[load_site.1];
            if self.descriptor_load_read_as_numbers(load_inst) {
                for first in (0u8..16).step_by(4) {
                    let probe = Source::Loaded { load: load_site, first };
                    if let Some((slot, dword)) = self.table_place(&probe)
                        && dword.is_multiple_of(8)
                    {
                        banned.insert((slot, dword / 8));
                    }
                }
            }
        }
        for (b, block) in self.x.p.blocks.iter().enumerate() {
            for (i, inst) in block.insts.iter().enumerate() {
                if !self.is_live_abi_site(b, i) {
                    continue;
                }
                let site = (b, i);
                let Some(&src) = self.descriptors.get(&(site, false)) else {
                    continue;
                };
                let src = if matches!(&inst.fields, Fields::Image { .. }) {
                    self.joined_entry(src, false).unwrap_or(src)
                } else {
                    src
                };
                let used = self.used_kind(src);
                let name = inst.name();
                let cand: Option<(u8, u32, u64)> = match &inst.fields {
                    Fields::Smem { .. }
                        if name.starts_with("s_buffer_load_dword")
                            && used.is_some_and(|u| u.kind == ResourceType::Srv) =>
                    {
                        Some((11, 0, 2))
                    }
                    Fields::Buffer {
                        offset,
                        offen,
                        idxen,
                        format,
                        lds,
                        tfe,
                        ..
                    } if !*lds && !*tfe && used.is_some_and(|u| u.kind == ResourceType::Srv) => {
                        let store = name.starts_with("buffer_store_");
                        let atomic = name.starts_with("buffer_atomic_");
                        let d16 = name.starts_with("buffer_") && name.contains("_format_d16_");
                        let typed = name.contains("_format_") && format.is_none();
                        let is_load = name.starts_with("buffer_load_")
                            || (format.is_some() && name.starts_with("tbuffer_load_format_"));
                        if !store && !atomic && is_load {
                            let u = used.unwrap();
                            if !typed || format.is_some() {
                                let stride_ok = !*idxen
                                    || (format.is_none()
                                        && (u.stride == 1
                                            || (u.stride >= 4 && u.stride.is_multiple_of(4))));
                                stride_ok.then_some((11, 0, 2))
                            } else if !d16 && !*offen && *offset == 0 {
                                Some((10, 0x409, 1))
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    }
                    Fields::Image {
                        dim, tfe, lwe, ..
                    } if !*tfe
                        && !*lwe
                        && !name.starts_with("image_store")
                        && !name.starts_with("image_atomic_")
                        && used.is_some_and(|u| u.kind == ResourceType::Srv) =>
                    {
                        let shape = match dim {
                            0 => Some(1u8),
                            1 => Some(2u8),
                            2 => Some(4u8),
                            3 if name.starts_with("image_sample")
                                || name.starts_with("image_gather")
                                || name == "image_get_resinfo" =>
                            {
                                Some(5u8)
                            }
                            4 => Some(6u8),
                            5 => Some(7u8),
                            _ => None,
                        };
                        let valid_op = matches!(
                            name,
                            "image_sample"
                                | "image_sample_o"
                                | "image_sample_cl"
                                | "image_sample_lz"
                                | "image_sample_l"
                                | "image_sample_lz_o"
                                | "image_sample_b"
                                | "image_sample_b_cl"
                                | "image_sample_c_lz"
                                | "image_sample_d"
                                | "image_sample_d_cl"
                                | "image_sample_d_g16"
                                | "image_sample_d_cl_g16"
                                | "image_get_lod"
                                | "image_sample_c"
                                | "image_sample_c_cl"
                                | "image_gather4"
                                | "image_gather4_lz"
                                | "image_gather4_lz_o"
                                | "image_gather4_l"
                                | "image_gather4_l_o"
                                | "image_load"
                                | "image_load_mip"
                                | "image_get_resinfo"
                        );
                        shape.filter(|_| valid_op).map(|s| (s, 0x409u32, 1))
                    }
                    _ => None,
                };
                if let Some((shape, props1, weight)) = cand
                    && let Source::Loaded { load, .. } = src
                    && !self.x.res.waterfall.loads.contains(load)
                    && let Some((slot, dword)) = self.table_place(src)
                    && dword.is_multiple_of(8)
                {
                    let key = (slot, dword / 8);
                    let weight = weight.saturating_mul(use_weight_at(depth, b));
                    match stats.get_mut(&key) {
                        Some((score, existing)) => {
                            if *existing != (shape, props1) {
                                banned.insert(key);
                            } else {
                                *score = score.saturating_add(weight);
                            }
                        }
                        None => {
                            stats.insert(key, (weight, (shape, props1)));
                        }
                    }
                } else {
                    ban_leaves(src, &mut banned);
                }
            }
        }
        stats
            .into_iter()
            .filter(|(k, _)| !banned.contains(k))
            .collect()
    }

    fn table_uav_candidates(
        &self,
        depth: Option<&[u32]>,
        allow_raw: bool,
    ) -> Vec<((u8, u32), (u64, (u8, u32)))> {
        let mut stats: BTreeMap<(u8, u32), (u64, (u8, u32))> = BTreeMap::new();
        let mut banned = self.tlas_banned_places();
        let ban_leaves = |src: &Source, banned: &mut HashSet<(u8, u32)>| {
            for leaf in src.leaves() {
                if let Some((slot, dword)) = self.table_place(leaf)
                    && dword.is_multiple_of(8)
                {
                    banned.insert((slot, dword / 8));
                }
            }
        };
        for &load_site in self.scalar.keys() {
            if !self.is_live_abi_site(load_site.0, load_site.1) {
                continue;
            }
            let load_inst = &self.x.p.blocks[load_site.0].insts[load_site.1];
            if self.descriptor_load_read_as_numbers(load_inst) {
                for first in (0u8..16).step_by(4) {
                    let probe = Source::Loaded { load: load_site, first };
                    if let Some((slot, dword)) = self.table_place(&probe)
                        && dword.is_multiple_of(8)
                    {
                        banned.insert((slot, dword / 8));
                    }
                }
            }
        }
        for (b, block) in self.x.p.blocks.iter().enumerate() {
            for (i, inst) in block.insts.iter().enumerate() {
                if !self.is_live_abi_site(b, i) {
                    continue;
                }
                let Some(&src) = self.descriptors.get(&((b, i), false)) else {
                    continue;
                };
                if self.ordered.contains(&(b, i))
                    || self.entry(src).is_some_and(|e| self.coherent.contains(&e))
                {
                    ban_leaves(src, &mut banned);
                    continue;
                }
                let name = inst.name();
                let cand: Option<(u8, u32)> = match &inst.fields {
                    Fields::Image {
                        dim,
                        tfe,
                        lwe,
                        dmask,
                        ..
                    } if !*tfe && !*lwe && !name.starts_with("image_atomic_") => {
                        let store = name == "image_store";
                        let uav = store
                            || self
                                .used_kind(src)
                                .is_some_and(|u| u.kind == ResourceType::Uav);
                        let shape = match dim {
                            0 => Some(1u8),
                            1 => Some(2u8),
                            2 => Some(4u8),
                            4 => Some(6u8),
                            5 => Some(7u8),
                            _ => None,
                        };
                        let load = matches!(name, "image_load" | "image_load_mip");
                        match shape {
                            Some(shape) if uav && store && *dmask == 0xF && !self.is_counter(src) => {
                                Some((shape, 0x409))
                            }
                            Some(shape) if uav && (load || name == "image_get_resinfo") => {
                                Some((shape, 0x409))
                            }
                            _ => None,
                        }
                    }
                    Fields::Buffer {
                        offen,
                        idxen,
                        offset,
                        format,
                        lds,
                        tfe,
                        ..
                    } if !*lds && !*tfe => {
                        let store = name.starts_with("buffer_store_");
                        let atomic = name.starts_with("buffer_atomic_");
                        let is_load = name.starts_with("buffer_load_")
                            || (format.is_some() && name.starts_with("tbuffer_load_format_"));
                        let used = self.used_kind(src);
                        let is_cbv = used.is_some_and(|u| u.kind == ResourceType::Cbv);
                        let uav = !is_cbv
                            && (store
                                || atomic
                                || used.is_some_and(|u| u.kind == ResourceType::Uav));
                        if !uav {
                            None
                        } else {
                            let typed = name.contains("_format_") && format.is_none();
                            if !typed || format.is_some() {
                                let stride_ok = !*idxen
                                    || (format.is_none()
                                        && used.is_some_and(|u| {
                                            u.stride == 1
                                                || (u.stride >= 4 && u.stride.is_multiple_of(4))
                                        }));
                                (allow_raw && (store || atomic || is_load) && stride_ok)
                                    .then_some((11u8, 0u32))
                            } else if format.is_none()
                                && !*offen
                                && *offset == 0
                                && !atomic
                                && !name.contains("_format_d16_")
                                && (store || is_load)
                            {
                                Some((10u8, 0x409))
                            } else {
                                None
                            }
                        }
                    }
                    _ => None,
                };
                if let Some(kind) = cand
                    && let Source::Loaded { load, .. } = src
                    && !self.x.res.waterfall.loads.contains(load)
                    && let Some((slot, dword)) = self.table_place(src)
                    && dword.is_multiple_of(8)
                {
                    let key = (slot, dword / 8);
                    let weight = use_weight_at(depth, b);
                    match stats.get_mut(&key) {
                        Some((score, existing)) => {
                            if *existing != kind {
                                banned.insert(key);
                            } else {
                                *score = score.saturating_add(weight);
                            }
                        }
                        None => {
                            stats.insert(key, (weight, kind));
                        }
                    }
                } else {
                    ban_leaves(src, &mut banned);
                }
            }
        }
        stats
            .into_iter()
            .filter(|(k, _)| !banned.contains(k))
            .collect()
    }

    fn sampler_candidates(
        &self,
        depth: Option<&[u32]>,
    ) -> BTreeMap<u8, BTreeMap<u32, (u64, Option<bool>)>> {
        let mut tables: BTreeMap<u8, BTreeMap<u32, (u64, Option<bool>)>> = BTreeMap::new();
        for (b, block) in self.x.p.blocks.iter().enumerate() {
            for (i, inst) in block.insts.iter().enumerate() {
                if !self.is_live_abi_site(b, i) {
                    continue;
                }
                let Some(&src) = self.descriptors.get(&((b, i), true)) else {
                    continue;
                };
                let src = self.joined_entry(src, true).unwrap_or(src);
                let Some((slot, k)) = self.sampler_place(src) else {
                    continue;
                };
                let cmp = matches!(
                    inst.name(),
                    "image_sample_c" | "image_sample_c_cl" | "image_sample_c_lz"
                );
                let e = tables
                    .entry(slot)
                    .or_default()
                    .entry(k)
                    .or_insert((0, Some(cmp)));
                e.0 = e.0.saturating_add(use_weight_at(depth, b));
                if e.1 != Some(cmp) {
                    e.1 = None;
                }
            }
        }
        tables
    }

    /// Unified 64-DWORD greedy binding planner (`VICTORY_UNIFIED_ABI_PLANNER`,
    /// [`super::abi`]).
    fn plan_unified(&mut self) {
        use super::abi::{self, Candidate, Kind};
        let stage = self.x.native.stage;
        let cap = match stage {
            HwStage::Cs => super::stage_root_cap(stage) - 4,
            HwStage::Ps | HwStage::Vs | HwStage::Ms => super::stage_root_cap(stage),
            _ => return,
        };
        let budget = cap.saturating_sub(self.abi_fixed_dwords());
        if budget == 0 {
            return;
        }
        let depth = abi::loop_depths(&self.x.p.blocks);
        let depth = Some(&depth[..]);
        let (allow_raw, allow_tex) = self.table_srv_promotion().unwrap_or((false, false));
        let mut candidates: Vec<Candidate> = Vec::new();
        if self.cbv_promotion_on() {
            for (place, uses) in self.cbv_candidates(depth) {
                candidates.push(Candidate {
                    place,
                    kind: Kind::Cbv,
                    weight: uses.saturating_mul(4),
                });
            }
        }
        let mut taken: HashSet<(u8, u32)> = candidates.iter().map(|c| c.place).collect();
        if self.srv_promotion_on() {
            let threshold = bounded_root_bytes();
            for (place, (uses, max_bytes)) in self.const_srv_candidates(taken.clone(), depth) {
                let kind = if allow_raw && threshold > 0 && max_bytes >= threshold {
                    Kind::Raw
                } else {
                    Kind::ConstRaw { max_bytes }
                };
                candidates.push(Candidate {
                    place,
                    kind,
                    weight: uses.saturating_mul(3),
                });
                taken.insert(place);
            }
        }
        if allow_raw || allow_tex {
            for (place, (weight, (shape, props1))) in
                self.table_srv_candidates(HashSet::new(), depth)
            {
                if taken.contains(&place) {
                    continue;
                }
                if shape == 11 {
                    if allow_raw {
                        candidates.push(Candidate {
                            place,
                            kind: Kind::Raw,
                            weight,
                        });
                    }
                } else if allow_tex {
                    candidates.push(Candidate {
                        place,
                        kind: Kind::View { shape, props1 },
                        weight,
                    });
                }
            }
        }
        let root_descriptors = self
            .x
            .native
            .layout
            .iter()
            .filter(|e| e.root == RootType::Descriptor)
            .count();
        let uavs = if abi::promote_table_uavs()
            && matches!(stage, HwStage::Cs | HwStage::Ps)
            && self.ordered.is_empty()
        {
            abi::MOST_UAVS.saturating_sub(root_descriptors)
        } else {
            0
        };
        if uavs > 0 {
            for (place, (weight, (shape, props1))) in self.table_uav_candidates(depth, allow_raw) {
                let w = if shape == 11 {
                    weight.saturating_mul(2)
                } else {
                    weight
                };
                candidates.push(Candidate {
                    place,
                    kind: Kind::Uav { shape, props1 },
                    weight: w,
                });
            }
        }
        let sampler_tables = if abi::promote_samplers() {
            self.sampler_candidates(depth)
        } else {
            BTreeMap::new()
        };
        for (&slot, samplers) in &sampler_tables {
            let kept: Vec<(u32, u64)> = samplers
                .iter()
                .filter(|(_, v)| v.1.is_some())
                .map(|(&k, v)| (k, v.0))
                .collect();
            let (Some(&(first, _)), Some(&(last, _))) = (kept.first(), kept.last()) else {
                continue;
            };
            let count = last - first + 1;
            if count > 64 {
                continue;
            }
            let weight = kept.iter().fold(0u64, |a, k| a.saturating_add(k.1));
            candidates.push(Candidate {
                place: (slot, first),
                kind: Kind::Samplers { count: count as u8 },
                weight,
            });
        }
        if stage_weights_enabled() {
            for candidate in &mut candidates {
                candidate.weight = candidate
                    .weight
                    .saturating_mul(abi::stage_weight(stage, candidate.kind));
            }
        }
        let plan = abi::plan(
            &candidates,
            abi::Limits {
                budget,
                bundle: abi::bundle_mode(),
                raw_views: abi::RAW_VIEWS,
                raw_tables: allow_raw,
                allow_bundle_raw: matches!(stage, HwStage::Ps | HwStage::Cs),
                uavs,
            },
        );
        debug_assert!(plan.dwords() <= budget);
        for (idx, &place) in plan.cbvs.iter().enumerate() {
            self.promoted_cbvs
                .insert(place, super::shader::PROMOTED_CBV_BASE + idx as u8);
        }
        for (idx, &(place, max_bytes)) in plan.root_srvs.iter().enumerate() {
            self.promoted_srvs.insert(
                place,
                (super::shader::PROMOTED_SRV_BASE + idx as u8, max_bytes.max(16)),
            );
        }
        let mut reg = 0u8;
        if plan.bundle_raw {
            self.bundle_first = Some(0);
        }
        self.raw_uav_shift_base = plan.raw_tables.len() as u8;
        for &place in &plan.raw_tables {
            self.promoted_table_srvs.insert(place, (reg, 11, 0));
            reg += 1;
        }
        let encoded = |shape: u8, props1: u32| shape | if props1 == 0x405 { 0x80 } else { 0 };
        for &(place, shape, props1) in &plan.views {
            self.promoted_table_srvs
                .insert(place, (reg, encoded(shape, props1), props1));
            reg += 1;
        }
        if !plan.bundled.is_empty() {
            if !plan.bundle_raw {
                self.bundle_first = Some(reg);
            }
            for &(place, shape, props1) in &plan.bundled {
                self.promoted_table_srvs
                    .insert(place, (reg, encoded(shape, props1), props1));
                reg += 1;
            }
        }
        for (idx, &(place, shape, props1)) in plan.uavs.iter().enumerate() {
            let enc = if shape == 11 {
                11
            } else {
                encoded(shape, props1)
            };
            self.promoted_table_uavs
                .insert(place, (idx as u8, enc, props1));
        }
        let mut s_reg = 0u8;
        for &((slot, first), count) in &plan.samplers {
            if u32::from(s_reg) + u32::from(count) > 128 {
                break;
            }
            for (&k, &(_, cmp)) in &sampler_tables[&slot] {
                if let Some(cmp) = cmp
                    && k >= first
                    && k - first < u32::from(count)
                {
                    self.promoted_samplers
                        .insert((slot, k), (s_reg + (k - first) as u8, cmp));
                }
            }
            self.promoted_sampler_tables
                .push((s_reg, slot, first, count));
            s_reg += count;
        }
    }

    fn plan_promoted_cbvs(&self) -> BTreeMap<(u8, u32), u8> {
        if !self.cbv_promotion_on() {
            return BTreeMap::new();
        }
        let stage = self.x.native.stage;
        let base_dw = self.abi_fixed_dwords();
        let max_promoted = match stage {
            HwStage::Cs => 14.min(60u32.saturating_sub(base_dw) / 2) as usize,
            HwStage::Ps => 8.min(36u32.saturating_sub(base_dw) / 2) as usize,
            HwStage::Vs | HwStage::Ms => 3.min(28u32.saturating_sub(base_dw) / 2) as usize,
            _ => 0,
        };
        if max_promoted == 0 {
            return BTreeMap::new();
        }
        let mut ranked = self.cbv_candidates(None);
        ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        ranked.truncate(max_promoted);
        ranked
            .into_iter()
            .enumerate()
            .map(|(idx, (place, _))| (place, super::shader::PROMOTED_CBV_BASE + idx as u8))
            .collect()
    }

    fn plan_promoted_srvs(&self) -> BTreeMap<(u8, u32), (u8, u32)> {
        if !self.srv_promotion_on() {
            return BTreeMap::new();
        }
        let stage = self.x.native.stage;
        let base_dw = self.abi_fixed_dwords() + (self.promoted_cbvs.len() as u32) * 2;
        let max_promoted = match stage {
            HwStage::Cs => 12.min(60u32.saturating_sub(base_dw) / 2) as usize,
            HwStage::Ps => 6.min(36u32.saturating_sub(base_dw) / 2) as usize,
            HwStage::Vs | HwStage::Ms => 3.min(28u32.saturating_sub(base_dw) / 2) as usize,
            _ => 0,
        };
        if max_promoted == 0 {
            return BTreeMap::new();
        }
        let mut ranked = self.const_srv_candidates(self.promoted_cbvs.keys().copied().collect(), None);
        ranked.sort_by(|a, b| b.1.0.cmp(&a.1.0).then_with(|| a.0.cmp(&b.0)));
        ranked.truncate(max_promoted);
        ranked
            .into_iter()
            .enumerate()
            .map(|(idx, (place, (_, max_bytes)))| {
                (place, (super::shader::PROMOTED_SRV_BASE + idx as u8, max_bytes.max(16)))
            })
            .collect()
    }

    fn plan_promoted_table_srvs(&self) -> BTreeMap<(u8, u32), (u8, u8, u32)> {
        let Some((allow_raw, allow_tex)) = self.table_srv_promotion() else {
            return BTreeMap::new();
        };
        let stage = self.x.native.stage;
        let base_dw = self.abi_fixed_dwords()
            + (self.promoted_cbvs.len() as u32) * 2
            + (self.promoted_srvs.len() as u32) * 2;
        let max_promoted = match stage {
            HwStage::Cs => 20.min(58u32.saturating_sub(base_dw)) as usize,
            HwStage::Ps => 12.min(34u32.saturating_sub(base_dw)) as usize,
            HwStage::Vs | HwStage::Ms => 6.min(24u32.saturating_sub(base_dw)) as usize,
            _ => 0,
        };
        if max_promoted == 0 {
            return BTreeMap::new();
        }
        let max_raw_promoted = if allow_raw {
            16usize.saturating_sub(self.promoted_srvs.len())
        } else {
            0
        };
        let banned: HashSet<(u8, u32)> = self
            .promoted_cbvs
            .keys()
            .chain(self.promoted_srvs.keys())
            .copied()
            .collect();
        let mut ranked: Vec<((u8, u32), (u64, (u8, u32)))> = self
            .table_srv_candidates(banned, None)
            .into_iter()
            .filter(|(_, (_, (shape, _)))| {
                (*shape == 11 && max_raw_promoted > 0) || (*shape != 11 && allow_tex)
            })
            .collect();
        ranked.sort_by(|a, b| b.1.0.cmp(&a.1.0).then_with(|| a.0.cmp(&b.0)));
        let mut picked_raw = Vec::new();
        let mut picked_tex = Vec::new();
        for (place, (_, (shape, props1))) in ranked {
            if picked_raw.len() + picked_tex.len() >= max_promoted {
                break;
            }
            if shape == 11 {
                if picked_raw.len() >= max_raw_promoted {
                    continue;
                }
                picked_raw.push((place, shape, props1));
            } else {
                picked_tex.push((place, shape, props1));
            }
        }
        let mut out = BTreeMap::new();
        for (next_reg, (place, shape, props1)) in picked_raw.into_iter().chain(picked_tex).enumerate() {
            let encoded_shape = shape | if props1 == 0x405 { 0x80 } else { 0 };
            out.insert(place, (next_reg as u8, encoded_shape, props1));
        }
        out
    }

    /// A handle for the descriptor `src` read at `site`.
    fn handle(
        &mut self,
        site: Site,
        src: &Source,
        sampler: bool,
        props: (u32, u32),
    ) -> Result<V, Why> {
        if let Some(entry) = self.joined_entry(src, sampler) {
            if sampler {
                let cmp = props.0 & 0x8000 != 0;
                if let Some(place) = self.sampler_place(entry)
                    && let Some(&(reg, compare)) = self.promoted_samplers.get(&place)
                    && cmp == compare
                {
                    return Ok(self.s.table_sampler_handle(reg, cmp));
                }
            } else if matches!(props.0, 1 | 2 | 4..=7 | 9)
                && let Some((reg, shape, props1)) = self.promoted_table_srv_info(entry)
                && props == (u32::from(shape), props1)
            {
                return Ok(self.s.table_srv_handle(reg, props));
            }
        }
        match src {
            Source::Loaded { load, first } => {
                if sampler {
                    let cmp = props.0 & 0x8000 != 0;
                    if let Some(place) = self.sampler_place(src)
                        && let Some(&(s_reg, as_cmp)) = self.promoted_samplers.get(&place)
                        && as_cmp == cmp
                    {
                        return Ok(self.s.table_sampler_handle(s_reg, cmp));
                    }
                } else if props.0 & 0x1000 != 0
                    && props.0 & 0x6000 == 0
                    && let Some((u_reg, shape, props1)) = self.promoted_table_uav_info(src)
                    && props == (u32::from(shape) | 0x1000, props1)
                {
                    return Ok(self.s.table_uav_handle(u_reg, props));
                }
                if !sampler
                    && props == (11, 0)
                    && let Some(t_reg) = self.promoted_srv_reg(src)
                {
                    return Ok(self.s.root_srv_handle(t_reg));
                }
                if !sampler
                    && let Some((t_reg, shape, props1)) = self.promoted_table_srv_info(src)
                    && props == (u32::from(shape), props1)
                {
                    return Ok(self.s.table_srv_handle(t_reg, props));
                }
                let spine_on = super::shader::spine_handle_cache();
                if spine_on
                    && let Some(&h) = self.spine_handles.get(&(*load, *first, sampler, props))
                {
                    return Ok(h);
                }
                let key = (self.cur, *load, *first, sampler, props);
                if let Some(&h) = self.handles.get(&key) {
                    return Ok(h);
                }
                let index = self.heap_index(*load, *first, sampler)?;
                let (index, bounded) = self.raw_twin(src, index, sampler, props);
                // A waterfall loop's load at the first lane's offset reads
                // each lane's own entry (see `resource::Waterfall`).
                let per_lane = self.x.res.waterfall.loads.contains(load);
                let h = self.heap_handle_noted(index, sampler, per_lane, props, bounded);
                if spine_on && self.cur == self.spine_block {
                    self.spine_handles.insert((*load, *first, sampler, props), h);
                } else {
                    self.handles.insert(key, h);
                }
                Ok(h)
            }
            Source::Constant(words) if sampler => {
                let n = self.register_sampler(words, props.0 & 0x8000 != 0)?;
                Ok(self.s.sampler_handle(self.cur, n))
            }
            Source::Constant(_) => Err("a constant resource descriptor"),
            Source::Built { .. } if self.root_copy.is_some() => self.root_copy.ok_or("no copy"),
            Source::Built { address, .. } => {
                let rp = *self
                    .x
                    .native
                    .layout
                    .get(address.param)
                    .ok_or("a descriptor built around a table in the code")?;
                let kind = self
                    .x
                    .native
                    .used
                    .iter()
                    .find(|u| u.user_data == rp.user_data)
                    .map(|u| u.kind);
                match (rp.root, kind, props.0) {
                    (RootType::Descriptor, Some(ResourceType::Cbv) | None, 13) => {
                        Ok(self.s.root_cbv_handle(rp.slot))
                    }
                    (RootType::Descriptor, Some(ResourceType::Srv), 11) => {
                        Ok(self.s.root_srv_handle(rp.slot))
                    }
                    // A root UAV: a raw buffer whether the access reads
                    // (11) or writes (11 with the UAV bit). Indexed
                    // accesses reach here as raw ones at index times the
                    // entry's stride (`buffer`).
                    (RootType::Descriptor, Some(ResourceType::Uav), 11 | 0x100b) => {
                        Ok(self.s.root_uav_handle(rp.slot))
                    }
                    (RootType::Descriptor, Some(ResourceType::Srv), 0x100b) => {
                        Err("a write through a root SRV")
                    }
                    _ => Err("a typed root view"),
                }
            }
            Source::Phi { block, args } => {
                let _ = site;
                let phi = self.descriptor_phi(*block, args, sampler, 8)?;
                let (index, bounded) = self.raw_twin(src, phi, sampler, props);
                Ok(self.heap_handle_noted(index, sampler, false, props, bounded))
            }
            Source::Select { scc, args } => {
                // The heap index of each choice, picked by SCC (uniform).
                let [
                    Source::Loaded { load: a, first: fa },
                    Source::Loaded { load: b, first: fb },
                ] = args[..]
                else {
                    return Err("a descriptor chosen by a condition");
                };
                let cond = match self.get(*scc)? {
                    Val::Bit(x) => x,
                    _ => return Err("SCC without a value"),
                };
                let set = self.heap_index(a, fa, sampler)?;
                let clear = self.heap_index(b, fb, sampler)?;
                let index = self.s.m.select(self.cur, cond, set, clear);
                let (index, bounded) = self.raw_twin(src, index, sampler, props);
                Ok(self.heap_handle_noted(index, sampler, false, props, bounded))
            }
            Source::Fetched { .. } | Source::Lanes { .. } | Source::LanePhi { .. } => {
                // A descriptor each lane has its own of (a waterfall loop
                // reads it from the first active lane): each lane's heap
                // index, non-uniform.
                let index = self.lane_heap_index(src, sampler)?;
                let (index, bounded) = self.raw_twin(src, index, sampler, props);
                Ok(self.heap_handle_noted(index, sampler, true, props, bounded))
            }
        }
    }

    /// Branchless `RawBuffer` SRV handle for a `ResourceHeap` descriptor when
    /// `heap_cbv_raw()` is active (`raw_views() == 0`): pre-clamps `index` to
    /// `view_heap_limit()` (`999_998`), selects `view_heap_limit() + 1`
    /// (`NULL_RAW_SLOT`, a valid D3D12 Null `RAW` SRV returning 0) when
    /// `!is_buffer`, and emits `heap_handle_noted(..., bounded: true)` so the
    /// sentinel slot is never clamped back down to the Texture2D null slot.
    fn raw_heap_handle_or_null(&mut self, src: &Source, is_buffer: V) -> Result<V, Why> {
        let spine_on = super::shader::spine_handle_cache();
        if let Source::Loaded { load, first } = src {
            if spine_on
                && let Some(&h) = self.spine_raw_null_handles.get(&(*load, *first, is_buffer))
            {
                return Ok(h);
            }
            if let Some(&h) = self.raw_null_handles.get(&(self.cur, *load, *first, is_buffer)) {
                return Ok(h);
            }
        }
        let (index, per_lane) = match src {
            Source::Loaded { load, first } => (
                self.heap_index(*load, *first, false)?,
                self.x.res.waterfall.loads.contains(load),
            ),
            Source::Phi { block, args } => (self.descriptor_phi(*block, args, false, 8)?, false),
            Source::Select { scc, args } => {
                let [
                    Source::Loaded { load: a, first: fa },
                    Source::Loaded { load: b, first: fb },
                ] = args[..]
                else {
                    return Err("a descriptor chosen by a condition");
                };
                let cond = match self.get(*scc)? {
                    Val::Bit(x) => x,
                    _ => return Err("SCC without a value"),
                };
                let set = self.heap_index(a, fa, false)?;
                let clear = self.heap_index(b, fb, false)?;
                (self.s.m.select(self.cur, cond, set, clear), false)
            }
            Source::Fetched { .. } | Source::Lanes { .. } | Source::LanePhi { .. } => {
                (self.lane_heap_index(src, false)?, true)
            }
            Source::Constant(_) | Source::Built { .. } => {
                return Err("a non-heap descriptor in raw_heap_handle_or_null");
            }
        };
        let c = self.cur;
        let lim = super::shader::view_heap_limit();
        let limit = self.s.m.i32(lim);
        let clamped = self
            .s
            .op(c, "binary.i32", Attr::ReadNone, self.s.t.i32, 40, &[index, limit]);
        let null_raw = self.s.m.i32(lim + 1);
        let safe_slot = self.s.m.select(c, is_buffer, clamped, null_raw);
        let h = self.heap_handle_noted(safe_slot, false, per_lane, (11, 0), true);
        if let Source::Loaded { load, first } = src {
            if spine_on && self.cur == self.spine_block {
                self.spine_raw_null_handles
                    .insert((*load, *first, is_buffer), h);
            } else {
                self.raw_null_handles
                    .insert((self.cur, *load, *first, is_buffer), h);
            }
        }
        Ok(h)
    }

    /// The heap index to read descriptor `src` at, `index` being the title's:
    /// for a buffer read as raw bytes, through a table or picked from the
    /// heap itself (or picked and read as a constant buffer), the host's raw
    /// twin of that slot ([`super::shader::raw_views`]), whose reads end where
    /// the view does. Everything else (textures, typed buffers, tables'
    /// constant buffers) stays in place. And whether it is a twin's (inside
    /// the host's heap).
    ///
    /// Tables too: a view that does not begin on 16 bytes cannot be raw, and
    /// a pixel program of the main pass (3711fdad456538a1, stopped at in the
    /// device losses of runs n03 and n04) reads a structured one of 8 byte
    /// elements at 8 as raw bytes per lane.
    fn raw_twin(&mut self, src: &Source, index: V, sampler: bool, props: (u32, u32)) -> (V, bool) {
        // Raw and constant buffers (DXIL resource kinds 11 and 13).
        const RAW: u32 = 11;
        const CONSTANT: u32 = 13;
        let first = super::shader::raw_views();
        let picked = |leaf: &&Source| {
            let (Source::Loaded { load, .. } | Source::Fetched { load, .. }) = leaf else {
                return false;
            };
            self.scalar
                .get(load)
                .and_then(|a| self.x.native.layout.get(a.param))
                .is_some_and(|p| {
                    p.root == RootType::ResourceHeap || (p.root == RootType::Table && props.0 & 0xFF == RAW)
                })
        };
        if first == 0 || sampler || !matches!(props.0 & 0xFF, RAW | CONSTANT) || !src.leaves().iter().all(picked) {
            return (index, false);
        }
        let c = self.cur;
        let (last, first) = (self.s.m.i32(first - 1), self.s.m.i32(first));
        let i32t = self.s.t.i32;
        // (As `dx.op.binary` UMin, see `heap_handle`.)
        let index = self.s.op(c, "binary.i32", Attr::ReadNone, i32t, 40, &[index, last]);
        self.s.m.tag(index, Tag::Clamp);
        (self.s.m.bin(c, Bin::Or, index, first), true)
    }

    /// The heap index a descriptor phi picks. Each predecessor computes its
    /// heap index at its end and the join picks one with a phi; a
    /// predecessor whose descriptor is itself chosen by control flow (a
    /// phi of an earlier join, which dominates it) gives that join's phi,
    /// at most `depth` joins deep.
    fn descriptor_phi(
        &mut self,
        block: usize,
        args: &[Source],
        sampler: bool,
        depth: u32,
    ) -> Result<V, Why> {
        const WHY: Why = "a descriptor chosen by control flow";
        let p = self.x.p;
        let mut incoming = Vec::new();
        for (&q, arg) in p.blocks[block].preds.iter().zip(args) {
            if self.block[q].is_none() {
                continue;
            }
            let tail = self.tail[q].ok_or(WHY)?;
            let at = self.edges.get(&(q, block)).copied().unwrap_or(tail);
            let index = match arg {
                Source::Loaded { load, first } => {
                    let here = std::mem::replace(&mut self.cur, at);
                    let index = self.heap_index(*load, *first, sampler);
                    self.cur = here;
                    index?
                }
                Source::Phi { block: inner, args: inner_args } if depth > 0 => {
                    self.descriptor_phi(*inner, inner_args, sampler, depth - 1)?
                }
                _ => return Err(WHY),
            };
            incoming.push((index, at));
        }
        let join = self.block[block].ok_or(WHY)?;
        let phi = self.s.m.phi(join, self.s.t.i32);
        self.s.m.set_phi(phi, incoming);
        Ok(phi)
    }

    /// Registers an immediate sampler constant and returns its slot index: a
    /// constant used with and without comparison takes one slot for each.
    fn register_sampler(&mut self, words: &[u32], cmp: bool) -> Result<u32, Why> {
        let words: [u32; 4] = words
            .get(..4)
            .and_then(|w| w.try_into().ok())
            .ok_or("a sampler constant")?;
        let slot = self
            .samplers
            .iter()
            .enumerate()
            .position(|(n, w)| *w == words && (self.s.cmp_samplers >> n & 1 != 0) == cmp);
        let n = match slot {
            Some(n) => n,
            None => {
                let n = self.samplers.len();
                if n >= u64::BITS as usize {
                    return Err("more than 64 immediate sampler slots");
                }
                self.samplers.push(words);
                self.s.cmp_samplers |= u64::from(cmp) << n;
                n
            }
        };
        Ok(n as u32)
    }

    /// Resolves a control-flow phi of immediate sampler constants into either a
    /// single static sampler register (`One`) or a uniform `i32` phi index over
    /// `regs` (`Many`) for branch dispatch at the sample site.
    fn sampler_phi_choice(
        &mut self,
        block: usize,
        args: &[Source],
        cmp: bool,
        depth: u32,
    ) -> Result<(Option<V>, Vec<u32>), Why> {
        const WHY: Why = "a descriptor chosen by control flow";
        let mut distinct: Vec<[u32; 4]> = Vec::new();
        self.collect_constant_samplers(block, args, depth, &mut distinct)?;
        if distinct.is_empty() {
            return Err(WHY);
        }
        let mut regs = Vec::with_capacity(distinct.len());
        for w in &distinct {
            regs.push(self.register_sampler(w, cmp)?);
        }
        if regs.len() == 1 {
            return Ok((None, regs));
        }
        let idx = self.sampler_index_phi(block, args, 0, &distinct, depth)?;
        Ok((Some(idx), regs))
    }

    fn collect_constant_samplers(
        &self,
        block: usize,
        args: &[Source],
        depth: u32,
        distinct: &mut Vec<[u32; 4]>,
    ) -> Result<(), Why> {
        const WHY: Why = "a descriptor chosen by control flow";
        let p = self.x.p;
        for (&q, arg) in p.blocks[block].preds.iter().zip(args) {
            if self.block[q].is_none() {
                continue;
            }
            match arg {
                Source::Constant(w) if w.len() >= 4 => {
                    let k: [u32; 4] = w[..4].try_into().unwrap();
                    if !distinct.contains(&k) {
                        distinct.push(k);
                    }
                }
                Source::Phi {
                    block: inner,
                    args: inner_args,
                } if depth > 0 => {
                    self.collect_constant_samplers(*inner, inner_args, depth - 1, distinct)?;
                }
                _ => return Err(WHY),
            }
        }
        Ok(())
    }

    fn sampler_index_phi(
        &mut self,
        block: usize,
        args: &[Source],
        lower: u32,
        distinct: &[[u32; 4]],
        depth: u32,
    ) -> Result<V, Why> {
        const WHY: Why = "a descriptor chosen by control flow";
        let p = self.x.p;
        let mut incoming = Vec::new();
        for (&q, arg) in p.blocks[block].preds.iter().zip(args) {
            if self.block[q].is_none() {
                continue;
            }
            let tail = self.tail[q].ok_or(WHY)?;
            let at = self.edges.get(&(q, block)).copied().unwrap_or(tail);
            let idx = match arg {
                Source::Constant(w) if w.len() >= 4 => {
                    let k: [u32; 4] = w[..4].try_into().unwrap();
                    let pos = distinct.iter().position(|d| *d == k).ok_or(WHY)? as u32;
                    self.s.m.i32(lower + pos)
                }
                Source::Phi {
                    block: inner,
                    args: inner_args,
                } if depth > 0 => {
                    self.sampler_index_phi(*inner, inner_args, lower, distinct, depth - 1)?
                }
                _ => return Err(WHY),
            };
            incoming.push((idx, at));
        }
        let join = self.block[block].ok_or(WHY)?;
        let phi = self.s.m.phi(join, self.s.t.i32);
        self.s.m.set_phi(phi, incoming);
        Ok(phi)
    }

    /// The bytes per element of the buffer view `src` names, if the program
    /// picks it from the view heap at an index it computes (root type
    /// `ResourceHeap`): read from the host's table by heap slot in the
    /// current block.
    fn slot_stride(&mut self, src: &Source) -> Result<Option<V>, Why> {
        let word = self.slot_word(src, false)?;
        Ok(word.map(|word| {
            let bits = self.s.m.i32(super::shader::VIEW_STRIDE_BITS);
            self.s.m.bin(self.cur, Bin::And, word, bits)
        }))
    }

    /// For a descriptor picked from `ResourceHeap`, reads
    /// [`super::shader::SLOT_STRIDES`] and returns `(stride, is_buffer, is_cbv)`
    /// in the current block (`is_buffer`: `stride != 0`; `is_cbv`: `VIEW_CONSTANT`
    /// set; neither: null, unmade, or texture slot).
    fn slot_buffer_kind(&mut self, src: &Source) -> Result<Option<(V, V, V)>, Why> {
        let spine_on = super::shader::spine_handle_cache();
        if spine_on
            && let Source::Loaded { load, first } = src
            && let Some(&cached) = self.spine_buf_kind.get(&(*load, *first))
        {
            return Ok(Some(cached));
        }
        let Some(word) = self.slot_word(src, false)? else {
            return Ok(None);
        };
        let c = self.cur;
        let stride_bits = self.s.m.i32(super::shader::VIEW_STRIDE_BITS);
        let stride = self.s.m.bin(c, Bin::And, word, stride_bits);
        let cbv_bit = self.s.m.i32(super::shader::VIEW_CONSTANT);
        let cbv = self.s.m.bin(c, Bin::And, word, cbv_bit);
        let zero = self.s.m.i32(0);
        let is_buffer = self.s.m.cmp(c, pred::NE, stride, zero);
        let is_cbv = self.s.m.cmp(c, pred::NE, cbv, zero);
        let out = (stride, is_buffer, is_cbv);
        if spine_on
            && self.cur == self.spine_block
            && let Source::Loaded { load, first } = src
        {
            self.spine_buf_kind.insert((*load, *first), out);
        }
        Ok(Some(out))
    }

    /// Whether the typed buffer view `src` names is one of an integer format,
    /// and whether a signed one (`ResourceHeap` or `Table`).
    fn integer_view(&mut self, src: &Source) -> Result<Option<(V, V)>, Why> {
        let Some(word) = self.slot_word(src, true)? else {
            return Ok(None);
        };
        let c = self.cur;
        let zero = self.s.m.i32(0);
        let [int, signed] = [super::shader::VIEW_INTEGER, super::shader::VIEW_SIGNED].map(|bit| {
            let bit = self.s.m.i32(bit);
            let x = self.s.m.bin(c, Bin::And, word, bit);
            self.s.m.cmp(c, pred::NE, x, zero)
        });
        Ok(Some((int, signed)))
    }

    /// The host's word for the buffer view `src` names: its stride and
    /// format kind ([`super::shader::SLOT_STRIDES`] for `ResourceHeap`,
    /// [`super::shader::SLOT_TABLE_STRIDES`] for `Table` when `allow_table`).
    fn slot_word(&mut self, src: &Source, allow_table: bool) -> Result<Option<V>, Why> {
        let (srv_slot, cache_key, slot) = if let Source::Loaded { load, first } = src {
            let srv_slot = match self
                .scalar
                .get(load)
                .and_then(|a| self.x.native.layout.get(a.param))
                .map(|p| p.root)
            {
                Some(RootType::ResourceHeap) => super::shader::SLOT_STRIDES,
                Some(RootType::Table) if allow_table => super::shader::SLOT_TABLE_STRIDES,
                _ => return Ok(None),
            };
            let spine_on = super::shader::spine_handle_cache();
            if spine_on
                && let Some(&v) = self.spine_strides.get(&(*load, *first))
            {
                return Ok(Some(v));
            }
            let key = (self.cur, *load, *first);
            if let Some(&v) = self.strides.get(&key) {
                return Ok(Some(v));
            }
            (srv_slot, Some(key), self.heap_index(*load, *first, false)?)
        } else if !allow_table {
            let leaves = src.leaves();
            let from_heap = !leaves.is_empty()
                && leaves.iter().all(|leaf| match leaf {
                    Source::Loaded { load, .. } | Source::Fetched { load, .. } => self
                        .scalar
                        .get(load)
                        .and_then(|a| self.x.native.layout.get(a.param))
                        .is_some_and(|p| p.root == RootType::ResourceHeap),
                    _ => false,
                });
            if !from_heap {
                return Ok(None);
            }
            let slot = match src {
                Source::Phi { block, args } => self.descriptor_phi(*block, args, false, 8)?,
                _ => self.lane_heap_index(src, false)?,
            };
            (super::shader::SLOT_STRIDES, None, slot)
        } else {
            return Ok(None);
        };
        let c = self.cur;
        // Inside the table whatever the index (lanes that do not run
        // compute one too): a root view has no bounds of its own.
        let last = self.s.m.i32(super::shader::SLOT_STRIDES_COUNT - 1);
        let i32t = self.s.t.i32;
        let slot = self.s.op(c, "binary.i32", Attr::ReadNone, i32t, 40, &[slot, last]);
        self.s.m.tag(slot, Tag::Clamp);
        let two = self.s.m.i32(2);
        let byte = self.s.m.bin(c, Bin::Shl, slot, two);
        let h = self.s.root_srv_handle(srv_slot);
        let iu = self.s.m.undef(self.s.t.i32);
        let mask = self.s.m.i8(1);
        let align = self.s.m.i32(4);
        let r = self.s.op(
            c,
            "rawBufferLoad.f32",
            Attr::ReadOnly,
            self.s.t.res_ret,
            139,
            &[h, byte, iu, mask, align],
        );
        let f = self.s.m.extract(c, r, 0);
        let v = self.as_int(f);
        if let Some(key) = cache_key {
            if super::shader::spine_handle_cache() && self.cur == self.spine_block {
                self.spine_strides.insert((key.1, key.2), v);
            } else {
                self.strides.insert(key, v);
            }
        }
        Ok(Some(v))
    }

    /// The heap index of a descriptor that may differ between lanes,
    /// computed in the current block (or, chosen by control flow, at the
    /// join).
    fn lane_heap_index(&mut self, src: &Source, sampler: bool) -> Result<V, Why> {
        match src {
            Source::Loaded { load, first } => self.heap_index(*load, *first, sampler),
            Source::Fetched { load, first } => self.fetched_index(*load, *first, sampler),
            Source::Lanes { mask, args } | Source::Select { scc: mask, args } => {
                let [a, b] = &args[..] else {
                    return Err("a descriptor chosen per lane");
                };
                let cond = if matches!(src, Source::Lanes { .. }) {
                    let &m = self
                        .x
                        .st
                        .masks
                        .get(mask)
                        .ok_or("a descriptor chosen per lane by an untracked mask")?;
                    self.boolean(m, self.cur)?
                } else {
                    match self.get(*mask)? {
                        Val::Bit(x) => x,
                        _ => return Err("SCC without a value"),
                    }
                };
                let set = self.lane_heap_index(a, sampler)?;
                let clear = self.lane_heap_index(b, sampler)?;
                Ok(self.s.m.select(self.cur, cond, set, clear))
            }
            Source::LanePhi { block, args } => {
                // Each predecessor computes its heap index at its end (what
                // it reads is there: the dwords are, on that edge); the join
                // picks the one of the edge the lane came by. An edge no
                // lane reading it takes gives index 0.
                let join =
                    self.block[*block].ok_or("a per-lane descriptor chosen by control flow")?;
                let mut incoming = Vec::new();
                for (&q, arg) in self.x.p.blocks[*block].preds.iter().zip(args) {
                    if self.block[q].is_none() {
                        continue;
                    }
                    let tail =
                        self.tail[q].ok_or("a per-lane descriptor joined from a later block")?;
                    let at = self.edges.get(&(q, *block)).copied().unwrap_or(tail);
                    let index = match arg {
                        Some(arg) => {
                            let here = std::mem::replace(&mut self.cur, at);
                            let index = self.lane_heap_index(arg, sampler);
                            self.cur = here;
                            index?
                        }
                        None => self.s.m.i32(0),
                    };
                    incoming.push((index, at));
                }
                let phi = self.s.m.phi(join, self.s.t.i32);
                self.s.m.set_phi(phi, incoming);
                Ok(phi)
            }
            _ => Err("a per-lane descriptor from neither a heap load nor a choice of them"),
        }
    }

    /// The heap index of the descriptor at dword `first` of what the global
    /// load at `load` reads, in each lane: its address (base plus offsets)
    /// over the descriptor size.
    fn fetched_index(&mut self, load: Site, first: u8, sampler: bool) -> Result<V, Why> {
        const WHY: Why = "a per-lane descriptor load";
        let a = *self
            .scalar
            .get(&load)
            .ok_or("an untracked descriptor load")?;
        match self.x.native.layout.get(a.param).map(|p| p.root) {
            Some(RootType::Table | RootType::ResourceHeap | RootType::SamplerHeap) => {}
            _ => return Err("a descriptor outside the heaps"),
        }
        let li: &Inst = &self.x.p.blocks[load.0].insts[load.1];
        let Fields::Flat {
            addr: Some(Operand::Vector { reg, .. }),
            saddr,
            offset,
            ..
        } = li.fields
        else {
            return Err(WHY);
        };
        let c = self.cur;
        // The low dword of the address: SGPR base plus VGPR offset, or the
        // VGPR pair's low half (heap addresses fit in 32 bits).
        let mut at = self.i32_of(li.read(Reg::V(reg)).ok_or(WHY)?)?;
        if let Some(Operand::Scalar { code, .. }) = saddr
            && code != NULL
        {
            let base = self.i32_of(li.read(Reg::S(code)).ok_or(WHY)?)?;
            at = self.s.m.bin(c, Bin::Add, base, at);
        }
        let k = self
            .s
            .m
            .i32((offset as i32 as u32).wrapping_add(4 * u32::from(first)));
        at = self.s.m.bin(c, Bin::Add, at, k);
        let shift = self.s.m.i32(if sampler { 4 } else { 5 });
        Ok(self.s.m.bin(c, Bin::LShr, at, shift))
    }

    /// The heap index of the descriptor at dword `first` of what the scalar
    /// load at `load` reads, computed in the current block.
    fn heap_index(&mut self, load: Site, first: u8, sampler: bool) -> Result<V, Why> {
        let a = *self
            .scalar
            .get(&load)
            .ok_or("an untracked descriptor load")?;
        match self.x.native.layout.get(a.param).map(|p| p.root) {
            Some(RootType::Table | RootType::ResourceHeap | RootType::SamplerHeap) => {}
            _ => return Err("a descriptor outside the heaps"),
        }
        let li: &Inst = &self.x.p.blocks[load.0].insts[load.1];
        let Fields::Smem {
            base,
            offset,
            soffset,
            ..
        } = &li.fields
        else {
            return Err("a descriptor load");
        };
        let Operand::Scalar { code, .. } = *base else {
            return Err("a descriptor load");
        };
        let c = self.cur;
        let base = li.read(Reg::S(code)).ok_or("a descriptor load")?;
        let mut addr = self.i32_of(base)?;
        let k = self
            .s
            .m
            .i32((*offset as u32).wrapping_add(4 * u32::from(first)));
        addr = self.s.m.bin(c, Bin::Add, addr, k);
        if !matches!(soffset, Operand::Scalar { code: NULL, .. }) {
            let so = self.operand(li, soffset)?;
            addr = self.s.m.bin(c, Bin::Add, addr, so);
        }
        let shift = self.s.m.i32(if sampler { 4 } else { 5 });
        Ok(self.s.m.bin(c, Bin::LShr, addr, shift))
    }

    fn valu(&mut self, inst: &Inst, b: usize, i: usize) -> Result<(), Why> {
        let Fields::Valu(v) = &inst.fields else {
            unreachable!()
        };
        let name = inst.name();
        if let Some(&source) = self.x.res.restored_lanes.get(&(b, i)) {
            // This lane was overwritten by a uniform scalar. The previous
            // contents of other lanes can be unknown (a reduction scratch).
            let word = match source {
                crate::resource::Moved::Value(v) => self.i32_of(v)?,
                crate::resource::Moved::Const(k) => self.s.m.i32(k),
            };
            return self.write_i(inst, word, None);
        }
        if self.x.res.waterfall.compares.contains(&(b, i)) {
            // The first lane's dwords of a waterfall loop are each lane's
            // own (see `resource::Waterfall`).
            self.lane(inst, Some(true));
            return Ok(());
        }
        // One lane of a VGPR a whole-wave section left.
        if name == "v_readlane_b32"
            && let Some(&(_, w)) = inst.writes.first()
            && let Some(sh) = self.sections.get(&b).and_then(|s| {
                s.iter().filter(|s| s.1.end < i).find_map(|s| s.1.reads.get(&w).copied())
            })
        {
            let x = self.shape(sh, false)?;
            self.vals.insert(w, Val::I32(x));
            return Ok(());
        }
        if let Some(rest) = name.strip_prefix("v_cmp_").or(name.strip_prefix("v_cmpx_")) {
            let r = if v.dpp.is_some() {
                Err("a compare with DPP")
            } else {
                self.compare(inst, rest)
            };
            if let Err(why) = r {
                for &(_, w) in &inst.writes {
                    self.lane_fail.insert(w, why);
                }
            }
            return r;
        }
        let mut guard = self.guard(b, i)?;
        if let Some(d) = v.dpp {
            let (x, enable) = self.dpp(inst, d, guard)?;
            guard = match (guard, enable) {
                (Some(g), Some(e)) => Some(self.s.m.bin(self.cur, Bin::And, g, e)),
                (g, e) => g.or(e),
            };
            self.src0 = Some(x);
        }
        let r = self.valu_op(inst, guard);
        self.src0 = None;
        r
    }

    /// DPP: src0 as read from another lane, and which lanes write their
    /// result (none: all).
    fn dpp(&mut self, inst: &Inst, dpp: Dpp, guard: Option<V>) -> Result<(V, Option<V>), Why> {
        let Fields::Valu(v) = &inst.fields else {
            unreachable!()
        };
        let Some(&Operand::Vector { reg, .. }) = v.src.first() else {
            return Err("a DPP operand");
        };
        let x = self.i32_of(inst.read(Reg::V(reg)).ok_or("a DPP operand")?)?;
        // Quad permutations and DPP8 stay in groups the pixel layout shares.
        let quad = matches!(dpp, Dpp::Row { ctrl: 0..=0xFF, .. });
        let mesh_quad = self.s.mesh.is_some() && quad;
        if !mesh_quad {
            self.cross_lane(quad)?;
        }
        let c = self.cur;
        let lane = self.lane_index();
        let k = |l: &mut Self, n: u32| l.s.m.i32(n);
        let (sixteen_mask, low) = (k(self, !15), k(self, 15));
        let row = self.s.m.bin(c, Bin::And, lane, sixteen_mask);
        let pos = self.s.m.bin(c, Bin::And, lane, low);
        // Source lane, whether it lies in the row, destination masks, whether
        // invalid sources yield 0 (vs disabling the write), and fetch-inactive.
        let (src, inside, masks, zero, fi) = match dpp {
            Dpp::Lanes { sel, fi } => {
                let (seven, not7, three) = (k(self, 7), k(self, !7), k(self, 3));
                let p = self.s.m.bin(c, Bin::And, lane, seven);
                let sh = self.s.m.bin(c, Bin::Mul, p, three);
                let sel = k(self, sel);
                let pick = self.s.m.bin(c, Bin::LShr, sel, sh);
                let pick = self.s.m.bin(c, Bin::And, pick, seven);
                let base = self.s.m.bin(c, Bin::And, lane, not7);
                (self.s.m.bin(c, Bin::Or, base, pick), None, None, true, fi)
            }
            Dpp::Row {
                ctrl,
                row_mask,
                bank_mask,
                bound_ctrl,
                fi,
            } => {
                let n = u32::from(ctrl & 15);
                let (src, inside) = match ctrl {
                    0..=0xFF => {
                        let (three, one, not3) = (k(self, 3), k(self, 1), k(self, !3));
                        let p = self.s.m.bin(c, Bin::And, lane, three);
                        let sh = self.s.m.bin(c, Bin::Shl, p, one);
                        let perm = k(self, u32::from(ctrl));
                        let pick = self.s.m.bin(c, Bin::LShr, perm, sh);
                        let pick = self.s.m.bin(c, Bin::And, pick, three);
                        let base = self.s.m.bin(c, Bin::And, lane, not3);
                        (self.s.m.bin(c, Bin::Or, base, pick), None)
                    }
                    0x101..=0x10F | 0x111..=0x11F => {
                        let nn = k(self, n);
                        let left = ctrl < 0x110;
                        let (op, p) = if left {
                            (Bin::Add, pred::IULT)
                        } else {
                            (Bin::Sub, pred::IUGE)
                        };
                        let s = self.s.m.bin(c, op, lane, nn);
                        // Left: pos + n < 16; right: pos >= n.
                        let bound = if left { k(self, 16 - n) } else { nn };
                        (s, Some(self.s.m.cmp(c, p, pos, bound)))
                    }
                    0x121..=0x12F => {
                        let nn = k(self, n);
                        let t = self.s.m.bin(c, Bin::Sub, pos, nn);
                        let t = self.s.m.bin(c, Bin::And, t, low);
                        (self.s.m.bin(c, Bin::Or, row, t), None)
                    }
                    0x140 | 0x141 => {
                        let m = k(self, if ctrl == 0x140 { 15 } else { 7 });
                        let t = self.s.m.bin(c, Bin::Xor, lane, m);
                        (t, None)
                    }
                    0x150..=0x15F => {
                        let nn = k(self, n);
                        (self.s.m.bin(c, Bin::Or, row, nn), None)
                    }
                    0x160..=0x16F => {
                        let nn = k(self, n);
                        (self.s.m.bin(c, Bin::Xor, lane, nn), None)
                    }
                    _ => return Err("a DPP lane pattern"),
                };
                let masks = (row_mask != 0xF || bank_mask != 0xF).then_some((row_mask, bank_mask));
                (src, inside, masks, bound_ctrl, fi)
            }
        };
        let quad_lanes = match dpp {
            Dpp::Row { ctrl, .. } if self.helpers_read(quad) => {
                Some([0, 1, 2, 3].map(|i| (ctrl >> (2 * i) & 3) as u8))
            }
            _ => None,
        };
        let src_active = if fi {
            None
        } else {
            self.src_lane_active(src, guard, mesh_quad, quad_lanes)
        };
        let valid = match (inside, src_active) {
            (Some(in_b), Some(act)) => Some(self.s.m.bin(c, Bin::And, in_b, act)),
            (a, b) => a.or(b),
        };
        let mut r = if mesh_quad {
            self.quad_pick(x, src)
        } else if let Some(lanes) = quad_lanes {
            self.quad_read(x, lanes)
        } else {
            let safe_src = match valid {
                Some(ok) => self.s.m.select(c, ok, src, lane),
                None => src,
            };
            self.read_lane(x, safe_src)
        };
        let mut enable = None;
        if let Some(ok) = valid {
            if zero {
                let z = k(self, 0);
                r = self.s.m.select(c, ok, r, z);
            } else {
                enable = Some(ok);
            }
        }
        if let Some((rows, banks)) = masks {
            // Row (16 lanes) and bank (4 lanes of a row) write masks.
            // Use the console lane (0..63) for row selection so Wave64 halves
            // map lanes 32..63 to rows 2..3 rather than aliasing rows 0..1.
            let (four, two, three) = (k(self, 4), k(self, 2), k(self, 3));
            let row_lane = self.console_lane();
            let ri = self.s.m.bin(c, Bin::LShr, row_lane, four);
            let ri = self.s.m.bin(c, Bin::And, ri, three);
            let bi = self.s.m.bin(c, Bin::LShr, lane, two);
            let bi = self.s.m.bin(c, Bin::And, bi, three);
            let (rm, bm) = (k(self, u32::from(rows)), k(self, u32::from(banks)));
            let rb = self.s.m.bin(c, Bin::LShr, rm, ri);
            let bb = self.s.m.bin(c, Bin::LShr, bm, bi);
            let both = self.s.m.bin(c, Bin::And, rb, bb);
            let (one, z) = (k(self, 1), k(self, 0));
            let both = self.s.m.bin(c, Bin::And, both, one);
            let on = self.s.m.cmp(c, pred::NE, both, z);
            enable = Some(match enable {
                Some(e) => self.s.m.bin(c, Bin::And, e, on),
                None => on,
            });
        }
        Ok((r, enable))
    }

    fn valu_op(&mut self, inst: &Inst, guard: Option<V>) -> Result<(), Why> {
        let Fields::Valu(v) = &inst.fields else {
            unreachable!()
        };
        let name = inst.name();
        let c = self.cur;
        let f = |l: &mut Self, k| l.fsrc(inst, k);
        let s = |l: &mut Self, k| l.src(inst, k);
        let float = |l: &mut Self, r: V| l.write_f(inst, r, guard);
        let int = |l: &mut Self, r: V| l.write_i(inst, r, guard);
        if let Some(r) = self.valu16(inst, name, guard) {
            return r;
        }
        if let Some(op) = name.strip_prefix("v_pk_") {
            return self.packed16(inst, op, guard);
        }
        match name {
            "v_mad_u64_u32" => {
                // a * b + c, c and the result 64 bits wide; the carry out
                // of the sum is this lane's bit of the mask it names.
                let (a, b) = (s(self, 0)?, s(self, 1)?);
                let x = self.src64(inst, 2)?;
                let i64t = self.s.m.int(64);
                self.s.flags |= flags::INT64;
                let a = self.s.m.cast(c, Cast::ZExt, a, i64t);
                let b = self.s.m.cast(c, Cast::ZExt, b, i64t);
                let product = self.s.m.bin(c, Bin::Mul, a, b);
                let r = self.s.m.bin(c, Bin::Add, product, x);
                let carry = self.s.m.cmp(c, pred::IULT, r, x);
                let Some(Operand::Vector { reg, .. }) = v.dst else {
                    return Err("a 64-bit result");
                };
                let (lo, hi) = self.split64(r);
                self.write(inst, Reg::V(reg), lo, guard);
                self.write(inst, Reg::V(reg + 1), hi, guard);
                if let Some(Operand::Scalar { code, .. }) = v.carry
                    && let Some(w) = inst.write(Reg::S(code))
                {
                    self.lane_bits.insert(w, carry);
                }
                for &(_, w) in &inst.writes {
                    self.vals
                        .entry(w)
                        .or_insert(Val::Missing("a lane mask read as data"));
                }
                Ok(())
            }
            "v_add_f64" | "v_mul_f64" => {
                // The host's doubles round and keep denormals as the console's do (IEEE,
                // to nearest): the wave sums of doubles the volumetrics programs spell out
                // with DPP, then any other use.
                if v.clamp || v.omod != 0 {
                    return Err("a 64-bit float result modifier");
                }
                let (alo, ahi) = self.f64_pair(inst, 0)?;
                let (blo, bhi) = self.f64_pair(inst, 1)?;
                self.s.flags |= flags::DOUBLES;
                let f64t = self.s.m.double();
                let i32t = self.s.t.i32;
                let split_ty = self.s.m.named_struct("dx.types.splitdouble", vec![i32t, i32t]);
                let a = self.s.op(c, "makeDouble.f64", Attr::ReadNone, f64t, 101, &[alo, ahi]);
                let b = self.s.op(c, "makeDouble.f64", Attr::ReadNone, f64t, 101, &[blo, bhi]);
                let op = if name == "v_add_f64" { Bin::Add } else { Bin::Mul };
                let r = self.s.m.bin(c, op, a, b);
                let split = self.s.op(c, "splitDouble.f64", Attr::ReadNone, split_ty, 102, &[r]);
                let lo = self.s.m.extract(c, split, 0);
                let hi = self.s.m.extract(c, split, 1);
                let Some(Operand::Vector { reg, .. }) = v.dst else {
                    return Err("a 64-bit result");
                };
                self.write(inst, Reg::V(reg), lo, guard);
                self.write(inst, Reg::V(reg + 1), hi, guard);
                Ok(())
            }
            "v_lshlrev_b64" | "v_lshrrev_b64" | "v_ashrrev_i64" => {
                let n = s(self, 0)?;
                let x = self.src64(inst, 1)?;
                let i64t = self.s.m.int(64);
                let k63 = self.s.m.i32(63);
                let n = self.s.m.bin(c, Bin::And, n, k63);
                let n = self.s.m.cast(c, Cast::ZExt, n, i64t);
                let op = match name {
                    "v_lshlrev_b64" => Bin::Shl,
                    "v_lshrrev_b64" => Bin::LShr,
                    _ => Bin::AShr,
                };
                let r = self.s.m.bin(c, op, x, n);
                let Some(Operand::Vector { reg, .. }) = v.dst else {
                    return Err("a 64-bit result");
                };
                let (lo, hi) = self.split64(r);
                self.write(inst, Reg::V(reg), lo, guard);
                self.write(inst, Reg::V(reg + 1), hi, guard);
                Ok(())
            }
            "v_cubeid_f32" | "v_cubesc_f32" | "v_cubetc_f32" | "v_cubema_f32" => {
                // Cube-map face coordinates (AMD's ISA): the major axis is z
                // when |z| >= |x| and |z| >= |y|, else y when |y| >= |x|,
                // else x.
                let (x, y, z) = (f(self, 0)?, f(self, 1)?, f(self, 2)?);
                let (ax, ay, az) = (self.unary(6, x), self.unary(6, y), self.unary(6, z));
                let zx = self.s.m.cmp(c, pred::OGE, az, ax);
                let zy = self.s.m.cmp(c, pred::OGE, az, ay);
                let zmaj = self.s.m.bin(c, Bin::And, zx, zy);
                let ymaj = self.s.m.cmp(c, pred::OGE, ay, ax);
                let zero = self.s.m.f32(0);
                let neg = |l: &mut Self, v: V| l.s.m.cmp(c, pred::OLT, v, zero);
                let minus = |l: &mut Self, v: V| {
                    let z = l.s.m.f32(0x8000_0000);
                    l.s.m.bin(c, Bin::Sub, z, v)
                };
                let pick = |l: &mut Self, zv: V, yv: V, xv: V| {
                    let t = l.s.m.select(c, ymaj, yv, xv);
                    l.s.m.select(c, zmaj, zv, t)
                };
                let r = match name {
                    "v_cubeid_f32" => {
                        let k = |l: &mut Self, v: f32| l.s.m.f32(v.to_bits());
                        let (nz, ny, nx) = (neg(self, z), neg(self, y), neg(self, x));
                        let (f5, f4, f3, f2, f1, f0) = (
                            k(self, 5.0),
                            k(self, 4.0),
                            k(self, 3.0),
                            k(self, 2.0),
                            k(self, 1.0),
                            k(self, 0.0),
                        );
                        let zf = self.s.m.select(c, nz, f5, f4);
                        let yf = self.s.m.select(c, ny, f3, f2);
                        let xf = self.s.m.select(c, nx, f1, f0);
                        pick(self, zf, yf, xf)
                    }
                    "v_cubesc_f32" => {
                        let (nz, nx) = (neg(self, z), neg(self, x));
                        let (mx, mz) = (minus(self, x), minus(self, z));
                        let zf = self.s.m.select(c, nz, mx, x);
                        let xf = self.s.m.select(c, nx, z, mz);
                        pick(self, zf, x, xf)
                    }
                    "v_cubetc_f32" => {
                        let ny = neg(self, y);
                        let (my, mz) = (minus(self, y), minus(self, z));
                        let yf = self.s.m.select(c, ny, mz, z);
                        // `pick(my, yf, my)` = `zmaj ? my : (ymaj ? yf : my)` = `(!zmaj && ymaj) ? yf : my`.
                        let yes = self.s.m.bool(true);
                        let not_z = self.s.m.bin(c, Bin::Xor, zmaj, yes);
                        let use_y = self.s.m.bin(c, Bin::And, not_z, ymaj);
                        self.s.m.select(c, use_y, yf, my)
                    }
                    _ => {
                        let t = pick(self, z, y, x);
                        let two = self.s.m.f32(2.0f32.to_bits());
                        self.s.m.bin(c, Bin::Mul, t, two)
                    }
                };
                float(self, r)
            }
            "v_movrels_b32" | "v_movreld_b32" | "v_movrelsd_b32" => {
                // M0 indexes the source (movrels), the destination (movreld)
                // or both, from the encoded register up to the program's
                // VGPR count (the registers the instruction reads or writes).
                let m0 = self.i32_of(inst.read(Reg::S(crate::ir::M0)).ok_or("M0")?)?;
                let (
                    Some(&Operand::Vector { reg: sreg, .. }),
                    Some(Operand::Vector { reg: dreg, .. }),
                ) = (v.src.first(), v.dst)
                else {
                    return Err("an M0-relative move");
                };
                let indexed_src = name != "v_movreld_b32";
                let value = if indexed_src {
                    let mut r = self.s.m.i32(0);
                    for k in 0..=(crate::ir::MAX_VGPRS - 1).saturating_sub(sreg) {
                        let Some(x) = inst.read(Reg::V(sreg + k)) else {
                            break;
                        };
                        let x = self.i32_of(x)?;
                        let kk = self.s.m.i32(u32::from(k));
                        let is = self.s.m.cmp(c, pred::EQ, m0, kk);
                        r = self.s.m.select(c, is, x, r);
                    }
                    r
                } else {
                    s(self, 0)?
                };
                if name == "v_movrels_b32" {
                    return int(self, value);
                }
                for k in 0..=(crate::ir::MAX_VGPRS - 1).saturating_sub(dreg) {
                    let Some(_) = inst.write(Reg::V(dreg + k)) else {
                        break;
                    };
                    let old = match inst.read(Reg::V(dreg + k)) {
                        Some(o) => self.i32_of(o)?,
                        None => self.s.m.i32(0),
                    };
                    let kk = self.s.m.i32(u32::from(k));
                    let is = self.s.m.cmp(c, pred::EQ, m0, kk);
                    let x = self.s.m.select(c, is, value, old);
                    self.write_placed(inst, Reg::V(dreg + k), x, guard);
                }
                Ok(())
            }
            "v_swap_b32" => {
                let (
                    Some(&Operand::Vector { reg: sreg, .. }),
                    Some(Operand::Vector { reg: dreg, .. }),
                ) = (v.src.first(), v.dst)
                else {
                    return Err("v_swap_b32");
                };
                let a = self.i32_of(inst.read(Reg::V(dreg)).ok_or("v_swap_b32")?)?;
                let b = self.i32_of(inst.read(Reg::V(sreg)).ok_or("v_swap_b32")?)?;
                self.write_placed(inst, Reg::V(dreg), b, guard);
                if dreg != sreg {
                    self.write_placed(inst, Reg::V(sreg), a, guard);
                }
                Ok(())
            }
            "v_ffbh_u32" | "v_ffbh_i32" => {
                // Counted from the top bit, -1 when none (DXIL's too).
                let a = s(self, 0)?;
                let op = if name == "v_ffbh_u32" { 33 } else { 34 };
                let r = self
                    .s
                    .op(c, "unaryBits.i32", Attr::ReadNone, self.s.t.i32, op, &[a]);
                int(self, r)
            }
            "v_dot4c_i32_i8" => {
                // D += the dot product of four signed bytes, wrapping: DXIL's
                // Dot4AddI8Packed.
                let (a, bb) = (s(self, 0)?, s(self, 1)?);
                let Some(Operand::Vector { reg, .. }) = v.dst else {
                    return Err("an accumulator");
                };
                let acc = self.i32_of(inst.read(Reg::V(reg)).ok_or("an accumulator")?)?;
                let i32_ty = self.s.t.i32;
                let r = self.s.op(
                    c,
                    "dot4AddPacked.i32",
                    Attr::ReadNone,
                    i32_ty,
                    163,
                    &[acc, a, bb],
                );
                int(self, r)
            }
            "v_dot4_i32_i8" => {
                // VOP3P: op_sel picks the half each multiplicand's low half
                // reads, op_sel_hi its high half's; the accumulator is read
                // whole (as AMD's compilers fold constants into it).
                if v.clamp || v.neg_hi != 0 {
                    return Err("a saturating or negated dot product");
                }
                let mut xs = Vec::new();
                for k in 0..2 {
                    let x = s(self, k)?;
                    let (lo, hi) = (v.opsel >> k & 1 != 0, v.opsel_hi >> k & 1 != 0);
                    if (lo, hi) == (false, true) {
                        xs.push(x);
                        continue;
                    }
                    let (k16, low) = (self.s.m.i32(16), self.s.m.i32(0xFFFF));
                    let top = self.s.m.bin(c, Bin::LShr, x, k16);
                    let bottom = self.s.m.bin(c, Bin::And, x, low);
                    let hi = self
                        .s
                        .m
                        .bin(c, Bin::Shl, if hi { top } else { bottom }, k16);
                    xs.push(self.s.m.bin(c, Bin::Or, if lo { top } else { bottom }, hi));
                }
                let acc = s(self, 2)?;
                let i32_ty = self.s.t.i32;
                let r = self.s.op(
                    c,
                    "dot4AddPacked.i32",
                    Attr::ReadNone,
                    i32_ty,
                    163,
                    &[acc, xs[0], xs[1]],
                );
                int(self, r)
            }
            "v_mov_b32" => {
                if v.abs != 0 || v.neg != 0 || v.clamp || v.omod != 0 {
                    let a = f(self, 0)?;
                    return float(self, a);
                }
                let a = s(self, 0)?;
                int(self, a)
            }
            "v_add_f32" | "v_sub_f32" | "v_subrev_f32" | "v_mul_f32" | "v_mul_legacy_f32"
            | "v_max_f32" | "v_min_f32" => {
                let (a, bb) = (f(self, 0)?, f(self, 1)?);
                let r = match name {
                    "v_add_f32" => self.fbin(Bin::Add, a, bb),
                    "v_sub_f32" => self.fbin(Bin::Sub, a, bb),
                    "v_subrev_f32" => self.fbin(Bin::Sub, bb, a),
                    "v_mul_f32" => self.fbin(Bin::Mul, a, bb),
                    "v_mul_legacy_f32" => {
                        if self.fast_legacy_ok(a, bb) {
                            self.fbin(Bin::Mul, a, bb)
                        } else {
                            self.legacy_mul(a, bb)
                        }
                    }
                    "v_max_f32" => self.max_min(true, a, bb),
                    _ => self.max_min(false, a, bb),
                };
                float(self, r)
            }
            "v_fma_f32" | "v_fmaak_f32" | "v_fmamk_f32" => {
                // shortcut: DXIL has no fused f32 multiply-add; FMad lets the driver fuse.
                let (a, bb, cc) = (f(self, 0)?, f(self, 1)?, f(self, 2)?);
                let r = self.fmad(a, bb, cc);
                float(self, r)
            }
            "v_div_scale_f32" => {
                // RDNA2 ISA: src0 = value to scale, src1 = denominator, src2 = numerator.
                let (a, den, num) = (f(self, 0)?, f(self, 1)?, f(self, 2)?);
                let (ai, ni, di) = (self.as_int(a), self.as_int(num), self.as_int(den));
                let (k23, k255, kabs) = (
                    self.s.m.i32(23),
                    self.s.m.i32(0xFF),
                    self.s.m.i32(0x7FFF_FFFF),
                );
                let (zero, k23_exp, k232_exp, k96) = (
                    self.s.m.i32(0),
                    self.s.m.i32(23),
                    self.s.m.i32(232),
                    self.s.m.i32(96),
                );
                let exp_of = |l: &mut Self, x: V| {
                    let s = l.s.m.bin(c, Bin::LShr, x, k23);
                    l.s.m.bin(c, Bin::And, s, k255)
                };
                let (e1, e2) = (exp_of(self, ni), exp_of(self, di));
                let n_abs = self.s.m.bin(c, Bin::And, ni, kabs);
                let d_abs = self.s.m.bin(c, Bin::And, di, kabs);
                let z1 = self.s.m.cmp(c, pred::EQ, n_abs, zero);
                let z2 = self.s.m.cmp(c, pred::EQ, d_abs, zero);
                let any_zero = self.s.m.bin(c, Bin::Or, z1, z2);
                let special = {
                    let s1 = self.s.m.cmp(c, pred::EQ, e1, k255);
                    let s2 = self.s.m.cmp(c, pred::EQ, e2, k255);
                    let a12 = self.s.m.bin(c, Bin::Or, s1, s2);
                    self.s.m.bin(c, Bin::Or, a12, any_zero)
                };
                let is_den = self.s.m.cmp(c, pred::EQ, ai, di);
                let diff = self.s.m.bin(c, Bin::Sub, e2, e1);
                let den_tiny = self.s.m.cmp(c, pred::IULE, e2, k23_exp);
                let den_huge = self.s.m.cmp(c, pred::IUGE, e2, k232_exp);
                let num_tiny_exp = self.s.m.cmp(c, pred::IULE, e1, k23_exp);
                let num_huge = self.s.m.cmp(c, pred::IUGE, e1, k232_exp);
                let num_gap = self.s.m.cmp(c, pred::SGE, diff, k96);
                let not_den_huge = {
                    let t = self.s.m.bool(true);
                    self.s.m.bin(c, Bin::Xor, den_huge, t)
                };
                let num_gap = self.s.m.bin(c, Bin::And, num_gap, not_den_huge);
                let num_tiny = self.s.m.bin(c, Bin::Or, num_tiny_exp, num_gap);
                let up_raw = self.s.m.select(c, is_den, den_tiny, num_tiny);
                let dn_raw = self.s.m.select(c, is_den, den_huge, num_huge);
                let not_special = {
                    let t = self.s.m.bool(true);
                    self.s.m.bin(c, Bin::Xor, special, t)
                };
                let up = self.s.m.bin(c, Bin::And, up_raw, not_special);
                let dn = self.s.m.bin(c, Bin::And, dn_raw, not_special);
                let uncancelled = {
                    let x_tiny = self.s.m.bin(c, Bin::Xor, den_tiny, num_tiny);
                    let x_huge = self.s.m.bin(c, Bin::Xor, den_huge, num_huge);
                    self.s.m.bin(c, Bin::Or, x_tiny, x_huge)
                };
                let flag_raw = self.s.m.select(c, is_den, uncancelled, up_raw);
                let flag = self.s.m.bin(c, Bin::And, flag_raw, not_special);
                let k_up = self.s.m.f32(0x5F80_0000);
                let k_dn = self.s.m.f32(0x1F80_0000);
                let a_up = self.s.m.bin(c, Bin::Mul, a, k_up);
                let a_dn = self.s.m.bin(c, Bin::Mul, a, k_dn);
                let r = self.s.m.select(c, dn, a_dn, a);
                let r = self.s.m.select(c, up, a_up, r);
                let qnan = self.s.m.f32(0x7FC0_0000);
                let r = self.s.m.select(c, any_zero, qnan, r);
                float(self, r)?;
                if let Some(Operand::Scalar { code, .. }) = v.carry
                    && let Some(w) = inst.write(Reg::S(code))
                {
                    self.lane_bits.insert(w, flag);
                }
                for &(_, w) in &inst.writes {
                    self.vals
                        .entry(w)
                        .or_insert(Val::Missing("a lane mask read as data"));
                }
                Ok(())
            }
            "v_div_fmas_f32" => {
                let (a, bb, cc) = (f(self, 0)?, f(self, 1)?, f(self, 2)?);
                let m = inst
                    .read(Reg::S(crate::ir::VCC))
                    .and_then(|v| self.x.st.masks.get(&v).copied())
                    .ok_or("v_div_fmas_f32 without VCC")?;
                let vcc = self.boolean(m, c)?;
                let tmp = self.fmad(a, bb, cc);
                let ci = self.as_int(cc);
                let (k23, k255, k128) = (self.s.m.i32(23), self.s.m.i32(0xFF), self.s.m.i32(128));
                let sh = self.s.m.bin(c, Bin::LShr, ci, k23);
                let exp = self.s.m.bin(c, Bin::And, sh, k255);
                let exp_ge = self.s.m.cmp(c, pred::IUGE, exp, k128);
                let (k_up, k_dn) = (self.s.m.f32(0x5F80_0000), self.s.m.f32(0x1F80_0000));
                let scale = self.s.m.select(c, exp_ge, k_up, k_dn);
                let scaled = self.s.m.bin(c, Bin::Mul, tmp, scale);
                let r = self.s.m.select(c, vcc, scaled, tmp);
                float(self, r)
            }
            "v_div_fixup_f32" => {
                let (q, den, num) = (f(self, 0)?, f(self, 1)?, f(self, 2)?);
                if let Some(rf) = self.try_fold_ieee_div_f32(inst, den, num) {
                    return float(self, rf);
                }
                let (qi, di, ni) = (self.as_int(q), self.as_int(den), self.as_int(num));
                let (ksign, kabs, kinf) = (
                    self.s.m.i32(0x8000_0000),
                    self.s.m.i32(0x7FFF_FFFF),
                    self.s.m.i32(0x7F80_0000),
                );
                let (kqnan_bit, kneg_qnan, zero) = (
                    self.s.m.i32(0x0040_0000),
                    self.s.m.i32(0xFFC0_0000),
                    self.s.m.i32(0),
                );
                let sign = {
                    let x = self.s.m.bin(c, Bin::Xor, ni, di);
                    self.s.m.bin(c, Bin::And, x, ksign)
                };
                let q_abs = self.s.m.bin(c, Bin::And, qi, kabs);
                let d_abs = self.s.m.bin(c, Bin::And, di, kabs);
                let n_abs = self.s.m.bin(c, Bin::And, ni, kabs);
                let q_nan = self.s.m.cmp(c, pred::IUGT, q_abs, kinf);
                let d_nan = self.s.m.cmp(c, pred::IUGT, d_abs, kinf);
                let n_nan = self.s.m.cmp(c, pred::IUGT, n_abs, kinf);
                let d_inf = self.s.m.cmp(c, pred::EQ, d_abs, kinf);
                let n_inf = self.s.m.cmp(c, pred::EQ, n_abs, kinf);
                let d_zero = self.s.m.cmp(c, pred::EQ, d_abs, zero);
                let n_zero = self.s.m.cmp(c, pred::EQ, n_abs, zero);
                let both_inf = self.s.m.bin(c, Bin::And, n_inf, d_inf);
                let both_zero = self.s.m.bin(c, Bin::And, n_zero, d_zero);
                let invalid = self.s.m.bin(c, Bin::Or, both_inf, both_zero);
                // Resolve zero and infinity operands before a NaN quotient.
                let make_inf = self.s.m.bin(c, Bin::Or, n_inf, d_zero);
                let make_zero = self.s.m.bin(c, Bin::Or, d_inf, n_zero);
                let signed_q = self.s.m.bin(c, Bin::Or, sign, q_abs);
                let signed_inf = self.s.m.bin(c, Bin::Or, sign, kinf);
                let n_qnan = self.s.m.bin(c, Bin::Or, ni, kqnan_bit);
                let d_qnan = self.s.m.bin(c, Bin::Or, di, kqnan_bit);
                let r = self.s.m.select(c, q_nan, signed_inf, signed_q);
                let r = self.s.m.select(c, make_zero, sign, r);
                let r = self.s.m.select(c, make_inf, signed_inf, r);
                let r = self.s.m.select(c, invalid, kneg_qnan, r);
                let r = self.s.m.select(c, d_nan, d_qnan, r);
                let r = self.s.m.select(c, n_nan, n_qnan, r);
                let rf = self.as_float(r);
                float(self, rf)
            }
            "v_fmac_f32" | "v_mac_f32" | "v_mac_legacy_f32" => {
                let (a, bb) = (f(self, 0)?, f(self, 1)?);
                let Some(Operand::Vector { reg, .. }) = v.dst else {
                    return Err("an accumulator");
                };
                let acc = inst.read(Reg::V(reg)).ok_or("an accumulator")?;
                let acc = match self.floats.get(&acc) {
                    Some(&x) => x,
                    None => {
                        let x = self.i32_of(acc)?;
                        self.as_float(x)
                    }
                };
                let fast_mad = super::fast_float() & super::fast_float::FMAD != 0;
                let r = match name {
                    "v_fmac_f32" => self.fmad(a, bb, acc),
                    "v_mac_f32" => {
                        if fast_mad {
                            self.fmad(a, bb, acc)
                        } else {
                            let m = self.s.m.bin(c, Bin::Mul, a, bb);
                            let sum = self.s.m.bin(c, Bin::Add, m, acc);
                            self.s.m.tag(sum, Tag::PreciseFmadSplit);
                            sum
                        }
                    }
                    _ => {
                        if self.fast_legacy_ok(a, bb) {
                            self.fmad(a, bb, acc)
                        } else {
                            let m = self.legacy_mul(a, bb);
                            let sum = self.fbin(Bin::Add, m, acc);
                            if fast_mad {
                                let f32t = self.s.t.f32;
                                self.s.declare_op("tertiary.f32", Attr::ReadNone, f32t, &[f32t, f32t, f32t]);
                                self.s.m.mark_fmad_candidate(sum);
                            }
                            sum
                        }
                    }
                };
                float(self, r)
            }
            "v_mad_f32" | "v_madak_f32" | "v_madmk_f32" | "v_mad_legacy_f32" => {
                let (a, bb, cc) = (f(self, 0)?, f(self, 1)?, f(self, 2)?);
                let fast_mad = super::fast_float() & super::fast_float::FMAD != 0;
                let r = if name == "v_mad_legacy_f32" {
                    if self.fast_legacy_ok(a, bb) {
                        self.fmad(a, bb, cc)
                    } else {
                        let m = self.legacy_mul(a, bb);
                        let sum = self.fbin(Bin::Add, m, cc);
                        if fast_mad {
                            let f32t = self.s.t.f32;
                            self.s.declare_op("tertiary.f32", Attr::ReadNone, f32t, &[f32t, f32t, f32t]);
                            self.s.m.mark_fmad_candidate(sum);
                        }
                        sum
                    }
                } else if fast_mad {
                    self.fmad(a, bb, cc)
                } else {
                    let m = self.s.m.bin(c, Bin::Mul, a, bb);
                    let sum = self.s.m.bin(c, Bin::Add, m, cc);
                    self.s.m.tag(sum, Tag::PreciseFmadSplit);
                    sum
                };
                float(self, r)
            }
            "v_max3_f32" | "v_min3_f32" | "v_med3_f32" => {
                let (a, bb, cc) = (f(self, 0)?, f(self, 1)?, f(self, 2)?);
                let r = match name {
                    "v_max3_f32" => {
                        let t = self.max_min(true, a, bb);
                        self.max_min(true, t, cc)
                    }
                    "v_min3_f32" => {
                        let t = self.max_min(false, a, bb);
                        self.max_min(false, t, cc)
                    }
                    _ => self.med3(a, bb, cc),
                };
                float(self, r)
            }
            "v_rcp_iflag_f32" => {
                // `v_rcp_iflag_f32` feeds RDNA2 `u32`/`i32` integer division
                // macros where ~1-ULP approximate `MUFU.RCP` overflows
                // `0x4f7ffffe`; always keep strict IEEE `1.0 / a`.
                let a = f(self, 0)?;
                let one = self.s.m.f32(1.0f32.to_bits());
                let r = self.s.m.bin(self.cur, Bin::SDiv, one, a);
                float(self, r)
            }
            "v_rcp_f32" => {
                // Keep strict IEEE `1.0 / a` under `FMAD` (`116`) so
                // `v_div_scale_f32`+`v_rcp_f32`+`v_div_fixup_f32` sequences
                // remain `precise`; under `BINOP_*` or `RCP_ARCP`, tag with
                // `ALLOW_RECIPROCAL` only (hardware `MUFU.RCP` without
                // stripping `NaN`/`Inf` semantics on `v_div_fixup_f32`).
                let a = f(self, 0)?;
                let one = self.s.m.f32(1.0f32.to_bits());
                let ff = super::fast_float();
                let r = if ff
                    & (super::fast_float::BINOP_SAFE
                        | super::fast_float::BINOP_FAST
                        | super::fast_float::RCP_ARCP)
                    != 0
                {
                    self.s.m.bin_flags(
                        self.cur,
                        Bin::SDiv,
                        one,
                        a,
                        super::bitcode::fmf::ALLOW_RECIPROCAL,
                    )
                } else {
                    self.s.m.bin(self.cur, Bin::SDiv, one, a)
                };
                float(self, r)
            }
            "v_rsq_f32" | "v_sqrt_f32" | "v_log_f32" | "v_exp_f32" | "v_fract_f32"
            | "v_trunc_f32" | "v_floor_f32" | "v_ceil_f32" | "v_rndne_f32" | "v_sin_f32"
            | "v_cos_f32" => {
                let a = f(self, 0)?;
                let op = match name {
                    "v_rsq_f32" => 25,
                    "v_sqrt_f32" => 24,
                    "v_log_f32" => 23,
                    "v_exp_f32" => 21,
                    "v_fract_f32" => 22,
                    "v_trunc_f32" => 29,
                    "v_floor_f32" => 27,
                    "v_ceil_f32" => 28,
                    "v_rndne_f32" => 26,
                    "v_sin_f32" => 13,
                    _ => 12,
                };
                // Clamp `v_sqrt_f32` (`op == 24`) only: clamping `v_rsq_f32` or
                // `v_log_f32` negative inputs to `0.0` turns `NaN` (which
                // downstream `FMax(x, 0.0)` absorbs) into `±Inf` (which survives
                // `FMax` and blooms into black patches on skin/cloth).
                let a = if op == 24
                    && super::fast_float() & super::fast_float::SAFE_DOMAIN != 0
                {
                    let zero = self.s.m.f32(0);
                    self.binary(35, a, zero)
                } else {
                    a
                };
                let r = match op {
                    12 | 13 => self.trig_turns(a, op == 12),
                    22 => self.fract(a, 1.0, f32::from_bits(0x3F7F_FFFF)),
                    _ => self.unary(op, a),
                };
                float(self, r)
            }
            "v_cvt_i32_f32" | "v_cvt_u32_f32" | "v_cvt_flr_i32_f32" | "v_cvt_rpi_i32_f32" => {
                let mut a = f(self, 0)?;
                if name == "v_cvt_rpi_i32_f32" {
                    let h = self.s.m.f32(0.5f32.to_bits());
                    a = self.s.m.bin(c, Bin::Add, a, h);
                }
                if name != "v_cvt_i32_f32" && name != "v_cvt_u32_f32" {
                    a = self.unary(27, a);
                }
                // D3D's conversions saturate and give 0 for NaN, as the
                // hardware does (checked on the RX 6700 XT and WARP).
                let op = if name == "v_cvt_u32_f32" {
                    Cast::FpToUi
                } else {
                    Cast::FpToSi
                };
                let r = self.s.m.cast(c, op, a, self.s.t.i32);
                int(self, r)
            }
            "v_cvt_f32_f64" => {
                let (lo, hi) = self.f64_pair(inst, 0)?;
                let bits = self.f64_to_f32_bits(lo, hi);
                let r = self.as_float(bits);
                float(self, r)
            }
            "v_cvt_f32_i32" | "v_cvt_f32_u32" | "v_cvt_f32_ubyte0" | "v_cvt_f32_ubyte1"
            | "v_cvt_f32_ubyte2" | "v_cvt_f32_ubyte3" => {
                let mut a = s(self, 0)?;
                if let Some(n) = name.strip_prefix("v_cvt_f32_ubyte") {
                    let sh = self.s.m.i32(8 * u32::from(n.as_bytes()[0] - b'0'));
                    let ff = self.s.m.i32(0xff);
                    a = self.s.m.bin(c, Bin::LShr, a, sh);
                    a = self.s.m.bin(c, Bin::And, a, ff);
                }
                let op = if name == "v_cvt_f32_i32" {
                    Cast::SiToFp
                } else {
                    Cast::UiToFp
                };
                let r = self.s.m.cast(c, op, a, self.s.t.f32);
                float(self, r)
            }
            "v_cvt_off_f32_i4" => {
                // The low nibble as a signed 4-bit integer, over 16.
                let a = s(self, 0)?;
                let k28 = self.s.m.i32(28);
                let a = self.s.m.bin(c, Bin::Shl, a, k28);
                let a = self.s.m.bin(c, Bin::AShr, a, k28);
                let f = self.s.m.cast(c, Cast::SiToFp, a, self.s.t.f32);
                let k = self.s.m.f32(0.0625f32.to_bits());
                let r = self.s.m.bin(c, Bin::Mul, f, k);
                float(self, r)
            }
            "v_fma_mix_f32" | "v_fma_mixlo_f16" | "v_fma_mixhi_f16" => {
                // Each source is f32, or with op_sel_hi the low (op_sel: high)
                // f16 half; neg_hi is the absolute value here.
                let mut xs = Vec::new();
                for i in 0..3 {
                    let op = v.src.get(i).ok_or("a missing operand")?;
                    let mut x = if v.opsel_hi >> i & 1 != 0 {
                        let x = self.f16_operand(inst, op)?;
                        let h = if v.opsel >> i & 1 != 0 {
                            let k16 = self.s.m.i32(16);
                            self.s.m.bin(c, Bin::LShr, x, k16)
                        } else {
                            x
                        };
                        self.s
                            .op(c, "legacyF16ToF32", Attr::ReadNone, self.s.t.f32, 131, &[h])
                    } else {
                        let x = self.operand(inst, op)?;
                        self.as_float(x)
                    };
                    if v.neg_hi >> i & 1 != 0 {
                        x = self.unary(6, x);
                    }
                    if v.neg >> i & 1 != 0 {
                        let z = self.s.m.f32(0x8000_0000);
                        x = self.s.m.bin(c, Bin::Sub, z, x);
                    }
                    xs.push(x);
                }
                let mut r = self.fmad(xs[0], xs[1], xs[2]);
                if name == "v_fma_mix_f32" {
                    return float(self, r);
                }
                if v.clamp {
                    r = self.unary(7, r);
                }
                // The f16 result goes to one half; the other half stays.
                let Some(Operand::Vector { reg, .. }) = v.dst else {
                    return Err("a mixed-precision result");
                };
                let old = match inst.read(Reg::V(reg)) {
                    Some(o) => self.kept_half(o)?,
                    None => self.s.m.i32(0),
                };
                let h = self
                    .s
                    .op(c, "legacyF32ToF16", Attr::ReadNone, self.s.t.i32, 130, &[r]);
                self.s.m.note_f16_emulated(&[h]);
                let (keep, h) = if name == "v_fma_mixhi_f16" {
                    let k16 = self.s.m.i32(16);
                    (0xFFFF, self.s.m.bin(c, Bin::Shl, h, k16))
                } else {
                    (0xFFFF_0000, h)
                };
                let keep = self.s.m.i32(keep);
                let old = self.s.m.bin(c, Bin::And, old, keep);
                let x = self.s.m.bin(c, Bin::Or, old, h);
                self.write(inst, Reg::V(reg), x, guard);
                Ok(())
            }
            "v_cvt_pkrtz_f16_f32" => {
                let (a, bb) = (f(self, 0)?, f(self, 1)?);
                let fast_rtz = super::fast_float() & super::fast_float::F16_RTZ != 0;
                let mut half_rtz = |x: V| {
                    // `legacyF32ToF16` rounds toward zero on host hardware, but
                    // turns finite overflows (`> 65504`) into `±Inf` instead of
                    // clamping to `±65504` as `f16_toward_zero` does (which
                    // caused denoiser black blobs on bright highlights). Only
                    // bypass the software check when `bounded(x, 12) <= 15.0`
                    // proves `|x| <= 32768 < 65504`.
                    if fast_rtz && self.s.m.bounded(x, 12).is_some_and(|exp| exp <= 15.0) {
                        self.s.op(c, "legacyF32ToF16", Attr::ReadNone, self.s.t.i32, 130, &[x])
                    } else {
                        self.f16_toward_zero(x)
                    }
                };
                let lo = half_rtz(a);
                let hi = half_rtz(bb);
                let sh = self.s.m.i32(16);
                let hi = self.s.m.bin(c, Bin::Shl, hi, sh);
                let r = self.s.m.bin(c, Bin::Or, lo, hi);
                int(self, r)
            }
            "v_cvt_f16_f32" if v.opsel == 0 => {
                let a = f(self, 0)?;
                let r = self.round_half(a, false);
                let Some(Operand::Vector { reg, .. }) = v.dst else {
                    return Err("a 16-bit result outside a VGPR");
                };
                let r = self.low_half(inst, reg, r);
                int(self, r)
            }
            "v_pack_b32_f16" => {
                // Two f16 sources (op_sel: their high halves; abs and neg on
                // the sign bit) into the low and high half.
                let mut halves = Vec::new();
                for k in 0..2 {
                    let op = v.src.get(k).ok_or("a missing operand")?;
                    let mut x = self.f16_operand(inst, op)?;
                    if v.opsel >> k & 1 != 0 {
                        let k16 = self.s.m.i32(16);
                        x = self.s.m.bin(c, Bin::LShr, x, k16);
                    }
                    let mask = if v.abs >> k & 1 != 0 { 0x7FFF } else { 0xFFFF };
                    let mask = self.s.m.i32(mask);
                    x = self.s.m.bin(c, Bin::And, x, mask);
                    if v.neg >> k & 1 != 0 {
                        let sign = self.s.m.i32(0x8000);
                        x = self.s.m.bin(c, Bin::Xor, x, sign);
                    }
                    halves.push(x);
                }
                let k16 = self.s.m.i32(16);
                let hi = self.s.m.bin(c, Bin::Shl, halves[1], k16);
                let r = self.s.m.bin(c, Bin::Or, halves[0], hi);
                int(self, r)
            }
            "v_cvt_f32_f16" if v.opsel == 0 => {
                let a = s(self, 0)?;
                let r = self
                    .s
                    .op(c, "legacyF16ToF32", Attr::ReadNone, self.s.t.f32, 131, &[a]);
                float(self, r)
            }
            "v_cndmask_b32" => {
                let mask = match v.src.get(2) {
                    Some(&Operand::Scalar { code, .. }) => inst.read(Reg::S(code)),
                    _ => None,
                };
                const UNTRACKED: Why = "a select on an untracked mask";
                let cond = match mask.and_then(|m| self.x.st.masks.get(&m).copied()) {
                    Some(m) => self.boolean(m, c)?,
                    // A mask the code holds as a number (a constant bit
                    // pattern: every other lane, every other pair...):
                    // this lane's bit of it. Exact where host lanes are
                    // the console's.
                    None if self.mask_data == MaskData::Console => {
                        // Each host wave taken as a wave of its own has no
                        // console lane numbers to pick the bits by.
                        if self.local {
                            return Err("a constant lane mask in a half-wave");
                        }
                        let m = mask.ok_or(UNTRACKED)?;
                        let lo = self.i32_of(m).map_err(|_| UNTRACKED)?;
                        // wave64: the register after it holds lanes 32-63.
                        let high = match v.src.get(2) {
                            Some(&Operand::Scalar { code, .. }) if self.x.native.wave64 => {
                                Some(inst.read(Reg::S(code + 1)).ok_or(UNTRACKED)?)
                            }
                            _ => None,
                        };
                        let hi = match high {
                            Some(h) => Some(self.i32_of(h).map_err(|_| UNTRACKED)?),
                            None => None,
                        };
                        self.cross_lane(false)?;
                        self.lane_bit(c, lo, hi)
                    }
                    None => return Err(UNTRACKED),
                };
                if v.abs != 0 || v.neg != 0 {
                    let (a, bb) = (f(self, 0)?, f(self, 1)?);
                    let r = self.s.m.select(c, cond, bb, a);
                    return float(self, r);
                }
                let (a, bb) = (s(self, 0)?, s(self, 1)?);
                let r = self.s.m.select(c, cond, bb, a);
                int(self, r)
            }
            "v_add_co_u32" | "v_sub_co_u32" | "v_subrev_co_u32" | "v_add_co_ci_u32"
            | "v_sub_co_ci_u32" | "v_subrev_co_ci_u32" => {
                // The carry (borrow) out is a lane mask: this lane's bit.
                let (mut a, mut bb) = (s(self, 0)?, s(self, 1)?);
                if name.contains("subrev") {
                    std::mem::swap(&mut a, &mut bb);
                }
                let cin = if name.ends_with("_ci_u32") {
                    let m = match v.src.get(2) {
                        Some(&Operand::Scalar { code, .. }) => inst.read(Reg::S(code)),
                        _ => None,
                    };
                    let m = m
                        .and_then(|m| self.x.st.masks.get(&m).copied())
                        .ok_or("a carry-in from an untracked mask")?;
                    Some(self.boolean(m, c)?)
                } else {
                    None
                };
                let (r, carry) = self.add_sub_carry(c, name.starts_with("v_add"), a, bb, cin);
                int(self, r)?;
                if let Some(Operand::Scalar { code, .. }) = v.carry
                    && let Some(w) = inst.write(Reg::S(code))
                {
                    self.lane_bits.insert(w, carry);
                }
                for &(_, w) in &inst.writes {
                    self.vals
                        .entry(w)
                        .or_insert(Val::Missing("a lane mask read as data"));
                }
                Ok(())
            }
            "v_permlane16_b32" | "v_permlanex16_b32" => {
                // RDNA2 ISA 12.12: each nibble of {src2, src1} selects a lane
                // in this row of 16, or the other row of the same 32-lane half.
                // OP_SEL[0:1] are fetch-inactive and bound-control, not half selects;
                // OP_SEL[2:3] (src2 and the result) select nothing in a 32-bit operation
                // (`v_permlanex16_b32 v3, v2, -1, -1` with OP_SEL 0b1001, InstanceCulling).
                if v.abs != 0 || v.neg != 0 {
                    return Err("permlane input modifiers");
                }
                self.cross_lane(false)?;
                let fetch_inactive = v.opsel & 1 != 0;
                if fetch_inactive
                    && !all_lane_blocks(self.x.st).is_some_and(|all| all[self.cur_ir])
                {
                    // DXIL cannot read the last VGPR value of a host invocation
                    // that has left through a lane branch. A guard keeps it here.
                    return Err("a permlane fetch from lanes outside the host branch");
                }
                let (x, lo, hi) = (s(self, 0)?, s(self, 1)?, s(self, 2)?);
                let lane = self.lane_index();
                let (k7, k8, k15, k16, k31, k32, k4, one, zero) = (
                    self.s.m.i32(7),
                    self.s.m.i32(8),
                    self.s.m.i32(15),
                    self.s.m.i32(16),
                    self.s.m.i32(31),
                    self.s.m.i32(32),
                    self.s.m.i32(4),
                    self.s.m.i32(1),
                    self.s.m.i32(0),
                );
                let pos = self.s.m.bin(c, Bin::And, lane, k15);
                let lower = self.s.m.cmp(c, pred::IULT, pos, k8);
                let packed = self.s.m.select(c, lower, lo, hi);
                let shift = self.s.m.bin(c, Bin::And, pos, k7);
                let shift = self.s.m.bin(c, Bin::Mul, shift, k4);
                let pick = self.s.m.bin(c, Bin::LShr, packed, shift);
                let pick = self.s.m.bin(c, Bin::And, pick, k15);
                let not15 = self.s.m.i32(!15);
                let mut row = self.s.m.bin(c, Bin::And, lane, not15);
                if name == "v_permlanex16_b32" {
                    row = self.s.m.bin(c, Bin::Xor, row, k16);
                }
                let src = self.s.m.bin(c, Bin::Or, row, pick);
                let r = if fetch_inactive {
                    self.read_lane(x, src)
                } else {
                    // Ballot the console EXEC guard as well as the host's active
                    // invocations. Never shuffle from an inactive host lane.
                    let enabled = guard.unwrap_or_else(|| self.s.m.bool(true));
                    let i32t = self.s.t.i32;
                    let four = self.s.m.named_struct("dx.types.fouri32", vec![i32t; 4]);
                    let mask = self.s.op(
                        c, "waveActiveBallot", Attr::NoUnwind, four, 116, &[enabled],
                    );
                    let lo = self.s.m.extract(c, mask, 0);
                    let host = host_max_wave();
                    let word = if host > 0 && host <= 32 {
                        lo
                    } else {
                        let hi = self.s.m.extract(c, mask, 1);
                        let lower = self.s.m.cmp(c, pred::IULT, src, k32);
                        self.s.m.select(c, lower, lo, hi)
                    };
                    let bit = self.s.m.bin(c, Bin::And, src, k31);
                    let bit = self.s.m.bin(c, Bin::LShr, word, bit);
                    let bit = self.s.m.bin(c, Bin::And, bit, one);
                    let active = self.s.m.cmp(c, pred::NE, bit, zero);
                    let safe = self.s.m.select(c, active, src, lane);
                    let read = self.read_lane(x, safe);
                    let fallback = if v.opsel & 2 != 0 {
                        zero
                    } else {
                        let Some(Operand::Vector { reg, .. }) = v.dst else {
                            return Err("a permlane result outside a VGPR");
                        };
                        self.i32_of(inst.read(Reg::V(reg)).ok_or("a permlane old value")?)?
                    };
                    self.s.m.select(c, active, read, fallback)
                };
                int(self, r)
            }
            "v_readlane_b32" => {
                let (a, lane) = (s(self, 0)?, s(self, 1)?);
                // A computed lane in a pixel or vertex program is a host lane
                // (from a mask or `v_mbcnt`); a constant one is the console's.
                if self.mask_data == MaskData::Host && !matches!(lane, V::Const(_)) {
                    self.s.flags |= flags::WAVE_OPS;
                } else {
                    self.cross_lane(false)?;
                }
                if let Some(slot) = self.exchange.as_ref().map(|e| e.0) {
                    if self.local && self.local_any {
                        // this host wave's lane of that number (lanes 32..63 are 0..31 here)
                        let k31 = self.s.m.i32(31);
                        let here = self.s.m.bin(self.cur, Bin::And, lane, k31);
                        let r = self.read_lane(a, here);
                        return int(self, r);
                    }
                    if self.local {
                        return Err("a lane read in a half-wave");
                    }
                    if self.exchange.as_ref().is_some_and(|e| e.1) {
                        // a group of 32 or fewer: the lane is in this host wave
                        let r = self.read_lane(a, lane);
                        return int(self, r);
                    }
                    // If every lane of the console wave already holds the same value,
                    // no cross-half exchange or barrier is needed.
                    let alike = match &inst.fields {
                        Fields::Valu(v) => match v.src.first() {
                            Some(&Operand::Vector { reg, .. }) => {
                                inst.read(Reg::V(reg)).is_some_and(|x| self.uniform.contains(&x))
                            }
                            _ => true,
                        },
                        _ => false,
                    };
                    if alike {
                        return int(self, a);
                    }
                    // the lane that holds it may be in the other host wave: it gives it through LDS
                    if !self.all_lanes(self.cur_ir) {
                        need(self.cur_ir);
                        return Err("a lane read where not every lane runs");
                    }
                    let cl = self.console_lane();
                    let is = self.s.m.cmp(self.cur, pred::EQ, cl, lane);
                    // (console waves meeting on their own: a buffer of the next meeting, which
                    // needs no second meeting before it is written again)
                    let (lds, k, unique) = if self.pairs.is_some() {
                        (self.s.lds(), self.exchange_dword(), false)
                    } else {
                        self.exchange_storage(self.cur, slot, 1)
                    };
                    let at = self.begin_guarded(Some(is));
                    let ptr = self.s.m.element(self.cur, lds, k);
                    self.s.m.store(self.cur, ptr, a);
                    let store_blk = self.s.m.resolved_block(self.cur);
                    let store_inst = self.s.m.last_inst(self.cur);
                    self.end_guarded(at, &[]);
                    let (c2, absent) = if self.half_meet {
                        (self.order_waves(self.cur, self.reached_by_group()), None)
                    } else {
                        let absent = self.meet();
                        (self.cur, absent)
                    };
                    let ptr = self.s.m.element(c2, lds, k);
                    let r = self.s.m.load(c2, ptr);
                    // (the lane of a half that left before the meeting reads 0, as a lane that left)
                    let r = if absent.is_some() {
                        let k5 = self.s.m.i32(5);
                        let owner = self.s.m.bin(c2, Bin::LShr, lane, k5);
                        let k1 = self.s.m.i32(1);
                        let owner = self.s.m.bin(c2, Bin::And, owner, k1);
                        self.zero_if_absent(absent, owner, r)
                    } else {
                        r
                    };
                    if self.half_meet {
                        let c2_after = self.order_waves(c2, self.reached_by_group());
                        if unique
                            && c2_after == c2
                            && let (Some(st), Some(tb)) = (store_inst, self.s.m.last_inst(c2_after))
                        {
                            self.trailing_exchange_barriers.push((
                                store_blk,
                                st,
                                self.s.m.resolved_block(c2_after),
                                tb,
                            ));
                        }
                    } else if self.pairs.is_none() {
                        let before_meet = self.cur;
                        self.meet();
                        if unique
                            && self.cur == before_meet
                            && let (Some(st), Some(tb)) = (store_inst, self.s.m.last_inst(self.cur))
                        {
                            self.trailing_exchange_barriers.push((
                                store_blk,
                                st,
                                self.s.m.resolved_block(self.cur),
                                tb,
                            ));
                        }
                    }
                    return int(self, r);
                }
                let r = self.read_lane(a, lane);
                int(self, r)
            }
            "v_writelane_b32" => {
                // The lane given takes the scalar; the others keep their value.
                let (a, lane) = (s(self, 0)?, s(self, 1)?);
                let Some(Operand::Vector { reg, .. }) = v.dst else {
                    return Err("a lane write");
                };
                let old = match inst.read(Reg::V(reg)) {
                    Some(o) => self.i32_of(o)?,
                    None => self.s.m.i32(0),
                };
                self.cross_lane(false)?;
                if self.local && !self.local_any {
                    return Err("a lane write in a half-wave");
                }
                let me = self.console_lane();
                let is = self.s.m.cmp(c, pred::EQ, me, lane);
                let r = self.s.m.select(c, is, a, old);
                int(self, r)
            }
            "v_readfirstlane_b32"
                if inst
                    .writes
                    .first()
                    .is_some_and(|w| self.x.res.waterfall.reads.contains(&w.1)) =>
            {
                // A waterfall loop's read of a descriptor dword: the lane's own.
                let a = s(self, 0)?;
                int(self, a)
            }
            "v_readfirstlane_b32"
                if matches!(v.src.first(), Some(&Operand::Vector { reg, .. })
                    if inst.read(Reg::V(reg)).is_some_and(|x| self.own_bits.alike.contains(&x))) =>
            {
                // The bits a loop over a wave OR has still to visit (`own_bits`): every lane of
                // the host wave holds the same, so the first lane's is the lane's own.
                let a = s(self, 0)?;
                int(self, a)
            }
            "v_readfirstlane_b32" => {
                let a = s(self, 0)?;
                // two host waves that exchange: the console's first lane may be in the other
                // one, unless every lane holds the same value
                let alike = match v.src.first() {
                    Some(&Operand::Vector { reg, .. }) => {
                        inst.read(Reg::V(reg)).is_some_and(|x| self.uniform.contains(&x))
                    }
                    _ => true,
                };
                let halves = self.exchange.as_ref().is_some_and(|e| !e.1) && !self.local;
                // Alike in every lane the console runs: threads past a DispatchX count
                // (`partial_active`) skipped the LDS and memory reads it is made of and hold
                // another value, so the first lane is the first within the count.
                let first_guard = match (guard, self.partial_active) {
                    (g, Some(on)) if (halves && alike) || g.is_some() => {
                        Some(g.map_or(on, |g| self.s.m.bin(self.cur, Bin::And, g, on)))
                    }
                    (g, _) => g,
                };
                let (mine, any) = self.first_lane(a, first_guard);
                let r = if halves && !alike {
                    if !self.all_lanes(self.cur_ir) {
                        // shortcut: `VICTORY_FIRSTLANE_OWN=1` takes the host wave's own
                        // first lane, exact when the value is the same in every lane of
                        // the console wave (the ray-tracing builder's scans read a sum of
                        // scalars this way, inside a loop whose exit is per console wave).
                        static OWN: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
                        if *OWN.get_or_init(|| std::env::var_os("VICTORY_FIRSTLANE_OWN").is_some_and(|v| v == "1")) {
                            return int(self, mine);
                        }
                        need(self.cur_ir);
                        return Err("a first-lane read where not every lane runs");
                    }
                    let c = self.cur;
                    if guard.is_none() && super::shader_opt() & super::bitcode::opt::FIRST != 0 {
                        // Every lane is in EXEC: the console's first lane is
                        // lane 0, which the lower half of every console wave
                        // has. No half needs to ask the other whether it has
                        // a lane (an exchange of the constant 1: two group
                        // barriers), and the lower half's value is the answer.
                        let (lo, _) = self.exchange_halves(c, mine)?;
                        lo
                    } else {
                        let i32t = self.s.t.i32;
                        let has = self.s.m.cast(c, Cast::ZExt, any, i32t);
                        // (console waves meeting on their own: both in one meeting)
                        let ((lo_has, hi_has), (lo, hi)) = if self.pairs.is_some() {
                            let both = self.exchange_pairs(&[has, mine]);
                            (both[0], both[1])
                        } else {
                            self.exchange_halves_pair(c, has, mine)?
                        };
                        let c = self.cur;
                        let z = self.s.m.i32(0);
                        let in_lo = self.s.m.cmp(c, pred::NE, lo_has, z);
                        let in_hi = self.s.m.cmp(c, pred::NE, hi_has, z);
                        // neither half has a lane in EXEC: the console reads lane 0
                        let hi = self.s.m.select(c, in_hi, hi, lo);
                        self.s.m.select(c, in_lo, lo, hi)
                    }
                } else {
                    mine
                };
                int(self, r)
            }
            _ => {
                let r = self.integer(inst, name)?;
                int(self, r)
            }
        }
    }

    /// A 64-bit source (a register pair; inline constants sign-extend).
    fn src64(&mut self, inst: &Inst, k: usize) -> Result<V, Why> {
        let Fields::Valu(v) = &inst.fields else {
            unreachable!()
        };
        if v.abs >> k & 1 != 0 || v.neg >> k & 1 != 0 || v.sdwa.is_some() || v.dpp.is_some() {
            return Err("64-bit operand modifiers");
        }
        let c = self.cur;
        let i64t = self.s.m.int(64);
        self.s.flags |= flags::INT64;
        let op = *v.src.get(k).ok_or("a missing operand")?;
        let pair = |l: &mut Self, r: Reg, r1: Reg| -> Result<V, Why> {
            let lo = l.i32_of(inst.read(r).ok_or("an unread operand")?)?;
            let hi = l.i32_of(inst.read(r1).ok_or("an unread operand")?)?;
            Ok(l.join64(lo, hi))
        };
        match op {
            Operand::Vector { reg, .. } => pair(self, Reg::V(reg), Reg::V(reg + 1)),
            Operand::Scalar { code, .. } if code != NULL => {
                pair(self, Reg::S(code), Reg::S(code + 1))
            }
            Operand::Const(k @ 128..=208) => {
                let x = crate::resource::inline(k).ok_or("a special operand")?;
                Ok(self.s.m.int_const(i64t, i64::from(x as i32)))
            }
            // A signed 64-bit operand sign-extends its 32-bit literal, as
            // the hardware does (LLVM's AMDGPU operand rules).
            Operand::Literal(x) if inst.name().ends_with("_i64") => {
                Ok(self.s.m.int_const(i64t, i64::from(x as i32)))
            }
            _ => {
                // Literals (of unsigned and bit operands) and the null
                // register: zero-extended.
                let x = self.operand(inst, &op)?;
                Ok(self.s.m.cast(c, Cast::ZExt, x, i64t))
            }
        }
    }

    /// Reads an IEEE-754 binary64 operand as `(lo, hi)` 32-bit words, applying
    /// `abs` and `neg` input modifiers on operand `k`.
    fn f64_pair(&mut self, inst: &Inst, k: usize) -> Result<(V, V), Why> {
        let Fields::Valu(v) = &inst.fields else {
            unreachable!()
        };
        if v.sdwa.is_some() || v.dpp.is_some() {
            return Err("64-bit operand modifiers");
        }
        let op = *v.src.get(k).ok_or("a missing operand")?;
        let pair = |l: &mut Self, r: Reg, r1: Reg| -> Result<(V, V), Why> {
            let lo = l.i32_of(inst.read(r).ok_or("an unread operand")?)?;
            let hi = l.i32_of(inst.read(r1).ok_or("an unread operand")?)?;
            Ok((lo, hi))
        };
        let (lo, mut hi) = match op {
            Operand::Vector { reg, .. } => pair(self, Reg::V(reg), Reg::V(reg + 1))?,
            Operand::Scalar { code, .. } if code != NULL => {
                pair(self, Reg::S(code), Reg::S(code + 1))?
            }
            Operand::Const(128) => (self.s.m.i32(0), self.s.m.i32(0)),
            Operand::Const(c @ 240..=248) => {
                const INLINE_F64: [f64; 9] = [
                    0.5,
                    -0.5,
                    1.0,
                    -1.0,
                    2.0,
                    -2.0,
                    4.0,
                    -4.0,
                    1.0 / std::f64::consts::TAU,
                ];
                let bits = INLINE_F64[(c - 240) as usize].to_bits();
                (self.s.m.i32(bits as u32), self.s.m.i32((bits >> 32) as u32))
            }
            // GFX10 places a 32-bit literal in the high 32 bits of a 64-bit float operand.
            Operand::Literal(x) => (self.s.m.i32(0), self.s.m.i32(x)),
            _ => return Err("a 64-bit float operand"),
        };
        let c = self.cur;
        if v.abs >> k & 1 != 0 {
            let mask = self.s.m.i32(0x7FFF_FFFF);
            hi = self.s.m.bin(c, Bin::And, hi, mask);
        }
        if v.neg >> k & 1 != 0 {
            let sign = self.s.m.i32(0x8000_0000);
            hi = self.s.m.bin(c, Bin::Xor, hi, sign);
        }
        Ok((lo, hi))
    }

    /// Converts IEEE-754 binary64 `(lo, hi)` to binary32 bits with round-to-nearest-even,
    /// without requiring host `DOUBLES` (`f64`) support.
    fn f64_to_f32_bits(&mut self, lo: V, hi: V) -> V {
        let c = self.cur;
        let k0 = self.s.m.i32(0);
        let k1 = self.s.m.i32(1);
        let sign_mask = self.s.m.i32(0x8000_0000);
        let sign = self.s.m.bin(c, Bin::And, hi, sign_mask);

        let k20 = self.s.m.i32(20);
        let k7ff = self.s.m.i32(0x7FF);
        let exp64 = self.s.m.bin(c, Bin::LShr, hi, k20);
        let exp64 = self.s.m.bin(c, Bin::And, exp64, k7ff);

        let frac_mask = self.s.m.i32(0x000F_FFFF);
        let frac_hi = self.s.m.bin(c, Bin::And, hi, frac_mask);
        let frac_any = self.s.m.bin(c, Bin::Or, frac_hi, lo);
        let frac_nz = self.s.m.cmp(c, pred::NE, frac_any, k0);

        let k3 = self.s.m.i32(3);
        let k29 = self.s.m.i32(29);
        let m23_hi = self.s.m.bin(c, Bin::Shl, frac_hi, k3);
        let m23_lo = self.s.m.bin(c, Bin::LShr, lo, k29);
        let m23 = self.s.m.bin(c, Bin::Or, m23_hi, m23_lo);

        let rem_mask = self.s.m.i32(0x1FFF_FFFF);
        let rem = self.s.m.bin(c, Bin::And, lo, rem_mask);
        let half_rem = self.s.m.i32(0x1000_0000);
        let gt_half = self.s.m.cmp(c, pred::IUGT, rem, half_rem);
        let eq_half = self.s.m.cmp(c, pred::EQ, rem, half_rem);
        let m23_odd_bit = self.s.m.bin(c, Bin::And, m23, k1);
        let m23_odd = self.s.m.cmp(c, pred::NE, m23_odd_bit, k0);
        let tie_up = self.s.m.bin(c, Bin::And, eq_half, m23_odd);
        let norm_round = self.s.m.bin(c, Bin::Or, gt_half, tie_up);
        let norm_inc = self.s.m.select(c, norm_round, k1, k0);

        // Normal range: exp64 in [897, 1150] -> exp32 in [1, 254].
        let k896 = self.s.m.i32(896);
        let k23 = self.s.m.i32(23);
        let exp32 = self.s.m.bin(c, Bin::Sub, exp64, k896);
        let exp32_sh = self.s.m.bin(c, Bin::Shl, exp32, k23);
        let norm_body = self.s.m.bin(c, Bin::Add, exp32_sh, m23);
        let norm_body = self.s.m.bin(c, Bin::Add, norm_body, norm_inc);
        let norm_res = self.s.m.bin(c, Bin::Or, sign, norm_body);

        // Subnormal range: exp64 in [874, 896] -> shift in [1, 23].
        let k897 = self.s.m.i32(897);
        let k32 = self.s.m.i32(32);
        let k31 = self.s.m.i32(31);
        let imp = self.s.m.i32(0x0080_0000);
        let sig24 = self.s.m.bin(c, Bin::Or, imp, m23);
        let raw_shift = self.s.m.bin(c, Bin::Sub, k897, exp64);
        // Clamp shift to [1, 23] so shifts never produce poison outside the subnormal branch.
        let lt1 = self.s.m.cmp(c, pred::IULT, raw_shift, k1);
        let shift = self.s.m.select(c, lt1, k1, raw_shift);
        let gt23 = self.s.m.cmp(c, pred::IUGT, shift, k23);
        let shift = self.s.m.select(c, gt23, k23, shift);
        let sub_m = self.s.m.bin(c, Bin::LShr, sig24, shift);
        let inv_shift = self.s.m.bin(c, Bin::Sub, k32, shift);
        let lost = self.s.m.bin(c, Bin::Shl, sig24, inv_shift);
        let round_bit = self.s.m.bin(c, Bin::LShr, lost, k31);
        let round_on = self.s.m.cmp(c, pred::NE, round_bit, k0);
        let low31 = self.s.m.i32(0x7FFF_FFFF);
        let lost_lo = self.s.m.bin(c, Bin::And, lost, low31);
        let sticky = self.s.m.bin(c, Bin::Or, lost_lo, rem);
        let sticky_on = self.s.m.cmp(c, pred::NE, sticky, k0);
        let sub_odd_bit = self.s.m.bin(c, Bin::And, sub_m, k1);
        let sub_odd = self.s.m.cmp(c, pred::NE, sub_odd_bit, k0);
        let sub_tie = self.s.m.bin(c, Bin::Or, sticky_on, sub_odd);
        let sub_round = self.s.m.bin(c, Bin::And, round_on, sub_tie);
        let sub_inc = self.s.m.select(c, sub_round, k1, k0);
        let sub_body = self.s.m.bin(c, Bin::Add, sub_m, sub_inc);
        let sub_res = self.s.m.bin(c, Bin::Or, sign, sub_body);

        // Underflow range: exp64 < 874. Only exp64 == 873 with non-zero fraction rounds up to min subnormal (1).
        let k873 = self.s.m.i32(873);
        let eq873 = self.s.m.cmp(c, pred::EQ, exp64, k873);
        let round_min = self.s.m.bin(c, Bin::And, eq873, frac_nz);
        let min_bit = self.s.m.select(c, round_min, k1, k0);
        let under_res = self.s.m.bin(c, Bin::Or, sign, min_bit);

        // Overflow / Inf / NaN: exp64 >= 1151.
        let is_exp_all = self.s.m.cmp(c, pred::EQ, exp64, k7ff);
        let is_nan = self.s.m.bin(c, Bin::And, is_exp_all, frac_nz);
        let inf_bits = self.s.m.i32(0x7F80_0000);
        let qnan_bits = self.s.m.i32(0x7FC0_0000);
        let nan_body = self.s.m.bin(c, Bin::Or, qnan_bits, m23);
        let over_body = self.s.m.select(c, is_nan, nan_body, inf_bits);
        let over_res = self.s.m.bin(c, Bin::Or, sign, over_body);

        // Select final result by exponent range.
        let k874 = self.s.m.i32(874);
        let k1151 = self.s.m.i32(1151);
        let is_under = self.s.m.cmp(c, pred::IULT, exp64, k874);
        let is_sub = self.s.m.cmp(c, pred::IULT, exp64, k897);
        let is_over = self.s.m.cmp(c, pred::IUGE, exp64, k1151);
        let r = self.s.m.select(c, is_over, over_res, norm_res);
        let r = self.s.m.select(c, is_sub, sub_res, r);
        self.s.m.select(c, is_under, under_res, r)
    }

    fn join64(&mut self, lo: V, hi: V) -> V {
        let c = self.cur;
        let ty = self.s.m.int(64);
        let lo = self.s.m.cast(c, Cast::ZExt, lo, ty);
        let hi = self.s.m.cast(c, Cast::ZExt, hi, ty);
        let shift = self.s.m.int_const(ty, 32);
        let hi = self.s.m.bin(c, Bin::Shl, hi, shift);
        self.s.m.bin(c, Bin::Or, lo, hi)
    }

    /// The bits of the float nearest the double whose dwords are `lo` and
    /// `hi`, on 32-bit integers: round to nearest even, infinities and NaN
    /// kept (a NaN stays quiet), a result below the smallest normal float
    /// signed zero (flushed, as the console's default float mode does).
    // The flush-to-zero form of v_cvt_f32_f64: kept beside the IEEE form in use until the console's
    // float mode for this instruction is checked.
    #[allow(dead_code)]
    fn f64_bits_to_f32_bits(&mut self, lo: V, hi: V) -> V {
        let c = self.cur;
        let k = |l: &mut Self, x: u32| l.s.m.i32(x);
        let (k20, k29, k3, k23) = (k(self, 20), k(self, 29), k(self, 3), k(self, 23));
        let sign_mask = k(self, 0x8000_0000);
        let sign = self.s.m.bin(c, Bin::And, hi, sign_mask);
        let e = self.s.m.bin(c, Bin::LShr, hi, k20);
        let e_mask = k(self, 0x7ff);
        let e = self.s.m.bin(c, Bin::And, e, e_mask);
        // The top 23 bits of the 52-bit mantissa, and the 29 below them.
        let m_mask = k(self, 0x000f_ffff);
        let mh = self.s.m.bin(c, Bin::And, hi, m_mask);
        let mh = self.s.m.bin(c, Bin::Shl, mh, k3);
        let ml = self.s.m.bin(c, Bin::LShr, lo, k29);
        let m = self.s.m.bin(c, Bin::Or, mh, ml);
        let rest_mask = k(self, 0x1fff_ffff);
        let rest = self.s.m.bin(c, Bin::And, lo, rest_mask);
        // Round to nearest even: up past half, or at half when odd.
        let half = k(self, 0x1000_0000);
        let one = k(self, 1);
        let above = self.s.m.cmp(c, pred::IUGT, rest, half);
        let at = self.s.m.cmp(c, pred::EQ, rest, half);
        let odd = self.s.m.bin(c, Bin::And, m, one);
        let zero = k(self, 0);
        let odd = self.s.m.cmp(c, pred::NE, odd, zero);
        let tie = self.s.m.bin(c, Bin::And, at, odd);
        let up = self.s.m.bin(c, Bin::Or, above, tie);
        let up = self.s.m.select(c, up, one, zero);
        // Rebias the exponent (1023 → 127); a carry out of the mantissa
        // steps the exponent, up to infinity.
        let bias = k(self, 1023 - 127);
        let e32 = self.s.m.bin(c, Bin::Sub, e, bias);
        let ex = self.s.m.bin(c, Bin::Shl, e32, k23);
        let normal = self.s.m.bin(c, Bin::Add, ex, m);
        let normal = self.s.m.bin(c, Bin::Add, normal, up);
        let normal = self.s.m.bin(c, Bin::Or, normal, sign);
        // Exponents out of the float's range (signed, after rebiasing).
        let inf = k(self, 0x7f80_0000);
        let inf = self.s.m.bin(c, Bin::Or, inf, sign);
        let k255 = k(self, 255);
        let big = self.s.m.cmp(c, pred::SGE, e32, k255);
        let small = self.s.m.cmp(c, pred::SLE, e32, zero);
        let r = self.s.m.select(c, big, inf, normal);
        let r = self.s.m.select(c, small, sign, r);
        // Infinity and NaN (a NaN with any mantissa bit set stays a NaN).
        let all = k(self, 0x7ff);
        let special = self.s.m.cmp(c, pred::EQ, e, all);
        let any = self.s.m.bin(c, Bin::Or, mh, ml);
        let any = self.s.m.bin(c, Bin::Or, any, rest);
        let nan = self.s.m.cmp(c, pred::NE, any, zero);
        let quiet = k(self, 0x0040_0000);
        let quiet = self.s.m.select(c, nan, quiet, zero);
        let special_bits = self.s.m.bin(c, Bin::Or, inf, quiet);
        self.s.m.select(c, special, special_bits, r)
    }

    /// The low and high dwords of an i64.
    fn split64(&mut self, x: V) -> (V, V) {
        let c = self.cur;
        let i64t = self.s.m.int(64);
        let k32 = self.s.m.int_const(i64t, 32);
        let lo = self.s.m.cast(c, Cast::Trunc, x, self.s.t.i32);
        let hi = self.s.m.bin(c, Bin::LShr, x, k32);
        let hi = self.s.m.cast(c, Cast::Trunc, hi, self.s.t.i32);
        (lo, hi)
    }

    /// Source `k` of a 16-bit operation in the low 16 bits (the rest 0):
    /// op_sel (or an SDWA word select) picks the high half; inline float
    /// constants are f16 values here.
    fn half_src(&mut self, inst: &Inst, k: usize) -> Result<V, Why> {
        let Fields::Valu(v) = &inst.fields else {
            unreachable!()
        };
        let op = *v.src.get(k).ok_or("a missing operand")?;
        let mut high = v.opsel >> k & 1 != 0;
        if let Some(sd) = v.sdwa {
            match sd.src_sel.get(k).copied().unwrap_or(6) {
                4 => {}
                5 => high = true,
                6 => {}
                _ => return Err("a byte select on a 16-bit operation"),
            }
        }
        let x = match self.src0 {
            Some(x) if k == 0 => x,
            _ => self.f16_operand(inst, &op)?,
        };
        let c = self.cur;
        let x = if high {
            let k16 = self.s.m.i32(16);
            self.s.m.bin(c, Bin::LShr, x, k16)
        } else {
            x
        };
        let m = self.s.m.i32(0xFFFF);
        Ok(self.s.m.bin(c, Bin::And, x, m))
    }

    /// An f16 source as an f32 (exact), with its abs/neg modifiers.
    fn half_fsrc(&mut self, inst: &Inst, k: usize) -> Result<V, Why> {
        let Fields::Valu(v) = &inst.fields else {
            unreachable!()
        };
        let h = self.half_src(inst, k)?;
        let f32t = self.s.t.f32;
        let mut f = self
            .s
            .op(self.cur, "legacyF16ToF32", Attr::ReadNone, f32t, 131, &[h]);
        if v.abs >> k & 1 != 0 {
            f = self.unary(6, f);
        }
        if v.neg >> k & 1 != 0 {
            let z = self.s.m.f32(0x8000_0000);
            f = self.s.m.bin(self.cur, Bin::Sub, z, f);
        }
        Ok(f)
    }

    /// Writes a 16-bit result (low bits of `x`) into the destination's low
    /// half, or its high half with op_sel bit 3 (or an SDWA WORD_1 select);
    /// the other half is kept (GFX10).
    fn write_half(&mut self, inst: &Inst, x: V, guard: Option<V>) -> Result<(), Why> {
        let Fields::Valu(v) = &inst.fields else {
            unreachable!()
        };
        let Some(Operand::Vector { reg, .. }) = v.dst else {
            return Err("a 16-bit result outside a VGPR");
        };
        let mut high = v.opsel >> 3 & 1 != 0;
        // UNUSED_SEXT extends bit 15 only for WORD_0. WORD_1 has
        // nothing above it to extend, and its low word is zero-padded.
        let mut keep = true;
        let mut sext = false;
        if let Some(sd) = v.sdwa {
            match (sd.dst_sel, sd.dst_unused) {
                (4, 2) => {}
                (5, 2) => high = true,
                (4, 1) => (keep, sext) = (false, true),
                (4, 0) | (6, 0..=2) => keep = false,
                (5, 0 | 1) => (high, keep) = (true, false),
                _ => return Err("an SDWA destination of a 16-bit operation"),
            }
        }
        let c = self.cur;
        let old = match inst.read(Reg::V(reg)).map(|o| self.i32_of(o)) {
            Some(Ok(o)) if keep => o,
            _ => self.s.m.i32(0),
        };
        let (k16, low) = (self.s.m.i32(16), self.s.m.i32(0xFFFF));
        let x = self.s.m.bin(c, Bin::And, x, low);
        let r = if sext {
            let shifted = self.s.m.bin(c, Bin::Shl, x, k16);
            self.s.m.bin(c, Bin::AShr, shifted, k16)
        } else if high {
            let o = self.s.m.bin(c, Bin::And, old, low);
            let x = self.s.m.bin(c, Bin::Shl, x, k16);
            self.s.m.bin(c, Bin::Or, o, x)
        } else {
            let keep = self.s.m.i32(0xFFFF_0000);
            let o = self.s.m.bin(c, Bin::And, old, keep);
            self.s.m.bin(c, Bin::Or, o, x)
        };
        self.write_placed(inst, Reg::V(reg), r, guard);
        Ok(())
    }

    /// 16-bit operations, computed in f32 or i32: f16 sums, differences and
    /// products are exact there and round once to f16 (f32 has the 2 x 11 +
    /// 2 bits that make double rounding harmless); `None` if `name` is none.
    fn valu16(&mut self, inst: &Inst, name: &str, guard: Option<V>) -> Option<Result<(), Why>> {
        const FLOAT2: &[&str] = &[
            "v_add_f16",
            "v_sub_f16",
            "v_subrev_f16",
            "v_mul_f16",
            "v_max_f16",
            "v_min_f16",
        ];
        const FLOAT3: &[&str] = &[
            "v_fma_f16",
            "v_mad_f16",
            "v_fmac_f16",
            "v_mac_f16",
            "v_max3_f16",
            "v_min3_f16",
            "v_med3_f16",
        ];
        const FLOAT1: &[&str] = &[
            "v_rcp_f16",
            "v_sqrt_f16",
            "v_rsq_f16",
            "v_log_f16",
            "v_exp_f16",
            "v_fract_f16",
            "v_trunc_f16",
            "v_floor_f16",
            "v_ceil_f16",
            "v_rndne_f16",
            "v_sin_f16",
            "v_cos_f16",
            "v_cvt_f16_u16",
            "v_cvt_f16_i16",
        ];
        const INT: &[&str] = &[
            "v_add_nc_u16",
            "v_sub_nc_u16",
            "v_subrev_nc_u16",
            "v_mul_lo_u16",
            "v_lshlrev_b16",
            "v_lshrrev_b16",
            "v_ashrrev_i16",
            "v_max_u16",
            "v_max_i16",
            "v_min_u16",
            "v_min_i16",
            "v_cvt_u16_f16",
            "v_cvt_i16_f16",
            "v_cvt_norm_i16_f16",
            "v_cvt_norm_u16_f16",
        ];
        let all = [FLOAT1, FLOAT2, FLOAT3, INT];
        if !all.iter().any(|l| l.contains(&name))
            && !matches!(name, "v_cvt_f16_f32" | "v_cvt_f32_f16")
        {
            return None;
        }
        Some(self.valu16_op(inst, name, guard, FLOAT1, FLOAT2, FLOAT3))
    }

    #[allow(clippy::too_many_arguments)]
    fn valu16_op(
        &mut self,
        inst: &Inst,
        name: &str,
        guard: Option<V>,
        float1: &[&str],
        float2: &[&str],
        float3: &[&str],
    ) -> Result<(), Why> {
        let Fields::Valu(v) = &inst.fields else {
            unreachable!()
        };
        let c = self.cur;
        let i32t = self.s.t.i32;
        let f32t = self.s.t.f32;
        if name == "v_cvt_f32_f16" {
            let f = self.half_fsrc(inst, 0)?;
            return self.write_f(inst, f, guard);
        }
        let float_result = |l: &mut Self, mut f: V, emulated: bool| -> Result<(), Why> {
            match v.omod {
                0 => {}
                k => {
                    let factor = [1.0f32, 2.0, 4.0, 0.5][usize::from(k)];
                    let k = l.s.m.f32(factor.to_bits());
                    f = l.s.m.bin(l.cur, Bin::Mul, f, k);
                }
            }
            if v.clamp {
                f = l.unary(7, f);
            }
            // The console rounds to nearest; the host's conversion may round toward zero
            // (NVIDIA's does), one step of the last place lower where the two differ.
            // shortcut: the host's conversion unless `VICTORY_F16_NEAREST=1`
            // ([`f16_nearest_on`]), which costs a dozen instructions per result.
            let h = l.round_half(f, f16_nearest_on());
            if emulated {
                l.s.m.note_f16_emulated(&[h]);
            }
            l.write_half(inst, h, guard)
        };
        if name == "v_cvt_f16_f32" {
            let f = self.fsrc(inst, 0)?;
            return float_result(self, f, false);
        }
        if float2.contains(&name) {
            let (a, b) = (self.half_fsrc(inst, 0)?, self.half_fsrc(inst, 1)?);
            let r = match name {
                "v_add_f16" => self.fbin(Bin::Add, a, b),
                "v_sub_f16" => self.fbin(Bin::Sub, a, b),
                "v_subrev_f16" => self.fbin(Bin::Sub, b, a),
                "v_mul_f16" => self.fbin(Bin::Mul, a, b),
                "v_max_f16" => self.max_min(true, a, b),
                _ => self.max_min(false, a, b),
            };
            return float_result(self, r, true);
        }
        if float3.contains(&name) {
            let (a, b) = (self.half_fsrc(inst, 0)?, self.half_fsrc(inst, 1)?);
            let acc = if matches!(name, "v_fmac_f16" | "v_mac_f16") {
                // The accumulator is the destination's half that is written.
                let Some(Operand::Vector { reg, .. }) = v.dst else {
                    return Err("an accumulator");
                };
                let x = self.i32_of(inst.read(Reg::V(reg)).ok_or("an accumulator")?)?;
                let x = if v.opsel >> 3 & 1 != 0 {
                    let k16 = self.s.m.i32(16);
                    self.s.m.bin(c, Bin::LShr, x, k16)
                } else {
                    x
                };
                let m = self.s.m.i32(0xFFFF);
                let x = self.s.m.bin(c, Bin::And, x, m);
                self.s
                    .op(c, "legacyF16ToF32", Attr::ReadNone, f32t, 131, &[x])
            } else {
                self.half_fsrc(inst, 2)?
            };
            let r = match name {
                // shortcut: fused f16 multiply-adds as FMad in f32 (the
                // product is exact; the sum rounds twice).
                "v_fma_f16" | "v_fmac_f16" | "v_mad_f16" | "v_mac_f16" => self.fmad(a, b, acc),
                "v_max3_f16" => {
                    let t = self.max_min(true, a, b);
                    self.max_min(true, t, acc)
                }
                "v_min3_f16" => {
                    let t = self.max_min(false, a, b);
                    self.max_min(false, t, acc)
                }
                _ => self.med3(a, b, acc),
            };
            return float_result(self, r, true);
        }
        if float1.contains(&name) {
            let r = match name {
                "v_cvt_f16_u16" | "v_cvt_f16_i16" => {
                    let mut x = self.half_src(inst, 0)?;
                    let op = if name == "v_cvt_f16_i16" {
                        let k16 = self.s.m.i32(16);
                        let t = self.s.m.bin(c, Bin::Shl, x, k16);
                        x = self.s.m.bin(c, Bin::AShr, t, k16);
                        Cast::SiToFp
                    } else {
                        Cast::UiToFp
                    };
                    self.s.m.cast(c, op, x, f32t)
                }
                "v_rcp_f16" => {
                    let a = self.half_fsrc(inst, 0)?;
                    let one = self.s.m.f32(1.0f32.to_bits());
                    self.fbin(Bin::SDiv, one, a)
                }
                _ => {
                    let a = self.half_fsrc(inst, 0)?;
                    let op = match name {
                        "v_sqrt_f16" => 24,
                        "v_rsq_f16" => 25,
                        "v_log_f16" => 23,
                        "v_exp_f16" => 21,
                        "v_fract_f16" => 22,
                        "v_trunc_f16" => 29,
                        "v_floor_f16" => 27,
                        "v_ceil_f16" => 28,
                        "v_rndne_f16" => 26,
                        "v_sin_f16" => 13,
                        _ => 12,
                    };
                    // Clamp `v_sqrt_f16` (`op == 24`) only (see `v_sqrt_f32`).
                    let a = if op == 24
                        && super::fast_float() & super::fast_float::SAFE_DOMAIN != 0
                    {
                        let zero = self.s.m.f32(0);
                        self.binary(35, a, zero)
                    } else {
                        a
                    };
                    match op {
                        12 | 13 => self.trig_turns(a, op == 12),
                        // Any f16 in (-2^-11, 0) has fract >= 1 - 2^-12; clamp to 0x3bff (1 - 2^-11).
                        22 => self.fract(a, 1.0 - 1.0 / 4096.0, 1.0 - 1.0 / 2048.0),
                        _ => self.unary(op, a),
                    }
                }
            };
            return float_result(self, r, !name.starts_with("v_cvt_"));
        }
        if matches!(name, "v_cvt_u16_f16" | "v_cvt_i16_f16") {
            if v.clamp || v.omod != 0 {
                return Err("modifiers on a 16-bit integer operation");
            }
            // Toward zero, saturating at the 16-bit range (infinities
            // included); NaN gives 0. Clamped in f32 first, where every
            // f16 is exact, so the conversion never leaves i32's range
            // (upstream PR #384's arithmetic; the source's abs and neg
            // modifiers are applied by `half_fsrc`, as before).
            let a = self.half_fsrc(inst, 0)?;
            let (lo, hi) = if name == "v_cvt_u16_f16" {
                (0.0f32, 65535.0f32)
            } else {
                (-32768.0, 32767.0)
            };
            let (lo, hi) = (self.s.m.f32(lo.to_bits()), self.s.m.f32(hi.to_bits()));
            let t = self.binary(35, a, lo);
            let t = self.binary(36, t, hi);
            let r = self.s.m.cast(c, Cast::FpToSi, t, i32t);
            let nan = self.s.m.cmp(c, pred::UNO, a, a);
            let z = self.s.m.i32(0);
            let r = self.s.m.select(c, nan, z, r);
            return self.write_half(inst, r, guard);
        }
        if matches!(name, "v_cvt_norm_i16_f16" | "v_cvt_norm_u16_f16") {
            if v.clamp || v.omod != 0 {
                return Err("modifiers on a 16-bit integer operation");
            }
            let r = self.cvt_norm16(inst, name == "v_cvt_norm_i16_f16")?;
            return self.write_half(inst, r, guard);
        }
        // 16-bit integers: computed on the low halves, the low 16 bits kept.
        if v.clamp || v.omod != 0 || v.abs != 0 || v.neg != 0 {
            return Err("modifiers on a 16-bit integer operation");
        }
        let r = {
            let (mut a, mut b) = (self.half_src(inst, 0)?, self.half_src(inst, 1)?);
            let k16 = self.s.m.i32(16);
            let sext = |l: &mut Self, x: V| {
                let t = l.s.m.bin(c, Bin::Shl, x, k16);
                l.s.m.bin(c, Bin::AShr, t, k16)
            };
            if name.ends_with("_i16") {
                a = sext(self, a);
                b = sext(self, b);
            }
            let k15 = self.s.m.i32(15);
            match name {
                "v_add_nc_u16" => self.s.m.bin(c, Bin::Add, a, b),
                "v_sub_nc_u16" => self.s.m.bin(c, Bin::Sub, a, b),
                "v_subrev_nc_u16" => self.s.m.bin(c, Bin::Sub, b, a),
                "v_mul_lo_u16" => self.s.m.bin(c, Bin::Mul, a, b),
                "v_lshlrev_b16" | "v_lshrrev_b16" | "v_ashrrev_i16" => {
                    // src0 is the shift (4 bits), src1 the value.
                    let sh = self.s.m.bin(c, Bin::And, a, k15);
                    let x = if name == "v_ashrrev_i16" {
                        sext(self, b)
                    } else {
                        b
                    };
                    let op = match name {
                        "v_lshlrev_b16" => Bin::Shl,
                        "v_lshrrev_b16" => Bin::LShr,
                        _ => Bin::AShr,
                    };
                    self.s.m.bin(c, op, x, sh)
                }
                _ => {
                    let p = match name {
                        "v_max_u16" => pred::IUGT,
                        "v_min_u16" => pred::IULT,
                        "v_max_i16" => pred::SGT,
                        _ => pred::SLT,
                    };
                    let t = self.s.m.cmp(c, p, a, b);
                    self.s.m.select(c, t, a, b)
                }
            }
        };
        self.write_half(inst, r, guard)
    }

    /// `v_cvt_norm_i16_f16` / `v_cvt_norm_u16_f16`: the f16 source (with its
    /// abs/neg modifiers) clamped to [-1, 1] or [0, 1], times 32767 or 65535,
    /// rounded to nearest even once from the exact product; NaN gives 0.
    /// Worked on the f16's bits in integers, because in f32 the product
    /// (up to 26 significant bits) would round before the rounding to an
    /// integer.
    fn cvt_norm16(&mut self, inst: &Inst, signed: bool) -> Result<V, Why> {
        let Fields::Valu(v) = &inst.fields else {
            unreachable!()
        };
        let c = self.cur;
        let k = |l: &mut Self, x: u32| l.s.m.i32(x);
        let mut h = self.half_src(inst, 0)?;
        if v.abs & 1 != 0 {
            let m = k(self, 0x7FFF);
            h = self.s.m.bin(c, Bin::And, h, m);
        }
        if v.neg & 1 != 0 {
            let m = k(self, 0x8000);
            h = self.s.m.bin(c, Bin::Xor, h, m);
        }
        let scale = if signed { 0x7FFF } else { 0xFFFF };
        let (k0, k1, k10) = (k(self, 0), k(self, 1), k(self, 10));
        let mag_mask = k(self, 0x7FFF);
        let mag = self.s.m.bin(c, Bin::And, h, mag_mask);
        let k15 = k(self, 15);
        let neg = self.s.m.bin(c, Bin::LShr, h, k15);
        let neg = self.s.m.cmp(c, pred::NE, neg, k0);
        // |x| < 1: x = m * 2^-s with m < 2^11 and 11 <= s <= 24.
        let exp = self.s.m.bin(c, Bin::LShr, mag, k10);
        let man_mask = k(self, 0x3FF);
        let man = self.s.m.bin(c, Bin::And, mag, man_mask);
        let implicit = k(self, 0x400);
        let normal = self.s.m.bin(c, Bin::Or, man, implicit);
        let sub = self.s.m.cmp(c, pred::EQ, exp, k0);
        let m = self.s.m.select(c, sub, man, normal);
        let k25 = k(self, 25);
        let s_norm = self.s.m.bin(c, Bin::Sub, k25, exp);
        let k24 = k(self, 24);
        let sh = self.s.m.select(c, sub, k24, s_norm);
        let ks = k(self, scale);
        let p = self.s.m.bin(c, Bin::Mul, m, ks);
        let q = self.s.m.bin(c, Bin::LShr, p, sh);
        let one_s = self.s.m.bin(c, Bin::Shl, k1, sh);
        let low_mask = self.s.m.bin(c, Bin::Sub, one_s, k1);
        let rem = self.s.m.bin(c, Bin::And, p, low_mask);
        let half = self.s.m.bin(c, Bin::LShr, one_s, k1);
        let above = self.s.m.cmp(c, pred::IUGT, rem, half);
        let tie = self.s.m.cmp(c, pred::EQ, rem, half);
        let odd = self.s.m.bin(c, Bin::And, q, k1);
        let odd = self.s.m.cmp(c, pred::NE, odd, k0);
        let tie_up = self.s.m.bin(c, Bin::And, tie, odd);
        let up = self.s.m.bin(c, Bin::Or, above, tie_up);
        let r = self.s.m.select(c, up, k1, k0);
        let r = self.s.m.bin(c, Bin::Add, q, r);
        // |x| >= 1 (and infinity) saturates; NaN gives 0.
        let one_h = k(self, 0x3C00);
        let big = self.s.m.cmp(c, pred::IUGE, mag, one_h);
        let r = self.s.m.select(c, big, ks, r);
        let inf = k(self, 0x7C00);
        let nan = self.s.m.cmp(c, pred::IUGT, mag, inf);
        let r = self.s.m.select(c, nan, k0, r);
        let r = if signed {
            let n = self.s.m.bin(c, Bin::Sub, k0, r);
            self.s.m.select(c, neg, n, r)
        } else {
            self.s.m.select(c, neg, k0, r)
        };
        let m16 = k(self, 0xFFFF);
        Ok(self.s.m.bin(c, Bin::And, r, m16))
    }

    /// Half `high` of source `k` of a packed (VOP3P) operation, in the low
    /// 16 bits: op_sel picks the half the low result reads, op_sel_hi the
    /// half the high result reads. Packed integer instructions see the f32
    /// bits of an inline float constant.
    fn packed_src(&mut self, inst: &Inst, k: usize, high: bool, float: bool) -> Result<V, Why> {
        let Fields::Valu(v) = &inst.fields else {
            unreachable!()
        };
        let op = *v.src.get(k).ok_or("a missing operand")?;
        let sel = if high { v.opsel_hi } else { v.opsel } >> k & 1 != 0;
        let x = if float {
            self.f16_operand(inst, &op)?
        } else {
            self.operand(inst, &op)?
        };
        let c = self.cur;
        let x = if sel {
            let k16 = self.s.m.i32(16);
            self.s.m.bin(c, Bin::LShr, x, k16)
        } else {
            x
        };
        let m = self.s.m.i32(0xFFFF);
        Ok(self.s.m.bin(c, Bin::And, x, m))
    }

    /// Half `high` of source `k` of `v_pk_fmac_f16`, in the low 16 bits: a
    /// VOP2 operation (no op_sel) whose third source is its destination.
    fn fmac_half(&mut self, inst: &Inst, k: usize, high: bool) -> Result<V, Why> {
        let Fields::Valu(v) = &inst.fields else {
            unreachable!()
        };
        let op = if k == 2 { v.dst } else { v.src.get(k).copied() };
        let op = op.ok_or("a missing operand")?;
        if matches!(op, Operand::Const(_) | Operand::Literal(_)) {
            // shortcut: no constant operand seen; its high half is not known.
            return Err("a constant operand of v_pk_fmac_f16");
        }
        let x = self.operand(inst, &op)?;
        let c = self.cur;
        let x = if high {
            let k16 = self.s.m.i32(16);
            self.s.m.bin(c, Bin::LShr, x, k16)
        } else {
            x
        };
        let m = self.s.m.i32(0xFFFF);
        Ok(self.s.m.bin(c, Bin::And, x, m))
    }

    /// Packed 16-bit operations (`v_pk_*`): each half computed as the
    /// 16-bit operation does, f16 through f32 as in [`Self::valu16`].
    fn packed16(&mut self, inst: &Inst, op: &str, guard: Option<V>) -> Result<(), Why> {
        let Fields::Valu(v) = &inst.fields else {
            unreachable!()
        };
        let float = op.ends_with("_f16");
        let n = match op {
            "fma_f16" | "fmac_f16" | "mad_u16" | "mad_i16" => 3,
            "add_f16" | "mul_f16" | "min_f16" | "max_f16" | "add_u16" | "sub_u16" | "add_i16"
            | "sub_i16" | "mul_lo_u16" | "lshlrev_b16" | "lshrrev_b16" | "ashrrev_i16"
            | "max_u16" | "min_u16" | "max_i16" | "min_i16" => 2,
            _ => return Err("a packed 16-bit operation"),
        };
        if v.omod != 0 || !float && (v.clamp || v.neg != 0 || v.neg_hi != 0) {
            return Err("modifiers on a packed integer operation");
        }
        let c = self.cur;
        let (i32t, f32t) = (self.s.t.i32, self.s.t.f32);
        let mut halves = Vec::new();
        let mut f16_cvts = [None; 2];
        for (half_i, high) in [false, true].into_iter().enumerate() {
            let mut xs = Vec::new();
            for k in 0..n {
                let h = if op == "fmac_f16" {
                    self.fmac_half(inst, k, high)?
                } else {
                    self.packed_src(inst, k, high, float)?
                };
                if float {
                    let mut f = self
                        .s
                        .op(c, "legacyF16ToF32", Attr::ReadNone, f32t, 131, &[h]);
                    let neg = if high { v.neg_hi } else { v.neg };
                    if neg >> k & 1 != 0 {
                        let z = self.s.m.f32(0x8000_0000);
                        f = self.s.m.bin(c, Bin::Sub, z, f);
                    }
                    xs.push(f);
                } else {
                    xs.push(h);
                }
            }
            let r = if float {
                let mut f = match op {
                    "add_f16" => self.s.m.bin(c, Bin::Add, xs[0], xs[1]),
                    "mul_f16" => self.s.m.bin(c, Bin::Mul, xs[0], xs[1]),
                    "min_f16" => self.max_min(false, xs[0], xs[1]),
                    "max_f16" => self.max_min(true, xs[0], xs[1]),
                    // shortcut: FMad in f32, as v_fma_f16.
                    _ => self.fmad(xs[0], xs[1], xs[2]),
                };
                if v.clamp {
                    f = self.unary(7, f);
                }
                let cvt = self
                    .s
                    .op(c, "legacyF32ToF16", Attr::ReadNone, i32t, 130, &[f]);
                f16_cvts[half_i] = Some(cvt);
                cvt
            } else {
                let k16 = self.s.m.i32(16);
                let sext = |l: &mut Self, x: V| {
                    let t = l.s.m.bin(c, Bin::Shl, x, k16);
                    l.s.m.bin(c, Bin::AShr, t, k16)
                };
                if op.ends_with("_i16") {
                    for x in &mut xs {
                        *x = sext(self, *x);
                    }
                }
                let k15 = self.s.m.i32(15);
                match op {
                    "add_u16" | "add_i16" => self.s.m.bin(c, Bin::Add, xs[0], xs[1]),
                    "sub_u16" | "sub_i16" => self.s.m.bin(c, Bin::Sub, xs[0], xs[1]),
                    "mul_lo_u16" => self.s.m.bin(c, Bin::Mul, xs[0], xs[1]),
                    "mad_u16" | "mad_i16" => {
                        let m = self.s.m.bin(c, Bin::Mul, xs[0], xs[1]);
                        self.s.m.bin(c, Bin::Add, m, xs[2])
                    }
                    "lshlrev_b16" | "lshrrev_b16" | "ashrrev_i16" => {
                        let sh = self.s.m.bin(c, Bin::And, xs[0], k15);
                        let o = match op {
                            "lshlrev_b16" => Bin::Shl,
                            "lshrrev_b16" => Bin::LShr,
                            _ => Bin::AShr,
                        };
                        let x = if op == "ashrrev_i16" {
                            sext(self, xs[1])
                        } else {
                            xs[1]
                        };
                        self.s.m.bin(c, o, x, sh)
                    }
                    _ => {
                        let bin_op = match op {
                            "max_u16" => 39,
                            "min_u16" => 40,
                            "max_i16" => 37,
                            _ => 38,
                        };
                        self.ibin(bin_op, xs[0], xs[1])
                    }
                }
            };
            let m = self.s.m.i32(0xFFFF);
            halves.push(self.s.m.bin(c, Bin::And, r, m));
        }
        let k16 = self.s.m.i32(16);
        let hi = self.s.m.bin(c, Bin::Shl, halves[1], k16);
        let r = self.s.m.bin(c, Bin::Or, halves[0], hi);
        let Some(Operand::Vector { reg, .. }) = v.dst else {
            return Err("a packed result outside a VGPR");
        };
        if float
            && let [Some(lo), Some(hi)] = f16_cvts
        {
            self.s.m.note_f16_emulated(&[lo, hi]);
        }
        self.write(inst, Reg::V(reg), r, guard);
        Ok(())
    }

    fn integer(&mut self, inst: &Inst, name: &'static str) -> Result<V, Why> {
        let c = self.cur;
        let s = |l: &mut Self, k| l.src(inst, k);
        let k = |l: &mut Self, x: u32| l.s.m.i32(x);
        let m31 = |l: &mut Self, x: V| {
            let k31 = l.s.m.i32(31);
            l.s.m.bin(c, Bin::And, x, k31)
        };
        Ok(match name {
            "v_and_b32" | "v_or_b32" | "v_xor_b32" | "v_add_nc_u32" | "v_sub_nc_u32"
            | "v_subrev_nc_u32" | "v_mul_lo_u32" => {
                let (a, b) = (s(self, 0)?, s(self, 1)?);
                let (op, a, b) = match name {
                    "v_and_b32" => (Bin::And, a, b),
                    "v_or_b32" => (Bin::Or, a, b),
                    "v_xor_b32" => (Bin::Xor, a, b),
                    "v_add_nc_u32" => (Bin::Add, a, b),
                    "v_sub_nc_u32" => (Bin::Sub, a, b),
                    "v_subrev_nc_u32" => (Bin::Sub, b, a),
                    _ => (Bin::Mul, a, b),
                };
                self.s.m.bin(c, op, a, b)
            }
            "v_xnor_b32" => {
                let (a, b) = (s(self, 0)?, s(self, 1)?);
                let x = self.s.m.bin(c, Bin::Xor, a, b);
                let ones = k(self, u32::MAX);
                self.s.m.bin(c, Bin::Xor, x, ones)
            }
            "v_not_b32" => {
                let a = s(self, 0)?;
                let ones = k(self, u32::MAX);
                self.s.m.bin(c, Bin::Xor, a, ones)
            }
            "v_lshlrev_b32" | "v_lshrrev_b32" | "v_ashrrev_i32" => {
                let (sh, a) = (s(self, 0)?, s(self, 1)?);
                let sh = m31(self, sh);
                let op = match name {
                    "v_lshlrev_b32" => Bin::Shl,
                    "v_lshrrev_b32" => Bin::LShr,
                    _ => Bin::AShr,
                };
                self.s.m.bin(c, op, a, sh)
            }
            "v_lshl_add_u32" | "v_lshl_or_b32" | "v_add_lshl_u32" | "v_and_or_b32"
            | "v_or3_b32" | "v_xad_u32" | "v_add3_u32" | "v_xor3_b32" => {
                let (a, b, d) = (s(self, 0)?, s(self, 1)?, s(self, 2)?);
                match name {
                    "v_lshl_add_u32" | "v_lshl_or_b32" => {
                        let b = m31(self, b);
                        let t = self.s.m.bin(c, Bin::Shl, a, b);
                        let op = if name == "v_lshl_add_u32" {
                            Bin::Add
                        } else {
                            Bin::Or
                        };
                        self.s.m.bin(c, op, t, d)
                    }
                    "v_add_lshl_u32" => {
                        let t = self.s.m.bin(c, Bin::Add, a, b);
                        let d = m31(self, d);
                        self.s.m.bin(c, Bin::Shl, t, d)
                    }
                    _ => {
                        let (o1, o2) = match name {
                            "v_and_or_b32" => (Bin::And, Bin::Or),
                            "v_or3_b32" => (Bin::Or, Bin::Or),
                            "v_xad_u32" => (Bin::Xor, Bin::Add),
                            "v_add3_u32" => (Bin::Add, Bin::Add),
                            _ => (Bin::Xor, Bin::Xor),
                        };
                        let t = self.s.m.bin(c, o1, a, b);
                        self.s.m.bin(c, o2, t, d)
                    }
                }
            }
            "v_mul_u32_u24" | "v_mul_i32_i24" => {
                let (a, b) = (s(self, 0)?, s(self, 1)?);
                let (a, b) = if name == "v_mul_u32_u24" {
                    // `x & 0x00FF_FFFF` is bit-exact for `(x << 8) >>u 8` and
                    // lets `opt.rs` eliminate the mask whenever `known_bits`
                    // proves the upper 8 bits are already zero (e.g. thread/group IDs).
                    let mask = k(self, 0x00FF_FFFF);
                    (
                        self.s.m.bin(c, Bin::And, a, mask),
                        self.s.m.bin(c, Bin::And, b, mask),
                    )
                } else {
                    let sh = k(self, 8);
                    let a = self.s.m.bin(c, Bin::Shl, a, sh);
                    let a = self.s.m.bin(c, Bin::AShr, a, sh);
                    let b = self.s.m.bin(c, Bin::Shl, b, sh);
                    let b = self.s.m.bin(c, Bin::AShr, b, sh);
                    (a, b)
                };
                self.s.m.bin(c, Bin::Mul, a, b)
            }
            "v_mul_hi_u32_u24" | "v_mul_hi_i32_i24" => {
                // The high dword of the same 48-bit product: the low 24 bits
                // of each operand, zero- or sign-extended, multiplied.
                let (a, b) = (s(self, 0)?, s(self, 1)?);
                let signed = name == "v_mul_hi_i32_i24";
                let (a, b) = if signed {
                    let sh = k(self, 8);
                    let a = self.s.m.bin(c, Bin::Shl, a, sh);
                    let a = self.s.m.bin(c, Bin::AShr, a, sh);
                    let b = self.s.m.bin(c, Bin::Shl, b, sh);
                    let b = self.s.m.bin(c, Bin::AShr, b, sh);
                    (a, b)
                } else {
                    let mask = k(self, 0x00FF_FFFF);
                    (
                        self.s.m.bin(c, Bin::And, a, mask),
                        self.s.m.bin(c, Bin::And, b, mask),
                    )
                };
                self.mul_hi(a, b, signed)
            }
            "v_bfe_u32" | "v_bfe_i32" => {
                let (a, off, w) = (s(self, 0)?, s(self, 1)?, s(self, 2)?);
                self.bfe(a, off, w, name == "v_bfe_i32", true)
            }
            "v_bfi_b32" => {
                let (m, a, b) = (s(self, 0)?, s(self, 1)?, s(self, 2)?);
                let ones = k(self, u32::MAX);
                let nm = self.s.m.bin(c, Bin::Xor, m, ones);
                let x = self.s.m.bin(c, Bin::And, m, a);
                let y = self.s.m.bin(c, Bin::And, nm, b);
                self.s.m.bin(c, Bin::Or, x, y)
            }
            "v_max_i32" | "v_min_i32" | "v_max_u32" | "v_min_u32" => {
                let (a, b) = (s(self, 0)?, s(self, 1)?);
                let op = match name {
                    "v_max_i32" => 37,
                    "v_min_i32" => 38,
                    "v_max_u32" => 39,
                    _ => 40,
                };
                self.ibin(op, a, b)
            }
            "v_mul_hi_u32" | "v_mul_hi_i32" => {
                let (a, b) = (s(self, 0)?, s(self, 1)?);
                self.mul_hi(a, b, name == "v_mul_hi_i32")
            }
            "v_alignbit_b32" | "v_alignbyte_b32" => {
                // The low dword of {a, b} >> shift.
                let (a, b, sh) = (s(self, 0)?, s(self, 1)?, s(self, 2)?);
                if let Some((_, sh_k)) = self.s.m.int_k(sh) {
                    let shift = if name == "v_alignbyte_b32" {
                        ((sh_k as u32) & 3) * 8
                    } else {
                        (sh_k as u32) & 31
                    };
                    if shift == 0 {
                        b
                    } else {
                        let k_sh = k(self, shift);
                        let k_left = k(self, 32 - shift);
                        let lo = self.s.m.bin(c, Bin::LShr, b, k_sh);
                        let hi = self.s.m.bin(c, Bin::Shl, a, k_left);
                        self.s.m.bin(c, Bin::Or, lo, hi)
                    }
                } else {
                    let sh = if name == "v_alignbyte_b32" {
                        let three = k(self, 3);
                        let t = self.s.m.bin(c, Bin::And, sh, three);
                        let k3 = k(self, 3);
                        self.s.m.bin(c, Bin::Shl, t, k3)
                    } else {
                        m31(self, sh)
                    };
                    let k32 = k(self, 32);
                    let lo = self.s.m.bin(c, Bin::LShr, b, sh);
                    let left = self.s.m.bin(c, Bin::Sub, k32, sh);
                    let left = m31(self, left);
                    let hi = self.s.m.bin(c, Bin::Shl, a, left);
                    let zero = k(self, 0);
                    let none = self.s.m.cmp(c, pred::EQ, sh, zero);
                    let hi = self.s.m.select(c, none, zero, hi);
                    self.s.m.bin(c, Bin::Or, lo, hi)
                }
            }
            "v_bfrev_b32" => {
                let a = s(self, 0)?;
                self.s
                    .op(c, "unary.i32", Attr::ReadNone, self.s.t.i32, 30, &[a])
            }
            "v_bcnt_u32_b32" => {
                let (a, b) = (s(self, 0)?, s(self, 1)?);
                let n = self
                    .s
                    .op(c, "unaryBits.i32", Attr::ReadNone, self.s.t.i32, 31, &[a]);
                self.s.m.bin(c, Bin::Add, n, b)
            }
            "v_mad_u32_u24" | "v_mad_i32_i24" => {
                let (a, b, d) = (s(self, 0)?, s(self, 1)?, s(self, 2)?);
                let (a, b) = if name == "v_mad_u32_u24" {
                    let mask = k(self, 0x00FF_FFFF);
                    (
                        self.s.m.bin(c, Bin::And, a, mask),
                        self.s.m.bin(c, Bin::And, b, mask),
                    )
                } else {
                    let sh = k(self, 8);
                    let a = self.s.m.bin(c, Bin::Shl, a, sh);
                    let a = self.s.m.bin(c, Bin::AShr, a, sh);
                    let b = self.s.m.bin(c, Bin::Shl, b, sh);
                    let b = self.s.m.bin(c, Bin::AShr, b, sh);
                    (a, b)
                };
                let m = self.s.m.bin(c, Bin::Mul, a, b);
                self.s.m.bin(c, Bin::Add, m, d)
            }
            "v_sad_u8" | "v_sad_hi_u8" | "v_sad_u16" | "v_sad_u32" | "v_msad_u8" => {
                // src2 plus the sum of the unsigned differences |a - b| of
                // the operands' bytes, halves or whole dwords, wrapping at 32
                // bits. v_sad_hi_u8 adds the sum shifted to the high half;
                // v_msad_u8 leaves out a byte whose mask byte (src1) is 0.
                let (a, b, d) = (s(self, 0)?, s(self, 1)?, s(self, 2)?);
                let (width, parts) = match name {
                    "v_sad_u16" => (16, 2),
                    "v_sad_u32" => (32, 1),
                    _ => (8, 4),
                };
                let zero = k(self, 0);
                let mut sum = zero;
                for i in 0..parts {
                    let (mut x, mut y) = (a, b);
                    if width < 32 {
                        let (sh, mask) = (k(self, width * i), k(self, (1 << width) - 1));
                        x = self.s.m.bin(c, Bin::LShr, x, sh);
                        x = self.s.m.bin(c, Bin::And, x, mask);
                        y = self.s.m.bin(c, Bin::LShr, y, sh);
                        y = self.s.m.bin(c, Bin::And, y, mask);
                    }
                    let above = self.s.m.cmp(c, pred::IUGT, x, y);
                    let hi = self.s.m.select(c, above, x, y);
                    let lo = self.s.m.select(c, above, y, x);
                    let mut diff = self.s.m.bin(c, Bin::Sub, hi, lo);
                    if name == "v_msad_u8" {
                        let masked = self.s.m.cmp(c, pred::NE, y, zero);
                        diff = self.s.m.select(c, masked, diff, zero);
                    }
                    sum = self.s.m.bin(c, Bin::Add, sum, diff);
                }
                if name == "v_sad_hi_u8" {
                    let k16 = k(self, 16);
                    sum = self.s.m.bin(c, Bin::Shl, sum, k16);
                }
                self.s.m.bin(c, Bin::Add, sum, d)
            }
            "v_min3_i32" | "v_max3_i32" | "v_min3_u32" | "v_max3_u32" | "v_med3_i32"
            | "v_med3_u32" => {
                let (a, b, d) = (s(self, 0)?, s(self, 1)?, s(self, 2)?);
                let (min_op, max_op) = if name.ends_with("i32") {
                    (38, 37)
                } else {
                    (40, 39)
                };
                match &name[2..6] {
                    "min3" => {
                        let t = self.ibin(min_op, a, b);
                        self.ibin(min_op, t, d)
                    }
                    "max3" => {
                        let t = self.ibin(max_op, a, b);
                        self.ibin(max_op, t, d)
                    }
                    _ => {
                        let lo = self.ibin(min_op, a, b);
                        let hi = self.ibin(max_op, a, b);
                        let t = self.ibin(min_op, hi, d);
                        self.ibin(max_op, lo, t)
                    }
                }
            }
            "v_perm_b32" => {
                // Byte i of the result is byte S of {src0, src1} (src1 the
                // low dword) for selector byte S below 8; 8-11 repeat the
                // sign of bytes 1 and 3 of src1, then of src0; 12 is 0x00,
                // higher 0xFF.
                let Fields::Valu(v) = &inst.fields else {
                    unreachable!()
                };
                let const_sel = match v.src.get(2) {
                    Some(&Operand::Literal(x)) => Some(x),
                    Some(&Operand::Const(k)) => Some(crate::resource::inline(k).ok_or(name)?),
                    _ => None,
                };
                let (a, b, sel) = match const_sel {
                    Some(x) => (s(self, 0)?, s(self, 1)?, x),
                    None => {
                        let (a, b, sv) = (s(self, 0)?, s(self, 1)?, s(self, 2)?);
                        if let Some((_, x)) = self.s.m.int_k(sv) {
                            (a, b, x as u32)
                        } else {
                            // A computed selector: each byte picked at run time.
                            let mut r = k(self, 0);
                            for i in 0..4u32 {
                                let (sh, ff) = (k(self, 8 * i), k(self, 0xFF));
                                let sel = self.s.m.bin(c, Bin::LShr, sv, sh);
                                let sel = self.s.m.bin(c, Bin::And, sel, ff);
                                // Select a dword and a byte within it.
                                // Later selects handle codes 8 and above.
                                let four = k(self, 4);
                                let zero = k(self, 0);
                                let high = self.s.m.bin(c, Bin::And, sel, four);
                                let high = self.s.m.cmp(c, pred::NE, high, zero);
                                let word = self.s.m.select(c, high, a, b);
                                let three = k(self, 3);
                                let index = self.s.m.bin(c, Bin::And, sel, three);
                                let bits = self.s.m.bin(c, Bin::Shl, index, three);
                                let x = self.s.m.bin(c, Bin::LShr, word, bits);
                                let mut byte = self.s.m.bin(c, Bin::And, x, ff);
                                // 8-11: the sign of bytes 1, 3 of src1, then of src0.
                                for (n, src, bit) in [(8, b, 15), (9, b, 31), (10, a, 15), (11, a, 31)]
                                {
                                    let left = k(self, 31 - bit);
                                    let t = self.s.m.bin(c, Bin::Shl, src, left);
                                    let k31 = k(self, 31);
                                    let t = self.s.m.bin(c, Bin::AShr, t, k31);
                                    let t = self.s.m.bin(c, Bin::And, t, ff);
                                    let kn = k(self, n);
                                    let is = self.s.m.cmp(c, pred::EQ, sel, kn);
                                    byte = self.s.m.select(c, is, t, byte);
                                }
                                let (k12, z) = (k(self, 12), k(self, 0));
                                let is12 = self.s.m.cmp(c, pred::EQ, sel, k12);
                                byte = self.s.m.select(c, is12, z, byte);
                                let above = self.s.m.cmp(c, pred::IUGT, sel, k12);
                                byte = self.s.m.select(c, above, ff, byte);
                                let at = k(self, 8 * i);
                                let byte = self.s.m.bin(c, Bin::Shl, byte, at);
                                r = self.s.m.bin(c, Bin::Or, r, byte);
                            }
                            return Ok(r);
                        }
                    }
                };
                let mut r = k(self, 0);
                for i in 0..4 {
                    let pick = sel >> (8 * i) & 0xFF;
                    let byte = match pick {
                        0..=7 => {
                            let (src, n) = if pick < 4 { (b, pick) } else { (a, pick - 4) };
                            let sh = k(self, 8 * n);
                            let t = self.s.m.bin(c, Bin::LShr, src, sh);
                            let ff = k(self, 0xFF);
                            self.s.m.bin(c, Bin::And, t, ff)
                        }
                        8..=11 => {
                            let src = if pick < 10 { b } else { a };
                            let bit = if pick % 2 == 0 { 15 } else { 31 };
                            let left = k(self, 31 - bit);
                            let t = self.s.m.bin(c, Bin::Shl, src, left);
                            let k31 = k(self, 31);
                            let t = self.s.m.bin(c, Bin::AShr, t, k31);
                            let ff = k(self, 0xFF);
                            self.s.m.bin(c, Bin::And, t, ff)
                        }
                        12 => continue,
                        _ => k(self, 0xFF),
                    };
                    let at = k(self, 8 * i);
                    let byte = self.s.m.bin(c, Bin::Shl, byte, at);
                    r = self.s.m.bin(c, Bin::Or, r, byte);
                }
                r
            }
            "v_bfm_b32" => {
                // ((1 << src0[4:0]) - 1) << src1[4:0]
                let (a, b) = (s(self, 0)?, s(self, 1)?);
                let one = k(self, 1);
                let (a, b) = (m31(self, a), m31(self, b));
                let m = self.s.m.bin(c, Bin::Shl, one, a);
                let m = self.s.m.bin(c, Bin::Sub, m, one);
                self.s.m.bin(c, Bin::Shl, m, b)
            }
            "v_cvt_pk_u8_f32" => {
                // src0 rounded to nearest even and saturated to a byte, into
                // byte src1[1:0] of src2.
                let f = self.fsrc(inst, 0)?;
                let (b, d) = (s(self, 1)?, s(self, 2)?);
                let f = self.unary(26, f);
                let (zero, max) = (self.s.m.f32(0), self.s.m.f32(255.0f32.to_bits()));
                let f = self.binary(35, f, zero);
                let f = self.binary(36, f, max);
                let x = self.s.m.cast(c, Cast::FpToUi, f, self.s.t.i32);
                let (three, k3) = (k(self, 3), k(self, 3));
                let sh = self.s.m.bin(c, Bin::And, b, three);
                let sh = self.s.m.bin(c, Bin::Shl, sh, k3);
                let x = self.s.m.bin(c, Bin::Shl, x, sh);
                let ff = k(self, 0xFF);
                let hole = self.s.m.bin(c, Bin::Shl, ff, sh);
                let ones = k(self, u32::MAX);
                let hole = self.s.m.bin(c, Bin::Xor, hole, ones);
                let d = self.s.m.bin(c, Bin::And, d, hole);
                self.s.m.bin(c, Bin::Or, d, x)
            }
            "v_ffbl_b32" => {
                // -1 for zero, as DXIL's first-bit-low.
                let a = s(self, 0)?;
                self.s
                    .op(c, "unaryBits.i32", Attr::ReadNone, self.s.t.i32, 32, &[a])
            }
            "v_mbcnt_lo_u32_b32" | "v_mbcnt_hi_u32_b32" => {
                // Bits of the mask's low (high) half below this lane, plus src1:
                // with an all-ones mask, the lane index.
                let (a, b) = (s(self, 0)?, s(self, 1)?);
                // Mesh lanes are the console's by construction; pixel and
                // vertex lanes are the host's, as their masks are.
                if self.mask_data == MaskData::Host {
                    // Host lanes: the mask must be one (a ballot) or all lanes.
                    let Fields::Valu(v) = &inst.fields else {
                        unreachable!()
                    };
                    let host = match v.src.first() {
                        Some(&Operand::Const(193)) => true,
                        Some(&Operand::Scalar { code, .. }) => {
                            inst.read(Reg::S(code)).is_some_and(|m| {
                                self.x.st.masks.contains_key(&m) || self.x.st.highs.contains_key(&m)
                            })
                        }
                        _ => false,
                    };
                    if !host {
                        return Err("v_mbcnt of a mask that is no ballot (console lane layout)");
                    }
                    self.s.flags |= flags::WAVE_OPS;
                } else if self.s.mesh.is_none() {
                    self.cross_lane(false)?;
                }
                let lane = self.console_lane();
                let below = if name == "v_mbcnt_lo_u32_b32" {
                    lane
                } else {
                    let (k32, z) = (k(self, 32), k(self, 0));
                    let t = self.s.m.bin(c, Bin::Sub, lane, k32);
                    let low = self.s.m.cmp(c, pred::IULT, lane, k32);
                    self.s.m.select(c, low, z, t)
                };
                // (1 << below) - 1, all ones from 32 on.
                let (one, k32, ones) = (k(self, 1), k(self, 32), k(self, u32::MAX));
                let sh = m31(self, below);
                let m = self.s.m.bin(c, Bin::Shl, one, sh);
                let m = self.s.m.bin(c, Bin::Sub, m, one);
                let full = self.s.m.cmp(c, pred::IUGE, below, k32);
                let m = self.s.m.select(c, full, ones, m);
                let x = self.s.m.bin(c, Bin::And, a, m);
                let n = self
                    .s
                    .op(c, "unaryBits.i32", Attr::ReadNone, self.s.t.i32, 31, &[x]);
                self.s.m.bin(c, Bin::Add, n, b)
            }
            _ => return Err(name),
        })
    }

    fn compare(&mut self, inst: &Inst, rest: &str) -> Result<(), Why> {
        let (op, ty) = rest.rsplit_once('_').ok_or("a compare")?;
        let c = self.cur;
        let r = match ty {
            "f32" | "f16" if op == "class" => {
                // Bit k of src1 tests class k: signalling NaN, quiet NaN,
                // -inf, -normal, -denormal, -0, +0, +denormal, +normal, +inf.
                let f16 = ty == "f16";
                let x = if f16 {
                    let Fields::Valu(v) = &inst.fields else {
                        unreachable!()
                    };
                    let mut h = self.half_src(inst, 0)?;
                    if v.abs & 1 != 0 {
                        let m = self.s.m.i32(0x7FFF);
                        h = self.s.m.bin(c, Bin::And, h, m);
                    }
                    if v.neg & 1 != 0 {
                        let s = self.s.m.i32(0x8000);
                        h = self.s.m.bin(c, Bin::Xor, h, s);
                    }
                    h
                } else {
                    let x = self.fsrc(inst, 0)?;
                    self.as_int(x)
                };
                let mask = self.src(inst, 1)?;
                let k = |l: &mut Self, v: u32| l.s.m.i32(v);
                let (exp_sh, sign_sh, exp_mask, mant_mask, quiet_bit) = if f16 {
                    (10, 15, 0x1F, 0x03FF, 0x0200)
                } else {
                    (23, 31, 0xFF, 0x7F_FFFF, 0x40_0000)
                };
                let (k_exp, k_sign, k_emax, mant, quiet) = (
                    k(self, exp_sh),
                    k(self, sign_sh),
                    k(self, exp_mask),
                    k(self, mant_mask),
                    k(self, quiet_bit),
                );
                let e = self.s.m.bin(c, Bin::LShr, x, k_exp);
                let e = self.s.m.bin(c, Bin::And, e, k_emax);
                let m = self.s.m.bin(c, Bin::And, x, mant);
                let neg = self.s.m.bin(c, Bin::LShr, x, k_sign);
                let zero = k(self, 0);
                let (e0, emax) = (
                    self.s.m.cmp(c, pred::EQ, e, zero),
                    self.s.m.cmp(c, pred::EQ, e, k_emax),
                );
                let m0 = self.s.m.cmp(c, pred::EQ, m, zero);
                let q = self.s.m.bin(c, Bin::And, x, quiet);
                let q = self.s.m.cmp(c, pred::NE, q, zero);
                // Positive classes 6-9; negative ones are 11 minus those.
                let (normal, inf, zero_c, denorm) =
                    (k(self, 8), k(self, 9), k(self, 6), k(self, 7));
                let t = self.s.m.select(c, m0, zero_c, denorm);
                let t = self.s.m.select(c, e0, t, normal);
                let t = self.s.m.select(c, emax, inf, t);
                let eleven = k(self, 11);
                let mirrored = self.s.m.bin(c, Bin::Sub, eleven, t);
                let is_neg = self.s.m.cmp(c, pred::NE, neg, zero);
                let t = self.s.m.select(c, is_neg, mirrored, t);
                let (one, snan) = (k(self, 1), k(self, 0));
                let nan_class = self.s.m.select(c, q, one, snan);
                let yes = self.s.m.bool(true);
                let nan = self.s.m.bin(c, Bin::Xor, m0, yes);
                let nan = self.s.m.bin(c, Bin::And, nan, emax);
                let t = self.s.m.select(c, nan, nan_class, t);
                let bit = self.s.m.bin(c, Bin::LShr, mask, t);
                let bit = self.s.m.bin(c, Bin::And, bit, one);
                self.s.m.cmp(c, pred::NE, bit, zero)
            }
            "f32" | "f16" => {
                let (a, b) = if ty == "f16" {
                    (self.half_fsrc(inst, 0)?, self.half_fsrc(inst, 1)?)
                } else {
                    (self.fsrc(inst, 0)?, self.fsrc(inst, 1)?)
                };
                if op == "lg" {
                    // Ordered and not equal, false for a NaN, as `olt | ogt`.
                    // `fcmp one` means the same, but the AMD D3D12 driver
                    // runs it as unordered (true for a NaN) where NVIDIA
                    // and WARP do not; olt and ogt agree on all three.
                    let lt = self.s.m.cmp(c, pred::OLT, a, b);
                    let gt = self.s.m.cmp(c, pred::OGT, a, b);
                    self.s.m.bin(c, Bin::Or, lt, gt)
                } else {
                    let p = match op {
                        "f" => pred::FALSE,
                        "lt" => pred::OLT,
                        "eq" => pred::OEQ,
                        "le" => pred::OLE,
                        "gt" => pred::OGT,
                        "ge" => pred::OGE,
                        "o" => pred::ORD,
                        "u" => pred::UNO,
                        "nge" => pred::ULT,
                        "nlg" => pred::UEQ,
                        "ngt" => pred::ULE,
                        "nle" => pred::UGT,
                        "neq" => pred::UNE,
                        "nlt" => pred::UGE,
                        "tru" => pred::TRUE,
                        _ => return Err(inst.name()),
                    };
                    self.s.m.cmp(c, p, a, b)
                }
            }
            "u64" | "i64" => {
                let (a, b) = (self.src64(inst, 0)?, self.src64(inst, 1)?);
                let signed = ty == "i64";
                let p = match op {
                    "eq" => pred::EQ,
                    "ne" | "lg" => pred::NE,
                    "lt" if signed => pred::SLT,
                    "le" if signed => pred::SLE,
                    "gt" if signed => pred::SGT,
                    "ge" if signed => pred::SGE,
                    "lt" => pred::IULT,
                    "le" => pred::IULE,
                    "gt" => pred::IUGT,
                    "ge" => pred::IUGE,
                    _ => return Err("a 64-bit compare"),
                };
                self.s.m.cmp(c, p, a, b)
            }
            "u32" | "i32" | "u16" | "i16" => {
                let (a, b) = if ty.ends_with("16") {
                    let (mut a, mut b) = (self.half_src(inst, 0)?, self.half_src(inst, 1)?);
                    if ty == "i16" {
                        let k16 = self.s.m.i32(16);
                        for x in [&mut a, &mut b] {
                            let t = self.s.m.bin(c, Bin::Shl, *x, k16);
                            *x = self.s.m.bin(c, Bin::AShr, t, k16);
                        }
                    }
                    (a, b)
                } else {
                    (self.src(inst, 0)?, self.src(inst, 1)?)
                };
                let signed = ty == "i32" || ty == "i16";
                let p = match op {
                    "eq" => pred::EQ,
                    "ne" | "lg" => pred::NE,
                    "lt" if signed => pred::SLT,
                    "le" if signed => pred::SLE,
                    "gt" if signed => pred::SGT,
                    "ge" if signed => pred::SGE,
                    "lt" => pred::IULT,
                    "le" => pred::IULE,
                    "gt" => pred::IUGT,
                    "ge" => pred::IUGE,
                    "f" | "t" => {
                        self.lane(inst, Some(op == "t"));
                        return Ok(());
                    }
                    _ => return Err("an integer compare"),
                };
                self.s.m.cmp(c, p, a, b)
            }
            _ => return Err(inst.name()),
        };
        self.lane_bits_for(inst, r);
        Ok(())
    }

    fn lane(&mut self, inst: &Inst, value: Option<bool>) {
        let b = self.s.m.bool(value == Some(true));
        self.lane_bits_for(inst, b);
    }

    fn lane_bits_for(&mut self, inst: &Inst, r: V) {
        let Fields::Valu(v) = &inst.fields else {
            return;
        };
        let code = if inst.name().starts_with("v_cmpx") {
            Some(EXEC)
        } else {
            match v.dst {
                Some(Operand::Scalar { code, .. }) => Some(code),
                _ => None,
            }
        };
        if let Some(lo) = code.and_then(|c| inst.write(Reg::S(c))) {
            self.lane_bits.insert(lo, r);
        }
        for &(_, w) in &inst.writes {
            self.vals
                .entry(w)
                .or_insert(Val::Missing("a lane mask read as data"));
        }
    }

    fn interp(&mut self, inst: &Inst, site: Site) -> Result<(), Why> {
        let Some(&interp) = self.interps.get(&site) else {
            // The first half of a pair: its second half interpolates the
            // attribute itself, so nothing needs this half's partial sum.
            // But an f16 second half that writes the high half of the
            // register this one wrote keeps the low half as it was (the
            // console compiler reuses the register; the low half is not
            // read), so the register needs a value: 0.
            let name = inst.name();
            if name == "v_interp_p1_f32" || name == "v_interp_p1ll_f16" {
                let dst = match &inst.fields {
                    Fields::Vintrp { dst, .. } => Some(*dst),
                    Fields::Valu(v) => v.dst,
                    _ => None,
                };
                if let Some(Operand::Vector { reg, .. }) = dst {
                    let zero = self.s.m.i32(0);
                    self.write(inst, Reg::V(reg), zero, None);
                    return Ok(());
                }
            }
            return Err(FIRST_HALF);
        };
        let name = inst.name();
        let (dst, src) = match &inst.fields {
            Fields::Vintrp { dst, src, .. } => (*dst, Some(*src)),
            Fields::Valu(v) => {
                if v.abs != 0 || v.neg != 0 {
                    return Err("interpolation operand modifiers");
                }
                (v.dst.ok_or("an interpolation")?, v.src.get(1).copied())
            }
            _ => unreachable!(),
        };
        let Operand::Vector { reg, .. } = dst else {
            return Err("an interpolation");
        };
        // A float operand of the instruction.
        let float = |l: &mut Self, op: Option<Operand>| -> Result<V, Why> {
            let x = l.operand(inst, &op.ok_or("an interpolation operand")?)?;
            Ok(l.as_float(x))
        };
        // What the result adds to the evaluated channel (a second half's
        // first half, when the halves evaluate on their own).
        let mut add = None;
        let (attribute, eval) = match *interp {
            Interp::Interpolated {
                attribute,
                barycentric,
                ..
            } => {
                let mode = interp_mode(barycentric).ok_or("pull-model interpolation")?;
                let eval = if self.per_vertex(attribute.row) {
                    // The element is read per vertex elsewhere, so it is
                    // constant: weigh its vertices with SV_Barycentrics.
                    let mut ij = [None; 2];
                    for (index, w) in ij.iter_mut().enumerate() {
                        let x = match self.barycentric(barycentric, index as u8) {
                            Val::I32(x) => x,
                            Val::Missing(w) => return Err(w),
                            Val::Bit(_) => unreachable!(),
                        };
                        *w = Some(self.as_float(x));
                    }
                    Eval::Weights {
                        p0: true,
                        i: ij[0],
                        j: ij[1],
                    }
                } else {
                    Eval::Mode(mode)
                };
                (attribute, eval)
            }
            // P0, the provoking vertex: a flat (nointerpolation) input.
            Interp::Vertex {
                attribute,
                vertex: 2,
            } => (attribute, Eval::Mode(1)),
            // P10 and P20: what the first and second halves weigh, P1 - P0
            // and P2 - P0, which is what the hardware holds for an
            // attribute the program also interpolates.
            Interp::Vertex { attribute, vertex } if self.interpolated(attribute.row) => {
                let one = Some(self.s.m.f32(1f32.to_bits()));
                let (i, j) = if vertex == 0 {
                    (one, None)
                } else {
                    (None, one)
                };
                (attribute, Eval::Weights { p0: false, i, j })
            }
            Interp::Vertex { .. } => return Err("a non-provoking vertex value"),
            // A half of an interpolation with computed i or j: P0 + i P10,
            // or the old dst (f16: the third operand) + j P20.
            Interp::Weighted { attribute } if name.starts_with("v_interp_p1") => {
                let i = Some(float(self, src)?);
                (
                    attribute,
                    Eval::Weights {
                        p0: true,
                        i,
                        j: None,
                    },
                )
            }
            Interp::Weighted { attribute } => {
                let old = match &inst.fields {
                    Fields::Valu(v) => v.src.get(2).copied(),
                    _ => Some(dst),
                };
                add = Some(float(self, old)?);
                let j = Some(float(self, src)?);
                (
                    attribute,
                    Eval::Weights {
                        p0: false,
                        i: None,
                        j,
                    },
                )
            }
        };
        let packing = match &self.x.native.io {
            StageIo::Ps { inputs, .. } => inputs
                .iter()
                .find(|i| i.row == attribute.row && i.fp16)
                .map(|i| {
                    let packs = if i.pack2 {
                        input_packs(&self.x.native.io, &self.s.inputs)
                    } else {
                        Vec::new()
                    };
                    (i.pack2, packs)
                }),
            _ => None,
        };
        let f16 = name.ends_with("_f16");
        // The evaluated channel plus `add`, as a float.
        let total = |l: &mut Self, row: u8, ch: u8| -> Result<V, Why> {
            let x = l.eval_channel(row, ch, eval)?;
            let x = l.as_float(x);
            Ok(match add {
                Some(a) => l.s.m.bin(l.cur, Bin::Add, a, x),
                None => x,
            })
        };
        let x = match packing {
            None if f16 || attribute.high => return Err("a 16-bit read of a 32-bit input"),
            None => {
                let x = total(self, attribute.row, attribute.channel)?;
                self.as_int(x)
            }
            Some((pack2, packs)) => {
                // 16-bit values: one in the low half of each dword, or two
                // per dword (`packed_half`); the host's are 32-bit floats.
                let half = |l: &mut Self, h: u8| -> Result<Option<V>, Why> {
                    let src = if pack2 {
                        packed_half(&l.s.inputs, &packs, attribute.row, h)
                    } else {
                        h.is_multiple_of(2).then_some((attribute.row, h / 2))
                    };
                    match src {
                        Some((row, ch)) => total(l, row, ch).map(Some),
                        None => Ok(None),
                    }
                };
                let to_f16 = |l: &mut Self, f: V| {
                    let i32t = l.s.t.i32;
                    l.s.op(l.cur, "legacyF32ToF16", Attr::ReadNone, i32t, 130, &[f])
                };
                let h = 2 * attribute.channel + u8::from(attribute.high);
                let c = self.cur;
                if name == "v_interp_p1ll_f16" {
                    // An f32 result from 16-bit vertex values.
                    let f = half(self, h)?.ok_or("a packed input half no element holds")?;
                    self.as_int(f)
                } else if f16 {
                    let mut f = half(self, h)?.ok_or("a packed input half no element holds")?;
                    if super::interphigh::interp_high_half() == super::interphigh::InterpHigh::Live
                        && let Fields::Valu(v) = &inst.fields
                    {
                        // `VICTORY_INTERP_HIGH_HALF=1`: omod, then clamp, before the one
                        // rounding to 16 bits; op_sel[3] picks the destination half.
                        let (omod, clamp) = (v.omod, v.clamp);
                        if omod != 0 {
                            let factor = [1.0f32, 2.0, 4.0, 0.5][usize::from(omod & 3)];
                            let k = self.s.m.f32(factor.to_bits());
                            f = self.s.m.bin(c, Bin::Mul, f, k);
                        }
                        if clamp {
                            f = self.unary(7, f);
                        }
                        let lo = to_f16(self, f);
                        return self.write_half(inst, lo, None);
                    }
                    let lo = to_f16(self, f);
                    self.low_half(inst, reg, lo)
                } else if matches!(eval, Eval::Mode(1)) {
                    // The whole dword of a flat input: both halves.
                    let h = 2 * attribute.channel;
                    let z = self.s.m.i32(0);
                    let lo = match half(self, h)? {
                        Some(f) => to_f16(self, f),
                        None => z,
                    };
                    let hi = match half(self, h + 1)? {
                        Some(f) => to_f16(self, f),
                        None => z,
                    };
                    let k16 = self.s.m.i32(16);
                    let hi = self.s.m.bin(c, Bin::Shl, hi, k16);
                    self.s.m.bin(c, Bin::Or, lo, hi)
                } else {
                    return Err("32-bit interpolation of a 16-bit input");
                }
            }
        };
        // A pixel interpolates in every lane; guards only hide inactive ones.
        self.write(inst, Reg::V(reg), x, None);
        Ok(())
    }

    /// Whether the program reads attribute row `row` per vertex (an
    /// interpolation with computed barycentrics, or P10 or P20): then its
    /// element is declared constant and read with `attributeAtVertex`.
    fn per_vertex(&self, row: u8) -> bool {
        self.x.io.interps.iter().any(|(_, i)| match *i {
            Interp::Weighted { attribute } => attribute.row == row,
            Interp::Vertex { attribute, vertex } => {
                attribute.row == row && vertex != 2 && self.interpolated(row)
            }
            Interp::Interpolated { .. } => false,
        })
    }

    /// Whether the program interpolates attribute row `row` (so the
    /// hardware holds P1 - P0 and P2 - P0 for it).
    fn interpolated(&self, row: u8) -> bool {
        self.x.io.interps.iter().any(|(_, i)| match *i {
            Interp::Interpolated { attribute, .. } | Interp::Weighted { attribute } => {
                attribute.row == row
            }
            Interp::Vertex { .. } => false,
        })
    }

    /// Channel `ch` of input row `row` evaluated as `eval` says, as raw bits.
    fn eval_channel(&mut self, row: u8, ch: u8, eval: Eval) -> Result<V, Why> {
        let (id, col) = self
            .find_input(row, ch)
            .ok_or("an input the signature lacks")?;
        let mode = match eval {
            Eval::Mode(mode) => mode,
            Eval::Weights { .. } => 1,
        };
        let e = &mut self.s.inputs[id];
        if e.interp != mode && e.usage != 0 {
            return Err("one input interpolated two ways");
        }
        e.interp = mode;
        let Eval::Weights { p0, i, j } = eval else {
            return match self.load_any_input(id, col) {
                Val::I32(x) => Ok(x),
                _ => Err("an input"),
            };
        };
        let v0 = self.vertex_input(id, col, 0);
        let c = self.cur;
        let mut acc = p0.then_some(v0);
        for (k, w) in [(1, i), (2, j)] {
            let Some(w) = w else { continue };
            let vk = self.vertex_input(id, col, k);
            let d = self.s.m.bin(c, Bin::Sub, vk, v0);
            acc = Some(match acc {
                Some(a) => self.fmad(w, d, a),
                None => self.s.m.bin(c, Bin::Mul, w, d),
            });
        }
        let acc = acc.ok_or("an interpolation")?;
        Ok(self.as_int(acc))
    }

    /// Vertex `k` (0 the provoking vertex, as `barycentric` orders them)
    /// of a constant input element's channel, as a float.
    fn vertex_input(&mut self, id: usize, col: u8, k: u8) -> V {
        let e = &mut self.s.inputs[id];
        e.usage |= 1 << col;
        let int = e.comp != 9;
        let (ty, suffix) = if int {
            (self.s.t.i32, ".i32")
        } else {
            (self.s.t.f32, ".f32")
        };
        self.s.flags |= flags::BARYCENTRICS;
        let entry = self.s.entry;
        let args = [
            self.s.m.i32(id as u32),
            self.s.m.i32(0),
            self.s.m.i8(col),
            self.s.m.i8(k),
        ];
        let v = self.s.op(
            entry,
            &format!("attributeAtVertex{suffix}"),
            Attr::ReadNone,
            ty,
            137,
            &args,
        );
        if int {
            self.s.m.cast(entry, Cast::Bitcast, v, self.s.t.f32)
        } else {
            v
        }
    }

    /// `x` (an f16 in the low bits) as the low half of VGPR `reg`: 16-bit
    /// results keep the register's high half (GFX10).
    fn low_half(&mut self, inst: &Inst, reg: u16, x: V) -> V {
        let c = self.cur;
        let old = match inst.read(Reg::V(reg)).map(|o| self.i32_of(o)) {
            Some(Ok(o)) => o,
            _ => self.s.m.i32(0),
        };
        let (high, low) = (self.s.m.i32(0xFFFF_0000), self.s.m.i32(0xFFFF));
        let old = self.s.m.bin(c, Bin::And, old, high);
        let x = self.s.m.bin(c, Bin::And, x, low);
        self.s.m.bin(c, Bin::Or, old, x)
    }

    fn image(&mut self, inst: &Inst, b: usize, i: usize) -> Result<(), Why> {
        let Fields::Image {
            data,
            addr,
            dmask,
            dim,
            unorm,
            a16,
            d16,
            tfe,
            lwe,
            ..
        } = &inst.fields
        else {
            unreachable!()
        };
        if *tfe || *lwe {
            return Err("an image access with tfe or lwe");
        }
        let name = inst.name();
        // A load or sample with no channel enabled returns the first.
        let dmask = if *dmask == 0 { &1 } else { dmask };
        let site = (b, i);
        let guard = self.effect_guard(b, i)?;
        let c = self.cur;
        let (kind, coords) = match dim {
            0 => (1, 1),
            1 => (2, 2),
            2 => (4, 3),
            // Sampled (face coordinates and face, see `cube_direction`) or
            // sized only.
            3 if name.starts_with("image_sample")
                || name.starts_with("image_gather")
                || name == "image_get_resinfo" =>
            {
                (5, 3)
            }
            4 => (6, 2),
            5 => (7, 3),
            _ => return Err("an image dimension (cube loads or MSAA)"),
        };
        // Address VGPRs in order.
        let mut regs = Vec::new();
        for a in addr {
            if let Operand::Vector { reg, dwords } = *a {
                regs.extend((0..dwords).map(|k| reg + u16::from(k)));
            }
        }
        // Full 32-bit address VGPR at `reg_idx` (offset, bias, z-compare).
        let addr_u32 = |l: &mut Self, reg_idx: usize| -> Result<V, Why> {
            let r = *regs.get(reg_idx).ok_or("an image address")?;
            let v = inst.read(Reg::V(r)).ok_or("an image address")?;
            l.i32_of(v)
        };
        // With a16, two 16-bit components per VGPR starting at `base_reg`, low half first.
        let addr_packed = |l: &mut Self, base_reg: usize, k: usize| -> Result<V, Why> {
            let x = addr_u32(l, base_reg + if *a16 { k / 2 } else { k })?;
            if !*a16 {
                return Ok(x);
            }
            let c = l.cur;
            let (sh, mask) = (l.s.m.i32(16 * (k as u32 % 2)), l.s.m.i32(0xFFFF));
            let x = l.s.m.bin(c, Bin::LShr, x, sh);
            Ok(l.s.m.bin(c, Bin::And, x, mask))
        };
        let addr_val = |l: &mut Self, k: usize| -> Result<V, Why> { addr_packed(l, 0, k) };
        let src = self
            .descriptors
            .get(&(site, false))
            .copied()
            .ok_or("an untracked image")?;
        let store = name.starts_with("image_store");
        let uav = store
            || self
                .used_kind(src)
                .is_some_and(|u| u.kind == ResourceType::Uav);
        // A UAV inside an ordered section is a rasterizer ordered view.
        let ordered = uav && self.ordered.contains(&site);
        if ordered {
            self.s.flags |= flags::ROVS;
        }
        let rov = if ordered { 0x2000 } else { 0 };
        let props = (kind | if uav { 0x1000 } else { 0 } | rov, 0x409);
        if let Some(op) = name.strip_prefix("image_atomic_") {
            // GLC returns the old value. DXIL implements subtraction by adding
            // the two's complement of the operand at the same width.
            let code = match op {
                "add" | "sub" => 0,
                "and" => 1,
                "or" => 2,
                "xor" => 3,
                "smin" => 4,
                "smax" => 5,
                "umin" => 6,
                "umax" => 7,
                "swap" => 8,
                "cmpswap" => u32::MAX,
                _ => return Err(name),
            };
            let Fields::Image { cache, .. } = &inst.fields else {
                unreachable!()
            };
            // 16-bit coordinates (a16) are read as `addr_val` reads them.
            if *d16 {
                return Err("a 16-bit image atomic");
            }
            // Compare-exchange consumes a replacement followed by a comparand.
            let compare = code == u32::MAX;
            let wide = match (compare, *dmask) {
                (false, 1) | (true, 3) => false,
                (false, 3) | (true, 15) => true,
                _ => return Err("an image atomic data mask"),
            };
            let iu = self.s.m.undef(self.s.t.i32);
            let mut cs = vec![iu; 3];
            for (k, slot) in cs.iter_mut().enumerate().take(coords) {
                *slot = addr_val(self, k)?;
            }
            let Operand::Vector { reg, .. } = *data else {
                return Err("image atomic data");
            };
            let width = if wide { 2 } else { 1 };
            let vals = self.vgprs(inst, data, if compare { 2 * width } else { width })?;
            let (ty, component) = if wide {
                self.s.flags |= flags::INT64 | flags::ATOMIC_TYPED64 | flags::ATOMIC_HEAP64;
                (self.s.m.int(64), 0x107) // one uint64_t in an R32G32_UINT view
            } else {
                (self.s.t.i32, 0x105)
            };
            let original = if wide {
                self.join64(vals[0], vals[1])
            } else {
                vals[0]
            };
            let value = if op == "sub" {
                let zero = self.s.m.int_const(ty, 0);
                self.s.m.bin(c, Bin::Sub, zero, original)
            } else {
                original
            };
            let h = self.handle(site, src, false, (kind | 0x1000 | rov, component))?;
            let mut args = vec![h];
            let (intrinsic, opcode) = if compare {
                let comparand = if wide {
                    self.join64(vals[2], vals[3])
                } else {
                    vals[1]
                };
                args.extend(cs);
                args.extend([comparand, value]);
                let intrinsic = if wide {
                    "atomicCompareExchange.i64"
                } else {
                    "atomicCompareExchange.i32"
                };
                (intrinsic, 79)
            } else {
                args.push(self.s.m.i32(code));
                args.extend(cs);
                args.push(value);
                (
                    if wide {
                        "atomicBinOp.i64"
                    } else {
                        "atomicBinOp.i32"
                    },
                    78,
                )
            };
            let at = self.begin_guarded(guard);
            let r = self
                .s
                .op(self.cur, intrinsic, Attr::NoUnwind, ty, opcode, &args);
            if cache.glc {
                let old = self.end_guarded(at, &[(r, original)])[0];
                if wide {
                    let (lo, hi) = self.split64(old);
                    self.write(inst, Reg::V(reg), lo, None);
                    self.write(inst, Reg::V(reg + 1), hi, None);
                } else {
                    self.write(inst, Reg::V(reg), old, None);
                }
            } else {
                self.end_guarded(at, &[]);
            }
            return Ok(());
        }
        if store {
            if name != "image_store" {
                return Err("an image store to a mip level");
            }
            // shortcut: stores are taken to write all four channels of a
            // float format (the console converts by the view's format).
            // One channel goes into a view the program also counts in.
            let counter = *dmask == 1 && self.is_counter(src);
            if *dmask != 0xF && !counter {
                return Err("an image store of some channels");
            }
            let iu = self.s.m.undef(self.s.t.i32);
            let mut cs = vec![iu; 3];
            for (k, slot) in cs.iter_mut().enumerate().take(coords) {
                *slot = addr_val(self, k)?;
            }
            let Operand::Vector { reg, .. } = *data else {
                return Err("image store data");
            };
            if counter {
                let v = inst.read(Reg::V(reg)).ok_or("image store data")?;
                let x = self.i32_of(v)?;
                // A 16-bit integer, extended by the view's sign: the same
                // number either way only if it is known to be small.
                if *d16 && !self.s.m.int_k(x).is_some_and(|(_, k)| k < 0x8000) {
                    return Err("a 16-bit image store of one channel");
                }
                let h = self.handle(site, src, false, (kind | 0x1000 | rov, 0x105))?;
                let at = self.begin_guarded(guard);
                // All four channels are written (the validator wants them
                // all): the view has the first alone.
                let mut args = vec![h];
                args.extend(cs);
                args.extend([x; 4]);
                args.push(self.s.m.i8(0xF));
                let void = self.s.t.void;
                self.s.op(
                    self.cur,
                    "textureStore.i32",
                    Attr::NoUnwind,
                    void,
                    67,
                    &args,
                );
                self.end_guarded(at, &[]);
                return Ok(());
            }
            let int_view = if *d16 {
                self.integer_view(src)?
            } else {
                None
            };
            let mut vals = Vec::new();
            for k in 0..4u8 {
                // d16: two 16-bit channels per VGPR, low half first.
                let r = if *d16 { k / 2 } else { k };
                let v = inst.read(Reg::V(reg + u16::from(r))).ok_or("image store data")?;
                vals.push(if *d16 {
                    let mut x = self.i32_of(v)?;
                    if k % 2 == 1 {
                        let k16 = self.s.m.i32(16);
                        x = self.s.m.bin(self.cur, Bin::LShr, x, k16);
                    }
                    let f32t = self.s.t.f32;
                    let f16_val = self.s
                        .op(self.cur, "legacyF16ToF32", Attr::ReadNone, f32t, 131, &[x]);
                    if let Some((is_int, is_signed)) = int_view {
                        let mask = self.s.m.i32(0xFFFF);
                        let k16 = self.s.m.i32(16);
                        let u16_val = self.s.m.bin(self.cur, Bin::And, x, mask);
                        let shl = self.s.m.bin(self.cur, Bin::Shl, x, k16);
                        let s16_val = self.s.m.bin(self.cur, Bin::AShr, shl, k16);
                        let i16_val = self.s.m.select(self.cur, is_signed, s16_val, u16_val);
                        let int_as_f = self.as_float(i16_val);
                        self.s.m.select(self.cur, is_int, int_as_f, f16_val)
                    } else {
                        f16_val
                    }
                } else {
                    self.float_of(v)?
                });
            }
            // Note: `VICTORY_NAN_SCRUB=1` scrubbing for float channels runs in
            // `Module::scrub_float_texture_stores` right after `fill_phis()` so
            // join-block and loop `Op::Phi` nodes expose all incoming arms and
            // integer / `R9G9B9E5` UAV writes are never zeroed.
            let h = self.handle(site, src, false, props)?;
            let at = self.begin_guarded(guard);
            let mut args = vec![h];
            args.extend(cs);
            args.extend(vals);
            args.push(self.s.m.i8(0xF));
            let void = self.s.t.void;
            self.s.op(
                self.cur,
                "textureStore.f32",
                Attr::NoUnwind,
                void,
                67,
                &args,
            );
            self.end_guarded(at, &[]);
            return Ok(());
        }
        let is_g16 = name.ends_with("_g16");
        let has_cl = name.contains("_cl");
        let (op, sample) = match name {
            "image_sample" | "image_sample_o" | "image_sample_cl" => (60, true),
            "image_sample_lz" | "image_sample_l" | "image_sample_lz_o" => (62, true),
            "image_sample_b" | "image_sample_b_cl" => (61, true),
            "image_sample_c_lz" => (65, true),
            "image_sample_d"
            | "image_sample_d_cl"
            | "image_sample_d_g16"
            | "image_sample_d_cl_g16" => (63, true),
            "image_get_lod" if self.s.pixel => (81, true),
            // Implicit derivatives: pixel shaders only.
            "image_sample_c" if self.s.pixel => (64, true),
            "image_sample_c_cl" if self.s.pixel => (64, true),
            "image_gather4" | "image_gather4_lz" | "image_gather4_lz_o" | "image_gather4_l" | "image_gather4_l_o" => (73, true),
            "image_load" | "image_load_mip" => (66, false),
            "image_get_resinfo" => (72, false),
            _ => return Err(name),
        };
        if op == 72 {
            // Width, height, depth or layers, levels (per dmask) of the level
            // in the first address: DXIL's dimensions; a channel DXIL leaves
            // out reads 1 (UAVs: one level).
            let h = self.handle(site, src, false, props)?;
            let mip = if uav {
                self.s.m.undef(self.s.t.i32)
            } else {
                addr_val(self, 0)?
            };
            let i32t = self.s.t.i32;
            let dims = self.s.m.named_struct("dx.types.Dimensions", vec![i32t; 4]);
            let d = self
                .s
                .op(c, "getDimensions", Attr::ReadOnly, dims, 72, &[h, mip]);
            let one = self.s.m.i32(1);
            let present = match kind {
                1 => [true, false, false, true],
                2 | 5 | 6 => [true, true, false, true],
                _ => [true, true, true, true],
            };
            let Operand::Vector { reg, .. } = *data else {
                return Err("an image result");
            };
            for (k, ch) in (0..4u32).filter(|ch| dmask >> ch & 1 != 0).enumerate() {
                let x = if ch == 3 && uav || !present[ch as usize] {
                    one
                } else {
                    self.s.m.extract(c, d, ch)
                };
                self.write(inst, Reg::V(reg + k as u16), x, guard);
            }
            return Ok(());
        }
        if uav && op != 66 {
            return Err("sampling a UAV");
        }
        let h = self.handle(site, src, false, props)?;
        if !uav {
            self.pending_marks.push(h);
        }
        let fu = self.s.m.undef(self.s.t.f32);
        let iu = self.s.m.undef(self.s.t.i32);
        // A gather at a named level, done as four texel reads (below).
        let mut gathered: Option<[V; 4]> = None;
        let r = if sample {
            let ss = self
                .descriptors
                .get(&(site, true))
                .copied()
                .ok_or("an untracked sampler")?;
            // Comparison: the reference value is the first address after
            // the bias, and the sampler is a comparison sampler.
            let cmp = matches!(op, 64 | 65);
            if cmp && (*a16 || dmask.count_ones() != 1) {
                return Err("a comparison sample of 16-bit coordinates or several channels");
            }
            let mut sampler_choice: Option<(V, Vec<u32>)> = None;
            let sh = match ss {
                Source::Phi { block, args } => {
                    match self.sampler_phi_choice(*block, args, cmp, 8) {
                        Ok((None, regs)) => self.s.sampler_handle(self.cur, regs[0]),
                        Ok((Some(idx), regs)) => {
                            let first = self.s.sampler_handle(self.cur, regs[0]);
                            sampler_choice = Some((idx, regs));
                            first
                        }
                        Err(_) => {
                            self.handle(site, ss, true, (14 | if cmp { 0x8000 } else { 0 }, 0))?
                        }
                    }
                }
                _ => self.handle(site, ss, true, (14 | if cmp { 0x8000 } else { 0 }, 0))?,
            };
            // Texel offsets (`_o`) come first: x in bits 0-5, y in 8-13,
            // signed (programmable offsets: gathers only).
            let offset_word = name.ends_with("_o");
            let first = usize::from(offset_word)
                + usize::from(name.starts_with("image_sample_b"))
                + usize::from(cmp);
            // Coordinates the size divides (not the array slice); explicit
            // gradients (x then y) come before the coordinates.
            let spatial = coords - usize::from(kind == 6 || kind == 7);
            // A cube's gradients are the two of its face coordinates.
            let grads = if kind == 5 { 2 } else { spatial };
            // GFX10.3 (`hasG16=true`) packs gradients in 16-bit only for `_g16`
            // opcodes; plain `image_sample_d` / `image_sample_d_cl` with `a16=1`
            // uses 32-bit `f32` gradients and 16-bit `f16` coords/clamp.
            let deriv_regs = if op == 63 {
                if is_g16 {
                    grads.div_ceil(2)
                } else {
                    grads
                }
            } else {
                0
            };
            let grad_val = |l: &mut Self, base: usize, k: usize| -> Result<V, Why> {
                if is_g16 {
                    let r = addr_u32(l, base + k / 2)?;
                    let h = if k % 2 == 1 {
                        let k16 = l.s.m.i32(16);
                        l.s.m.bin(l.cur, Bin::LShr, r, k16)
                    } else {
                        r
                    };
                    let f = l.s.t.f32;
                    Ok(l.s.op(l.cur, "legacyF16ToF32", Attr::ReadNone, f, 131, &[h]))
                } else {
                    let r = addr_u32(l, base + k)?;
                    Ok(l.as_float(r))
                }
            };
            let coord_base = first + 2 * deriv_regs;
            let mut cs = vec![fu; 4];
            // With a16, sampling coordinates, gradients, LOD and clamp are f16.
            let to_float = |l: &mut Self, x: V| {
                if *a16 {
                    let f = l.s.t.f32;
                    l.s.op(l.cur, "legacyF16ToF32", Attr::ReadNone, f, 131, &[x])
                } else {
                    l.as_float(x)
                }
            };
            if kind == 5 && (*unorm || op == 81) {
                return Err("a cube sample with texel coordinates or a level query");
            }
            for (k, slot) in cs.iter_mut().enumerate().take(coords) {
                let x = addr_packed(self, coord_base, k)?;
                *slot = to_float(self, x);
            }
            if kind == 5 {
                let dir = self.cube_direction(cs[0], cs[1], cs[2]);
                cs[..3].copy_from_slice(&dir);
            }
            if *unorm {
                // Texel coordinates: divided by the size of level 0.
                let i32t = self.s.t.i32;
                let dims = self.s.m.named_struct("dx.types.Dimensions", vec![i32t; 4]);
                let z = self.s.m.i32(0);
                let d = self
                    .s
                    .op(c, "getDimensions", Attr::ReadOnly, dims, 72, &[h, z]);
                for (k, slot) in cs.iter_mut().enumerate().take(spatial) {
                    let n = self.s.m.extract(c, d, k as u32);
                    let n = self.s.m.cast(c, Cast::UiToFp, n, self.s.t.f32);
                    *slot = self.s.m.bin(c, Bin::SDiv, *slot, n);
                }
            }
            if op == 81 {
                // The clamped then the unclamped level of detail. An array's
                // slice is not part of the coordinates here: the host's
                // `calculateLOD` wants it undef (a 2D array's third
                // coordinate, a 1D array's second and third).
                let (x0, x1, x2) = match kind {
                    6 => (cs[0], fu, fu),
                    7 => (cs[0], cs[1], fu),
                    _ => (cs[0], cs[1], cs[2]),
                };
                let Operand::Vector { reg, .. } = *data else {
                    return Err("an image result");
                };
                let f32t = self.s.t.f32;
                for (k, ch) in (0..2u32).filter(|ch| dmask >> ch & 1 != 0).enumerate() {
                    let clamped = self.s.m.bool(ch == 0);
                    let lod = self.s.op(
                        c,
                        "calculateLOD.f32",
                        Attr::ReadOnly,
                        f32t,
                        81,
                        &[h, sh, x0, x1, x2, clamped],
                    );
                    let x = self.as_int(lod);
                    self.write(inst, Reg::V(reg + k as u16), x, guard);
                }
                return Ok(());
            }
            let offsets = if kind == 5 {
                0
            } else {
                (coords - usize::from(kind == 6 || kind == 7)).min(3)
            };
            let zero = self.s.m.i32(0);
            let mut os = vec![iu; 3];
            for o in os.iter_mut().take(offsets) {
                *o = zero;
            }
            if offset_word && offsets > 0 {
                let w = addr_val(self, 0)?;
                for (k, at) in [(0, 26), (1, 18)].into_iter().take(offsets.min(2)) {
                    // Bits at..at+5 sign-extended: shift up, then down.
                    let left = self.s.m.i32(at);
                    let t = self.s.m.bin(c, Bin::Shl, w, left);
                    let k26 = self.s.m.i32(26);
                    os[k] = self.s.m.bin(c, Bin::AShr, t, k26);
                }
            }
            let mut args = vec![h, sh];
            args.extend(&cs);
            let clamp = if has_cl {
                let x = addr_packed(self, coord_base, coords)?;
                to_float(self, x)
            } else {
                fu
            };
            let call_sample = |l: &mut Self,
                                   intrinsic: &str,
                                   opcode: u32,
                                   args: &[V],
                                   gathered: &mut Option<[V; 4]>|
             -> V {
                let Some((idx, ref regs)) = sampler_choice else {
                    return l
                        .s
                        .op(c, intrinsic, Attr::ReadOnly, l.s.t.res_ret, opcode, args);
                };
                let merge = l.s.m.new_block();
                let mut cur_test = c;
                let mut per_ch: [Vec<(V, usize)>; 4] = Default::default();
                let mut last_r = args[0];
                for (i, &reg) in regs.iter().enumerate() {
                    let arm = if i + 1 == regs.len() {
                        cur_test
                    } else {
                        let arm = l.s.m.new_block();
                        let next = l.s.m.new_block();
                        let k = l.s.m.i32(i as u32);
                        let cond = l.s.m.cmp(cur_test, pred::EQ, idx, k);
                        l.s.m.terminate(cur_test, Term::CondBr(cond, arm, next));
                        cur_test = next;
                        arm
                    };
                    let mut arm_args = args.to_vec();
                    arm_args[1] = l.s.sampler_handle(arm, reg);
                    let r_i = l.s.op(
                        arm,
                        intrinsic,
                        Attr::ReadOnly,
                        l.s.t.res_ret,
                        opcode,
                        &arm_args,
                    );
                    for (ch, slot) in per_ch.iter_mut().enumerate() {
                        let v = l.s.m.extract(arm, r_i, ch as u32);
                        slot.push((v, arm));
                    }
                    l.s.m.terminate(arm, Term::Br(merge));
                    last_r = r_i;
                }
                let mut phis = [fu; 4];
                for (ch, incoming) in per_ch.into_iter().enumerate() {
                    let phi = l.s.m.phi(merge, l.s.t.f32);
                    l.s.m.set_phi(phi, incoming);
                    phis[ch] = phi;
                }
                *gathered = Some(phis);
                l.cur = merge;
                last_r
            };
            match op {
                // Outside a pixel shader there are no screen derivatives:
                // the validator refuses `sample` there ("features
                // incompatible with the shader stage": 730 compute programs,
                // among them the G-buffer resolves and the sky), and what a
                // driver does with it is its own affair.
                // shortcut: such a sample reads level 0 (a bias: that
                // level). The console takes derivatives from neighbouring
                // lanes there; compute them from the lanes if a resolve
                // shows the wrong mip.
                60 if !self.s.pixel => {
                    args.extend(&os);
                    args.push(self.s.m.f32(0));
                    call_sample(self, "sampleLevel.f32", 62, &args, &mut gathered)
                }
                60 => {
                    if offset_word {
                        // DXIL wants immediate offsets in -8..=7 here; the
                        // console's are 6-bit and may be computed. A
                        // constant word in range becomes immediates
                        // (upstream PR #634); anything else keeps the
                        // offsets computed above (upstream refuses those).
                        let w = addr_val(self, 0)?;
                        if let Some(w) = self.s.m.int_value(w) {
                            let w = w as u32;
                            let field = |k: usize| {
                                let x = (w >> (8 * k) & 0x3F) as i32;
                                if x >= 32 { x - 64 } else { x }
                            };
                            let n = offsets.min(2);
                            if (0..n).all(|k| (-8..=7).contains(&field(k))) {
                                for (k, o) in os.iter_mut().enumerate().take(n) {
                                    *o = self.s.m.i32(field(k) as u32);
                                }
                            }
                        }
                    }
                    args.extend(&os);
                    args.push(clamp);
                    call_sample(self, "sample.f32", 60, &args, &mut gathered)
                }
                61 => {
                    // With a16 the bias is an f16 in the low half of its
                    // word (the word is whole, the value is not).
                    let bias = addr_u32(self, usize::from(offset_word))?;
                    let bias = if *a16 {
                        let low = self.s.m.i32(0xFFFF);
                        let bias = self.s.m.bin(c, Bin::And, bias, low);
                        to_float(self, bias)
                    } else {
                        self.as_float(bias)
                    };
                    args.extend(&os);
                    if self.s.pixel {
                        args.extend([bias, clamp]);
                        call_sample(self, "sampleBias.f32", 61, &args, &mut gathered)
                    } else {
                        // As above: the bias is the level.
                        args.push(bias);
                        call_sample(self, "sampleLevel.f32", 62, &args, &mut gathered)
                    }
                }
                63 if kind == 5 => {
                    // A cube with explicit gradients: the host wants them
                    // as changes of the direction, the console gives the
                    // changes of the face coordinates (the face is one
                    // unit wide). The level they select is taken from the
                    // longer of the two, in texels, and sampled directly.
                    // shortcut: no anisotropic filtering for these samples
                    // (the longer axis alone decides the level).
                    let mut len = [fu; 2];
                    for (axis, slot) in len.iter_mut().enumerate() {
                        let mut sum = self.s.m.f32(0);
                        for k in 0..2 {
                            let x = grad_val(self, first + axis * deriv_regs, k)?;
                            let sq = self.s.m.bin(c, Bin::Mul, x, x);
                            sum = self.s.m.bin(c, Bin::Add, sum, sq);
                        }
                        *slot = self.unary(24, sum); // square root
                    }
                    let longer = self.binary(35, len[0], len[1]); // maximum
                    let i32t = self.s.t.i32;
                    let dims = self.s.m.named_struct("dx.types.Dimensions", vec![i32t; 4]);
                    let z = self.s.m.i32(0);
                    let d = self
                        .s
                        .op(c, "getDimensions", Attr::ReadOnly, dims, 72, &[h, z]);
                    let width = self.s.m.extract(c, d, 0);
                    let width = self.s.m.cast(c, Cast::UiToFp, width, self.s.t.f32);
                    let texels = self.s.m.bin(c, Bin::Mul, longer, width);
                    // DXIL's logarithm is the one to base 2 (it was taken for
                    // the natural one: every level came out 1.44 times too
                    // high; DexNom/VIctory 921d8d3b). A length of 0 gives
                    // minus infinity, which the sampler clamps to level 0.
                    // SampleLevel takes no clamp: the instruction's least
                    // level is applied here.
                    let lod = self.unary(23, texels);
                    let lod = if has_cl { self.binary(35, lod, clamp) } else { lod };
                    args.extend(&os);
                    args.push(lod);
                    call_sample(self, "sampleLevel.f32", 62, &args, &mut gathered)
                }
                63 => {
                    let mut g = vec![fu; 6];
                    for k in 0..spatial {
                        g[k] = grad_val(self, first, k)?;
                        g[3 + k] = grad_val(self, first + deriv_regs, k)?;
                    }
                    args.extend(&os);
                    args.extend(g);
                    args.push(clamp);
                    call_sample(self, "sampleGrad.f32", 63, &args, &mut gathered)
                }
                64 | 65 => {
                    let reference = addr_u32(self, first - 1)?;
                    let reference = self.as_float(reference);
                    args.extend(&os);
                    args.push(reference);
                    let name = if op == 64 {
                        args.push(clamp);
                        "sampleCmp.f32"
                    } else {
                        "sampleCmpLevelZero.f32"
                    };
                    call_sample(self, name, op, &args, &mut gathered)
                }
                62 if kind == 4
                    && name == "image_sample_lz"
                    && filter_3d_on()
                    && sampler_choice.is_none()
                    && matches!(ss, Source::Constant(words) if linear_clamp_sampler(words)) =>
                {
                    // Trilinear by hand at level 0 ([`filter_3d_on`]): the
                    // texel centres around the point, their indices clamped
                    // to the texture (the sampler clamps), weighted by the
                    // point's place between them.
                    let (i32t, f32t) = (self.s.t.i32, self.s.t.f32);
                    let level = self.s.m.i32(0);
                    let dims = self.s.m.named_struct("dx.types.Dimensions", vec![i32t; 4]);
                    let d = self
                        .s
                        .op(c, "getDimensions", Attr::ReadOnly, dims, 72, &[h, level]);
                    let half = self.s.m.f32(0.5f32.to_bits());
                    let one = self.s.m.f32(1.0f32.to_bits());
                    let zero = self.s.m.f32(0);
                    let (mut lo, mut hi, mut part) = ([iu; 3], [iu; 3], [fu; 3]);
                    for k in 0..3 {
                        let n = self.s.m.extract(c, d, k as u32);
                        let n = self.s.m.cast(c, Cast::UiToFp, n, f32t);
                        let last = self.s.m.bin(c, Bin::Sub, n, one);
                        let t = self.s.m.bin(c, Bin::Mul, cs[k], n);
                        let t = self.s.m.bin(c, Bin::Sub, t, half);
                        let first = self.unary(27, t); // round down
                        part[k] = self.s.m.bin(c, Bin::Sub, t, first);
                        let next = self.s.m.bin(c, Bin::Add, first, one);
                        for (slot, x) in [(&mut lo[k], first), (&mut hi[k], next)] {
                            let x = self.binary(35, x, zero); // maximum
                            let x = self.binary(36, x, last); // minimum
                            *slot = self.s.m.cast(c, Cast::FpToSi, x, i32t);
                        }
                    }
                    // The eight texels, x fastest.
                    let mut texels = Vec::with_capacity(8);
                    for n in 0..8 {
                        let pick = |k: usize| if n >> k & 1 == 0 { lo[k] } else { hi[k] };
                        let r = self.s.op(
                            c,
                            "textureLoad.f32",
                            Attr::ReadOnly,
                            self.s.t.res_ret,
                            66,
                            &[h, level, pick(0), pick(1), pick(2), iu, iu, iu],
                        );
                        texels.push(r);
                    }
                    let lerp = |l: &mut Self, a: V, b: V, t: V| {
                        let d = l.s.m.bin(c, Bin::Sub, b, a);
                        let d = l.s.m.bin(c, Bin::Mul, d, t);
                        l.s.m.bin(c, Bin::Add, a, d)
                    };
                    let mut g = [fu; 4];
                    for (ch, slot) in g.iter_mut().enumerate() {
                        let mut v: Vec<V> = texels
                            .iter()
                            .map(|&r| self.s.m.extract(c, r, ch as u32))
                            .collect();
                        // Along x, then y, then z.
                        for (k, &t) in part.iter().enumerate() {
                            let step = 1 << k;
                            for i in (0..8).step_by(2 * step) {
                                v[i] = lerp(self, v[i], v[i + step], t);
                            }
                        }
                        *slot = v[0];
                    }
                    gathered = Some(g);
                    texels[0]
                }
                62 => {
                    let lod = if name == "image_sample_l" {
                        let x = addr_packed(self, coord_base, coords)?;
                        to_float(self, x)
                    } else {
                        self.s.m.f32(0)
                    };
                    args.extend(&os);
                    args.push(lod);
                    call_sample(self, "sampleLevel.f32", 62, &args, &mut gathered)
                }
                _ => {
                    if name == "image_gather4" {
                        return Err("a gather with implicit level");
                    }
                    if dmask.count_ones() != 1 {
                        return Err("a gather of several channels");
                    }
                    if matches!(name, "image_gather4_l" | "image_gather4_l_o")
                        && coords == 2
                        && spatial == 2
                    {
                        // The host's gather has no level: it read level 0
                        // where the title names one (the depth pyramid its
                        // occlusion tests read: most of the world was
                        // culled against the wrong depths). The four texels
                        // are read at the level instead, in the gather's
                        // order: (u0,v1) (u1,v1) (u1,v0) (u0,v0).
                        // With an offset too (`image_gather4_l_o`): the
                        // offset is in texels of that level.
                        // The title's meshlet culling takes a 4x4 block of
                        // the pyramid as one gather and three offset ones
                        // ((2,0), (0,2), (2,2)); the three read level 0,
                        // two texels beside the first one's place, so a
                        // meshlet three or four texels wide was tested
                        // against a quarter of what it covers.
                        // shortcut: the level is rounded to a whole one and
                        // coordinates past the edge are clamped, whatever
                        // the sampler says.
                        let lod = addr_packed(self, coord_base, coords)?;
                        let lod = to_float(self, lod);
                        let (i32t, f32t) = (self.s.t.i32, self.s.t.f32);
                        let zero = self.s.m.f32(0);
                        let lod = self.binary(35, lod, zero); // maximum
                        let lod = self.unary(26, lod); // round to nearest
                        let mip = self.s.m.cast(c, Cast::FpToUi, lod, i32t);
                        let dims = self.s.m.named_struct("dx.types.Dimensions", vec![i32t; 4]);
                        let d = self
                            .s
                            .op(c, "getDimensions", Attr::ReadOnly, dims, 72, &[h, mip]);
                        let half = self.s.m.f32(0.5f32.to_bits());
                        let one = self.s.m.f32(1.0f32.to_bits());
                        let (mut lo, mut hi) = ([iu; 2], [iu; 2]);
                        for k in 0..2 {
                            let n = self.s.m.extract(c, d, k as u32);
                            let n = self.s.m.cast(c, Cast::UiToFp, n, f32t);
                            let last = self.s.m.bin(c, Bin::Sub, n, one);
                            let t = self.s.m.bin(c, Bin::Mul, cs[k], n);
                            let t = self.s.m.bin(c, Bin::Sub, t, half);
                            let first = self.unary(27, t); // round down
                            // The offset word's field (0 without one).
                            let by = self.s.m.cast(c, Cast::SiToFp, os[k], f32t);
                            let first = self.s.m.bin(c, Bin::Add, first, by);
                            let next = self.s.m.bin(c, Bin::Add, first, one);
                            for (slot, x) in [(&mut lo[k], first), (&mut hi[k], next)] {
                                let x = self.binary(35, x, zero); // maximum
                                let x = self.binary(36, x, last); // minimum
                                *slot = self.s.m.cast(c, Cast::FpToSi, x, i32t);
                            }
                        }
                        let ch = dmask.trailing_zeros();
                        let mut g = [fu; 4];
                        let mut read = None;
                        let texels = [(lo[0], hi[1]), (hi[0], hi[1]), (hi[0], lo[1]), (lo[0], lo[1])];
                        for (slot, (x, y)) in g.iter_mut().zip(texels) {
                            let r = self.s.op(
                                c,
                                "textureLoad.f32",
                                Attr::ReadOnly,
                                self.s.t.res_ret,
                                66,
                                &[h, mip, x, y, iu, iu, iu, iu],
                            );
                            *slot = self.s.m.extract(c, r, ch);
                            read = Some(r);
                        }
                        gathered = Some(g);
                        read.expect("four reads")
                    } else {
                        args.extend(&os[..2]);
                        args.push(self.s.m.i32(dmask.trailing_zeros()));
                        call_sample(self, "textureGather.f32", 73, &args, &mut gathered)
                    }
                }
            }
        } else {
            let mut cs = vec![iu; 3];
            for (k, slot) in cs.iter_mut().enumerate().take(coords) {
                *slot = addr_val(self, k)?;
            }
            let mip = if name == "image_load_mip" {
                addr_val(self, coords)?
            } else if uav {
                // Our declarations have four channels.
                self.s.flags |= flags::TYPED_UAV_LOADS;
                iu
            } else {
                self.s.m.i32(0)
            };
            let mut args = vec![h, mip];
            args.extend(&cs);
            args.extend([iu, iu, iu]);
            self.s.op(
                c,
                "textureLoad.f32",
                Attr::ReadOnly,
                self.s.t.res_ret,
                66,
                &args,
            )
        };
        let Operand::Vector { reg, .. } = *data else {
            return Err("an image result");
        };
        let channels: Vec<u32> = if op == 73 {
            vec![0, 1, 2, 3]
        } else {
            (0..4).filter(|ch| dmask >> ch & 1 != 0).collect()
        };
        let int_view = if *d16 {
            self.integer_view(src)?
        } else {
            None
        };
        let mut xs = Vec::new();
        for ch in channels {
            let x = match gathered {
                Some(g) => g[ch as usize],
                None => self.s.m.extract(c, r, ch),
            };
            xs.push(if *d16 {
                // Float views pack f32 -> f16; integer views (e.g. R16_UINT VT
                // page tables) keep their raw low 16 bits without flushing
                // subnormal integer bit patterns to zero via `legacyF32ToF16`.
                let i32t = self.s.t.i32;
                let f16_bits = self
                    .s
                    .op(c, "legacyF32ToF16", Attr::ReadNone, i32t, 130, &[x]);
                if let Some((is_int, _)) = int_view {
                    let mask = self.s.m.i32(0xFFFF);
                    let x_int = self.as_int(x);
                    let raw_u16 = self.s.m.bin(c, Bin::And, x_int, mask);
                    self.s.m.select(c, is_int, raw_u16, f16_bits)
                } else {
                    f16_bits
                }
            } else {
                self.as_int(x)
            });
        }
        if *d16 {
            // Two channels per VGPR, low half first (an odd last high half 0).
            let k16 = self.s.m.i32(16);
            xs = xs
                .chunks(2)
                .map(|p| match *p {
                    [lo, hi] => {
                        let hi = self.s.m.bin(c, Bin::Shl, hi, k16);
                        self.s.m.bin(c, Bin::Or, lo, hi)
                    }
                    _ => p[0],
                })
                .collect();
        }
        for (k, x) in xs.into_iter().enumerate() {
            self.write(inst, Reg::V(reg + k as u16), x, guard);
        }
        Ok(())
    }

    /// The direction a cube sample's face coordinates stand for: the
    /// console takes s and t in [1, 2] (`v_cubesc`/`v_cubetc` over
    /// `|v_cubema|`, plus 1.5) and the face id (`v_cubeid`), which the
    /// host's cube sampling turns back into the same texel.
    // shortcut: the view is taken as a cube, not a cube array (whose face
    // operand adds 8 × the slice).
    fn cube_direction(&mut self, s: V, t: V, face: V) -> [V; 3] {
        let c = self.cur;
        let k = |l: &mut Self, v: f32| l.s.m.f32(v.to_bits());
        let (two, three) = (k(self, 2.0), k(self, 3.0));
        let u = self.s.m.bin(c, Bin::Mul, s, two);
        let u = self.s.m.bin(c, Bin::Sub, u, three);
        let v = self.s.m.bin(c, Bin::Mul, t, two);
        let v = self.s.m.bin(c, Bin::Sub, v, three);
        let z = self.s.m.f32(0x8000_0000);
        let (nu, nv) = (
            self.s.m.bin(c, Bin::Sub, z, u),
            self.s.m.bin(c, Bin::Sub, z, v),
        );
        let (one, mone) = (k(self, 1.0), k(self, -1.0));
        let f = self.s.m.cast(c, Cast::FpToUi, face, self.s.t.i32);
        // Per face +x, -x, +y, -y, +z, -z.
        let table = [
            [one, mone, u, u, u, nu],
            [nv, nv, one, mone, nv, nv],
            [nu, u, v, nv, one, mone],
        ];
        table.map(|row| {
            let mut r = row[0];
            for (n, &x) in row.iter().enumerate().skip(1) {
                let kn = self.s.m.i32(n as u32);
                let is = self.s.m.cmp(c, pred::EQ, f, kn);
                r = self.s.m.select(c, is, x, r);
            }
            r
        })
    }

    fn buffer(&mut self, inst: &Inst, b: usize, i: usize) -> Result<(), Why> {
        self.root_copy = None;
        let Fields::Buffer {
            data,
            addr,
            soffset,
            offset,
            offen,
            idxen,
            format,
            lds,
            tfe,
            ..
        } = &inst.fields
        else {
            unreachable!()
        };
        let name = inst.name();
        if name == "buffer_gl0_inv" || name == "buffer_gl1_inv" {
            // The host has no console buffer cache to invalidate.
            return Ok(());
        }
        if *lds || *tfe {
            return Err("a buffer access to LDS or with tfe");
        }
        if format.is_some() && !name.starts_with("tbuffer_load_format_") {
            return Err(name);
        }
        let site = (b, i);
        let guard = self.effect_guard(b, i)?;
        let c = self.cur;
        let store = name.starts_with("buffer_store_");
        // DXIL atomic operations: add, and, or, xor, signed and unsigned
        // min and max, exchange; compare-exchange apart.
        let atomic = match name.strip_prefix("buffer_atomic_") {
            None => None,
            Some("add") => Some(0),
            Some("and") => Some(1),
            Some("or") => Some(2),
            Some("xor") => Some(3),
            Some("smin") => Some(4),
            Some("smax") => Some(5),
            Some("umin") => Some(6),
            Some("umax") => Some(7),
            Some("swap") => Some(8),
            Some("cmpswap") => Some(u32::MAX),
            Some(_) => return Err(name),
        };
        // Byte and 16-bit accesses: bits, and whether a load sign-extends.
        let narrow = match name {
            "buffer_load_ubyte" | "buffer_store_byte" => Some((8, false)),
            "buffer_load_sbyte" => Some((8, true)),
            "buffer_load_ushort" | "buffer_store_short" => Some((16, false)),
            "buffer_load_sshort" => Some((16, true)),
            _ => None,
        };
        // d16: two 16-bit channels per VGPR, low half first (buffer and
        // tbuffer formats alike).
        let d16 = name.contains("_format_d16_");
        let plain = name.replace("_format_d16_", "_format_");
        let (typed, count) = match plain
            .strip_prefix("buffer_load_")
            .or(plain.strip_prefix("buffer_store_"))
            .or(plain.strip_prefix("tbuffer_load_"))
        {
            _ if atomic.is_some() || narrow.is_some() => (false, 1),
            Some("dword") => (false, 1),
            Some("dwordx2") => (false, 2),
            Some("dwordx3") => (false, 3),
            Some("dwordx4") => (false, 4),
            Some("format_x") => (true, 1),
            Some("format_xy") => (true, 2),
            Some("format_xyz") => (true, 3),
            Some("format_xyzw") => (true, 4),
            _ => return Err(name),
        };
        let Operand::Vector { reg: areg, .. } = *addr else {
            return Err("a buffer address");
        };
        let vaddr = |l: &mut Self, k: u8| -> Result<V, Why> {
            let v = inst.read(Reg::V(areg + u16::from(k))).ok_or("a buffer address")?;
            l.i32_of(v)
        };
        let index = if *idxen { Some(vaddr(self, 0)?) } else { None };
        let mut off = self.s.m.i32(u32::from(*offset));
        if *offen {
            let o = vaddr(self, u8::from(*idxen))?;
            off = self.s.m.bin(c, Bin::Add, off, o);
        }
        if !matches!(
            soffset,
            Operand::Scalar { code: NULL, .. } | Operand::Const(128)
        ) {
            let so = self.operand(inst, soffset)?;
            off = self.s.m.bin(c, Bin::Add, off, so);
        }
        let src = self
            .descriptors
            .get(&(site, false))
            .copied()
            .ok_or("an untracked buffer")?;
        let used = self.used_kind(src);
        // The element the console's range check sees, before the host's
        // byte offset is made from it.
        let asked = index;
        let (base, extra) = self.built_offset(src)?;
        if base != 0 {
            let b = self.s.m.i32(base);
            off = self.s.m.bin(c, Bin::Add, off, b);
        }
        if let Some(x) = extra {
            off = self.s.m.bin(c, Bin::Add, off, x);
        }
        // A buffer the program picks from the view heap by an index it
        // computes: no used-resource entry gives its stride or descriptor
        // kind, the host's table by heap slot does (`SLOT_STRIDES`). On hosts
        // without raw descriptor twins (`raw_views() == 0`, NVIDIA), every
        // `ResourceHeap` buffer access guards against mismatched CBV or
        // null/texture descriptors; on hosts with raw twins (`raw_views() != 0`),
        // `raw_twin` redirects untyped accesses into the raw-SRV twin region
        // and only indexed accesses need the stride from `SLOT_STRIDES`.
        let mut index = index;
        let slot_info = if used.is_none() && super::shader::raw_views() == 0 {
            self.slot_buffer_kind(src)?
        } else {
            None
        };
        if let (Some((stride, is_buffer, _)), Some(element)) = (slot_info, index)
            && !typed
        {
            let sixteen = self.s.m.i32(16);
            let step = self.s.m.select(c, is_buffer, stride, sixteen);
            let at = self.s.m.bin(c, Bin::Mul, element, step);
            off = self.s.m.bin(c, Bin::Add, at, off);
            index = None;
        } else if slot_info.is_none()
            && let Some(element) = index
            && !typed
            && used.is_none()
            && let Some(stride) = self.slot_stride(src)?
        {
            let at = self.s.m.bin(c, Bin::Mul, element, stride);
            off = self.s.m.bin(c, Bin::Add, at, off);
            index = None;
        }
        // A structured buffer by its used-resource entry's stride: raw
        // bytes too. The host makes its buffer views raw (a raw read
        // through a structured view gives zeros on NVIDIA), and one kind
        // of view can then serve every shader that reads the buffer.
        if let (Some(element), Some(u)) = (index, used)
            && !typed
            && u.kind != ResourceType::Cbv
            && u.stride >= 4
            && u.stride.is_multiple_of(4)
        {
            let k = self.s.m.i32(u.stride);
            let at = self.s.m.bin(c, Bin::Mul, element, k);
            off = self.s.m.bin(c, Bin::Add, at, off);
            index = None;
        }
        if used.is_some_and(|u| u.kind == ResourceType::Cbv) && !typed {
            if store || atomic.is_some() {
                return Err("a write through a constant buffer view");
            }
            // A constant buffer read per lane (a dynamically indexed array).
            // shortcut: the console's CBV descriptor is taken to have a 16-byte
            // stride, as the vector loads of whole rows suggest.
            let promoted = self.promoted_cbv_reg(src);
            let (raw, h) = if let Some(b_reg) = promoted {
                (None, self.s.root_cbv_handle(b_reg))
            } else {
                let raw = self.constants_raw(site, src)?;
                let h = match raw {
                    Some(h) => h,
                    None => self.handle(site, src, false, (13, 0x1_0000))?,
                };
                (raw, h)
            };
            let byte = match index {
                Some(i) => {
                    let sixteen = self.s.m.i32(16);
                    let rows = self.s.m.bin(c, Bin::Mul, i, sixteen);
                    self.s.m.bin(c, Bin::Add, rows, off)
                }
                None => off,
            };
            let Some(Operand::Vector { reg, .. }) = *data else {
                return Err("a buffer result");
            };
            if let Some((bits, signed)) = narrow {
                let is_promoted = promoted.is_some();
                let x = if raw.is_some() {
                    self.load_subword(byte, bits, signed, |l, at| l.raw_dwords(h, at, 1)[0])
                } else {
                    self.load_subword(byte, bits, signed, |l, at| {
                        l.cbuffer_dword_as(h, at, is_promoted)
                    })
                };
                self.write(inst, Reg::V(reg), x, guard);
                return Ok(());
            }
            let vals = match raw {
                Some(_) => self.raw_dwords(h, byte, count),
                None => self.cbuffer_dwords_as(h, byte, count, promoted.is_some()),
            };
            for (k, x) in vals.into_iter().enumerate() {
                self.write(inst, Reg::V(reg + k as u16), x, guard);
            }
            return Ok(());
        }
        if self.root_address(src).is_some() {
            // Title memory by address: the byte in the host copy from here on.
            if let Some(element) = index {
                if used.is_none_or(|u| u.stride != 1) {
                    return Err("an indexed access through a root view by address");
                }
                off = self.s.m.bin(c, Bin::Add, element, off);
                index = None;
            }
            // RDNA2 range checking with dword 3's OOB_SELECT 1 (structured,
            // element only): an element at or past num_records touches
            // nothing. Other modes go unchecked, as before; check them once
            // their offsets and strides are known exactly.
            let inside = match (&src, asked) {
                (Source::Built { words, .. }, Some(element)) if (words[1] >> 28) & 3 == 1 => {
                    let n = self.s.m.i32(words[0]);
                    Some(self.s.m.cmp(c, pred::IULT, element, n))
                }
                _ => None,
            };
            let written = store || atomic.is_some();
            if let Some((_, byte)) = self.root_memory(src, off, guard, written, inside) {
                off = byte;
            }
        }
        let c = self.cur;
        let uav = store || atomic.is_some() || used.is_some_and(|u| u.kind == ResourceType::Uav);
        let mut u = if uav { 0x1000 } else { 0 };
        if uav && !typed && self.entry(src).is_some_and(|e| self.coherent.contains(&e)) {
            u |= 0x4000;
        }
        if !typed
            && let Some(element) = index
            && used.is_some_and(|u| u.stride == 1)
        {
            off = self.s.m.bin(c, Bin::Add, element, off);
            index = None;
        }
        if (!typed || format.is_some())
            && index.is_none()
            && u & 0x4000 == 0
            && let Some(shift) = self.promoted_raw_shift(src)
        {
            off = if self.promoted_srv_reg(src).is_some() && matches!(off, V::Const(_)) {
                self.s.m.bin(c, Bin::Add, off, shift)
            } else {
                self.shifted_promoted(off, shift)
            };
        }
        let iu = self.s.m.undef(self.s.t.i32);
        let and_cond = |l: &mut Self, cond: V| -> V {
            match guard {
                Some(g) => l.s.m.bin(l.cur, Bin::And, g, cond),
                None => cond,
            }
        };
        let and_guard = |l: &mut Self, cond: V| -> Option<V> { Some(and_cond(l, cond)) };
        if let Some((bits, signed)) = narrow {
            // Below a dword: raw buffers are read and written in dwords on
            // 4 bytes, so the dword that holds the value is read and
            // shifted, or changed with two atomic operations that touch
            // only the value's own bits (other lanes may write the rest of
            // the dword at the same time). A 16-bit value at a dword's
            // last byte continues in the next dword.
            let byte = match index {
                None => off,
                Some(index) if used.is_some_and(|u| u.stride == 1) => {
                    self.s.m.bin(c, Bin::Add, index, off)
                }
                Some(_) => return Err("a byte or 16-bit buffer access by index"),
            };
            if !store {
                let Some(Operand::Vector { reg, .. }) = *data else {
                    return Err("a buffer result");
                };
                let mask = self.s.m.i8(1);
                let align = self.s.m.i32(4);
                if let Some((_, is_buffer, is_cbv)) = slot_info {
                    let zero = self.s.m.i32(0);
                    if (super::shader::heap_cbv_raw()
                        || (!uav && super::shader::tbuf_branchless()))
                        && super::shader::raw_views() == 0
                    {
                        let x = if !uav {
                            let h = self.raw_heap_handle_or_null(src, is_buffer)?;
                            let raw = self.load_subword(byte, bits, signed, |l, at| {
                                let b = l.cur;
                                let r = l.s.op(
                                    b,
                                    "rawBufferLoad.f32",
                                    Attr::ReadOnly,
                                    l.s.t.res_ret,
                                    139,
                                    &[h, at, iu, mask, align],
                                );
                                let f = l.s.m.extract(b, r, 0);
                                l.as_int(f)
                            });
                            self.s.m.select(self.cur, is_buffer, raw, zero)
                        } else {
                            let g = and_guard(self, is_buffer);
                            let at = self.begin_guarded(g);
                            let h = self.handle(site, src, false, (11 | u, 0))?;
                            let raw = self.load_subword(byte, bits, signed, |l, at| {
                                let b = l.cur;
                                let r = l.s.op(
                                    b,
                                    "rawBufferLoad.f32",
                                    Attr::ReadOnly,
                                    l.s.t.res_ret,
                                    139,
                                    &[h, at, iu, mask, align],
                                );
                                let f = l.s.m.extract(b, r, 0);
                                l.as_int(f)
                            });
                            self.end_guarded(at, &[(raw, zero)])[0]
                        };
                        self.write(inst, Reg::V(reg), x, guard);
                        return Ok(());
                    }
                    let g_buf = and_cond(self, is_buffer);
                    let g_cbv = and_cond(self, is_cbv);
                    let either = self.begin_guarded_either(g_buf, g_cbv);
                    let h = self.handle(site, src, false, (11 | u, 0))?;
                    let raw = self.load_subword(byte, bits, signed, |l, at| {
                        let b = l.cur;
                        let r = l.s.op(
                            b,
                            "rawBufferLoad.f32",
                            Attr::ReadOnly,
                            l.s.t.res_ret,
                            139,
                            &[h, at, iu, mask, align],
                        );
                        let f = l.s.m.extract(b, r, 0);
                        l.as_int(f)
                    });
                    let either = self.else_guarded_either(either);
                    let as_raw = super::shader::constants_raw() && super::shader::raw_views() != 0;
                    let cbv_val = if as_raw {
                        let h = self.handle(site, src, false, (11, 0))?;
                        self.load_subword(byte, bits, signed, |l, at| {
                            let b = l.cur;
                            let r = l.s.op(
                                b,
                                "rawBufferLoad.f32",
                                Attr::ReadOnly,
                                l.s.t.res_ret,
                                139,
                                &[h, at, iu, mask, align],
                            );
                            let f = l.s.m.extract(b, r, 0);
                            l.as_int(f)
                        })
                    } else {
                        let h = self.handle(site, src, false, (13, 0x1_0000))?;
                        self.load_subword(byte, bits, signed, |l, at| l.cbuffer_dword(h, at))
                    };
                    let x = self.end_guarded_either(either, &[(raw, cbv_val, zero)])[0];
                    self.write(inst, Reg::V(reg), x, guard);
                    return Ok(());
                }
                let h = self.handle(site, src, false, (11 | u, 0))?;
                let dword = |l: &mut Self, at: V| {
                    let r = l.s.op(
                        c,
                        "rawBufferLoad.f32",
                        Attr::ReadOnly,
                        l.s.t.res_ret,
                        139,
                        &[h, at, iu, mask, align],
                    );
                    let f = l.s.m.extract(c, r, 0);
                    l.as_int(f)
                };
                let x = self.load_subword(byte, bits, signed, dword);
                self.write(inst, Reg::V(reg), x, guard);
                return Ok(());
            }
            let d = data.as_ref().ok_or("buffer store data")?;
            let k3 = self.s.m.i32(3);
            let within = self.s.m.bin(c, Bin::And, byte, k3);
            let aligned = self.s.m.bin(c, Bin::Sub, byte, within);
            let shift = self.s.m.bin(c, Bin::Shl, within, k3);
            let four = self.s.m.i32(4);
            let next = self.s.m.bin(c, Bin::Add, aligned, four);
            let ones = self.s.m.i32(if bits == 8 { 0xff } else { 0xffff });
            let k8 = self.s.m.i32(8);
            let straddles = self.s.m.cmp(c, pred::EQ, within, k3);
            let v = self.vgprs(inst, d, 1)?[0];
            let v = self.s.m.bin(c, Bin::And, v, ones);
            let all = self.s.m.i32(u32::MAX);
            let clear = self.s.m.bin(c, Bin::Shl, ones, shift);
            let keep = self.s.m.bin(c, Bin::Xor, clear, all);
            let set = self.s.m.bin(c, Bin::Shl, v, shift);
            let keep_next = self.s.m.i32(0xffff_ff00);
            let set_next = self.s.m.bin(c, Bin::LShr, v, k8);
            let (and, or) = (self.s.m.i32(1), self.s.m.i32(2));
            let i32t = self.s.t.i32;
            let store_guard = match slot_info {
                Some((_, is_buffer, _)) => and_guard(self, is_buffer),
                None => guard,
            };
            let at = self.begin_guarded(store_guard);
            let h = self.handle(site, src, false, (11 | u, 0))?;
            for (op, x) in [(and, keep), (or, set)] {
                let args = [h, op, aligned, iu, iu, x];
                self.s
                    .op(self.cur, "atomicBinOp.i32", Attr::NoUnwind, i32t, 78, &args);
            }
            if bits == 16 {
                let second = self.begin_guarded(Some(straddles));
                for (op, x) in [(and, keep_next), (or, set_next)] {
                    let args = [h, op, next, iu, iu, x];
                    self.s
                        .op(self.cur, "atomicBinOp.i32", Attr::NoUnwind, i32t, 78, &args);
                }
                self.end_guarded(second, &[]);
            }
            self.end_guarded(at, &[]);
            return Ok(());
        }
        if let Some(op) = atomic {
            let d = data.as_ref().ok_or("buffer atomic data")?;
            let vals = self.vgprs(inst, d, if op == u32::MAX { 2 } else { 1 })?;
            let Operand::Vector { reg, .. } = *d else {
                return Err("buffer atomic data");
            };
            let returns = matches!(inst.fields, Fields::Buffer { cache, .. } if cache.glc);
            let old = match inst.read(Reg::V(reg)) {
                Some(v) if returns => self.i32_of(v)?,
                _ => self.s.m.i32(0),
            };
            let atomic_guard = match slot_info {
                Some((_, is_buffer, _)) => and_guard(self, is_buffer),
                None => guard,
            };
            let at = self.begin_guarded(atomic_guard);
            let (h, coords) = match index {
                // A raw buffer (stride 1) read by index: the index is the byte.
                Some(index) if used.is_some_and(|u| u.stride == 1) => {
                    let byte = self.s.m.bin(self.cur, Bin::Add, index, off);
                    (self.handle(site, src, false, (11 | u, 0))?, [byte, iu, iu])
                }
                Some(index) => {
                    let stride = used.map_or(0, |u| u.stride);
                    if stride < 4 || !stride.is_multiple_of(4) {
                        return Err("a structured buffer of unknown stride");
                    }
                    let h = self.handle(site, src, false, (12 | u, stride))?;
                    (h, [index, off, iu])
                }
                None => (self.handle(site, src, false, (11 | u, 0))?, [off, iu, iu]),
            };
            let i32t = self.s.t.i32;
            let r = if op == u32::MAX {
                // cmpswap: data is (new, compare).
                let mut args = vec![h];
                args.extend(coords);
                args.extend([vals[1], vals[0]]);
                self.s.op(
                    self.cur,
                    "atomicCompareExchange.i32",
                    Attr::NoUnwind,
                    i32t,
                    79,
                    &args,
                )
            } else {
                let mut args = vec![h, self.s.m.i32(op)];
                args.extend(coords);
                args.push(vals[0]);
                self.s
                    .op(self.cur, "atomicBinOp.i32", Attr::NoUnwind, i32t, 78, &args)
            };
            let r = self.end_guarded(at, &[(r, old)])[0];
            if returns {
                self.write(inst, Reg::V(reg), r, None);
            }
            return Ok(());
        }
        if store {
            let regs = if d16 { count.div_ceil(2) } else { count };
            let mut vals =
                self.vgprs(inst, data.as_ref().ok_or("buffer store data")?, regs as u8)?;
            if d16 {
                // d16 data is taken as f16, widened for the 32-bit float
                // store; through a view of an integer format it is a 16-bit
                // integer, zero- or sign-extended (VIctory 4243a96a: the face
                // network keeps its halves in UINT views; its output was
                // noise). Both `ResourceHeap` (`SLOT_STRIDES`) and `Table`
                // (`SLOT_TABLE_STRIDES`, dynamic table snapshots included)
                // populate the view-kind bits, while the handle stays a float
                // one (`0x409`), whose raw bits RTX and WARP pass bit-exact
                // without extra CFG blocks or touching non-d16 shaders.
                let integer = if typed { self.integer_view(src)? } else { None };
                let mut wide = Vec::new();
                for k in 0..count {
                    let mut x = vals[(k / 2) as usize];
                    if k % 2 == 1 {
                        let k16 = self.s.m.i32(16);
                        x = self.s.m.bin(c, Bin::LShr, x, k16);
                    }
                    let f32t = self.s.t.f32;
                    let f = self
                        .s
                        .op(c, "legacyF16ToF32", Attr::ReadNone, f32t, 131, &[x]);
                    let mut w = self.as_int(f);
                    if let Some((int, signed)) = integer {
                        let (k16, low) = (self.s.m.i32(16), self.s.m.i32(0xFFFF));
                        let zero_ext = self.s.m.bin(c, Bin::And, x, low);
                        let up = self.s.m.bin(c, Bin::Shl, x, k16);
                        let sign_ext = self.s.m.bin(c, Bin::AShr, up, k16);
                        let n = self.s.m.select(c, signed, sign_ext, zero_ext);
                        w = self.s.m.select(c, int, n, w);
                    }
                    wide.push(w);
                }
                vals = wide;
            }
            if typed && (count != 4 || *offen || *offset != 0) {
                return Err("a typed buffer store of some channels or at an offset");
            }
            let store_guard = match slot_info {
                Some((_, is_buffer, _)) => and_guard(self, is_buffer),
                None => guard,
            };
            let at = self.begin_guarded(store_guard);
            let mut args = Vec::new();
            let (op, name) = if typed {
                // shortcut: typed stores are taken to write all four channels
                // of a float format.
                args.push(self.handle(site, src, false, (10 | u, 0x409))?);
                args.extend([index.unwrap_or(self.s.m.i32(0)), iu]);
                for x in vals {
                    args.push(self.as_float(x));
                }
                (69, "bufferStore.f32")
            } else {
                match index {
                    // A raw buffer (stride 1) written by index: the index is the byte.
                    Some(index) if used.is_some_and(|u| u.stride == 1) => {
                        let byte = self.s.m.bin(self.cur, Bin::Add, index, off);
                        args.push(self.handle(site, src, false, (11 | u, 0))?);
                        args.extend([byte, iu]);
                    }
                    Some(index) => {
                        let stride = used.map_or(0, |u| u.stride);
                        if stride < 4 || !stride.is_multiple_of(4) {
                            return Err("a structured buffer of unknown stride");
                        }
                        args.push(self.handle(site, src, false, (12 | u, stride))?);
                        args.extend([index, off]);
                    }
                    None => {
                        args.push(self.handle(site, src, false, (11 | u, 0))?);
                        args.extend([off, iu]);
                    }
                }
                args.extend(&vals);
                args.resize(3 + 4, iu);
                (140, "rawBufferStore.i32")
            };
            args.push(self.s.m.i8(if typed { 0xF } else { (1u8 << count) - 1 }));
            if !typed {
                args.push(self.s.m.i32(4));
            }
            let void = self.s.t.void;
            self.s.op(self.cur, name, Attr::NoUnwind, void, op, &args);
            self.end_guarded(at, &[]);
            return Ok(());
        }
        if let Some(f) = *format {
            if index.is_some() {
                return Err("a typed-format load by index");
            }
            let Some(Operand::Vector { reg, .. }) = *data else {
                return Err("a buffer result");
            };
            if let Some((_, is_buffer, is_cbv)) = slot_info {
                let total = Self::format_total_bits(f)?;
                let word_count = if total < 32 { 1 } else { total / 32 };
                let read_off = if total < 32 {
                    let not3 = self.s.m.i32(!3);
                    self.s.m.bin(self.cur, Bin::And, off, not3)
                } else {
                    off
                };
                let zero = self.s.m.i32(0);
                if (super::shader::heap_cbv_raw() || super::shader::tbuf_branchless())
                    && super::shader::raw_views() == 0
                {
                    let words = if !uav {
                        let h = self.raw_heap_handle_or_null(src, is_buffer)?;
                        self.raw_dwords(h, read_off, word_count)
                    } else {
                        let g = and_guard(self, is_buffer);
                        let at = self.begin_guarded(g);
                        let h = self.handle(site, src, false, (11 | u, 0))?;
                        let raw = self.raw_dwords(h, read_off, word_count);
                        let pairs: Vec<(V, V)> = raw.into_iter().map(|r| (r, zero)).collect();
                        self.end_guarded(at, &pairs)
                    };
                    let mut xs = self.format_convert(off, f, count, &words)?;
                    if d16 {
                        xs = self.d16_channels(f, xs)?;
                    }
                    for (k, x) in xs.into_iter().enumerate() {
                        let x = self.s.m.select(self.cur, is_buffer, x, zero);
                        self.write(inst, Reg::V(reg + k as u16), x, guard);
                    }
                    return Ok(());
                }
                let g_buf = and_cond(self, is_buffer);
                let g_cbv = and_cond(self, is_cbv);
                let either = self.begin_guarded_either(g_buf, g_cbv);
                let h = self.handle(site, src, false, (11 | u, 0))?;
                let raw = self.raw_dwords(h, read_off, word_count);
                let either = self.else_guarded_either(either);
                let as_raw = super::shader::constants_raw() && super::shader::raw_views() != 0;
                let cbv_words = if as_raw {
                    let h = self.handle(site, src, false, (11, 0))?;
                    self.raw_dwords(h, read_off, word_count)
                } else {
                    let h = self.handle(site, src, false, (13, 0x1_0000))?;
                    self.cbuffer_dwords(h, read_off, word_count)
                };
                let triples: Vec<(V, V, V)> = raw
                    .into_iter()
                    .zip(cbv_words)
                    .map(|(r, c)| (r, c, zero))
                    .collect();
                let words = self.end_guarded_either(either, &triples);
                let mut xs = self.format_convert(off, f, count, &words)?;
                if d16 {
                    xs = self.d16_channels(f, xs)?;
                }
                let valid = self.s.m.bin(self.cur, Bin::Or, is_buffer, is_cbv);
                for (k, x) in xs.into_iter().enumerate() {
                    let x = self.s.m.select(self.cur, valid, x, zero);
                    self.write(inst, Reg::V(reg + k as u16), x, guard);
                }
                return Ok(());
            }
            let h = self.handle(site, src, false, (11 | u, 0))?;
            let mut xs = self.format_load(h, off, f, count)?;
            if d16 {
                xs = self.d16_channels(f, xs)?;
            }
            for (k, x) in xs.into_iter().enumerate() {
                self.write(inst, Reg::V(reg + k as u16), x, guard);
            }
            return Ok(());
        }
        let Some(Operand::Vector { reg, .. }) = *data else {
            return Err("a buffer result");
        };
        if let Some((_, is_buffer, is_cbv)) = slot_info {
            let zero = self.s.m.i32(0);
            if typed {
                if *offen || matches!(off, V::Inst(_)) || *offset != 0 {
                    return Err("a typed buffer load at an offset");
                }
                if uav {
                    self.s.flags |= flags::TYPED_UAV_LOADS;
                }
                let integer = if d16 { self.integer_view(src)? } else { None };
                let g = and_guard(self, is_buffer);
                let at = self.begin_guarded(g);
                let h = self.handle(site, src, false, (10 | u, 0x409))?;
                let idx = index.unwrap_or(self.s.m.i32(0));
                let r = self.s.op(
                    self.cur,
                    "bufferLoad.f32",
                    Attr::ReadOnly,
                    self.s.t.res_ret,
                    68,
                    &[h, idx, iu],
                );
                let mut pairs = Vec::with_capacity(count as usize);
                for ch in 0..count {
                    let f = self.s.m.extract(self.cur, r, ch);
                    pairs.push((self.as_int(f), zero));
                }
                let vals = self.end_guarded(at, &pairs);
                let c = self.cur;
                if d16 {
                    let k16 = self.s.m.i32(16);
                    let i32t = self.s.t.i32;
                    for k in 0..count.div_ceil(2) {
                        let mut x = None;
                        for ch in (2 * k..(2 * k + 2).min(count)).rev() {
                            let bits = vals[ch as usize];
                            let f = self.as_float(bits);
                            let mut h = self
                                .s
                                .op(c, "legacyF32ToF16", Attr::ReadNone, i32t, 130, &[f]);
                            if let Some((int, _)) = integer {
                                let low = self.s.m.i32(0xFFFF);
                                let low = self.s.m.bin(c, Bin::And, bits, low);
                                h = self.s.m.select(c, int, low, h);
                            }
                            x = Some(match x {
                                Some(hi) => {
                                    let hi = self.s.m.bin(c, Bin::Shl, hi, k16);
                                    self.s.m.bin(c, Bin::Or, h, hi)
                                }
                                None => h,
                            });
                        }
                        self.write(inst, Reg::V(reg + k as u16), x.expect("a channel"), guard);
                    }
                    return Ok(());
                }
                for (k, x) in vals.into_iter().enumerate() {
                    self.write(inst, Reg::V(reg + k as u16), x, guard);
                }
                return Ok(());
            }
            let mask = self.s.m.i8((1u8 << count) - 1);
            let align = self.s.m.i32(4);
            if super::shader::heap_cbv_raw() && super::shader::raw_views() == 0 {
                let vals = if !uav {
                    let h = self.raw_heap_handle_or_null(src, is_buffer)?;
                    let r = self.s.op(
                        self.cur,
                        "rawBufferLoad.f32",
                        Attr::ReadOnly,
                        self.s.t.res_ret,
                        139,
                        &[h, off, iu, mask, align],
                    );
                    let mut raw = Vec::with_capacity(count as usize);
                    for k in 0..count {
                        let f = self.s.m.extract(self.cur, r, k);
                        raw.push(self.as_int(f));
                    }
                    raw
                } else {
                    let g = and_guard(self, is_buffer);
                    let at = self.begin_guarded(g);
                    let h = self.handle(site, src, false, (11 | u, 0))?;
                    let r = self.s.op(
                        self.cur,
                        "rawBufferLoad.f32",
                        Attr::ReadOnly,
                        self.s.t.res_ret,
                        139,
                        &[h, off, iu, mask, align],
                    );
                    let mut pairs = Vec::with_capacity(count as usize);
                    for k in 0..count {
                        let f = self.s.m.extract(self.cur, r, k);
                        pairs.push((self.as_int(f), zero));
                    }
                    self.end_guarded(at, &pairs)
                };
                for (k, x) in vals.into_iter().enumerate() {
                    self.write(inst, Reg::V(reg + k as u16), x, guard);
                }
                return Ok(());
            }
            let g_buf = and_cond(self, is_buffer);
            let g_cbv = and_cond(self, is_cbv);
            let either = self.begin_guarded_either(g_buf, g_cbv);
            let h = self.handle(site, src, false, (11 | u, 0))?;
            let r = self.s.op(
                self.cur,
                "rawBufferLoad.f32",
                Attr::ReadOnly,
                self.s.t.res_ret,
                139,
                &[h, off, iu, mask, align],
            );
            let mut raw = Vec::with_capacity(count as usize);
            for k in 0..count {
                let f = self.s.m.extract(self.cur, r, k);
                raw.push(self.as_int(f));
            }
            let either = self.else_guarded_either(either);
            let as_raw = super::shader::constants_raw() && super::shader::raw_views() != 0;
            let cbv_vals = if as_raw {
                let h = self.handle(site, src, false, (11, 0))?;
                self.raw_dwords(h, off, count)
            } else {
                let h = self.handle(site, src, false, (13, 0x1_0000))?;
                self.cbuffer_dwords(h, off, count)
            };
            let triples: Vec<(V, V, V)> = raw
                .into_iter()
                .zip(cbv_vals)
                .map(|(r, c)| (r, c, zero))
                .collect();
            let vals = self.end_guarded_either(either, &triples);
            for (k, x) in vals.into_iter().enumerate() {
                self.write(inst, Reg::V(reg + k as u16), x, guard);
            }
            return Ok(());
        }
        let r = if typed {
            if *offen || matches!(off, V::Inst(_)) || *offset != 0 {
                return Err("a typed buffer load at an offset");
            }
            if uav {
                self.s.flags |= flags::TYPED_UAV_LOADS;
            }
            let h = self.handle(site, src, false, (10 | u, 0x409))?;
            let index = index.unwrap_or(self.s.m.i32(0));
            self.s.op(
                c,
                "bufferLoad.f32",
                Attr::ReadOnly,
                self.s.t.res_ret,
                68,
                &[h, index, iu],
            )
        } else {
            let mask = self.s.m.i8((1u8 << count) - 1);
            let align = self.s.m.i32(4);
            match index {
                // A raw buffer (stride 1) read by index: the index is the byte.
                Some(index) if used.is_some_and(|u| u.stride == 1) => {
                    let byte = self.s.m.bin(c, Bin::Add, index, off);
                    let h = self.handle(site, src, false, (11 | u, 0))?;
                    self.s.op(
                        c,
                        "rawBufferLoad.f32",
                        Attr::ReadOnly,
                        self.s.t.res_ret,
                        139,
                        &[h, byte, iu, mask, align],
                    )
                }
                Some(index) => {
                    let stride = used.map_or(0, |u| u.stride);
                    if stride < 4 || !stride.is_multiple_of(4) {
                        return Err("a structured buffer of unknown stride");
                    }
                    let h = self.handle(site, src, false, (12 | u, stride))?;
                    self.s.op(
                        c,
                        "rawBufferLoad.f32",
                        Attr::ReadOnly,
                        self.s.t.res_ret,
                        139,
                        &[h, index, off, mask, align],
                    )
                }
                None => {
                    let h = self.handle(site, src, false, (11 | u, 0))?;
                    self.s.op(
                        c,
                        "rawBufferLoad.f32",
                        Attr::ReadOnly,
                        self.s.t.res_ret,
                        139,
                        &[h, off, iu, mask, align],
                    )
                }
            }
        };
        if d16 {
            // Two f16 channels per VGPR (an odd last high half 0); the low
            // 16 bits of an integer view's (see the stores above).
            let integer = if typed { self.integer_view(src)? } else { None };
            let k16 = self.s.m.i32(16);
            let i32t = self.s.t.i32;
            for k in 0..count.div_ceil(2) {
                let mut x = None;
                for ch in (2 * k..(2 * k + 2).min(count)).rev() {
                    let f = self.s.m.extract(c, r, ch);
                    let mut h = self
                        .s
                        .op(c, "legacyF32ToF16", Attr::ReadNone, i32t, 130, &[f]);
                    if let Some((int, _)) = integer {
                        let bits = self.as_int(f);
                        let low = self.s.m.i32(0xFFFF);
                        let low = self.s.m.bin(c, Bin::And, bits, low);
                        h = self.s.m.select(c, int, low, h);
                    }
                    x = Some(match x {
                        Some(hi) => {
                            let hi = self.s.m.bin(c, Bin::Shl, hi, k16);
                            self.s.m.bin(c, Bin::Or, h, hi)
                        }
                        None => h,
                    });
                }
                self.write(inst, Reg::V(reg + k as u16), x.expect("a channel"), guard);
            }
            return Ok(());
        }
        for k in 0..count {
            let x = self.s.m.extract(c, r, k);
            let x = self.as_int(x);
            self.write(inst, Reg::V(reg + k as u16), x, guard);
        }
        Ok(())
    }

    fn export(&mut self, b: usize, i: usize) -> Result<(), Why> {
        let e = *self
            .exports
            .get(&(b, i))
            .ok_or("an export I/O raising did not see")?;
        if e.compressed {
            return Err("a compressed export");
        }
        let guard = self.guard(b, i)?;
        let mesh = self.s.mesh.is_some();
        let c = self.cur;
        if let Some(g) = guard
            && !mesh
        {
            if !(e.done && self.s.pixel) {
                return Err("a conditional export");
            }
            let t = self.s.m.bool(true);
            let kill = self.s.m.bin(c, Bin::Xor, g, t);
            self.s
                .op(c, "discard", Attr::NoUnwind, self.s.t.void, 82, &[kill]);
        }
        if mesh && e.target == Target::Primitive {
            return self.emit_indices(e, guard);
        }
        let param_row = |usage: Usage, row: u8| match usage {
            // The 2020 compiler leaves a mesh program's first entry zeroed
            // (usage "position"): its row is the one no other entry names.
            Usage::Other(0) if mesh => self.unnamed_row(),
            _ => Some(row),
        };
        // (output element, channel) per exported channel; per-primitive
        // outputs are elements of `prims`.
        let mut stores = Vec::new();
        let primitive = matches!(e.target, Target::PrimitiveParam { .. });
        let outputs = if primitive {
            &self.s.prims
        } else {
            &self.s.outputs
        };
        let by_kind = |kind: u8| outputs.iter().position(|o| o.kind == kind);
        // 16-bit vertex outputs: the halves each dword carries, as (output
        // element, channel, high half) per channel.
        let halves = match e.target {
            Target::Param { usage, row } => {
                param_row(usage, row).and_then(|r| self.half_outputs.get(&r).map(|&h| (r, h)))
            }
            _ => None,
        };
        if let Some((row, (pack2, _))) = halves {
            let packs: Vec<(u8, Option<u8>)> = self
                .half_outputs
                .iter()
                .filter(|(_, h)| h.0)
                .map(|(&r, h)| (r, h.1))
                .collect();
            for ch in 0..4u8 {
                let Some(value) = e.values[usize::from(ch)] else {
                    continue;
                };
                for high in [false, true] {
                    let h = 2 * ch + u8::from(high);
                    let src = if pack2 {
                        packed_half(outputs, &packs, row, h)
                    } else {
                        (!high).then_some((row, ch))
                    };
                    let found = src.and_then(|(r, c)| {
                        outputs.iter().position(|o| {
                            o.row == Some(u32::from(r)) && c >= o.col && c < o.col + o.cols
                        })
                    });
                    if let Some(id) = found {
                        let col = src.expect("found").1 - outputs[id].col;
                        stores.push((id, col, value, Some(high)));
                    }
                }
            }
        }
        for ch in 0..4u8 {
            let Some(value) = e.values[usize::from(ch)] else {
                continue;
            };
            if halves.is_some() {
                break;
            }
            let found = match e.target {
                Target::Color(n) => outputs
                    .iter()
                    .position(|o| o.kind == 16 && o.row == Some(u32::from(n)))
                    .map(|id| (id, ch)),
                Target::Position(0) => by_kind(3).map(|id| (id, ch)),
                Target::Depth => match ch {
                    0 => by_kind(17)
                        .or(by_kind(18))
                        .or(by_kind(19))
                        .map(|id| (id, 0)),
                    1 => by_kind(20).map(|id| (id, 0)),
                    2 => by_kind(14).map(|id| (id, 0)),
                    _ => None,
                },
                Target::Param { usage, row } | Target::PrimitiveParam { usage, row } => {
                    let row = param_row(usage, row);
                    outputs
                        .iter()
                        .position(|o| {
                            row.is_some_and(|r| o.row == Some(u32::from(r)))
                                && ch >= o.col
                                && ch < o.col + o.cols
                        })
                        .map(|id| (id, ch - outputs[id].col))
                }
                Target::Null | Target::Unread => None,
                Target::Position(n @ 1..=2) => {
                    // shortcut: without the misc vector (point size, render
                    // target or viewport index) pos1 and pos2 carry the clip
                    // then cull distances, in semantic order.
                    if outputs.iter().any(|o| matches!(o.kind, 4 | 5)) {
                        return Err("render-target or viewport index exports");
                    }
                    let mut dists: Vec<usize> = (0..outputs.len())
                        .filter(|&i| matches!(outputs[i].kind, 6 | 7))
                        .collect();
                    dists.sort_by_key(|&i| (outputs[i].kind, outputs[i].index));
                    let flat: Vec<(usize, u8)> = dists
                        .iter()
                        .flat_map(|&i| (0..outputs[i].cols).map(move |c| (i, c)))
                        .collect();
                    // Channels past the distances the signature declares are
                    // ones the clipper does not enable (`PA_CL_VS_OUT_CNTL`).
                    let k = usize::from(n - 1) * 4 + usize::from(ch);
                    flat.get(k).copied()
                }
                Target::Position(_) => return Err("clip, cull or point-size exports"),
                Target::Primitive => return Err("a primitive export"),
            };
            if let Some((id, col)) = found {
                stores.push((id, col, value, None));
            }
        }
        fn elements<'l>(l: &'l mut Lower, primitive: bool) -> &'l mut Vec<SigElement> {
            if primitive {
                &mut l.s.prims
            } else {
                &mut l.s.outputs
            }
        }
        if stores
            .iter()
            .any(|s| s.3.is_none() && elements(self, primitive)[s.0].half)
        {
            return Err("a 16-bit output the stage data does not mark");
        }
        // A mesh lane writes its own vertex or primitive, where it exports.
        let at = if mesh {
            let flat = self.mesh_thread();
            let limit = if let Some(m) = self.s.mesh {
                if primitive {
                    m.max_primitives
                } else {
                    m.max_vertices
                }
            } else {
                0
            };
            let threads = self.s.threads.map(|t| t[0]).unwrap_or(u32::MAX);
            let mesh_guard = if limit > 0 && threads > limit {
                let lim = self.s.m.i32(limit);
                let in_bounds = self.s.m.cmp(self.cur, pred::IULT, flat, lim);
                match guard {
                    Some(g) => Some(self.s.m.bin(self.cur, Bin::And, g, in_bounds)),
                    None => Some(in_bounds),
                }
            } else {
                guard
            };
            // `VICTORY_MESH_EXACT=1`: a lane at or past the program's own count writes nothing.
            let mesh_guard = match self.mesh_counts {
                Some((v, p)) if self.mesh_mode == super::meshexact::MeshExact::Live => {
                    let inside = self
                        .s
                        .m
                        .cmp(self.cur, pred::IULT, flat, if primitive { p } else { v });
                    Some(match mesh_guard {
                        Some(g) => self.s.m.bin(self.cur, Bin::And, g, inside),
                        None => inside,
                    })
                }
                _ => mesh_guard,
            };
            let at = self.begin_guarded(mesh_guard);
            if matches!(e.target, Target::Position(0)) {
                self.mesh_check_vertex(flat);
            }
            at
        } else {
            None
        };
        let (name, opcode) = match (mesh, primitive) {
            (false, _) => ("storeOutput", 5),
            (true, false) => ("storeVertexOutput", 171),
            (true, true) => ("storePrimitiveOutput", 172),
        };
        for (id, col, value, half) in stores {
            let mut x = self.i32_of(value)?;
            if let Some(high) = half {
                // An f16 half, declared a 32-bit float on the host.
                let c = self.cur;
                if high {
                    let k16 = self.s.m.i32(16);
                    x = self.s.m.bin(c, Bin::LShr, x, k16);
                }
                let f32t = self.s.t.f32;
                let f = self
                    .s
                    .op(c, "legacyF16ToF32", Attr::ReadNone, f32t, 131, &[x]);
                x = self.as_int(f);
            }
            let is_ps = !mesh && matches!(self.x.native.stage, HwStage::Ps);
            let el = &mut elements(self, primitive)[id];
            el.usage |= 1 << col;
            let colour = is_ps && el.kind == 16;
            let (suffix, x) = match el.comp {
                9 if half.is_some() => {
                    let f = self.as_float(x);
                    (".f32", if colour { { let f = self.scrub_nan(f); self.clamp_hdr(f) } } else { f })
                }
                9 => {
                    let f = match self.floats.get(&value) {
                        Some(&f) => f,
                        None => self.as_float(x),
                    };
                    // `VICTORY_NAN_SCRUB=1`: a colour a pixel shader writes is
                    // 0 where it is NaN, so one bad value does not spread
                    // through the title's blur and temporal passes.
                    let f = if colour { let f = self.scrub_nan(f); self.clamp_hdr(f) } else { f };
                    (".f32", f)
                }
                _ => (".i32", x),
            };
            let mut args = vec![
                self.s.m.i32(id as u32),
                self.s.m.i32(0),
                self.s.m.i8(col),
                x,
            ];
            if mesh {
                args.push(self.mesh_thread());
            }
            let void = self.s.t.void;
            self.s.op(
                self.cur,
                &format!("{name}{suffix}"),
                Attr::NoUnwind,
                void,
                opcode,
                &args,
            );
            if mesh {
                self.mesh_wrote(u8::from(primitive));
            }
        }
        self.end_guarded(at, &[]);
        Ok(())
    }

    /// Mesh: `exp prim` as the lane's primitive. Each corner takes ten
    /// bits: a 9-bit vertex index and, above it, its edge flag (bits 9, 19
    /// and 29), which only the console's edge-flag rasterisation reads and
    /// which is no part of the index. Bit 31 culls it (all indices 0: no
    /// area).
    fn emit_indices(&mut self, e: &Export, guard: Option<V>) -> Result<(), Why> {
        let v = e.values[0].ok_or("a primitive export without its indices")?;
        let x = self.i32_of(v)?;
        let flat = self.mesh_thread();
        let (outer_guard, fold_guard) = if let Some(p) = self.dynamic_mesh_prims {
            let in_bounds = self.s.m.cmp(self.cur, pred::IULT, flat, p);
            (Some(in_bounds), guard)
        } else {
            let g = if let Some(mesh) = self.s.mesh {
                let threads = self.s.threads.map(|t| t[0]).unwrap_or(u32::MAX);
                if threads > mesh.max_primitives {
                    let p = self.s.m.i32(mesh.max_primitives);
                    let in_bounds = self.s.m.cmp(self.cur, pred::IULT, flat, p);
                    match guard {
                        Some(g) => Some(self.s.m.bin(self.cur, Bin::And, g, in_bounds)),
                        None => Some(in_bounds),
                    }
                } else {
                    guard
                }
            } else {
                guard
            };
            let g = match self.mesh_counts {
                Some((_, p)) if self.mesh_mode == super::meshexact::MeshExact::Live => {
                    let inside = self.s.m.cmp(self.cur, pred::IULT, flat, p);
                    Some(match g {
                        Some(prev) => self.s.m.bin(self.cur, Bin::And, prev, inside),
                        None => inside,
                    })
                }
                _ => g,
            };
            (g, None)
        };
        let at = self.begin_guarded(outer_guard);
        let c = self.cur;
        let z = self.s.m.i32(0);
        let mut culled = self.s.m.cmp(c, pred::SLT, x, z);
        if let Some(g) = fold_guard {
            let t = self.s.m.bool(true);
            let inactive = self.s.m.bin(c, Bin::Xor, g, t);
            culled = self.s.m.bin(c, Bin::Or, culled, inactive);
        }
        // A primitive that names a vertex past the declared count, or one
        // no lane writes (lane n writes vertex n alone), is culled too: the
        // host would read a vertex nothing set, at any position.
        let written_val = self.dynamic_mesh_verts.or_else(|| {
            self.s.mesh.map(|m| {
                let n = m
                    .max_vertices
                    .min(self.s.threads.map_or(u32::MAX, |t| t[0]));
                self.s.m.i32(n)
            })
        });
        let mut indices = [z; 3];
        for (k, slot) in indices.iter_mut().enumerate() {
            let (shift, mask) = (self.s.m.i32(10 * k as u32), self.s.m.i32(0x1FF));
            let i = self.s.m.bin(c, Bin::LShr, x, shift);
            let i = self.s.m.bin(c, Bin::And, i, mask);
            if let Some(n) = written_val {
                let past = self.s.m.cmp(c, pred::IUGE, i, n);
                culled = self.s.m.bin(c, Bin::Or, culled, past);
            }
            *slot = i;
        }
        culled = self.mesh_check_primitive(flat, culled, indices);
        let mut args = vec![flat];
        for i in indices {
            args.push(self.s.m.select(c, culled, z, i));
        }
        let void = self.s.t.void;
        self.s
            .op(c, "emitIndices", Attr::NoUnwind, void, 169, &args);
        self.mesh_wrote(2);
        self.end_guarded(at, &[]);
        Ok(())
    }

    /// The per-vertex arbitrary row no mesh output entry names but one
    /// (the 2020 compiler's zeroed entry).
    fn unnamed_row(&self) -> Option<u8> {
        let StageIo::Ms(ms) = &self.x.native.io else {
            return None;
        };
        let named = |r: u32| {
            ms.outputs
                .iter()
                .any(|o| o.param & 0x80 == 0 && o.usage != Usage::Other(0) && u32::from(o.row) == r)
        };
        let free: std::collections::BTreeSet<u32> = self
            .s
            .outputs
            .iter()
            .filter(|o| o.kind == 0)
            .filter_map(|o| o.row)
            .filter(|&r| !named(r))
            .collect();
        match free.into_iter().collect::<Vec<_>>()[..] {
            [r] => u8::try_from(r).ok(),
            _ => None,
        }
    }

    fn exit(&mut self, b: usize) -> Result<(), Stop> {
        let offset = self.x.p.blocks[b]
            .insts
            .last()
            .map_or(self.x.p.blocks[b].offset, |i| i.machine.offset);
        let term = match self.x.st.exits[b] {
            LaneExit::Jump(t) if self.counters.contains_key(&t) && self.rpo[t] <= self.rpo[b] => {
                if self.exit_caps.values().any(|&(h, _)| h == t) {
                    // The loop's exit stops it (`find_exit_caps`).
                    self.count_on(t);
                    return self.end_exit(b, Term::Br(self.block[t].expect("reachable")));
                }
                let ok = self.count_iteration(t, pred::IULT);
                let abort = self.abort_block();
                Term::CondBr(ok, self.block[t].expect("reachable"), abort)
            }
            LaneExit::Jump(t) => {
                self.enter_loop(b, t, self.cur);
                Term::Br(self.block[t].expect("reachable"))
            }
            LaneExit::Branch {
                when,
                taken,
                not_taken,
            } => {
                let orig_taken = taken;
                // A negated condition branches the other way round.
                let (cond, taken, not_taken) = match self.x.st.bools.node(when) {
                    _ if self.x.st.wide.contains(&b) => {
                        let c = self.wave_wide(b, when).map_err(|w| unsupported(offset, w))?;
                        (c, taken, not_taken)
                    }
                    Some((atom, Bool::TRUE, Bool::FALSE)) => {
                        let a = self
                            .atom(atom, self.cur)
                            .map_err(|w| unsupported(offset, w))?;
                        (a, not_taken, taken)
                    }
                    _ => {
                        let c = self
                            .boolean(when, self.cur)
                            .map_err(|w| unsupported(offset, w))?;
                        (c, taken, not_taken)
                    }
                };
                // A back edge is taken only below the iteration limit.
                let back =
                    |l: &Self, to: usize| l.counters.contains_key(&to) && l.rpo[to] <= l.rpo[b];
                // (No `xor` of a compare: a loop exit testing one hung the
                // AMD driver.)
                let cond = if back(self, taken) {
                    let ok = self.count_iteration(taken, pred::IULT);
                    self.s.m.bin(self.cur, Bin::And, cond, ok)
                } else if back(self, not_taken) {
                    let stop = self.count_iteration(not_taken, pred::IUGE);
                    self.s.m.bin(self.cur, Bin::Or, cond, stop)
                } else if let Some(&(h, out)) = self.exit_caps.get(&b) {
                    // This exit also leaves once the count reaches the limit.
                    if out == taken {
                        let stop = self.limit_test(h, pred::IUGE);
                        self.s.m.bin(self.cur, Bin::Or, cond, stop)
                    } else {
                        let ok = self.limit_test(h, pred::IULT);
                        self.s.m.bin(self.cur, Bin::And, cond, ok)
                    }
                } else {
                    cond
                };
                // Critical edges get a block of their own, so loops have
                // dedicated exits and preheaders as DXC emits them.
                let (t, f) = (self.edge(b, taken), self.edge(b, not_taken));
                for (to, via) in [(taken, t), (not_taken, f)] {
                    if !back(self, to) {
                        // From an edge block, or from here.
                        let from = if Some(via) == self.block[to] {
                            self.cur
                        } else {
                            via
                        };
                        self.enter_loop(b, to, from);
                    }
                }
                self.emit_quad_branch_masks(b, cond, taken != orig_taken);
                Term::CondBr(cond, t, f)
            }
            LaneExit::End => {
                self.flush_meet_totals();
                if self.s.pixel && !self.exported[b] && !self.has_done_export(b) {
                    // A lane leaving without its final export was killed.
                    let t = self.s.m.bool(true);
                    self.s
                        .op(self.cur, "discard", Attr::NoUnwind, self.s.t.void, 82, &[t]);
                }
                // (a lane leaving takes its half's count of lanes in the program down)
                let here = self.cur;
                self.pair_leave(here);
                Term::Ret
            }
            LaneExit::Indirect => return Err(unsupported(offset, "an indirect jump")),
        };
        let _ = Exit::End;
        self.end_exit(b, term)
    }

    fn end_exit(&mut self, b: usize, term: Term) -> Result<(), Stop> {
        // (the exit's own code may have moved on to a new block: the halves of a console wave
        // meeting for a wave-wide branch, [`Self::meet`]; the edges out leave from there)
        self.tail[b] = Some(self.cur);
        self.s.m.terminate(self.cur, term);
        Ok(())
    }

    /// Mesh loops that leave through an exit at the limit
    /// ([`Self::exit_caps`]). A latch jumping back unconditionally would
    /// otherwise leave the program from [`Self::abort_block`]; a `ret` in a
    /// mesh loop, even one never taken, lost the group's shared memory and
    /// triangles on NVIDIA (RTX 5080, "grid through shared memory" in
    /// `diff_tests`; WARP drew them). The exit is a branch out of the loop
    /// on every path to every such latch, so every iteration meets it.
    fn find_exit_caps(&mut self, order: &[usize]) {
        let p = self.x.p;
        let idom = crate::ir::idoms(&p.blocks, order, &self.rpo);
        let reach = |l: &Self, q: usize| l.block[q].is_some();
        let mut headers: Vec<usize> = self.counters.keys().copied().collect();
        headers.sort_unstable();
        for h in headers {
            let back: Vec<usize> = p.blocks[h]
                .preds
                .iter()
                .copied()
                .filter(|&q| reach(self, q) && self.rpo[h] <= self.rpo[q])
                .collect();
            let jumps: Vec<usize> = back
                .iter()
                .copied()
                .filter(|&q| matches!(self.x.st.exits[q], LaneExit::Jump(t) if t == h))
                .collect();
            let Some(&first) = jumps.first() else {
                continue;
            };
            // The loop: what reaches a latch without passing the header.
            let mut body = HashSet::from([h]);
            let mut todo = back.clone();
            while let Some(q) = todo.pop() {
                if body.insert(q) {
                    todo.extend(p.blocks[q].preds.iter().copied().filter(|&r| reach(self, r)));
                }
            }
            let dominates = |d: usize, mut q: usize| loop {
                if q == d {
                    break true;
                }
                if idom[q] == q || idom[q] == usize::MAX {
                    break false;
                }
                q = idom[q];
            };
            // From the latch up to the header, the first block that every
            // latch passes and that branches out of the loop.
            let mut d = first;
            let found = loop {
                if let LaneExit::Branch {
                    taken, not_taken, ..
                } = self.x.st.exits[d]
                {
                    let out = [taken, not_taken].map(|t| !body.contains(&t));
                    let ok = taken != h
                        && not_taken != h
                        && out[0] != out[1]
                        && !self.x.st.wide.contains(&d)
                        && !self.exit_caps.contains_key(&d)
                        && jumps.iter().all(|&j| dominates(d, j));
                    if ok {
                        break Some((d, if out[0] { taken } else { not_taken }));
                    }
                }
                if d == h || idom[d] == d || idom[d] == usize::MAX {
                    break None;
                }
                d = idom[d];
            };
            if let Some((d, out)) = found {
                self.exit_caps.insert(d, (h, out));
            }
        }
    }

    /// Whether loop `h`'s count, with this iteration, compares with the
    /// limit by `p` (see [`Self::count_iteration`]).
    fn limit_test(&mut self, h: usize, p: u8) -> V {
        let c = self.cur;
        let (phi, _) = self.counters[&h];
        let one = self.s.m.i32(1);
        let next = self.s.m.bin(c, Bin::Add, phi, one);
        self.s.m.tag(next, Tag::Counter);
        let limit = self.loop_cap();
        let limit = self.s.m.i32(limit);
        let t = self.s.m.cmp(c, p, next, limit);
        self.s.m.tag(t, Tag::Counter);
        t
    }

    /// A forward edge into loop header `to` (from DXIL block `via`) starts
    /// its count at 0.
    fn enter_loop(&mut self, _from: usize, to: usize, via: usize) {
        if let Some((_, incoming)) = self.counters.get_mut(&to) {
            let z = self.s.m.i32(0);
            incoming.push((z, via));
        }
    }

    /// A back edge to header `to` (a back edge keeps its block, no
    /// critical-edge block): the count goes up; the result compares it with
    /// [`LOOP_LIMIT`] by `p` (below: go on; at or above: stop).
    fn count_iteration(&mut self, to: usize, p: u8) -> V {
        let c = self.cur;
        let next = self.count_on(to);
        let limit = self.loop_cap();
        let limit = self.s.m.i32(limit);
        let over = self.s.m.cmp(c, p, next, limit);
        self.s.m.tag(over, Tag::Counter);
        over
    }

    /// A back edge to header `to`: the count goes up by one.
    fn count_on(&mut self, to: usize) -> V {
        let c = self.cur;
        let (phi, _) = self.counters[&to];
        let one = self.s.m.i32(1);
        let next = self.s.m.bin(c, Bin::Add, phi, one);
        self.s.m.tag(phi, Tag::Counter);
        self.s.m.tag(next, Tag::Counter);
        self.counters
            .get_mut(&to)
            .expect("header")
            .1
            .push((next, c));
        next
    }

    /// This stage's iteration limit.
    fn loop_cap(&self) -> u32 {
        // Per stage unless the switch names one: a loop that never meets its
        // exit (a count read from a buffer the host has not got yet, say)
        // runs to the limit in every lane. A million iterations a pixel
        // hung the GPU for seconds a draw until Windows reset it
        // (PS_Textured_Eight, 2026-11-24, run 12).
        // shortcut: a pixel loop past 128 iterations, a vertex or mesh loop
        // past 256 or a compute loop past 4,096 is cut short. (They were
        // 1,024, 4,096 and 65,536: the opening cutscene then lost the card
        // 14-25 frames in, in a minimap or shadow mesh draw; with every
        // loop cut at 64 it ran 90 frames. Raise them again once shaders
        // stop reading data that is not there yet.)
        match super::loop_limit() {
            LOOP_LIMIT if self.s.pixel => 1 << 7,
            LOOP_LIMIT if self.s.mesh.is_some() || self.s.threads.is_none() => 1 << 8,
            LOOP_LIMIT => 1 << 12,
            named => named,
        }
    }

    /// The block a lane stopped by [`LOOP_LIMIT`] leaves through.
    fn abort_block(&mut self) -> usize {
        if let Some(a) = self.abort {
            return a;
        }
        let a = self.s.m.new_block();
        if self.s.pixel {
            let t = self.s.m.bool(true);
            self.s
                .op(a, "discard", Attr::NoUnwind, self.s.t.void, 82, &[t]);
        }
        self.pair_leave(a);
        self.s.m.terminate(a, Term::Ret);
        self.abort = Some(a);
        a
    }

    /// The DXIL block a branch from IR block `from` to `to` goes to.
    fn edge(&mut self, from: usize, to: usize) -> usize {
        let target = self.block[to].expect("reachable");
        let preds = self.x.p.blocks[to]
            .preds
            .iter()
            .filter(|&&q| self.block[q].is_some())
            .count();
        // Back edges stay as they are: the exiting block is the latch.
        if preds < 2 || self.rpo[to] <= self.rpo[from] {
            return target;
        }
        let e = self.s.m.new_block();
        self.s.m.terminate(e, Term::Br(target));
        self.edges.insert((from, to), e);
        e
    }

    fn fill_phis(&mut self) -> Result<(), Stop> {
        let p = self.x.p;
        // Lane-mask joins first (what an edge brings may ask for more joins,
        // of masks and of numbers): each edge's mask as the structure
        // tracked it, a constant or a scalar-built one included.
        let st = self.x.st;
        while let Some((v, b, i)) = self.pending_masks.pop() {
            let phi = &p.blocks[b].phis[i];
            let offset = p.blocks[b].offset;
            let args = st
                .phi_masks
                .get(&phi.value)
                .ok_or_else(|| unsupported(offset, "a lane-mask join of an untracked mask"))?;
            let mut incoming = Vec::new();
            for (n, &q) in p.blocks[b].preds.iter().enumerate() {
                if self.rq.by_header.contains_key(&b) && self.rq.skipped_blocks.contains(&q) {
                    continue;
                }
                let Some(qb) = self.tail[q] else { continue };
                let qb = self.edges.get(&(q, b)).copied().unwrap_or(qb);
                let x = self.boolean(args[n], qb).map_err(|w| unsupported(offset, w))?;
                incoming.push((x, qb));
            }
            self.s.m.set_phi(v, incoming);
        }
        // A join that only another join reads is read wherever that one is.
        // Always compute the transitive `live_phis` closure so valid incoming
        // values (lazy root constants in `self.params`, `lazy_barycentric`,
        // `mask_dword`, `scc_some`) and retryable `FIRST_HALF` interpolations
        // are never silently zeroed through multi-hop joins in default mode.
        //
        // shortcut: rejecting non-retryable `Val::Missing` across transitive
        // joins stays gated behind `VICTORY_STRICT_JOINS=1` (non-`"0"`): ~40
        // historical programs stop by name under strict mode; until those
        // missing ops are lowered they keep drawing with the fallback zero.
        let strict = strict_joins();
        let mut live_phis = self.read_phis.clone();
        let mut work: Vec<Value> = live_phis.iter().copied().collect();
        while let Some(v) = work.pop() {
            let Some(&(b, i)) = self.phi_at.get(&v) else {
                continue;
            };
            for &a in &p.blocks[b].phis[i].args {
                if self.phi_at.contains_key(&a) && live_phis.insert(a) {
                    work.push(a);
                }
            }
        }
        let first_half_pairs = FIRST_HALF_PAIRS.get();
        for (v, b, i) in std::mem::take(&mut self.data_phis) {
            let phi = &p.blocks[b].phis[i];
            let bit = phi.reg == Reg::Scc;
            let is_live = live_phis.contains(&phi.value);
            let reject_missing = if strict {
                is_live
            } else {
                self.read_phis.contains(&phi.value)
            };
            // A join of numbers with dead registers (`dead`): the paths that bring those
            // never read the result, so they bring zero. Not for a join that is itself a
            // lane mask (a ballot gives that one as data).
            let st = self.x.st;
            let numbers = !bit
                && !st.masks.contains_key(&phi.value)
                && !st.highs.contains_key(&phi.value)
                && phi
                    .args
                    .iter()
                    .any(|a| matches!(self.vals.get(a), Some(Val::I32(_))));
            let mut incoming = Vec::new();
            for (n, &q) in p.blocks[b].preds.iter().enumerate() {
                if self.rq.by_header.contains_key(&b) && self.rq.skipped_blocks.contains(&q) {
                    continue;
                }
                let Some(qb) = self.tail[q] else { continue };
                let qb = self.edges.get(&(q, b)).copied().unwrap_or(qb);
                let arg = phi.args[n];
                if is_live && !self.vals.contains_key(&arg) {
                    let _ = self.lazy_barycentric(arg);
                    // A root parameter nothing read before the join (user
                    // data is loaded on first use, in the entry block).
                    if !self.vals.contains_key(&arg)
                        && let Some(&(param, dword)) = self.params.get(&arg)
                    {
                        let val = self.user(param, dword);
                        self.vals.insert(arg, val);
                    }
                }
                let x = match (self.vals.get(&arg).copied(), bit) {
                    (Some(Val::I32(x)), false) | (Some(Val::Bit(x)), true) => x,
                    (Some(Val::Missing(_)) | None, false)
                        if numbers && self.dead(arg, &mut Vec::new()) =>
                    {
                        self.s.m.i32(0)
                    }
                    // A lane mask joined with numbers (a traversal that keeps its lanes' masks on
                    // a stack with its node numbers): the mask comes as the number it is, the
                    // ballot of its lanes where it is written.
                    (Some(Val::Missing(_)) | None, false)
                        if is_live
                            && self.mask_data == MaskData::Console
                            && (st.masks.contains_key(&arg) || st.highs.contains_key(&arg)) =>
                    {
                        match self.mask_dword(arg) {
                            Ok(x) => x,
                            Err(why) => return Err(Stop::Retry(phi.value, why)),
                        }
                    }
                    // SCC of a mask operation ("some lane is left") joined with a scalar test:
                    // the compiler branches around code that sets SCC and tests SCC after it,
                    // the skip bringing "no lane" along. As data it is "some lane of the wave
                    // has the bit" - right only if the wave took that skip together, as the
                    // console does: a lane that skipped alone would bring "some lane" where the
                    // console has the skipped code's SCC. So the branch must be one the wave
                    // takes together; else its region is named for `emit`'s retry to widen it.
                    (Some(Val::Missing(_)) | None, true)
                        if is_live
                            && self.mask_data == MaskData::Console
                            && st.scc_some.contains_key(&arg) =>
                    {
                        let per_lane = (!st.wide.contains(&q) || st.host_wide.contains(&q))
                            && matches!(st.exits[q], LaneExit::Branch { when, .. }
                                if !st.bools.support(when).iter().all(|a| matches!(a, Atom::Uniform(_))));
                        if per_lane {
                            for &other in p.blocks[b].preds.iter().filter(|&&o| o != q) {
                                need(other);
                            }
                            return Err(Stop::Retry(phi.value, LANE_MASK));
                        }
                        match self.scc_some(arg) {
                            Ok(x) => x,
                            Err(why) => return Err(Stop::Retry(phi.value, why)),
                        }
                    }
                    (Some(Val::Missing(why)), _)
                        if is_live && !first_half_pairs && why == FIRST_HALF =>
                    {
                        return Err(Stop::Retry(phi.value, why));
                    }
                    (Some(Val::Bit(_)), false) if reject_missing => {
                        return Err(Stop::Retry(phi.value, "an SCC joined with SGPR values"));
                    }
                    (Some(Val::Missing(why)), _) if reject_missing => {
                        return Err(Stop::Retry(phi.value, why));
                    }
                    _ if reject_missing => {
                        return Err(Stop::Retry(phi.value, "a join of mismatched values"));
                    }
                    _ if bit => self.s.m.bool(false),
                    _ => self.s.m.i32(0),
                };
                incoming.push((x, qb));
            }
            self.s.m.set_phi(v, incoming);
        }
        let mut merge_hit_phis = std::mem::take(&mut self.rq_merge_hit_phis);
        for (midx, phi_v) in std::mem::take(&mut self.rq_merge_phis) {
            let mq = &self.rq.merged_queries[midx];
            let b = mq.merge_block;
            let hit_phi = merge_hit_phis.remove(&midx);
            let mut incoming = Vec::new();
            let mut hit_incoming = Vec::new();
            let k_false = self.s.m.bool(false);
            for (n, &q) in p.blocks[b].preds.iter().enumerate() {
                if self.rq.by_header.contains_key(&b) && self.rq.skipped_blocks.contains(&q) {
                    continue;
                }
                let Some(qb) = self.tail[q] else { continue };
                let qb = self.edges.get(&(q, b)).copied().unwrap_or(qb);
                let tag = mq.pred_query[n].map_or(u32::MAX, |qi| qi as u32);
                incoming.push((self.s.m.i32(tag), qb));
                if hit_phi.is_some() {
                    let hv = match mq.pred_query[n] {
                        Some(qi) => self.rq_committed_hit[&qi].1,
                        None => k_false,
                    };
                    hit_incoming.push((hv, qb));
                }
            }
            self.s.m.set_phi(phi_v, incoming);
            if let Some(hv_phi) = hit_phi {
                self.s.m.set_phi(hv_phi, hit_incoming);
            }
        }
        for (phi, incoming) in std::mem::take(&mut self.counters).into_values() {
            self.s.m.set_phi(phi, incoming);
        }
        Ok(())
    }
}

/// The DXIL interpolation mode of a kind of barycentrics (none for the
/// pull model).
fn interp_mode(kind: Barycentric) -> Option<u8> {
    Some(match kind {
        Barycentric::PerspectiveCenter => 2,
        Barycentric::PerspectiveCentroid => 3,
        Barycentric::PerspectiveSample => 6,
        Barycentric::LinearCenter => 4,
        Barycentric::LinearCentroid => 5,
        Barycentric::LinearSample => 7,
        Barycentric::PerspectivePullModel => return None,
    })
}

/// Parses `VICTORY_STRICT_JOINS` (`"0"` disables; any other non-empty value enables).
fn parse_strict_joins(raw: Option<&std::ffi::OsStr>) -> bool {
    raw.is_some_and(|v| !v.is_empty() && v != "0")
}

fn strict_joins() -> bool {
    static STRICT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *STRICT.get_or_init(|| parse_strict_joins(std::env::var_os("VICTORY_STRICT_JOINS").as_deref()))
}

#[cfg(test)]
#[path = "../../tests/unit/emit/lower.rs"]
mod tests;
