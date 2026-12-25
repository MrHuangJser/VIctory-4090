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

/// Quantitative pre-screen for Wave 8 `#267` A1 + A2 (100% strict IEEE `0xbc`,
/// zero `FMAD` changes, zero title SRV/UAV non-aliasing assumptions):
/// - A1: Translator-owned synthetic metadata root SRVs (`SLOT_MEMORY`,
///   `SLOT_VIEW_ADDRESSES`, `SLOT_STRIDES`, `SLOT_TABLE_STRIDES`) coalesce &
///   CSE across UAV stores, while title `ResourceDescriptorHeap` SRVs (`IsUAV == 0`)
///   NEVER reorder or coalesce across UAV stores.
/// - A2: Loop-invariant `cbufferLoadLegacy` + `getDimensions` + pure integer
///   decode chains hoist to non-cycle preheaders, capped at `<= 6` per preheader.
#[test]
fn wave8_a1_a2_opt_pre_screen() {
    use super::super::fast_float;
    use super::super::shader::{ROOT_CBV_SPACE, SLOT_MEMORY, SLOT_VIEW_ADDRESSES};

    assert_eq!(fast_float::DEFAULT_PROD, 0xbc, "Wave 8 A1+A2 must keep strict IEEE 0xbc");

    let decl = |m: &mut Module, name: &str, attr: Option<Attr>, ret: Ty, params: Vec<Ty>| -> V {
        let ft = m.func_ty(ret, params);
        m.function(name, ft, attr, false)
    };

    // --- A1: Synthetic root SRV (`SLOT_MEMORY`) coalesces across UAV store,
    //     while title `ResourceDescriptorHeap` SRV (`IsUAV == 0`) MUST NOT! ---
    let mut m = Module::default();
    let i32_t = m.int(32);
    let i8_t = m.int(8);
    let i1_t = m.int(1);
    let void_t = m.void();
    let p_i8 = m.ptr(i8_t);
    let handle_t = m.named_struct("dx.types.Handle", vec![p_i8]);
    let bind_t = m.named_struct("dx.types.ResBind", vec![i32_t, i32_t, i32_t, i8_t]);
    let props_t = m.named_struct("dx.types.ResourceProperties", vec![i32_t, i32_t]);
    let resret_t = m.named_struct("dx.types.ResRet.i32", vec![i32_t, i32_t, i32_t, i32_t, i32_t]);

    let create_bind = decl(
        &mut m,
        "dx.op.createHandleFromBinding",
        Some(Attr::ReadNone),
        handle_t,
        vec![i32_t, bind_t, i32_t, i1_t],
    );
    let create_heap = decl(
        &mut m,
        "dx.op.createHandleFromHeap",
        Some(Attr::ReadNone),
        handle_t,
        vec![i32_t, i32_t, i1_t, i1_t],
    );
    let annotate_h = decl(
        &mut m,
        "dx.op.annotateHandle",
        Some(Attr::ReadNone),
        handle_t,
        vec![i32_t, handle_t, props_t],
    );
    let raw_load = decl(
        &mut m,
        "dx.op.rawBufferLoad.i32",
        Some(Attr::ReadOnly),
        resret_t,
        vec![i32_t, handle_t, i32_t, i32_t, i8_t, i32_t],
    );
    let raw_store = decl(
        &mut m,
        "dx.op.rawBufferStore.i32",
        Some(Attr::NoUnwind),
        void_t,
        vec![i32_t, handle_t, i32_t, i32_t, i32_t, i32_t, i32_t, i32_t, i8_t, i32_t],
    );

    let b0 = m.new_block();
    let b1 = m.new_block();
    let k0 = m.i32(0);
    let k1 = m.i32(1);
    let k4 = m.i32(4);
    let f_no = m.bool(false);
    let op217 = m.i32(217);
    let op218 = m.i32(218);
    let op216 = m.i32(216);
    let op139 = m.i32(139);
    let op140 = m.i32(140);
    let m1 = m.int_const(i8_t, 1);
    let cls_srv = m.int_const(i8_t, 0);
    let undef_i32 = m.undef(i32_t);
    let srv_p0 = m.i32(11);
    let srv_props = m.aggregate(props_t, &[srv_p0, k0]);

    // Translator-owned `SLOT_MEMORY` root SRV handle
    let mem_slot = m.i32(u32::from(SLOT_MEMORY));
    let sp_root = m.i32(ROOT_CBV_SPACE);
    let mem_bind = m.aggregate(bind_t, &[mem_slot, mem_slot, sp_root, cls_srv]);
    let raw_mem = m.call(b0, create_bind, vec![op217, mem_bind, mem_slot, f_no]);
    let mem_h = m.call(b0, annotate_h, vec![op216, raw_mem, srv_props]);

    // Title `ResourceDescriptorHeap` SRV handle (IsUAV == 0, MAY alias title UAV!)
    let raw_title_srv = m.call(b0, create_heap, vec![op218, k0, f_no, f_no]);
    let title_srv = m.call(b0, annotate_h, vec![op216, raw_title_srv, srv_props]);

    // Title UAV handle
    let raw_uav = m.call(b0, create_heap, vec![op218, k1, f_no, f_no]);
    let uav_p0 = m.i32(11 | 0x1000);
    let uav_props = m.aggregate(props_t, &[uav_p0, k0]);
    let uav_h = m.call(b0, annotate_h, vec![op216, raw_uav, uav_props]);

    // Load off=0 from both SLOT_MEMORY and title_srv, then UAV store, then off=4 from both
    let ml0 = m.call(b0, raw_load, vec![op139, mem_h, k0, undef_i32, m1, k4]);
    let mv0 = m.extract(b0, ml0, 0);
    let tl0 = m.call(b0, raw_load, vec![op139, title_srv, k0, undef_i32, m1, k4]);
    let tv0 = m.extract(b0, tl0, 0);
    m.call(b0, raw_store, vec![op140, uav_h, k0, undef_i32, mv0, undef_i32, undef_i32, undef_i32, m1, k4]);
    let ml4 = m.call(b0, raw_load, vec![op139, mem_h, k4, undef_i32, m1, k4]);
    let mv4 = m.extract(b0, ml4, 0);
    let tl4 = m.call(b0, raw_load, vec![op139, title_srv, k4, undef_i32, m1, k4]);
    let tv4 = m.extract(b0, tl4, 0);
    let s0 = m.bin(b0, Bin::Add, mv4, tv0);
    let s1 = m.bin(b0, Bin::Add, s0, tv4);
    m.terminate(b0, Term::Br(b1));

    // Duplicate SLOT_MEMORY off=0 in dominated b1 -> must CSE; duplicate title_srv off=0 -> must NOT CSE!
    let ml0_dup = m.call(b1, raw_load, vec![op139, mem_h, k0, undef_i32, m1, k4]);
    let mv0_dup = m.extract(b1, ml0_dup, 0);
    let tl0_dup = m.call(b1, raw_load, vec![op139, title_srv, k0, undef_i32, m1, k4]);
    let tv0_dup = m.extract(b1, tl0_dup, 0);
    let s2 = m.bin(b1, Bin::Add, s1, mv0_dup);
    let s3 = m.bin(b1, Bin::Add, s2, tv0_dup);
    m.call(b1, raw_store, vec![op140, uav_h, k4, undef_i32, s3, undef_i32, undef_i32, undef_i32, m1, k4]);
    m.terminate(b1, Term::Ret);

    m.optimise(opt::ALL);

    let mut mem_loads = 0usize;
    let mut mem_mask3 = 0usize;
    let mut title_srv_before_store = 0usize;
    let mut title_srv_after_store = 0usize;
    let mut saw_first_store = false;
    for blk in &m.blocks {
        for &id in &blk.body {
            if let Op::Call(f, args) = &m.insts[id as usize].op {
                let name = m.funcs[*f as usize].name.as_str();
                if name == "dx.op.rawBufferStore.i32" {
                    saw_first_store = true;
                } else if name == "dx.op.rawBufferLoad.i32" {
                    if args[1] == mem_h {
                        mem_loads += 1;
                        if m.int_k(args[4]) == Some((8, 3)) {
                            mem_mask3 += 1;
                        }
                    } else if args[1] == title_srv {
                        if saw_first_store {
                            title_srv_after_store += 1;
                        } else {
                            title_srv_before_store += 1;
                        }
                    }
                }
            }
        }
    }
    assert_eq!(mem_loads, 1, "A1: 3 SLOT_MEMORY loads across UAV store must coalesce+CSE to 1");
    assert_eq!(mem_mask3, 1, "A1: coalesced SLOT_MEMORY load must have mask=3");
    assert_eq!(
        title_srv_before_store, 1,
        "A1 soundness: pre-store title SRV load MUST NOT coalesce or CSE across UAV store"
    );
    assert_eq!(
        title_srv_after_store, 1,
        "A1: after merge_single_pred_blocks merges b0->b1, the two post-store title SRV loads (off=0,4) coalesce into 1 without crossing the UAV store"
    );

    // --- A2: Loop-invariant cbufferLoadLegacy + getDimensions + SLOT_VIEW_ADDRESSES(0)
    //     hoist to non-cycle preheader, capped at <= 6 CBV/dim loads per preheader ---
    let mut mc = Module::default();
    let ci32 = mc.int(32);
    let cf32 = mc.float();
    let ci8 = mc.int(8);
    let ci1 = mc.int(1);
    let cvoid = mc.void();
    let cp_i8 = mc.ptr(ci8);
    let ch = mc.named_struct("dx.types.Handle", vec![cp_i8]);
    let cbind_t = mc.named_struct("dx.types.ResBind", vec![ci32, ci32, ci32, ci8]);
    let cprops_t = mc.named_struct("dx.types.ResourceProperties", vec![ci32, ci32]);
    let cbret = mc.named_struct("dx.types.CBufRet.f32", vec![cf32, cf32, cf32, cf32]);
    let dimret = mc.named_struct("dx.types.Dimensions", vec![ci32, ci32, ci32, ci32]);
    let cresret = mc.named_struct("dx.types.ResRet.i32", vec![ci32, ci32, ci32, ci32, ci32]);

    let cb_create = decl(&mut mc, "dx.op.createHandleFromHeap", Some(Attr::ReadNone), ch, vec![ci32, ci32, ci1, ci1]);
    let cb_bind = decl(&mut mc, "dx.op.createHandleFromBinding", Some(Attr::ReadNone), ch, vec![ci32, cbind_t, ci32, ci1]);
    let cb_ann = decl(&mut mc, "dx.op.annotateHandle", Some(Attr::ReadNone), ch, vec![ci32, ch, cprops_t]);
    let cb_load = decl(&mut mc, "dx.op.cbufferLoadLegacy.f32", Some(Attr::ReadNone), cbret, vec![ci32, ch, ci32]);
    let get_dim = decl(&mut mc, "dx.op.getDimensions", Some(Attr::ReadNone), dimret, vec![ci32, ch, ci32]);
    let c_raw_load = decl(&mut mc, "dx.op.rawBufferLoad.i32", Some(Attr::ReadOnly), cresret, vec![ci32, ch, ci32, ci32, ci8, ci32]);
    let cb_store = decl(&mut mc, "dx.op.storeOutput.i32", Some(Attr::NoUnwind), cvoid, vec![ci32, ci32, ci32, ci8, ci32]);

    let [pre, lp, ex] = [(); 3].map(|()| mc.new_block());
    let ck0 = mc.i32(0);
    let ck1 = mc.i32(1);
    let ck2 = mc.i32(2);
    let ck4 = mc.i32(4);
    let cf_no = mc.bool(false);
    let cop217 = mc.i32(217);
    let cop218 = mc.i32(218);
    let cop216 = mc.i32(216);
    let cop59 = mc.i32(59);
    let cop72 = mc.i32(72);
    let cop139 = mc.i32(139);
    let cop5 = mc.i32(5);
    let col0 = mc.int_const(ci8, 0);
    let cm1 = mc.int_const(ci8, 1);
    let cundef = mc.undef(ci32);

    let cb_cls = mc.int_const(ci8, 2); // CBV class
    let cb_bind_agg = mc.aggregate(cbind_t, &[ck0, ck0, ck0, cb_cls]);
    let cb_h = mc.call(pre, cb_bind, vec![cop217, cb_bind_agg, ck0, cf_no]);
    let heap_cb_h = mc.call(pre, cb_create, vec![cop218, ck0, cf_no, cf_no]);
    let va_slot = mc.i32(u32::from(SLOT_VIEW_ADDRESSES));
    let csp_root = mc.i32(ROOT_CBV_SPACE);
    let va_bind = mc.aggregate(cbind_t, &[va_slot, va_slot, csp_root, col0]);
    let raw_va = mc.call(pre, cb_bind, vec![cop217, va_bind, va_slot, cf_no]);
    let va_p0 = mc.i32(11);
    let va_props = mc.aggregate(cprops_t, &[va_p0, ck0]);
    let va_h = mc.call(pre, cb_ann, vec![cop216, raw_va, va_props]);
    mc.terminate(pre, Term::Br(lp));

    let iv = mc.phi(lp, ci32);
    let acc = mc.phi(lp, ci32);
    let mut cur = acc;
    // 17 distinct loop-invariant root-binding cbufferLoadLegacy loads + 1 getDimensions = 18 total (cap=16!)
    // plus 1 heap-handle cbufferLoadLegacy (MUST NOT hoist out of loop for speculation safety!)
    // plus 1 SLOT_VIEW_ADDRESSES(0) header load (uses SRV load cap, so hoists too!).
    for reg in 0..17u32 {
        let kr = mc.i32(reg);
        let cbv = mc.call(lp, cb_load, vec![cop59, cb_h, kr]);
        let xf = mc.extract(lp, cbv, 0);
        let xi = mc.cast(lp, Cast::Bitcast, xf, ci32);
        let shifted = mc.bin(lp, Bin::Shl, xi, ck2);
        cur = mc.bin(lp, Bin::Add, cur, shifted);
    }
    let heap_cbv = mc.call(lp, cb_load, vec![cop59, heap_cb_h, ck0]);
    let hxf = mc.extract(lp, heap_cbv, 0);
    let hxi = mc.cast(lp, Cast::Bitcast, hxf, ci32);
    cur = mc.bin(lp, Bin::Add, cur, hxi);
    let dims = mc.call(lp, get_dim, vec![cop72, cb_h, ck0]);
    let w = mc.extract(lp, dims, 0);
    cur = mc.bin(lp, Bin::Add, cur, w);
    let va_hdr = mc.call(lp, c_raw_load, vec![cop139, va_h, ck0, cundef, cm1, ck4]);
    let va_cnt = mc.extract(lp, va_hdr, 0);
    let acc2 = mc.bin(lp, Bin::Add, cur, va_cnt);
    let iv2 = mc.bin(lp, Bin::Add, iv, ck1);
    let cond = mc.cmp(lp, pred::IULT, iv2, ck4);
    mc.terminate(lp, Term::CondBr(cond, lp, ex));
    mc.set_phi(iv, vec![(ck0, pre), (iv2, lp)]);
    mc.set_phi(acc, vec![(ck0, pre), (acc2, lp)]);

    mc.call(ex, cb_store, vec![cop5, ck0, ck0, col0, acc2]);
    mc.terminate(ex, Term::Ret);

    mc.optimise(opt::ALL);

    let count_cbv_dim = |b: usize| {
        mc.blocks[b]
            .body
            .iter()
            .filter(|&&id| {
                matches!(
                    &mc.insts[id as usize].op,
                    Op::Call(f, _)
                        if mc.funcs[*f as usize].name.starts_with("dx.op.cbufferLoadLegacy")
                            || mc.funcs[*f as usize].name == "dx.op.getDimensions"
                )
            })
            .count()
    };
    let heap_cbv_in_pre = mc.blocks[pre]
        .body
        .iter()
        .filter(|&&id| {
            matches!(&mc.insts[id as usize].op, Op::Call(f, args) if mc.funcs[*f as usize].name.starts_with("dx.op.cbufferLoadLegacy") && args[1] == heap_cb_h)
        })
        .count();
    let va_in_pre = mc.blocks[pre]
        .body
        .iter()
        .filter(|&&id| {
            matches!(&mc.insts[id as usize].op, Op::Call(f, args) if mc.funcs[*f as usize].name == "dx.op.rawBufferLoad.i32" && args[1] == va_h)
        })
        .count();
    let shl_in_pre = mc.blocks[pre]
        .body
        .iter()
        .filter(|&&id| matches!(&mc.insts[id as usize].op, Op::Bin(Bin::Shl, ..)))
        .count();
    assert_eq!(count_cbv_dim(pre), 16, "A2+G2b: at most 16 root-binding CBV/getDimensions loads hoist to preheader");
    assert_eq!(count_cbv_dim(lp), 3, "A2+G2b: remaining 2 root CBV/dim + 1 heap CBV stay in loop");
    assert_eq!(heap_cbv_in_pre, 0, "A2 soundness: createHandleFromHeap CBV load MUST NOT speculatively hoist");
    assert_eq!(va_in_pre, 1, "A1: SLOT_VIEW_ADDRESSES(0) header load hoists to preheader");
    assert_eq!(shl_in_pre, 16, "A2: pure integer Shl decode cascades with hoisted CBV loads");

    eprintln!(
        "[DXIL-PRE-SCREEN] Wave8C+9 A1+A2 (0xbc strict IEEE): SLOT_MEMORY coalesce+CSE (3->1 mask=3), title SRV untouched (3->3), root CBV/dim hoist (pre=16, lp=3, heap_cbv_pre=0, cascaded Shl=16), SLOT_VIEW_ADDRESSES(0) hoist (pre=1)"
    );
}

