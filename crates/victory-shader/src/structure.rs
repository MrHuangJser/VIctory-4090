//! Control-flow structurisation (decision 0003): the program as one lane
//! runs it, without EXEC.
//!
//! Lane masks (EXEC, compare and carry results, the SGPRs they are saved
//! in) become per-lane booleans ([`Bools`]). A branch on a wave-wide test of
//! a mask (`s_cbranch_execz`, `vccz`, SCC of a mask operation) becomes a
//! branch on the lane's own bit: compiled code only skips work that lanes
//! outside the mask would not change, or tests a value that is the same in
//! every lane, so either way each lane can decide alone. A path-sensitive
//! pass then proves, for each vector instruction, that EXEC holds in every
//! lane that reaches it; what it cannot prove stays as the instruction's
//! guard, a per-lane `if` around it.
//!
//! The control-flow graph keeps its shape and must be reducible (DXIL's
//! only requirement). Helper lanes of a pixel shader count as live: on PC
//! their side effects are dropped too, and what they compute is only read
//! through derivatives.

use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};

use crate::ShaderError;
use crate::gfx10::{Fields, NULL, Operand};
use crate::ir::{EXEC, Exit, Inst, Program, Reg, VCC, Value};

/// A per-lane boolean: a node of [`Bools`]. Equal functions are equal nodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Bool(u32);

impl Bool {
    pub const FALSE: Bool = Bool(0);
    pub const TRUE: Bool = Bool(1);
}

/// What a variable of [`Bools`] stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Atom {
    /// The lane's bit of the compare or carry result in this VALU-written
    /// value, before EXEC masking.
    Lane(Value),
    /// An SCC value, the same in every lane.
    Uniform(Value),
    /// A lane mask joined at a block entry, by its low dword's phi.
    Phi(Value),
    /// `s_wqm` result: some lane of the quad is in the source mask.
    Quad(Value),
    /// A mask the pass cannot see into (loaded, built from scalars, an
    /// EXEC write it does not follow): the lane's bit of the register pair
    /// this value is a dword of.
    Opaque(Value),
    /// A constant mask other than all lanes or none.
    Constant(u64),
}

/// Compact bitset of [`Bools`] atom variable indices (inline up to 128 atoms,
/// heap-backed only for shaders with > 128 distinct lane-mask atoms).
#[derive(Debug, Clone, PartialEq, Eq)]
enum VarSet {
    Small([u64; 2]),
    Many(Box<[u64]>),
}

impl VarSet {
    const EMPTY: Self = Self::Small([0, 0]);

    #[inline]
    fn singleton(v: u32) -> Self {
        let word = (v / 64) as usize;
        let bit = 1u64 << (v % 64);
        if word < 2 {
            let mut w = [0u64; 2];
            w[word] = bit;
            Self::Small(w)
        } else {
            let mut w = vec![0u64; word + 1];
            w[word] = bit;
            Self::Many(w.into_boxed_slice())
        }
    }

    #[inline]
    fn words(&self) -> &[u64] {
        match self {
            Self::Small(w) => w,
            Self::Many(w) => w,
        }
    }

    #[inline]
    fn contains(&self, v: u32) -> bool {
        let word = (v / 64) as usize;
        let bit = 1u64 << (v % 64);
        self.words().get(word).is_some_and(|&w| w & bit != 0)
    }

    #[inline]
    fn is_subset_of(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Small(a), Self::Small(b)) => (a[0] & !b[0]) == 0 && (a[1] & !b[1]) == 0,
            _ => {
                let (a, b) = (self.words(), other.words());
                for (i, &wa) in a.iter().enumerate() {
                    let wb = b.get(i).copied().unwrap_or(0);
                    if (wa & !wb) != 0 {
                        return false;
                    }
                }
                true
            }
        }
    }

    #[inline]
    fn union(&self, other: &Self) -> Self {
        match (self, other) {
            (Self::Small(a), Self::Small(b)) => Self::Small([a[0] | b[0], a[1] | b[1]]),
            _ => {
                let (a, b) = (self.words(), other.words());
                let n = a.len().max(b.len());
                let mut out = vec![0u64; n];
                for (i, slot) in out.iter_mut().enumerate() {
                    let wa = a.get(i).copied().unwrap_or(0);
                    let wb = b.get(i).copied().unwrap_or(0);
                    *slot = wa | wb;
                }
                Self::Many(out.into_boxed_slice())
            }
        }
    }

    #[inline]
    fn with(&self, v: u32) -> Self {
        let word = (v / 64) as usize;
        let bit = 1u64 << (v % 64);
        match self {
            Self::Small(w) if word < 2 => {
                let mut out = *w;
                out[word] |= bit;
                Self::Small(out)
            }
            _ => {
                let src = self.words();
                let mut out = vec![0u64; src.len().max(word + 1)];
                out[..src.len()].copy_from_slice(src);
                out[word] |= bit;
                Self::Many(out.into_boxed_slice())
            }
        }
    }
}

/// Compact algebraic boolean circuit node stored alongside the canonical ROBDD
/// in [`Bools`]. Always acyclic (children have strictly smaller IDs) and only
/// attached to a [`Bool`] when its variable support is a subset of that
/// [`Bool`]'s ROBDD support (preserving exact SSA dominance).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoolExpr {
    Const(bool),
    Atom(Atom),
    Not(u32),
    And(u32, u32),
    Or(u32, u32),
    Xor(u32, u32),
    Ite(u32, u32, u32),
}

/// Reduced ordered binary decision diagrams over [`Atom`]s.
#[derive(Debug, Clone)]
pub struct Bools {
    /// (variable, low, high); nodes 0 and 1 are the constants.
    nodes: Vec<(u32, Bool, Bool)>,
    /// Exact variable support of each ROBDD node (parallel to `nodes`).
    bdd_vars: Vec<VarSet>,
    /// Best known compact algebraic [`BoolExpr`] ID for each ROBDD node (parallel
    /// to `nodes`), guaranteed semantically equal to the node and with
    /// `expr_vars[id] ⊆ bdd_vars[node]`.
    best_expr: Vec<Option<u32>>,
    /// Compact boolean expression arena (`0 = Const(false)`, `1 = Const(true)`).
    expr_nodes: Vec<BoolExpr>,
    /// Exact variable support of each expression node (parallel to `expr_nodes`).
    expr_vars: Vec<VarSet>,
    /// Approximate gate count of each expression node (capped to avoid overflow).
    expr_cost: Vec<u32>,
    /// Atom variable index -> expression ID in `expr_nodes`.
    atom_expr: Vec<u32>,
    unique: Map<(u32, Bool, Bool), Bool>,
    memo: Map<(Bool, Bool, Bool), Bool>,
    atoms: Vec<Atom>,
    /// Reverse-postorder index of the block that defines each atom.
    born: Vec<usize>,
    ids: Map<Atom, u32>,
    overflow: bool,
}

/// The tables below have small integer keys; SipHash dominated run time.
type Map<K, V> = HashMap<K, V, BuildHasherDefault<Fx>>;

/// FxHash's multiply-rotate step.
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

const TERMINAL: u32 = u32::MAX;
const MAX_NODES: usize = 1 << 21;
/// Case splits [`Bools::meet`] makes before it gives up.
const MAX_MEET: usize = 1 << 16;
/// Conditions [`Meets`] keeps; past that, they are searched anew.
const MAX_MEETS: usize = 1 << 18;

/// What [`Bools::meet`] found out about one [`Bools`], for its later calls:
/// the conditions no lane satisfies, and the case splits it took to find
/// that out of each.
#[derive(Debug, Default)]
pub struct Meets {
    none: Map<Box<[u32]>, usize>,
}

impl Bools {
    fn new() -> Self {
        Bools {
            nodes: vec![
                (TERMINAL, Bool::FALSE, Bool::FALSE),
                (TERMINAL, Bool::TRUE, Bool::TRUE),
            ],
            bdd_vars: vec![VarSet::EMPTY, VarSet::EMPTY],
            best_expr: vec![Some(0), Some(1)],
            expr_nodes: vec![BoolExpr::Const(false), BoolExpr::Const(true)],
            expr_vars: vec![VarSet::EMPTY, VarSet::EMPTY],
            expr_cost: vec![0, 0],
            atom_expr: Vec::new(),
            unique: Map::default(),
            memo: Map::default(),
            atoms: Vec::new(),
            born: Vec::new(),
            ids: Map::default(),
            overflow: false,
        }
    }

    /// Best compact algebraic expression ID for `b`, if one is known.
    pub fn best_expr(&self, b: Bool) -> Option<u32> {
        self.best_expr[b.0 as usize]
    }

    /// Expression node for an ID returned by [`Self::best_expr`].
    pub fn expr(&self, id: u32) -> BoolExpr {
        self.expr_nodes[id as usize]
    }

    /// Counts distinct non-terminal ROBDD nodes reachable from `b`, stopping
    /// once `limit` is reached.
    pub fn bdd_size_bounded(&self, b: Bool, limit: usize) -> usize {
        if b == Bool::FALSE || b == Bool::TRUE {
            return 0;
        }
        let mut seen: Map<Bool, ()> = Map::default();
        let mut stack = vec![b];
        while let Some(cur) = stack.pop() {
            let (v, lo, hi) = self.nodes[cur.0 as usize];
            if v == TERMINAL || seen.insert(cur, ()).is_some() {
                continue;
            }
            if seen.len() >= limit {
                return limit;
            }
            stack.push(lo);
            stack.push(hi);
        }
        seen.len()
    }

    /// Counts distinct gate nodes (excluding `Const`/`Atom`) reachable from
    /// expression `id`, stopping once `limit` is reached.
    fn expr_size_bounded(&self, id: u32, limit: usize) -> usize {
        let mut seen: Map<u32, ()> = Map::default();
        let mut gates = 0usize;
        let mut stack = vec![id];
        while let Some(cur) = stack.pop() {
            if seen.insert(cur, ()).is_some() {
                continue;
            }
            match self.expr_nodes[cur as usize] {
                BoolExpr::Const(_) | BoolExpr::Atom(_) => {}
                BoolExpr::Not(a) => {
                    gates += 1;
                    if gates >= limit {
                        return limit;
                    }
                    stack.push(a);
                }
                BoolExpr::And(a, b) | BoolExpr::Or(a, b) | BoolExpr::Xor(a, b) => {
                    gates += 1;
                    if gates >= limit {
                        return limit;
                    }
                    stack.push(a);
                    stack.push(b);
                }
                BoolExpr::Ite(c, t, f) => {
                    gates += 1;
                    if gates >= limit {
                        return limit;
                    }
                    stack.push(c);
                    stack.push(t);
                    stack.push(f);
                }
            }
        }
        gates
    }

    fn min_lowering_cost(&self, b: Bool, limit: usize) -> usize {
        let bdd = self.bdd_size_bounded(b, limit);
        if bdd <= 2 {
            return bdd;
        }
        match self.best_expr[b.0 as usize] {
            Some(eid) => bdd.min(self.expr_size_bounded(eid, bdd)),
            None => bdd,
        }
    }

