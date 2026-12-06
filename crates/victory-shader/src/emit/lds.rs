//! Static LDS alias and hazard analysis for splitting a console `WaveSize(64)` region
//! across two 32-lane host waves when branches keep barriers out of the region.
//!
//! Each `!all` connected region is accepted only when every LDS memory access inside it can
//! be proven hazard-free across lanes and host halves:
//! - read-only regions (zero writes, zero RMW/atomics);
//! - **Refinement A (Disjoint Byte Ranges)**: all accesses resolve to constant byte offsets on a
//!   single group-uniform base with non-wrapping bounds, group-uniform stored data on every write,
//!   zero RMW self-overlap, zero RAW/WAR byte overlap, and zero distinct-write WAW overlap;
//! - **Refinement B (Lane-Private Addresses)**: every writing/RMW cluster resolves to exclusive
//!   per-thread slots across all active group dimensions (`base + linear(tid) + off`) with
//!   proper alignment and non-overlapping footprints across clusters.
//!   Pure write-only regions also require Refinement A or B by default; the legacy write-only
//!   shortcut stays behind the opt-in 32-lane `VICTORY_LDS_WRITE_ONLY_OK=1` switch.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};

use crate::gfx10::{Fields, NULL, Operand};
use crate::io::{Input, Io};
use crate::ir::{Block, EXEC, Inst, PARKED, Program, Reg, Value, idoms, reverse_postorder};
use crate::native::ComputeIo;
use crate::resource::{Address, CODE, MEMORY, Resources, inline};
use crate::structure::{Atom, LaneExit, Structured};

/// Upper bound (1 MiB) on symbolic byte offsets and per-group lane footprints so 32-bit
/// address addition cannot wrap modulo 2^32.
const MAX_OFFSET: u64 = 1 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Read,
    Write,
    Rmw,
}

