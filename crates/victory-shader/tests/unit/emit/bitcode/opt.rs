use super::*;

/// `main` with one block and a function of each kind of effect.
struct Kit {
    m: Module,
    b: usize,
    pure: V,
    reads: V,
    writes: V,
}

fn kit() -> Kit {
    let mut m = Module::default();
    let i32t = m.int(32);
    let void = m.void();
    let fty = m.func_ty(i32t, vec![i32t, i32t]);
    m.ptr(fty);
    let pure = m.function("dx.op.binary.i32", fty, Some(Attr::ReadNone), false);
    let reads = m.function("dx.op.bufferLoad.i32", fty, Some(Attr::ReadOnly), false);
    let writes = m.function("dx.op.bufferStore.i32", fty, Some(Attr::NoUnwind), false);
    let main_ty = m.func_ty(void, vec![]);
    m.ptr(main_ty);
    m.function("main", main_ty, None, true);
    let b = m.new_block();
    Kit {
        m,
        b,
        pure,
        reads,
        writes,
    }
}

fn body(m: &Module, b: usize) -> usize {
    m.blocks[b].body.len()
}

#[test]
fn unread_results_without_effect_are_dropped() {
    let Kit {
        mut m,
        b,
        pure,
        reads,
        writes,
    } = kit();
    let (one, two) = (m.i32(1), m.i32(2));
    let used = m.call(b, reads, vec![one, two]);
    let dead = m.call(b, reads, vec![two, one]);
    let chain = m.bin(b, Bin::Add, dead, one);
    let _unread = m.call(b, pure, vec![chain, two]);
    // A store's result is unread and stays, with what it reads.
    let kept = m.bin(b, Bin::Add, used, two);
    m.call(b, writes, vec![kept, one]);
    m.terminate(b, Term::Ret);
    m.optimise(DEAD);
    assert_eq!(body(&m, b), 3, "the load, the add and the store");
    m.write();
}

#[test]
fn branch_conditions_and_phi_cycles() {
    let Kit {
        mut m,
        b,
        reads,
        writes,
        ..
    } = kit();
    let i32t = m.int(32);
    let (zero, one) = (m.i32(0), m.i32(1));
    let (head, exit) = (m.new_block(), m.new_block());
    m.terminate(b, Term::Br(head));
    // A counter that decides the branch, and a register that only
    // feeds itself round the loop.
    let count = m.phi(head, i32t);
    let idle = m.phi(head, i32t);
    let next = m.bin(head, Bin::Add, count, one);
    let idle_next = m.call(head, reads, vec![idle, one]);
    let more = m.cmp(head, pred::IULT, next, one);
    m.terminate(head, Term::CondBr(more, head, exit));
    m.set_phi(count, vec![(zero, b), (next, head)]);
    m.set_phi(idle, vec![(zero, b), (idle_next, head)]);
    m.call(exit, writes, vec![zero, one]);
    m.terminate(exit, Term::Ret);
    m.optimise(DEAD);
    assert_eq!(m.blocks[head].phis.len(), 1, "the counter");
    assert_eq!(body(&m, head), 2, "the step and the test");
    assert_eq!(body(&m, exit), 1);
    m.write();
}

#[test]
fn wave_operations_have_no_effect_of_their_own() {
    let mut k = kit();
    let i32t = k.m.int(32);
    let fty = k.m.func_ty(i32t, vec![i32t, i32t]);
    let first = k.m.function(
        "dx.op.waveReadLaneFirst.i32",
        fty,
        Some(Attr::NoUnwind),
        false,
    );
    let barrier =
        k.m.function("dx.op.barrier", fty, Some(Attr::NoDuplicate), false);
    let one = k.m.i32(1);
    k.m.call(k.b, first, vec![one, one]);
    k.m.call(k.b, barrier, vec![one, one]);
    k.m.terminate(k.b, Term::Ret);
    k.m.optimise(DEAD);
    assert_eq!(body(&k.m, k.b), 1, "the barrier");
    // The declarations nothing calls any more are gone, and the call
    // that stayed names its function by the new number.
    let names: Vec<&str> = k.m.funcs.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(names, ["main", "dx.op.barrier"]);
    let Op::Call(f, _) = k.m.insts[k.m.blocks[k.b].body[0] as usize].op else {
        panic!("a call");
    };
    assert_eq!(k.m.funcs[f as usize].name, "dx.op.barrier");
    k.m.write();
}

/// The operands of each store left in block `b`.
fn stores(m: &Module, b: usize) -> Vec<Vec<V>> {
    m.blocks[b]
        .body
        .iter()
        .filter_map(|&i| match &m.insts[i as usize].op {
            Op::Call(g, args) if m.funcs[*g as usize].name.contains("Store") => {
                Some(args.clone())
            }
            _ => None,
        })
        .collect()
}

#[test]
fn constants_and_identities_fold() {
    let Kit {
        mut m,
        b,
        reads,
        writes,
        ..
    } = kit();
    let (i32t, f32t) = (m.int(32), m.float());
    let (zero, one, all) = (m.i32(0), m.i32(1), m.i32(u32::MAX));
    let x = m.call(b, reads, vec![one, one]);
    // x + 0, -1 & x, x >> 0, x * 1, x | x: all x.
    let a = m.bin(b, Bin::Add, x, zero);
    let a = m.bin(b, Bin::And, all, a);
    let a = m.bin(b, Bin::LShr, a, zero);
    let a = m.bin(b, Bin::Mul, a, one);
    let a = m.bin(b, Bin::Or, a, a);
    // There and back.
    let f = m.cast(b, Cast::Bitcast, a, f32t);
    let a = m.cast(b, Cast::Bitcast, f, i32t);
    // Constants: (262168 >> 16) & 127 = 4, 7 & 31 = 7, -8 >>s 1 = -4.
    let k = m.i32(262168);
    let sixteen = m.i32(16);
    let k = m.bin(b, Bin::LShr, k, sixteen);
    let k127 = m.i32(127);
    let k = m.bin(b, Bin::And, k, k127);
    let minus8 = m.i32(-8i32 as u32);
    let s = m.bin(b, Bin::AShr, minus8, one);
    // A shift by the width is left alone.
    let k32 = m.i32(32);
    let wide = m.bin(b, Bin::Shl, one, k32);
    // A select between a value and itself, and on a constant.
    let c = m.cmp(b, pred::IULT, zero, one);
    let sel = m.select(b, c, a, wide);
    let same = m.select(b, c, sel, sel);
    m.call(b, writes, vec![same, k]);
    m.call(b, writes, vec![s, wide]);
    m.terminate(b, Term::Ret);
    m.optimise(FOLD | DEAD);
    assert_eq!(body(&m, b), 4, "the read, the wide shift and two stores");
    let four = m.i32(4);
    let minus4 = m.i32(-4i32 as u32);
    let stores = stores(&m, b);
    assert_eq!(stores, [vec![x, four], vec![minus4, wide]]);
    m.write();
}

#[test]
fn float_arithmetic_is_not_folded() {
    let Kit {
        mut m, b, writes, ..
    } = kit();
    let f32t = m.float();
    let fty = m.func_ty(f32t, vec![f32t, f32t]);
    let input = m.function("dx.op.loadInput.f32", fty, Some(Attr::ReadNone), false);
    let (zero, one, two) = (m.f32(0), m.f32(1.0f32.to_bits()), m.f32(2.0f32.to_bits()));
    let x = m.call(b, input, vec![zero, zero]);
    let y = m.call(b, input, vec![one, one]);
    let a = m.bin(b, Bin::Add, x, zero);
    let p = m.bin(b, Bin::Mul, a, one);
    // The same sum the other way round is another instruction.
    let xy = m.bin(b, Bin::Add, x, y);
    let yx = m.bin(b, Bin::Add, y, x);
    // Constants compare here: 1 < 2, and nothing equals a NaN.
    let nan = m.f32(f32::NAN.to_bits());
    let lt = m.cmp(b, pred::OLT, one, two);
    let eq = m.cmp(b, pred::OEQ, nan, nan);
    let une = m.cmp(b, pred::UNE, nan, one);
    let sel = m.select(b, lt, xy, yx);
    let sel = m.select(b, eq, p, sel);
    let sel = m.select(b, une, sel, p);
    m.call(b, writes, vec![sel, p]);
    m.terminate(b, Term::Ret);
    m.optimise(ALL);
    // Two inputs, x + 0.0, * 1.0, x + y and the store: y + x and the
    // selects are gone.
    assert_eq!(body(&m, b), 6);
    assert_eq!(stores(&m, b), [[xy, p]]);
    m.write();
}

/// entry: `c = x < y`, branch to `then` or `other`, which join.
struct Diamond {
    k: Kit,
    x: V,
    y: V,
    c: V,
    then: usize,
    other: usize,
    join: usize,
}

fn diamond() -> Diamond {
    let mut k = kit();
    let (one, two) = (k.m.i32(1), k.m.i32(2));
    let x = k.m.call(k.b, k.reads, vec![one, one]);
    let y = k.m.call(k.b, k.reads, vec![two, two]);
    let c = k.m.cmp(k.b, pred::IULT, x, y);
    let (then, other, join) = (k.m.new_block(), k.m.new_block(), k.m.new_block());
    k.m.terminate(k.b, Term::CondBr(c, then, other));
    k.m.terminate(then, Term::Br(join));
    k.m.terminate(other, Term::Br(join));
    k.m.terminate(join, Term::Ret);
    Diamond {
        k,
        x,
        y,
        c,
        then,
        other,
        join,
    }
}

#[test]
fn a_value_is_reused_below_its_block_and_not_beside_it() {
    let Diamond {
        k:
            Kit {
                mut m,
                b,
                pure,
                writes,
                ..
            },
        x,
        y,
        then,
        other,
        join,
        ..
    } = diamond();
    // The entry's value again in a branch; a branch's value again in
    // the other branch and in the join (neither is on every path).
    let top = m.call(b, pure, vec![x, y]);
    m.call(b, writes, vec![top, top]);
    let again = m.call(then, pure, vec![x, y]);
    let side = m.bin(then, Bin::Add, y, x);
    m.call(then, writes, vec![again, side]);
    let beside = m.bin(other, Bin::Add, x, y);
    m.call(other, writes, vec![beside, beside]);
    let after = m.bin(join, Bin::Add, x, y);
    m.call(join, writes, vec![after, after]);
    m.optimise(REUSE);
    assert_eq!(stores(&m, then), [[top, side]]);
    assert_eq!(body(&m, then), 2);
    assert_eq!(body(&m, other), 2);
    assert_eq!(body(&m, join), 2);
    m.write();
}

#[test]
fn a_branch_taken_says_what_its_condition_is() {
    let Diamond {
        k:
            Kit {
                mut m,
                b,
                reads,
                writes,
                ..
            },
        x,
        y,
        c,
        then,
        other,
        join,
    } = diamond();
    let three = m.i32(3);
    let d = m.call(b, reads, vec![three, three]);
    let d = m.cmp(b, pred::NE, d, three);
    let both = m.bin(b, Bin::And, c, d);
    // Behind the branch: the condition again (a guard), its opposite
    // comparison, and a guarded write.
    let guard = m.bin(then, Bin::And, c, d);
    let old = m.select(then, guard, x, y);
    let not = m.cmp(then, pred::IUGE, x, y);
    let new = m.select(then, not, y, old);
    m.call(then, writes, vec![new, new]);
    let kept = m.select(other, c, x, y);
    m.call(other, writes, vec![kept, kept]);
    // After the join nothing is known.
    let open = m.select(join, c, x, y);
    m.call(join, writes, vec![open, open]);
    m.optimise(FOLD | FACTS);
    // then: select(d, x, y) and the store; other: y is stored.
    assert_eq!(body(&m, then), 2);
    let V::Inst(sel) = stores(&m, then)[0][0] else {
        panic!()
    };
    assert!(matches!(m.insts[sel as usize].op, Op::Select(g, a, z) if (g, a, z) == (d, x, y)));
    assert_eq!(stores(&m, other), [[y, y]]);
    assert_eq!(body(&m, join), 2);
    let _ = both;
    m.write();

    // Both terms of an `and` that held hold behind it.
    let Diamond {
        k:
            Kit {
                mut m,
                b,
                reads,
                writes,
                ..
            },
        x,
        y,
        c,
        ..
    } = diamond();
    let three = m.i32(3);
    let d = m.call(b, reads, vec![three, three]);
    let d = m.cmp(b, pred::NE, d, three);
    let both = m.bin(b, Bin::And, c, d);
    let (inner, out) = (m.new_block(), m.new_block());
    m.terminate(b, Term::CondBr(both, inner, out));
    let a = m.select(inner, c, x, y);
    let z = m.select(inner, d, a, y);
    m.call(inner, writes, vec![z, z]);
    m.terminate(inner, Term::Br(out));
    // Where the `and` did not hold either term may.
    let w = m.select(out, d, x, y);
    m.call(out, writes, vec![w, w]);
    m.terminate(out, Term::Ret);
    m.optimise(FOLD | FACTS);
    assert_eq!(stores(&m, inner), [[x, x]]);
    assert_eq!(body(&m, out), 2);
    m.write();
}

#[test]
fn a_branch_on_a_constant_goes_one_way() {
    let Diamond {
        k: Kit {
            mut m, b, writes, ..
        },
        x,
        y,
        c,
        then,
        other,
        join,
    } = diamond();
    let i32t = m.int(32);
    // Behind the branch the same test again: its other side is never
    // run, and the join behind it has one value.
    let (deep, never, meet) = (m.new_block(), m.new_block(), m.new_block());
    m.terminate(then, Term::CondBr(c, deep, never));
    m.terminate(deep, Term::Br(meet));
    m.call(never, writes, vec![y, y]);
    m.terminate(never, Term::Br(meet));
    let p = m.phi(meet, i32t);
    m.set_phi(p, vec![(x, deep), (y, never)]);
    m.call(meet, writes, vec![p, p]);
    m.terminate(meet, Term::Br(join));
    let q = m.phi(join, i32t);
    m.set_phi(q, vec![(p, meet), (y, other)]);
    m.call(join, writes, vec![q, q]);
    m.optimise(ALL);
    // `prune` collapses `then -> deep` and `merge_single_pred_blocks` merges the
    // unconditional chain `then -> deep -> meet` directly into `then -> join`.
    assert!(matches!(m.blocks[then].term, Some(Term::Br(t)) if t == join));
    assert_eq!(stores(&m, then), [[x, x]]);
    assert!(m.blocks[meet].phis.is_empty());
    assert_eq!(body(&m, never), 0, "emptied: nothing reaches it");
    assert_eq!(body(&m, deep), 0, "merged into then");
    assert_eq!(body(&m, meet), 0, "merged into then");
    let Op::Phi(incoming) = &m.insts[m.blocks[join].phis[0] as usize].op else {
        panic!()
    };
    assert_eq!(incoming, &vec![(x, then), (y, other)]);
    let _ = b;
    m.write();
}

#[test]
fn a_read_is_reused_within_its_block_until_a_store() {
    let Diamond {
        k:
            Kit {
                mut m,
                b,
                reads,
                writes,
                ..
            },
        x,
        y,
        then,
        ..
    } = diamond();
    let i32t = m.int(32);
    // The entry reads (1, 1) for x: again in the entry it is x; in the
    // next block it is read again.
    let one = m.i32(1);
    let again = m.call(b, reads, vec![one, one]);
    m.call(b, writes, vec![again, y]);
    let after = m.call(b, reads, vec![one, one]);
    let twice = m.call(b, reads, vec![one, one]);
    let sum = m.bin(b, Bin::Add, after, twice);
    m.call(b, writes, vec![sum, sum]);
    let below = m.call(then, reads, vec![one, one]);
    m.call(then, writes, vec![below, below]);
    // A constant buffer cannot change: one load for the function.
    let cfty = m.func_ty(i32t, vec![i32t, i32t]);
    let cb = m.function(
        "dx.op.cbufferLoadLegacy.i32",
        cfty,
        Some(Attr::ReadOnly),
        false,
    );
    let top = m.call(b, cb, vec![one, one]);
    m.call(b, writes, vec![top, top]);
    let under = m.call(then, cb, vec![one, one]);
    m.call(then, writes, vec![under, under]);
    m.optimise(REUSE | LOADS);
    let stores = stores(&m, b);
    assert_eq!(stores[0], [x, y], "the second read is the first");
    let V::Inst(sum) = stores[1][0] else { panic!() };
    assert!(
        matches!(m.insts[sum as usize].op, Op::Bin(Bin::Add, a, z) if a == after && z == after),
        "read again after the store, once"
    );
    assert_eq!(stores[2], [top, top]);
    assert_eq!(
        super::tests::stores(&m, then),
        [vec![below, below], vec![top, top]]
    );
    m.write();
}

#[test]
fn a_join_of_one_value_and_two_equal_joins() {
    let Diamond {
        k: Kit { mut m, writes, .. },
        x,
        y,
        then,
        other,
        join,
        ..
    } = diamond();
    let i32t = m.int(32);
    let one = m.phi(join, i32t);
    m.set_phi(one, vec![(x, then), (x, other)]);
    let p = m.phi(join, i32t);
    m.set_phi(p, vec![(x, then), (y, other)]);
    let q = m.phi(join, i32t);
    m.set_phi(q, vec![(y, other), (x, then)]);
    m.call(join, writes, vec![one, p]);
    let sum = m.bin(join, Bin::Add, p, q);
    m.call(join, writes, vec![sum, q]);
    m.optimise(FOLD | REUSE);
    assert_eq!(
        m.blocks[join].phis,
        [match p {
            V::Inst(i) => i,
            _ => unreachable!(),
        }]
    );
    let stores = stores(&m, join);
    assert_eq!(stores[0], [x, p]);
    assert_eq!(stores[1][1], p);
    m.write();
}

// ---- the passes against an interpreter, on random programs ----

