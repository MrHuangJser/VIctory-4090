//! Clean-up of a finished module before it is written: the lowering emits
//! one instruction after another as the console code names them, and
//! nothing stands between it and the driver's compiler. Every pass here is
//! exact: the module computes the same values and has the same effects for
//! every input.
//!
//! - [`DEAD`]: instructions without an effect whose result nothing reads
//!   are left out (the lowering computes every dword of every register a
//!   console instruction writes; a guarded write reads the register's old
//!   value whether anything reads the new one or not).
//! - [`FOLD`]: integer arithmetic on constants is done here, and identities
//!   (`x + 0`, `x & -1`, a select between a value and itself, a cast there
//!   and back, a join of one value) give their operand. Float arithmetic is
//!   left alone: `x + 0.0` and `x * 1.0` are not `x` for every `x`.
//! - [`REUSE`]: an instruction without an effect whose operands are those
//!   of an earlier one that every path to it has run gives that one's
//!   result (a descriptor handle made again in each block, an index clamped
//!   again, a register read as a float again).
//! - [`FACTS`]: in the blocks only one side of a branch leads to, the
//!   branch's condition is that side's constant, and so is what the
//!   condition was made of (both terms of an `and` that held, the opposite
//!   comparison). The lowering branches on a lane's condition and then
//!   guards each instruction behind the branch with the same condition.
//! - [`LOADS`]: within a block, a read of the same place as an earlier read
//!   gives that one's result while no store, atomic, barrier or other call
//!   with an effect stands between them (another thread's unsynchronised
//!   store may fall between any two reads or before both: the title's code
//!   cannot tell which).
//!
//! Which passes run is `emit::shader_opt()` (`VICTORY_SHADER_OPT`), part of
//! the translation and so of the shader cache's key.

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hash, Hasher};

/// Fast non-cryptographic hasher for integer/enum keys inside [`Module::merge`].
#[derive(Default)]
struct Fx(u64);

impl Hasher for Fx {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.write_u64(u64::from(b));
        }
    }

    fn write_u8(&mut self, n: u8) {
        self.write_u64(u64::from(n));
    }

    fn write_u32(&mut self, n: u32) {
        self.write_u64(u64::from(n));
    }

    fn write_u64(&mut self, n: u64) {
        self.0 = (self.0.rotate_left(5) ^ n).wrapping_mul(0x517c_c1b7_2722_0a95);
    }

    fn write_usize(&mut self, n: usize) {
        self.write_u64(n as u64);
    }
}

type FxMap<K, V> = HashMap<K, V, BuildHasherDefault<Fx>>;

use super::{
    Attr, Bin, Cast, Const, Func, Inst, MdDef, Module, Op, Tag, Term, Ty, TypeDef, V,
    for_each_operand, pred, successors,
};

pub(crate) mod guarded;

/// Dead-code elimination.
pub const DEAD: u32 = 1;
/// Constants folded, identities removed.
pub const FOLD: u32 = 2;
/// One instruction for one value.
pub const REUSE: u32 = 4;
/// What a branch taken says about its condition.
pub const FACTS: u32 = 8;
/// One read for one place within a block, while nothing is stored.
pub const LOADS: u32 = 16;
/// Not a pass over the module: the lowering of a first-lane read in a
/// wave64 program run as two host waves skips the exchange that asks which
/// half has a lane where every lane is in EXEC (`lower.rs`,
/// `v_readfirstlane_b32`).
pub const FIRST: u32 = 32;
/// Not a pass over the module either: the lowering reads the dwords of one
/// console load (`s_buffer_load_dwordx2` to `x16` from an SRV, a
/// `global_load_dwordx2` to `x4`) by one call for every four of them, not
/// by a call each (`lower.rs`, `raw_dwords`). The same bytes are read.
/// From fxceless/victory-fork c36971b2. On an RX 7900 XTX it is worth nothing:
/// the yard's frame replayed turn by turn, dispatches and draws 18.47 -> 18.45
/// ms (12 loops) and 18.23 -> 18.16 (5 loops): the driver joins the loads.
pub const WIDE: u32 = 64;
/// The passes over the module.
pub const MODULE: u32 = DEAD | FOLD | REUSE | FACTS | LOADS;
/// Every pass.
pub const ALL: u32 = MODULE | FIRST | WIDE;
/// The passes that run when nothing says which: every pass including [`WIDE`]
/// (cuts RTX 5080 `GPU_busy` by ~1.1-2.0 ms across gameplay draw buckets and
/// halves scalar `rawBufferLoad` counts across top shaders).
pub const DEFAULT: u32 = ALL;

/// Register-lifetime compression mode for [`Module::sink_and_rematerialize`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SinkRematMode {
    None,
    CrossBlockAndRemat,
    CrossBlockRematAndIntraBlock,
}

/// Pure generic register-pressure optimization profile (`OptProfile::Auto`
/// selects strictly by CFG peak live scalars and invariant heap handle count;
/// zero per-game hash tables).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OptProfile {
    Auto,
    Standard,
    WideLoads,
    Balanced,
}

/// Normalized `VICTORY_SINK_REMAT` setting for `translation_fingerprint()`:
/// `0` = off, `1` = `Auto` heuristic (default), `2` = full (`CrossBlockRematAndIntraBlock`).
pub(crate) fn sink_remat_setting() -> u8 {
    static MODE: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| match std::env::var("VICTORY_SINK_REMAT").ok().as_deref().map(str::trim) {
        Some(v)
            if v == "0"
                || v.eq_ignore_ascii_case("off")
                || v.eq_ignore_ascii_case("false") =>
        {
            0
        }
        Some("2") => 2,
        _ => 1,
    })
}

/// What the instructions a module writes use, of the features a shader
/// declares by flag (the validator's "flags must match usage").
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Usage {
    /// A wave or quad operation.
    pub wave_ops: bool,
    /// A rasterizer ordered view.
    pub rovs: bool,
    /// A 64-bit integer, as a result or an operand.
    pub int64: bool,
    /// A typed load of several components from a UAV.
    pub typed_uav_loads: bool,
    /// A handle from the view heap.
    pub heap_views: bool,
    /// A handle from the sampler heap.
    pub heap_samplers: bool,
    /// A 64-bit atomic.
    pub atomic64: bool,
    /// DXR 1.1 inline raytracing (`RayQuery`).
    pub raytracing_tier_1_1: bool,
    /// A `dx.op.discard` call.
    pub discard: bool,
    /// A UAV store, atomic, or counter update.
    pub uav_writes: bool,
}

/// Inline small argument list for [`Key::Call`] and [`Key::Gep`]: avoids
/// heap `Vec` allocation + clone on 99%+ of DXIL intrinsics and GEPs.
#[derive(Debug, Clone)]
enum SmallArgs {
    Inline([V; 6], u8),
    Heap(Box<[V]>),
}

impl SmallArgs {
    fn from_slice(args: &[V]) -> Self {
        if args.len() <= 6 {
            let mut buf = [V::Inst(0); 6];
            buf[..args.len()].copy_from_slice(args);
            Self::Inline(buf, args.len() as u8)
        } else {
            Self::Heap(args.into())
        }
    }

    #[inline]
    fn as_slice(&self) -> &[V] {
        match self {
            Self::Inline(buf, len) => &buf[..usize::from(*len)],
            Self::Heap(boxed) => boxed,
        }
    }
}

impl PartialEq for SmallArgs {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl Eq for SmallArgs {}

impl Hash for SmallArgs {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_slice().hash(state);
    }
}

/// What makes two instructions without an effect the same value.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Key {
    Bin(u8, u8, V, V),
    Cast(u8, Ty, V),
    Cmp(u8, V, V),
    Select(V, V, V),
    Extract(V, u32),
    Call(u32, SmallArgs),
    Gep(Ty, V, SmallArgs),
    Load(V),
}

/// The blocks reached from the entry, each after the blocks that dominate
/// it, and each block's children in the dominator tree.
struct Tree {
    order: Vec<usize>,
    children: Vec<Vec<usize>>,
    /// Per block: the reached blocks that branch to it, once per edge.
    preds: Vec<Vec<usize>>,
    idom: Vec<usize>,
    number: Vec<usize>,
}

impl Tree {
    fn dominates(&self, a: usize, mut b: usize) -> bool {
        if a == b {
            return true;
        }
        let na = self.number[a];
        if na == usize::MAX || self.number[b] == usize::MAX {
            return false;
        }
        while self.number[b] > na {
            b = self.idom[b];
        }
        a == b
    }

    fn common(&self, mut a: usize, mut b: usize) -> usize {
        if self.number[a] == usize::MAX || self.number[b] == usize::MAX {
            return 0;
        }
        while a != b {
            while self.number[a] > self.number[b] {
                a = self.idom[a];
            }
            while self.number[b] > self.number[a] {
                b = self.idom[b];
            }
        }
        a
    }
}

/// The comparison that holds exactly when `p` does not (floats 0-15,
/// integers 32-41).
fn opposite(p: u8) -> u8 {
    match p {
        0..=15 => 15 - p,
        pred::EQ => pred::NE,
        pred::NE => pred::EQ,
        pred::IUGT => pred::IULE,
        pred::IULE => pred::IUGT,
        pred::IUGE => pred::IULT,
        pred::IULT => pred::IUGE,
        pred::SGT => pred::SLE,
        pred::SLE => pred::SGT,
        pred::SGE => pred::SLT,
        _ => pred::SGE,
    }
}

/// The comparison that holds when `a` and `b` are swapped (`a p b` <=> `b swap(p) a`).
fn swap_pred(p: u8) -> u8 {
    match p {
        pred::EQ => pred::EQ,
        pred::NE => pred::NE,
        pred::IUGT => pred::IULT,
        pred::IULT => pred::IUGT,
        pred::IUGE => pred::IULE,
        pred::IULE => pred::IUGE,
        pred::SGT => pred::SLT,
        pred::SLT => pred::SGT,
        pred::SGE => pred::SLE,
        pred::SLE => pred::SGE,
        other => other,
    }
}

/// What holds in the block being walked: values that are a known bit there,
/// and comparisons (by their operands) with a known outcome.
#[derive(Default)]
struct Facts {
    bits: FxMap<V, bool>,
    compares: FxMap<(u8, V, V), bool>,
}

/// The facts a block added, to forget when its part of the tree is done.
#[derive(Default)]
struct Learned {
    bits: Vec<V>,
    compares: Vec<(u8, V, V)>,
}

/// Exact static IEEE-754 `f32` value properties tracked across SSA values in [`Module::merge`].
/// Every bit is guaranteed sound across all 2^32 bit patterns (including `-0.0`, `±Inf`, and `NaN`).
const F_NONNEG: u8 = 1 << 0; // sign bit is guaranteed 0 (cannot be negative or -0.0)
const F_FINITE: u8 = 1 << 1; // exponent != 0xff (cannot be ±Inf or NaN)
const F_NONZERO: u8 = 1 << 2; // magnitude bits != 0 (cannot be +0.0 or -0.0)
const F_BOUNDED: u8 = 1 << 3; // finite with |x| <= 2^59 (sum/product/fmad of two cannot overflow f32)
const F_UNIT: u8 = 1 << 4; // finite with |x| <= 1.0 (closed under multiplication)
/// Sign bit is guaranteed 0 without relying on any `max_min`/`legacy_mul`
/// zero-sign guard (invariant under simultaneous zero-sign stripping).
const F_STRICT_NONNEG: u8 = 1 << 5;
const F_SMALL: u8 = 1 << 6; // finite with |x| <= 2^16 = 65536.0
const F_MEDIUM: u8 = 1 << 7; // finite with |x| <= 2^29 = 536_870_912.0
const F_ALL: u8 = F_NONNEG | F_FINITE | F_NONZERO | F_BOUNDED | F_UNIT | F_STRICT_NONNEG | F_SMALL | F_MEDIUM;

fn f32_const_props(bits: u32) -> u8 {
    let mag = bits & 0x7FFF_FFFF;
    let mut p = 0u8;
    if bits & 0x8000_0000 == 0 {
        p |= F_NONNEG | F_STRICT_NONNEG;
    }
    if (bits & 0x7F80_0000) != 0x7F80_0000 {
        p |= F_FINITE;
    }
    if mag != 0 {
        p |= F_NONZERO;
    }
    // 2^59 = 0x5D00_0000, 2^29 = 0x4E00_0000, 2^16 = 0x4780_0000, 1.0 = 0x3F80_0000.
    if mag <= 0x5D00_0000 {
        p |= F_BOUNDED | F_FINITE;
    }
    if mag <= 0x4E00_0000 {
        p |= F_MEDIUM | F_BOUNDED | F_FINITE;
    }
    if mag <= 0x4780_0000 {
        p |= F_SMALL | F_MEDIUM | F_BOUNDED | F_FINITE;
    }
    if mag <= 0x3F80_0000 {
        p |= F_UNIT | F_SMALL | F_MEDIUM | F_BOUNDED | F_FINITE;
    }
    p
}

/// Exact IEEE-754 binary16 -> binary32 bit conversion for non-NaN half values.
fn f16_to_f32_bits_non_nan(h: u32) -> Option<u32> {
    let h = h & 0xFFFF;
    let sign = (h & 0x8000) << 16;
    let exp = (h >> 10) & 0x1F;
    let frac = h & 0x3FF;
    if exp == 31 {
        return (frac == 0).then_some(sign | 0x7F80_0000);
    }
    if exp == 0 {
        if frac == 0 {
            return Some(sign);
        }
        let shift = frac.leading_zeros() - 21;
        let exp32 = 113 - shift;
        let mant32 = (frac << (shift + 13)) & 0x007F_FFFF;
        return Some(sign | (exp32 << 23) | mant32);
    }
    Some(sign | ((exp + 112) << 23) | (frac << 13))
}

fn mask(bits: u32) -> u64 {
    if bits >= 64 { !0 } else { (1 << bits) - 1 }
}

/// `x` of `bits` bits as a signed number.
fn signed(bits: u32, x: u64) -> i64 {
    if bits < 64 && x >> (bits - 1) & 1 != 0 {
        (x | !mask(bits)) as i64
    } else {
        x as i64
    }
}

/// What `v` stands for after the replacements so far.
fn resolve(repl: &[Option<V>], mut v: V) -> V {
    while let V::Inst(i) = v {
        match repl[i as usize] {
            Some(r) => v = r,
            None => break,
        }
    }
    v
}

/// Replaces every value `op` reads by `f` of it.
pub(super) fn map_operands(op: &mut Op, mut f: impl FnMut(V) -> V) {
    match op {
        Op::Bin(_, a, b) | Op::Cmp(_, a, b) | Op::Store(a, b) | Op::AtomicRmw(_, a, b) => {
            *a = f(*a);
            *b = f(*b);
        }
        Op::Cast(_, v) | Op::Extract(v, _) | Op::Load(v) | Op::VolatileLoad(v) => *v = f(*v),
        Op::Select(a, b, c) | Op::CmpXchg(a, b, c) => {
            *a = f(*a);
            *b = f(*b);
            *c = f(*c);
        }
        Op::Call(_, args) => args.iter_mut().for_each(|a| *a = f(*a)),
        Op::Phi(inc) => inc.iter_mut().for_each(|x| x.0 = f(x.0)),
        Op::Gep(_, p, idx) => {
            *p = f(*p);
            idx.iter_mut().for_each(|i| *i = f(*i));
        }
    }
}

/// What a call does besides returning its result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Effect {
    /// Nothing, and the result depends on the arguments alone for the whole
    /// run of the shader (arithmetic, handles, inputs, constant buffers,
    /// resource sizes).
    Pure,
    /// Nothing, but the result depends on memory a store may change
    /// (buffer and texture reads).
    Reads,
    /// Nothing, but the result depends on which lanes run the instruction
    /// (wave and quad operations).
    Lanes,
    /// Stores, atomics, barriers, outputs, discards: always kept.
    Writes,
}

pub(super) fn effect(f: &Func) -> Effect {
    let name = f.name.strip_prefix("dx.op.").unwrap_or(&f.name);
    match f.attr {
        Some(Attr::ReadNone) => Effect::Pure,
        // A shader cannot write a constant buffer or resize a resource.
        Some(Attr::ReadOnly)
            if name.starts_with("cbufferLoadLegacy") || name.starts_with("getDimensions") =>
        {
            Effect::Pure
        }
        Some(Attr::ReadOnly) if name.starts_with("wave") => Effect::Lanes,
        Some(Attr::ReadOnly) => Effect::Reads,
        // Declared with the attribute of calls that have effects, and have
        // none: they read the other lanes' values.
        _ if name.starts_with("wave") || name.starts_with("quad") => Effect::Lanes,
        _ => Effect::Writes,
    }
}

impl Module {
    /// Runs the clean-up passes named in `passes` ([`ALL`]: every one).
    pub(crate) fn optimise(&mut self, passes: u32) {
        if !self.fmad_candidates.is_empty() {
            // `#1141`: never fuse `fadd(fmul(..), ..)` inside the strict FP cone
            // or consuming `may_be_non_finite` operands into `FMad`.
            let strict_fp = self.strict_fp_insts();
            self.fmad_candidates.retain(|&id| {
                if strict_fp.get(id as usize).copied().unwrap_or(false) {
                    return false;
                }
                if let Op::Bin(Bin::Add, a, b) = self.insts[id as usize].op {
                    let is_strict = |v: V| {
                        matches!(v, V::Inst(u) if strict_fp.get(u as usize).copied().unwrap_or(false))
                    };
                    !is_strict(a) && !is_strict(b)
                } else {
                    true
                }
            });
        }
        if passes & (FOLD | REUSE | FACTS | LOADS) != 0 {
            // Values merged in one round can make two joins the same in
            // the next (a loop's registers that only go round), and a
            // branch that goes one way leaves blocks with one way in.
            for _ in 0..4 {
                let mut changed = self.merge(passes);
                if passes & FOLD != 0 {
                    changed |= self.bypass_guarded_selects();
                    changed |= self.prune();
                    changed |= self.merge_single_pred_blocks();
                }
                if !changed {
                    break;
                }
            }
            if passes & FOLD != 0 {
                self.fold_scaled_integer_guards();
            }
            if passes & FOLD != 0 && self.elide_bounded_loop_counters() {
                let _ = self.merge(passes);
                let _ = self.prune();
                let _ = self.merge_single_pred_blocks();
            }
            let mut post_changed = false;
            if passes & REUSE != 0 && self.hoist_handles() {
                post_changed = true;
                let _ = self.merge(passes);
            }
            if passes & (FOLD | REUSE) == (FOLD | REUSE) {
                if self.merge_single_pred_blocks() {
                    post_changed = true;
                }
                if self.fuse_guarded_diamonds() {
                    post_changed = true;
                    let _ = self.merge(passes);
                }
            }
            if passes & FOLD != 0 && self.fuse_lds_bounds_runs() {
                post_changed = true;
                let _ = self.merge(passes);
            }
            if passes & LOADS != 0 {
                let mut mem_changed = self.coalesce_raw_buffer_loads();
                mem_changed |= self.coalesce_raw_buffer_stores();
                if mem_changed {
                    post_changed = true;
                    let _ = self.merge(passes);
                }
                if self.widen_raw_buffer_alignment() {
                    post_changed = true;
                }
            }
            if passes & FOLD != 0 {
                self.dedup_discards();
                self.dedup_barriers();
                if self.merge_adjacent_barriers() {
                    post_changed = true;
                }
            }
            let _ = post_changed;
            let rebranched = passes & (FOLD | FACTS) == (FOLD | FACTS)
                && self.rebranch_guarded_clusters();
            if rebranched {
                let _ = self.merge(passes);
                let _ = self.bypass_guarded_selects();
                let _ = self.prune();
                let _ = self.merge_single_pred_blocks();
            }
            // S2-2: run destructive `clear_uniform_handle_flags()` strictly on the
            // final post-rebranch CFG so `rebranch_guarded_clusters()` can never
            // sink/tail-move a wave op into a divergent merge block after its
            // handle's `nonUniform` flag was already cleared.
            let mut cleared_handles = false;
            if passes & (FOLD | REUSE) != 0 && self.clear_uniform_handle_flags() {
                cleared_handles = true;
                let _ = self.merge(passes);
            }
            if (rebranched || cleared_handles)
                && passes & LOADS != 0
                && self.coalesce_raw_buffer_loads()
            {
                let _ = self.merge(passes);
            }
            let (_, sink_mode) = self.resolve_auto_profile(passes);
            if sink_mode != SinkRematMode::None {
                self.sink_and_rematerialize(sink_mode);
            }
        }
        if passes & DEAD != 0 {
            self.drop_dead();
        }
    }

    /// Per function: what a call of it does.
    pub(super) fn effects(&self) -> Vec<Effect> {
        self.funcs.iter().map(effect).collect()
    }

    /// The blocks reached from the entry.
    pub(super) fn reached(&self) -> Vec<bool> {
        let mut seen = vec![false; self.blocks.len()];
        if self.blocks.is_empty() {
            return seen;
        }
        let mut stack = vec![0usize];
        seen[0] = true;
        while let Some(b) = stack.pop() {
            for &s in successors(self.blocks[b].term).iter() {
                if !seen[s] {
                    seen[s] = true;
                    stack.push(s);
                }
            }
        }
        seen
    }

    fn dominator_tree(&self) -> Tree {
        let n = self.blocks.len();
        let succs = |b: usize| successors(self.blocks[b].term);
        // Reverse postorder, as `write` lays the blocks out.
        let mut seen = vec![false; n];
        let mut post = Vec::new();
        let mut stack = vec![(0usize, 0usize)];
        seen[0] = true;
        while let Some(top) = stack.last_mut() {
            let (b, k) = *top;
            top.1 += 1;
            match succs(b).get(k) {
                Some(&s) if !seen[s] => {
                    seen[s] = true;
                    stack.push((s, 0));
                }
                Some(_) => {}
                None => {
                    post.push(b);
                    stack.pop();
                }
            }
        }
        post.reverse();
        let order = post;
        let mut number = vec![usize::MAX; n];
        for (k, &b) in order.iter().enumerate() {
            number[b] = k;
        }
        let mut preds = vec![Vec::new(); n];
        for &b in &order {
            for &s in succs(b).iter() {
                preds[s].push(b);
            }
        }
        // Immediate dominators (Cooper, Harvey and Kennedy's iteration).
        let mut idom = vec![usize::MAX; n];
        idom[0] = 0;
        let mut changed = true;
        while changed {
            changed = false;
            for &b in &order[1..] {
                let mut new = usize::MAX;
                for &p in &preds[b] {
                    if idom[p] == usize::MAX {
                        continue;
                    }
                    if new == usize::MAX {
                        new = p;
                        continue;
                    }
                    let (mut x, mut y) = (p, new);
                    while x != y {
                        while number[x] > number[y] {
                            x = idom[x];
                        }
                        while number[y] > number[x] {
                            y = idom[y];
                        }
                    }
                    new = x;
                }
                if idom[b] != new {
                    idom[b] = new;
                    changed = true;
                }
            }
        }
        let mut children = vec![Vec::new(); n];
        for &b in &order[1..] {
            children[idom[b]].push(b);
        }
        Tree {
            order,
            children,
            preds,
            idom,
            number,
        }
    }

    /// Notes that `v` (an i1) is `holds` in the block being walked, and what
    /// follows from it for the values `v` was made of.
    fn learn(&self, v: V, holds: bool, facts: &mut Facts, learned: &mut Learned, depth: u32) {
        let V::Inst(i) = v else { return };
        if facts.bits.contains_key(&v) {
            return;
        }
        facts.bits.insert(v, holds);
        learned.bits.push(v);
        if depth == 0 {
            return;
        }
        match self.insts[i as usize].op {
            // Both terms of an `and` that holds hold; neither of an `or`
            // that does not.
            Op::Bin(Bin::And, a, b) if holds => {
                self.learn(a, true, facts, learned, depth - 1);
                self.learn(b, true, facts, learned, depth - 1);
            }
            Op::Bin(Bin::Or, a, b) if !holds => {
                self.learn(a, false, facts, learned, depth - 1);
                self.learn(b, false, facts, learned, depth - 1);
            }
            Op::Bin(Bin::Xor, a, b) => {
                let (x, k) = match (self.int_k(a), self.int_k(b)) {
                    (None, Some((1, k))) => (a, k),
                    (Some((1, k)), None) => (b, k),
                    _ => return,
                };
                self.learn(x, holds != (k != 0), facts, learned, depth - 1);
            }
            // `select i1` with constant arms encodes `!c & f`, `c & t`, `c | f`, `!c | t`.
            Op::Select(c, t, f) => {
                let kt = self.int_k(t).map(|k| k.1);
                let kf = self.int_k(f).map(|k| k.1);
                if holds {
                    if kt == Some(0) {
                        self.learn(c, false, facts, learned, depth - 1);
                        self.learn(f, true, facts, learned, depth - 1);
                    } else if kf == Some(0) {
                        self.learn(c, true, facts, learned, depth - 1);
                        self.learn(t, true, facts, learned, depth - 1);
                    }
                } else if kt == Some(1) {
                    self.learn(c, false, facts, learned, depth - 1);
                    self.learn(f, false, facts, learned, depth - 1);
                } else if kf == Some(1) {
                    self.learn(c, true, facts, learned, depth - 1);
                    self.learn(t, false, facts, learned, depth - 1);
                }
            }
            // The opposite comparison of the same operands.
            Op::Cmp(p, a, b) => {
                let key = (opposite(p), a, b);
                if let std::collections::hash_map::Entry::Vacant(e) = facts.compares.entry(key) {
                    e.insert(!holds);
                    learned.compares.push(key);
                }
            }
            _ => {}
        }
    }

    fn int_bits(&self, ty: Ty) -> Option<u32> {
        match self.types[ty.0 as usize] {
            TypeDef::Int(bits) => Some(bits),
            _ => None,
        }
    }

    /// An integer constant's width and value (the bits of that width).
    pub(crate) fn int_k(&self, v: V) -> Option<(u32, u64)> {
        let V::Const(i) = v else { return None };
        let (ty, Const::Int(x)) = &self.consts[i as usize] else {
            return None;
        };
        let bits = self.int_bits(*ty)?;
        Some((bits, *x as u64 & mask(bits)))
    }

    /// Exact static 32-bit known-bits analysis: returns `(known_zeros, known_ones)`
    /// such that `(known_zeros & known_ones) == 0`, `(runtime_v & known_zeros) == 0`,
    /// and `(runtime_v & known_ones) == known_ones` for every 32-bit integer value `v`.
    fn known_bits(&self, v: V, depth: u32) -> (u32, u32) {
        let mut budget = 64u32;
        self.known_bits_budget(v, depth, &mut budget)
    }

    fn known_bits_budget(&self, v: V, depth: u32, budget: &mut u32) -> (u32, u32) {
        if let Some((bits, k)) = self.int_k(v) {
            if bits == 32 {
                let u = k as u32;
                return (!u, u);
            }
            return (0, 0);
        }
        if depth == 0 || *budget == 0 || self.int_bits(self.type_of(v)) != Some(32) {
            return (0, 0);
        }
        *budget -= 1;
        let V::Inst(i) = v else { return (0, 0) };
        let hi_zeros_for_max = |m: u32| -> u32 {
            let lz = m.leading_zeros();
            if lz == 32 {
                !0u32
            } else if lz == 0 {
                0
            } else {
                !0u32 << (32 - lz)
            }
        };
        match &self.insts[i as usize].op {
            Op::Bin(Bin::And, a, b) => {
                let (za, oa) = self.known_bits_budget(*a, depth - 1, budget);
                let (zb, ob) = self.known_bits_budget(*b, depth - 1, budget);
                (za | zb, oa & ob)
            }
            Op::Bin(Bin::Or, a, b) => {
                let (za, oa) = self.known_bits_budget(*a, depth - 1, budget);
                let (zb, ob) = self.known_bits_budget(*b, depth - 1, budget);
                (za & zb, oa | ob)
            }
            Op::Bin(Bin::Xor, a, b) => {
                let (za, oa) = self.known_bits_budget(*a, depth - 1, budget);
                let (zb, ob) = self.known_bits_budget(*b, depth - 1, budget);
                ((za & zb) | (oa & ob), (za & ob) | (oa & zb))
            }
            Op::Bin(Bin::Shl, a, b) => {
                if let Some((32, s)) = self.int_k(*b)
                    && s < 32
                {
                    let s = s as u32;
                    let (za, oa) = self.known_bits_budget(*a, depth - 1, budget);
                    if s == 0 {
                        (za, oa)
                    } else {
                        ((za << s) | ((1u32 << s) - 1), oa << s)
                    }
                } else {
                    (0, 0)
                }
            }
            Op::Bin(Bin::LShr, a, b) => {
                if let Some((32, s)) = self.int_k(*b)
                    && s < 32
                {
                    let s = s as u32;
                    let (za, oa) = self.known_bits_budget(*a, depth - 1, budget);
                    if s == 0 {
                        (za, oa)
                    } else {
                        let hi = !((1u32 << (32 - s)) - 1);
                        ((za >> s) | hi, oa >> s)
                    }
                } else {
                    (0, 0)
                }
            }
            Op::Bin(Bin::AShr, a, b) => {
                if let Some((32, s)) = self.int_k(*b)
                    && s < 32
                {
                    let s = s as u32;
                    let (za, oa) = self.known_bits_budget(*a, depth - 1, budget);
                    if s == 0 {
                        (za, oa)
                    } else {
                        let hi = !((1u32 << (32 - s)) - 1);
                        if za & 0x8000_0000 != 0 {
                            ((za >> s) | hi, oa >> s)
                        } else if oa & 0x8000_0000 != 0 {
                            (za >> s, (oa >> s) | hi)
                        } else {
                            (za >> s, oa >> s)
                        }
                    }
                } else {
                    (0, 0)
                }
            }
            Op::Bin(Bin::Add, a, b) => {
                let (za, oa) = self.known_bits_budget(*a, depth - 1, budget);
                let (zb, ob) = self.known_bits_budget(*b, depth - 1, budget);
                let n = ((za | oa) & (zb | ob)).trailing_ones();
                let lo_mask = if n == 32 { !0u32 } else { (1u32 << n) - 1 };
                let lo_val = oa.wrapping_add(ob) & lo_mask;
                let mut z = !lo_val & lo_mask;
                if let Some(sum_max) = (!za).checked_add(!zb) {
                    z |= hi_zeros_for_max(sum_max);
                }
                (z, lo_val)
            }
            Op::Bin(Bin::Sub, a, b) => {
                let (za, oa) = self.known_bits_budget(*a, depth - 1, budget);
                let (zb, ob) = self.known_bits_budget(*b, depth - 1, budget);
                let n = ((za | oa) & (zb | ob)).trailing_ones();
                let lo_mask = if n == 32 { !0u32 } else { (1u32 << n) - 1 };
                let lo_val = oa.wrapping_sub(ob) & lo_mask;
                (!lo_val & lo_mask, lo_val)
            }
            Op::Bin(Bin::Mul, a, b) => {
                let (za, oa) = self.known_bits_budget(*a, depth - 1, budget);
                let (zb, ob) = self.known_bits_budget(*b, depth - 1, budget);
                let n = ((za | oa) & (zb | ob)).trailing_ones();
                let lo_mask = if n == 32 { !0u32 } else { (1u32 << n) - 1 };
                let lo_val = oa.wrapping_mul(ob) & lo_mask;
                let tz = (za.trailing_ones() + zb.trailing_ones()).min(32);
                let tz_mask = if tz == 32 { !0u32 } else { (1u32 << tz) - 1 };
                let mut z = (!lo_val & lo_mask) | tz_mask;
                let prod_max = u64::from(!za) * u64::from(!zb);
                if prod_max <= u64::from(u32::MAX) {
                    z |= hi_zeros_for_max(prod_max as u32);
                }
                (z, lo_val)
            }
            Op::Bin(Bin::UDiv, a, b) => {
                if let Some((32, d)) = self.int_k(*b)
                    && d > 0
                {
                    let (za, _) = self.known_bits_budget(*a, depth - 1, budget);
                    (hi_zeros_for_max((!za) / (d as u32)), 0)
                } else {
                    (0, 0)
                }
            }
            Op::Bin(Bin::URem, _, b) => {
                if let Some((32, d)) = self.int_k(*b)
                    && d > 0
                {
                    (hi_zeros_for_max((d as u32) - 1), 0)
                } else {
                    (0, 0)
                }
            }
            Op::Select(_, t, f) => {
                let (zt, ot) = self.known_bits_budget(*t, depth - 1, budget);
                let (zf, of) = self.known_bits_budget(*f, depth - 1, budget);
                (zt & zf, ot & of)
            }
            Op::Cast(Cast::ZExt, x) => match self.int_bits(self.type_of(*x)) {
                Some(bits) if bits < 32 => (!((1u32 << bits) - 1), 0),
                _ => (0, 0),
            },
            Op::Call(fn_id, args) => match self.funcs[*fn_id as usize].name.as_str() {
                "dx.op.legacyF32ToF16" => (0xFFFF_0000, 0),
                "dx.op.waveGetLaneIndex" => {
                    let max_lane = self.wave_size.filter(|&w| w > 0).map_or(127, |w| w - 1);
                    (hi_zeros_for_max(max_lane), 0)
                }
                "dx.op.flattenedThreadIdInGroup.i32" => {
                    if let Some([x, y, z]) = self.threads
                        && let Some(n) = x.checked_mul(y).and_then(|xy| xy.checked_mul(z))
                        && n > 0
                    {
                        (hi_zeros_for_max(n - 1), 0)
                    } else {
                        (0, 0)
                    }
                }
                "dx.op.threadIdInGroup.i32" if args.len() == 2 => {
                    if let Some(t) = self.threads
                        && let Some((_, d)) = self.int_k(args[1])
                        && d < 3
                        && t[d as usize] > 0
                    {
                        (hi_zeros_for_max(t[d as usize] - 1), 0)
                    } else {
                        (0, 0)
                    }
                }
                "dx.op.unaryBits.i32"
                    if args.len() == 2 && self.int_k(args[0]).is_some_and(|(_, k)| k == 31) =>
                {
                    (!0x3Fu32, 0)
                }
                "dx.op.tertiary.i32"
                    if args.len() == 4
                        && self.int_k(args[0]).is_some_and(|(_, k)| k == 52) =>
                {
                    // `Ubfe(width, offset, src)`: result is zero-extended to `width & 31` bits.
                    if let Some((_, w)) = self.int_k(args[1]) {
                        let w = (w as u32) & 31;
                        let hi_zeros = if w == 0 { !0u32 } else { !((1u32 << w) - 1) };
                        (hi_zeros, 0)
                    } else {
                        (0, 0)
                    }
                }
                "dx.op.binary.i32" if args.len() == 3 => {
                    match self.int_k(args[0]).map(|(_, k)| k) {
                        Some(40) => {
                            let (za, _) = self.known_bits_budget(args[1], depth - 1, budget);
                            let (zb, _) = self.known_bits_budget(args[2], depth - 1, budget);
                            (hi_zeros_for_max((!za).min(!zb)), 0)
                        }
                        Some(39) => {
                            let (za, _) = self.known_bits_budget(args[1], depth - 1, budget);
                            let (zb, _) = self.known_bits_budget(args[2], depth - 1, budget);
                            (hi_zeros_for_max((!za).max(!zb)), 0)
                        }
                        _ => (0, 0),
                    }
                }
                _ => (0, 0),
            },
            _ => (0, 0),
        }
    }

    /// Exact static knowledge of the low 4 bits (`0xF`) of integer value `v`:
    /// returns `(known_mask, known_val)` such that `(runtime_v & known_mask) == known_val`.
    pub(crate) fn known_low_bits(&self, v: V, depth: u32) -> (u32, u32) {
        let (z, o) = self.known_bits(v, depth);
        ((z | o) & 0xF, o & 0xF)
    }

    /// True if integer value `v` is guaranteed to have at least one bit set
    /// within `keep_mask` (used to fold `(x | non_zero) & mask == 0` -> `false`).
    fn int_nonzero(&self, v: V, keep_mask: u64) -> bool {
        if let Some((_, k)) = self.int_k(v) {
            return (k & keep_mask) != 0;
        }
        let V::Inst(i) = v else { return false };
        match self.insts[i as usize].op {
            Op::Bin(Bin::Or, a, b) => {
                self.int_nonzero(a, keep_mask) || self.int_nonzero(b, keep_mask)
            }
            Op::Bin(Bin::And, a, b) => {
                if let Some((_, m)) = self.int_k(b) {
                    self.int_nonzero(a, keep_mask & m)
                } else if let Some((_, m)) = self.int_k(a) {
                    self.int_nonzero(b, keep_mask & m)
                } else {
                    false
                }
            }
            _ => false,
        }
    }

    /// Exact static float properties of `v` using `fprops` (for `V::Inst`) or
    /// bit-inspection (for `Const::Float`).
    fn f32_prop(&self, v: V, fprops: &[u8]) -> u8 {
        match v {
            V::Inst(i) => fprops.get(i as usize).copied().unwrap_or(0),
            _ => self.float_k(v).map_or(0, f32_const_props),
        }
    }

    /// True if `v` is an `fcmp oeq` comparing `target` against `±0.0`.
    fn is_oeq_zero(&self, v: V, target: V) -> bool {
        let V::Inst(ci) = v else { return false };
        let Op::Cmp(pred::OEQ, a, b) = self.insts[ci as usize].op else {
            return false;
        };
        let is_z = |x: V| self.float_k(x).is_some_and(|bits| bits & 0x7FFF_FFFF == 0);
        (a == target && is_z(b)) || (b == target && is_z(a))
    }

    /// If `v` is `dx.op.unary.f32(6 /* FAbs */, x)`, returns `Some(x)`.
    fn fabs_operand(&self, v: V) -> Option<V> {
        let V::Inst(i) = v else { return None };
        let Op::Call(_, args) = &self.insts[i as usize].op else {
            return None;
        };
        if args.len() == 2 && self.int_k(args[0]).is_some_and(|(_, code)| code == 6) {
            Some(args[1])
        } else {
            None
        }
    }

    /// True if `v` is `fcmp oeq(FMin(u, w), ±0.0)` where `{u, w}` match
    /// `{|a|, |b|}` (either explicit `FAbs` or a value already proven `F_NONNEG`
    /// in `fprops`). Under IEEE-754 minNum (`dx.op.binary.f32 36`), this holds
    /// iff `a == ±0.0 || b == ±0.0`.
    fn is_fmin_fabs_oeq_zero(&self, v: V, a: V, b: V, fprops: &[u8]) -> bool {
        let V::Inst(ci) = v else { return false };
        let Op::Cmp(pred::OEQ, x, y) = self.insts[ci as usize].op else {
            return false;
        };
        let is_z = |z: V| self.float_k(z).is_some_and(|bits| bits & 0x7FFF_FFFF == 0);
        let mn = if is_z(x) {
            y
        } else if is_z(y) {
            x
        } else {
            return false;
        };
        let V::Inst(mi) = mn else { return false };
        let Op::Call(_, args) = &self.insts[mi as usize].op else {
            return false;
        };
        if args.len() != 3 || !self.int_k(args[0]).is_some_and(|(_, code)| code == 36) {
            return false;
        }
        let matches_abs = |u: V, target: V| -> bool {
            self.fabs_operand(u) == Some(target)
                || (u == target && (self.f32_prop(target, fprops) & F_NONNEG) != 0)
        };
        (matches_abs(args[1], a) && matches_abs(args[2], b))
            || (matches_abs(args[1], b) && matches_abs(args[2], a))
    }

    /// Recognizes a lowered `legacy_mul(a, b)` select:
    /// `select(cond, +0.0, fmul(a, b))` where `cond` tests `a == 0 || b == 0`,
    /// `FMin(FAbs(a), FAbs(b)) == 0`, or a single `a == 0` / `b == 0`.
    /// Returns `(fmul_v, a, b)`.
    fn legacy_mul_parts(&self, v: V, fprops: &[u8]) -> Option<(V, V, V)> {
        let V::Inst(si) = v else { return None };
        let Op::Select(cond, t, f) = self.insts[si as usize].op else {
            return None;
        };
        if self.float_k(t) != Some(0) {
            return None;
        }
        let V::Inst(mi) = f else { return None };
        if self.types[self.insts[mi as usize].ty.0 as usize] != TypeDef::Float {
            return None;
        }
        let Op::Bin(Bin::Mul, a, b) = self.insts[mi as usize].op else {
            return None;
        };
        let ok = if self.is_oeq_zero(cond, a)
            || self.is_oeq_zero(cond, b)
            || self.is_fmin_fabs_oeq_zero(cond, a, b, fprops)
        {
            true
        } else if let V::Inst(oi) = cond
            && let Op::Bin(Bin::Or, x, y) = self.insts[oi as usize].op
        {
            (self.is_oeq_zero(x, a) && self.is_oeq_zero(y, b))
                || (self.is_oeq_zero(x, b) && self.is_oeq_zero(y, a))
        } else {
            false
        };
        ok.then_some((f, a, b))
    }

    /// Strips a zero-sign-only guard (`max_min` -> `FMax`/`FMin`, or
    /// `legacy_mul` -> `fmul` when `0 * Inf`/`0 * NaN` is impossible) for
    /// consumers whose output cannot distinguish `+0.0` from `-0.0`.
    fn strip_zero_sign(&self, v: V, fprops: &[u8]) -> Option<V> {
        if let Some((fminmax, _, _, _)) = self.max_min_parts(v) {
            return Some(fminmax);
        }
        if let Some((mul_v, ma, mb)) = self.legacy_mul_parts(v, fprops)
            && self.legacy_mul_sign_only(ma, mb, fprops)
        {
            return Some(mul_v);
        }
        None
    }

    /// True when `legacy_mul(a, b)` can differ from IEEE `fmul(a, b)` AT MOST
    /// by the sign of zero (`+0.0` vs `-0.0`), i.e., `0 * Inf` and `0 * NaN`
    /// are statically impossible.
    fn legacy_mul_sign_only(&self, a: V, b: V, fprops: &[u8]) -> bool {
        let (pa, pb) = (self.f32_prop(a, fprops), self.f32_prop(b, fprops));
        let fin_nz = F_FINITE | F_NONZERO;
        (pa & pb & F_FINITE) != 0 || (pa & fin_nz) == fin_nz || (pb & fin_nz) == fin_nz
    }

    /// True when `legacy_mul(a, b)` is bit-for-bit identical to IEEE `fmul(a, b)`
    /// across all possible runtime values of `a` and `b`.
    fn legacy_mul_exact(&self, a: V, b: V, fprops: &[u8]) -> bool {
        if a == b {
            return true;
        }
        let (pa, pb) = (self.f32_prop(a, fprops), self.f32_prop(b, fprops));
        let nonneg_fin = F_NONNEG | F_FINITE;
        let pos_fin_nz = F_NONNEG | F_FINITE | F_NONZERO;
        (pa & pb & F_NONZERO) != 0
            || ((pa & nonneg_fin) == nonneg_fin && (pb & nonneg_fin) == nonneg_fin)
            || ((pa & F_NONNEG) != 0 && (pb & pos_fin_nz) == pos_fin_nz)
            || ((pb & F_NONNEG) != 0 && (pa & pos_fin_nz) == pos_fin_nz)
    }

    /// Recognizes a lowered `max_min(max, a, b)` select:
    /// `select(((bitcast(a) | bitcast(b)) & 0x7fffffff) == 0, signed_zero, FMax/FMin(a, b))`.
    /// Returns `(fminmax_v, a, b, is_max)`.
    fn max_min_parts(&self, v: V) -> Option<(V, V, V, bool)> {
        let V::Inst(si) = v else { return None };
        let Op::Select(cond, _t, f) = self.insts[si as usize].op else {
            return None;
        };
        let V::Inst(fi) = f else { return None };
        let Op::Call(fn_id, args) = &self.insts[fi as usize].op else {
            return None;
        };
        if self.funcs[*fn_id as usize].name != "dx.op.binary.f32" || args.len() != 3 {
            return None;
        }
        let is_max = match self.int_k(args[0]) {
            Some((_, 35)) => true,
            Some((_, 36)) => false,
            _ => return None,
        };
        let (a, b) = (args[1], args[2]);
        let V::Inst(ci) = cond else { return None };
        let Op::Cmp(pred::EQ, mag, z) = self.insts[ci as usize].op else {
            return None;
        };
        if !self.int_k(z).is_some_and(|(_, k)| k == 0) {
            return None;
        }
        let V::Inst(mi) = mag else { return None };
        let Op::Bin(Bin::And, either, mask_v) = self.insts[mi as usize].op else {
            return None;
        };
        let either = if self.int_k(mask_v).is_some_and(|(_, k)| k == 0x7FFF_FFFF) {
            either
        } else if self.int_k(either).is_some_and(|(_, k)| k == 0x7FFF_FFFF) {
            mask_v
        } else {
            return None;
        };
        let bitcast_of = |x: V, target: V| -> bool {
            if let V::Inst(bi) = x
                && let Op::Cast(Cast::Bitcast, src) = self.insts[bi as usize].op
                && src == target
            {
                return true;
            }
            self.float_k(target)
                .zip(self.int_k(x))
                .is_some_and(|(fb, (_, ik))| fb == ik as u32)
        };
        let is_zero_const = |x: V| self.float_k(x).is_some_and(|bits| bits & 0x7FFF_FFFF == 0);
        let ok = if (bitcast_of(either, a) && (a == b || is_zero_const(b)))
            || (bitcast_of(either, b) && is_zero_const(a))
        {
            true
        } else if let V::Inst(oi) = either
            && let Op::Bin(Bin::Or, x, y) = self.insts[oi as usize].op
        {
            (bitcast_of(x, a) && bitcast_of(y, b)) || (bitcast_of(x, b) && bitcast_of(y, a))
        } else {
            false
        };
        ok.then_some((f, a, b, is_max))
    }

    /// Recognizes a finite constant clamp `FMax(FMin(x, hi), lo)` or
    /// `FMin(FMax(x, lo), hi)` (including `max_min` wrappers) and returns exact
    /// properties implied by `[lo, hi]` across all 2^32 inputs of `x` (including
    /// `NaN` and `±Inf`, since DXIL `FMax`/`FMin` are IEEE `maxNum`/`minNum`).
    fn clamp_range_props(&self, a: V, b: V, is_max: bool) -> u8 {
        let fin = |v: V| {
            self.float_k(v)
                .filter(|&bits| (bits & 0x7F80_0000) != 0x7F80_0000)
                .map(|bits| (bits, f32::from_bits(bits)))
        };
        let (outer_bits, outer_f, inner) = if let Some((bits, f)) = fin(b) {
            (bits, f, a)
        } else if let Some((bits, f)) = fin(a) {
            (bits, f, b)
        } else {
            return 0;
        };
        let inner_call = if let Some((fmm, _, _, inner_is_max)) = self.max_min_parts(inner) {
            Some((fmm, inner_is_max, true))
        } else {
            Some((inner, !is_max, false))
        };
        let Some((V::Inst(ii), inner_is_max, inner_was_maxmin)) = inner_call else {
            return 0;
        };
        if inner_is_max == is_max {
            return 0;
        }
        let Op::Call(fn_id, args) = &self.insts[ii as usize].op else {
            return 0;
        };
        if self.funcs[*fn_id as usize].name != "dx.op.binary.f32" || args.len() != 3 {
            return 0;
        }
        let want_op = if is_max { 36 } else { 35 };
        if !self.int_k(args[0]).is_some_and(|(_, k)| k == want_op) {
            return 0;
        }
        let Some((inner_bits, inner_f)) = fin(args[1]).or_else(|| fin(args[2])) else {
            return 0;
        };
        let (lo_f, hi_f, lo_bits) = if is_max {
            (outer_f, inner_f, outer_bits)
        } else {
            (inner_f, outer_f, inner_bits)
        };
        if lo_f > hi_f {
            return 0;
        }
        let mut p = F_FINITE;
        let max_abs = lo_f.abs().max(hi_f.abs());
        if max_abs <= 5.764_607_5e17 {
            p |= F_BOUNDED;
        }
        if max_abs <= 536_870_912.0 {
            p |= F_MEDIUM;
        }
        if max_abs <= 65536.0 {
            p |= F_SMALL;
        }
        if max_abs <= 1.0 {
            p |= F_UNIT;
        }
        if lo_f > 0.0 {
            p |= F_NONNEG | F_STRICT_NONNEG | F_NONZERO;
        } else if hi_f < 0.0 {
            p |= F_NONZERO;
        } else if !is_max && inner_was_maxmin && lo_bits & 0x8000_0000 == 0 {
            // `FMin(max_min(true, x, +0.0), hi)` with `hi >= 0`: `max_min` already
            // resolved `(-0.0, +0.0) -> +0.0` and `hi` is non-negative.
            if outer_bits & 0x8000_0000 == 0 {
                p |= F_NONNEG;
            }
        }
        p
    }

    /// Exact strict positive normal lower bound (`Some(lb)` with `lb >= 2^-126`,
    /// never negative, never `±0.0`, never subnormal under GPU FTZ, never `NaN`)
    /// for `f32` value `v`. Strictly monotone in `fprops`.
    /// Note: callers that require a finite upper bound must also check `F_FINITE`.
    fn f32_min_pos(&self, v: V, fprops: &[u8], depth: u32) -> Option<f32> {
        if let Some(bits) = self.float_k(v) {
            // Normal finite positive constant: `2^-126` (`0x0080_0000`) .. `< +Inf` (`0x7F80_0000`).
            if bits & 0x8000_0000 == 0 && (0x0080_0000..0x7F80_0000).contains(&bits) {
                return Some(f32::from_bits(bits));
            }
            return None;
        }
        if depth == 0 {
            return None;
        }
        let V::Inst(xi) = v else { return None };
        let nf = F_NONNEG | F_FINITE;
        match &self.insts[xi as usize].op {
            Op::Call(fn_id, args) => {
                let name = self.funcs[*fn_id as usize].name.as_str();
                if name == "dx.op.binary.f32"
                    && args.len() == 3
                    && self.int_k(args[0]).is_some_and(|(_, k)| k == 35)
                {
                    // `FMax(a, b)` is `maxNum`: if either input is provably `>= lb > 0`
                    // (hence non-NaN), the output is `>= lb` even if the other is `NaN`.
                    match (
                        self.f32_min_pos(args[1], fprops, depth - 1),
                        self.f32_min_pos(args[2], fprops, depth - 1),
                    ) {
                        (Some(a), Some(b)) => Some(a.max(b)),
                        (Some(a), None) => Some(a),
                        (None, Some(b)) => Some(b),
                        (None, None) => None,
                    }
                } else if name == "dx.op.unary.f32" && args.len() == 2 {
                    match self.int_k(args[0]).map(|(_, k)| k) {
                        Some(24) => {
                            // `Sqrt(x)` for `x >= lb >= 2^-126` yields `>= sqrt(lb) >= 2^-63`
                            // (conservative 0.999 factor covers any 1-ULP GPU approximation).
                            self.f32_min_pos(args[1], fprops, depth - 1)
                                .map(|lb| (lb.sqrt() * 0.999).max(f32::MIN_POSITIVE))
                        }
                        Some(21) => {
                            let px = self.f32_prop(args[1], fprops);
                            if (px & nf) == nf {
                                Some(1.0)
                            } else if px & F_UNIT != 0 {
                                Some(0.5)
                            } else {
                                None
                            }
                        }
                        _ => None,
                    }
                } else if name == "dx.op.tertiary.f32"
                    && args.len() == 4
                    && self.int_k(args[0]).is_some_and(|(_, k)| k == 46)
                {
                    // `FMad(a, b, c)` with `a, b >= 0` finite (or `a == b` finite -> `a*a >= 0`)
                    // and `c >= lb > 0`: `a*b + c >= lb`.
                    let (pa, pb) = (
                        self.f32_prop(args[1], fprops),
                        self.f32_prop(args[2], fprops),
                    );
                    if ((pa & nf) == nf && (pb & nf) == nf)
                        || (args[1] == args[2] && (pa & F_FINITE) != 0)
                    {
                        self.f32_min_pos(args[3], fprops, depth - 1)
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
            Op::Bin(Bin::Add, a, b) => {
                let (pa, pb) = (self.f32_prop(*a, fprops), self.f32_prop(*b, fprops));
                let lb_a = if (pb & nf) == nf {
                    self.f32_min_pos(*a, fprops, depth - 1)
                } else {
                    None
                };
                let lb_b = if (pa & nf) == nf {
                    self.f32_min_pos(*b, fprops, depth - 1)
                } else {
                    None
                };
                match (lb_a, lb_b) {
                    (Some(x), Some(y)) => Some(x.max(y)),
                    (Some(x), None) => Some(x),
                    (None, Some(y)) => Some(y),
                    (None, None) => None,
                }
            }
            Op::Select(_, t, f) => {
                let lt = self.f32_min_pos(*t, fprops, depth - 1)?;
                let lf = self.f32_min_pos(*f, fprops, depth - 1)?;
                Some(lt.min(lf))
            }
            _ => None,
        }
    }

    /// Exact `f32` properties of an `i32` value interpreted as raw IEEE-754 bits
    /// (follows bitcasts from `f32`, integer bit-constants, `select` muxes, and
    /// sign-clearing `And` / non-zero `Or` bit operations). Strictly monotone in `fprops`.
    fn i32_as_f32_prop(&self, v: V, fprops: &[u8], depth: u32) -> u8 {
        if let Some((32, bits)) = self.int_k(v) {
            return f32_const_props(bits as u32);
        }
        let V::Inst(xi) = v else { return 0 };
        match self.insts[xi as usize].op {
            Op::Cast(Cast::Bitcast, src)
                if self.types[self.type_of(src).0 as usize] == TypeDef::Float =>
            {
                self.f32_prop(src, fprops)
            }
            Op::Select(_, t, f) if depth > 0 => {
                self.i32_as_f32_prop(t, fprops, depth - 1)
                    & self.i32_as_f32_prop(f, fprops, depth - 1)
            }
            Op::Bin(op, a, b) => {
                let mut p = 0u8;
                if op == Bin::And {
                    let ka = self.int_k(a).map(|(_, k)| k as u32);
                    let kb = self.int_k(b).map(|(_, k)| k as u32);
                    if ka == Some(0x7FFF_FFFF) && depth > 0 {
                        p |= self.i32_as_f32_prop(b, fprops, depth - 1);
                    } else if kb == Some(0x7FFF_FFFF) && depth > 0 {
                        p |= self.i32_as_f32_prop(a, fprops, depth - 1);
                    }
                    if ka.is_some_and(|k| k & 0x8000_0000 == 0)
                        || kb.is_some_and(|k| k & 0x8000_0000 == 0)
                    {
                        p |= F_NONNEG | F_STRICT_NONNEG;
                    }
                } else if op == Bin::Xor && depth > 0 {
                    let ka = self.int_k(a).map(|(_, k)| k as u32);
                    let kb = self.int_k(b).map(|(_, k)| k as u32);
                    if ka == Some(0x8000_0000) {
                        p |= self.i32_as_f32_prop(b, fprops, depth - 1)
                            & !(F_NONNEG | F_STRICT_NONNEG);
                    } else if kb == Some(0x8000_0000) {
                        p |= self.i32_as_f32_prop(a, fprops, depth - 1)
                            & !(F_NONNEG | F_STRICT_NONNEG);
                    }
                } else if op == Bin::Or
                    && (self.int_k(a).is_some_and(|(_, k)| k & 0x7FFF_FFFF != 0)
                        || self.int_k(b).is_some_and(|(_, k)| k & 0x7FFF_FFFF != 0))
                {
                    p |= F_NONZERO;
                }
                p
            }
            _ => 0,
        }
    }

    /// Evaluates exact `f32` properties for instruction `i` from `fprops`.
    fn eval_f32_prop(&self, i: u32, fprops: &[u8]) -> u8 {
        let inst = &self.insts[i as usize];
        if self.types[inst.ty.0 as usize] != TypeDef::Float {
            return 0;
        }
        match &inst.op {
            Op::Cast(Cast::UiToFp, x) => {
                let mut p = F_NONNEG | F_STRICT_NONNEG | F_FINITE | F_BOUNDED;
                let ub = self.max_u32_bound(*x, 4);
                if ub <= 536_870_912 {
                    p |= F_MEDIUM;
                }
                if ub <= 65536 {
                    p |= F_SMALL;
                }
                if ub <= 1 {
                    p |= F_UNIT;
                }
                p
            }
            Op::Cast(Cast::SiToFp, _) => F_FINITE | F_BOUNDED,
            Op::Cast(Cast::Bitcast, x) => {
                if self.types[self.type_of(*x).0 as usize] == TypeDef::Float {
                    return self.f32_prop(*x, fprops);
                }
                self.i32_as_f32_prop(*x, fprops, 4)
            }
            Op::Call(fn_id, args) => {
                let name = self.funcs[*fn_id as usize].name.as_str();
                if name == "dx.op.legacyF16ToF32" && args.len() == 2 {
                    let (z, _) = self.known_bits(args[1], 4);
                    let mut p = 0u8;
                    // If at least one of the 5 f16 exponent bits (0x7C00) is known 0,
                    // the half cannot be Inf or NaN -> |val| <= 65504 <= 2^16, and sign
                    // bit 0 is IEEE-exact (no NaN sign canonicalization ambiguity).
                    if z & 0x7C00 != 0 {
                        p |= F_FINITE | F_BOUNDED | F_MEDIUM | F_SMALL;
                        if z & 0x8000 != 0 {
                            p |= F_NONNEG | F_STRICT_NONNEG;
                        }
                    }
                    p
                } else if name == "dx.op.unary.f32" && args.len() == 2 {
                    let px = self.f32_prop(args[1], fprops);
                    match self.int_k(args[0]).map(|(_, k)| k) {
                        Some(6) => {
                            F_NONNEG
                                | F_STRICT_NONNEG
                                | (px & (F_FINITE | F_NONZERO | F_BOUNDED | F_MEDIUM | F_SMALL | F_UNIT))
                        }
                        Some(7) => {
                            F_NONNEG | F_STRICT_NONNEG | F_FINITE | F_BOUNDED | F_MEDIUM | F_SMALL | F_UNIT
                        }
                        Some(22) if px & F_FINITE != 0 => {
                            F_NONNEG | F_STRICT_NONNEG | F_FINITE | F_BOUNDED | F_MEDIUM | F_SMALL | F_UNIT
                        }
                        Some(24) if px & (F_NONNEG | F_FINITE) == (F_NONNEG | F_FINITE) => {
                            let mut p = F_NONNEG | F_FINITE | (px & (F_NONZERO | F_STRICT_NONNEG));
                            // `sqrt(2^59) = 2^29.5 > 2^29`, so `F_BOUNDED` stays `F_BOUNDED` only.
                            if px & F_BOUNDED != 0 {
                                p |= F_BOUNDED;
                            }
                            // `sqrt(2^29) = 2^14.5 <= 2^16`.
                            if px & F_MEDIUM != 0 {
                                p |= F_SMALL | F_MEDIUM | F_BOUNDED;
                            }
                            if px & F_UNIT != 0 {
                                p |= F_UNIT | F_SMALL | F_MEDIUM | F_BOUNDED;
                            }
                            p
                        }
                        Some(21) => {
                            let is_neg_nonneg = if let V::Inst(si) = args[1]
                                && let Op::Bin(Bin::Sub, z, x) = self.insts[si as usize].op
                                && self.float_k(z) == Some(0x8000_0000)
                            {
                                (self.f32_prop(x, fprops) & (F_NONNEG | F_FINITE))
                                    == (F_NONNEG | F_FINITE)
                            } else {
                                false
                            };
                            if is_neg_nonneg {
                                // `exp2(-x)` for finite `x >= 0` is in `[+0.0, 1.0]`.
                                F_NONNEG
                                    | F_STRICT_NONNEG
                                    | F_FINITE
                                    | F_BOUNDED
                                    | F_MEDIUM
                                    | F_SMALL
                                    | F_UNIT
                            } else if px & F_UNIT != 0 {
                                F_NONNEG
                                    | F_STRICT_NONNEG
                                    | F_FINITE
                                    | F_NONZERO
                                    | F_BOUNDED
                                    | F_MEDIUM
                                    | F_SMALL
                            } else if (px & (F_NONNEG | F_FINITE)) == (F_NONNEG | F_FINITE) {
                                F_NONNEG | F_STRICT_NONNEG | F_NONZERO
                            } else if px & F_FINITE != 0 {
                                F_NONNEG | F_STRICT_NONNEG
                            } else {
                                0
                            }
                        }
                        Some(23) if px & F_FINITE != 0 => {
                            // `log2(x)` for finite normal `x >= lb >= 2^-126`: in `[-126, 128]`.
                            if let Some(lb) = self.f32_min_pos(args[1], fprops, 4) {
                                let mut p = F_FINITE | F_BOUNDED | F_MEDIUM | F_SMALL;
                                if lb >= 1.0 {
                                    p |= F_NONNEG | F_STRICT_NONNEG;
                                }
                                p
                            } else {
                                0
                            }
                        }
                        Some(25) => {
                            let mut p = 0u8;
                            if (px & (F_NONNEG | F_FINITE)) == (F_NONNEG | F_FINITE) {
                                p |= F_NONNEG | F_NONZERO | (px & F_STRICT_NONNEG);
                            }
                            // FTZ-safe normal positive lower bound `x >= lb >= 2^-126`:
                            // `rsqrt(x) <= 1 / sqrt(lb)` is finite (even if `x == +Inf` -> `+0.0`).
                            if let Some(lb) = self.f32_min_pos(args[1], fprops, 4) {
                                p |= F_NONNEG | F_STRICT_NONNEG | F_FINITE;
                                if px & F_FINITE != 0 {
                                    p |= F_NONZERO;
                                }
                                // 2^-116 -> rsqrt <= 2^58 < 2^59 (`F_BOUNDED`).
                                if lb >= f32::from_bits(0x0580_0000) {
                                    p |= F_BOUNDED;
                                }
                                // 2^-56 -> rsqrt <= 2^28 < 2^29 (`F_MEDIUM`).
                                if lb >= f32::from_bits(0x2380_0000) {
                                    p |= F_MEDIUM | F_BOUNDED;
                                }
                                // 2^-30 -> rsqrt <= 2^15 < 2^16 (`F_SMALL`).
                                if lb >= f32::from_bits(0x3080_0000) {
                                    p |= F_SMALL | F_MEDIUM | F_BOUNDED;
                                }
                                if lb >= 1.0 {
                                    p |= F_UNIT | F_SMALL | F_MEDIUM | F_BOUNDED;
                                }
                            }
                            p
                        }
                        Some(12 | 13) if px & F_FINITE != 0 => {
                            F_FINITE | F_BOUNDED | F_MEDIUM | F_SMALL | F_UNIT
                        }
                        Some(26..=29) if px & F_FINITE != 0 => {
                            F_FINITE
                                | (px & (F_NONNEG | F_STRICT_NONNEG | F_BOUNDED | F_MEDIUM | F_SMALL | F_UNIT))
                        }
                        _ => 0,
                    }
                } else if name == "dx.op.binary.f32" && args.len() == 3 {
                    let (pa, pb) = (self.f32_prop(args[1], fprops), self.f32_prop(args[2], fprops));
                    match self.int_k(args[0]).map(|(_, k)| k) {
                        Some(35) => {
                            // FMax
                            let pos_fin_nz = F_NONNEG | F_FINITE | F_NONZERO;
                            let mut p = (pa & pb) | self.clamp_range_props(args[1], args[2], true);
                            if (pa & pos_fin_nz) == pos_fin_nz || (pb & pos_fin_nz) == pos_fin_nz {
                                p |= F_NONNEG | F_STRICT_NONNEG | F_NONZERO;
                            }
                            p
                        }
                        Some(36) => {
                            // FMin
                            let mut p = (pa & pb) | self.clamp_range_props(args[1], args[2], false);
                            let nonneg_fin = F_NONNEG | F_FINITE;
                            if (pa & F_NONNEG != 0 && (pb & nonneg_fin) == nonneg_fin)
                                || (pb & F_NONNEG != 0 && (pa & nonneg_fin) == nonneg_fin)
                            {
                                p |= F_NONNEG | F_FINITE;
                                if (pa & pb & F_STRICT_NONNEG) != 0 {
                                    p |= F_STRICT_NONNEG;
                                }
                                if (pa | pb) & F_BOUNDED != 0 {
                                    p |= F_BOUNDED;
                                }
                                if (pa | pb) & F_MEDIUM != 0 {
                                    p |= F_MEDIUM | F_BOUNDED;
                                }
                                if (pa | pb) & F_SMALL != 0 {
                                    p |= F_SMALL | F_MEDIUM | F_BOUNDED;
                                }
                                if (pa | pb) & F_UNIT != 0 {
                                    p |= F_UNIT | F_SMALL | F_MEDIUM | F_BOUNDED;
                                }
                            }
                            p
                        }
                        _ => 0,
                    }
                } else if name == "dx.op.tertiary.f32"
                    && args.len() == 4
                    && self.int_k(args[0]).is_some_and(|(_, k)| k == 46)
                {
                    let (pa, pb, pc) = (
                        self.f32_prop(args[1], fprops),
                        self.f32_prop(args[2], fprops),
                        self.f32_prop(args[3], fprops),
                    );
                    let mut p = 0u8;
                    if (pa & pb & pc & F_BOUNDED) != 0 {
                        p |= F_FINITE;
                        if (pa & pb & pc & F_MEDIUM) != 0 {
                            p |= F_BOUNDED;
                        }
                        if (pa & pb & pc & F_UNIT) != 0 {
                            p |= F_SMALL | F_MEDIUM | F_BOUNDED;
                        } else if ((pa & F_UNIT != 0 && pb & F_SMALL != 0)
                            || (pb & F_UNIT != 0 && pa & F_SMALL != 0))
                            && (pc & F_SMALL) != 0
                        {
                            p |= F_MEDIUM | F_BOUNDED;
                        }
                    }
                    let nf = F_NONNEG | F_FINITE;
                    let sq = args[1] == args[2] && (pa & F_FINITE) != 0;
                    if (sq || ((pa & nf) == nf && (pb & nf) == nf)) && (pc & nf) == nf {
                        p |= F_NONNEG;
                        if (pc & F_STRICT_NONNEG) != 0 && (sq || (pa & pb & F_STRICT_NONNEG) != 0) {
                            p |= F_STRICT_NONNEG;
                        }
                        if (pc & F_NONZERO) != 0 {
                            p |= F_NONZERO;
                        }
                    }
                    p
                } else {
                    0
                }
            }
            Op::Bin(Bin::Add, a, b) => {
                let (pa, pb) = (self.f32_prop(*a, fprops), self.f32_prop(*b, fprops));
                let mut p = 0u8;
                if (pa & pb & F_BOUNDED) != 0 {
                    p |= F_FINITE;
                    if (pa & pb & F_MEDIUM) != 0 {
                        p |= F_BOUNDED;
                    }
                    if (pa & pb & F_SMALL) != 0 {
                        p |= F_MEDIUM | F_BOUNDED;
                    }
                    if (pa & pb & F_UNIT) != 0 {
                        p |= F_SMALL | F_MEDIUM | F_BOUNDED;
                    }
                }
                let nf = F_NONNEG | F_FINITE;
                if (pa & nf) == nf && (pb & nf) == nf {
                    p |= F_NONNEG;
                    if (pa & pb & F_STRICT_NONNEG) != 0 {
                        p |= F_STRICT_NONNEG;
                    }
                    if (pa | pb) & F_NONZERO != 0 {
                        p |= F_NONZERO;
                    }
                }
                p
            }
            Op::Bin(Bin::Sub, a, b) => {
                let (pa, pb) = (self.f32_prop(*a, fprops), self.f32_prop(*b, fprops));
                // IEEE float negation (`-0.0 - x`) flips sign only, preserving
                // finiteness, non-zero magnitude, and magnitude bounds.
                if self.float_k(*a) == Some(0x8000_0000) {
                    return pb & (F_FINITE | F_NONZERO | F_BOUNDED | F_MEDIUM | F_SMALL | F_UNIT);
                }
                let mut p = 0u8;
                if (pa & pb & F_BOUNDED) != 0 {
                    p |= F_FINITE;
                    if (pa & pb & F_MEDIUM) != 0 {
                        p |= F_BOUNDED;
                    }
                    if (pa & pb & F_SMALL) != 0 {
                        p |= F_MEDIUM | F_BOUNDED;
                    }
                    if (pa & pb & F_UNIT) != 0 {
                        p |= F_SMALL | F_MEDIUM | F_BOUNDED;
                    }
                }
                p
            }
            Op::Bin(Bin::Mul, a, b) => {
                let (pa, pb) = (self.f32_prop(*a, fprops), self.f32_prop(*b, fprops));
                let mut p = 0u8;
                if ((pa & F_UNIT) != 0 && (pb & F_FINITE) != 0)
                    || ((pb & F_UNIT) != 0 && (pa & F_FINITE) != 0)
                {
                    p |= F_FINITE;
                }
                if (pa & pb & F_BOUNDED) != 0 {
                    p |= F_FINITE;
                    if (pa & pb & F_MEDIUM) != 0 || (pa & F_UNIT) != 0 || (pb & F_UNIT) != 0 {
                        p |= F_BOUNDED;
                    }
                    if ((pa & F_UNIT) != 0 && (pb & F_MEDIUM) != 0)
                        || ((pb & F_UNIT) != 0 && (pa & F_MEDIUM) != 0)
                    {
                        p |= F_MEDIUM | F_BOUNDED;
                    }
                    if ((pa & F_UNIT) != 0 && (pb & F_SMALL) != 0)
                        || ((pb & F_UNIT) != 0 && (pa & F_SMALL) != 0)
                    {
                        p |= F_SMALL | F_MEDIUM | F_BOUNDED;
                    }
                    if (pa & pb & F_UNIT) != 0 {
                        p |= F_UNIT | F_SMALL | F_MEDIUM | F_BOUNDED;
                    }
                }
                let nf = F_NONNEG | F_FINITE;
                if a == b && (pa & F_FINITE) != 0 {
                    p |= F_NONNEG | F_STRICT_NONNEG;
                } else if (pa & nf) == nf && (pb & nf) == nf {
                    p |= F_NONNEG;
                    if (pa & pb & F_STRICT_NONNEG) != 0 {
                        p |= F_STRICT_NONNEG;
                    }
                }
                p
            }
            Op::Bin(Bin::SDiv, a, b) => {
                // Float `a / b`: finite constant `|a| >= 1e-18` divided by `F_BOUNDED`
                // (`|b| <= 1e18`) yields `|a / b| >= 1e-36 > 2^-126` (non-zero even
                // under GPU FTZ, or `±Inf` when `b == ±0.0`).
                let (pa, pb) = (self.f32_prop(*a, fprops), self.f32_prop(*b, fprops));
                let mut p = 0u8;
                if let Some(bits) = self.float_k(*a) {
                    let mag = bits & 0x7FFF_FFFF;
                    // `0x21B8_77BB` ≈ 1e-18, `0x7F80_0000` = +Inf.
                    if (0x21B8_77BB..0x7F80_0000).contains(&mag) {
                        if pb & F_BOUNDED != 0 {
                            p |= F_NONZERO;
                        }
                        if bits & 0x8000_0000 == 0
                            && (pb & (F_NONNEG | F_FINITE)) == (F_NONNEG | F_FINITE)
                        {
                            p |= F_NONNEG | (pb & F_STRICT_NONNEG);
                        }
                    }
                }
                // FTZ-safe normal positive denominator `b >= lb >= 2^-126`:
                // guarantees `a / b` cannot divide by zero (or subnormal flushed to zero).
                if let Some(lb) = self.f32_min_pos(*b, fprops, 4) {
                    if (pa & (F_NONNEG | F_FINITE)) == (F_NONNEG | F_FINITE) {
                        p |= F_NONNEG | (pa & F_STRICT_NONNEG);
                    }
                    if pa & F_UNIT != 0 {
                        // `|a| <= 1.0`: `|a / b| <= 1.0 / lb` (with 2x-16x ULP safety margin).
                        if lb >= f32::from_bits(0x0180_0000) {
                            // lb >= 2^-124 -> <= 2^124 < 2^128
                            p |= F_FINITE;
                        }
                        if lb >= f32::from_bits(0x2280_0000) {
                            // lb >= 2^-58 -> <= 2^58 < 2^59
                            p |= F_BOUNDED | F_FINITE;
                        }
                        if lb >= f32::from_bits(0x3180_0000) {
                            // lb >= 2^-28 -> <= 2^28 < 2^29
                            p |= F_MEDIUM | F_BOUNDED | F_FINITE;
                        }
                        if lb >= f32::from_bits(0x3800_0000) {
                            // lb >= 2^-15 -> <= 2^15 < 2^16
                            p |= F_SMALL | F_MEDIUM | F_BOUNDED | F_FINITE;
                        }
                        if lb >= 1.0 {
                            p |= F_UNIT | F_SMALL | F_MEDIUM | F_BOUNDED | F_FINITE;
                        }
                    } else if pa & F_BOUNDED != 0 && lb >= f32::from_bits(0x2200_0000) {
                        // `|a| <= 2^59`, `lb >= 2^-59` -> `|a / b| <= 2^118 < 2^128`.
                        p |= F_FINITE;
                        if pa & F_SMALL != 0 && lb >= f32::from_bits(0x2A80_0000) {
                            // `|a| <= 2^16`, `lb >= 2^-42` -> `|a / b| <= 2^58 < 2^59`.
                            p |= F_BOUNDED;
                            if lb >= f32::from_bits(0x3980_0000) {
                                // `lb >= 2^-12` -> `|a / b| <= 2^28 < 2^29`.
                                p |= F_MEDIUM;
                            }
                        } else if pa & F_MEDIUM != 0 && lb >= f32::from_bits(0x3100_0000) {
                            // `|a| <= 2^29`, `lb >= 2^-29` -> `|a / b| <= 2^58 < 2^59`.
                            p |= F_BOUNDED;
                        }
                    }
                }
                p
            }
            Op::Select(_, t, f) => {
                let mut p = self.f32_prop(*t, fprops) & self.f32_prop(*f, fprops);
                // `max_min(true, a, b)` resolves `(-0.0, +0.0) -> +0.0`, so whenever
                // either operand is finite non-negative (e.g. `+0.0`), the result is `F_NONNEG`
                // (not `F_STRICT_NONNEG`, since stripping `max_min` would drop the sign guard).
                if let Some((_, a, b, true)) = self.max_min_parts(V::Inst(i)) {
                    let (pa, pb) = (self.f32_prop(a, fprops), self.f32_prop(b, fprops));
                    let nf = F_NONNEG | F_FINITE;
                    if (pa & nf) == nf || (pb & nf) == nf {
                        p |= F_NONNEG;
                        if (pa & pb & F_FINITE) != 0 {
                            p |= F_FINITE;
                            if (pa & pb & F_BOUNDED) != 0 {
                                p |= F_BOUNDED;
                            }
                            if (pa & pb & F_MEDIUM) != 0 {
                                p |= F_MEDIUM;
                            }
                            if (pa & pb & F_SMALL) != 0 {
                                p |= F_SMALL;
                            }
                            if (pa & pb & F_UNIT) != 0 {
                                p |= F_UNIT;
                            }
                        }
                    }
                }
                p
            }
            Op::Phi(inc) => {
                let mut acc = F_ALL;
                let mut any = false;
                for &(v, _) in inc {
                    if v == V::Inst(i) {
                        continue;
                    }
                    acc &= self.f32_prop(v, fprops);
                    any = true;
                }
                if any { acc } else { 0 }
            }
            _ => 0,
        }
    }

    /// Computes exact backward liveness + zero-sign observability (`need_zero_sign[i]`):
    /// `need_zero_sign[i] == false` proves that no reachable side-effecting instruction
    /// can observe the difference between `+0.0` and `-0.0` in `V::Inst(i)`.
    /// Every condition that suppresses `zsign` when `nz == true` depends only on
    /// constants or `F_NONZERO` (both invariant under zero-sign stripping), so
    /// simultaneous replacement of all `!need_zero_sign` `max_min` / `legacy_mul`
    /// instructions is strictly bit-exact.
    fn compute_need_zero_sign(
        &self,
        order: &[usize],
        repl: &[Option<V>],
        effects: &[Effect],
        fprops: &[u8],
    ) -> Vec<bool> {
        let n = self.insts.len();
        let mut live = vec![false; n];
        let mut zsign = vec![false; n];

        let mark_live = |v: V, live: &mut [bool]| -> bool {
            if let V::Inst(u) = resolve(repl, v)
                && !live[u as usize]
            {
                live[u as usize] = true;
                return true;
            }
            false
        };
        let mark_z = |v: V, live: &mut [bool], zsign: &mut [bool]| -> bool {
            let mut ch = false;
            if let V::Inst(u) = resolve(repl, v) {
                if !live[u as usize] {
                    live[u as usize] = true;
                    ch = true;
                }
                if !zsign[u as usize] {
                    zsign[u as usize] = true;
                    ch = true;
                }
            }
            ch
        };

        // Seed roots: terminators and instructions with write/side effects.
        for &b in order {
            let blk = &self.blocks[b];
            if let Some(Term::CondBr(c, ..)) = blk.term {
                mark_live(c, &mut live);
            }
            for &id in &blk.body {
                if repl[id as usize].is_some() {
                    continue;
                }
                if self.class(effects, id) == Effect::Writes {
                    live[id as usize] = true;
                    zsign[id as usize] = true;
                }
            }
        }

        let is_neg_zero = |v: V| self.float_k(v) == Some(0x8000_0000);
        let is_neg_fin_const = |v: V| {
            self.float_k(v).is_some_and(|bits| {
                let f = f32::from_bits(bits);
                f.is_finite() && f < 0.0
            })
        };

        let mut converged = false;
        for _ in 0..16 {
            let mut ch = false;
            for &b in order.iter().rev() {
                let blk = &self.blocks[b];
                for &id in blk.body.iter().rev().chain(blk.phis.iter().rev()) {
                    let idx = id as usize;
                    if repl[idx].is_some() || !live[idx] {
                        continue;
                    }
                    let nz = zsign[idx];
                    let ty = self.insts[idx].ty;
                    let is_float = self.types[ty.0 as usize] == TypeDef::Float;

                    // Special case 1: `max_min` with dead zero sign only keeps its `FMax/FMin` alive.
                    if !nz
                        && let Some((fminmax, _, _, _)) = self.max_min_parts(V::Inst(id))
                    {
                        ch |= mark_live(fminmax, &mut live);
                        continue;
                    }
                    // Special case 2: `legacy_mul` with dead zero sign and `legacy_mul_sign_only`
                    // only keeps its `fmul` alive.
                    if !nz
                        && let Some((mul_v, ma, mb)) = self.legacy_mul_parts(V::Inst(id), fprops)
                        && self.legacy_mul_sign_only(ma, mb, fprops)
                    {
                        ch |= mark_live(mul_v, &mut live);
                        continue;
                    }
                    // Special case 3: remaining `legacy_mul` (`select(cond, +0.0, fmul)`):
                    // if `legacy_mul_exact` will strip the select into `fmul`, propagate `nz`
                    // through `fmul`; otherwise `legacy_mul` overrides `±0.0` with `+0.0` itself.
                    if let Some((mul_v, ma, mb)) = self.legacy_mul_parts(V::Inst(id), fprops) {
                        if let Op::Select(c, t, f) = self.insts[idx].op {
                            ch |= mark_live(c, &mut live);
                            ch |= mark_live(t, &mut live);
                            ch |= mark_live(f, &mut live);
                            if nz && self.legacy_mul_exact(ma, mb, fprops) {
                                ch |= mark_z(mul_v, &mut live, &mut zsign);
                            }
                        }
                        continue;
                    }

                    match &self.insts[idx].op {
                        Op::Cmp(p, a, b) if *p <= pred::TRUE => {
                            ch |= mark_live(*a, &mut live);
                            ch |= mark_live(*b, &mut live);
                        }
                        Op::Cast(Cast::FpToUi | Cast::FpToSi, x) => {
                            ch |= mark_live(*x, &mut live);
                        }
                        Op::Cast(Cast::Bitcast, x)
                            if is_float
                                && self.types[self.type_of(*x).0 as usize] == TypeDef::Float =>
                        {
                            ch |= mark_live(*x, &mut live);
                            if nz {
                                ch |= mark_z(*x, &mut live, &mut zsign);
                            }
                        }
                        Op::Bin(Bin::Add, a, b) if is_float => {
                            ch |= mark_live(*a, &mut live);
                            ch |= mark_live(*b, &mut live);
                            if nz {
                                let (ra, rb) = (resolve(repl, *a), resolve(repl, *b));
                                if (self.f32_prop(rb, fprops) & (F_STRICT_NONNEG | F_NONZERO)) == 0
                                {
                                    ch |= mark_z(*a, &mut live, &mut zsign);
                                }
                                if (self.f32_prop(ra, fprops) & (F_STRICT_NONNEG | F_NONZERO)) == 0
                                {
                                    ch |= mark_z(*b, &mut live, &mut zsign);
                                }
                            }
                        }
                        Op::Bin(Bin::Sub, a, b) if is_float => {
                            ch |= mark_live(*a, &mut live);
                            ch |= mark_live(*b, &mut live);
                            if nz {
                                let (ra, rb) = (resolve(repl, *a), resolve(repl, *b));
                                if (self.f32_prop(rb, fprops) & F_NONZERO) == 0 && !is_neg_zero(rb)
                                {
                                    ch |= mark_z(*a, &mut live, &mut zsign);
                                }
                                if (self.f32_prop(ra, fprops) & (F_STRICT_NONNEG | F_NONZERO)) == 0
                                {
                                    ch |= mark_z(*b, &mut live, &mut zsign);
                                }
                            }
                        }
                        Op::Bin(Bin::Mul, a, b) if is_float => {
                            ch |= mark_live(*a, &mut live);
                            ch |= mark_live(*b, &mut live);
                            if nz {
                                ch |= mark_z(*a, &mut live, &mut zsign);
                                ch |= mark_z(*b, &mut live, &mut zsign);
                            }
                        }
                        Op::Bin(Bin::SDiv, a, b) if is_float => {
                            ch |= mark_live(*a, &mut live);
                            if nz {
                                ch |= mark_z(*a, &mut live, &mut zsign);
                            }
                            // `x / +0.0` vs `x / -0.0` gives `+Inf` vs `-Inf`.
                            ch |= mark_z(*b, &mut live, &mut zsign);
                        }
                        Op::Select(c, t, f) if is_float => {
                            ch |= mark_live(*c, &mut live);
                            ch |= mark_live(*t, &mut live);
                            ch |= mark_live(*f, &mut live);
                            if nz {
                                ch |= mark_z(*t, &mut live, &mut zsign);
                                ch |= mark_z(*f, &mut live, &mut zsign);
                            }
                        }
                        Op::Phi(inc) if is_float => {
                            for &(v, _) in inc {
                                ch |= mark_live(v, &mut live);
                                if nz {
                                    ch |= mark_z(v, &mut live, &mut zsign);
                                }
                            }
                        }
                        Op::Call(fn_id, args) => {
                            let name = self.funcs[*fn_id as usize].name.as_str();
                            if name == "dx.op.unary.f32" && args.len() == 2 {
                                ch |= mark_live(args[0], &mut live);
                                ch |= mark_live(args[1], &mut live);
                                match self.int_k(args[0]).map(|(_, k)| k) {
                                    Some(6 | 7 | 13 | 21 | 22 | 23) => {}
                                    Some(12 | 24 | 26..=29) => {
                                        if nz {
                                            ch |= mark_z(args[1], &mut live, &mut zsign);
                                        }
                                    }
                                    _ => {
                                        ch |= mark_z(args[1], &mut live, &mut zsign);
                                    }
                                }
                            } else if name == "dx.op.binary.f32" && args.len() == 3 {
                                ch |= mark_live(args[0], &mut live);
                                ch |= mark_live(args[1], &mut live);
                                ch |= mark_live(args[2], &mut live);
                                match self.int_k(args[0]).map(|(_, k)| k) {
                                    Some(35) => {
                                        if nz {
                                            let pos_fin_nz = F_NONNEG | F_FINITE | F_NONZERO;
                                            let (ra, rb) =
                                                (resolve(repl, args[1]), resolve(repl, args[2]));
                                            if (self.f32_prop(rb, fprops) & pos_fin_nz)
                                                != pos_fin_nz
                                            {
                                                ch |= mark_z(args[1], &mut live, &mut zsign);
                                            }
                                            if (self.f32_prop(ra, fprops) & pos_fin_nz)
                                                != pos_fin_nz
                                            {
                                                ch |= mark_z(args[2], &mut live, &mut zsign);
                                            }
                                        }
                                    }
                                    Some(36) => {
                                        if nz {
                                            let (ra, rb) =
                                                (resolve(repl, args[1]), resolve(repl, args[2]));
                                            if !is_neg_fin_const(rb) {
                                                ch |= mark_z(args[1], &mut live, &mut zsign);
                                            }
                                            if !is_neg_fin_const(ra) {
                                                ch |= mark_z(args[2], &mut live, &mut zsign);
                                            }
                                        }
                                    }
                                    _ => {
                                        ch |= mark_z(args[1], &mut live, &mut zsign);
                                        ch |= mark_z(args[2], &mut live, &mut zsign);
                                    }
                                }
                            } else if name == "dx.op.tertiary.f32"
                                && args.len() == 4
                                && self.int_k(args[0]).is_some_and(|(_, k)| k == 46)
                            {
                                for &a in args {
                                    ch |= mark_live(a, &mut live);
                                }
                                if nz {
                                    let (ra, rb, rc) = (
                                        resolve(repl, args[1]),
                                        resolve(repl, args[2]),
                                        resolve(repl, args[3]),
                                    );
                                    if (self.f32_prop(rc, fprops) & (F_STRICT_NONNEG | F_NONZERO))
                                        == 0
                                    {
                                        ch |= mark_z(args[1], &mut live, &mut zsign);
                                        ch |= mark_z(args[2], &mut live, &mut zsign);
                                    }
                                    if ra != rb
                                        && (self.f32_prop(ra, fprops)
                                            & self.f32_prop(rb, fprops)
                                            & F_STRICT_NONNEG)
                                            == 0
                                    {
                                        ch |= mark_z(args[3], &mut live, &mut zsign);
                                    }
                                }
                            } else if name.starts_with("dx.op.sample")
                                || name.starts_with("dx.op.textureGather")
                                || name.starts_with("dx.op.calculateLOD")
                            {
                                // Texture coordinates, LOD, bias, clamp, and comparison
                                // references treat `+0.0` and `-0.0` identically.
                                for &a in args {
                                    ch |= mark_live(a, &mut live);
                                }
                            } else {
                                for &a in args {
                                    ch |= mark_z(a, &mut live, &mut zsign);
                                }
                            }
                        }
                        op => {
                            for_each_operand(op, |v| {
                                ch |= mark_z(v, &mut live, &mut zsign);
                            });
                        }
                    }
                }
            }
            if !ch {
                converged = true;
                break;
            }
        }
        if !converged {
            return vec![true; n];
        }
        zsign
    }

    /// Computes exact `f32` properties over `order` using a monotone greatest
    /// fixpoint for loop-carried `f32` phis (falls back to single-pass RPO if
    /// not converged within 8 iterations).
    fn compute_f32_props(&self, order: &[usize], repl: &[Option<V>]) -> Vec<u8> {
        let mut fprops = vec![0u8; self.insts.len()];
        // Seed every reachable `f32` instruction (both phis and loop-body defs
        // feeding backedges) with `F_ALL` so monotone greatest-fixpoint iteration
        // preserves invariants across loops (`p = phi(init, f(p))`).
        for &b in order {
            let blk = &self.blocks[b];
            for &id in blk.phis.iter().chain(&blk.body) {
                if repl[id as usize].is_none()
                    && self.types[self.insts[id as usize].ty.0 as usize] == TypeDef::Float
                {
                    fprops[id as usize] = F_ALL;
                }
            }
        }
        for _ in 0..8 {
            let mut ch = false;
            for &b in order {
                for &p in &self.blocks[b].phis {
                    if repl[p as usize].is_none() {
                        let v = self.eval_f32_prop(p, &fprops);
                        if fprops[p as usize] != v {
                            fprops[p as usize] = v;
                            ch = true;
                        }
                    }
                }
                for &i in &self.blocks[b].body {
                    if repl[i as usize].is_none() {
                        let v = self.eval_f32_prop(i, &fprops);
                        if fprops[i as usize] != v {
                            fprops[i as usize] = v;
                            ch = true;
                        }
                    }
                }
            }
            if !ch {
                return fprops;
            }
        }
        // Conservative fallback if a deeply nested cycle did not converge.
        fprops.fill(0);
        for &b in order {
            for &p in &self.blocks[b].phis {
                if repl[p as usize].is_none() {
                    fprops[p as usize] = self.eval_f32_prop(p, &fprops);
                }
            }
            for &i in &self.blocks[b].body {
                if repl[i as usize].is_none() {
                    fprops[i as usize] = self.eval_f32_prop(i, &fprops);
                }
            }
        }
        fprops
    }

    /// Jointly promotes reachable `i32` phis and `i32` selects into native `f32`
    /// phis and selects across connected float-carrying subgraphs, inserting
    /// shared dominating boundary bitcasts at the rare `i32` entry/exit edges
    /// whenever the connected component strictly eliminates more bitcasts than it
    /// inserts (or has zero boundary cost with at least one `-> f32` consumer).
    ///
    /// Bit-exact for all 2^32 IEEE-754 patterns (including NaN payloads and
    /// signed zeros); eliminates thousands of round-trip bitcasts around VGPR
    /// exec-guarded selects and lets `compute_f32_props` prove `F_FINITE` across
    /// selects and phis whose endpoints touch raw loads or bit-twiddling ops.
    fn promote_float_values(&mut self, order: &[usize]) -> bool {
        let Some(f32_ty) = self.type_ids.get(&TypeDef::Float).copied().map(Ty) else {
            return false;
        };
        let Some(i32_ty) = self.type_ids.get(&TypeDef::Int(32)).copied().map(Ty) else {
            return false;
        };
        if order.is_empty() {
            return false;
        }
        let n = self.insts.len();
        let mut cand_idx = vec![u32::MAX; n];
        let mut in_term = vec![false; n];
        // `(block_idx, is_phi)` for every reachable instruction (`u32::MAX` = unreachable).
        let mut inst_loc: Vec<(u32, bool)> = vec![(u32::MAX, false); n];
        let mut cands = Vec::new();
        for &b in order {
            let blk = &self.blocks[b];
            for &p in &blk.phis {
                inst_loc[p as usize] = (b as u32, true);
                let inst = &self.insts[p as usize];
                if self.types[inst.ty.0 as usize] == TypeDef::Int(32)
                    && let Op::Phi(inc) = &inst.op
                    && !inc.is_empty()
                {
                    cand_idx[p as usize] = cands.len() as u32;
                    cands.push(p);
                }
            }
            for &i in &blk.body {
                inst_loc[i as usize] = (b as u32, false);
                let inst = &self.insts[i as usize];
                if self.types[inst.ty.0 as usize] == TypeDef::Int(32)
                    && matches!(inst.op, Op::Select(..))
                {
                    cand_idx[i as usize] = cands.len() as u32;
                    cands.push(i);
                }
            }
            if let Some(Term::CondBr(V::Inst(c), ..)) = blk.term {
                in_term[c as usize] = true;
            }
        }
        if cands.is_empty() {
            return false;
        }
        let nc = cands.len();
        // Flat CSR of reachable users for candidate instructions only (2 allocations total),
        // plus total reachable user count of `bitcast(f32 -> i32)` instructions for exact
        // cost accounting.
        let mut user_off = vec![0u32; nc + 1];
        let mut f2i_uses = vec![0u32; n];
        for &b in order {
            let blk = &self.blocks[b];
            for &id in blk.phis.iter().chain(&blk.body) {
                for_each_operand(&self.insts[id as usize].op, |v| {
                    if let V::Inst(u) = v {
                        let ci = cand_idx[u as usize];
                        if ci != u32::MAX {
                            user_off[ci as usize + 1] += 1;
                        }
                        if matches!(
                            self.insts[u as usize].op,
                            Op::Cast(Cast::Bitcast, src)
                                if self.types[self.type_of(src).0 as usize] == TypeDef::Float
                        ) {
                            f2i_uses[u as usize] = f2i_uses[u as usize].saturating_add(1);
                        }
                    }
                });
            }
            if let Some(Term::CondBr(V::Inst(u), ..)) = blk.term {
                f2i_uses[u as usize] = f2i_uses[u as usize].saturating_add(1);
            }
        }
        for i in 0..nc {
            user_off[i + 1] += user_off[i];
        }
        let total_uses = user_off[nc] as usize;
        let mut user_data = vec![0u32; total_uses];
        let mut cur_off = user_off[..nc].to_vec();
        for &b in order {
            let blk = &self.blocks[b];
            for &id in blk.phis.iter().chain(&blk.body) {
                for_each_operand(&self.insts[id as usize].op, |v| {
                    if let V::Inst(u) = v {
                        let ci = cand_idx[u as usize];
                        if ci != u32::MAX {
                            let pos = cur_off[ci as usize] as usize;
                            user_data[pos] = id;
                            cur_off[ci as usize] += 1;
                        }
                    }
                });
            }
        }
        let users_of = |p: u32| -> &[u32] {
            let ci = cand_idx[p as usize] as usize;
            &user_data[user_off[ci] as usize..user_off[ci + 1] as usize]
        };
        let is_f2i_bc = |m: &Self, v: V| -> bool {
            matches!(
                v,
                V::Inst(vi)
                    if matches!(
                        m.insts[vi as usize].op,
                        Op::Cast(Cast::Bitcast, src)
                            if m.types[m.type_of(src).0 as usize] == TypeDef::Float
                    )
            )
        };
        let is_i2f_bc = |m: &Self, u: u32| -> bool {
            matches!(m.insts[u as usize].op, Op::Cast(Cast::Bitcast, _))
                && m.types[m.insts[u as usize].ty.0 as usize] == TypeDef::Float
        };
        let is_int_const = |m: &Self, v: V| -> bool {
            matches!(
                v,
                V::Const(ci) if matches!(m.consts[ci as usize].1, Const::Int(_) | Const::Undef)
            )
        };
        // Seed only candidates reachable (undirected within `cands`) from at least one
        // `bitcast(f32 -> i32)` input or `bitcast(i32 -> f32)` user, so purely integer
        // selects/phis are never touched.
        let mut is_cand = vec![false; n];
        let mut queue: Vec<u32> = Vec::new();
        for &p in &cands {
            if in_term[p as usize] || users_of(p).is_empty() {
                continue;
            }
            let touches_in = match &self.insts[p as usize].op {
                Op::Phi(inc) => inc.iter().any(|&(v, _)| is_f2i_bc(self, v)),
                Op::Select(_, t, f) => is_f2i_bc(self, *t) || is_f2i_bc(self, *f),
                _ => false,
            };
            let touches_out = users_of(p).iter().any(|&u| is_i2f_bc(self, u));
            if touches_in || touches_out {
                is_cand[p as usize] = true;
                queue.push(p);
            }
        }
        if queue.is_empty() {
            return false;
        }
        // Build undirected adjacency across `cands` for seeding and component discovery.
        let mut qi = 0usize;
        while qi < queue.len() {
            let p = queue[qi];
            qi += 1;
            let mut visit_edge = |v: V| {
                if let V::Inst(vi) = v
                    && cand_idx[vi as usize] != u32::MAX
                    && !is_cand[vi as usize]
                    && !in_term[vi as usize]
                    && !users_of(vi).is_empty()
                {
                    is_cand[vi as usize] = true;
                    queue.push(vi);
                }
            };
            match &self.insts[p as usize].op {
                Op::Phi(inc) => {
                    for &(v, _) in inc {
                        visit_edge(v);
                    }
                }
                Op::Select(_, t, f) => {
                    visit_edge(*t);
                    visit_edge(*f);
                }
                _ => {}
            }
            for &u in users_of(p) {
                if cand_idx[u as usize] != u32::MAX
                    && !is_cand[u as usize]
                    && !in_term[u as usize]
                    && !users_of(u).is_empty()
                {
                    is_cand[u as usize] = true;
                    queue.push(u);
                }
            }
        }
        // Iteratively prune candidates whose local boundary cost exceeds their float-side
        // connections (or whose non-const operand is not reachable / valid for boundary cast).
        let active: Vec<u32> = queue;
        let check_local = |m: &Self, is_cand: &[bool], p: u32| -> bool {
            let mut f_in = 0u32;
            let mut i_in = 0u32;
            let mut seen_i: Vec<V> = Vec::new();
            let mut check_in = |v: V| -> bool {
                if is_int_const(m, v) {
                    return true;
                }
                if is_f2i_bc(m, v) {
                    f_in += 1;
                    return true;
                }
                let V::Inst(vi) = v else {
                    return false;
                };
                if is_cand[vi as usize] {
                    if vi != p {
                        f_in += 1;
                    }
                    return true;
                }
                if inst_loc[vi as usize].0 == u32::MAX {
                    return false;
                }
                if !seen_i.contains(&v) {
                    seen_i.push(v);
                    i_in += 1;
                }
                true
            };
            match &m.insts[p as usize].op {
                Op::Phi(inc) => {
                    for &(v, _) in inc {
                        if !check_in(v) {
                            return false;
                        }
                    }
                }
                Op::Select(_, t, f) => {
                    if !check_in(*t) || !check_in(*f) {
                        return false;
                    }
                }
                _ => return false,
            }
            let mut f_out = 0u32;
            let mut has_i_out = 0u32;
            for &u in users_of(p) {
                if is_cand[u as usize] {
                    if u != p {
                        f_out += 1;
                    }
                } else if is_i2f_bc(m, u) {
                    f_out += 1;
                } else {
                    has_i_out = 1;
                }
            }
            let f_links = f_in + f_out;
            let i_cost = i_in + has_i_out;
            f_links > 0 && f_links >= i_cost
        };
        loop {
            let mut dropped = false;
            for &p in &active {
                if !is_cand[p as usize] {
                    continue;
                }
                if !check_local(self, &is_cand, p) {
                    is_cand[p as usize] = false;
                    dropped = true;
                }
            }
            if !dropped {
                break;
            }
        }
        // Verify each connected component of surviving candidates has strictly positive
        // global bitcast reduction (or zero boundary cost with >= 1 `-> f32` consumer),
        // guaranteeing we never inflate instruction count on integer-heavy subgraphs.
        let mut comp_visited = vec![false; n];
        let mut comp_nodes: Vec<u32> = Vec::new();
        let mut promoted: Vec<u32> = Vec::new();
        for &seed in &active {
            if !is_cand[seed as usize] || comp_visited[seed as usize] {
                continue;
            }
            comp_nodes.clear();
            comp_visited[seed as usize] = true;
            comp_nodes.push(seed);
            let mut ci = 0usize;
            while ci < comp_nodes.len() {
                let p = comp_nodes[ci];
                ci += 1;
                let mut push_nbr = |v: V| {
                    if let V::Inst(vi) = v
                        && is_cand[vi as usize]
                        && !comp_visited[vi as usize]
                    {
                        comp_visited[vi as usize] = true;
                        comp_nodes.push(vi);
                    }
                };
                match &self.insts[p as usize].op {
                    Op::Phi(inc) => {
                        for &(v, _) in inc {
                            push_nbr(v);
                        }
                    }
                    Op::Select(_, t, f) => {
                        push_nbr(*t);
                        push_nbr(*f);
                    }
                    _ => {}
                }
                for &u in users_of(p) {
                    if is_cand[u as usize] && !comp_visited[u as usize] {
                        comp_visited[u as usize] = true;
                        comp_nodes.push(u);
                    }
                }
            }
            let mut in_bc_hits: HashMap<u32, u32> = HashMap::new();
            let mut boundary_in: std::collections::HashSet<V> = std::collections::HashSet::new();
            let mut removed_out_bc = 0u32;
            let mut added_out_bc = 0u32;
            let mut any_f2i_edge = false;
            for &p in &comp_nodes {
                let mut count_in = |v: V| {
                    if is_int_const(self, v) {
                        return;
                    }
                    if is_f2i_bc(self, v) {
                        any_f2i_edge = true;
                        if let V::Inst(vi) = v {
                            *in_bc_hits.entry(vi).or_insert(0) += 1;
                        }
                    } else if matches!(v, V::Inst(vi) if is_cand[vi as usize]) {
                        // Internal edge within this component.
                    } else {
                        boundary_in.insert(v);
                    }
                };
                match &self.insts[p as usize].op {
                    Op::Phi(inc) => {
                        for &(v, _) in inc {
                            count_in(v);
                        }
                    }
                    Op::Select(_, t, f) => {
                        count_in(*t);
                        count_in(*f);
                    }
                    _ => {}
                }
                let mut need_i_out = false;
                for &u in users_of(p) {
                    if is_cand[u as usize] {
                        continue;
                    }
                    if is_i2f_bc(self, u) {
                        removed_out_bc += 1;
                    } else {
                        need_i_out = true;
                    }
                }
                if need_i_out {
                    added_out_bc += 1;
                }
            }
            let removed_in_bc: u32 = in_bc_hits
                .iter()
                .filter(|&(&vi, &hits)| hits >= f2i_uses[vi as usize])
                .count() as u32;
            let removed_bc = removed_in_bc + removed_out_bc;
            let added_bc = boundary_in.len() as u32 + added_out_bc;
            // Accept component if it strictly reduces bitcasts, OR eliminates >= 1
            // `-> f32` bitcast with zero added boundary casts (strictly generalizes the
            // prior all-closed promotion).
            let accept = if added_bc == 0 {
                removed_out_bc > 0
            } else {
                removed_bc > added_bc && (removed_out_bc > 0 || any_f2i_edge)
            };
            if accept {
                promoted.extend_from_slice(&comp_nodes);
            } else {
                for &p in &comp_nodes {
                    is_cand[p as usize] = false;
                }
            }
        }
        if promoted.is_empty() {
            return false;
        }
        let f32_undef = self.undef(f32_ty);
        // Schedule dominating boundary bitcast insertions per block head / after-inst.
        let mut insert_at_head: HashMap<usize, Vec<u32>> = HashMap::new();
        let mut insert_after: HashMap<u32, Vec<u32>> = HashMap::new();
        let mut in_cast: HashMap<V, V> = HashMap::new();
        let entry_block = order[0];
        let mut map_val = |m: &mut Self, v: V| -> V {
            match v {
                V::Const(ci) => match m.consts[ci as usize].1 {
                    Const::Int(bits) => m.f32(bits as u32),
                    Const::Undef => f32_undef,
                    _ => unreachable!(),
                },
                V::Inst(vi) if is_cand[vi as usize] => V::Inst(vi),
                V::Inst(vi)
                    if matches!(
                        m.insts[vi as usize].op,
                        Op::Cast(Cast::Bitcast, src)
                            if m.types[m.type_of(src).0 as usize] == TypeDef::Float
                    ) =>
                {
                    match m.insts[vi as usize].op {
                        Op::Cast(Cast::Bitcast, src) => src,
                        _ => unreachable!(),
                    }
                }
                other => {
                    if let Some(&cached) = in_cast.get(&other) {
                        return cached;
                    }
                    let bc_id = m.insts.len() as u32;
                    m.insts.push(super::Inst {
                        ty: f32_ty,
                        op: Op::Cast(Cast::Bitcast, other),
                        flags: 0,
                    });
                    match other {
                        V::Inst(vi) => {
                            let (blk, is_phi) = inst_loc[vi as usize];
                            if is_phi {
                                insert_at_head.entry(blk as usize).or_default().push(bc_id);
                            } else {
                                insert_after.entry(vi).or_default().push(bc_id);
                            }
                        }
                        _ => {
                            insert_at_head.entry(entry_block).or_default().push(bc_id);
                        }
                    }
                    let res = V::Inst(bc_id);
                    in_cast.insert(other, res);
                    res
                }
            }
        };
        for &p in &promoted {
            match self.insts[p as usize].op.clone() {
                Op::Phi(old_inc) => {
                    let new_inc: Vec<(V, usize)> = old_inc
                        .into_iter()
                        .map(|(v, from)| (map_val(self, v), from))
                        .collect();
                    self.insts[p as usize].ty = f32_ty;
                    self.insts[p as usize].op = Op::Phi(new_inc);
                }
                Op::Select(c, t, f) => {
                    let nt = map_val(self, t);
                    let nf = map_val(self, f);
                    self.insts[p as usize].ty = f32_ty;
                    self.insts[p as usize].op = Op::Select(c, nt, nf);
                }
                _ => {}
            }
        }
        // Emit one shared `bitcast(f32 -> i32)` right after each promoted node that
        // still has non-float `i32` consumers, and rewrite those consumers once.
        let mut out_cast: HashMap<u32, V> = HashMap::new();
        let mut rewrite_users: Vec<u32> = Vec::new();
        for &p in &promoted {
            let mut need_out = false;
            for &u in users_of(p) {
                if !is_cand[u as usize] && !is_i2f_bc(self, u) {
                    need_out = true;
                    rewrite_users.push(u);
                }
            }
            if need_out {
                let bc_id = self.insts.len() as u32;
                self.insts.push(super::Inst {
                    ty: i32_ty,
                    op: Op::Cast(Cast::Bitcast, V::Inst(p)),
                    flags: 0,
                });
                let (blk, is_phi) = inst_loc[p as usize];
                if is_phi {
                    insert_at_head.entry(blk as usize).or_default().push(bc_id);
                } else {
                    insert_after.entry(p).or_default().push(bc_id);
                }
                out_cast.insert(p, V::Inst(bc_id));
            }
        }
        if !rewrite_users.is_empty() {
            rewrite_users.sort_unstable();
            rewrite_users.dedup();
            for u in rewrite_users {
                map_operands(&mut self.insts[u as usize].op, |v| match v {
                    V::Inst(x) => out_cast.get(&x).copied().unwrap_or(v),
                    _ => v,
                });
            }
        }
        // Splice newly inserted boundary bitcasts into their blocks in linear time.
        if !insert_at_head.is_empty() || !insert_after.is_empty() {
            let mut touched_blocks: std::collections::HashSet<usize> =
                insert_at_head.keys().copied().collect();
            for &anchor in insert_after.keys() {
                touched_blocks.insert(inst_loc[anchor as usize].0 as usize);
            }
            for b in touched_blocks {
                let head = insert_at_head.remove(&b);
                let old_body = std::mem::take(&mut self.blocks[b].body);
                let mut new_body = Vec::with_capacity(
                    old_body.len() + head.as_ref().map_or(0, Vec::len) + 4,
                );
                if let Some(h) = head {
                    new_body.extend(h);
                }
                for id in old_body {
                    new_body.push(id);
                    if let Some(after) = insert_after.remove(&id) {
                        new_body.extend(after);
                    }
                }
                self.blocks[b].body = new_body;
            }
        }
        true
    }

    /// Bitcasts a constant or an opposite-direction `Cast::Bitcast` operand to `ty`.
    fn bitcast_to(&mut self, v: V, ty: Ty) -> Option<V> {
        if let V::Inst(k) = v
            && let Op::Cast(Cast::Bitcast, z) = self.insts[k as usize].op
            && self.type_of(z) == ty
        {
            return Some(z);
        }
        let V::Const(ci) = v else { return None };
        let from = self.type_of(v);
        let to_float = matches!(self.types[ty.0 as usize], TypeDef::Float);
        match self.consts[ci as usize].1 {
            Const::Int(bits) if to_float && self.int_bits(from) == Some(32) => {
                Some(self.f32(bits as u32))
            }
            Const::Float(bits) if self.int_bits(ty) == Some(32) => {
                Some(self.int_const(ty, i64::from(bits as i32)))
            }
            _ => None,
        }
    }

    /// The constant `x` of the integer type `ty`, kept sign-extended as
    /// [`Module::i32`] and [`Module::bool`] keep theirs.
    fn k(&mut self, ty: Ty, bits: u32, x: u64) -> V {
        self.int_const(ty, signed(bits, x & mask(bits)))
    }

    /// If `v` is the unsigned magnitude bits of an `f32` value `f` (either
    /// `bitcast(f) & 0x7FFF_FFFF`, or `bitcast(f)` where `f` is `F_NONNEG`),
    /// returns `Some(f)`.
    fn f32_abs_of(&self, v: V, fprops: &[u8]) -> Option<V> {
        let V::Inst(vi) = v else { return None };
        match self.insts[vi as usize].op {
            Op::Cast(Cast::Bitcast, f)
                if self.types[self.type_of(f).0 as usize] == TypeDef::Float
                    && (self.f32_prop(f, fprops) & F_NONNEG) != 0 =>
            {
                Some(f)
            }
            Op::Bin(Bin::And, a, b) => {
                let bv = if self.int_k(b).is_some_and(|(_, k)| k == 0x7FFF_FFFF) {
                    a
                } else if self.int_k(a).is_some_and(|(_, k)| k == 0x7FFF_FFFF) {
                    b
                } else {
                    return None;
                };
                if let V::Inst(bi) = bv
                    && let Op::Cast(Cast::Bitcast, f) = self.insts[bi as usize].op
                    && self.types[self.type_of(f).0 as usize] == TypeDef::Float
                {
                    Some(f)
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    /// If `v` is `xor(x, true)` (1-bit logical negation), returns `Some(x)`.
    fn bool_not_of(&self, v: V) -> Option<V> {
        let V::Inst(vi) = v else { return None };
        let Op::Bin(Bin::Xor, a, b) = self.insts[vi as usize].op else {
            return None;
        };
        if self.int_k(b) == Some((1, 1)) {
            Some(a)
        } else if self.int_k(a) == Some((1, 1)) {
            Some(b)
        } else {
            None
        }
    }

    /// True if `a == true` logically implies `b == true` (`a => b`).
    fn bool_implies(&self, a: V, b: V, depth: u32) -> bool {
        if a == b {
            return true;
        }
        if depth == 0 {
            return false;
        }
        if let V::Inst(ai) = a {
            match self.insts[ai as usize].op {
                Op::Bin(Bin::And, x, y)
                    if self.bool_implies(x, b, depth - 1) || self.bool_implies(y, b, depth - 1) =>
                {
                    return true;
                }
                Op::Select(_, t, f)
                    if self.int_k(t).map(|k| k.1) == Some(0) && self.bool_implies(f, b, depth - 1) =>
                {
                    return true;
                }
                _ => {}
            }
        }
        if let V::Inst(bi) = b {
            match self.insts[bi as usize].op {
                Op::Bin(Bin::Or, x, y)
                    if self.bool_implies(a, x, depth - 1) || self.bool_implies(a, y, depth - 1) =>
                {
                    return true;
                }
                Op::Select(_, t, f)
                    if self.int_k(f).map(|k| k.1) == Some(1) && self.bool_implies(a, t, depth - 1) =>
                {
                    return true;
                }
                _ => {}
            }
        }
        false
    }

    /// True if `a` and `b` can never both be `true` (`!(a && b)`).
    fn bool_disjoint(&self, a: V, b: V, depth: u32) -> bool {
        if self.bool_not_of(a) == Some(b) || self.bool_not_of(b) == Some(a) {
            return true;
        }
        if depth == 0 {
            return false;
        }
        if let V::Inst(ai) = a {
            match self.insts[ai as usize].op {
                Op::Bin(Bin::And, x, y)
                    if self.bool_disjoint(x, b, depth - 1) || self.bool_disjoint(y, b, depth - 1) =>
                {
                    return true;
                }
                Op::Select(c, t, f)
                    if self.int_k(t).map(|k| k.1) == Some(0)
                        && (self.bool_implies(b, c, depth - 1) || self.bool_disjoint(f, b, depth - 1)) =>
                {
                    return true;
                }
                _ => {}
            }
        }
        if let V::Inst(bi) = b {
            match self.insts[bi as usize].op {
                Op::Bin(Bin::And, x, y)
                    if self.bool_disjoint(a, x, depth - 1) || self.bool_disjoint(a, y, depth - 1) =>
                {
                    return true;
                }
                Op::Select(c, t, f)
                    if self.int_k(t).map(|k| k.1) == Some(0)
                        && (self.bool_implies(a, c, depth - 1) || self.bool_disjoint(a, f, depth - 1)) =>
                {
                    return true;
                }
                _ => {}
            }
        }
        // Complementary integer comparisons on the same operands (e.g. `x == k1` vs
        // `x == k2` with `k1 != k2`, or `x < y` vs `x >= y`).
        if let (V::Inst(ai), V::Inst(bi)) = (a, b)
            && let (Op::Cmp(pa, a1, a2), Op::Cmp(pb, b1, b2)) =
                (&self.insts[ai as usize].op, &self.insts[bi as usize].op)
        {
            let (pa, a1, a2, pb, b1, b2) = (*pa, *a1, *a2, *pb, *b1, *b2);
            let eq_var_const = |p: u8, x: V, y: V| -> Option<(V, u64)> {
                if p != pred::EQ {
                    return None;
                }
                if let Some((_, k)) = self.int_k(y) {
                    Some((x, k))
                } else if let Some((_, k)) = self.int_k(x) {
                    Some((y, k))
                } else {
                    None
                }
            };
            if let (Some((va, ka)), Some((vb, kb))) = (eq_var_const(pa, a1, a2), eq_var_const(pb, b1, b2))
                && va == vb
                && ka != kb
            {
                return true;
            }
            if a1 == b1 && a2 == b2 {
                let comp = matches!(
                    (pa, pb),
                    (pred::EQ, pred::NE)
                        | (pred::NE, pred::EQ)
                        | (pred::IULT, pred::IUGE)
                        | (pred::IUGE, pred::IULT)
                        | (pred::IULE, pred::IUGT)
                        | (pred::IUGT, pred::IULE)
                        | (pred::SLT, pred::SGE)
                        | (pred::SGE, pred::SLT)
                        | (pred::SLE, pred::SGT)
                        | (pred::SGT, pred::SLE)
                        | (pred::OLT, pred::OGE)
                        | (pred::OGE, pred::OLT)
                        | (pred::OLE, pred::OGT)
                        | (pred::OGT, pred::OLE)
                        | (pred::OEQ, pred::ONE)
                        | (pred::ONE, pred::OEQ)
                );
                if comp {
                    return true;
                }
            }
        }
        false
    }

    /// The value instruction `i` is known to have without it, if any: a
    /// constant or an earlier value. May instead give `i` simpler operands
    /// (`changed` says so).
    fn simplify(
        &mut self,
        i: u32,
        fprops: &[u8],
        uses: &[u32],
        zsign: &[bool],
        changed: &mut bool,
    ) -> Option<V> {
        let ty = self.insts[i as usize].ty;
        match self.insts[i as usize].op {
            Op::Bin(op, a, b) => {
                // Floats: `x + 0.0`, `x * 1.0` and the like are not `x` for
                // every `x` (a negative zero, a signalling NaN). However, adding
                // a non-`-0.0` value (or subtracting a non-zero value) erases the
                // sign of zero, collapsing `v_mad_legacy_f32`/`v_mac_legacy_f32`
                // whenever `0 * Inf`/`0 * NaN` cannot occur.
                if self.types[ty.0 as usize] == TypeDef::Float {
                    if op == Bin::Add {
                        let mut na = a;
                        let mut nb = b;
                        if (self.f32_prop(nb, fprops) & (F_NONNEG | F_NONZERO)) != 0
                            && let Some(s) = self.strip_zero_sign(na, fprops)
                        {
                            na = s;
                        }
                        if (self.f32_prop(na, fprops) & (F_NONNEG | F_NONZERO)) != 0
                            && let Some(s) = self.strip_zero_sign(nb, fprops)
                        {
                            nb = s;
                        }
                        if na != a || nb != b {
                            self.insts[i as usize].op = Op::Bin(Bin::Add, na, nb);
                            *changed = true;
                        }
                        // Fuse `fadd(fmul(x, y), c)` back into `dx.op.tertiary.f32(FMad)`
                        // when this `fadd` originated from `v_mad_legacy_f32`/`v_mac_legacy_f32`
                        // under `FMAD_RCP` and its `legacy_mul` operand simplified to a
                        // single-use `fmul`.
                        if self.fmad_candidates.contains(&i)
                            && let Some(&fid) = self.func_ids.get("dx.op.tertiary.f32")
                        {
                            let single_use_mul = |m: &Self, orig: V, cur: V| -> Option<(V, V)> {
                                let V::Inst(mi) = cur else { return None };
                                if uses.get(mi as usize).copied().unwrap_or(0) != 1 {
                                    return None;
                                }
                                if cur != orig
                                    && let V::Inst(oi) = orig
                                    && uses.get(oi as usize).copied().unwrap_or(0) != 1
                                {
                                    return None;
                                }
                                match m.insts[mi as usize].op {
                                    Op::Bin(Bin::Mul, x, y) => Some((x, y)),
                                    _ => None,
                                }
                            };
                            if let Some((x, y)) = single_use_mul(self, a, na) {
                                let op46 = self.i32(46);
                                self.insts[i as usize].op = Op::Call(fid, vec![op46, x, y, nb]);
                                self.fmad_candidates.remove(&i);
                                *changed = true;
                            } else if let Some((x, y)) = single_use_mul(self, b, nb) {
                                let op46 = self.i32(46);
                                self.insts[i as usize].op = Op::Call(fid, vec![op46, x, y, na]);
                                self.fmad_candidates.remove(&i);
                                *changed = true;
                            }
                        }
                    } else if op == Bin::Sub {
                        let mut na = a;
                        let mut nb = b;
                        if ((self.f32_prop(nb, fprops) & F_NONZERO) != 0
                            || self.float_k(nb) == Some(0x8000_0000))
                            && let Some(s) = self.strip_zero_sign(na, fprops)
                        {
                            na = s;
                        }
                        if (self.f32_prop(na, fprops) & (F_NONNEG | F_NONZERO)) != 0
                            && let Some(s) = self.strip_zero_sign(nb, fprops)
                        {
                            nb = s;
                        }
                        if na != a || nb != b {
                            self.insts[i as usize].op = Op::Bin(Bin::Sub, na, nb);
                            *changed = true;
                        }
                    }
                    return None;
                }
                let bits = self.int_bits(ty)?;
                let (ka, kb) = (self.int_k(a).map(|k| k.1), self.int_k(b).map(|k| k.1));
                let all = mask(bits);
                if let (Some(x), Some(y)) = (ka, kb) {
                    // A shift by the width or more and a division by zero
                    // have no defined result: left as they are.
                    let amount = u32::try_from(y).ok().filter(|&y| y < bits);
                    let r = match op {
                        Bin::Add => x.wrapping_add(y),
                        Bin::Sub => x.wrapping_sub(y),
                        Bin::Mul => x.wrapping_mul(y),
                        Bin::And => x & y,
                        Bin::Or => x | y,
                        Bin::Xor => x ^ y,
                        Bin::Shl => x << amount?,
                        Bin::LShr => x >> amount?,
                        Bin::AShr => (signed(bits, x) >> amount?) as u64,
                        Bin::UDiv if y != 0 => x / y,
                        Bin::URem if y != 0 => x % y,
                        _ => return None,
                    };
                    return Some(self.k(ty, bits, r));
                }
                match (op, ka, kb) {
                    (
                        Bin::Add | Bin::Sub | Bin::Or | Bin::Xor | Bin::Shl | Bin::LShr | Bin::AShr,
                        _,
                        Some(0),
                    ) => return Some(a),
                    (Bin::Add | Bin::Or | Bin::Xor, Some(0), _) => return Some(b),
                    (Bin::Mul | Bin::UDiv, _, Some(1)) => return Some(a),
                    (Bin::Mul, Some(1), _) => return Some(b),
                    (Bin::Mul | Bin::And, _, Some(0)) => return Some(b),
                    (Bin::Mul | Bin::And, Some(0), _) => return Some(a),
                    (Bin::And, _, Some(m)) if m == all => return Some(a),
                    (Bin::And, Some(m), _) if m == all => return Some(b),
                    (Bin::Or, _, Some(m)) if m == all => return Some(b),
                    (Bin::Or, Some(m), _) if m == all => return Some(a),
                    (Bin::And | Bin::Or, _, _) if a == b => return Some(a),
                    (Bin::Sub | Bin::Xor, _, _) if a == b => return Some(self.k(ty, bits, 0)),
                    _ => {}
                }
                // Exact 32-bit known-bits folding: eliminates redundant masks
                // (e.g. `legacyF32ToF16(x) & 0xFFFF`, `(x >> 16) & 0xFFFF`) and
                // collapses aligned cbuffer component extracts (`((idx << 4) >> 2) & 3 -> 0`).
                if bits == 32 {
                    match op {
                        Bin::And => {
                            let (za, oa) = self.known_bits(a, 6);
                            let (zb, ob) = self.known_bits(b, 6);
                            if (za | zb | (oa & ob)) == !0 {
                                return Some(self.k(ty, 32, u64::from(oa & ob)));
                            }
                            if let Some(k) = kb
                                && (za | (k as u32)) == !0
                            {
                                return Some(a);
                            }
                            if let Some(k) = ka
                                && (zb | (k as u32)) == !0
                            {
                                return Some(b);
                            }
                        }
                        Bin::Or => {
                            let (za, oa) = self.known_bits(a, 6);
                            let (zb, ob) = self.known_bits(b, 6);
                            if ((za & zb) | (oa | ob)) == !0 {
                                return Some(self.k(ty, 32, u64::from(oa | ob)));
                            }
                            if let Some(k) = kb
                                && (oa & (k as u32)) == (k as u32)
                            {
                                return Some(a);
                            }
                            if let Some(k) = ka
                                && (ob & (k as u32)) == (k as u32)
                            {
                                return Some(b);
                            }
                        }
                        Bin::Shl | Bin::LShr | Bin::AShr if kb.is_some_and(|s| s < 32) => {
                            let (zr, or) = self.known_bits(V::Inst(i), 6);
                            if (zr | or) == !0 {
                                return Some(self.k(ty, 32, u64::from(or)));
                            }
                        }
                        _ => {}
                    }
                }
                // Single-use `xor(cmp(p, x, y), true)` -> `cmp(opposite(p), x, y)`
                // (bit-exact across all integer predicates `32..=41` and all IEEE float
                // predicates `0..=15` including NaN, eliminating the trailing `xor i1`).
                if bits == 1 && op == Bin::Xor {
                    let inner_v = match (ka, kb) {
                        (None, Some(1)) => Some(a),
                        (Some(1), None) => Some(b),
                        _ => None,
                    };
                    if let Some(V::Inst(ci)) = inner_v
                        && uses.get(ci as usize).copied().unwrap_or(0) == 1
                        && let Op::Cmp(p, x, y) = self.insts[ci as usize].op
                        && (p <= pred::TRUE || (pred::EQ..=pred::SLE).contains(&p))
                    {
                        self.insts[i as usize].op = Op::Cmp(opposite(p), x, y);
                        *changed = true;
                        return self.simplify(i, fprops, uses, zsign, changed);
                    }
                }
                // `and(a, b)` / `or(a, b)` on `i1`: implication & disjointness folding
                // (`a & b -> a` when `a => b`, `a & b -> false` when disjoint, `a | b -> b` when `a => b`).
                if bits == 1 {
                    match op {
                        Bin::And => {
                            if self.bool_implies(a, b, 3) {
                                return Some(a);
                            }
                            if self.bool_implies(b, a, 3) {
                                return Some(b);
                            }
                            if self.bool_disjoint(a, b, 3) {
                                return Some(self.bool(false));
                            }
                        }
                        Bin::Or => {
                            if self.bool_implies(a, b, 3) {
                                return Some(b);
                            }
                            if self.bool_implies(b, a, 3) {
                                return Some(a);
                            }
                        }
                        _ => {}
                    }
                }
                // Associative constant re-folding: `(x op k1) op k2 -> x op (k1 op k2)`
                // (folds `xor(xor(c, true), true) -> c`, stacked masks, stacked offsets).
                if matches!(op, Bin::Add | Bin::And | Bin::Or | Bin::Xor) {
                    let (inner_v, k2) = match (ka, kb) {
                        (None, Some(k)) => (a, k),
                        (Some(k), None) => (b, k),
                        _ => return None,
                    };
                    if let V::Inst(ii) = inner_v
                        && let Op::Bin(op1, x, y) = self.insts[ii as usize].op
                        && op1 == op
                    {
                        let (base, k1) = match (self.int_k(x), self.int_k(y)) {
                            (None, Some((_, k))) => (x, k),
                            (Some((_, k)), None) => (y, k),
                            _ => return None,
                        };
                        let combined = match op {
                            Bin::Add => k1.wrapping_add(k2),
                            Bin::And => k1 & k2,
                            Bin::Or => k1 | k2,
                            Bin::Xor => k1 ^ k2,
                            _ => unreachable!(),
                        };
                        let kc = self.k(ty, bits, combined);
                        self.insts[i as usize].op = Op::Bin(op, base, kc);
                        *changed = true;
                        return self.simplify(i, fprops, uses, zsign, changed);
                    }
                }
                None
            }
            Op::Cmp(p, mut a, mut b) if p <= pred::TRUE => {
                // Float comparisons treat `+0.0` and `-0.0` identically across all predicates.
                let na = self.strip_zero_sign(a, fprops).unwrap_or(a);
                let nb = self.strip_zero_sign(b, fprops).unwrap_or(b);
                if na != a || nb != b {
                    a = na;
                    b = nb;
                    self.insts[i as usize].op = Op::Cmp(p, a, b);
                    *changed = true;
                }
                let (pa, pb) = (self.f32_prop(a, fprops), self.f32_prop(b, fprops));
                // Non-zero float compared against ±0.0 (`legacy_mul` checks).
                let is_z = |v: V| self.float_k(v).is_some_and(|bits| bits & 0x7FFF_FFFF == 0);
                if p == pred::OEQ
                    && ((is_z(b) && (pa & F_NONZERO) != 0) || (is_z(a) && (pb & F_NONZERO) != 0))
                {
                    return Some(self.bool(false));
                }
                if p == pred::UNE
                    && ((is_z(b) && (pa & F_NONZERO) != 0) || (is_z(a) && (pb & F_NONZERO) != 0))
                {
                    return Some(self.bool(true));
                }
                // Finite values are never NaN: `ord` is true, `uno` is false, and `x op x` folds.
                if (pa & pb & F_FINITE) != 0 {
                    if p == pred::UNO {
                        return Some(self.bool(false));
                    }
                    if p == pred::ORD {
                        return Some(self.bool(true));
                    }
                    if a == b {
                        return Some(self.bool(p & 1 != 0));
                    }
                } else if a == b {
                    if matches!(p, pred::UEQ | pred::UGE | pred::ULE) {
                        return Some(self.bool(true));
                    }
                    if matches!(p, pred::OGT | pred::OLT | pred::ONE) {
                        return Some(self.bool(false));
                    }
                }
                // Two float constants compare one way (`v_mul_legacy` asks
                // whether its constant factor is zero).
                let (V::Const(x), V::Const(y)) = (a, b) else {
                    return None;
                };
                let (Const::Float(x), Const::Float(y)) =
                    (&self.consts[x as usize].1, &self.consts[y as usize].1)
                else {
                    return None;
                };
                let (x, y) = (f32::from_bits(*x), f32::from_bits(*y));
                let unordered = x.is_nan() || y.is_nan();
                // Bits 0-2 of a predicate: equal, greater, less; bit 3:
                // or unordered.
                let holds = if unordered {
                    p & 8 != 0
                } else {
                    (p & 1 != 0 && x == y) || (p & 2 != 0 && x > y) || (p & 4 != 0 && x < y)
                };
                Some(self.bool(holds))
            }
            Op::Cmp(mut p, mut a, mut b) => {
                if !(pred::EQ..=pred::SLE).contains(&p) {
                    return None;
                }
                // Canonicalize integer `cmp(const, var)` -> `cmp(swap_pred(p), var, const)`
                // so constant-on-right rules and CSE match uniformly.
                if self.int_k(a).is_some() && self.int_k(b).is_none() {
                    p = swap_pred(p);
                    std::mem::swap(&mut a, &mut b);
                    self.insts[i as usize].op = Op::Cmp(p, a, b);
                    *changed = true;
                }
                let holds = |x: u64, y: u64, bits: u32| {
                    let (sx, sy) = (signed(bits, x), signed(bits, y));
                    match p {
                        pred::EQ => x == y,
                        pred::NE => x != y,
                        pred::IUGT => x > y,
                        pred::IUGE => x >= y,
                        pred::IULT => x < y,
                        pred::IULE => x <= y,
                        pred::SGT => sx > sy,
                        pred::SGE => sx >= sy,
                        pred::SLT => sx < sy,
                        _ => sx <= sy,
                    }
                };
                if let (Some((bits, x)), Some((_, y))) = (self.int_k(a), self.int_k(b)) {
                    return Some(self.bool(holds(x, y, bits)));
                }
                if a == b {
                    return Some(self.bool(holds(0, 0, 32)));
                }
                // Finite `f32` bit-magnitude comparisons (`nan_guard`, `is_nan_f32`):
                // `abs = bitcast(f) & 0x7FFF_FFFF` is strictly `<= max_mag < 0x7F80_0000`.
                let max_mag_of = |v: V| -> Option<u64> {
                    let f = self.f32_abs_of(v, fprops)?;
                    let fp = self.f32_prop(f, fprops);
                    if fp & F_UNIT != 0 {
                        Some(0x3F80_0000)
                    } else if fp & F_SMALL != 0 {
                        Some(0x4780_0000)
                    } else if fp & F_MEDIUM != 0 {
                        Some(0x4E00_0000)
                    } else if fp & F_BOUNDED != 0 {
                        Some(0x5D00_0000)
                    } else if fp & F_FINITE != 0 {
                        Some(0x7F7F_FFFF)
                    } else {
                        None
                    }
                };
                if let (Some(max_mag), Some((32, k))) = (max_mag_of(a), self.int_k(b))
                    && k > max_mag
                {
                    match p {
                        pred::IUGT | pred::IUGE | pred::EQ => return Some(self.bool(false)),
                        pred::IULT | pred::IULE | pred::NE => return Some(self.bool(true)),
                        _ => {}
                    }
                }
                if let (Some((32, k)), Some(max_mag)) = (self.int_k(a), max_mag_of(b))
                    && k > max_mag
                {
                    match p {
                        pred::IULT | pred::IULE | pred::EQ => return Some(self.bool(false)),
                        pred::IUGT | pred::IUGE | pred::NE => return Some(self.bool(true)),
                        _ => {}
                    }
                }
                // Exact 32-bit known-bits integer comparison folding:
                // catches bit contradictions (`(idx << 3) >> 2 & 3 == 1` -> `false`)
                // and disjoint unsigned ranges (`(x & 0xFF) < 256` -> `true`).
                if self.int_bits(self.type_of(a)) == Some(32) {
                    let (za, oa) = self.known_bits(a, 12);
                    let (zb, ob) = self.known_bits(b, 12);
                    if ((oa & zb) | (za & ob)) != 0 {
                        match p {
                            pred::EQ => return Some(self.bool(false)),
                            pred::NE => return Some(self.bool(true)),
                            _ => {}
                        }
                    }
                    let a_max = (!za).min(self.max_u32_bound(a, 12));
                    let b_max = (!zb).min(self.max_u32_bound(b, 12));
                    let (a_min, b_min) = (oa, ob);
                    if a_max < b_min {
                        match p {
                            pred::IULT | pred::IULE | pred::NE => return Some(self.bool(true)),
                            pred::IUGT | pred::IUGE | pred::EQ => return Some(self.bool(false)),
                            _ => {}
                        }
                    } else if a_max <= b_min {
                        match p {
                            pred::IULE => return Some(self.bool(true)),
                            pred::IUGT => return Some(self.bool(false)),
                            _ => {}
                        }
                    }
                    if a_min > b_max {
                        match p {
                            pred::IUGT | pred::IUGE | pred::NE => return Some(self.bool(true)),
                            pred::IULT | pred::IULE | pred::EQ => return Some(self.bool(false)),
                            _ => {}
                        }
                    } else if a_min >= b_max {
                        match p {
                            pred::IUGE => return Some(self.bool(true)),
                            pred::IULT => return Some(self.bool(false)),
                            _ => {}
                        }
                    }
                }
                // `(x | k) & m == 0` / `(x | k) == 0` is always false when `(k & m) != 0`
                // (e.g. `max_min` when one operand becomes a non-zero constant after folding).
                if matches!(p, pred::EQ | pred::NE)
                    && self.int_k(b).is_some_and(|k| k.1 == 0)
                    && self.int_nonzero(a, !0)
                {
                    return Some(self.bool(p == pred::NE));
                }
                // `cmp(select(c, k1, k2), k3)` / `cmp(k3, select(c, k1, k2))` collapses
                // `v_cndmask_b32(0, 1, c) != 0` / `s_cselect_b32(-1, 0, c) == 0` directly to `c` / `!c`.
                if let (V::Inst(si), Some((bits, kb))) = (a, self.int_k(b))
                    && let Op::Select(sc, st, sf) = self.insts[si as usize].op
                    && let (Some((_, kt)), Some((_, kf))) = (self.int_k(st), self.int_k(sf))
                {
                    match (holds(kt, kb, bits), holds(kf, kb, bits)) {
                        (true, true) => return Some(self.bool(true)),
                        (false, false) => return Some(self.bool(false)),
                        (true, false) => return Some(sc),
                        (false, true) => {
                            let yes = self.bool(true);
                            self.insts[i as usize].op = Op::Bin(Bin::Xor, sc, yes);
                            *changed = true;
                            return self.simplify(i, fprops, uses, zsign, changed);
                        }
                    }
                }
                if let (Some((bits, ka)), V::Inst(si)) = (self.int_k(a), b)
                    && let Op::Select(sc, st, sf) = self.insts[si as usize].op
                    && let (Some((_, kt)), Some((_, kf))) = (self.int_k(st), self.int_k(sf))
                {
                    match (holds(ka, kt, bits), holds(ka, kf, bits)) {
                        (true, true) => return Some(self.bool(true)),
                        (false, false) => return Some(self.bool(false)),
                        (true, false) => return Some(sc),
                        (false, true) => {
                            let yes = self.bool(true);
                            self.insts[i as usize].op = Op::Bin(Bin::Xor, sc, yes);
                            *changed = true;
                            return self.simplify(i, fprops, uses, zsign, changed);
                        }
                    }
                }
                // A bit widened and tested against 0 or 1 is the bit (or its negation).
                if matches!(p, pred::EQ | pred::NE)
                    && let Some((_, kb)) = self.int_k(b)
                    && let V::Inst(z) = a
                    && let Op::Cast(Cast::ZExt, x) = self.insts[z as usize].op
                    && self.type_of(x) == ty
                {
                    if kb > 1 {
                        return Some(self.bool(p == pred::NE));
                    }
                    let want_true = (p == pred::NE) ^ (kb == 1);
                    if want_true {
                        return Some(x);
                    }
                    let yes = self.bool(true);
                    self.insts[i as usize].op = Op::Bin(Bin::Xor, x, yes);
                    *changed = true;
                    return self.simplify(i, fprops, uses, zsign, changed);
                }
                None
            }
            Op::Select(mut c, mut t, mut f) => {
                if let Some((_, c)) = self.int_k(c) {
                    return Some(if c != 0 { t } else { f });
                }
                let mut inner = false;
                // `select(!c, t, f)` -> `select(c, f, t)`: eliminates boolean negations
                // and exposes nested same-condition select collapsing below.
                while let Some(c2) = self.bool_not_of(c) {
                    c = c2;
                    std::mem::swap(&mut t, &mut f);
                    inner = true;
                }
                // Under the same, implied, or disjoint condition an inner select
                // collapses directly (`c => c2` forces `t2`, `!(c && c2)` forces `f2`;
                // in the false arm `c2 => c` implies `!c => !c2` so it forces `f2`).
                while let V::Inst(x) = t
                    && let Op::Select(c2, t2, f2) = self.insts[x as usize].op
                {
                    if self.bool_implies(c, c2, 4) {
                        (t, inner) = (t2, true);
                    } else if self.bool_disjoint(c, c2, 4) {
                        (t, inner) = (f2, true);
                    } else {
                        break;
                    }
                }
                while let V::Inst(x) = f
                    && let Op::Select(c2, t2, f2) = self.insts[x as usize].op
                {
                    if self.bool_implies(c2, c, 4) {
                        (f, inner) = (f2, true);
                    } else if self.bool_not_of(c) == Some(c2) || self.bool_not_of(c2) == Some(c) {
                        (f, inner) = (t2, true);
                    } else {
                        break;
                    }
                }
                if t == f {
                    return Some(t);
                }
                // `max_min(a, b)` when `(-0.0, +0.0)` cannot occur (both non-negative,
                // either non-zero, or `a == b`), OR when no live consumer can observe
                // the sign of zero: identically `FMax/FMin(a, b)`.
                let zero_sign_dead = !zsign.get(i as usize).copied().unwrap_or(true);
                if let Some((fminmax, a, b, _)) = self.max_min_parts(V::Inst(i)) {
                    let (pa, pb) = (self.f32_prop(a, fprops), self.f32_prop(b, fprops));
                    if zero_sign_dead
                        || a == b
                        || (pa & pb & F_NONNEG) != 0
                        || ((pa | pb) & F_NONZERO) != 0
                    {
                        return Some(fminmax);
                    }
                }
                // `legacy_mul(a, b)` when bit-exact identical to IEEE `a * b`, OR
                // when `0 * Inf`/`0 * NaN` cannot occur and zero sign is unobservable.
                if let Some((mul_v, a, b)) = self.legacy_mul_parts(V::Inst(i), fprops) {
                    if self.legacy_mul_exact(a, b, fprops)
                        || (zero_sign_dead && self.legacy_mul_sign_only(a, b, fprops))
                    {
                        return Some(mul_v);
                    }
                    // 1-finite exact simplification: if `a` is `F_FINITE`, `b == 0`
                    // can never produce `0 * Inf`/`0 * NaN`, only `-0.0` vs `+0.0`.
                    // When zero sign is dead or both operands are `F_STRICT_NONNEG`,
                    // drop the redundant `b == 0` arm from `or(a == 0, b == 0)` or
                    // `FMin(FAbs(a), FAbs(b)) == 0` (or fold a single-arm `a == 0`
                    // when `b` is `F_FINITE`).
                    let (pa, pb) = (self.f32_prop(a, fprops), self.f32_prop(b, fprops));
                    let nonneg_ok = zero_sign_dead || (pa & pb & F_STRICT_NONNEG) != 0;
                    if nonneg_ok {
                        if let V::Inst(ci) = c
                            && uses.get(ci as usize).copied().unwrap_or(0) == 1
                            && self.is_fmin_fabs_oeq_zero(c, a, b, fprops)
                        {
                            let keep = if (pa & F_FINITE) != 0 {
                                Some(a)
                            } else if (pb & F_FINITE) != 0 {
                                Some(b)
                            } else {
                                None
                            };
                            if let Some(target) = keep {
                                let zero = self.f32(0);
                                self.insts[ci as usize].op = Op::Cmp(pred::OEQ, target, zero);
                                *changed = true;
                            }
                        } else if let V::Inst(oi) = c
                            && let Op::Bin(Bin::Or, x, y) = self.insts[oi as usize].op
                        {
                            if self.is_oeq_zero(x, a) && self.is_oeq_zero(y, b) {
                                if (pa & F_FINITE) != 0 {
                                    c = x;
                                    inner = true;
                                } else if (pb & F_FINITE) != 0 {
                                    c = y;
                                    inner = true;
                                }
                            } else if self.is_oeq_zero(x, b) && self.is_oeq_zero(y, a) {
                                if (pa & F_FINITE) != 0 {
                                    c = y;
                                    inner = true;
                                } else if (pb & F_FINITE) != 0 {
                                    c = x;
                                    inner = true;
                                }
                            }
                        }
                        if (self.is_oeq_zero(c, a) && (pb & F_FINITE) != 0)
                            || (self.is_oeq_zero(c, b) && (pa & F_FINITE) != 0)
                        {
                            return Some(mul_v);
                        }
                    }
                }
                if self.int_bits(ty) == Some(1) {
                    let (kt, kf) = (self.int_k(t).map(|k| k.1), self.int_k(f).map(|k| k.1));
                    if kt == Some(1) && kf == Some(0) {
                        return Some(c);
                    }
                    if kt == Some(0) && kf == Some(1) {
                        let yes = self.bool(true);
                        self.insts[i as usize].op = Op::Bin(Bin::Xor, c, yes);
                        *changed = true;
                        return self.simplify(i, fprops, uses, zsign, changed);
                    }
                    if kt == Some(1) || t == c {
                        self.insts[i as usize].op = Op::Bin(Bin::Or, c, f);
                        *changed = true;
                        return self.simplify(i, fprops, uses, zsign, changed);
                    }
                    if kf == Some(0) || f == c {
                        self.insts[i as usize].op = Op::Bin(Bin::And, c, t);
                        *changed = true;
                        return self.simplify(i, fprops, uses, zsign, changed);
                    }
                    if kt == Some(0) {
                        if f == c || self.bool_implies(f, c, 3) {
                            return Some(self.bool(false));
                        }
                        if self.bool_disjoint(c, f, 3) {
                            return Some(f);
                        }
                    }
                    if kf == Some(1) && (t == c || self.bool_implies(c, t, 3)) {
                        return Some(self.bool(true));
                    }
                }
                if inner {
                    self.insts[i as usize].op = Op::Select(c, t, f);
                    *changed = true;
                }
                None
            }
            Op::Cast(op, x) => {
                let from = self.type_of(x);
                let through = match x {
                    V::Inst(y) => match self.insts[y as usize].op {
                        Op::Cast(op2, z) => Some((op2, z)),
                        _ => None,
                    },
                    _ => None,
                };
                match op {
                    Cast::Bitcast => {
                        if from == ty {
                            return Some(x);
                        }
                        // There and back: the bits are the same.
                        if let Some((Cast::Bitcast, z)) = through
                            && self.type_of(z) == ty
                        {
                            return Some(z);
                        }
                        // `bitcast(select(c, bitcast(a), bitcast(b)))` -> `select(c, a, b)`:
                        // bit-exact because LLVM/DXIL `select` copies bits without NaN canonicalization.
                        // Only rewrite single-use selects so we never duplicate a select.
                        if let V::Inst(si) = x
                            && uses.get(si as usize).copied().unwrap_or(0) == 1
                            && let Op::Select(sc, st, sf) = self.insts[si as usize].op
                            && let Some(nt) = self.bitcast_to(st, ty)
                            && let Some(nf) = self.bitcast_to(sf, ty)
                        {
                            if !self.tags.contains_key(&i)
                                && let Some(&tag) = self.tags.get(&si)
                            {
                                self.tags.insert(i, tag);
                            }
                            self.insts[i as usize].op = Op::Select(sc, nt, nf);
                            *changed = true;
                            return self.simplify(i, fprops, uses, zsign, changed);
                        }
                        // `bitcast(bitcast(f) & 0x7FFF_FFFF -> f32)` -> `f` (when strict non-neg)
                        // or `dx.op.unary.f32(FAbs, f)` when `f` is `F_FINITE` (bit-exact, no NaN
                        // payload to preserve, lets NVIDIA fold `|f|` as a free source modifier).
                        // Similarly `bitcast(bitcast(f) ^ 0x8000_0000 -> f32)` -> `fsub(-0.0, f)`
                        // when `f` is `F_FINITE` (bit-exact including `±0.0`).
                        if matches!(self.types[ty.0 as usize], TypeDef::Float)
                            && let V::Inst(bi) = x
                            && let Op::Bin(bop, a, b) = self.insts[bi as usize].op
                        {
                            if bop == Bin::And {
                                let src_i = if self.int_k(b).is_some_and(|(_, k)| k == 0x7FFF_FFFF) {
                                    Some(a)
                                } else if self.int_k(a).is_some_and(|(_, k)| k == 0x7FFF_FFFF) {
                                    Some(b)
                                } else {
                                    None
                                };
                                if let Some(V::Inst(si)) = src_i
                                    && let Op::Cast(Cast::Bitcast, fsrc) = self.insts[si as usize].op
                                    && self.types[self.type_of(fsrc).0 as usize] == TypeDef::Float
                                {
                                    let fp = self.f32_prop(fsrc, fprops);
                                    if fp & F_FINITE != 0 {
                                        if fp & F_STRICT_NONNEG != 0 {
                                            return Some(fsrc);
                                        }
                                        if let Some(uid) = self
                                            .funcs
                                            .iter()
                                            .position(|f| f.name == "dx.op.unary.f32")
                                        {
                                            let op_fabs = self.i32(6);
                                            self.insts[i as usize].op =
                                                Op::Call(uid as u32, vec![op_fabs, fsrc]);
                                            *changed = true;
                                            return self.simplify(i, fprops, uses, zsign, changed);
                                        }
                                    }
                                }
                            } else if bop == Bin::Xor {
                                let src_i = if self.int_k(b).is_some_and(|(_, k)| k == 0x8000_0000) {
                                    Some(a)
                                } else if self.int_k(a).is_some_and(|(_, k)| k == 0x8000_0000) {
                                    Some(b)
                                } else {
                                    None
                                };
                                if let Some(V::Inst(si)) = src_i
                                    && let Op::Cast(Cast::Bitcast, fsrc) = self.insts[si as usize].op
                                    && self.types[self.type_of(fsrc).0 as usize] == TypeDef::Float
                                    && self.f32_prop(fsrc, fprops) & F_FINITE != 0
                                {
                                    let neg0 = self.f32(0x8000_0000);
                                    self.insts[i as usize].op = Op::Bin(Bin::Sub, neg0, fsrc);
                                    *changed = true;
                                    return self.simplify(i, fprops, uses, zsign, changed);
                                }
                            }
                        }
                        let V::Const(c) = x else { return None };
                        let to_float = matches!(self.types[ty.0 as usize], TypeDef::Float);
                        match self.consts[c as usize].1 {
                            Const::Int(bits) if to_float && self.int_bits(from) == Some(32) => {
                                Some(self.f32(bits as u32))
                            }
                            Const::Float(bits) if self.int_bits(ty) == Some(32) => {
                                Some(self.int_const(ty, i64::from(bits as i32)))
                            }
                            _ => None,
                        }
                    }
                    Cast::ZExt | Cast::SExt | Cast::Trunc => {
                        let to = self.int_bits(ty)?;
                        if let Some((bits, k)) = self.int_k(x) {
                            let k = if op == Cast::SExt {
                                signed(bits, k) as u64
                            } else {
                                k
                            };
                            return Some(self.k(ty, to, k));
                        }
                        // Widened and narrowed again.
                        if op == Cast::Trunc
                            && let Some((Cast::ZExt | Cast::SExt, z)) = through
                            && self.type_of(z) == ty
                        {
                            return Some(z);
                        }
                        None
                    }
                    Cast::FpToUi | Cast::FpToSi => {
                        // Both `+0.0` and `-0.0` convert to integer `0`.
                        if let Some(nx) = self.strip_zero_sign(x, fprops) {
                            self.insts[i as usize].op = Op::Cast(op, nx);
                            *changed = true;
                        }
                        None
                    }
                    _ => None,
                }
            }
            Op::Call(fn_id, ref args) => {
                let name = self.funcs[fn_id as usize].name.as_str();
                if name == "dx.op.unary.f32" && args.len() == 2 {
                    let op_code = self.int_k(args[0]).map(|(_, k)| k);
                    let x = args[1];
                    let px = self.f32_prop(x, fprops);
                    let zero_sign_dead = !zsign.get(i as usize).copied().unwrap_or(true);
                    match op_code {
                        Some(6) => {
                            // `FAbs` does not propagate `zsign` to `x`, so when `zsign[i]`
                            // holds, require `F_STRICT_NONNEG` (invariant under simultaneous
                            // zero-sign stripping of `x`).
                            if (px & F_STRICT_NONNEG) != 0
                                || (zero_sign_dead && (px & F_NONNEG) != 0)
                            {
                                return Some(x);
                            }
                            if let Some(nx) = self.strip_zero_sign(x, fprops) {
                                if let Op::Call(_, args) = &mut self.insts[i as usize].op {
                                    args[1] = nx;
                                }
                                *changed = true;
                            }
                        }
                        Some(7) => {
                            // Same as `FAbs`: `Saturate` clears `-0.0 -> +0.0` and does not
                            // propagate `zsign` to `x`, so when `zsign[i]` holds, require
                            // `F_STRICT_NONNEG | F_UNIT`.
                            if (px & (F_STRICT_NONNEG | F_UNIT)) == (F_STRICT_NONNEG | F_UNIT)
                                || (zero_sign_dead
                                    && (px & (F_NONNEG | F_UNIT)) == (F_NONNEG | F_UNIT))
                            {
                                return Some(x);
                            }
                            if let Some(nx) = self.strip_zero_sign(x, fprops) {
                                if let Op::Call(_, args) = &mut self.insts[i as usize].op {
                                    args[1] = nx;
                                }
                                *changed = true;
                            }
                        }
                        // `Cos(13)`, `Exp(21)`, `Frac(22)`, `Log(23)` all produce
                        // identical results for `+0.0` and `-0.0`.
                        Some(13 | 21 | 22 | 23) => {
                            if let Some(nx) = self.strip_zero_sign(x, fprops) {
                                if let Op::Call(_, args) = &mut self.insts[i as usize].op {
                                    args[1] = nx;
                                }
                                *changed = true;
                            }
                        }
                        _ => {}
                    }
                } else if name == "dx.op.binary.f32" && args.len() == 3 {
                    let op_code = self.int_k(args[0]).map(|(_, k)| k);
                    let (a, b) = (args[1], args[2]);
                    let (pa, pb) = (self.f32_prop(a, fprops), self.f32_prop(b, fprops));
                    let (mut na, mut nb) = (a, b);
                    match op_code {
                        Some(35) => {
                            // `FMax(a, b)` exact identities:
                            if a == b && (pa & F_FINITE) != 0 {
                                return Some(a);
                            }
                            if self.float_k(b) == Some(0)
                                && (pa & (F_NONNEG | F_FINITE)) == (F_NONNEG | F_FINITE)
                            {
                                return Some(a);
                            }
                            if self.float_k(a) == Some(0)
                                && (pb & (F_NONNEG | F_FINITE)) == (F_NONNEG | F_FINITE)
                            {
                                return Some(b);
                            }
                            // `FMax(a, b)`: a strictly positive finite other operand
                            // always beats both `+0.0` and `-0.0`.
                            let pos_fin_nz = F_NONNEG | F_FINITE | F_NONZERO;
                            if (pb & pos_fin_nz) == pos_fin_nz
                                && let Some(s) = self.strip_zero_sign(a, fprops)
                            {
                                na = s;
                            }
                            if (pa & pos_fin_nz) == pos_fin_nz
                                && let Some(s) = self.strip_zero_sign(b, fprops)
                            {
                                nb = s;
                            }
                        }
                        Some(36) => {
                            // `FMin(a, b)` exact identities:
                            if a == b && (pa & F_FINITE) != 0 {
                                return Some(a);
                            }
                            let one_bits = 1.0f32.to_bits();
                            if self.float_k(b) == Some(one_bits) && (pa & F_UNIT) != 0 {
                                return Some(a);
                            }
                            if self.float_k(a) == Some(one_bits) && (pb & F_UNIT) != 0 {
                                return Some(b);
                            }
                            // `FMin(a, b)`: a strictly negative finite constant other
                            // operand always beats both `+0.0` and `-0.0`.
                            let is_neg_fin = |v: V| {
                                self.float_k(v).is_some_and(|bits| {
                                    let f = f32::from_bits(bits);
                                    f.is_finite() && f < 0.0
                                })
                            };
                            if is_neg_fin(b)
                                && let Some(s) = self.strip_zero_sign(a, fprops)
                            {
                                na = s;
                            }
                            if is_neg_fin(a)
                                && let Some(s) = self.strip_zero_sign(b, fprops)
                            {
                                nb = s;
                            }
                        }
                        _ => {}
                    }
                    if na != a || nb != b {
                        if let Op::Call(_, args) = &mut self.insts[i as usize].op {
                            args[1] = na;
                            args[2] = nb;
                        }
                        *changed = true;
                    }
                } else if name == "dx.op.binary.i32" && args.len() == 3 {
                    let op_code = self.int_k(args[0]).map(|(_, k)| k);
                    let (a, b) = (args[1], args[2]);
                    if matches!(op_code, Some(37..=40)) {
                        if a == b {
                            return Some(a);
                        }
                        if let (Some((32, ka)), Some((32, kb))) = (self.int_k(a), self.int_k(b)) {
                            let (ua, ub) = (ka as u32, kb as u32);
                            let (sa, sb) = (ua as i32, ub as i32);
                            let r = match op_code {
                                Some(37) => sa.max(sb) as u32,
                                Some(38) => sa.min(sb) as u32,
                                Some(39) => ua.max(ub),
                                _ => ua.min(ub),
                            };
                            return Some(self.k(ty, 32, u64::from(r)));
                        }
                        match op_code {
                            Some(40) => {
                                // `UMin(a, b)`: eliminates redundant view-heap clamps
                                // whenever `max_u32_bound(a) <= min_u32(b)`!
                                let ma = self.max_u32_bound(a, 6);
                                let mb = self.max_u32_bound(b, 6);
                                let (_, oa) = self.known_bits(a, 6);
                                let (_, ob) = self.known_bits(b, 6);
                                if ma <= ob {
                                    return Some(a);
                                }
                                if mb <= oa {
                                    return Some(b);
                                }
                            }
                            Some(39) => {
                                // `UMax(a, b)`
                                let ma = self.max_u32_bound(a, 6);
                                let mb = self.max_u32_bound(b, 6);
                                let (_, oa) = self.known_bits(a, 6);
                                let (_, ob) = self.known_bits(b, 6);
                                if ma <= ob {
                                    return Some(b);
                                }
                                if mb <= oa {
                                    return Some(a);
                                }
                            }
                            Some(37) => {
                                // `IMax(a, b)`
                                let is_s = |v: V, want: i32| {
                                    self.int_k(v)
                                        .is_some_and(|(bits, k)| bits == 32 && (k as u32 as i32) == want)
                                };
                                if is_s(b, i32::MIN) || is_s(a, i32::MAX) {
                                    return Some(a);
                                }
                                if is_s(a, i32::MIN) || is_s(b, i32::MAX) {
                                    return Some(b);
                                }
                            }
                            Some(38) => {
                                // `IMin(a, b)`
                                let is_s = |v: V, want: i32| {
                                    self.int_k(v)
                                        .is_some_and(|(bits, k)| bits == 32 && (k as u32 as i32) == want)
                                };
                                if is_s(b, i32::MAX) || is_s(a, i32::MIN) {
                                    return Some(a);
                                }
                                if is_s(a, i32::MAX) || is_s(b, i32::MIN) {
                                    return Some(b);
                                }
                            }
                            _ => {}
                        }
                    }
                } else if name == "dx.op.legacyF16ToF32" && args.len() == 2 {
                    if let Some((32, k)) = self.int_k(args[1])
                        && let Some(bits) = f16_to_f32_bits_non_nan(k as u32)
                    {
                        return Some(self.f32(bits));
                    }
                } else if name == "dx.op.tertiary.f32"
                    && args.len() == 4
                    && self.int_k(args[0]).is_some_and(|(_, k)| k == 46)
                {
                    // `FMad(a, b, c) = a * b + c`:
                    // - If `c` cannot be `-0.0` (`F_NONNEG | F_NONZERO`), `a` and `b`
                    //   can differ by zero sign without affecting `a * b + c`.
                    // - If `a * b` cannot be `-0.0` (`a == b` or both `F_NONNEG`),
                    //   `c` can differ by zero sign without affecting `a * b + c`.
                    let (a, b, c) = (args[1], args[2], args[3]);
                    let (mut na, mut nb, mut nc) = (a, b, c);
                    let pc = self.f32_prop(c, fprops);
                    if (pc & (F_NONNEG | F_NONZERO)) != 0 {
                        if let Some(s) = self.strip_zero_sign(a, fprops) {
                            na = s;
                        }
                        if let Some(s) = self.strip_zero_sign(b, fprops) {
                            nb = s;
                        }
                    }
                    let (pa, pb) = (self.f32_prop(na, fprops), self.f32_prop(nb, fprops));
                    if (na == nb || (pa & pb & F_NONNEG) != 0)
                        && let Some(s) = self.strip_zero_sign(c, fprops)
                    {
                        nc = s;
                    }
                    if na != a || nb != b || nc != c {
                        if let Op::Call(_, args) = &mut self.insts[i as usize].op {
                            args[1] = na;
                            args[2] = nb;
                            args[3] = nc;
                        }
                        *changed = true;
                    }
                }
                None
            }
            _ => None,
        }
    }

    /// If `handle` is an immutable translator-managed root SRV in
    /// `ROOT_CBV_SPACE` (`SLOT_STRIDES`, `SLOT_TABLE_STRIDES`, `SLOT_MEMORY`,
    /// or `SLOT_VIEW_ADDRESSES`), returns its root register slot.
    fn immutable_root_srv_slot(&self, mut handle: V) -> Option<u8> {
        use super::super::shader::{
            ROOT_CBV_SPACE, SLOT_MEMORY, SLOT_STRIDES, SLOT_TABLE_STRIDES, SLOT_VIEW_ADDRESSES,
        };
        if let V::Inst(hi) = handle
            && let Op::Call(f, args) = &self.insts[hi as usize].op
            && self.funcs[*f as usize].name == "dx.op.annotateHandle"
            && args.len() >= 2
        {
            handle = args[1];
        }
        let V::Inst(ci) = handle else { return None };
        let Op::Call(f, args) = &self.insts[ci as usize].op else {
            return None;
        };
        if self.funcs[*f as usize].name != "dx.op.createHandleFromBinding" || args.len() < 2 {
            return None;
        }
        let V::Const(bind_id) = args[1] else {
            return None;
        };
        let Const::Aggregate(fields) = &self.consts[bind_id as usize].1 else {
            return None;
        };
        if fields.len() != 4 {
            return None;
        }
        let (_, lower) = self.int_k(V::Const(fields[0]))?;
        let (_, upper) = self.int_k(V::Const(fields[1]))?;
        let (_, space) = self.int_k(V::Const(fields[2]))?;
        let (_, class) = self.int_k(V::Const(fields[3]))?;
        if lower != upper || space != u64::from(ROOT_CBV_SPACE) || class != 0 {
            return None;
        }
        let slot = u8::try_from(lower).ok()?;
        matches!(
            slot,
            SLOT_STRIDES | SLOT_TABLE_STRIDES | SLOT_MEMORY | SLOT_VIEW_ADDRESSES
        )
        .then_some(slot)
    }

    /// True when instruction `i` is a `dx.op.rawBufferLoad.*` from an immutable
    /// translator-managed root SRV (`SLOT_STRIDES`, `SLOT_TABLE_STRIDES`,
    /// `SLOT_MEMORY`, or `SLOT_VIEW_ADDRESSES`).
    fn is_immutable_root_srv_load(&self, i: u32) -> bool {
        let Op::Call(f, args) = &self.insts[i as usize].op else {
            return false;
        };
        self.funcs[*f as usize].name.starts_with("dx.op.rawBufferLoad.")
            && args.len() >= 2
            && self.immutable_root_srv_slot(args[1]).is_some()
    }

    /// True when instruction `i` is a provably in-bounds `dx.op.rawBufferLoad.*`
    /// from an immutable translator-managed root SRV, safe to hoist out of loops.
    fn is_hoistable_root_srv_load(&self, i: u32) -> bool {
        use super::super::shader::{
            MEMORY_PAGES, SLOT_MEMORY, SLOT_STRIDES, SLOT_STRIDES_COUNT, SLOT_TABLE_STRIDES,
            SLOT_VIEW_ADDRESSES,
        };
        let Op::Call(f, args) = &self.insts[i as usize].op else {
            return false;
        };
        if !self.funcs[*f as usize].name.starts_with("dx.op.rawBufferLoad.") || args.len() < 3 {
            return false;
        }
        let Some(slot) = self.immutable_root_srv_slot(args[1]) else {
            return false;
        };
        let limit = match slot {
            SLOT_STRIDES | SLOT_TABLE_STRIDES => SLOT_STRIDES_COUNT * 4,
            SLOT_MEMORY => MEMORY_PAGES * 8,
            // Entry 0 of `SLOT_VIEW_ADDRESSES` holds the 64-bit title slot count.
            SLOT_VIEW_ADDRESSES => 8,
            _ => return false,
        };
        self.max_u32_bound(args[2], 8) < limit
    }

    /// What kind of instruction `i` is for merging.
    fn class(&self, effects: &[Effect], i: u32) -> Effect {
        match &self.insts[i as usize].op {
            Op::Bin(..)
            | Op::Cast(..)
            | Op::Cmp(..)
            | Op::Select(..)
            | Op::Extract(..)
            | Op::Gep(..) => Effect::Pure,
            Op::Load(p) => {
                // A constant table reads the same whatever is stored.
                let base = match *p {
                    V::Inst(g) => match &self.insts[g as usize].op {
                        Op::Gep(_, base, _) => *base,
                        _ => *p,
                    },
                    _ => *p,
                };
                match base {
                    V::Global(g) if self.globals[g as usize].init.is_some() => Effect::Pure,
                    _ => Effect::Reads,
                }
            }
            Op::Store(..) | Op::AtomicRmw(..) | Op::CmpXchg(..) | Op::VolatileLoad(..) => {
                Effect::Writes
            }
            Op::Phi(_) => Effect::Lanes,
            Op::Call(f, args) => {
                // `#3920`: screen-space derivatives (`dx.op.unary.*` opcodes
                // 83..=86) depend on active quad lanes and must never be treated
                // as pure (no CSE across `discard`, no hoisting/sinking across CF).
                if self.is_derivative_call(*f, args) {
                    Effect::Lanes
                } else if self.is_immutable_root_srv_load(i) {
                    Effect::Pure
                } else {
                    effects[*f as usize]
                }
            }
        }
    }

    fn key(&self, i: u32) -> Option<Key> {
        let inst = &self.insts[i as usize];
        Some(match &inst.op {
            Op::Bin(op, a, b) => {
                // Integer sums, products and bit operations whichever way
                // round; float ones as written (which NaN an operation of
                // two NaNs gives is the hardware's choice by operand).
                let commutes = matches!(op, Bin::Add | Bin::Mul | Bin::And | Bin::Or | Bin::Xor)
                    && self.int_bits(inst.ty).is_some();
                let (a, b) = if commutes && b < a {
                    (*b, *a)
                } else {
                    (*a, *b)
                };
                Key::Bin(*op as u8, inst.flags, a, b)
            }
            Op::Cast(op, v) => Key::Cast(*op as u8, inst.ty, *v),
            Op::Cmp(p, a, b) => Key::Cmp(*p, *a, *b),
            Op::Select(c, t, f) => Key::Select(*c, *t, *f),
            Op::Extract(a, n) => Key::Extract(*a, *n),
            Op::Call(f, args) => Key::Call(*f, SmallArgs::from_slice(args)),
            Op::Gep(ty, p, idx) => Key::Gep(*ty, *p, SmallArgs::from_slice(idx)),
            Op::Load(p) => Key::Load(*p),
            _ => return None,
        })
    }

    /// [`FOLD`], [`REUSE`], [`FACTS`] and [`LOADS`]: one walk over the
    /// dominator tree. Returns whether anything changed.
    fn merge(&mut self, passes: u32) -> bool {
        if self.blocks.is_empty() {
            return false;
        }
        let effects = self.effects();
        let tree = self.dominator_tree();
        let mut changed = false;
        // Promote `i32` phis and selects that carry bitcasted `f32` values into
        // native `f32` before allocating `repl` (promotion may append shared
        // dominating boundary bitcasts to `self.insts`).
        if passes & FOLD != 0 && self.promote_float_values(&tree.order) {
            changed = true;
        }
        let mut repl: Vec<Option<V>> = vec![None; self.insts.len()];
        // Joins of one value: until none is left (one gone can leave
        // another with one value).
        if passes & FOLD != 0 {
            let mut again = true;
            while again {
                again = false;
                for &b in &tree.order {
                    for &p in &self.blocks[b].phis {
                        if repl[p as usize].is_some() {
                            continue;
                        }
                        let Op::Phi(incoming) = &self.insts[p as usize].op else {
                            continue;
                        };
                        let mut one = None;
                        let mut same = true;
                        for &(v, _) in incoming {
                            let v = resolve(&repl, v);
                            if v == V::Inst(p) {
                                continue;
                            }
                            match one {
                                None => one = Some(v),
                                Some(o) if o == v => {}
                                Some(_) => same = false,
                            }
                        }
                        if let (true, Some(v)) = (same, one) {
                            repl[p as usize] = Some(v);
                            again = true;
                            changed = true;
                        }
                    }
                }
            }
        }
        // Exact static `f32` value properties, use counts, and backward zero-sign
        // observability across reachable blocks.
        let (mut fprops, uses, zsign) = if passes & FOLD != 0 {
            let mut uses = vec![0u32; self.insts.len()];
            for &b in &tree.order {
                let blk = &self.blocks[b];
                for &id in blk.phis.iter().chain(&blk.body) {
                    if repl[id as usize].is_some() {
                        continue;
                    }
                    for_each_operand(&self.insts[id as usize].op, |v| {
                        if let V::Inst(u) = resolve(&repl, v) {
                            uses[u as usize] = uses[u as usize].saturating_add(1);
                        }
                    });
                }
                if let Some(Term::CondBr(c, ..)) = blk.term
                    && let V::Inst(u) = resolve(&repl, c)
                {
                    uses[u as usize] = uses[u as usize].saturating_add(1);
                }
            }
            let mut fprops = self.compute_f32_props(&tree.order, &repl);
            // Before populating `known`, strip zero-sign-only guards from the
            // inputs of single-use `fmul`s owned by non-eliminated `legacy_mul`
            // selects (`legacy_mul` forces `+0.0` on any `±0.0` input anyway).
            for &b in &tree.order {
                for &id in &self.blocks[b].body {
                    if repl[id as usize].is_some() {
                        continue;
                    }
                    if let Some((V::Inst(mi), ma, mb)) = self.legacy_mul_parts(V::Inst(id), &fprops)
                        && uses.get(mi as usize).copied().unwrap_or(0) == 1
                        && !self.legacy_mul_exact(ma, mb, &fprops)
                    {
                        let nma = self.strip_zero_sign(ma, &fprops).unwrap_or(ma);
                        let nmb = self.strip_zero_sign(mb, &fprops).unwrap_or(mb);
                        if nma != ma || nmb != mb {
                            self.insts[mi as usize].op = Op::Bin(Bin::Mul, nma, nmb);
                            fprops[mi as usize] = self.eval_f32_prop(mi, &fprops);
                            changed = true;
                        }
                    }
                }
            }
            let zsign = self.compute_need_zero_sign(&tree.order, &repl, &effects, &fprops);
            (fprops, uses, zsign)
        } else {
            (Vec::new(), Vec::new(), Vec::new())
        };
        // Per-block forward dataflow for cross-block immutable buffer/texture
        // load CSE: a block with `!buf_dirty_at_entry[b]` (and no prior buffer
        // write inside `b`) can safely promote dominating `rawBufferLoad` /
        // `bufferLoad` calls into `known` across blocks, even in shaders whose
        // writes live in an exit epilogue. Fixed-point iteration handles loop
        // backedges soundly (any write in a loop marks the loop header dirty).
        let n_blocks = self.blocks.len();
        let mut blk_writes_buf = vec![false; n_blocks];
        let mut blk_writes_tex = vec![false; n_blocks];
        let mut blk_discards = vec![false; n_blocks];
        if passes & LOADS != 0 {
            for &b in &tree.order {
                for &id in &self.blocks[b].body {
                    if repl[id as usize].is_some() || self.class(&effects, id) != Effect::Writes {
                        continue;
                    }
                    match &self.insts[id as usize].op {
                        Op::Store(..) | Op::AtomicRmw(..) | Op::CmpXchg(..) => {}
                        Op::Call(f, args) => {
                            let name = self.funcs[*f as usize].name.as_str();
                            if name.starts_with("dx.op.storeOutput")
                                || name.starts_with("dx.op.storeVertexOutput")
                                || name.starts_with("dx.op.storePrimitiveOutput")
                                || name == "dx.op.emitIndices"
                                || name.starts_with("dx.op.rayQuery_")
                            {
                                // Never writes global buffers or textures.
                            } else if name == "dx.op.discard" {
                                blk_discards[b] = true;
                            } else if name.starts_with("dx.op.bufferStore")
                                || name.starts_with("dx.op.rawBufferStore")
                            {
                                blk_writes_buf[b] = true;
                            } else if name.starts_with("dx.op.textureStore") {
                                blk_writes_tex[b] = true;
                            } else if name == "dx.op.barrier" {
                                // Pure LDS / threadgroup sync barriers (`mode` without
                                // UAVFenceGlobal=2 or UAVFenceThreadGroup=4) never
                                // invalidate global buffers or textures.
                                if self.barrier_fences_uav(args) {
                                    blk_writes_buf[b] = true;
                                    blk_writes_tex[b] = true;
                                }
                            } else {
                                // `atomic*` or unknown call may mutate both.
                                blk_writes_buf[b] = true;
                                blk_writes_tex[b] = true;
                            }
                        }
                        _ => {
                            blk_writes_buf[b] = true;
                            blk_writes_tex[b] = true;
                        }
                    }
                }
            }
        }
        let mut buf_dirty_at_entry = vec![false; n_blocks];
        let mut tex_dirty_at_entry = vec![false; n_blocks];
        if passes & LOADS != 0 {
            let mut df_changed = true;
            while df_changed {
                df_changed = false;
                for &b in &tree.order {
                    let b_out = buf_dirty_at_entry[b] || blk_writes_buf[b];
                    let t_out = tex_dirty_at_entry[b] || blk_writes_tex[b];
                    if b_out || t_out {
                        for &s in successors(self.blocks[b].term).iter() {
                            if b_out && !buf_dirty_at_entry[s] {
                                buf_dirty_at_entry[s] = true;
                                df_changed = true;
                            }
                            if t_out && !tex_dirty_at_entry[s] {
                                tex_dirty_at_entry[s] = true;
                                df_changed = true;
                            }
                        }
                    }
                }
            }
        }
        let _ = blk_discards;

        // The values every path to the block being walked has computed
        // (those of the blocks above it in the tree, and its own so far).
        let mut known: FxMap<Key, V> = FxMap::default();
        // The reads of the block being walked since the last aliasing write,
        // split by memory domain (buffers, textures, other ReadOnly, LDS, lanes).
        let mut read_buf: FxMap<Key, V> = FxMap::default();
        let mut read_tex: FxMap<Key, V> = FxMap::default();
        let mut read_rq: FxMap<Key, V> = FxMap::default();
        let mut read_other: FxMap<Key, V> = FxMap::default();
        let mut read_lds: FxMap<Key, V> = FxMap::default();
        let mut read_lanes: FxMap<Key, V> = FxMap::default();
        let mut joins: FxMap<Vec<(usize, V)>, V> = FxMap::default();
        let mut join_key: Vec<(usize, V)> = Vec::new();
        let mut facts = Facts::default();
        let mut added_keys: Vec<Key> = Vec::new();
        let mut learned = Learned::default();
        let (yes, no) = (self.bool(true), self.bool(false));
        enum Step {
            Enter(usize),
            Leave(usize, usize, usize),
        }
        let mut steps = vec![Step::Enter(0)];
        while let Some(step) = steps.pop() {
            let b = match step {
                Step::Enter(b) => b,
                Step::Leave(k0, b0, c0) => {
                    for k in added_keys.drain(k0..) {
                        known.remove(&k);
                    }
                    for v in learned.bits.drain(b0..) {
                        facts.bits.remove(&v);
                    }
                    for k in learned.compares.drain(c0..) {
                        facts.compares.remove(&k);
                    }
                    continue;
                }
            };
            let k0 = added_keys.len();
            let b0 = learned.bits.len();
            let c0 = learned.compares.len();
            // Reached from one block alone, by one side of its branch: the
            // condition is that side's, here and in every block below.
            if passes & FACTS != 0
                && let [p] = tree.preds[b][..]
                && let Some(Term::CondBr(c, t, f)) = self.blocks[p].term
                && t != f
            {
                self.learn(resolve(&repl, c), b == t, &mut facts, &mut learned, 8);
            }
            let known_bit = |facts: &Facts, v: V| match facts.bits.get(&v) {
                Some(true) => yes,
                Some(false) => no,
                None => v,
            };
            read_buf.clear();
            read_tex.clear();
            read_rq.clear();
            read_other.clear();
            read_lds.clear();
            read_lanes.clear();
            let mut buf_dirty = buf_dirty_at_entry[b];
            let mut tex_dirty = tex_dirty_at_entry[b];
            // Two joins of the same values from the same blocks are one.
            if passes & REUSE != 0 && self.blocks[b].phis.len() > 1 {
                joins.clear();
                for &p in &self.blocks[b].phis {
                    if repl[p as usize].is_some() {
                        continue;
                    }
                    let ty = self.insts[p as usize].ty;
                    let Op::Phi(incoming) = &self.insts[p as usize].op else {
                        continue;
                    };
                    join_key.clear();
                    join_key.extend(incoming.iter().map(|&(v, from)| (from, resolve(&repl, v))));
                    join_key.sort();
                    // The type too: an undefined value of one type is not
                    // that of another.
                    join_key.push((ty.0 as usize, V::Global(u32::MAX)));
                    match joins.get(&join_key) {
                        Some(&first) => {
                            repl[p as usize] = Some(first);
                            changed = true;
                        }
                        None => {
                            joins.insert(join_key.clone(), V::Inst(p));
                        }
                    }
                }
            }
            let mut body = std::mem::take(&mut self.blocks[b].body);
            let mut kept = 0usize;
            for idx in 0..body.len() {
                let i = body[idx];
                map_operands(&mut self.insts[i as usize].op, |v| {
                    let v = resolve(&repl, v);
                    let bit = known_bit(&facts, v);
                    changed |= bit != v;
                    bit
                });
                if let Op::Cmp(p, x, y) = self.insts[i as usize].op
                    && let Some(&holds) = facts.compares.get(&(p, x, y))
                {
                    repl[i as usize] = Some(if holds { yes } else { no });
                    changed = true;
                    continue;
                }
                if passes & FOLD != 0 {
                    if let Some(v) = self.simplify(i, &fprops, &uses, &zsign, &mut changed) {
                        repl[i as usize] = Some(v);
                        changed = true;
                        continue;
                    }
                    fprops[i as usize] = self.eval_f32_prop(i, &fprops);
                }
                let class = self.class(&effects, i);
                if passes & REUSE != 0
                    && class == Effect::Pure
                    && let Some(key) = self.key(i)
                {
                    if let Some(&first) = known.get(&key) {
                        repl[i as usize] = Some(first);
                        changed = true;
                        continue;
                    }
                    known.insert(key.clone(), V::Inst(i));
                    added_keys.push(key);
                }
                // Reads of memory, LDS, and wave operations:
                // - Buffer reads when `!buf_dirty` and explicit-LOD/non-derivative
                //   texture reads when `!tex_dirty` are promoted into dominator-scoped
                //   `known` for cross-block CSE.
                // - All other reads reuse within the block while no aliasing write
                //   stands between them, with buffer and texture domains disjoint.
                if passes & LOADS != 0
                    && matches!(class, Effect::Reads | Effect::Lanes)
                    && let Some(key) = self.key(i)
                {
                    enum ReadKind {
                        Buf,
                        TexExplicit,
                        TexImplicit,
                        RayQuery,
                        Other,
                        Lds,
                        Lanes,
                    }
                    let rk = if class == Effect::Lanes {
                        ReadKind::Lanes
                    } else if matches!(self.insts[i as usize].op, Op::Load(_)) {
                        ReadKind::Lds
                    } else if let Op::Call(f, _) = &self.insts[i as usize].op {
                        let name = self.funcs[*f as usize].name.as_str();
                        if name.starts_with("dx.op.rawBufferLoad") || name.starts_with("dx.op.bufferLoad") {
                            ReadKind::Buf
                        } else if name.starts_with("dx.op.rayQuery_State") {
                            ReadKind::RayQuery
                        } else if name.starts_with("dx.op.textureLoad")
                            || name.starts_with("dx.op.sampleLevel")
                            || name.starts_with("dx.op.sampleGrad")
                            || name.starts_with("dx.op.sampleCmpLevelZero")
                            || name.starts_with("dx.op.textureGather")
                        {
                            ReadKind::TexExplicit
                        } else if name.starts_with("dx.op.sample") || name.starts_with("dx.op.calculateLOD") {
                            ReadKind::TexImplicit
                        } else {
                            ReadKind::Other
                        }
                    } else {
                        ReadKind::Other
                    };
                    let promote_dom = match rk {
                        ReadKind::Buf => !buf_dirty,
                        ReadKind::TexExplicit => !tex_dirty,
                        _ => false,
                    };
                    if promote_dom {
                        if let Some(&first) = known.get(&key) {
                            repl[i as usize] = Some(first);
                            changed = true;
                            continue;
                        }
                        known.insert(key.clone(), V::Inst(i));
                        added_keys.push(key);
                    } else {
                        let table = match rk {
                            ReadKind::Lanes => &mut read_lanes,
                            ReadKind::Lds => &mut read_lds,
                            ReadKind::Buf => &mut read_buf,
                            ReadKind::TexExplicit | ReadKind::TexImplicit => &mut read_tex,
                            ReadKind::RayQuery => &mut read_rq,
                            ReadKind::Other => &mut read_other,
                        };
                        if let Some(&first) = table.get(&key)
                            && self.type_of(first) == self.insts[i as usize].ty
                        {
                            repl[i as usize] = Some(first);
                            changed = true;
                            continue;
                        }
                        table.insert(key, V::Inst(i));
                    }
                }
                if class == Effect::Writes {
                    match &self.insts[i as usize].op {
                        &Op::Store(ptr, val) => {
                            read_lds.clear();
                            if passes & LOADS != 0 {
                                read_lds.insert(Key::Load(ptr), val);
                            }
                        }
                        Op::AtomicRmw(..) | Op::CmpXchg(..) => read_lds.clear(),
                        Op::Call(f, args) => {
                            let name = self.funcs[*f as usize].name.as_str();
                            if name.starts_with("dx.op.storeOutput")
                                || name.starts_with("dx.op.storeVertexOutput")
                                || name.starts_with("dx.op.storePrimitiveOutput")
                                || name == "dx.op.emitIndices"
                            {
                                // Stage output writes never alias global buffers,
                                // textures, RayQuery state, LDS, or wave lanes.
                            } else if name.starts_with("dx.op.rayQuery_") {
                                // Mutating RayQuery calls invalidate cached RayQuery state
                                // reads, but never alias global memory, LDS, or wave lanes.
                                read_rq.clear();
                            } else if name == "dx.op.discard" {
                                read_lanes.clear();
                                // Implicit-derivative samples depend on active quad lanes.
                                read_tex.clear();
                            } else if name == "dx.op.barrier" {
                                read_lds.clear();
                                read_lanes.clear();
                                if self.barrier_fences_uav(args) {
                                    read_buf.clear();
                                    read_tex.clear();
                                    read_other.clear();
                                    buf_dirty = true;
                                    tex_dirty = true;
                                }
                            } else if name.starts_with("dx.op.bufferStore")
                                || name.starts_with("dx.op.rawBufferStore")
                            {
                                read_buf.clear();
                                read_other.clear();
                                buf_dirty = true;
                            } else if name.starts_with("dx.op.textureStore") {
                                read_tex.clear();
                                read_other.clear();
                                tex_dirty = true;
                            } else if name.starts_with("dx.op.atomic") {
                                read_buf.clear();
                                read_tex.clear();
                                read_other.clear();
                                buf_dirty = true;
                                tex_dirty = true;
                            } else {
                                read_buf.clear();
                                read_tex.clear();
                                read_other.clear();
                                read_lds.clear();
                                read_lanes.clear();
                                buf_dirty = true;
                                tex_dirty = true;
                            }
                        }
                        _ => {
                            read_buf.clear();
                            read_tex.clear();
                            read_other.clear();
                            read_lds.clear();
                            read_lanes.clear();
                            buf_dirty = true;
                            tex_dirty = true;
                        }
                    }
                }
                body[kept] = i;
                kept += 1;
            }
            body.truncate(kept);
            self.blocks[b].body = body;
            if let Some(Term::CondBr(c, mut t, mut f)) = self.blocks[b].term {
                let mut c = known_bit(&facts, resolve(&repl, c));
                if passes & FOLD != 0
                    && t != f
                    && let V::Inst(ci) = c
                    && uses.get(ci as usize).copied().unwrap_or(0) == 1
                    && let Some(c2) = self.bool_not_of(c)
                {
                    c = known_bit(&facts, resolve(&repl, c2));
                    std::mem::swap(&mut t, &mut f);
                    changed = true;
                }
                self.blocks[b].term = Some(Term::CondBr(c, t, f));
            }
            steps.push(Step::Leave(k0, b0, c0));
            for &c in tree.children[b].iter().rev() {
                steps.push(Step::Enter(c));
            }
        }
        if !changed {
            return false;
        }
        // Everything that read a replaced value reads its replacement
        // (joins read values from blocks walked after them).
        for blk in &mut self.blocks {
            blk.phis.retain(|&p| repl[p as usize].is_none());
            if let Some(Term::CondBr(c, t, f)) = blk.term {
                blk.term = Some(Term::CondBr(resolve(&repl, c), t, f));
            }
        }
        let (blocks, insts) = (&self.blocks, &mut self.insts);
        for blk in blocks {
            for &i in blk.phis.iter().chain(&blk.body) {
                map_operands(&mut insts[i as usize].op, |v| resolve(&repl, v));
            }
        }
        self.propagate_census_repl(&repl);
        true
    }

    /// [`FOLD`]: a branch on a constant goes one way. The side not taken
    /// loses the branching block's values at its joins, and so do the joins
    /// of blocks that nothing reaches any more. Returns whether a branch
    /// changed.
    fn prune(&mut self) -> bool {
        let mut changed = false;
        for b in 0..self.blocks.len() {
            let Some(Term::CondBr(c, t, f)) = self.blocks[b].term else {
                continue;
            };
            // Both sides one block: two edges into it, left as they are.
            if t == f {
                continue;
            }
            let Some((_, k)) = self.int_k(c) else {
                continue;
            };
            let (taken, not) = if k != 0 { (t, f) } else { (f, t) };
            self.blocks[b].term = Some(Term::Br(taken));
            changed = true;
            for n in 0..self.blocks[not].phis.len() {
                let p = self.blocks[not].phis[n];
                if let Op::Phi(incoming) = &mut self.insts[p as usize].op {
                    incoming.retain(|&(_, from)| from != b);
                }
            }
        }
        if !changed {
            return false;
        }
        let reached = self.reached();
        let (blocks, insts) = (&self.blocks, &mut self.insts);
        for (_, blk) in blocks.iter().enumerate().filter(|(b, _)| reached[*b]) {
            for &p in &blk.phis {
                if let Op::Phi(incoming) = &mut insts[p as usize].op {
                    incoming.retain(|&(_, from)| reached[from]);
                }
            }
        }
        true
    }

    /// Merges reachable unconditional single-predecessor bridge blocks `A -> B`
    /// where `A != B`, `B != 0`, `A` ends in `Term::Br(B)`, and `preds[B] == [A]`.
    ///
    /// Strictly preserves SSA and CFG semantics (never touches conditional branches):
    /// 1. Replaces single-predecessor PHIs in `B` across all reachable PHIs,
    ///    instructions, and branch conditions (plus census provenance);
    /// 2. Rewrites all successor PHIs' incoming block `B -> A` (keeping loop
    ///    back-edges including single-block self-loops valid);
    /// 3. Remaps `guarded_either_checks` census block metadata `B -> A`.
    fn merge_single_pred_blocks(&mut self) -> bool {
        let n_blocks = self.blocks.len();
        if n_blocks <= 1 {
            return false;
        }
        let reached = self.reached();
        let mut preds: Vec<Vec<usize>> = vec![Vec::new(); n_blocks];
        for (b, &r) in reached.iter().enumerate() {
            if !r {
                continue;
            }
            for &s in successors(self.blocks[b].term).iter() {
                preds[s].push(b);
            }
        }
        let mut dead = vec![false; n_blocks];
        let mut repl: Vec<Option<V>> = vec![None; self.insts.len()];
        let mut any_repl = false;
        let mut any_changed = false;

        let resolve_repl = |repl: &[Option<V>], mut v: V| -> V {
            for _ in 0..repl.len() {
                match v {
                    V::Inst(id) => match repl.get(id as usize).and_then(|&r| r) {
                        Some(next) if next != v => v = next,
                        _ => break,
                    },
                    _ => break,
                }
            }
            v
        };

        for a in 0..n_blocks {
            if !reached[a] || dead[a] {
                continue;
            }
            while let Some(Term::Br(b)) = self.blocks[a].term {
                if b == a
                    || b == 0
                    || !reached[b]
                    || dead[b]
                    || preds[b].len() != 1
                    || preds[b][0] != a
                {
                    break;
                }
                // Verify every PHI in `b` has an exact single non-self incoming edge from `a`.
                let mut phi_vals: Vec<(u32, V)> = Vec::with_capacity(self.blocks[b].phis.len());
                let mut phis_ok = true;
                for &p in &self.blocks[b].phis {
                    if let Op::Phi(inc) = &self.insts[p as usize].op
                        && inc.len() == 1
                        && inc[0].1 == a
                    {
                        let val = resolve_repl(&repl, inc[0].0);
                        if val == V::Inst(p) {
                            phis_ok = false;
                            break;
                        }
                        phi_vals.push((p, val));
                    } else {
                        phis_ok = false;
                        break;
                    }
                }
                if !phis_ok {
                    break;
                }
                for (p, val) in phi_vals {
                    repl[p as usize] = Some(val);
                    any_repl = true;
                }
                self.blocks[b].phis.clear();
                let b_body = std::mem::take(&mut self.blocks[b].body);
                let b_term = self.blocks[b].term.take();
                dead[b] = true;
                preds[b].clear();

                self.blocks[a].body.extend(b_body);
                self.blocks[a].term = b_term;

                // Rewrite successor PHIs' `from: b -> a` and keep `preds` up to date.
                let succs = successors(b_term);
                for &s in succs.iter() {
                    for p_from in &mut preds[s] {
                        if *p_from == b {
                            *p_from = a;
                        }
                    }
                    let phis_len = self.blocks[s].phis.len();
                    for pi in 0..phis_len {
                        let p = self.blocks[s].phis[pi];
                        if let Op::Phi(inc) = &mut self.insts[p as usize].op {
                            for (_, from) in inc.iter_mut() {
                                if *from == b {
                                    *from = a;
                                }
                            }
                        }
                    }
                }
                for cb in &mut self.guarded_either_checks {
                    if *cb == b {
                        *cb = a;
                    }
                }
                any_changed = true;
            }
        }

        if any_repl {
            // Rewrite every operand of every reachable surviving PHI, body inst,
            // and `CondBr` condition through the transitive replacement map.
            for b in 0..n_blocks {
                if !reached[b] || dead[b] {
                    continue;
                }
                let phis_len = self.blocks[b].phis.len();
                for pi in 0..phis_len {
                    let p = self.blocks[b].phis[pi];
                    map_operands(&mut self.insts[p as usize].op, |v| resolve_repl(&repl, v));
                }
                let body_len = self.blocks[b].body.len();
                for bi in 0..body_len {
                    let id = self.blocks[b].body[bi];
                    map_operands(&mut self.insts[id as usize].op, |v| resolve_repl(&repl, v));
                }
                if let Some(Term::CondBr(c, t, f)) = self.blocks[b].term {
                    let nc = resolve_repl(&repl, c);
                    if nc != c {
                        self.blocks[b].term = Some(Term::CondBr(nc, t, f));
                    }
                }
            }
            self.propagate_census_repl(&repl);
        }
        any_changed
    }

    /// Fuses consecutive title LDS bounds-checked store diamonds (`K >= 4`, chunked
    /// at `<= 32` to prevent code bloat) sharing the same LDS allocation, exact base
    /// byte address progression `((base + 4*j) >> 2) < limit` (`j = 0..K-1`), and
    /// non-zero `limit` (`limit == 0` is the disabled sentinel, never matched), with
    /// zero intervening loads/atomics/barriers/volatile ops/unrelated control flow.
    ///
    /// Uses the underflow-free fast-path predicate:
    /// `limit >= k && base <= u32::MAX - 4*(k - 1) && (base >> 2) <= limit - k`
    /// executing all `K` stores branchlessly on the fast path while preserving the
    /// exact original per-element wrap-safe slow path whenever `limit < k`,
    /// `base + 4*(k-1)` wraps 32-bit unsigned arithmetic, or any element is OOB.
    fn fuse_lds_bounds_runs(&mut self) -> bool {
        const MIN_LDS_FUSE_RUN: usize = 4;
        const MAX_LDS_FUSE_RUN: usize = 32;
        if self.blocks.len() < 1 + 2 * MIN_LDS_FUSE_RUN {
            return false;
        }
        let effects = self.effects();
        let reached = self.reached();
        let n_blocks = self.blocks.len();
        let mut preds: Vec<Vec<usize>> = vec![Vec::new(); n_blocks];
        for (b, &r) in reached.iter().enumerate() {
            if !r {
                continue;
            }
            for &s in successors(self.blocks[b].term).iter() {
                preds[s].push(b);
            }
        }
        // Count instruction uses across all reachable blocks so we know whether
        // each bounds compare `cmp_j` is exclusively consumed by `head_j`'s branch.
        let mut use_count = vec![0u32; self.insts.len()];
        for (b, &r) in reached.iter().enumerate() {
            if !r {
                continue;
            }
            for &p in &self.blocks[b].phis {
                for_each_operand(&self.insts[p as usize].op, |v| {
                    if let V::Inst(u) = v {
                        use_count[u as usize] = use_count[u as usize].saturating_add(1);
                    }
                });
            }
            for &id in &self.blocks[b].body {
                for_each_operand(&self.insts[id as usize].op, |v| {
                    if let V::Inst(u) = v {
                        use_count[u as usize] = use_count[u as usize].saturating_add(1);
                    }
                });
            }
            if let Some(Term::CondBr(V::Inst(c), ..)) = self.blocks[b].term {
                use_count[c as usize] = use_count[c as usize].saturating_add(1);
            }
        }

        let is_pure_inter_inst = |m: &Self, id: u32| -> bool {
            let inst = &m.insts[id as usize];
            match &inst.op {
                Op::Bin(op, ..) => !matches!(op, Bin::UDiv | Bin::SDiv | Bin::URem),
                Op::Cast(cast, _) => !matches!(cast, Cast::FpToUi | Cast::FpToSi),
                Op::Cmp(..) | Op::Select(..) | Op::Extract(..) => true,
                Op::Call(..) => m.class(&effects, id) == Effect::Pure,
                _ => false,
            }
        };

        struct LdsDiamond {
            head: usize,
            store_blk: usize,
            join: usize,
            cmp_id: u32,
            lds_global: u32,
            at_val: V,
            idx_val: V,
            limit_val: V,
            store_val: V,
            root_base: V,
            byte_off: u32,
        }

        let match_diamond = |m: &Self, head: usize| -> Option<LdsDiamond> {
            let Some(Term::CondBr(V::Inst(cmp_id), store_blk, join)) = m.blocks[head].term else {
                return None;
            };
            if store_blk == join || store_blk == head || join == head {
                return None;
            }
            if preds[store_blk].len() != 1 || preds[store_blk][0] != head {
                return None;
            }
            if !m.blocks[store_blk].phis.is_empty()
                || !matches!(m.blocks[store_blk].term, Some(Term::Br(x)) if x == join)
            {
                return None;
            }
            // Match `cmp_id = Cmp(pred::IULT, idx_val, limit_val)` where `limit_val != 0`.
            let Op::Cmp(pred::IULT, idx_val, limit_val) = m.insts[cmp_id as usize].op else {
                return None;
            };
            if m.int_k(limit_val).is_some_and(|(_, k)| k == 0) {
                return None;
            }
            // Match `idx_val = Bin(LShr, at_val, 2)`.
            let V::Inst(idx_id) = idx_val else {
                return None;
            };
            let Op::Bin(Bin::LShr, at_val, sh) = m.insts[idx_id as usize].op else {
                return None;
            };
            if m.int_k(sh) != Some((32, 2)) {
                return None;
            }
            let (Some(root_base), byte_off) = m.decompose_byte_addr(at_val) else {
                return None;
            };
            // Match exact title LDS store body `[Gep(_, Global(lds_g), [0, idx_val]), Store(gep, val)]`.
            let sbody = &m.blocks[store_blk].body;
            if sbody.len() != 2 {
                return None;
            }
            let (gep_id, store_id) = (sbody[0], sbody[1]);
            if use_count[gep_id as usize] != 1 {
                return None;
            }
            let Op::Gep(_, V::Global(lds_g), indices) = &m.insts[gep_id as usize].op else {
                return None;
            };
            if m.globals[*lds_g as usize].space != 3
                || indices.len() != 2
                || m.int_k(indices[0]) != Some((32, 0))
                || indices[1] != idx_val
            {
                return None;
            }
            let Op::Store(V::Inst(st_ptr), store_val) = m.insts[store_id as usize].op else {
                return None;
            };
            if st_ptr != gep_id {
                return None;
            }
            // `store_val` must not be defined inside `store_blk` (already guaranteed since
            // `sbody == [gep_id, store_id]` and `gep_id` has use_count == 1 as `st_ptr`).
            if store_val == V::Inst(gep_id) || store_val == V::Inst(store_id) {
                return None;
            }
            Some(LdsDiamond {
                head,
                store_blk,
                join,
                cmp_id,
                lds_global: *lds_g,
                at_val,
                idx_val,
                limit_val,
                store_val,
                root_base,
                byte_off,
            })
        };

        let has_exact_preds_2 = |ps: &[usize], x: usize, y: usize| -> bool {
            ps.len() == 2 && ((ps[0] == x && ps[1] == y) || (ps[0] == y && ps[1] == x))
        };

        let mut consumed = vec![false; n_blocks];
        let mut any_changed = false;

        for start_blk in 0..n_blocks {
            if !reached[start_blk] || consumed[start_blk] {
                continue;
            }
            let mut cur_start = start_blk;
            while cur_start < n_blocks && reached[cur_start] && !consumed[cur_start] {
                let Some(d0) = match_diamond(self, cur_start) else {
                    break;
                };
                if consumed[d0.store_blk] || consumed[d0.join] {
                    break;
                }
                let mut run: Vec<LdsDiamond> = Vec::with_capacity(MAX_LDS_FUSE_RUN);
                let mut seen_in_run: std::collections::HashSet<usize> = Default::default();
                seen_in_run.insert(d0.head);
                seen_in_run.insert(d0.store_blk);
                seen_in_run.insert(d0.join);
                let lds_g = d0.lds_global;
                let root_base = d0.root_base;
                let off0 = d0.byte_off;
                let limit_val = d0.limit_val;
                let mut next_head = d0.join;
                let mut prev_head = d0.head;
                let mut prev_store = d0.store_blk;
                run.push(d0);

                while run.len() < MAX_LDS_FUSE_RUN {
                    if consumed[next_head]
                        || !has_exact_preds_2(&preds[next_head], prev_head, prev_store)
                        || !self.blocks[next_head].phis.is_empty()
                        || !self.blocks[next_head]
                            .body
                            .iter()
                            .all(|&id| is_pure_inter_inst(self, id))
                    {
                        break;
                    }
                    let Some(dn) = match_diamond(self, next_head) else {
                        break;
                    };
                    let expected_off = off0.wrapping_add(4 * run.len() as u32);
                    if dn.lds_global != lds_g
                        || dn.root_base != root_base
                        || dn.byte_off != expected_off
                        || dn.limit_val != limit_val
                        || consumed[dn.store_blk]
                        || consumed[dn.join]
                        || seen_in_run.contains(&dn.store_blk)
                        || seen_in_run.contains(&dn.join)
                    {
                        break;
                    }
                    seen_in_run.insert(dn.store_blk);
                    seen_in_run.insert(dn.join);
                    prev_head = dn.head;
                    prev_store = dn.store_blk;
                    next_head = dn.join;
                    run.push(dn);
                }

                let k = run.len();
                let final_join = run[k - 1].join;
                if k < MIN_LDS_FUSE_RUN
                    || !self.blocks[final_join].phis.is_empty()
                    || !has_exact_preds_2(&preds[final_join], run[k - 1].head, run[k - 1].store_blk)
                {
                    break;
                }
                // If `limit_val` is a compile-time constant `< k`, the fast path is
                // provably unreachable (`limit >= k` is always false) — skip fusing
                // to avoid emitting dead fast-path blocks.
                if self.int_k(limit_val).is_some_and(|(_, lim)| lim < k as u64) {
                    for d in &run {
                        consumed[d.head] = true;
                        consumed[d.store_blk] = true;
                    }
                    cur_start = final_join;
                    continue;
                }

                // Commit fusion:
                // 1. Move pure instructions from `head_1..head_{k-1}` (except single-use
                //    `cmp_j` which stays in slow-path `head_j`) into `head_0` so all
                //    `idx_j` / `store_val` dominate both `fast_blk` and the slow path.
                let head_0 = run[0].head;
                let run_base = run[0].at_val;
                let base_dw = run[0].idx_val;
                for d in run.iter().skip(1) {
                    let old_body = std::mem::take(&mut self.blocks[d.head].body);
                    let mut keep_in_slow = Vec::new();
                    for id in old_body {
                        if id == d.cmp_id && use_count[id as usize] == 1 {
                            keep_in_slow.push(id);
                        } else {
                            self.blocks[head_0].body.push(id);
                        }
                    }
                    self.blocks[d.head].body = keep_in_slow;
                }

                // 2. Emit exact underflow-free fast-path predicate in `head_0`:
                //    `limit >= k && base <= u32::MAX - 4*(k - 1) && (base >> 2) <= limit - k`
                let k_v = self.i32(k as u32);
                let max_base = self.i32(u32::MAX - 4 * (k as u32 - 1));
                let c_lim = self.cmp(head_0, pred::IUGE, limit_val, k_v);
                let c_wrap = self.cmp(head_0, pred::IULE, run_base, max_base);
                let lim_minus_k = self.bin(head_0, Bin::Sub, limit_val, k_v);
                let c_idx = self.cmp(head_0, pred::IULE, base_dw, lim_minus_k);
                let c01 = self.bin(head_0, Bin::And, c_lim, c_wrap);
                let fast_ok = self.bin(head_0, Bin::And, c01, c_idx);

                // 3. Build `fast_blk` (branchless `K` stores) and `slow_0` (original diamond 0).
                let fast_blk = self.new_block();
                let slow_0 = self.new_block();
                for d in &run {
                    let ptr = self.element(fast_blk, V::Global(lds_g), d.idx_val);
                    self.store(fast_blk, ptr, d.store_val);
                }
                self.terminate(fast_blk, Term::Br(final_join));
                self.terminate(
                    slow_0,
                    Term::CondBr(V::Inst(run[0].cmp_id), run[0].store_blk, run[0].join),
                );
                self.blocks[head_0].term = Some(Term::CondBr(fast_ok, fast_blk, slow_0));

                for d in &run {
                    consumed[d.head] = true;
                    consumed[d.store_blk] = true;
                }
                any_changed = true;
                // Continue scanning from `final_join` for any subsequent chunk (e.g., 256 -> 8x32).
                cur_start = final_join;
            }
        }
        any_changed
    }

    /// Whether instruction `i` must stay whatever reads it.
    fn has_effect(&self, effects: &[Effect], i: u32) -> bool {
        match &self.insts[i as usize].op {
            Op::Store(..) | Op::AtomicRmw(..) | Op::CmpXchg(..) => true,
            Op::Call(f, _) => effects[*f as usize] == Effect::Writes,
            _ => false,
        }
    }

    /// [`DEAD`]: keeps the instructions with an effect, the branch
    /// conditions, and what they read, transitively; the rest leave their
    /// blocks. Blocks no branch reaches are emptied (they are not written).
    pub(crate) fn drop_dead(&mut self) {
        let effects = self.effects();
        let reached = self.reached();
        let mut live = vec![false; self.insts.len()];
        let mut work: Vec<u32> = Vec::new();
        let mark = |live: &mut [bool], work: &mut Vec<u32>, v: V| {
            if let V::Inst(i) = v
                && !live[i as usize]
            {
                live[i as usize] = true;
                work.push(i);
            }
        };
        for (b, blk) in self.blocks.iter().enumerate() {
            if !reached[b] {
                continue;
            }
            for &i in &blk.body {
                if self.has_effect(&effects, i) {
                    mark(&mut live, &mut work, V::Inst(i));
                }
            }
            if let Some(Term::CondBr(c, ..)) = blk.term {
                mark(&mut live, &mut work, c);
            }
        }
        while let Some(i) = work.pop() {
            for_each_operand(&self.insts[i as usize].op, |v| {
                mark(&mut live, &mut work, v)
            });
        }
        for (b, blk) in self.blocks.iter_mut().enumerate() {
            if reached[b] {
                blk.body.retain(|&i| live[i as usize]);
                blk.phis.retain(|&i| live[i as usize]);
            } else {
                blk.body.clear();
                blk.phis.clear();
            }
        }
        self.drop_unused_functions();
        self.drop_unused_tables();
    }

    /// Computes which reachable blocks lie on any CFG cycle (both reducible and
    /// irreducible loops) in O(V + E) using iterative Tarjan SCC.
    fn blocks_on_cycle(&self, tree: &Tree) -> Vec<bool> {
        let n = self.blocks.len();
        let mut on_cycle = vec![false; n];
        let mut index = vec![u32::MAX; n];
        let mut low = vec![0u32; n];
        let mut on_stack = vec![false; n];
        let mut scc_stack: Vec<usize> = Vec::new();
        let mut next_idx = 0u32;
        for &start in &tree.order {
            if index[start] != u32::MAX {
                continue;
            }
            let mut dfs: Vec<(usize, usize)> = vec![(start, 0)];
            index[start] = next_idx;
            low[start] = next_idx;
            next_idx += 1;
            scc_stack.push(start);
            on_stack[start] = true;
            while let Some((v, k)) = dfs.last_mut() {
                let v = *v;
                let succs = successors(self.blocks[v].term);
                if *k < succs.len() {
                    let w = succs[*k];
                    *k += 1;
                    if w == v {
                        on_cycle[v] = true;
                    }
                    if tree.number[w] == usize::MAX {
                        continue;
                    }
                    if index[w] == u32::MAX {
                        index[w] = next_idx;
                        low[w] = next_idx;
                        next_idx += 1;
                        scc_stack.push(w);
                        on_stack[w] = true;
                        dfs.push((w, 0));
                    } else if on_stack[w] {
                        low[v] = low[v].min(index[w]);
                    }
                } else {
                    if low[v] == index[v] {
                        let mut members = Vec::new();
                        while let Some(w) = scc_stack.pop() {
                            on_stack[w] = false;
                            members.push(w);
                            if w == v {
                                break;
                            }
                        }
                        if members.len() > 1 {
                            for w in members {
                                on_cycle[w] = true;
                            }
                        }
                    }
                    dfs.pop();
                    if let Some(&(parent, _)) = dfs.last() {
                        low[parent] = low[parent].min(low[v]);
                    }
                }
            }
        }
        on_cycle
    }

    /// Hoists loop-invariant descriptor handles (`createHandleFromHeap`,
    /// `createHandleFromBinding`, `annotateHandle`) and their pure feeder chains
    /// out of loops (`on_cycle` blocks) into the nearest non-cycle dominator.
    ///
    /// Strictly bounded to at most 4 hoisted handle roots per target preheader
    /// and never hoists across non-loop sibling branches (hoisting 20–40
    /// sibling handles to entry stretches descriptor live ranges across the
    /// whole shader and triggers Blackwell SM VGPR occupancy cliffs).
    fn hoist_handles(&mut self) -> bool {
        if self.blocks.len() <= 1 {
            return false;
        }
        let tree = self.dominator_tree();
        let on_cycle = self.blocks_on_cycle(&tree);
        if !on_cycle.iter().any(|&c| c) {
            return false;
        }
        let n_insts = self.insts.len();
        let mut def_block = vec![usize::MAX; n_insts];
        let mut is_phi = vec![false; n_insts];
        let mut pos_in_blk = vec![0usize; n_insts];
        for &b in &tree.order {
            for &p in &self.blocks[b].phis {
                def_block[p as usize] = b;
                is_phi[p as usize] = true;
            }
            for (pos, &i) in self.blocks[b].body.iter().enumerate() {
                def_block[i as usize] = b;
                pos_in_blk[i as usize] = pos;
            }
        }
        let is_handle_op = |m: &Self, i: u32| -> bool {
            let Op::Call(f, _) = &m.insts[i as usize].op else {
                return false;
            };
            matches!(
                m.funcs[*f as usize].name.as_str(),
                "dx.op.createHandleFromHeap"
                    | "dx.op.createHandleFromBinding"
                    | "dx.op.annotateHandle"
            )
        };
        let is_safe_shift_amt = |m: &Self, rhs: V, bits: u32| -> bool {
            if m.int_k(rhs).is_some_and(|(_, k)| k < bits as u64) {
                return true;
            }
            if let V::Inst(ri) = rhs
                && let Op::Bin(Bin::And, a, b) = m.insts[ri as usize].op
            {
                return m.int_k(a).is_some_and(|(_, k)| k < bits as u64)
                    || m.int_k(b).is_some_and(|(_, k)| k < bits as u64);
            }
            false
        };
        // Strictly safe non-trapping integer/bit/unpack operations eligible as
        // `RootKind::PureInt` LICM roots or feeders (excludes integer div/rem,
        // unverified shift amounts, float-to-int casts, pointer arithmetic, and
        // lane-sensitive calls).
        let is_safe_pure_int = |m: &Self, i: u32| -> bool {
            let inst = &m.insts[i as usize];
            let Some(bits) = m.int_bits(inst.ty) else {
                return false;
            };
            match &inst.op {
                Op::Bin(op, _, rhs) => match op {
                    Bin::Add | Bin::Sub | Bin::Mul | Bin::And | Bin::Or | Bin::Xor => true,
                    Bin::Shl | Bin::LShr | Bin::AShr => is_safe_shift_amt(m, *rhs, bits),
                    Bin::UDiv | Bin::SDiv | Bin::URem => false,
                },
                Op::Cast(cast, _) => {
                    matches!(cast, Cast::Trunc | Cast::ZExt | Cast::SExt | Cast::Bitcast)
                }
                Op::Cmp(p, ..) => *p >= 32,
                Op::Select(..) | Op::Extract(..) => true,
                Op::Call(f, args) => {
                    m.funcs[*f as usize].name == "dx.op.binary.i32"
                        && args.len() == 3
                        && m.int_k(args[0])
                            .is_some_and(|(_, k)| (37..=40).contains(&k))
                }
                _ => false,
            }
        };

        // Find top-level loop handle roots (`annotateHandle`, or `createHandleFrom*`
        // not solely feeding an `annotateHandle` in a cycle block) and hoistable
        // immutable root SRV loads (`SLOT_STRIDES`, `SLOT_TABLE_STRIDES`, `SLOT_MEMORY`)
        // inside cycles.
        let mut fed_to_annotate = vec![false; n_insts];
        for &b in &tree.order {
            if !on_cycle[b] {
                continue;
            }
            for idx in 0..self.blocks[b].body.len() {
                let i = self.blocks[b].body[idx];
                if let Op::Call(f, args) = &self.insts[i as usize].op
                    && self.funcs[*f as usize].name == "dx.op.annotateHandle"
                    && let Some(&V::Inst(u)) = args.get(1)
                {
                    fed_to_annotate[u as usize] = true;
                }
            }
        }
        let is_root_binding_handle = |m: &Self, mut h: V| -> bool {
            if let V::Inst(hi) = h
                && let Op::Call(f, args) = &m.insts[hi as usize].op
                && m.funcs[*f as usize].name == "dx.op.annotateHandle"
                && args.len() >= 2
            {
                h = args[1];
            }
            matches!(
                h,
                V::Inst(ci)
                    if matches!(
                        &m.insts[ci as usize].op,
                        Op::Call(f, _) if m.funcs[*f as usize].name == "dx.op.createHandleFromBinding"
                    )
            )
        };
        let is_heap_cbv_handle = |m: &Self, h: V| -> bool {
            let V::Inst(ai) = h else { return false };
            let Op::Call(af, aargs) = &m.insts[ai as usize].op else {
                return false;
            };
            if m.funcs[*af as usize].name != "dx.op.annotateHandle" || aargs.len() < 3 {
                return false;
            }
            let V::Const(props) = aargs[2] else {
                return false;
            };
            let Const::Aggregate(fields) = &m.consts[props as usize].1 else {
                return false;
            };
            let Some(&f0) = fields.first() else {
                return false;
            };
            let Const::Int(kind) = m.consts[f0 as usize].1 else {
                return false;
            };
            // `ResourceKind::CBuffer == 13` (matches `usage()` decoder).
            if (kind & 0xFF) != 13 {
                return false;
            }
            let V::Inst(ci) = aargs[1] else { return false };
            let Op::Call(cf, cargs) = &m.insts[ci as usize].op else {
                return false;
            };
            // Must come from `ResourceDescriptorHeap` (`isSampler == 0`).
            m.funcs[*cf as usize].name == "dx.op.createHandleFromHeap"
                && matches!(cargs.get(2).and_then(|&s| m.int_k(s)), Some((_, 0)))
        };
        // Classify any single instruction for per-instruction slice move legality (D2):
        // every instruction in a candidate slice MUST independently satisfy its own
        // hoistability & zero-speculation proof relative to `target`.
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum InstHoistClass {
            Pure,
            Handle,
            SrvLoad,
            RootCbvOrDim,
            HeapCbv,
            Forbidden,
        }
        let classify_inst = |m: &Self, i: u32| -> InstHoistClass {
            if is_handle_op(m, i) {
                return InstHoistClass::Handle;
            }
            if m.is_hoistable_root_srv_load(i) {
                return InstHoistClass::SrvLoad;
            }
            let inst = &m.insts[i as usize];
            match &inst.op {
                Op::Call(f, args) => {
                    let name = m.funcs[*f as usize].name.as_str();
                    if name.starts_with("dx.op.cbufferLoadLegacy") {
                        if args.get(1).is_some_and(|&h| is_root_binding_handle(m, h)) {
                            InstHoistClass::RootCbvOrDim
                        } else if args.get(1).is_some_and(|&h| is_heap_cbv_handle(m, h)) {
                            InstHoistClass::HeapCbv
                        } else {
                            InstHoistClass::Forbidden
                        }
                    } else if name == "dx.op.getDimensions" {
                        if args.get(1).is_some_and(|&h| is_root_binding_handle(m, h)) {
                            InstHoistClass::RootCbvOrDim
                        } else {
                            InstHoistClass::Forbidden
                        }
                    } else if is_safe_pure_int(m, i) {
                        InstHoistClass::Pure
                    } else {
                        InstHoistClass::Forbidden
                    }
                }
                Op::Bin(..) => {
                    if is_safe_pure_int(m, i) {
                        InstHoistClass::Pure
                    } else {
                        InstHoistClass::Forbidden
                    }
                }
                Op::Cast(cast, _) => {
                    if matches!(
                        cast,
                        Cast::Trunc
                            | Cast::ZExt
                            | Cast::SExt
                            | Cast::Bitcast
                            | Cast::UiToFp
                            | Cast::SiToFp
                    ) {
                        InstHoistClass::Pure
                    } else {
                        InstHoistClass::Forbidden
                    }
                }
                Op::Cmp(p, ..) => {
                    if *p >= 32 {
                        InstHoistClass::Pure
                    } else {
                        InstHoistClass::Forbidden
                    }
                }
                Op::Extract(..) | Op::Select(..) => InstHoistClass::Pure,
                _ => InstHoistClass::Forbidden,
            }
        };
        let must_exec_uncond = |m: &Self, target: usize, blk: usize| -> bool {
            let mut cur = target;
            for _ in 0..m.blocks.len() {
                if cur == blk {
                    return true;
                }
                match m.blocks[cur].term {
                    Some(Term::Br(next)) => cur = next,
                    _ => break,
                }
            }
            false
        };

        // Scan complete in-cycle users across body instructions, PHIs, AND branch
        // terminators so `LIVE_OUT_BUDGET` accurately counts every value crossing
        // from `target` into any cycle block.
        #[derive(Clone, Copy)]
        enum CycleUse {
            Inst(u32),
            Term,
        }
        let mut cycle_uses: Vec<Vec<CycleUse>> = vec![Vec::new(); n_insts];
        let mut cycle_users: Vec<Vec<u32>> = vec![Vec::new(); n_insts];
        for &b in &tree.order {
            if !on_cycle[b] {
                continue;
            }
            for &p in &self.blocks[b].phis {
                for_each_operand(&self.insts[p as usize].op, |v| {
                    if let V::Inst(u) = v {
                        cycle_uses[u as usize].push(CycleUse::Inst(p));
                    }
                });
            }
            for &i in &self.blocks[b].body {
                for_each_operand(&self.insts[i as usize].op, |v| {
                    if let V::Inst(u) = v {
                        cycle_uses[u as usize].push(CycleUse::Inst(i));
                        cycle_users[u as usize].push(i);
                    }
                });
            }
            if let Some(Term::CondBr(V::Inst(c), ..)) = self.blocks[b].term {
                cycle_uses[c as usize].push(CycleUse::Term);
            }
        }

        #[derive(Clone, Copy, PartialEq, Eq)]
        enum RootKind {
            Handle,
            SrvLoad,
            CbvOrDim,
            HeapCbv,
            PureInt,
        }
        let mut loop_roots: Vec<(u32, usize, RootKind)> = Vec::new();
        for &b in &tree.order {
            if !on_cycle[b] {
                continue;
            }
            for &i in &self.blocks[b].body {
                if is_handle_op(self, i) && !fed_to_annotate[i as usize] {
                    loop_roots.push((i, b, RootKind::Handle));
                } else if self.is_hoistable_root_srv_load(i) {
                    loop_roots.push((i, b, RootKind::SrvLoad));
                } else if let Op::Call(f, args) = &self.insts[i as usize].op
                    && (self.funcs[*f as usize]
                        .name
                        .starts_with("dx.op.cbufferLoadLegacy")
                        || self.funcs[*f as usize].name == "dx.op.getDimensions")
                    && args.get(1).is_some_and(|&h| is_root_binding_handle(self, h))
                {
                    loop_roots.push((i, b, RootKind::CbvOrDim));
                } else if let Op::Call(f, args) = &self.insts[i as usize].op
                    && self.funcs[*f as usize]
                        .name
                        .starts_with("dx.op.cbufferLoadLegacy")
                    && args.get(1).is_some_and(|&h| is_heap_cbv_handle(self, h))
                {
                    loop_roots.push((i, b, RootKind::HeapCbv));
                } else if is_safe_pure_int(self, i) && !cycle_uses[i as usize].is_empty() {
                    loop_roots.push((i, b, RootKind::PureInt));
                }
            }
        }
        if loop_roots.is_empty() {
            return false;
        }

        let mut dom_depth = vec![0usize; self.blocks.len()];
        for &b in &tree.order[1..] {
            dom_depth[b] = dom_depth[tree.idom[b]] + 1;
        }

        // Order `CbvOrDim` -> `SrvLoad` -> `Handle` -> `HeapCbv` -> `PureInt`
        // (with `PureInt` ordered bottom-up so full invariant chains hoist together
        // in one slice rather than charging dead intermediate links as live-outs).
        loop_roots.sort_by(|&(ai, ab, ak), &(bi, bb, bk)| {
            let rank = |k: RootKind| match k {
                RootKind::CbvOrDim => 0u8,
                RootKind::SrvLoad => 1u8,
                RootKind::Handle => 2u8,
                RootKind::HeapCbv => 3u8,
                RootKind::PureInt => 4u8,
            };
            rank(ak).cmp(&rank(bk)).then_with(|| {
                if ak == RootKind::PureInt {
                    (tree.number[bb], pos_in_blk[bi as usize])
                        .cmp(&(tree.number[ab], pos_in_blk[ai as usize]))
                } else {
                    (tree.number[ab], pos_in_blk[ai as usize])
                        .cmp(&(tree.number[bb], pos_in_blk[bi as usize]))
                }
            })
        });

        let ty_slots = |m: &Self, ty: Ty| -> usize {
            match &m.types[ty.0 as usize] {
                TypeDef::Void => 0,
                TypeDef::Int(bits) => {
                    if *bits > 32 {
                        2
                    } else {
                        1
                    }
                }
                TypeDef::Double | TypeDef::Ptr(..) => 2,
                TypeDef::Float => 1,
                TypeDef::Struct(name, fields) => {
                    if name.as_deref() == Some("dx.types.Handle") {
                        1
                    } else {
                        fields
                            .iter()
                            .take(4)
                            .map(|f| match &m.types[f.0 as usize] {
                                TypeDef::Int(b) if *b > 32 => 2,
                                TypeDef::Double | TypeDef::Ptr(..) => 2,
                                TypeDef::Void => 0,
                                _ => 1,
                            })
                            .sum::<usize>()
                            .max(1)
                    }
                }
                _ => 1,
            }
        };

        // Computes how many 32-bit live-out slots hoisted instruction `u` currently
        // occupies across loop boundaries (counting only unmoved in-cycle uses; for
        // structs consumed strictly via `Extract`, charges unique extracted lanes).
        let live_out_cost = |m: &Self,
                             u: u32,
                             moved: &[bool],
                             extra_moved: &std::collections::HashSet<u32>|
         -> usize {
            let mut any_remaining = false;
            let mut all_extract = true;
            let mut lanes: Vec<u32> = Vec::new();
            for &cu in &cycle_uses[u as usize] {
                match cu {
                    CycleUse::Term => {
                        any_remaining = true;
                        all_extract = false;
                    }
                    CycleUse::Inst(uid) => {
                        if moved[uid as usize] || extra_moved.contains(&uid) {
                            continue;
                        }
                        any_remaining = true;
                        if let Op::Extract(V::Inst(src), lane) = m.insts[uid as usize].op
                            && src == u
                        {
                            if !lanes.contains(&lane) {
                                lanes.push(lane);
                            }
                        } else {
                            all_extract = false;
                        }
                    }
                }
            }
            if !any_remaining {
                return 0;
            }
            let ty = m.insts[u as usize].ty;
            if all_extract
                && !lanes.is_empty()
                && let TypeDef::Struct(name, fields) = &m.types[ty.0 as usize]
                && name.as_deref() != Some("dx.types.Handle")
            {
                return lanes
                    .iter()
                    .map(|&l| {
                        fields
                            .get(l as usize)
                            .map_or(1, |&fty| ty_slots(m, fty))
                    })
                    .sum();
            }
            ty_slots(m, ty)
        };

        const MAX_HOISTED_HANDLES_PER_PREHEADER: usize = 16;
        const MAX_HOISTED_SRV_LOADS_PER_PREHEADER: usize = 6;
        const MAX_HOISTED_CBV_LOADS_PER_PREHEADER: usize = 16;
        const MAX_CASCADED_F32_PER_PREHEADER: usize = 8;
        const LIVE_OUT_BUDGET: usize = 48;
        let mut hoisted_handles_per_target = vec![0usize; self.blocks.len()];
        let mut hoisted_loads_per_target = vec![0usize; self.blocks.len()];
        let mut hoisted_cbvs_per_target = vec![0usize; self.blocks.len()];
        let mut cascaded_f32_per_target = vec![0usize; self.blocks.len()];
        let mut live_out_map: Vec<HashMap<u32, usize>> = vec![HashMap::new(); self.blocks.len()];
        let mut live_out_total = vec![0usize; self.blocks.len()];
        let mut moved = vec![false; n_insts];
        let mut any_changed = false;

        for (root, root_b, kind) in loop_roots {
            if moved[root as usize] {
                continue;
            }
            // Collect the backward slice of in-cycle hoistable instructions feeding `root`.
            let mut slice: Vec<u32> = Vec::new();
            let mut in_slice: std::collections::HashSet<u32> = Default::default();
            let mut work = vec![root];
            in_slice.insert(root);
            let mut ok = true;
            let mut req_dom = 0usize;
            while ok && let Some(i) = work.pop() {
                slice.push(i);
                let ib = def_block[i as usize];
                for_each_operand(&self.insts[i as usize].op, |v| {
                    if !ok {
                        return;
                    }
                    if let V::Inst(u) = v {
                        let db = def_block[u as usize];
                        if db == usize::MAX || !tree.dominates(db, ib) {
                            ok = false;
                            return;
                        }
                        if on_cycle[db] {
                            if is_phi[u as usize]
                                || classify_inst(self, u) == InstHoistClass::Forbidden
                            {
                                ok = false;
                                return;
                            }
                            if in_slice.insert(u) {
                                work.push(u);
                            }
                        } else if dom_depth[db] > dom_depth[req_dom] {
                            req_dom = db;
                        }
                    }
                });
            }
            if !ok || on_cycle[req_dom] {
                continue;
            }
            // Find the nearest non-cycle dominator of `root_b` dominated by `req_dom`.
            let mut target = tree.idom[root_b];
            while target != req_dom && on_cycle[target] {
                target = tree.idom[target];
            }
            if on_cycle[target] || !tree.dominates(req_dom, target) {
                continue;
            }
            if kind == RootKind::Handle
                && hoisted_handles_per_target[target] >= MAX_HOISTED_HANDLES_PER_PREHEADER
            {
                continue;
            }

            // D2 per-instruction slice verification: EVERY unmoved instruction in
            // `slice` must independently satisfy dominance, move legality, zero-speculation
            // (`must_exec_uncond(target, def_block[i])` for `HeapCbv`), and preheader caps!
            let mut slice_cbvs = 0usize;
            let mut slice_srvs = 0usize;
            let mut slice_ok = true;
            for &i in &slice {
                if moved[i as usize] {
                    continue;
                }
                let ib = def_block[i as usize];
                if !tree.dominates(target, ib) {
                    slice_ok = false;
                    break;
                }
                match classify_inst(self, i) {
                    InstHoistClass::Forbidden => {
                        slice_ok = false;
                        break;
                    }
                    InstHoistClass::HeapCbv => {
                        if !must_exec_uncond(self, target, ib) {
                            slice_ok = false;
                            break;
                        }
                        slice_cbvs += 1;
                    }
                    InstHoistClass::RootCbvOrDim => {
                        slice_cbvs += 1;
                    }
                    InstHoistClass::SrvLoad => {
                        slice_srvs += 1;
                    }
                    InstHoistClass::Handle | InstHoistClass::Pure => {}
                }
            }
            if !slice_ok
                || hoisted_cbvs_per_target[target] + slice_cbvs
                    > MAX_HOISTED_CBV_LOADS_PER_PREHEADER
                || hoisted_loads_per_target[target] + slice_srvs
                    > MAX_HOISTED_SRV_LOADS_PER_PREHEADER
            {
                continue;
            }

            // Unified `LIVE_OUT_BUDGET` check: charge unique new 32-bit live-out slots
            // and credit any already-hoisted operands in `target` whose last cycle use
            // is absorbed by this slice.
            let mut added_slots = 0usize;
            let mut new_costs: Vec<(u32, usize)> = Vec::new();
            for &i in &slice {
                if !moved[i as usize] {
                    let c = live_out_cost(self, i, &moved, &in_slice);
                    if c > 0 {
                        added_slots += c;
                        new_costs.push((i, c));
                    }
                }
            }
            let mut affected_existing: std::collections::HashSet<u32> = Default::default();
            for &i in &slice {
                if !moved[i as usize] {
                    for_each_operand(&self.insts[i as usize].op, |v| {
                        if let V::Inst(u) = v
                            && live_out_map[target].contains_key(&u)
                        {
                            affected_existing.insert(u);
                        }
                    });
                }
            }
            let mut freed_slots = 0usize;
            let mut updated_existing: Vec<(u32, usize)> = Vec::new();
            for u in affected_existing {
                let old_c = live_out_map[target][&u];
                let new_c = live_out_cost(self, u, &moved, &in_slice);
                freed_slots += old_c.saturating_sub(new_c);
                updated_existing.push((u, new_c));
            }
            let projected_total = live_out_total[target]
                .saturating_add(added_slots)
                .saturating_sub(freed_slots);
            if projected_total > LIVE_OUT_BUDGET {
                continue;
            }

            // Order slice in dominance / original program order so defs precede uses.
            slice.sort_by_key(|&i| (tree.number[def_block[i as usize]], pos_in_blk[i as usize]));
            for i in slice {
                if !moved[i as usize] {
                    moved[i as usize] = true;
                    self.blocks[target].body.push(i);
                    def_block[i as usize] = target;
                    any_changed = true;
                }
            }
            hoisted_cbvs_per_target[target] += slice_cbvs;
            hoisted_loads_per_target[target] += slice_srvs;
            if kind == RootKind::Handle {
                hoisted_handles_per_target[target] += 1;
            }
            for (u, new_c) in updated_existing {
                if new_c == 0 {
                    live_out_map[target].remove(&u);
                } else {
                    live_out_map[target].insert(u, new_c);
                }
            }
            for (u, c) in new_costs {
                live_out_map[target].insert(u, c);
            }
            live_out_total[target] = projected_total;

            if matches!(kind, RootKind::SrvLoad | RootKind::CbvOrDim | RootKind::HeapCbv) {
                // Cascade pure in-cycle bit/offset decode consumers (`Extract`, safe `Cast`,
                // int `Cmp`, safe pure integer binops) plus bit-exact IEEE-754 `f32`
                // `Add/Sub/Mul`/`FMad`/`Select` (preserving original flags; capped
                // per preheader to protect SM VGPR occupancy) whose operands all
                // dominate `target`.
                let mut fwd: Vec<u32> = vec![root];
                let mut cascaded = 0usize;
                while let Some(def) = fwd.pop() {
                    if cascaded >= 12 {
                        break;
                    }
                    for &u in &cycle_users[def as usize] {
                        if cascaded >= 12 {
                            break;
                        }
                        if moved[u as usize] || is_phi[u as usize] {
                            continue;
                        }
                        let db = def_block[u as usize];
                        if db == usize::MAX || !on_cycle[db] || !tree.dominates(target, db) {
                            continue;
                        }
                        let inst = &self.insts[u as usize];
                        let mut is_f32_cascade = false;
                        let cascade_ok = match &inst.op {
                            Op::Extract(..) => true,
                            Op::Cast(cast, _) => matches!(
                                cast,
                                Cast::Trunc
                                    | Cast::ZExt
                                    | Cast::SExt
                                    | Cast::Bitcast
                                    | Cast::UiToFp
                                    | Cast::SiToFp
                            ),
                            Op::Cmp(p, ..) => *p >= 32,
                            Op::Select(..) => {
                                is_f32_cascade = self.types[inst.ty.0 as usize] == TypeDef::Float;
                                true
                            }
                            Op::Bin(op, _, rhs) => {
                                if let Some(bits) = self.int_bits(inst.ty) {
                                    match op {
                                        Bin::Add
                                        | Bin::Sub
                                        | Bin::Mul
                                        | Bin::And
                                        | Bin::Or
                                        | Bin::Xor => true,
                                        Bin::Shl | Bin::LShr | Bin::AShr => {
                                            is_safe_shift_amt(self, *rhs, bits)
                                        }
                                        Bin::UDiv | Bin::SDiv | Bin::URem => false,
                                    }
                                } else if self.types[inst.ty.0 as usize] == TypeDef::Float
                                    && matches!(op, Bin::Add | Bin::Sub | Bin::Mul)
                                {
                                    is_f32_cascade = true;
                                    true
                                } else {
                                    false
                                }
                            }
                            Op::Call(f, args) => {
                                // `dx.op.tertiary.f32(46 /* FMad */, a, b, c)` — bit-exact IEEE-754.
                                if self.funcs[*f as usize].name == "dx.op.tertiary.f32"
                                    && args.len() == 4
                                    && self.int_k(args[0]) == Some((32, 46))
                                {
                                    is_f32_cascade = true;
                                    true
                                } else {
                                    false
                                }
                            }
                            _ => false,
                        };
                        if !cascade_ok {
                            continue;
                        }
                        if is_f32_cascade
                            && cascaded_f32_per_target[target] >= MAX_CASCADED_F32_PER_PREHEADER
                        {
                            continue;
                        }
                        let mut ops_ready = true;
                        for_each_operand(&inst.op, |v| {
                            if let V::Inst(op_u) = v {
                                let odb = def_block[op_u as usize];
                                if odb == usize::MAX
                                    || on_cycle[odb]
                                    || !tree.dominates(odb, target)
                                {
                                    ops_ready = false;
                                }
                            }
                        });
                        if !ops_ready {
                            continue;
                        }
                        // Check `LIVE_OUT_BUDGET` delta before cascading `u`.
                        let mut one_set: std::collections::HashSet<u32> = Default::default();
                        one_set.insert(u);
                        let add_u = live_out_cost(self, u, &moved, &one_set);
                        let mut aff: std::collections::HashSet<u32> = Default::default();
                        for_each_operand(&inst.op, |v| {
                            if let V::Inst(op_u) = v
                                && live_out_map[target].contains_key(&op_u)
                            {
                                aff.insert(op_u);
                            }
                        });
                        let mut free_u = 0usize;
                        let mut upd_u: Vec<(u32, usize)> = Vec::new();
                        for op_u in aff {
                            let old_c = live_out_map[target][&op_u];
                            let new_c = live_out_cost(self, op_u, &moved, &one_set);
                            free_u += old_c.saturating_sub(new_c);
                            upd_u.push((op_u, new_c));
                        }
                        let proj = live_out_total[target]
                            .saturating_add(add_u)
                            .saturating_sub(free_u);
                        if proj > LIVE_OUT_BUDGET {
                            continue;
                        }
                        moved[u as usize] = true;
                        self.blocks[target].body.push(u);
                        def_block[u as usize] = target;
                        cascaded += 1;
                        if is_f32_cascade {
                            cascaded_f32_per_target[target] += 1;
                        }
                        for (op_u, new_c) in upd_u {
                            if new_c == 0 {
                                live_out_map[target].remove(&op_u);
                            } else {
                                live_out_map[target].insert(op_u, new_c);
                            }
                        }
                        if add_u > 0 {
                            live_out_map[target].insert(u, add_u);
                        }
                        live_out_total[target] = proj;
                        fwd.push(u);
                    }
                }
            }
        }
        if any_changed {
            for &b in &tree.order {
                if on_cycle[b] {
                    self.blocks[b].body.retain(|&i| !moved[i as usize]);
                }
            }
        }
        any_changed
    }

    /// Fuses consecutive same-condition guarded diamonds:
    /// - 2-way: `if (c) { T1 } ; mid ; if (c) { T2 }` -> `if (c) { T1; T2 }`
    /// - 3-way: `if (c1) { T1 } else if (c2) { M1 } ; mid ; if (c1) { T2 } else if (c2) { M2 }`
    ///   -> `if (c1) { T1; T2 } else if (c2) { M1; M2 }`
    ///
    /// Eliminates back-to-back branches/joins across dynamic `ResourceHeap` buffer
    /// loads and exposes adjacent scalar `rawBufferLoad` / `cbufferLoadLegacy` calls
    /// to CSE and [`Self::coalesce_raw_buffer_loads`].
    fn fuse_guarded_diamonds(&mut self) -> bool {
        if self.blocks.len() < 4 {
            return false;
        }
        let effects = self.effects();
        let reached = self.reached();
        let n_blocks = self.blocks.len();
        let mut preds: Vec<Vec<usize>> = vec![Vec::new(); n_blocks];
        for (b, &r) in reached.iter().enumerate() {
            if !r {
                continue;
            }
            for &s in successors(self.blocks[b].term).iter() {
                preds[s].push(b);
            }
        }
        let arm_safe = |m: &Self, b: usize| -> bool {
            m.blocks[b].phis.is_empty()
                && m.blocks[b].body.iter().all(|&i| match &m.insts[i as usize].op {
                    Op::VolatileLoad(..) => false,
                    Op::Call(f, _) => {
                        if effects[*f as usize] == Effect::Lanes {
                            return false;
                        }
                        let name = m.funcs[*f as usize].name.as_str();
                        name != "dx.op.barrier"
                            && name != "dx.op.discard"
                            && (!name.starts_with("dx.op.rayQuery_")
                                || name.starts_with("dx.op.rayQuery_State"))
                            && name != "dx.op.allocateRayQuery"
                    }
                    _ => true,
                })
        };
        let is_pure_movable = |m: &Self, i: u32| -> bool {
            let inst = &m.insts[i as usize];
            match &inst.op {
                Op::Bin(op, ..) => !matches!(op, Bin::UDiv | Bin::SDiv | Bin::URem),
                Op::Cast(..) | Op::Cmp(..) | Op::Select(..) | Op::Extract(..) | Op::Gep(..) => true,
                Op::Call(..) => m.class(&effects, i) == Effect::Pure,
                _ => false,
            }
        };
        let has_exact_preds_2 = |ps: &[usize], x: usize, y: usize| -> bool {
            ps.len() == 2 && ((ps[0] == x && ps[1] == y) || (ps[0] == y && ps[1] == x))
        };
        let has_exact_preds_3 = |ps: &[usize], x: usize, y: usize, z: usize| -> bool {
            ps.len() == 3 && ps.contains(&x) && ps.contains(&y) && ps.contains(&z)
        };
        const MAX_FUSED_ARM_LEN: usize = 160;

        let mut any_changed = false;
        let mut dead = vec![false; n_blocks];
        for a in 0..n_blocks {
            if !reached[a] || dead[a] {
                continue;
            }
            // Repeatedly fuse chains of consecutive diamonds starting at `a`.
            loop {
                // Try 2-way shape: `a: CondBr(c, t1, j1)`, `t1: Br(j1)`,
                // `j1: CondBr(c, t2, j2)`, `t2: Br(j2)`.
                let fused_2way = if let Some(Term::CondBr(c, t1, j1)) = self.blocks[a].term
                    && matches!(c, V::Inst(_))
                    && t1 != j1
                    && t1 != a
                    && j1 != a
                    && !dead[t1]
                    && !dead[j1]
                    && preds[t1].len() == 1
                    && preds[t1][0] == a
                    && matches!(self.blocks[t1].term, Some(Term::Br(x)) if x == j1)
                    && has_exact_preds_2(&preds[j1], a, t1)
                    && let Some(Term::CondBr(c2, t2, j2)) = self.blocks[j1].term
                    && c2 == c
                    && t2 != j2
                    && t2 != a
                    && t2 != t1
                    && t2 != j1
                    && j2 != a
                    && j2 != t1
                    && j2 != j1
                    && !dead[t2]
                    && !dead[j2]
                    && preds[t2].len() == 1
                    && preds[t2][0] == j1
                    && matches!(self.blocks[t2].term, Some(Term::Br(x)) if x == j2)
                    && has_exact_preds_2(&preds[j2], j1, t2)
                    && self.blocks[t1].body.len() + self.blocks[t2].body.len() <= MAX_FUSED_ARM_LEN
                    && arm_safe(self, t1)
                    && arm_safe(self, t2)
                {
                    let mut j1_phi_map: HashMap<u32, (V, V)> = HashMap::new();
                    let mut phi_ok = true;
                    for &p in &self.blocks[j1].phis {
                        if let Op::Phi(inc) = &self.insts[p as usize].op
                            && let (Some(&(vt, _)), Some(&(vd, _))) = (
                                inc.iter().find(|&&(_, from)| from == t1),
                                inc.iter().find(|&&(_, from)| from == a),
                            )
                        {
                            j1_phi_map.insert(p, (vt, vd));
                        } else {
                            phi_ok = false;
                            break;
                        }
                    }
                    let mut hoist = Vec::new();
                    let mut sink = Vec::new();
                    let mut sunk_set: std::collections::HashSet<u32> = Default::default();
                    let mut body_ok = phi_ok;
                    if body_ok {
                        for &id in &self.blocks[j1].body {
                            if !is_pure_movable(self, id) {
                                body_ok = false;
                                break;
                            }
                            let mut depends_j1 = false;
                            for_each_operand(&self.insts[id as usize].op, |v| {
                                if let V::Inst(u) = v
                                    && (j1_phi_map.contains_key(&u) || sunk_set.contains(&u))
                                {
                                    depends_j1 = true;
                                }
                            });
                            if depends_j1 {
                                sunk_set.insert(id);
                                sink.push(id);
                            } else {
                                hoist.push(id);
                            }
                        }
                    }
                    // Reject if `t2` or `j2.phis` reads anything sunk from `j1.body`.
                    if body_ok && !sunk_set.is_empty() {
                        for &id in self.blocks[t2].body.iter().chain(&self.blocks[j2].phis) {
                            for_each_operand(&self.insts[id as usize].op, |v| {
                                if let V::Inst(u) = v && sunk_set.contains(&u) {
                                    body_ok = false;
                                }
                            });
                            if !body_ok {
                                break;
                            }
                        }
                    }
                    if body_ok {
                        let t2_body = std::mem::take(&mut self.blocks[t2].body);
                        for &id in &t2_body {
                            map_operands(&mut self.insts[id as usize].op, |v| match v {
                                V::Inst(u) => j1_phi_map.get(&u).map_or(v, |&(vt, _)| vt),
                                _ => v,
                            });
                        }
                        self.blocks[a].body.extend_from_slice(&hoist);
                        self.blocks[a].term = Some(Term::CondBr(c, t1, j2));
                        self.blocks[t1].body.extend(t2_body);
                        self.blocks[t1].term = Some(Term::Br(j2));
                        for &p in &self.blocks[j2].phis {
                            if let Op::Phi(inc) = &mut self.insts[p as usize].op {
                                for (val, from) in inc.iter_mut() {
                                    if *from == t2 {
                                        *from = t1;
                                        if let V::Inst(u) = *val
                                            && let Some(&(vt, _)) = j1_phi_map.get(&u)
                                        {
                                            *val = vt;
                                        }
                                    } else if *from == j1 {
                                        *from = a;
                                        if let V::Inst(u) = *val
                                            && let Some(&(_, vd)) = j1_phi_map.get(&u)
                                        {
                                            *val = vd;
                                        }
                                    }
                                }
                            }
                        }
                        let j1_phis = std::mem::take(&mut self.blocks[j1].phis);
                        let old_j2_phis = std::mem::take(&mut self.blocks[j2].phis);
                        self.blocks[j2].phis.extend(j1_phis);
                        self.blocks[j2].phis.extend(old_j2_phis);
                        if !sink.is_empty() {
                            let old_j2_body = std::mem::take(&mut self.blocks[j2].body);
                            self.blocks[j2].body.extend(sink);
                            self.blocks[j2].body.extend(old_j2_body);
                        }
                        self.blocks[j1].body.clear();
                        self.blocks[j1].term = None;
                        self.blocks[t2].term = None;
                        dead[j1] = true;
                        dead[t2] = true;
                        preds[j1].clear();
                        preds[t2].clear();
                        preds[j2] = vec![a, t1];
                        any_changed = true;
                        true
                    } else {
                        false
                    }
                } else {
                    false
                };
                if fused_2way {
                    continue;
                }

                // Try 3-way `else if` shape:
                // `a: CondBr(c1, t1, k1)`, `t1: Br(j1)`, `k1: CondBr(c2, m1, j1)`, `m1: Br(j1)`
                // followed by `j1: CondBr(c1, t2, k2)`, `t2: Br(j2)`,
                // `k2: CondBr(c2, m2, j2)`, `m2: Br(j2)`.
                let fused_3way = if let Some(Term::CondBr(c1, t1, k1)) = self.blocks[a].term
                    && matches!(c1, V::Inst(_))
                    && t1 != k1
                    && t1 != a
                    && k1 != a
                    && !dead[t1]
                    && !dead[k1]
                    && preds[t1].len() == 1
                    && preds[t1][0] == a
                    && preds[k1].len() == 1
                    && preds[k1][0] == a
                    && self.blocks[k1].phis.is_empty()
                    && self.blocks[k1].body.is_empty()
                    && let Some(Term::CondBr(c2, m1, j1)) = self.blocks[k1].term
                    && matches!(c2, V::Inst(_))
                    && m1 != j1
                    && m1 != a
                    && m1 != t1
                    && m1 != k1
                    && j1 != a
                    && j1 != t1
                    && j1 != k1
                    && !dead[m1]
                    && !dead[j1]
                    && preds[m1].len() == 1
                    && preds[m1][0] == k1
                    && matches!(self.blocks[t1].term, Some(Term::Br(x)) if x == j1)
                    && matches!(self.blocks[m1].term, Some(Term::Br(x)) if x == j1)
                    && has_exact_preds_3(&preds[j1], t1, m1, k1)
                    && let Some(Term::CondBr(c1b, t2, k2)) = self.blocks[j1].term
                    && c1b == c1
                    && t2 != k2
                    && !dead[t2]
                    && !dead[k2]
                    && preds[t2].len() == 1
                    && preds[t2][0] == j1
                    && preds[k2].len() == 1
                    && preds[k2][0] == j1
                    && self.blocks[k2].phis.is_empty()
                    && self.blocks[k2].body.is_empty()
                    && let Some(Term::CondBr(c2b, m2, j2)) = self.blocks[k2].term
                    && c2b == c2
                    && m2 != j2
                    && !dead[m2]
                    && !dead[j2]
                    && preds[m2].len() == 1
                    && preds[m2][0] == k2
                    && matches!(self.blocks[t2].term, Some(Term::Br(x)) if x == j2)
                    && matches!(self.blocks[m2].term, Some(Term::Br(x)) if x == j2)
                    && has_exact_preds_3(&preds[j2], t2, m2, k2)
                    && {
                        let nine = [a, t1, k1, m1, j1, t2, k2, m2, j2];
                        let mut distinct = true;
                        for x in 0..nine.len() {
                            for y in (x + 1)..nine.len() {
                                if nine[x] == nine[y] {
                                    distinct = false;
                                }
                            }
                        }
                        distinct
                    }
                    && self.blocks[t1].body.len() + self.blocks[t2].body.len() <= MAX_FUSED_ARM_LEN
                    && self.blocks[m1].body.len() + self.blocks[m2].body.len() <= MAX_FUSED_ARM_LEN
                    && arm_safe(self, t1)
                    && arm_safe(self, m1)
                    && arm_safe(self, t2)
                    && arm_safe(self, m2)
                {
                    let mut j1_phi_map: HashMap<u32, (V, V, V)> = HashMap::new();
                    let mut phi_ok = true;
                    for &p in &self.blocks[j1].phis {
                        if let Op::Phi(inc) = &self.insts[p as usize].op
                            && let (Some(&(vt, _)), Some(&(vm, _)), Some(&(vd, _))) = (
                                inc.iter().find(|&&(_, from)| from == t1),
                                inc.iter().find(|&&(_, from)| from == m1),
                                inc.iter().find(|&&(_, from)| from == k1),
                            )
                        {
                            j1_phi_map.insert(p, (vt, vm, vd));
                        } else {
                            phi_ok = false;
                            break;
                        }
                    }
                    let mut hoist = Vec::new();
                    let mut sink = Vec::new();
                    let mut sunk_set: std::collections::HashSet<u32> = Default::default();
                    let mut body_ok = phi_ok;
                    if body_ok {
                        for &id in &self.blocks[j1].body {
                            if !is_pure_movable(self, id) {
                                body_ok = false;
                                break;
                            }
                            let mut depends_j1 = false;
                            for_each_operand(&self.insts[id as usize].op, |v| {
                                if let V::Inst(u) = v
                                    && (j1_phi_map.contains_key(&u) || sunk_set.contains(&u))
                                {
                                    depends_j1 = true;
                                }
                            });
                            if depends_j1 {
                                sunk_set.insert(id);
                                sink.push(id);
                            } else {
                                hoist.push(id);
                            }
                        }
                    }
                    if body_ok && !sunk_set.is_empty() {
                        for &id in self.blocks[t2]
                            .body
                            .iter()
                            .chain(&self.blocks[m2].body)
                            .chain(&self.blocks[j2].phis)
                        {
                            for_each_operand(&self.insts[id as usize].op, |v| {
                                if let V::Inst(u) = v && sunk_set.contains(&u) {
                                    body_ok = false;
                                }
                            });
                            if !body_ok {
                                break;
                            }
                        }
                    }
                    if body_ok {
                        let t2_body = std::mem::take(&mut self.blocks[t2].body);
                        for &id in &t2_body {
                            map_operands(&mut self.insts[id as usize].op, |v| match v {
                                V::Inst(u) => j1_phi_map.get(&u).map_or(v, |&(vt, _, _)| vt),
                                _ => v,
                            });
                        }
                        let m2_body = std::mem::take(&mut self.blocks[m2].body);
                        for &id in &m2_body {
                            map_operands(&mut self.insts[id as usize].op, |v| match v {
                                V::Inst(u) => j1_phi_map.get(&u).map_or(v, |&(_, vm, _)| vm),
                                _ => v,
                            });
                        }
                        self.blocks[a].body.extend_from_slice(&hoist);
                        self.blocks[k1].term = Some(Term::CondBr(c2, m1, j2));
                        self.blocks[t1].body.extend(t2_body);
                        self.blocks[t1].term = Some(Term::Br(j2));
                        self.blocks[m1].body.extend(m2_body);
                        self.blocks[m1].term = Some(Term::Br(j2));
                        for &p in &self.blocks[j2].phis {
                            if let Op::Phi(inc) = &mut self.insts[p as usize].op {
                                for (val, from) in inc.iter_mut() {
                                    if *from == t2 {
                                        *from = t1;
                                        if let V::Inst(u) = *val
                                            && let Some(&(vt, _, _)) = j1_phi_map.get(&u)
                                        {
                                            *val = vt;
                                        }
                                    } else if *from == m2 {
                                        *from = m1;
                                        if let V::Inst(u) = *val
                                            && let Some(&(_, vm, _)) = j1_phi_map.get(&u)
                                        {
                                            *val = vm;
                                        }
                                    } else if *from == k2 {
                                        *from = k1;
                                        if let V::Inst(u) = *val
                                            && let Some(&(_, _, vd)) = j1_phi_map.get(&u)
                                        {
                                            *val = vd;
                                        }
                                    }
                                }
                            }
                        }
                        let j1_phis = std::mem::take(&mut self.blocks[j1].phis);
                        let old_j2_phis = std::mem::take(&mut self.blocks[j2].phis);
                        self.blocks[j2].phis.extend(j1_phis);
                        self.blocks[j2].phis.extend(old_j2_phis);
                        if !sink.is_empty() {
                            let old_j2_body = std::mem::take(&mut self.blocks[j2].body);
                            self.blocks[j2].body.extend(sink);
                            self.blocks[j2].body.extend(old_j2_body);
                        }
                        self.blocks[j1].body.clear();
                        self.blocks[j1].term = None;
                        self.blocks[t2].term = None;
                        self.blocks[k2].term = None;
                        self.blocks[m2].term = None;
                        dead[j1] = true;
                        dead[t2] = true;
                        dead[k2] = true;
                        dead[m2] = true;
                        preds[j1].clear();
                        preds[t2].clear();
                        preds[k2].clear();
                        preds[m2].clear();
                        preds[j2] = vec![t1, m1, k1];
                        any_changed = true;
                        true
                    } else {
                        false
                    }
                } else {
                    false
                };
                if !fused_3way {
                    break;
                }
            }
        }
        any_changed
    }

    /// Conservative upper bound on the unsigned 32-bit runtime value of `v`.
    pub(crate) fn max_u32_bound(&self, v: V, depth: u32) -> u32 {
        let mut seen = [0u32; 8];
        let mut seen_len = 0usize;
        let mut budget = 64u32;
        self.max_u32_bound_impl(v, depth, &mut seen, &mut seen_len, &mut budget)
    }

    fn max_u32_bound_impl(
        &self,
        v: V,
        depth: u32,
        seen: &mut [u32; 8],
        seen_len: &mut usize,
        budget: &mut u32,
    ) -> u32 {
        if self.int_bits(self.type_of(v)) != Some(32) {
            return u32::MAX;
        }
        if let Some((32, k)) = self.int_k(v) {
            return k as u32;
        }
        if depth == 0 || *budget == 0 {
            return u32::MAX;
        }
        *budget -= 1;
        let V::Inst(i) = v else { return u32::MAX };
        let kb_max = !self.known_bits(v, depth.min(8)).0;
        let rec = match &self.insts[i as usize].op {
            Op::Bin(Bin::And, a, b) => self
                .max_u32_bound_impl(*a, depth - 1, seen, seen_len, budget)
                .min(self.max_u32_bound_impl(*b, depth - 1, seen, seen_len, budget)),
            Op::Bin(Bin::LShr, a, b) => {
                if let Some((_, s)) = self.int_k(*b)
                    && (1..32).contains(&s)
                {
                    self.max_u32_bound_impl(*a, depth - 1, seen, seen_len, budget) >> (s as u32)
                } else {
                    u32::MAX
                }
            }
            Op::Bin(Bin::Shl, a, b) => {
                if let Some((_, s)) = self.int_k(*b)
                    && (1..32).contains(&s)
                {
                    let ma = self.max_u32_bound_impl(*a, depth - 1, seen, seen_len, budget);
                    if ma <= (u32::MAX >> (s as u32)) {
                        ma << (s as u32)
                    } else {
                        u32::MAX
                    }
                } else {
                    u32::MAX
                }
            }
            Op::Bin(Bin::Mul, a, b) => self
                .max_u32_bound_impl(*a, depth - 1, seen, seen_len, budget)
                .saturating_mul(self.max_u32_bound_impl(*b, depth - 1, seen, seen_len, budget)),
            Op::Bin(Bin::Add | Bin::Or, a, b) => self
                .max_u32_bound_impl(*a, depth - 1, seen, seen_len, budget)
                .saturating_add(self.max_u32_bound_impl(*b, depth - 1, seen, seen_len, budget)),
            Op::Bin(Bin::Sub, a, b) => {
                // Only valid when `min(a) >= max(b)` so unsigned subtraction cannot underflow.
                let (_, oa) = self.known_bits(*a, depth.saturating_sub(1).min(8));
                let mb = self.max_u32_bound_impl(*b, depth - 1, seen, seen_len, budget);
                if oa >= mb {
                    let ma = self.max_u32_bound_impl(*a, depth - 1, seen, seen_len, budget);
                    let (_, ob) = self.known_bits(*b, depth.saturating_sub(1).min(8));
                    ma.saturating_sub(ob)
                } else {
                    u32::MAX
                }
            }
            Op::Bin(Bin::UDiv, a, b) => {
                if let Some((32, d)) = self.int_k(*b)
                    && d > 0
                {
                    self.max_u32_bound_impl(*a, depth - 1, seen, seen_len, budget) / (d as u32)
                } else {
                    u32::MAX
                }
            }
            Op::Bin(Bin::URem, _, b) => {
                if let Some((32, d)) = self.int_k(*b)
                    && d > 0
                {
                    (d as u32) - 1
                } else {
                    u32::MAX
                }
            }
            Op::Select(_, t, f) => self
                .max_u32_bound_impl(*t, depth - 1, seen, seen_len, budget)
                .max(self.max_u32_bound_impl(*f, depth - 1, seen, seen_len, budget)),
            Op::Phi(incoming) => {
                if incoming.is_empty() || *seen_len >= seen.len() || seen[..*seen_len].contains(&i) {
                    u32::MAX
                } else {
                    let pos = *seen_len;
                    seen[pos] = i;
                    *seen_len = pos + 1;
                    let mut m = 0u32;
                    for &(val, _) in incoming {
                        m = m.max(self.max_u32_bound_impl(val, depth - 1, seen, seen_len, budget));
                        if m == u32::MAX {
                            break;
                        }
                    }
                    *seen_len = pos;
                    m
                }
            }
            Op::Cast(Cast::ZExt, x) => match self.int_bits(self.type_of(*x)) {
                Some(bits) if bits < 32 => (1u32 << bits) - 1,
                _ => u32::MAX,
            },
            Op::Call(fn_id, args) => match self.funcs[*fn_id as usize].name.as_str() {
                "dx.op.legacyF32ToF16" => 0xFFFF,
                "dx.op.waveGetLaneIndex" => {
                    self.wave_size.filter(|&w| w > 0).map_or(127, |w| w - 1)
                }
                "dx.op.flattenedThreadIdInGroup.i32" => {
                    if let Some([x, y, z]) = self.threads
                        && let Some(n) = x.checked_mul(y).and_then(|xy| xy.checked_mul(z))
                        && n > 0
                    {
                        n - 1
                    } else {
                        u32::MAX
                    }
                }
                "dx.op.threadIdInGroup.i32" if args.len() == 2 => {
                    if let Some(t) = self.threads
                        && let Some((_, d)) = self.int_k(args[1])
                        && d < 3
                        && t[d as usize] > 0
                    {
                        t[d as usize] - 1
                    } else {
                        u32::MAX
                    }
                }
                "dx.op.unaryBits.i32"
                    if args.len() == 2 && self.int_k(args[0]).is_some_and(|(_, k)| k == 31) =>
                {
                    32
                }
                "dx.op.tertiary.i32"
                    if args.len() == 4
                        && self.int_k(args[0]).is_some_and(|(_, k)| k == 52) =>
                {
                    if let Some((_, w)) = self.int_k(args[1]) {
                        let w = (w as u32) & 31;
                        if w == 0 { 0 } else { (1u32 << w) - 1 }
                    } else {
                        u32::MAX
                    }
                }
                "dx.op.binary.i32" if args.len() == 3 => {
                    match self.int_k(args[0]).map(|(_, k)| k) {
                        Some(40) => self
                            .max_u32_bound_impl(args[1], depth - 1, seen, seen_len, budget)
                            .min(self.max_u32_bound_impl(args[2], depth - 1, seen, seen_len, budget)),
                        Some(39) => self
                            .max_u32_bound_impl(args[1], depth - 1, seen, seen_len, budget)
                            .max(self.max_u32_bound_impl(args[2], depth - 1, seen, seen_len, budget)),
                        Some(38) => {
                            // IMin(a, b): equals UMin(a, b) iff both operands are non-negative.
                            let ma = self.max_u32_bound_impl(args[1], depth - 1, seen, seen_len, budget);
                            let mb = self.max_u32_bound_impl(args[2], depth - 1, seen, seen_len, budget);
                            if ma <= i32::MAX as u32 && mb <= i32::MAX as u32 {
                                ma.min(mb)
                            } else {
                                u32::MAX
                            }
                        }
                        Some(37) => {
                            // IMax(a, b): equals UMax(a, b) iff both operands are non-negative.
                            let ma = self.max_u32_bound_impl(args[1], depth - 1, seen, seen_len, budget);
                            let mb = self.max_u32_bound_impl(args[2], depth - 1, seen, seen_len, budget);
                            if ma <= i32::MAX as u32 && mb <= i32::MAX as u32 {
                                ma.max(mb)
                            } else {
                                u32::MAX
                            }
                        }
                        _ => u32::MAX,
                    }
                }
                _ => u32::MAX,
            },
            _ => u32::MAX,
        };
        kb_max.min(rec)
    }

    /// Exact elision of synthetic `Tag::Counter` loop-limit tests when the
    /// loop's own natural exit condition mathematically guarantees strictly
    /// fewer than `cap` header entries (`max_header_entries < cap`).
    ///
    /// When `H` is entered at most `M < cap` times on every execution, the
    /// synthetic counter `c_phi` never exceeds `M - 1`, so `c_phi + 1 <= M < cap`
    /// holds everywhere in the loop body: every `Tag::Counter` `IULT(_, cap)` is
    /// identically `true` and every `IUGE(_, cap)` is identically `false`.
    /// Subsequent `merge` + `prune` + `drop_dead` removes the dead counter phi,
    /// increment, and abort edge, freeing 1 VGPR per loop and letting the GPU
    /// compiler unroll/pipeline bounded loops cleanly.
    fn elide_bounded_loop_counters(&mut self) -> bool {
        if self.blocks.is_empty() || self.tags.is_empty() {
            return false;
        }
        let v_true = self.bool(true);
        let v_false = self.bool(false);
        let tree = self.dominator_tree();
        let mut reached = vec![false; self.blocks.len()];
        for &b in &tree.order {
            reached[b] = true;
        }
        let mut def_block = vec![usize::MAX; self.insts.len()];
        for &b in &tree.order {
            for &id in self.blocks[b].phis.iter().chain(&self.blocks[b].body) {
                def_block[id as usize] = b;
            }
        }
        let dominates = |d: usize, mut q: usize| -> bool {
            if !reached[d] || !reached[q] {
                return false;
            }
            loop {
                if q == d {
                    return true;
                }
                if tree.idom[q] == q || tree.idom[q] == usize::MAX {
                    return false;
                }
                q = tree.idom[q];
            }
        };
        // Value `v` is loop-invariant wrt `body` if it is not an instruction
        // defined inside `body` (i.e. a constant/global/func, or an inst in a
        // block strictly dominating header `h`).
        let is_invariant = |v: V, h: usize| -> bool {
            match v {
                V::Inst(id) => {
                    let db = def_block[id as usize];
                    db != usize::MAX && db != h && dominates(db, h)
                }
                _ => true,
            }
        };

        // Signed `(min, max)` bounds for a 32-bit value, when provable.
        let signed_bounds = |v: V| -> Option<(i32, i32)> {
            if let Some((32, k)) = self.int_k(v) {
                let s = k as u32 as i32;
                return Some((s, s));
            }
            let hi = self.max_u32_bound(v, 12);
            if hi <= i32::MAX as u32 {
                let (_, lo) = self.known_bits(v, 12);
                Some((lo as i32, hi as i32))
            } else {
                None
            }
        };

        // True if `v` is a bitmask-shrinking update of `iv` (`iv` is a 32-bit phi),
        // such that whenever `iv != 0`, `popcount(v) < popcount(iv)` or
        // `v` shifts strictly closer to 0 (reaching 0 in <= 32 steps).
        let is_bitmask_shrink = |iv: V, mut v: V| -> bool {
            // Strip an optional `Select(_, shrunk, 0)` / `Select(_, 0, shrunk)`
            // or `And(shrunk, mask)` wrapper (can only clear additional bits).
            for _ in 0..3 {
                let V::Inst(id) = v else { return false };
                match &self.insts[id as usize].op {
                    Op::Select(_, t, f) if self.int_k(*f) == Some((32, 0)) => {
                        v = *t;
                        continue;
                    }
                    Op::Select(_, t, f) if self.int_k(*t) == Some((32, 0)) => {
                        v = *f;
                        continue;
                    }
                    _ => break,
                }
            }
            let is_sub_one = |x: V| -> bool {
                let V::Inst(id) = x else { return false };
                match self.insts[id as usize].op {
                    Op::Bin(Bin::Sub, a, b) => a == iv && self.int_k(b) == Some((32, 1)),
                    Op::Bin(Bin::Add, a, b) => {
                        (a == iv && self.int_k(b) == Some((32, u64::from(u32::MAX))))
                            || (b == iv && self.int_k(a) == Some((32, u64::from(u32::MAX))))
                    }
                    _ => false,
                }
            };
            let is_lowbit = |x: V| -> bool {
                // `1 << FirstbitLo(iv)` or `iv & (0 - iv)`
                let V::Inst(id) = x else { return false };
                match self.insts[id as usize].op {
                    Op::Bin(Bin::Shl, one, bit) if self.int_k(one) == Some((32, 1)) => {
                        let V::Inst(bid) = bit else { return false };
                        if let Op::Call(fn_id, args) = &self.insts[bid as usize].op {
                            self.funcs[*fn_id as usize].name == "dx.op.unaryBits.i32"
                                && args.len() == 2
                                && self.int_k(args[0]) == Some((32, 32))
                                && args[1] == iv
                        } else {
                            false
                        }
                    }
                    Op::Bin(Bin::And, a, b) => {
                        let is_neg = |n: V| -> bool {
                            let V::Inst(nid) = n else { return false };
                            matches!(
                                self.insts[nid as usize].op,
                                Op::Bin(Bin::Sub, z, y) if self.int_k(z) == Some((32, 0)) && y == iv
                            )
                        };
                        (a == iv && is_neg(b)) || (b == iv && is_neg(a))
                    }
                    _ => false,
                }
            };
            let is_not_lowbit = |x: V| -> bool {
                let V::Inst(id) = x else { return false };
                match self.insts[id as usize].op {
                    Op::Bin(Bin::Xor, a, b) => {
                        (is_lowbit(a) && self.int_k(b) == Some((32, u64::from(u32::MAX))))
                            || (is_lowbit(b) && self.int_k(a) == Some((32, u64::from(u32::MAX))))
                    }
                    _ => false,
                }
            };
            let check_core = |cand: V| -> bool {
                let V::Inst(id) = cand else { return false };
                match self.insts[id as usize].op {
                    Op::Bin(Bin::And, a, b) => {
                        (a == iv && (is_sub_one(b) || is_not_lowbit(b)))
                            || (b == iv && (is_sub_one(a) || is_not_lowbit(a)))
                    }
                    Op::Bin(Bin::Xor, a, b) => {
                        (a == iv && is_lowbit(b)) || (b == iv && is_lowbit(a))
                    }
                    Op::Bin(Bin::Sub, a, b) => a == iv && is_lowbit(b),
                    Op::Bin(Bin::LShr | Bin::Shl, a, b) => {
                        a == iv && self.int_k(b).is_some_and(|(bits, s)| bits == 32 && (1..32).contains(&s))
                    }
                    _ => false,
                }
            };
            if check_core(v) {
                return true;
            }
            if let V::Inst(id) = v
                && let Op::Bin(Bin::And, a, b) = self.insts[id as usize].op
            {
                return check_core(a) || check_core(b);
            }
            false
        };

        // Match constant-step additive update of `iv`: returns `Some((is_add, step))`
        // with `1 <= step <= 0x1000_0000`.
        let step_of = |iv: V, v: V| -> Option<(bool, u32)> {
            const MAX_STEP: u32 = 0x1000_0000;
            let V::Inst(id) = v else { return None };
            match self.insts[id as usize].op {
                Op::Bin(Bin::Add, a, b) => {
                    let k = if a == iv {
                        self.int_k(b).filter(|&(bits, _)| bits == 32)?.1 as u32
                    } else if b == iv {
                        self.int_k(a).filter(|&(bits, _)| bits == 32)?.1 as u32
                    } else {
                        return None;
                    };
                    if (1..=MAX_STEP).contains(&k) {
                        Some((true, k))
                    } else {
                        let neg = 0u32.wrapping_sub(k);
                        if (1..=MAX_STEP).contains(&neg) {
                            Some((false, neg))
                        } else {
                            None
                        }
                    }
                }
                Op::Bin(Bin::Sub, a, b) if a == iv => {
                    let k = self.int_k(b).filter(|&(bits, _)| bits == 32)?.1 as u32;
                    if (1..=MAX_STEP).contains(&k) {
                        Some((false, k))
                    } else {
                        None
                    }
                }
                _ => None,
            }
        };

        let mut repl: Vec<Option<V>> = vec![None; self.insts.len()];
        let mut any_changed = false;

        for &h in &tree.order {
            // Find a `Tag::Counter` phi in header `h`.
            let counter_phi = self.blocks[h].phis.iter().copied().find(|&p| {
                self.tags.get(&p) == Some(&Tag::Counter)
                    && matches!(self.insts[p as usize].op, Op::Phi(_))
            });
            let Some(c_phi_id) = counter_phi else {
                continue;
            };
            let Op::Phi(ref c_inc) = self.insts[c_phi_id as usize].op else {
                continue;
            };
            // Verify clean single-backedge counter shape: all forward edges carry 0,
            // exactly one backedge `(c_next, latch)` where `h` dominates `latch` and
            // `c_next = c_phi + 1`.
            let mut latch_opt: Option<usize> = None;
            let mut valid_counter = !c_inc.is_empty();
            for &(val, from) in c_inc {
                if !reached[from] {
                    continue;
                }
                if dominates(h, from) {
                    if latch_opt.is_some() {
                        valid_counter = false;
                        break;
                    }
                    let is_inc = matches!(
                        val,
                        V::Inst(nid) if matches!(
                            self.insts[nid as usize].op,
                            Op::Bin(Bin::Add, a, b)
                                if (a == V::Inst(c_phi_id) && self.int_k(b) == Some((32, 1)))
                                    || (b == V::Inst(c_phi_id) && self.int_k(a) == Some((32, 1)))
                        )
                    );
                    if !is_inc {
                        valid_counter = false;
                        break;
                    }
                    latch_opt = Some(from);
                } else if self.int_k(val) != Some((32, 0)) {
                    valid_counter = false;
                    break;
                }
            }
            let Some(latch) = latch_opt else {
                continue;
            };
            if !valid_counter {
                continue;
            }
            // Build natural loop body of backedge `latch -> h` and ensure every
            // block in `body` is dominated by `h` (no irreducible second entry).
            let mut in_body = vec![false; self.blocks.len()];
            let mut body_blocks = vec![h];
            in_body[h] = true;
            if !in_body[latch] {
                in_body[latch] = true;
                body_blocks.push(latch);
            }
            let mut wi = 1usize;
            let mut reducible = true;
            while wi < body_blocks.len() {
                let b = body_blocks[wi];
                wi += 1;
                for &pred in &tree.preds[b] {
                    if !reached[pred] {
                        continue;
                    }
                    if !dominates(h, pred) {
                        reducible = false;
                        break;
                    }
                    if !in_body[pred] {
                        in_body[pred] = true;
                        body_blocks.push(pred);
                    }
                }
                if !reducible {
                    break;
                }
            }
            if !reducible {
                continue;
            }
            // Also verify `h` has no OTHER backedge from inside `body` besides `latch`.
            if tree.preds[h].iter().any(|&p| in_body[p] && p != latch) {
                continue;
            }

            // Collect all `Tag::Counter` comparisons (`IULT`/`IUGE` of `c_phi + 1` vs const `cap`)
            // inside `body`, and take the smallest `cap` they enforce.
            let mut counter_cmps: Vec<(u32, u8, u32)> = Vec::new();
            let mut min_cap = u32::MAX;
            for &b in &body_blocks {
                for &id in &self.blocks[b].body {
                    if self.tags.get(&id) != Some(&Tag::Counter) {
                        continue;
                    }
                    let Op::Cmp(p, lhs, rhs) = self.insts[id as usize].op else {
                        continue;
                    };
                    if !matches!(p, pred::IULT | pred::IUGE) {
                        continue;
                    }
                    let V::Inst(lhs_id) = lhs else { continue };
                    let is_c_next = matches!(
                        self.insts[lhs_id as usize].op,
                        Op::Bin(Bin::Add, a, b)
                            if (a == V::Inst(c_phi_id) && self.int_k(b) == Some((32, 1)))
                                || (b == V::Inst(c_phi_id) && self.int_k(a) == Some((32, 1)))
                    );
                    if !is_c_next {
                        continue;
                    }
                    let Some((32, cap_u64)) = self.int_k(rhs) else {
                        continue;
                    };
                    let cap = cap_u64 as u32;
                    if cap < 2 {
                        continue;
                    }
                    min_cap = min_cap.min(cap);
                    counter_cmps.push((id, p, cap));
                }
            }
            if counter_cmps.is_empty() {
                continue;
            }

            // Collect candidate non-counter 32-bit induction phis in `h`.
            struct IvInfo {
                phi: V,
                next: V,
                inits: Vec<V>,
            }
            let mut ivs: Vec<IvInfo> = Vec::new();
            for &p_id in &self.blocks[h].phis {
                if p_id == c_phi_id || self.int_bits(self.insts[p_id as usize].ty) != Some(32) {
                    continue;
                }
                let Op::Phi(ref inc) = self.insts[p_id as usize].op else {
                    continue;
                };
                let mut next_opt: Option<V> = None;
                let mut inits: Vec<V> = Vec::new();
                for &(val, from) in inc {
                    if !reached[from] {
                        continue;
                    }
                    if from == latch {
                        next_opt = Some(val);
                    } else if !in_body[from] {
                        inits.push(val);
                    }
                }
                if let Some(next) = next_opt
                    && !inits.is_empty()
                {
                    ivs.push(IvInfo {
                        phi: V::Inst(p_id),
                        next,
                        inits,
                    });
                }
            }
            if ivs.is_empty() {
                continue;
            }

            // Collect all non-counter comparison clauses `Cmp(p, lhs, rhs)` that
            // MUST hold true on every iteration that takes backedge `latch -> h`
            // (extracted from blocks in `body` that dominate `latch` and branch out of `body`).
            let mut stay_cmps: Vec<(u8, V, V)> = Vec::new();
            let mut work_conds: Vec<(V, bool)> = Vec::new();
            for &b in &body_blocks {
                if !dominates(b, latch) {
                    continue;
                }
                let Some(Term::CondBr(cond, t, f)) = self.blocks[b].term else {
                    continue;
                };
                let t_in = in_body[t];
                let f_in = in_body[f];
                if t_in == f_in {
                    continue;
                }
                work_conds.push((cond, t_in));
            }
            let mut cond_steps = 0u32;
            while let Some((cv, req)) = work_conds.pop() {
                if cond_steps >= 32 {
                    break;
                }
                cond_steps += 1;
                let V::Inst(cid) = cv else { continue };
                if self.tags.get(&cid) == Some(&Tag::Counter) {
                    continue;
                }
                match self.insts[cid as usize].op {
                    Op::Bin(Bin::And, a, b) if req => {
                        work_conds.push((a, true));
                        work_conds.push((b, true));
                    }
                    Op::Bin(Bin::Or, a, b) if !req => {
                        work_conds.push((a, false));
                        work_conds.push((b, false));
                    }
                    Op::Bin(Bin::Xor, a, b) => {
                        if self.int_k(b).is_some_and(|(bits, k)| bits == 1 && k != 0) {
                            work_conds.push((a, !req));
                        } else if self.int_k(a).is_some_and(|(bits, k)| bits == 1 && k != 0) {
                            work_conds.push((b, !req));
                        }
                    }
                    Op::Cmp(p, a, b) if self.int_bits(self.type_of(a)) == Some(32) => {
                        let eff_p = if req { p } else { opposite(p) };
                        stay_cmps.push((eff_p, a, b));
                    }
                    _ => {}
                }
            }

            // Try to prove an exact upper bound `max_entries < min_cap` from any
            // `(iv, stay_cmp)` pair.
            let mut proven_max_entries: Option<u64> = None;
            'prove: for &(raw_p, raw_a, raw_b) in &stay_cmps {
                for iv in &ivs {
                    // Normalize so `tested` (`iv.phi` or `iv.next`) is on the LHS.
                    let (p, tested_is_next, rhs) = if raw_a == iv.phi {
                        (raw_p, false, raw_b)
                    } else if raw_a == iv.next {
                        (raw_p, true, raw_b)
                    } else if raw_b == iv.phi {
                        (swap_pred(raw_p), false, raw_a)
                    } else if raw_b == iv.next {
                        (swap_pred(raw_p), true, raw_a)
                    } else {
                        continue;
                    };

                    // Rule 1: Bitmask-clearing loop (`<= 32` backedges -> `<= 33` entries).
                    if matches!(p, pred::NE | pred::IUGT)
                        && self.int_k(rhs) == Some((32, 0))
                        && is_bitmask_shrink(iv.phi, iv.next)
                    {
                        proven_max_entries = Some(33);
                        break 'prove;
                    }

                    // Rules 2-5 require a loop-invariant `rhs` and constant-step `iv.next`.
                    if !is_invariant(rhs, h) {
                        continue;
                    }
                    let Some((is_add, step)) = step_of(iv.phi, iv.next) else {
                        continue;
                    };
                    let step64 = u64::from(step);

                    // Compute unsigned init range `[min_init, max_init]`.
                    let mut min_init = u32::MAX;
                    let mut max_init = 0u32;
                    for &init in &iv.inits {
                        let (_, o) = self.known_bits(init, 12);
                        min_init = min_init.min(o);
                        max_init = max_init.max(self.max_u32_bound(init, 12));
                    }

                    // Rule 2: Monotonic unsigned up-counter (`iv + step`).
                    if is_add {
                        let bound_max = self.max_u32_bound(rhs, 12);
                        let (_, bound_min) = self.known_bits(rhs, 12);
                        let init_no_wrap = !tested_is_next || max_init <= u32::MAX - step;
                        if init_no_wrap && bound_max <= u32::MAX - step {
                            let max_back = match p {
                                pred::IULT => {
                                    let span = u64::from(bound_max.saturating_sub(min_init));
                                    Some(span.div_ceil(step64))
                                }
                                pred::IULE => {
                                    let span = u64::from(bound_max.saturating_sub(min_init));
                                    Some(span / step64 + 1)
                                }
                                pred::NE if step == 1 && max_init <= bound_min => {
                                    Some(u64::from(bound_max.saturating_sub(min_init)))
                                }
                                _ => None,
                            };
                            if let Some(mb) = max_back
                                && mb + 1 < u64::from(min_cap)
                            {
                                proven_max_entries = Some(mb + 1);
                                break 'prove;
                            }
                        }
                    }

                    // Rule 3: Monotonic unsigned down-counter (`iv - step`).
                    if !is_add && max_init < u32::MAX {
                        let (_, bound_min) = self.known_bits(rhs, 12);
                        let init_ok = !tested_is_next || min_init >= step;
                        let max_back = if init_ok {
                            match p {
                                pred::NE if self.int_k(rhs) == Some((32, 0)) && step == 1 => {
                                    Some(u64::from(max_init))
                                }
                                pred::IUGT if step == 1 || bound_min >= step - 1 => {
                                    let span = u64::from(max_init.saturating_sub(bound_min));
                                    Some(span.div_ceil(step64))
                                }
                                pred::IUGE if bound_min >= step => {
                                    let span = u64::from(max_init.saturating_sub(bound_min));
                                    Some(span / step64 + 1)
                                }
                                _ => None,
                            }
                        } else {
                            None
                        };
                        if let Some(mb) = max_back
                            && mb + 1 < u64::from(min_cap)
                        {
                            proven_max_entries = Some(mb + 1);
                            break 'prove;
                        }
                    }

                    // Rules 4 & 5: Signed up/down counter.
                    let mut init_smin = i32::MAX;
                    let mut init_smax = i32::MIN;
                    let mut all_signed = true;
                    for &init in &iv.inits {
                        if let Some((lo, hi)) = signed_bounds(init) {
                            init_smin = init_smin.min(lo);
                            init_smax = init_smax.max(hi);
                        } else {
                            all_signed = false;
                            break;
                        }
                    }
                    if all_signed && let Some((bound_smin, bound_smax)) = signed_bounds(rhs) {
                        if is_add {
                            let no_ovf = i64::from(bound_smax) + i64::from(step) <= i64::from(i32::MAX)
                                && (!tested_is_next
                                    || i64::from(init_smax) + i64::from(step) <= i64::from(i32::MAX));
                            if no_ovf {
                                let span = (i64::from(bound_smax) - i64::from(init_smin)).max(0) as u64;
                                let max_back = match p {
                                    pred::SLT => Some(span.div_ceil(step64)),
                                    pred::SLE => Some(span / step64 + 1),
                                    _ => None,
                                };
                                if let Some(mb) = max_back
                                    && mb + 1 < u64::from(min_cap)
                                {
                                    proven_max_entries = Some(mb + 1);
                                    break 'prove;
                                }
                            }
                        } else {
                            let no_unf = i64::from(bound_smin) - i64::from(step) >= i64::from(i32::MIN)
                                && (!tested_is_next
                                    || i64::from(init_smin) - i64::from(step) >= i64::from(i32::MIN));
                            if no_unf {
                                let span = (i64::from(init_smax) - i64::from(bound_smin)).max(0) as u64;
                                let max_back = match p {
                                    pred::SGT => Some(span.div_ceil(step64)),
                                    pred::SGE => Some(span / step64 + 1),
                                    _ => None,
                                };
                                if let Some(mb) = max_back
                                    && mb + 1 < u64::from(min_cap)
                                {
                                    proven_max_entries = Some(mb + 1);
                                    break 'prove;
                                }
                            }
                        }
                    }
                }
            }

            if let Some(max_entries) = proven_max_entries
                && max_entries < u64::from(min_cap)
            {
                for (cmp_id, p, _) in counter_cmps {
                    repl[cmp_id as usize] = Some(if p == pred::IULT { v_true } else { v_false });
                    any_changed = true;
                }
            }
        }

        if !any_changed {
            return false;
        }
        for blk in &mut self.blocks {
            blk.body.retain(|&id| repl[id as usize].is_none());
            if let Some(Term::CondBr(c, t, f)) = blk.term {
                blk.term = Some(Term::CondBr(resolve(&repl, c), t, f));
            }
        }
        let (blocks, insts) = (&self.blocks, &mut self.insts);
        for blk in blocks {
            for &i in blk.phis.iter().chain(&blk.body) {
                map_operands(&mut insts[i as usize].op, |v| resolve(&repl, v));
            }
        }
        self.propagate_census_repl(&repl);
        true
    }

    /// Decomposes a 32-bit byte offset into `(optional_base, constant_offset)`.
    fn decompose_byte_addr(&self, v: V) -> (Option<V>, u32) {
        if let Some((32, k)) = self.int_k(v) {
            return (None, k as u32);
        }
        let V::Inst(i) = v else { return (Some(v), 0) };
        match self.insts[i as usize].op {
            Op::Bin(Bin::Add, a, b) => {
                let peel = |base: V, k1: u32| -> (Option<V>, u32) {
                    if let V::Inst(bi) = base
                        && let Op::Bin(Bin::Add, ba, bb) = self.insts[bi as usize].op
                    {
                        let inner = if let Some((32, k2)) = self.int_k(bb) {
                            Some((ba, k2 as u32))
                        } else if let Some((32, k2)) = self.int_k(ba) {
                            Some((bb, k2 as u32))
                        } else {
                            None
                        };
                        if let Some((x, k2)) = inner
                            && let Some(sum) = k1.checked_add(k2)
                            && self.max_u32_bound(x, 6).checked_add(sum).is_some()
                        {
                            return (Some(x), sum);
                        }
                    }
                    (Some(base), k1)
                };
                if let Some((32, k)) = self.int_k(b) {
                    peel(a, k as u32)
                } else if let Some((32, k)) = self.int_k(a) {
                    peel(b, k as u32)
                } else {
                    (Some(v), 0)
                }
            }
            Op::Bin(Bin::Or, a, b) => {
                let try_or = |base: V, k: u64| -> Option<(Option<V>, u32)> {
                    if k < 16 {
                        let ku = k as u32;
                        let (m, val) = self.known_low_bits(base, 8);
                        if (m & ku) == ku && (val & ku) == 0 {
                            return Some((Some(base), ku));
                        }
                    }
                    None
                };
                if let Some((32, k)) = self.int_k(b)
                    && let Some(r) = try_or(a, k)
                {
                    return r;
                }
                if let Some((32, k)) = self.int_k(a)
                    && let Some(r) = try_or(b, k)
                {
                    return r;
                }
                (Some(v), 0)
            }
            _ => (Some(v), 0),
        }
    }

    /// True when `base + k0, base + k0 + 4, ..., base + k0 + 4*(n-1)` can never
    /// wrap modulo 2^32 for any runtime value of `base` (`n` in `2..=4`).
    fn is_raw_load_wrap_free(&self, base: Option<V>, k0: u32, n: u32) -> bool {
        let span = 4 * (n - 1);
        let Some(b) = base else {
            return k0.checked_add(span).is_some();
        };
        let (mask, val) = self.known_low_bits(b, 8);
        if (mask & 0xF) == 0xF {
            let r = val.wrapping_add(k0) & 0xF;
            if r + span <= 12 {
                return true;
            }
        }
        if n == 2 && (mask & 0x7) == 0x7 && (val.wrapping_add(k0) & 0x7) == 0 {
            return true;
        }
        k0 <= u32::MAX - span && self.max_u32_bound(b, 6) <= u32::MAX - k0 - span
    }

    /// Coalesces same-block consecutive `dx.op.rawBufferLoad.{f32,i32}`
    /// (`mask in {1, 3, 7}`, `elementOffset = undef`, `align >= 4`) sharing the
    /// same handle and provably wrap-free contiguous `+4`-byte offsets into a
    /// single wider vector load (`mask = 3 / 7 / 15`, e.g. `1+1`, `2+2 -> 4`,
    /// `2+1 -> 3`, `3+1 -> 4`) with no intervening aliasing global write.
    fn coalesce_raw_buffer_loads(&mut self) -> bool {
        if self.blocks.is_empty() {
            return false;
        }
        let f32_fn = self.func_ids.get("dx.op.rawBufferLoad.f32").copied();
        let i32_fn = self.func_ids.get("dx.op.rawBufferLoad.i32").copied();
        let raw_fns: Vec<u32> = [f32_fn, i32_fn].into_iter().flatten().collect();
        if raw_fns.is_empty() {
            return false;
        }
        let effects = self.effects();
        let reached = self.reached();
        let n_insts = self.insts.len();

        // Collect all users of every rawBufferLoad across reachable blocks so we
        // only coalesce loads whose ONLY users are value extracts (`lane < 4`,
        // never status extract `lane == 4`).
        let mut only_val_extract = vec![true; n_insts];
        let mut extract_users: Vec<Vec<(u32, u32)>> = vec![Vec::new(); n_insts];
        let mut max_extract_lane = vec![0u32; n_insts];
        let mut def_pos = vec![(usize::MAX, usize::MAX); n_insts];
        let mut earliest_use_in_def_block = vec![usize::MAX; n_insts];
        for (b, blk) in self.blocks.iter().enumerate() {
            if !reached[b] {
                continue;
            }
            for &p in &blk.phis {
                def_pos[p as usize] = (b, usize::MAX);
            }
            for (pos, &i) in blk.body.iter().enumerate() {
                def_pos[i as usize] = (b, pos);
            }
        }
        for (b, blk) in self.blocks.iter().enumerate() {
            if !reached[b] {
                continue;
            }
            for &p in &blk.phis {
                for_each_operand(&self.insts[p as usize].op, |v| {
                    if let V::Inst(u) = v {
                        only_val_extract[u as usize] = false;
                    }
                });
            }
            for (pos, &i) in blk.body.iter().enumerate() {
                match &self.insts[i as usize].op {
                    &Op::Extract(V::Inst(u), lane) if lane < 4 => {
                        extract_users[u as usize].push((i, lane));
                        max_extract_lane[u as usize] = max_extract_lane[u as usize].max(lane);
                        if def_pos[u as usize].0 == b {
                            earliest_use_in_def_block[u as usize] =
                                earliest_use_in_def_block[u as usize].min(pos);
                        }
                    }
                    op => {
                        for_each_operand(op, |v| {
                            if let V::Inst(u) = v {
                                only_val_extract[u as usize] = false;
                            }
                        });
                    }
                }
            }
            if let Some(Term::CondBr(V::Inst(c), ..)) = blk.term {
                only_val_extract[c as usize] = false;
            }
        }

        let aliases_global_mem = |m: &Self, i: u32| -> bool {
            if m.class(&effects, i) != Effect::Writes {
                return false;
            }
            match &m.insts[i as usize].op {
                Op::Store(..) | Op::AtomicRmw(..) | Op::CmpXchg(..) => false,
                Op::Call(f, args) => {
                    let name = m.funcs[*f as usize].name.as_str();
                    if name == "dx.op.barrier" && !m.barrier_fences_uav(args) {
                        return false;
                    }
                    !(name.starts_with("dx.op.storeOutput")
                        || name.starts_with("dx.op.storeVertexOutput")
                        || name.starts_with("dx.op.storePrimitiveOutput")
                        || name == "dx.op.emitIndices"
                        || name.starts_with("dx.op.rayQuery_"))
                }
                _ => true,
            }
        };

        let mut any_changed = false;
        let i8_t = self.int(8);
        let i32_t = self.int(32);
        let mask_vals = [
            self.int_const(i8_t, 1),
            self.int_const(i8_t, 3),
            self.int_const(i8_t, 7),
            self.int_const(i8_t, 15),
        ];
        // Deferred per-block insertions `block -> (existing_inst_id -> [new_insts_before_it])`
        // for mixed `f32`/`i32` coalescing (`i32` extract inserted immediately before each
        // rewritten `bitcast` consumer in its own block, applied after all blocks finish so
        // `def_pos` / `extract_users` indices stay in bounds).
        let mut insert_before_inst: HashMap<usize, HashMap<u32, Vec<u32>>> = HashMap::new();

        for (b, &is_reached) in reached.iter().enumerate() {
            if !is_reached || self.blocks[b].body.len() < 2 {
                continue;
            }
            // Coalesce translator-owned immutable metadata root SRVs (`SLOT_STRIDES`,
            // `SLOT_TABLE_STRIDES`, `SLOT_MEMORY`, `SLOT_VIEW_ADDRESSES` — outside
            // title GPU VA, never written by any shader) across the entire block,
            // while splitting ALL title SRV/UAV loads at global-memory-aliasing writes.
            let body_len = self.blocks[b].body.len();
            let mut ranges: Vec<(usize, usize, bool)> = vec![(0, body_len, true)];
            let mut seg_start = 0usize;
            while seg_start < body_len {
                let mut seg_end = seg_start;
                while seg_end < body_len && !aliases_global_mem(self, self.blocks[b].body[seg_end])
                {
                    seg_end += 1;
                }
                if seg_end > seg_start + 1 {
                    ranges.push((seg_start, seg_end, false));
                }
                seg_start = seg_end + 1;
            }
            let mut remove_set: std::collections::HashSet<u32> = Default::default();
            let mut move_before: std::collections::BTreeMap<usize, Vec<u32>> = Default::default();
            let mut moved_ids: std::collections::HashSet<u32> = Default::default();

            for (seg_start, seg_end, want_imm_root) in ranges {
                // Group coalescable rawBufferLoads in `seg_start..seg_end` by `(handle, base)`
                // across both `rawBufferLoad.f32` and `rawBufferLoad.i32` (S3-2).
                let mut groups: HashMap<(V, Option<V>), Vec<(u32, u32, u32, usize, u32)>> =
                    HashMap::new();
                for pos in seg_start..seg_end {
                    let i = self.blocks[b].body[pos];
                    if !only_val_extract[i as usize] || extract_users[i as usize].is_empty() {
                        continue;
                    }
                    let Op::Call(f, args) = &self.insts[i as usize].op else {
                        continue;
                    };
                    if !raw_fns.contains(f) || args.len() != 6 {
                        continue;
                    }
                    if self.immutable_root_srv_slot(args[1]).is_some() != want_imm_root {
                        continue;
                    }
                    if self.int_k(args[0]) != Some((32, 139)) {
                        continue;
                    }
                    let count: u32 = match self.int_k(args[4]) {
                        Some((8, 1)) => 1,
                        Some((8, 3)) => 2,
                        Some((8, 7)) => 3,
                        _ => continue,
                    };
                    if max_extract_lane[i as usize] >= count {
                        continue;
                    }
                    let is_undef = matches!(
                        args[3],
                        V::Const(ci) if matches!(self.consts[ci as usize].1, Const::Undef)
                    );
                    let Some((32, align)) = self.int_k(args[5]) else {
                        continue;
                    };
                    if !is_undef || align < 4 {
                        continue;
                    }
                    let (base, off) = self.decompose_byte_addr(args[2]);
                    groups
                        .entry((args[1], base))
                        .or_default()
                        .push((off, count, i, pos, *f));
                }
                let mut group_list: Vec<((V, Option<V>), Vec<(u32, u32, u32, usize, u32)>)> =
                    groups.into_iter().filter(|(_, v)| v.len() >= 2).collect();
                group_list.sort_by_key(|(_, v)| v[0].3);

                for ((_, base), mut entries) in group_list {
                    entries.sort_by_key(|&(off, count, _, pos, _)| {
                        (off, std::cmp::Reverse(count), pos)
                    });
                    entries.dedup_by_key(|e| e.0);
                    let mut used = vec![false; entries.len()];
                    for idx in 0..entries.len() {
                        if used[idx] {
                            continue;
                        }
                        let (off0, count0, load0, pos0, fn0) = entries[idx];
                        const MAX_COALESCE_SPAN: usize = 128;
                        let mut run: Vec<(usize, u32, u32, u32, usize, u32)> =
                            vec![(idx, 0, count0, load0, pos0, fn0)];
                        let mut total_dwords = count0;
                        let mut run_min_pos = pos0;
                        let mut run_max_pos = pos0;
                        let mut scan = idx + 1;
                        while total_dwords < 4 && scan < entries.len() {
                            if used[scan] {
                                scan += 1;
                                continue;
                            }
                            let (off_n, count_n, load_n, pos_n, fn_n) = entries[scan];
                            let expected = off0.wrapping_add(4 * total_dwords);
                            if off_n < expected {
                                scan += 1;
                                continue;
                            }
                            if off_n > expected || total_dwords + count_n > 4 {
                                break;
                            }
                            if !self.is_raw_load_wrap_free(base, off0, total_dwords + count_n) {
                                break;
                            }
                            let next_min = run_min_pos.min(pos_n);
                            let next_max = run_max_pos.max(pos_n);
                            if next_max - next_min > MAX_COALESCE_SPAN {
                                break;
                            }
                            run.push((scan, total_dwords, count_n, load_n, pos_n, fn_n));
                            total_dwords += count_n;
                            run_min_pos = next_min;
                            run_max_pos = next_max;
                            scan += 1;
                        }
                        if run.len() < 2 {
                            continue;
                        }
                        let is_mixed = run.iter().any(|e| e.5 != fn0);
                        let mixed_i32 = if is_mixed {
                            let Some(i32_id) = i32_fn else {
                                continue;
                            };
                            let Some(sample_i32) =
                                run.iter().find(|e| e.5 == i32_id).map(|e| e.3)
                            else {
                                continue;
                            };
                            Some((i32_id, self.insts[sample_i32 as usize].ty))
                        } else {
                            None
                        };
                        let min_pos = run.iter().map(|e| e.4).min().unwrap();
                        let earliest_use = run[1..]
                            .iter()
                            .map(|e| earliest_use_in_def_block[e.3 as usize])
                            .min()
                            .unwrap();
                        let mut can_place = pos0 < earliest_use;
                        let mut need_move = false;
                        if !can_place {
                            // Check if `load0`'s operands are all available before `min_pos`.
                            let mut ops_ok = true;
                            for_each_operand(&self.insts[load0 as usize].op, |v| {
                                if let V::Inst(u) = v {
                                    let (ub, up) = def_pos[u as usize];
                                    if ub == b && up != usize::MAX && up >= min_pos {
                                        ops_ok = false;
                                    }
                                }
                            });
                            if ops_ok {
                                can_place = true;
                                need_move = true;
                            }
                        }
                        if !can_place {
                            continue;
                        }
                        // Widen `load0`'s mask to `(1 << total_dwords) - 1`, rewrite extracts, drop `run[1..]`.
                        if let Some((i32_id, resret_i32)) = mixed_i32 {
                            self.insts[load0 as usize].ty = resret_i32;
                            if let Op::Call(f, args) = &mut self.insts[load0 as usize].op {
                                *f = i32_id;
                                args[4] = mask_vals[total_dwords as usize - 1];
                            }
                        } else if let Op::Call(_, args) = &mut self.insts[load0 as usize].op {
                            args[4] = mask_vals[total_dwords as usize - 1];
                        }
                        if need_move {
                            moved_ids.insert(load0);
                            move_before.entry(min_pos).or_default().push(load0);
                        }
                        used[idx] = true;
                        if let Some((i32_id, _)) = mixed_i32 {
                            for (rpos, &(eidx, lane_base, _, load_k, _, fn_k)) in
                                run.iter().enumerate()
                            {
                                if rpos > 0 {
                                    used[eidx] = true;
                                    remove_set.insert(load_k);
                                }
                                if fn_k == i32_id {
                                    if rpos > 0 {
                                        for &(ex_id, orig_lane) in &extract_users[load_k as usize] {
                                            self.insts[ex_id as usize].op =
                                                Op::Extract(V::Inst(load0), lane_base + orig_lane);
                                        }
                                    }
                                } else {
                                    for &(ex_id, orig_lane) in &extract_users[load_k as usize] {
                                        let ex_blk = def_pos[ex_id as usize].0;
                                        let new_ex = self.insts.len() as u32;
                                        self.insts.push(super::Inst {
                                            ty: i32_t,
                                            op: Op::Extract(V::Inst(load0), lane_base + orig_lane),
                                            flags: 0,
                                        });
                                        insert_before_inst
                                            .entry(ex_blk)
                                            .or_default()
                                            .entry(ex_id)
                                            .or_default()
                                            .push(new_ex);
                                        self.insts[ex_id as usize].op =
                                            Op::Cast(Cast::Bitcast, V::Inst(new_ex));
                                    }
                                }
                            }
                        } else {
                            for &(eidx, lane_base, _, load_k, _, _) in run.iter().skip(1) {
                                used[eidx] = true;
                                remove_set.insert(load_k);
                                for &(ex_id, orig_lane) in &extract_users[load_k as usize] {
                                    self.insts[ex_id as usize].op =
                                        Op::Extract(V::Inst(load0), lane_base + orig_lane);
                                }
                            }
                        }
                        any_changed = true;
                    }
                }
            }
            if !remove_set.is_empty() || !move_before.is_empty() {
                let old = std::mem::take(&mut self.blocks[b].body);
                let mut new_body = Vec::with_capacity(old.len());
                for (pos, i) in old.into_iter().enumerate() {
                    if let Some(add) = move_before.get(&pos) {
                        new_body.extend_from_slice(add);
                    }
                    if !remove_set.contains(&i) && !moved_ids.contains(&i) {
                        new_body.push(i);
                    }
                }
                self.blocks[b].body = new_body;
            }
        }
        for (blk_idx, insertions) in insert_before_inst {
            let old = std::mem::take(&mut self.blocks[blk_idx].body);
            let mut new_body = Vec::with_capacity(old.len() + insertions.len());
            for i in old {
                if let Some(add) = insertions.get(&i) {
                    new_body.extend_from_slice(add);
                }
                new_body.push(i);
            }
            self.blocks[blk_idx].body = new_body;
        }
        any_changed
    }

    /// Coalesces adjacent-in-store-order `dx.op.rawBufferStore.{f32,i32}`
    /// (`mask in {1, 3, 7}`, `elementOffset = undef`, `align >= 4`) sharing the
    /// same handle and provably wrap-free contiguous `+4`-byte offsets into a
    /// single wider vector store (`mask = 3 / 7 / 15`) placed at the latest
    /// store in the run, with zero intervening aliasing global reads or writes.
    fn coalesce_raw_buffer_stores(&mut self) -> bool {
        if self.blocks.is_empty() {
            return false;
        }
        let store_fns: Vec<u32> = ["dx.op.rawBufferStore.f32", "dx.op.rawBufferStore.i32"]
            .iter()
            .filter_map(|n| self.func_ids.get(*n).copied())
            .collect();
        if store_fns.is_empty() {
            return false;
        }
        let effects = self.effects();
        let reached = self.reached();
        let i8_t = self.int(8);
        let mask_vals = [
            self.int_const(i8_t, 1),
            self.int_const(i8_t, 3),
            self.int_const(i8_t, 7),
            self.int_const(i8_t, 15),
        ];

        struct StoreEntry {
            off: u32,
            count: u32,
            id: u32,
            pos: usize,
        }

        let mut any_changed = false;
        const MAX_COALESCE_SPAN: usize = 128;

        for (b, &is_reached) in reached.iter().enumerate() {
            if !is_reached || self.blocks[b].body.len() < 2 {
                continue;
            }
            let body_len = self.blocks[b].body.len();
            let mut remove_set: std::collections::HashSet<u32> = Default::default();
            let mut batch_key: Option<(u32, V, Option<V>)> = None;
            let mut batch: Vec<StoreEntry> = Vec::new();

            let flush_batch = |m: &mut Self,
                               key: &mut Option<(u32, V, Option<V>)>,
                               batch: &mut Vec<StoreEntry>,
                               remove_set: &mut std::collections::HashSet<u32>,
                               any_changed: &mut bool| {
                let Some((_, _, base)) = key.take() else {
                    batch.clear();
                    return;
                };
                if batch.len() < 2 {
                    batch.clear();
                    return;
                }
                batch.sort_by_key(|e| e.off);
                let mut i = 0usize;
                while i + 1 < batch.len() {
                    let off0 = batch[i].off;
                    let mut total = batch[i].count;
                    let mut j = i + 1;
                    while j < batch.len()
                        && total < 4
                        && batch[j].off == off0.wrapping_add(4 * total)
                        && total + batch[j].count <= 4
                        && m.is_raw_load_wrap_free(base, off0, total + batch[j].count)
                    {
                        total += batch[j].count;
                        j += 1;
                    }
                    if j - i >= 2 {
                        let run = &batch[i..j];
                        let last = run.iter().max_by_key(|e| e.pos).unwrap();
                        let first = &run[0];
                        let (byte_off_v, elem_undef, align_v, val0_v) = {
                            let Op::Call(_, first_args) = &m.insts[first.id as usize].op else {
                                i = j;
                                continue;
                            };
                            (first_args[2], first_args[3], first_args[9], first_args[4])
                        };
                        let val_ty = m.type_of(val0_v);
                        let undef_v = m.undef(val_ty);
                        let mut vals = [undef_v; 4];
                        let mut lane = 0usize;
                        for e in run {
                            if let Op::Call(_, args) = &m.insts[e.id as usize].op {
                                let n = e.count as usize;
                                vals[lane..lane + n].copy_from_slice(&args[4..4 + n]);
                            }
                            lane += e.count as usize;
                            if e.id != last.id {
                                remove_set.insert(e.id);
                            }
                        }
                        if let Op::Call(_, last_args) = &mut m.insts[last.id as usize].op {
                            last_args[2] = byte_off_v;
                            last_args[3] = elem_undef;
                            last_args[4] = vals[0];
                            last_args[5] = vals[1];
                            last_args[6] = vals[2];
                            last_args[7] = vals[3];
                            last_args[8] = mask_vals[total as usize - 1];
                            last_args[9] = align_v;
                        }
                        *any_changed = true;
                        i = j;
                    } else {
                        i += 1;
                    }
                }
                batch.clear();
            };

            for pos in 0..body_len {
                let id = self.blocks[b].body[pos];
                let parsed_store = if let Op::Call(f, args) = &self.insts[id as usize].op
                    && store_fns.contains(f)
                    && args.len() == 10
                    && self.int_k(args[0]) == Some((32, 140))
                {
                    let count = match self.int_k(args[8]) {
                        Some((8, 1)) => Some(1u32),
                        Some((8, 3)) => Some(2u32),
                        Some((8, 7)) => Some(3u32),
                        _ => None,
                    };
                    let is_undef = matches!(
                        args[3],
                        V::Const(ci) if matches!(self.consts[ci as usize].1, Const::Undef)
                    );
                    let align_ok = self.int_k(args[9]).is_some_and(|(bits, a)| bits == 32 && a >= 4);
                    if let Some(count) = count
                        && is_undef
                        && align_ok
                    {
                        let (base, off) = self.decompose_byte_addr(args[2]);
                        Some(((*f, args[1], base), StoreEntry { off, count, id, pos }))
                    } else {
                        None
                    }
                } else {
                    None
                };

                if let Some((k, entry)) = parsed_store {
                    let can_append = batch_key == Some(k) && !batch.is_empty() && {
                        let min_pos = batch.iter().map(|e| e.pos).min().unwrap();
                        if entry.pos - min_pos > MAX_COALESCE_SPAN {
                            false
                        } else {
                            // Verify pairwise disjoint byte ranges within a 16B wrap-free window.
                            let mut min_off = entry.off;
                            let mut max_end = entry.off.wrapping_add(4 * entry.count);
                            let mut disjoint = true;
                            for e in &batch {
                                let e_start = e.off;
                                let e_end = e.off.wrapping_add(4 * e.count);
                                let n_start = entry.off;
                                let n_end = entry.off.wrapping_add(4 * entry.count);
                                if !(n_end <= e_start || e_end <= n_start) {
                                    disjoint = false;
                                    break;
                                }
                                min_off = min_off.min(e_start);
                                max_end = max_end.max(e_end);
                            }
                            let span_bytes = max_end.wrapping_sub(min_off);
                            disjoint
                                && max_end > min_off
                                && span_bytes <= 16
                                && span_bytes.is_multiple_of(4)
                                && self.is_raw_load_wrap_free(k.2, min_off, span_bytes / 4)
                        }
                    };
                    if !can_append {
                        flush_batch(self, &mut batch_key, &mut batch, &mut remove_set, &mut any_changed);
                        batch_key = Some(k);
                    }
                    batch.push(entry);
                    continue;
                }

                // Check whether instruction `id` can alias global buffer memory.
                let aliases_buf = match self.class(&effects, id) {
                    Effect::Pure | Effect::Lanes => false,
                    Effect::Reads => match &self.insts[id as usize].op {
                        Op::Load(_) => false,
                        Op::Call(f, _) => {
                            let name = self.funcs[*f as usize].name.as_str();
                            !(name.starts_with("dx.op.textureLoad")
                                || name.starts_with("dx.op.sample")
                                || name.starts_with("dx.op.textureGather")
                                || name.starts_with("dx.op.calculateLOD")
                                || name.starts_with("dx.op.rayQuery_State"))
                        }
                        _ => true,
                    },
                    Effect::Writes => match &self.insts[id as usize].op {
                        Op::Store(..) | Op::AtomicRmw(..) | Op::CmpXchg(..) => false,
                        Op::Call(f, args) => {
                            let name = self.funcs[*f as usize].name.as_str();
                            if name == "dx.op.barrier" && !self.barrier_fences_uav(args) {
                                false
                            } else {
                                !(name.starts_with("dx.op.storeOutput")
                                    || name.starts_with("dx.op.storeVertexOutput")
                                    || name.starts_with("dx.op.storePrimitiveOutput")
                                    || name == "dx.op.emitIndices"
                                    || name.starts_with("dx.op.rayQuery_")
                                    || name.starts_with("dx.op.textureStore"))
                            }
                        }
                        _ => true,
                    },
                };
                if aliases_buf {
                    flush_batch(self, &mut batch_key, &mut batch, &mut remove_set, &mut any_changed);
                }
            }
            flush_batch(self, &mut batch_key, &mut batch, &mut remove_set, &mut any_changed);

            if !remove_set.is_empty() {
                self.blocks[b].body.retain(|i| !remove_set.contains(i));
            }
        }
        any_changed
    }

    /// Upgrades the DXIL `alignment` argument of `dx.op.rawBufferLoad.{f32,i32}`
    /// and `dx.op.rawBufferStore.{f32,i32}` on raw `ByteAddressBuffer`s
    /// (`elementOffset = undef`, D3D12 guarantees 16-byte base alignment) from
    /// `4` to `8` or `16` whenever `known_low_bits(byteOffset)` proves 8- or
    /// 16-byte alignment for multi-dword (`mask in {3, 7, 15}`) accesses,
    /// unlocking NVIDIA `LDG.E.64` / `LDG.E.128` / `STG.E.64` / `STG.E.128`.
    fn widen_raw_buffer_alignment(&mut self) -> bool {
        if self.blocks.is_empty() {
            return false;
        }
        let load_fns: Vec<u32> = ["dx.op.rawBufferLoad.f32", "dx.op.rawBufferLoad.i32"]
            .iter()
            .filter_map(|n| self.func_ids.get(*n).copied())
            .collect();
        let store_fns: Vec<u32> = ["dx.op.rawBufferStore.f32", "dx.op.rawBufferStore.i32"]
            .iter()
            .filter_map(|n| self.func_ids.get(*n).copied())
            .collect();
        if load_fns.is_empty() && store_fns.is_empty() {
            return false;
        }
        let reached = self.reached();
        let i32_t = self.int(32);
        let align8 = self.int_const(i32_t, 8);
        let align16 = self.int_const(i32_t, 16);
        let mut changed = false;

        for (b, &is_reached) in reached.iter().enumerate() {
            if !is_reached {
                continue;
            }
            for idx in 0..self.blocks[b].body.len() {
                let id = self.blocks[b].body[idx];
                let update = match &self.insts[id as usize].op {
                    Op::Call(f, args) if load_fns.contains(f) && args.len() == 6 => {
                        if self.int_k(args[0]) == Some((32, 139))
                            && matches!(
                                args[3],
                                V::Const(ci) if matches!(self.consts[ci as usize].1, Const::Undef)
                            )
                        {
                            Some((args[2], args[4], args[5], 5usize))
                        } else {
                            None
                        }
                    }
                    Op::Call(f, args) if store_fns.contains(f) && args.len() == 10 => {
                        if self.int_k(args[0]) == Some((32, 140))
                            && matches!(
                                args[3],
                                V::Const(ci) if matches!(self.consts[ci as usize].1, Const::Undef)
                            )
                        {
                            Some((args[2], args[8], args[9], 9usize))
                        } else {
                            None
                        }
                    }
                    _ => None,
                };
                let Some((byte_off, mask_v, align_v, align_idx)) = update else {
                    continue;
                };
                let Some((32, cur_align)) = self.int_k(align_v) else {
                    continue;
                };
                if cur_align >= 16 {
                    continue;
                }
                let max_useful: u64 = match self.int_k(mask_v) {
                    Some((8, 3)) => 8,
                    Some((8, 7 | 15)) => 16,
                    _ => continue,
                };
                if cur_align >= max_useful {
                    continue;
                }
                let (k_mask, k_val) = self.known_low_bits(byte_off, 12);
                let new_align = if max_useful >= 16 && (k_mask & 0xF) == 0xF && (k_val & 0xF) == 0 {
                    Some(align16)
                } else if cur_align < 8 && (k_mask & 0x7) == 0x7 && (k_val & 0x7) == 0 {
                    Some(align8)
                } else {
                    None
                };
                if let Some(av) = new_align
                    && let Op::Call(_, args) = &mut self.insts[id as usize].op
                {
                    args[align_idx] = av;
                    changed = true;
                }
            }
        }
        changed
    }

    /// Wave-uniformity analysis for descriptor handles: clears `nonUniform = 1`
    /// to `0` on `dx.op.createHandleFromHeap` (218) and
    /// `dx.op.createHandleFromBinding` (217) whenever the index is provably
    /// wave-uniform across all active lanes, eliminating NVIDIA software
    /// waterfall loops (`SHFL.IDX` + `VOTE` + loop over unique indices).
    fn clear_uniform_handle_flags(&mut self) -> bool {
        if self.blocks.is_empty() {
            return false;
        }
        let heap_fn = self.func_ids.get("dx.op.createHandleFromHeap").copied();
        let bind_fn = self.func_ids.get("dx.op.createHandleFromBinding").copied();
        if heap_fn.is_none() && bind_fn.is_none() {
            return false;
        }
        let reached = self.reached();
        // Fast bail-out if no reachable handle creation has `nonUniform == true`.
        let mut any_nonuniform = false;
        for (b, &is_reached) in reached.iter().enumerate() {
            if !is_reached {
                continue;
            }
            for &i in &self.blocks[b].body {
                if let Op::Call(f, args) = &self.insts[i as usize].op
                    && (Some(*f) == heap_fn || Some(*f) == bind_fn)
                    && args.len() == 4
                    && self.int_k(args[3]) == Some((1, 1))
                {
                    any_nonuniform = true;
                    break;
                }
            }
            if any_nonuniform {
                break;
            }
        }
        if !any_nonuniform {
            return false;
        }

        // Pre-index proven read-only (non-UAV) handles so uniform SRV/CBV
        // rawBufferLoads can propagate wave-uniformity soundly:
        // - `dx.op.createHandleFromBinding(217, ResBind{lower, upper, space, class}, idx, nonUniform)`:
        //   explicitly decode binding class & range (`lower <= upper`, `class == 0` SRV or
        //   `class == 2` CBV -> read-only; `class == 1` UAV -> writable, never read-only).
        // - `dx.op.annotateHandle(216, handle, ResProps{props0, props1})`:
        //   `(props0 & 0x1000) == 0` and the underlying handle is not a UAV binding.
        let n_insts = self.insts.len();
        let mut uav_binding = vec![false; n_insts];
        let mut readonly_handle = vec![false; n_insts];
        for (i, inst) in self.insts.iter().enumerate() {
            if let Op::Call(f, args) = &inst.op
                && Some(*f) == bind_fn
                && args.len() == 4
                && self.int_k(args[0]) == Some((32, 217))
                && let V::Const(ci) = args[1]
                && let Const::Aggregate(elems) = &self.consts[ci as usize].1
                && elems.len() == 4
                && let (
                    Some((32, lower)),
                    Some((32, upper)),
                    Some((32, _space)),
                    Some((8, class)),
                ) = (
                    self.int_k(V::Const(elems[0])),
                    self.int_k(V::Const(elems[1])),
                    self.int_k(V::Const(elems[2])),
                    self.int_k(V::Const(elems[3])),
                )
            {
                if class == 1 {
                    uav_binding[i] = true;
                } else if lower <= upper && (class == 0 || class == 2) {
                    readonly_handle[i] = true;
                }
            }
        }
        for (i, inst) in self.insts.iter().enumerate() {
            if let Op::Call(f, args) = &inst.op
                && self.funcs[*f as usize].name == "dx.op.annotateHandle"
                && args.len() == 3
                && !matches!(args[1], V::Inst(inner) if uav_binding[inner as usize])
                && let V::Const(ci) = args[2]
                && let Const::Aggregate(elems) = &self.consts[ci as usize].1
                && let Some(&p0_ci) = elems.first()
                && let Some((_, props0)) = self.int_k(V::Const(p0_ci))
                && (props0 & 0x1000) == 0
            {
                readonly_handle[i] = true;
            }
        }

        let tree = self.dominator_tree();
        let n_blocks = self.blocks.len();
        let mut uniform_inst = vec![false; n_insts];
        let mut uniform_cf = vec![false; n_blocks];

        let is_unif = |u: &[bool], v: V| -> bool {
            match v {
                V::Const(_) | V::Global(_) | V::Func(_) => true,
                V::Inst(id) => u[id as usize],
            }
        };

        // Fixed-point over uniform control flow and uniform SSA values.
        // Greatest fixed point for `uniform_cf`: a reachable block has
        // `uniform_cf == true` iff every reachable predecessor has
        // `uniform_cf == true` and either branches unconditionally or branches
        // on a wave-uniform condition (sound for uniform loops & branches,
        // never marks PHIs at divergent merges or divergent loops uniform).
        for _ in 0..8 {
            let mut progress = false;
            let mut next_cf = reached.clone();
            loop {
                let mut cf_changed = false;
                for &b in &tree.order {
                    if b == 0 || !next_cf[b] {
                        continue;
                    }
                    let ok = !tree.preds[b].is_empty()
                        && tree.preds[b].iter().all(|&p| {
                            if !next_cf[p] {
                                return false;
                            }
                            match self.blocks[p].term {
                                Some(Term::Br(_)) => true,
                                Some(Term::CondBr(c, t, f)) => t == f || is_unif(&uniform_inst, c),
                                _ => false,
                            }
                        });
                    if !ok {
                        next_cf[b] = false;
                        cf_changed = true;
                    }
                }
                if !cf_changed {
                    break;
                }
            }
            if next_cf != uniform_cf {
                uniform_cf = next_cf;
                progress = true;
            }

            for &b in &tree.order {
                if uniform_cf[b] {
                    for &p in &self.blocks[b].phis {
                        if uniform_inst[p as usize] {
                            continue;
                        }
                        if let Op::Phi(inc) = &self.insts[p as usize].op
                            && inc.iter().all(|&(v, _)| is_unif(&uniform_inst, v))
                        {
                            uniform_inst[p as usize] = true;
                            progress = true;
                        }
                    }
                }
                for &i in &self.blocks[b].body {
                    if uniform_inst[i as usize] {
                        continue;
                    }
                    let u = match &self.insts[i as usize].op {
                        Op::Bin(_, a, b) | Op::Cmp(_, a, b) => {
                            is_unif(&uniform_inst, *a) && is_unif(&uniform_inst, *b)
                        }
                        Op::Cast(_, a) | Op::Extract(a, _) => is_unif(&uniform_inst, *a),
                        Op::Select(c, t, f) => {
                            is_unif(&uniform_inst, *c)
                                && is_unif(&uniform_inst, *t)
                                && is_unif(&uniform_inst, *f)
                        }
                        Op::Call(f, args) => {
                            let name = self.funcs[*f as usize].name.as_str();
                            if name == "dx.op.groupId.i32" {
                                true
                            } else if name.starts_with("dx.op.waveReadLaneFirst.")
                                || name.starts_with("dx.op.waveActive")
                                || name == "dx.op.waveAllBitCount"
                            {
                                // Only provably wave-uniform across its dominated uses when
                                // executed under uniform control flow; inside divergent branches
                                // or loops, active-lane epochs can diverge or reconverge at
                                // downstream merges, so keep `nonUniform=true` conservatively.
                                uniform_cf[b]
                            } else if name.starts_with("dx.op.waveReadLaneAt.") {
                                uniform_cf[b]
                                    && args.get(2).is_some_and(|&lane| is_unif(&uniform_inst, lane))
                            } else if name.starts_with("dx.op.cbufferLoadLegacy.")
                                || name == "dx.op.getDimensions"
                                || name == "dx.op.createHandleFromBinding"
                                || name == "dx.op.createHandle"
                                || name == "dx.op.annotateHandle"
                                || name == "dx.op.createHandleFromHeap"
                                || name.starts_with("dx.op.binary.")
                                || name.starts_with("dx.op.binaryWithTwoOuts.")
                                || name.starts_with("dx.op.tertiary.")
                                || name.starts_with("dx.op.quaternary.")
                                || name.starts_with("dx.op.dot")
                                || name.starts_with("dx.op.unaryBits.")
                                || name.starts_with("dx.op.isSpecialFloat.")
                                || name.starts_with("dx.op.legacyF")
                                || name.starts_with("dx.op.makeDouble")
                                || name.starts_with("dx.op.splitDouble")
                            {
                                args.iter().all(|&a| is_unif(&uniform_inst, a))
                            } else if name.starts_with("dx.op.unary.") {
                                // Exclude cross-lane quad derivatives (83..=86).
                                !args
                                    .first()
                                    .and_then(|&a| self.int_k(a))
                                    .is_some_and(|(_, op)| (83..=86).contains(&op))
                                    && args.iter().all(|&a| is_unif(&uniform_inst, a))
                            } else if (name.starts_with("dx.op.rawBufferLoad.")
                                || name.starts_with("dx.op.bufferLoad."))
                                && args.len() >= 2
                                && matches!(args[1], V::Inst(h) if readonly_handle[h as usize])
                            {
                                args.iter().all(|&a| is_unif(&uniform_inst, a))
                            } else {
                                false
                            }
                        }
                        _ => false,
                    };
                    if u {
                        uniform_inst[i as usize] = true;
                        progress = true;
                    }
                }
            }
            if !progress {
                break;
            }
        }

        let no = self.bool(false);
        let mut changed = false;
        for (b, &is_reached) in reached.iter().enumerate() {
            if !is_reached {
                continue;
            }
            for idx in 0..self.blocks[b].body.len() {
                let i = self.blocks[b].body[idx];
                let should_clear = if let Op::Call(f, args) = &self.insts[i as usize].op
                    && (Some(*f) == heap_fn || Some(*f) == bind_fn)
                    && args.len() == 4
                    && self.int_k(args[3]) == Some((1, 1))
                {
                    let idx_arg = if Some(*f) == heap_fn { args[1] } else { args[2] };
                    is_unif(&uniform_inst, idx_arg)
                } else {
                    false
                };
                if should_clear && let Op::Call(_, args) = &mut self.insts[i as usize].op {
                    args[3] = no;
                    changed = true;
                }
            }
        }
        changed
    }

    /// Whether a `dx.op.barrier(80, mode)` call includes a UAV/global memory
    /// fence (`UAVFenceGlobal = 2` or `UAVFenceThreadGroup = 4`). Pure group /
    /// LDS barriers (`mode` with bits 2 and 4 clear) never alias global buffers
    /// or textures.
    fn barrier_fences_uav(&self, args: &[V]) -> bool {
        args.get(1)
            .and_then(|&m| self.int_k(m))
            .is_none_or(|(_, mode)| (mode & (2 | 4)) != 0)
    }

    /// Guard-Demand `select` Bypass pass (100% bit-exact):
    ///
    /// Propagates the weakest conjunctive guard predicate under which each SSA
    /// value is observed by any live transitive consumer in reverse RPO. For
    /// any non-trapping pure instruction `u` demanded only when predicate(s)
    /// `d` hold, rewrites any operand `select(c2, t2, f2)` directly to `t2`
    /// when `d => c2` or `f2` when `d => !c2`.
    ///
    /// Eliminates interior `select(g, new, old)` chains in folded/wave-wide
    /// compute shaders without creating CFG blocks, freeing dead `old` VGPR
    /// live ranges and unlocking downstream constant folding and load coalescing.
    fn bypass_guarded_selects(&mut self) -> bool {
        if self.blocks.is_empty() || self.insts.is_empty() {
            return false;
        }
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum Demand {
            Dead,
            Preds([(V, bool); 2], u8),
            Top,
        }
        impl Demand {
            fn join(self, other: Self) -> Self {
                match (self, other) {
                    (Self::Dead, x) | (x, Self::Dead) => x,
                    (Self::Top, _) | (_, Self::Top) => Self::Top,
                    (Self::Preds(pa, na), Self::Preds(pb, nb)) => {
                        let mut out = [(V::Const(0), false); 2];
                        let mut n = 0u8;
                        for &a in &pa[..na as usize] {
                            if pb[..nb as usize].contains(&a) && !out[..n as usize].contains(&a) {
                                out[n as usize] = a;
                                n += 1;
                            }
                        }
                        if n == 0 { Self::Top } else { Self::Preds(out, n) }
                    }
                }
            }
            fn with_pred(self, v: V, want: bool) -> Self {
                match self {
                    Self::Dead => Self::Dead,
                    Self::Top => Self::Preds([(v, want), (v, want)], 1),
                    Self::Preds(p, n) => {
                        if p[..n as usize].contains(&(v, want)) {
                            self
                        } else if n == 1 {
                            Self::Preds([p[0], (v, want)], 2)
                        } else {
                            Self::Preds([p[1], (v, want)], 2)
                        }
                    }
                }
            }
        }
        let implies_cond = |m: &Self, d: Demand, c2: V| -> Option<bool> {
            let Demand::Preds(preds, n) = d else {
                return None;
            };
            for &(v, want) in &preds[..n as usize] {
                if want {
                    if m.bool_implies(v, c2, 4) {
                        return Some(true);
                    }
                    if m.bool_disjoint(v, c2, 4) {
                        return Some(false);
                    }
                } else {
                    if m.bool_implies(c2, v, 4) {
                        return Some(false);
                    }
                    if m.bool_not_of(v) == Some(c2) || m.bool_not_of(c2) == Some(v) {
                        return Some(true);
                    }
                }
            }
            None
        };
        let resolve_under = |m: &Self, mut v: V, d: Demand| -> (V, bool) {
            let mut hit = false;
            for _ in 0..8 {
                let V::Inst(s) = v else { break };
                let Op::Select(c2, t2, f2) = m.insts[s as usize].op else { break };
                match implies_cond(m, d, c2) {
                    Some(true) => {
                        v = t2;
                        hit = true;
                    }
                    Some(false) => {
                        v = f2;
                        hit = true;
                    }
                    None => break,
                }
            }
            (v, hit)
        };

        let tree = self.dominator_tree();
        let effects = self.effects();
        let mut demand = vec![Demand::Dead; self.insts.len()];
        let mark = |demand: &mut [Demand], v: V, d: Demand| {
            if let V::Inst(idx) = v {
                let cur = demand[idx as usize];
                demand[idx as usize] = cur.join(d);
            }
        };

        // Pre-seed loop/CFG boundaries conservatively: every terminator
        // condition and every PHI incoming value demands `Top`, making a single
        // reverse-RPO sweep 100% sound in the presence of arbitrary loops.
        for &b in &tree.order {
            if let Some(Term::CondBr(c, _, _)) = self.blocks[b].term {
                mark(&mut demand, c, Demand::Top);
            }
            for &pi in &self.blocks[b].phis {
                if let Op::Phi(inc) = &self.insts[pi as usize].op {
                    for &(v, _) in inc {
                        mark(&mut demand, v, Demand::Top);
                    }
                }
            }
        }

        let mut changed = false;
        for &b in tree.order.iter().rev() {
            for &i in self.blocks[b].body.iter().rev() {
                if self.class(&effects, i) == Effect::Writes {
                    demand[i as usize] = Demand::Top;
                }
                let d = demand[i as usize];
                if d == Demand::Dead {
                    continue;
                }
                let non_trapping_pure = match &self.insts[i as usize].op {
                    Op::Select(..) | Op::Cmp(..) | Op::Cast(..) | Op::Extract(..) => true,
                    Op::Bin(op, ..) => !matches!(op, Bin::UDiv | Bin::SDiv | Bin::URem),
                    Op::Call(f, args) => {
                        let name = self.funcs[*f as usize].name.as_str();
                        if name.starts_with("dx.op.unary.") {
                            // Exclude cross-lane quad derivatives (DXIL opcodes 83..=86).
                            !args
                                .first()
                                .and_then(|&a| self.int_k(a))
                                .is_some_and(|(_, op)| (83..=86).contains(&op))
                        } else if name.starts_with("dx.op.binaryWithTwoOuts.") {
                            // `IMul` (41) and `UMul` (42) never trap; exclude `UDiv` (43).
                            args.first()
                                .and_then(|&a| self.int_k(a))
                                .is_some_and(|(_, op)| op == 41 || op == 42)
                        } else {
                            name.starts_with("dx.op.binary.")
                                || name.starts_with("dx.op.tertiary.")
                                || name.starts_with("dx.op.quaternary.")
                                || name.starts_with("dx.op.dot")
                                || name.starts_with("dx.op.unaryBits.")
                                || name.starts_with("dx.op.isSpecialFloat.")
                                || name.starts_with("dx.op.legacyF")
                                || name.starts_with("dx.op.makeDouble")
                                || name.starts_with("dx.op.splitDouble")
                        }
                    }
                    _ => false,
                };
                if let Op::Select(c, t, f) = self.insts[i as usize].op {
                    let (nc, hc) = if matches!(d, Demand::Preds(..)) {
                        resolve_under(self, c, d)
                    } else {
                        (c, false)
                    };
                    let dt = d.with_pred(nc, true);
                    let df = d.with_pred(nc, false);
                    let (nt, ht) = resolve_under(self, t, dt);
                    let (nf, hf) = resolve_under(self, f, df);
                    if hc || ht || hf {
                        self.insts[i as usize].op = Op::Select(nc, nt, nf);
                        changed = true;
                    }
                    mark(&mut demand, nc, d);
                    mark(&mut demand, nt, dt);
                    mark(&mut demand, nf, df);
                    continue;
                }
                if non_trapping_pure {
                    if matches!(d, Demand::Preds(..)) {
                        let mut op_copy = self.insts[i as usize].op.clone();
                        let mut local_hit = false;
                        map_operands(&mut op_copy, |v| {
                            let (nv, h) = resolve_under(self, v, d);
                            local_hit |= h;
                            nv
                        });
                        if local_hit {
                            self.insts[i as usize].op = op_copy;
                            changed = true;
                        }
                    }
                    for_each_operand(&self.insts[i as usize].op, |v| mark(&mut demand, v, d));
                } else {
                    for_each_operand(&self.insts[i as usize].op, |v| {
                        mark(&mut demand, v, Demand::Top);
                    });
                }
            }
        }
        changed
    }

    /// Merges adjacent `dx.op.barrier(80, m1)` and `dx.op.barrier(80, m2)` in
    /// the same basic block when every intervening instruction is `Effect::Pure`
    /// (zero memory, LDS, wave, or side-effect instructions) into a single
    /// `dx.op.barrier(80, m1 | m2)`.
    fn merge_adjacent_barriers(&mut self) -> bool {
        if self.blocks.is_empty() {
            return false;
        }
        let effects = self.effects();
        let reached = self.reached();
        let i32_t = self.int(32);
        let mut any_changed = false;
        for (b, &is_reached) in reached.iter().enumerate() {
            if !is_reached || self.blocks[b].body.len() < 2 {
                continue;
            }
            let mut last_bar: Option<(u32, u64)> = None;
            let mut drop_ids: std::collections::HashSet<u32> = Default::default();
            for idx in 0..self.blocks[b].body.len() {
                let i = self.blocks[b].body[idx];
                if let Op::Call(f, args) = &self.insts[i as usize].op
                    && self.funcs[*f as usize].name == "dx.op.barrier"
                    && args.len() == 2
                    && let Some((_, mode)) = self.int_k(args[1])
                {
                    if let Some((prev_id, prev_mode)) = last_bar {
                        let merged = prev_mode | mode;
                        let merged_v = self.int_const(i32_t, merged as i64);
                        if let Op::Call(_, prev_args) = &mut self.insts[prev_id as usize].op {
                            prev_args[1] = merged_v;
                        }
                        drop_ids.insert(i);
                        last_bar = Some((prev_id, merged));
                        any_changed = true;
                    } else {
                        last_bar = Some((i, mode));
                    }
                    continue;
                }
                if self.class(&effects, i) != Effect::Pure {
                    last_bar = None;
                }
            }
            if !drop_ids.is_empty() {
                self.blocks[b].body.retain(|i| !drop_ids.contains(i));
            }
        }
        any_changed
    }

    /// Re-branches large single-condition guarded `select(g, t, f)` clusters
    /// (typically produced by wave64-on-wave32 skip removal or single-wave LDS
    /// branch widening) into `if (g) { ... }`:
    /// - Skips expensive predicated texture/buffer reads and ALU when a warp has
    ///   all lanes `g == false`.
    /// - Eliminates all interior `select(g, t, f)` instructions inside `then_b`
    ///   and frees the old (`f`) values across the cluster, slashing VGPR pressure.
    ///
    /// Strictly 100% bit-exact: only wraps contiguous spans containing pure ops
    /// and explicit-LOD/non-derivative global reads (never barriers, LDS loads,
    /// wave/quad ops, implicit-LOD samples, or side-effecting writes).
    fn rebranch_guarded_clusters(&mut self) -> bool {
        if self.blocks.is_empty() {
            return false;
        }
        let effects = self.effects();
        let is_allowed = |m: &Self, i: u32| -> bool {
            match &m.insts[i as usize].op {
                Op::Bin(..)
                | Op::Cast(..)
                | Op::Cmp(..)
                | Op::Select(..)
                | Op::Extract(..)
                | Op::Gep(..) => true,
                Op::Call(f, _) => match effects[*f as usize] {
                    Effect::Pure => true,
                    Effect::Reads => {
                        let name = m.funcs[*f as usize].name.as_str();
                        name.starts_with("dx.op.rawBufferLoad")
                            || name.starts_with("dx.op.bufferLoad")
                            || name.starts_with("dx.op.textureLoad")
                            || name.starts_with("dx.op.sampleLevel")
                            || name.starts_with("dx.op.sampleGrad")
                            || name.starts_with("dx.op.sampleCmpLevelZero")
                            || name.starts_with("dx.op.textureGather")
                    }
                    _ => false,
                },
                _ => false,
            }
        };
        let is_expensive_read = |m: &Self, i: u32| -> bool {
            matches!(
                &m.insts[i as usize].op,
                Op::Call(f, _) if effects[*f as usize] == Effect::Reads
            )
        };
        let is_pure_hoistable = |m: &Self, i: u32| -> bool {
            let inst = &m.insts[i as usize];
            match &inst.op {
                Op::Bin(op, ..) => {
                    if matches!(op, Bin::UDiv | Bin::SDiv | Bin::URem) {
                        matches!(
                            m.types[inst.ty.0 as usize],
                            TypeDef::Float | TypeDef::Double
                        )
                    } else {
                        true
                    }
                }
                Op::Cast(..) | Op::Cmp(..) | Op::Select(..) | Op::Extract(..) | Op::Gep(..) => true,
                Op::Call(f, _) => effects[*f as usize] == Effect::Pure,
                _ => false,
            }
        };
        let as_guarded = |m: &Self, i: u32, g: V| -> Option<(V, Option<V>)> {
            let inst = &m.insts[i as usize];
            match inst.op {
                Op::Select(cg, t, f) if cg == g => Some((t, Some(f))),
                Op::Bin(Bin::And, a, b) if m.types[inst.ty.0 as usize] == TypeDef::Int(1) => {
                    if a == g {
                        Some((b, None))
                    } else if b == g {
                        Some((a, None))
                    } else {
                        None
                    }
                }
                _ => None,
            }
        };

        struct Plan {
            score: usize,
            start: usize,
            end: usize,
            cond: V,
            hoisted: Vec<bool>,
            sunk: Vec<bool>,
            false_pre: Vec<bool>,
            is_g_sel: Vec<bool>,
            needs_phi: Vec<bool>,
        }

        let mut any_changed = false;
        // Cap total splits per module so pathological shaders stay fast.
        let mut splits = 0usize;
        let mut reached = self.reached();
        let n_init = self.insts.len();
        let mut def_block = vec![usize::MAX; n_init];
        for (ob, blk) in self.blocks.iter().enumerate() {
            if !reached[ob] {
                continue;
            }
            for &id in blk.phis.iter().chain(&blk.body) {
                def_block[id as usize] = ob;
            }
        }
        // `ext_use[u]` is true iff `u` is used outside `def_block[u].body`
        // (i.e. in another reachable block, in `def_block[u].phis`, or in `def_block[u].term`).
        let mut ext_use = vec![false; n_init];
        for (ob, blk) in self.blocks.iter().enumerate() {
            if !reached[ob] {
                continue;
            }
            for &p in &blk.phis {
                for_each_operand(&self.insts[p as usize].op, |v| {
                    if let V::Inst(u) = v {
                        ext_use[u as usize] = true;
                    }
                });
            }
            for &id in &blk.body {
                for_each_operand(&self.insts[id as usize].op, |v| {
                    if let V::Inst(u) = v && def_block[u as usize] != ob {
                        ext_use[u as usize] = true;
                    }
                });
            }
            if let Some(Term::CondBr(V::Inst(c), ..)) = blk.term {
                ext_use[c as usize] = true;
            }
        }
        // Reusable scratch map: cleared after every processed block so per-block cost is O(|b|).
        let mut pos_in_b = vec![usize::MAX; n_init];
        let mut work_blocks: Vec<usize> = (0..self.blocks.len()).collect();
        let mut wi = 0usize;

        while wi < work_blocks.len() && splits < 256 {
            let b = work_blocks[wi];
            wi += 1;
            if !reached[b] || self.blocks[b].body.len() < 12 {
                continue;
            }
            let body_len = self.blocks[b].body.len();
            let total_sels = self.blocks[b]
                .body
                .iter()
                .filter(|&&i| matches!(self.insts[i as usize].op, Op::Select(..)))
                .count();
            if total_sels < 4 {
                continue;
            }

            if pos_in_b.len() < self.insts.len() {
                pos_in_b.resize(self.insts.len(), usize::MAX);
            }
            for (pos, &i) in self.blocks[b].body.iter().enumerate() {
                pos_in_b[i as usize] = pos;
            }
            // Compute `last_use_in_b[pos]` in O(|b|) using precomputed `ext_use`:
            // `usize::MAX` if used in `b.phis`, `b.term`, or any other reachable block.
            let mut last_use_in_b = vec![0usize; body_len];
            for (pos, &i) in self.blocks[b].body.iter().enumerate() {
                if ext_use[i as usize] {
                    last_use_in_b[pos] = usize::MAX;
                }
                for_each_operand(&self.insts[i as usize].op, |v| {
                    if let V::Inst(u) = v
                        && pos_in_b[u as usize] != usize::MAX
                    {
                        let slot = &mut last_use_in_b[pos_in_b[u as usize]];
                        if *slot < pos {
                            *slot = pos;
                        }
                    }
                });
            }

            let mut best: Option<Plan> = None;
            let mut seg_start = 0usize;
            while seg_start < body_len {
                let mut seg_end = seg_start;
                while seg_end < body_len && is_allowed(self, self.blocks[b].body[seg_end]) {
                    seg_end += 1;
                }
                if seg_end >= seg_start + 8 {
                    let mut cond_sels: HashMap<V, Vec<usize>> = HashMap::new();
                    for pos in seg_start..seg_end {
                        let id = self.blocks[b].body[pos];
                        if let Op::Select(g, ..) = self.insts[id as usize].op
                            && matches!(g, V::Inst(_))
                        {
                            cond_sels.entry(g).or_default().push(pos);
                        }
                    }
                    let mut cond_list: Vec<(V, Vec<usize>)> = cond_sels
                        .into_iter()
                        .filter(|(_, v)| v.len() >= 4)
                        .collect();
                    cond_list.sort_by(|a, b| {
                        b.1.len().cmp(&a.1.len()).then_with(|| a.1[0].cmp(&b.1[0]))
                    });

                    for (g, sel_positions) in cond_list {
                        let g_pos = match g {
                            V::Inst(gi) => pos_in_b[gi as usize],
                            _ => usize::MAX,
                        };
                        let first_sel = sel_positions[0];
                        if g_pos != usize::MAX && g_pos >= first_sel {
                            continue;
                        }
                        let end = *sel_positions.last().unwrap();
                        let mut start = first_sel;
                        let min_start = if g_pos != usize::MAX {
                            seg_start.max(g_pos + 1)
                        } else {
                            seg_start
                        };
                        while start > min_start && last_use_in_b[start - 1] <= end {
                            start -= 1;
                        }
                        let span = end - start + 1;

                        // Step 1: Forward classification over `[start..=end]`.
                        // - `is_g_sel`: guarded by `g` (`select(g, t, f)` or `i1 and(g, x)`).
                        // - `can_hoist`: pure & depends only on `< start` / `can_hoist`.
                        // - `can_sink`: pure & depends only on `< start` / `can_hoist` / `is_g_sel` / `can_sink`.
                        let mut is_g_sel = vec![false; span];
                        let mut can_hoist = vec![false; span];
                        let mut can_sink = vec![false; span];
                        for pos in start..=end {
                            let id = self.blocks[b].body[pos];
                            let off = pos - start;
                            if as_guarded(self, id, g).is_some() {
                                is_g_sel[off] = true;
                                continue;
                            }
                            if is_pure_hoistable(self, id) {
                                let mut ch = true;
                                let mut cs = true;
                                for_each_operand(&self.insts[id as usize].op, |v| {
                                    if let V::Inst(u) = v {
                                        let up = pos_in_b[u as usize];
                                        if up != usize::MAX && up >= start && up <= end {
                                            let uo = up - start;
                                            if !can_hoist[uo] {
                                                ch = false;
                                                if !is_g_sel[uo] && !can_sink[uo] {
                                                    cs = false;
                                                }
                                            }
                                        }
                                    }
                                });
                                can_hoist[off] = ch;
                                can_sink[off] = cs;
                            }
                        }

                        // Step 2: Classify every escaping non-guarded instruction as
                        // `hoisted` (into `pre_b`) or `sunk` (into `merge_b`), and
                        // ensure every guarded `f` arm is available before `CondBr`.
                        let mut hoisted = vec![false; span];
                        let mut sunk = vec![false; span];
                        let mut false_pre = vec![false; span];
                        let mut needs_phi = vec![false; span];
                        let mut hoist_work: Vec<usize> = Vec::new();
                        let mut sink_work: Vec<usize> = Vec::new();
                        let mut false_pre_work: Vec<usize> = Vec::new();
                        let mut closed = true;

                        for (pos, &lu) in last_use_in_b
                            .iter()
                            .enumerate()
                            .take(end + 1)
                            .skip(start)
                        {
                            let off = pos - start;
                            if is_g_sel[off] {
                                if lu > end {
                                    needs_phi[off] = true;
                                }
                                let id = self.blocks[b].body[pos];
                                let (_, f) = as_guarded(self, id, g).unwrap();
                                if let Some(V::Inst(fu)) = f {
                                    let fp = pos_in_b[fu as usize];
                                    if fp != usize::MAX && fp >= start && fp <= end {
                                        let fo = fp - start;
                                        if !is_g_sel[fo] {
                                            if can_hoist[fo] {
                                                hoist_work.push(fp);
                                            } else if can_sink[fo] {
                                                false_pre_work.push(fp);
                                            } else {
                                                closed = false;
                                                break;
                                            }
                                        }
                                    }
                                }
                            } else if lu > end {
                                if can_hoist[off] {
                                    hoist_work.push(pos);
                                } else if can_sink[off] {
                                    sink_work.push(pos);
                                } else {
                                    closed = false;
                                    break;
                                }
                            }
                        }
                        if !closed {
                            continue;
                        }
                        while let Some(fp) = false_pre_work.pop() {
                            let fo = fp - start;
                            if false_pre[fo] || hoisted[fo] {
                                continue;
                            }
                            false_pre[fo] = true;
                            let id = self.blocks[b].body[fp];
                            // Only clone zero-cost bitcasts into `pre_b` (never clone ALU
                            // into `pre_b`, which extends live ranges across the branch).
                            if !matches!(self.insts[id as usize].op, Op::Cast(Cast::Bitcast, _)) {
                                closed = false;
                                break;
                            }
                            for_each_operand(&self.insts[id as usize].op, |v| {
                                if let V::Inst(u) = v {
                                    let up = pos_in_b[u as usize];
                                    if up != usize::MAX && up >= start && up <= end {
                                        let uo = up - start;
                                        if is_g_sel[uo] {
                                            // Resolved via `false_repl` in `pre_b`.
                                        } else if can_hoist[uo] {
                                            hoist_work.push(up);
                                        } else {
                                            false_pre_work.push(up);
                                        }
                                    }
                                }
                            });
                        }
                        if !closed {
                            continue;
                        }
                        while let Some(sp) = sink_work.pop() {
                            let so = sp - start;
                            if sunk[so] || hoisted[so] {
                                continue;
                            }
                            sunk[so] = true;
                            let id = self.blocks[b].body[sp];
                            for_each_operand(&self.insts[id as usize].op, |v| {
                                if let V::Inst(u) = v {
                                    let up = pos_in_b[u as usize];
                                    if up != usize::MAX && up >= start && up <= end {
                                        let uo = up - start;
                                        if is_g_sel[uo] {
                                            needs_phi[uo] = true;
                                        } else if can_hoist[uo] {
                                            hoist_work.push(up);
                                        } else {
                                            sink_work.push(up);
                                        }
                                    }
                                }
                            });
                        }
                        while let Some(hp) = hoist_work.pop() {
                            let ho = hp - start;
                            if hoisted[ho] {
                                continue;
                            }
                            hoisted[ho] = true;
                            let id = self.blocks[b].body[hp];
                            for_each_operand(&self.insts[id as usize].op, |v| {
                                if let V::Inst(u) = v {
                                    let up = pos_in_b[u as usize];
                                    if up != usize::MAX && up >= start && up <= end {
                                        hoist_work.push(up);
                                    }
                                }
                            });
                        }

                        // Step 3: Profitability check.
                        let mut n_sels = 0usize;
                        let mut n_reads = 0usize;
                        let mut n_work = 0usize;
                        let mut n_live_outs = 0usize;
                        for pos in start..=end {
                            let off = pos - start;
                            if hoisted[off] || sunk[off] {
                                continue;
                            }
                            n_work += 1;
                            let id = self.blocks[b].body[pos];
                            if is_expensive_read(self, id) {
                                n_reads += 1;
                            }
                            if is_g_sel[off] {
                                n_sels += 1;
                                if needs_phi[off] {
                                    n_live_outs += 1;
                                }
                            }
                        }
                        // Strictly require >= 4 skipped memory reads and <= 16 live-out PHIs:
                        // never split pure-ALU clusters (divergent BRA/BSSY/BSYNC overhead
                        // outweighs predicated ALU) and never emit 40..128-PHI live-range
                        // bombs that trigger Blackwell SM VGPR occupancy cliffs.
                        if n_live_outs == 0 || n_live_outs > 16 {
                            continue;
                        }
                        let profitable = n_reads >= 4
                            && n_sels >= 4
                            && n_sels >= n_live_outs * 2
                            && n_work >= n_live_outs * 3;
                        if !profitable {
                            continue;
                        }
                        let score = n_reads * 20 + n_work + n_sels;
                        if best.as_ref().is_none_or(|p| score > p.score) {
                            best = Some(Plan {
                                score,
                                start,
                                end,
                                cond: g,
                                hoisted,
                                sunk,
                                false_pre,
                                is_g_sel,
                                needs_phi,
                            });
                        }
                    }
                }
                seg_start = seg_end + 1;
            }

            let Some(plan) = best else {
                for &i in &self.blocks[b].body {
                    pos_in_b[i as usize] = usize::MAX;
                }
                continue;
            };
            let Plan {
                start,
                end,
                cond: g,
                hoisted,
                sunk,
                false_pre,
                is_g_sel,
                needs_phi,
                ..
            } = plan;
            let span = end - start + 1;

            // Compute which `sunk` instructions are also consumed inside `then_b`
            // (so we keep the original in `then_b` and clone a pure copy in `merge_b`).
            let mut used_in_then = vec![false; span];
            for pos in (start..=end).rev() {
                let off = pos - start;
                if hoisted[off] {
                    continue;
                }
                if !sunk[off] || used_in_then[off] {
                    let id = self.blocks[b].body[pos];
                    if is_g_sel[off] {
                        let (t, _) = as_guarded(self, id, g).unwrap();
                        if let V::Inst(tu) = t {
                            let tp = pos_in_b[tu as usize];
                            if tp != usize::MAX && tp >= start && tp <= end {
                                used_in_then[tp - start] = true;
                            }
                        }
                    } else {
                        for_each_operand(&self.insts[id as usize].op, |v| {
                            if let V::Inst(u) = v {
                                let up = pos_in_b[u as usize];
                                if up != usize::MAX && up >= start && up <= end {
                                    used_in_then[up - start] = true;
                                }
                            }
                        });
                    }
                }
            }

            // Perform the 100% bit-exact CFG split: `b` -> `CondBr(g, then_b, merge_b)`.
            let orig_term = self.blocks[b].term;
            let orig_body = std::mem::take(&mut self.blocks[b].body);
            let then_b = self.new_block();
            let merge_b = self.new_block();

            // Update successor blocks' phi predecessor references: `b -> merge_b`.
            for &succ in successors(orig_term).iter() {
                for &p in &self.blocks[succ].phis {
                    if let Op::Phi(inc) = &mut self.insts[p as usize].op {
                        for (_, from) in inc.iter_mut() {
                            if *from == b {
                                *from = merge_b;
                            }
                        }
                    }
                }
            }

            // Build `b` (`pre_b`): `[..start]` + hoisted pure instructions (+ `false_pre`
            // clones appended during the forward walk below).
            let mut pre_body = Vec::with_capacity(start + span);
            pre_body.extend_from_slice(&orig_body[..start]);
            for (off, &is_h) in hoisted.iter().enumerate() {
                if is_h {
                    pre_body.push(orig_body[start + off]);
                }
            }

            // Build `then_b`, collect `live_outs` (for `merge_b` phis), and collect `sunk`.
            let mut then_repl: Vec<Option<V>> = vec![None; self.insts.len()];
            let mut false_repl: Vec<Option<V>> = vec![None; self.insts.len()];
            let mut out_repl: Vec<Option<V>> = vec![None; self.insts.len()];
            let mut then_body = Vec::with_capacity(span);
            let mut live_outs: Vec<(u32, V, V)> = Vec::new();
            let mut sunk_list: Vec<(u32, bool)> = Vec::new(); // `(orig_id, also_in_then)`

            for (pos, &id) in orig_body.iter().enumerate().take(end + 1).skip(start) {
                let off = pos - start;
                if hoisted[off] {
                    continue;
                }
                if is_g_sel[off] {
                    let (t, f) = as_guarded(self, id, g).unwrap();
                    let t_res = resolve(&then_repl, t);
                    let f_res = match f {
                        Some(fv) => resolve(&false_repl, fv),
                        None => self.bool(false),
                    };
                    then_repl[id as usize] = Some(t_res);
                    false_repl[id as usize] = Some(f_res);
                    if needs_phi[off] {
                        live_outs.push((id, t_res, f_res));
                    }
                    continue;
                }
                // If `false_pre[off]` is needed to materialize the `g == false` arm of a
                // later guarded select, emit a pure clone in `pre_body` using `false_repl`
                // BEFORE `self.insts[id]` is remapped for `then_b`.
                if false_pre[off] {
                    let ty = self.insts[id as usize].ty;
                    let flags = self.insts[id as usize].flags;
                    let mut f_op = self.insts[id as usize].op.clone();
                    map_operands(&mut f_op, |v| resolve(&false_repl, v));
                    let f_clone_id = self.insts.len() as u32;
                    self.insts.push(super::Inst { ty, op: f_op, flags });
                    self.clone_census_provenance(id, f_clone_id);
                    false_repl.resize(self.insts.len(), None);
                    false_repl[id as usize] = Some(V::Inst(f_clone_id));
                    out_repl.resize(self.insts.len(), None);
                    then_repl.resize(self.insts.len(), None);
                    pre_body.push(f_clone_id);
                }
                if sunk[off] {
                    let also_then = used_in_then[off];
                    sunk_list.push((id, also_then));
                    if !also_then {
                        continue;
                    }
                }
                // Inside `then_b`: remap operands through `then_repl`.
                // Note: if `sunk && also_then`, keep the original `op` for cloning below
                // by cloning BEFORE rewriting `self.insts[id]`.
                if sunk[off] {
                    let ty = self.insts[id as usize].ty;
                    let flags = self.insts[id as usize].flags;
                    let orig_op = self.insts[id as usize].op.clone();
                    map_operands(&mut self.insts[id as usize].op, |v| resolve(&then_repl, v));
                    then_body.push(id);
                    // Allocate the `merge_b` clone with the un-remapped `orig_op`;
                    // we will remap its operands with `out_repl` after phis are created.
                    let clone_id = self.insts.len() as u32;
                    self.insts.push(super::Inst { ty, op: orig_op, flags });
                    self.clone_census_provenance(id, clone_id);
                    out_repl.resize(self.insts.len(), None);
                    false_repl.resize(self.insts.len(), None);
                    then_repl.resize(self.insts.len(), None);
                    out_repl[id as usize] = Some(V::Inst(clone_id));
                } else {
                    map_operands(&mut self.insts[id as usize].op, |v| resolve(&then_repl, v));
                    then_body.push(id);
                }
            }
            self.blocks[b].body = pre_body;
            self.blocks[b].term = Some(Term::CondBr(g, then_b, merge_b));
            self.blocks[then_b].body = then_body;
            self.blocks[then_b].term = Some(Term::Br(merge_b));

            // Create `merge_b` phis for every live-out guarded select.
            for &(sel_id, t_res, f_res) in &live_outs {
                let ty = self.insts[sel_id as usize].ty;
                let phi = self.phi(merge_b, ty);
                self.set_phi(phi, vec![(t_res, then_b), (f_res, b)]);
                out_repl.resize(self.insts.len(), None);
                out_repl[sel_id as usize] = Some(phi);
            }

            // Build `merge_b.body`: sunk pure instructions (remapped via `out_repl`) + tail.
            let mut merge_body = Vec::with_capacity(sunk_list.len() + orig_body.len() - end - 1);
            for &(orig_id, also_then) in &sunk_list {
                let target_id = if also_then {
                    match out_repl[orig_id as usize] {
                        Some(V::Inst(cid)) => cid,
                        _ => unreachable!(),
                    }
                } else {
                    orig_id
                };
                map_operands(&mut self.insts[target_id as usize].op, |v| {
                    resolve(&out_repl, v)
                });
                merge_body.push(target_id);
            }
            merge_body.extend_from_slice(&orig_body[end + 1..]);
            self.blocks[merge_b].body = merge_body;
            self.blocks[merge_b].term = orig_term;

            // Rewrite all external uses of live-out selects and cloned sunk insts
            // across every block except `then_b` (and never `merge_b.phis`, which
            // were just constructed from `then_repl`/`false_repl`).
            let n_blocks = self.blocks.len();
            for ob in 0..n_blocks {
                if ob == then_b {
                    continue;
                }
                if ob != merge_b {
                    let phis_len = self.blocks[ob].phis.len();
                    for pi in 0..phis_len {
                        let p = self.blocks[ob].phis[pi];
                        map_operands(&mut self.insts[p as usize].op, |v| resolve(&out_repl, v));
                    }
                }
                let blen = self.blocks[ob].body.len();
                for bi in 0..blen {
                    let id = self.blocks[ob].body[bi];
                    map_operands(&mut self.insts[id as usize].op, |v| resolve(&out_repl, v));
                }
                if let Some(Term::CondBr(c, t, f)) = self.blocks[ob].term {
                    self.blocks[ob].term = Some(Term::CondBr(resolve(&out_repl, c), t, f));
                }
            }

            // Clear reusable `pos_in_b` entries for `orig_body` and update
            // `reached`, `def_block`, and `ext_use` incrementally for `b`, `then_b`, `merge_b`.
            for &id in &orig_body {
                pos_in_b[id as usize] = usize::MAX;
            }
            reached.resize(self.blocks.len(), true);
            def_block.resize(self.insts.len(), usize::MAX);
            ext_use.resize(self.insts.len(), false);
            for &(sel_id, _, _) in &live_outs {
                if let Some(V::Inst(phi_id)) = out_repl[sel_id as usize] {
                    ext_use[phi_id as usize] = ext_use[sel_id as usize];
                }
            }
            for &(orig_id, also_then) in &sunk_list {
                if also_then && let Some(V::Inst(cid)) = out_repl[orig_id as usize] {
                    ext_use[cid as usize] = ext_use[orig_id as usize];
                }
            }
            for blk_id in [b, then_b, merge_b] {
                for &id in self.blocks[blk_id]
                    .phis
                    .iter()
                    .chain(&self.blocks[blk_id].body)
                {
                    def_block[id as usize] = blk_id;
                }
            }
            for blk_id in [b, then_b, merge_b] {
                for &p in &self.blocks[blk_id].phis {
                    for_each_operand(&self.insts[p as usize].op, |v| {
                        if let V::Inst(u) = v {
                            ext_use[u as usize] = true;
                        }
                    });
                }
                for &id in &self.blocks[blk_id].body {
                    for_each_operand(&self.insts[id as usize].op, |v| {
                        if let V::Inst(u) = v && def_block[u as usize] != blk_id {
                            ext_use[u as usize] = true;
                        }
                    });
                }
                if let Some(Term::CondBr(V::Inst(c), ..)) = self.blocks[blk_id].term {
                    ext_use[c as usize] = true;
                }
            }

            // Re-queue `merge_b` and `b` for additional independent clusters.
            work_blocks.push(merge_b);
            if start >= 12 {
                work_blocks.push(b);
            }
            splits += 1;
            any_changed = true;
        }
        any_changed
    }

    /// See [`Usage`]: over the blocks reached from the entry.
    pub(crate) fn usage(&self) -> Usage {
        let mut u = Usage::default();
        let reached = self.reached();
        let wide = |ty: Ty| self.types[ty.0 as usize] == TypeDef::Int(64);
        // The first field of a handle's annotation: its kind, with the UAV
        // bit; the second: the component type and count.
        let annotation = |h: V| -> Option<(i64, i64)> {
            let V::Inst(a) = h else { return None };
            let Op::Call(f, args) = &self.insts[a as usize].op else {
                return None;
            };
            if self.funcs[*f as usize].name != "dx.op.annotateHandle" {
                return None;
            }
            let V::Const(props) = *args.get(2)? else {
                return None;
            };
            let Const::Aggregate(fields) = &self.consts[props as usize].1 else {
                return None;
            };
            match (
                &self.consts[fields[0] as usize].1,
                &self.consts[fields[1] as usize].1,
            ) {
                (Const::Int(kind), Const::Int(components)) => Some((*kind, *components)),
                _ => None,
            }
        };
        for (_, blk) in self.blocks.iter().enumerate().filter(|(b, _)| reached[*b]) {
            for &i in blk.phis.iter().chain(&blk.body) {
                let inst = &self.insts[i as usize];
                u.int64 |= wide(inst.ty);
                for_each_operand(&inst.op, |v| u.int64 |= wide(self.type_of(v)));
                let Op::Call(f, args) = &inst.op else {
                    continue;
                };
                let name = self.funcs[*f as usize].name.as_str();
                let name = name.strip_prefix("dx.op.").unwrap_or(name);
                if name.starts_with("wave") || name.starts_with("quad") {
                    u.wave_ops = true;
                } else if name == "createHandleFromHeap" {
                    match args.get(2).and_then(|&s| self.int_k(s)) {
                        Some((_, 0)) => u.heap_views = true,
                        _ => u.heap_samplers = true,
                    }
                } else if name == "annotateHandle" {
                    u.rovs |= annotation(V::Inst(i)).is_some_and(|(kind, _)| kind & 0x2000 != 0);
                } else if name == "discard" {
                    u.discard = true;
                } else if name.starts_with("rawBufferStore")
                    || name.starts_with("bufferStore")
                    || name.starts_with("textureStore")
                    || name == "bufferUpdateCounter"
                {
                    u.uav_writes = true;
                } else if name.starts_with("atomic") {
                    u.uav_writes = true;
                    if name.ends_with(".i64") {
                        u.atomic64 = true;
                    }
                } else if name == "allocateRayQuery" || name.starts_with("rayQuery_") {
                    u.raytracing_tier_1_1 = true;
                } else if name.starts_with("textureLoad") || name.starts_with("bufferLoad") {
                    u.typed_uav_loads |= args.get(1).and_then(|&h| annotation(h)).is_none_or(
                        |(kind, components)| kind & 0x1000 != 0 && components >> 8 & 0xff > 1,
                    );
                }
            }
        }
        u
    }

    /// A constant table no remaining load reads leaves the module (the
    /// validator refuses an internal declaration nothing uses). Shared
    /// memory stays declared whether it is read or not.
    fn drop_unused_tables(&mut self) {
        let mut used: Vec<bool> = self.globals.iter().map(|g| g.init.is_none()).collect();
        if used.iter().all(|&u| u) {
            return;
        }
        for blk in &self.blocks {
            for &i in blk.phis.iter().chain(&blk.body) {
                for_each_operand(&self.insts[i as usize].op, |v| {
                    if let V::Global(g) = v {
                        used[g as usize] = true;
                    }
                });
            }
        }
        for md in &self.mds {
            if let MdDef::Value(_, V::Global(g)) = md {
                used[*g as usize] = true;
            }
        }
        if used.iter().all(|&u| u) {
            return;
        }
        let mut new = vec![u32::MAX; used.len()];
        for (next, (old, _)) in used.iter().enumerate().filter(|u| *u.1).enumerate() {
            new[old] = next as u32;
        }
        let mut old = 0;
        self.globals.retain(|_| {
            old += 1;
            used[old - 1]
        });
        let renumber = |v: V| match v {
            V::Global(g) if used[g as usize] => V::Global(new[g as usize]),
            v => v,
        };
        for inst in &mut self.insts {
            map_operands(&mut inst.op, renumber);
        }
        for md in &mut self.mds {
            if let MdDef::Value(_, v) = md {
                *v = renumber(*v);
            }
        }
    }

    /// Declarations no remaining call names leave the module (the validator
    /// refuses an external function nothing uses); the others keep their
    /// order, so `main` stays function 0.
    fn drop_unused_functions(&mut self) {
        let mut used: Vec<bool> = self.funcs.iter().map(|f| f.body).collect();
        for blk in &self.blocks {
            for &i in blk.phis.iter().chain(&blk.body) {
                if let Op::Call(f, _) = self.insts[i as usize].op {
                    used[f as usize] = true;
                }
            }
        }
        for md in &self.mds {
            if let MdDef::Value(_, V::Func(f)) = md {
                used[*f as usize] = true;
            }
        }
        if used.iter().all(|&u| u) {
            return;
        }
        let mut new = vec![u32::MAX; used.len()];
        for (next, (old, _)) in used.iter().enumerate().filter(|u| *u.1).enumerate() {
            new[old] = next as u32;
        }
        let mut old = 0;
        self.funcs.retain(|_| {
            old += 1;
            used[old - 1]
        });
        self.func_ids = self
            .funcs
            .iter()
            .enumerate()
            .map(|(i, f)| (f.name.clone(), i as u32))
            .collect();
        // Instructions that left their block keep a stale number: nothing
        // reads them again.
        for inst in &mut self.insts {
            if let Op::Call(f, _) = &mut inst.op
                && used[*f as usize]
            {
                *f = new[*f as usize];
            }
        }
        for md in &mut self.mds {
            if let MdDef::Value(_, V::Func(f)) = md {
                *f = new[*f as usize];
            }
        }
    }

    /// True for DXIL screen-space derivative intrinsics (`dx.op.unary.*`
    /// opcodes 83..=86: `DerivCoarseX/Y`, `DerivFineX/Y`), which read
    /// neighbouring quad lanes and must not cross control flow (`#3920`).
    pub(super) fn is_derivative_call(&self, f: u32, args: &[V]) -> bool {
        self.funcs
            .get(f as usize)
            .is_some_and(|func| func.name.starts_with("dx.op.unary."))
            && args
                .first()
                .and_then(|&v| self.int_value(v))
                .is_some_and(|code| matches!(code, 83..=86))
    }

    /// If `v` is an instruction calling `dx.op.<...>` named `name`, returns its arguments.
    pub(super) fn value_call_args(&self, v: V, name: &str) -> Option<&[V]> {
        let V::Inst(id) = v else {
            return None;
        };
        let Op::Call(f, args) = &self.insts.get(id as usize)?.op else {
            return None;
        };
        (self.funcs.get(*f as usize)?.name == name).then_some(args.as_slice())
    }

    /// Rewrites all uses of replaced SSA values across every block's phis,
    /// body instructions, and branch terminators.
    fn rewrite_values(&mut self, repl: &[Option<V>]) {
        for blk in &mut self.blocks {
            for &id in blk.phis.iter().chain(&blk.body) {
                map_operands(&mut self.insts[id as usize].op, |v| resolve(repl, v));
            }
            if let Some(Term::CondBr(c, t, f)) = blk.term {
                blk.term = Some(Term::CondBr(resolve(repl, c), t, f));
            }
        }
    }

    /// Returns `Some(x)` if `v` is `Xor(x, true)` or `Xor(true, x)`.
    fn bool_not(&self, v: V) -> Option<V> {
        let V::Inst(id) = v else {
            return None;
        };
        let Op::Bin(Bin::Xor, a, b) = self.insts.get(id as usize)?.op else {
            return None;
        };
        if self.int_k(a) == Some((1, 1)) {
            Some(b)
        } else if self.int_k(b) == Some((1, 1)) {
            Some(a)
        } else {
            None
        }
    }

    /// If `v` is `dx.op.waveReadLaneFirst.*(op, arg)`, returns `Some(arg)`.
    fn wave_rlf_arg(&self, v: V) -> Option<V> {
        let V::Inst(id) = v else {
            return None;
        };
        let Op::Call(f, args) = &self.insts.get(id as usize)?.op else {
            return None;
        };
        self.funcs
            .get(*f as usize)?
            .name
            .starts_with("dx.op.waveReadLaneFirst.")
            .then(|| args.get(1).copied())
            .flatten()
    }

    /// Returns `Some((f, args))` if `id` is an explicit-LOD read-only SRV
    /// texture/typed-buffer read (`textureLoad`, `sampleLevel`,
    /// `sampleCmpLevelZero`, `bufferLoad`) independent of derivatives.
    pub(super) fn material_read(&self, id: u32) -> Option<(u32, &[V])> {
        let Op::Call(f, args) = &self.insts[id as usize].op else {
            return None;
        };
        let op = self.funcs[*f as usize]
            .name
            .strip_prefix("dx.op.")?
            .split('.')
            .next()?;
        if !matches!(
            op,
            "textureLoad" | "sampleLevel" | "sampleCmpLevelZero" | "bufferLoad"
        ) {
            return None;
        }
        let [_, _, V::Const(props)] = self.value_call_args(*args.get(1)?, "dx.op.annotateHandle")?
        else {
            return None;
        };
        let Const::Aggregate(words) = &self.consts[*props as usize].1 else {
            return None;
        };
        // Exclude UAV/ROV/coherent properties, raw and structured buffers.
        matches!(self.int_k(V::Const(*words.first()?)), Some((32, 1..=7 | 9 | 10)))
            .then_some((*f, args))
    }

    /// Returns `true` when `id` is a `dx.op.rawBufferLoad.*` from an SRV handle
    /// (not a UAV/coherent handle).
    fn is_raw_srv_load(&self, id: u32) -> bool {
        let Op::Call(f, args) = &self.insts[id as usize].op else {
            return false;
        };
        if !self.funcs[*f as usize].name.starts_with("dx.op.rawBufferLoad.") {
            return false;
        }
        let Some(&handle) = args.get(1) else {
            return false;
        };
        let Some([_, _, V::Const(props)]) = self.value_call_args(handle, "dx.op.annotateHandle") else {
            return false;
        };
        let Const::Aggregate(words) = &self.consts[*props as usize].1 else {
            return false;
        };
        words
            .first()
            .and_then(|&w| self.int_k(V::Const(w)))
            .is_some_and(|(bits, kind)| bits == 32 && (kind & 0x1000) == 0)
    }

    /// Whether strict wave uniformity analysis is enabled (`VICTORY_WAVE_UNIFORM_OPT`,
    /// default on).
    pub(super) fn wave_uniform_mode(&self) -> (bool, bool) {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let enabled = *ON.get_or_init(|| {
            !matches!(
                std::env::var("VICTORY_WAVE_UNIFORM_OPT")
                    .ok()
                    .as_deref()
                    .map(str::trim),
                Some(v)
                    if v == "0"
                        || v.eq_ignore_ascii_case("off")
                        || v.eq_ignore_ascii_case("false")
            )
        });
        (enabled, enabled)
    }

    fn is_helper_lane(&self, v: V) -> bool {
        self.value_call_args(v, "dx.op.isHelperLane.i1")
            .is_some_and(|a| a.first().and_then(|&op| self.int_value(op)) == Some(221))
    }

    pub(super) fn wave_uniformity(&self) -> WaveUniform {
        let strict = self.wave_uniform_mode().0;
        let ni = self.insts.len();
        let nb = self.blocks.len();
        let mut uni = vec![false; ni];
        let tree = (!self.blocks.is_empty()).then(|| self.dominator_tree());
        let mut def_block = vec![usize::MAX; ni];
        let mut block_of = vec![usize::MAX; ni];
        for (b, blk) in self.blocks.iter().enumerate() {
            for &p in &blk.phis {
                def_block[p as usize] = b;
            }
            for &i in blk.phis.iter().chain(&blk.body) {
                block_of[i as usize] = b;
            }
        }
        let mut loops: Vec<Vec<bool>> = Vec::new();
        let mut loops_of: Vec<Vec<u32>> = vec![Vec::new(); nb];
        if strict
            && let Some(tree) = &tree
        {
            let mut work = Vec::new();
            for &h in &tree.order {
                let tails: Vec<usize> = tree.preds[h]
                    .iter()
                    .copied()
                    .filter(|&p| p < nb && tree.dominates(h, p))
                    .collect();
                if tails.is_empty() {
                    continue;
                }
                let mut inside = vec![false; nb];
                inside[h] = true;
                work.clear();
                for t in tails {
                    if !inside[t] {
                        inside[t] = true;
                        work.push(t);
                    }
                }
                while let Some(b) = work.pop() {
                    for &q in &tree.preds[b] {
                        if q < nb && !inside[q] {
                            inside[q] = true;
                            work.push(q);
                        }
                    }
                }
                for b in (0..nb).filter(|&b| inside[b]) {
                    loops_of[b].push(loops.len() as u32);
                }
                loops.push(inside);
            }
        }
        let mut state = WaveUniform {
            uni: Vec::new(),
            block_of,
            loops_of,
            loops,
            apart: Vec::new(),
        };
        state.apart = vec![false; state.loops.len()];
        let op_uniform = |id: u32, uni: &[bool], state: &WaveUniform| -> bool {
            let here = state.block_of[id as usize];
            let is_u_at = |v: V, read: usize| match v {
                V::Const(_) | V::Global(_) | V::Func(_) => true,
                V::Inst(i) => {
                    uni[i as usize]
                        && (!strict || state.together(state.block_of[i as usize], read))
                }
            };
            let is_u = |v: V| is_u_at(v, here);
            match &self.insts[id as usize].op {
                Op::Bin(_, a, b) | Op::Cmp(_, a, b) => is_u(*a) && is_u(*b),
                Op::Cast(_, v) | Op::Extract(v, _) => is_u(*v),
                Op::Select(c, t, f) => {
                    (is_u(*t) && is_u(*f))
                        && (is_u(*c)
                            || self.wave_rlf_arg(*t) == Some(*f)
                            || self.wave_rlf_arg(*f) == Some(*t))
                        && !self.is_helper_lane(*c)
                        && !self.bool_not(*c).is_some_and(|nc| self.is_helper_lane(nc))
                }
                Op::Phi(incoming) => {
                    let Some(ref tree) = tree else {
                        return false;
                    };
                    let b = def_block[id as usize];
                    if b == usize::MAX || b == 0 || tree.idom[b] == usize::MAX {
                        return false;
                    }
                    if !incoming
                        .iter()
                        .all(|&(v, from)| is_u_at(v, if from < nb { from } else { here }))
                    {
                        return false;
                    }
                    let n_blocks = self.blocks.len();
                    let mut visited = vec![false; n_blocks];
                    let mut can_escape = vec![false; n_blocks];
                    let mut region = Vec::new();
                    let mut stack = Vec::new();
                    for &(_, pred) in incoming {
                        if pred >= n_blocks || tree.idom[pred] == usize::MAX {
                            return false;
                        }
                        let stop = if tree.dominates(b, pred) {
                            b
                        } else {
                            tree.idom[b]
                        };
                        for &u in &region {
                            visited[u] = false;
                            can_escape[u] = false;
                        }
                        region.clear();
                        stack.clear();
                        stack.push(pred);
                        visited[pred] = true;
                        region.push(pred);
                        while let Some(x) = stack.pop() {
                            if x == stop {
                                continue;
                            }
                            if x == 0 {
                                return false;
                            }
                            for &p in &tree.preds[x] {
                                if !visited[p] {
                                    visited[p] = true;
                                    region.push(p);
                                    stack.push(p);
                                }
                            }
                        }
                        let mut changed_esc = true;
                        while changed_esc {
                            changed_esc = false;
                            for &u in &region {
                                if u == pred || u == stop || can_escape[u] {
                                    continue;
                                }
                                let escapes = successors(self.blocks[u].term).iter().any(|&s| {
                                    !visited[s]
                                        || (stop == b && s == stop)
                                        || (s != pred && s != stop && can_escape[s])
                                });
                                if escapes {
                                    can_escape[u] = true;
                                    changed_esc = true;
                                }
                            }
                        }
                        for &x in &region {
                            let Some(Term::CondBr(c, t, f)) = self.blocks[x].term else {
                                continue;
                            };
                            if is_u_at(c, x) {
                                continue;
                            }
                            if x == pred || x == stop {
                                return false;
                            }
                            if !visited[t]
                                || !visited[f]
                                || (stop == b && (t == stop || f == stop))
                                || can_escape[t]
                                || can_escape[f]
                            {
                                return false;
                            }
                        }
                    }
                    true
                }
                Op::Call(f, args) => {
                    let Some(func) = self.funcs.get(*f as usize) else {
                        return false;
                    };
                    let name = func.name.as_str();
                    let short = name.strip_prefix("dx.op.").unwrap_or(name);
                    if short.starts_with("groupId.")
                        || short.starts_with("waveReadLaneFirst.")
                        || short.starts_with("waveActiveAllEqual.")
                        || short.starts_with("waveActiveOp.")
                        || short.starts_with("waveActiveBit.")
                        || short == "waveAnyTrue"
                        || short == "waveAllTrue"
                        || short == "waveActiveBallot"
                        || short == "createHandleFromBinding"
                    {
                        true
                    } else if short.starts_with("cbufferLoadLegacy.") {
                        args.get(1).is_some_and(|&h| is_u(h))
                            && args.get(2).is_some_and(|&row| is_u(row))
                    } else if short == "createHandleFromHeap" {
                        args.get(3).is_some_and(|&nu| self.int_k(nu) == Some((1, 0)))
                            || args.get(1).is_some_and(|&idx| is_u(idx))
                    } else if short == "annotateHandle" {
                        args.get(1).is_some_and(|&h| is_u(h))
                    } else if short.starts_with("waveReadLaneAt.") {
                        args.get(2).is_some_and(|&lane| is_u(lane))
                    } else if short.starts_with("rawBufferLoad.") {
                        self.is_raw_srv_load(id)
                            && args.get(1).is_some_and(|&h| is_u(h))
                            && args.get(2).is_some_and(|&idx| is_u(idx))
                            && args.get(3).is_none_or(|&off| {
                                matches!(
                                    off,
                                    V::Const(c) if matches!(self.consts[c as usize].1, Const::Undef)
                                ) || is_u(off)
                            })
                    } else if (short.starts_with("unary.") && !self.is_derivative_call(*f, args))
                        || short.starts_with("unaryBits.")
                        || short.starts_with("binary.")
                        || short.starts_with("tertiary.")
                        || short.starts_with("isSpecialFloat.")
                        || short.starts_with("dot")
                    {
                        args.iter().skip(1).all(|&a| is_u(a))
                    } else if strict
                        && (short == "waveGetLaneCount" || short == "waveAllBitCount")
                    {
                        true
                    } else if strict
                        && (short.starts_with("quaternary.")
                            || short.starts_with("legacyF16ToF32")
                            || short.starts_with("legacyF32ToF16")
                            || short == "getDimensions")
                    {
                        args.iter().skip(1).all(|&a| is_u(a))
                    } else {
                        false
                    }
                }
                _ => false,
            }
        };
        for id in 0..self.insts.len() as u32 {
            if state.block_of[id as usize] == usize::MAX {
                continue;
            }
            if matches!(
                self.insts[id as usize].op,
                Op::Bin(..)
                    | Op::Cmp(..)
                    | Op::Cast(..)
                    | Op::Extract(..)
                    | Op::Select(..)
                    | Op::Phi(..)
                    | Op::Call(..)
            ) {
                uni[id as usize] = true;
            }
        }
        loop {
            let mut changed = false;
            for (b, blk) in self.blocks.iter().enumerate() {
                if state.loops_of[b].is_empty() {
                    continue;
                }
                let Some(Term::CondBr(c, _, _)) = blk.term else {
                    continue;
                };
                let shared = match c {
                    V::Inst(i) => {
                        uni[i as usize] && state.together(state.block_of[i as usize], b)
                    }
                    _ => true,
                };
                if !shared {
                    for &l in &state.loops_of[b] {
                        if !state.apart[l as usize] {
                            state.apart[l as usize] = true;
                            changed = true;
                        }
                    }
                }
            }
            for id in 0..self.insts.len() as u32 {
                if uni[id as usize] && !op_uniform(id, &uni, &state) {
                    uni[id as usize] = false;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        state.uni = uni;
        state
    }

    /// `#1065`: folds legacy zero guards on scaled unpacked integer channels:
    /// `Select(OEQ(UiToFp/SiToFp(x), +0.0), +0.0, Mul(conv, pos_normal_k))` -> `Mul(...)`.
    /// An integer-to-float conversion yields only `+0.0` or a finite normal number,
    /// and `+0.0 * pos_normal_k == +0.0` bit-for-bit in IEEE-754.
    pub(crate) fn fold_scaled_integer_guards(&mut self) {
        let mut replacements = None;
        for block in &self.blocks {
            for &id in &block.body {
                let Op::Select(V::Inst(test), zero, V::Inst(product)) =
                    self.insts[id as usize].op
                else {
                    continue;
                };
                if self.f32_value(zero).map(f32::to_bits) != Some(0) {
                    continue;
                }
                let Op::Cmp(pred::OEQ, lhs, rhs) = self.insts[test as usize].op else {
                    continue;
                };
                let x = if rhs == zero {
                    lhs
                } else if lhs == zero {
                    rhs
                } else {
                    continue;
                };
                let V::Inst(convert) = x else { continue };
                if !matches!(
                    self.insts[convert as usize].op,
                    Op::Cast(Cast::UiToFp | Cast::SiToFp, _)
                ) {
                    continue;
                }
                let Op::Bin(Bin::Mul, a, b) = self.insts[product as usize].op else {
                    continue;
                };
                let scale = if a == x {
                    b
                } else if b == x {
                    a
                } else {
                    continue;
                };
                if self
                    .f32_value(scale)
                    .is_some_and(|k| k > 0.0 && k.is_normal())
                {
                    let repl = replacements.get_or_insert_with(|| vec![None; self.insts.len()]);
                    repl[id as usize] = Some(V::Inst(product));
                }
            }
        }
        if let Some(repl) = replacements {
            self.rewrite_values(&repl);
        }
    }

    /// `#2512`: intra-block idempotent `dx.op.discard` deduplication for the
    /// exact same SSA predicate, preserving the first occurrence relative to
    /// every side effect, and dropping `discard(false)` no-ops.
    pub(crate) fn dedup_discards(&mut self) {
        let Some(discard) = self.funcs.iter().position(|f| f.name == "dx.op.discard") else {
            return;
        };
        let mut seen = Vec::new();
        for b in 0..self.blocks.len() {
            seen.clear();
            let mut body = std::mem::take(&mut self.blocks[b].body);
            body.retain(|&id| {
                let Op::Call(f, args) = &self.insts[id as usize].op else {
                    return true;
                };
                if *f as usize != discard || args.len() != 2 {
                    return true;
                }
                let cond = args[1];
                if self.int_k(cond) == Some((1, 0)) || seen.contains(&cond) {
                    return false;
                }
                if matches!(cond, V::Inst(_)) {
                    seen.push(cond);
                }
                true
            });
            self.blocks[b].body = body;
        }
    }

    fn barrier_mode(&self, inst_idx: u32) -> Option<u32> {
        let Op::Call(f, args) = &self.insts[inst_idx as usize].op else {
            return None;
        };
        if self.funcs[*f as usize].name != "dx.op.barrier" || args.len() != 2 {
            return None;
        }
        self.int_k(args[1]).map(|(_, m)| m as u32)
    }

    /// `#2512`: drops redundant back-to-back `dx.op.barrier` calls within a
    /// block when no memory read or write stands between them and one barrier's
    /// fence flags cover the other.
    pub(crate) fn dedup_barriers(&mut self) {
        let effects = self.effects();
        for b in 0..self.blocks.len() {
            if self.blocks[b].body.len() < 2 {
                continue;
            }
            let mut body = std::mem::take(&mut self.blocks[b].body);
            let mut keep = vec![true; body.len()];
            let mut last: Option<(usize, u32)> = None;
            let mut changed = false;
            for (pos, &inst_idx) in body.iter().enumerate() {
                if let Some(mode) = self.barrier_mode(inst_idx) {
                    if let Some((prev_pos, prev_mode)) = last {
                        if (prev_mode & mode) == mode {
                            keep[pos] = false;
                            changed = true;
                        } else if (prev_mode & mode) == prev_mode {
                            keep[prev_pos] = false;
                            last = Some((pos, mode));
                            changed = true;
                        } else {
                            last = Some((pos, mode));
                        }
                    } else {
                        last = Some((pos, mode));
                    }
                } else {
                    let sync_break = match &self.insts[inst_idx as usize].op {
                        Op::Load(..)
                        | Op::VolatileLoad(..)
                        | Op::Store(..)
                        | Op::AtomicRmw(..)
                        | Op::CmpXchg(..) => true,
                        Op::Call(f, _) => {
                            self.funcs[*f as usize].name == "dx.op.barrier"
                                || matches!(
                                    self.class(&effects, inst_idx),
                                    Effect::Reads | Effect::Writes
                                )
                        }
                        _ => false,
                    };
                    if sync_break {
                        last = None;
                    }
                }
            }
            if changed {
                let mut k = 0;
                body.retain(|_| {
                    let r = keep[k];
                    k += 1;
                    r
                });
            }
            self.blocks[b].body = body;
        }
    }

    fn loop_depths(&self, tree: &Tree) -> Vec<u32> {
        let nb = self.blocks.len();
        let mut depth = vec![0u32; nb];
        let mut headers: FxMap<usize, Vec<usize>> = FxMap::default();
        for &h in &tree.order {
            for &p in &tree.preds[h] {
                if tree.dominates(h, p) {
                    headers.entry(h).or_default().push(p);
                }
            }
        }
        let mut in_loop = vec![false; nb];
        let mut work = Vec::new();
        for (h, tails) in headers {
            in_loop.fill(false);
            in_loop[h] = true;
            work.clear();
            for t in tails {
                if !in_loop[t] {
                    in_loop[t] = true;
                    work.push(t);
                }
            }
            while let Some(b) = work.pop() {
                for &p in &tree.preds[b] {
                    if p < nb && !in_loop[p] {
                        in_loop[p] = true;
                        work.push(p);
                    }
                }
            }
            for (d, &inside) in depth.iter_mut().zip(&in_loop) {
                if inside {
                    *d += 1;
                }
            }
        }
        depth
    }

    fn is_bound_handle(&self, id: u32) -> bool {
        let Op::Call(f, args) = &self.insts[id as usize].op else {
            return false;
        };
        match self.funcs[*f as usize].name.as_str() {
            "dx.op.createHandleFromBinding" => true,
            "dx.op.annotateHandle" => args
                .get(1)
                .is_some_and(|&h| self.value_call_args(h, "dx.op.createHandleFromBinding").is_some()),
            _ => false,
        }
    }

    fn is_counted_scalar(&self, id: u32) -> bool {
        let ty = self.insts[id as usize].ty;
        match &self.types[ty.0 as usize] {
            TypeDef::Void => false,
            TypeDef::Struct(Some(name), _) if name == "dx.types.Handle" => {
                !(self.pixel_stage && self.is_bound_handle(id))
            }
            TypeDef::Struct(..) => false,
            _ => true,
        }
    }

    fn is_sinkable_pure(&self, effects: &[Effect], id: u32) -> bool {
        if self.class(effects, id) != Effect::Pure {
            return false;
        }
        match &self.insts[id as usize].op {
            Op::Phi(..)
            | Op::Load(..)
            | Op::VolatileLoad(..)
            | Op::Store(..)
            | Op::AtomicRmw(..)
            | Op::CmpXchg(..) => false,
            Op::Extract(V::Inst(src), _) => {
                self.is_immutable_root_srv_load(*src)
                    || matches!(
                        &self.insts[*src as usize].op,
                        Op::Call(f, _) if self.funcs[*f as usize].name.starts_with("dx.op.cbufferLoadLegacy.")
                    )
            }
            Op::Call(f, _) => !self.funcs[*f as usize].name.starts_with("dx.op.loadInput."),
            _ => true,
        }
    }

    fn is_remat_zero_or_one_cycle(&self, effects: &[Effect], id: u32) -> bool {
        if !self.is_sinkable_pure(effects, id) {
            return false;
        }
        let inst = &self.insts[id as usize];
        match &inst.op {
            Op::Gep(..) => true,
            Op::Cast(
                Cast::Bitcast
                | Cast::Trunc
                | Cast::ZExt
                | Cast::SExt
                | Cast::FpToUi
                | Cast::FpToSi
                | Cast::UiToFp
                | Cast::SiToFp,
                _,
            ) => self.int_bits(inst.ty) != Some(1),
            Op::Bin(Bin::Sub, a, _)
                if matches!(self.types[inst.ty.0 as usize], TypeDef::Float)
                    && self.f32_value(*a) == Some(0.0) =>
            {
                true
            }
            Op::Bin(
                Bin::Add
                | Bin::Sub
                | Bin::Or
                | Bin::And
                | Bin::Xor
                | Bin::Shl
                | Bin::LShr
                | Bin::AShr,
                a,
                b,
            ) if self.int_bits(inst.ty).is_some_and(|bits| bits > 1) => {
                self.int_k(*a).is_some() || self.int_k(*b).is_some()
            }
            Op::Call(f, args) => {
                let name = self.funcs[*f as usize].name.as_str();
                name == "dx.op.binary.i32"
                    && args.len() == 3
                    && args
                        .first()
                        .and_then(|&v| self.int_value(v))
                        .is_some_and(|op| matches!(op, 37..=40))
                    && (self.int_k(args[1]).is_some() || self.int_k(args[2]).is_some())
            }
            _ => false,
        }
    }

    fn is_remat_cheap(&self, effects: &[Effect], id: u32) -> bool {
        if self.is_remat_zero_or_one_cycle(effects, id) {
            return true;
        }
        if !self.is_sinkable_pure(effects, id) {
            return false;
        }
        let inst = &self.insts[id as usize];
        match &inst.op {
            Op::Bin(Bin::Add | Bin::Sub | Bin::Mul, ..)
                if matches!(self.types[inst.ty.0 as usize], TypeDef::Float) =>
            {
                true
            }
            Op::Bin(
                Bin::Add
                | Bin::Sub
                | Bin::Or
                | Bin::And
                | Bin::Xor
                | Bin::Shl
                | Bin::LShr
                | Bin::AShr,
                ..,
            ) if self.int_bits(inst.ty).is_some_and(|bits| bits > 1) => true,
            Op::Select(..) if self.int_bits(inst.ty) != Some(1) => true,
            _ => false,
        }
    }

    /// Computes exact cross-block `live_in`, `live_out`, per-block `peak_in_blk`,
    /// and overall peak live scalar/handle count.
    #[allow(clippy::type_complexity)]
    fn compute_liveness_info(
        &self,
        tree: &Tree,
    ) -> (Vec<u32>, usize, Vec<u64>, Vec<u64>, Vec<usize>, usize) {
        let nb = self.blocks.len();
        let ni = self.insts.len();
        let mut def_blk = vec![usize::MAX; ni];
        for &b in &tree.order {
            for &id in self.blocks[b].phis.iter().chain(&self.blocks[b].body) {
                if self.is_counted_scalar(id) {
                    def_blk[id as usize] = b;
                }
            }
        }
        let mut cross_idx = vec![u32::MAX; ni];
        let mut n_cross = 0u32;
        let mut mark_cross = |id: u32| {
            if def_blk[id as usize] != usize::MAX && cross_idx[id as usize] == u32::MAX {
                cross_idx[id as usize] = n_cross;
                n_cross += 1;
            }
        };
        for &b in &tree.order {
            for &p in &self.blocks[b].phis {
                mark_cross(p);
                if let Op::Phi(incoming) = &self.insts[p as usize].op {
                    for &(v, _) in incoming {
                        if let V::Inst(u) = v {
                            mark_cross(u);
                        }
                    }
                }
            }
            for &id in &self.blocks[b].body {
                for_each_operand(&self.insts[id as usize].op, |v| {
                    if let V::Inst(u) = v
                        && def_blk[u as usize] != b
                    {
                        mark_cross(u);
                    }
                });
            }
            if let Some(Term::CondBr(V::Inst(u), _, _)) = self.blocks[b].term
                && def_blk[u as usize] != b
            {
                mark_cross(u);
            }
        }

        let words = (n_cross as usize).div_ceil(64);
        let mut blk_use = vec![0u64; nb * words];
        let mut blk_def = vec![0u64; nb * words];
        let mut blk_phi_def = vec![0u64; nb * words];
        let mut phi_edges: FxMap<(usize, usize), Vec<u32>> = FxMap::default();
        if words > 0 {
            for &b in &tree.order {
                let base = b * words;
                for &p in &self.blocks[b].phis {
                    let ci = cross_idx[p as usize];
                    if ci != u32::MAX {
                        blk_phi_def[base + (ci as usize) / 64] |= 1u64 << (ci & 63);
                    }
                    if let Op::Phi(incoming) = &self.insts[p as usize].op {
                        for &(v, from) in incoming {
                            if let V::Inst(u) = v {
                                let uci = cross_idx[u as usize];
                                if uci != u32::MAX {
                                    phi_edges.entry((from, b)).or_default().push(uci);
                                }
                            }
                        }
                    }
                }
                for &id in &self.blocks[b].body {
                    for_each_operand(&self.insts[id as usize].op, |v| {
                        if let V::Inst(u) = v {
                            let uci = cross_idx[u as usize];
                            if uci != u32::MAX {
                                let w = (uci as usize) / 64;
                                let bit = 1u64 << (uci & 63);
                                if (blk_def[base + w] | blk_phi_def[base + w]) & bit == 0 {
                                    blk_use[base + w] |= bit;
                                }
                            }
                        }
                    });
                    let ci = cross_idx[id as usize];
                    if ci != u32::MAX {
                        blk_def[base + (ci as usize) / 64] |= 1u64 << (ci & 63);
                    }
                }
                if let Some(Term::CondBr(V::Inst(u), _, _)) = self.blocks[b].term {
                    let uci = cross_idx[u as usize];
                    if uci != u32::MAX {
                        let w = (uci as usize) / 64;
                        let bit = 1u64 << (uci & 63);
                        if (blk_def[base + w] | blk_phi_def[base + w]) & bit == 0 {
                            blk_use[base + w] |= bit;
                        }
                    }
                }
            }
        }

        let mut live_in = vec![0u64; nb * words];
        let mut live_out = vec![0u64; nb * words];
        if words > 0 {
            let mut new_out = vec![0u64; words];
            for _ in 0..16 {
                let mut changed = false;
                for &b in tree.order.iter().rev() {
                    new_out.fill(0);
                    let mut succ_buf = [0usize; 2];
                    let n_succ = match self.blocks[b].term {
                        Some(Term::Br(t)) => {
                            succ_buf[0] = t;
                            1
                        }
                        Some(Term::CondBr(_, t, f)) => {
                            succ_buf[0] = t;
                            succ_buf[1] = f;
                            if t == f { 1 } else { 2 }
                        }
                        _ => 0,
                    };
                    for &s in &succ_buf[..n_succ] {
                        let sb = s * words;
                        for w in 0..words {
                            new_out[w] |= live_in[sb + w] & !blk_phi_def[sb + w];
                        }
                        if let Some(edge_vals) = phi_edges.get(&(b, s)) {
                            for &uci in edge_vals {
                                new_out[(uci as usize) / 64] |= 1u64 << (uci & 63);
                            }
                        }
                    }
                    let bb = b * words;
                    for w in 0..words {
                        let o = new_out[w];
                        let i_val =
                            blk_use[bb + w] | (o & !blk_def[bb + w]) | blk_phi_def[bb + w];
                        if o != live_out[bb + w] || i_val != live_in[bb + w] {
                            live_out[bb + w] = o;
                            live_in[bb + w] = i_val;
                            changed = true;
                        }
                    }
                }
                if !changed {
                    break;
                }
            }
        }

        let effects = self.effects();
        let mut peak = 0usize;
        let mut peak_in_blk = vec![0usize; nb];
        let mut live_cross = vec![0u64; words];
        let mut live_local: std::collections::HashSet<u32> = std::collections::HashSet::new();
        for &b in &tree.order {
            let mut cross_cnt = 0usize;
            if words > 0 {
                let bb = b * words;
                for (live, &lo) in live_cross.iter_mut().zip(&live_out[bb..bb + words]) {
                    *live = lo;
                    cross_cnt += lo.count_ones() as usize;
                }
            }
            live_local.clear();
            if let Some(Term::CondBr(V::Inst(u), _, _)) = self.blocks[b].term
                && def_blk[u as usize] != usize::MAX
            {
                let ci = cross_idx[u as usize];
                if ci != u32::MAX {
                    let w = (ci as usize) / 64;
                    let bit = 1u64 << (ci & 63);
                    if live_cross[w] & bit == 0 {
                        live_cross[w] |= bit;
                        cross_cnt += 1;
                    }
                } else {
                    live_local.insert(u);
                }
            }
            let mut b_peak = cross_cnt + live_local.len();
            for &id in self.blocks[b].body.iter().rev() {
                let mut was_live = false;
                if def_blk[id as usize] != usize::MAX {
                    let ci = cross_idx[id as usize];
                    if ci != u32::MAX {
                        let w = (ci as usize) / 64;
                        let bit = 1u64 << (ci & 63);
                        if live_cross[w] & bit != 0 {
                            live_cross[w] &= !bit;
                            cross_cnt -= 1;
                            was_live = true;
                        }
                    } else if live_local.remove(&id) {
                        was_live = true;
                    }
                }
                if !was_live && !self.has_effect(&effects, id) {
                    continue;
                }
                for_each_operand(&self.insts[id as usize].op, |v| {
                    if let V::Inst(u) = v
                        && def_blk[u as usize] != usize::MAX
                    {
                        let ci = cross_idx[u as usize];
                        if ci != u32::MAX {
                            let w = (ci as usize) / 64;
                            let bit = 1u64 << (ci & 63);
                            if live_cross[w] & bit == 0 {
                                live_cross[w] |= bit;
                                cross_cnt += 1;
                            }
                        } else {
                            live_local.insert(u);
                        }
                    }
                });
                b_peak = b_peak.max(cross_cnt + live_local.len());
            }
            peak_in_blk[b] = b_peak;
            peak = peak.max(b_peak);
        }
        (cross_idx, words, live_in, live_out, peak_in_blk, peak)
    }

    fn peak_live_scalars(&self) -> usize {
        if self.blocks.is_empty() {
            return 0;
        }
        let tree = self.dominator_tree();
        self.compute_liveness_info(&tree).5
    }

    fn count_invariant_heap_handles(&self) -> usize {
        if self.blocks.is_empty() {
            return 0;
        }
        let tree = self.dominator_tree();
        let depth = self.loop_depths(&tree);
        let mut def_depth = vec![0u32; self.insts.len()];
        for &b in &tree.order {
            for &id in self.blocks[b].phis.iter().chain(&self.blocks[b].body) {
                def_depth[id as usize] = depth[b];
            }
        }
        let mut seen: FxMap<(u32, SmallArgs), ()> = FxMap::default();
        for &b in &tree.order {
            for &id in &self.blocks[b].body {
                let Op::Call(f, args) = &self.insts[id as usize].op else {
                    continue;
                };
                if self.funcs[*f as usize].name != "dx.op.createHandleFromHeap" {
                    continue;
                }
                let invariant = args.iter().all(|v| match *v {
                    V::Inst(u) => def_depth[u as usize] == 0,
                    _ => true,
                });
                if invariant {
                    seen.insert((*f, SmallArgs::from_slice(args)), ());
                }
            }
        }
        seen.len()
    }

    /// Resolves `profile` via pure generic register-pressure heuristics
    /// (zero game hashes). Returns `(resolved_profile, sink_remat_mode)`.
    pub(crate) fn resolve_profile(
        &self,
        passes: u32,
        profile: OptProfile,
    ) -> (OptProfile, SinkRematMode) {
        const HIGH_PRESSURE_LIVE: usize = 64;
        const HIGH_PRESSURE_INV_HANDLES: usize = 10;
        const VERY_HIGH_PRESSURE_LIVE: usize = 84;
        const LOW_PRESSURE_WIDE_MAX: usize = 56;
        let resolved = match profile {
            OptProfile::Auto => {
                if passes & DEAD != 0 && !self.blocks.is_empty() {
                    let peak = self.peak_live_scalars();
                    let inv = self.count_invariant_heap_handles();
                    if peak >= VERY_HIGH_PRESSURE_LIVE
                        || (peak >= HIGH_PRESSURE_LIVE && inv >= HIGH_PRESSURE_INV_HANDLES)
                    {
                        OptProfile::Balanced
                    } else if peak < LOW_PRESSURE_WIDE_MAX {
                        OptProfile::WideLoads
                    } else {
                        OptProfile::Standard
                    }
                } else {
                    OptProfile::Standard
                }
            }
            other => other,
        };
        // Align with vodka `opt.rs:1903`: default `Auto` (`sink_remat_setting() == 1`)
        // enables `SinkRematMode::CrossBlockAndRemat` strictly on `pixel_stage` so
        // Compute/Mesh hot loops are never inflated by speculative sinking/remat;
        // explicit `VICTORY_SINK_REMAT=2` remains available across all stages.
        let sink_mode = match sink_remat_setting() {
            0 => SinkRematMode::None,
            2 if resolved == OptProfile::Balanced => SinkRematMode::CrossBlockRematAndIntraBlock,
            _ if self.pixel_stage && resolved == OptProfile::Balanced => {
                SinkRematMode::CrossBlockAndRemat
            }
            _ => SinkRematMode::None,
        };
        (resolved, sink_mode)
    }

    pub(crate) fn resolve_auto_profile(&self, passes: u32) -> (OptProfile, SinkRematMode) {
        self.resolve_profile(passes, OptProfile::Auto)
    }

    /// Register-lifetime compression (`SinkRemat`):
    /// 1. Cross-block sinking of pure ops to the LCA of their uses.
    /// 2. Selective rematerialization of cheap ops across high-pressure blocks.
    /// 3. Intra-block sink-to-first-use across large blocks (when `CrossBlockRematAndIntraBlock`).
    pub(crate) fn sink_and_rematerialize(&mut self, mode: SinkRematMode) {
        if mode == SinkRematMode::None || self.blocks.is_empty() {
            return;
        }
        const SINK_THRESHOLD: usize = 48;
        const REMAT_THRESHOLD: usize = 64;
        let tree = self.dominator_tree();
        let (_, _, _, _, _, initial_peak) = self.compute_liveness_info(&tree);
        if initial_peak < SINK_THRESHOLD {
            return;
        }
        let loop_depth = self.loop_depths(&tree);
        let effects = self.effects();

        // Phase 1: Cross-block zero-cost code sinking (up to 4 passes for chains).
        for _ in 0..4 {
            let (cross_idx, words, live_in, _, peak_in_blk, _) = self.compute_liveness_info(&tree);
            let nb = self.blocks.len();
            let ni = self.insts.len();
            let mut lca = vec![usize::MAX; ni];
            let mut add_use = |v: V, ub: usize| {
                if let V::Inst(u) = v {
                    let cur = lca[u as usize];
                    lca[u as usize] = if cur == usize::MAX {
                        ub
                    } else {
                        tree.common(cur, ub)
                    };
                }
            };
            for &b in &tree.order {
                for &p in &self.blocks[b].phis {
                    if let Op::Phi(incoming) = &self.insts[p as usize].op {
                        for &(v, from) in incoming {
                            add_use(v, from);
                        }
                    }
                }
                for &id in &self.blocks[b].body {
                    for_each_operand(&self.insts[id as usize].op, |v| add_use(v, b));
                }
                if let Some(Term::CondBr(v, _, _)) = self.blocks[b].term {
                    add_use(v, b);
                }
            }

            let mut sunk_to = vec![usize::MAX; ni];
            let mut prefix: Vec<Vec<u32>> = vec![Vec::new(); nb];
            let mut any_sunk = false;
            for &b in &tree.order {
                for &id in &self.blocks[b].body {
                    let dst = lca[id as usize];
                    if dst == usize::MAX
                        || dst == b
                        || !tree.dominates(b, dst)
                        || !self.is_sinkable_pure(&effects, id)
                    {
                        continue;
                    }
                    let into_deeper_loop = loop_depth[dst] > loop_depth[b];
                    if into_deeper_loop
                        && !(peak_in_blk[dst] >= REMAT_THRESHOLD
                            && self.is_remat_zero_or_one_cycle(&effects, id))
                    {
                        continue;
                    }
                    let mut new_live = 0usize;
                    let mut seen = [u32::MAX; 4];
                    let mut n_seen = 0usize;
                    for_each_operand(&self.insts[id as usize].op, |v| {
                        if let V::Inst(u) = v
                            && self.is_counted_scalar(u)
                            && !seen[..n_seen].contains(&u)
                        {
                            if n_seen < seen.len() {
                                seen[n_seen] = u;
                                n_seen += 1;
                            }
                            let already_live = if words > 0 {
                                let uci = cross_idx[u as usize];
                                uci != u32::MAX
                                    && (live_in[dst * words + (uci as usize) / 64]
                                        & (1u64 << (uci & 63)))
                                        != 0
                            } else {
                                false
                            };
                            if !already_live {
                                new_live += 1;
                            }
                        }
                    });
                    let max_new = if !self.is_counted_scalar(id) || into_deeper_loop {
                        0
                    } else {
                        1
                    };
                    if new_live <= max_new {
                        sunk_to[id as usize] = dst;
                        prefix[dst].push(id);
                        any_sunk = true;
                    }
                }
            }
            if !any_sunk {
                break;
            }
            for &b in &tree.order {
                let mut new_body = std::mem::take(&mut prefix[b]);
                for id in self.blocks[b].body.drain(..) {
                    if sunk_to[id as usize] == usize::MAX {
                        new_body.push(id);
                    }
                }
                self.blocks[b].body = new_body;
            }
        }

        // Phase 2: Selective rematerialization of cheap ops across high-pressure blocks.
        for _ in 0..2 {
            let (cross_idx, words, live_in, _, peak_in_blk, cur_peak) =
                self.compute_liveness_info(&tree);
            if cur_peak < REMAT_THRESHOLD || words == 0 {
                break;
            }
            let ni = self.insts.len();
            let nb = self.blocks.len();
            let mut used_in_phi = vec![false; ni];
            let mut use_blocks: Vec<Vec<usize>> = vec![Vec::new(); ni];
            for &b in &tree.order {
                for &p in &self.blocks[b].phis {
                    if let Op::Phi(incoming) = &self.insts[p as usize].op {
                        for &(v, _) in incoming {
                            if let V::Inst(u) = v {
                                used_in_phi[u as usize] = true;
                            }
                        }
                    }
                }
                for &id in &self.blocks[b].body {
                    for_each_operand(&self.insts[id as usize].op, |v| {
                        if let V::Inst(u) = v {
                            let blks = &mut use_blocks[u as usize];
                            if blks.last() != Some(&b) {
                                blks.push(b);
                            }
                        }
                    });
                }
                if let Some(Term::CondBr(V::Inst(u), _, _)) = self.blocks[b].term {
                    let blks = &mut use_blocks[u as usize];
                    if blks.last() != Some(&b) {
                        blks.push(b);
                    }
                }
            }

            let mut remat_prefix: Vec<Vec<u32>> = vec![Vec::new(); nb];
            let mut per_blk_repl: FxMap<(usize, u32), V> = FxMap::default();
            for &b in &tree.order {
                for &id in &self.blocks[b].body {
                    if used_in_phi[id as usize] || !self.is_remat_cheap(&effects, id) {
                        continue;
                    }
                    let uci = cross_idx[id as usize];
                    if uci == u32::MAX {
                        continue;
                    }
                    let is_tiny = self.is_remat_zero_or_one_cycle(&effects, id);
                    let max_clones = if is_tiny { 48 } else { 12 };
                    let ubs = &use_blocks[id as usize];
                    let other_ubs: Vec<usize> = ubs.iter().copied().filter(|&ub| ub != b).collect();
                    if other_ubs.is_empty() || other_ubs.len() > max_clones {
                        continue;
                    }
                    let uw = (uci as usize) / 64;
                    let ubit = 1u64 << (uci & 63);
                    let hits_high = tree.order.iter().any(|&x| {
                        peak_in_blk[x] >= REMAT_THRESHOLD && (live_in[x * words + uw] & ubit) != 0
                    });
                    if !hits_high {
                        continue;
                    }
                    let ok = other_ubs.iter().all(|&ub| {
                        if loop_depth[ub] > loop_depth[b]
                            && !(is_tiny && peak_in_blk[ub] >= REMAT_THRESHOLD)
                        {
                            return false;
                        }
                        let mut ops_live = true;
                        for_each_operand(&self.insts[id as usize].op, |v| {
                            if let V::Inst(op) = v
                                && self.is_counted_scalar(op)
                            {
                                let oci = cross_idx[op as usize];
                                if oci == u32::MAX
                                    || (live_in[ub * words + (oci as usize) / 64]
                                        & (1u64 << (oci & 63)))
                                        == 0
                                {
                                    ops_live = false;
                                }
                            }
                        });
                        ops_live
                    });
                    if !ok {
                        continue;
                    }
                    let template = self.insts[id as usize].clone();
                    for ub in other_ubs {
                        let clone_id = self.insts.len() as u32;
                        self.insts.push(template.clone());
                        remat_prefix[ub].push(clone_id);
                        per_blk_repl.insert((ub, id), V::Inst(clone_id));
                    }
                }
            }
            if per_blk_repl.is_empty() {
                break;
            }
            for &b in &tree.order {
                let mut pref = std::mem::take(&mut remat_prefix[b]);
                if !pref.is_empty() {
                    for &cid in &pref {
                        map_operands(&mut self.insts[cid as usize].op, |v| {
                            if let V::Inst(u) = v
                                && let Some(&r) = per_blk_repl.get(&(b, u))
                            {
                                r
                            } else {
                                v
                            }
                        });
                    }
                    for &id in &self.blocks[b].body {
                        map_operands(&mut self.insts[id as usize].op, |v| {
                            if let V::Inst(u) = v
                                && let Some(&r) = per_blk_repl.get(&(b, u))
                            {
                                r
                            } else {
                                v
                            }
                        });
                    }
                    if let Some(Term::CondBr(V::Inst(u), t, f)) = self.blocks[b].term
                        && let Some(&r) = per_blk_repl.get(&(b, u))
                    {
                        self.blocks[b].term = Some(Term::CondBr(r, t, f));
                    }
                    pref.append(&mut self.blocks[b].body);
                    self.blocks[b].body = pref;
                }
            }
        }

        // Phase 3: Zero-cost intra-block sink-to-first-use across large blocks.
        if mode != SinkRematMode::CrossBlockRematAndIntraBlock {
            return;
        }
        let (cross_idx, words, _, live_out, _, _) = self.compute_liveness_info(&tree);
        let effects = self.effects();
        for &b in &tree.order {
            if self.blocks[b].body.len() < 12 {
                continue;
            }
            let mut body = std::mem::take(&mut self.blocks[b].body);
            let term_use = match self.blocks[b].term {
                Some(Term::CondBr(V::Inst(u), _, _)) => Some(u),
                _ => None,
            };
            let mut idx = body.len();
            while idx > 0 {
                idx -= 1;
                let id = body[idx];
                if !self.is_sinkable_pure(&effects, id) {
                    continue;
                }
                let mut first_use = None;
                for (pos, &other) in body.iter().enumerate().skip(idx + 1) {
                    let mut uses_id = false;
                    for_each_operand(&self.insts[other as usize].op, |v| {
                        if v == V::Inst(id) {
                            uses_id = true;
                        }
                    });
                    if uses_id {
                        first_use = Some(pos);
                        break;
                    }
                }
                let target = match first_use {
                    Some(pos) => pos,
                    None => {
                        let used_after = term_use == Some(id)
                            || (words > 0
                                && cross_idx[id as usize] != u32::MAX
                                && (live_out[b * words + (cross_idx[id as usize] as usize) / 64]
                                    & (1u64 << (cross_idx[id as usize] & 63)))
                                    != 0);
                        if used_after {
                            body.len()
                        } else {
                            continue;
                        }
                    }
                };
                if target <= idx + 1 {
                    continue;
                }
                let mut killed = 0usize;
                let mut seen = [u32::MAX; 4];
                let mut n_seen = 0usize;
                for_each_operand(&self.insts[id as usize].op, |v| {
                    if let V::Inst(u) = v
                        && self.is_counted_scalar(u)
                        && !seen[..n_seen].contains(&u)
                    {
                        if n_seen < seen.len() {
                            seen[n_seen] = u;
                            n_seen += 1;
                        }
                        let live_later = term_use == Some(u)
                            || (words > 0
                                && (u as usize) < cross_idx.len()
                                && cross_idx[u as usize] != u32::MAX
                                && (live_out[b * words + (cross_idx[u as usize] as usize) / 64]
                                    & (1u64 << (cross_idx[u as usize] & 63)))
                                    != 0)
                            || body[idx + 1..].iter().any(|&other| {
                                let mut found = false;
                                for_each_operand(&self.insts[other as usize].op, |ov| {
                                    if ov == V::Inst(u) {
                                        found = true;
                                    }
                                });
                                found
                            });
                        if !live_later {
                            killed += 1;
                        }
                    }
                });
                let max_killed = if self.is_counted_scalar(id) { 1 } else { 0 };
                if killed <= max_killed {
                    let moved = body.remove(idx);
                    body.insert(target - 1, moved);
                }
            }
            self.blocks[b].body = body;
        }
    }
}

/// Wave uniformity facts across blocks and loops, consumed by `opt::guarded`.
pub(super) struct WaveUniform {
    pub(super) uni: Vec<bool>,
    pub(super) block_of: Vec<usize>,
    pub(super) loops_of: Vec<Vec<u32>>,
    pub(super) loops: Vec<Vec<bool>>,
    pub(super) apart: Vec<bool>,
}

impl WaveUniform {
    pub(super) fn together(&self, made: usize, read: usize) -> bool {
        made == read
            || made == usize::MAX
            || read == usize::MAX
            || !self.loops_of[made]
                .iter()
                .any(|&l| self.apart[l as usize] && !self.loops[l as usize][read])
    }

    pub(super) fn at(&self, v: V, read: usize) -> bool {
        match v {
            V::Const(_) | V::Global(_) | V::Func(_) => true,
            V::Inst(i) => {
                self.uni.get(i as usize).copied().unwrap_or(false)
                    && self.together(self.block_of[i as usize], read)
            }
        }
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/emit/bitcode/opt.rs"]
mod tests;