#[derive(Debug, Clone, Copy)]
enum DsClass {
    /// Register-only cross-lane shuffle (`ds_swizzle`, `ds_permute`, `ds_bpermute`), no LDS access.
    Skip,
    /// One LDS access at `(addr + off, width)` in bytes.
    One { kind: Kind, off: u64, width: u64 },
    /// Two LDS accesses from `ds_read2*` / `ds_write2*` / `ds_wrxchg2*`.
    Two {
        kind: Kind,
        off0: u64,
        off1: u64,
        width: u64,
    },
    /// Unhandled or non-addressable DS opcode; forces conservative refusal of the region.
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AddrExpr {
    offset: u64,
    uniforms: Vec<(Value, u32)>,
    uniform_tz: u32,
    tid: [u64; 3],
    console_lane: u64,
    known_zero: u32,
    max_val: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SymVal {
    Const(u32),
    Linear(AddrExpr),
    /// `v_mbcnt_lo_u32_b32(-1, 0)` holds `min(lane, 32)`; requires pairing with `hi(-1, lo)`.
    MbcntLoZero,
    /// `v_mbcnt_hi_u32_b32(-1, 0)` holds `lane.saturating_sub(32)`; pairs with `lo(-1, hi)`.
    MbcntHiZero,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InputKind {
    Tid(usize),
    GroupUniform,
    NonUniform,
}

#[derive(Debug, Clone)]
struct Access {
    kind: Kind,
    width: u64,
    expr: Option<ResolvedAddr>,
    /// For `Kind::Write`, whether every stored data dword is provably group-uniform
    /// so concurrent writes from both host halves to the same uniform address are idempotent.
    uniform_data: bool,
}

#[derive(Debug, Clone)]
struct ResolvedAddr {
    uniforms: Vec<(Value, u32)>,
    uniform_tz: u32,
    tid: [u64; 3],
    console_lane: u64,
    off: u64,
}

/// Reason a `!all` LDS region cannot be proven safe for native Wave32 execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Refusal {
    /// Divergent `s_barrier` inside a `!all` region.
    DivergentBarrier,
    /// Unhandled or non-addressable DS opcode inside a `!all` region.
    UnknownDs,
    /// Shared/unproven LDS atomic with no plain `ds_read*` in the `!all` region.
    AtomicWithoutPlainRead,
    /// Mixed plain LDS read (`ds_read*`) and write/atomic in one `!all` region.
    ReadWriteOverlap,
    /// Two plain LDS writes provably overlapping on a shared uniform base in one `!all` region.
    WriteWriteOverlap,
    /// Shared or unproven plain LDS write inside a cyclic `!all` region.
    CyclicSharedWrite,
    /// Write-only `!all` region whose writes are neither provably disjoint with uniform data nor lane-private.
    UnprovenWrite,
}

impl Refusal {
    pub(super) fn reason(self) -> &'static str {
        match self {
            Self::DivergentBarrier => "a barrier in a lane-branch region",
            Self::UnknownDs => "an unhandled LDS instruction in a lane-branch region",
            Self::AtomicWithoutPlainRead => {
                "an LDS atomic with no plain LDS read in one lane-branch region"
            }
            Self::ReadWriteOverlap => "an LDS read and write in one lane-branch region",
            Self::WriteWriteOverlap => "overlapping LDS writes in one lane-branch region",
            Self::CyclicSharedWrite => "a shared LDS write in a lane-branch loop",
            Self::UnprovenWrite => "unproven LDS writes in one lane-branch region",
        }
    }
}

#[cfg(test)]
thread_local! {
    static TEST_LDS_WRITE_ONLY_OK: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

thread_local! {
    static KNOWN_WRITE_ONLY_RETRY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Allows the write-only retry for one known shader on the current thread.
/// The scope ends before the next translation starts.
pub(super) fn with_known_write_only_retry<T>(f: impl FnOnce() -> T) -> T {
    struct Reset(bool);
    impl Drop for Reset {
        fn drop(&mut self) {
            KNOWN_WRITE_ONLY_RETRY.set(self.0);
        }
    }
    let _guard = Reset(KNOWN_WRITE_ONLY_RETRY.replace(true));
    f()
}

#[cfg(test)]
pub(super) fn with_test_write_only_ok<T>(enabled: bool, f: impl FnOnce() -> T) -> T {
    struct Reset(Option<bool>);
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_LDS_WRITE_ONLY_OK.set(self.0);
        }
    }
    let _guard = Reset(TEST_LDS_WRITE_ONLY_OK.replace(Some(enabled)));
    f()
}

thread_local! {
    /// The write-only shortcut as a last resort ([`with_last_resort`]).
    static LAST_RESORT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Runs `f` (a translation) with the write-only shortcut on, as `VICTORY_LDS_WRITE_ONLY_OK=1`
/// has it: what a wave64 compute program falls back to on a 32-lane host when the proof the
/// analysis asks for is missing and the program would otherwise be dropped (issue #1435).
pub(super) fn with_last_resort<T>(f: impl FnOnce() -> T) -> T {
    let before = LAST_RESORT.replace(true);
    let out = f();
    LAST_RESORT.set(before);
    out
}

/// Opt-in 32-lane host compatibility switch (`VICTORY_LDS_WRITE_ONLY_OK=1`) that restores the
/// legacy write-only shortcut for `!all` regions with no plain `ds_read*` (including non-plain-read
/// LDS atomics and shared-base write-only regions). Always disabled on non-32-lane hosts.
fn lds_write_only_ok() -> bool {
    if super::lower::host_max_wave() != 32 {
        return false;
    }
    if LAST_RESORT.get() {
        return true;
    }
    #[cfg(test)]
    if let Some(enabled) = TEST_LDS_WRITE_ONLY_OK.get() {
        return enabled;
    }
    std::env::var_os("VICTORY_LDS_WRITE_ONLY_OK").is_some_and(|v| v == "1")
}

/// Computes per-block `(meet_before, meet_before_exit)` barrier placements for LDS regions in a
/// `WaveSize(64)` shader lowered to 32-lane waves, or `None` if any `!all` region may have an
/// inter-half LDS hazard.
#[cfg(test)]
pub(super) fn meetings(
    p: &Program,
    st: &Structured,
    io: &Io,
    res: &Resources,
    cs: ComputeIo,
    all: &[bool],
) -> Option<Vec<(bool, bool)>> {
    analyze(p, st, io, res, cs, all, &HashSet::new()).ok()
}

/// Computes per-block `(meet_before, meet_before_exit)` barrier placements for LDS regions in a
/// `WaveSize(64)` shader lowered to 32-lane waves, or returns the specific [`Refusal`] reason
/// explaining why a `!all` region kept Wave64.
pub(super) fn analyze(
    p: &Program,
    st: &Structured,
    io: &Io,
    res: &Resources,
    cs: ComputeIo,
    all: &[bool],
    unordered: &HashSet<(usize, usize)>,
) -> Result<Vec<(bool, bool)>, Refusal> {
    let n = st.exits.len();
    let succ = |b: usize| -> Vec<usize> {
        match st.exits[b] {
            LaneExit::Jump(t) => vec![t],
            LaneExit::Branch {
                taken, not_taken, ..
            } => vec![taken, not_taken],
            LaneExit::End | LaneExit::Indirect => Vec::new(),
        }
    };

    let mut region: Vec<usize> = (0..n).collect();
    fn find(region: &mut [usize], mut b: usize) -> usize {
        while region[b] != b {
            region[b] = region[region[b]];
            b = region[b];
        }
        b
    }
    for b in 0..n {
        for t in succ(b) {
            if !all[b] && !all[t] {
                let (x, y) = (find(&mut region, b), find(&mut region, t));
                region[x] = y;
            }
        }
    }

    let mut region_has_cycle = vec![false; n];
    // Detect internal cycles strictly within `!all` blocks (`!all[b] && !all[t]`).
    let mut color = vec![0u8; n];
    for start in 0..n {
        if all[start] || color[start] != 0 {
            continue;
        }
        let mut stack: Vec<(usize, usize)> = vec![(start, 0)];
        color[start] = 1;
        while let Some((u, idx)) = stack.pop() {
            let nexts = succ(u);
            if idx < nexts.len() {
                stack.push((u, idx + 1));
                let t = nexts[idx];
                if !all[t] {
                    if color[t] == 1 {
                        let r = find(&mut region, u);
                        region_has_cycle[r] = true;
                    } else if color[t] == 0 {
                        color[t] = 1;
                        stack.push((t, 0));
                    }
                }
            } else {
                color[u] = 2;
            }
        }
    }

    let ctx = AddrCtx::new(p, st, io, res, cs, all);
    let mut region_accesses: Vec<Vec<Access>> = vec![Vec::new(); n];
    let mut reads = vec![false; n];
    let mut writes = vec![false; n];
    let mut has_plain_read = vec![false; n];
    let mut has_rmw = vec![false; n];
    let mut has_unknown = vec![false; n];
    let mut has_barrier = vec![false; n];

    for (b, block) in p.blocks.iter().enumerate().take(n) {
        if all[b] {
            continue;
        }
        let r = find(&mut region, b);
        for (k, inst) in block.insts.iter().enumerate() {
            if inst.name() == "s_barrier" {
                has_barrier[r] = true;
                continue;
            }
            if !matches!(inst.fields, Fields::Ds { .. }) {
                continue;
            }
            if unordered.contains(&(b, k)) {
                continue; // (no meeting: [`super::lower::LdsOrder`])
            }
            match classify_ds(inst) {
                DsClass::Skip => continue,
                DsClass::Unknown => {
                    has_unknown[r] = true;
                    writes[r] = true;
                    reads[r] = true;
                }
                DsClass::One { kind, off, width } => {
                    record_kind(
                        &mut reads[r],
                        &mut writes[r],
                        &mut has_plain_read[r],
                        &mut has_rmw[r],
                        kind,
                    );
                    let expr = ctx.resolve_ds_addr(inst, b, off, width);
                    let uniform_data = kind == Kind::Write && ctx.ds_write_data_uniform(inst, b, 0);
                    region_accesses[r].push(Access {
                        kind,
                        width,
                        expr,
                        uniform_data,
                    });
                }
                DsClass::Two {
                    kind,
                    off0,
                    off1,
                    width,
                } => {
                    record_kind(
                        &mut reads[r],
                        &mut writes[r],
                        &mut has_plain_read[r],
                        &mut has_rmw[r],
                        kind,
                    );
                    let e0 = ctx.resolve_ds_addr(inst, b, off0, width);
                    let e1 = ctx.resolve_ds_addr(inst, b, off1, width);
                    let u0 = kind == Kind::Write && ctx.ds_write_data_uniform(inst, b, 0);
                    let u1 = kind == Kind::Write && ctx.ds_write_data_uniform(inst, b, 1);
                    region_accesses[r].push(Access {
                        kind,
                        width,
                        expr: e0,
                        uniform_data: u0,
                    });
                    region_accesses[r].push(Access {
                        kind,
                        width,
                        expr: e1,
                        uniform_data: u1,
                    });
                }
            }
        }
    }

    let write_only_ok = lds_write_only_ok();
    let known_retry = KNOWN_WRITE_ONLY_RETRY.get() && super::lower::host_max_wave() == 32;
    for r in 0..n {
        if region[r] != r {
            continue;
        }
        if has_barrier[r] {
            return Err(Refusal::DivergentBarrier);
        }
        if has_unknown[r] {
            return Err(Refusal::UnknownDs);
        }
        if reads[r] && writes[r] {
            // Cyclic `!all` regions lack an in-loop barrier, so Refinement A cannot prevent
            // cross-iteration RAW/WAR/WAW between host halves; only lane-private slots are safe.
            let disjoint_ok = !region_has_cycle[r] && region_disjoint_ranges(&region_accesses[r]);
            let safe = disjoint_ok || region_lane_private(&region_accesses[r], cs.threads);
            if !safe {
                if !has_plain_read[r]
                    && (write_only_ok || known_retry && !has_provable_shared_waw(&region_accesses[r]))
                {
                    continue;
                }
                return Err(if has_plain_read[r] {
                    Refusal::ReadWriteOverlap
                } else {
                    Refusal::AtomicWithoutPlainRead
                });
            }
        } else if writes[r] && !has_rmw[r] {
            // Pure write-only `!all` regions require positive proof (Refinement A with
            // group-uniform stored data, or Refinement B lane-private slots) by default;
            // the legacy write-only shortcut stays strictly behind `VICTORY_LDS_WRITE_ONLY_OK=1`.
            let disjoint_ok = !region_has_cycle[r] && region_disjoint_ranges(&region_accesses[r]);
            let safe = disjoint_ok || region_lane_private(&region_accesses[r], cs.threads);
            if !safe {
                if write_only_ok {
                    continue;
                }
                if has_provable_shared_waw(&region_accesses[r]) {
                    return Err(Refusal::WriteWriteOverlap);
                }
                if known_retry {
                    continue;
                }
                if region_has_cycle[r] {
                    return Err(Refusal::CyclicSharedWrite);
                }
                return Err(Refusal::UnprovenWrite);
            }
        }
    }

    let mut meet = vec![(false, false); n];
    for b in 0..n {
        for t in succ(b) {
            if all[b] && !all[t] {
                let r = find(&mut region, t);
                meet[b].1 |= reads[r] || writes[r];
            } else if !all[b] && all[t] {
                let r = find(&mut region, b);
                meet[t].0 |= reads[r] || writes[r];
            }
        }
    }
    Ok(meet)
}

fn record_kind(
    reads: &mut bool,
    writes: &mut bool,
    has_plain_read: &mut bool,
    has_rmw: &mut bool,
    kind: Kind,
) {
    match kind {
        Kind::Read => {
            *reads = true;
            *has_plain_read = true;
        }
        Kind::Write => *writes = true,
        Kind::Rmw => {
            *reads = true;
            *writes = true;
            *has_rmw = true;
        }
    }
}

fn classify_ds(inst: &Inst) -> DsClass {
    let Fields::Ds {
        addr,
        offset0,
        offset1,
        gds,
        ..
    } = &inst.fields
    else {
        return DsClass::Skip;
    };
    let name = inst.name();
    if name.starts_with("ds_swizzle") || name.contains("permute") {
        return DsClass::Skip;
    }
    if *gds
        || addr.is_none()
        || matches!(name, "ds_nop" | "ds_append" | "ds_consume" | "ds_ordered_count")
        || name.starts_with("ds_gws")
        || name.contains("addtid")
        || name.contains("src2")
    {
        return DsClass::Unknown;
    }

    if let Some((kind, width, st64)) = match name {
        "ds_read2_b32" => Some((Kind::Read, 4, false)),
        "ds_read2st64_b32" => Some((Kind::Read, 4, true)),
        "ds_read2_b64" => Some((Kind::Read, 8, false)),
        "ds_read2st64_b64" => Some((Kind::Read, 8, true)),
        "ds_write2_b32" => Some((Kind::Write, 4, false)),
        "ds_write2st64_b32" => Some((Kind::Write, 4, true)),
        "ds_write2_b64" => Some((Kind::Write, 8, false)),
        "ds_write2st64_b64" => Some((Kind::Write, 8, true)),
        "ds_wrxchg2_rtn_b32" => Some((Kind::Rmw, 4, false)),
        "ds_wrxchg2st64_rtn_b32" => Some((Kind::Rmw, 4, true)),
        "ds_wrxchg2_rtn_b64" => Some((Kind::Rmw, 8, false)),
        "ds_wrxchg2st64_rtn_b64" => Some((Kind::Rmw, 8, true)),
        _ => None,
    } {
        let scale = width * if st64 { 64 } else { 1 };
        return DsClass::Two {
            kind,
            off0: u64::from(*offset0) * scale,
            off1: u64::from(*offset1) * scale,
            width,
        };
    }

    let off = u64::from(*offset0) | (u64::from(*offset1) << 8);
    if let Some(width) = match name {
        "ds_read_i8"
        | "ds_read_u8"
        | "ds_read_u8_d16"
        | "ds_read_u8_d16_hi"
        | "ds_read_i8_d16"
        | "ds_read_i8_d16_hi" => Some(1),
        "ds_read_i16" | "ds_read_u16" | "ds_read_u16_d16" | "ds_read_u16_d16_hi" => Some(2),
        "ds_read_b32" => Some(4),
        "ds_read_b64" => Some(8),
        "ds_read_b96" => Some(12),
        "ds_read_b128" => Some(16),
        _ => None,
    } {
        return DsClass::One {
            kind: Kind::Read,
            off,
            width,
        };
    }

    if let Some(width) = match name {
        "ds_write_b8" | "ds_write_b8_d16_hi" => Some(1),
        "ds_write_b16" | "ds_write_b16_d16_hi" => Some(2),
        "ds_write_b32" => Some(4),
        "ds_write_b64" => Some(8),
        "ds_write_b96" => Some(12),
        "ds_write_b128" => Some(16),
        _ => None,
    } {
        return DsClass::One {
            kind: Kind::Write,
            off,
            width,
        };
    }

    if let Some(rest) = name.strip_prefix("ds_") {
        let stem = rest.replace("_rtn", "");
        let width = match stem.as_str() {
            "add_u32" | "sub_u32" | "rsub_u32" | "inc_u32" | "dec_u32" | "min_i32"
            | "max_i32" | "min_u32" | "max_u32" | "and_b32" | "or_b32" | "xor_b32"
            | "mskor_b32" | "wrxchg_b32" | "cmpst_b32" | "cmpst_f32" | "cmpswap_b32"
            | "cmpswap_f32" | "min_f32" | "max_f32" | "add_f32" | "wrap_b32" => Some(4),
            "add_u64" | "sub_u64" | "rsub_u64" | "inc_u64" | "dec_u64" | "min_i64"
            | "max_i64" | "min_u64" | "max_u64" | "and_b64" | "or_b64" | "xor_b64"
            | "mskor_b64" | "wrxchg_b64" | "cmpst_b64" | "cmpst_f64" | "cmpswap_b64"
            | "cmpswap_f64" | "min_f64" | "max_f64" | "condxchg32_b64" => Some(8),
            _ => None,
        };
        if let Some(width) = width {
            return DsClass::One {
                kind: Kind::Rmw,
                off,
                width,
            };
        }
    }

    DsClass::Unknown
}

/// Refinement A: accepts when every access resolves to a constant offset on one shared
/// group-uniform base, with zero RMWs (multi-lane same-address RMWs conflict across halves),
/// zero RAW/WAR overlaps, and zero distinct-write WAW overlaps.
fn region_disjoint_ranges(accesses: &[Access]) -> bool {
    let Some(first) = accesses.first().and_then(|a| a.expr.as_ref()) else {
        return false;
    };
    if first.tid != [0, 0, 0] || first.console_lane != 0 {
        return false;
    }
    let shared_uniforms = &first.uniforms;
    let align4 = first.uniform_tz >= 2;

    for a in accesses {
        if a.kind == Kind::Rmw {
            return false;
        }
        if a.kind == Kind::Write && !a.uniform_data {
            return false;
        }
        let Some(e) = &a.expr else {
            return false;
        };
        if e.tid != [0, 0, 0] || e.console_lane != 0 || &e.uniforms != shared_uniforms {
            return false;
        }
    }

    for (i, a) in accesses.iter().enumerate() {
        for b in accesses.iter().skip(i + 1) {
            if !matches!((a.kind, b.kind), (Kind::Write, _) | (_, Kind::Write)) {
                continue;
            }
            let (Some(ea), Some(eb)) = (&a.expr, &b.expr) else {
                return false;
            };
            if ranges_may_overlap(ea.off, a.width, eb.off, b.width, align4) {
                return false;
            }
        }
    }
    true
}

/// Conservative overlap test for constant offsets relative to a shared uniform base.
/// When `align4` is false, a `>=4`-byte dword-indexed access may share an enclosing dword with
/// a `<4`-byte access up to 3 bytes below `off`.
fn ranges_may_overlap(off_a: u64, w_a: u64, off_b: u64, w_b: u64, align4: bool) -> bool {
    let range_for = |off: u64, w: u64, peer_w: u64| -> (u64, u64) {
        if w >= 4 {
            if align4 {
                let lo = off & !3;
                let hi = ((off + w - 4) & !3) + 4;
                (lo, hi)
            } else if peer_w < 4 {
                (off.saturating_sub(3), off + w)
            } else {
                (off, off + w)
            }
        } else {
            (off, off + w)
        }
    };
    let (a0, a1) = range_for(off_a, w_a, w_b);
    let (b0, b1) = range_for(off_b, w_b, w_a);
    a0 < b1 && b0 < a1
}

/// Checks if a write-only region contains two distinct writes that provably resolve to
/// overlapping byte ranges on a shared group-uniform base.
fn has_provable_shared_waw(accesses: &[Access]) -> bool {
    for (i, a) in accesses.iter().enumerate() {
        let Some(ea) = &a.expr else { continue };
        if ea.tid != [0, 0, 0] || ea.console_lane != 0 {
            continue;
        }
        for b in accesses.iter().skip(i + 1) {
            let Some(eb) = &b.expr else { continue };
            if eb.tid != [0, 0, 0] || eb.console_lane != 0 || ea.uniforms != eb.uniforms {
                continue;
            }
            if ranges_may_overlap(ea.off, a.width, eb.off, b.width, ea.uniform_tz >= 2) {
                return true;
            }
        }
    }
    false
}

/// Refinement B: accepts when every access in the region resolves cleanly and every writing/RMW
/// cluster proves exclusive per-thread slots whose cross-cluster footprints do not alias.
fn region_lane_private(accesses: &[Access], threads: [u32; 3]) -> bool {
    if accesses.is_empty() || threads.contains(&0) {
        return false;
    }
    let nx = u64::from(threads[0]);
    let ny = u64::from(threads[1]);
    let nz = u64::from(threads[2]);
    let Some(group) = nx.checked_mul(ny).and_then(|v| v.checked_mul(nz)) else {
        return false;
    };
    if group == 0 {
        return false;
    }

    #[derive(Clone, PartialEq, Eq)]
    struct ClusterKey {
        uniforms: Vec<(Value, u32)>,
        tid: [u64; 3],
        console_lane: u64,
    }

    struct Cluster<'a> {
        key: ClusterKey,
        uniform_tz: u32,
        items: Vec<(&'a Access, &'a ResolvedAddr)>,
    }

    let mut clusters: Vec<Cluster<'_>> = Vec::new();
    for a in accesses {
        let Some(e) = &a.expr else {
            return false;
        };
        let mut tid = e.tid;
        let mut cl = e.console_lane;
        // On 1D groups up to 64 threads, console_lane equals ThreadIdInGroup(0).
        if ny == 1 && nz == 1 && group <= 64 && cl != 0 {
            let Some(sum) = tid[0].checked_add(cl) else {
                return false;
            };
            tid[0] = sum;
            cl = 0;
        }
        let key = ClusterKey {
            uniforms: e.uniforms.clone(),
            tid,
            console_lane: cl,
        };
        if let Some(c) = clusters.iter_mut().find(|c| c.key == key) {
            c.items.push((a, e));
        } else {
            clusters.push(Cluster {
                key,
                uniform_tz: e.uniform_tz,
                items: vec![(a, e)],
            });
        }
    }

    struct Footprint {
        uniforms: Vec<(Value, u32)>,
        uniform_tz: u32,
        has_write: bool,
        min_lo: u64,
        max_hi: u64,
        max_width: u64,
    }

    let mut footprints = Vec::with_capacity(clusters.len());
    for c in &clusters {
        let cluster_has_write = c.items.iter().any(|(a, _)| a.kind != Kind::Read);
        let max_width = c.items.iter().map(|(a, _)| a.width).max().unwrap_or(0);
        let need_align4 = max_width >= 4;
        let need_align2 = !need_align4 && c.items.iter().any(|(a, _)| a.width == 2);

        if need_align4 && c.uniform_tz < 2 {
            return false;
        }
        if need_align2 && c.uniform_tz < 1 {
            return false;
        }

        let unit_disp = if c.key.tid == [0, 0, 0] && c.key.console_lane == 0 {
            if cluster_has_write {
                return false;
            }
            0
        } else {
            let Some(d) = injective_lane_disp(
                c.key.tid,
                c.key.console_lane,
                [nx, ny, nz],
                group,
                1,
                need_align4,
                need_align2,
            ) else {
                return false;
            };
            d
        };

        let mut spans: Vec<(u64, u64, bool, u64)> = Vec::with_capacity(c.items.len());
        for (a, e) in &c.items {
            let (lo, hi) = if need_align4 {
                if a.width >= 4 && (!e.off.is_multiple_of(4) || !a.width.is_multiple_of(4)) {
                    return false;
                }
                (e.off & !3, (e.off + a.width).next_multiple_of(4))
            } else if need_align2 {
                if a.width == 2 && !e.off.is_multiple_of(2) {
                    return false;
                }
                (e.off & !1, (e.off + a.width).next_multiple_of(2))
            } else {
                (e.off, e.off + a.width)
            };
            spans.push((lo, hi, a.kind != Kind::Read, a.width));
        }
        spans.sort_unstable_by_key(|&(lo, hi, _, _)| (lo, hi));

        // Split non-overlapping sub-arrays that share the same `(base, tid_stride)` when a
        // subsequent offset begins at or past the end of the prior array's full group footprint.
        let mut sub_start = 0usize;
        while sub_start < spans.len() {
            let min_slot = spans[sub_start].0;
            let mut max_slot = spans[sub_start].1;
            let mut sub_write = spans[sub_start].2;
            let mut sub_max_w = spans[sub_start].3;
            let mut sub_end = sub_start + 1;
            while sub_end < spans.len() {
                let (lo, hi, is_w, w) = spans[sub_end];
                let Some(reach) = unit_disp.checked_add(max_slot) else {
                    return false;
                };
                if lo >= reach {
                    break;
                }
                max_slot = max_slot.max(hi);
                sub_write |= is_w;
                sub_max_w = sub_max_w.max(w);
                sub_end += 1;
            }

            let slot_span = max_slot.saturating_sub(min_slot);
            if slot_span == 0 {
                return false;
            }
            if (sub_write || !(c.key.tid == [0, 0, 0] && c.key.console_lane == 0))
                && injective_lane_disp(
                    c.key.tid,
                    c.key.console_lane,
                    [nx, ny, nz],
                    group,
                    slot_span,
                    need_align4,
                    need_align2,
                )
                .is_none()
            {
                return false;
            }
            let Some(max_hi) = unit_disp.checked_add(max_slot) else {
                return false;
            };
            if max_hi > MAX_OFFSET {
                return false;
            }
            footprints.push(Footprint {
                uniforms: c.key.uniforms.clone(),
                uniform_tz: c.uniform_tz,
                has_write: sub_write,
                min_lo: min_slot,
                max_hi,
                max_width: sub_max_w,
            });
            sub_start = sub_end;
        }
    }

    for (i, a) in footprints.iter().enumerate() {
        for b in footprints.iter().skip(i + 1) {
            if !a.has_write && !b.has_write {
                continue;
            }
            if a.uniforms != b.uniforms {
                return false;
            }
            // Compare the already-computed half-open footprint intervals `[min_lo, max_hi)`
            // directly: `ranges_may_overlap` expects single-instruction widths and truncates
            // non-4-multiple aggregate widths (e.g. `n = 33`) down to a multiple of 4 on the
            // aligned path.
            let align4 = a.uniform_tz >= 2 && b.uniform_tz >= 2;
            if (a.min_lo < b.max_hi && b.min_lo < a.max_hi)
                || ((a.max_width >= 4 || b.max_width >= 4) && !align4)
            {
                return false;
            }
        }
    }
    true
}

/// Verifies that `(tid[0..3], console_lane)` maps every thread in `threads` injectively with
/// spacing at least `slot_span` and required byte alignment, returning the maximum byte
/// displacement across all threads in the workgroup.
fn injective_lane_disp(
    tid: [u64; 3],
    console_lane: u64,
    threads: [u64; 3],
    group: u64,
    slot_span: u64,
    need_align4: bool,
    need_align2: bool,
) -> Option<u64> {
    let check_align = |stride: u64| -> bool {
        (!need_align4 || stride.is_multiple_of(4)) && (!need_align2 || stride.is_multiple_of(2))
    };

    if console_lane != 0 {
        if group > 64 || tid != [0, 0, 0] || !check_align(console_lane) || slot_span > console_lane {
            return None;
        }
        return (group - 1).checked_mul(console_lane);
    }

    let mut axes: Vec<(u64, u64)> = Vec::new();
    for d in 0..3 {
        if threads[d] > 1 {
            if tid[d] == 0 || !check_align(tid[d]) {
                return None;
            }
            axes.push((tid[d], threads[d]));
        }
    }
    if axes.is_empty() {
        return None;
    }
    axes.sort_unstable_by_key(|&(c, _)| c);

    let mut running_disp = 0u64;
    for &(stride, count) in &axes {
        let min_next = running_disp.checked_add(slot_span)?;
        if stride < min_next {
            return None;
        }
        running_disp = running_disp.checked_add((count - 1).checked_mul(stride)?)?;
    }
    Some(running_disp)
}

struct AddrCtx<'a> {
    p: &'a Program,
    st: &'a Structured,
    all: &'a [bool],
    cs: ComputeIo,
    idom: Vec<usize>,
    uniform_cfg: Vec<bool>,
    def_inst: HashMap<Value, (usize, usize)>,
    def_phi: HashMap<Value, (usize, usize)>,
    waterfall_loads: HashSet<(usize, usize)>,
    scalar: HashMap<(usize, usize), Address>,
    writes_memory: bool,
    reg_inputs: HashMap<Value, InputKind>,
    /// Memoized acyclic `eval_val` results (never populated when a cycle hit occurred).
    eval_memo: RefCell<HashMap<Value, Option<SymVal>>>,
}

