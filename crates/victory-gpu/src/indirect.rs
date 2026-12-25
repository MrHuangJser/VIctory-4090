//! Indirect execution's arguments, bounded before the GPU reads them. The
//! title's own compute passes write most of them; a pass we drop or
//! translate wrongly leaves whatever the memory held, and a draw of four
//! billion vertices or a dispatch past the host's limits runs until the
//! host resets the display driver. So active records are copied and clamped
//! on the GPU into a device-local scratch buffer, just before execution, by a
//! compute shader of ours (HLSL compiled by the system's compiler; a 5.1
//! shader with its root signature inside), leaving the title's argument and
//! count buffers untouched.
//!
//! The scratch buffer is left readable as indirect arguments after a clamp
//! and stays so until the next clamp into it, which moves it straight back
//! to unordered access; it goes back to the common state once, when the
//! list closes. The executions that read it record no barrier of their
//! own, so draws that read records clamped together (`crate::draw`'s
//! windows) follow each other with nothing between them. Before, each
//! execution was followed by a move of the scratch buffer back to the
//! common state, which drivers may treat as a full wait.
//!
//! The executions of one record without a count buffer (all the title's)
//! are clamped in batches ([`batch`], `VICTORY_INDIRECT_BATCH`): the rest of
//! this is for the others.
//!
//! When a count buffer is given, threads at or past `min(max, count)` return
//! immediately without charging the list's budget or reading uninitialized
//! tail slots. Each list has a budget (2^27 vertex instances or threads,
//! groups counted as 64 threads, mesh groups as 128): active records past it
//! run empty, saturating without 32-bit wraparound so a list of thousands of
//! garbage records cannot run for seconds either.
//!
//! shortcut: the bounds (below 2^23 vertices an instance, 2^26 vertex instances, 65,535
//! groups per dimension, in x 2^20 ([`widest`]), and 2^20 per dispatch, one-dimensional mesh
//! dispatches, the budget) cut legitimate work beyond them; raise them if
//! the title needs more.

#[cfg(test)]
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
#[cfg(test)]
use windows::Win32::Graphics::Direct3D::ID3DBlob;
use windows::Win32::Graphics::Direct3D12::*;
use windows::core::Interface;
#[cfg(test)]
use windows::core::s;

use crate::host::{HostList, host, transition};

pub(crate) mod batch;

/// D3D12 per-dimension dispatch group limit (`D3D12_CS_DISPATCH_MAX_THREAD_GROUPS_PER_DIMENSION`).
pub(crate) const MAX_DISPATCH_X: u32 = 65_535;
/// Number of consecutive X segments emitted when splitting a wide (`> 65,535`)
/// compute dispatch via `victory_shader::emit::USER_GROUP_BASE` (`6 * 65,535 = 393,210`).
pub(crate) const DISPATCH_SPLIT_SEGMENTS: usize = 6;
/// Maximum X group count covered by a 6-segment split dispatch.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const DISPATCH_SPLIT_MAX_X: u32 = MAX_DISPATCH_X * DISPATCH_SPLIT_SEGMENTS as u32;
/// Byte stride per indirect split-dispatch segment (`[group_base, gx, gy, gz]`).
pub(crate) const DISPATCH_SPLIT_STRIDE: u32 = 16;
/// Indirect clamp `kind` for 6-segment wide dispatch splitting.
pub(crate) const SPLIT_DISPATCH_KIND: u32 = 11;

/// Returns the user-data root-constant dword index carrying
/// [`victory_shader::emit::USER_GROUP_BASE`], if the shader declares it.
#[allow(dead_code)]
pub(crate) fn user_group_base_dword(user_data: &[victory_shader::emit::UserData]) -> Option<u32> {
    user_data
        .iter()
        .find(|u| u.root == victory_shader::RootType::Other(victory_shader::emit::USER_GROUP_BASE))
        .map(|u| u.index)
}

/// Splits `(gx, gy, gz)` into [`DISPATCH_SPLIT_SEGMENTS`] contiguous,
/// non-overlapping `(group_base_x, seg_x, seg_y, seg_z)` segments whose
/// `seg_x <= 65,535`. Unused tail segments have `seg_x = seg_y = seg_z = 0`.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn split_dispatch_x(gx: u32, gy: u32, gz: u32) -> [(u32, u32, u32, u32); DISPATCH_SPLIT_SEGMENTS] {
    let clamped_x = gx.min(DISPATCH_SPLIT_MAX_X);
    let clamped_y = gy.min(MAX_DISPATCH_X);
    let clamped_z = gz.min(MAX_DISPATCH_X);
    let mut out = [(0u32, 0u32, 0u32, 0u32); DISPATCH_SPLIT_SEGMENTS];
    for (seg, slot) in out.iter_mut().enumerate() {
        let base = seg as u32 * MAX_DISPATCH_X;
        let rem = clamped_x.saturating_sub(base);
        let sx = rem.min(MAX_DISPATCH_X);
        *slot = if sx > 0 && clamped_y > 0 && clamped_z > 0 {
            (base, sx, clamped_y, clamped_z)
        } else {
            (base, 0, 0, 0)
        };
    }
    out
}

/// Creates a 16-byte stride indirect `ID3D12CommandSignature` that writes one
/// 32-bit root constant (`USER_GROUP_BASE` at `(root_param, base_dword)`) and
/// executes `Dispatch` for each of the 6 split segments in one `ExecuteIndirect`.
pub(crate) fn split_dispatch_signature(
    device: &ID3D12Device,
    root: &ID3D12RootSignature,
    root_param: u32,
    base_dword: u32,
) -> windows::core::Result<ID3D12CommandSignature> {
    let args = [
        D3D12_INDIRECT_ARGUMENT_DESC {
            Type: D3D12_INDIRECT_ARGUMENT_TYPE_CONSTANT,
            Anonymous: D3D12_INDIRECT_ARGUMENT_DESC_0 {
                Constant: D3D12_INDIRECT_ARGUMENT_DESC_0_1 {
                    RootParameterIndex: root_param,
                    DestOffsetIn32BitValues: base_dword,
                    Num32BitValuesToSet: 1,
                },
            },
        },
        D3D12_INDIRECT_ARGUMENT_DESC {
            Type: D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH,
            Anonymous: D3D12_INDIRECT_ARGUMENT_DESC_0::default(),
        },
    ];
    let desc = D3D12_COMMAND_SIGNATURE_DESC {
        ByteStride: DISPATCH_SPLIT_STRIDE,
        NumArgumentDescs: args.len() as u32,
        pArgumentDescs: args.as_ptr(),
        NodeMask: 0,
    };
    let mut sig: Option<ID3D12CommandSignature> = None;
    // SAFETY: `desc` points to `args` on the stack; `root` is a live root signature.
    unsafe { device.CreateCommandSignature(&desc, root, &mut sig)? };
    sig.ok_or_else(windows::core::Error::empty)
}