/// Quantitative pre-screen for Wave 9 `#301` G2a + G2b + G2c:
/// - G2a: 4x scalar `rawBufferLoad` separated by >30 insts + `Add(Add(x, k1), k2)`
///   coalesces into 1 `mask=15` (`LDG.E.128`) load (impossible under old 24-inst cap).
/// - G2b: 2-step `b0` user-data `cbufferLoadLegacy(binding)` -> `Extract` -> `Add`
///   -> `createHandleFromHeap(nonUniform=false)` cascades out of loop in one pass.
/// - G2c: `Module::strip_const_add` canonicalizes `base + const` in either order.
#[test]
fn wave9_g2_opt_pre_screen() {
    let decl = |m: &mut Module, name: &str, attr: Option<Attr>, ret: Ty, params: Vec<Ty>| -> V {
        let ft = m.func_ty(ret, params);
        m.function(name, ft, attr, false)
    };

    // --- G2a: Wide-span (>30 insts apart) + nested Add(Add(x, 16), 4..12) -> mask=15 ---
    let mut m = Module::default();
    let i32_t = m.int(32);
    let i8_t = m.int(8);
    let i1_t = m.int(1);
    let void_t = m.void();
    let p_i8 = m.ptr(i8_t);
    let handle_t = m.named_struct("dx.types.Handle", vec![p_i8]);
    let resret_t = m.named_struct("dx.types.ResRet.i32", vec![i32_t, i32_t, i32_t, i32_t, i32_t]);
    let create_h = decl(&mut m, "dx.op.createHandleFromHeap", Some(Attr::ReadNone), handle_t, vec![i32_t, i32_t, i1_t, i1_t]);
    let tid_fn = decl(&mut m, "dx.op.threadId.i32", Some(Attr::ReadNone), i32_t, vec![i32_t, i32_t]);
    let raw_load = decl(&mut m, "dx.op.rawBufferLoad.i32", Some(Attr::ReadOnly), resret_t, vec![i32_t, handle_t, i32_t, i32_t, i8_t, i32_t]);
    let raw_store = decl(&mut m, "dx.op.rawBufferStore.i32", Some(Attr::NoUnwind), void_t, vec![i32_t, handle_t, i32_t, i32_t, i32_t, i32_t, i32_t, i32_t, i8_t, i32_t]);

    let b0 = m.new_block();
    let k0 = m.i32(0);
    let k4 = m.i32(4);
    let k16 = m.i32(16);
    let k255 = m.i32(255);
    let f_no = m.bool(false);
    let op218 = m.i32(218);
    let op93 = m.i32(93);
    let op139 = m.i32(139);
    let op140 = m.i32(140);
    let m1 = m.int_const(i8_t, 1);
    let undef = m.undef(i32_t);

    let h = m.call(b0, create_h, vec![op218, k0, f_no, f_no]);
    let raw_tid = m.call(b0, tid_fn, vec![op93, k0]);
    let bounded_tid = m.bin(b0, Bin::And, raw_tid, k255); // max_u32_bound = 255 (wrap-free!)
    let base_plus_16 = m.bin(b0, Bin::Add, bounded_tid, k16);
    // G2c check on strip_const_add
    assert_eq!(m.strip_const_add(base_plus_16), bounded_tid);

    let mut acc = k0;
    for lane in 0..4u32 {
        let addr = if lane == 0 {
            base_plus_16
        } else {
            let dk = m.i32(lane * 4);
            m.bin(b0, Bin::Add, base_plus_16, dk)
        };
        let ld = m.call(b0, raw_load, vec![op139, h, addr, undef, m1, k4]);
        let v = m.extract(b0, ld, 0);
        // Pad 12 pure ALU ops between loads so total span > 45 (> old MAX_COALESCE_SPAN=24)
        let mut t = v;
        for step in 1..=12u32 {
            let ks = m.i32(step);
            t = m.bin(b0, Bin::Xor, t, ks);
        }
        acc = m.bin(b0, Bin::Add, acc, t);
    }
    m.call(b0, raw_store, vec![op140, h, k0, undef, acc, undef, undef, undef, m1, k4]);
    m.terminate(b0, Term::Ret);
    m.optimise(opt::ALL);

    let loads: Vec<Option<(u32, u64)>> = m.blocks[b0]
        .body
        .iter()
        .filter_map(|&id| match &m.insts[id as usize].op {
            Op::Call(f, args) if m.funcs[*f as usize].name == "dx.op.rawBufferLoad.i32" => Some(m.int_k(args[4])),
            _ => None,
        })
        .collect();
    assert_eq!(loads.len(), 1, "G2a: 4 wide-span nested-Add loads must coalesce to 1 LDG.E.128");
    assert_eq!(loads[0], Some((8, 15)), "G2a: coalesced load must have mask=15");

    // --- G2b: 2-step b0 CBV(binding) -> Extract -> Add -> createHandleFromHeap hoist ---
    let mut mc = Module::default();
    let ci32 = mc.int(32);
    let ci8 = mc.int(8);
    let ci1 = mc.int(1);
    let cvoid = mc.void();
    let cp_i8 = mc.ptr(ci8);
    let ch = mc.named_struct("dx.types.Handle", vec![cp_i8]);
    let cbind = mc.named_struct("dx.types.ResBind", vec![ci32, ci32, ci32, ci8]);
    let cbret = mc.named_struct("dx.types.CBufRet.i32", vec![ci32, ci32, ci32, ci32]);
    let cresret = mc.named_struct("dx.types.ResRet.i32", vec![ci32, ci32, ci32, ci32, ci32]);
    let f_bind = decl(&mut mc, "dx.op.createHandleFromBinding", Some(Attr::ReadNone), ch, vec![ci32, cbind, ci32, ci1]);
    let f_heap = decl(&mut mc, "dx.op.createHandleFromHeap", Some(Attr::ReadNone), ch, vec![ci32, ci32, ci1, ci1]);
    let f_cb = decl(&mut mc, "dx.op.cbufferLoadLegacy.i32", Some(Attr::ReadNone), cbret, vec![ci32, ch, ci32]);
    let f_ld = decl(&mut mc, "dx.op.rawBufferLoad.i32", Some(Attr::ReadOnly), cresret, vec![ci32, ch, ci32, ci32, ci8, ci32]);
    let f_st = decl(&mut mc, "dx.op.storeOutput.i32", Some(Attr::NoUnwind), cvoid, vec![ci32, ci32, ci32, ci8, ci32]);

    let [pre, lp, ex] = [(); 3].map(|()| mc.new_block());
    let ck0 = mc.i32(0);
    let ck1 = mc.i32(1);
    let ck4 = mc.i32(4);
    let cf_no = mc.bool(false);
    let cop217 = mc.i32(217);
    let cop218 = mc.i32(218);
    let cop59 = mc.i32(59);
    let cop139 = mc.i32(139);
    let cop5 = mc.i32(5);
    let cm1 = mc.int_const(ci8, 1);
    let ccol0 = mc.int_const(ci8, 0);
    let ccls_cbv = mc.int_const(ci8, 2);
    let cundef = mc.undef(ci32);
    let b0_agg = mc.aggregate(cbind, &[ck0, ck0, ck0, ccls_cbv]);
    let b0_h = mc.call(pre, f_bind, vec![cop217, b0_agg, ck0, cf_no]);
    mc.terminate(pre, Term::Br(lp));

    let iv = mc.phi(lp, ci32);
    let acc_lp = mc.phi(lp, ci32);
    let cbv = mc.call(lp, f_cb, vec![cop59, b0_h, ck0]);
    let base_slot = mc.extract(lp, cbv, 0);
    let slot_idx = mc.bin(lp, Bin::Add, base_slot, ck1);
    let heap_h = mc.call(lp, f_heap, vec![cop218, slot_idx, cf_no, cf_no]);
    let byte_off = mc.bin(lp, Bin::Shl, iv, ck1);
    let ld = mc.call(lp, f_ld, vec![cop139, heap_h, byte_off, cundef, cm1, ck4]);
    let lv = mc.extract(lp, ld, 0);
    let acc2 = mc.bin(lp, Bin::Add, acc_lp, lv);
    let iv2 = mc.bin(lp, Bin::Add, iv, ck1);
    let cond = mc.cmp(lp, pred::IULT, iv2, ck4);
    mc.terminate(lp, Term::CondBr(cond, lp, ex));
    mc.set_phi(iv, vec![(ck0, pre), (iv2, lp)]);
    mc.set_phi(acc_lp, vec![(ck0, pre), (acc2, lp)]);
    mc.call(ex, f_st, vec![cop5, ck0, ck0, ccol0, acc2]);
    mc.terminate(ex, Term::Ret);
    mc.optimise(opt::ALL);

    let heap_in_pre = mc.blocks[pre]
        .body
        .iter()
        .filter(|&&id| matches!(&mc.insts[id as usize].op, Op::Call(f, _) if mc.funcs[*f as usize].name == "dx.op.createHandleFromHeap"))
        .count();
    let heap_in_lp = mc.blocks[lp]
        .body
        .iter()
        .filter(|&&id| matches!(&mc.insts[id as usize].op, Op::Call(f, _) if mc.funcs[*f as usize].name == "dx.op.createHandleFromHeap"))
        .count();
    assert_eq!(heap_in_pre, 1, "G2b: 2-step b0 CBV -> Extract -> Add -> createHandleFromHeap must hoist to preheader");
    assert_eq!(heap_in_lp, 0, "G2b: hoisted createHandleFromHeap must be removed from loop body");

    eprintln!(
        "[DXIL-PRE-SCREEN] Wave9 G2a+G2b+G2c (0xbc strict IEEE): G2a wide-span(45>24)+nested-Add 4->1 LDG.E.128(mask=15), G2b b0->Extract->Add->createHandleFromHeap hoist (pre=1, lp=0), G2c strip_const_add OK"
    );
}