impl<'a> AddrCtx<'a> {
    fn new(
        p: &'a Program,
        st: &'a Structured,
        io: &'a Io,
        res: &'a Resources,
        cs: ComputeIo,
        all: &'a [bool],
    ) -> Self {
        let n = p.blocks.len();
        let order = reverse_postorder(&p.blocks);
        let mut rpo_index = vec![usize::MAX; n];
        for (idx, &b) in order.iter().enumerate() {
            rpo_index[b] = idx;
        }
        let idom = idoms(&p.blocks, &order, &rpo_index);

        let mut def_inst = HashMap::new();
        let mut def_phi = HashMap::new();
        for (b, block) in p.blocks.iter().enumerate() {
            for (pi, phi) in block.phis.iter().enumerate() {
                def_phi.insert(phi.value, (b, pi));
            }
            for (ii, inst) in block.insts.iter().enumerate() {
                for &(_, v) in &inst.writes {
                    def_inst.insert(v, (b, ii));
                }
            }
        }

        let writes_memory = p.blocks.iter().flat_map(|b| &b.insts).any(|inst| {
            let n = inst.name();
            match inst.fields {
                Fields::Buffer { .. } | Fields::Image { .. } => {
                    n.contains("store") || n.contains("atomic")
                }
                Fields::Flat { .. } => !n.starts_with("global_load_"),
                Fields::Smem { .. } => n.contains("store") || n.contains("atomic"),
                _ => false,
            }
        });

        let io_map: HashMap<Value, Input> = io.inputs.iter().copied().collect();
        let user_sgprs = cs.user_sgprs();
        let mut reg_inputs = HashMap::new();
        for &(reg, val) in &p.inputs {
            let kind = match io_map.get(&val).copied() {
                Some(Input::ThreadIdInGroup(c)) if c < 3 => InputKind::Tid(usize::from(c)),
                Some(Input::GroupId(_)) => InputKind::GroupUniform,
                Some(_) => InputKind::NonUniform,
                None => match reg {
                    Reg::S(c) if c < user_sgprs => InputKind::GroupUniform,
                    _ => InputKind::NonUniform,
                },
            };
            reg_inputs.insert(val, kind);
        }

        let waterfall_loads: HashSet<(usize, usize)> = res.waterfall.loads.iter().copied().collect();
        let scalar: HashMap<(usize, usize), Address> = res.scalar.iter().copied().collect();
        let uniform_cfg = compute_uniform_cfg(
            p,
            st,
            all,
            &def_inst,
            &reg_inputs,
            &waterfall_loads,
            &scalar,
            writes_memory,
        );

        Self {
            p,
            st,
            all,
            cs,
            idom,
            uniform_cfg,
            def_inst,
            def_phi,
            waterfall_loads,
            scalar,
            writes_memory,
            reg_inputs,
            eval_memo: RefCell::new(HashMap::new()),
        }
    }