    fn push_expr(&mut self, node: BoolExpr, vars: VarSet, cost: u32) -> u32 {
        let id = self.expr_nodes.len() as u32;
        self.expr_nodes.push(node);
        self.expr_vars.push(vars);
        self.expr_cost.push(cost);
        id
    }

    fn record_expr(&mut self, res: Bool, node: BoolExpr, vars: VarSet, cost: u32) {
        if res == Bool::FALSE || res == Bool::TRUE {
            return;
        }
        if !vars.is_subset_of(&self.bdd_vars[res.0 as usize]) {
            return;
        }
        if let Some(old) = self.best_expr[res.0 as usize]
            && cost >= self.expr_cost[old as usize]
        {
            return;
        }
        if self.expr_nodes.len() >= MAX_NODES {
            return;
        }
        let id = self.push_expr(node, vars, cost);
        self.best_expr[res.0 as usize] = Some(id);
    }

    fn attach_existing_expr(&mut self, res: Bool, eid: u32) {
        if res == Bool::FALSE || res == Bool::TRUE {
            return;
        }
        if !self.expr_vars[eid as usize].is_subset_of(&self.bdd_vars[res.0 as usize]) {
            return;
        }
        if let Some(old) = self.best_expr[res.0 as usize] {
            let new_sz = self.expr_size_bounded(eid, 64);
            let old_sz = self.expr_size_bounded(old, 64);
            if new_sz >= old_sz {
                return;
            }
        }
        self.best_expr[res.0 as usize] = Some(eid);
    }

    /// The atom tested at the top of `b` and the results when it is false
    /// and true; `None` for the constants.
    pub fn node(&self, b: Bool) -> Option<(Atom, Bool, Bool)> {
        let (v, lo, hi) = self.nodes[b.0 as usize];
        (v != TERMINAL).then(|| (self.atoms[v as usize], lo, hi))
    }

    /// The atoms `b` depends on, in variable order.
    pub fn support(&self, b: Bool) -> Vec<Atom> {
        let mut vars = self.vars(b);
        vars.sort_unstable();
        vars.into_iter().map(|v| self.atoms[v as usize]).collect()
    }

    fn vars(&self, b: Bool) -> Vec<u32> {
        let (mut seen, mut vars, mut stack) = (Vec::new(), Vec::new(), vec![b]);
        while let Some(b) = stack.pop() {
            let (v, lo, hi) = self.nodes[b.0 as usize];
            if v == TERMINAL || seen.contains(&b) {
                continue;
            }
            seen.push(b);
            if !vars.contains(&v) {
                vars.push(v);
            }
            stack.extend([lo, hi]);
        }
        vars
    }

    fn atom(&mut self, atom: Atom, born: usize) -> Bool {
        let v = *self.ids.entry(atom).or_insert_with(|| {
            let vid = self.atoms.len() as u32;
            self.atoms.push(atom);
            self.born.push(born);
            let eid = self.expr_nodes.len() as u32;
            self.expr_nodes.push(BoolExpr::Atom(atom));
            self.expr_vars.push(VarSet::singleton(vid));
            self.expr_cost.push(0);
            self.atom_expr.push(eid);
            vid
        });
        let b = self.mk(v, Bool::FALSE, Bool::TRUE);
        if b != Bool::FALSE && b != Bool::TRUE {
            self.best_expr[b.0 as usize] = Some(self.atom_expr[v as usize]);
        }
        b
    }

    fn mk(&mut self, v: u32, lo: Bool, hi: Bool) -> Bool {
        if lo == hi {
            return lo;
        }
        if let Some(&b) = self.unique.get(&(v, lo, hi)) {
            return b;
        }
        if self.nodes.len() >= MAX_NODES {
            // The caller fails once it sees `overflow`.
            self.overflow = true;
            return Bool::FALSE;
        }
        let vars = self.bdd_vars[lo.0 as usize]
            .union(&self.bdd_vars[hi.0 as usize])
            .with(v);
        let b = Bool(self.nodes.len() as u32);
        self.nodes.push((v, lo, hi));
        self.bdd_vars.push(vars);
        self.best_expr.push(None);
        self.unique.insert((v, lo, hi), b);
        b
    }

    /// Cofactors of `b` for `v`, which is `b`'s top variable or above it.
    fn split(&self, b: Bool, v: u32) -> (Bool, Bool) {
        match self.nodes[b.0 as usize] {
            (bv, lo, hi) if bv == v => (lo, hi),
            _ => (b, b),
        }
    }

    fn known_ite(&self, f: Bool, g: Bool, h: Bool) -> Option<Bool> {
        if f == Bool::TRUE || g == h {
            return Some(g);
        }
        if f == Bool::FALSE {
            return Some(h);
        }
        if (g, h) == (Bool::TRUE, Bool::FALSE) {
            return Some(f);
        }
        self.memo.get(&(f, g, h)).copied()
    }