/// Runs `m` on `inputs`: the stores it makes, in order (and how it
/// ended). Reads a value before its definition ran: a panic.
fn run(m: &Module, inputs: &[u32]) -> Vec<(String, Vec<u64>)> {
    let mut vals: Vec<Option<u64>> = vec![None; m.insts.len()];
    let mut memory = [0u64; 16];
    let mut trace = Vec::new();
    let eval = |vals: &[Option<u64>], v: V| -> u64 {
        match v {
            V::Inst(i) => vals[i as usize].expect("a value defined before its use"),
            V::Const(c) => {
                match (&m.consts[c as usize].1, m.int_bits(m.consts[c as usize].0)) {
                    (Const::Int(x), Some(bits)) => *x as u64 & mask(bits),
                    (Const::Float(bits), _) => u64::from(*bits),
                    _ => 0,
                }
            }
            _ => panic!("a global or function as a value"),
        }
    };
    let (mut b, mut from) = (0usize, usize::MAX);
    for _ in 0..4000 {
        let blk = &m.blocks[b];
        // Joins take their values together, before any is assigned.
        let joined: Vec<(u32, u64)> = blk
            .phis
            .iter()
            .map(|&p| {
                let Op::Phi(incoming) = &m.insts[p as usize].op else {
                    panic!("a join")
                };
                let v = incoming
                    .iter()
                    .find(|x| x.1 == from)
                    .expect("a value for the edge taken");
                (p, eval(&vals, v.0))
            })
            .collect();
        for (p, x) in joined {
            vals[p as usize] = Some(x);
        }
        for &i in &blk.body {
            let inst = &m.insts[i as usize];
            let bits = m.int_bits(inst.ty);
            let float = |x: u64| f32::from_bits(x as u32);
            let r = match &inst.op {
                Op::Bin(op, x, y) => {
                    let (x, y) = (eval(&vals, *x), eval(&vals, *y));
                    match bits {
                        Some(bits) => {
                            let r = match op {
                                Bin::Add => x.wrapping_add(y),
                                Bin::Sub => x.wrapping_sub(y),
                                Bin::Mul => x.wrapping_mul(y),
                                Bin::And => x & y,
                                Bin::Or => x | y,
                                Bin::Xor => x ^ y,
                                Bin::Shl => x << y,
                                Bin::LShr => x >> y,
                                Bin::AShr => (signed(bits, x) >> y) as u64,
                                _ => panic!("no divisions here"),
                            };
                            r & mask(bits)
                        }
                        None => {
                            let (x, y) = (float(x), float(y));
                            let r = match op {
                                Bin::Add => x + y,
                                Bin::Sub => x - y,
                                _ => x * y,
                            };
                            u64::from(r.to_bits())
                        }
                    }
                }
                Op::Cmp(p, x, y) => {
                    let wide = m.int_bits(m.type_of(*x));
                    let (x, y) = (eval(&vals, *x), eval(&vals, *y));
                    let holds = match wide {
                        Some(bits) => {
                            let (sx, sy) = (signed(bits, x), signed(bits, y));
                            match *p {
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
                        }
                        None => {
                            let (x, y) = (float(x), float(y));
                            if x.is_nan() || y.is_nan() {
                                p & 8 != 0
                            } else {
                                (p & 1 != 0 && x == y)
                                    || (p & 2 != 0 && x > y)
                                    || (p & 4 != 0 && x < y)
                            }
                        }
                    };
                    u64::from(holds)
                }
                Op::Select(c, t, f) => {
                    if eval(&vals, *c) != 0 {
                        eval(&vals, *t)
                    } else {
                        eval(&vals, *f)
                    }
                }
                Op::Cast(op, x) => {
                    let from_bits = m.int_bits(m.type_of(*x));
                    let x = eval(&vals, *x);
                    match (op, from_bits, bits) {
                        (Cast::Bitcast, _, _) => x,
                        (Cast::ZExt, _, _) => x,
                        (Cast::SExt, Some(f), Some(t)) => signed(f, x) as u64 & mask(t),
                        (Cast::Trunc, _, Some(t)) => x & mask(t),
                        _ => panic!("a cast the generator does not make"),
                    }
                }
                Op::Call(f, args) => {
                    let a: Vec<u64> = args.iter().map(|&v| eval(&vals, v)).collect();
                    let name = m.funcs[*f as usize].name.as_str();
                    match name {
                        "dx.op.loadInput.i32" => {
                            u64::from(inputs[(a[0] ^ a[1]) as usize % inputs.len()])
                        }
                        "dx.op.binary.i32" => a[0].min(a[1]),
                        "dx.op.cbufferLoadLegacy.i32" => u64::from(
                            inputs[a[0] as usize % inputs.len()].rotate_left(a[1] as u32 & 31),
                        ),
                        "dx.op.bufferLoad.i32" => memory[(a[0] ^ a[1]) as usize % 16],
                        "dx.op.waveReadLaneFirst.i32" => a[0] ^ a[1],
                        _ => {
                            memory[a[0] as usize % 16] = a[1];
                            trace.push((name.to_owned(), a));
                            0
                        }
                    }
                }
                _ => panic!("an instruction the generator does not make"),
            };
            vals[i as usize] = Some(r);
        }
        from = b;
        b = match blk.term.expect("a terminator") {
            Term::Ret => {
                trace.push(("ret".into(), Vec::new()));
                return trace;
            }
            Term::Br(t) => t,
            Term::CondBr(c, t, f) => {
                if eval(&vals, c) != 0 {
                    t
                } else {
                    f
                }
            }
        };
    }
    trace.push(("still running".into(), Vec::new()));
    trace
}

/// A random structured program over a few registers, as the lowering
/// makes them: every register joined at every join, conditions tested
/// again behind their branch, values computed again.
struct Gen {
    k: Kit,
    rng: u64,
    regs: Vec<V>,
    conds: Vec<V>,
    cur: usize,
    input: V,
    table: V,
    wave: V,
    /// The operands of the block's last read (to read the place again,
    /// and to store to it).
    last: Option<(V, V)>,
}

impl Gen {
    fn next(&mut self, n: u64) -> u64 {
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 7;
        self.rng ^= self.rng << 17;
        (self.rng >> 11) % n
    }

    fn reg(&mut self) -> V {
        let n = self.next(self.regs.len() as u64) as usize;
        self.regs[n]
    }

    /// A register or a small constant.
    fn value(&mut self) -> V {
        match self.next(4) {
            0 => {
                let k = [0u32, 1, 2, 31, u32::MAX, 0x8000_0000, 7][self.next(7) as usize];
                self.k.m.i32(k)
            }
            _ => self.reg(),
        }
    }

    fn cond(&mut self) -> V {
        let c = self.cur;
        let made = match self.next(6) {
            0 if !self.conds.is_empty() => {
                let n = self.next(self.conds.len() as u64) as usize;
                return self.conds[n];
            }
            1 if self.conds.len() > 1 => {
                let (a, b) = (
                    self.next(self.conds.len() as u64),
                    self.next(self.conds.len() as u64),
                );
                let op = [Bin::And, Bin::Or, Bin::Xor][self.next(3) as usize];
                self.k
                    .m
                    .bin(c, op, self.conds[a as usize], self.conds[b as usize])
            }
            2 if !self.conds.is_empty() => {
                let n = self.next(self.conds.len() as u64) as usize;
                let t = self.k.m.bool(true);
                self.k.m.bin(c, Bin::Xor, self.conds[n], t)
            }
            _ => {
                let p = pred::EQ + self.next(10) as u8;
                let (x, y) = (self.reg(), self.value());
                self.k.m.cmp(c, p, x, y)
            }
        };
        self.conds.push(made);
        made
    }

    fn statement(&mut self) {
        let c = self.cur;
        let d = self.next(self.regs.len() as u64) as usize;
        let i32t = self.k.m.int(32);
        let f32t = self.k.m.float();
        let r = match self.next(14) {
            0..=3 => {
                let op = [Bin::Add, Bin::Sub, Bin::Mul, Bin::And, Bin::Or, Bin::Xor]
                    [self.next(6) as usize];
                let (x, y) = (self.value(), self.value());
                self.k.m.bin(c, op, x, y)
            }
            4 => {
                let op = [Bin::Shl, Bin::LShr, Bin::AShr][self.next(3) as usize];
                let x = self.value();
                let by = self.next(32) as u32;
                let by = self.k.m.i32(by);
                self.k.m.bin(c, op, x, by)
            }
            5 | 6 => {
                // A guarded write: the old value where the guard fails.
                let g = self.cond();
                let x = self.value();
                self.k.m.select(self.cur, g, x, self.regs[d])
            }
            7 => {
                let (x, y) = (self.value(), self.value());
                let f = [self.k.pure, self.input, self.table, self.wave][self.next(4) as usize];
                self.k.m.call(c, f, vec![x, y])
            }
            8 | 9 => {
                let again = self.next(2) == 0;
                let (x, y) = match self.last {
                    Some(last) if again => last,
                    _ => (self.value(), self.value()),
                };
                self.last = Some((x, y));
                self.k.m.call(c, self.k.reads, vec![x, y])
            }
            10 => {
                // A store, half the time to the place read last.
                let (mut x, y) = (self.value(), self.value());
                let there = self.next(2) == 0;
                if let Some((a, b)) = self.last
                    && there
                {
                    x = self.k.m.bin(c, Bin::Xor, a, b);
                }
                self.k.m.call(c, self.k.writes, vec![x, y]);
                return;
            }
            11 => {
                // Float arithmetic, read back as bits.
                let (x, y) = (self.value(), self.value());
                let (x, y) = (
                    self.k.m.cast(c, Cast::Bitcast, x, f32t),
                    self.k.m.cast(c, Cast::Bitcast, y, f32t),
                );
                let op = [Bin::Add, Bin::Sub, Bin::Mul][self.next(3) as usize];
                let f = self.k.m.bin(c, op, x, y);
                if self.next(2) == 0 {
                    let p = self.next(16) as u8;
                    let t = self.k.m.cmp(c, p, f, y);
                    self.conds.push(t);
                }
                self.k.m.cast(c, Cast::Bitcast, f, i32t)
            }
            12 => {
                let g = self.cond();
                self.k.m.cast(self.cur, Cast::ZExt, g, i32t)
            }
            _ => {
                let x = self.value();
                let f = self.k.m.cast(c, Cast::Bitcast, x, f32t);
                self.k.m.cast(c, Cast::Bitcast, f, i32t)
            }
        };
        self.regs[d] = r;
    }

    fn code(&mut self, depth: u32) {
        for _ in 0..1 + self.next(6) {
            match self.next(8) {
                0 | 1 if depth > 0 => self.branch(depth - 1),
                2 if depth > 0 => self.repeat(depth - 1),
                _ => self.statement(),
            }
        }
    }

    /// if / else, every register joined.
    fn branch(&mut self, depth: u32) {
        let c = self.cond();
        let i32t = self.k.m.int(32);
        let (then, other, join) = (
            self.k.m.new_block(),
            self.k.m.new_block(),
            self.k.m.new_block(),
        );
        self.k.m.terminate(self.cur, Term::CondBr(c, then, other));
        let (before, known) = (self.regs.clone(), self.conds.len());
        self.cur = then;
        self.last = None;
        self.code(depth);
        let (then_regs, then_end) = (std::mem::replace(&mut self.regs, before), self.cur);
        self.k.m.terminate(then_end, Term::Br(join));
        self.conds.truncate(known);
        self.cur = other;
        self.last = None;
        if self.next(3) != 0 {
            self.code(depth);
        }
        let other_end = self.cur;
        self.k.m.terminate(other_end, Term::Br(join));
        self.conds.truncate(known);
        for (r, &t) in then_regs.iter().enumerate() {
            let p = self.k.m.phi(join, i32t);
            self.k
                .m
                .set_phi(p, vec![(t, then_end), (self.regs[r], other_end)]);
            self.regs[r] = p;
        }
        self.cur = join;
        self.last = None;
    }

    /// A loop that runs at most a few times, every register joined at
    /// its head.
    fn repeat(&mut self, depth: u32) {
        let i32t = self.k.m.int(32);
        let (head, exit) = (self.k.m.new_block(), self.k.m.new_block());
        let before = self.cur;
        self.k.m.terminate(before, Term::Br(head));
        let entering = self.regs.clone();
        let joins: Vec<V> = (0..self.regs.len())
            .map(|_| self.k.m.phi(head, i32t))
            .collect();
        let count = self.k.m.phi(head, i32t);
        self.regs = joins.clone();
        let known = self.conds.len();
        self.cur = head;
        self.last = None;
        self.code(depth);
        let one = self.k.m.i32(1);
        let next = self.k.m.bin(self.cur, Bin::Add, count, one);
        let limit = 1 + self.next(3) as u32;
        let limit = self.k.m.i32(limit);
        let mut more = self.k.m.cmp(self.cur, pred::IULT, next, limit);
        if self.next(2) == 0 {
            let c = self.cond();
            more = self.k.m.bin(self.cur, Bin::And, more, c);
        }
        let latch = self.cur;
        self.k.m.terminate(latch, Term::CondBr(more, head, exit));
        for (r, &p) in joins.iter().enumerate() {
            self.k
                .m
                .set_phi(p, vec![(entering[r], before), (self.regs[r], latch)]);
        }
        let zero = self.k.m.i32(0);
        self.k.m.set_phi(count, vec![(zero, before), (next, latch)]);
        self.conds.truncate(known);
        self.cur = exit;
        self.last = None;
    }
}

fn random_program(seed: u64) -> Module {
    let mut k = kit();
    let i32t = k.m.int(32);
    let fty = k.m.func_ty(i32t, vec![i32t, i32t]);
    let input =
        k.m.function("dx.op.loadInput.i32", fty, Some(Attr::ReadNone), false);
    let table = k.m.function(
        "dx.op.cbufferLoadLegacy.i32",
        fty,
        Some(Attr::ReadOnly),
        false,
    );
    let wave = k.m.function(
        "dx.op.waveReadLaneFirst.i32",
        fty,
        Some(Attr::NoUnwind),
        false,
    );
    let b = k.b;
    let mut g = Gen {
        k,
        rng: seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1,
        regs: Vec::new(),
        conds: Vec::new(),
        cur: b,
        input,
        table,
        wave,
        last: None,
    };
    for r in 0..5 {
        let (x, y) = (g.k.m.i32(r), g.k.m.i32(r * 3));
        let v = g.k.m.call(b, input, vec![x, y]);
        g.regs.push(v);
    }
    g.code(3);
    g.code(2);
    // Every register is read at the end.
    for r in 0..g.regs.len() {
        let at = g.k.m.i32(r as u32);
        g.k.m.call(g.cur, g.k.writes, vec![at, g.regs[r]]);
    }
    g.k.m.terminate(g.cur, Term::Ret);
    g.k.m
}

#[test]
fn folds_nonzero_or_and_same_operand_float_guards() {
    let mut m = Module::default();
    let i32_t = m.int(32);
    let f32_t = m.float();
    let void = m.void();
    let ty_rd_i = m.func_ty(i32_t, vec![]);
    let ty_rd_f = m.func_ty(f32_t, vec![]);
    let ty_fmax = m.func_ty(f32_t, vec![i32_t, f32_t, f32_t]);
    let ty_wr_i = m.func_ty(void, vec![i32_t]);
    let ty_wr_f = m.func_ty(void, vec![f32_t]);
    let rd_i = m.function("rd_i", ty_rd_i, None, false);
    let rd_f = m.function("rd_f", ty_rd_f, None, false);
    let fmax = m.function("dx.op.binary.f32", ty_fmax, Some(Attr::ReadNone), false);
    let wr_i = m.function("wr_i", ty_wr_i, None, false);
    let wr_f = m.function("wr_f", ty_wr_f, None, false);
    let bb = m.new_block();
    let x = m.call(bb, rd_i, vec![]);
    let one = m.i32(1);
    let three = m.i32(3);
    let seven = m.i32(7);
    let nine = m.i32(9);
    let op_fmax = m.i32(35);
    let zero_i = m.i32(0);
    let nz = m.bin(bb, Bin::Or, x, one);
    let masked = m.bin(bb, Bin::And, nz, three);
    let eq0 = m.cmp(bb, pred::EQ, masked, zero_i);
    let sel_i = m.select(bb, eq0, seven, nine);
    m.call(bb, wr_i, vec![sel_i]);

    // Post-CSE `select((bitcast(f) & 0x7fffffff) == 0, f, FMax(f, f))` -> `FMax(f, f)`
    let f = m.call(bb, rd_f, vec![]);
    let zero_f = m.f32(0);
    let f_bits = m.cast(bb, Cast::Bitcast, f, i32_t);
    let mag_mask = m.i32(0x7FFF_FFFF);
    let f_mag = m.bin(bb, Bin::And, f_bits, mag_mask);
    let mag_eq0 = m.cmp(bb, pred::EQ, f_mag, zero_i);
    let fm = m.call(bb, fmax, vec![op_fmax, f, f]);
    let sel_max = m.select(bb, mag_eq0, f, fm);
    m.call(bb, wr_f, vec![sel_max]);

    // Post-CSE `select(f==0, +0.0, f*f)` -> `f*f`
    let f_eq0 = m.cmp(bb, pred::OEQ, f, zero_f);
    let sq = m.bin(bb, Bin::Mul, f, f);
    let sel_sq = m.select(bb, f_eq0, zero_f, sq);
    m.call(bb, wr_f, vec![sel_sq]);
    m.terminate(bb, Term::Ret);

    m.optimise(FOLD | DEAD);
    let selects = m.blocks[bb]
        .body
        .iter()
        .filter(|&&id| matches!(m.insts[id as usize].op, Op::Select(..)))
        .count();
    assert_eq!(selects, 0, "all three redundant selects should fold away");
}

#[test]
fn exact_f32_props_fold_safe_legacy_mul_and_keep_unsafe() {
    let mut m = Module::default();
    let i32_t = m.int(32);
    let f32_t = m.float();
    let void = m.void();
    let ty_rd_f = m.func_ty(f32_t, vec![]);
    let ty_unary = m.func_ty(f32_t, vec![i32_t, f32_t]);
    let ty_fmax = m.func_ty(f32_t, vec![i32_t, f32_t, f32_t]);
    let ty_wr_f = m.func_ty(void, vec![f32_t]);
    let ty_wr_i = m.func_ty(void, vec![i32_t]);
    let rd_f = m.function("rd_f", ty_rd_f, None, false);
    let unary = m.function("dx.op.unary.f32", ty_unary, Some(Attr::ReadNone), false);
    let fmax = m.function("dx.op.binary.f32", ty_fmax, Some(Attr::ReadNone), false);
    let wr_f = m.function("wr_f", ty_wr_f, None, false);
    let wr_i = m.function("wr_i", ty_wr_i, None, false);
    let bb = m.new_block();

    let make_legacy = |m: &mut Module, a: V, b: V| -> V {
        let z = m.f32(0);
        let az = m.cmp(bb, pred::OEQ, a, z);
        let bz = m.cmp(bb, pred::OEQ, b, z);
        let or = m.bin(bb, Bin::Or, az, bz);
        let mul = m.bin(bb, Bin::Mul, a, b);
        m.select(bb, or, z, mul)
    };

    let x = m.call(bb, rd_f, vec![]);
    let y = m.call(bb, rd_f, vec![]);
    let op_abs = m.i32(6);
    let op_sat = m.i32(7);
    let op_fmax = m.i32(35);
    let zero_i = m.i32(0);
    let mag_mask = m.i32(0x7FFF_FFFF);
    let k_neg2 = m.f32((-2.0f32).to_bits());
    let k_pos1 = m.f32(1.0f32.to_bits());
    let k_neg0 = m.f32(0x8000_0000);

    // 1. SAFE: `v_mad_legacy_f32(x, -2.0, 1.0)` — finite non-zero const factor + non-`-0.0` addend -> folds.
    let lm1 = make_legacy(&mut m, x, k_neg2);
    let mad_safe = m.bin(bb, Bin::Add, lm1, k_pos1);
    m.call(bb, wr_f, vec![mad_safe]);

    // 2. SAFE: `saturate(legacy_mul(x, -2.0))` -> folds.
    let lm2 = make_legacy(&mut m, x, k_neg2);
    let sat_safe = m.call(bb, unary, vec![op_sat, lm2]);
    m.call(bb, wr_f, vec![sat_safe]);

    // 3. SAFE: `max_min(abs(x), saturate(y))` — both F_NONNEG -> folds.
    let ax = m.call(bb, unary, vec![op_abs, x]);
    let sy = m.call(bb, unary, vec![op_sat, y]);
    let ia = m.cast(bb, Cast::Bitcast, ax, i32_t);
    let ib = m.cast(bb, Cast::Bitcast, sy, i32_t);
    let or_ab = m.bin(bb, Bin::Or, ia, ib);
    let mag = m.bin(bb, Bin::And, or_ab, mag_mask);
    let eq0 = m.cmp(bb, pred::EQ, mag, zero_i);
    let sign = m.bin(bb, Bin::And, ia, ib);
    let signed_z = m.cast(bb, Cast::Bitcast, sign, f32_t);
    let fm = m.call(bb, fmax, vec![op_fmax, ax, sy]);
    let sel_mm = m.select(bb, eq0, signed_z, fm);
    m.call(bb, wr_f, vec![sel_mm]);

    // 4. UNSAFE (must stay): `legacy_mul(x, -2.0) + (-0.0)` differs at `x = +0.0` (`+0.0` vs `-0.0`).
    let lm_unsafe1 = make_legacy(&mut m, x, k_neg2);
    let mad_unsafe = m.bin(bb, Bin::Add, lm_unsafe1, k_neg0);
    m.call(bb, wr_f, vec![mad_unsafe]);

    // 5. UNSAFE (must stay): `legacy_mul(x, y)` with unknown operands (`0 * Inf` / `0 * NaN`).
    let lm_unsafe2 = make_legacy(&mut m, x, y);
    m.call(bb, wr_f, vec![lm_unsafe2]);

    // 6. Single-use `bitcast(select(c, bitcast(x), bitcast(y)))` -> 1 select, 0 bitcasts;
    //    multi-use `bitcast(select(...))` must NOT duplicate the select.
    let cond = m.cmp(bb, pred::OLT, x, y);
    let bx = m.cast(bb, Cast::Bitcast, x, i32_t);
    let by = m.cast(bb, Cast::Bitcast, y, i32_t);
    let s_one = m.select(bb, cond, bx, by);
    let f_one = m.cast(bb, Cast::Bitcast, s_one, f32_t);
    m.call(bb, wr_f, vec![f_one]);
    let cond2 = m.cmp(bb, pred::OGT, x, y);
    let s_two = m.select(bb, cond2, bx, by);
    let f_two = m.cast(bb, Cast::Bitcast, s_two, f32_t);
    m.call(bb, wr_i, vec![s_two]);
    m.call(bb, wr_f, vec![f_two]);

    m.terminate(bb, Term::Ret);
    m.optimise(FOLD | REUSE | DEAD);
    let selects = m.blocks[bb]
        .body
        .iter()
        .filter(|&&id| matches!(m.insts[id as usize].op, Op::Select(..)))
        .count();
    // Kept: lm_unsafe1, lm_unsafe2, s_one (as f32), s_two (as i32, not duplicated) = 4 selects.
    assert_eq!(selects, 4, "safe legacy_mul/max_min must fold; unsafe & single/multi selects must stay exact");
}

#[test]
fn strip_zero_sign_fmad_cmp_cast_and_known_low_bits() {
    let mut m = Module::default();
    let i32_t = m.int(32);
    let f32_t = m.float();
    let void = m.void();
    let ty_rd_i = m.func_ty(i32_t, vec![]);
    let ty_rd_f = m.func_ty(f32_t, vec![]);
    let ty_unary = m.func_ty(f32_t, vec![i32_t, f32_t]);
    let ty_bin = m.func_ty(f32_t, vec![i32_t, f32_t, f32_t]);
    let ty_tert = m.func_ty(f32_t, vec![i32_t, f32_t, f32_t, f32_t]);
    let ty_wr_f = m.func_ty(void, vec![f32_t]);
    let ty_wr_i = m.func_ty(void, vec![i32_t]);
    let i1_t = m.int(1);
    let ty_wr_b = m.func_ty(void, vec![i1_t]);
    let rd_i = m.function("rd_i", ty_rd_i, None, false);
    let rd_f = m.function("rd_f", ty_rd_f, None, false);
    let unary = m.function("dx.op.unary.f32", ty_unary, Some(Attr::ReadNone), false);
    let bin = m.function("dx.op.binary.f32", ty_bin, Some(Attr::ReadNone), false);
    let tert = m.function("dx.op.tertiary.f32", ty_tert, Some(Attr::ReadNone), false);
    let wr_f = m.function("wr_f", ty_wr_f, None, false);
    let wr_i = m.function("wr_i", ty_wr_i, None, false);
    let wr_b = m.function("wr_b", ty_wr_b, None, false);
    let bb = m.new_block();

    // Check `known_low_bits` on `(dyn << 4) + 8`, `(dyn * 16) | 4`, `dyn & !15`.
    let dyn_i = m.call(bb, rd_i, vec![]);
    let c4 = m.i32(4);
    let c8 = m.i32(8);
    let c16 = m.i32(16);
    let mask16 = m.i32(!15u32);
    let shl4 = m.bin(bb, Bin::Shl, dyn_i, c4);
    let shl4_p8 = m.bin(bb, Bin::Add, shl4, c8);
    let mul16 = m.bin(bb, Bin::Mul, dyn_i, c16);
    let mul16_or4 = m.bin(bb, Bin::Or, mul16, c4);
    let aligned = m.bin(bb, Bin::And, dyn_i, mask16);
    assert_eq!(m.known_low_bits(shl4_p8, 8), (0xF, 8));
    assert_eq!(m.known_low_bits(mul16_or4, 8), (0xF, 4));
    assert_eq!(m.known_low_bits(aligned, 8), (0xF, 0));
    assert_eq!(m.known_low_bits(dyn_i, 8), (0, 0));

    let make_legacy = |m: &mut Module, a: V, b: V| -> V {
        let z = m.f32(0);
        let az = m.cmp(bb, pred::OEQ, a, z);
        let bz = m.cmp(bb, pred::OEQ, b, z);
        let or = m.bin(bb, Bin::Or, az, bz);
        let mul = m.bin(bb, Bin::Mul, a, b);
        m.select(bb, or, z, mul)
    };
    let make_max_min = |m: &mut Module, a: V, b: V| -> V {
        let op_fmax = m.i32(35);
        let zero_i = m.i32(0);
        let mag_mask = m.i32(0x7FFF_FFFF);
        let ia = m.cast(bb, Cast::Bitcast, a, i32_t);
        let ib = m.cast(bb, Cast::Bitcast, b, i32_t);
        let or_ab = m.bin(bb, Bin::Or, ia, ib);
        let mag = m.bin(bb, Bin::And, or_ab, mag_mask);
        let eq0 = m.cmp(bb, pred::EQ, mag, zero_i);
        let sign = m.bin(bb, Bin::And, ia, ib);
        let signed_z = m.cast(bb, Cast::Bitcast, sign, f32_t);
        let fm = m.call(bb, bin, vec![op_fmax, a, b]);
        m.select(bb, eq0, signed_z, fm)
    };

    let x = m.call(bb, rd_f, vec![]);
    let y = m.call(bb, rd_f, vec![]);
    let k_neg2 = m.f32((-2.0f32).to_bits());
    let k_pos1 = m.f32(1.0f32.to_bits());
    let k_neg0 = m.f32(0x8000_0000);
    let op_fmad = m.i32(46);
    let op_cos = m.i32(13);
    let op_exp = m.i32(21);
    let op_sqrt = m.i32(24);
    let op_rsqrt = m.i32(25);
    let op_sat = m.i32(7);
    let op_fmax = m.i32(35);

    // 1. SAFE: `FMad(legacy_mul(x, -2.0), y, 1.0)` -> strips `legacy_mul`.
    let lm1 = make_legacy(&mut m, x, k_neg2);
    let fmad1 = m.call(bb, tert, vec![op_fmad, lm1, y, k_pos1]);
    m.call(bb, wr_f, vec![fmad1]);

    // 2. SAFE: `FMad(x, x, max_min(x, y))` -> `x * x` cannot be `-0.0`, strips `max_min`.
    let mm1 = make_max_min(&mut m, x, y);
    let fmad2 = m.call(bb, tert, vec![op_fmad, x, x, mm1]);
    m.call(bb, wr_f, vec![fmad2]);

    // 3. SAFE: `fcmp olt(max_min(x, y), 1.0)` -> strips `max_min`.
    let mm2 = make_max_min(&mut m, x, y);
    let cmp1 = m.cmp(bb, pred::OLT, mm2, k_pos1);
    m.call(bb, wr_b, vec![cmp1]);

    // 4. SAFE: `fptosi(legacy_mul(x, -2.0))` -> strips `legacy_mul`.
    let lm2 = make_legacy(&mut m, x, k_neg2);
    let i1 = m.cast(bb, Cast::FpToSi, lm2, i32_t);
    m.call(bb, wr_i, vec![i1]);

    // 5. SAFE: `cos(max_min(x, y))` and `FMax(legacy_mul(x, -2.0), 1.0)` -> both strip.
    let mm3 = make_max_min(&mut m, x, y);
    let c_res = m.call(bb, unary, vec![op_cos, mm3]);
    m.call(bb, wr_f, vec![c_res]);
    let lm3 = make_legacy(&mut m, x, k_neg2);
    let fm_res = m.call(bb, bin, vec![op_fmax, lm3, k_pos1]);
    m.call(bb, wr_f, vec![fm_res]);

    // 6. SAFE: `legacy_mul(rsqrt(sat(x)), exp(sat(y)))` -> both `F_NONZERO` -> folds!
    let sx = m.call(bb, unary, vec![op_sat, x]);
    let sy = m.call(bb, unary, vec![op_sat, y]);
    let rsq = m.call(bb, unary, vec![op_rsqrt, sx]);
    let ex = m.call(bb, unary, vec![op_exp, sy]);
    let lm4 = make_legacy(&mut m, rsq, ex);
    m.call(bb, wr_f, vec![lm4]);

    // 7. UNSAFE (must stay): `sqrt(max_min(x, y))` (`sqrt(-0.0) = -0.0`) and `FMad(lm, y, -0.0)`.
    let mm_u = make_max_min(&mut m, x, y);
    let sq_u = m.call(bb, unary, vec![op_sqrt, mm_u]);
    m.call(bb, wr_f, vec![sq_u]);
    let lm_u = make_legacy(&mut m, x, k_neg2);
    let fmad_u = m.call(bb, tert, vec![op_fmad, lm_u, y, k_neg0]);
    m.call(bb, wr_f, vec![fmad_u]);

    // 8. SAFE deep tree: `saturate(max_min(max_min(max_min(x, y), x), y) + 0.0)`
    //    -> backward `zsign` collapses ALL 3 nested `max_min` guards!
    let d1 = make_max_min(&mut m, x, y);
    let d2 = make_max_min(&mut m, d1, x);
    let d3 = make_max_min(&mut m, d2, y);
    let d_add = m.bin(bb, Bin::Add, d3, y);
    let d_sat = m.call(bb, unary, vec![op_sat, d_add]);
    m.call(bb, wr_f, vec![d_sat]);

    // 9. Interaction check: `max_min(x, +0.0) + max_min(y, +0.0)` written directly
    //    to output (`zsign == true`): at most ONE operand may strip (leaving `(-0.0) + (+0.0) = +0.0`),
    //    never BOTH (which would yield `-0.0` at `x = -0.0, y = -0.0`).
    let k_pos0 = m.f32(0);
    let u_a = make_max_min(&mut m, x, k_pos0);
    let u_b = make_max_min(&mut m, y, k_pos0);
    let u_sum = m.bin(bb, Bin::Add, u_a, u_b);
    m.call(bb, wr_f, vec![u_sum]);

    m.terminate(bb, Term::Ret);
    m.optimise(FOLD | REUSE | DEAD);
    let selects = m.blocks[bb]
        .body
        .iter()
        .filter(|&&id| matches!(m.insts[id as usize].op, Op::Select(..)))
        .count();
    assert_eq!(selects, 3, "sq_u, fmad_u, and at least one side of Add(max_min, max_min) must remain");
}

#[test]
fn promote_float_phis_and_fixpoint_fprops() {
    let mut m = Module::default();
    let i32_t = m.int(32);
    let f32_t = m.float();
    let i1_t = m.int(1);
    let void = m.void();
    let ty_rd_f = m.func_ty(f32_t, vec![]);
    let ty_rd_b = m.func_ty(i1_t, vec![]);
    let ty_unary = m.func_ty(f32_t, vec![i32_t, f32_t]);
    let ty_wr_f = m.func_ty(void, vec![f32_t]);
    let ty_wr_i = m.func_ty(void, vec![i32_t]);
    let rd_f = m.function("rd_f", ty_rd_f, None, false);
    let rd_b = m.function("rd_b", ty_rd_b, None, false);
    let unary = m.function("dx.op.unary.f32", ty_unary, Some(Attr::ReadNone), false);
    let wr_f = m.function("wr_f", ty_wr_f, None, false);
    let wr_i = m.function("wr_i", ty_wr_i, None, false);

    let entry = m.new_block();
    let then_b = m.new_block();
    let else_b = m.new_block();
    let loop_b = m.new_block();
    let exit = m.new_block();

    let op_sat = m.i32(7);
    let half_bits = m.i32(0.5f32.to_bits());
    let x = m.call(entry, rd_f, vec![]);
    let c0 = m.call(entry, rd_b, vec![]);
    m.terminate(entry, Term::CondBr(c0, then_b, else_b));

    // Diamond producing an `i32` phi of exclusively bitcasted `f32` + const bits,
    // and a mixed int/float `i32` phi (used as integer) that must stay `i32`.
    let s1 = m.call(then_b, unary, vec![op_sat, x]);
    let b1 = m.cast(then_b, Cast::Bitcast, s1, i32_t);
    m.terminate(then_b, Term::Br(loop_b));
    m.terminate(else_b, Term::Br(loop_b));

    let p_flt = m.phi(loop_b, i32_t);
    let p_mix = m.phi(loop_b, i32_t);
    let f_cur = m.cast(loop_b, Cast::Bitcast, p_flt, f32_t);
    // Loop-carried `f32` bitcast phi: stays in [0, 1] (`F_NONNEG | F_FINITE | F_UNIT`),
    // so `saturate(f_cur * f_cur)` collapses completely via greatest-fixpoint `fprops`!
    let f_sq = m.bin(loop_b, Bin::Mul, f_cur, f_cur);
    let b_sq = m.cast(loop_b, Cast::Bitcast, f_sq, i32_t);
    m.set_phi(p_flt, vec![(b1, then_b), (half_bits, else_b), (b_sq, loop_b)]);
    m.set_phi(p_mix, vec![(b1, then_b), (half_bits, else_b), (b_sq, loop_b)]);
    let cont = m.call(loop_b, rd_b, vec![]);
    m.terminate(loop_b, Term::CondBr(cont, loop_b, exit));

    let f_out = m.cast(exit, Cast::Bitcast, p_flt, f32_t);
    let sat_redundant = m.call(exit, unary, vec![op_sat, f_out]);
    m.call(exit, wr_f, vec![sat_redundant]);
    m.call(exit, wr_i, vec![p_mix]);
    m.terminate(exit, Term::Ret);

    m.optimise(FOLD | REUSE | DEAD);
    let V::Inst(pf) = p_flt else { unreachable!() };
    let V::Inst(pm) = p_mix else { unreachable!() };
    assert_eq!(m.types[m.insts[pf as usize].ty.0 as usize], TypeDef::Float);
    // Semi-open float promotion also promotes `p_mix`: its two bitcasted
    // float inputs drop away and are replaced by one shared exit `f32 -> i32`
    // bitcast for `wr_i` (net -1 bitcast).
    assert_eq!(m.types[m.insts[pm as usize].ty.0 as usize], TypeDef::Float);
    // Redundant `saturate` in `exit` must be folded away (proving loop fixpoint `fprops`).
    let V::Func(unary_id) = unary else { unreachable!() };
    let exit_sat = m.blocks[exit].body.iter().any(|&id| {
        matches!(&m.insts[id as usize].op, Op::Call(f, _) if *f == unary_id)
    });
    assert!(!exit_sat, "promoted loop f32 phi must preserve [0,1] fixpoint fprops");
    let _ = m.write();
}

#[test]
fn finite_clamp_and_nan_guard_folds() {
    let mut m = Module::default();
    let i32_t = m.int(32);
    let f32_t = m.float();
    let i1_t = m.int(1);
    let void = m.void();
    let ty_rd_f = m.func_ty(f32_t, vec![]);
    let ty_unary = m.func_ty(f32_t, vec![i32_t, f32_t]);
    let ty_bin = m.func_ty(f32_t, vec![i32_t, f32_t, f32_t]);
    let ty_wr_f = m.func_ty(void, vec![f32_t]);
    let ty_wr_b = m.func_ty(void, vec![i1_t]);
    let rd_f = m.function("rd_f", ty_rd_f, None, false);
    let unary = m.function("dx.op.unary.f32", ty_unary, Some(Attr::ReadNone), false);
    let bin = m.function("dx.op.binary.f32", ty_bin, Some(Attr::ReadNone), false);
    let wr_f = m.function("wr_f", ty_wr_f, None, false);
    let wr_b = m.function("wr_b", ty_wr_b, None, false);
    let bb = m.new_block();

    let x = m.call(bb, rd_f, vec![]);
    let (op_fmax, op_fmin, op_sat) = (m.i32(35), m.i32(36), m.i32(7));
    let (k0, k_pos, k1, k10, k_neg2) = (
        m.f32(0.0f32.to_bits()),
        m.f32(0.25f32.to_bits()),
        m.f32(1.0f32.to_bits()),
        m.f32(10.0f32.to_bits()),
        m.f32((-2.0f32).to_bits()),
    );
    let mask_abs = m.i32(0x7FFF_FFFF);
    let inf_bits = m.i32(0x7F80_0000);

    // 1. Positive unit clamp `c = FMin(FMax(x, 0.25), 1.0)` is `F_NONNEG | F_FINITE | F_UNIT`:
    //    - `nan_guard` (`(bitcast(c) & 0x7fffffff) > 0x7f800000`) folds to `false`
    //    - `Saturate(c)`, `FMax(c, +0.0)`, `FMin(c, 1.0)`, `FMax(c, c)` all fold to `c`
    //    - `fcmp uno(c, c)` -> `false`
    let lo = m.call(bb, bin, vec![op_fmax, x, k_pos]);
    let cl = m.call(bb, bin, vec![op_fmin, lo, k1]);
    let cl_bits = m.cast(bb, Cast::Bitcast, cl, i32_t);
    let cl_abs = m.bin(bb, Bin::And, cl_bits, mask_abs);
    let cl_nan = m.cmp(bb, pred::IUGT, cl_abs, inf_bits);
    let cl_guarded = m.select(bb, cl_nan, k0, cl);
    let cl_sat = m.call(bb, unary, vec![op_sat, cl_guarded]);
    let cl_fmax0 = m.call(bb, bin, vec![op_fmax, cl_sat, k0]);
    let cl_fmin1 = m.call(bb, bin, vec![op_fmin, cl_fmax0, k1]);
    let cl_self = m.call(bb, bin, vec![op_fmax, cl_fmin1, cl_fmin1]);
    let cl_uno = m.cmp(bb, pred::UNO, cl_self, cl_self);
    m.call(bb, wr_f, vec![cl_self]);
    m.call(bb, wr_b, vec![cl_uno]);

    // 1b. Bare `[+0.0, 1.0]` clamp can still produce `-0.0` from `FMax(-0.0, +0.0)`,
    //     so its `nan_guard` and `FMin(_, 1.0)` fold, while `Saturate` must stay!
    let lo0 = m.call(bb, bin, vec![op_fmax, x, k0]);
    let cl0 = m.call(bb, bin, vec![op_fmin, lo0, k1]);
    let cl0_sat = m.call(bb, unary, vec![op_sat, cl0]);
    m.call(bb, wr_f, vec![cl0_sat]);

    // 2. Signed clamp `FMax(FMin(x, 10.0), -2.0)` is `F_FINITE | F_BOUNDED` (not `F_NONNEG`):
    //    `nan_guard` folds, so 0 selects remain for it.
    let s_hi = m.call(bb, bin, vec![op_fmin, x, k10]);
    let s_cl = m.call(bb, bin, vec![op_fmax, s_hi, k_neg2]);
    let s_bits = m.cast(bb, Cast::Bitcast, s_cl, i32_t);
    let s_abs = m.bin(bb, Bin::And, s_bits, mask_abs);
    let s_nan = m.cmp(bb, pred::IUGT, s_abs, inf_bits);
    let s_guarded = m.select(bb, s_nan, k0, s_cl);
    m.call(bb, wr_f, vec![s_guarded]);

    // 3. Unclamped `x` may be NaN: its `nan_guard` MUST remain.
    let x_bits = m.cast(bb, Cast::Bitcast, x, i32_t);
    let x_abs = m.bin(bb, Bin::And, x_bits, mask_abs);
    let x_nan = m.cmp(bb, pred::IUGT, x_abs, inf_bits);
    let x_guarded = m.select(bb, x_nan, k0, x);
    m.call(bb, wr_f, vec![x_guarded]);

    m.terminate(bb, Term::Ret);
    m.optimise(FOLD | REUSE | DEAD);
    let selects = m.blocks[bb]
        .body
        .iter()
        .filter(|&&id| matches!(m.insts[id as usize].op, Op::Select(..)))
        .count();
    let V::Func(unary_id) = unary else { unreachable!() };
    let V::Func(bin_id) = bin else { unreachable!() };
    let unary_calls = m.blocks[bb]
        .body
        .iter()
        .filter(|&&id| matches!(&m.insts[id as usize].op, Op::Call(f, _) if *f == unary_id))
        .count();
    let bin_calls = m.blocks[bb]
        .body
        .iter()
        .filter(|&&id| matches!(&m.insts[id as usize].op, Op::Call(f, _) if *f == bin_id))
        .count();
    assert_eq!(selects, 1, "only unclamped x's nan_guard select may remain");
    assert_eq!(unary_calls, 1, "[0.25,1] saturate folds; bare [0,1] saturate stays for -0.0");
    assert_eq!(bin_calls, 6, "only the three original FMax/FMin clamp pairs may remain");
    let _ = m.write();
}

#[test]
fn bool_select_xor_condbr_and_sample_zsign() {
    let mut m = Module::default();
    let i32_t = m.int(32);
    let f32_t = m.float();
    let i1_t = m.int(1);
    let void = m.void();
    let ty_rd_i = m.func_ty(i32_t, vec![]);
    let ty_rd_f = m.func_ty(f32_t, vec![]);
    let ty_rd_b = m.func_ty(i1_t, vec![]);
    let ty_bin = m.func_ty(f32_t, vec![i32_t, f32_t, f32_t]);
    let ty_sample = m.func_ty(f32_t, vec![i32_t, f32_t, f32_t]);
    let ty_wr_i = m.func_ty(void, vec![i32_t]);
    let ty_wr_f = m.func_ty(void, vec![f32_t]);
    let ty_wr_b = m.func_ty(void, vec![i1_t]);
    let rd_i = m.function("rd_i", ty_rd_i, None, false);
    let rd_f = m.function("rd_f", ty_rd_f, None, false);
    let rd_b = m.function("rd_b", ty_rd_b, None, false);
    let bin = m.function("dx.op.binary.f32", ty_bin, Some(Attr::ReadNone), false);
    let sample = m.function(
        "dx.op.sampleLevel.f32",
        ty_sample,
        Some(Attr::ReadOnly),
        false,
    );
    let wr_i = m.function("wr_i", ty_wr_i, None, false);
    let wr_f = m.function("wr_f", ty_wr_f, None, false);
    let wr_b = m.function("wr_b", ty_wr_b, None, false);

    let entry = m.new_block();
    let b_true = m.new_block();
    let b_false = m.new_block();

    let (yes, no) = (m.bool(true), m.bool(false));
    let c = m.call(entry, rd_b, vec![]);
    let d = m.call(entry, rd_b, vec![]);
    let a = m.call(entry, rd_i, vec![]);
    let b = m.call(entry, rd_i, vec![]);
    let e = m.call(entry, rd_i, vec![]);

    // 1. `select(!c, a, select(c, e, b))` -> flips `!c`, collapses inner select -> `select(c, b, a)`.
    let nc = m.bin(entry, Bin::Xor, c, yes);
    let inner = m.select(entry, c, e, b);
    let outer = m.select(entry, nc, a, inner);
    m.call(entry, wr_i, vec![outer]);

    // 2. `i1` selects: `select(c, false, true)` -> `xor(c, true)`, `select(c, true, d)` -> `or`,
    //    `select(c, d, false)` -> `and`, and `xor(xor(c, true), true)` -> `c`.
    let s_not = m.select(entry, c, no, yes);
    let double_not = m.bin(entry, Bin::Xor, s_not, yes);
    let s_or = m.select(entry, c, yes, d);
    let s_and = m.select(entry, c, d, no);
    m.call(entry, wr_b, vec![double_not]);
    m.call(entry, wr_b, vec![s_or]);
    m.call(entry, wr_b, vec![s_and]);

    // 3. `dx.op.sampleLevel` ignores zero-sign, so `max_min` guard on its UV strips!
    let fx = m.call(entry, rd_f, vec![]);
    let fy = m.call(entry, rd_f, vec![]);
    let ia = m.cast(entry, Cast::Bitcast, fx, i32_t);
    let ib = m.cast(entry, Cast::Bitcast, fy, i32_t);
    let or_ab = m.bin(entry, Bin::Or, ia, ib);
    let mag_mask = m.i32(0x7FFF_FFFF);
    let zero_i = m.i32(0);
    let op_fmax = m.i32(35);
    let op_sample = m.i32(62);
    let mag = m.bin(entry, Bin::And, or_ab, mag_mask);
    let eq0 = m.cmp(entry, pred::EQ, mag, zero_i);
    let sign = m.bin(entry, Bin::And, ia, ib);
    let sz = m.cast(entry, Cast::Bitcast, sign, f32_t);
    let fm = m.call(entry, bin, vec![op_fmax, fx, fy]);
    let mm = m.select(entry, eq0, sz, fm);
    let sampled = m.call(entry, sample, vec![op_sample, mm, fy]);
    m.call(entry, wr_f, vec![sampled]);

    // 4. Single-use `CondBr(!d, b_true, b_false)` flips to `CondBr(d, b_false, b_true)`.
    let nd = m.bin(entry, Bin::Xor, d, yes);
    m.terminate(entry, Term::CondBr(nd, b_true, b_false));
    m.call(b_true, wr_i, vec![a]);
    m.terminate(b_true, Term::Ret);
    m.call(b_false, wr_i, vec![b]);
    m.terminate(b_false, Term::Ret);

    m.optimise(ALL);
    // Only the 1 collapsed `select(c, b, a)` should remain in `entry`.
    let entry_selects = m.blocks[entry]
        .body
        .iter()
        .filter(|&&id| matches!(m.insts[id as usize].op, Op::Select(..)))
        .count();
    assert_eq!(entry_selects, 1, "i1 selects, inner select, and sample max_min must collapse");
    assert!(
        matches!(m.blocks[entry].term, Some(Term::CondBr(c_got, t_got, f_got)) if c_got == d && t_got == b_false && f_got == b_true),
        "single-use negated CondBr must flip"
    );
    let _ = m.write();
}

#[test]
fn non_aliasing_loads_split() {
    let mut m = Module::default();
    let i32_t = m.int(32);
    let i8_t = m.int(8);
    let void = m.void();
    let arr_t = m.array(4, i32_t);
    let lds = m.global("lds", arr_t, 3);
    let ty_raw_load = m.func_ty(i32_t, vec![i32_t, i32_t]);
    let ty_raw_store = m.func_ty(void, vec![i32_t, i32_t]);
    let ty_out_store = m.func_ty(void, vec![i32_t, i32_t, i32_t, i8_t, i32_t, i32_t]);
    let ty_wave_all = m.func_ty(i32_t, vec![i32_t, i32_t]);
    let ty_discard = m.func_ty(void, vec![i32_t]);
    let ty_barrier = m.func_ty(void, vec![i32_t, i32_t]);
    let ty_wr = m.func_ty(void, vec![i32_t]);
    let raw_load = m.function(
        "dx.op.rawBufferLoad.i32",
        ty_raw_load,
        Some(Attr::ReadOnly),
        false,
    );
    let raw_store = m.function("dx.op.rawBufferStore.i32", ty_raw_store, None, false);
    let out_store = m.function("dx.op.storeVertexOutput.i32", ty_out_store, None, false);
    let wave_all = m.function("dx.op.waveActiveAllEqual.i32", ty_wave_all, None, false);
    let discard = m.function("dx.op.discard", ty_discard, None, false);
    let barrier = m.function("dx.op.barrier", ty_barrier, None, false);
    let wr = m.function("wr", ty_wr, None, false);

    let bb = m.new_block();
    let (z, one, c8) = (m.i32(0), m.i32(1), m.i8(0));
    let ptr = m.element(bb, lds, z);
    let ptr2 = m.element(bb, lds, one);

    // Global load reused across LDS store and `storeVertexOutput`, invalidated by `rawBufferStore`.
    let g1 = m.call(bb, raw_load, vec![z, z]);
    m.store(bb, ptr, g1);
    m.call(bb, out_store, vec![z, z, z, c8, g1, z]);
    let g2 = m.call(bb, raw_load, vec![z, z]); // deduped with g1!
    m.call(bb, raw_store, vec![z, g2]);
    let g3 = m.call(bb, raw_load, vec![z, z]); // NOT deduped (after rawBufferStore)!

    // LDS load reused across `rawBufferStore`, invalidated by `barrier`.
    let l1 = m.load(bb, ptr2);
    m.call(bb, raw_store, vec![one, l1]);
    let l2 = m.load(bb, ptr2); // deduped with l1!
    m.call(bb, barrier, vec![z, one]);
    let l3 = m.load(bb, ptr2); // NOT deduped (after barrier)!

    // Wave op reused across LDS/global stores, invalidated by `discard`.
    let w1 = m.call(bb, wave_all, vec![z, g3]);
    m.store(bb, ptr, w1);
    let w2 = m.call(bb, wave_all, vec![z, g3]); // deduped with w1!
    m.call(bb, discard, vec![z]);
    let w3 = m.call(bb, wave_all, vec![z, g3]); // NOT deduped (after discard)!

    let s1 = m.bin(bb, Bin::Add, g2, g3);
    let s2 = m.bin(bb, Bin::Add, l2, l3);
    let s3 = m.bin(bb, Bin::Add, w2, w3);
    let s4 = m.bin(bb, Bin::Add, s1, s2);
    let s5 = m.bin(bb, Bin::Add, s4, s3);
    m.call(bb, wr, vec![s5]);
    m.terminate(bb, Term::Ret);

    m.optimise(LOADS | DEAD);
    let count = |pred_fn: &dyn Fn(&Op) -> bool| {
        m.blocks[bb]
            .body
            .iter()
            .filter(|&&id| pred_fn(&m.insts[id as usize].op))
            .count()
    };
    let V::Func(raw_load_id) = raw_load else { unreachable!() };
    let V::Func(wave_all_id) = wave_all else { unreachable!() };
    assert_eq!(count(&|op| matches!(op, Op::Call(f, _) if *f == raw_load_id)), 2);
    assert_eq!(count(&|op| matches!(op, Op::Load(_))), 2);
    assert_eq!(count(&|op| matches!(op, Op::Call(f, _) if *f == wave_all_id)), 2);
    let _ = m.write();
}

#[test]
fn saturate_and_fabs_never_leak_neg_zero_across_max_min_strip() {
    let mut m = Module::default();
    let i32_t = m.int(32);
    let f32_t = m.float();
    let void = m.void();
    let ty_rd_f = m.func_ty(f32_t, vec![]);
    let ty_unary = m.func_ty(f32_t, vec![i32_t, f32_t]);
    let ty_bin = m.func_ty(f32_t, vec![i32_t, f32_t, f32_t]);
    let ty_wr_i = m.func_ty(void, vec![i32_t]);
    let ty_wr_f = m.func_ty(void, vec![f32_t]);
    let rd_f = m.function("rd_f", ty_rd_f, None, false);
    let unary = m.function("dx.op.unary.f32", ty_unary, Some(Attr::ReadNone), false);
    let bin = m.function("dx.op.binary.f32", ty_bin, Some(Attr::ReadNone), false);
    let wr_i = m.function("wr_i", ty_wr_i, None, false);
    let wr_f = m.function("wr_f", ty_wr_f, None, false);
    let bb = m.new_block();

    let (op_abs, op_sat, op_cos, op_fmax) = (m.i32(6), m.i32(7), m.i32(13), m.i32(35));
    let k0 = m.f32(0.0f32.to_bits());
    let zero_i = m.i32(0);
    let mag_mask = m.i32(0x7FFF_FFFF);
    let raw = m.call(bb, rd_f, vec![]);
    // `a_unit = cos(raw)` is `F_FINITE | F_BOUNDED | F_UNIT` (can be negative or `-0.0`
    // if we negate `sat(raw)`). Use `a_unit = -0.0 - saturate(raw)` so `a_unit` is
    // `F_FINITE | F_BOUNDED | F_UNIT` and takes `-0.0` when `raw <= 0.0`!
    let sat_raw = m.call(bb, unary, vec![op_sat, raw]);
    let k_neg0 = m.f32(0x8000_0000);
    let a_unit = m.bin(bb, Bin::Sub, k_neg0, sat_raw);

    let make_max_min = |m: &mut Module, a: V, b: V| -> V {
        let ia = m.cast(bb, Cast::Bitcast, a, i32_t);
        let ib = m.cast(bb, Cast::Bitcast, b, i32_t);
        let or_ab = m.bin(bb, Bin::Or, ia, ib);
        let mag = m.bin(bb, Bin::And, or_ab, mag_mask);
        let eq0 = m.cmp(bb, pred::EQ, mag, zero_i);
        let sign = m.bin(bb, Bin::And, ia, ib);
        let sz = m.cast(bb, Cast::Bitcast, sign, f32_t);
        let fm = m.call(bb, bin, vec![op_fmax, a, b]);
        m.select(bb, eq0, sz, fm)
    };

    // 1. `bitcast(Saturate(max_min(true, a_unit, +0.0)))` (`zsign` true on `Saturate`):
    //    `max_min` strips to bare `FMax(a_unit, +0.0)`, so `Saturate` MUST stay to clamp
    //    `-0.0 -> +0.0`!
    let mm1 = make_max_min(&mut m, a_unit, k0);
    let s1 = m.call(bb, unary, vec![op_sat, mm1]);
    let b1 = m.cast(bb, Cast::Bitcast, s1, i32_t);
    m.call(bb, wr_i, vec![b1]);

    // 2. `bitcast(FAbs(max_min(true, a_unit, +0.0)))` (`zsign` true on `FAbs`):
    //    `max_min` strips to bare `FMax(a_unit, +0.0)`, so `FAbs` MUST stay!
    let mm2 = make_max_min(&mut m, a_unit, k0);
    let a2 = m.call(bb, unary, vec![op_abs, mm2]);
    let b2 = m.cast(bb, Cast::Bitcast, a2, i32_t);
    m.call(bb, wr_i, vec![b2]);

    // 3. `cos(Saturate(max_min(true, a_unit, +0.0)))` (`zsign` false on `Saturate`):
    //    both `max_min` AND `Saturate` safely collapse, leaving only `cos(FMax(a_unit, +0.0))`!
    let mm3 = make_max_min(&mut m, a_unit, k0);
    let s3 = m.call(bb, unary, vec![op_sat, mm3]);
    let c3 = m.call(bb, unary, vec![op_cos, s3]);
    m.call(bb, wr_f, vec![c3]);

    m.terminate(bb, Term::Ret);
    m.optimise(FOLD | REUSE | DEAD);

    let V::Func(unary_id) = unary else { unreachable!() };
    let count_unary = |code: u64| {
        m.blocks[bb]
            .body
            .iter()
            .filter(|&&id| {
                matches!(&m.insts[id as usize].op, Op::Call(f, args)
                    if *f == unary_id && m.int_k(args[0]) == Some((32, code)))
            })
            .count()
    };
    let selects = m.blocks[bb]
        .body
        .iter()
        .filter(|&&id| matches!(m.insts[id as usize].op, Op::Select(..)))
        .count();
    assert_eq!(selects, 0, "all three max_min guards strip under Saturate/FAbs");
    // `sat_raw` + `s1` remain (2); `s3` folds away because `cos` ignores zero-sign!
    assert_eq!(count_unary(7), 2, "zsign-sensitive Saturate must remain; zsign-dead one folds");
    assert_eq!(count_unary(6), 1, "zsign-sensitive FAbs must remain after max_min strips");
    let _ = m.write();
}

#[test]
fn promote_float_selects_and_i32_select_fprops() {
    let mut m = Module::default();
    let i32_t = m.int(32);
    let f32_t = m.float();
    let i1_t = m.int(1);
    let void = m.void();
    let ty_rd_f = m.func_ty(f32_t, vec![]);
    let ty_rd_b = m.func_ty(i1_t, vec![]);
    let ty_unary = m.func_ty(f32_t, vec![i32_t, f32_t]);
    let ty_bin = m.func_ty(f32_t, vec![i32_t, f32_t, f32_t]);
    let ty_wr_f = m.func_ty(void, vec![f32_t]);
    let ty_wr_i = m.func_ty(void, vec![i32_t]);
    let rd_f = m.function("rd_f", ty_rd_f, None, false);
    let rd_b = m.function("rd_b", ty_rd_b, None, false);
    let unary = m.function("dx.op.unary.f32", ty_unary, Some(Attr::ReadNone), false);
    let bin = m.function("dx.op.binary.f32", ty_bin, Some(Attr::ReadNone), false);
    let wr_f = m.function("wr_f", ty_wr_f, None, false);
    let wr_i = m.function("wr_i", ty_wr_i, None, false);

    let entry = m.new_block();
    let loop_b = m.new_block();
    let exit = m.new_block();
    let x = m.call(entry, rd_f, vec![]);
    let c = m.call(entry, rd_b, vec![]);
    let (op_sat, op_fmax, op_fmin) = (m.i32(7), m.i32(35), m.i32(36));
    let k_q = m.f32(0.25f32.to_bits());
    let k_1 = m.f32(1.0f32.to_bits());
    let k_half = m.i32(0.5f32.to_bits());
    let lo = m.call(entry, bin, vec![op_fmax, x, k_q]);
    let cl = m.call(entry, bin, vec![op_fmin, lo, k_1]);
    let cl_i = m.cast(entry, Cast::Bitcast, cl, i32_t);

    // 1. Multi-use float-only `i32` select feeding a loop `i32` phi:
    //    joint fixed-point must promote BOTH select and phi to `f32`.
    let sel_flt = m.select(entry, c, cl_i, k_half);
    // 2. Mixed-use `i32` select (used as raw `i32` AND `bitcast(_, f32)`):
    //    must stay `i32`, while `i32_as_f32_prop` still folds `saturate(bitcast(sel_mix))`!
    let sel_mix = m.select(entry, c, cl_i, k_half);
    m.terminate(entry, Term::Br(loop_b));

    let phi_f = m.phi(loop_b, i32_t);
    let f_cur = m.cast(loop_b, Cast::Bitcast, phi_f, f32_t);
    let f_sq = m.bin(loop_b, Bin::Mul, f_cur, f_cur);
    let b_sq = m.cast(loop_b, Cast::Bitcast, f_sq, i32_t);
    m.set_phi(phi_f, vec![(sel_flt, entry), (b_sq, loop_b)]);
    let cont = m.call(loop_b, rd_b, vec![]);
    m.terminate(loop_b, Term::CondBr(cont, loop_b, exit));

    let f_from_sel = m.cast(exit, Cast::Bitcast, sel_flt, f32_t);
    let f_from_phi = m.cast(exit, Cast::Bitcast, phi_f, f32_t);
    let f_from_mix = m.cast(exit, Cast::Bitcast, sel_mix, f32_t);
    let sat_mix = m.call(exit, unary, vec![op_sat, f_from_mix]);
    let sum = m.bin(exit, Bin::Add, f_from_sel, f_from_phi);
    m.call(exit, wr_f, vec![sum]);
    m.call(exit, wr_f, vec![sat_mix]);
    m.call(exit, wr_i, vec![sel_mix]);
    m.terminate(exit, Term::Ret);

    m.optimise(FOLD | REUSE | DEAD);
    let V::Inst(sf) = sel_flt else { unreachable!() };
    let V::Inst(sm) = sel_mix else { unreachable!() };
    let V::Inst(pf) = phi_f else { unreachable!() };
    assert_eq!(m.types[m.insts[sf as usize].ty.0 as usize], TypeDef::Float);
    assert_eq!(m.types[m.insts[pf as usize].ty.0 as usize], TypeDef::Float);
    // Semi-open float promotion promotes `sel_mix` (replacing both its input
    // and `-> f32` user bitcasts with a single shared `-> i32` cast for `wr_i`).
    assert_eq!(m.types[m.insts[sm as usize].ty.0 as usize], TypeDef::Float);
    let V::Func(unary_id) = unary else { unreachable!() };
    let any_sat = m.blocks[exit].body.iter().any(|&id| {
        matches!(&m.insts[id as usize].op, Op::Call(f, _) if *f == unary_id)
    });
    assert!(!any_sat, "promoted select must fold Saturate on mixed-use select");
    let _ = m.write();
}

#[test]
fn semi_open_float_promotion_and_select_implication_fold() {
    let mut m = Module::default();
    let i32_t = m.int(32);
    let f32_t = m.float();
    let i1_t = m.int(1);
    let void = m.void();
    let ty_rd_i = m.func_ty(i32_t, vec![]);
    let ty_rd_f = m.func_ty(f32_t, vec![]);
    let ty_rd_b = m.func_ty(i1_t, vec![]);
    let ty_wr_f = m.func_ty(void, vec![f32_t]);
    let ty_wr_i = m.func_ty(void, vec![i32_t]);
    let rd_i = m.function("rd_i", ty_rd_i, None, false);
    let rd_f = m.function("rd_f", ty_rd_f, None, false);
    let rd_b = m.function("rd_b", ty_rd_b, None, false);
    let wr_f = m.function("wr_f", ty_wr_f, None, false);
    let wr_i = m.function("wr_i", ty_wr_i, None, false);

    let entry = m.new_block();
    let raw_i = m.call(entry, rd_i, vec![]);
    let f1 = m.call(entry, rd_f, vec![]);
    let f2 = m.call(entry, rd_f, vec![]);
    let e1 = m.call(entry, rd_b, vec![]);
    let p = m.call(entry, rd_b, vec![]);
    let e2 = m.bin(entry, Bin::And, e1, p);
    let k_true = m.bool(true);
    let not_p = m.bin(entry, Bin::Xor, p, k_true);
    let e3 = m.bin(entry, Bin::And, e1, not_p);

    // 1. Semi-open float select chain starting at raw `i32` and ending at
    //    both `bitcast(-> f32)` and a raw `i32` consumer (`& 0x7FFF_FFFF`).
    let bf1 = m.cast(entry, Cast::Bitcast, f1, i32_t);
    let bf2 = m.cast(entry, Cast::Bitcast, f2, i32_t);
    let s1 = m.select(entry, e2, bf1, raw_i);
    let s2 = m.select(entry, e3, bf2, s1);
    let s3 = m.select(entry, e1, bf2, s1); // `e2 => e1`, so `s1` in false arm collapses to `raw_i`!
    let f_s2 = m.cast(entry, Cast::Bitcast, s2, f32_t);
    let f_s3 = m.cast(entry, Cast::Bitcast, s3, f32_t);
    let k_abs = m.i32(0x7FFF_FFFF);
    let abs_i = m.bin(entry, Bin::And, s2, k_abs);
    // 2. Pure integer select (with 2 raw `i32` inputs and 1 raw `i32` use) must stay `i32`.
    let raw_i2 = m.call(entry, rd_i, vec![]);
    let pure_i = m.select(entry, p, raw_i, raw_i2);
    // 3. Disjoint select in true arm: `select(e2, select(e3, f1, f2), f1)` -> `select(e2, f2, f1)`.
    let dis_inner = m.select(entry, e3, f1, f2);
    let dis_outer = m.select(entry, e2, dis_inner, f1);

    m.call(entry, wr_f, vec![f_s2]);
    m.call(entry, wr_f, vec![f_s3]);
    m.call(entry, wr_f, vec![dis_outer]);
    m.call(entry, wr_i, vec![abs_i]);
    m.call(entry, wr_i, vec![pure_i]);
    m.terminate(entry, Term::Ret);

    m.optimise(FOLD | REUSE | DEAD);
    let V::Inst(s2_id) = s2 else { unreachable!() };
    let V::Inst(s3_id) = s3 else { unreachable!() };
    let V::Inst(pi_id) = pure_i else { unreachable!() };
    let V::Inst(do_id) = dis_outer else { unreachable!() };
    assert_eq!(m.types[m.insts[s2_id as usize].ty.0 as usize], TypeDef::Float);
    assert_eq!(m.types[m.insts[s3_id as usize].ty.0 as usize], TypeDef::Float);
    assert_eq!(m.types[m.insts[pi_id as usize].ty.0 as usize], TypeDef::Int(32));
    // `s3`'s false arm must have bypassed `s1` directly to the boundary bitcast of `raw_i`.
    assert!(matches!(m.insts[s3_id as usize].op, Op::Select(c, t, f) if c == e1 && t == f2 && f != s1));
    // `dis_outer`'s true arm must have bypassed `dis_inner` directly to `f2`.
    assert!(matches!(m.insts[do_id as usize].op, Op::Select(c, t, f) if c == e2 && t == f2 && f == f1));
    let _ = m.write();
}

#[test]
fn legacy_mul_one_finite_exact_folds() {
    let mut m = Module::default();
    let i32_t = m.int(32);
    let f32_t = m.float();
    let void = m.void();
    let ty_rd_f = m.func_ty(f32_t, vec![]);
    let ty_unary = m.func_ty(f32_t, vec![i32_t, f32_t]);
    let ty_bin = m.func_ty(f32_t, vec![i32_t, f32_t, f32_t]);
    let ty_wr_f = m.func_ty(void, vec![f32_t]);
    let rd_f = m.function("rd_f", ty_rd_f, None, false);
    let unary = m.function("dx.op.unary.f32", ty_unary, Some(Attr::ReadNone), false);
    let bin = m.function("dx.op.binary.f32", ty_bin, Some(Attr::ReadNone), false);
    let wr_f = m.function("wr_f", ty_wr_f, None, false);
    let bb = m.new_block();

    let x = m.call(bb, rd_f, vec![]);
    let y = m.call(bb, rd_f, vec![]);
    let (op_cos, op_fmax, op_fmin) = (m.i32(13), m.i32(35), m.i32(36));
    let (k0, k_neg1, k_pos1) = (
        m.f32(0.0f32.to_bits()),
        m.f32((-1.0f32).to_bits()),
        m.f32(1.0f32.to_bits()),
    );
    // `fin_a` is finite in `[-1.0, 1.0]` (`F_FINITE`, NOT nonneg).
    let lo_a = m.call(bb, bin, vec![op_fmax, x, k_neg1]);
    let fin_a = m.call(bb, bin, vec![op_fmin, lo_a, k_pos1]);

    let make_legacy = |m: &mut Module, a: V, b: V| {
        let za = m.cmp(bb, pred::OEQ, a, k0);
        let zb = m.cmp(bb, pred::OEQ, b, k0);
        let z = m.bin(bb, Bin::Or, za, zb);
        let prod = m.bin(bb, Bin::Mul, a, b);
        m.select(bb, z, k0, prod)
    };

    // 1. `zsign`-dead (`cos`): `fin_a` is `F_FINITE`, `y` unknown -> `or(fin_a==0, y==0)` drops `y==0` arm!
    let lm_dead = make_legacy(&mut m, fin_a, y);
    let c1 = m.call(bb, unary, vec![op_cos, lm_dead]);
    m.call(bb, wr_f, vec![c1]);

    // 2. `zsign`-live (`wr_f` directly): `fin_a` can be negative (`-0.0`), so `or(fin_a==0, y==0)` MUST stay!
    let lm_live = make_legacy(&mut m, fin_a, y);
    m.call(bb, wr_f, vec![lm_live]);

    // 3. Single-arm `select(y == 0, +0.0, fin_a * y)` under `cos` (`zsign`-dead):
    //    because `fin_a` is `F_FINITE`, `y == 0` guard folds completely to `fin_a * y`!
    let zy = m.cmp(bb, pred::OEQ, y, k0);
    let prod3 = m.bin(bb, Bin::Mul, fin_a, y);
    let lm_single = m.select(bb, zy, k0, prod3);
    let c3 = m.call(bb, unary, vec![op_cos, lm_single]);
    m.call(bb, wr_f, vec![c3]);

    m.terminate(bb, Term::Ret);
    m.optimise(FOLD | REUSE | DEAD);

    let ors = m.blocks[bb]
        .body
        .iter()
        .filter(|&&id| matches!(m.insts[id as usize].op, Op::Bin(Bin::Or, ..)))
        .count();
    let selects = m.blocks[bb]
        .body
        .iter()
        .filter(|&&id| matches!(m.insts[id as usize].op, Op::Select(..)))
        .count();
    assert_eq!(ors, 1, "zsign-dead 1-finite legacy_mul must drop redundant y==0 Or; zsign-live keeps it");
    assert_eq!(selects, 2, "single-arm 1-finite legacy_mul under zsign-dead must collapse completely");
    let _ = m.write();
}

#[test]
fn legacy_mul_fmin_fabs_guard_folds_when_finite() {
    let mut m = Module::default();
    let i32_t = m.int(32);
    let f32_t = m.float();
    let void = m.void();
    let ty_rd_f = m.func_ty(f32_t, vec![]);
    let ty_unary = m.func_ty(f32_t, vec![i32_t, f32_t]);
    let ty_bin = m.func_ty(f32_t, vec![i32_t, f32_t, f32_t]);
    let ty_wr_f = m.func_ty(void, vec![f32_t]);
    let rd_f = m.function("rd_f", ty_rd_f, None, false);
    let unary = m.function("dx.op.unary.f32", ty_unary, Some(Attr::ReadNone), false);
    let bin = m.function("dx.op.binary.f32", ty_bin, Some(Attr::ReadNone), false);
    let wr_f = m.function("wr_f", ty_wr_f, None, false);
    let bb = m.new_block();

    let x = m.call(bb, rd_f, vec![]);
    let y = m.call(bb, rd_f, vec![]);
    let (op_fabs, op_sat, op_cos, op_fmax, op_fmin) = (m.i32(6), m.i32(7), m.i32(13), m.i32(35), m.i32(36));
    let (k0, k_neg1, k_pos1) = (
        m.f32(0.0f32.to_bits()),
        m.f32((-1.0f32).to_bits()),
        m.f32(1.0f32.to_bits()),
    );
    let sat_a = m.call(bb, unary, vec![op_sat, x]); // F_FINITE | F_NONNEG
    let sat_b = m.call(bb, unary, vec![op_sat, y]); // F_FINITE | F_NONNEG
    let lo_a = m.call(bb, bin, vec![op_fmax, x, k_neg1]);
    let fin_a = m.call(bb, bin, vec![op_fmin, lo_a, k_pos1]); // F_FINITE only

    let make_fmin_legacy = |m: &mut Module, a: V, b: V| {
        let aa = m.call(bb, unary, vec![op_fabs, a]);
        let bb_abs = m.call(bb, unary, vec![op_fabs, b]);
        let mn = m.call(bb, bin, vec![op_fmin, aa, bb_abs]);
        let z = m.cmp(bb, pred::OEQ, mn, k0);
        let prod = m.bin(bb, Bin::Mul, a, b);
        m.select(bb, z, k0, prod)
    };

    // 1. Both F_FINITE | F_NONNEG -> full guard (FAbs + FMin + fcmp + select) eliminated!
    let both_fin = make_fmin_legacy(&mut m, sat_a, sat_b);
    m.call(bb, wr_f, vec![both_fin]);

    // 2. One F_FINITE (`fin_a`), one unknown (`y`) under zsign-dead (`cos`) ->
    //    FMin(FAbs(fin_a), FAbs(y)) == 0 narrows to single `fcmp oeq(fin_a, 0.0)`,
    //    killing FMin + both FAbs!
    let one_fin = make_fmin_legacy(&mut m, fin_a, y);
    let c2 = m.call(bb, unary, vec![op_cos, one_fin]);
    m.call(bb, wr_f, vec![c2]);

    m.terminate(bb, Term::Ret);
    m.optimise(FOLD | REUSE | DEAD);

    let fmin_fabs_calls = m.blocks[bb]
        .body
        .iter()
        .filter(|&&id| matches!(
            &m.insts[id as usize].op,
            Op::Call(_, args) if args.len() == 2 && m.int_k(args[0]).is_some_and(|(_, c)| c == 6)
        ))
        .count();
    let selects = m.blocks[bb]
        .body
        .iter()
        .filter(|&&id| matches!(m.insts[id as usize].op, Op::Select(..)))
        .count();
    assert_eq!(fmin_fabs_calls, 0, "both F_FINITE and 1-finite FMin(FAbs, FAbs) guards must eliminate all FAbs");
    assert_eq!(selects, 1, "both-finite legacy_mul must collapse completely; 1-finite keeps single select");
    let _ = m.write();
}

#[test]
fn hoist_handles_licm_bounded_and_no_sibling_hoist() {
    let mut m = Module::default();
    let i32_t = m.int(32);
    let i1_t = m.int(1);
    let void = m.void();
    let i8_t = m.int(8);
    let p_i8 = m.ptr_in(i8_t, 0);
    let handle_t = m.named_struct("dx.types.Handle", vec![p_i8]);
    let props_t = m.named_struct("dx.types.ResourceProperties", vec![i32_t, i32_t]);
    let ty_rd_b = m.func_ty(i1_t, vec![]);
    let ty_rd_i = m.func_ty(i32_t, vec![]);
    let ty_bin = m.func_ty(i32_t, vec![i32_t, i32_t, i32_t]);
    let ty_hdl = m.func_ty(handle_t, vec![i32_t, i32_t, i1_t]);
    let ty_ann = m.func_ty(handle_t, vec![i32_t, handle_t, props_t]);
    let ty_use = m.func_ty(void, vec![handle_t]);
    let rd_b = m.function("rd_b", ty_rd_b, None, false);
    let rd_i = m.function("rd_i", ty_rd_i, None, false);
    let bin_i = m.function("dx.op.binary.i32", ty_bin, Some(Attr::ReadNone), false);
    let mk_hdl = m.function("dx.op.createHandleFromHeap", ty_hdl, Some(Attr::ReadNone), false);
    let ann = m.function("dx.op.annotateHandle", ty_ann, Some(Attr::ReadNone), false);
    let use_h = m.function("use_h", ty_use, None, false);

    let entry = m.new_block();
    let then_b = m.new_block();
    let else_b = m.new_block();
    let loop_b = m.new_block();
    let exit = m.new_block();

    let idx = m.call(entry, rd_i, vec![]);
    let cond = m.call(entry, rd_b, vec![]);
    let (op_umin, op_hdl, op_ann) = (m.i32(40), m.i32(218), m.i32(216));
    let limit = m.i32(999_999);
    let no = m.bool(false);
    let (p0, p1) = (m.i32(11), m.i32(0));
    let props = m.aggregate(props_t, &[p0, p1]);
    m.terminate(entry, Term::CondBr(cond, then_b, else_b));

    // Sibling branches: must NOT hoist across sibling branches into `entry`
    // (prevents VGPR occupancy cliffs when 20-40 handles stay live across entry).
    let c1 = m.call(then_b, bin_i, vec![op_umin, idx, limit]);
    let h1 = m.call(then_b, mk_hdl, vec![op_hdl, c1, no]);
    let a1 = m.call(then_b, ann, vec![op_ann, h1, props]);
    m.call(then_b, use_h, vec![a1]);
    let k7 = m.i32(7);
    let h_only = m.call(then_b, mk_hdl, vec![op_hdl, k7, no]);
    m.call(then_b, use_h, vec![h_only]);
    m.terminate(then_b, Term::Br(loop_b));

    let c2 = m.call(else_b, bin_i, vec![op_umin, idx, limit]);
    let h2 = m.call(else_b, mk_hdl, vec![op_hdl, c2, no]);
    let a2 = m.call(else_b, ann, vec![op_ann, h2, props]);
    m.call(else_b, use_h, vec![a2]);
    m.terminate(else_b, Term::Br(loop_b));

    // 6 distinct loop-invariant handles inside `loop_b`: only the first 4 hoist
    // to `entry` (occupancy cap = 4 per preheader), leaving 2 in `loop_b`.
    for slot in 9..27u32 {
        let ks = m.i32(slot);
        let hl = m.call(loop_b, mk_hdl, vec![op_hdl, ks, no]);
        let al = m.call(loop_b, ann, vec![op_ann, hl, props]);
        m.call(loop_b, use_h, vec![al]);
    }
    let cont = m.call(loop_b, rd_b, vec![]);
    m.terminate(loop_b, Term::CondBr(cont, loop_b, exit));
    m.terminate(exit, Term::Ret);

    m.optimise(ALL);
    let V::Func(hdl_id) = mk_hdl else { unreachable!() };
    let count_hdl = |blk: usize| {
        m.blocks[blk]
            .body
            .iter()
            .filter(|&&id| matches!(&m.insts[id as usize].op, Op::Call(f, _) if *f == hdl_id))
            .count()
    };
    assert_eq!(count_hdl(entry), 16, "at most 16 loop-invariant handles hoist into entry");
    assert_eq!(count_hdl(loop_b), 2, "handles past preheader cap stay in loop_b");
    assert_eq!(count_hdl(then_b), 2, "sibling-branch handles stay local in then_b");
    assert_eq!(count_hdl(else_b), 1, "sibling-branch handle stays local in else_b");
    let _ = m.write();
}

#[test]
fn coalesce_raw_buffer_loads_wrap_safe_and_alias_safe() {
    let mut m = Module::default();
    let i32_t = m.int(32);
    let i8_t = m.int(8);
    let f32_t = m.float();
    let void = m.void();
    let p_i8 = m.ptr_in(i8_t, 0);
    let handle_t = m.named_struct("dx.types.Handle", vec![p_i8]);
    let res_ret = m.named_struct("dx.types.ResRet.f32", vec![f32_t, f32_t, f32_t, f32_t, i32_t]);
    let ty_rd_i = m.func_ty(i32_t, vec![]);
    let ty_rd_h = m.func_ty(handle_t, vec![]);
    let ty_load = m.func_ty(res_ret, vec![i32_t, handle_t, i32_t, i32_t, i8_t, i32_t]);
    let ty_store = m.func_ty(void, vec![i32_t, handle_t, i32_t, i32_t, f32_t]);
    let ty_wr_f = m.func_ty(void, vec![f32_t]);
    let rd_i = m.function("rd_i", ty_rd_i, None, false);
    let rd_h = m.function("rd_h", ty_rd_h, None, false);
    let raw_load = m.function("dx.op.rawBufferLoad.f32", ty_load, Some(Attr::ReadOnly), false);
    let raw_store = m.function("dx.op.rawBufferStore.f32", ty_store, None, false);
    let wr_f = m.function("wr_f", ty_wr_f, None, false);
    let lds_ty = m.array(4, i32_t);
    let lds = m.global("lds", lds_ty, 3);

    let bb = m.new_block();
    let h = m.call(bb, rd_h, vec![]);
    let raw_idx = m.call(bb, rd_i, vec![]);
    let (op_load, op_store) = (m.i32(139), m.i32(140));
    let (undef, mask1, align4) = (m.undef(i32_t), m.int_const(i8_t, 1), m.i32(4));
    let (k0, k4, k8, k12) = (m.i32(0), m.i32(4), m.i32(8), m.i32(12));

    // 1. 16-byte aligned base `(raw_idx << 4)` + 0/+4/+8/+12 with an unrelated LDS store
    //    in between: wrap-free & non-aliasing -> coalesces 4 scalar loads into 1 (`mask = 15`)!
    let base16 = m.bin(bb, Bin::Shl, raw_idx, k4);
    let l0 = m.call(bb, raw_load, vec![op_load, h, base16, undef, mask1, align4]);
    let p_lds = m.element(bb, lds, k0);
    m.store(bb, p_lds, raw_idx);
    let a4 = m.bin(bb, Bin::Add, base16, k4);
    let a8 = m.bin(bb, Bin::Add, base16, k8);
    let a12 = m.bin(bb, Bin::Add, base16, k12);
    let l1 = m.call(bb, raw_load, vec![op_load, h, a4, undef, mask1, align4]);
    let l2 = m.call(bb, raw_load, vec![op_load, h, a8, undef, mask1, align4]);
    let l3 = m.call(bb, raw_load, vec![op_load, h, a12, undef, mask1, align4]);
    let (e0, e1, e2, e3) = (
        m.extract(bb, l0, 0),
        m.extract(bb, l1, 0),
        m.extract(bb, l2, 0),
        m.extract(bb, l3, 0),
    );
    let s01 = m.bin(bb, Bin::Add, e0, e1);
    let s23 = m.bin(bb, Bin::Add, e2, e3);
    let s_all = m.bin(bb, Bin::Add, s01, s23);
    m.call(bb, wr_f, vec![s_all]);

    // 2. Unaligned `raw_idx` and `raw_idx + 4` can wrap at `raw_idx = 0xFFFF_FFFC` -> MUST NOT coalesce!
    let u0 = m.call(bb, raw_load, vec![op_load, h, raw_idx, undef, mask1, align4]);
    let u_addr = m.bin(bb, Bin::Add, raw_idx, k4);
    let u1 = m.call(bb, raw_load, vec![op_load, h, u_addr, undef, mask1, align4]);
    let ue0 = m.extract(bb, u0, 0);
    let ue1 = m.extract(bb, u1, 0);
    let u_sum = m.bin(bb, Bin::Add, ue0, ue1);
    m.call(bb, wr_f, vec![u_sum]);

    // 3. Intervening `rawBufferStore` aliases global memory -> MUST NOT coalesce across it!
    let b0 = m.call(bb, raw_load, vec![op_load, h, k0, undef, mask1, align4]);
    m.call(bb, raw_store, vec![op_store, h, k4, undef, s_all]);
    let b1 = m.call(bb, raw_load, vec![op_load, h, k4, undef, mask1, align4]);
    let be0 = m.extract(bb, b0, 0);
    let be1 = m.extract(bb, b1, 0);
    let b_sum = m.bin(bb, Bin::Add, be0, be1);
    m.call(bb, wr_f, vec![b_sum]);

    // 4. Two contiguous 16-byte-aligned scalar loads separated by >24 ALU insts
    //    (`MAX_COALESCE_SPAN = 24`) -> MUST NOT coalesce across the long live range!
    let k16 = m.i32(16);
    let k20 = m.i32(20);
    let far_a0 = m.bin(bb, Bin::Add, base16, k16);
    let f0 = m.call(bb, raw_load, vec![op_load, h, far_a0, undef, mask1, align4]);
    let mut pad = raw_idx;
    for step in 1..=130u32 {
        let ks = m.i32(step);
        pad = m.bin(bb, Bin::Xor, pad, ks);
    }
    let far_a1 = m.bin(bb, Bin::Add, base16, k20);
    let f1 = m.call(bb, raw_load, vec![op_load, h, far_a1, undef, mask1, align4]);
    let fe0 = m.extract(bb, f0, 0);
    let fe1 = m.extract(bb, f1, 0);
    let pad_f = m.cast(bb, Cast::Bitcast, pad, f32_t);
    let f_sum = m.bin(bb, Bin::Add, fe0, fe1);
    let f_out = m.bin(bb, Bin::Add, f_sum, pad_f);
    m.call(bb, wr_f, vec![f_out]);

    m.terminate(bb, Term::Ret);
    m.optimise(LOADS | DEAD);

    let V::Func(load_id) = raw_load else { unreachable!() };
    let loads: Vec<u64> = m.blocks[bb]
        .body
        .iter()
        .filter_map(|&id| match &m.insts[id as usize].op {
            Op::Call(f, args) if *f == load_id => m.int_k(args[4]).map(|(_, k)| k),
            _ => None,
        })
        .collect();
    // 1 coalesced vec4 (mask=15) + 2 unaligned (mask=1,1) + 2 separated by rawBufferStore (mask=1,1)
    // + 2 separated by >24 ALU span (mask=1,1).
    assert_eq!(loads, vec![15, 1, 1, 1, 1, 1, 1]);
    let _ = m.write();
}

#[test]
fn known_bits_umin_clamp_cmp_select_and_f16_folds() {
    let mut m = Module::default();
    let i32_t = m.int(32);
    let i1_t = m.int(1);
    let f32_t = m.float();
    let void = m.void();
    let ty_rd_i = m.func_ty(i32_t, vec![]);
    let ty_rd_b = m.func_ty(i1_t, vec![]);
    let ty_rd_f = m.func_ty(f32_t, vec![]);
    let ty_bin_i = m.func_ty(i32_t, vec![i32_t, i32_t, i32_t]);
    let ty_unary_i = m.func_ty(i32_t, vec![i32_t, i32_t]);
    let ty_f32_f16 = m.func_ty(i32_t, vec![i32_t, f32_t]);
    let ty_f16_f32 = m.func_ty(f32_t, vec![i32_t, i32_t]);
    let ty_unary_f = m.func_ty(f32_t, vec![i32_t, f32_t]);
    let ty_bin_f = m.func_ty(f32_t, vec![i32_t, f32_t, f32_t]);
    let ty_wr_i = m.func_ty(void, vec![i32_t]);
    let ty_wr_b = m.func_ty(void, vec![i1_t]);
    let ty_wr_f = m.func_ty(void, vec![f32_t]);

    let rd_i = m.function("rd_i", ty_rd_i, None, false);
    let rd_b = m.function("rd_b", ty_rd_b, None, false);
    let rd_f = m.function("rd_f", ty_rd_f, None, false);
    let bin_i = m.function("dx.op.binary.i32", ty_bin_i, Some(Attr::ReadNone), false);
    let unary_bits_i = m.function("dx.op.unaryBits.i32", ty_unary_i, Some(Attr::ReadNone), false);
    let unary_i = m.function("dx.op.unary.i32", ty_unary_i, Some(Attr::ReadNone), false);
    let f32_to_f16 = m.function("dx.op.legacyF32ToF16", ty_f32_f16, Some(Attr::ReadNone), false);
    let f16_to_f32 = m.function("dx.op.legacyF16ToF32", ty_f16_f32, Some(Attr::ReadNone), false);
    let unary_f = m.function("dx.op.unary.f32", ty_unary_f, Some(Attr::ReadNone), false);
    let bin_f = m.function("dx.op.binary.f32", ty_bin_f, Some(Attr::ReadNone), false);
    let wr_i = m.function("wr_i", ty_wr_i, None, false);
    let wr_b = m.function("wr_b", ty_wr_b, None, false);
    let wr_f = m.function("wr_f", ty_wr_f, None, false);

    let bb = m.new_block();
    let idx = m.call(bb, rd_i, vec![]);
    let cond = m.call(bb, rd_b, vec![]);
    let rf = m.call(bb, rd_f, vec![]);
    let (k0, k1, k2, k3, k4, k5, k7, k8, k9, k16) = (
        m.i32(0),
        m.i32(1),
        m.i32(2),
        m.i32(3),
        m.i32(4),
        m.i32(5),
        m.i32(7),
        m.i32(8),
        m.i32(9),
        m.i32(16),
    );
    let (k50, k100, k_3f, k_ff, k_ffff, k_3fff, k_7fff, k_lim) = (
        m.i32(50),
        m.i32(100),
        m.i32(0x3F),
        m.i32(0xFF),
        m.i32(0xFFFF),
        m.i32(0x3FFF),
        m.i32(0x7FFF),
        m.i32(999_999),
    );
    let (k_imin, k_imax) = (m.i32(i32::MIN as u32), m.i32(i32::MAX as u32));
    let (op_imax, op_imin, op_umax, op_umin) = (m.i32(37), m.i32(38), m.i32(39), m.i32(40));
    let (op_bfrev, op_cntbits) = (m.i32(30), m.i32(31));
    let (op_f32_f16, op_f16_f32, op_fabs, op_sat, op_sqrt) = (
        m.i32(130),
        m.i32(131),
        m.i32(6),
        m.i32(7),
        m.i32(24),
    );
    let (op_fmax, op_fmin) = (m.i32(35), m.i32(36));
    let k_f0 = m.f32(0.0f32.to_bits());
    let k_f1 = m.f32(1.0f32.to_bits());
    let k_f_2p59 = m.f32(0x5D00_0000);
    let k_f_2p29 = m.f32(0x4E00_0000);
    let k_i_4e10 = m.i32(0x4E10_0000);
    let k_i_5d00_1 = m.i32(0x5D00_0001);
    let k_i_4780_1 = m.i32(0x4780_0001);

    // 1. Known-bits `Bin` & `Cmp` folds:
    //    - `((idx << 4) >> 2) & 3` -> 0
    //    - `(((idx << 3) >> 2) & 3) == 1` -> false
    //    - `legacyF32ToF16(rf) & 0xFFFF` -> `legacyF32ToF16(rf)`
    //    - `(idx >> 16) & 0xFFFF` -> `idx >> 16`
    //    - `(idx & 0xFF) >> 8` -> 0
    let shl4 = m.bin(bb, Bin::Shl, idx, k4);
    let shr4_2 = m.bin(bb, Bin::LShr, shl4, k2);
    let aligned_lane = m.bin(bb, Bin::And, shr4_2, k3);
    let w_aligned = m.call(bb, wr_i, vec![aligned_lane]);

    let shl3 = m.bin(bb, Bin::Shl, idx, k3);
    let shr3_2 = m.bin(bb, Bin::LShr, shl3, k2);
    let even_lane = m.bin(bb, Bin::And, shr3_2, k3);
    let odd_cmp = m.cmp(bb, pred::EQ, even_lane, k1);
    let w_odd = m.call(bb, wr_b, vec![odd_cmp]);

    let h16 = m.call(bb, f32_to_f16, vec![op_f32_f16, rf]);
    let h16_masked = m.bin(bb, Bin::And, h16, k_ffff);
    let w_h16 = m.call(bb, wr_i, vec![h16_masked]);

    let hi16 = m.bin(bb, Bin::LShr, idx, k16);
    let hi16_masked = m.bin(bb, Bin::And, hi16, k_ffff);
    let w_hi16 = m.call(bb, wr_i, vec![hi16_masked]);

    let lo8 = m.bin(bb, Bin::And, idx, k_ff);
    let zero_hi = m.bin(bb, Bin::LShr, lo8, k8);
    let w_zero_hi = m.call(bb, wr_i, vec![zero_hi]);

    // 2. `dx.op.binary.i32` (`UMin`/`UMax`/`IMin`/`IMax`) folds:
    //    - `UMin(idx & 0xFFFF, 999_999)` -> `idx & 0xFFFF`
    //    - `UMin((idx & 0xFF) + 16, 999_999)` -> `(idx & 0xFF) + 16`
    //    - `UMin(idx, 999_999)` -> KEPT (unbounded!)
    //    - `UMax(idx | 100, 50)` -> `idx | 100`
    //    - `IMin(idx, i32::MAX)` -> `idx`
    //    - `IMax(idx, i32::MIN)` -> `idx`
    let idx16 = m.bin(bb, Bin::And, idx, k_ffff);
    let clmp1 = m.call(bb, bin_i, vec![op_umin, idx16, k_lim]);
    let w_clmp1 = m.call(bb, wr_i, vec![clmp1]);

    let lo8_plus = m.bin(bb, Bin::Add, lo8, k16);
    let clmp2 = m.call(bb, bin_i, vec![op_umin, lo8_plus, k_lim]);
    let w_clmp2 = m.call(bb, wr_i, vec![clmp2]);

    let clmp_kept = m.call(bb, bin_i, vec![op_umin, idx, k_lim]);
    let w_clmp_kept = m.call(bb, wr_i, vec![clmp_kept]);

    let ge100 = m.bin(bb, Bin::Or, idx, k100);
    let umax_fold = m.call(bb, bin_i, vec![op_umax, ge100, k50]);
    let w_umax = m.call(bb, wr_i, vec![umax_fold]);

    let imin_fold = m.call(bb, bin_i, vec![op_imin, idx, k_imax]);
    let w_imin = m.call(bb, wr_i, vec![imin_fold]);

    let imax_fold = m.call(bb, bin_i, vec![op_imax, idx, k_imin]);
    let w_imax = m.call(bb, wr_i, vec![imax_fold]);

    // 3. `Cmp(p, select(c, k1, k2), k3)` & `Cmp(EQ/NE, zext(i1), k)` folds:
    let sel_59 = m.select(bb, cond, k5, k9);
    let cmp_sel_c = m.cmp(bb, pred::NE, sel_59, k9);
    let cmp_sel_f = m.cmp(bb, pred::EQ, sel_59, k7);
    let w_sel_c = m.call(bb, wr_b, vec![cmp_sel_c]);
    let w_sel_f = m.call(bb, wr_b, vec![cmp_sel_f]);

    let z_c = m.cast(bb, Cast::ZExt, cond, i32_t);
    let cmp_z_c = m.cmp(bb, pred::NE, z_c, k0);
    let cmp_z_f = m.cmp(bb, pred::EQ, z_c, k2);
    let w_z_c = m.call(bb, wr_b, vec![cmp_z_c]);
    let w_z_f = m.call(bb, wr_b, vec![cmp_z_f]);

    // 4. `dx.op.legacyF16ToF32` exact non-NaN constant fold (NaN stays unfolded!):
    let (k_h1, k_hsub, k_hnan) = (m.i32(0x3C00), m.i32(0x0001), m.i32(0x7E00));
    let hf_1 = m.call(bb, f16_to_f32, vec![op_f16_f32, k_h1]);
    let hf_sub = m.call(bb, f16_to_f32, vec![op_f16_f32, k_hsub]);
    let hf_nan = m.call(bb, f16_to_f32, vec![op_f16_f32, k_hnan]);
    let w_hf1 = m.call(bb, wr_f, vec![hf_1]);
    let w_hfsub = m.call(bb, wr_f, vec![hf_sub]);
    let w_hfnan = m.call(bb, wr_f, vec![hf_nan]);

    // 5. 4-tier `fprops` hierarchy:
    //    - 4-stage `Saturate` sum `(((s0 + s1) + s2) + s3)` stays `F_FINITE | F_NONNEG`
    //      and folds `legacy_mul(sum4, sum4)` -> `sum4 * sum4`.
    //    - `legacyF16ToF32(idx & 0x3FFF)` gets `F_NONNEG | F_FINITE | F_SMALL`
    //      and folds `legacy_mul(hf_fin, hf_fin)` -> `hf_fin * hf_fin`.
    //    - Unbounded `legacy_mul(rf, rf)` MUST keep its zero-guard select!
    let make_legacy = |m: &mut Module, a: V, b: V| {
        let za = m.cmp(bb, pred::OEQ, a, k_f0);
        let zb = m.cmp(bb, pred::OEQ, b, k_f0);
        let z = m.bin(bb, Bin::Or, za, zb);
        let prod = m.bin(bb, Bin::Mul, a, b);
        m.select(bb, z, k_f0, prod)
    };
    let s0 = m.call(bb, unary_f, vec![op_sat, rf]);
    let rf2 = m.call(bb, rd_f, vec![]);
    let s1 = m.call(bb, unary_f, vec![op_sat, rf2]);
    let sum2 = m.bin(bb, Bin::Add, s0, s1);
    let sum3 = m.bin(bb, Bin::Add, sum2, s0);
    let sum4 = m.bin(bb, Bin::Add, sum3, s1);
    let lm_sum4 = make_legacy(&mut m, sum4, sum4);
    m.call(bb, wr_f, vec![lm_sum4]);

    let fin_half_bits = m.bin(bb, Bin::And, idx, k_3fff);
    let hf_fin = m.call(bb, f16_to_f32, vec![op_f16_f32, fin_half_bits]);
    let lm_hf = make_legacy(&mut m, hf_fin, hf_fin);
    m.call(bb, wr_f, vec![lm_hf]);

    let lm_raw = make_legacy(&mut m, rf, rf2);
    m.call(bb, wr_f, vec![lm_raw]);

    // 6. Soundness regressions:
    //    - `sqrt(F_BOUNDED)` (`<= 2^29.5`) MUST NOT be promoted to `F_MEDIUM` (`<= 2^29`),
    //      so `bitcast(sqrt(clamp(rf, 0, 2^59))) > 0x4E10_0000` stays live;
    //      `sqrt(F_MEDIUM)` (`<= 2^14.5 <= 2^16`) DOES fold `> 0x4780_0000` to `false`.
    //    - `legacyF16ToF32(idx & 0x7FFF)` can be NaN (`0x7E00`), so `FAbs` MUST stay;
    //      `legacyF16ToF32(idx & 0x3FFF)` is guaranteed finite non-neg, so `FAbs` folds!
    //    - `dx.op.unaryBits.i32` opcode 31 (`Countbits`, `0..=32`) folds `& 0x3F` & `UMin(..., 999_999)`;
    //      `dx.op.unary.i32` opcode 30 (`Bfrev`) is full 32-bit and keeps `UMin(..., 999_999)`.
    let cl_lo = m.call(bb, bin_f, vec![op_fmax, rf, k_f1]);
    let cl_59 = m.call(bb, bin_f, vec![op_fmin, cl_lo, k_f_2p59]);
    let sq_59 = m.call(bb, unary_f, vec![op_sqrt, cl_59]);
    let sq_59_i = m.cast(bb, Cast::Bitcast, sq_59, i32_t);
    let cmp_sq_59 = m.cmp(bb, pred::IUGT, sq_59_i, k_i_4e10);
    let w_sq_59 = m.call(bb, wr_b, vec![cmp_sq_59]);
    let cmp_sq_59_hi = m.cmp(bb, pred::IUGT, sq_59_i, k_i_5d00_1);
    let w_sq_59_hi = m.call(bb, wr_b, vec![cmp_sq_59_hi]);

    let cl_29 = m.call(bb, bin_f, vec![op_fmin, cl_lo, k_f_2p29]);
    let sq_29 = m.call(bb, unary_f, vec![op_sqrt, cl_29]);
    let sq_29_i = m.cast(bb, Cast::Bitcast, sq_29, i32_t);
    let cmp_sq_29 = m.cmp(bb, pred::IUGT, sq_29_i, k_i_4780_1);
    let w_sq_29 = m.call(bb, wr_b, vec![cmp_sq_29]);

    let maybe_nan_h = m.bin(bb, Bin::And, idx, k_7fff);
    let hf_maybe_nan = m.call(bb, f16_to_f32, vec![op_f16_f32, maybe_nan_h]);
    let fabs_maybe_nan = m.call(bb, unary_f, vec![op_fabs, hf_maybe_nan]);
    let w_fabs_nan = m.call(bb, wr_f, vec![fabs_maybe_nan]);
    let fabs_fin_hf = m.call(bb, unary_f, vec![op_fabs, hf_fin]);
    let w_fabs_fin = m.call(bb, wr_f, vec![fabs_fin_hf]);

    let cnt = m.call(bb, unary_bits_i, vec![op_cntbits, idx]);
    let cnt_mask = m.bin(bb, Bin::And, cnt, k_3f);
    let cnt_clmp = m.call(bb, bin_i, vec![op_umin, cnt_mask, k_lim]);
    let w_cnt = m.call(bb, wr_i, vec![cnt_clmp]);

    let bfr = m.call(bb, unary_i, vec![op_bfrev, idx]);
    let bfr_clmp = m.call(bb, bin_i, vec![op_umin, bfr, k_lim]);
    let w_bfr = m.call(bb, wr_i, vec![bfr_clmp]);

    m.terminate(bb, Term::Ret);
    m.optimise(FOLD | REUSE | DEAD);

    let arg0 = |call_v: V| -> V {
        let V::Inst(id) = call_v else { unreachable!() };
        let Op::Call(_, args) = &m.insts[id as usize].op else { unreachable!() };
        args[0]
    };

    assert_eq!(m.int_k(arg0(w_aligned)), Some((32, 0)), "((idx<<4)>>2)&3 must fold to 0");
    assert_eq!(m.int_k(arg0(w_odd)), Some((1, 0)), "(((idx<<3)>>2)&3)==1 must fold to false");
    assert_eq!(arg0(w_h16), h16, "legacyF32ToF16(x) & 0xFFFF must drop redundant mask");
    assert_eq!(arg0(w_hi16), hi16, "(idx >> 16) & 0xFFFF must drop redundant mask");
    assert_eq!(m.int_k(arg0(w_zero_hi)), Some((32, 0)), "(idx & 0xFF) >> 8 must fold to 0");

    assert_eq!(arg0(w_clmp1), idx16, "UMin(idx & 0xFFFF, 999999) must fold away");
    assert_eq!(arg0(w_clmp2), lo8_plus, "UMin((idx & 0xFF) + 16, 999999) must fold away");
    assert_eq!(arg0(w_clmp_kept), clmp_kept, "unbounded UMin(idx, 999999) must stay");
    assert_eq!(arg0(w_umax), ge100, "UMax(idx | 100, 50) must fold away");
    assert_eq!(arg0(w_imin), idx, "IMin(idx, i32::MAX) must fold away");
    assert_eq!(arg0(w_imax), idx, "IMax(idx, i32::MIN) must fold away");

    assert_eq!(arg0(w_sel_c), cond, "Cmp(NE, select(c, 5, 9), 9) must fold to c");
    assert_eq!(m.int_k(arg0(w_sel_f)), Some((1, 0)), "Cmp(EQ, select(c, 5, 9), 7) must fold to false");
    assert_eq!(arg0(w_z_c), cond, "Cmp(NE, zext(c), 0) must fold to c");
    assert_eq!(m.int_k(arg0(w_z_f)), Some((1, 0)), "Cmp(EQ, zext(c), 2) must fold to false");

    assert_eq!(m.float_k(arg0(w_hf1)), Some(1.0f32.to_bits()), "f16 0x3C00 must fold to 1.0f32");
    assert_eq!(
        m.float_k(arg0(w_hfsub)),
        Some((2.0f32.powi(-24)).to_bits()),
        "f16 0x0001 subnormal must fold exactly to 2^-24"
    );
    assert_eq!(arg0(w_hfnan), hf_nan, "f16 0x7E00 NaN must NOT be constant-folded");

    assert_eq!(
        arg0(w_sq_59),
        cmp_sq_59,
        "sqrt(F_BOUNDED <= 2^59) can exceed 2^29 (0x4E10_0000); cmp must NOT fold"
    );
    assert_eq!(
        m.int_k(arg0(w_sq_59_hi)),
        Some((1, 0)),
        "sqrt(F_BOUNDED <= 2^59) is still <= 2^59 (0x5D00_0000); cmp > 0x5D00_0001 must fold to false"
    );
    assert_eq!(
        m.int_k(arg0(w_sq_29)),
        Some((1, 0)),
        "sqrt(F_MEDIUM <= 2^29) is <= 2^16 (0x4780_0000); cmp > 0x4780_0001 must fold to false"
    );
    assert_eq!(
        arg0(w_fabs_nan),
        fabs_maybe_nan,
        "FAbs on legacyF16ToF32(idx & 0x7FFF) must stay (NaN sign bit is not guaranteed 0)"
    );
    assert_eq!(
        arg0(w_fabs_fin),
        hf_fin,
        "FAbs on finite non-neg legacyF16ToF32(idx & 0x3FFF) must fold away"
    );
    assert_eq!(
        arg0(w_cnt),
        cnt,
        "dx.op.unaryBits.i32 Countbits(31) must drop & 0x3F and UMin(..., 999999)"
    );
    assert_eq!(
        arg0(w_bfr),
        bfr_clmp,
        "dx.op.unary.i32 Bfrev(30) is full 32-bit and must keep UMin(..., 999999)"
    );

    // Only the unbounded `lm_raw` keeps its `Select`; both `lm_sum4` and `lm_hf` collapse!
    let remaining_selects = m.blocks[bb]
        .body
        .iter()
        .filter(|&&id| matches!(m.insts[id as usize].op, Op::Select(..)))
        .count();
    assert_eq!(remaining_selects, 1, "4-stage Saturate sum and non-NaN f16 legacy_mul must collapse");

    let V::Func(bin_i_id) = bin_i else { unreachable!() };
    let remaining_bin_i = m.blocks[bb]
        .body
        .iter()
        .filter(|&&id| matches!(&m.insts[id as usize].op, Op::Call(f, _) if *f == bin_i_id))
        .count();
    assert_eq!(remaining_bin_i, 2, "only unbounded UMin(idx, 999999) and UMin(Bfrev, 999999) remain");
    let _ = m.write();
}

#[test]
fn rebranch_guarded_clusters_skips_reads_sinks_and_respects_barriers() {
    let mut m = Module::default();
    let i32_t = m.int(32);
    let f32_t = m.float();
    let i1_t = m.int(1);
    let void = m.void();
    let ty_rd_i = m.func_ty(i32_t, vec![]);
    let ty_rd_b = m.func_ty(i1_t, vec![]);
    let ty_samp = m.func_ty(i32_t, vec![i32_t, i32_t]);
    let ty_bar = m.func_ty(void, vec![i32_t]);
    let ty_wr_f = m.func_ty(void, vec![f32_t]);
    let ty_wr_i = m.func_ty(void, vec![i32_t]);
    let rd_i = m.function("rd_i", ty_rd_i, None, false);
    let rd_b = m.function("rd_b", ty_rd_b, None, false);
    let sample_lvl = m.function("dx.op.sampleLevel.f32", ty_samp, Some(Attr::ReadOnly), false);
    let barrier = m.function("dx.op.barrier", ty_bar, Some(Attr::NoDuplicate), false);
    let wr_f = m.function("wr_f", ty_wr_f, None, false);
    let wr_i = m.function("wr_i", ty_wr_i, None, false);

    // Block 0: guarded cluster with 4 `sampleLevel` reads + 8 guarded selects + an escaping
    // `bitcast(select(g, ..))` (must sink to `merge_b`!) + a second select whose `f` arm is
    // `bitcast(prev_sel)` (handled via zero-cost bitcast `false_pre`).
    let b0 = m.new_block();
    let b_bar = m.new_block();
    let b_alu = m.new_block();
    let g = m.call(b0, rd_b, vec![]);
    let old0 = m.call(b0, rd_i, vec![]);
    let old1 = m.call(b0, rd_i, vec![]);
    let (k1, k2, k3, k4) = (m.i32(1), m.i32(2), m.i32(3), m.i32(4));
    let r0 = m.call(b0, sample_lvl, vec![k1, old0]);
    let r1 = m.call(b0, sample_lvl, vec![k2, old1]);
    let r2 = m.call(b0, sample_lvl, vec![k3, old0]);
    let r3 = m.call(b0, sample_lvl, vec![k4, old1]);
    let t0 = m.bin(b0, Bin::Add, r0, r2);
    let s0 = m.select(b0, g, t0, old0);
    let bc0 = m.cast(b0, Cast::Bitcast, s0, f32_t); // escapes & feeds `f` arm of `s1` AND `t` arm of `s_t`!
    let old_f = m.cast(b0, Cast::Bitcast, old1, f32_t);
    let t1_raw = m.bin(b0, Bin::Add, r1, r3);
    let t1 = m.cast(b0, Cast::Bitcast, t1_raw, f32_t);
    let s1 = m.select(b0, g, t1, bc0);
    // `bc0` is `sunk && also_then` (escapes past `end` AND feeds `s_t`'s `t` arm!):
    // `merge_b`'s phi for `s_t` must keep `(bc0, then_b)` from `then_b`, NEVER its `merge_b` clone!
    let s_t = m.select(b0, g, bc0, old_f);
    let t2 = m.bin(b0, Bin::Xor, r0, r1);
    let s2 = m.select(b0, g, t2, old1);
    let t3 = m.bin(b0, Bin::Add, s2, k3);
    let s3 = m.select(b0, g, t3, old1);
    let t4 = m.bin(b0, Bin::Add, s3, k1);
    let s4 = m.select(b0, g, t4, old1);
    let t5 = m.bin(b0, Bin::Add, s4, k2);
    let s5 = m.select(b0, g, t5, old1);
    let t6 = m.bin(b0, Bin::Add, s5, k3);
    let s6 = m.select(b0, g, t6, old1);
    let t7 = m.bin(b0, Bin::Add, s6, k4);
    let s7 = m.select(b0, g, t7, old1);
    m.call(b0, wr_f, vec![bc0]);
    m.call(b0, wr_f, vec![s1]);
    m.call(b0, wr_f, vec![s_t]);
    m.call(b0, wr_i, vec![s7]);
    m.terminate(b0, Term::Br(b_bar));

    // Block 1: barrier in the middle of guarded selects -> MUST NOT wrap the barrier!
    let g2 = m.call(b_bar, rd_b, vec![]);
    let x0 = m.call(b_bar, sample_lvl, vec![k1, old0]);
    let gs0 = m.select(b_bar, g2, x0, old0);
    m.call(b_bar, barrier, vec![k1]);
    let x1 = m.call(b_bar, sample_lvl, vec![k2, gs0]);
    let gs1 = m.select(b_bar, g2, x1, gs0);
    m.call(b_bar, wr_i, vec![gs1]);
    m.terminate(b_bar, Term::Br(b_alu));

    // Block 2: pure-ALU guarded cluster (20 selects, 0 memory reads) -> MUST NOT split!
    let g3 = m.call(b_alu, rd_b, vec![]);
    let mut acc = old0;
    for _ in 0..20 {
        let n1 = m.bin(b_alu, Bin::Add, acc, k1);
        let n2 = m.bin(b_alu, Bin::Xor, n1, k2);
        let n3 = m.bin(b_alu, Bin::Add, n2, k3);
        acc = m.select(b_alu, g3, n3, acc);
    }
    m.call(b_alu, wr_i, vec![acc]);
    m.terminate(b_alu, Term::Ret);

    let before_blocks = m.blocks.len();
    assert!(m.rebranch_guarded_clusters(), "sampleLevel guarded cluster must split");
    assert_eq!(m.blocks.len(), before_blocks + 2, "only b0 splits; b_bar with barrier stays intact");
    let Some(Term::CondBr(c, then_b, merge_b)) = m.blocks[b0].term else {
        panic!("b0 must branch on guard g");
    };
    assert_eq!(c, g, "b0 must branch on guard g");
    // Verify strict SSA dominance on every `merge_b` phi (including `s_t` whose `t` arm
    // was the `sunk && also_then` instruction `bc0`): every incoming `(V::Inst(u), pred)`
    // must be defined in a block dominating `pred` (never in `merge_b.body`!).
    let tree = m.dominator_tree();
    let mut def_blk = vec![usize::MAX; m.insts.len()];
    for (bi, blk) in m.blocks.iter().enumerate() {
        for &id in blk.phis.iter().chain(&blk.body) {
            def_blk[id as usize] = bi;
        }
    }
    assert!(!m.blocks[merge_b].phis.is_empty());
    for &p in &m.blocks[merge_b].phis {
        let Op::Phi(inc) = &m.insts[p as usize].op else { unreachable!() };
        for &(val, pred) in inc {
            if let V::Inst(u) = val {
                let db = def_blk[u as usize];
                assert!(
                    db != usize::MAX && tree.dominates(db, pred),
                    "phi {p} incoming {u} (defined in block {db}) must dominate pred {pred} (then_b={then_b}, merge_b={merge_b})"
                );
            }
        }
    }
    // Barrier must remain in `b_bar` (never moved inside a conditional `then_b`).
    let V::Func(bar_id) = barrier else { unreachable!() };
    assert!(
        m.blocks[b_bar]
            .body
            .iter()
            .any(|&id| matches!(&m.insts[id as usize].op, Op::Call(f, _) if *f == bar_id)),
        "barrier must stay in b_bar"
    );
    m.optimise(FOLD | REUSE | DEAD);
    let _ = m.write();
}

#[test]
fn wave4_f32_min_pos_rsqrt_log_exp_sdiv_and_fmad_sq_props() {
    let mut m = Module::default();
    let f32_t = m.float();
    let i32_t = m.int(32);
    let void = m.void();
    let ty_rd_f = m.func_ty(f32_t, vec![]);
    let ty_rd_i = m.func_ty(i32_t, vec![]);
    let ty_un_f = m.func_ty(f32_t, vec![i32_t, f32_t]);
    let ty_bin_f = m.func_ty(f32_t, vec![i32_t, f32_t, f32_t]);
    let ty_ter_f = m.func_ty(f32_t, vec![i32_t, f32_t, f32_t, f32_t]);
    let ty_wr_f = m.func_ty(void, vec![f32_t]);

    let rd_f = m.function("rd_f", ty_rd_f, None, false);
    let rd_i = m.function("rd_i", ty_rd_i, None, false);
    let un_f = m.function("dx.op.unary.f32", ty_un_f, Some(Attr::ReadNone), false);
    let bin_f = m.function("dx.op.binary.f32", ty_bin_f, Some(Attr::ReadNone), false);
    let ter_f = m.function("dx.op.tertiary.f32", ty_ter_f, Some(Attr::ReadNone), false);
    let wr_f = m.function("wr_f", ty_wr_f, None, false);

    let b0 = m.new_block();
    let x = m.call(b0, rd_f, vec![]);
    let y = m.call(b0, rd_f, vec![]);
    let raw_i = m.call(b0, rd_i, vec![]);

    let (op_sat, op_exp, op_log, op_rsqrt) = (m.i32(7), m.i32(21), m.i32(23), m.i32(25));
    let (op_fmax, op_fmad) = (m.i32(35), m.i32(46));
    let k_one = m.f32(1.0_f32.to_bits());
    let k_nzero = m.f32(0x8000_0000);
    let k_eps = m.f32(1e-6_f32.to_bits());
    let k_tiny = m.f32(1e-25_f32.to_bits());
    let k_100 = m.f32(100.0_f32.to_bits());
    let k_big = m.f32(1e15_f32.to_bits());

    // Signed bounded/small inputs via `sat(x) - sat(y)` (in `[-1, 1]`, `F_SMALL | F_MEDIUM | F_BOUNDED | F_FINITE`).
    let sx = m.call(b0, un_f, vec![op_sat, x]);
    let sy = m.call(b0, un_f, vec![op_sat, y]);
    let signed_small = m.bin(b0, Bin::Sub, sx, sy);

    // 1. `FMad(signed_small, signed_small, 1e-6)` -> `F_NONNEG | F_STRICT_NONNEG | F_FINITE | F_NONZERO` and `>= 1e-6`.
    let dot_eps = m.call(b0, ter_f, vec![op_fmad, signed_small, signed_small, k_eps]);
    let rsq_safe = m.call(b0, un_f, vec![op_rsqrt, dot_eps]);

    // 2. `log2(FMax(sat(x), 1e-6))` -> `F_FINITE | F_BOUNDED | F_MEDIUM | F_SMALL`.
    let clamped_pos = m.call(b0, bin_f, vec![op_fmax, sx, k_eps]);
    let log_safe = m.call(b0, un_f, vec![op_log, clamped_pos]);

    // 3. `exp2(-sat(x))` -> `F_NONNEG | F_STRICT_NONNEG | F_FINITE | F_UNIT`.
    let neg_sx = m.bin(b0, Bin::Sub, k_nzero, sx);
    let exp_neg_safe = m.call(b0, un_f, vec![op_exp, neg_sx]);

    // 4. `1.0 / FMax(sat(x), 1e-6)` -> `F_FINITE | F_NONNEG | F_STRICT_NONNEG | F_NONZERO | F_MEDIUM`.
    let rcp_safe = m.bin(b0, Bin::SDiv, k_one, clamped_pos);

    // 5. NEGATIVE: `rsqrt(sat(x))` can divide by 0 (+Inf) -> must NOT be `F_FINITE`!
    let rsq_zero_unsafe = m.call(b0, un_f, vec![op_rsqrt, sx]);

    // 6. NEGATIVE: `rsqrt(bitcast(raw_i | 1))` has `F_NONZERO` via subnormal bit ->
    //    under GPU FTZ subnormal flushes to 0 -> must NOT be `F_FINITE`!
    let one_i = m.i32(1);
    let mask_fin = m.i32(0x3FFF_FFFF);
    let sub_i = m.bin(b0, Bin::And, raw_i, mask_fin);
    let sub_nz = m.bin(b0, Bin::Or, sub_i, one_i);
    let sub_f = m.cast(b0, Cast::Bitcast, sub_nz, f32_t);
    let rsq_subnormal_unsafe = m.call(b0, un_f, vec![op_rsqrt, sub_f]);

    // 7. NEGATIVE: `log2(sat(x))` can be `-Inf` -> must NOT be `F_FINITE`!
    let log_zero_unsafe = m.call(b0, un_f, vec![op_log, sx]);

    // 8. NEGATIVE: `exp2(-raw_f)` can be `+Inf` (for raw_f = -1000) -> must NOT be `F_FINITE`!
    let neg_raw = m.bin(b0, Bin::Sub, k_nzero, x);
    let exp_neg_unsafe = m.call(b0, un_f, vec![op_exp, neg_raw]);

    // 9. NEGATIVE: `F_BOUNDED / 1e-25` (`1e15 / 1e-25 = 1e40 = +Inf`!) -> must NOT be `F_FINITE`!
    let big_bounded = m.bin(b0, Bin::Mul, sx, k_big);
    let div_overflow_unsafe = m.bin(b0, Bin::SDiv, big_bounded, k_tiny);

    // 10. POSITIVE: `100.0 / (sat(x) + 1e-6)` (`F_SMALL / >=1e-6`) -> `F_FINITE | F_BOUNDED`!
    let add_eps = m.bin(b0, Bin::Add, sx, k_eps);
    let div_small_safe = m.bin(b0, Bin::SDiv, k_100, add_eps);

    for v in [
        dot_eps,
        rsq_safe,
        log_safe,
        exp_neg_safe,
        rcp_safe,
        rsq_zero_unsafe,
        rsq_subnormal_unsafe,
        log_zero_unsafe,
        exp_neg_unsafe,
        div_overflow_unsafe,
        div_small_safe,
    ] {
        m.call(b0, wr_f, vec![v]);
    }
    m.terminate(b0, Term::Ret);

    let tree = m.dominator_tree();
    let repl = vec![None; m.insts.len()];
    let fprops = m.compute_f32_props(&tree.order, &repl);
    let prop = |v: V| m.f32_prop(v, &fprops);

    assert_eq!(
        prop(dot_eps) & (F_NONNEG | F_STRICT_NONNEG | F_FINITE | F_NONZERO),
        F_NONNEG | F_STRICT_NONNEG | F_FINITE | F_NONZERO,
        "FMad(x, x, 1e-6) must be strictly positive finite"
    );
    assert_eq!(
        prop(rsq_safe)
            & (F_NONNEG | F_STRICT_NONNEG | F_FINITE | F_NONZERO | F_BOUNDED | F_MEDIUM | F_SMALL),
        F_NONNEG | F_STRICT_NONNEG | F_FINITE | F_NONZERO | F_BOUNDED | F_MEDIUM | F_SMALL,
        "rsqrt(FMad(x, x, 1e-6)) must be finite small positive"
    );
    assert_eq!(
        prop(log_safe) & (F_FINITE | F_BOUNDED | F_MEDIUM | F_SMALL),
        F_FINITE | F_BOUNDED | F_MEDIUM | F_SMALL,
        "log2(FMax(sat(x), 1e-6)) must be finite small"
    );
    assert_eq!(
        prop(exp_neg_safe) & (F_NONNEG | F_STRICT_NONNEG | F_FINITE | F_UNIT),
        F_NONNEG | F_STRICT_NONNEG | F_FINITE | F_UNIT,
        "exp2(-sat(x)) must be in [0, 1] finite nonneg"
    );
    assert_eq!(
        prop(exp_neg_safe) & F_NONZERO,
        0,
        "exp2(-nonneg) can underflow to +0.0 for large x, must not claim F_NONZERO"
    );
    assert_eq!(
        prop(rcp_safe)
            & (F_NONNEG | F_STRICT_NONNEG | F_FINITE | F_NONZERO | F_BOUNDED | F_MEDIUM),
        F_NONNEG | F_STRICT_NONNEG | F_FINITE | F_NONZERO | F_BOUNDED | F_MEDIUM,
        "1.0 / FMax(sat(x), 1e-6) must be finite medium positive"
    );
    assert_eq!(
        prop(div_small_safe) & (F_FINITE | F_BOUNDED),
        F_FINITE | F_BOUNDED,
        "100.0 / (sat(x) + 1e-6) must be finite bounded"
    );

    // Negative soundness assertions:
    assert_eq!(prop(rsq_zero_unsafe) & F_FINITE, 0, "rsqrt(sat(x)) can be +Inf");
    assert_eq!(
        prop(rsq_subnormal_unsafe) & F_FINITE,
        0,
        "rsqrt(subnormal) can flush to +Inf under GPU FTZ"
    );
    assert_eq!(prop(log_zero_unsafe) & F_FINITE, 0, "log2(sat(x)) can be -Inf");
    assert_eq!(prop(exp_neg_unsafe) & F_FINITE, 0, "exp2(-raw_f) can be +Inf");
    assert_eq!(
        prop(div_overflow_unsafe) & F_FINITE,
        0,
        "F_BOUNDED / 1e-25 can overflow to +Inf"
    );
}

#[test]
fn slot_strides_loads_cse_across_stores_and_hoist_out_of_loops() {
    use crate::emit::shader::{
        ROOT_CBV_SPACE, SLOT_STRIDES, SLOT_STRIDES_COUNT, VIEW_CONSTANT, VIEW_STRIDE_BITS,
    };
    let mut m = Module::default();
    let i1_t = m.int(1);
    let i8_t = m.int(8);
    let i32_t = m.int(32);
    let f32_t = m.float();
    let void = m.void();
    let i8p = m.ptr(i8_t);
    let handle_t = m.named_struct("dx.types.Handle", vec![i8p]);
    let props_t = m.named_struct("dx.types.ResourceProperties", vec![i32_t, i32_t]);
    let bind_t = m.named_struct("dx.types.ResBind", vec![i32_t, i32_t, i32_t, i8_t]);
    let res_ret_t = m.named_struct("dx.types.ResRet.f32", vec![f32_t, f32_t, f32_t, f32_t, i32_t]);

    let ty_bind = m.func_ty(handle_t, vec![i32_t, bind_t, i32_t, i1_t]);
    let ty_ann = m.func_ty(handle_t, vec![i32_t, handle_t, props_t]);
    let ty_raw_load = m.func_ty(res_ret_t, vec![i32_t, handle_t, i32_t, i32_t, i8_t, i32_t]);
    let ty_raw_store = m.func_ty(
        void,
        vec![i32_t, handle_t, i32_t, i32_t, i32_t, i32_t, i32_t, i32_t, i8_t, i32_t],
    );
    let ty_bin_i32 = m.func_ty(i32_t, vec![i32_t, i32_t, i32_t]);
    let ty_rd_i = m.func_ty(i32_t, vec![]);
    let ty_rd_b = m.func_ty(i1_t, vec![]);

    let f_bind = m.function("dx.op.createHandleFromBinding", ty_bind, Some(Attr::ReadNone), false);
    let f_ann = m.function("dx.op.annotateHandle", ty_ann, Some(Attr::ReadNone), false);
    let f_load = m.function("dx.op.rawBufferLoad.f32", ty_raw_load, Some(Attr::ReadOnly), false);
    let f_store = m.function("dx.op.rawBufferStore.i32", ty_raw_store, Some(Attr::NoUnwind), false);
    let f_bini = m.function("dx.op.binary.i32", ty_bin_i32, Some(Attr::ReadNone), false);
    let rd_i = m.function("rd_i", ty_rd_i, None, false);
    let rd_b = m.function("rd_b", ty_rd_b, None, false);

    let entry = m.new_block();
    let loop_b = m.new_block();
    let exit = m.new_block();

    let make_srv = |m: &mut Module, slot: u8, space: u32| -> V {
        let r = m.i32(u32::from(slot));
        let sp = m.i32(space);
        let cls = m.i8(0);
        let bind = m.aggregate(bind_t, &[r, r, sp, cls]);
        let f = m.bool(false);
        let op_b = m.i32(217);
        let h = m.call(entry, f_bind, vec![op_b, bind, r, f]);
        let p0 = m.i32(11);
        let p1 = m.i32(0);
        let props = m.aggregate(props_t, &[p0, p1]);
        let op_a = m.i32(216);
        m.call(entry, f_ann, vec![op_a, h, props])
    };
    let strides_h = make_srv(&mut m, SLOT_STRIDES, ROOT_CBV_SPACE);
    let user_buf_h = make_srv(&mut m, 0, ROOT_CBV_SPACE);

    let raw_idx = m.call(entry, rd_i, vec![]);
    let iu = m.undef(i32_t);
    let op_ld = m.i32(139);
    let op_st = m.i32(140);
    let op_umin = m.i32(40);
    let mask1 = m.i8(1);
    let align4 = m.i32(4);
    let last = m.i32(SLOT_STRIDES_COUNT - 1);
    let k2 = m.i32(2);
    let k0 = m.i32(0);
    let stride_bits = m.i32(VIEW_STRIDE_BITS);
    let cbv_bit = m.i32(VIEW_CONSTANT);

    // First SLOT_STRIDES read in entry, followed by a UAV store in entry:
    // a second SLOT_STRIDES read inside the loop must CSE with entry's,
    // while an ordinary user buffer load across the store MUST NOT CSE!
    let u0 = m.call(entry, f_load, vec![op_ld, user_buf_h, k0, iu, mask1, align4]);
    let u0f = m.extract(entry, u0, 0);
    let u0i = m.cast(entry, Cast::Bitcast, u0f, i32_t);
    m.call(entry, f_store, vec![op_st, user_buf_h, k0, iu, u0i, iu, iu, iu, mask1, align4]);
    let u1 = m.call(entry, f_load, vec![op_ld, user_buf_h, k0, iu, mask1, align4]);
    let u1f = m.extract(entry, u1, 0);
    let u1i = m.cast(entry, Cast::Bitcast, u1f, i32_t);
    m.call(entry, f_store, vec![op_st, user_buf_h, align4, iu, u1i, iu, iu, iu, mask1, align4]);

    // Inside the loop: clamped SLOT_STRIDES load + stride/is_buffer/is_cbv decode
    // AND a duplicate SLOT_STRIDES load after a UAV store.
    m.terminate(entry, Term::Br(loop_b));
    let slot_a = m.call(loop_b, f_bini, vec![op_umin, raw_idx, last]);
    let byte_a = m.bin(loop_b, Bin::Shl, slot_a, k2);
    let ld_a = m.call(loop_b, f_load, vec![op_ld, strides_h, byte_a, iu, mask1, align4]);
    let fa = m.extract(loop_b, ld_a, 0);
    let wa = m.cast(loop_b, Cast::Bitcast, fa, i32_t);
    let stride = m.bin(loop_b, Bin::And, wa, stride_bits);
    let cbv = m.bin(loop_b, Bin::And, wa, cbv_bit);
    let is_buf = m.cmp(loop_b, pred::NE, stride, k0);
    let is_cbv = m.cmp(loop_b, pred::NE, cbv, k0);
    let packed = m.select(loop_b, is_buf, stride, k2);
    let packed2 = m.select(loop_b, is_cbv, k0, packed);
    m.call(loop_b, f_store, vec![op_st, user_buf_h, align4, iu, packed2, iu, iu, iu, mask1, align4]);
    // Second identical SLOT_STRIDES load after the UAV store inside the loop:
    let ld_b = m.call(loop_b, f_load, vec![op_ld, strides_h, byte_a, iu, mask1, align4]);
    let fb = m.extract(loop_b, ld_b, 0);
    let wb = m.cast(loop_b, Cast::Bitcast, fb, i32_t);
    m.call(loop_b, f_store, vec![op_st, user_buf_h, k0, iu, wb, iu, iu, iu, mask1, align4]);
    let cont = m.call(loop_b, rd_b, vec![]);
    m.terminate(loop_b, Term::CondBr(cont, loop_b, exit));
    m.terminate(exit, Term::Ret);

    m.optimise(ALL);

    let V::Func(load_id) = f_load else { unreachable!() };
    let loads_in = |b: usize, h: V| {
        m.blocks[b]
            .body
            .iter()
            .filter(|&&id| {
                matches!(&m.insts[id as usize].op, Op::Call(f, args) if *f == load_id && args[1] == h)
            })
            .count()
    };
    assert_eq!(
        loads_in(entry, user_buf_h),
        2,
        "ordinary rawBufferLoad across UAV store must NOT CSE"
    );
    assert_eq!(
        loads_in(loop_b, strides_h),
        0,
        "loop-invariant SLOT_STRIDES load must hoist out of loop"
    );
    assert_eq!(
        loads_in(entry, strides_h),
        1,
        "both SLOT_STRIDES loads must CSE to a single hoisted load in entry"
    );
    let cmps_in_loop = m.blocks[loop_b]
        .body
        .iter()
        .filter(|&&id| matches!(m.insts[id as usize].op, Op::Cmp(..)))
        .count();
    assert_eq!(
        cmps_in_loop, 0,
        "is_buffer and is_cbv comparisons must cascade-hoist out of loop"
    );
    let _ = m.write();
}

#[test]
fn fuse_guarded_diamonds_merges_three_way_and_coalesces_raw_loads() {
    let mut m = Module::default();
    let i1_t = m.int(1);
    let i8_t = m.int(8);
    let i32_t = m.int(32);
    let f32_t = m.float();
    let void = m.void();
    let i8p = m.ptr(i8_t);
    let handle_t = m.named_struct("dx.types.Handle", vec![i8p]);
    let props_t = m.named_struct("dx.types.ResourceProperties", vec![i32_t, i32_t]);
    let res_ret_t = m.named_struct("dx.types.ResRet.f32", vec![f32_t, f32_t, f32_t, f32_t, i32_t]);
    let cbuf_ret_t = m.named_struct("dx.types.CBufRet.i32", vec![i32_t, i32_t, i32_t, i32_t]);

    let ty_heap = m.func_ty(handle_t, vec![i32_t, i32_t, i1_t, i1_t]);
    let ty_ann = m.func_ty(handle_t, vec![i32_t, handle_t, props_t]);
    let ty_raw = m.func_ty(res_ret_t, vec![i32_t, handle_t, i32_t, i32_t, i8_t, i32_t]);
    let ty_cbuf = m.func_ty(cbuf_ret_t, vec![i32_t, handle_t, i32_t]);
    let ty_rd_i = m.func_ty(i32_t, vec![]);
    let ty_rd_b = m.func_ty(i1_t, vec![]);
    let ty_wr_i = m.func_ty(void, vec![i32_t]);

    let f_heap = m.function("dx.op.createHandleFromHeap", ty_heap, Some(Attr::ReadNone), false);
    let f_ann = m.function("dx.op.annotateHandle", ty_ann, Some(Attr::ReadNone), false);
    let f_raw = m.function("dx.op.rawBufferLoad.f32", ty_raw, Some(Attr::ReadOnly), false);
    let f_cbuf = m.function("dx.op.cbufferLoadLegacy.i32", ty_cbuf, Some(Attr::ReadOnly), false);
    let rd_i = m.function("rd_i", ty_rd_i, None, false);
    let rd_b = m.function("rd_b", ty_rd_b, None, false);
    let wr_i = m.function("wr_i", ty_wr_i, None, false);

    let entry = m.new_block();
    let slot = m.call(entry, rd_i, vec![]);
    let raw_base = m.call(entry, rd_i, vec![]);
    let k15 = m.i32(!15u32);
    let base = m.bin(entry, Bin::And, raw_base, k15); // 16-byte aligned -> wrap-free +0,+4
    let is_buf = m.call(entry, rd_b, vec![]);
    let is_cbv = m.call(entry, rd_b, vec![]);

    let iu = m.undef(i32_t);
    let zero = m.i32(0);
    let k4 = m.i32(4);
    let op_heap = m.i32(218);
    let op_ann = m.i32(216);
    let op_raw = m.i32(139);
    let op_cbuf = m.i32(59);
    let b_false = m.bool(false);
    let mask1 = m.i8(1);
    let k11 = m.i32(11);
    let k13 = m.i32(13);
    let k64k = m.i32(0x1_0000);
    let p_raw = m.aggregate(props_t, &[k11, zero]);
    let p_cbv = m.aggregate(props_t, &[k13, k64k]);

    // Emit two consecutive 3-way `if (is_buf) raw else if (is_cbv) cbv else 0`
    // diamonds at `base + 0` and `base + 4` (with an intervening pure op in `j1`).
    let t1 = m.new_block();
    let k1 = m.new_block();
    let m1 = m.new_block();
    let j1 = m.new_block();
    m.terminate(entry, Term::CondBr(is_buf, t1, k1));
    let h1 = m.call(t1, f_heap, vec![op_heap, slot, b_false, b_false]);
    let ha1 = m.call(t1, f_ann, vec![op_ann, h1, p_raw]);
    let r1 = m.call(t1, f_raw, vec![op_raw, ha1, base, iu, mask1, k4]);
    let f1 = m.extract(t1, r1, 0);
    let v1 = m.cast(t1, Cast::Bitcast, f1, i32_t);
    m.terminate(t1, Term::Br(j1));
    m.terminate(k1, Term::CondBr(is_cbv, m1, j1));
    let ch1 = m.call(m1, f_heap, vec![op_heap, slot, b_false, b_false]);
    let cha1 = m.call(m1, f_ann, vec![op_ann, ch1, p_cbv]);
    let cr1 = m.call(m1, f_cbuf, vec![op_cbuf, cha1, zero]);
    let cv1 = m.extract(m1, cr1, 0);
    m.terminate(m1, Term::Br(j1));
    let phi1 = m.phi(j1, i32_t);
    m.set_phi(phi1, vec![(v1, t1), (cv1, m1), (zero, k1)]);

    // Pure address op (hoistable to `entry`) + pure post-op on `phi1` (sinkable to `j2`):
    let addr2 = m.bin(j1, Bin::Add, base, k4);
    let phi1_plus = m.bin(j1, Bin::Add, phi1, k4);
    let t2 = m.new_block();
    let k2 = m.new_block();
    let m2 = m.new_block();
    let j2 = m.new_block();
    m.terminate(j1, Term::CondBr(is_buf, t2, k2));
    let h2 = m.call(t2, f_heap, vec![op_heap, slot, b_false, b_false]);
    let ha2 = m.call(t2, f_ann, vec![op_ann, h2, p_raw]);
    let r2 = m.call(t2, f_raw, vec![op_raw, ha2, addr2, iu, mask1, k4]);
    let f2 = m.extract(t2, r2, 0);
    let v2 = m.cast(t2, Cast::Bitcast, f2, i32_t);
    m.terminate(t2, Term::Br(j2));
    m.terminate(k2, Term::CondBr(is_cbv, m2, j2));
    let ch2 = m.call(m2, f_heap, vec![op_heap, slot, b_false, b_false]);
    let cha2 = m.call(m2, f_ann, vec![op_ann, ch2, p_cbv]);
    let cr2 = m.call(m2, f_cbuf, vec![op_cbuf, cha2, zero]);
    let cv2 = m.extract(m2, cr2, 1);
    m.terminate(m2, Term::Br(j2));
    let phi2 = m.phi(j2, i32_t);
    m.set_phi(phi2, vec![(v2, t2), (cv2, m2), (zero, k2)]);

    let sum = m.bin(j2, Bin::Add, phi1_plus, phi2);
    m.call(j2, wr_i, vec![sum]);
    m.terminate(j2, Term::Ret);

    m.optimise(ALL);

    let V::Func(raw_id) = f_raw else { unreachable!() };
    let V::Func(cbuf_id) = f_cbuf else { unreachable!() };
    let V::Func(heap_id) = f_heap else { unreachable!() };
    let reached = m.reached();
    let cond_brs = m
        .blocks
        .iter()
        .enumerate()
        .filter(|&(b, blk)| reached[b] && matches!(blk.term, Some(Term::CondBr(..))))
        .count();
    let raw_loads: Vec<u64> = m
        .blocks
        .iter()
        .enumerate()
        .filter(|&(b, _)| reached[b])
        .flat_map(|(_, blk)| blk.body.iter())
        .filter_map(|&id| match &m.insts[id as usize].op {
            Op::Call(f, args) if *f == raw_id => m.int_k(args[4]).map(|(_, k)| k),
            _ => None,
        })
        .collect();
    let cbuf_loads = m
        .blocks
        .iter()
        .enumerate()
        .filter(|&(b, _)| reached[b])
        .flat_map(|(_, blk)| blk.body.iter())
        .filter(|&&id| matches!(&m.insts[id as usize].op, Op::Call(f, _) if *f == cbuf_id))
        .count();
    let heap_handles = m
        .blocks
        .iter()
        .enumerate()
        .filter(|&(b, _)| reached[b])
        .flat_map(|(_, blk)| blk.body.iter())
        .filter(|&&id| matches!(&m.insts[id as usize].op, Op::Call(f, _) if *f == heap_id))
        .count();

    assert_eq!(cond_brs, 2, "two 3-way diamonds must fuse into a single 3-way diamond (2 CondBr)");
    assert_eq!(raw_loads, vec![3], "fused scalar rawBufferLoads must coalesce into mask=3");
    assert_eq!(cbuf_loads, 1, "fused duplicate cbufferLoadLegacy calls must CSE to 1");
    assert_eq!(heap_handles, 2, "one raw handle + one CBV handle total");
    let _ = m.write();
}

#[test]
fn every_pass_leaves_what_random_programs_store() {
    let mut removed = 0;
    for seed in 1..=400u64 {
        let plain = random_program(seed);
        let inputs: Vec<Vec<u32>> = (0..6u32)
            .map(|n| {
                (0..7u32)
                    .map(|i| match n {
                        0 => 0,
                        1 => i,
                        2 => u32::MAX - i,
                        _ => {
                            (seed as u32 ^ n)
                                .wrapping_mul(0x9E37_79B9)
                                .rotate_left(i * 5)
                                ^ (i << 28)
                        }
                    })
                    .collect()
            })
            .collect();
        let expected: Vec<_> = inputs.iter().map(|i| run(&plain, i)).collect();
        let written: usize = plain
            .blocks
            .iter()
            .map(|b| b.body.len() + b.phis.len())
            .sum();
        for passes in [
            DEAD,
            FOLD,
            REUSE,
            FACTS,
            LOADS,
            FOLD | FACTS,
            FOLD | REUSE | DEAD,
            ALL,
        ] {
            let mut m = random_program(seed);
            m.optimise(passes);
            for (i, want) in inputs.iter().zip(&expected) {
                assert_eq!(&run(&m, i), want, "seed {seed}, passes {passes}");
            }
            if passes == ALL {
                let left: usize = m.blocks.iter().map(|b| b.body.len() + b.phis.len()).sum();
                removed += written - left;
            }
            m.write();
        }
    }
    // The programs are of the wasteful kind: the passes find work.
    assert!(removed > 4000, "{removed} instructions removed");
}

#[test]
fn legacy_mad_fuses_to_fmad_after_opt_proves_finite() {
    let mut m = Module::default();
    let i32t = m.int(32);
    let f32t = m.float();
    let void = m.void();
    let rdi_ty = m.func_ty(i32t, vec![i32t]);
    let rdi = m.function("rd_i", rdi_ty, Some(Attr::ReadOnly), false);
    let rdf_ty = m.func_ty(f32t, vec![i32t]);
    let rdf = m.function("rd_f", rdf_ty, Some(Attr::ReadOnly), false);
    let unary_ty = m.func_ty(f32t, vec![i32t, f32t]);
    let unary = m.function("dx.op.unary.f32", unary_ty, Some(Attr::ReadNone), false);
    let binary_ty = m.func_ty(f32t, vec![i32t, f32t, f32t]);
    let binary = m.function("dx.op.binary.f32", binary_ty, Some(Attr::ReadNone), false);
    let tert_ty = m.func_ty(f32t, vec![i32t, f32t, f32t, f32t]);
    let _tert = m.function("dx.op.tertiary.f32", tert_ty, Some(Attr::ReadNone), false);
    let sink_ty = m.func_ty(void, vec![f32t, f32t]);
    let sink = m.function("sink", sink_ty, None, false);
    let main_ty = m.func_ty(void, vec![]);
    m.function("main", main_ty, None, true);
    let b = m.new_block();
    let k0 = m.i32(0);
    let k1 = m.i32(1);
    let u0 = m.call(b, rdi, vec![k0]);
    let u1 = m.call(b, rdi, vec![k1]);
    // Two finite f32 values produced via uitofp (proven F_FINITE | F_NONNEG in opt.rs).
    let a = m.cast(b, Cast::UiToFp, u0, f32t);
    let x = m.cast(b, Cast::UiToFp, u1, f32t);
    let c = m.call(b, rdf, vec![k0]);
    let op6 = m.i32(6);
    let op36 = m.i32(36);
    let zero = m.f32(0);

    // Marked v_mad_legacy_f32 candidate: FMin(FAbs(a), FAbs(x)) == 0 ? 0.0 : a * x, then + c.
    let fa = m.call(b, unary, vec![op6, a]);
    let fx = m.call(b, unary, vec![op6, x]);
    let mn = m.call(b, binary, vec![op36, fa, fx]);
    let is_z = m.cmp(b, pred::OEQ, mn, zero);
    let mul1 = m.bin(b, Bin::Mul, a, x);
    let leg1 = m.select(b, is_z, zero, mul1);
    let sum_marked = m.bin(b, Bin::Add, leg1, c);
    m.mark_fmad_candidate(sum_marked);

    // Unmarked regular fmul + fadd: must NOT fuse into FMad.
    let mul2 = m.bin(b, Bin::Mul, a, c);
    let sum_plain = m.bin(b, Bin::Add, mul2, x);

    m.call(b, sink, vec![sum_marked, sum_plain]);
    m.terminate(b, Term::Ret);
    m.optimise(ALL);

    let fmad_count = m.blocks[0]
        .body
        .iter()
        .filter(|&&id| {
            matches!(
                &m.insts[id as usize].op,
                Op::Call(f, args)
                    if m.funcs[*f as usize].name == "dx.op.tertiary.f32" && args.len() == 4
            )
        })
        .count();
    let fmul_count = m.blocks[0]
        .body
        .iter()
        .filter(|&&id| matches!(m.insts[id as usize].op, Op::Bin(Bin::Mul, ..)))
        .count();
    let fadd_count = m.blocks[0]
        .body
        .iter()
        .filter(|&&id| matches!(m.insts[id as usize].op, Op::Bin(Bin::Add, ..)))
        .count();
    assert_eq!(fmad_count, 1, "marked legacy_mad must fuse into 1 FMad");
    assert_eq!(fmul_count, 1, "unmarked fmul must remain separate");
    assert_eq!(fadd_count, 1, "unmarked fadd must remain separate");
    let _ = m.write();
}

#[test]
fn thread_id_u32_bound_folds_lds_iult_guard() {
    let mut m = Module {
        threads: Some([8, 8, 1]),
        ..Default::default()
    };
    let i32t = m.int(32);
    let i1t = m.int(1);
    let void = m.void();
    let flat_ty = m.func_ty(i32t, vec![i32t]);
    let flat_fn = m.function("dx.op.flattenedThreadIdInGroup.i32", flat_ty, Some(Attr::ReadNone), false);
    let sink_ty = m.func_ty(void, vec![i1t, i1t]);
    let sink = m.function("sink", sink_ty, None, false);
    let V::Func(sink_id_fn) = sink else { unreachable!() };
    let main_ty = m.func_ty(void, vec![]);
    m.function("main", main_ty, None, true);
    let b = m.new_block();
    let op96 = m.i32(96);
    let tid = m.call(b, flat_fn, vec![op96]); // 0..=63
    let four = m.i32(4);
    let three = m.i32(3);
    let scaled = m.bin(b, Bin::Mul, tid, four); // 0..=252
    let idx = m.bin(b, Bin::Add, scaled, three); // 0..=255
    let lim_ok = m.i32(256);
    let lim_tight = m.i32(255);
    let in_bounds = m.cmp(b, pred::IULT, idx, lim_ok);
    let maybe_oob = m.cmp(b, pred::IULT, idx, lim_tight);
    m.call(b, sink, vec![in_bounds, maybe_oob]);
    m.terminate(b, Term::Ret);
    m.optimise(ALL);

    let sink_id = m.blocks[0]
        .body
        .iter()
        .copied()
        .find(|&id| matches!(m.insts[id as usize].op, Op::Call(f, _) if f == sink_id_fn))
        .expect("sink call");
    let Op::Call(_, args) = &m.insts[sink_id as usize].op else {
        unreachable!();
    };
    assert_eq!(m.int_k(args[0]), Some((1, 1)), "0..=255 < 256 must fold to true");
    assert_eq!(m.int_k(args[1]), None, "0..=255 < 255 must stay dynamic");
    let _ = m.write();
}

#[test]
fn cross_block_buffer_load_cse_survives_texture_store_and_respects_loop_write() {
    let mut m = Module::default();
    let i32t = m.int(32);
    let i1t = m.int(1);
    let void = m.void();
    let rd_b_ty = m.func_ty(i1t, vec![i32t]);
    let rd_b = m.function("dx.op.threadId.i32", rd_b_ty, Some(Attr::ReadNone), false);
    let buf_ld_ty = m.func_ty(i32t, vec![i32t, i32t]);
    let buf_ld = m.function("dx.op.rawBufferLoad.i32", buf_ld_ty, Some(Attr::ReadOnly), false);
    let tex_st_ty = m.func_ty(void, vec![i32t, i32t]);
    let tex_st = m.function("dx.op.textureStore.i32", tex_st_ty, None, false);
    let buf_st = m.function("dx.op.rawBufferStore.i32", tex_st_ty, None, false);
    let out_st_ty = m.func_ty(void, vec![i32t]);
    let out_st = m.function("dx.op.storeOutput.i32", out_st_ty, None, false);
    let main_ty = m.func_ty(void, vec![]);
    m.function("main", main_ty, None, true);

    // Case 1: entry loads buffer -> branches -> child does textureStore + same buffer load
    // -> epilogue does bufferStore. No buffer store precedes child, so child reuses entry's load!
    let b0 = m.new_block();
    let b1 = m.new_block();
    let b2 = m.new_block();
    let k0 = m.i32(0);
    let k1 = m.i32(1);
    let c = m.call(b0, rd_b, vec![k0]);
    let l0 = m.call(b0, buf_ld, vec![k0, k1]);
    m.call(b0, out_st, vec![l0]);
    m.terminate(b0, Term::CondBr(c, b1, b2));

    // b1: textureStore does NOT invalidate buffer loads!
    m.call(b1, tex_st, vec![k0, k1]);
    let l1 = m.call(b1, buf_ld, vec![k0, k1]);
    m.call(b1, out_st, vec![l1]);
    m.terminate(b1, Term::Br(b2));

    // b2: epilogue writes buffer then reloads -> reload after store MUST stay!
    m.call(b2, buf_st, vec![k0, k1]);
    let l2 = m.call(b2, buf_ld, vec![k0, k1]);
    m.call(b2, out_st, vec![l2]);
    m.terminate(b2, Term::Ret);

    m.optimise(ALL);
    let V::Func(buf_ld_id) = buf_ld else { unreachable!() };
    let count_loads = |blk: usize| {
        m.blocks[blk]
            .body
            .iter()
            .filter(|&&id| matches!(m.insts[id as usize].op, Op::Call(f, _) if f == buf_ld_id))
            .count()
    };
    assert_eq!(count_loads(b0), 1, "entry load kept");
    assert_eq!(count_loads(b1), 0, "dominated load across textureStore must CSE");
    assert_eq!(count_loads(b2), 1, "post-bufferStore load must not CSE");
    let _ = m.write();
}

#[test]
fn cross_block_buffer_load_cse_blocks_loop_carried_store() {
    let mut m = Module::default();
    let i32t = m.int(32);
    let i1t = m.int(1);
    let void = m.void();
    let rd_b_ty = m.func_ty(i1t, vec![]);
    let rd_b = m.function("rd_b", rd_b_ty, None, false);
    let buf_ld_ty = m.func_ty(i32t, vec![i32t]);
    let buf_ld = m.function("dx.op.rawBufferLoad.i32", buf_ld_ty, Some(Attr::ReadOnly), false);
    let buf_st_ty = m.func_ty(void, vec![i32t]);
    let buf_st = m.function("dx.op.rawBufferStore.i32", buf_st_ty, None, false);
    let sink_ty = m.func_ty(void, vec![i32t]);
    let sink = m.function("sink", sink_ty, None, false);
    let main_ty = m.func_ty(void, vec![]);
    m.function("main", main_ty, None, true);

    let entry = m.new_block();
    let header = m.new_block();
    let exit = m.new_block();
    let k0 = m.i32(0);
    let l0 = m.call(entry, buf_ld, vec![k0]);
    m.call(entry, sink, vec![l0]);
    m.terminate(entry, Term::Br(header));

    // Loop header reads then writes buffer and loops back: entry's load MUST NOT CSE into header!
    let l1 = m.call(header, buf_ld, vec![k0]);
    m.call(header, sink, vec![l1]);
    m.call(header, buf_st, vec![k0]);
    let c = m.call(header, rd_b, vec![]);
    m.terminate(header, Term::CondBr(c, header, exit));

    m.terminate(exit, Term::Ret);
    m.optimise(ALL);

    let V::Func(buf_ld_id) = buf_ld else { unreachable!() };
    let header_loads = m.blocks[header]
        .body
        .iter()
        .filter(|&&id| matches!(m.insts[id as usize].op, Op::Call(f, _) if f == buf_ld_id))
        .count();
    assert_eq!(header_loads, 1, "loop backedge store must prevent CSE from entry into loop header");
    let _ = m.write();
}

#[test]
fn lds_store_forwards_to_load_until_barrier() {
    let mut m = Module::default();
    let i32t = m.int(32);
    let void = m.void();
    let lds_ty = m.array(4, i32t);
    let lds = m.global("lds", lds_ty, 3);
    let bar_ty = m.func_ty(void, vec![i32t, i32t]);
    let bar = m.function("dx.op.barrier", bar_ty, None, false);
    let sink_ty = m.func_ty(void, vec![i32t, i32t]);
    let sink = m.function("sink", sink_ty, None, false);
    let V::Func(sink_id_fn) = sink else { unreachable!() };
    let main_ty = m.func_ty(void, vec![]);
    m.function("main", main_ty, None, true);

    let b = m.new_block();
    let k0 = m.i32(0);
    let k42 = m.i32(42);
    let ptr = m.element(b, lds, k0);
    m.store(b, ptr, k42);
    let fwd = m.load(b, ptr);
    m.call(b, bar, vec![k0, k0]);
    let post = m.load(b, ptr);
    m.call(b, sink, vec![fwd, post]);
    m.terminate(b, Term::Ret);
    m.optimise(ALL);

    let load_count = m.blocks[b]
        .body
        .iter()
        .filter(|&&id| matches!(m.insts[id as usize].op, Op::Load(_)))
        .count();
    assert_eq!(load_count, 1, "pre-barrier load must forward from store, post-barrier load must remain");
    let sink_id = m.blocks[b]
        .body
        .iter()
        .copied()
        .find(|&id| matches!(m.insts[id as usize].op, Op::Call(f, _) if f == sink_id_fn))
        .expect("sink");
    let Op::Call(_, args) = &m.insts[sink_id as usize].op else {
        unreachable!();
    };
    assert_eq!(m.int_k(args[0]), Some((32, 42)), "forwarded load must equal stored 42");
    assert!(matches!(args[1], V::Inst(_)), "post-barrier load must remain an instruction");
    let _ = m.write();
}

#[test]
fn elides_counter_on_bitmask_and_bounded_counted_loops_only() {
    let count_tagged_counters = |m: &Module| -> usize {
        m.blocks
            .iter()
            .flat_map(|b| b.phis.iter().chain(&b.body))
            .filter(|id| m.tags.get(id) == Some(&Tag::Counter))
            .count()
    };

    // 1. Bitmask-clearing loop `m &= m - 1` with cap=128 -> counter elided.
    {
        let mut m = Module::default();
        let i32t = m.int(32);
        let void = m.void();
        let rd_ty = m.func_ty(i32t, vec![]);
        let rd = m.function("rd", rd_ty, None, false);
        let sink_ty = m.func_ty(void, vec![i32t]);
        let sink = m.function("sink", sink_ty, None, false);
        let main_ty = m.func_ty(void, vec![]);
        m.function("main", main_ty, None, true);
        let entry = m.new_block();
        let header = m.new_block();
        let exit = m.new_block();
        let init_mask = m.call(entry, rd, vec![]);
        m.terminate(entry, Term::Br(header));
        let k0 = m.i32(0);
        let k1 = m.i32(1);
        let k128 = m.i32(128);
        let c_phi = m.phi(header, i32t);
        m.tag(c_phi, Tag::Counter);
        let m_phi = m.phi(header, i32t);
        m.call(header, sink, vec![m_phi]);
        let m_sub = m.bin(header, Bin::Sub, m_phi, k1);
        let m_next = m.bin(header, Bin::And, m_phi, m_sub);
        let nat = m.cmp(header, pred::NE, m_next, k0);
        let c_next = m.bin(header, Bin::Add, c_phi, k1);
        m.tag(c_next, Tag::Counter);
        let c_ok = m.cmp(header, pred::IULT, c_next, k128);
        m.tag(c_ok, Tag::Counter);
        let cond = m.bin(header, Bin::And, nat, c_ok);
        m.set_phi(c_phi, vec![(k0, entry), (c_next, header)]);
        m.set_phi(m_phi, vec![(init_mask, entry), (m_next, header)]);
        m.terminate(header, Term::CondBr(cond, header, exit));
        m.terminate(exit, Term::Ret);
        m.optimise(ALL);
        assert_eq!(count_tagged_counters(&m), 0, "bitmask loop must elide Tag::Counter");
        let _ = m.write();
    }

    // 2. Unsigned up-counter `i = 0; do { i += 1 } while (i < 16)` with cap=128 -> elided.
    {
        let mut m = Module::default();
        let i32t = m.int(32);
        let void = m.void();
        let sink_ty = m.func_ty(void, vec![i32t]);
        let sink = m.function("sink", sink_ty, None, false);
        let main_ty = m.func_ty(void, vec![]);
        m.function("main", main_ty, None, true);
        let entry = m.new_block();
        let header = m.new_block();
        let exit = m.new_block();
        m.terminate(entry, Term::Br(header));
        let (k0, k1, k16, k128) = (m.i32(0), m.i32(1), m.i32(16), m.i32(128));
        let c_phi = m.phi(header, i32t);
        m.tag(c_phi, Tag::Counter);
        let i_phi = m.phi(header, i32t);
        m.call(header, sink, vec![i_phi]);
        let i_next = m.bin(header, Bin::Add, i_phi, k1);
        let nat = m.cmp(header, pred::IULT, i_next, k16);
        let c_next = m.bin(header, Bin::Add, c_phi, k1);
        m.tag(c_next, Tag::Counter);
        let c_ok = m.cmp(header, pred::IULT, c_next, k128);
        m.tag(c_ok, Tag::Counter);
        let cond = m.bin(header, Bin::And, nat, c_ok);
        m.set_phi(c_phi, vec![(k0, entry), (c_next, header)]);
        m.set_phi(i_phi, vec![(k0, entry), (i_next, header)]);
        m.terminate(header, Term::CondBr(cond, header, exit));
        m.terminate(exit, Term::Ret);
        m.optimise(ALL);
        assert_eq!(count_tagged_counters(&m), 0, "bounded 16-iter up-counter must elide Tag::Counter");
        let _ = m.write();
    }

    // 3. Wrap hazard: down-counter `i = (x & 7); do { i -= 1 } while (i != 0)` -> MUST KEEP
    //    because `init` can be `0`, causing `0 - 1 = 0xFFFF_FFFF != 0`!
    {
        let mut m = Module::default();
        let i32t = m.int(32);
        let void = m.void();
        let rd_ty = m.func_ty(i32t, vec![]);
        let rd = m.function("rd", rd_ty, None, false);
        let sink_ty = m.func_ty(void, vec![i32t]);
        let sink = m.function("sink", sink_ty, None, false);
        let main_ty = m.func_ty(void, vec![]);
        m.function("main", main_ty, None, true);
        let entry = m.new_block();
        let header = m.new_block();
        let exit = m.new_block();
        let (k0, k1, k7, k128) = (m.i32(0), m.i32(1), m.i32(7), m.i32(128));
        let raw = m.call(entry, rd, vec![]);
        let init = m.bin(entry, Bin::And, raw, k7);
        m.terminate(entry, Term::Br(header));
        let c_phi = m.phi(header, i32t);
        m.tag(c_phi, Tag::Counter);
        let i_phi = m.phi(header, i32t);
        m.call(header, sink, vec![i_phi]);
        let i_next = m.bin(header, Bin::Sub, i_phi, k1);
        let nat = m.cmp(header, pred::NE, i_next, k0);
        let c_next = m.bin(header, Bin::Add, c_phi, k1);
        m.tag(c_next, Tag::Counter);
        let c_ok = m.cmp(header, pred::IULT, c_next, k128);
        m.tag(c_ok, Tag::Counter);
        let cond = m.bin(header, Bin::And, nat, c_ok);
        m.set_phi(c_phi, vec![(k0, entry), (c_next, header)]);
        m.set_phi(i_phi, vec![(init, entry), (i_next, header)]);
        m.terminate(header, Term::CondBr(cond, header, exit));
        m.terminate(exit, Term::Ret);
        m.optimise(ALL);
        assert_eq!(count_tagged_counters(&m), 3, "down-counter testing iv_next != 0 with init possibly 0 must keep Tag::Counter");
        let _ = m.write();
    }
}

#[test]
fn max_u32_bound_handles_safe_sub_acyclic_phi_and_nonneg_imin() {
    let mut m = Module::default();
    let i32t = m.int(32);
    let i1t = m.int(1);
    let void = m.void();
    let rd_ty = m.func_ty(i32t, vec![]);
    let rd = m.function("rd", rd_ty, None, false);
    let rdb_ty = m.func_ty(i1t, vec![]);
    let rdb = m.function("rdb", rdb_ty, None, false);
    let bin_ty = m.func_ty(i32t, vec![i32t, i32t, i32t]);
    let bin_i = m.function("dx.op.binary.i32", bin_ty, Some(Attr::ReadNone), false);
    let sink_ty = m.func_ty(void, vec![i1t, i1t, i1t, i1t]);
    let sink = m.function("sink", sink_ty, None, false);
    let main_ty = m.func_ty(void, vec![]);
    m.function("main", main_ty, None, true);
    let b0 = m.new_block();
    let b1 = m.new_block();
    let b2 = m.new_block();
    let b3 = m.new_block();
    let x = m.call(b0, rd, vec![]);
    let c = m.call(b0, rdb, vec![]);
    let (k3, k7, k15, k16, k32, op_imin) = (m.i32(3), m.i32(7), m.i32(15), m.i32(16), m.i32(32), m.i32(38));
    let lo7 = m.bin(b0, Bin::And, x, k7);
    // Safe non-underflowing sub: `15 - (x & 7) <= 15 < 16` -> true.
    let safe_sub = m.bin(b0, Bin::Sub, k15, lo7);
    let cmp_safe_sub = m.cmp(b0, pred::IULT, safe_sub, k16);
    // Potentially underflowing sub: `3 - (x & 7)` -> must NOT fold!
    let bad_sub = m.bin(b0, Bin::Sub, k3, lo7);
    let cmp_bad_sub = m.cmp(b0, pred::IULT, bad_sub, k16);
    // Non-negative `IMin(x & 7, 3)` -> `<= 3 < 16` -> true.
    let safe_imin = m.call(b0, bin_i, vec![op_imin, lo7, k3]);
    let cmp_imin = m.cmp(b0, pred::IULT, safe_imin, k16);
    m.terminate(b0, Term::CondBr(c, b1, b2));
    let v1 = m.bin(b1, Bin::And, x, k15);
    m.terminate(b1, Term::Br(b3));
    let v2 = m.bin(b2, Bin::And, x, k7);
    m.terminate(b2, Term::Br(b3));
    // Acyclic phi joining `x & 15` and `x & 7` -> `<= 15 < 32` -> true.
    let p = m.phi(b3, i32t);
    m.set_phi(p, vec![(v1, b1), (v2, b2)]);
    let cmp_phi = m.cmp(b3, pred::IULT, p, k32);
    m.call(b3, sink, vec![cmp_safe_sub, cmp_bad_sub, cmp_imin, cmp_phi]);
    m.terminate(b3, Term::Ret);
    m.optimise(ALL);

    let call_id = m.blocks[b3]
        .body
        .iter()
        .copied()
        .find(|&id| matches!(m.insts[id as usize].op, Op::Call(f, _) if m.funcs[f as usize].name == "sink"))
        .expect("sink");
    let Op::Call(_, args) = &m.insts[call_id as usize].op else { unreachable!() };
    assert_eq!(m.int_k(args[0]), Some((1, 1)), "15 - (x & 7) < 16 must fold true");
    assert!(matches!(args[1], V::Inst(_)), "3 - (x & 7) < 16 can underflow and must stay");
    assert_eq!(m.int_k(args[2]), Some((1, 1)), "IMin(x & 7, 3) < 16 must fold true");
    assert_eq!(m.int_k(args[3]), Some((1, 1)), "acyclic phi(x & 15, x & 7) < 32 must fold true");
    let _ = m.write();
}

#[test]
fn bypass_guarded_selects_eliminates_chains_and_protects_divisors() {
    let mut m = Module::default();
    let i32t = m.int(32);
    let i1t = m.int(1);
    let void = m.void();
    let rdi_ty = m.func_ty(i32t, vec![]);
    let rdi = m.function("rdi", rdi_ty, None, false);
    let rdb_ty = m.func_ty(i1t, vec![]);
    let rdb = m.function("rdb", rdb_ty, None, false);
    let sink_ty = m.func_ty(void, vec![i32t, i32t]);
    let sink = m.function("sink", sink_ty, None, false);
    let main_ty = m.func_ty(void, vec![]);
    m.function("main", main_ty, None, true);
    let b0 = m.new_block();
    let g = m.call(b0, rdb, vec![]);
    let a = m.call(b0, rdi, vec![]);
    let old1 = m.call(b0, rdi, vec![]);
    let old2 = m.call(b0, rdi, vec![]);
    let k1 = m.i32(1);
    let k7 = m.i32(7);
    // Pure chain: `s1 = select(g, a, old1); add = s1 + 7; s2 = select(g, add, old2)`.
    // Under `g == true`, `add` only needs `a`, bypassing `s1` (and dropping `s1`).
    let s1 = m.select(b0, g, a, old1);
    let add = m.bin(b0, Bin::Add, s1, k7);
    let s2 = m.select(b0, g, add, old2);
    // Trapping divisor protection: `d = select(g, a, 1); q = old2 / d; s3 = select(g, q, old1)`.
    // `UDiv` MUST NOT bypass `d` to `a`, because `a` may be 0 when `!g`.
    let d = m.select(b0, g, a, k1);
    let q = m.bin(b0, Bin::UDiv, old2, d);
    let s3 = m.select(b0, g, q, old1);
    m.call(b0, sink, vec![s2, s3]);
    m.terminate(b0, Term::Ret);
    m.optimise(ALL);

    let selects: usize = m.blocks[b0]
        .body
        .iter()
        .filter(|&&id| matches!(m.insts[id as usize].op, Op::Select(..)))
        .count();
    // `s1` is eliminated; `s2`, `d`, `s3` remain (3 selects).
    assert_eq!(selects, 3, "interior guarded select must bypass while divisor select stays");
    let udiv_id = m.blocks[b0]
        .body
        .iter()
        .copied()
        .find(|&id| matches!(m.insts[id as usize].op, Op::Bin(Bin::UDiv, ..)))
        .expect("udiv");
    let Op::Bin(Bin::UDiv, _, denom) = m.insts[udiv_id as usize].op else { unreachable!() };
    assert!(
        matches!(denom, V::Inst(id) if matches!(m.insts[id as usize].op, Op::Select(..))),
        "UDiv divisor select must not be bypassed"
    );
    let _ = m.write();
}

#[test]
fn pure_lds_barrier_preserves_load_cse_and_merges_adjacent_barriers() {
    let mut m = Module::default();
    let i32t = m.int(32);
    let i8t = m.int(8);
    let f32t = m.float();
    let void = m.void();
    let p_i8 = m.ptr(i8t);
    let handle_t = m.named_struct("dx.types.Handle", vec![p_i8]);
    let resret_t = m.named_struct("dx.types.ResRet.f32", vec![f32t, f32t, f32t, f32t, i32t]);
    let mk_h_ty = m.func_ty(handle_t, vec![]);
    let mk_h = m.function("mk_h", mk_h_ty, Some(Attr::ReadNone), false);
    let load_ty = m.func_ty(resret_t, vec![i32t, handle_t, i32t, i32t, i8t, i32t]);
    let raw_load = m.function("dx.op.rawBufferLoad.f32", load_ty, Some(Attr::ReadOnly), false);
    let bar_ty = m.func_ty(void, vec![i32t, i32t]);
    let bar = m.function("dx.op.barrier", bar_ty, Some(Attr::NoUnwind), false);
    let sink_ty = m.func_ty(void, vec![f32t]);
    let sink = m.function("sink", sink_ty, None, false);
    let main_ty = m.func_ty(void, vec![]);
    m.function("main", main_ty, None, true);
    let b0 = m.new_block();
    let h = m.call(b0, mk_h, vec![]);
    let (op_ld, op_bar) = (m.i32(139), m.i32(80));
    let (k0, k4, k9, k8) = (m.i32(0), m.i32(4), m.i32(9), m.i32(8));
    let m1 = m.int_const(i8t, 1);
    let iu = m.undef(i32t);
    let l1 = m.call(b0, raw_load, vec![op_ld, h, k0, iu, m1, k4]);
    let v1 = m.extract(b0, l1, 0);
    // Two adjacent pure-LDS barriers (`mode = 9` and `mode = 8`) separated only by pure ALU.
    m.call(b0, bar, vec![op_bar, k9]);
    let doubled = m.bin(b0, Bin::Add, v1, v1);
    m.call(b0, bar, vec![op_bar, k8]);
    // Same rawBufferLoad after pure-LDS barrier must CSE with `l1`!
    let l2 = m.call(b0, raw_load, vec![op_ld, h, k0, iu, m1, k4]);
    let v2 = m.extract(b0, l2, 0);
    let sum = m.bin(b0, Bin::Add, doubled, v2);
    m.call(b0, sink, vec![sum]);
    m.terminate(b0, Term::Ret);
    m.optimise(ALL);

    let loads: usize = m.blocks[b0]
        .body
        .iter()
        .filter(|&&id| matches!(m.insts[id as usize].op, Op::Call(f, _) if m.funcs[f as usize].name == "dx.op.rawBufferLoad.f32"))
        .count();
    let bars: Vec<u64> = m.blocks[b0]
        .body
        .iter()
        .filter_map(|&id| match &m.insts[id as usize].op {
            Op::Call(f, args) if m.funcs[*f as usize].name == "dx.op.barrier" => {
                m.int_k(args[1]).map(|(_, v)| v)
            }
            _ => None,
        })
        .collect();
    assert_eq!(loads, 1, "pure-LDS barrier must not invalidate rawBufferLoad CSE");
    assert_eq!(bars, vec![9], "adjacent pure-separated barriers must merge into 9 | 8 = 9");
    let _ = m.write();
}

#[test]
fn coalesce_raw_loads_and_stores_with_alignment_widening() {
    let mut m = Module::default();
    let i32t = m.int(32);
    let i8t = m.int(8);
    let void = m.void();
    let p_i8 = m.ptr(i8t);
    let handle_t = m.named_struct("dx.types.Handle", vec![p_i8]);
    let resret_t = m.named_struct("dx.types.ResRet.i32", vec![i32t, i32t, i32t, i32t, i32t]);
    let mk_h_ty = m.func_ty(handle_t, vec![]);
    let mk_h = m.function("mk_h", mk_h_ty, Some(Attr::ReadNone), false);
    let rdi_ty = m.func_ty(i32t, vec![]);
    let rdi = m.function("rdi", rdi_ty, None, false);
    let load_ty = m.func_ty(resret_t, vec![i32t, handle_t, i32t, i32t, i8t, i32t]);
    let raw_load = m.function("dx.op.rawBufferLoad.i32", load_ty, Some(Attr::ReadOnly), false);
    let store_ty = m.func_ty(void, vec![i32t, handle_t, i32t, i32t, i32t, i32t, i32t, i32t, i8t, i32t]);
    let raw_store = m.function("dx.op.rawBufferStore.i32", store_ty, Some(Attr::NoUnwind), false);
    let main_ty = m.func_ty(void, vec![]);
    m.function("main", main_ty, None, true);
    let b0 = m.new_block();
    let h = m.call(b0, mk_h, vec![]);
    let idx = m.call(b0, rdi, vec![]);
    let (k4, k8, k12) = (m.i32(4), m.i32(8), m.i32(12));
    let base = m.bin(b0, Bin::Shl, idx, k4); // 16-byte aligned!
    let off8 = m.bin(b0, Bin::Add, base, k8);
    let off4 = m.bin(b0, Bin::Add, base, k4);
    let off12 = m.bin(b0, Bin::Add, base, k12);
    let (op_ld, op_st) = (m.i32(139), m.i32(140));
    let (m1, m3) = (m.int_const(i8t, 1), m.int_const(i8t, 3));
    let iu = m.undef(i32t);
    // Two x2 loads at `base+0` and `base+8` -> must merge into 1 x4 load with align=16!
    let l_lo = m.call(b0, raw_load, vec![op_ld, h, base, iu, m3, k4]);
    let l_hi = m.call(b0, raw_load, vec![op_ld, h, off8, iu, m3, k4]);
    let (x0, x1) = (m.extract(b0, l_lo, 0), m.extract(b0, l_lo, 1));
    let (x2, x3) = (m.extract(b0, l_hi, 0), m.extract(b0, l_hi, 1));
    // Four scalar stores (out of offset order) at `base+0, +4, +8, +12` -> must merge into 1 x4 store with align=16!
    m.call(b0, raw_store, vec![op_st, h, off4, iu, x1, iu, iu, iu, m1, k4]);
    m.call(b0, raw_store, vec![op_st, h, base, iu, x0, iu, iu, iu, m1, k4]);
    m.call(b0, raw_store, vec![op_st, h, off12, iu, x3, iu, iu, iu, m1, k4]);
    m.call(b0, raw_store, vec![op_st, h, off8, iu, x2, iu, iu, iu, m1, k4]);
    m.terminate(b0, Term::Ret);
    m.optimise(ALL);

    let loads: Vec<(u64, u64)> = m.blocks[b0]
        .body
        .iter()
        .filter_map(|&id| match &m.insts[id as usize].op {
            Op::Call(f, args) if m.funcs[*f as usize].name == "dx.op.rawBufferLoad.i32" => {
                Some((m.int_k(args[4])?.1, m.int_k(args[5])?.1))
            }
            _ => None,
        })
        .collect();
    let stores: Vec<(u64, u64)> = m.blocks[b0]
        .body
        .iter()
        .filter_map(|&id| match &m.insts[id as usize].op {
            Op::Call(f, args) if m.funcs[*f as usize].name == "dx.op.rawBufferStore.i32" => {
                Some((m.int_k(args[8])?.1, m.int_k(args[9])?.1))
            }
            _ => None,
        })
        .collect();
    assert_eq!(loads, vec![(15, 16)], "2+2 raw loads on 16B base must merge to mask=15, align=16");
    assert_eq!(stores, vec![(15, 16)], "4 scalar raw stores on 16B base must merge to mask=15, align=16");
    let _ = m.write();
}

#[test]
fn clear_uniform_handle_flags_preserves_divergent_and_clears_uniform() {
    let mut m = Module::default();
    let i32t = m.int(32);
    let i1t = m.int(1);
    let i8t = m.int(8);
    let void = m.void();
    let p_i8 = m.ptr(i8t);
    let handle_t = m.named_struct("dx.types.Handle", vec![p_i8]);
    let gid_ty = m.func_ty(i32t, vec![i32t, i32t]);
    let gid = m.function("dx.op.groupId.i32", gid_ty, Some(Attr::ReadNone), false);
    let tid_ty = m.func_ty(i32t, vec![i32t, i32t]);
    let tid = m.function("dx.op.threadId.i32", tid_ty, Some(Attr::ReadNone), false);
    let heap_ty = m.func_ty(handle_t, vec![i32t, i32t, i1t, i1t]);
    let mk_heap = m.function("dx.op.createHandleFromHeap", heap_ty, Some(Attr::ReadNone), false);
    let sink_ty = m.func_ty(void, vec![handle_t, handle_t]);
    let sink = m.function("sink", sink_ty, None, false);
    let main_ty = m.func_ty(void, vec![]);
    m.function("main", main_ty, None, true);
    let b0 = m.new_block();
    let (k0, k3, op_gid, op_tid) = (m.i32(0), m.i32(3), m.i32(94), m.i32(93));
    let g = m.call(b0, gid, vec![op_gid, k0]);
    let t = m.call(b0, tid, vec![op_tid, k0]);
    let u_idx = m.bin(b0, Bin::Add, g, k3);
    let d_idx = m.bin(b0, Bin::Add, g, t);
    let (yes, no, op_heap) = (m.bool(true), m.bool(false), m.i32(218));
    let hu = m.call(b0, mk_heap, vec![op_heap, u_idx, no, yes]);
    let hd = m.call(b0, mk_heap, vec![op_heap, d_idx, no, yes]);
    m.call(b0, sink, vec![hu, hd]);
    m.terminate(b0, Term::Ret);
    m.optimise(ALL);

    let flags: Vec<u64> = m.blocks[b0]
        .body
        .iter()
        .filter_map(|&id| match &m.insts[id as usize].op {
            Op::Call(f, args) if m.funcs[*f as usize].name == "dx.op.createHandleFromHeap" => {
                m.int_k(args[3]).map(|(_, v)| v)
            }
            _ => None,
        })
        .collect();
    assert_eq!(flags, vec![0, 1], "groupId-derived heap handle must clear nonUniform, threadId-derived must keep it");
    let _ = m.write();
}

#[test]
fn fuse_guarded_diamonds_merges_rayquery_state_and_cses_getters() {
    let mut m = Module::default();
    let i32t = m.int(32);
    let i1t = m.int(1);
    let void = m.void();
    let rdi_ty = m.func_ty(i32t, vec![]);
    let rdi = m.function("rdi", rdi_ty, None, false);
    let rdb_ty = m.func_ty(i1t, vec![]);
    let rdb = m.function("rdb", rdb_ty, None, false);
    let rq_ty = m.func_ty(i32t, vec![i32t, i32t]);
    let rq_state = m.function("dx.op.rayQuery_StateScalar.i32", rq_ty, Some(Attr::ReadOnly), false);
    let sink_ty = m.func_ty(void, vec![i32t, i32t]);
    let sink = m.function("sink", sink_ty, None, false);
    let main_ty = m.func_ty(void, vec![]);
    m.function("main", main_ty, None, true);
    let b0 = m.new_block();
    let t1 = m.new_block();
    let j1 = m.new_block();
    let t2 = m.new_block();
    let j2 = m.new_block();
    let rq = m.call(b0, rdi, vec![]);
    let hit = m.call(b0, rdb, vec![]);
    let k0 = m.i32(0);
    let op_id = m.i32(190);
    m.terminate(b0, Term::CondBr(hit, t1, j1));
    let a1 = m.call(t1, rq_state, vec![op_id, rq]);
    m.terminate(t1, Term::Br(j1));
    let p1 = m.phi(j1, i32t);
    m.set_phi(p1, vec![(k0, b0), (a1, t1)]);
    m.terminate(j1, Term::CondBr(hit, t2, j2));
    let a2 = m.call(t2, rq_state, vec![op_id, rq]);
    m.terminate(t2, Term::Br(j2));
    let p2 = m.phi(j2, i32t);
    m.set_phi(p2, vec![(k0, j1), (a2, t2)]);
    m.call(j2, sink, vec![p1, p2]);
    m.terminate(j2, Term::Ret);
    m.optimise(ALL);

    let rq_calls: usize = m
        .blocks
        .iter()
        .flat_map(|b| b.body.iter())
        .filter(|&&id| {
            matches!(m.insts[id as usize].op, Op::Call(f, _) if m.funcs[f as usize].name == "dx.op.rayQuery_StateScalar.i32")
        })
        .count();
    assert_eq!(rq_calls, 1, "consecutive rayQuery_State diamonds must fuse and CSE duplicate getters");
    let _ = m.write();
}

#[test]
fn bool_select_facts_cmp_canon_and_single_use_not_fold() {
    let mut m = Module::default();
    let i32t = m.int(32);
    let i1t = m.int(1);
    let void = m.void();
    let rdi_ty = m.func_ty(i32t, vec![]);
    let rdi = m.function("rdi", rdi_ty, None, false);
    let sink_ty = m.func_ty(void, vec![i1t, i1t]);
    let sink = m.function("sink", sink_ty, None, false);
    let main_ty = m.func_ty(void, vec![]);
    m.function("main", main_ty, None, true);

    let b0 = m.new_block();
    let b_then = m.new_block();
    let b_else = m.new_block();
    let x = m.call(b0, rdi, vec![]);
    let y = m.call(b0, rdi, vec![]);
    let k1 = m.i32(1);
    let k2 = m.i32(2);
    let k0 = m.i32(0);
    let t = m.bool(true);
    let f = m.bool(false);
    // Constant-on-left `1 == x` and `2 == x` are mutually exclusive after canonicalization.
    let eq1 = m.cmp(b0, pred::EQ, k1, x);
    let eq2 = m.cmp(b0, pred::EQ, k2, x);
    let y_nz = m.cmp(b0, pred::NE, k0, y);
    // Single-use `xor(icmp, true)` collapses to inverted predicate.
    let y_eq0 = m.cmp(b0, pred::EQ, y, k0);
    let not_y_eq0 = m.bin(b0, Bin::Xor, y_eq0, t);
    // `select i1 eq1, false, y_nz` encodes `!eq1 & y_nz`.
    let cond = m.select(b0, eq1, f, y_nz);
    // Disjoint `select i1 eq1, false, eq2` simplifies directly to `eq2` (`eq1` and `eq2` disjoint).
    let disj = m.select(b0, eq1, f, eq2);
    m.terminate(b0, Term::CondBr(cond, b_then, b_else));

    // Inside `b_then`, `cond` (`!eq1 & y_nz`) holds => `eq1 == false` and `y_nz == true`,
    // so `select(eq1, false, not_y_eq0)` must fold all the way to constant `true`!
    let in_then = m.select(b_then, eq1, f, not_y_eq0);
    m.call(b_then, sink, vec![in_then, disj]);
    m.terminate(b_then, Term::Ret);
    m.terminate(b_else, Term::Ret);

    m.optimise(ALL);

    // Check `b_then`'s sink first arg folded to `true` and no `Xor` survived.
    let has_xor = m
        .blocks
        .iter()
        .flat_map(|b| b.body.iter())
        .any(|&id| matches!(m.insts[id as usize].op, Op::Bin(Bin::Xor, ..)));
    assert!(!has_xor, "single-use xor(cmp, true) must fold to inverted cmp");
    let sink_call = m.blocks[b_then]
        .body
        .iter()
        .find_map(|&id| match &m.insts[id as usize].op {
            Op::Call(fid, args) if m.funcs[*fid as usize].name == "sink" => Some(args.clone()),
            _ => None,
        })
        .expect("sink call");
    assert_eq!(m.int_k(sink_call[0]), Some((1, 1)), "select i1 facts must fold in_then to true");
    assert_eq!(sink_call[1], eq2, "disjoint constant-on-left eq1/eq2 select must fold to eq2");
    let _ = m.write();
}

#[test]
fn hoist_heap_cbv_requires_must_exec_and_cascades_bit_exact_f32() {
    let mut m = Module::default();
    let i32t = m.int(32);
    let i1t = m.int(1);
    let f32t = m.float();
    let void = m.void();
    let handle_ty = m.named_struct("dx.types.Handle", vec![i32t]);
    let props_ty = m.named_struct("dx.types.ResourceProperties", vec![i32t, i32t]);
    let cbv_ret_ty = m.named_struct("dx.types.CBufRet.f32", vec![f32t, f32t, f32t, f32t]);

    let create_heap_ty = m.func_ty(handle_ty, vec![i32t, i32t, i1t, i1t]);
    let create_heap = m.function("dx.op.createHandleFromHeap", create_heap_ty, Some(Attr::ReadNone), false);
    let annotate_ty = m.func_ty(handle_ty, vec![i32t, handle_ty, props_ty]);
    let annotate = m.function("dx.op.annotateHandle", annotate_ty, Some(Attr::ReadNone), false);
    let cbv_load_ty = m.func_ty(cbv_ret_ty, vec![i32t, handle_ty, i32t]);
    let cbv_load = m.function("dx.op.cbufferLoadLegacy.f32", cbv_load_ty, Some(Attr::ReadOnly), false);
    let fmad_ty = m.func_ty(f32t, vec![i32t, f32t, f32t, f32t]);
    let fmad = m.function("dx.op.tertiary.f32", fmad_ty, Some(Attr::ReadNone), false);
    let rdi_ty = m.func_ty(i32t, vec![]);
    let rdi = m.function("rdi", rdi_ty, None, false);
    let sink_ty = m.func_ty(void, vec![f32t]);
    let sink = m.function("sink", sink_ty, None, false);
    let main_ty = m.func_ty(void, vec![]);
    m.function("main", main_ty, None, true);

    let k0 = m.i32(0);
    let k1 = m.i32(1);
    let k2 = m.i32(2);
    let k3 = m.i32(3);
    let k10 = m.i32(10);
    let k46 = m.i32(46);
    let k_false = m.bool(false);
    let k13 = m.i32(13); // ResourceKind::CBuffer
    let k12 = m.i32(12); // ResourceKind::RawBuffer (not CBuffer)
    let cbv_props = m.aggregate(props_ty, &[k13, k0]);
    let raw_props = m.aggregate(props_ty, &[k12, k0]);

    let entry = m.new_block();
    let head = m.new_block();
    let cond_blk = m.new_block();
    let latch = m.new_block();
    let exit = m.new_block();

    let idx_a = m.call(entry, rdi, vec![]);
    let idx_b = m.call(entry, rdi, vec![]);
    let idx_c = m.call(entry, rdi, vec![]);
    let idx_d = m.call(entry, rdi, vec![]);
    // Dominating live deref of `h_dom` in `entry` (proves `h_dom` is valid on all lanes).
    let raw_dom = m.call(entry, create_heap, vec![k0, idx_c, k_false, k_false]);
    let h_dom = m.call(entry, annotate, vec![k0, raw_dom, cbv_props]);
    let dom_pre = m.call(entry, cbv_load, vec![k0, h_dom, k0]);
    let dom_pre_x = m.extract(entry, dom_pre, 0);
    m.terminate(entry, Term::Br(head));

    // Loop header (unconditionally reached from `entry` via `Br(head)`):
    let iv = m.phi(head, i32t);
    // 1. Unconditional heap CBV + pure IEEE-754 f32 cascade (`Add`, `FMad`) -> MUST hoist to `entry`!
    let raw_uncond = m.call(head, create_heap, vec![k0, idx_a, k_false, k_false]);
    let h_uncond = m.call(head, annotate, vec![k0, raw_uncond, cbv_props]);
    let ld_uncond = m.call(head, cbv_load, vec![k0, h_uncond, k1]);
    let ex_x = m.extract(head, ld_uncond, 0);
    let ex_y = m.extract(head, ld_uncond, 1);
    let fsum = m.bin(head, Bin::Add, ex_x, ex_y);
    let fmad_v = m.call(head, fmad, vec![k46, fsum, ex_x, dom_pre_x]);
    // 2. Non-CBV (`RawBuffer = 12`) -> MUST NOT hoist!
    let raw_noncbv = m.call(head, create_heap, vec![k0, idx_d, k_false, k_false]);
    let h_noncbv = m.call(head, annotate, vec![k0, raw_noncbv, raw_props]);
    let ld_noncbv = m.call(head, cbv_load, vec![k0, h_noncbv, k0]);
    let noncbv_x = m.extract(head, ld_noncbv, 0);
    let take_cond = m.cmp(head, pred::NE, iv, k0);
    m.terminate(head, Term::CondBr(take_cond, cond_blk, latch));

    // Conditional block inside loop:
    // 3. `h_cond` has NO dominating deref -> MUST NOT hoist (zero speculation)!
    let raw_cond = m.call(cond_blk, create_heap, vec![k0, idx_b, k_false, k_false]);
    let h_cond = m.call(cond_blk, annotate, vec![k0, raw_cond, cbv_props]);
    let ld_cond = m.call(cond_blk, cbv_load, vec![k0, h_cond, k2]);
    let cond_x = m.extract(cond_blk, ld_cond, 0);
    // 4. `h_dom` had an earlier deref at offset 0, but offset 3 is behind a
    //    conditional branch -> MUST NOT speculatively hoist!
    let ld_dom2 = m.call(cond_blk, cbv_load, vec![k0, h_dom, k3]);
    let dom2_x = m.extract(cond_blk, ld_dom2, 0);
    let cond_sum = m.bin(cond_blk, Bin::Add, cond_x, dom2_x);
    m.call(cond_blk, sink, vec![cond_sum]);
    m.terminate(cond_blk, Term::Br(latch));

    let next_iv = m.bin(latch, Bin::Add, iv, k1);
    let more = m.cmp(latch, pred::IULT, next_iv, k10);
    let head_sum = m.bin(latch, Bin::Add, fmad_v, noncbv_x);
    m.call(latch, sink, vec![head_sum]);
    m.terminate(latch, Term::CondBr(more, head, exit));
    m.set_phi(iv, vec![(k0, entry), (next_iv, latch)]);
    m.terminate(exit, Term::Ret);

    assert!(m.hoist_handles());

    let in_block = |m: &Module, b: usize, v: V| -> bool {
        let V::Inst(id) = v else { return false };
        m.blocks[b].body.contains(&id)
    };
    assert!(in_block(&m, entry, ld_uncond), "unconditional heap CBV must hoist to entry");
    assert!(in_block(&m, entry, fsum), "f32 Add consumer must cascade to entry");
    assert!(in_block(&m, entry, fmad_v), "f32 FMad consumer must cascade to entry");
    assert!(in_block(&m, cond_blk, ld_dom2), "conditional cross-offset heap CBV must NOT speculatively hoist");
    assert!(in_block(&m, cond_blk, ld_cond), "unproven conditional heap CBV must NOT hoist");
    assert!(in_block(&m, head, ld_noncbv), "non-CBuffer annotated handle must NOT hoist");
    let _ = m.write();
}

#[test]
fn coalesce_raw_buffer_loads_mixed_f32_and_i32_with_bitcasts_and_guards() {
    let mut m = Module::default();
    let i32_t = m.int(32);
    let i8_t = m.int(8);
    let f32_t = m.float();
    let void = m.void();
    let p_i8 = m.ptr_in(i8_t, 0);
    let handle_t = m.named_struct("dx.types.Handle", vec![p_i8]);
    let res_f32 = m.named_struct("dx.types.ResRet.f32", vec![f32_t, f32_t, f32_t, f32_t, i32_t]);
    let res_i32 = m.named_struct("dx.types.ResRet.i32", vec![i32_t, i32_t, i32_t, i32_t, i32_t]);
    let ty_rd_i = m.func_ty(i32_t, vec![]);
    let ty_rd_h = m.func_ty(handle_t, vec![]);
    let ty_load_f = m.func_ty(res_f32, vec![i32_t, handle_t, i32_t, i32_t, i8_t, i32_t]);
    let ty_load_i = m.func_ty(res_i32, vec![i32_t, handle_t, i32_t, i32_t, i8_t, i32_t]);
    let ty_store_i = m.func_ty(void, vec![i32_t, handle_t, i32_t, i32_t, i32_t]);
    let ty_sink = m.func_ty(void, vec![f32_t, i32_t]);
    let rd_i = m.function("rd_i", ty_rd_i, None, false);
    let rd_h = m.function("rd_h", ty_rd_h, None, false);
    let raw_f = m.function("dx.op.rawBufferLoad.f32", ty_load_f, Some(Attr::ReadOnly), false);
    let raw_i = m.function("dx.op.rawBufferLoad.i32", ty_load_i, Some(Attr::ReadOnly), false);
    let raw_store = m.function("dx.op.rawBufferStore.i32", ty_store_i, None, false);
    let sink = m.function("sink", ty_sink, None, false);
    let main_ty = m.func_ty(void, vec![]);
    m.function("main", main_ty, None, true);

    let b0 = m.new_block();
    let b1 = m.new_block();
    let h = m.call(b0, rd_h, vec![]);
    let idx = m.call(b0, rd_i, vec![]);
    let (op_load, op_store) = (m.i32(139), m.i32(140));
    let (undef, mask1, mask3, align4) = (
        m.undef(i32_t),
        m.int_const(i8_t, 1),
        m.int_const(i8_t, 3),
        m.i32(4),
    );
    let (k0, k4, k8, k12, k16, k20, k32, k36) = (
        m.i32(0),
        m.i32(4),
        m.i32(8),
        m.i32(12),
        m.i32(16),
        m.i32(20),
        m.i32(32),
        m.i32(36),
    );
    let base16 = m.bin(b0, Bin::Shl, idx, k4);

    // 1. f32-first mixed 4-dword run: [f32 vec2 @ +0, i32 scalar @ +8, f32 scalar @ +12]
    //    with one float consumer in a dominated successor block `b1` -> single wide
    //    `rawBufferLoad.i32` (`mask = 15`), bitcasts ONLY for float consumers.
    let lf0 = m.call(b0, raw_f, vec![op_load, h, base16, undef, mask3, align4]);
    let a8 = m.bin(b0, Bin::Add, base16, k8);
    let li2 = m.call(b0, raw_i, vec![op_load, h, a8, undef, mask1, align4]);
    let a12 = m.bin(b0, Bin::Add, base16, k12);
    let lf3 = m.call(b0, raw_f, vec![op_load, h, a12, undef, mask1, align4]);
    let f_x = m.extract(b0, lf0, 0);
    let f_y = m.extract(b0, lf0, 1);
    let i_z = m.extract(b0, li2, 0);

    // 2. i32-first mixed 2-dword run: [i32 @ +16, f32 @ +20] -> single wide `rawBufferLoad.i32` (`mask = 3`).
    let a16 = m.bin(b0, Bin::Add, base16, k16);
    let a20 = m.bin(b0, Bin::Add, base16, k20);
    let g_i0 = m.call(b0, raw_i, vec![op_load, h, a16, undef, mask1, align4]);
    let g_f1 = m.call(b0, raw_f, vec![op_load, h, a20, undef, mask1, align4]);
    let gi_x = m.extract(b0, g_i0, 0);
    let gf_y = m.extract(b0, g_f1, 0);

    // 3. Negative: status extract (lane == 4) on one load MUST prevent mixed coalescing!
    let a32 = m.bin(b0, Bin::Add, base16, k32);
    let a36 = m.bin(b0, Bin::Add, base16, k36);
    let s_i = m.call(b0, raw_i, vec![op_load, h, a32, undef, mask1, align4]);
    let s_f = m.call(b0, raw_f, vec![op_load, h, a36, undef, mask1, align4]);
    let si_v = m.extract(b0, s_i, 0);
    let si_stat = m.extract(b0, s_i, 4);
    let sf_v = m.extract(b0, s_f, 0);

    // 4. Negative: intervening aliasing store prevents mixed coalescing!
    let w_f = m.call(b0, raw_f, vec![op_load, h, k0, undef, mask1, align4]);
    m.call(b0, raw_store, vec![op_store, h, k4, undef, si_stat]);
    let w_i = m.call(b0, raw_i, vec![op_load, h, k4, undef, mask1, align4]);
    let wf_v = m.extract(b0, w_f, 0);
    let wi_v = m.extract(b0, w_i, 0);

    m.terminate(b0, Term::Br(b1));
    // Cross-block extract of `lf3` in dominated successor `b1`:
    let f_w = m.extract(b1, lf3, 0);
    let fsum0 = m.bin(b1, Bin::Add, f_x, f_y);
    let fsum1 = m.bin(b1, Bin::Add, fsum0, f_w);
    let fsum2 = m.bin(b1, Bin::Add, fsum1, gf_y);
    let fsum3 = m.bin(b1, Bin::Add, fsum2, sf_v);
    let fsum4 = m.bin(b1, Bin::Add, fsum3, wf_v);
    let isum0 = m.bin(b1, Bin::Add, i_z, gi_x);
    let isum1 = m.bin(b1, Bin::Add, isum0, si_v);
    let isum2 = m.bin(b1, Bin::Add, isum1, wi_v);
    m.call(b1, sink, vec![fsum4, isum2]);
    m.terminate(b1, Term::Ret);

    m.optimise(LOADS | DEAD);

    let V::Func(f32_id) = raw_f else { unreachable!() };
    let V::Func(i32_id) = raw_i else { unreachable!() };
    let mut f_masks = Vec::new();
    let mut i_masks = Vec::new();
    for &id in &m.blocks[b0].body {
        if let Op::Call(f, args) = &m.insts[id as usize].op {
            if *f == f32_id {
                f_masks.push(m.int_k(args[4]).unwrap().1);
            } else if *f == i32_id {
                i_masks.push(m.int_k(args[4]).unwrap().1);
            }
        }
    }
    // Coalesced: 4-dword mixed (mask=15) + 2-dword mixed (mask=3) as i32;
    // Uncoalesced: status-checked (i32 mask=1, f32 mask=1) + store-split (f32 mask=1, i32 mask=1).
    assert_eq!(i_masks, vec![15, 3, 1, 1], "mixed f32/i32 runs must coalesce into wide rawBufferLoad.i32");
    assert_eq!(f_masks, vec![1, 1], "only uncoalescable f32 loads should remain");

    // Verify cross-block float extract `f_w` in `b1` was rewritten to `Bitcast(new_extract)`
    // with `new_extract` inserted immediately before `f_w` in `b1`.
    let V::Inst(fw_id) = f_w else { unreachable!() };
    let fw_pos = m.blocks[b1].body.iter().position(|&id| id == fw_id).expect("f_w in b1");
    assert!(fw_pos >= 1, "new i32 extract must precede rewritten f_w bitcast in b1");
    let Op::Cast(Cast::Bitcast, V::Inst(ex_before)) = m.insts[fw_id as usize].op else {
        panic!("f_w must be rewritten to Bitcast");
    };
    assert_eq!(m.blocks[b1].body[fw_pos - 1], ex_before);
    assert_eq!(m.insts[fw_id as usize].ty, f32_t);
    assert_eq!(m.insts[ex_before as usize].ty, i32_t);
    assert!(matches!(m.insts[ex_before as usize].op, Op::Extract(_, 3)));

    // Verify i32 consumer `i_z` was NOT given an unnecessary bitcast.
    let V::Inst(iz_id) = i_z else { unreachable!() };
    assert!(matches!(m.insts[iz_id as usize].op, Op::Extract(_, 2)));

    let _ = m.write();
}

#[test]
fn clear_uniform_handle_flags_binding_readonly_and_divergent_wave_soundness() {
    let mut m = Module::default();
    let i32t = m.int(32);
    let i8t = m.int(8);
    let i1t = m.int(1);
    let void = m.void();
    let p_i8 = m.ptr(i8t);
    let handle_t = m.named_struct("dx.types.Handle", vec![p_i8]);
    let bind_t = m.named_struct("dx.types.ResBind", vec![i32t, i32t, i32t, i8t]);
    let res_i32 = m.named_struct("dx.types.ResRet.i32", vec![i32t, i32t, i32t, i32t, i32t]);

    let gid_ty = m.func_ty(i32t, vec![i32t, i32t]);
    let tid_ty = m.func_ty(i32t, vec![i32t, i32t]);
    let wrlf_ty = m.func_ty(i32t, vec![i32t, i32t]);
    let bind_fn_ty = m.func_ty(handle_t, vec![i32t, bind_t, i32t, i1t]);
    let heap_fn_ty = m.func_ty(handle_t, vec![i32t, i32t, i1t, i1t]);
    let load_ty = m.func_ty(res_i32, vec![i32t, handle_t, i32t, i32t, i8t, i32t]);
    let sink_ty = m.func_ty(void, vec![handle_t, handle_t, handle_t, handle_t, handle_t]);

    let gid = m.function("dx.op.groupId.i32", gid_ty, Some(Attr::ReadNone), false);
    let tid = m.function("dx.op.threadId.i32", tid_ty, Some(Attr::ReadNone), false);
    // Match production `emit/lower.rs` (`Attr::NoUnwind`, NOT `ReadNone`) so
    // dominator-tree CSE never silently eliminates the divergent-branch wave op.
    let wrlf = m.function("dx.op.waveReadLaneFirst.i32", wrlf_ty, Some(Attr::NoUnwind), false);
    let mk_bind = m.function("dx.op.createHandleFromBinding", bind_fn_ty, Some(Attr::ReadNone), false);
    let mk_heap = m.function("dx.op.createHandleFromHeap", heap_fn_ty, Some(Attr::ReadNone), false);
    let raw_load = m.function("dx.op.rawBufferLoad.i32", load_ty, Some(Attr::ReadOnly), false);
    let sink = m.function("sink", sink_ty, None, false);
    let main_ty = m.func_ty(void, vec![]);
    m.function("main", main_ty, None, true);

    let b0 = m.new_block();
    let b_then = m.new_block();
    let b_else = m.new_block();
    let b_join = m.new_block();

    let (k0, k4, k1, op_gid, op_tid, op_wrlf, op_bind, op_heap, op_load) = (
        m.i32(0),
        m.i32(4),
        m.i32(1),
        m.i32(94),
        m.i32(93),
        m.i32(118),
        m.i32(217),
        m.i32(218),
        m.i32(139),
    );
    let (yes, no, undef, mask1) = (m.bool(true), m.bool(false), m.undef(i32t), m.int_const(i8t, 1));
    let g = m.call(b0, gid, vec![op_gid, k0]);
    let t = m.call(b0, tid, vec![op_tid, k0]);

    let (k10, c_srv, c_uav) = (m.i32(10), m.int_const(i8t, 0), m.int_const(i8t, 1));
    // 1. Unannotated SRV binding (class=0, lower=0 <= upper=10) -> read-only ->
    //    uniform rawBufferLoad propagates uniformity to clear downstream heap nonUniform.
    let srv_bind = m.aggregate(bind_t, &[k0, k10, k0, c_srv]);
    let h_srv = m.call(b0, mk_bind, vec![op_bind, srv_bind, g, yes]);
    let ld_srv = m.call(b0, raw_load, vec![op_load, h_srv, k0, undef, mask1, k4]);
    let idx_srv = m.extract(b0, ld_srv, 0);
    let heap_from_srv = m.call(b0, mk_heap, vec![op_heap, idx_srv, no, yes]);

    // 2. Unannotated UAV binding (class=1) -> writable -> rawBufferLoad MUST NOT
    //    be treated as read-only uniform, so downstream heap keeps nonUniform=true!
    let uav_bind = m.aggregate(bind_t, &[k0, k10, k0, c_uav]);
    let h_uav = m.call(b0, mk_bind, vec![op_bind, uav_bind, g, yes]);
    let ld_uav = m.call(b0, raw_load, vec![op_load, h_uav, k0, undef, mask1, k4]);
    let idx_uav = m.extract(b0, ld_uav, 0);
    let heap_from_uav = m.call(b0, mk_heap, vec![op_heap, idx_uav, no, yes]);

    // 3. Uniform-CF waveReadLaneFirst in `b0` -> safe to clear nonUniform=false.
    let u_wave = m.call(b0, wrlf, vec![op_wrlf, t]);
    let heap_from_unif_wave = m.call(b0, mk_heap, vec![op_heap, u_wave, no, yes]);

    // 4. Divergent branch + merge: waveReadLaneFirst inside divergent `b_then`
    //    and PHI at divergent `b_join` MUST strictly preserve nonUniform=true!
    let div_cond = m.cmp(b0, pred::EQ, t, k0);
    m.terminate(b0, Term::CondBr(div_cond, b_then, b_else));

    let div_wave = m.call(b_then, wrlf, vec![op_wrlf, t]);
    let heap_in_div_branch = m.call(b_then, mk_heap, vec![op_heap, div_wave, no, yes]);
    m.terminate(b_then, Term::Br(b_join));

    m.terminate(b_else, Term::Br(b_join));

    let phi_idx = m.phi(b_join, i32t);
    m.set_phi(phi_idx, vec![(div_wave, b_then), (k1, b_else)]);
    let heap_at_div_merge = m.call(b_join, mk_heap, vec![op_heap, phi_idx, no, yes]);
    let phi_h = m.phi(b_join, handle_t);
    m.set_phi(phi_h, vec![(heap_in_div_branch, b_then), (heap_from_srv, b_else)]);
    m.call(
        b_join,
        sink,
        vec![heap_from_srv, heap_from_uav, heap_from_unif_wave, phi_h, heap_at_div_merge],
    );
    m.terminate(b_join, Term::Ret);

    m.optimise(ALL);

    let non_unif = |m: &Module, v: V| -> u64 {
        let V::Inst(id) = v else { panic!("expected inst") };
        let Op::Call(_, args) = &m.insts[id as usize].op else { panic!("expected call") };
        m.int_k(args[3]).unwrap().1
    };
    let inst_in_block = |m: &Module, b: usize, v: V| -> bool {
        let V::Inst(id) = v else { return false };
        m.blocks[b].body.contains(&id)
    };
    let heap_idx_arg = |m: &Module, v: V| -> V {
        let V::Inst(id) = v else { panic!("expected inst") };
        let Op::Call(_, args) = &m.insts[id as usize].op else { panic!("expected call") };
        args[1]
    };

    // Verify the CFG, wave ops, handle index operands, and divergent PHI all
    // survived optimisation intact (not silently CSE'd or pruned away).
    let reached = m.reached();
    assert!(reached[b0] && reached[b_then] && reached[b_else] && reached[b_join]);
    assert_ne!(u_wave, div_wave);
    assert!(inst_in_block(&m, b0, u_wave), "uniform-CF wave op must survive in b0");
    assert!(inst_in_block(&m, b_then, div_wave), "divergent-CF wave op must survive in b_then");
    assert!(inst_in_block(&m, b0, heap_from_unif_wave), "uniform wave handle must survive in b0");
    assert!(inst_in_block(&m, b_then, heap_in_div_branch), "divergent wave handle must survive in b_then");
    assert!(inst_in_block(&m, b_join, heap_at_div_merge), "divergent merge handle must survive in b_join");
    assert_eq!(heap_idx_arg(&m, heap_from_unif_wave), u_wave);
    assert_eq!(heap_idx_arg(&m, heap_in_div_branch), div_wave);
    assert_eq!(heap_idx_arg(&m, heap_at_div_merge), phi_idx);
    let V::Inst(phi_id) = phi_idx else { unreachable!() };
    assert!(m.blocks[b_join].phis.contains(&phi_id), "divergent PHI must survive in b_join");
    assert!(
        matches!(&m.insts[phi_id as usize].op, Op::Phi(inc) if inc.contains(&(div_wave, b_then)) && inc.contains(&(k1, b_else))),
        "divergent PHI must keep incoming (div_wave, b_then) and (k1, b_else)"
    );

    assert_eq!(non_unif(&m, h_srv), 0, "SRV binding with uniform index clears nonUniform");
    assert_eq!(non_unif(&m, h_uav), 0, "UAV binding itself has uniform index");
    assert_eq!(non_unif(&m, heap_from_srv), 0, "load from unannotated SRV binding propagates uniformity");
    assert_eq!(non_unif(&m, heap_from_uav), 1, "load from unannotated UAV binding MUST keep nonUniform=true");
    assert_eq!(non_unif(&m, heap_from_unif_wave), 0, "uniform-CF waveReadLaneFirst clears nonUniform");
    assert_eq!(non_unif(&m, heap_in_div_branch), 1, "divergent-CF waveReadLaneFirst MUST keep nonUniform=true");
    assert_eq!(non_unif(&m, heap_at_div_merge), 1, "divergent-merge PHI MUST keep nonUniform=true");
    let _ = m.write();
}

#[test]
fn post_rebranch_clears_uniform_handle_and_coalesces_raw_loads() {
    let mut m = Module::default();
    let i32t = m.int(32);
    let i8t = m.int(8);
    let i1t = m.int(1);
    let f32t = m.float();
    let void = m.void();
    let p_i8 = m.ptr(i8t);
    let handle_t = m.named_struct("dx.types.Handle", vec![p_i8]);
    let res_f32 = m.named_struct("dx.types.ResRet.f32", vec![f32t, f32t, f32t, f32t, i32t]);
    let res_i32 = m.named_struct("dx.types.ResRet.i32", vec![i32t, i32t, i32t, i32t, i32t]);

    let gid_ty = m.func_ty(i32t, vec![i32t, i32t]);
    let tid_ty = m.func_ty(i32t, vec![i32t, i32t]);
    let heap_ty = m.func_ty(handle_t, vec![i32t, i32t, i1t, i1t]);
    let load_f_ty = m.func_ty(res_f32, vec![i32t, handle_t, i32t, i32t, i8t, i32t]);
    let load_i_ty = m.func_ty(res_i32, vec![i32t, handle_t, i32t, i32t, i8t, i32t]);
    let sink_ty = m.func_ty(void, vec![f32t, i32t]);

    let gid = m.function("dx.op.groupId.i32", gid_ty, Some(Attr::ReadNone), false);
    let tid = m.function("dx.op.threadId.i32", tid_ty, Some(Attr::ReadNone), false);
    let mk_heap = m.function("dx.op.createHandleFromHeap", heap_ty, Some(Attr::ReadNone), false);
    let raw_f = m.function("dx.op.rawBufferLoad.f32", load_f_ty, Some(Attr::ReadOnly), false);
    let raw_i = m.function("dx.op.rawBufferLoad.i32", load_i_ty, Some(Attr::ReadOnly), false);
    let sink = m.function("sink", sink_ty, None, false);
    let main_ty = m.func_ty(void, vec![]);
    m.function("main", main_ty, None, true);

    let b0 = m.new_block();
    let (k0, k4, k8, k12, op_gid, op_tid, op_heap, op_load) = (
        m.i32(0),
        m.i32(4),
        m.i32(8),
        m.i32(12),
        m.i32(94),
        m.i32(93),
        m.i32(218),
        m.i32(139),
    );
    let (yes, no, undef, mask1, f0) = (
        m.bool(true),
        m.bool(false),
        m.undef(i32t),
        m.int_const(i8t, 1),
        m.f32(0.0f32.to_bits()),
    );

    let g = m.call(b0, gid, vec![op_gid, k0]);
    let t = m.call(b0, tid, vec![op_tid, k0]);
    let guard = m.cmp(b0, pred::NE, t, k0);
    let base16 = m.bin(b0, Bin::Shl, t, k4);

    // Before `rebranch_guarded_clusters`: `sel_idx = select(guard, g, t)` is divergent,
    // and `sel_a0..12` hide the contiguous `(base16 + 0/+4/+8/+12)` quad!
    // After `rebranch_guarded_clusters` (`n_reads = 4 >= 4`) + `bypass_guarded_selects`,
    // inside the `then` branch `guard == true` collapses `sel_idx -> g` (uniform!) and
    // `sel_a0..12 -> base16 + 0/+4/+8/+12` so post-rebranch passes clear `nonUniform`
    // and coalesce all 4 mixed `f32`/`i32` loads into one `rawBufferLoad.i32` (`mask = 15`)!
    let sel_idx = m.select(b0, guard, g, t);
    let h = m.call(b0, mk_heap, vec![op_heap, sel_idx, no, yes]);
    let a4 = m.bin(b0, Bin::Add, base16, k4);
    let a8 = m.bin(b0, Bin::Add, base16, k8);
    let a12 = m.bin(b0, Bin::Add, base16, k12);
    let sel_a0 = m.select(b0, guard, base16, t);
    let sel_a4 = m.select(b0, guard, a4, t);
    let sel_a8 = m.select(b0, guard, a8, t);
    let sel_a12 = m.select(b0, guard, a12, t);
    let lf0 = m.call(b0, raw_f, vec![op_load, h, sel_a0, undef, mask1, k4]);
    let li1 = m.call(b0, raw_i, vec![op_load, h, sel_a4, undef, mask1, k4]);
    let lf2 = m.call(b0, raw_f, vec![op_load, h, sel_a8, undef, mask1, k4]);
    let li3 = m.call(b0, raw_i, vec![op_load, h, sel_a12, undef, mask1, k4]);
    let ex_f0 = m.extract(b0, lf0, 0);
    let ex_i1 = m.extract(b0, li1, 0);
    let ex_f2 = m.extract(b0, lf2, 0);
    let ex_i3 = m.extract(b0, li3, 0);
    let sum_f = m.bin(b0, Bin::Add, ex_f0, ex_f2);
    let sum_i = m.bin(b0, Bin::Add, ex_i1, ex_i3);
    let out_f = m.select(b0, guard, sum_f, f0);
    let out_i = m.select(b0, guard, sum_i, k0);
    m.call(b0, sink, vec![out_f, out_i]);
    m.terminate(b0, Term::Ret);

    m.optimise(ALL);

    let mut heap_nonunif = Vec::new();
    let mut raw_loads: Vec<(String, u64)> = Vec::new();
    for blk in &m.blocks {
        for &id in &blk.body {
            if let Op::Call(f, args) = &m.insts[id as usize].op {
                let name = m.funcs[*f as usize].name.as_str();
                if name == "dx.op.createHandleFromHeap" {
                    heap_nonunif.push(m.int_k(args[3]).unwrap().1);
                } else if name.starts_with("dx.op.rawBufferLoad.") {
                    raw_loads.push((name.to_string(), m.int_k(args[4]).unwrap().1));
                }
            }
        }
    }
    assert_eq!(heap_nonunif, vec![0], "post-rebranch clear_uniform_handle_flags must clear nonUniform");
    assert_eq!(
        raw_loads,
        vec![("dx.op.rawBufferLoad.i32".to_string(), 15)],
        "post-rebranch coalesce_raw_buffer_loads must coalesce the collapsed mixed f32+i32 quad"
    );
    let _ = m.write();
}

#[test]
fn rebranch_moving_entry_wave_op_into_divergent_merge_keeps_nonuniform() {
    let mut m = Module::default();
    let i32t = m.int(32);
    let i8t = m.int(8);
    let i1t = m.int(1);
    let f32t = m.float();
    let void = m.void();
    let p_i8 = m.ptr(i8t);
    let handle_t = m.named_struct("dx.types.Handle", vec![p_i8]);
    let res_f32 = m.named_struct("dx.types.ResRet.f32", vec![f32t, f32t, f32t, f32t, i32t]);

    let gid_ty = m.func_ty(i32t, vec![i32t, i32t]);
    let tid_ty = m.func_ty(i32t, vec![i32t, i32t]);
    let wrlf_ty = m.func_ty(i32t, vec![i32t, i32t]);
    let heap_ty = m.func_ty(handle_t, vec![i32t, i32t, i1t, i1t]);
    let load_f_ty = m.func_ty(res_f32, vec![i32t, handle_t, i32t, i32t, i8t, i32t]);
    let sink_ty = m.func_ty(void, vec![f32t, handle_t]);

    let gid = m.function("dx.op.groupId.i32", gid_ty, Some(Attr::ReadNone), false);
    let tid = m.function("dx.op.threadId.i32", tid_ty, Some(Attr::ReadNone), false);
    let wrlf = m.function("dx.op.waveReadLaneFirst.i32", wrlf_ty, Some(Attr::NoUnwind), false);
    let mk_heap = m.function("dx.op.createHandleFromHeap", heap_ty, Some(Attr::ReadNone), false);
    let raw_f = m.function("dx.op.rawBufferLoad.f32", load_f_ty, Some(Attr::ReadOnly), false);
    let sink = m.function("sink", sink_ty, None, false);
    let main_ty = m.func_ty(void, vec![]);
    m.function("main", main_ty, None, true);

    let b0 = m.new_block();
    let (k0, k4, k8, k12, op_gid, op_tid, op_wrlf, op_heap, op_load) = (
        m.i32(0),
        m.i32(4),
        m.i32(8),
        m.i32(12),
        m.i32(94),
        m.i32(93),
        m.i32(118),
        m.i32(218),
        m.i32(139),
    );
    let (yes, no, undef, mask1, f0) = (
        m.bool(true),
        m.bool(false),
        m.undef(i32t),
        m.int_const(i8t, 1),
        m.f32(0.0f32.to_bits()),
    );

    let g = m.call(b0, gid, vec![op_gid, k0]);
    let t = m.call(b0, tid, vec![op_tid, k0]);
    let guard = m.cmp(b0, pred::NE, t, k0);
    let base16 = m.bin(b0, Bin::Shl, t, k4);
    let h_pre = m.call(b0, mk_heap, vec![op_heap, g, no, no]);

    // Guarded 4-read cluster in `b0`: `rebranch_guarded_clusters()` splits `b0` into
    // `b0 -> CondBr(guard, then_b, merge_b)` and moves the tail (including `w_tail`
    // and `h_tail`) into `merge_b`, which is a divergent merge (`uniform_cf == false`)!
    let a4 = m.bin(b0, Bin::Add, base16, k4);
    let a8 = m.bin(b0, Bin::Add, base16, k8);
    let a12 = m.bin(b0, Bin::Add, base16, k12);
    let s0 = m.select(b0, guard, base16, t);
    let s4 = m.select(b0, guard, a4, t);
    let s8 = m.select(b0, guard, a8, t);
    let s12 = m.select(b0, guard, a12, t);
    let l0 = m.call(b0, raw_f, vec![op_load, h_pre, s0, undef, mask1, k4]);
    let l1 = m.call(b0, raw_f, vec![op_load, h_pre, s4, undef, mask1, k4]);
    let l2 = m.call(b0, raw_f, vec![op_load, h_pre, s8, undef, mask1, k4]);
    let l3 = m.call(b0, raw_f, vec![op_load, h_pre, s12, undef, mask1, k4]);
    let e0 = m.extract(b0, l0, 0);
    let e1 = m.extract(b0, l1, 0);
    let e2 = m.extract(b0, l2, 0);
    let e3 = m.extract(b0, l3, 0);
    let sum01 = m.bin(b0, Bin::Add, e0, e1);
    let sum23 = m.bin(b0, Bin::Add, e2, e3);
    let sum = m.bin(b0, Bin::Add, sum01, sum23);
    let out_f = m.select(b0, guard, sum, f0);

    // Tail of `b0` moved into `merge_b` by `rebranch_guarded_clusters()`:
    let w_tail = m.call(b0, wrlf, vec![op_wrlf, t]);
    let h_tail = m.call(b0, mk_heap, vec![op_heap, w_tail, no, yes]);
    m.call(b0, sink, vec![out_f, h_tail]);
    m.terminate(b0, Term::Ret);

    m.optimise(ALL);

    // Assert `rebranch_guarded_clusters()` really split `b0` and moved `w_tail`/`h_tail`
    // into the divergent `merge_b` block!
    let Some(Term::CondBr(_, then_b, merge_b)) = m.blocks[b0].term else {
        panic!("expected b0 to split into CondBr(guard, then_b, merge_b)");
    };
    assert_ne!(then_b, merge_b);
    let V::Inst(w_id) = w_tail else { unreachable!() };
    let V::Inst(h_id) = h_tail else { unreachable!() };
    assert!(m.blocks[merge_b].body.contains(&w_id), "w_tail must be moved into divergent merge_b");
    assert!(m.blocks[merge_b].body.contains(&h_id), "h_tail must be moved into divergent merge_b");
    let Op::Call(_, args) = &m.insts[h_id as usize].op else {
        panic!("expected createHandleFromHeap call");
    };
    assert_eq!(args[1], w_tail, "h_tail must still consume w_tail");
    assert_eq!(
        m.int_k(args[3]),
        Some((1, 1)),
        "wave op moved into divergent merge_b by rebranch MUST keep nonUniform=true"
    );
    let _ = m.write();
}

#[test]
fn fuse_lds_bounds_runs_warp_parity_and_dxil_validation() {
    use crate::emit::shader::Shader;
    use crate::emit::HostShader;
    use crate::HwStage;

    // Build a compute shader with 16-dword LDS (`space = 3`), runtime `(base, limit)`
    // loaded from user-data cbuffer, and a 4-store bounds-checked diamond run
    // `((base + 4*j) >> 2) < limit` (`j = 0..3`) followed by dumping all 16 LDS
    // dwords to root UAV `u0`.
    let build_shader = |run_opt: bool| -> (HostShader, bool) {
        let mut s = Shader::new(false);
        s.threads = Some([1, 1, 1]);
        s.user_data = 4;
        s.lds_dwords = 16;
        s.title_lds_dwords = 16;
        let b0 = s.entry;
        let i32t = s.t.i32;
        let void = s.t.void;
        let lds = s.lds();
        let h_cb = s.root_cbv_handle(0);
        let h_uav = s.root_uav_handle(0);
        let (k0, k2, k4, undef, mask4) = (
            s.m.i32(0),
            s.m.i32(2),
            s.m.i32(4),
            s.m.undef(i32t),
            s.m.i8(0xF),
        );
        // Zero-initialize all 16 LDS dwords to `0xDEAD_0000 | idx` so untouched
        // slots are unambiguously distinguished from written slots.
        for idx in 0..16u32 {
            let ki = s.m.i32(idx);
            let p = s.m.element(b0, lds, ki);
            let init = s.m.i32(0xDEAD_0000 | idx);
            s.m.store(b0, p, init);
        }
        let row0 = s.op(b0, "cbufferLoadLegacy.i32", Attr::ReadOnly, s.t.cbuf_ret, 59, &[h_cb, k0]);
        let base = s.m.extract(b0, row0, 0);
        let limit = s.m.extract(b0, row0, 1);

        let sentinels = [0x1111_0001u32, 0x2222_0002, 0x3333_0003, 0x4444_0004];
        let mut cur = b0;
        for (j, &val_u) in sentinels.iter().enumerate() {
            let off = s.m.i32(4 * j as u32);
            let at = if j == 0 { base } else { s.m.bin(cur, Bin::Add, base, off) };
            let idx = s.m.bin(cur, Bin::LShr, at, k2);
            let ins = s.m.cmp(cur, pred::IULT, idx, limit);
            let st_b = s.m.new_block();
            let jn_b = s.m.new_block();
            s.m.terminate(cur, Term::CondBr(ins, st_b, jn_b));
            let p = s.m.element(st_b, lds, idx);
            let v = s.m.i32(val_u);
            s.m.store(st_b, p, v);
            s.m.terminate(st_b, Term::Br(jn_b));
            cur = jn_b;
        }
        // Dump all 16 LDS dwords into root UAV `u0` (4 x vec4 rawBufferStore).
        for chunk in 0..4u32 {
            let mut vals = [k0; 4];
            for lane in 0..4u32 {
                let ki = s.m.i32(chunk * 4 + lane);
                let p = s.m.element(cur, lds, ki);
                vals[lane as usize] = s.m.load(cur, p);
            }
            let boff = s.m.i32(chunk * 16);
            s.op(
                cur,
                "rawBufferStore.i32",
                Attr::NoUnwind,
                void,
                140,
                &[h_uav, boff, undef, vals[0], vals[1], vals[2], vals[3], mask4, k4],
            );
        }
        s.m.terminate(cur, Term::Ret);
        if run_opt {
            s.m.optimise(ALL);
        }
        let has_fast_iuge = s.m.blocks.iter().any(|blk| {
            blk.body.iter().any(|&id| {
                matches!(s.m.insts[id as usize].op, Op::Cmp(pred::IUGE, a, b) if a == limit && s.m.int_k(b) == Some((32, 4)))
            })
        });
        let dxil = s.finish();
        (
            HostShader {
                stage: HwStage::Cs,
                dxil,
                user_data: Vec::new(),
                samplers: Vec::new(),
                static_samplers: Vec::new(),
                root_cbvs: vec![0],
                root_srvs: Vec::new(),
                root_uavs: vec![0],
                root_indexed_views: Vec::new(),
                tlas_srvs: Vec::new(),
                promoted_cbvs: Vec::new(),
                promoted_srvs: Vec::new(),
                promoted_table_srvs: Vec::new(),
                promoted_bundle: 0,
                promoted_samplers: Vec::new(),
                promoted_table_uavs: Vec::new(),
                raw_uav_shift_base: 0,
                packed_shifts: false,
            },
            has_fast_iuge,
        )
    };

    let (mut fused, has_fast_iuge) = build_shader(true);
    assert!(
        has_fast_iuge,
        "fuse_lds_bounds_runs must fire on 4-store run and emit underflow-free `limit >= 4` check"
    );

    #[cfg(windows)]
    {
        use crate::emit::host::{Dispatch, Root};
        let Ok(mut val) = crate::emit::validator::Validator::load(
            crate::emit::validator::Validator::default_path().as_deref(),
        ) else {
            return;
        };
        val.validate(&mut fused.dxil)
            .expect("dxil.dll must validate fused LDS bounds shader");
        let Ok(host) = crate::emit::host::Host::new(true) else {
            return;
        };
        let (root, pso) = host
            .compute_pipeline(&fused)
            .expect("WARP compute_pipeline creation");

        let cases: &[(u32, u32, &str)] = &[
            (0, 16, "aligned in-bounds"),
            (3, 4, "unaligned base=3 limit=4 fast path"),
            (3, 3, "unaligned base=3 limit=3 partial OOB"),
            (0, 1, "limit < k (base=0, limit=1, k=4) must NOT underflow"),
            (0, 0, "runtime limit=0"),
            (0xFFFF_FFFC, 3, "wrap base=0xFFFF_FFFC limit=3 preserves last 3 valid writes"),
            (0xFFFF_FFFC, 10, "wrap base=0xFFFF_FFFC limit=10 preserves last 3 valid writes"),
            (48, 16, "boundary in-bounds 12..15"),
            (52, 16, "boundary partial OOB 13..15"),
        ];
        let sentinels = [0x1111_0001u32, 0x2222_0002, 0x3333_0003, 0x4444_0004];
        for &(base, limit, label) in cases {
            let mut expected = [0u32; 16];
            for (idx, slot) in expected.iter_mut().enumerate() {
                *slot = 0xDEAD_0000 | idx as u32;
            }
            for (j, &sv) in sentinels.iter().enumerate() {
                let idx = base.wrapping_add(4 * j as u32) >> 2;
                if idx < limit && (idx as usize) < 16 {
                    expected[idx as usize] = sv;
                }
            }
            let dispatch = Dispatch {
                roots: vec![
                    (0, Root::Constants(vec![0])),
                    (
                        1,
                        Root::View {
                            srv: false,
                            data: vec![base, limit, 0, 0],
                        },
                    ),
                    (2, Root::Uav(vec![0u32; 16])),
                ],
                views: &[],
                samplers: &[],
                groups: [1, 1, 1],
            };
            let uavs = host
                .dispatch(&root, &pso, &dispatch)
                .unwrap_or_else(|e| panic!("WARP run failed for {label}: {e}"));
            assert_eq!(uavs.len(), 1);
            assert_eq!(
                uavs[0].as_slice(),
                expected.as_slice(),
                "WARP dword mismatch for {label} (base={base:#x}, limit={limit})"
            );
        }
    }
}

#[test]
fn fuse_lds_bounds_runs_guards_limit_zero_exchange_barrier_and_chunks_at_32() {
    // 1. `limit == 0` constant sentinel and exchange `pred::EQ` MUST NOT fuse;
    //    `limit == 1 < k = 4` constant MUST NOT emit a dead fast path.
    for (label, use_eq, limit_k) in [
        ("limit==0 sentinel", false, 0u32),
        ("limit==1 < k=4", false, 1u32),
        ("exchange pred::EQ", true, 16u32),
    ] {
        let mut m = Module::default();
        let i32t = m.int(32);
        let void = m.void();
        let lds_ty = m.array(16, i32t);
        let lds = m.global("lds", lds_ty, 3);
        let rd_ty = m.func_ty(i32t, vec![]);
        let rd = m.function("rd", rd_ty, None, false);
        let main_ty = m.func_ty(void, vec![]);
        m.function("main", main_ty, None, true);
        let mut cur = m.new_block();
        let base = m.call(cur, rd, vec![]);
        let k2 = m.i32(2);
        let lim = m.i32(limit_k);
        for j in 0..4u32 {
            let off = m.i32(4 * j);
            let at = m.bin(cur, Bin::Add, base, off);
            let idx = m.bin(cur, Bin::LShr, at, k2);
            let cmp = m.cmp(cur, if use_eq { pred::EQ } else { pred::IULT }, idx, lim);
            let sb = m.new_block();
            let jb = m.new_block();
            m.terminate(cur, Term::CondBr(cmp, sb, jb));
            let p = m.element(sb, lds, idx);
            let v = m.i32(j + 1);
            m.store(sb, p, v);
            m.terminate(sb, Term::Br(jb));
            cur = jb;
        }
        m.terminate(cur, Term::Ret);
        assert!(
            !m.fuse_lds_bounds_runs(),
            "{label}: fuse_lds_bounds_runs must NOT fuse"
        );
    }

    // 2. 40 consecutive stores chunk into 32 + 8 (2 fast-path blocks).
    let mut m = Module::default();
    let i32t = m.int(32);
    let void = m.void();
    let lds_ty = m.array(64, i32t);
    let lds = m.global("lds", lds_ty, 3);
    let rd_ty = m.func_ty(i32t, vec![]);
    let rd = m.function("rd", rd_ty, None, false);
    let main_ty = m.func_ty(void, vec![]);
    m.function("main", main_ty, None, true);
    let mut cur = m.new_block();
    let base = m.call(cur, rd, vec![]);
    let k2 = m.i32(2);
    let lim = m.i32(64);
    for j in 0..40u32 {
        let off = m.i32(4 * j);
        let at = m.bin(cur, Bin::Add, base, off);
        let idx = m.bin(cur, Bin::LShr, at, k2);
        let cmp = m.cmp(cur, pred::IULT, idx, lim);
        let sb = m.new_block();
        let jb = m.new_block();
        m.terminate(cur, Term::CondBr(cmp, sb, jb));
        let p = m.element(sb, lds, idx);
        let v = m.i32(j + 10);
        m.store(sb, p, v);
        m.terminate(sb, Term::Br(jb));
        cur = jb;
    }
    m.terminate(cur, Term::Ret);
    assert!(m.fuse_lds_bounds_runs(), "40-store run must fuse into 32 + 8 chunks");
    let mut fast_store_counts: Vec<usize> = m
        .blocks
        .iter()
        .map(|blk| {
            blk.body
                .iter()
                .filter(|&&id| matches!(m.insts[id as usize].op, Op::Store(..)))
                .count()
        })
        .filter(|&n| n > 1)
        .collect();
    fast_store_counts.sort_unstable();
    assert_eq!(fast_store_counts, vec![8, 32], "40-store run must chunk at <= 32 into [8, 32]");
    let _ = m.write();
}

#[test]
fn merge_single_pred_blocks_unlocks_3way_guarded_either_fusion_and_self_loop() {
    let mut m = Module::default();
    let i32t = m.int(32);
    let i8t = m.int(8);
    let i1t = m.int(1);
    let f32t = m.float();
    let void = m.void();
    let p_i8 = m.ptr(i8t);
    let handle_t = m.named_struct("dx.types.Handle", vec![p_i8]);
    let cb_ret = m.named_struct("dx.types.CBufRet.f32", vec![f32t, f32t, f32t, f32t]);
    let res_ret = m.named_struct("dx.types.ResRet.f32", vec![f32t, f32t, f32t, f32t, i32t]);

    let rdb_ty = m.func_ty(i1t, vec![]);
    let rdh_ty = m.func_ty(handle_t, vec![]);
    let cb_ty = m.func_ty(cb_ret, vec![i32t, handle_t, i32t]);
    let raw_ty = m.func_ty(res_ret, vec![i32t, handle_t, i32t, i32t, i8t, i32t]);
    let sink_ty = m.func_ty(void, vec![f32t, f32t]);

    let rdb = m.function("rdb", rdb_ty, None, false);
    let rdh = m.function("rdh", rdh_ty, None, false);
    let cb_load = m.function("dx.op.cbufferLoadLegacy.f32", cb_ty, Some(Attr::ReadOnly), false);
    let raw_load = m.function("dx.op.rawBufferLoad.f32", raw_ty, Some(Attr::ReadOnly), false);
    let sink = m.function("sink", sink_ty, None, false);
    let main_ty = m.func_ty(void, vec![]);
    m.function("main", main_ty, None, true);

    let b0 = m.new_block();
    let t1 = m.new_block();
    let k1_b = m.new_block();
    let m1 = m.new_block();
    let j1 = m.new_block();
    let mid = m.new_block();
    let t2 = m.new_block();
    let k2_b = m.new_block();
    let m2 = m.new_block();
    let j2 = m.new_block();

    let (op59, op139, k0, k4, mask1, undef, f0) = (
        m.i32(59),
        m.i32(139),
        m.i32(0),
        m.i32(4),
        m.int_const(i8t, 1),
        m.undef(i32t),
        m.f32(0.0f32.to_bits()),
    );
    let is_cbv = m.call(b0, rdb, vec![]);
    let is_raw = m.call(b0, rdb, vec![]);
    let h_cbv = m.call(b0, rdh, vec![]);
    let h_raw = m.call(b0, rdh, vec![]);

    // First 3-way guarded-either diamond: CBV arm vs Raw arm.
    m.terminate(b0, Term::CondBr(is_cbv, t1, k1_b));
    let cb1 = m.call(t1, cb_load, vec![op59, h_cbv, k0]);
    let c1_x = m.extract(t1, cb1, 0);
    m.terminate(t1, Term::Br(j1));
    m.terminate(k1_b, Term::CondBr(is_raw, m1, j1));
    let rw1 = m.call(m1, raw_load, vec![op139, h_raw, k0, undef, mask1, k4]);
    let r1_x = m.extract(m1, rw1, 0);
    m.terminate(m1, Term::Br(j1));
    let p1 = m.phi(j1, f32t);
    m.set_phi(p1, vec![(c1_x, t1), (r1_x, m1), (f0, k1_b)]);
    // Unconditional single-pred bridge block `j1 -> mid` with a single-pred PHI:
    m.terminate(j1, Term::Br(mid));
    let p1_bridge = m.phi(mid, f32t);
    m.set_phi(p1_bridge, vec![(p1, j1)]);
    m.note_guarded_either(k1_b);
    m.note_guarded_either(k2_b);

    // Second 3-way guarded-either diamond in `mid`: same `(is_cbv, is_raw)`!
    m.terminate(mid, Term::CondBr(is_cbv, t2, k2_b));
    let cb2 = m.call(t2, cb_load, vec![op59, h_cbv, k0]);
    let c2_y = m.extract(t2, cb2, 1);
    m.terminate(t2, Term::Br(j2));
    m.terminate(k2_b, Term::CondBr(is_raw, m2, j2));
    let rw2 = m.call(m2, raw_load, vec![op139, h_raw, k4, undef, mask1, k4]);
    let r2_x = m.extract(m2, rw2, 0);
    m.terminate(m2, Term::Br(j2));
    let p2 = m.phi(j2, f32t);
    m.set_phi(p2, vec![(c2_y, t2), (r2_x, m2), (f0, k2_b)]);
    m.call(j2, sink, vec![p1_bridge, p2]);
    m.terminate(j2, Term::Ret);

    m.optimise(ALL);

    let cb_calls: usize = m
        .blocks
        .iter()
        .flat_map(|b| b.body.iter())
        .filter(|&&id| matches!(m.insts[id as usize].op, Op::Call(f, _) if m.funcs[f as usize].name == "dx.op.cbufferLoadLegacy.f32"))
        .count();
    let raw_calls: usize = m
        .blocks
        .iter()
        .flat_map(|b| b.body.iter())
        .filter(|&&id| matches!(m.insts[id as usize].op, Op::Call(f, _) if m.funcs[f as usize].name == "dx.op.rawBufferLoad.f32"))
        .count();
    assert_eq!(cb_calls, 1, "merged bridge + 3-way fusion must preserve CBV arm and CSE duplicate cbufferLoadLegacy");
    assert_eq!(raw_calls, 1, "merged bridge + 3-way fusion must coalesce adjacent rawBufferLoads in fused raw arm");
    let _ = m.write();

    // Also verify 2-block loop `hdr -> latch -> hdr` collapses cleanly into valid single-block self-loop.
    let mut lm = Module::default();
    let li32 = lm.int(32);
    let lvoid = lm.void();
    let lsink_ty = lm.func_ty(lvoid, vec![li32]);
    let lsink = lm.function("sink", lsink_ty, None, false);
    let lmain_ty = lm.func_ty(lvoid, vec![]);
    lm.function("main", lmain_ty, None, true);
    let entry = lm.new_block();
    let hdr = lm.new_block();
    let latch = lm.new_block();
    let exit = lm.new_block();
    let (z, one, ten) = (lm.i32(0), lm.i32(1), lm.i32(10));
    lm.terminate(entry, Term::Br(hdr));
    let iv = lm.phi(hdr, li32);
    lm.call(hdr, lsink, vec![iv]);
    lm.terminate(hdr, Term::Br(latch));
    let iv_p = lm.phi(latch, li32);
    lm.set_phi(iv_p, vec![(iv, hdr)]);
    let next = lm.bin(latch, Bin::Add, iv_p, one);
    let cond = lm.cmp(latch, pred::IULT, next, ten);
    lm.terminate(latch, Term::CondBr(cond, hdr, exit));
    lm.set_phi(iv, vec![(z, entry), (next, latch)]);
    lm.terminate(exit, Term::Ret);
    assert!(lm.merge_single_pred_blocks());
    assert!(matches!(lm.blocks[hdr].term, Some(Term::CondBr(_, t, f)) if t == hdr && f == exit));
    let V::Inst(iv_id) = iv else { unreachable!() };
    assert!(
        matches!(&lm.insts[iv_id as usize].op, Op::Phi(inc) if inc == &vec![(z, entry), (next, hdr)]),
        "2-block loop merge must rewrite back-edge PHI from `latch` to self-loop `hdr`"
    );
    let _ = lm.write();
}

#[test]
fn hoist_handles_d2_blocks_conditional_heap_cbv_smuggling_and_d3_pure_int_and_budget() {
    let mut m = Module::default();
    let i32t = m.int(32);
    let i64t = m.int(64);
    let i8t = m.int(8);
    let i1t = m.int(1);
    let f32t = m.float();
    let void = m.void();
    let p_i8 = m.ptr(i8t);
    let handle_t = m.named_struct("dx.types.Handle", vec![p_i8]);
    let props_t = m.named_struct("dx.types.ResourceProperties", vec![i32t, i32t]);
    let cb_ret = m.named_struct("dx.types.CBufRet.i32", vec![i32t, i32t, i32t, i32t]);

    let rdi_ty = m.func_ty(i32t, vec![]);
    let rdf_ty = m.func_ty(f32t, vec![]);
    let heap_ty = m.func_ty(handle_t, vec![i32t, i32t, i1t, i1t]);
    let ann_ty = m.func_ty(handle_t, vec![i32t, handle_t, props_t]);
    let cb_ty = m.func_ty(cb_ret, vec![i32t, handle_t, i32t]);
    let wrlf_ty = m.func_ty(i32t, vec![i32t, i32t]);
    let sink_ty = m.func_ty(void, vec![i32t, handle_t]);

    let rdi = m.function("rdi", rdi_ty, None, false);
    let rdf = m.function("rdf", rdf_ty, None, false);
    let mk_heap = m.function("dx.op.createHandleFromHeap", heap_ty, Some(Attr::ReadNone), false);
    let annotate = m.function("dx.op.annotateHandle", ann_ty, Some(Attr::ReadNone), false);
    let cb_load = m.function("dx.op.cbufferLoadLegacy.i32", cb_ty, Some(Attr::ReadOnly), false);
    let wrlf = m.function("dx.op.waveReadLaneFirst.i32", wrlf_ty, Some(Attr::NoUnwind), false);
    let sink = m.function("sink", sink_ty, None, false);
    let main_ty = m.func_ty(void, vec![]);
    m.function("main", main_ty, None, true);

    let entry = m.new_block();
    let head = m.new_block();
    let cond_blk = m.new_block();
    let latch = m.new_block();
    let exit = m.new_block();

    let (k0, k1, k3, k10, k13, k31, op59, op118, op216, op218, no) = (
        m.i32(0),
        m.i32(1),
        m.i32(3),
        m.i32(10),
        m.i32(13),
        m.i32(31),
        m.i32(59),
        m.i32(118),
        m.i32(216),
        m.i32(218),
        m.bool(false),
    );
    let cbv_props = m.aggregate(props_t, &[k13, k0]);
    let x = m.call(entry, rdi, vec![]);
    let dyn_sh = m.call(entry, rdi, vec![]);
    let fval = m.call(entry, rdf, vec![]);
    let raw_cbv = m.call(entry, mk_heap, vec![op218, x, no, no]);
    let h_cbv = m.call(entry, annotate, vec![op216, raw_cbv, cbv_props]);
    m.terminate(entry, Term::Br(head));

    let iv = m.phi(head, i32t);
    // Safe PureInt chain in loop: `masked_sh = dyn_sh & 31; safe_shl = x << masked_sh; safe_add = safe_shl + 3` -> MUST hoist!
    let masked_sh = m.bin(head, Bin::And, dyn_sh, k31);
    let safe_shl = m.bin(head, Bin::Shl, x, masked_sh);
    let safe_add = m.bin(head, Bin::Add, safe_shl, k3);
    // Unsafe ops in loop -> MUST NOT hoist!
    let bad_div = m.bin(head, Bin::UDiv, x, dyn_sh);
    let bad_unmasked_shl = m.bin(head, Bin::Shl, x, dyn_sh);
    let bad_fptoui = m.cast(head, Cast::FpToUi, fval, i32t);
    let bad_wave = m.call(head, wrlf, vec![op118, x]);
    let take_cond = m.cmp(head, pred::NE, iv, k0);
    m.terminate(head, Term::CondBr(take_cond, cond_blk, latch));

    // D2 smuggling test: unproven conditional HeapCbv feeding a Handle AND a PureInt inside `cond_blk` ->
    // NEITHER `cond_cbv` NOR `smuggled_handle` NOR `smuggled_add` may hoist!
    let cond_cbv = m.call(cond_blk, cb_load, vec![op59, h_cbv, k1]);
    let cond_ex = m.extract(cond_blk, cond_cbv, 0);
    let smuggled_add = m.bin(cond_blk, Bin::Add, cond_ex, k3);
    let smuggled_handle = m.call(cond_blk, mk_heap, vec![op218, smuggled_add, no, no]);
    let mix0 = m.bin(cond_blk, Bin::Add, safe_add, bad_div);
    let mix1 = m.bin(cond_blk, Bin::Add, bad_unmasked_shl, bad_fptoui);
    let mix2 = m.bin(cond_blk, Bin::Add, mix0, mix1);
    let mix3 = m.bin(cond_blk, Bin::Add, mix2, bad_wave);
    m.call(cond_blk, sink, vec![mix3, smuggled_handle]);
    m.terminate(cond_blk, Term::Br(latch));

    let next_iv = m.bin(latch, Bin::Add, iv, k1);
    let more = m.cmp(latch, pred::IULT, next_iv, k10);
    m.terminate(latch, Term::CondBr(more, head, exit));
    m.set_phi(iv, vec![(k0, entry), (next_iv, latch)]);
    m.terminate(exit, Term::Ret);

    assert!(m.hoist_handles());
    let in_blk = |m: &Module, b: usize, v: V| -> bool {
        let V::Inst(id) = v else { return false };
        m.blocks[b].body.contains(&id)
    };
    assert!(in_blk(&m, entry, masked_sh), "safe PureInt mask must hoist to entry");
    assert!(in_blk(&m, entry, safe_shl), "safe masked shift PureInt must hoist to entry");
    assert!(in_blk(&m, entry, safe_add), "safe PureInt chain must hoist to entry");
    assert!(in_blk(&m, head, bad_div), "UDiv MUST NOT hoist");
    assert!(in_blk(&m, head, bad_unmasked_shl), "unverified dynamic shift MUST NOT hoist");
    assert!(in_blk(&m, head, bad_fptoui), "FpToUi MUST NOT hoist");
    assert!(in_blk(&m, head, bad_wave), "lane-sensitive waveReadLaneFirst MUST NOT hoist");
    assert!(in_blk(&m, cond_blk, cond_cbv), "D2: conditional HeapCbv MUST NOT be smuggled out");
    assert!(in_blk(&m, cond_blk, smuggled_add), "D2: PureInt fed by conditional HeapCbv MUST NOT hoist");
    assert!(in_blk(&m, cond_blk, smuggled_handle), "D2: Handle fed by conditional HeapCbv MUST NOT smuggle HeapCbv out");
    let _ = m.write();

    // D3 `LIVE_OUT_BUDGET = 48` test with 64-bit values (2 slots each) + PHI use:
    // 30 independent loop-invariant `i64` adds (60 slots) -> at most 24 hoisted (48 slots)!
    let mut bm = Module::default();
    let bi32 = bm.int(32);
    let bi64 = bm.int(64);
    let bvoid = bm.void();
    let rd64_ty = bm.func_ty(bi64, vec![]);
    let sink64_ty = bm.func_ty(bvoid, vec![bi64]);
    let rd64 = bm.function("rd64", rd64_ty, None, false);
    let sink64 = bm.function("sink64", sink64_ty, None, false);
    let bmain_ty = bm.func_ty(bvoid, vec![]);
    bm.function("main", bmain_ty, None, true);
    let be = bm.new_block();
    let bh = bm.new_block();
    let bx = bm.new_block();
    let seed = bm.call(be, rd64, vec![]);
    let (z32, o32, t32) = (bm.i32(0), bm.i32(1), bm.i32(8));
    bm.terminate(be, Term::Br(bh));
    let biv = bm.phi(bh, bi32);
    let mut inv64s = Vec::new();
    let mut acc = seed;
    for k in 1..=30u64 {
        let kc = bm.int_const(bi64, k as i64);
        let v = bm.bin(bh, Bin::Add, seed, kc);
        inv64s.push(v);
        let iv64 = bm.cast(bh, Cast::ZExt, biv, bi64);
        let prod = bm.bin(bh, Bin::Xor, v, iv64);
        acc = bm.bin(bh, Bin::Add, acc, prod);
    }
    bm.call(bh, sink64, vec![acc]);
    let bn = bm.bin(bh, Bin::Add, biv, o32);
    let bmore = bm.cmp(bh, pred::IULT, bn, t32);
    bm.terminate(bh, Term::CondBr(bmore, bh, bx));
    bm.set_phi(biv, vec![(z32, be), (bn, bh)]);
    bm.terminate(bx, Term::Ret);
    assert!(bm.hoist_handles());
    let hoisted_64 = inv64s
        .iter()
        .filter(|&&v| {
            let V::Inst(id) = v else { return false };
            bm.blocks[be].body.contains(&id)
        })
        .count();
    assert_eq!(
        hoisted_64, 24,
        "LIVE_OUT_BUDGET=48 with 2-slot i64 values must cap hoisting at exactly 24 i64s (48 slots)"
    );
    let _ = bm.write();
    let _ = i64t;
}

#[test]
fn merge_single_pred_blocks_resolves_80_block_reverse_numbered_phi_chain_without_dangling_values() {
    let mut m = Module::default();
    let i32t = m.int(32);
    let i1t = m.int(1);
    let void = m.void();
    let rdi_ty = m.func_ty(i32t, vec![]);
    let rdb_ty = m.func_ty(i1t, vec![]);
    let sink_ty = m.func_ty(void, vec![i32t]);
    let rdi = m.function("rdi", rdi_ty, None, false);
    let rdb = m.function("rdb", rdb_ty, None, false);
    let sink = m.function("sink", sink_ty, None, false);
    let main_ty = m.func_ty(void, vec![]);
    m.function("main", main_ty, None, true);

    // Create entry block `0`, then 80 reverse-numbered chain blocks `1..=80` wired
    // as `0 -> CondBr(c0, 80, 81)` and `80 -> 79 -> 78 -> ... -> 2 -> 1 -> CondBr(p1_nz, 82, 83)`,
    // where each block `k` in `1..=79` holds a single-predecessor PHI from `k + 1`.
    // Ascending `a in 0..n_blocks` scans `a = 2` (`2 <- 1`), `a = 3` (`3 <- 2`), ..., `a = 80`
    // building a 79-hop replacement chain (`> 64`) whose intermediate PHIs are all deleted.
    let b0 = m.new_block();
    let mut chain = Vec::with_capacity(80);
    for _ in 0..80 {
        chain.push(m.new_block()); // block indices 1..=80
    }
    let alt = m.new_block(); // 81
    let join = m.new_block(); // 82
    let other_exit = m.new_block(); // 83

    let v0 = m.call(b0, rdi, vec![]);
    let c0 = m.call(b0, rdb, vec![]);
    let k0 = m.i32(0);
    let k99 = m.i32(99);
    let top = chain[79]; // block 80
    m.terminate(b0, Term::CondBr(c0, top, alt));
    m.terminate(alt, Term::Br(join));

    let mut phis = Vec::with_capacity(80);
    let p_top = m.phi(top, i32t);
    m.set_phi(p_top, vec![(v0, b0)]);
    phis.push((top, p_top));

    let mut prev_blk = top;
    let mut prev_val = p_top;
    for idx in (0..79).rev() {
        let cur_blk = chain[idx]; // 79 down to 1
        m.terminate(prev_blk, Term::Br(cur_blk));
        let p = m.phi(cur_blk, i32t);
        m.set_phi(p, vec![(prev_val, prev_blk)]);
        phis.push((cur_blk, p));
        prev_blk = cur_blk;
        prev_val = p;
    }
    // Tail block `1` consumes `prev_val` (`p_1`) in a body inst, a CondBr condition,
    // and a downstream merge PHI in `join`.
    let tail_blk = chain[0]; // block 1
    let tail_phi = prev_val;
    m.call(tail_blk, sink, vec![tail_phi]);
    let cond_tail = m.cmp(tail_blk, pred::NE, tail_phi, k0);
    m.terminate(tail_blk, Term::CondBr(cond_tail, join, other_exit));

    let j_phi = m.phi(join, i32t);
    m.set_phi(j_phi, vec![(tail_phi, tail_blk), (k99, alt)]);
    m.call(join, sink, vec![j_phi]);
    m.terminate(join, Term::Ret);
    m.terminate(other_exit, Term::Ret);

    assert!(m.merge_single_pred_blocks());

    // All 79 bridge blocks `1..=79` must have merged into `top` (80).
    let reached = m.reached();
    assert!(reached[top] && reached[join] && reached[other_exit]);
    for &b in &chain[..79] {
        assert!(!reached[b], "bridge block {b} must be merged into block {top}");
        assert!(m.blocks[b].phis.is_empty());
        assert!(m.blocks[b].body.is_empty());
    }

    // Collect every surviving instruction across all reachable blocks and verify ZERO
    // operands (in PHIs, body instructions, or CondBr terminators) point to any
    // deleted PHI!
    let mut live_defs: std::collections::HashSet<u32> = Default::default();
    for (b, &r) in reached.iter().enumerate() {
        if !r {
            continue;
        }
        for &p in &m.blocks[b].phis {
            live_defs.insert(p);
        }
        for &id in &m.blocks[b].body {
            live_defs.insert(id);
        }
    }
    for (b, &r) in reached.iter().enumerate() {
        if !r {
            continue;
        }
        for &p in &m.blocks[b].phis {
            for_each_operand(&m.insts[p as usize].op, |v| {
                if let V::Inst(u) = v {
                    assert!(
                        live_defs.contains(&u),
                        "surviving PHI %{p} in block {b} references deleted/dangling inst %{u}"
                    );
                }
            });
        }
        for &id in &m.blocks[b].body {
            for_each_operand(&m.insts[id as usize].op, |v| {
                if let V::Inst(u) = v {
                    assert!(
                        live_defs.contains(&u),
                        "surviving inst %{id} in block {b} references deleted/dangling inst %{u}"
                    );
                }
            });
        }
        if let Some(Term::CondBr(V::Inst(c), ..)) = m.blocks[b].term {
            assert!(
                live_defs.contains(&c),
                "surviving CondBr in block {b} references deleted/dangling inst %{c}"
            );
        }
    }
    // `join`'s PHI must resolve all 79 hops cleanly to `(p_top, top)` (not a deleted mid-chain PHI).
    let V::Inst(jp_id) = j_phi else { unreachable!() };
    assert!(
        matches!(&m.insts[jp_id as usize].op, Op::Phi(inc) if inc == &vec![(p_top, top), (k99, alt)]),
        "join PHI must resolve all 79 hops to (p_top, top)"
    );
    let _ = m.write();
}

#[test]
fn r3_1065_fold_scaled_integer_guards_removes_redundant_zero_select() {
    let mut m = Module::default();
    let i32t = m.int(32);
    let f32t = m.float();
    let voidt = m.void();
    let entry_ty = m.func_ty(voidt, vec![]);
    m.function("main", entry_ty, None, true);
    let b = m.new_block();

    let rd_ty = m.func_ty(i32t, vec![]);
    let rd = m.function("read_i32", rd_ty, Some(Attr::NoUnwind), false);
    let sink_ty = m.func_ty(voidt, vec![f32t]);
    let sink = m.function("sink_f32", sink_ty, Some(Attr::NoUnwind), false);

    let raw = m.call(b, rd, vec![]);
    let conv = m.cast(b, Cast::UiToFp, raw, f32t);
    let zero = m.f32(0.0f32.to_bits());
    let scale = m.f32((1.0f32 / 255.0f32).to_bits());
    let neg_scale = m.f32((-1.0f32 / 255.0f32).to_bits());
    let is_zero = m.cmp(b, pred::OEQ, conv, zero);
    let prod_pos = m.bin(b, Bin::Mul, conv, scale);
    let guarded_pos = m.select(b, is_zero, zero, prod_pos);
    // Negative scale must NOT be folded (+0.0 * -k = -0.0 != +0.0).
    let prod_neg = m.bin(b, Bin::Mul, conv, neg_scale);
    let guarded_neg = m.select(b, is_zero, zero, prod_neg);
    m.call(b, sink, vec![guarded_pos]);
    m.call(b, sink, vec![guarded_neg]);
    m.terminate(b, Term::Ret);

    m.fold_scaled_integer_guards();
    m.drop_dead();

    let sink_args: Vec<V> = m.blocks[b]
        .body
        .iter()
        .filter_map(|&id| match &m.insts[id as usize].op {
            Op::Call(f, args) if m.funcs[*f as usize].name == "sink_f32" => args.first().copied(),
            _ => None,
        })
        .collect();
    assert_eq!(sink_args.len(), 2);
    assert_eq!(
        sink_args[0], prod_pos,
        "#1065: positive normal scale zero-guard must fold directly to Mul"
    );
    assert_eq!(
        sink_args[1], guarded_neg,
        "#1065: negative scale zero-guard must be preserved for -0.0 sign semantics"
    );
}

#[test]
fn r3_2512_dedup_discards_and_barriers_keep_side_effect_ordering() {
    let mut m = Module::default();
    m.set_pixel_stage();
    let i32t = m.int(32);
    let i1t = m.int(1);
    let voidt = m.void();
    let entry_ty = m.func_ty(voidt, vec![]);
    m.function("main", entry_ty, None, true);
    let b = m.new_block();

    let rdb_ty = m.func_ty(i1t, vec![]);
    let rdb = m.function("read_i1", rdb_ty, Some(Attr::NoUnwind), false);
    let discard_ty = m.func_ty(voidt, vec![i32t, i1t]);
    let discard = m.function("dx.op.discard", discard_ty, Some(Attr::NoUnwind), false);
    let barrier_ty = m.func_ty(voidt, vec![i32t, i32t]);
    let barrier = m.function("dx.op.barrier", barrier_ty, Some(Attr::NoDuplicate), false);
    let lds = m.global("b_lds", i32t, 3);

    let cond = m.call(b, rdb, vec![]);
    let op_disc = m.i32(82);
    let op_bar = m.i32(80);
    let k_false = m.bool(false);
    let k1 = m.i32(1);
    let k3 = m.i32(3);
    let k9 = m.i32(9);

    // Duplicate discards with identical SSA predicate + false no-op.
    m.call(b, discard, vec![op_disc, k_false]);
    m.call(b, discard, vec![op_disc, cond]);
    m.call(b, discard, vec![op_disc, cond]);

    // Back-to-back barriers: mode 1 covered by mode 3 -> drop mode 1; separated by
    // an LDS store -> keep the post-store barrier.
    m.call(b, barrier, vec![op_bar, k1]);
    m.call(b, barrier, vec![op_bar, k3]);
    m.store(b, lds, k9);
    m.call(b, barrier, vec![op_bar, k1]);
    m.terminate(b, Term::Ret);

    m.dedup_discards();
    m.dedup_barriers();

    let discards = m.blocks[b]
        .body
        .iter()
        .filter(|&&id| matches!(&m.insts[id as usize].op, Op::Call(f, _) if m.funcs[*f as usize].name == "dx.op.discard"))
        .count();
    assert_eq!(discards, 1, "#2512: duplicate and constant-false discards must collapse to 1");

    let barriers: Vec<u32> = m.blocks[b]
        .body
        .iter()
        .filter_map(|&id| m.barrier_mode(id))
        .collect();
    assert_eq!(
        barriers,
        vec![3, 1],
        "#2512: subsumed adjacent barrier must drop while store-separated barrier stays"
    );

    let u = m.usage();
    assert!(u.discard, "Usage::discard must report surviving dx.op.discard");
    assert!(!u.uav_writes, "LDS store alone must not set Usage::uav_writes");
}

#[test]
fn r3_3920_derivatives_never_cse_across_discard_and_never_wave_uniform() {
    let mut m = Module::default();
    m.set_pixel_stage();
    let i32t = m.int(32);
    let i1t = m.int(1);
    let f32t = m.float();
    let voidt = m.void();
    let entry_ty = m.func_ty(voidt, vec![]);
    m.function("main", entry_ty, None, true);
    let b = m.new_block();

    let unary_ty = m.func_ty(f32t, vec![i32t, f32t]);
    let unary = m.function("dx.op.unary.f32", unary_ty, Some(Attr::ReadNone), false);
    let discard_ty = m.func_ty(voidt, vec![i32t, i1t]);
    let discard = m.function("dx.op.discard", discard_ty, Some(Attr::NoUnwind), false);
    let rdb_ty = m.func_ty(i1t, vec![]);
    let rdb = m.function("read_i1", rdb_ty, Some(Attr::NoUnwind), false);
    let sink_ty = m.func_ty(voidt, vec![f32t]);
    let sink = m.function("sink_f32", sink_ty, Some(Attr::NoUnwind), false);

    let op_ddx = m.i32(83); // DerivCoarseX
    let op_disc = m.i32(82);
    let one = m.f32(1.0f32.to_bits());
    let cond = m.call(b, rdb, vec![]);

    let d0 = m.call(b, unary, vec![op_ddx, one]);
    m.call(b, discard, vec![op_disc, cond]);
    let d1 = m.call(b, unary, vec![op_ddx, one]);
    m.call(b, sink, vec![d0]);
    m.call(b, sink, vec![d1]);
    m.terminate(b, Term::Ret);

    let facts = m.wave_uniformity();
    let V::Inst(d0_id) = d0 else { unreachable!() };
    assert!(
        !facts.uni[d0_id as usize],
        "#3920: DerivCoarseX must never be marked wave-uniform"
    );

    m.optimise(ALL);
    let derivs = m.blocks[b]
        .body
        .iter()
        .filter(|&&id| match &m.insts[id as usize].op {
            Op::Call(f, args) => m.is_derivative_call(*f, args),
            _ => false,
        })
        .count();
    assert_eq!(derivs, 2, "#3920: DerivCoarseX must not CSE across dx.op.discard");
}

#[test]
fn r3_usage_reports_discard_uav_writes_and_rovs_accurately() {
    let mut m = Module::default();
    let i32t = m.int(32);
    let i64t = m.int(64);
    let voidt = m.void();
    let i8t = m.int(8);
    let i8_ptr = m.ptr(i8t);
    let handle_ty = m.named_struct("dx.types.Handle", vec![i8_ptr]);
    let entry_ty = m.func_ty(voidt, vec![]);
    m.function("main", entry_ty, None, true);
    let b = m.new_block();

    let h_ty = m.func_ty(handle_ty, vec![]);
    let mk_h = m.function("mk_handle", h_ty, Some(Attr::ReadNone), false);
    let h = m.call(b, mk_h, vec![]);

    let atomic64_ty = m.func_ty(i64t, vec![i32t, handle_ty, i32t, i32t, i64t]);
    let atomic64 = m.function("dx.op.atomicBinOp.i64", atomic64_ty, Some(Attr::NoUnwind), false);
    let zero = m.i32(0);
    let one64 = m.int_const(i64t, 1);
    m.call(b, atomic64, vec![zero, h, zero, zero, one64]);
    m.terminate(b, Term::Ret);

    let u = m.usage();
    assert!(u.atomic64, "64-bit atomic must set Usage::atomic64");
    assert!(u.uav_writes, "64-bit atomic must also set Usage::uav_writes");
    assert!(!u.discard);
    assert!(!u.rovs);
}

#[test]
fn r3_sink_and_rematerialize_and_auto_profile_compress_high_pressure_cfg() {
    let mut m = Module::default();
    let i32t = m.int(32);
    let i1t = m.int(1);
    let voidt = m.void();
    let entry_ty = m.func_ty(voidt, vec![]);
    m.function("main", entry_ty, None, true);
    let b0 = m.new_block();
    let b1 = m.new_block();
    let b2 = m.new_block();

    let rd_ty = m.func_ty(i32t, vec![]);
    let rd = m.function("read_i32", rd_ty, Some(Attr::NoUnwind), false);
    let rdb_ty = m.func_ty(i1t, vec![]);
    let rdb = m.function("read_i1", rdb_ty, Some(Attr::NoUnwind), false);
    let sink_ty = m.func_ty(voidt, vec![i32t]);
    let sink = m.function("sink_i32", sink_ty, Some(Attr::NoUnwind), false);

    let cond = m.call(b0, rdb, vec![]);
    let base = m.call(b0, rd, vec![]);
    // Create 90 live values in `b0`, where 50 are pure `Add(base, k)` used only in `b1`.
    let mut b1_only = Vec::new();
    let mut shared = Vec::new();
    for k in 0u32..50 {
        let c = m.i32(k + 1);
        b1_only.push(m.bin(b0, Bin::Add, base, c));
    }
    for _ in 0..40 {
        shared.push(m.call(b0, rd, vec![]));
    }
    m.terminate(b0, Term::CondBr(cond, b1, b2));
    for v in &b1_only {
        m.call(b1, sink, vec![*v]);
    }
    for v in &shared {
        m.call(b1, sink, vec![*v]);
        m.call(b2, sink, vec![*v]);
    }
    m.terminate(b1, Term::Ret);
    m.terminate(b2, Term::Ret);

    let peak_before = m.peak_live_scalars();
    assert!(peak_before >= 84, "synthetic CFG must exceed VERY_HIGH_PRESSURE_LIVE (got {peak_before})");
    // Non-pixel (Compute/Mesh) stages must NOT auto-enable SinkRemat under default setting.
    let (resolved_cs, sink_cs) = m.resolve_auto_profile(ALL);
    assert_eq!(resolved_cs, OptProfile::Balanced, "OptProfile::Auto must pick Balanced on >=84 live");
    if sink_remat_setting() == 1 {
        assert_eq!(
            sink_cs,
            SinkRematMode::None,
            "default Auto SinkRemat must stay off for non-pixel (Compute/Mesh) stages"
        );
    }
    // Pixel stage enables CrossBlockAndRemat under default setting.
    m.set_pixel_stage();
    let (resolved_ps, sink_ps) = m.resolve_auto_profile(ALL);
    assert_eq!(resolved_ps, OptProfile::Balanced);
    if sink_remat_setting() == 1 {
        assert_eq!(
            sink_ps,
            SinkRematMode::CrossBlockAndRemat,
            "default Auto SinkRemat must enable CrossBlockAndRemat on high-pressure pixel stages"
        );
    }

    m.sink_and_rematerialize(SinkRematMode::CrossBlockAndRemat);
    let peak_after = m.peak_live_scalars();
    assert!(
        peak_after < peak_before,
        "SinkRemat must reduce peak live scalars by sinking b1-only pure ops (before={peak_before}, after={peak_after})"
    );
    assert!(
        m.blocks[b1].body.len() > b1_only.len() + shared.len(),
        "b1-only pure ops must sink into b1"
    );
    let _ = m.write();
}