    fn dominates(&self, a: usize, mut b: usize) -> bool {
        if self.idom.get(b).copied().unwrap_or(usize::MAX) == usize::MAX {
            return false;
        }
        loop {
            if a == b {
                return true;
            }
            let d = self.idom.get(b).copied().unwrap_or(usize::MAX);
            if d == b || d == usize::MAX {
                return false;
            }
            b = d;
        }
    }

    fn ds_write_data_uniform(&self, inst: &Inst, use_block: usize, slot: usize) -> bool {
        let Fields::Ds { data, .. } = &inst.fields else {
            return false;
        };
        let Some(op) = data.get(slot) else {
            return false;
        };
        self.is_uniform_operand(inst, op, use_block)
    }

    fn is_uniform_operand(&self, inst: &Inst, op: &Operand, use_block: usize) -> bool {
        match *op {
            Operand::Const(c) => inline(c).is_some(),
            Operand::Literal(_) => true,
            Operand::Scalar { code, .. } if code == NULL => true,
            Operand::Scalar { code, dwords } => {
                if (106..PARKED).contains(&code) {
                    return false;
                }
                (0..dwords).all(|k| {
                    inst.read(Reg::S(code + k))
                        .is_some_and(|v| self.is_uniform_val_at(v, use_block))
                })
            }
            Operand::Vector { reg, dwords } => (0..dwords).all(|k| {
                inst.read(Reg::V(reg + u16::from(k)))
                    .is_some_and(|v| self.is_uniform_val_at(v, use_block))
            }),
            Operand::Attr { .. } => false,
        }
    }