const SOURCE: &str = r#"
#define RS "RootConstants(num32BitConstants=6, b0), SRV(t0), SRV(t1), UAV(u0), UAV(u1)"
cbuffer Record : register(b0) {
    uint kind;
    uint stride;
    uint records;
    uint args_offset;
    // Bit 0: a count buffer bounds the records. Bit 1: the records are a
    // window clamped ahead of their draws: one that asks for more than can
    // run is left empty and costs nothing.
    uint has_count;
    uint count_offset;
};
ByteAddressBuffer src_args : register(t0);
ByteAddressBuffer count_buf : register(t1);
RWByteAddressBuffer dst_args : register(u0);
// The list's work so far (vertex instances, threads): past the budget,
// records run empty.
RWByteAddressBuffer budget : register(u1);
static const uint BUDGET = 1u << 27;
// The vertices or indices an instance from which a draw record runs empty.
static const uint MOST_DRAW = 1u << 23;
// Groups of one dispatch; more run empty.
static const uint GROUPS = 1u << 20;
// Each group charges the budget once: the costs of its records go here,
// one thread charges their sum, saturating as each record would in lane
// order, and every thread then reads whether its own record fitted. A
// compare and swap per record, 64 threads racing for one word, cost a
// round for each record of a window, and in memory the CPU maps (where the
// budget was, and is with VICTORY_INDIRECT_CARD_BUDGET=0) every atomic
// crosses the bus on a card of its own.
groupshared uint costs[64];
groupshared uint fits[64];
groupshared uint largest_asked;
groupshared uint all_asked;
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID, uint gi : SV_GroupIndex) {
    uint eff_count = records;
    bool ahead = (has_count & 2u) != 0;
    if ((has_count & 1u) != 0) {
        eff_count = min(eff_count, count_buf.Load(count_offset));
    }
    // Threads past the records take part in the group's charge (cost 0)
    // and store nothing.
    bool active = id.x < eff_count;
    uint src_at = args_offset + id.x * stride;
    uint dst_at = id.x * stride;
    uint cost = 0;
    uint asked = 0;
    uint2 draw_counts = uint2(0, 0);
    uint3 groups = uint3(0, 0, 0);
    if (gi == 0) {
        largest_asked = 0;
        all_asked = 0;
    }
    if (active && kind <= 1) {
        // Draws: vertex or index count, then instances.
        uint2 want = src_args.Load2(src_at);
        if (ahead && (want.x > (1u << 24) || want.y > (1u << 24))) {
            want = uint2(0, 0);
        }
        // A record of MOST_DRAW vertices or indices an instance, or more, is
        // no draw of the title's (a slot it has not filled): it runs empty
        // and charges nothing (victory-fork f85101b6, its window checker
        // found 90 of 2^24 vertices in one list).
        if (want.x >= MOST_DRAW) {
            want = uint2(0, 0);
        }
        uint count = want.x;
        uint instances = min(want.y, (1u << 26) / max(count, 1u));
        cost = count * instances;
        draw_counts = uint2(count, instances);
    } else if (active && kind == 2) {
        uint3 g = src_args.Load3(src_at);
        // Up to WIDEST groups in x run as asked (`widest`).
        g = min(g, uint3(g.x <= WIDEST ? WIDEST : 65535u, 65535u, 65535u));
        // x * y fits 32 bits where it is looked at; the whole count may not.
        if ((g.y != 0 && g.x > GROUPS / g.y) || (g.z != 0 && g.x * g.y > GROUPS / g.z)) {
            g = uint3(0, 0, 0);
        }
        cost = g.x * g.y * g.z * 64u;
        groups = g;
    } else if (active && kind == 11u) {
        uint3 g = src_args.Load3(src_at);
        g = min(g, uint3(6u * 65535u, 65535u, 65535u));
        if ((g.y != 0 && g.x > GROUPS / g.y) || (g.z != 0 && g.x * g.y > GROUPS / g.z)) {
            g = uint3(0, 0, 0);
        }
        cost = g.x * g.y * g.z * 64u;
        groups = g;
    } else if (active) {
        // The console supplies only X for mesh dispatches. Unfilled slots can have X above 65535.
        uint x = src_args.Load(src_at);
        if (x <= 65535u) {
            asked = x;
            cost = x * 128u;
            groups = uint3(x, 1u, 1u);
        }
    }
    costs[gi] = cost;
    GroupMemoryBarrierWithGroupSync();
#if STATS
    if (active && kind == 10u) {
        // Diagnostics, in the budget buffer's next words (below): the
        // largest group count a mesh record asked for, and the groups
        // asked in all.
        uint was;
        InterlockedMax(largest_asked, asked, was);
        InterlockedAdd(all_asked, min(asked, 1u << 24), was);
    }
#endif
    // The group's own records: none for a group past a count buffer's
    // count (an execution may ask for thousands and count a few), which
    // touches the budget not at all, as its threads did not before.
    uint first = id.x - gi;
    uint n = eff_count > first ? min(64u, eff_count - first) : 0u;
    if (gi == 0 && n > 0) {
        // What the records charge, from `before` on, in lane order: a
        // record that does not fit whole runs empty and takes the rest
        // (`rest`).
        // Only the group's own records are walked (one, clamped alone).
        uint before;
        budget.InterlockedOr(0, 0, before);
        [allow_uav_condition]
        while (before < BUDGET) {
            uint next = before;
            for (uint j = 0; j < n; j++) {
                uint c = costs[j];
                if (c > 0 && next < BUDGET) {
                    next = (BUDGET - next < c) ? (REST ? BUDGET : next) : (next + c);
                }
            }
            if (next == before) break;
            uint prev;
            budget.InterlockedCompareExchange(0, before, next, prev);
            if (prev == before) break;
            before = prev;
        }
        uint at = before;
#if STATS
        uint refused = 0;
        uint biggest = 0;
#endif
        for (uint k = 0; k < n; k++) {
            uint c = costs[k];
            uint fit = 1;
            if (c > 0) {
                fit = (at < BUDGET && BUDGET - at >= c) ? 1u : 0u;
                at = (at >= BUDGET || BUDGET - at < c) ? (REST ? BUDGET : at) : (at + c);
#if STATS
                refused += 1 - fit;
                biggest = max(biggest, c);
#endif
            }
            fits[k] = fit;
        }
#if STATS
        // Diagnostics: the records that run empty for want of budget, and
        // the largest cost there was (small ones are not told).
        uint told;
        if (refused > 0) {
            budget.InterlockedAdd(12, refused, told);
        }
        if (biggest >= (1u << 22)) {
            budget.InterlockedMax(16, biggest, told);
        }
#endif
    }
    GroupMemoryBarrierWithGroupSync();
#if STATS
    if (gi == 0 && kind == 10u && n > 0) {
        uint was;
        budget.InterlockedMax(4, largest_asked, was);
        budget.InterlockedAdd(8, all_asked, was);
    }
#endif
    if (!active) {
        return;
    }
    bool over = fits[gi] == 0;
    if (kind <= 1) {
        if (over) {
            draw_counts = uint2(0, 0);
        }
        dst_args.Store2(dst_at, draw_counts);
        for (uint off = 8; off < stride; off += 4) {
            dst_args.Store(dst_at + off, src_args.Load(src_at + off));
        }
    } else if (kind == 11u) {
        if (over) {
            groups = uint3(0, 0, 0);
        }
        uint seg_base_off = id.x * 96u;
        for (uint seg = 0u; seg < 6u; seg++) {
            uint base = seg * 65535u;
            uint sx = (groups.x > base) ? min(groups.x - base, 65535u) : 0u;
            uint sy = (sx > 0u) ? groups.y : 0u;
            uint sz = (sx > 0u) ? groups.z : 0u;
            dst_args.Store4(seg_base_off + seg * 16u, uint4(base, sx, sy, sz));
        }
    } else {
        if (over) {
            groups = uint3(0, 0, 0);
        }
        dst_args.Store3(dst_at, groups);
        for (uint off = 12; off < stride; off += 4) {
            dst_args.Store(dst_at + off, src_args.Load(src_at + off));
        }
    }
}
"#;