    /// Evaluates an if-then-else without making native recursion proportional
    /// to the ordered decision diagram's depth. Adapted from ghptc's
    /// trustno1-coder/VIctory-NVIDIA#1103, commit 1a35cb3.
    fn ite_bdd(&mut self, mut f: Bool, mut g: Bool, mut h: Bool) -> Bool {
        struct Branch {
            key: (Bool, Bool, Bool),
            variable: u32,
            high: (Bool, Bool, Bool),
            low_result: Option<Bool>,
        }

        let mut pending: Vec<Branch> = Vec::new();
        'descend: loop {
            let Some(mut result) = self.known_ite(f, g, h) else {
                let top = |b: Bool| self.nodes[b.0 as usize].0;
                let variable = top(f).min(top(g)).min(top(h));
                let (f0, f1) = self.split(f, variable);
                let (g0, g1) = self.split(g, variable);
                let (h0, h1) = self.split(h, variable);
                pending.push(Branch {
                    key: (f, g, h),
                    variable,
                    high: (f1, g1, h1),
                    low_result: None,
                });
                (f, g, h) = (f0, g0, h0);
                continue;
            };
            while let Some(branch) = pending.last_mut() {
                if let Some(low) = branch.low_result {
                    result = self.mk(branch.variable, low, result);
                    self.memo.insert(branch.key, result);
                    pending.pop();
                } else {
                    branch.low_result = Some(result);
                    (f, g, h) = branch.high;
                    continue 'descend;
                }
            }
            return result;
        }
    }

    fn ite(&mut self, f: Bool, g: Bool, h: Bool) -> Bool {
        let res = self.ite_bdd(f, g, h);
        if res != Bool::FALSE
            && res != Bool::TRUE
            && res != f
            && res != g
            && res != h
            && let (Some(ef), Some(eg), Some(eh)) = (
                self.best_expr[f.0 as usize],
                self.best_expr[g.0 as usize],
                self.best_expr[h.0 as usize],
            )
        {
            let vars = self.expr_vars[ef as usize]
                .union(&self.expr_vars[eg as usize])
                .union(&self.expr_vars[eh as usize]);
            let cost = self.expr_cost[ef as usize]
                .saturating_add(self.expr_cost[eg as usize])
                .saturating_add(self.expr_cost[eh as usize])
                .saturating_add(1)
                .min(1_000_000);
            self.record_expr(res, BoolExpr::Ite(ef, eg, eh), vars, cost);
        }
        res
    }

    fn and(&mut self, a: Bool, b: Bool) -> Bool {
        let res = self.ite_bdd(a, b, Bool::FALSE);
        if res != Bool::FALSE
            && res != Bool::TRUE
            && res != a
            && res != b
            && let (Some(ea), Some(eb)) = (self.best_expr[a.0 as usize], self.best_expr[b.0 as usize])
        {
            let vars = self.expr_vars[ea as usize].union(&self.expr_vars[eb as usize]);
            let cost = self.expr_cost[ea as usize]
                .saturating_add(self.expr_cost[eb as usize])
                .saturating_add(1)
                .min(1_000_000);
            self.record_expr(res, BoolExpr::And(ea, eb), vars, cost);
        }
        res
    }

    fn or(&mut self, a: Bool, b: Bool) -> Bool {
        let res = self.ite_bdd(a, Bool::TRUE, b);
        if res != Bool::FALSE
            && res != Bool::TRUE
            && res != a
            && res != b
            && let (Some(ea), Some(eb)) = (self.best_expr[a.0 as usize], self.best_expr[b.0 as usize])
        {
            let vars = self.expr_vars[ea as usize].union(&self.expr_vars[eb as usize]);
            let cost = self.expr_cost[ea as usize]
                .saturating_add(self.expr_cost[eb as usize])
                .saturating_add(1)
                .min(1_000_000);
            self.record_expr(res, BoolExpr::Or(ea, eb), vars, cost);
        }
        res
    }

    fn not(&mut self, a: Bool) -> Bool {
        let res = self.ite_bdd(a, Bool::FALSE, Bool::TRUE);
        if res != Bool::FALSE
            && res != Bool::TRUE
            && let Some(ea) = self.best_expr[a.0 as usize]
        {
            if let BoolExpr::Not(inner) = self.expr_nodes[ea as usize] {
                self.attach_existing_expr(res, inner);
            } else {
                let vars = self.expr_vars[ea as usize].clone();
                let cost = self.expr_cost[ea as usize].saturating_add(1).min(1_000_000);
                self.record_expr(res, BoolExpr::Not(ea), vars, cost);
            }
        }
        res
    }

    fn xor(&mut self, a: Bool, b: Bool) -> Bool {
        let nb = self.ite_bdd(b, Bool::FALSE, Bool::TRUE);
        let res = self.ite_bdd(a, nb, b);
        if res != Bool::FALSE
            && res != Bool::TRUE
            && res != a
            && res != b
            && let (Some(ea), Some(eb)) = (self.best_expr[a.0 as usize], self.best_expr[b.0 as usize])
        {
            let vars = self.expr_vars[ea as usize].union(&self.expr_vars[eb as usize]);
            let cost = self.expr_cost[ea as usize]
                .saturating_add(self.expr_cost[eb as usize])
                .saturating_add(1)
                .min(1_000_000);
            self.record_expr(res, BoolExpr::Xor(ea, eb), vars, cost);
        }
        res
    }

    /// Whether some lane can satisfy every `(b, holds)` of `all` at once:
    /// `b` where `holds`, its negation where not. Yes when the search grows
    /// too large to finish.
    pub fn meet(&self, all: &[(Bool, bool)]) -> bool {
        self.meet_seen(all, &mut Meets::default())
    }

    /// [`Self::meet`], which looks up in `seen` what earlier calls on these
    /// `Bools` found out and adds what it finds. The answer is the one
    /// `meet` gives.
    pub fn meet_seen(&self, all: &[(Bool, bool)], seen: &mut Meets) -> bool {
        self.meet_within(all, MAX_MEET, seen)
    }

    /// Exact O(|BDD|) ROBDD satisfiability check: returns `true` iff
    /// `(root == want)` is satisfiable when every `(atom, val)` in `fixed` is
    /// held to `val`.
    ///
    /// Unlike [`Self::meet_seen`] (which emulates an un-memoized tree search
    /// and can exhaust `MAX_MEET` on deep BDDs with many upstream diamonds),
    /// memoizing per BDD node visits each node at most once.
    pub fn sat_under_atoms(
        &self,
        root: Bool,
        want: bool,
        fixed: &HashMap<Atom, bool>,
    ) -> bool {
        if root == Bool::FALSE {
            return !want;
        }
        if root == Bool::TRUE {
            return want;
        }
        let mut fixed_vars: Map<u32, bool> = Map::default();
        let mut max_v = 0u32;
        for (&atom, &val) in fixed {
            if let Some(&v) = self.ids.get(&atom) {
                fixed_vars.insert(v, val);
                max_v = max_v.max(v);
            }
        }
        if fixed_vars.is_empty() {
            // Canonical ROBDD: every non-terminal node is both satisfiable and falsifiable.
            return true;
        }
        fn go(
            bools: &Bools,
            b: Bool,
            want: bool,
            fixed_vars: &Map<u32, bool>,
            max_v: u32,
            memo: &mut Map<Bool, bool>,
        ) -> bool {
            if b == Bool::FALSE {
                return !want;
            }
            if b == Bool::TRUE {
                return want;
            }
            let (v, lo, hi) = bools.nodes[b.0 as usize];
            if v > max_v {
                // No remaining fixed variable appears below `b`; non-terminal ROBDD
                // nodes reach both `FALSE` and `TRUE`.
                return true;
            }
            if let Some(&r) = memo.get(&b) {
                return r;
            }
            let r = if let Some(&val) = fixed_vars.get(&v) {
                go(bools, if val { hi } else { lo }, want, fixed_vars, max_v, memo)
            } else {
                go(bools, lo, want, fixed_vars, max_v, memo)
                    || go(bools, hi, want, fixed_vars, max_v, memo)
            };
            memo.insert(b, r);
            r
        }
        let mut memo = Map::default();
        go(self, root, want, &fixed_vars, max_v, &mut memo)
    }

    /// Exact O(|BDD|) ROBDD check: returns `true` iff every lane satisfying `b`
    /// must also have `atom == expected` (vacuously `true` when `b == Bool::FALSE`).
    pub fn implies_atom(&self, b: Bool, atom: Atom, expected: bool) -> bool {
        if b == Bool::FALSE {
            return true;
        }
        if b == Bool::TRUE {
            return false;
        }
        let Some(&target_v) = self.ids.get(&atom) else {
            return false;
        };
        fn sat_forbidden(
            bools: &Bools,
            b: Bool,
            target_v: u32,
            forbid_val: bool,
            memo: &mut Map<Bool, bool>,
        ) -> bool {
            if b == Bool::FALSE {
                return false;
            }
            if b == Bool::TRUE {
                return true;
            }
            let (v, lo, hi) = bools.nodes[b.0 as usize];
            if v > target_v {
                return true;
            }
            if v == target_v {
                return (if forbid_val { hi } else { lo }) != Bool::FALSE;
            }
            if let Some(&r) = memo.get(&b) {
                return r;
            }
            let r = sat_forbidden(bools, lo, target_v, forbid_val, memo)
                || sat_forbidden(bools, hi, target_v, forbid_val, memo);
            memo.insert(b, r);
            r
        }
        let mut memo = Map::default();
        !sat_forbidden(self, b, target_v, !expected, &mut memo)
    }

    /// [`Self::meet_seen`] with `budget` case splits.
    fn meet_within(&self, all: &[(Bool, bool)], mut budget: usize, seen: &mut Meets) -> bool {
        let mut work = all
            .iter()
            .map(|&(b, holds)| b.0 << 1 | u32::from(holds))
            .collect();
        self.meet_in(0, &mut work, &mut budget, seen)
    }

    /// The search of [`Self::meet`] for the conditions `work[at..]` (a node
    /// doubled, plus one where it must hold), which it takes off `work`.
    ///
    /// The search is a case split on the top variable, and the cofactors of
    /// a few large functions come down to the same conditions over and over
    /// (a block's reach under a mask and under its negation share most of
    /// their nodes), so splitting each anew is exponential where the
    /// distinct conditions are few. `seen` keeps the conditions that no lane
    /// satisfies with the case splits it took to find that out: meeting
    /// them again takes those splits off the budget at once. A search
    /// therefore gives up exactly where one that split everything anew
    /// would (nothing below such conditions ends it early, so it either
    /// makes all those splits or runs out among them), and gives the same
    /// answer.
    fn meet_in(
        &self,
        at: usize,
        work: &mut Vec<u32>,
        budget: &mut usize,
        seen: &mut Meets,
    ) -> bool {
        // Constants either fail or say nothing.
        let mut kept = at;
        for i in at..work.len() {
            let (b, holds) = (work[i] >> 1, work[i] & 1 != 0);
            if b > Bool::TRUE.0 {
                work[kept] = work[i];
                kept += 1;
            } else if (b == Bool::TRUE.0) != holds {
                work.truncate(at);
                return false;
            }
        }
        work.truncate(kept);
        if kept == at || *budget == 0 {
            work.truncate(at);
            return true;
        }
        // As a set: neither order nor repeats change the search.
        work[at..].sort_unstable();
        let mut end = at + 1;
        for i in at + 1..kept {
            if work[i] != work[end - 1] {
                work[end] = work[i];
                end += 1;
            }
        }
        work.truncate(end);
        if let Some(&splits) = seen.none.get(&work[at..]) {
            let within = splits <= *budget;
            *budget = budget.saturating_sub(splits);
            work.truncate(at);
            return !within;
        }
        let before = *budget;
        *budget -= 1;
        let top = |code: u32| self.nodes[(code >> 1) as usize].0;
        let v = work[at..].iter().map(|&c| top(c)).min().expect("not empty");
        let mut found = false;
        for value in [false, true] {
            for i in at..end {
                let (lo, hi) = self.split(Bool(work[i] >> 1), v);
                work.push((if value { hi } else { lo }).0 << 1 | work[i] & 1);
            }
            if self.meet_in(end, work, budget, seen) {
                found = true;
                break;
            }
        }
        if !found && seen.none.len() < MAX_MEETS {
            seen.none.insert(work[at..end].into(), before - *budget);
        }
        work.truncate(at);
        found
    }

    fn implies(&mut self, a: Bool, b: Bool) -> bool {
        let nb = self.ite_bdd(b, Bool::FALSE, Bool::TRUE);
        self.ite_bdd(a, nb, Bool::FALSE) == Bool::FALSE
    }

    /// `b` with every atom born at reverse-postorder index `from` or later
    /// existentially quantified: what still holds once those are redefined.
    fn forget(&mut self, b: Bool, from: usize, memo: &mut Map<Bool, Bool>) -> Bool {
        let (v, lo, hi) = self.nodes[b.0 as usize];
        if v == TERMINAL {
            return b;
        }
        if let Some(&r) = memo.get(&b) {
            return r;
        }
        let lo = self.forget(lo, from, memo);
        let hi = self.forget(hi, from, memo);
        let r = if self.born[v as usize] >= from {
            self.ite_bdd(lo, Bool::TRUE, hi)
        } else {
            self.mk(v, lo, hi)
        };
        memo.insert(b, r);
        r
    }

    fn restrict(&mut self, b: Bool, v: u32, value: bool, memo: &mut Map<Bool, Bool>) -> Bool {
        let (bv, lo, hi) = self.nodes[b.0 as usize];
        if bv == TERMINAL || bv > v {
            return b;
        }
        if bv == v {
            return if value { hi } else { lo };
        }
        if let Some(&r) = memo.get(&b) {
            return r;
        }
        let l = self.restrict(lo, v, value, memo);
        let h = self.restrict(hi, v, value, memo);
        let r = self.mk(bv, l, h);
        memo.insert(b, r);
        r
    }

    /// Substitutes `atom_v = value` throughout expression DAG `eid`, folding
    /// constants so restricted expressions stay strictly smaller. Returns `None`
    /// if the node budget is exhausted.
    fn restrict_expr(
        &mut self,
        eid: u32,
        v: u32,
        target: Atom,
        value: bool,
        memo: &mut Map<u32, u32>,
        budget: &mut usize,
    ) -> Option<u32> {
        if !self.expr_vars[eid as usize].contains(v) {
            return Some(eid);
        }
        if let Some(&r) = memo.get(&eid) {
            return Some(r);
        }
        if *budget == 0 || self.expr_nodes.len() >= MAX_NODES {
            return None;
        }
        *budget -= 1;
        let out = match self.expr_nodes[eid as usize] {
            BoolExpr::Const(_) => eid,
            BoolExpr::Atom(a) => {
                if a == target {
                    u32::from(value)
                } else {
                    eid
                }
            }
            BoolExpr::Not(a) => {
                let na = self.restrict_expr(a, v, target, value, memo, budget)?;
                match na {
                    0 => 1,
                    1 => 0,
                    _ => {
                        if let BoolExpr::Not(inner) = self.expr_nodes[na as usize] {
                            inner
                        } else {
                            let vars = self.expr_vars[na as usize].clone();
                            let cost = self.expr_cost[na as usize].saturating_add(1).min(1_000_000);
                            self.push_expr(BoolExpr::Not(na), vars, cost)
                        }
                    }
                }
            }
            BoolExpr::And(a, b) => {
                let na = self.restrict_expr(a, v, target, value, memo, budget)?;
                let nb = self.restrict_expr(b, v, target, value, memo, budget)?;
                if na == 0 || nb == 0 {
                    0
                } else if na == 1 {
                    nb
                } else if nb == 1 || na == nb {
                    na
                } else {
                    let vars = self.expr_vars[na as usize].union(&self.expr_vars[nb as usize]);
                    let cost = self.expr_cost[na as usize]
                        .saturating_add(self.expr_cost[nb as usize])
                        .saturating_add(1)
                        .min(1_000_000);
                    self.push_expr(BoolExpr::And(na, nb), vars, cost)
                }
            }
            BoolExpr::Or(a, b) => {
                let na = self.restrict_expr(a, v, target, value, memo, budget)?;
                let nb = self.restrict_expr(b, v, target, value, memo, budget)?;
                if na == 1 || nb == 1 {
                    1
                } else if na == 0 {
                    nb
                } else if nb == 0 || na == nb {
                    na
                } else {
                    let vars = self.expr_vars[na as usize].union(&self.expr_vars[nb as usize]);
                    let cost = self.expr_cost[na as usize]
                        .saturating_add(self.expr_cost[nb as usize])
                        .saturating_add(1)
                        .min(1_000_000);
                    self.push_expr(BoolExpr::Or(na, nb), vars, cost)
                }
            }
            BoolExpr::Xor(a, b) => {
                let na = self.restrict_expr(a, v, target, value, memo, budget)?;
                let nb = self.restrict_expr(b, v, target, value, memo, budget)?;
                if na == nb {
                    0
                } else if na == 0 {
                    nb
                } else if nb == 0 {
                    na
                } else if na == 1 {
                    let vars = self.expr_vars[nb as usize].clone();
                    let cost = self.expr_cost[nb as usize].saturating_add(1).min(1_000_000);
                    self.push_expr(BoolExpr::Not(nb), vars, cost)
                } else if nb == 1 {
                    let vars = self.expr_vars[na as usize].clone();
                    let cost = self.expr_cost[na as usize].saturating_add(1).min(1_000_000);
                    self.push_expr(BoolExpr::Not(na), vars, cost)
                } else {
                    let vars = self.expr_vars[na as usize].union(&self.expr_vars[nb as usize]);
                    let cost = self.expr_cost[na as usize]
                        .saturating_add(self.expr_cost[nb as usize])
                        .saturating_add(1)
                        .min(1_000_000);
                    self.push_expr(BoolExpr::Xor(na, nb), vars, cost)
                }
            }
            BoolExpr::Ite(c, t, f) => {
                let nc = self.restrict_expr(c, v, target, value, memo, budget)?;
                let nt = self.restrict_expr(t, v, target, value, memo, budget)?;
                let nf = self.restrict_expr(f, v, target, value, memo, budget)?;
                if nc == 1 || nt == nf {
                    nt
                } else if nc == 0 {
                    nf
                } else {
                    let vars = self.expr_vars[nc as usize]
                        .union(&self.expr_vars[nt as usize])
                        .union(&self.expr_vars[nf as usize]);
                    let cost = self.expr_cost[nc as usize]
                        .saturating_add(self.expr_cost[nt as usize])
                        .saturating_add(self.expr_cost[nf as usize])
                        .saturating_add(1)
                        .min(1_000_000);
                    self.push_expr(BoolExpr::Ite(nc, nt, nf), vars, cost)
                }
            }
        };
        memo.insert(eid, out);
        Some(out)
    }

    /// Exact Coudert-Madre BDD `restrict` (`f` simplified modulo care set `c`):
    /// returns `r` such that `(r & c) == (f & c)` and `support(r) ⊆ support(f)`.
    fn simplify_care(
        &mut self,
        f: Bool,
        c: Bool,
        memo: &mut Map<(Bool, Bool), Bool>,
        budget: &mut usize,
    ) -> Bool {
        if f == Bool::FALSE || f == Bool::TRUE || c == Bool::TRUE || c == Bool::FALSE || self.overflow {
            return f;
        }
        if f == c {
            return Bool::TRUE;
        }
        if let Some(&r) = memo.get(&(f, c)) {
            return r;
        }
        if *budget == 0 {
            return f;
        }
        *budget -= 1;
        let (fv, f0, f1) = self.nodes[f.0 as usize];
        let (cv, c0, c1) = self.nodes[c.0 as usize];
        let r = if cv < fv {
            let c_any = self.ite_bdd(c0, Bool::TRUE, c1);
            if self.overflow {
                return f;
            }
            self.simplify_care(f, c_any, memo, budget)
        } else {
            let (nc0, nc1) = if cv == fv { (c0, c1) } else { (c, c) };
            if nc0 == Bool::FALSE {
                self.simplify_care(f1, nc1, memo, budget)
            } else if nc1 == Bool::FALSE {
                self.simplify_care(f0, nc0, memo, budget)
            } else {
                let lo = self.simplify_care(f0, nc0, memo, budget);
                let hi = self.simplify_care(f1, nc1, memo, budget);
                self.mk(fv, lo, hi)
            }
        };
        memo.insert((f, c), r);
        r
    }

    /// `b` with each atom that `known` decides replaced by its value, plus
    /// Coudert-Madre care-set minimization whenever it strictly reduces the
    /// lowering gate count while preserving `support(result) ⊆ support(b)`.
    fn given(&mut self, mut b: Bool, known: Bool) -> Bool {
        for v in self.vars(b) {
            let x = self.mk(v, Bool::FALSE, Bool::TRUE);
            let nx = self.ite_bdd(x, Bool::FALSE, Bool::TRUE);
            let forced = if self.implies(known, x) {
                Some(true)
            } else if self.implies(known, nx) {
                Some(false)
            } else {
                None
            };
            if let Some(val) = forced {
                let prev_expr = self.best_expr[b.0 as usize];
                let next = self.restrict(b, v, val, &mut Map::default());
                if let Some(eid) = prev_expr {
                    let target = self.atoms[v as usize];
                    let mut budget = 1024usize;
                    if let Some(re) = self.restrict_expr(eid, v, target, val, &mut Map::default(), &mut budget) {
                        self.attach_existing_expr(next, re);
                    }
                }
                b = next;
            }
        }
        if b != Bool::FALSE
            && b != Bool::TRUE
            && known != Bool::FALSE
            && known != Bool::TRUE
            && !self.overflow
        {
            let cur_cost = self.min_lowering_cost(b, 512);
            if cur_cost >= 2 {
                let mut budget = 4096usize;
                let cand = self.simplify_care(b, known, &mut Map::default(), &mut budget);
                if !self.overflow && cand != b && self.min_lowering_cost(cand, cur_cost) < cur_cost {
                    b = cand;
                }
            }
        }
        b
    }
}