    fn is_uniform_val_at(&self, v: Value, use_block: usize) -> bool {
        let mut visiting = HashSet::new();
        let mut hit_cycle = false;
        if let Some(sym) = self.eval_val(v, use_block, &mut visiting, &mut hit_cycle) {
            match sym {
                SymVal::Const(_) => return true,
                SymVal::Linear(e) if e.tid == [0, 0, 0] && e.console_lane == 0 => return true,
                _ => {}
            }
        }
        if let Some(&(def_b, _)) = self.def_inst.get(&v).or_else(|| self.def_phi.get(&v))
            && !self.dominates(def_b, use_block)
        {
            return false;
        }
        let mut seen = HashSet::new();
        is_group_uniform_val(
            self.p,
            self.st,
            self.all,
            &self.uniform_cfg,
            &self.def_inst,
            &self.def_phi,
            &self.waterfall_loads,
            &self.scalar,
            self.writes_memory,
            &self.reg_inputs,
            v,
            &mut seen,
        )
    }

    fn resolve_ds_addr(
        &self,
        inst: &Inst,
        use_block: usize,
        ds_off: u64,
        width: u64,
    ) -> Option<ResolvedAddr> {
        let Fields::Ds { addr: Some(op), .. } = &inst.fields else {
            return None;
        };
        let mut visiting = HashSet::new();
        let mut hit_cycle = false;
        let sym = self.eval_operand(inst, op, use_block, &mut visiting, &mut hit_cycle)?;
        match sym {
            SymVal::Const(c) => {
                let off = u64::from(c).checked_add(ds_off)?;
                if off.checked_add(width)? > MAX_OFFSET {
                    return None;
                }
                Some(ResolvedAddr {
                    uniforms: Vec::new(),
                    uniform_tz: 32,
                    tid: [0; 3],
                    console_lane: 0,
                    off,
                })
            }
            SymVal::Linear(e) => {
                let off = e.offset.checked_add(ds_off)?;
                if off.checked_add(width)? > MAX_OFFSET {
                    return None;
                }
                Some(ResolvedAddr {
                    uniforms: e.uniforms,
                    uniform_tz: e.uniform_tz,
                    tid: e.tid,
                    console_lane: e.console_lane,
                    off,
                })
            }
            SymVal::MbcntLoZero | SymVal::MbcntHiZero => None,
        }
    }

    fn eval_operand(
        &self,
        inst: &Inst,
        op: &Operand,
        use_block: usize,
        visiting: &mut HashSet<Value>,
        hit_cycle: &mut bool,
    ) -> Option<SymVal> {
        match *op {
            Operand::Const(c) => inline(c).map(SymVal::Const),
            Operand::Literal(x) => Some(SymVal::Const(x)),
            Operand::Scalar { code, .. } if code == NULL => Some(SymVal::Const(0)),
            Operand::Scalar { code, dwords: 1 } if !(106..PARKED).contains(&code) => {
                let v = inst.read(Reg::S(code))?;
                self.eval_val(v, use_block, visiting, hit_cycle)
            }
            Operand::Vector { reg, dwords: 1 } => {
                let v = inst.read(Reg::V(reg))?;
                self.eval_val(v, use_block, visiting, hit_cycle)
            }
            _ => None,
        }
    }

    fn eval_val(
        &self,
        v: Value,
        use_block: usize,
        visiting: &mut HashSet<Value>,
        hit_cycle: &mut bool,
    ) -> Option<SymVal> {
        if let Some(&kind) = self.reg_inputs.get(&v) {
            return match kind {
                InputKind::Tid(c) => Some(self.tid_sym(c)),
                InputKind::GroupUniform => Some(SymVal::Linear(uniform_unit(v, 0))),
                InputKind::NonUniform => None,
            };
        }

        if let Some(&(def_b, pi)) = self.def_phi.get(&v) {
            if !self.uniform_block(def_b) || !self.dominates(def_b, use_block) {
                return None;
            }
            if let Some(cached) = self.eval_memo.borrow().get(&v).cloned() {
                return cached;
            }
            let phi = &self.p.blocks[def_b].phis[pi];
            if !self.p.blocks[def_b].preds.iter().all(|&q| self.uniform_block(q)) {
                self.eval_memo.borrow_mut().insert(v, None);
                return None;
            }
            let mut seen = HashSet::new();
            let uniform_ok = phi.args.iter().all(|&a| {
                is_group_uniform_val(
                    self.p,
                    self.st,
                    self.all,
                    &self.uniform_cfg,
                    &self.def_inst,
                    &self.def_phi,
                    &self.waterfall_loads,
                    &self.scalar,
                    self.writes_memory,
                    &self.reg_inputs,
                    a,
                    &mut seen,
                )
            });
            let res = uniform_ok.then(|| SymVal::Linear(uniform_unit(v, 0)));
            self.eval_memo.borrow_mut().insert(v, res.clone());
            return res;
        }

        let &(def_b, def_i) = self.def_inst.get(&v)?;
        if !self.dominates(def_b, use_block)
            || self.st.guards[def_b][def_i].is_some()
            || self.waterfall_loads.contains(&(def_b, def_i))
        {
            return None;
        }
        if let Some(cached) = self.eval_memo.borrow().get(&v).cloned() {
            return cached;
        }
        if !visiting.insert(v) {
            *hit_cycle = true;
            return None;
        }

        let inst = &self.p.blocks[def_b].insts[def_i];
        let mut sub_cycle = false;
        let folded = self.eval_inst(inst, def_b, v, visiting, &mut sub_cycle);
        visiting.remove(&v);
        let res = if folded.is_some() {
            folded
        } else if self.uniform_block(def_b) {
            let mut seen = HashSet::new();
            if is_group_uniform_val(
                self.p,
                self.st,
                self.all,
                &self.uniform_cfg,
                &self.def_inst,
                &self.def_phi,
                &self.waterfall_loads,
                &self.scalar,
                self.writes_memory,
                &self.reg_inputs,
                v,
                &mut seen,
            ) {
                let tz = uniform_result_tz(inst, v);
                Some(SymVal::Linear(uniform_unit(v, tz)))
            } else {
                None
            }
        } else {
            None
        };
        if sub_cycle {
            *hit_cycle = true;
        } else {
            self.eval_memo.borrow_mut().insert(v, res.clone());
        }
        res
    }

    fn uniform_block(&self, b: usize) -> bool {
        self.all.get(b).copied().unwrap_or(false)
            && self.uniform_cfg.get(b).copied().unwrap_or(false)
    }

    fn tid_sym(&self, c: usize) -> SymVal {
        let count = u64::from(self.cs.threads[c]);
        if count <= 1 {
            return SymVal::Const(0);
        }
        let max_tid = self.cs.threads[c] - 1;
        let active_bits = u32::BITS - max_tid.leading_zeros();
        let active_mask = if active_bits == 32 {
            u32::MAX
        } else {
            (1u32 << active_bits) - 1
        };
        let mut tid = [0u64; 3];
        tid[c] = 1;
        SymVal::Linear(AddrExpr {
            offset: 0,
            uniforms: Vec::new(),
            uniform_tz: 32,
            tid,
            console_lane: 0,
            known_zero: !active_mask,
            max_val: Some(u64::from(max_tid)),
        })
    }

