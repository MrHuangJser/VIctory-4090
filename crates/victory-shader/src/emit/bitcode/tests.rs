use super::*;

#[test]
fn vbr_and_blocks() {
    let mut w = Writer::default();
    w.vbr(5, 6);
    w.vbr(100, 6); // two chunks: 100 = 0b1100100 -> 0b100100 | 32, then 3
    assert_eq!(w.cur, 5 | (0b10_0100 << 6) | (3 << 12));
    let mut w = Writer::default();
    w.enter(8, 3);
    w.record(1, &[1]);
    w.exit();
    let bytes = w.finish();
    // header word, length word, one record word, end word.
    assert_eq!(bytes.len() % 4, 0);
    assert_eq!(u32::from_le_bytes(bytes[4..8].try_into().unwrap()), 1);
    assert_eq!(signed(-3), 7);
    assert_eq!(signed(2), 4);
}

/// A structured shader's shape: `stages` if/else diamonds in a row, each
/// merge with one phi per register (as the lowering makes them), then a
/// loop, and a tail that reads only the first `read` registers.
fn synthetic(regs: usize, stages: usize, read: usize) -> Module {
    let mut m = Module::default();
    let i32t = m.int(32);
    let void = m.void();
    let fty = m.func_ty(i32t, vec![i32t, i32t]);
    let f = m.function("dx.op.synthetic", fty, Some(Attr::ReadNone), false);
    let main_ty = m.func_ty(void, vec![]);
    m.function("main", main_ty, None, true);
    let mut b = m.new_block();
    let mut cur: Vec<V> = (0..regs).map(|r| m.i32(r as u32)).collect();
    for s in 0..stages {
        let c = m.cmp(b, pred::EQ, cur[0], cur[s % regs]);
        let (t, e, j) = (m.new_block(), m.new_block(), m.new_block());
        m.terminate(b, Term::CondBr(c, t, e));
        let x = m.call(t, f, vec![cur[s % regs], cur[(s + 1) % regs]]);
        m.terminate(t, Term::Br(j));
        m.terminate(e, Term::Br(j));
        cur = (0..regs)
            .map(|r| {
                let p = m.phi(j, i32t);
                let tv = if r == s % regs { x } else { cur[r] };
                m.set_phi(p, vec![(tv, t), (cur[r], e)]);
                p
            })
            .collect();
        b = j;
    }
    // A loop: header phis fed back from an empty latch (which is folded).
    let (head, body, latch, exit) =
        (m.new_block(), m.new_block(), m.new_block(), m.new_block());
    m.terminate(b, Term::Br(head));
    let phis: Vec<V> = (0..regs).map(|_| m.phi(head, i32t)).collect();
    let one = m.i32(1);
    let stepped: Vec<V> = phis
        .iter()
        .map(|&p| m.bin(body, Bin::Add, p, one))
        .collect();
    let c = m.cmp(body, pred::IULT, stepped[0], cur[0]);
    m.terminate(head, Term::Br(body));
    m.terminate(body, Term::CondBr(c, latch, exit));
    m.terminate(latch, Term::Br(head));
    for r in 0..regs {
        m.set_phi(phis[r], vec![(cur[r], b), (stepped[r], latch)]);
    }
    let mut acc = stepped[0];
    for &v in &stepped[1..read.max(1)] {
        acc = m.bin(exit, Bin::Add, acc, v);
    }
    let _ = m.call(exit, f, vec![acc, cur[0]]);
    m.terminate(exit, Term::Ret);
    m
}

/// FNV-1a, to pin a written module's exact bytes.
fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// Liveness as `write` computed it before the worklist: whole passes over
/// the instructions until one changes nothing.
fn live_by_passes(m: &Module) -> Vec<bool> {
    let mut live = vec![false; m.insts.len()];
    for b in &m.blocks {
        for &i in &b.body {
            live[i as usize] = true;
        }
        if let Some(Term::CondBr(V::Inst(c), ..)) = b.term {
            live[c as usize] = true;
        }
    }
    let mut changed = true;
    while changed {
        changed = false;
        for (i, inst) in m.insts.iter().enumerate() {
            if live[i] {
                for_each_operand(&inst.op, |v| {
                    if let V::Inst(j) = v
                        && !live[j as usize]
                    {
                        live[j as usize] = true;
                        changed = true;
                    }
                });
            }
        }
    }
    live
}

#[test]
fn worklist_liveness_matches_passes() {
    for (regs, stages, read) in [(1, 0, 1), (1, 1, 1), (4, 3, 1), (8, 17, 3), (16, 40, 16)] {
        let m = synthetic(regs, stages, read);
        let live = m.live();
        assert_eq!(live, live_by_passes(&m), "{regs} regs x {stages} stages");
    }
}

