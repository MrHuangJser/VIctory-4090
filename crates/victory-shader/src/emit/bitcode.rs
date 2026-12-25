//! A DXIL module and its LLVM 3.7 bitcode, written with unabbreviated
//! records only (the format DXIL fixes; codes from LLVM's `LLVMBitCodes.h`).
//!
//! Values are symbolic while the module is built ([`V`]) and numbered when
//! it is written: functions, then constants (all at module level), then the
//! instructions of `main` in block order.

use std::collections::{BTreeMap, HashMap};

pub mod census;
pub mod opt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct Ty(u32);

/// What the lowering made an instruction for, where it says so (counted by
/// [`census`], nothing else reads it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tag {
    /// The select that keeps a register's old value in lanes a guard masks.
    Guard,
    /// An index clamp the translation adds (the console has none).
    Clamp,
    /// The iteration counter and limit test the translation adds to a loop.
    Counter,
    /// The `fadd` of a non-fused `v_mad_f32` / `v_madak_f32` / `v_madmk_f32` /
    /// `v_mac_f32` lowering (`fmul + fadd` emitted without `FMad` fusion).
    PreciseFmadSplit,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum TypeDef {
    Void,
    Int(u32),
    Float,
    Double,
    /// Pointee and address space.
    Ptr(Ty, u32),
    Struct(Option<String>, Vec<Ty>),
    Array(u32, Ty),
    Vector(u32, Ty),
    Func(Ty, Vec<Ty>),
}

/// A value: a global variable, a function, a module constant, or an
/// instruction result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum V {
    Global(u32),
    Func(u32),
    Const(u32),
    Inst(u32),
}

/// A global variable declaration (thread-group shared memory).
struct Global {
    name: String,
    ty: Ty,
    /// Its pointer type.
    ptr: Ty,
    space: u32,
    /// An internal constant with this initialiser (a constant table).
    init: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Const {
    Int(i64),
    Float(u32),
    Undef,
    Aggregate(Vec<u32>),
}

/// LLVM binary opcodes (the same codes serve the float forms).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Bin {
    Add = 0,
    Sub = 1,
    Mul = 2,
    UDiv = 3,
    SDiv = 4,
    URem = 5,
    Shl = 7,
    LShr = 8,
    AShr = 9,
    And = 10,
    Or = 11,
    Xor = 12,
}

/// `atomicrmw` operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Rmw {
    Xchg = 0,
    Add = 1,
    // (no Sub = 2: DXIL has no atomic subtraction, and the card's compiler
    // refuses one on LDS; see Lower::lds_sub)
    And = 3,
    Or = 5,
    Xor = 6,
    Max = 7,
    Min = 8,
    UMax = 9,
    UMin = 10,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Cast {
    Trunc = 0,
    ZExt = 1,
    SExt = 2,
    FpToUi = 3,
    FpToSi = 4,
    UiToFp = 5,
    SiToFp = 6,
    Bitcast = 11,
}

/// Compare predicates: floats 0-15, integers 32-41.
pub(crate) mod pred {
    pub const FALSE: u8 = 0;
    pub const OEQ: u8 = 1;
    pub const OGT: u8 = 2;
    pub const OGE: u8 = 3;
    pub const OLT: u8 = 4;
    pub const OLE: u8 = 5;
    // Not emitted: the AMD D3D12 driver treats it as UNE, so `v_cmp_lg`
    // lowers as OLT | OGT instead.
    #[allow(dead_code)]
    pub const ONE: u8 = 6;
    pub const ORD: u8 = 7;
    pub const UNO: u8 = 8;
    pub const UEQ: u8 = 9;
    pub const UGT: u8 = 10;
    pub const UGE: u8 = 11;
    pub const ULT: u8 = 12;
    pub const ULE: u8 = 13;
    pub const UNE: u8 = 14;
    pub const TRUE: u8 = 15;
    pub const EQ: u8 = 32;
    pub const NE: u8 = 33;
    pub const IUGT: u8 = 34;
    pub const IUGE: u8 = 35;
    pub const IULT: u8 = 36;
    pub const IULE: u8 = 37;
    pub const SGT: u8 = 38;
    pub const SGE: u8 = 39;
    pub const SLT: u8 = 40;
    pub const SLE: u8 = 41;
}

#[derive(Debug, Clone)]
enum Op {
    Bin(Bin, V, V),
    Cast(Cast, V),
    Cmp(u8, V, V),
    Select(V, V, V),
    Extract(V, u32),
    Call(u32, Vec<V>),
    /// Filled in later: (value, block).
    Phi(Vec<(V, usize)>),
    /// `getelementptr` over the pointee type, from a pointer.
    Gep(Ty, V, Vec<V>),
    Load(V),
    /// A group-shared load the wait loop must repeat. Not folded with an earlier load.
    VolatileLoad(V),
    /// Pointer, value.
    Store(V, V),
    AtomicRmw(Rmw, V, V),
    /// Pointer, expected, new; returns `{i32, i1}`.
    CmpXchg(V, V, V),
}

/// LLVM 3.7 `FastMathMap` flags encoded as the optional 4th operand of
/// `FUNC_CODE_INST_BINOP` (record 2) for floating-point binary operations.
pub(crate) mod fmf {
    pub const UNSAFE_ALGEBRA: u8 = 1 << 0;
    pub const NO_NANS: u8 = 1 << 1;
    pub const NO_INFS: u8 = 1 << 2;
    pub const NO_SIGNED_ZEROS: u8 = 1 << 3;
    pub const ALLOW_RECIPROCAL: u8 = 1 << 4;
    /// `nsz arcp`: allows hardware `MUFU.RCP` and signed-zero relaxation while
    /// preserving `NaN` / `Inf` semantics.
    pub const SAFE_FAST: u8 = NO_SIGNED_ZEROS | ALLOW_RECIPROCAL;
    /// Full DXC `-O3` `fast` bitmask (`0x1f`).
    pub const FAST: u8 =
        UNSAFE_ALGEBRA | NO_NANS | NO_INFS | NO_SIGNED_ZEROS | ALLOW_RECIPROCAL;
}

#[derive(Debug, Clone)]
struct Inst {
    ty: Ty,
    op: Op,
    /// Optional LLVM 3.7 `FastMathMap` bits for float `Op::Bin` (`0` = strict IEEE).
    flags: u8,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum Term {
    Br(usize),
    CondBr(V, usize, usize),
    Ret,
}

#[derive(Debug, Clone, Default)]
struct Block {
    phis: Vec<u32>,
    body: Vec<u32>,
    term: Option<Term>,
}

/// Function attributes of a `dx.op` declaration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Attr {
    ReadNone = 1,
    NoUnwind = 2,
    ReadOnly = 3,
    /// Barriers.
    NoDuplicate = 4,
}

struct Func {
    name: String,
    ty: Ty,
    attr: Option<Attr>,
    body: bool,
}

/// A metadata node operand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Md(u32);

enum MdDef {
    Str(String),
    Value(Ty, V),
    Node(Vec<Option<Md>>),
}

#[derive(Default)]
pub(crate) struct Module {
    types: Vec<TypeDef>,
    type_ids: HashMap<TypeDef, u32>,
    consts: Vec<(Ty, Const)>,
    const_ids: HashMap<(Ty, Const), u32>,
    globals: Vec<Global>,
    funcs: Vec<Func>,
    func_ids: HashMap<String, u32>,
    insts: Vec<Inst>,
    blocks: Vec<Block>,
    mds: Vec<MdDef>,
    named: Vec<(String, Vec<Md>)>,
    /// See [`Tag`]: by instruction.
    tags: HashMap<u32, Tag>,
    /// Next unique source-op ID for emulated 16-bit float ops (`f16_emulated`).
    next_f16_op_id: u32,
    /// Maps each emitted instruction ID (`u32`) to the source-op ID(s) (`op_id`)
    /// of the `valu16_op` / `packed16` / `v_fma_mix*_f16` ops that produced it,
    /// so post-opt [`census`] counts unique surviving source ops deterministically
    /// regardless of half-dropping, many-to-one CSE order, or cloning. Populated
    /// only when [`census::enabled`] is true.
    f16_emulated_by_inst: HashMap<u32, Vec<u32>>,
    /// `check_b` blocks created by `Lower::begin_guarded_either`, recorded for
    /// post-opt surviving diamond [`census`]. Populated only when
    /// [`census::enabled`] is true.
    guarded_either_checks: Vec<usize>,
    /// A block that was closed by a meet: later instructions aimed at it belong in the continuation.
    redirect: HashMap<usize, usize>,
    /// Compute/mesh thread-group dimensions `[x, y, z]`, when known (used for exact
    /// `threadIdInGroup` / `flattenedThreadIdInGroup` upper bounds in `opt.rs`).
    pub(crate) threads: Option<[u32; 3]>,
    /// Declared `WaveSize`, when known (used for exact `waveGetLaneIndex` upper bounds).
    pub(crate) wave_size: Option<u32>,
    /// Float `fadd` instructions lowered from `v_mad_legacy_f32`/`v_mac_legacy_f32`
    /// under `FMAD`/`BINOP_*`, eligible to fuse into `dx.op.tertiary.f32(FMad)`
    /// once `opt.rs` simplifies their `legacy_mul` operand to a plain `fmul`.
    pub(crate) fmad_candidates: std::collections::HashSet<u32>,
    /// True when lowering/optimising a pixel shader (`set_pixel_stage`), used by
    /// `opt::guarded` to prohibit dynamic `waveAnyTrue` fast-skipping that would
    /// exclude pixel helper lanes.
    pub(crate) pixel_stage: bool,
    /// Output signature element IDs (`SV_Position`, `SV_Depth*`, `SV_ClipDistance`,
    /// `SV_CullDistance`) whose full backward dataflow cone must stay strictly
    /// IEEE-754 exact (`#1141`).
    pub(crate) strict_outputs: Vec<u32>,
    /// Optional module-wide LLVM `fast` (`0x1f`) emission for non-strict f32 ops
    /// (always skipping [`Self::strict_fp_insts`] and `fsub -0.0, x`).
    pub(crate) fast_fp: bool,
}

/// One unique-slot same-block wave64 half-wave LDS exchange (`exchange_halves`),
/// eligible for same-block barrier batching.
#[derive(Debug, Clone)]
pub(super) struct ExchangeSite {
    pub block: usize,
    pub stores: Vec<u32>,
    pub read_barrier: u32,
    pub loads: Vec<u32>,
    pub trail_barrier: u32,
}

impl Module {
    /// Remap mesh signature IDs after linking and erase stores to unconsumed outputs.
    pub(super) fn link_signature_ops(
        &mut self,
        vertices: &[Option<(u32, u8)>],
        prims: &[Option<(u32, u8)>],
        inputs: &[Option<(u32, u8)>],
    ) {
        let mut removed = vec![false; self.insts.len()];
        for (id, drop_op) in removed.iter_mut().enumerate() {
            let Op::Call(f, args) = &self.insts[id].op else { continue };
            let name = &self.funcs[*f as usize].name;
            let map = if name.starts_with("dx.op.storeVertexOutput.") {
                vertices
            } else if name.starts_with("dx.op.storePrimitiveOutput.") {
                prims
            } else if name.starts_with("dx.op.loadInput.") || name.starts_with("dx.op.attributeAtVertex.") {
                inputs
            } else {
                continue;
            };
            let old = self.int_value(args[1]).expect("constant signature id") as usize;
            let column = self.int_value(args[3]).expect("constant signature column") as u8;
            if let Some((new, width)) = map[old] && column < width {
                let new = self.i32(new);
                if let Op::Call(_, args) = &mut self.insts[id].op {
                    args[1] = new;
                }
            } else {
                *drop_op = true;
            }
        }
        for block in &mut self.blocks {
            block.body.retain(|&id| !removed[id as usize]);
        }
    }

    pub(crate) fn mark_fmad_candidate(&mut self, v: V) {
        if let V::Inst(i) = v {
            self.fmad_candidates.insert(i);
        }
    }

    #[allow(dead_code)]
    pub(crate) fn set_pixel_stage(&mut self) {
        self.pixel_stage = true;
    }

    #[allow(dead_code)]
    pub(crate) fn set_strict_outputs(&mut self, ids: Vec<u32>) {
        self.strict_outputs = ids;
    }

    #[allow(dead_code)]
    pub(crate) fn set_fast_fp(&mut self, on: bool) {
        self.fast_fp = on;
    }

    fn ty(&mut self, def: TypeDef) -> Ty {
        if let Some(&t) = self.type_ids.get(&def) {
            return Ty(t);
        }
        let t = self.types.len() as u32;
        self.types.push(def.clone());
        self.type_ids.insert(def, t);
        Ty(t)
    }

    pub fn void(&mut self) -> Ty {
        self.ty(TypeDef::Void)
    }
    pub fn int(&mut self, bits: u32) -> Ty {
        self.ty(TypeDef::Int(bits))
    }
    pub fn float(&mut self) -> Ty {
        self.ty(TypeDef::Float)
    }
    pub fn double(&mut self) -> Ty {
        self.ty(TypeDef::Double)
    }
    pub fn ptr(&mut self, to: Ty) -> Ty {
        self.ty(TypeDef::Ptr(to, 0))
    }
    pub fn ptr_in(&mut self, to: Ty, space: u32) -> Ty {
        self.ty(TypeDef::Ptr(to, space))
    }
    pub fn array(&mut self, n: u32, of: Ty) -> Ty {
        self.ty(TypeDef::Array(n, of))
    }
    pub fn vector(&mut self, n: u32, of: Ty) -> Ty {
        self.ty(TypeDef::Vector(n, of))
    }
    pub fn named_struct(&mut self, name: &str, fields: Vec<Ty>) -> Ty {
        self.ty(TypeDef::Struct(Some(name.into()), fields))
    }
    pub fn func_ty(&mut self, ret: Ty, params: Vec<Ty>) -> Ty {
        self.ty(TypeDef::Func(ret, params))
    }

    fn is_void(&self, t: Ty) -> bool {
        self.types[t.0 as usize] == TypeDef::Void
    }

    fn constant(&mut self, ty: Ty, c: Const) -> V {
        if let Some(&i) = self.const_ids.get(&(ty, c.clone())) {
            return V::Const(i);
        }
        let i = self.consts.len() as u32;
        self.consts.push((ty, c.clone()));
        self.const_ids.insert((ty, c), i);
        V::Const(i)
    }

    pub fn int_const(&mut self, ty: Ty, v: i64) -> V {
        self.constant(ty, Const::Int(v))
    }
    pub fn i32(&mut self, v: u32) -> V {
        let t = self.int(32);
        self.int_const(t, i64::from(v as i32))
    }
    pub fn i8(&mut self, v: u8) -> V {
        let t = self.int(8);
        self.int_const(t, i64::from(v as i8))
    }
    pub fn bool(&mut self, v: bool) -> V {
        let t = self.int(1);
        self.int_const(t, -i64::from(v))
    }
    pub fn f32(&mut self, bits: u32) -> V {
        let t = self.float();
        self.constant(t, Const::Float(bits))
    }
    pub fn undef(&mut self, ty: Ty) -> V {
        self.constant(ty, Const::Undef)
    }
    /// A constant struct or array of constants.
    pub fn aggregate(&mut self, ty: Ty, fields: &[V]) -> V {
        let ids = fields
            .iter()
            .map(|f| match f {
                V::Const(i) => *i,
                _ => panic!("aggregate of a non-constant"),
            })
            .collect();
        self.constant(ty, Const::Aggregate(ids))
    }