    fn eval_inst(
        &self,
        inst: &Inst,
        def_b: usize,
        val: Value,
        visiting: &mut HashSet<Value>,
        hit_cycle: &mut bool,
    ) -> Option<SymVal> {
        let name = inst.name();
        match &inst.fields {
            Fields::Sop { dst, src, imm } => {
                if !matches!(
                    dst,
                    Some(Operand::Scalar { code, dwords: 1 })
                        if inst.write(Reg::S(*code)) == Some(val)
                ) {
                    return None;
                }
                let mut sop = |k: usize| {
                    src.get(k)
                        .and_then(|op| self.eval_operand(inst, op, def_b, visiting, hit_cycle))
                };
                match name {
                    "s_mov_b32" => sop(0),
                    "s_movk_i32" => Some(SymVal::Const(i32::from(imm.unwrap_or(0) as i16) as u32)),
                    "s_add_u32" | "s_add_i32" => sym_add(sop(0)?, sop(1)?),
                    "s_addk_i32" => {
                        let a = self.eval_operand(inst, dst.as_ref()?, def_b, visiting, hit_cycle)?;
                        let b = SymVal::Const(i32::from(imm.unwrap_or(0) as i16) as u32);
                        sym_add(a, b)
                    }
                    "s_mul_i32" => sym_mul(sop(0)?, sop(1)?),
                    "s_mulk_i32" => {
                        let a = self.eval_operand(inst, dst.as_ref()?, def_b, visiting, hit_cycle)?;
                        let b = SymVal::Const(i32::from(imm.unwrap_or(0) as i16) as u32);
                        sym_mul(a, b)
                    }
                    "s_lshl_b32" => sym_shl(sop(0)?, sop(1)?),
                    "s_lshl1_add_u32" => sym_add(sym_shl(sop(0)?, SymVal::Const(1))?, sop(1)?),
                    "s_lshl2_add_u32" => sym_add(sym_shl(sop(0)?, SymVal::Const(2))?, sop(1)?),
                    "s_lshl3_add_u32" => sym_add(sym_shl(sop(0)?, SymVal::Const(3))?, sop(1)?),
                    "s_lshl4_add_u32" => sym_add(sym_shl(sop(0)?, SymVal::Const(4))?, sop(1)?),
                    "s_and_b32" => sym_and(sop(0)?, sop(1)?),
                    "s_or_b32" => sym_or(sop(0)?, sop(1)?),
                    _ => None,
                }
            }
            Fields::Valu(v) => {
                if has_valu_modifiers(v)
                    || !matches!(
                        v.dst,
                        Some(Operand::Vector { reg, dwords: 1 })
                            if inst.write(Reg::V(reg)) == Some(val)
                    )
                {
                    return None;
                }
                let mut src = |k: usize| {
                    v.src
                        .get(k)
                        .and_then(|op| self.eval_operand(inst, op, def_b, visiting, hit_cycle))
                };
                match name {
                    "v_mov_b32" => src(0),
                    "v_add_nc_u32" | "v_add_u32" | "v_add_co_u32" => sym_add(src(0)?, src(1)?),
                    "v_add3_u32" => sym_add(sym_add(src(0)?, src(1)?)?, src(2)?),
                    "v_mul_lo_u32" => sym_mul(src(0)?, src(1)?),
                    "v_mul_u32_u24" | "v_mul_i32_i24" => {
                        let signed = name.ends_with("i24");
                        sym_mul24(src(0)?, src(1)?, signed)
                    }
                    "v_mad_u32_u24" | "v_mad_i32_i24" => {
                        let signed = name.ends_with("i24");
                        let prod = sym_mul24(src(0)?, src(1)?, signed)?;
                        sym_add(prod, src(2)?)
                    }
                    "v_lshlrev_b32" => sym_shl(src(1)?, src(0)?),
                    "v_lshl_add_u32" => sym_add(sym_shl(src(0)?, src(1)?)?, src(2)?),
                    "v_add_lshl_u32" => sym_shl(sym_add(src(0)?, src(1)?)?, src(2)?),
                    "v_lshl_or_b32" => sym_or(sym_shl(src(0)?, src(1)?)?, src(2)?),
                    "v_and_b32" => sym_and(src(0)?, src(1)?),
                    "v_or_b32" => sym_or(src(0)?, src(1)?),
                    "v_bfe_u32" => match (src(0)?, src(1)?, src(2)?) {
                        (x, SymVal::Const(0), SymVal::Const(w)) => {
                            let w = w & 31;
                            if w == 0 {
                                Some(SymVal::Const(0))
                            } else {
                                let mask = (1u32 << w) - 1;
                                sym_and(x, SymVal::Const(mask))
                            }
                        }
                        _ => None,
                    },
                    "v_mbcnt_lo_u32_b32" => match (src(0)?, src(1)?) {
                        (SymVal::Const(u32::MAX), SymVal::Const(0)) => Some(SymVal::MbcntLoZero),
                        (SymVal::Const(u32::MAX), SymVal::MbcntHiZero) => Some(console_lane_sym()),
                        _ => None,
                    },
                    "v_mbcnt_hi_u32_b32" => match (src(0)?, src(1)?) {
                        (SymVal::Const(u32::MAX), SymVal::Const(0)) => Some(SymVal::MbcntHiZero),
                        (SymVal::Const(u32::MAX), SymVal::MbcntLoZero) => Some(console_lane_sym()),
                        _ => None,
                    },
                    _ => None,
                }
            }
            _ => None,
        }
    }
}

fn has_valu_modifiers(v: &crate::gfx10::Valu) -> bool {
    v.neg != 0
        || v.abs != 0
        || v.neg_hi != 0
        || v.opsel != 0
        || v.opsel_hi != 0
        || v.clamp
        || v.omod != 0
        || v.sdwa.is_some()
        || v.dpp.is_some()
}

fn uniform_unit(val: Value, tz: u32) -> AddrExpr {
    let known_zero = if tz >= 32 {
        u32::MAX
    } else if tz == 0 {
        0
    } else {
        (1u32 << tz) - 1
    };
    AddrExpr {
        offset: 0,
        uniforms: vec![(val, 1)],
        uniform_tz: tz,
        tid: [0; 3],
        console_lane: 0,
        known_zero,
        max_val: None,
    }
}

fn console_lane_sym() -> SymVal {
    SymVal::Linear(AddrExpr {
        offset: 0,
        uniforms: Vec::new(),
        uniform_tz: 32,
        tid: [0; 3],
        console_lane: 1,
        known_zero: !63,
        max_val: Some(63),
    })
}

fn known_zero_of(s: &SymVal) -> u32 {
    match s {
        SymVal::Const(c) => !c,
        SymVal::Linear(e) => e.known_zero,
        SymVal::MbcntLoZero | SymVal::MbcntHiZero => !63,
    }
}

fn max_u24_bound(s: &SymVal, signed: bool) -> Option<u64> {
    let limit = if signed { 1u64 << 23 } else { 1u64 << 24 };
    let v = match s {
        SymVal::Const(c) => u64::from(*c),
        SymVal::Linear(e) => e.max_val?,
        SymVal::MbcntLoZero | SymVal::MbcntHiZero => 63,
    };
    (v < limit).then_some(v)
}

fn merge_uniforms(a: &[(Value, u32)], b: &[(Value, u32)]) -> Option<Vec<(Value, u32)>> {
    let mut out: Vec<(Value, u32)> = Vec::with_capacity(a.len() + b.len());
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        match a[i].0.0.cmp(&b[j].0.0) {
            std::cmp::Ordering::Less => {
                out.push(a[i]);
                i += 1;
            }
            std::cmp::Ordering::Greater => {
                out.push(b[j]);
                j += 1;
            }
            std::cmp::Ordering::Equal => {
                let sum = a[i].1.checked_add(b[j].1)?;
                out.push((a[i].0, sum));
                i += 1;
                j += 1;
            }
        }
    }
    out.extend_from_slice(&a[i..]);
    out.extend_from_slice(&b[j..]);
    Some(out)
}

fn tz_mask(tz: u32) -> u32 {
    if tz >= 32 {
        u32::MAX
    } else if tz == 0 {
        0
    } else {
        (1u32 << tz) - 1
    }
}