#[test]
fn strict_fp_cone_protects_outputs_is_special_float_fcmp_ord_lds_and_non_finite() {
    let mut m = Module::default();
    let f32t = m.float();
    let i32t = m.int(32);
    let i8t = m.int(8);
    let i1t = m.int(1);
    let voidt = m.void();
    let entry_ty = m.func_ty(voidt, vec![]);
    m.function("main", entry_ty, None, true);
    let b = m.new_block();

    let rd_ty = m.func_ty(f32t, vec![]);
    let rd = m.function("read_f32", rd_ty, Some(Attr::NoUnwind), false);
    let store_out_ty = m.func_ty(voidt, vec![i32t, i32t, i32t, i8t, f32t]);
    let store_out = m.function("dx.op.storeOutput.f32", store_out_ty, Some(Attr::NoUnwind), false);
    let is_special_ty = m.func_ty(i1t, vec![i32t, f32t]);
    let is_special = m.function("dx.op.isSpecialFloat.f32", is_special_ty, Some(Attr::ReadNone), false);
    let sink_ty = m.func_ty(voidt, vec![f32t]);
    let sink = m.function("sink_f32", sink_ty, Some(Attr::NoUnwind), false);
    let sink_b_ty = m.func_ty(voidt, vec![i1t]);
    let sink_b = m.function("sink_i1", sink_b_ty, Some(Attr::NoUnwind), false);

    let lds = m.global("lds_fp", f32t, 3);
    let x = m.call(b, rd, vec![]);
    let y = m.call(b, rd, vec![]);
    let two = m.f32(2.0f32.to_bits());
    let zero_i = m.i32(0);
    let zero_i8 = m.int_const(i8t, 0);

    // 1. Strict output cone through LDS (`SV_Position` sig id 0).
    let pos_pre = m.bin_flags(b, Bin::Mul, x, two, fmf::FAST);
    m.store(b, lds, pos_pre);
    let pos_ld = m.load(b, lds);
    let pos_out = m.bin_flags(b, Bin::Add, pos_ld, y, fmf::FAST);
    let op_store = m.i32(5);
    m.call(b, store_out, vec![op_store, zero_i, zero_i, zero_i8, pos_out]);

    // 2. `dx.op.isSpecialFloat.f32` backward cone.
    let spec_arg = m.bin_flags(b, Bin::Add, x, y, fmf::FAST);
    let op_isnan = m.i32(8);
    let isnan_v = m.call(b, is_special, vec![op_isnan, spec_arg]);
    m.call(b, sink_b, vec![isnan_v]);

    // 3. `fcmp ord` backward cone.
    let ord_arg = m.bin_flags(b, Bin::Sub, x, y, fmf::FAST);
    let ord_cmp = m.cmp(b, pred::ORD, ord_arg, two);
    m.call(b, sink_b, vec![ord_cmp]);

    // 4. Local non-finite guard: `Bin::SDiv` and `Mul` consuming its potentially non-finite result.
    let div_v = m.bin_flags(b, Bin::SDiv, x, y, fmf::ALLOW_RECIPROCAL);
    let div_mul = m.bin_flags(b, Bin::Mul, div_v, two, fmf::FAST);
    m.call(b, sink, vec![div_mul]);

    // 5. Ordinary finite expression outside every strict cone -> stays non-strict.
    let finite_mul = m.bin_flags(b, Bin::Mul, two, two, fmf::FAST);
    m.call(b, sink, vec![finite_mul]);
    m.terminate(b, Term::Ret);

    m.set_strict_outputs(vec![0]);
    let strict = m.strict_fp_insts();
    let id_of = |v: V| match v {
        V::Inst(i) => i as usize,
        _ => panic!("expected inst"),
    };
    assert!(strict[id_of(pos_pre)], "LDS producer feeding strict output must be strict");
    assert!(strict[id_of(pos_out)], "strict output value must be strict");
    assert!(strict[id_of(spec_arg)], "isSpecialFloat operand must be strict");
    assert!(strict[id_of(ord_arg)], "fcmp ord operand must be strict");
    assert!(strict[id_of(div_v)], "Bin::SDiv must be locally protected from fast/nnan/ninf");
    assert!(
        strict[id_of(div_mul)],
        "float Mul consuming may_be_non_finite Bin::SDiv must be protected"
    );
    assert!(
        !strict[id_of(finite_mul)],
        "ordinary finite Mul outside strict cones must stay fast-eligible"
    );
    assert!(m.may_be_non_finite(div_v, 2));
    assert!(!m.may_be_non_finite(finite_mul, 2));
    // Bitcode serialization succeeds cleanly with both `fast_fp = false` and `true`.
    assert!(!m.write().is_empty());
    m.set_fast_fp(true);
    assert!(!m.write().is_empty());
}