    /// The value of an integer constant; `None` for anything else.
    pub fn int_value(&self, v: V) -> Option<i64> {
        match v {
            V::Const(i) => match self.consts[i as usize].1 {
                Const::Int(x) => Some(x),
                _ => None,
            },
            _ => None,
        }
    }

    /// Peels a single `Bin::Add(base, const)` (in either operand order) to
    /// canonicalize constant-offset pointer bases for `Lower::look_before`.
    pub(crate) fn strip_const_add(&self, v: V) -> V {
        if let V::Inst(i) = v
            && let Op::Bin(Bin::Add, a, b) = self.insts[i as usize].op
        {
            if self.int_value(b).is_some() {
                return a;
            }
            if self.int_value(a).is_some() {
                return b;
            }
        }
        v
    }

    /// The raw IEEE-754 bits of an `f32` constant (direct or bitcast from `i32`);
    /// `None` for anything else.
    pub fn float_k(&self, v: V) -> Option<u32> {
        let (v, cast) = match v {
            V::Inst(i) => match self.insts.get(i as usize)?.op {
                Op::Cast(Cast::Bitcast, x) => (x, true),
                _ => return None,
            },
            _ => (v, false),
        };
        let V::Const(i) = v else { return None };
        match &self.consts.get(i as usize)?.1 {
            Const::Float(bits) if !cast => Some(*bits),
            Const::Int(_) if cast => {
                let (bits, x) = self.int_k(v)?;
                (bits == 32).then_some(x as u32)
            }
            _ => None,
        }
    }

    /// The `f32` value of a float constant (direct or bitcast from `i32`).
    pub(crate) fn f32_value(&self, v: V) -> Option<f32> {
        self.float_k(v).map(f32::from_bits)
    }

    /// Proves `v >= 0.0` (possibly `+Inf`, never negative and never `NaN`).
    pub(crate) fn is_nonneg_not_nan(&self, v: V, depth: u32) -> bool {
        if let Some(x) = self.f32_value(v) {
            return x.is_finite() && x >= 0.0;
        }
        let V::Inst(idx) = v else { return false };
        let Some(next) = depth.checked_sub(1) else { return false };
        let inst = &self.insts[idx as usize];
        match &inst.op {
            Op::Cast(Cast::UiToFp, _) => true,
            Op::Bin(Bin::Mul, a, b) if matches!(self.types[inst.ty.0 as usize], TypeDef::Float) => {
                (*a == *b && !self.may_be_non_finite(*a, next))
                    || (self.is_nonneg_not_nan(*a, next) && self.is_nonneg_not_nan(*b, next))
            }
            Op::Bin(Bin::Add, a, b) if matches!(self.types[inst.ty.0 as usize], TypeDef::Float) => {
                self.is_nonneg_not_nan(*a, next) && self.is_nonneg_not_nan(*b, next)
            }
            Op::Select(_, t, f) => {
                self.is_nonneg_not_nan(*t, next) && self.is_nonneg_not_nan(*f, next)
            }
            Op::Call(f, args) => {
                let name = self.funcs[*f as usize].name.as_str();
                match (name, args.first().and_then(|&op| self.int_value(op))) {
                    ("dx.op.unary.f32", Some(7)) => true,
                    ("dx.op.unary.f32", Some(6 | 21 | 22)) => {
                        args.get(1).is_some_and(|&a| !self.may_be_non_finite(a, next))
                    }
                    ("dx.op.unary.f32", Some(24 | 25)) => {
                        args.get(1).is_some_and(|&a| self.is_nonneg_not_nan(a, next))
                    }
                    ("dx.op.binary.f32", Some(35)) => {
                        args.get(1).is_some_and(|&a| self.is_nonneg_not_nan(a, next))
                            || args.get(2).is_some_and(|&b| self.is_nonneg_not_nan(b, next))
                    }
                    ("dx.op.tertiary.f32", Some(46)) => {
                        if let [_, a, b, c] = args.as_slice() {
                            let prod_nonneg = (*a == *b && !self.may_be_non_finite(*a, next))
                                || (self.is_nonneg_not_nan(*a, next)
                                    && self.is_nonneg_not_nan(*b, next));
                            prod_nonneg && self.is_nonneg_not_nan(*c, next)
                        } else {
                            false
                        }
                    }
                    _ => false,
                }
            }
            _ => false,
        }
    }

    /// Proves `v <= 0.0` (possibly `-Inf`, never positive and never `NaN`).
    pub(crate) fn is_nonpos_not_nan(&self, v: V, depth: u32) -> bool {
        if let Some(x) = self.f32_value(v) {
            return x.is_finite() && x <= 0.0;
        }
        let V::Inst(idx) = v else { return false };
        let Some(next) = depth.checked_sub(1) else { return false };
        let inst = &self.insts[idx as usize];
        match &inst.op {
            Op::Bin(Bin::Sub, a, b)
                if matches!(self.types[inst.ty.0 as usize], TypeDef::Float)
                    && self.f32_value(*a) == Some(0.0) =>
            {
                self.is_nonneg_not_nan(*b, next)
            }
            Op::Bin(Bin::Mul, a, b) if matches!(self.types[inst.ty.0 as usize], TypeDef::Float) => {
                (self.f32_value(*a).is_some_and(|k| k.is_finite() && k <= 0.0)
                    && self.is_nonneg_not_nan(*b, next))
                    || (self.f32_value(*b).is_some_and(|k| k.is_finite() && k <= 0.0)
                        && self.is_nonneg_not_nan(*a, next))
            }
            Op::Select(_, t, f) => {
                self.is_nonpos_not_nan(*t, next) && self.is_nonpos_not_nan(*f, next)
            }
            Op::Call(f, args)
                if self.funcs[*f as usize].name == "dx.op.binary.f32"
                    && args.first().and_then(|&op| self.int_value(op)) == Some(36) =>
            {
                args.get(1).is_some_and(|&a| self.is_nonpos_not_nan(a, next))
                    || args.get(2).is_some_and(|&b| self.is_nonpos_not_nan(b, next))
            }
            _ => false,
        }
    }