/// How a lane leaves a block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaneExit {
    Jump(usize),
    /// To `taken` in lanes where `when` holds. A condition over
    /// [`Atom::Uniform`]s only is a uniform branch.
    Branch {
        when: Bool,
        taken: usize,
        not_taken: usize,
    },
    End,
    Indirect,
}

/// A [`Program`] as one lane runs it: same blocks, per-lane branches.
#[derive(Debug, Clone)]
pub struct Structured {
    pub bools: Bools,
    /// Per block.
    pub exits: Vec<LaneExit>,
    /// Per block and instruction: the condition, beyond reaching it, under
    /// which a lane runs a vector instruction; `None` when reaching it is
    /// enough (lanes outside EXEC then never get there, so a VGPR write
    /// needs no old value). Always `None` for scalar instructions.
    pub guards: Vec<Vec<Option<Bool>>>,
    /// Per block: what holds in every lane that enters it (over forward
    /// edges; a loop header forgets what its loop redefines).
    pub reach: Vec<Bool>,
    /// The lane's bit of each lane-mask value, by its low dword's value.
    pub masks: HashMap<Value, Bool>,
    /// Exact Wave64 pairs for checking masks at their uses.
    paired_masks: Map<Key, Bool>,
    /// Wave64 masks: low dword's value by the high dword's.
    pub highs: HashMap<Value, Value>,
    /// Masks (low dwords) set only in lanes whose EXEC bit is set where
    /// they are written: every such lane reaches the writing block, so a
    /// ballot there gives the mask as data. No split low dword, as in
    /// `masks`.
    pub active: HashSet<Value>,
    /// Incoming lane boolean per predecessor edge (in block predecessor order)
    /// for each [`Atom::Phi`] id.
    pub phi_masks: HashMap<Value, Vec<Bool>>,
    /// Blocks whose closing branch the whole wave takes together ([`structure_wide`]): its
    /// `when` is still the lane's own bit; the wave goes by all of them.
    pub wide: HashSet<usize>,
    /// Those of [`Self::wide`] that each host wave decides for itself, from its own lanes
    /// ([`structure_wide_host`]): the branches that close or leave a loop. Two host waves of
    /// one console wave may then go different ways, so their blocks are not ones every lane
    /// of the console wave runs.
    pub host_wide: HashSet<usize>,
    /// Per block closed by a branch on a lane mask: whether the console takes it when some
    /// lane's `when` holds (`true`) or when every lane's does (`false`).
    pub wave_any: Vec<Option<bool>>,
    /// SCC values a mask operation sets when some lane's bit of its result is set, with that
    /// lane bit: as data such an SCC is "some lane of the wave has it".
    pub scc_some: HashMap<Value, Bool>,
}

impl Structured {
    pub(crate) fn mask_bits(&self, low: Value, high: Option<Value>) -> Option<Bool> {
        match high {
            Some(high) => self.paired_masks.get(&(low, high)),
            None => self.masks.get(&low),
        }
        .copied()
    }
}

/// Builds the per-lane form of `program`.
pub fn structure(program: &Program) -> Result<Structured, ShaderError> {
    structure_wide(program, &HashSet::new())
}

/// [`structure`], with the branches that close the blocks of `wide` kept as the console has
/// them: one decision for the whole wave (`s_cbranch_execz` and `vccz`: taken when no lane's
/// bit is set; `execnz` and `vccnz`: when some lane's is; SCC of a mask operation likewise,
/// [`Structured::wave_any`]), which every lane follows. A lane
/// then learns nothing about its own bit from the way it went, so past such a branch EXEC
/// stays a guard on every vector instruction, as it is on the console. For a console wave
/// run as two host waves, which exchange that decision and can then meet (a group barrier)
/// inside the branch.
pub fn structure_wide(program: &Program, wide: &HashSet<usize>) -> Result<Structured, ShaderError> {
    structure_wide_host(program, wide, &HashSet::new())
}

/// [`structure_wide`], with the branches of `host` taken together too, but by each host wave
/// on its own ([`Structured::host_wide`]). For the branches that close or leave a loop a lane
/// would otherwise leave when its own bit says so: a host whose lanes do not come together
/// again behind such a loop (NVIDIA: lanes that left early run on in a wave of their own)
/// would give the cross-lane code behind it a part of the wave.
pub fn structure_wide_host(
    program: &Program,
    wide: &HashSet<usize>,
    host: &HashSet<usize>,
) -> Result<Structured, ShaderError> {
    let mut l = Lanes::new(program)?;
    l.wide = wide.union(host).copied().collect();
    l.host = host.difference(wide).copied().collect();
    loop {
        let execs = l.masks_in_order();
        let cond = l.paths()?;
        let (wrong, new_derived) = l.check_joins(&cond);
        if l.b.overflow {
            return Err(TOO_LARGE);
        }
        if wrong.is_empty() && new_derived.is_empty() {
            return l.finish(&execs, &cond);
        }
        l.unresolved.extend(wrong);
        l.derived_phis.extend(new_derived);
        l.reset();
    }
}

/// A lane mask by the values of its low and high dword (both the low one in
/// wave32).
type Key = (Value, Value);