#[test]
fn unread_phis_are_dropped() {
    let mut m = Module::default();
    let i32t = m.int(32);
    let (entry, join) = (m.new_block(), m.new_block());
    let (a, b) = (m.i32(1), m.i32(2));
    m.terminate(entry, Term::Br(join));
    let read = m.phi(join, i32t);
    let unread = m.phi(join, i32t);
    // A cycle of phis that only feed each other stays dead.
    let cyc_a = m.phi(join, i32t);
    let cyc_b = m.phi(join, i32t);
    m.set_phi(read, vec![(a, entry)]);
    m.set_phi(unread, vec![(b, entry)]);
    m.set_phi(cyc_a, vec![(cyc_b, entry)]);
    m.set_phi(cyc_b, vec![(cyc_a, entry)]);
    let sum = m.bin(join, Bin::Add, read, b);
    m.terminate(join, Term::Ret);
    let ids = |v: V| match v {
        V::Inst(i) => i as usize,
        _ => unreachable!(),
    };
    let live = m.live();
    assert!(live[ids(read)] && live[ids(sum)]);
    assert!(!live[ids(unread)] && !live[ids(cyc_a)] && !live[ids(cyc_b)]);
    assert_eq!(live, live_by_passes(&m));
}

#[test]
fn empty_latch_with_dead_phis_is_folded() {
    // Two identical loops except one has an unread phi in its empty latch;
    // both must fold the latch and emit identical bitcode.
    let build = |with_dead_phi: bool| {
        let mut m = Module::default();
        let i32t = m.int(32);
        let void = m.void();
        let fty = m.func_ty(void, vec![i32t]);
        let f = m.function("sink", fty, Some(Attr::NoUnwind), false);
        let main_ty = m.func_ty(void, vec![]);
        m.function("main", main_ty, None, true);
        let (entry, head, body, latch, exit) = (
            m.new_block(),
            m.new_block(),
            m.new_block(),
            m.new_block(),
            m.new_block(),
        );
        let (z, one, ten) = (m.i32(0), m.i32(1), m.i32(10));
        m.terminate(entry, Term::Br(head));
        let i = m.phi(head, i32t);
        m.terminate(head, Term::Br(body));
        let next = m.bin(body, Bin::Add, i, one);
        let cond = m.cmp(body, pred::IULT, next, ten);
        m.terminate(body, Term::CondBr(cond, latch, exit));
        if with_dead_phi {
            let dead = m.phi(latch, i32t);
            m.set_phi(dead, vec![(next, body)]);
        }
        m.terminate(latch, Term::Br(head));
        m.set_phi(i, vec![(z, entry), (next, latch)]);
        let _ = m.call(exit, f, vec![next]);
        m.terminate(exit, Term::Ret);
        m.write()
    };
    assert_eq!(build(false), build(true));
}

/// A loop header with two back edges gets one, through a new block that
/// joins the values consumed after the loop.
#[test]
fn a_header_with_two_back_edges_joins_phi_inputs() {
    let mut m = Module::default();
    let i32t = m.int(32);
    let void = m.void();
    let sink_ty = m.func_ty(void, vec![i32t]);
    let sink = m.function("sink", sink_ty, Some(Attr::NoUnwind), false);
    let main_ty = m.func_ty(void, vec![]);
    m.function("main", main_ty, None, true);
    let [entry, head, body, mid, exit] = [(); 5].map(|()| m.new_block());
    let (zero, one, two) = (m.i32(0), m.i32(1), m.i32(2));
    m.terminate(entry, Term::Br(head));
    let p = m.phi(head, i32t);
    m.terminate(head, Term::Br(body));
    let x = m.bin(body, Bin::Add, p, one);
    let c = m.cmp(body, pred::IULT, x, two);
    m.terminate(body, Term::CondBr(c, head, mid));
    let y = m.bin(mid, Bin::Add, x, one);
    let d = m.cmp(mid, pred::IULT, y, two);
    m.terminate(mid, Term::CondBr(d, head, exit));
    let _ = m.call(exit, sink, vec![p]);
    m.terminate(exit, Term::Ret);
    m.set_phi(p, vec![(zero, entry), (x, body), (y, mid)]);

    m.single_latches();

    let latch = m.blocks.len() - 1;
    assert_eq!(&*m.successors(body), &[latch, mid]);
    assert_eq!(&*m.successors(mid), &[latch, exit]);
    assert_eq!(&*m.successors(latch), &[head]);
    let incoming = match p {
        V::Inst(id) => match &m.insts[id as usize].op {
            Op::Phi(incoming) => incoming.clone(),
            op => panic!("{op:?}"),
        },
        value => panic!("{value:?}"),
    };
    assert_eq!(incoming[0], (zero, entry));
    assert_eq!(incoming[1].1, latch);
    let joined = match incoming[1].0 {
        V::Inst(id) => match &m.insts[id as usize].op {
            Op::Phi(incoming) => incoming.clone(),
            op => panic!("{op:?}"),
        },
        value => panic!("{value:?}"),
    };
    assert_eq!(joined, [(x, body), (y, mid)]);
    assert!(!m.write().is_empty());
}