struct Clamp {
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
}

// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Clamp {}
// SAFETY: as above.
unsafe impl Sync for Clamp {}

/// Made at the first ask; an indirect execution is dropped if the host refuses it.
fn clamp() -> Option<&'static Clamp> {
    static CLAMP: std::sync::OnceLock<Option<Clamp>> = std::sync::OnceLock::new();
    CLAMP
        .get_or_init(|| match make() {
            Ok(c) => Some(c),
            Err(e) => {
                tracing::warn!(error = %e, "no argument clamp: indirect execution dropped");
                None
            }
        })
        .as_ref()
}

fn make() -> windows::core::Result<Clamp> {
    let device = &host().ok_or_else(windows::core::Error::empty)?.device;
    make_for(device)
}

fn make_for(device: &ID3D12Device) -> windows::core::Result<Clamp> {
    make_from(device, SOURCE)
}

/// The most groups in x that an indirect dispatch runs as the title asks:
/// 65,535 is the most D3D12 names for a dispatch, 2^20 ([`SOURCE`]'s GROUPS)
/// what is bounded here anyway (`VICTORY_INDIRECT_WIDE=0`: 65,535; a record
/// that asks for more still runs 65,535).
///
/// The title's tile lists are dispatches of one group per tile, and two of
/// them are classes of the picture's 8x4 tiles, 115,200 in all at
/// 2560x1440: in a captured frame 67,440 and 47,760 (the program
/// 2dc364df5d3278b8 and 940c2635dc1312f4). Cut to 65,535 the first list lost
/// its last 1,905 tiles, the lowest of the picture. The console runs what it
/// is asked (its dispatch counts are 32 bits), and so does an AMD card, whose
/// dispatch packets and group numbers are the same; D3D12 does not look at
/// indirect counts.
///
/// An NVIDIA card runs them too (`card_runs_wide_indirect_dispatches` on an
/// RTX 5090: every group of 67,440, 115,200 and 2^20, each under its own
/// number). There the cut cost more than the lowest tiles: with the scene at
/// 3840x2160 (DLAA) the two lists hold 259,200 tiles, at most 131,070 of them
/// ran, and the tiles left out kept an earlier frame's light: streaks and
/// blocks across faces wherever something moved. Other cards stay at 65,535
/// unless `VICTORY_INDIRECT_WIDE=force`.
fn widest_for(wide_card: bool, asked: Option<&str>) -> u32 {
    let forced = asked == Some("force");
    let on = asked != Some("0");
    if forced || (wide_card && on) { 1 << 20 } else { MAX_DISPATCH_X }
}

fn widest(wide_card: bool) -> u32 {
    let asked = std::env::var("VICTORY_INDIRECT_WIDE").ok();
    widest_for(wide_card, asked.as_deref())
}

/// Pure predicate for whether indirect `Dispatch` requires 6-segment
/// `USER_GROUP_BASE` splitting (`widest <= 65,535`, i.e., non-wide adapters
/// or explicit `VICTORY_INDIRECT_WIDE=0`).
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn needs_indirect_split(wide_card: bool, asked: Option<&str>) -> bool {
    widest_for(wide_card, asked) <= MAX_DISPATCH_X
}

/// Whether the active host GPU requires 6-segment `SPLIT_DISPATCH_KIND`
/// splitting for wide indirect compute dispatches (`false` on NVIDIA / AMD
/// wide cards with default `VICTORY_INDIRECT_WIDE`, preserving single-segment
/// hardware indirect dispatch coalescing).
pub(crate) fn split_indirect_dispatch() -> bool {
    static SPLIT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *SPLIT.get_or_init(|| {
        let wide = host().is_some_and(|h| wide_card(&h.device));
        widest(wide) <= MAX_DISPATCH_X
    })
}