    /// Conservative guaranteed-finite interval `[lo, hi]` (`lo <= hi`, no NaN,
    /// no ±Inf) for f32 SSA value `v`.
    pub(crate) fn float_bounds(&self, v: V, depth: u32) -> Option<(f32, f32)> {
        if let Some(x) = self.f32_value(v) {
            return x.is_finite().then_some((x, x));
        }
        let V::Inst(idx) = v else { return None };
        let next = depth.checked_sub(1)?;
        let inst = &self.insts[idx as usize];
        let mul_iv = |l1: f32, h1: f32, l2: f32, h2: f32| -> Option<(f32, f32)> {
            let p = [l1 * l2, l1 * h2, h1 * l2, h1 * h2];
            if !p.iter().all(|x| x.is_finite()) {
                return None;
            }
            let lo = p.iter().copied().fold(f32::INFINITY, f32::min);
            let hi = p.iter().copied().fold(f32::NEG_INFINITY, f32::max);
            (lo.is_finite() && hi.is_finite() && lo <= hi).then_some((lo, hi))
        };
        let sq_iv = |l: f32, h: f32| -> Option<(f32, f32)> {
            let a = l * l;
            let b = h * h;
            if !a.is_finite() || !b.is_finite() {
                return None;
            }
            let lo = if l <= 0.0 && h >= 0.0 { 0.0 } else { a.min(b) };
            Some((lo, a.max(b)))
        };
        match &inst.op {
            Op::Bin(Bin::Add, a, b) if matches!(self.types[inst.ty.0 as usize], TypeDef::Float) => {
                let (l1, h1) = self.float_bounds(*a, next)?;
                let (l2, h2) = self.float_bounds(*b, next)?;
                let (lo, hi) = (l1 + l2, h1 + h2);
                (lo.is_finite() && hi.is_finite()).then_some((lo, hi))
            }
            Op::Bin(Bin::Sub, a, b) if matches!(self.types[inst.ty.0 as usize], TypeDef::Float) => {
                let (l1, h1) = self.float_bounds(*a, next)?;
                let (l2, h2) = self.float_bounds(*b, next)?;
                let (lo, hi) = (l1 - h2, h1 - l2);
                (lo.is_finite() && hi.is_finite()).then_some((lo, hi))
            }
            Op::Bin(Bin::Mul, a, b) if matches!(self.types[inst.ty.0 as usize], TypeDef::Float) => {
                if a == b {
                    let (l, h) = self.float_bounds(*a, next)?;
                    sq_iv(l, h)
                } else {
                    let (l1, h1) = self.float_bounds(*a, next)?;
                    let (l2, h2) = self.float_bounds(*b, next)?;
                    mul_iv(l1, h1, l2, h2)
                }
            }
            Op::Cast(Cast::UiToFp, x) if matches!(self.types[inst.ty.0 as usize], TypeDef::Float) => {
                let TypeDef::Int(bits) = self.types[self.type_of(*x).0 as usize] else {
                    return None;
                };
                let hi = if bits >= 32 {
                    4_294_967_296.0f32
                } else {
                    ((1u64 << bits) - 1) as f32
                };
                let lo = if let V::Inst(xi) = *x
                    && let Op::Bin(Bin::Or, oa, ob) = self.insts[xi as usize].op
                    && (self.int_k(oa).is_some_and(|(_, k)| k != 0)
                        || self.int_k(ob).is_some_and(|(_, k)| k != 0))
                {
                    1.0f32
                } else {
                    0.0f32
                };
                Some((lo, hi))
            }
            Op::Cast(Cast::SiToFp, x) if matches!(self.types[inst.ty.0 as usize], TypeDef::Float) => {
                let TypeDef::Int(bits) = self.types[self.type_of(*x).0 as usize] else {
                    return None;
                };
                let hi = if bits >= 32 {
                    2_147_483_648.0f32
                } else {
                    (1u64 << (bits - 1)) as f32
                };
                Some((-hi, hi))
            }
            Op::Select(_, t, f) if matches!(self.types[inst.ty.0 as usize], TypeDef::Float) => {
                let (l1, h1) = self.float_bounds(*t, next)?;
                let (l2, h2) = self.float_bounds(*f, next)?;
                Some((l1.min(l2), h1.max(h2)))
            }
            Op::Phi(arms)
                if matches!(self.types[inst.ty.0 as usize], TypeDef::Float)
                    && !arms.is_empty()
                    && arms.len() <= 4 =>
            {
                let mut lo = f32::INFINITY;
                let mut hi = f32::NEG_INFINITY;
                for &(a, _) in arms {
                    let (al, ah) = self.float_bounds(a, next)?;
                    lo = lo.min(al);
                    hi = hi.max(ah);
                }
                (lo.is_finite() && hi.is_finite() && lo <= hi).then_some((lo, hi))
            }
            Op::Call(f, args) => {
                let name = self.funcs[*f as usize].name.as_str();
                match (name, args.first().and_then(|&op| self.int_value(op))) {
                    ("dx.op.unary.f32", Some(7)) => Some((0.0, 1.0)),
                    ("dx.op.unary.f32", Some(6)) => {
                        let (l, h) = self.float_bounds(*args.get(1)?, next)?;
                        let lo = if l <= 0.0 && h >= 0.0 {
                            0.0
                        } else {
                            l.abs().min(h.abs())
                        };
                        Some((lo, l.abs().max(h.abs())))
                    }
                    ("dx.op.unary.f32", Some(12 | 13)) => {
                        let _ = self.float_bounds(*args.get(1)?, next)?;
                        Some((-1.0, 1.0))
                    }
                    ("dx.op.unary.f32", Some(21)) => {
                        let (l, h) = self.float_bounds(*args.get(1)?, next)?;
                        if h <= 120.0 {
                            let lo = if l < -150.0 { 0.0 } else { l.exp2() };
                            let hi = h.exp2();
                            (lo.is_finite() && hi.is_finite()).then_some((lo, hi))
                        } else {
                            None
                        }
                    }
                    ("dx.op.unary.f32", Some(24)) => {
                        let (l, h) = self.float_bounds(*args.get(1)?, next)?;
                        (l >= 0.0).then(|| (l.sqrt(), h.sqrt()))
                    }
                    ("dx.op.binary.f32", Some(35)) => {
                        let (l1, h1) = self.float_bounds(*args.get(1)?, next)?;
                        let (l2, h2) = self.float_bounds(*args.get(2)?, next)?;
                        Some((l1.max(l2), h1.max(h2)))
                    }
                    ("dx.op.binary.f32", Some(36)) => {
                        let (l1, h1) = self.float_bounds(*args.get(1)?, next)?;
                        let (l2, h2) = self.float_bounds(*args.get(2)?, next)?;
                        Some((l1.min(l2), h1.min(h2)))
                    }
                    ("dx.op.tertiary.f32", Some(46)) => {
                        let [_, a, b, c] = args.as_slice() else { return None };
                        let (pl, ph) = if a == b {
                            let (l, h) = self.float_bounds(*a, next)?;
                            sq_iv(l, h)?
                        } else {
                            let (l1, h1) = self.float_bounds(*a, next)?;
                            let (l2, h2) = self.float_bounds(*b, next)?;
                            mul_iv(l1, h1, l2, h2)?
                        };
                        let (cl, ch) = self.float_bounds(*c, next)?;
                        let (lo, hi) = (pl + cl, ph + ch);
                        (lo.is_finite() && hi.is_finite()).then_some((lo, hi))
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// Proves float `v` is strictly positive (`>= eps > 0.0`, never `0.0`,
    /// negative, or `NaN`) for every possible input.
    pub(crate) fn min_positive_bound(&self, v: V, depth: u32) -> Option<f32> {
        if let Some(x) = self.f32_value(v) {
            return (x.is_finite() && x > 0.0).then_some(x);
        }
        let V::Inst(idx) = v else { return None };
        let next = depth.checked_sub(1)?;
        let inst = &self.insts[idx as usize];
        match &inst.op {
            Op::Bin(Bin::Add, a, b) if matches!(self.types[inst.ty.0 as usize], TypeDef::Float) => {
                if let Some(e) = self.min_positive_bound(*a, next)
                    && self.is_nonneg_not_nan(*b, next)
                {
                    return Some(e);
                }
                if let Some(e) = self.min_positive_bound(*b, next)
                    && self.is_nonneg_not_nan(*a, next)
                {
                    return Some(e);
                }
            }
            Op::Select(_, t, f) => {
                if let (Some(a), Some(b)) = (
                    self.min_positive_bound(*t, next),
                    self.min_positive_bound(*f, next),
                ) {
                    return Some(a.min(b));
                }
            }
            Op::Phi(arms) if !arms.is_empty() && arms.len() <= 4 => {
                let mut best = f32::INFINITY;
                let mut ok = true;
                for &(a, _) in arms {
                    if let Some(e) = self.min_positive_bound(a, next) {
                        best = best.min(e);
                    } else {
                        ok = false;
                        break;
                    }
                }
                if ok && best.is_finite() && best > 0.0 {
                    return Some(best);
                }
            }
            Op::Call(f, args) => {
                let name = self.funcs[*f as usize].name.as_str();
                match (name, args.first().and_then(|&op| self.int_value(op))) {
                    ("dx.op.binary.f32", Some(35)) => {
                        let a = args.get(1).and_then(|&x| self.min_positive_bound(x, next));
                        let b = args.get(2).and_then(|&x| self.min_positive_bound(x, next));
                        match (a, b) {
                            (Some(x), Some(y)) => return Some(x.max(y)),
                            (Some(x), None) | (None, Some(x)) => return Some(x),
                            (None, None) => {}
                        }
                    }
                    ("dx.op.tertiary.f32", Some(46)) => {
                        if let [_, a, b, c] = args.as_slice()
                            && let Some(e) = self.min_positive_bound(*c, next)
                        {
                            let prod_nonneg = (*a == *b && !self.may_be_non_finite(*a, next))
                                || (self.is_nonneg_not_nan(*a, next)
                                    && self.is_nonneg_not_nan(*b, next));
                            if prod_nonneg {
                                return Some(e);
                            }
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        self.float_bounds(v, depth)
            .and_then(|(lo, _)| (lo > 0.0).then_some(lo))
    }

    /// Whether `v` may hold a non-finite float (`±Inf` or `NaN`) from a direct
    /// non-finite-producing op (`fdiv`, `log2`, `rsqrt`, `exp2`, or a non-finite
    /// constant), traced up to `depth` hops through selects, phis, bitcasts,
    /// negations, and `fabs` (`#1141`).
    pub(crate) fn may_be_non_finite(&self, v: V, depth: u32) -> bool {
        match v {
            V::Const(_) => self.f32_value(v).is_some_and(|x| !x.is_finite()),
            V::Inst(idx) => {
                let inst = &self.insts[idx as usize];
                match &inst.op {
                    Op::Bin(Bin::SDiv, a, b) => {
                        if !matches!(self.types[inst.ty.0 as usize], TypeDef::Float) {
                            return false;
                        }
                        !(depth > 0
                            && !self.may_be_non_finite(*a, depth - 1)
                            && (self.min_positive_bound(*b, depth - 1).is_some()
                                || self
                                    .float_bounds(*b, depth - 1)
                                    .is_some_and(|(_, hi)| hi < 0.0)))
                    }
                    Op::Call(f, args) => {
                        let name = self.funcs[*f as usize].name.as_str();
                        if name == "dx.op.unary.f32" {
                            match args.first().and_then(|&op| self.int_value(op)) {
                                // 21 = Exp: exp2(<= 120.0) is always finite (even for -Inf).
                                Some(21) => {
                                    !(depth > 0
                                        && args.get(1).is_some_and(|&a| {
                                            self.is_nonpos_not_nan(a, depth - 1)
                                                || self
                                                    .float_bounds(a, depth - 1)
                                                    .is_some_and(|(_, hi)| hi <= 120.0)
                                        }))
                                }
                                // 23 = Log: log2(>= eps > 0) of a finite value is strictly finite.
                                Some(23) => {
                                    !(depth > 0
                                        && args.get(1).is_some_and(|&a| {
                                            !self.may_be_non_finite(a, depth - 1)
                                                && self.min_positive_bound(a, depth - 1).is_some()
                                        }))
                                }
                                // 25 = Rsqrt: rsqrt(>= eps > 0) is always finite.
                                Some(25) => {
                                    !(depth > 0
                                        && args
                                            .get(1)
                                            .and_then(|&a| self.min_positive_bound(a, depth - 1))
                                            .is_some())
                                }
                                // 6 = FAbs
                                Some(6) if depth > 0 => args
                                    .get(1)
                                    .is_some_and(|&a| self.may_be_non_finite(a, depth - 1)),
                                _ => false,
                            }
                        } else {
                            false
                        }
                    }
                    Op::Bin(Bin::Sub, a, b)
                        if depth > 0
                            && matches!(self.types[inst.ty.0 as usize], TypeDef::Float)
                            && self.f32_value(*a) == Some(0.0) =>
                    {
                        self.may_be_non_finite(*b, depth - 1)
                    }
                    Op::Select(_, t, f) if depth > 0 => {
                        self.may_be_non_finite(*t, depth - 1)
                            || self.may_be_non_finite(*f, depth - 1)
                    }
                    Op::Phi(arms) if depth > 0 => arms
                        .iter()
                        .any(|&(a, _)| self.may_be_non_finite(a, depth - 1)),
                    Op::Cast(Cast::Bitcast, x) if depth > 0 => {
                        self.may_be_non_finite(*x, depth - 1)
                    }
                    _ => false,
                }
            }
            _ => false,
        }
    }

    /// Protects both the strict dataflow cone (`SV_Position`, `SV_Depth*`,
    /// `SV_ClipDistance`, `SV_CullDistance`, `isSpecialFloat.*`, `fcmp ord/uno`,
    /// including through LDS) and local operations that can produce or consume
    /// non-finite values (`Bin::SDiv`, float `Add`/`Sub`/`Mul` with
    /// `may_be_non_finite` operands) from `fast` and `FMad` contraction (`#1141`).
    pub(crate) fn strict_fp_insts(&self) -> Vec<bool> {
        let mut strict = self.strict_fp_cone();
        self.extend_strict_fp_local(&mut strict);
        strict
    }

    fn extend_strict_fp_local(&self, strict: &mut [bool]) {
        for blk in &self.blocks {
            for &i in &blk.body {
                let inst = &self.insts[i as usize];
                if strict[i as usize] || !matches!(self.types[inst.ty.0 as usize], TypeDef::Float)
                {
                    continue;
                }
                strict[i as usize] = match &inst.op {
                    Op::Bin(Bin::SDiv, _, _) => true,
                    Op::Bin(Bin::Add | Bin::Sub | Bin::Mul, a, b) => {
                        self.may_be_non_finite(*a, 2) || self.may_be_non_finite(*b, 2)
                    }
                    _ => false,
                };
            }
        }
    }

    /// Full backward dataflow cone of `self.strict_outputs` (`storeOutput` /
    /// `storeVertexOutput`), `dx.op.isSpecialFloat.*`, and `fcmp ord`/`uno`,
    /// traversing LDS loads/stores (`#1141`).
    fn strict_fp_cone(&self) -> Vec<bool> {
        let mut strict = vec![false; self.insts.len()];
        let mut work: Vec<u32> = Vec::new();
        let mark = |v: V, strict: &mut [bool], work: &mut Vec<u32>| {
            if let V::Inst(idx) = v
                && !strict[idx as usize]
            {
                strict[idx as usize] = true;
                work.push(idx);
            }
        };
        let mut has_stores = false;
        for blk in &self.blocks {
            for &i in &blk.body {
                match &self.insts[i as usize].op {
                    Op::Store(..) => has_stores = true,
                    Op::Cmp(p, a, b) if matches!(*p, pred::ORD | pred::UNO) => {
                        mark(*a, &mut strict, &mut work);
                        mark(*b, &mut strict, &mut work);
                    }
                    Op::Call(f, args) => {
                        let name = self.funcs[*f as usize].name.as_str();
                        if !self.strict_outputs.is_empty()
                            && (name.starts_with("dx.op.storeOutput.")
                                || name.starts_with("dx.op.storeVertexOutput."))
                            && let Some(&sig_v) = args.get(1)
                            && let Some(sig_id) = self.int_value(sig_v)
                            && u32::try_from(sig_id)
                                .ok()
                                .is_some_and(|id| self.strict_outputs.contains(&id))
                            && let Some(&val) = args.get(4)
                        {
                            mark(val, &mut strict, &mut work);
                        } else if name.starts_with("dx.op.isSpecialFloat.")
                            && let Some(&val) = args.get(1)
                        {
                            mark(val, &mut strict, &mut work);
                        }
                    }
                    _ => {}
                }
            }
        }
        let mut seeded_lds = false;
        while let Some(i) = work.pop() {
            if matches!(self.insts[i as usize].op, Op::Load(..) | Op::VolatileLoad(..))
                && has_stores
                && !seeded_lds
            {
                seeded_lds = true;
                for blk in &self.blocks {
                    for &s in &blk.body {
                        if let Op::Store(_, val) = self.insts[s as usize].op {
                            mark(val, &mut strict, &mut work);
                        }
                    }
                }
            }
            for_each_operand(&self.insts[i as usize].op, |v| {
                mark(v, &mut strict, &mut work);
            });
        }
        strict
    }

    /// Whether an `image_store` channel operand `v` (`f32`, possibly bitcast
    /// from an `i32` register) should be passed through `Lower::scrub_nan`
    /// under `VICTORY_NAN_SCRUB=1`.
    ///
    /// Console compute shaders write both float render textures and raw 32-bit
    /// integer UAVs (notably `R9G9B9E5_SHAREDEXP` radiance packed via
    /// `v_or3_b32` into `R32_UINT` UAVs, plus integer indices/masks/sentinels)
    /// through `image_store dmask:0xf`. Scrubbing `|bits| >= 0x7F80_0000` on
    /// bit-packed `R9G9B9E5` zeroes every texel with `E5 == 15, B9 >= 480`
    /// (`B in [0.9375, 1.0)`) or `E5 == 31, B9 >= 480`, causing diagonal black
    /// bands across skies/clouds and spreading black ink blotches with bright
    /// Catmull-Rom halos in native TAA (`DLSS=off`).
    ///
    /// Returns `false` for proven integer/bit-packed values, compile-time
    /// constants, and pure pass-through texture/cbuffer loads, while keeping
    /// `true` for all computed floats, sampled/gathered floats, and opaque
    /// buffer/LDS/loop-phi values.
    pub(crate) fn should_scrub_image_store(&self, v: V) -> bool {
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum Kind {
            Float,
            IntBits,
            Neutral,
            Opaque,
        }
        fn classify(
            m: &Module,
            v: V,
            depth: u32,
            visiting: &mut [u32; 16],
            n_visiting: usize,
        ) -> Kind {
            match v {
                V::Const(_) => return Kind::Neutral,
                V::Global(_) | V::Func(_) => return Kind::IntBits,
                V::Inst(_) => {}
            }
            let V::Inst(i) = v else { unreachable!() };
            let Some(depth) = depth.checked_sub(1) else {
                return Kind::Opaque;
            };
            let inst = &m.insts[i as usize];
            match &inst.op {
                Op::Cast(Cast::Bitcast, x) => classify(m, *x, depth, visiting, n_visiting),
                Op::Cast(Cast::UiToFp | Cast::SiToFp, _) => Kind::Float,
                Op::Cast(
                    Cast::FpToUi | Cast::FpToSi | Cast::Trunc | Cast::ZExt | Cast::SExt,
                    _,
                ) => Kind::IntBits,
                Op::Cmp(..) => Kind::IntBits,
                Op::Bin(op, a, b) => {
                    if matches!(m.types[inst.ty.0 as usize], TypeDef::Float | TypeDef::Double) {
                        return Kind::Float;
                    }
                    // Preserve sign-bit / abs-bit float manipulations (`& 0x7FFF_FFFF`,
                    // `^ 0x8000_0000`, `| 0x8000_0000`) by delegating to the non-mask
                    // operand; every other integer arithmetic or bitwise op produces
                    // raw integer / packed bits.
                    let sign_mask = |x: V| -> Option<u32> {
                        let (bits, k) = m.int_k(x)?;
                        (bits == 32).then_some(k as u32)
                    };
                    let passthrough = |mask_ok: fn(u32) -> bool| -> Option<V> {
                        if sign_mask(*a).is_some_and(mask_ok) {
                            Some(*b)
                        } else if sign_mask(*b).is_some_and(mask_ok) {
                            Some(*a)
                        } else {
                            None
                        }
                    };
                    let forwarded = match op {
                        Bin::And => passthrough(|k| k == 0x7FFF_FFFF || k == 0xFFFF_FFFF),
                        Bin::Xor | Bin::Or => passthrough(|k| k == 0x8000_0000),
                        _ => None,
                    };
                    match forwarded {
                        Some(other) => classify(m, other, depth, visiting, n_visiting),
                        None => Kind::IntBits,
                    }
                }
                Op::Select(_, a, b) => {
                    let ka = classify(m, *a, depth, visiting, n_visiting);
                    let kb = classify(m, *b, depth, visiting, n_visiting);
                    match (ka, kb) {
                        (Kind::IntBits, _) | (_, Kind::IntBits) => Kind::IntBits,
                        (Kind::Float, _) | (_, Kind::Float) => Kind::Float,
                        (Kind::Opaque, _) | (_, Kind::Opaque) => Kind::Opaque,
                        _ => Kind::Neutral,
                    }
                }
                Op::Phi(arms) => {
                    if arms.is_empty()
                        || visiting[..n_visiting].contains(&i)
                        || n_visiting >= visiting.len()
                    {
                        return Kind::Opaque;
                    }
                    visiting[n_visiting] = i;
                    let mut saw_float = false;
                    let mut saw_opaque = false;
                    for &(arm, _) in arms {
                        match classify(m, arm, depth, visiting, n_visiting + 1) {
                            Kind::IntBits => return Kind::IntBits,
                            Kind::Float => saw_float = true,
                            Kind::Opaque => saw_opaque = true,
                            Kind::Neutral => {}
                        }
                    }
                    if saw_float {
                        Kind::Float
                    } else if saw_opaque {
                        Kind::Opaque
                    } else {
                        Kind::Neutral
                    }
                }
                Op::Extract(V::Inst(j), _) => match &m.insts[*j as usize].op {
                    Op::Call(f, _) => {
                        let name = m.funcs[*f as usize].name.as_str();
                        if name.starts_with("dx.op.sample")
                            || name.starts_with("dx.op.textureGather")
                        {
                            Kind::Float
                        } else if name.starts_with("dx.op.textureLoad")
                            || name.starts_with("dx.op.cbufferLoadLegacy")
                        {
                            Kind::Neutral
                        } else if name.starts_with("dx.op.binaryWithTwoOuts.i32")
                            || name.starts_with("dx.op.waveActiveBallot")
                        {
                            Kind::IntBits
                        } else {
                            Kind::Opaque
                        }
                    }
                    _ => Kind::Opaque,
                },
                Op::Extract(..) => Kind::Opaque,
                Op::Call(f, args) => {
                    let name = m.funcs[*f as usize].name.as_str();
                    if name.starts_with("dx.op.waveReadLane")
                        || name.starts_with("dx.op.quadRead")
                    {
                        return args
                            .get(1)
                            .map_or(Kind::Opaque, |&x| classify(m, x, depth, visiting, n_visiting));
                    }
                    if name.starts_with("dx.op.textureLoad")
                        || name.starts_with("dx.op.cbufferLoadLegacy")
                    {
                        Kind::Neutral
                    } else if name.starts_with("dx.op.bufferLoad")
                        || name.starts_with("dx.op.rawBufferLoad")
                    {
                        Kind::Opaque
                    } else if name == "dx.op.legacyF32ToF16"
                        || name.ends_with(".i32")
                        || name.ends_with(".i64")
                        || name.starts_with("dx.op.atomic")
                        || name.starts_with("dx.op.threadId")
                        || name.starts_with("dx.op.groupId")
                        || name.starts_with("dx.op.flattenedThreadId")
                        || name.starts_with("dx.op.waveGetLane")
                        || name.starts_with("dx.op.waveActiveBallot")
                        || name.starts_with("dx.op.waveActiveBit")
                        || name.starts_with("dx.op.wavePrefixBit")
                        || name.starts_with("dx.op.getDimensions")
                        || name.starts_with("dx.op.dot4Add")
                    {
                        Kind::IntBits
                    } else if name == "dx.op.legacyF16ToF32"
                        || name.ends_with(".f32")
                        || name.ends_with(".f64")
                        || name.starts_with("dx.op.dot")
                        || name.starts_with("dx.op.eval")
                        || name.starts_with("dx.op.sample")
                        || name.starts_with("dx.op.textureGather")
                    {
                        Kind::Float
                    } else {
                        Kind::Opaque
                    }
                }
                Op::Load(_) | Op::VolatileLoad(_) => Kind::Opaque,
                Op::AtomicRmw(..) | Op::CmpXchg(..) | Op::Gep(..) | Op::Store(..) => Kind::IntBits,
            }
        }
        let mut visiting = [0u32; 16];
        matches!(
            classify(self, v, 16, &mut visiting, 0),
            Kind::Float | Kind::Opaque
        )
    }

    /// Post-`fill_phis` pass for `VICTORY_NAN_SCRUB=1`: inserts the integer
    /// `|bits| >= 0x7F80_0000 -> 0.0` scrub immediately before each
    /// `dx.op.textureStore.f32` for every channel classified by
    /// [`Self::should_scrub_image_store`]. Running after `fill_phis` lets
    /// join-block and loop `Op::Phi` nodes expose all incoming arms so mixed
    /// `R9G9B9E5`/float sink blocks never scrub packed integer arms.
    pub(crate) fn scrub_float_texture_stores(&mut self, i32t: Ty, f32t: Ty) {
        let Some(&store_fn) = self.func_ids.get("dx.op.textureStore.f32") else {
            return;
        };
        let mask = self.i32(0x7FFF_FFFF);
        let inf = self.i32(0x7F80_0000);
        let zero = self.f32(0);
        let i1t = self.int(1);
        for b in 0..self.blocks.len() {
            let has_store = self.blocks[b].body.iter().any(|&id| {
                matches!(&self.insts[id as usize].op, Op::Call(f, args) if *f == store_fn && args.len() == 10)
            });
            if !has_store {
                continue;
            }
            let old = std::mem::take(&mut self.blocks[b].body);
            let mut new_body = Vec::with_capacity(old.len());
            for id in old {
                let store_vals: Option<[V; 4]> = match &self.insts[id as usize].op {
                    Op::Call(f, args) if *f == store_fn && args.len() == 10 => {
                        Some([args[5], args[6], args[7], args[8]])
                    }
                    _ => None,
                };
                if let Some(vals) = store_vals {
                    let mut out = vals;
                    let mut cache: [(V, V); 4] = [(zero, zero); 4];
                    let mut cached = 0usize;
                    let mut changed = false;
                    for (k, &v) in vals.iter().enumerate() {
                        if !self.should_scrub_image_store(v) {
                            continue;
                        }
                        if let Some(&(_, scrubbed)) = cache[..cached].iter().find(|&&(src, _)| src == v) {
                            out[k] = scrubbed;
                            changed = true;
                            continue;
                        }
                        let mut push_inst = |ty: Ty, op: Op| -> V {
                            let nid = self.insts.len() as u32;
                            self.insts.push(Inst { ty, op, flags: 0 });
                            new_body.push(nid);
                            V::Inst(nid)
                        };
                        let bits = push_inst(i32t, Op::Cast(Cast::Bitcast, v));
                        let abs = push_inst(i32t, Op::Bin(Bin::And, bits, mask));
                        let bad = push_inst(i1t, Op::Cmp(pred::IUGE, abs, inf));
                        let scrubbed = push_inst(f32t, Op::Select(bad, zero, v));
                        cache[cached] = (v, scrubbed);
                        cached += 1;
                        out[k] = scrubbed;
                        changed = true;
                    }
                    if changed
                        && let Op::Call(_, args) = &mut self.insts[id as usize].op
                    {
                        args[5..9].copy_from_slice(&out);
                    }
                }
                new_body.push(id);
            }
            self.blocks[b].body = new_body;
        }
    }

    /// For a float that is a number and not an infinity whatever the program
    /// reads: a power of two its magnitude does not pass.
    pub(crate) fn bounded(&self, v: V, depth: u32) -> Option<f32> {
        let mut visiting = [0u32; 12];
        self.bounded_inner(v, depth.min(12), &mut visiting, 0)
    }

    fn bounded_inner(&self, v: V, depth: u32, visiting: &mut [u32; 12], n_visiting: usize) -> Option<f32> {
        if let Some(bits) = self.float_k(v) {
            let k = f32::from_bits(bits);
            return k.is_finite().then(|| k.abs().max(1e-30).log2().ceil());
        }
        let V::Inst(i) = v else { return None };
        let depth = depth.checked_sub(1)?;
        let held = |b: f32| (b < 126.0).then_some(b);
        match &self.insts[i as usize].op {
            Op::Cast(Cast::UiToFp | Cast::SiToFp, _) => Some(32.0),
            Op::Cast(Cast::Bitcast, x) => match *x {
                V::Inst(j) => match self.insts[j as usize].op {
                    Op::Cast(Cast::Bitcast, y) if self.type_of(y) == self.type_of(v) => {
                        self.bounded_inner(y, depth, visiting, n_visiting)
                    }
                    _ => None,
                },
                _ => None,
            },
            Op::Phi(arms) => {
                if arms.is_empty() || visiting[..n_visiting].contains(&i) || n_visiting >= visiting.len() {
                    return None;
                }
                visiting[n_visiting] = i;
                let mut best = f32::NEG_INFINITY;
                for &(val, _) in arms {
                    let b = self.bounded_inner(val, depth, visiting, n_visiting + 1)?;
                    best = best.max(b);
                }
                held(best)
            }
            Op::Bin(Bin::Mul, a, b) => {
                let ba = self.bounded_inner(*a, depth, visiting, n_visiting)?;
                let bb = self.bounded_inner(*b, depth, visiting, n_visiting)?;
                held(ba + bb)
            }
            Op::Bin(Bin::Add | Bin::Sub, a, b) => {
                let ba = self.bounded_inner(*a, depth, visiting, n_visiting)?;
                let bb = self.bounded_inner(*b, depth, visiting, n_visiting)?;
                held(ba.max(bb) + 1.0)
            }
            Op::Bin(Bin::SDiv, a, b) => {
                // `Bin::SDiv` encodes `fdiv` on floating-point operands.
                let k = f32::from_bits(self.float_k(*b)?);
                if !k.is_finite() || k.abs() < (1.0 / 1_048_576.0) {
                    return None;
                }
                let ba = self.bounded_inner(*a, depth, visiting, n_visiting)?;
                held(ba - k.abs().log2().floor())
            }
            Op::Select(_, a, b) => {
                let ba = self.bounded_inner(*a, depth, visiting, n_visiting)?;
                let bb = self.bounded_inner(*b, depth, visiting, n_visiting)?;
                Some(ba.max(bb))
            }
            Op::Call(_, args) => {
                let (_, code) = self.int_k(*args.first()?)?;
                match (code, &args[1..]) {
                    (7, [_]) => Some(0.0),
                    (6, [x]) => self.bounded_inner(*x, depth, visiting, n_visiting),
                    (21, [x]) => {
                        let bx = self.bounded_inner(*x, depth, visiting, n_visiting)?;
                        (bx <= 6.0).then(|| 2.0f32.powf(bx).ceil().min(64.0))
                    }
                    (22 | 12 | 13, [x]) => self.bounded_inner(*x, depth, visiting, n_visiting).map(|_| 0.0),
                    (24, [x]) => {
                        // `sqrt(FMax(a, k))` with finite `k >= 0` and bounded `a`.
                        let V::Inst(j) = *x else { return None };
                        let Op::Call(_, inner) = &self.insts[j as usize].op else { return None };
                        let (_, ic) = self.int_k(*inner.first()?)?;
                        if ic != 35 || inner.len() != 3 {
                            return None;
                        }
                        let (a, kb) = if self.float_k(inner[2]).is_some() {
                            (inner[1], inner[2])
                        } else {
                            (inner[2], inner[1])
                        };
                        let k = f32::from_bits(self.float_k(kb)?);
                        if !k.is_finite() || k < 0.0 {
                            return None;
                        }
                        let ba = self.bounded_inner(a, depth, visiting, n_visiting)?;
                        let bk = k.max(1e-30).log2().ceil();
                        Some((ba.max(bk) * 0.5).ceil())
                    }
                    (25, [x]) => {
                        // `rsqrt(FMax(any, k))` with finite `k >= 2^-30`: IEEE
                        // `maxNum(any, k) >= k > 0` (even for NaN or -Inf; +Inf -> 0),
                        // so `rsqrt` is strictly finite in `[0, 1 / sqrt(k)]`.
                        let V::Inst(j) = *x else { return None };
                        let Op::Call(_, inner) = &self.insts[j as usize].op else { return None };
                        let (_, ic) = self.int_k(*inner.first()?)?;
                        if ic != 35 || inner.len() != 3 {
                            return None;
                        }
                        let k = inner[1..]
                            .iter()
                            .filter_map(|&u| self.float_k(u).map(f32::from_bits))
                            .find(|&k| k.is_finite() && k >= 1e-9)?;
                        Some((-0.5 * k.log2()).ceil().max(0.0))
                    }
                    (26..=29, [x]) => held(self.bounded_inner(*x, depth, visiting, n_visiting)? + 1.0),
                    (35 | 36, [a, b]) => match (
                        self.bounded_inner(*a, depth, visiting, n_visiting),
                        self.bounded_inner(*b, depth, visiting, n_visiting),
                    ) {
                        (Some(x), Some(y)) => Some(x.max(y)),
                        _ => {
                            let other = if code == 35 { 36 } else { 35 };
                            let (inner, k) = if self.float_k(*b).is_some() { (*a, *b) } else { (*b, *a) };
                            let k = self.float_k(k).and_then(|_| self.bounded_inner(k, depth, visiting, n_visiting))?;
                            let V::Inst(j) = inner else { return None };
                            let Op::Call(_, inner) = &self.insts[j as usize].op else { return None };
                            let (_, code) = self.int_k(*inner.first()?)?;
                            let low = inner[1..].iter().find(|x| self.float_k(**x).is_some())?;
                            (code == other).then_some(())?;
                            Some(k.max(self.bounded_inner(*low, depth, visiting, n_visiting)?))
                        }
                    },
                    (46, [a, b, c]) => {
                        let ba = self.bounded_inner(*a, depth, visiting, n_visiting)?;
                        let bb = self.bounded_inner(*b, depth, visiting, n_visiting)?;
                        let bc = self.bounded_inner(*c, depth, visiting, n_visiting)?;
                        held((ba + bb).max(bc) + 1.0)
                    }
                    (54, [a0, a1, b0, b1]) => {
                        let p0 = self.bounded_inner(*a0, depth, visiting, n_visiting)?
                            + self.bounded_inner(*b0, depth, visiting, n_visiting)?;
                        let p1 = self.bounded_inner(*a1, depth, visiting, n_visiting)?
                            + self.bounded_inner(*b1, depth, visiting, n_visiting)?;
                        held(p0.max(p1) + 1.0)
                    }
                    (55, [a0, a1, a2, b0, b1, b2]) => {
                        let p0 = self.bounded_inner(*a0, depth, visiting, n_visiting)?
                            + self.bounded_inner(*b0, depth, visiting, n_visiting)?;
                        let p1 = self.bounded_inner(*a1, depth, visiting, n_visiting)?
                            + self.bounded_inner(*b1, depth, visiting, n_visiting)?;
                        let p2 = self.bounded_inner(*a2, depth, visiting, n_visiting)?
                            + self.bounded_inner(*b2, depth, visiting, n_visiting)?;
                        held(p0.max(p1).max(p2) + 2.0)
                    }
                    (56, [a0, a1, a2, a3, b0, b1, b2, b3]) => {
                        let p0 = self.bounded_inner(*a0, depth, visiting, n_visiting)?
                            + self.bounded_inner(*b0, depth, visiting, n_visiting)?;
                        let p1 = self.bounded_inner(*a1, depth, visiting, n_visiting)?
                            + self.bounded_inner(*b1, depth, visiting, n_visiting)?;
                        let p2 = self.bounded_inner(*a2, depth, visiting, n_visiting)?
                            + self.bounded_inner(*b2, depth, visiting, n_visiting)?;
                        let p3 = self.bounded_inner(*a3, depth, visiting, n_visiting)?
                            + self.bounded_inner(*b3, depth, visiting, n_visiting)?;
                        held(p0.max(p1).max(p2).max(p3) + 2.0)
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }

    #[cfg(test)]
    pub(super) fn call_args<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a [V]> {
        self.insts.iter().filter_map(move |inst| match &inst.op {
            Op::Call(f, args) if self.funcs[*f as usize].name == name => Some(args.as_slice()),
            _ => None,
        })
    }

    /// True if any reachable block contains a floating-point `fcmp` (`pred::FALSE..=pred::TRUE`).
    #[cfg(test)]
    pub(super) fn has_float_cmp(&self) -> bool {
        let mut seen = vec![false; self.blocks.len()];
        let mut stack = vec![0usize];
        if !self.blocks.is_empty() {
            seen[0] = true;
        }
        while let Some(b) = stack.pop() {
            for &s in successors(self.blocks[b].term).iter() {
                if !seen[s] {
                    seen[s] = true;
                    stack.push(s);
                }
            }
        }
        self.blocks.iter().enumerate().any(|(b, blk)| {
            seen[b]
                && blk.body.iter().any(|&id| {
                    matches!(self.insts[id as usize].op, Op::Cmp(p, ..) if p <= pred::TRUE)
                })
        })
    }

    /// Evaluate the integer address arithmetic of a synthetic test shader with known user data.
    #[cfg(test)]
    pub(super) fn address_value(&self, v: V, user: &[u32]) -> Option<u32> {
        if let Some(n) = self.int_value(v) {
            return Some(n as u32);
        }
        let V::Inst(i) = v else { return None };
        let eval = |v| self.address_value(v, user);
        match &self.insts[i as usize].op {
            Op::Bin(op, a, b) => {
                let (a, b) = (eval(*a)?, eval(*b)?);
                Some(match op {
                    Bin::Add => a.wrapping_add(b),
                    Bin::Shl => a.wrapping_shl(b),
                    Bin::LShr => a.wrapping_shr(b),
                    Bin::And => a & b,
                    _ => return None,
                })
            }
            Op::Extract(V::Inst(i), dword) => {
                let Op::Call(f, args) = &self.insts[*i as usize].op else {
                    return None;
                };
                if self.funcs[*f as usize].name != "dx.op.cbufferLoadLegacy.i32" {
                    return None;
                }
                let row = self.int_value(args[2])? as usize;
                user.get(4 * row + *dword as usize).copied()
            }
            Op::Call(f, args)
                if self.funcs[*f as usize].name == "dx.op.binary.i32"
                    && self.int_value(args[0]) == Some(40) =>
            {
                Some(eval(args[1])?.min(eval(args[2])?))
            }
            _ => None,
        }
    }

    /// Resolves any meet-redirect chain for `block`.
    pub(super) fn resolved_block(&self, block: usize) -> usize {
        self.follow(block)
    }

    /// The last instruction emitted into `block` (following redirects).
    pub(super) fn last_inst(&self, block: usize) -> Option<u32> {
        self.blocks[self.follow(block)].body.last().copied()
    }

    /// Batches independent unique-slot same-block wave64 half-wave LDS exchanges
    /// under a single shared `read_barrier` (and shared `trail_barrier` when in
    /// a loop). Must run before [`Self::prune_exchange_barriers`]; returns the
    /// set of deleted `trail_barrier` instruction IDs so callers remove them
    /// from the trailing-barrier candidate list.
    pub(super) fn batch_exchange_barriers(
        &mut self,
        sites: &[ExchangeSite],
    ) -> std::collections::HashSet<u32> {
        let mut dropped_trails = std::collections::HashSet::new();
        if sites.len() < 2 {
            return dropped_trails;
        }
        let effects = self.effects();
        let barrier_fn = self.func_ids.get("dx.op.barrier").copied();
        let discard_fn = self.func_ids.get("dx.op.discard").copied();
        let mut by_block: std::collections::BTreeMap<usize, Vec<&ExchangeSite>> =
            std::collections::BTreeMap::new();
        for s in sites {
            by_block.entry(s.block).or_default().push(s);
        }
        let is_pure = |m: &Self, id: u32| -> bool {
            match &m.insts[id as usize].op {
                Op::Bin(op, ..) => !matches!(op, Bin::UDiv | Bin::SDiv | Bin::URem),
                Op::Cast(..) | Op::Cmp(..) | Op::Select(..) | Op::Extract(..) | Op::Gep(..) => true,
                Op::Call(f, _) => effects[*f as usize] == opt::Effect::Pure,
                _ => false,
            }
        };
        let is_pure_or_lanes = |m: &Self, id: u32| -> bool {
            is_pure(m, id)
                || matches!(&m.insts[id as usize].op, Op::Call(f, _) if effects[*f as usize] == opt::Effect::Lanes)
        };
        for (b, mut group) in by_block {
            if group.len() < 2 {
                continue;
            }
            let pos_map = |body: &[u32]| -> HashMap<u32, usize> {
                body.iter().enumerate().map(|(k, &id)| (id, k)).collect()
            };
            let mut pos = pos_map(&self.blocks[b].body);
            group.retain(|s| pos.contains_key(&s.read_barrier));
            if group.len() < 2 {
                continue;
            }
            group.sort_by_key(|s| pos[&s.read_barrier]);

            let mut leader = group[0];
            for &cur in &group[1..] {
                let (Some(&l_read_pos), Some(&c_read_pos)) =
                    (pos.get(&leader.read_barrier), pos.get(&cur.read_barrier))
                else {
                    leader = cur;
                    continue;
                };
                // Keep batching local (<= 48 insts) so we never hoist exchange
                // loads across large ALU spans and inflate VGPR live ranges.
                const MAX_EXCHANGE_BATCH_SPAN: usize = 48;
                if c_read_pos <= l_read_pos || c_read_pos - l_read_pos > MAX_EXCHANGE_BATCH_SPAN {
                    leader = cur;
                    continue;
                }
                let blocked_between = self.blocks[b].body[l_read_pos + 1..c_read_pos]
                    .iter()
                    .any(|&id| {
                        if id == leader.trail_barrier {
                            return false;
                        }
                        matches!(
                            &self.insts[id as usize].op,
                            Op::Call(f, _) if Some(*f) == barrier_fn || Some(*f) == discard_fn
                        )
                    });
                if blocked_between {
                    leader = cur;
                    continue;
                }
                let mut hoist_set: std::collections::HashSet<u32> = Default::default();
                let mut work: Vec<u32> = Vec::new();
                let mut ok = true;
                for &st in &cur.stores {
                    if let Some(&p) = pos.get(&st)
                        && p > l_read_pos
                        && p < c_read_pos
                    {
                        if hoist_set.insert(st) {
                            work.push(st);
                        }
                    } else {
                        ok = false;
                        break;
                    }
                }
                while ok && let Some(u) = work.pop() {
                    for_each_operand(&self.insts[u as usize].op, |v| {
                        if !ok {
                            return;
                        }
                        if let V::Inst(dep) = v
                            && let Some(&dp) = pos.get(&dep)
                            && dp > l_read_pos
                        {
                            if dp >= c_read_pos {
                                ok = false;
                                return;
                            }
                            if !cur.stores.contains(&dep) && !is_pure_or_lanes(self, dep) {
                                ok = false;
                                return;
                            }
                            if hoist_set.insert(dep) {
                                work.push(dep);
                            }
                        }
                    });
                }
                if !ok {
                    leader = cur;
                    continue;
                }
                let mut load_set: std::collections::HashSet<u32> = Default::default();
                work.clear();
                for &ld in &cur.loads {
                    if let Some(&p) = pos.get(&ld)
                        && p > c_read_pos
                    {
                        if load_set.insert(ld) {
                            work.push(ld);
                        }
                    } else {
                        ok = false;
                        break;
                    }
                }
                while ok && let Some(u) = work.pop() {
                    for_each_operand(&self.insts[u as usize].op, |v| {
                        if !ok {
                            return;
                        }
                        if let V::Inst(dep) = v
                            && let Some(&dp) = pos.get(&dep)
                            && dp > l_read_pos
                            && !hoist_set.contains(&dep)
                        {
                            if !is_pure(self, dep) {
                                ok = false;
                                return;
                            }
                            if load_set.insert(dep) {
                                work.push(dep);
                            }
                        }
                    });
                }
                if !ok {
                    leader = cur;
                    continue;
                }

                let mut hoist_ordered: Vec<u32> = hoist_set.iter().copied().collect();
                hoist_ordered.sort_by_key(|id| pos[id]);
                let mut load_ordered: Vec<u32> = load_set.iter().copied().collect();
                load_ordered.sort_by_key(|id| pos[id]);

                let old = std::mem::take(&mut self.blocks[b].body);
                let mut new_body = Vec::with_capacity(old.len());
                for id in old {
                    if id == leader.read_barrier {
                        new_body.extend_from_slice(&hoist_ordered);
                        new_body.push(id);
                        new_body.extend_from_slice(&load_ordered);
                    } else if id == cur.read_barrier
                        || id == cur.trail_barrier
                        || hoist_set.contains(&id)
                        || load_set.contains(&id)
                    {
                        continue;
                    } else {
                        new_body.push(id);
                    }
                }
                self.blocks[b].body = new_body;
                dropped_trails.insert(cur.trail_barrier);
                pos = pos_map(&self.blocks[b].body);
            }
        }
        dropped_trails
    }

    /// Removes trailing LDS-reuse barriers from unique-slot wave64 half-wave
    /// exchanges whenever no barrier-free CFG path can reach the site's store
    /// again. Each candidate is `(store_block, store_inst, barrier_block, barrier_inst)`.
    pub(super) fn prune_exchange_barriers(&mut self, candidates: &[(usize, u32, usize, u32)]) -> usize {
        if candidates.is_empty() {
            return 0;
        }
        let Some(barrier_fn) = self.func_ids.get("dx.op.barrier").copied() else {
            return 0;
        };
        let cand_set: std::collections::HashSet<u32> =
            candidates.iter().map(|&(_, _, _, b)| b).collect();
        let is_mandatory_sync = |inst_id: u32| -> bool {
            if cand_set.contains(&inst_id) {
                return false;
            }
            let Op::Call(f, args) = &self.insts[inst_id as usize].op else {
                return false;
            };
            *f == barrier_fn
                && args
                    .get(1)
                    .and_then(|&v| self.int_value(v))
                    .is_some_and(|m| m & 1 != 0)
        };
        let n = self.blocks.len();
        let mut to_remove: std::collections::HashSet<u32> = std::collections::HashSet::new();
        let mut visited = vec![false; n];
        let mut stack = Vec::new();
        for &(_store_block, store_inst, barrier_block, barrier_inst) in candidates {
            let Some(pos) = self.blocks[barrier_block]
                .body
                .iter()
                .position(|&id| id == barrier_inst)
            else {
                continue;
            };
            let mut reachable = false;
            let mut synced_in_block = false;
            for &id in &self.blocks[barrier_block].body[pos + 1..] {
                if id == store_inst {
                    reachable = true;
                    break;
                }
                if is_mandatory_sync(id) {
                    synced_in_block = true;
                    break;
                }
            }
            if !reachable && !synced_in_block {
                visited.fill(false);
                stack.clear();
                for &s in successors(self.blocks[barrier_block].term).iter() {
                    if !visited[s] {
                        visited[s] = true;
                        stack.push(s);
                    }
                }
                while let Some(b) = stack.pop() {
                    let mut synced = false;
                    for &id in &self.blocks[b].body {
                        if id == store_inst {
                            reachable = true;
                            break;
                        }
                        if is_mandatory_sync(id) {
                            synced = true;
                            break;
                        }
                    }
                    if reachable {
                        break;
                    }
                    if !synced {
                        for &s in successors(self.blocks[b].term).iter() {
                            if !visited[s] {
                                visited[s] = true;
                                stack.push(s);
                            }
                        }
                    }
                }
            }
            if !reachable {
                to_remove.insert(barrier_inst);
            }
        }
        if to_remove.is_empty() {
            return 0;
        }
        let mut removed = 0;
        for block in &mut self.blocks {
            let before = block.body.len();
            block.body.retain(|id| !to_remove.contains(id));
            removed += before - block.body.len();
        }
        removed
    }

    /// Gives constant `old` the content of `new` (both stay valid).
    pub fn replace_const(&mut self, old: V, new: V) {
        if let (V::Const(o), V::Const(n)) = (old, new) {
            self.consts[o as usize] = self.consts[n as usize].clone();
        }
    }

    /// A function declaration (or `main` with `body`), found by name.
    pub fn function(&mut self, name: &str, ty: Ty, attr: Option<Attr>, body: bool) -> V {
        if let Some(&i) = self.func_ids.get(name) {
            return V::Func(i);
        }
        let i = self.funcs.len() as u32;
        self.funcs.push(Func {
            name: name.into(),
            ty,
            attr,
            body,
        });
        self.func_ids.insert(name.into(), i);
        V::Func(i)
    }

    /// An external global of type `ty` in address space `space` (DXIL
    /// declares thread-group shared memory this way).
    pub fn global(&mut self, name: &str, ty: Ty, space: u32) -> V {
        let ptr = self.ptr_in(ty, space);
        self.globals.push(Global {
            name: name.into(),
            ty,
            ptr,
            space,
            init: None,
        });
        V::Global(self.globals.len() as u32 - 1)
    }

    /// An internal constant global initialised with the constant `init`.
    pub fn constant_global(&mut self, name: &str, init: V) -> V {
        let V::Const(i) = init else {
            panic!("a global initialised with a non-constant")
        };
        let ty = self.consts[i as usize].0;
        let g = self.global(name, ty, 0);
        if let V::Global(n) = g {
            self.globals[n as usize].init = Some(i);
        }
        g
    }

    /// Notes what instruction `v` is for (see [`Tag`]); only when modules
    /// are counted.
    pub fn tag(&mut self, v: V, tag: Tag) {
        if let V::Inst(i) = v
            && (tag == Tag::Counter || census::enabled())
        {
            self.tags.insert(i, tag);
        }
    }

    /// Notes one emulated 16-bit float source instruction (`valu16_op` /
    /// `packed16` / `v_fma_mix*_f16`) by binding its representative result
    /// instruction(s) to a fresh source `op_id`, for post-opt [`census`].
    /// Zero-cost unless [`census::enabled`] is true.
    pub fn note_f16_emulated(&mut self, results: &[V]) {
        if !census::enabled() {
            return;
        }
        let op_id = self.next_f16_op_id;
        let mut inserted = false;
        for &v in results {
            if let V::Inst(i) = v {
                let entry = self.f16_emulated_by_inst.entry(i).or_default();
                if !entry.contains(&op_id) {
                    entry.push(op_id);
                }
                inserted = true;
            }
        }
        if inserted {
            self.next_f16_op_id = op_id.wrapping_add(1);
        }
    }

    /// Notes the `check_b` block of a `Lower::begin_guarded_either` 3-way
    /// guarded diamond, for post-opt [`census`]. Zero-cost unless
    /// [`census::enabled`] is true.
    pub fn note_guarded_either(&mut self, check_b: usize) {
        if census::enabled() {
            self.guarded_either_checks.push(check_b);
        }
    }

    /// Propagates census-only provenance (`Tag::PreciseFmadSplit` and
    /// `f16_emulated_ops`) across `repl` after CSE/simplification so the final
    /// post-opt count is invariant to `tagged-first` vs `untagged-first` order.
    /// No-op unless [`census::enabled`] is true; never touches `Tag::Counter`
    /// or any emitted DXIL instruction.
    pub(super) fn propagate_census_repl(&mut self, repl: &[Option<V>]) {
        if !census::enabled() {
            return;
        }
        let resolve = |mut v: V| -> V {
            for _ in 0..repl.len() {
                match v {
                    V::Inst(i) => match repl.get(i as usize).and_then(|&r| r) {
                        Some(next) if next != v => v = next,
                        _ => break,
                    },
                    _ => break,
                }
            }
            v
        };
        let mut add_precise = Vec::new();
        for (&id, &tag) in &self.tags {
            if tag == Tag::PreciseFmadSplit
                && repl.get(id as usize).and_then(|&r| r).is_some()
                && let V::Inst(rep) = resolve(V::Inst(id))
                && rep != id
                && self.tags.get(&rep) != Some(&Tag::Counter)
            {
                add_precise.push(rep);
            }
        }
        for rep in add_precise {
            self.tags.entry(rep).or_insert(Tag::PreciseFmadSplit);
        }
        if !self.f16_emulated_by_inst.is_empty() {
            let mut add_f16: Vec<(u32, Vec<u32>)> = Vec::new();
            for (&id, op_ids) in &self.f16_emulated_by_inst {
                if repl.get(id as usize).and_then(|&r| r).is_some()
                    && let V::Inst(rep) = resolve(V::Inst(id))
                    && rep != id
                {
                    add_f16.push((rep, op_ids.clone()));
                }
            }
            for (rep, op_ids) in add_f16 {
                let entry = self.f16_emulated_by_inst.entry(rep).or_default();
                for op_id in op_ids {
                    if !entry.contains(&op_id) {
                        entry.push(op_id);
                    }
                }
            }
        }
    }

    /// Copies census-only provenance when an optimisation pass clones `orig`
    /// into `cloned` (e.g. `rebranch_guarded_clusters`). Never alters emitted
    /// DXIL.
    pub(super) fn clone_census_provenance(&mut self, orig: u32, cloned: u32) {
        if let Some(&tag) = self.tags.get(&orig) {
            self.tags.insert(cloned, tag);
        }
        if let Some(op_ids) = self.f16_emulated_by_inst.get(&orig).cloned() {
            let entry = self.f16_emulated_by_inst.entry(cloned).or_default();
            for op_id in op_ids {
                if !entry.contains(&op_id) {
                    entry.push(op_id);
                }
            }
        }
    }

    pub fn new_block(&mut self) -> usize {
        self.blocks.push(Block::default());
        self.blocks.len() - 1
    }

    pub fn block_count(&self) -> usize {
        self.blocks.len()
    }

    pub fn term(&self, block: usize) -> Option<Term> {
        self.blocks.get(block)?.term
    }

    pub fn type_of(&self, v: V) -> Ty {
        match v {
            V::Global(i) => self.globals[i as usize].ptr,
            V::Const(i) => self.consts[i as usize].0,
            V::Inst(i) => self.insts[i as usize].ty,
            V::Func(i) => {
                let t = self.funcs[i as usize].ty;
                *self
                    .type_ids
                    .get(&TypeDef::Ptr(t, 0))
                    .map(|t| Ty(*t))
                    .as_ref()
                    .expect("function pointer type")
            }
        }
    }

    fn follow(&self, mut block: usize) -> usize {
        for _ in 0..64 {
            match self.redirect.get(&block) {
                Some(&next) if next != block => block = next,
                _ => break,
            }
        }
        block
    }

    /// Instructions aimed at `from` after this belong in `to` (a meet closed `from`).
    pub fn continues(&mut self, from: usize, to: usize) {
        self.redirect.insert(from, to);
    }

    fn push(&mut self, block: usize, ty: Ty, op: Op) -> V {
        self.push_with_flags(block, ty, op, 0)
    }

    fn push_with_flags(&mut self, block: usize, ty: Ty, op: Op, flags: u8) -> V {
        let block = self.follow(block);
        let i = self.insts.len() as u32;
        self.insts.push(Inst { ty, op, flags });
        // Terminators are kept apart, so a block can still grow at its end.
        self.blocks[block].body.push(i);
        V::Inst(i)
    }

    pub fn bin(&mut self, block: usize, op: Bin, a: V, b: V) -> V {
        let ty = self.type_of(a);
        self.push(block, ty, Op::Bin(op, a, b))
    }
    /// Floating-point binary op with explicit LLVM 3.7 `FastMathMap` flags
    /// (`0` emits the exact same 3-operand record as [`Self::bin`]).
    pub fn bin_flags(&mut self, block: usize, op: Bin, a: V, b: V, flags: u8) -> V {
        let ty = self.type_of(a);
        self.push_with_flags(block, ty, Op::Bin(op, a, b), flags)
    }
    pub fn cast(&mut self, block: usize, op: Cast, v: V, to: Ty) -> V {
        self.push(block, to, Op::Cast(op, v))
    }
    pub fn cmp(&mut self, block: usize, pred: u8, a: V, b: V) -> V {
        let t = self.int(1);
        self.push(block, t, Op::Cmp(pred, a, b))
    }
    pub fn select(&mut self, block: usize, c: V, t: V, f: V) -> V {
        let ty = self.type_of(t);
        self.push(block, ty, Op::Select(c, t, f))
    }
    pub fn extract(&mut self, block: usize, agg: V, index: u32) -> V {
        let ty = match &self.types[self.type_of(agg).0 as usize] {
            TypeDef::Struct(_, f) => f[index as usize],
            TypeDef::Array(_, t) => *t,
            t => panic!("extractvalue from {t:?}"),
        };
        self.push(block, ty, Op::Extract(agg, index))
    }
    pub fn call(&mut self, block: usize, f: V, args: Vec<V>) -> V {
        let V::Func(i) = f else {
            panic!("call of a non-function")
        };
        let TypeDef::Func(ret, _) = self.types[self.funcs[i as usize].ty.0 as usize] else {
            unreachable!()
        };
        self.push(block, ret, Op::Call(i, args))
    }
    /// A phi at the top of `block`; incoming values come with [`Module::set_phi`].
    pub fn phi(&mut self, block: usize, ty: Ty) -> V {
        let i = self.insts.len() as u32;
        self.insts.push(Inst {
            ty,
            op: Op::Phi(Vec::new()),
            flags: 0,
        });
        self.blocks[block].phis.push(i);
        V::Inst(i)
    }
    /// The address of element `index` of the array `ptr` points to.
    pub fn element(&mut self, block: usize, ptr: V, index: V) -> V {
        let TypeDef::Ptr(arr, space) = self.types[self.type_of(ptr).0 as usize] else {
            panic!("element of a non-pointer")
        };
        let TypeDef::Array(_, elem) = self.types[arr.0 as usize] else {
            panic!("element of a non-array")
        };
        let ty = self.ptr_in(elem, space);
        let zero = self.i32(0);
        self.push(block, ty, Op::Gep(arr, ptr, vec![zero, index]))
    }
    pub fn load(&mut self, block: usize, ptr: V) -> V {
        let TypeDef::Ptr(ty, _) = self.types[self.type_of(ptr).0 as usize] else {
            panic!("load from a non-pointer")
        };
        self.push(block, ty, Op::Load(ptr))
    }
    /// A load the optimiser and the driver must not lift out of a wait loop.
    pub fn load_volatile(&mut self, block: usize, ptr: V) -> V {
        let TypeDef::Ptr(ty, _) = self.types[self.type_of(ptr).0 as usize] else {
            panic!("load from a non-pointer")
        };
        self.push(block, ty, Op::VolatileLoad(ptr))
    }
    pub fn store(&mut self, block: usize, ptr: V, value: V) {
        let void = self.void();
        self.push(block, void, Op::Store(ptr, value));
    }
    pub fn atomic(&mut self, block: usize, op: Rmw, ptr: V, value: V) -> V {
        let ty = self.type_of(value);
        self.push(block, ty, Op::AtomicRmw(op, ptr, value))
    }
    /// The old value of a compare-exchange.
    pub fn cmpxchg(&mut self, block: usize, ptr: V, expected: V, new: V) -> V {
        let (i32t, i1) = (self.type_of(new), self.int(1));
        let pair = self.ty(TypeDef::Struct(None, vec![i32t, i1]));
        let r = self.push(block, pair, Op::CmpXchg(ptr, expected, new));
        self.extract(block, r, 0)
    }

    pub fn set_phi(&mut self, phi: V, incoming: Vec<(V, usize)>) {
        let V::Inst(i) = phi else { panic!() };
        self.insts[i as usize].op = Op::Phi(incoming);
    }
    pub fn terminate(&mut self, block: usize, t: Term) {
        self.blocks[block].term = Some(t);
    }

    /// Gives every loop header one back edge and every block at most one.
    ///
    /// vkd3d-proton's dxil-spirv conversion treats any additional edge as a
    /// forward edge and can then recurse indefinitely over the cycle it
    /// creates. Multiple edges into one header join in a new latch, including
    /// their phi values. If one block branches back to nested headers, its
    /// outer edge gets a dedicated latch and the block stays the inner loop's
    /// exiting latch, as in DXC output.
    ///
    /// Adapted from powplusplus's 364c1bc and desplmfao's 91e3bdf in
    /// Marvisak/VIctory#2309 (head ec845d633b47e4f98789a8f0353c172f3070d942).
    pub fn single_latches(&mut self) {
        let n = self.blocks.len();
        if n == 0 {
            return;
        }
        // Depth-first from the entry: an edge to a block still on the stack
        // is a back edge (the control flow is reducible).
        let mut state = vec![0u8; n];
        let mut stack = vec![(0usize, 0usize)];
        state[0] = 1;
        // When each block was reached: an outer loop's header before its
        // inner loops' headers.
        let mut reached = vec![0; n];
        let mut next = 1;
        let mut latches: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        while let Some(top) = stack.last_mut() {
            let (b, k) = *top;
            let succ = self.successors(b);
            if k < succ.len() {
                top.1 += 1;
                let t = succ[k];
                match state[t] {
                    0 => {
                        state[t] = 1;
                        reached[t] = next;
                        next += 1;
                        stack.push((t, 0));
                    }
                    1 => latches.entry(t).or_default().push(b),
                    _ => {}
                }
            } else {
                state[b] = 2;
                stack.pop();
            }
        }

        // Back edges left as they are: (latch, header).
        let mut kept = Vec::new();
        for (header, mut from) in latches {
            from.sort_unstable();
            from.dedup();
            if let [b] = from[..] {
                kept.push((b, reached[header], header));
            }
            if from.len() < 2 {
                continue;
            }
            let latch = self.new_block();
            for &b in &from {
                self.redirect(b, header, latch);
            }
            self.blocks[latch].term = Some(Term::Br(header));
            for id in self.blocks[header].phis.clone() {
                let Op::Phi(incoming) = self.insts[id as usize].op.clone() else {
                    continue;
                };
                let ty = self.insts[id as usize].ty;
                let (back, mut rest): (Vec<_>, Vec<_>) =
                    incoming.into_iter().partition(|(_, b)| from.contains(b));
                if back.is_empty() {
                    continue;
                }
                let joined = self.phi(latch, ty);
                self.set_phi(joined, back);
                rest.push((joined, latch));
                self.insts[id as usize].op = Op::Phi(rest);
            }
        }

        // A block has two successors, so at most one pair per block. Move
        // the edge to the outer header (reached first).
        kept.sort_unstable();
        for pair in kept.windows(2) {
            let [(b, _, header), (also, ..)] = *pair else {
                unreachable!()
            };
            if b != also {
                continue;
            }
            let latch = self.new_block();
            self.redirect(b, header, latch);
            self.blocks[latch].term = Some(Term::Br(header));
            for &id in &self.blocks[header].phis {
                if let Op::Phi(incoming) = &mut self.insts[id as usize].op {
                    for (_, from) in incoming.iter_mut().filter(|(_, from)| *from == b) {
                        *from = latch;
                    }
                }
            }
        }
    }

    fn successors(&self, b: usize) -> Succs {
        successors(self.blocks[b].term)
    }

    /// Makes `b`'s edges to `from` go to `to`.
    fn redirect(&mut self, b: usize, from: usize, to: usize) {
        let redirect = |t: usize| if t == from { to } else { t };
        self.blocks[b].term = match self.blocks[b].term {
            Some(Term::Br(t)) => Some(Term::Br(redirect(t))),
            Some(Term::CondBr(c, t, f)) => Some(Term::CondBr(c, redirect(t), redirect(f))),
            other => other,
        };
    }

    /// Moves a mesh program's vertex output stores (`dx.op.storeVertexOutput.*`)
    /// from where the console exports them (the end of the program, under the
    /// export's condition) to where the values they store are made, and returns
    /// how many moved.
    ///
    /// The console holds what it exports in its registers until the export;
    /// NVIDIA's compiler does the same with the stores at the end, which in
    /// the title's mesh programs takes 206 to 255 registers a thread (17%
    /// occupancy). Storing each channel where its value is made frees the
    /// register immediately (79 to 143 registers, -24% to -49% mesh GPU time on NVIDIA).
    ///
    /// Caller must ensure `threads[0] <= mesh.max_vertices`, so every lane writes
    /// only its own in-bounds vertex (never observed by another lane or by a
    /// culled vertex). Stores never precede `setMeshOutputCounts` or
    /// `flattenedThreadIdInGroup` in block 0, and are never hoisted into a loop.
    pub fn hoist_vertex_stores(&mut self) -> usize {
        self.hoist_output_stores(true)
    }

    /// Moves a vertex shader's output stores (`dx.op.storeOutput.*`) from the
    /// console's export block to where the values they store are made, freeing
    /// output attribute registers early on NVIDIA (`ASTORE`).
    pub fn hoist_vs_output_stores(&mut self) -> usize {
        self.hoist_output_stores(false)
    }

    fn hoist_output_stores(&mut self, mesh: bool) -> usize {
        if self.blocks.is_empty() {
            return 0;
        }
        let named = |m: &Self, name: &str| m.func_ids.get(name).copied();
        let store_names = if mesh {
            ["dx.op.storeVertexOutput.f32", "dx.op.storeVertexOutput.i32"]
        } else {
            ["dx.op.storeOutput.f32", "dx.op.storeOutput.i32"]
        };
        let stores: Vec<u32> = store_names.iter().filter_map(|n| named(self, n)).collect();
        if stores.is_empty() {
            return 0;
        }
        fn call_of(m: &Module, i: u32) -> Option<(u32, &[V])> {
            match &m.insts[i as usize].op {
                Op::Call(f, args) => Some((*f, args.as_slice())),
                _ => None,
            }
        }
        let reached = self.reached();
        // For mesh shaders, locate the unique reachable `setMeshOutputCounts`
        // (which may sit in a post-load block `counts_blk != 0` under
        // `GS_ALLOC_REQ`, and may end in a `p == 0` early-ret branch into
        // `live_blk`) and compute the set of blocks strictly dominated by that
        // hoisting root so no hoisted `storeVertexOutput` ever runs before
        // `setMeshOutputCounts` or on an empty `p == 0` meshlet path.
        let (flat, flat_floor_entry, root_blk, floor_root): (Option<u32>, usize, usize, usize) = if mesh {
            let (Some(counts), Some(flat)) = (
                named(self, "dx.op.setMeshOutputCounts"),
                named(self, "dx.op.flattenedThreadIdInGroup.i32"),
            ) else {
                return 0;
            };
            let mut flat_pos = None::<usize>;
            for (k, &i) in self.blocks[0].body.iter().enumerate() {
                if let Some((f, _)) = call_of(self, i)
                    && f == flat
                {
                    flat_pos = Some(flat_pos.map_or(k, |x| x.max(k)));
                }
            }
            let Some(flat_pos) = flat_pos else {
                return 0;
            };
            let mut counts_site: Option<(usize, usize)> = None;
            let mut multi_counts = false;
            for (b, blk) in self.blocks.iter().enumerate() {
                if !reached[b] {
                    continue;
                }
                for (k, &i) in blk.body.iter().enumerate() {
                    if let Some((f, _)) = call_of(self, i)
                        && f == counts
                    {
                        if counts_site.is_some() {
                            multi_counts = true;
                        } else {
                            counts_site = Some((b, k));
                        }
                    }
                }
            }
            if multi_counts {
                return 0;
            }
            let Some((counts_blk, counts_pos)) = counts_site else {
                return 0;
            };
            let (root_blk, floor_root) = if let Some(Term::CondBr(_, live_blk, empty_ret_blk)) =
                self.blocks[counts_blk].term
                && self.blocks[empty_ret_blk].body.is_empty()
                && matches!(self.blocks[empty_ret_blk].term, Some(Term::Ret))
            {
                (live_blk, 0)
            } else {
                let floor = if counts_blk == 0 {
                    (counts_pos + 1).max(flat_pos + 1)
                } else {
                    counts_pos + 1
                };
                (counts_blk, floor)
            };
            (Some(flat), flat_pos + 1, root_blk, floor_root)
        } else {
            (None, 0, 0, 0)
        };
        let dominated_by_root: Vec<bool> = if root_blk == 0 {
            reached.clone()
        } else {
            let mut without_root = vec![false; self.blocks.len()];
            let mut work = vec![0usize];
            while let Some(x) = work.pop() {
                if x == root_blk || std::mem::replace(&mut without_root[x], true) {
                    continue;
                }
                work.extend(successors(self.blocks[x].term).iter().copied());
            }
            (0..self.blocks.len())
                .map(|b| reached[b] && (b == root_blk || !without_root[b]))
                .collect()
        };
        let pure_calls: Vec<u32> = ["dx.op.legacyF16ToF32", "dx.op.legacyF32ToF16"]
            .iter()
            .filter_map(|n| named(self, n))
            .collect();
        // Where each reachable instruction is: (block, index in body), phis at usize::MAX.
        let mut at: HashMap<u32, (usize, usize)> = HashMap::new();
        let mut preds = vec![Vec::new(); self.blocks.len()];
        let mut uses = vec![0u32; self.insts.len()];
        let expected_args = if mesh { 6 } else { 5 };
        let mut found: Vec<(usize, usize, u32, Vec<V>)> = Vec::new();
        let mut channels: HashMap<(V, V, V), usize> = HashMap::new();
        for (b, blk) in self.blocks.iter().enumerate() {
            if !reached[b] {
                continue;
            }
            for &s in successors(blk.term).iter() {
                preds[s].push(b);
            }
            for &i in &blk.phis {
                at.insert(i, (b, usize::MAX));
                for_each_operand(&self.insts[i as usize].op, |v| {
                    if let V::Inst(u) = v {
                        uses[u as usize] = uses[u as usize].saturating_add(1);
                    }
                });
            }
            for (k, &i) in blk.body.iter().enumerate() {
                at.insert(i, (b, k));
                for_each_operand(&self.insts[i as usize].op, |v| {
                    if let V::Inst(u) = v {
                        uses[u as usize] = uses[u as usize].saturating_add(1);
                    }
                });
                if let Some((f, args)) = call_of(self, i)
                    && stores.contains(&f)
                    && args.len() == expected_args
                {
                    *channels.entry((args[1], args[2], args[3])).or_default() += 1;
                    found.push((b, k, i, args.to_vec()));
                }
            }
            if let Some(Term::CondBr(V::Inst(c), ..)) = blk.term {
                uses[c as usize] = uses[c as usize].saturating_add(1);
            }
        }
        let is_entry_flat = |m: &Self, v: V| match (flat, v) {
            (Some(flat_f), V::Inst(i)) => {
                call_of(m, i).is_some_and(|(f, _)| f == flat_f)
                    && at.get(&i).is_some_and(|&(fb, k)| fb == 0 && k < flat_floor_entry)
            }
            _ => false,
        };
        // Blocks on a cycle: reachable from one of their successors.
        let mut cycle_cache: Vec<Option<bool>> = vec![None; self.blocks.len()];
        let mut on_cycle = |m: &Self, b: usize| -> bool {
            if let Some(c) = cycle_cache[b] {
                return c;
            }
            let mut seen = vec![false; m.blocks.len()];
            let mut work: Vec<usize> = successors(m.blocks[b].term).to_vec();
            let mut hit = false;
            while let Some(x) = work.pop() {
                if x == b {
                    hit = true;
                    break;
                }
                if !std::mem::replace(&mut seen[x], true) {
                    work.extend(successors(m.blocks[x].term).iter());
                }
            }
            cycle_cache[b] = Some(hit);
            hit
        };
        // Insertions before body index k of block b (k = len: at the end).
        let mut inserts: BTreeMap<(usize, usize), Vec<u32>> = BTreeMap::new();
        let mut removed: std::collections::HashSet<u32> = Default::default();
        let mut moved = 0;
        for (b, k_store, store, args) in found {
            if channels[&(args[1], args[2], args[3])] != 1 {
                continue;
            }
            if !args[..4].iter().all(|a| matches!(a, V::Const(_))) {
                continue;
            }
            if mesh && !is_entry_flat(self, args[5]) {
                continue;
            }
            // The conversion from the stored value back to the one value it is made of.
            let mut chain: Vec<u32> = Vec::new();
            let mut roots: Vec<V> = Vec::new();
            let mut work = vec![args[4]];
            while let Some(v) = work.pop() {
                let V::Inst(i) = v else { continue };
                if chain.contains(&i) || roots.contains(&v) {
                    continue;
                }
                let local = at.get(&i).is_some_and(|&(bb, k)| bb == b && k != usize::MAX);
                let pure = match &self.insts[i as usize].op {
                    Op::Bin(op, ..) => !matches!(op, Bin::UDiv | Bin::SDiv | Bin::URem),
                    Op::Cast(..) | Op::Extract(..) => true,
                    Op::Call(f, _) => pure_calls.contains(f),
                    _ => false,
                };
                if local && pure {
                    chain.push(i);
                    for_each_operand(&self.insts[i as usize].op, |o| work.push(o));
                } else if mesh && is_entry_flat(self, v) {
                } else {
                    roots.push(v);
                }
            }
            if roots.len() != 1 {
                continue;
            }
            chain.sort_by_key(|i| at[i].1);
            // Where the value is final: (value, block, insert before index).
            let mut places: Vec<(V, usize, usize)> = Vec::new();
            #[allow(clippy::too_many_arguments)]
            fn plan(
                m: &Module,
                v: V,
                depth: u32,
                at: &HashMap<u32, (usize, usize)>,
                root_blk: usize,
                floor_root: usize,
                dominated_by_root: &[bool],
                preds: &[Vec<usize>],
                on_cycle: &mut dyn FnMut(&Module, usize) -> bool,
                out: &mut Vec<(V, usize, usize)>,
            ) -> bool {
                let V::Inst(i) = v else { return false };
                let Some(&(b, k)) = at.get(&i) else {
                    return false;
                };
                if k != usize::MAX {
                    if on_cycle(m, b) || !dominated_by_root[b] {
                        return false;
                    }
                    let pos = if b == root_blk {
                        (k + 1).max(floor_root)
                    } else {
                        k + 1
                    };
                    out.push((v, b, pos));
                    return true;
                }
                let Op::Phi(inc) = &m.insts[i as usize].op else {
                    return false;
                };
                if depth == 0 || on_cycle(m, b) || inc.len() != preds[b].len() {
                    return false;
                }
                let made: Vec<&(V, usize)> = inc
                    .iter()
                    .filter(|(x, _)| !matches!(x, V::Const(_)))
                    .collect();
                let direct = |from: usize| matches!(m.blocks[from].term, Some(Term::Br(t)) if t == b);
                let end_of = |from: usize| {
                    let end = m.blocks[from].body.len();
                    if from == root_blk {
                        end.max(floor_root)
                    } else {
                        end
                    }
                };
                if made.len() != 1 {
                    if !inc
                        .iter()
                        .all(|&(_, from)| direct(from) && !on_cycle(m, from) && dominated_by_root[from])
                    {
                        return false;
                    }
                    for &(x, from) in inc {
                        let k = match x {
                            V::Inst(i) => match at.get(&i) {
                                Some(&(bb, k)) if bb == from && k != usize::MAX => {
                                    if from == root_blk {
                                        (k + 1).max(floor_root)
                                    } else {
                                        k + 1
                                    }
                                }
                                _ => end_of(from),
                            },
                            _ => end_of(from),
                        };
                        out.push((x, from, k));
                    }
                    return true;
                }
                for &(x, from) in inc {
                    if let V::Const(_) = x {
                        if !direct(from) || on_cycle(m, from) || !dominated_by_root[from] {
                            return false;
                        }
                        out.push((x, from, end_of(from)));
                    }
                }
                plan(
                    m,
                    made[0].0,
                    depth - 1,
                    at,
                    root_blk,
                    floor_root,
                    dominated_by_root,
                    preds,
                    on_cycle,
                    out,
                )
            }
            if !plan(
                self,
                roots[0],
                4,
                &at,
                root_blk,
                floor_root,
                &dominated_by_root,
                &preds,
                &mut on_cycle,
                &mut places,
            ) {
                continue;
            }
            // Skip pure no-op moves within the same block.
            let earliest_orig = chain.first().map_or(k_store, |c| at[c].1);
            if places.len() == 1 && places[0].1 == b && places[0].2 >= earliest_orig {
                continue;
            }
            // Emit a copy of the conversion chain and store at each planned site.
            for (value, pb, pk) in places {
                let mut map: HashMap<V, V> = HashMap::new();
                map.insert(roots[0], value);
                let mut made = Vec::with_capacity(chain.len() + 1);
                for &c in &chain {
                    let mut inst = self.insts[c as usize].clone();
                    opt::map_operands(&mut inst.op, |o| *map.get(&o).unwrap_or(&o));
                    let n = self.insts.len() as u32;
                    self.insts.push(inst);
                    map.insert(V::Inst(c), V::Inst(n));
                    made.push(n);
                }
                let mut inst = self.insts[store as usize].clone();
                opt::map_operands(&mut inst.op, |o| *map.get(&o).unwrap_or(&o));
                let n = self.insts.len() as u32;
                self.insts.push(inst);
                made.push(n);
                inserts.entry((pb, pk)).or_default().extend(made);
            }
            fn drop_inst(
                i: u32,
                removed: &mut std::collections::HashSet<u32>,
                insts: &[Inst],
                uses: &mut [u32],
            ) {
                removed.insert(i);
                for_each_operand(&insts[i as usize].op, |v| {
                    if let V::Inst(j) = v {
                        uses[j as usize] = uses[j as usize].saturating_sub(1);
                    }
                });
            }
            drop_inst(store, &mut removed, &self.insts, &mut uses);
            // Later links first: a conversion only dropped links read goes too.
            for &c in chain.iter().rev() {
                if uses[c as usize] == 0 {
                    drop_inst(c, &mut removed, &self.insts, &mut uses);
                }
            }
            moved += 1;
        }
        if moved == 0 {
            return 0;
        }
        for (b, blk) in self.blocks.iter_mut().enumerate() {
            let old = std::mem::take(&mut blk.body);
            let mut body = Vec::with_capacity(old.len());
            for (k, &i) in old.iter().enumerate() {
                if let Some(add) = inserts.get(&(b, k)) {
                    body.extend(add);
                }
                if !removed.contains(&i) {
                    body.push(i);
                }
            }
            if let Some(add) = inserts.get(&(b, old.len())) {
                body.extend(add);
            }
            blk.body = body;
        }
        moved
    }

    pub fn md_str(&mut self, s: &str) -> Md {
        self.mds.push(MdDef::Str(s.into()));
        Md(self.mds.len() as u32 - 1)
    }
    pub fn md_value(&mut self, v: V) -> Md {
        let ty = self.type_of(v);
        self.mds.push(MdDef::Value(ty, v));
        Md(self.mds.len() as u32 - 1)
    }
    pub fn md_node(&mut self, ops: Vec<Option<Md>>) -> Md {
        self.mds.push(MdDef::Node(ops));
        Md(self.mds.len() as u32 - 1)
    }
    pub fn named_md(&mut self, name: &str, nodes: Vec<Md>) {
        self.named.push((name.into(), nodes));
    }

    /// The module as bitcode.
    /// Which instructions are written: every body instruction, the branch
    /// conditions, and whatever they read, transitively (a phi nothing reads
    /// is dropped). A worklist visits each instruction once, so a long chain
    /// of merges costs one pass, not one pass per merge.
    fn live(&self) -> Vec<bool> {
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
        for b in &self.blocks {
            for &i in &b.body {
                mark(&mut live, &mut work, V::Inst(i));
            }
            if let Some(Term::CondBr(c, ..)) = b.term {
                mark(&mut live, &mut work, c);
            }
        }
        while let Some(i) = work.pop() {
            for_each_operand(&self.insts[i as usize].op, |v| {
                mark(&mut live, &mut work, v)
            });
        }
        live
    }

    #[cfg(test)]
    pub(crate) fn cmp_preds(&self) -> Vec<u8> {
        self.insts
            .iter()
            .filter_map(|i| {
                if let Op::Cmp(p, ..) = &i.op {
                    Some(*p)
                } else {
                    None
                }
            })
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn select_count(&self) -> usize {
        self.insts
            .iter()
            .filter(|i| matches!(i.op, Op::Select(..)))
            .count()
    }

    pub fn write(&self) -> Vec<u8> {
        let mut w = Writer::default();
        w.bytes(b"BC\xC0\xDE");
        w.enter(MODULE_BLOCK, 3);
        w.record(1, &[1]); // VERSION: relative value ids

        // Attribute groups 1-4 and one list per group.
        w.enter(PARAMATTR_GROUP_BLOCK, 3);
        for (id, kinds) in [
            (1, &[18u64, 20][..]),
            (2, &[18]),
            (3, &[18, 21]),
            (4, &[12, 18]),
        ] {
            let mut r = vec![id, 0xFFFF_FFFF];
            for &k in kinds {
                r.extend([0, k]);
            }
            w.record(3, &r);
        }
        w.exit();
        w.enter(PARAMATTR_BLOCK, 3);
        for id in 1..=4 {
            w.record(2, &[id]);
        }
        w.exit();

        w.enter(TYPE_BLOCK, 4);
        w.record(1, &[self.types.len() as u64]);
        for t in &self.types {
            match t {
                TypeDef::Void => w.record(2, &[]),
                TypeDef::Float => w.record(3, &[]),
                TypeDef::Double => w.record(4, &[]),
                TypeDef::Int(b) => w.record(7, &[u64::from(*b)]),
                TypeDef::Ptr(p, space) => w.record(8, &[u64::from(p.0), u64::from(*space)]),
                TypeDef::Array(n, e) => w.record(11, &[u64::from(*n), u64::from(e.0)]),
                TypeDef::Vector(n, e) => w.record(12, &[u64::from(*n), u64::from(e.0)]),
                TypeDef::Struct(name, fields) => {
                    let mut r = vec![0];
                    r.extend(fields.iter().map(|f| u64::from(f.0)));
                    match name {
                        Some(n) => {
                            w.record(19, &chars(n));
                            w.record(20, &r);
                        }
                        None => w.record(18, &r),
                    }
                }
                TypeDef::Func(ret, params) => {
                    let mut r = vec![0, u64::from(ret.0)];
                    r.extend(params.iter().map(|p| u64::from(p.0)));
                    w.record(21, &r);
                }
            }
        }
        w.exit();

        w.record(2, &chars("dxil-ms-dx"));
        w.record(
            3,
            &chars(
                "e-m:e-p:32:32-i1:32-i8:32-i16:32-i32:32-i64:64-f16:32-f32:32-f64:64-n8:16:32:64",
            ),
        );
        let first_const = (self.globals.len() + self.funcs.len()) as u64;
        for g in &self.globals {
            // [type, address space << 2 | explicit type | constant, init id
            // + 1, linkage (external 0, internal 3), log2 alignment + 1,
            // section]
            let (constant, init, linkage) = match g.init {
                Some(i) => (1, first_const + u64::from(i) + 1, 3),
                None => (0, 0, 0),
            };
            w.record(
                7,
                &[
                    u64::from(g.ty.0),
                    u64::from(g.space) << 2 | 2 | constant,
                    init,
                    linkage,
                    3,
                    0,
                ],
            );
        }
        for f in &self.funcs {
            // [type, cc, isproto, linkage, paramattr, align, section,
            // visibility, gc, unnamed_addr, prologue, dllstorage, comdat, prefix]
            let attr = f.attr.map_or(0, |a| a as u64);
            w.record(
                8,
                &[
                    u64::from(f.ty.0),
                    0,
                    u64::from(!f.body),
                    0,
                    attr,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                ],
            );
        }

        // Value ids: globals, functions, constants, instructions.
        let globals = self.globals.len() as u32;
        let funcs = globals + self.funcs.len() as u32;
        let const_id = |i: u32| u64::from(funcs + i);
        w.enter(CONSTANTS_BLOCK, 4);
        let mut current = None;
        for (ty, c) in &self.consts {
            if current != Some(*ty) {
                w.record(1, &[u64::from(ty.0)]);
                current = Some(*ty);
            }
            match c {
                Const::Undef => w.record(3, &[]),
                Const::Int(v) => w.record(4, &[signed(*v)]),
                Const::Float(bits) => w.record(6, &[u64::from(*bits)]),
                Const::Aggregate(ids) => {
                    let r: Vec<u64> = ids.iter().map(|&i| const_id(i)).collect();
                    w.record(7, &r);
                }
            }
        }
        w.exit();

        // Phis nothing reads are left out (one register per phi makes many).
        let live = self.live();

        // Blocks are laid out in reverse postorder, so every block follows
        // its forward predecessors (drivers take a branch to an earlier
        // block for a loop's back edge).
        let succs = |b: usize| successors(self.blocks[b].term);
        let mut seen = vec![false; self.blocks.len()];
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
        let mut pos = vec![u64::MAX; self.blocks.len()];
        for (n, &b) in post.iter().enumerate() {
            pos[b] = n as u64;
        }
        // An empty latch (only a branch back to its loop header) is folded
        // into its one predecessor, so the exiting block is the latch as in
        // DXC's loops; the AMD driver hangs on divergent loops otherwise.
        let mut preds = vec![Vec::new(); self.blocks.len()];
        let mut branches_back = vec![false; self.blocks.len()];
        for &b in &post {
            for &s in succs(b).iter() {
                preds[s].push(b);
                branches_back[b] |= pos[s] <= pos[b];
            }
        }
        let mut fold = vec![None; self.blocks.len()];
        for &b in &post {
            let blk = &self.blocks[b];
            if let (Some(Term::Br(h)), true, [p]) = (
                blk.term,
                blk.phis.iter().all(|&i| !live[i as usize]) && blk.body.is_empty(),
                &preds[b][..],
            ) && pos[h] < pos[b]
                && !succs(*p).contains(&h)
                && !branches_back[*p]
            {
                fold[b] = Some((*p, h));
                branches_back[*p] = true;
            }
        }
        let layout: Vec<usize> = post.into_iter().filter(|&b| fold[b].is_none()).collect();
        let mut pos = vec![u64::MAX; self.blocks.len()];
        for (n, &b) in layout.iter().enumerate() {
            pos[b] = n as u64;
        }
        // Branch targets and phi blocks through folded latches.
        let target = |t: usize| fold[t].map_or(pos[t], |(_, h)| pos[h]);
        let from = |b: usize| fold[b].map_or(pos[b], |(p, _)| pos[p]);

        // Instruction value ids, in layout order.
        let base = funcs + self.consts.len() as u32;
        let mut ids = vec![u32::MAX; self.insts.len()];
        let mut next = base;
        for b in layout.iter().map(|&b| &self.blocks[b]) {
            for &i in b.phis.iter().filter(|&&i| live[i as usize]).chain(&b.body) {
                if !self.is_void(self.insts[i as usize].ty) {
                    ids[i as usize] = next;
                    next += 1;
                }
            }
        }
        let abs = |v: V| -> u32 {
            match v {
                V::Global(i) => i,
                V::Func(i) => globals + i,
                V::Const(i) => funcs + i,
                V::Inst(i) => {
                    let id = ids[i as usize];
                    assert_ne!(id, u32::MAX, "use of a void value");
                    id
                }
            }
        };

        w.enter(METADATA_BLOCK, 3);
        for m in &self.mds {
            match m {
                MdDef::Str(s) => w.record(1, &chars(s)),
                MdDef::Value(ty, v) => w.record(2, &[u64::from(ty.0), u64::from(abs(*v))]),
                MdDef::Node(ops) => {
                    let r: Vec<u64> = ops
                        .iter()
                        .map(|o| o.map_or(0, |m| u64::from(m.0) + 1))
                        .collect();
                    w.record(3, &r);
                }
            }
        }
        for (name, nodes) in &self.named {
            w.record(4, &chars(name));
            let r: Vec<u64> = nodes.iter().map(|m| u64::from(m.0)).collect();
            w.record(10, &r);
        }
        w.exit();
        // The metadata kinds an LLVM 3.7 module declares, as DXC writes them.
        w.enter(METADATA_BLOCK, 3);
        for (id, kind) in [
            "dbg",
            "tbaa",
            "prof",
            "fpmath",
            "range",
            "tbaa.struct",
            "invariant.load",
            "alias.scope",
            "noalias",
            "nontemporal",
            "llvm.mem.parallel_loop_access",
            "nonnull",
            "dereferenceable",
            "dereferenceable_or_null",
        ]
        .into_iter()
        .enumerate()
        {
            let mut r = vec![id as u64];
            r.extend(chars(kind));
            w.record(6, &r);
        }
        w.exit();

        w.enter(VALUE_SYMTAB_BLOCK, 4);
        let names = self.globals.iter().map(|g| &g.name);
        for (i, name) in names.chain(self.funcs.iter().map(|f| &f.name)).enumerate() {
            let mut r = vec![i as u64];
            r.extend(chars(name));
            w.record(1, &r);
        }
        w.exit();

        let any_fast = self.fast_fp || self.insts.iter().any(|inst| inst.flags != 0);
        let (strict_cone, strict_all) = if any_fast {
            let cone = self.strict_fp_cone();
            let mut all = cone.clone();
            self.extend_strict_fp_local(&mut all);
            (cone, all)
        } else {
            (Vec::new(), Vec::new())
        };

        w.enter(FUNCTION_BLOCK, 4);
        w.record(1, &[layout.len() as u64]);
        let mut inst_id = base;
        // The operands of variable-length records, reused across them.
        let mut r: Vec<u64> = Vec::new();
        for b in layout.iter().map(|&b| &self.blocks[b]) {
            for &i in b.phis.iter().filter(|&&i| live[i as usize]).chain(&b.body) {
                let inst = &self.insts[i as usize];
                let rel = |v: V| {
                    let a = abs(v);
                    assert!(a < inst_id, "forward reference outside a phi");
                    u64::from(inst_id - a)
                };
                match &inst.op {
                    Op::Bin(op, a, b) => {
                        let is_float = matches!(self.types[inst.ty.0 as usize], TypeDef::Float);
                        let is_fneg =
                            is_float && *op == Bin::Sub && self.f32_value(*a) == Some(0.0);
                        let flags = if !any_fast {
                            0
                        } else if is_fneg || (is_float && strict_cone[i as usize]) {
                            // Full backward cone of strict outputs / isSpecialFloat /
                            // fcmp ord/uno and sign-bit negations stay strictly IEEE-754.
                            0
                        } else if is_float && strict_all[i as usize] {
                            // Local non-finite guard (`Bin::SDiv`, or float Add/Sub/Mul
                            // with `may_be_non_finite` operands): strip `fast`/`nnan`/`ninf`
                            // while preserving `DEFAULT_PROD = 0xbc` `ALLOW_RECIPROCAL` on
                            // explicit `v_rcp_f32` divisions outside `strict_cone`.
                            inst.flags & !(fmf::UNSAFE_ALGEBRA | fmf::NO_NANS | fmf::NO_INFS)
                        } else if inst.flags != 0 {
                            inst.flags
                        } else if self.fast_fp
                            && is_float
                            && matches!(op, Bin::Add | Bin::Sub | Bin::Mul | Bin::SDiv)
                        {
                            fmf::FAST
                        } else {
                            0
                        };
                        if flags != 0 {
                            w.record(2, &[rel(*a), rel(*b), *op as u64, u64::from(flags)]);
                        } else {
                            w.record(2, &[rel(*a), rel(*b), *op as u64]);
                        }
                    }
                    Op::Cast(op, v) => w.record(3, &[rel(*v), u64::from(inst.ty.0), *op as u64]),
                    Op::Cmp(p, a, b) => w.record(28, &[rel(*a), rel(*b), u64::from(*p)]),
                    Op::Select(c, t, f) => w.record(29, &[rel(*t), rel(*f), rel(*c)]),
                    Op::Extract(a, idx) => w.record(26, &[rel(*a), u64::from(*idx)]),
                    Op::Call(f, args) => {
                        r.clear();
                        r.extend([0, 1 << 15, u64::from(self.funcs[*f as usize].ty.0)]);
                        r.push(rel(V::Func(*f)));
                        r.extend(args.iter().map(|&a| rel(a)));
                        w.record(34, &r);
                    }
                    Op::Phi(incoming) => {
                        r.clear();
                        r.push(u64::from(inst.ty.0));
                        for &(v, b) in incoming {
                            r.push(signed(i64::from(inst_id) - i64::from(abs(v))));
                            r.push(from(b));
                        }
                        w.record(16, &r);
                    }
                    Op::Gep(ty, p, idx) => {
                        r.clear();
                        r.extend([0, u64::from(ty.0), rel(*p)]);
                        r.extend(idx.iter().map(|&i| rel(i)));
                        w.record(43, &r);
                    }
                    // Alignment 4 (log2 + 1), not volatile.
                    Op::Load(p) => w.record(20, &[rel(*p), u64::from(inst.ty.0), 3, 0]),
                    // The last field is the volatile bit: the wait must read again.
                    Op::VolatileLoad(p) => w.record(20, &[rel(*p), u64::from(inst.ty.0), 3, 1]),
                    Op::Store(p, v) => w.record(44, &[rel(*p), rel(*v), 3, 0]),
                    // Sequentially consistent, across threads.
                    Op::AtomicRmw(op, p, v) => {
                        w.record(38, &[rel(*p), rel(*v), *op as u64, 0, 6, 1])
                    }
                    Op::CmpXchg(p, c, n) => {
                        w.record(46, &[rel(*p), rel(*c), rel(*n), 0, 6, 1, 6, 0]);
                    }
                }
                if !self.is_void(inst.ty) {
                    inst_id += 1;
                }
            }
            match b.term.expect("unterminated block") {
                Term::Ret => w.record(10, &[]),
                Term::Br(t) => w.record(11, &[target(t)]),
                Term::CondBr(c, t, f) => {
                    let a = abs(c);
                    assert!(a < inst_id);
                    w.record(11, &[target(t), target(f), u64::from(inst_id - a)]);
                }
            }
        }
        w.exit();
        w.exit();
        w.finish()
    }
}

const MODULE_BLOCK: u64 = 8;
const PARAMATTR_BLOCK: u64 = 9;
const PARAMATTR_GROUP_BLOCK: u64 = 10;
const CONSTANTS_BLOCK: u64 = 11;
const FUNCTION_BLOCK: u64 = 12;
const VALUE_SYMTAB_BLOCK: u64 = 14;
const METADATA_BLOCK: u64 = 15;
const TYPE_BLOCK: u64 = 17;

/// Calls `f` with every value `op` reads, in operand order.
fn for_each_operand(op: &Op, mut f: impl FnMut(V)) {
    match op {
        Op::Bin(_, a, b) | Op::Cmp(_, a, b) | Op::Store(a, b) | Op::AtomicRmw(_, a, b) => {
            f(*a);
            f(*b);
        }
        Op::Cast(_, v) | Op::Extract(v, _) | Op::Load(v) | Op::VolatileLoad(v) => f(*v),
        Op::Select(a, b, c) | Op::CmpXchg(a, b, c) => {
            f(*a);
            f(*b);
            f(*c);
        }
        Op::Call(_, args) => args.iter().copied().for_each(f),
        Op::Phi(inc) => inc.iter().for_each(|x| f(x.0)),
        Op::Gep(_, p, idx) => {
            f(*p);
            idx.iter().copied().for_each(f);
        }
    }
}

/// A block's successors (at most two), without allocating.
struct Succs {
    to: [usize; 2],
    len: usize,
}

impl std::ops::Deref for Succs {
    type Target = [usize];
    fn deref(&self) -> &[usize] {
        &self.to[..self.len]
    }
}

fn successors(term: Option<Term>) -> Succs {
    match term {
        Some(Term::Br(t)) => Succs { to: [t, 0], len: 1 },
        Some(Term::CondBr(_, t, f)) => Succs { to: [t, f], len: 2 },
        _ => Succs { to: [0, 0], len: 0 },
    }
}

fn chars(s: &str) -> Vec<u64> {
    s.bytes().map(u64::from).collect()
}

/// LLVM's signed VBR operand: magnitude shifted left, sign in bit 0.
fn signed(v: i64) -> u64 {
    if v >= 0 {
        (v as u64) << 1
    } else {
        (v.unsigned_abs() << 1) | 1
    }
}

/// The bitstream: little-endian 32-bit words filled from bit 0.
#[derive(Default)]
struct Writer {
    words: Vec<u32>,
    cur: u64,
    bits: u32,
    /// Per open block: abbreviation width, index of its length word.
    stack: Vec<(u32, usize)>,
}

impl Writer {
    fn width(&self) -> u32 {
        self.stack.last().map_or(2, |b| b.0)
    }

    fn emit(&mut self, v: u64, width: u32) {
        debug_assert!(width == 64 || v >> width == 0);
        self.cur |= v << self.bits;
        self.bits += width;
        while self.bits >= 32 {
            self.words.push(self.cur as u32);
            self.cur >>= 32;
            self.bits -= 32;
        }
    }

    fn vbr(&mut self, mut v: u64, width: u32) {
        let hi = 1u64 << (width - 1);
        while v >= hi {
            self.emit(v & (hi - 1) | hi, width);
            v >>= width - 1;
        }
        self.emit(v, width);
    }

    fn align(&mut self) {
        if self.bits > 0 {
            self.words.push(self.cur as u32);
            self.cur = 0;
            self.bits = 0;
        }
    }

    fn bytes(&mut self, b: &[u8]) {
        for &x in b {
            self.emit(u64::from(x), 8);
        }
    }

    fn enter(&mut self, id: u64, width: u32) {
        self.emit(1, self.width()); // ENTER_SUBBLOCK
        self.vbr(id, 8);
        self.vbr(u64::from(width), 4);
        self.align();
        self.words.push(0);
        self.stack.push((width, self.words.len()));
    }

    fn exit(&mut self) {
        self.emit(0, self.width()); // END_BLOCK
        self.align();
        let (_, start) = self.stack.pop().expect("open block");
        self.words[start - 1] = (self.words.len() - start) as u32;
    }

    /// An unabbreviated record.
    fn record(&mut self, code: u64, ops: &[u64]) {
        self.emit(3, self.width());
        self.vbr(code, 6);
        self.vbr(ops.len() as u64, 6);
        for &o in ops {
            self.vbr(o, 6);
        }
    }

    fn finish(mut self) -> Vec<u8> {
        self.align();
        self.words.iter().flat_map(|w| w.to_le_bytes()).collect()
    }
}

#[cfg(test)]
#[path = "../../tests/unit/emit/bitcode.rs"]
mod tests;