struct Lanes<'a> {
    p: &'a Program,
    order: Vec<usize>,
    /// Reverse-postorder index per block.
    index: Vec<usize>,
    /// Per block, in predecessor order: (block, over its taken edge).
    incoming: Vec<Vec<(usize, bool)>>,
    /// Block and instruction index writing each value.
    defs: Map<Value, (usize, usize)>,
    /// Block and index of each phi value.
    phis: Map<Value, (usize, usize)>,
    /// Mask joins found wrong when resolved to a constant: atoms instead.
    unresolved: HashSet<Value>,
    /// Phi ids whose joins depend on EXEC or VALU results (including along
    /// back edges), carried across resets so their joins stay in `masks`.
    derived_phis: HashSet<Value>,
    b: Bools,
    /// Masks derived from EXEC and VALU results.
    masks: Map<Key, Bool>,
    /// Other values read as masks: constants, uniform selects, opaque ones.
    other: Map<Key, Bool>,
    /// Pairs read as masks that `mask` does not see: carry-ins, and pairs
    /// joins take over back edges.
    seen: Vec<Key>,
    /// For branches: SCC of a mask operation ("some lane is set") as the
    /// lane's own bit.
    scc_lane: Map<Value, Bool>,
    /// Joins resolved to a constant, to check once all edges are known.
    joins: Vec<Join>,
    /// [`Atom::Phi`] joins created in the current pass, resolved in
    /// `check_joins` and exported in `finish`.
    phi_joins: Vec<PhiJoin>,
    phi_join_ids: HashSet<Value>,
    /// Per block: what a lane knows on entry, over forward edges only.
    first: Vec<Bool>,
    /// Per block ending in a branch: when a lane takes it.
    when: Vec<Option<Bool>>,
    /// See [`Structured::active`].
    active: HashSet<Value>,
    /// See [`Structured::wide`].
    wide: HashSet<usize>,
    /// See [`Structured::host_wide`].
    host: HashSet<usize>,
    /// SCC values of [`Self::scc_lane`] that are set when EVERY lane's bit is (`s_cmp_eq` of
    /// two masks: "no lane differs"); the others are set when some lane's is.
    scc_every: HashSet<Value>,
    /// See [`Structured::wave_any`].
    wave_any: Vec<Option<bool>>,
}

/// A mask join taken as `value` in every lane that reaches `block`: each
/// incoming mask held (or failed) on its edge.
struct Join {
    block: usize,
    /// The phi value naming the join.
    id: Value,
    value: bool,
    derived: bool,
    args: Vec<Key>,
}

/// A mask join represented as [`Atom::Phi`], whose incoming edge masks are
/// resolved once every block (including loop back edges) has been visited.
struct PhiJoin {
    block: usize,
    id: Value,
    derived: bool,
    args: Vec<Key>,
}

struct SopMasks {
    dst: Option<(Key, Bool)>,
    exec: Option<(Key, Bool)>,
    /// Some operand derives from EXEC or a VALU result.
    derived: bool,
    /// For branches: SCC ("result is not zero") per lane.
    scc: Option<Bool>,
}

const MAX_ROUNDS: usize = 256;

impl<'a> Lanes<'a> {
    fn new(p: &'a Program) -> Result<Self, ShaderError> {
        let blocks = &p.blocks;
        let order = crate::ir::reverse_postorder(blocks);
        let mut index = vec![usize::MAX; blocks.len()];
        for (i, &b) in order.iter().enumerate() {
            index[b] = i;
        }
        check_reducible(p, &order, &index)?;
        let mut incoming = vec![Vec::new(); blocks.len()];
        let (mut defs, mut phis) = (Map::default(), Map::default());
        for (b, block) in blocks.iter().enumerate() {
            for (k, s) in block.exit.successors().into_iter().enumerate() {
                incoming[s].push((b, k == 0));
            }
            for (i, phi) in block.phis.iter().enumerate() {
                phis.insert(phi.value, (b, i));
            }
            for (i, inst) in block.insts.iter().enumerate() {
                for &(_, v) in &inst.writes {
                    defs.insert(v, (b, i));
                }
            }
        }
        Ok(Lanes {
            p,
            order,
            index,
            incoming,
            defs,
            phis,
            unresolved: HashSet::new(),
            derived_phis: HashSet::new(),
            b: Bools::new(),
            masks: Map::default(),
            other: Map::default(),
            seen: Vec::new(),
            scc_lane: Map::default(),
            joins: Vec::new(),
            phi_joins: Vec::new(),
            phi_join_ids: HashSet::new(),
            first: vec![Bool::FALSE; blocks.len()],
            when: vec![None; blocks.len()],
            active: HashSet::new(),
            wide: HashSet::new(),
            host: HashSet::new(),
            scc_every: HashSet::new(),
            wave_any: vec![None; blocks.len()],
        })
    }

    fn reset(&mut self) {
        self.b = Bools::new();
        self.masks.clear();
        self.other.clear();
        self.seen.clear();
        self.scc_lane.clear();
        self.scc_every.clear();
        self.wave_any.fill(None);
        self.joins.clear();
        self.phi_joins.clear();
        self.phi_join_ids.clear();
        self.first.fill(Bool::FALSE);
        self.when.fill(None);
        self.active.clear();
    }

    /// Lane masks, branch conditions and forward-edge knowledge, block by
    /// block in reverse postorder; returns EXEC at each instruction reading it.
    fn masks_in_order(&mut self) -> Vec<Vec<Option<Bool>>> {
        let p = self.p;
        let input = |reg| p.inputs.iter().find(|i| i.0 == reg).map(|i| i.1);
        if let Some(lo) = input(Reg::S(EXEC)) {
            let hi = if p.wave64 {
                input(Reg::S(EXEC + 1)).unwrap_or(lo)
            } else {
                lo
            };
            self.masks.insert((lo, hi), Bool::TRUE);
            self.active.insert(lo);
        }
        let mut execs: Vec<Vec<Option<Bool>>> =
            p.blocks.iter().map(|b| vec![None; b.insts.len()]).collect();
        for n in 0..self.order.len() {
            let b = self.order[n];
            let mut c = if n == 0 { Bool::TRUE } else { Bool::FALSE };
            for k in 0..self.incoming[b].len() {
                let (q, taken) = self.incoming[b][k];
                if self.index[q] < n {
                    let e = self.edge(self.first[q], q, taken);
                    c = self.b.or(c, e);
                }
            }
            self.first[b] = c;
            // EXEC joined at the block's entry holds the lanes that arrive.
            for phi in &p.blocks[b].phis {
                if phi.reg == Reg::S(EXEC) {
                    self.active.insert(phi.value);
                }
            }
            // EXEC where known in this block (read or written so far).
            let mut now = None;
            for (i, inst) in p.blocks[b].insts.iter().enumerate() {
                if inst.read(Reg::S(EXEC)).is_some() {
                    let e = self.exec(inst);
                    execs[b][i] = Some(e);
                    now = Some(e);
                }
                self.step(inst, now);
                if let Some(k) = self.key(|r| inst.write(r), EXEC) {
                    now = self.masks.get(&k).or(self.other.get(&k)).copied();
                }
            }
            if let Exit::Branch { .. } = p.blocks[b].exit
                && let Some(last) = p.blocks[b].insts.last()
            {
                self.when[b] = Some(self.branch(last));
                self.wave_any[b] = self.wave_kind(last);
            }
        }
        execs
    }

    /// `c` narrowed by the branch at the end of `q` towards one successor.
    fn edge(&mut self, c: Bool, q: usize, taken: bool) -> Bool {
        if self.wide.contains(&q) {
            // the wave's decision: it says nothing about this lane's own bit
            return c;
        }
        match self.when[q] {
            Some(w) if taken => self.b.and(c, w),
            Some(w) => {
                let nw = self.b.not(w);
                self.b.and(c, nw)
            }
            None => c,
        }
    }

    /// Joins whose constant fails on some edge, and joins that need another
    /// pass because a later edge turned out to derive from EXEC or VALU.
    fn check_joins(&mut self, cond: &[Bool]) -> (Vec<Value>, Vec<Value>) {
        let mut wrong = Vec::new();
        let mut new_derived = Vec::new();
        let mut seen_derived = HashSet::new();
        let mut j = 0;
        let mut p = 0;
        // Checking an argument can resolve another join; it is checked too.
        while j < self.joins.len() || p < self.phi_joins.len() {
            while j < self.joins.len() {
                let (block, id, value, was_derived) = (
                    self.joins[j].block,
                    self.joins[j].id,
                    self.joins[j].value,
                    self.joins[j].derived,
                );
                let mut failed = false;
                for (n, a) in self.joins[j].args.clone().into_iter().enumerate() {
                    let (q, taken) = self.incoming[block][n];
                    let e = self.edge(cond[q], q, taken);
                    let (mut m, d) = self.mask(a);
                    if !was_derived
                        && d
                        && !self.derived_phis.contains(&id)
                        && seen_derived.insert(id)
                    {
                        new_derived.push(id);
                    }
                    if !value {
                        m = self.b.not(m);
                    }
                    if !failed && !self.b.implies(e, m) {
                        wrong.push(id);
                        failed = true;
                    }
                }
                j += 1;
            }
            while p < self.phi_joins.len() {
                let (id, was_derived) = (self.phi_joins[p].id, self.phi_joins[p].derived);
                for a in self.phi_joins[p].args.clone() {
                    let (_, d) = self.mask(a);
                    if !was_derived
                        && d
                        && !self.derived_phis.contains(&id)
                        && seen_derived.insert(id)
                    {
                        new_derived.push(id);
                    }
                }
                p += 1;
            }
        }
        (wrong, new_derived)
    }