/// The vendor of `device`'s card (PCI id), if the system tells.
fn vendor(device: &ID3D12Device) -> Option<u32> {
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory2, DXGI_CREATE_FACTORY_FLAGS, IDXGIAdapter1, IDXGIFactory4};
    // SAFETY: plain queries.
    unsafe {
        CreateDXGIFactory2::<IDXGIFactory4>(DXGI_CREATE_FACTORY_FLAGS(0))
            .and_then(|f| f.EnumAdapterByLuid::<IDXGIAdapter1>(device.GetAdapterLuid()))
            .and_then(|a| a.GetDesc1())
            .ok()
            .map(|d| d.VendorId)
    }
}

/// Whether `device` is an AMD card's.
pub(crate) fn amd(device: &ID3D12Device) -> bool {
    vendor(device) == Some(0x1002)
}

/// Whether `device` is an NVIDIA card's (`VendorId == 0x10DE`).
pub(crate) fn nvidia(device: &ID3D12Device) -> bool {
    vendor(device) == Some(0x10de)
}

/// Whether `device`'s card runs indirect dispatches of more than 65,535
/// groups in x as asked ([`widest`]): AMD's and NVIDIA's.
fn wide_card(device: &ID3D12Device) -> bool {
    matches!(vendor(device), Some(0x1002 | 0x10de))
}

/// Whether a record that does not fit in what is left of its list's budget
/// takes the rest, so that every record after it runs empty too
/// (`VICTORY_INDIRECT_REST=1`; off by default so one oversized record takes
/// nothing and later valid draws still run).
fn rest() -> u32 {
    u32::from(std::env::var("VICTORY_INDIRECT_REST").is_ok_and(|v| v == "1"))
}

/// The clamp compiled from `source` (ours, or in the benchmark the one it
/// replaced).
fn make_from(device: &ID3D12Device, source: &str) -> windows::core::Result<Clamp> {
    let source = &format!(
        "#define WIDEST {}u\n#define REST {}\n#define STATS {}\n{source}",
        widest(wide_card(device)),
        rest(),
        u32::from(HostList::indirect_stats()),
    );
    // SM 6.0 wave intrinsics (`batch::SOURCE`) compile directly via DXC `cs_6_0`;
    // legacy single-record `SOURCE` tries system `cs_5_1`, falling back to DXC.
    let code = if source.contains("Wave") {
        crate::hlsl::compile_compute_sm6("batch_clamp", source)
    } else {
        crate::hlsl::compile_compute("clamp", source)
    }
    .inspect_err(|e| tracing::warn!(error = %e, "argument clamp: no compiler took it"))?;
    // SAFETY: the code's own bytes; the root signature is inside the shader.
    unsafe {
        let bytes = code.as_slice();
        let root: ID3D12RootSignature = device.CreateRootSignature(0, bytes)?;
        let pso = device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::transmute_copy(&root),
            CS: D3D12_SHADER_BYTECODE {
                pShaderBytecode: bytes.as_ptr().cast(),
                BytecodeLength: bytes.len(),
            },
            ..Default::default()
        })?;
        #[cfg(feature = "diagnostics")]
        crate::host::name(&pso, || crate::replay::play::CLAMP.into());
        Ok(Clamp { root, pso })
    }
}

/// Minimum record byte stride for a supported PC indirect argument `kind`.
fn min_stride(kind: u32) -> Option<u32> {
    match kind {
        0 => Some(16),
        1 => Some(20),
        2 | 10 | SPLIT_DISPATCH_KIND => Some(12),
        _ => None,
    }
}

/// Validates record alignment and returns the scratch byte size `stride * records`
/// (or `96 * records` for [`SPLIT_DISPATCH_KIND`], 6 segments of 16 bytes each).
fn validate_layout(
    (kind, stride, records): (u32, u32, u32),
    src_offset: u64,
    count_offset: Option<u64>,
) -> Option<u64> {
    let min = min_stride(kind)?;
    if stride < min || !stride.is_multiple_of(4) || !src_offset.is_multiple_of(4) {
        return None;
    }
    if count_offset.is_some_and(|off| !off.is_multiple_of(4)) {
        return None;
    }
    let out_stride = if kind == SPLIT_DISPATCH_KIND {
        DISPATCH_SPLIT_STRIDE * DISPATCH_SPLIT_SEGMENTS as u32
    } else {
        stride
    };
    let bytes = u64::from(out_stride).checked_mul(u64::from(records))?;
    (bytes <= u64::from(u32::MAX)).then_some(bytes)
}

/// Records, in `list`, the non-destructive clamp of up to `records` records of
/// `kind` (PC argument numbering) `stride` bytes apart from `src` (and bounded
/// by the 32-bit count in `count` when given) into a device-local scratch
/// buffer, at offset `0`. The scratch buffer is left in `INDIRECT_ARGUMENT`
/// until the next clamp into it: executions read it with no barrier of
/// their own. Replaces the list's compute root signature and pipeline
/// (callers bind theirs after). Waits for every earlier shader write
/// first only if `wait` (`crate::draw::State::wait_needed`). `None` if the
/// clamp or alignment is not available.
pub(crate) fn bound(
    list: &HostList,
    src: (&ID3D12Resource, u64),
    count: Option<(&ID3D12Resource, u64)>,
    spec: (u32, u32, u32),
    wait: bool,
) -> Option<ID3D12Resource> {
    bound_inner(list, src, count, spec, false, wait, None)
}

/// [`bound`] using per-buffer Enhanced Barrier synchronization info from the caller.
pub(crate) fn bound_synced(
    list: &HostList,
    src: (&ID3D12Resource, u64),
    count: Option<(&ID3D12Resource, u64)>,
    spec: (u32, u32, u32),
    unsynced: &[&ID3D12Resource],
    source_sync_before: D3D12_BARRIER_SYNC,
) -> Option<ID3D12Resource> {
    bound_inner(list, src, count, spec, false, !unsynced.is_empty(), Some((unsynced, source_sync_before)))
}