fn sym_add(a: SymVal, b: SymVal) -> Option<SymVal> {
    match (a, b) {
        (SymVal::Const(x), SymVal::Const(y)) => Some(SymVal::Const(x.wrapping_add(y))),
        (SymVal::Linear(mut e), SymVal::Const(c)) | (SymVal::Const(c), SymVal::Linear(mut e)) => {
            if u64::from(c) >= MAX_OFFSET {
                return None;
            }
            let off = e.offset.checked_add(u64::from(c))?;
            if off >= MAX_OFFSET {
                return None;
            }
            let tz = e.known_zero.trailing_ones().min(c.trailing_zeros());
            e.offset = off;
            e.known_zero = tz_mask(tz);
            e.max_val = e
                .max_val
                .and_then(|m| m.checked_add(u64::from(c)))
                .filter(|&m| m <= u64::from(u32::MAX));
            Some(SymVal::Linear(e))
        }
        (SymVal::Linear(ea), SymVal::Linear(eb)) => {
            let off = ea.offset.checked_add(eb.offset)?;
            if off >= MAX_OFFSET {
                return None;
            }
            let uniforms = merge_uniforms(&ea.uniforms, &eb.uniforms)?;
            let uniform_tz = ea.uniform_tz.min(eb.uniform_tz);
            let mut tid = [0u64; 3];
            for d in 0..3 {
                tid[d] = ea.tid[d].checked_add(eb.tid[d])?;
                if tid[d] >= MAX_OFFSET {
                    return None;
                }
            }
            let console_lane = ea.console_lane.checked_add(eb.console_lane)?;
            if console_lane >= MAX_OFFSET {
                return None;
            }
            let tz = ea.known_zero.trailing_ones().min(eb.known_zero.trailing_ones());
            let max_val = match (ea.max_val, eb.max_val) {
                (Some(ma), Some(mb)) => ma.checked_add(mb).filter(|&m| m <= u64::from(u32::MAX)),
                _ => None,
            };
            Some(SymVal::Linear(AddrExpr {
                offset: off,
                uniforms,
                uniform_tz,
                tid,
                console_lane,
                known_zero: tz_mask(tz),
                max_val,
            }))
        }
        _ => None,
    }
}

fn sym_shl(x: SymVal, shift: SymVal) -> Option<SymVal> {
    let SymVal::Const(raw) = shift else {
        return None;
    };
    let s = raw & 31;
    match x {
        SymVal::Const(c) => Some(SymVal::Const(c.wrapping_shl(s))),
        SymVal::Linear(mut e) => {
            if s > 20 {
                return None;
            }
            let factor_u64 = 1u64 << s;
            let factor_u32 = u32::try_from(factor_u64).ok()?;
            let off = e.offset.checked_mul(factor_u64)?;
            if off >= MAX_OFFSET {
                return None;
            }
            for (_, coeff) in &mut e.uniforms {
                *coeff = coeff.checked_mul(factor_u32)?;
            }
            e.uniform_tz = if e.uniforms.is_empty() {
                32
            } else {
                e.uniform_tz.saturating_add(s).min(32)
            };
            for c in &mut e.tid {
                *c = c.checked_mul(factor_u64)?;
                if *c >= MAX_OFFSET {
                    return None;
                }
            }
            e.console_lane = e.console_lane.checked_mul(factor_u64)?;
            if e.console_lane >= MAX_OFFSET {
                return None;
            }
            e.offset = off;
            e.known_zero = e.known_zero.wrapping_shl(s) | tz_mask(s);
            e.max_val = e
                .max_val
                .and_then(|m| m.checked_mul(factor_u64))
                .filter(|&m| m <= u64::from(u32::MAX));
            Some(SymVal::Linear(e))
        }
        _ => None,
    }
}

fn sym_mul(a: SymVal, b: SymVal) -> Option<SymVal> {
    match (a, b) {
        (SymVal::Const(x), SymVal::Const(y)) => Some(SymVal::Const(x.wrapping_mul(y))),
        (SymVal::Linear(mut e), SymVal::Const(k)) | (SymVal::Const(k), SymVal::Linear(mut e)) => {
            if k == 0 {
                return Some(SymVal::Const(0));
            }
            let k64 = u64::from(k);
            if k64 >= MAX_OFFSET {
                return None;
            }
            let off = e.offset.checked_mul(k64)?;
            if off >= MAX_OFFSET {
                return None;
            }
            for (_, coeff) in &mut e.uniforms {
                *coeff = coeff.checked_mul(k)?;
            }
            e.uniform_tz = if e.uniforms.is_empty() {
                32
            } else {
                e.uniform_tz.saturating_add(k.trailing_zeros()).min(32)
            };
            for c in &mut e.tid {
                *c = c.checked_mul(k64)?;
                if *c >= MAX_OFFSET {
                    return None;
                }
            }
            e.console_lane = e.console_lane.checked_mul(k64)?;
            if e.console_lane >= MAX_OFFSET {
                return None;
            }
            e.offset = off;
            let tz = e
                .known_zero
                .trailing_ones()
                .saturating_add(k.trailing_zeros())
                .min(32);
            e.known_zero = tz_mask(tz);
            e.max_val = e
                .max_val
                .and_then(|m| m.checked_mul(k64))
                .filter(|&m| m <= u64::from(u32::MAX));
            Some(SymVal::Linear(e))
        }
        _ => None,
    }
}

fn sym_mul24(a: SymVal, b: SymVal, signed: bool) -> Option<SymVal> {
    max_u24_bound(&a, signed)?;
    max_u24_bound(&b, signed)?;
    sym_mul(a, b)
}

fn sym_and(a: SymVal, b: SymVal) -> Option<SymVal> {
    match (a, b) {
        (SymVal::Const(x), SymVal::Const(y)) => Some(SymVal::Const(x & y)),
        (SymVal::Linear(e), SymVal::Const(mask)) | (SymVal::Const(mask), SymVal::Linear(e)) => {
            let active = !e.known_zero;
            ((mask & active) == active).then_some(SymVal::Linear(e))
        }
        _ => None,
    }
}

fn sym_or(a: SymVal, b: SymVal) -> Option<SymVal> {
    if let (SymVal::Const(x), SymVal::Const(y)) = (&a, &b) {
        return Some(SymVal::Const(x | y));
    }
    let active_a = !known_zero_of(&a);
    let active_b = !known_zero_of(&b);
    if (active_a & active_b) != 0 {
        return None;
    }
    let SymVal::Linear(mut e) = sym_add(a, b)? else {
        return None;
    };
    e.known_zero = !(active_a | active_b);
    Some(SymVal::Linear(e))
}

/// Computes blocks reachable from entry using only group-uniform scalar branches and `all` blocks.
#[allow(clippy::too_many_arguments)]
fn compute_uniform_cfg(
    p: &Program,
    st: &Structured,
    all: &[bool],
    def_inst: &HashMap<Value, (usize, usize)>,
    reg_inputs: &HashMap<Value, InputKind>,
    waterfall_loads: &HashSet<(usize, usize)>,
    scalar: &HashMap<(usize, usize), Address>,
    writes_memory: bool,
) -> Vec<bool> {
    let n = p.blocks.len();
    let mut bad_branch = vec![false; n];
    for (b, block) in p.blocks.iter().enumerate().take(st.exits.len()) {
        if !all[b] {
            continue;
        }
        if let LaneExit::Branch {
            taken,
            not_taken,
            when,
        } = st.exits[b]
        {
            let scalar_or_wide = st.wide.contains(&b)
                || st
                    .bools
                    .support(when)
                    .iter()
                    .all(|a| matches!(a, Atom::Uniform(_)))
                || (all[taken] && all[not_taken]);
            if scalar_or_wide {
                bad_branch[b] = !is_uniform_branch(
                    p,
                    st,
                    all,
                    def_inst,
                    reg_inputs,
                    waterfall_loads,
                    scalar,
                    writes_memory,
                    block,
                );
            }
        }
    }

    // Propagate conservatively: any block downstream of a non-group-uniform scalar/wide branch
    // is marked non-uniform.
    let mut non_uniform = vec![false; n];
    let mut queue = VecDeque::new();
    for b in 0..n {
        if bad_branch[b]
            && let LaneExit::Branch {
                taken, not_taken, ..
            } = st.exits[b]
        {
            for t in [taken, not_taken] {
                if !non_uniform[t] {
                    non_uniform[t] = true;
                    queue.push_back(t);
                }
            }
        }
    }
    while let Some(b) = queue.pop_front() {
        for t in p.blocks[b].exit.successors() {
            if !non_uniform[t] {
                non_uniform[t] = true;
                queue.push_back(t);
            }
        }
    }
    all.iter().enumerate().map(|(b, &a)| a && !non_uniform[b]).collect()
}

#[allow(clippy::too_many_arguments)]
fn is_uniform_branch(
    p: &Program,
    st: &Structured,
    all: &[bool],
    def_inst: &HashMap<Value, (usize, usize)>,
    reg_inputs: &HashMap<Value, InputKind>,
    waterfall_loads: &HashSet<(usize, usize)>,
    scalar: &HashMap<(usize, usize), Address>,
    writes_memory: bool,
    block: &Block,
) -> bool {
    let Some(last) = block.insts.last() else {
        return false;
    };
    if !last.name().starts_with("s_cbranch_scc") {
        return false;
    }
    let Some(scc) = last.read(Reg::Scc) else {
        return false;
    };
    let all_true = vec![true; p.blocks.len()];
    let def_phi = HashMap::new();
    let mut seen = HashSet::new();
    is_group_uniform_val(
        p,
        st,
        all,
        &all_true,
        def_inst,
        &def_phi,
        waterfall_loads,
        scalar,
        writes_memory,
        reg_inputs,
        scc,
        &mut seen,
    )
}