    fn finish(
        mut self,
        execs: &[Vec<Option<Bool>>],
        cond: &[Bool],
    ) -> Result<Structured, ShaderError> {
        let phi_joins = std::mem::take(&mut self.phi_joins);
        let mut phi_masks = HashMap::with_capacity(phi_joins.len());
        for pj in phi_joins {
            let incoming: Vec<Bool> = pj
                .args
                .into_iter()
                .enumerate()
                .map(|(n, a)| {
                    let (q, taken) = self.incoming[pj.block][n];
                    let e = self.edge(cond[q], q, taken);
                    let m = self.mask(a).0;
                    self.b.given(m, e)
                })
                .collect();
            phi_masks.insert(pj.id, incoming);
        }
        let blocks = &self.p.blocks;
        let b = &mut self.b;
        let guards: Vec<Vec<Option<Bool>>> = blocks
            .iter()
            .enumerate()
            .map(|(n, block)| {
                // Reachability is fixed within the block. Vector instructions
                // with the same EXEC therefore need the same guard.
                let mut last_guard = None;
                block
                    .insts
                    .iter()
                    .zip(&execs[n])
                    .map(|(inst, exec)| match (exec, &inst.fields) {
                        (None, _)
                        | (_, Fields::Sop { .. } | Fields::Sopp { .. } | Fields::Smem { .. }) => {
                            None
                        }
                        (&Some(e), _) => {
                            if let Some((prev, guard)) = last_guard
                                && prev == e
                            {
                                return guard;
                            }
                            let guard = (!b.implies(cond[n], e)).then(|| b.given(e, cond[n]));
                            last_guard = Some((e, guard));
                            guard
                        }
                    })
                    .collect()
            })
            .collect();
        let exits: Vec<LaneExit> = blocks
            .iter()
            .enumerate()
            .map(|(n, block)| match block.exit {
                Exit::Jump(t) => LaneExit::Jump(t),
                Exit::End => LaneExit::End,
                Exit::Indirect => LaneExit::Indirect,
                Exit::Branch { taken, not_taken } => LaneExit::Branch {
                    when: b.given(self.when[n].unwrap_or(Bool::FALSE), cond[n]),
                    taken,
                    not_taken,
                },
            })
            .collect();
        if self.b.overflow {
            return Err(TOO_LARGE);
        }
        // Exports go by low dword. A low dword read with two high dwords
        // (one rewritten alone) names no one mask: it is left out, so
        // lowering refuses what reads it instead of taking the other
        // pair's lanes 32-63. Not where the low dword holds a number: see
        // the shortcut in `mask`.
        let (mut high, mut split) = (Map::default(), HashSet::new());
        let keys = self.masks.keys().chain(self.other.keys());
        for &(lo, hi) in keys.chain(&self.seen) {
            if *high.entry(lo).or_insert(hi) != hi {
                split.insert(lo);
            }
        }
        self.masks.retain(|k, _| !split.contains(&k.0));
        self.active.retain(|lo| !split.contains(lo));
        // Only with `VICTORY_HW_RT=1` (dakisback2 ecc49d5b ran it always): the
        // lifted ray-query programs are what needed it, and without the switch
        // the masks stay what upstream's translator has always seen.
        if crate::emit::hw_rt() {
            self.prune_data_masks(&guards, &exits, cond, &mut phi_masks);
        }
        Ok(Structured {
            masks: self.masks.iter().map(|(&(lo, _), &m)| (lo, m)).collect(),
            highs: self
                .masks
                .keys()
                .filter(|(lo, hi)| lo != hi)
                .map(|&(lo, hi)| (hi, lo))
                .collect(),
            paired_masks: if self.p.wave64 { self.masks } else { Map::default() },
            active: self.active,
            wide: self.wide,
            host_wide: self.host,
            wave_any: self.wave_any,
            scc_some: self
                .scc_lane
                .iter()
                .filter(|(scc, _)| !self.scc_every.contains(scc))
                .map(|(&scc, &m)| (scc, m))
                .collect(),
            phi_masks,
            bools: self.b,
            exits,
            guards,
            reach: cond.to_vec(),
        })
    }

    /// Drops entries from `self.masks` that are never consumed as lane masks
    /// and are tainted by ordinary runtime scalar data (e.g. a recycled SGPR
    /// phi joining a buffer load on one path with a dead lane mask on a skipped
    /// path, followed by scalar bitfield packing `s_and_b32` / `s_or_b32`).
    /// Leaving those in `self.masks` prevents lowering them as ordinary scalar
    /// arithmetic and would fail (or corrupt data) if read as integers.
    fn prune_data_masks(
        &mut self,
        guards: &[Vec<Option<Bool>>],
        exits: &[LaneExit],
        cond: &[Bool],
        phi_masks: &mut HashMap<Value, Vec<Bool>>,
    ) {
        let mask_by_lo: Map<Value, Key> = self.masks.keys().map(|&k| (k.0, k)).collect();
        if mask_by_lo.is_empty() {
            return;
        }
        // Values in `self.other` that are lane-mask constants (0, -1, or a literal
        // bitmask `Atom::Constant`): these are not treated as runtime scalar data.
        let mut const_other: HashSet<Value> = HashSet::new();
        for (&(lo, _), &m) in &self.other {
            let is_const = m == Bool::FALSE
                || m == Bool::TRUE
                || matches!(self.b.node(m), Some((Atom::Constant(_), _, _)));
            if is_const {
                const_other.insert(lo);
            }
        }
        let is_pure_data = |v: Value| !mask_by_lo.contains_key(&v) && !const_other.contains(&v);

        // Collect all SCC values that are actually read anywhere in the program.
        let mut read_sccs: HashSet<Value> = HashSet::new();
        for block in &self.p.blocks {
            for phi in &block.phis {
                if phi.reg == Reg::Scc {
                    read_sccs.extend(phi.args.iter().copied());
                }
            }
            for inst in &block.insts {
                if let Some(scc) = inst.read(Reg::Scc) {
                    read_sccs.insert(scc);
                }
            }
        }

        // Seed `mask_roots` with every mask value directly consumed as a lane mask
        // or referenced by any structured control-flow / guard / SCC BDD.
        let mut mask_roots: HashSet<Value> = HashSet::new();
        let seed_bdd = |b: Bool, roots: &mut HashSet<Value>| {
            for atom in self.b.support(b) {
                let id = match atom {
                    Atom::Phi(id) | Atom::Lane(id) | Atom::Opaque(id) | Atom::Quad(id) => id,
                    Atom::Uniform(_) | Atom::Constant(_) => continue,
                };
                if mask_by_lo.contains_key(&id) {
                    roots.insert(id);
                }
            }
        };
        for g in guards.iter().flatten().flatten() {
            seed_bdd(*g, &mut mask_roots);
        }
        for ex in exits {
            if let LaneExit::Branch { when, .. } = *ex {
                seed_bdd(when, &mut mask_roots);
            }
        }
        for &c in cond {
            seed_bdd(c, &mut mask_roots);
        }
        for (&scc, &m) in &self.scc_lane {
            if read_sccs.contains(&scc) {
                seed_bdd(m, &mut mask_roots);
            }
        }
        for block in &self.p.blocks {
            for inst in &block.insts {
                let name = inst.name();
                match &inst.fields {
                    Fields::Sop { dst, src, .. } => {
                        let touches_exec = inst.write(Reg::S(EXEC)).is_some()
                            || inst.read(Reg::S(EXEC)).is_some();
                        if touches_exec {
                            for &(_, rv) in &inst.reads {
                                if mask_by_lo.contains_key(&rv) {
                                    mask_roots.insert(rv);
                                }
                            }
                        }
                        let scc_used = inst
                            .write(Reg::Scc)
                            .is_some_and(|s| self.scc_lane.contains_key(&s) && read_sccs.contains(&s));
                        if scc_used {
                            if let Some(Operand::Scalar { code, .. }) = dst
                                && let Some(v) = inst.write(Reg::S(*code))
                                && mask_by_lo.contains_key(&v)
                            {
                                mask_roots.insert(v);
                            }
                            for s in src {
                                if let Operand::Scalar { code, .. } = *s
                                    && code != NULL
                                    && let Some(rv) = inst.read(Reg::S(code))
                                    && mask_by_lo.contains_key(&rv)
                                {
                                    mask_roots.insert(rv);
                                }
                            }
                        }
                        if name.starts_with("s_bcnt1_i32_b")
                            || name.starts_with("s_ff1_i32_b")
                            || name.starts_with("s_flbit_i32_b")
                        {
                            for s in src {
                                if let Operand::Scalar { code, .. } = *s
                                    && code != NULL
                                    && let Some(rv) = inst.read(Reg::S(code))
                                    && mask_by_lo.contains_key(&rv)
                                {
                                    mask_roots.insert(rv);
                                }
                            }
                        }
                    }
                    Fields::Sopp { .. } => {
                        if matches!(name, "s_cbranch_vccz" | "s_cbranch_vccnz")
                            && let Some(rv) = inst.read(Reg::S(VCC))
                            && mask_by_lo.contains_key(&rv)
                        {
                            mask_roots.insert(rv);
                        }
                    }
                    Fields::Valu(v) => {
                        if (name == "v_cndmask_b32" || name.contains("_co_ci_"))
                            && let Some(&Operand::Scalar { code, .. }) = v.src.get(2)
                            && code != NULL
                            && let Some(rv) = inst.read(Reg::S(code))
                            && mask_by_lo.contains_key(&rv)
                        {
                            mask_roots.insert(rv);
                        }
                        if matches!(name, "v_div_fmas_f32" | "v_div_fmas_f64")
                            && let Some(rv) = inst.read(Reg::S(VCC))
                            && mask_by_lo.contains_key(&rv)
                        {
                            mask_roots.insert(rv);
                        }
                        if matches!(name, "v_mbcnt_lo_u32_b32" | "v_mbcnt_hi_u32_b32")
                            && let Some(&Operand::Scalar { code, .. }) = v.src.first()
                            && code != NULL
                            && let Some(rv) = inst.read(Reg::S(code))
                            && mask_by_lo.contains_key(&rv)
                        {
                            mask_roots.insert(rv);
                        }
                    }
                    _ => {}
                }
            }
        }

        // Backward-close `mask_roots` through `self.masks` producers.
        let mut work: Vec<Value> = mask_roots.iter().copied().collect();
        while let Some(v) = work.pop() {
            if let Some(&(b, i)) = self.phis.get(&v) {
                for &a in &self.p.blocks[b].phis[i].args {
                    if mask_by_lo.contains_key(&a) && mask_roots.insert(a) {
                        work.push(a);
                    }
                }
                if let Some(ms) = phi_masks.get(&v) {
                    for &m in ms {
                        for atom in self.b.support(m) {
                            let id = match atom {
                                Atom::Phi(id)
                                | Atom::Lane(id)
                                | Atom::Opaque(id)
                                | Atom::Quad(id) => id,
                                Atom::Uniform(_) | Atom::Constant(_) => continue,
                            };
                            if mask_by_lo.contains_key(&id) && mask_roots.insert(id) {
                                work.push(id);
                            }
                        }
                    }
                }
            } else if let Some(&(b, i)) = self.defs.get(&v)
                && matches!(self.p.blocks[b].insts[i].fields, Fields::Sop { .. })
            {
                for &(_, rv) in &self.p.blocks[b].insts[i].reads {
                    if mask_by_lo.contains_key(&rv) && mask_roots.insert(rv) {
                        work.push(rv);
                    }
                }
            }
        }

        // Forward-propagate runtime scalar data taint through unused mask PHIs and
        // non-EXEC SOPs.
        let mut data_tainted: HashSet<Value> = HashSet::new();
        loop {
            let mut changed = false;
            for &lo in mask_by_lo.keys() {
                if mask_roots.contains(&lo) || data_tainted.contains(&lo) {
                    continue;
                }
                if let Some(&(b, i)) = self.phis.get(&lo) {
                    let phi = &self.p.blocks[b].phis[i];
                    if matches!(phi.reg, Reg::S(c) if c == EXEC || c == EXEC + 1) {
                        continue;
                    }
                    if phi
                        .args
                        .iter()
                        .any(|&a| is_pure_data(a) || data_tainted.contains(&a))
                    {
                        data_tainted.insert(lo);
                        changed = true;
                    }
                } else if let Some(&(b, i)) = self.defs.get(&lo) {
                    let inst = &self.p.blocks[b].insts[i];
                    if inst.write(Reg::S(EXEC)).is_some() || inst.read(Reg::S(EXEC)).is_some() {
                        continue;
                    }
                    let Fields::Sop { src, .. } = &inst.fields else {
                        continue;
                    };
                    let mut has_tainted = false;
                    let mut has_real_mask = false;
                    for s in src {
                        if let Operand::Scalar { code, .. } = *s
                            && code != NULL
                            && let Some(rv) = inst.read(Reg::S(code))
                        {
                            if data_tainted.contains(&rv) {
                                has_tainted = true;
                            } else if mask_by_lo.contains_key(&rv) {
                                has_real_mask = true;
                            }
                        }
                    }
                    if has_tainted && !has_real_mask {
                        data_tainted.insert(lo);
                        changed = true;
                    }
                }
            }
            if !changed {
                break;
            }
        }

        if !data_tainted.is_empty() {
            self.masks.retain(|k, _| !data_tainted.contains(&k.0));
            self.active.retain(|lo| !data_tainted.contains(lo));
            phi_masks.retain(|id, _| !data_tainted.contains(id));
            for &lo in &data_tainted {
                if let Some(&(b, i)) = self.defs.get(&lo)
                    && let Some(scc) = self.p.blocks[b].insts[i].write(Reg::Scc)
                {
                    self.scc_lane.remove(&scc);
                }
            }
        }
    }