/// [`bound`] for a window of records clamped ahead of the draws that will
/// read them (`crate::draw`'s windows; no count buffer). The records past
/// the ones the title filled are whatever the buffer holds, and each
/// record clamped charges the list's budget when it is clamped: a slot of
/// all ones, clamped to the most a mesh dispatch runs (65,535 groups),
/// charged a sixteenth of the budget, so sixteen of them emptied every
/// draw of the list after them (run 93: "the largest group count asked for
/// 4294967295", 43 to 153 such records a frame). Here a record that asks
/// for more than can run is left empty and charges nothing; a record
/// clamped alone is clamped and charged as before.
pub(crate) fn bound_ahead(
    list: &HostList,
    src: (&ID3D12Resource, u64),
    spec: (u32, u32, u32),
    wait: bool,
) -> Option<ID3D12Resource> {
    bound_inner(list, src, None, spec, true, wait, None)
}

/// [`bound_ahead`] using per-buffer Enhanced Barrier synchronization info from the caller.
pub(crate) fn bound_ahead_synced(
    list: &HostList,
    src: (&ID3D12Resource, u64),
    spec: (u32, u32, u32),
    unsynced: &[&ID3D12Resource],
    source_sync_before: D3D12_BARRIER_SYNC,
) -> Option<ID3D12Resource> {
    bound_inner(list, src, None, spec, true, !unsynced.is_empty(), Some((unsynced, source_sync_before)))
}

fn bound_inner(
    list: &HostList,
    src: (&ID3D12Resource, u64),
    count: Option<(&ID3D12Resource, u64)>,
    spec: (u32, u32, u32),
    ahead: bool,
    wait: bool,
    enhanced_sync: Option<(&[&ID3D12Resource], D3D12_BARRIER_SYNC)>,
) -> Option<ID3D12Resource> {
    let bytes = validate_layout(spec, src.1, count.map(|(_, off)| off))?;
    let (c, dst) = (clamp()?, list.indirect_scratch(bytes)?);
    if spec.2 == 0 && list.enhanced_list7().is_some() {
        // SAFETY: live D3D12 buffer resources.
        let aligned = unsafe {
            src.0.GetGPUVirtualAddress().is_multiple_of(4)
                && dst.GetGPUVirtualAddress().is_multiple_of(4)
                && count.is_none_or(|(b, _)| b.GetGPUVirtualAddress().is_multiple_of(4))
        };
        return aligned.then_some(dst);
    }
    let (budget_buf, budget_gpu, budget_used, budget_needs_copy_barrier) = list.budget_target()?;
    clamp_into(
        list,
        c,
        &dst,
        (&budget_buf, budget_gpu, budget_used, budget_needs_copy_barrier),
        src,
        count,
        spec,
        (ahead, wait),
        enhanced_sync,
    )
    .then_some(dst)
}

/// [`record_clamp`] into `list`'s scratch buffer `dst`, from the state
/// the list left it in; afterwards the list knows it is readable as
/// indirect arguments.
#[allow(clippy::too_many_arguments)]
fn clamp_into(
    list: &HostList,
    c: &Clamp,
    dst: &ID3D12Resource,
    (budget_buf, budget_gpu, budget_used, budget_needs_copy_barrier): (&ID3D12Resource, u64, bool, bool),
    src: (&ID3D12Resource, u64),
    count: Option<(&ID3D12Resource, u64)>,
    spec: (u32, u32, u32),
    (ahead, wait): (bool, bool),
    enhanced_sync: Option<(&[&ID3D12Resource], D3D12_BARRIER_SYNC)>,
) -> bool {
    let before = list.indirect_state(dst);
    let default_candidates: [&ID3D12Resource; 2] = [src.0, count.map_or(src.0, |(b, _)| b)];
    let default_len = if !wait {
        0
    } else if count.is_some_and(|(b, _)| b.as_raw() != src.0.as_raw()) {
        2
    } else {
        1
    };
    let default_sync = if list.is_compute {
        D3D12_BARRIER_SYNC_COMPUTE_SHADING | D3D12_BARRIER_SYNC_COPY
    } else {
        D3D12_BARRIER_SYNC_ALL_SHADING | D3D12_BARRIER_SYNC_COPY
    };
    let (unsynced_sources, raw_sync_before) =
        enhanced_sync.unwrap_or((&default_candidates[..default_len], default_sync));
    let source_sync_before = if list.is_compute {
        let mut s = raw_sync_before.0 & !(D3D12_BARRIER_SYNC_ALL_SHADING.0
            | D3D12_BARRIER_SYNC_VERTEX_SHADING.0
            | D3D12_BARRIER_SYNC_PIXEL_SHADING.0
            | D3D12_BARRIER_SYNC_DRAW.0
            | D3D12_BARRIER_SYNC_INDEX_INPUT.0
            | D3D12_BARRIER_SYNC_RENDER_TARGET.0
            | D3D12_BARRIER_SYNC_DEPTH_STENCIL.0
            | D3D12_BARRIER_SYNC_RESOLVE.0);
        if (raw_sync_before.0 & D3D12_BARRIER_SYNC_ALL_SHADING.0) != 0 {
            s |= D3D12_BARRIER_SYNC_COMPUTE_SHADING.0;
        }
        if s == 0 {
            D3D12_BARRIER_SYNC_COMPUTE_SHADING
        } else {
            D3D12_BARRIER_SYNC(s)
        }
    } else {
        raw_sync_before
    };
    let enhanced = list.enhanced_list7().map(|list7| {
        (
            list7,
            budget_buf,
            budget_used,
            budget_needs_copy_barrier,
            unsynced_sources,
            source_sync_before,
        )
    });
    let recorded = record_clamp_inner(
        c,
        &list.list,
        (dst, before),
        budget_gpu,
        src,
        count,
        spec,
        (ahead, wait),
        enhanced,
    );
    if recorded {
        list.indirect_readable(dst);
    } else if budget_needs_copy_barrier {
        list.finish_card_budget_barrier(budget_buf);
    }
    recorded
}

/// Records the clamp into `dst`, which is in state `before` (common, or
/// indirect arguments after an earlier clamp into it), and leaves `dst` in
/// `INDIRECT_ARGUMENT`. `ahead`: the records are a window clamped ahead of
/// their draws ([`bound_ahead`]). False, with nothing recorded, if the
/// layout or the addresses do not fit the clamp.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn record_clamp_as(
    c: &Clamp,
    l: &ID3D12GraphicsCommandList,
    dst: (&ID3D12Resource, D3D12_RESOURCE_STATES),
    budget: u64,
    src: (&ID3D12Resource, u64),
    count: Option<(&ID3D12Resource, u64)>,
    spec: (u32, u32, u32),
    ahead: bool,
) -> bool {
    record_clamp_inner(c, l, dst, budget, src, count, spec, (ahead, true), None)
}