#[allow(clippy::too_many_arguments)]
fn is_group_uniform_val(
    p: &Program,
    st: &Structured,
    all: &[bool],
    uniform_cfg: &[bool],
    def_inst: &HashMap<Value, (usize, usize)>,
    def_phi: &HashMap<Value, (usize, usize)>,
    waterfall_loads: &HashSet<(usize, usize)>,
    scalar: &HashMap<(usize, usize), Address>,
    writes_memory: bool,
    reg_inputs: &HashMap<Value, InputKind>,
    v: Value,
    seen: &mut HashSet<Value>,
) -> bool {
    if let Some(&kind) = reg_inputs.get(&v) {
        return kind == InputKind::GroupUniform;
    }
    if !seen.insert(v) {
        return true;
    }

    if let Some(&(b, pi)) = def_phi.get(&v) {
        if !all[b] || !uniform_cfg[b] {
            return false;
        }
        if !p.blocks[b].preds.iter().all(|&q| all[q] && uniform_cfg[q]) {
            return false;
        }
        return p.blocks[b].phis[pi].args.iter().all(|&a| {
            is_group_uniform_val(
                p,
                st,
                all,
                uniform_cfg,
                def_inst,
                def_phi,
                waterfall_loads,
                scalar,
                writes_memory,
                reg_inputs,
                a,
                seen,
            )
        });
    }

    let Some(&(b, i)) = def_inst.get(&v) else {
        return false;
    };
    if !all[b] || !uniform_cfg[b] || st.guards[b][i].is_some() || waterfall_loads.contains(&(b, i)) {
        return false;
    }
    let inst = &p.blocks[b].insts[i];
    let name = inst.name();
    let check_op = |op: &Operand, seen: &mut HashSet<Value>| -> bool {
        match *op {
            Operand::Const(c) => inline(c).is_some(),
            Operand::Literal(_) => true,
            Operand::Scalar { code, .. } if code == NULL => true,
            Operand::Scalar { code, dwords } => {
                if (106..PARKED).contains(&code) {
                    return false;
                }
                (0..dwords).all(|k| {
                    inst.read(Reg::S(code + k)).is_some_and(|rv| {
                        is_group_uniform_val(
                            p,
                            st,
                            all,
                            uniform_cfg,
                            def_inst,
                            def_phi,
                            waterfall_loads,
                            scalar,
                            writes_memory,
                            reg_inputs,
                            rv,
                            seen,
                        )
                    })
                })
            }
            Operand::Vector { reg, dwords } => (0..dwords).all(|k| {
                inst.read(Reg::V(reg + u16::from(k))).is_some_and(|rv| {
                    is_group_uniform_val(
                        p,
                        st,
                        all,
                        uniform_cfg,
                        def_inst,
                        def_phi,
                        waterfall_loads,
                        scalar,
                        writes_memory,
                        reg_inputs,
                        rv,
                        seen,
                    )
                })
            }),
            Operand::Attr { .. } => false,
        }
    };

    match &inst.fields {
        Fields::Sop { src, .. } => {
            if matches!(
                name,
                "s_memtime" | "s_memrealtime" | "s_getreg_b32" | "s_getpc_b64" | "s_sendmsg"
            ) || name.contains("readfirstlane")
                || name.contains("readlane")
            {
                return false;
            }
            if src.iter().any(|op| {
                matches!(*op, Operand::Attr { .. })
                    || matches!(*op, Operand::Const(c) if inline(c).is_none() && c != 253)
            }) {
                return false;
            }
            inst.reads.iter().all(|&(r, rv)| match r {
                Reg::S(c) if (106..PARKED).contains(&c) => false,
                Reg::Scc | Reg::S(_) | Reg::V(_) => is_group_uniform_val(
                    p,
                    st,
                    all,
                    uniform_cfg,
                    def_inst,
                    def_phi,
                    waterfall_loads,
                    scalar,
                    writes_memory,
                    reg_inputs,
                    rv,
                    seen,
                ),
            })
        }
        Fields::Smem {
            base,
            soffset,
            cache,
            ..
        } => {
            let immutable_source = scalar.get(&(b, i)).is_some_and(|a| {
                a.param == CODE || (a.param != MEMORY && a.dynamic.is_none() && !writes_memory)
            });
            name.starts_with("s_load_dword")
                && !cache.glc
                && !cache.slc
                && immutable_source
                && check_op(base, seen)
                && check_op(soffset, seen)
        }
        Fields::Valu(valu) => {
            let is_primary_dst = match valu.dst {
                Some(Operand::Vector { reg, dwords }) => {
                    (0..dwords).any(|k| inst.write(Reg::V(reg + u16::from(k))) == Some(v))
                }
                Some(Operand::Scalar { code, dwords }) => {
                    (0..dwords).any(|k| inst.write(Reg::S(code + k)) == Some(v))
                }
                _ => false,
            };
            let safe_valu = matches!(
                name,
                "v_mov_b32"
                    | "v_add_nc_u32"
                    | "v_add_u32"
                    | "v_add_co_u32"
                    | "v_add3_u32"
                    | "v_sub_nc_u32"
                    | "v_subrev_nc_u32"
                    | "v_sub_co_u32"
                    | "v_subrev_co_u32"
                    | "v_mul_lo_u32"
                    | "v_mul_hi_u32"
                    | "v_mul_hi_i32"
                    | "v_mul_u32_u24"
                    | "v_mul_i32_i24"
                    | "v_mad_u32_u24"
                    | "v_mad_i32_i24"
                    | "v_lshlrev_b32"
                    | "v_lshrrev_b32"
                    | "v_ashrrev_i32"
                    | "v_lshl_add_u32"
                    | "v_add_lshl_u32"
                    | "v_lshl_or_b32"
                    | "v_and_b32"
                    | "v_or_b32"
                    | "v_xor_b32"
                    | "v_and_or_b32"
                    | "v_or3_b32"
                    | "v_xor3_b32"
                    | "v_xad_u32"
                    | "v_bfe_u32"
                    | "v_bfe_i32"
                    | "v_bfi_b32"
                    | "v_bfrev_b32"
                    | "v_bcnt_u32_b32"
                    | "v_min_u32"
                    | "v_max_u32"
                    | "v_min_i32"
                    | "v_max_i32"
                    | "v_min3_u32"
                    | "v_max3_u32"
                    | "v_min3_i32"
                    | "v_max3_i32"
                    | "v_med3_u32"
                    | "v_med3_i32"
                    | "v_alignbit_b32"
                    | "v_alignbyte_b32"
            );
            if has_valu_modifiers(valu) || !safe_valu || !is_primary_dst {
                return false;
            }
            let bad_read = inst.reads.iter().any(|&(r, _)| match r {
                Reg::Scc => true,
                Reg::S(c) => (106..PARKED).contains(&c) && c != EXEC && c != EXEC + 1,
                _ => false,
            });
            !bad_read && valu.src.iter().all(|op| check_op(op, seen))
        }
        _ => false,
    }
}

fn uniform_result_tz(inst: &Inst, v: Value) -> u32 {
    let const_op = |op: &Operand| match *op {
        Operand::Const(c) => inline(c),
        Operand::Literal(x) => Some(x),
        Operand::Scalar { code, .. } if code == NULL => Some(0),
        _ => None,
    };
    match (inst.name(), &inst.fields) {
        (
            "s_and_b32",
            Fields::Sop {
                dst: Some(Operand::Scalar { code, dwords: 1 }),
                src,
                ..
            },
        ) if inst.write(Reg::S(*code)) == Some(v) => src
            .iter()
            .filter_map(const_op)
            .map(u32::trailing_zeros)
            .max()
            .unwrap_or(0),
        ("v_and_b32", Fields::Valu(valu))
            if matches!(
                valu.dst,
                Some(Operand::Vector { reg, dwords: 1 }) if inst.write(Reg::V(reg)) == Some(v)
            ) =>
        {
            valu.src
                .iter()
                .filter_map(const_op)
                .map(u32::trailing_zeros)
                .max()
                .unwrap_or(0)
        }
        (
            "s_lshl_b32",
            Fields::Sop {
                dst: Some(Operand::Scalar { code, dwords: 1 }),
                src,
                ..
            },
        ) if inst.write(Reg::S(*code)) == Some(v) => {
            src.get(1).and_then(const_op).map_or(0, |s| s & 31)
        }
        ("v_lshlrev_b32", Fields::Valu(valu))
            if matches!(
                valu.dst,
                Some(Operand::Vector { reg, dwords: 1 }) if inst.write(Reg::V(reg)) == Some(v)
            ) =>
        {
            valu.src.first().and_then(const_op).map_or(0, |s| s & 31)
        }
        _ => 0,
    }
}

#[cfg(test)]
#[path = "../../tests/unit/emit/lds.rs"]
mod tests;