    fn key(&self, value: impl Fn(Reg) -> Option<Value>, code: u8) -> Option<Key> {
        let lo = value(Reg::S(code))?;
        let hi = if self.p.wave64 {
            value(Reg::S(code + 1))?
        } else {
            lo
        };
        Some((lo, hi))
    }

    fn born(&self, v: Value) -> usize {
        match (self.defs.get(&v), self.phis.get(&v)) {
            (Some(&(b, _)), _) | (_, Some(&(b, _))) => self.index[b],
            _ => 0,
        }
    }

    fn exec(&mut self, inst: &Inst) -> Bool {
        match self.key(|r| inst.read(r), EXEC) {
            Some(k) => self.mask(k).0,
            None => Bool::TRUE,
        }
    }

    /// The mask a value pair holds, and whether it derives from EXEC or a
    /// VALU result.
    fn mask(&mut self, k: Key) -> (Bool, bool) {
        if let Some(&m) = self.masks.get(&k) {
            return (m, true);
        }
        if let Some(&m) = self.other.get(&k) {
            return (m, false);
        }
        // A scalar pair can be parked in two VGPR lanes and restored one
        // dword at a time. The spill pass turns these into scalar moves.
        // Recover the original lane predicate only when the two words
        // still come from the same known mask, in their original order.
        if self.p.wave64 {
            let source = (self.move_source(k.0), self.move_source(k.1));
            if source != k
                && let Some(&m) = self.masks.get(&source)
            {
                self.masks.insert(k, m);
                return (m, true);
            }
        }
        let p = self.p;
        let (m, derived) = match self.join(k) {
            Some(join) => join,
            None => {
                let (lo, hi) = (self.defs.get(&k.0).copied(), self.defs.get(&k.1).copied());
                let def = |d: Option<(usize, usize)>| d.map(|(b, i)| &p.blocks[b].insts[i]);
                let m = match (lo, hi) {
                    (Some(at), Some(hi)) if at == hi => def(lo)
                        .and_then(|i| self.sop(i))
                        .and_then(|r| r.dst)
                        .map(|d| d.1),
                    _ => None,
                };
                // What an EXEC write the pass does not follow leaves there.
                let exec_write = |d: Option<(usize, usize)>, v: Value| {
                    def(d).is_some_and(|i| {
                        i.write(Reg::S(EXEC)) == Some(v) || i.write(Reg::S(EXEC + 1)) == Some(v)
                    })
                };
                let derived = exec_write(lo, k.0) || exec_write(hi, k.1);
                // shortcut: the atom names the pair by its low dword, and
                // lowering takes the high dword written beside it. For halves
                // written apart (two `s_mov_b32`) lanes 32-63 are wrong unless
                // lowering has no value for the low dword (EXEC, compares)
                // and refuses. Give the atom both dwords when such code
                // turns up.
                let m = m.unwrap_or_else(|| {
                    let born = self.born(k.0);
                    self.b.atom(Atom::Opaque(k.0), born)
                });
                (m, derived)
            }
        };
        let cache = if derived {
            &mut self.masks
        } else {
            &mut self.other
        };
        cache.insert(k, m);
        (m, derived)
    }

    fn move_source(&self, mut value: Value) -> Value {
        while let Some(&(b, i)) = self.defs.get(&value) {
            let inst = &self.p.blocks[b].insts[i];
            let [(Reg::S(_), source)] = inst.reads.as_slice() else {
                break;
            };
            if inst.name() != "s_mov_b32" {
                break;
            }
            value = *source;
        }
        value
    }

    /// A mask joined by phis at a block entry, and whether a mask coming in
    /// on a forward edge derives from EXEC or a VALU result. Where every
    /// lane arriving so far has the incoming mask set (or clear), the join
    /// is that constant, for a lane can only read it after arriving.
    fn join(&mut self, k: Key) -> Option<(Bool, bool)> {
        let p = self.p;
        let (lo, hi) = (self.phis.get(&k.0).copied(), self.phis.get(&k.1).copied());
        let block = match (lo, hi) {
            (Some((a, _)), Some((b, _))) if a != b => return None,
            (Some((b, _)), _) | (_, Some((b, _))) => b,
            _ => return None,
        };
        let target = &p.blocks[block];
        let arg = |phi: Option<(usize, usize)>, own: Value, n: usize| {
            phi.map_or(own, |(_, i)| target.phis[i].args[n])
        };
        let args: Vec<Key> = (0..target.preds.len())
            .map(|n| (arg(lo, k.0, n), arg(hi, k.1, n)))
            .collect();
        let id = lo.map_or(k.1, |_| k.0);
        let mut derived = self.derived_phis.contains(&id);
        // (edge condition, mask) per forward edge; back edges come later.
        let mut forward = Vec::new();
        for (n, &a) in args.iter().enumerate() {
            let (q, taken) = self.incoming[block][n];
            if self.index[q] < self.index[block] {
                let (m, d) = self.mask(a);
                derived |= d;
                let e = self.edge(self.first[q], q, taken);
                forward.push((e, m));
            } else {
                self.seen.push(a);
            }
        }
        if forward.len() == args.len()
            && let Some(&(_, m)) = forward.first()
            && forward.iter().all(|f| f.1 == m)
        {
            return Some((m, derived));
        }
        if !self.unresolved.contains(&id) {
            for value in [true, false] {
                let b = &mut self.b;
                let holds = forward.iter().all(|&(e, m)| {
                    let m = if value { m } else { b.not(m) };
                    b.implies(e, m)
                });
                if holds {
                    self.joins.push(Join {
                        block,
                        id,
                        value,
                        derived,
                        args,
                    });
                    let m = if value { Bool::TRUE } else { Bool::FALSE };
                    return Some((m, derived));
                }
            }
        }
        if self.phi_join_ids.insert(id) {
            self.phi_joins.push(PhiJoin {
                block,
                id,
                derived,
                args,
            });
        }
        let born = self.index[block];
        Some((self.b.atom(Atom::Phi(id), born), derived))
    }

    fn operand(&mut self, inst: &Inst, op: &Operand) -> Option<(Bool, bool)> {
        let wave64 = self.p.wave64;
        let constant = |b: &mut Bools, v: u64| {
            let v = if wave64 { v } else { v & 0xFFFF_FFFF };
            match v {
                0 => Bool::FALSE,
                _ if v == u64::MAX >> (32 * u8::from(!wave64)) => Bool::TRUE,
                _ => b.atom(Atom::Constant(v), 0),
            }
        };
        Some(match *op {
            Operand::Scalar { code, .. } if code != NULL => {
                let k = self.key(|r| inst.read(r), code)?;
                self.mask(k)
            }
            Operand::Const(c @ 128..=208) => {
                let v = if c <= 192 {
                    i64::from(c) - 128
                } else {
                    192 - i64::from(c)
                };
                (constant(&mut self.b, v as u64), false)
            }
            Operand::Literal(x) => (constant(&mut self.b, u64::from(x)), false),
            _ => return None,
        })
    }

    /// Lane-mask meaning of a lane-width scalar operation.
    fn sop(&mut self, inst: &Inst) -> Option<SopMasks> {
        let Fields::Sop { dst, src, .. } = &inst.fields else {
            return None;
        };
        let width = if self.p.wave64 { "_b64" } else { "_b32" };
        let op = inst.name().strip_prefix("s_")?.strip_suffix(width)?;
        let dst = match dst {
            Some(Operand::Scalar { code, .. }) if *code != NULL => {
                self.key(|r| inst.write(r), *code)
            }
            _ => None,
        };
        let exec_out = self.key(|r| inst.write(r), EXEC);
        let (save, f) = match (op.strip_suffix("_saveexec"), op.strip_suffix("_wrexec")) {
            (Some(f), _) => (Some(true), f),
            (_, Some(f)) => (Some(false), f),
            _ => (None, op),
        };
        let mut derived = exec_out.is_some() || save.is_some();
        let mut arg = |n: usize, l: &mut Self| {
            let (m, d) = l.operand(inst, src.get(n)?)?;
            derived |= d;
            Some(m)
        };
        if let Some(saveexec) = save {
            let s = arg(0, self)?;
            let exec = self.exec(inst);
            let new = self.combine(f, s, exec)?;
            let saved = if saveexec { exec } else { new };
            return Some(SopMasks {
                dst: dst.map(|d| (d, saved)),
                exec: exec_out.map(|e| (e, new)),
                derived,
                scc: Some(new),
            });
        }
        let (result, scc) = match op {
            "mov" => (arg(0, self)?, None),
            "not" => {
                let a = arg(0, self)?;
                let r = self.b.not(a);
                (r, Some(r))
            }
            "wqm" => {
                let a = arg(0, self)?;
                let lo = dst.or(exec_out)?.0;
                let born = self.born(lo);
                let q = self.b.atom(Atom::Quad(lo), born);
                let r = self.b.or(a, q);
                (r, Some(r))
            }
            "cselect" => {
                let (a, c) = (arg(0, self)?, arg(1, self)?);
                let scc = inst.read(Reg::Scc)?;
                if self.clear_after_loop(scc) {
                    (c, None)
                } else {
                    let born = self.born(scc);
                    let u = self.b.atom(Atom::Uniform(scc), born);
                    (self.b.ite(u, a, c), None)
                }
            }
            _ => {
                let (a, c) = (arg(0, self)?, arg(1, self)?);
                let r = self.combine(op, a, c)?;
                (r, Some(r))
            }
        };
        Some(SopMasks {
            dst: dst.map(|d| (d, result)),
            exec: exec_out.map(|e| (e, result)),
            derived,
            scc,
        })
    }