/// [`record_clamp_as`], with the wait for every earlier shader write only
/// if `wait`, and optional Enhanced Barrier parameters.
#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn record_clamp_inner(
    c: &Clamp,
    l: &ID3D12GraphicsCommandList,
    (dst, before): (&ID3D12Resource, D3D12_RESOURCE_STATES),
    budget: u64,
    (src, src_offset): (&ID3D12Resource, u64),
    count: Option<(&ID3D12Resource, u64)>,
    (kind, stride, records): (u32, u32, u32),
    (ahead, wait): (bool, bool),
    enhanced: Option<(
        &ID3D12GraphicsCommandList7,
        &ID3D12Resource,
        bool,
        bool,
        &[&ID3D12Resource],
        D3D12_BARRIER_SYNC,
    )>,
) -> bool {
    let Some(bytes) = validate_layout(
        (kind, stride, records),
        src_offset,
        count.map(|(_, off)| off),
    ) else {
        return false;
    };
    // SAFETY: live D3D12 buffer resources.
    let (src_base, dst_gpu) = unsafe { (src.GetGPUVirtualAddress(), dst.GetGPUVirtualAddress()) };
    if !src_base.is_multiple_of(4) || !dst_gpu.is_multiple_of(4) || !budget.is_multiple_of(4) {
        return false;
    }
    let (src_gpu, args_offset) = match src_offset
        .checked_add(bytes)
        .filter(|&end| end <= u64::from(u32::MAX))
    {
        Some(_) => (src_base, src_offset as u32),
        None => {
            let Some(rebased) = src_base.checked_add(src_offset) else {
                return false;
            };
            (rebased, 0)
        }
    };
    let (count_gpu, has_count, count_offset) = match count {
        Some((buf, off)) => {
            // SAFETY: a live D3D12 buffer resource.
            let base = unsafe { buf.GetGPUVirtualAddress() };
            if !base.is_multiple_of(4) {
                return false;
            }
            match off.checked_add(4).filter(|&end| end <= u64::from(u32::MAX)) {
                Some(_) => (base, 1u32, off as u32),
                None => {
                    let Some(rebased) = base.checked_add(off) else {
                        return false;
                    };
                    (rebased, 1u32, 0u32)
                }
            }
        }
        None => (src_gpu, 0u32, 0u32),
    };
    let constants = [kind, stride, records, args_offset, has_count | (u32::from(ahead) << 1), count_offset];
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::IndirectBounded, 1);
    #[cfg(feature = "diagnostics")]
    let waits = crate::copystat::barrier_test() & 2 == 0;
    #[cfg(not(feature = "diagnostics"))]
    let waits = true;
    if let Some((
        list7,
        budget_buf,
        budget_used,
        budget_needs_copy_barrier,
        unsynced_sources,
        source_sync_before,
    )) = enhanced
    {
        if records == 0 {
            if budget_needs_copy_barrier {
                // SAFETY: open list; finalize freshly zeroed budget before returning.
                unsafe {
                    let barrier = D3D12_BUFFER_BARRIER {
                        SyncBefore: D3D12_BARRIER_SYNC_COPY,
                        SyncAfter: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                        AccessBefore: D3D12_BARRIER_ACCESS_COPY_DEST,
                        AccessAfter: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                        pResource: std::mem::transmute_copy(budget_buf),
                        Offset: 0,
                        Size: u64::MAX,
                    };
                    list7.Barrier(&[D3D12_BARRIER_GROUP {
                        Type: D3D12_BARRIER_TYPE_BUFFER,
                        NumBarriers: 1,
                        Anonymous: D3D12_BARRIER_GROUP_0 {
                            pBufferBarriers: &barrier,
                        },
                    }]);
                }
            }
            return true;
        }
        let mut pre: [D3D12_BUFFER_BARRIER; 4] =
            std::array::from_fn(|_| D3D12_BUFFER_BARRIER::default());
        let mut pre_n = 0usize;
        let dst_raw = dst.as_raw();
        let budget_raw = budget_buf.as_raw();
        if waits {
            for &src_buf in unsynced_sources {
                let raw = src_buf.as_raw();
                if raw == dst_raw || raw == budget_raw {
                    continue;
                }
                // SAFETY: borrowed COM pointer held in `ManuallyDrop`, live for `Barrier`.
                let p_res = unsafe { std::mem::transmute_copy(src_buf) };
                pre[pre_n] = D3D12_BUFFER_BARRIER {
                    SyncBefore: source_sync_before,
                    SyncAfter: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                    // D3D12 forbids combining a write access bit (`UAV`) with
                    // another access bit (`COPY_DEST`) on a `D3D12_BUFFER_BARRIER`.
                    AccessBefore: D3D12_BARRIER_ACCESS_COMMON,
                    AccessAfter: D3D12_BARRIER_ACCESS_SHADER_RESOURCE,
                    pResource: p_res,
                    Offset: 0,
                    Size: u64::MAX,
                };
                pre_n += 1;
            }
        }
        if before != D3D12_RESOURCE_STATE_COMMON {
            // SAFETY: borrowed COM pointer held in `ManuallyDrop`, live for `Barrier`.
            let p_res = unsafe { std::mem::transmute_copy(dst) };
            pre[pre_n] = D3D12_BUFFER_BARRIER {
                SyncBefore: D3D12_BARRIER_SYNC_EXECUTE_INDIRECT,
                SyncAfter: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                AccessBefore: D3D12_BARRIER_ACCESS_INDIRECT_ARGUMENT,
                AccessAfter: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                pResource: p_res,
                Offset: 0,
                Size: u64::MAX,
            };
            pre_n += 1;
        }
        if budget_needs_copy_barrier {
            // SAFETY: borrowed COM pointer held in `ManuallyDrop`, live for `Barrier`.
            let p_res = unsafe { std::mem::transmute_copy(budget_buf) };
            pre[pre_n] = D3D12_BUFFER_BARRIER {
                SyncBefore: D3D12_BARRIER_SYNC_COPY,
                SyncAfter: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                AccessBefore: D3D12_BARRIER_ACCESS_COPY_DEST,
                AccessAfter: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                pResource: p_res,
                Offset: 0,
                Size: u64::MAX,
            };
            pre_n += 1;
        } else if budget_used {
            // SAFETY: borrowed COM pointer held in `ManuallyDrop`, live for `Barrier`.
            let p_res = unsafe { std::mem::transmute_copy(budget_buf) };
            pre[pre_n] = D3D12_BUFFER_BARRIER {
                SyncBefore: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                SyncAfter: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                AccessBefore: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                AccessAfter: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                pResource: p_res,
                Offset: 0,
                Size: u64::MAX,
            };
            pre_n += 1;
        }
        // SAFETY: an open list; our root signature and pipeline; live buffers kept
        // in `COMMON` under Enhanced Barriers (`Offset = 0, Size = u64::MAX`).
        unsafe {
            if pre_n > 0 {
                list7.Barrier(&[D3D12_BARRIER_GROUP {
                    Type: D3D12_BARRIER_TYPE_BUFFER,
                    NumBarriers: pre_n as u32,
                    Anonymous: D3D12_BARRIER_GROUP_0 {
                        pBufferBarriers: pre.as_ptr(),
                    },
                }]);
            }
            l.SetComputeRootSignature(&c.root);
            l.SetPipelineState(&c.pso);
            l.SetComputeRoot32BitConstants(0, 6, constants.as_ptr().cast(), 0);
            l.SetComputeRootShaderResourceView(1, src_gpu);
            l.SetComputeRootShaderResourceView(2, count_gpu);
            l.SetComputeRootUnorderedAccessView(3, dst_gpu);
            l.SetComputeRootUnorderedAccessView(4, budget);
            l.Dispatch(records.div_ceil(64), 1, 1);
            let post = D3D12_BUFFER_BARRIER {
                SyncBefore: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                SyncAfter: D3D12_BARRIER_SYNC_EXECUTE_INDIRECT,
                AccessBefore: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                AccessAfter: D3D12_BARRIER_ACCESS_INDIRECT_ARGUMENT,
                pResource: std::mem::transmute_copy(dst),
                Offset: 0,
                Size: u64::MAX,
            };
            list7.Barrier(&[D3D12_BARRIER_GROUP {
                Type: D3D12_BARRIER_TYPE_BUFFER,
                NumBarriers: 1,
                Anonymous: D3D12_BARRIER_GROUP_0 {
                    pBufferBarriers: &post,
                },
            }]);
        }
        return true;
    }
    // SAFETY: an open list; our root signature and pipeline; live source,
    // count, scratch destination, and budget buffers. `src` and `count` stay
    // in `COMMON` / `GENERIC_READ` via implicit buffer promotion while `dst`
    // transitions `before -> UNORDERED_ACCESS -> INDIRECT_ARGUMENT`. Moving
    // it out of `INDIRECT_ARGUMENT` orders this clamp's writes after every
    // earlier execution's reads of the scratch buffer; nothing else writes it.
    // Moving it back orders the clamp's writes before the executions' reads,
    // and the clamp changes the budget only by atomics, so with
    // `VICTORY_QUIET_WAITS=1` no wait follows.
    // Diagnostics: counted; `VICTORY_BARRIER_TEST=indirect` leaves the two
    // waits for every earlier shader write out (the state changes stay).
    let wait = wait && waits;
    let first = [
        uav_barrier(),
        transition(dst, before, D3D12_RESOURCE_STATE_UNORDERED_ACCESS),
    ];
    let second = [
        uav_barrier(),
        transition(
            dst,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT,
        ),
    ];
    let skip = usize::from(!wait);
    let tail = usize::from(!waits || crate::draw::quiet_waits());
    unsafe {
        // Earlier shader writes (the title's argument and count passes) first.
        crate::barstat::rb(l, &first[skip..]);
        if records > 0 {
            l.SetComputeRootSignature(&c.root);
            l.SetPipelineState(&c.pso);
            l.SetComputeRoot32BitConstants(0, 6, constants.as_ptr().cast(), 0);
            l.SetComputeRootShaderResourceView(1, src_gpu);
            l.SetComputeRootShaderResourceView(2, count_gpu);
            l.SetComputeRootUnorderedAccessView(3, dst_gpu);
            l.SetComputeRootUnorderedAccessView(4, budget);
            l.Dispatch(records.div_ceil(64), 1, 1);
        }
        crate::barstat::rb(l, &second[tail..]);
    }
    true
}