/// An inner loop's latch that leaves straight to the outer loop's header
/// gets a dedicated outer edge while its consumed phis keep their sources.
#[test]
fn a_block_branching_back_to_two_headers_keeps_phi_consumers() {
    let mut m = Module::default();
    let i32t = m.int(32);
    let void = m.void();
    let sink_ty = m.func_ty(void, vec![i32t]);
    let sink = m.function("sink", sink_ty, Some(Attr::NoUnwind), false);
    let main_ty = m.func_ty(void, vec![]);
    m.function("main", main_ty, None, true);
    let [entry, outer, inner, body, exit] = [(); 5].map(|()| m.new_block());
    let (zero, one, two) = (m.i32(0), m.i32(1), m.i32(2));
    m.terminate(entry, Term::Br(outer));
    let o = m.phi(outer, i32t);
    let c = m.cmp(outer, pred::IULT, o, two);
    m.terminate(outer, Term::CondBr(c, inner, exit));
    let i = m.phi(inner, i32t);
    m.terminate(inner, Term::Br(body));
    let x = m.bin(body, Bin::Add, i, one);
    let d = m.cmp(body, pred::IULT, x, two);
    m.terminate(body, Term::CondBr(d, inner, outer));
    let _ = m.call(exit, sink, vec![o]);
    m.terminate(exit, Term::Ret);
    m.set_phi(o, vec![(zero, entry), (x, body)]);
    m.set_phi(i, vec![(o, outer), (x, body)]);

    m.single_latches();

    let latch = m.blocks.len() - 1;
    assert_eq!(&*m.successors(body), &[inner, latch]);
    assert_eq!(&*m.successors(latch), &[outer]);
    let incoming = |v: V| match v {
        V::Inst(id) => match &m.insts[id as usize].op {
            Op::Phi(incoming) => incoming.clone(),
            op => panic!("{op:?}"),
        },
        value => panic!("{value:?}"),
    };
    assert_eq!(incoming(o), [(zero, entry), (x, latch)]);
    assert_eq!(incoming(i), [(o, outer), (x, body)]);
    assert!(!m.write().is_empty());
}

/// Folding two empty latches would recreate two back edges from one block.
#[test]
fn empty_latches_to_two_headers_fold_once() {
    // `latches`: the inner and outer back edges each use an empty block;
    // otherwise only the inner one does, and the outer one is direct.
    let build = |latches: bool| {
        let mut m = Module::default();
        let i32t = m.int(32);
        let void = m.void();
        let source_ty = m.func_ty(i32t, vec![i32t]);
        let source = m.function("source", source_ty, Some(Attr::NoUnwind), false);
        let main_ty = m.func_ty(void, vec![]);
        m.function("main", main_ty, None, true);
        let [entry, outer, inner, body, exit] = [(); 5].map(|()| m.new_block());
        let two = m.i32(2);
        let x = m.call(entry, source, vec![two]);
        m.terminate(entry, Term::Br(outer));
        let c = m.cmp(outer, pred::IULT, x, two);
        m.terminate(outer, Term::CondBr(c, inner, exit));
        m.terminate(inner, Term::Br(body));
        let d = m.cmp(body, pred::IULT, x, two);
        let to_inner = m.new_block();
        m.terminate(to_inner, Term::Br(inner));
        let to_outer = if latches {
            let latch = m.new_block();
            m.terminate(latch, Term::Br(outer));
            latch
        } else {
            outer
        };
        m.terminate(body, Term::CondBr(d, to_inner, to_outer));
        m.terminate(exit, Term::Ret);
        m.write()
    };

    assert_eq!(build(true), build(false));
}

#[test]
fn successors_of_each_terminator() {
    assert!(successors(None).is_empty());
    assert!(successors(Some(Term::Ret)).is_empty());
    assert_eq!(&*successors(Some(Term::Br(7))), &[7]);
    assert_eq!(&*successors(Some(Term::CondBr(V::Const(0), 3, 5))), &[3, 5]);
}

/// The written bytes are pinned to what the writer produced before the
/// worklist and the reused record buffers.
#[test]
fn written_bytes_unchanged() {
    for ((regs, stages, read), len, hash) in [
        ((64, 64, 64), 38_916, 0x9586_730c_f953_4a45),
        ((128, 256, 32), 295_952, 0x89e5_de2d_64f0_8785),
    ] {
        let bytes = synthetic(regs, stages, read).write();
        assert_eq!((bytes.len(), fnv(&bytes)), (len, hash), "{regs}x{stages}");
    }
}

#[test]
#[ignore = "benchmark: cargo test --release -p victory-shader bitcode -- --ignored --nocapture"]
fn bench_write() {
    for (regs, stages, read) in [(64, 64, 64), (128, 256, 32), (256, 512, 256)] {
        let m = synthetic(regs, stages, read);
        let bytes = m.write();
        let runs = 5;
        let t = std::time::Instant::now();
        for _ in 0..runs {
            std::hint::black_box(m.write());
        }
        let per = t.elapsed() / runs;
        println!(
            "write {regs} regs x {stages} stages ({} insts): {per:?}, {} bytes, fnv {:#018x}",
            m.insts.len(),
            bytes.len(),
            fnv(&bytes)
        );
    }
}