    /// Whether SCC value `scc` is clear wherever it is read: the instruction before an
    /// `s_cbranch_execnz` that closes a loop wrote it as "the EXEC it leaves is not
    /// empty" (`s_andn2_wrexec`, say), and the wave leaves `do { .. } while (EXEC)`
    /// with EXEC empty. A read inside the loop or behind another way out of it sees a
    /// join of this value, not the value itself.
    fn clear_after_loop(&self, scc: Value) -> bool {
        let Some(&(b, i)) = self.defs.get(&scc) else {
            return false;
        };
        let block = &self.p.blocks[b];
        let (Some(writer), Some(last)) = (block.insts.get(i), block.insts.last()) else {
            return false;
        };
        let exec = writer.write(Reg::S(EXEC));
        let back = match block.exit {
            Exit::Branch { taken, .. } => self.index[taken] <= self.index[b],
            _ => false,
        };
        back && i + 2 == block.insts.len()
            && exec.is_some()
            && last.name() == "s_cbranch_execnz"
            && last.read(Reg::S(EXEC)) == exec
            && (!self.p.wave64 || last.read(Reg::S(EXEC + 1)) == writer.write(Reg::S(EXEC + 1)))
    }

    fn combine(&mut self, f: &str, a: Bool, c: Bool) -> Option<Bool> {
        let b = &mut self.b;
        Some(match f {
            "and" => b.and(a, c),
            "or" => b.or(a, c),
            "xor" => b.xor(a, c),
            "andn2" => {
                let nc = b.not(c);
                b.and(a, nc)
            }
            "orn2" => {
                let nc = b.not(c);
                b.or(a, nc)
            }
            "andn1" => {
                let na = b.not(a);
                b.and(na, c)
            }
            "orn1" => {
                let na = b.not(a);
                b.or(na, c)
            }
            "nand" => {
                let r = b.and(a, c);
                b.not(r)
            }
            "nor" => {
                let r = b.or(a, c);
                b.not(r)
            }
            "xnor" => {
                let r = b.xor(a, c);
                b.not(r)
            }
            _ => return None,
        })
    }

    /// Records the masks `inst` defines; `exec` is EXEC there, if known.
    fn step(&mut self, inst: &Inst, exec: Option<Bool>) {
        let name = inst.name();
        match &inst.fields {
            Fields::Sop { src, .. } => {
                let mut takes_mask = false;
                for s in src {
                    if let Operand::Scalar { code, .. } = *s
                        && code != NULL
                        && let Some(k) = self.key(|r| inst.read(r), code)
                    {
                        let phi = self.phis.contains_key(&k.0) || self.phis.contains_key(&k.1);
                        takes_mask |= self.masks.contains_key(&k) || phi && self.mask(k).1;
                    }
                }
                let touches_exec =
                    inst.write(Reg::S(EXEC)).is_some() || inst.read(Reg::S(EXEC)).is_some();
                if (takes_mask || touches_exec)
                    && let Some(r) = self.sop(inst).filter(|r| r.derived)
                {
                    for (k, m) in r.dst.into_iter().chain(r.exec) {
                        self.masks.insert(k, m);
                        // EXEC itself holds the lanes that run here.
                        if r.exec.is_some_and(|e| e.0 == k)
                            || exec.is_some_and(|e| self.b.implies(m, e))
                        {
                            self.active.insert(k.0);
                        }
                    }
                    if let (Some(scc), Some(m)) = (inst.write(Reg::Scc), r.scc) {
                        self.scc_lane.insert(scc, m);
                    }
                }
                // `s_cmp_eq/lg` of a mask: "no lane differs" per lane.
                let width = if self.p.wave64 { "64" } else { "32" };
                if takes_mask
                    && let (Some(rest), Some(scc)) =
                        (name.strip_prefix("s_cmp_"), inst.write(Reg::Scc))
                    && rest
                        .strip_suffix(width)
                        .is_some_and(|r| r == "eq_u" || r == "lg_u")
                    && let [a, c] = &src[..]
                    && let (Some((a, _)), Some((c, _))) =
                        (self.operand(inst, a), self.operand(inst, c))
                {
                    let ne = self.b.xor(a, c);
                    let m = if rest.starts_with("eq") {
                        self.b.not(ne)
                    } else {
                        ne
                    };
                    self.scc_lane.insert(scc, m);
                    if rest.starts_with("eq") {
                        self.scc_every.insert(scc);
                    }
                }
                // `s_bcnt1` of a mask every running lane sees alike (EXEC under a scalar
                // condition, or EXEC itself): its SCC, "some lane is set", is each lane's own
                // bit. A branch on it then reads no ballot.
                if takes_mask
                    && name.starts_with("s_bcnt1_i32_b")
                    && let Some(scc) = inst.write(Reg::Scc)
                    && let [a] = &src[..]
                    && let Some((m, true)) = self.operand(inst, a)
                {
                    let e = exec.unwrap_or(Bool::TRUE);
                    let own = self.b.given(m, e);
                    if self.b.implies(m, e)
                        && self.b.support(own).iter().all(|a| matches!(a, Atom::Uniform(_)))
                    {
                        self.scc_lane.insert(scc, own);
                    }
                }
            }
            Fields::Valu(v) => {
                let exec = self.exec(inst);
                let lane = |l: &mut Self, k: Key| {
                    let born = l.born(k.0);
                    let a = l.b.atom(Atom::Lane(k.0), born);
                    let m = l.b.and(exec, a);
                    l.masks.insert(k, m);
                    l.active.insert(k.0);
                };
                // A select reads a mask nothing else may: a join of compare
                // results is resolved here, as for EXEC. A carry-in is only
                // recorded for `finish`: resolving its join would turn a
                // refusal into a per-lane phi, wrong after a divergent branch.
                if (name == "v_cndmask_b32" || name.contains("_co_ci_"))
                    && let Some(&Operand::Scalar { code, .. }) = v.src.get(2)
                    && code != NULL
                    && let Some(k) = self.key(|r| inst.read(r), code)
                {
                    if name == "v_cndmask_b32" {
                        self.mask(k);
                    } else {
                        self.seen.push(k);
                    }
                }
                if matches!(name, "v_div_fmas_f32" | "v_div_fmas_f64")
                    && let Some(k) = self.key(|r| inst.read(r), VCC)
                {
                    self.mask(k);
                }
                if name.starts_with("v_cmpx") {
                    if let Some(k) = self.key(|r| inst.write(r), EXEC) {
                        lane(self, k);
                    }
                } else {
                    let compare = v.dst.filter(|_| name.starts_with("v_cmp"));
                    for op in compare.iter().chain(&v.carry) {
                        if let Operand::Scalar { code, .. } = *op
                            && let Some(k) = self.key(|r| inst.write(r), code)
                        {
                            lane(self, k);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    /// The per-lane condition under which a block's closing branch is taken.
    /// How the console decides the branch `inst` on a lane mask, in terms of the lanes' own
    /// `when` ([`Self::branch`]): taken when some lane's holds (`true`) or when every lane's
    /// does (`false`). `execnz`/`vccnz` ask for some set bit, `execz`/`vccz` for none; SCC
    /// of a mask operation is "some lane's bit is set", SCC of `s_cmp_eq` of two masks is
    /// "every lane's is" ([`Self::scc_every`]), and `scc0` branches on the opposite. None
    /// for a branch on a scalar condition.
    fn wave_kind(&self, inst: &Inst) -> Option<bool> {
        match inst.name() {
            "s_cbranch_execnz" | "s_cbranch_vccnz" => Some(true),
            "s_cbranch_execz" | "s_cbranch_vccz" => Some(false),
            n @ ("s_cbranch_scc0" | "s_cbranch_scc1") => {
                let scc = inst.read(Reg::Scc)?;
                self.scc_lane.get(&scc)?;
                // set: SCC is 1 when some lane's bit is set (every lane's, for a compare)
                let every = self.scc_every.contains(&scc);
                Some((n == "s_cbranch_scc1") != every)
            }
            _ => None,
        }
    }

    fn branch(&mut self, inst: &Inst) -> Bool {
        let exec = self.exec(inst);
        match inst.name() {
            "s_cbranch_execz" => self.b.not(exec),
            "s_cbranch_execnz" => exec,
            n @ ("s_cbranch_vccz" | "s_cbranch_vccnz") => {
                let vcc = match self.key(|r| inst.read(r), VCC) {
                    Some(k) => self.mask(k).0,
                    None => Bool::FALSE,
                };
                let any = self.b.and(vcc, exec);
                if n.ends_with("nz") {
                    any
                } else {
                    self.b.not(any)
                }
            }
            n => {
                let Some(scc) = inst.read(Reg::Scc) else {
                    return Bool::FALSE;
                };
                let set = match self.scc_lane.get(&scc) {
                    Some(&m) => m,
                    None => {
                        let born = self.born(scc);
                        self.b.atom(Atom::Uniform(scc), born)
                    }
                };
                if n == "s_cbranch_scc1" {
                    set
                } else {
                    self.b.not(set)
                }
            }
        }
    }

    /// What a lane knows on entering each block, to a fixpoint. A loop
    /// header forgets what the back edge says about atoms the loop redefines.
    fn paths(&mut self) -> Result<Vec<Bool>, ShaderError> {
        let n = self.p.blocks.len();
        let mut cond = vec![Bool::FALSE; n];
        if let Some(&entry) = self.order.first() {
            cond[entry] = Bool::TRUE;
        }
        for _ in 0..MAX_ROUNDS {
            let mut changed = false;
            for i in 1..self.order.len() {
                let s = self.order[i];
                let mut c = Bool::FALSE;
                for k in 0..self.incoming[s].len() {
                    let (q, taken) = self.incoming[s][k];
                    let mut e = self.edge(cond[q], q, taken);
                    if i <= self.index[q] {
                        e = self.b.forget(e, i, &mut Map::default());
                    }
                    c = self.b.or(c, e);
                }
                if c != cond[s] {
                    cond[s] = c;
                    changed = true;
                }
            }
            if self.b.overflow {
                return Err(TOO_LARGE);
            }
            if !changed {
                return Ok(cond);
            }
        }
        Err(ShaderError::Isa {
            offset: 0,
            reason: "lane conditions do not settle",
        })
    }
}

const TOO_LARGE: ShaderError = ShaderError::Isa {
    offset: 0,
    reason: "lane conditions too large",
};

/// `ir::build` splits irreducible loops; checked again because everything
/// here assumes a reducible graph.
fn check_reducible(p: &Program, order: &[usize], index: &[usize]) -> Result<(), ShaderError> {
    match crate::ir::irreducible_edge(&p.blocks, order, index) {
        Some((from, _)) => Err(ShaderError::Unsupported {
            offset: p.blocks[from].offset,
            what: "irreducible control flow",
        }),
        None => Ok(()),
    }
}

#[cfg(test)]
#[path = "../tests/unit/structure.rs"]
mod tests;