/// Makes both clamps now, before the pipeline workers start, if
/// `VICTORY_CLAMP_EARLY=1` (off by default). Made by the first list thread
/// that records an indirect execution, the creation was queued in the driver
/// behind the workers' pipelines with an empty cache: one list thread was in
/// `make_from` past 30 s, the other seven waited on its `OnceLock`, and the
/// present behind that submission held the title's thread past its watchdog.
pub(crate) fn early() {
    if std::env::var_os("VICTORY_CLAMP_EARLY").is_none_or(|v| v != "1") || host().is_none() {
        return;
    }
    let began = std::time::Instant::now();
    let one = clamp().is_some();
    let batched = batch_clamp().is_some();
    tracing::info!(one, batched, ms = began.elapsed().as_millis() as u64, "argument clamps made early");
}

/// The batched clamp's pipeline ([`batch`]).
fn batch_clamp() -> Option<&'static Clamp> {
    static CLAMP: std::sync::OnceLock<Option<Clamp>> = std::sync::OnceLock::new();
    CLAMP
        .get_or_init(|| {
            let made = host().ok_or_else(windows::core::Error::empty).and_then(|h| make_from(&h.device, batch::SOURCE));
            match made {
                Ok(c) => Some(c),
                Err(e) => {
                    tracing::warn!(error = %e, "no batched argument clamp: records are clamped one at a time");
                    None
                }
            }
        })
        .as_ref()
}

/// Opens a batch in `list` ([`batch`]): a pass that clamps the records of
/// the executions recorded after it, of `source` (a host copy's number and
/// buffer) and of the `recent` ones after it, after a full wait if `wait`
/// (`crate::draw::State::wait_needed`). The table to add them to,
/// and the scratch buffer its places are in. Replaces the list's compute
/// root signature and pipeline (callers bind theirs after). `None` if the
/// clamp is not available.
pub(crate) fn open_batch(
    list: &HostList,
    source: (u64, &ID3D12Resource),
    recent: &[(u64, ID3D12Resource)],
    wait: bool,
) -> Option<(batch::Table, ID3D12Resource)> {
    let sync = if list.is_compute {
        D3D12_BARRIER_SYNC_COMPUTE_SHADING | D3D12_BARRIER_SYNC_COPY
    } else {
        D3D12_BARRIER_SYNC_ALL_SHADING | D3D12_BARRIER_SYNC_COPY
    };
    open_batch_synced(list, source, recent, wait, |bufs, out| {
        if !wait {
            return (0, sync);
        }
        let n = bufs.len().min(out.len());
        out[..n].copy_from_slice(&bufs[..n]);
        (n, sync)
    })
}

/// [`open_batch`] with a per-buffer Enhanced Barrier synchronization filter.
pub(crate) fn open_batch_synced<F>(
    list: &HostList,
    source: (u64, &ID3D12Resource),
    recent: &[(u64, ID3D12Resource)],
    wait: bool,
    mut filter_unsynced: F,
) -> Option<(batch::Table, ID3D12Resource)>
where
    F: for<'a> FnMut(&[&'a ID3D12Resource], &mut [&'a ID3D12Resource]) -> (usize, D3D12_BARRIER_SYNC),
{
    let c = batch_clamp()?;
    let gpu = |b: &ID3D12Resource| {
        // SAFETY: a live buffer.
        Some(unsafe { b.GetGPUVirtualAddress() }).filter(|at| at.is_multiple_of(4))
    };
    // A source there is none of is the first again, which no job names.
    let mut ids = [0u64; batch::SOURCES];
    let mut sources = [gpu(source.1)?; batch::SOURCES];
    ids[0] = source.0;
    let (jobs, at) = list.scratch(batch::TABLE)?;
    let (dst, base, before) = list.batch_place()?;
    // Acquire `budget_target` last so any fused `COPY -> COMPUTE` barrier is
    // guaranteed to be consumed by `batch::record_enhanced` below.
    let (budget_buf, budget_gpu, _budget_used, budget_needs_copy_barrier) = list.budget_target()?;
    let mut source_bufs: [&ID3D12Resource; batch::SOURCES] = [source.1; batch::SOURCES];
    let mut source_buf_n = 1usize;
    let mut slot = 1usize;
    for (id, buffer) in recent.iter().filter(|r| r.0 != source.0).take(batch::SOURCES - 1) {
        let Some(at) = gpu(buffer) else {
            continue;
        };
        let raw = buffer.as_raw();
        let seen_buf = source_bufs[..source_buf_n].iter().any(|b| b.as_raw() == raw);
        if !seen_buf {
            // Bound, and read only if a job names it: kept alive like the
            // copies draws read (`Shadow::refresh`).
            list.keep(buffer);
            source_bufs[source_buf_n] = buffer;
            source_buf_n += 1;
        }
        (ids[slot], sources[slot]) = (*id, at);
        slot += 1;
    }
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::IndirectBounded, 1);
    if let Some(list7) = list.enhanced_list7() {
        let mut unsynced: [&ID3D12Resource; batch::SOURCES] = [source.1; batch::SOURCES];
        let (unsynced_n, raw_sync_before) =
            filter_unsynced(&source_bufs[..source_buf_n], &mut unsynced);
        let source_sync_before = if list.is_compute {
            let mut s = raw_sync_before.0 & !(D3D12_BARRIER_SYNC_ALL_SHADING.0
                | D3D12_BARRIER_SYNC_VERTEX_SHADING.0
                | D3D12_BARRIER_SYNC_PIXEL_SHADING.0
                | D3D12_BARRIER_SYNC_DRAW.0
                | D3D12_BARRIER_SYNC_INDEX_INPUT.0
                | D3D12_BARRIER_SYNC_RENDER_TARGET.0
                | D3D12_BARRIER_SYNC_DEPTH_STENCIL.0
                | D3D12_BARRIER_SYNC_RESOLVE.0);
            if (raw_sync_before.0 & D3D12_BARRIER_SYNC_ALL_SHADING.0) != 0 {
                s |= D3D12_BARRIER_SYNC_COMPUTE_SHADING.0;
            }
            if s == 0 {
                D3D12_BARRIER_SYNC_COMPUTE_SHADING
            } else {
                D3D12_BARRIER_SYNC(s)
            }
        } else {
            raw_sync_before
        };
        batch::record_enhanced(
            c,
            &list.list,
            list7,
            (&dst, before),
            (&budget_buf, budget_gpu, budget_needs_copy_barrier),
            sources,
            &unsynced[..unsynced_n],
            source_sync_before,
            jobs,
        );
    } else {
        batch::record(c, &list.list, (&dst, before), budget_gpu, sources, jobs, wait);
    }
    // SAFETY: the list's own upload memory of that many bytes, 256-byte
    // aligned, until it is reset.
    Some((unsafe { batch::Table::new(at, base, ids) }, dst))
}

/// The batched clamp's root signature and pipeline on `device`, for the
/// replayer.
#[cfg(feature = "diagnostics")]
pub(crate) fn batch_for(device: &ID3D12Device) -> windows::core::Result<(ID3D12RootSignature, ID3D12PipelineState)> {
    make_from(device, batch::SOURCE).map(|c| (c.root, c.pso))
}

fn uav_barrier() -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                pResource: std::mem::ManuallyDrop::new(None),
            }),
        },
    }
}

#[cfg(test)]
#[path = "../tests/unit/indirect.rs"]
pub(crate) mod tests;

/// The benchmark of the clamp and its barriers (ignored by default).
#[cfg(test)]
#[path = "../tests/unit/indirect/bench.rs"]
mod bench;

/// What one small draw costs this card, bare and with one thing changed
/// between every two draws: a measurement, not a check (it asserts only
/// that the card answered). The timing run of the lit scene (run 187) has
/// some 11,000 small commands a frame at 5 to 16 microseconds each, and no
/// log says whether that is what we put around a command or what the card
/// takes for one. Each variant here is 10,000 one-triangle draws into a
/// 2560x1440 target, timed on the card by one pair of timestamps around
/// the whole batch (not one per command, which would time the stamps).
///
/// Run by name, no game needed:
/// `cargo test -p victory-gpu --release -- --ignored bare_command_cost --nocapture`
#[cfg(test)]
#[path = "../tests/unit/indirect/bare_cost.rs"]
mod bare_cost;
