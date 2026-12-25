//! Tier 1 unit tests for post-optimisation DXIL [`Census`] metrics.

use super::super::{Attr, Bin, Module, Term, V, opt, pred};
use super::{KINDS, Tag, counting};

fn decl(m: &mut Module, name: &str, attr: Option<Attr>, ret: super::super::Ty, params: Vec<super::super::Ty>) -> V {
    let fty = m.func_ty(ret, params);
    m.ptr(fty);
    m.function(name, fty, attr, false)
}

#[test]
fn nonuniform_handle_clears_to_zero_after_opt_and_keeps_divergent() {
    let mut m = Module::default();
    let i32t = m.int(32);
    let i8t = m.int(8);
    let i1t = m.int(1);
    let void_t = m.void();
    let p_i8 = m.ptr(i8t);
    let handle_t = m.named_struct("dx.types.Handle", vec![p_i8]);
    let resret_t = m.named_struct("dx.types.ResRet.i32", vec![i32t, i32t, i32t, i32t, i32t]);

    let main_ty = m.func_ty(void_t, vec![]);
    m.ptr(main_ty);
    m.function("main", main_ty, None, true);

    let f_heap = decl(
        &mut m,
        "dx.op.createHandleFromHeap",
        Some(Attr::ReadNone),
        handle_t,
        vec![i32t, i32t, i1t, i1t],
    );
    let f_tid = decl(&mut m, "dx.op.threadId.i32", Some(Attr::ReadNone), i32t, vec![i32t, i32t]);
    let f_load = decl(
        &mut m,
        "dx.op.rawBufferLoad.i32",
        Some(Attr::ReadOnly),
        resret_t,
        vec![i32t, handle_t, i32t, i32t, i8t, i32t],
    );
    let f_store = decl(
        &mut m,
        "dx.op.rawBufferStore.i32",
        Some(Attr::NoUnwind),
        void_t,
        vec![i32t, handle_t, i32t, i32t, i32t, i32t, i32t, i32t, i8t, i32t],
    );

    let b = m.new_block();
    let (k0, k4, op218, op93, op139, op140) = (m.i32(0), m.i32(4), m.i32(218), m.i32(93), m.i32(139), m.i32(140));
    let (f_no, f_yes, m1, undef) = (m.bool(false), m.bool(true), m.int_const(i8t, 1), m.undef(i32t));

    // Uniform index (const 0) marked nonUniform=true: opt.rs clears nonUniform to false.
    let h_unif = m.call(b, f_heap, vec![op218, k0, f_no, f_yes]);
    // Dead handle marked nonUniform=true: drop_dead removes it completely.
    let tid = m.call(b, f_tid, vec![op93, k0]);
    let _h_dead = m.call(b, f_heap, vec![op218, tid, f_no, f_yes]);
    let ld = m.call(b, f_load, vec![op139, h_unif, k0, undef, m1, k4]);
    let val = m.extract(b, ld, 0);
    m.call(b, f_store, vec![op140, h_unif, k0, undef, val, undef, undef, undef, m1, k4]);
    m.terminate(b, Term::Ret);

    let before = m.census();
    assert_eq!(before.get("nonuniform_handle"), Some(2));
    assert_eq!(before.get("handle"), Some(2));

    m.optimise(opt::ALL);
    let after = m.census();
    assert_eq!(
        after.get("nonuniform_handle"),
        Some(0),
        "uniform nonUniform cleared by opt.rs and dead handle dropped"
    );
    assert_eq!(after.get("handle"), Some(1));

    // Now verify a live divergent index keeps nonUniform=true after opt.rs.
    let mut m2 = Module::default();
    let i32t = m2.int(32);
    let i8t = m2.int(8);
    let i1t = m2.int(1);
    let void_t = m2.void();
    let p_i8 = m2.ptr(i8t);
    let handle_t = m2.named_struct("dx.types.Handle", vec![p_i8]);
    let main_ty = m2.func_ty(void_t, vec![]);
    m2.ptr(main_ty);
    m2.function("main", main_ty, None, true);
    let f_heap = decl(
        &mut m2,
        "dx.op.createHandleFromHeap",
        Some(Attr::ReadNone),
        handle_t,
        vec![i32t, i32t, i1t, i1t],
    );
    let f_tid = decl(&mut m2, "dx.op.threadId.i32", Some(Attr::ReadNone), i32t, vec![i32t, i32t]);
    let f_store = decl(
        &mut m2,
        "dx.op.rawBufferStore.i32",
        Some(Attr::NoUnwind),
        void_t,
        vec![i32t, handle_t, i32t, i32t, i32t, i32t, i32t, i32t, i8t, i32t],
    );
    let b = m2.new_block();
    let (k0, k4, op218, op93, op140) = (m2.i32(0), m2.i32(4), m2.i32(218), m2.i32(93), m2.i32(140));
    let (f_no, f_yes, m1, undef) = (m2.bool(false), m2.bool(true), m2.int_const(i8t, 1), m2.undef(i32t));
    let tid = m2.call(b, f_tid, vec![op93, k0]);
    let h_div = m2.call(b, f_heap, vec![op218, tid, f_no, f_yes]);
    m2.call(b, f_store, vec![op140, h_div, k0, undef, tid, undef, undef, undef, m1, k4]);
    m2.terminate(b, Term::Ret);
    m2.optimise(opt::ALL);
    assert_eq!(m2.census().get("nonuniform_handle"), Some(1));
}

#[test]
fn rq_allocs_counts_only_reachable_surviving_allocate_ray_query() {
    let mut m = Module::default();
    let i32t = m.int(32);
    let void_t = m.void();
    let main_ty = m.func_ty(void_t, vec![]);
    m.ptr(main_ty);
    m.function("main", main_ty, None, true);
    let f_alloc = decl(
        &mut m,
        "dx.op.allocateRayQuery",
        Some(Attr::NoUnwind),
        i32t,
        vec![i32t, i32t],
    );
    let f_abort = decl(
        &mut m,
        "dx.op.rayQuery_Abort",
        Some(Attr::NoUnwind),
        void_t,
        vec![i32t, i32t],
    );

    let b0 = m.new_block();
    let b_dead = m.new_block();
    let (op178, op181, k0) = (m.i32(178), m.i32(181), m.i32(0));
    let rq_live = m.call(b0, f_alloc, vec![op178, k0]);
    m.call(b0, f_abort, vec![op181, rq_live]);
    m.terminate(b0, Term::Ret);

    // Unreachable block also calls allocateRayQuery; must not be counted.
    let rq_dead = m.call(b_dead, f_alloc, vec![op178, k0]);
    m.call(b_dead, f_abort, vec![op181, rq_dead]);
    m.terminate(b_dead, Term::Ret);

    m.optimise(opt::ALL);
    let c = m.census();
    assert_eq!(c.get("rq_allocs"), Some(1));
}

#[test]
fn guarded_either_diamonds_counts_provenance_and_tracks_fusion_and_pruning() {
    counting(|| {
        let mut m = Module::default();
        let i32t = m.int(32);
        let void_t = m.void();
        let main_ty = m.func_ty(void_t, vec![]);
        m.ptr(main_ty);
        m.function("main", main_ty, None, true);
        let f_tid = decl(&mut m, "dx.op.threadId.i32", Some(Attr::ReadNone), i32t, vec![i32t, i32t]);
        let f_out = decl(&mut m, "dx.op.storeOutput.i32", Some(Attr::NoUnwind), void_t, vec![i32t, i32t]);

        let b0 = m.new_block();
        let (k0, k1, k2, k3, op93) = (m.i32(0), m.i32(1), m.i32(2), m.i32(3), m.i32(93));
        let tid = m.call(b0, f_tid, vec![op93, k0]);
        let c1 = m.cmp(b0, pred::EQ, tid, k1);
        let c2 = m.cmp(b0, pred::EQ, tid, k2);

        // Two adjacent identical 3-way guarded-either diamonds: fuse_guarded_diamonds merges them into 1.
        let (t1, k_b1, m1, j1) = (m.new_block(), m.new_block(), m.new_block(), m.new_block());
        m.note_guarded_either(k_b1);
        m.terminate(b0, Term::CondBr(c1, t1, k_b1));
        let va1 = m.bin(t1, Bin::Add, tid, k1);
        m.terminate(t1, Term::Br(j1));
        m.terminate(k_b1, Term::CondBr(c2, m1, j1));
        let vb1 = m.bin(m1, Bin::Add, tid, k2);
        m.terminate(m1, Term::Br(j1));
        let p1 = m.phi(j1, i32t);
        m.set_phi(p1, vec![(va1, t1), (vb1, m1), (k0, k_b1)]);

        let (t2, k_b2, m2, j2) = (m.new_block(), m.new_block(), m.new_block(), m.new_block());
        m.note_guarded_either(k_b2);
        m.terminate(j1, Term::CondBr(c1, t2, k_b2));
        let va2 = m.bin(t2, Bin::Add, p1, k1);
        m.terminate(t2, Term::Br(j2));
        m.terminate(k_b2, Term::CondBr(c2, m2, j2));
        let vb2 = m.bin(m2, Bin::Add, p1, k2);
        m.terminate(m2, Term::Br(j2));
        let p2 = m.phi(j2, i32t);
        m.set_phi(p2, vec![(va2, t2), (vb2, m2), (k0, k_b2)]);

        // A third guarded-either diamond whose second branch is constant false (pruned by opt).
        let (t3, k_b3, m3, j3) = (m.new_block(), m.new_block(), m.new_block(), m.new_block());
        m.note_guarded_either(k_b3);
        let f_false = m.bool(false);
        m.terminate(j2, Term::CondBr(c1, t3, k_b3));
        let va3 = m.bin(t3, Bin::Add, p2, k3);
        m.terminate(t3, Term::Br(j3));
        m.terminate(k_b3, Term::CondBr(f_false, m3, j3));
        let vb3 = m.bin(m3, Bin::Add, p2, k1);
        m.terminate(m3, Term::Br(j3));
        let p3 = m.phi(j3, i32t);
        m.set_phi(p3, vec![(va3, t3), (vb3, m3), (k0, k_b3)]);

        // An untagged 3-way if/else-if diamond (normal control flow, not guarded_either): never counted.
        let (tu, ku, mu, ju) = (m.new_block(), m.new_block(), m.new_block(), m.new_block());
        m.terminate(j3, Term::CondBr(c1, tu, ku));
        let vau = m.bin(tu, Bin::Xor, p3, k1);
        m.terminate(tu, Term::Br(ju));
        m.terminate(ku, Term::CondBr(c2, mu, ju));
        let vbu = m.bin(mu, Bin::Xor, p3, k2);
        m.terminate(mu, Term::Br(ju));
        let pu = m.phi(ju, i32t);
        m.set_phi(pu, vec![(vau, tu), (vbu, mu), (p3, ku)]);

        m.call(ju, f_out, vec![k0, pu]);
        m.terminate(ju, Term::Ret);

        assert_eq!(m.census().get("guarded_either_diamonds"), Some(3));
        m.optimise(opt::ALL);
        assert_eq!(
            m.census().get("guarded_either_diamonds"),
            Some(1),
            "2 fused into 1, 1 pruned to 0, untagged normal if/else-if ignored"
        );
    });
}

#[test]
fn f16_emulated_and_precise_fmad_split_respect_post_opt_liveness() {
    counting(|| {
        let mut m = Module::default();
        let i32t = m.int(32);
        let f32t = m.float();
        let void_t = m.void();
        let main_ty = m.func_ty(void_t, vec![]);
        m.ptr(main_ty);
        m.function("main", main_ty, None, true);
        let f_in = decl(&mut m, "dx.op.loadInput.f32", Some(Attr::ReadNone), f32t, vec![i32t, i32t]);
        let f_cvt = decl(&mut m, "dx.op.legacyF32ToF16", Some(Attr::ReadNone), i32t, vec![i32t, f32t]);
        let f_out_f = decl(&mut m, "dx.op.storeOutput.f32", Some(Attr::NoUnwind), void_t, vec![i32t, f32t]);
        let f_out_i = decl(&mut m, "dx.op.storeOutput.i32", Some(Attr::NoUnwind), void_t, vec![i32t, i32t]);

        let b = m.new_block();
        let (k0, k1, k2, op130) = (m.i32(0), m.i32(1), m.i32(2), m.i32(130));
        let a = m.call(b, f_in, vec![k0, k0]);
        let bb = m.call(b, f_in, vec![k0, k1]);
        let cc = m.call(b, f_in, vec![k0, k2]);

        // Packed f16 op: two halves recorded as one source op; only low half stays live.
        let lo = m.call(b, f_cvt, vec![op130, a]);
        let hi_dead = m.call(b, f_cvt, vec![op130, bb]);
        m.note_f16_emulated(&[lo, hi_dead]);

        // Dead f16 op: both halves dropped by opt -> must not be counted.
        let dead_f16 = m.call(b, f_cvt, vec![op130, cc]);
        m.note_f16_emulated(&[dead_f16]);

        // Tagged precise_fmad_split (survives).
        let mul1 = m.bin(b, Bin::Mul, a, bb);
        let sum1 = m.bin(b, Bin::Add, mul1, cc);
        m.tag(sum1, Tag::PreciseFmadSplit);

        // Untagged fmul + fadd (separate mul/add): must NOT count as precise_fmad_split.
        let mul2 = m.bin(b, Bin::Mul, bb, cc);
        let sum2 = m.bin(b, Bin::Add, mul2, a);

        // Dead tagged precise_fmad_split: dropped by opt -> must not be counted.
        let mul_dead = m.bin(b, Bin::Mul, a, cc);
        let sum_dead = m.bin(b, Bin::Add, mul_dead, bb);
        m.tag(sum_dead, Tag::PreciseFmadSplit);

        m.call(b, f_out_i, vec![k0, lo]);
        m.call(b, f_out_f, vec![k1, sum1]);
        m.call(b, f_out_f, vec![k2, sum2]);
        m.terminate(b, Term::Ret);

        let before = m.census();
        assert_eq!(before.get("f16_emulated"), Some(2));
        assert_eq!(before.get("precise_fmad_split"), Some(2));

        m.optimise(opt::ALL);
        let after = m.census();
        assert_eq!(after.get("f16_emulated"), Some(1));
        assert_eq!(after.get("precise_fmad_split"), Some(1));
        assert!(KINDS.contains(&"nonuniform_handle"));
        assert!(KINDS.contains(&"f16_emulated"));
        assert!(KINDS.contains(&"guarded_either_diamonds"));
        assert!(KINDS.contains(&"rq_allocs"));
        assert!(KINDS.contains(&"precise_fmad_split"));
    });
}

#[test]
fn cse_preserves_precise_fmad_split_and_f16_emulated_in_both_orders() {
    let run_order = |tagged_first: bool| -> (u32, u32, Vec<u8>) {
        counting(|| {
            let mut m = Module::default();
            let i32t = m.int(32);
            let f32t = m.float();
            let void_t = m.void();
            let main_ty = m.func_ty(void_t, vec![]);
            m.ptr(main_ty);
            m.function("main", main_ty, None, true);
            let f_in = decl(&mut m, "dx.op.loadInput.f32", Some(Attr::ReadNone), f32t, vec![i32t, i32t]);
            let f_cvt = decl(&mut m, "dx.op.legacyF32ToF16", Some(Attr::ReadNone), i32t, vec![i32t, f32t]);
            let f_out_f = decl(&mut m, "dx.op.storeOutput.f32", Some(Attr::NoUnwind), void_t, vec![i32t, f32t]);
            let f_out_i = decl(&mut m, "dx.op.storeOutput.i32", Some(Attr::NoUnwind), void_t, vec![i32t, i32t]);

            let b = m.new_block();
            let (k0, k1, k2, k3, op130) = (m.i32(0), m.i32(1), m.i32(2), m.i32(3), m.i32(130));
            let a = m.call(b, f_in, vec![k0, k0]);
            let bb = m.call(b, f_in, vec![k0, k1]);
            let cc = m.call(b, f_in, vec![k0, k2]);

            // Two identical fmul+fadd expressions: one tagged PreciseFmadSplit, one untagged.
            let m1 = m.bin(b, Bin::Mul, a, bb);
            let s1 = m.bin(b, Bin::Add, m1, cc);
            let m2 = m.bin(b, Bin::Mul, a, bb);
            let s2 = m.bin(b, Bin::Add, m2, cc);
            if tagged_first {
                m.tag(s1, Tag::PreciseFmadSplit);
            } else {
                m.tag(s2, Tag::PreciseFmadSplit);
            }

            // Two identical legacyF32ToF16 calls: one tracked as f16_emulated, one untagged.
            let h1 = m.call(b, f_cvt, vec![op130, s1]);
            let h2 = m.call(b, f_cvt, vec![op130, s2]);
            if tagged_first {
                m.note_f16_emulated(&[h1]);
            } else {
                m.note_f16_emulated(&[h2]);
            }

            m.call(b, f_out_f, vec![k0, s1]);
            m.call(b, f_out_f, vec![k1, s2]);
            m.call(b, f_out_i, vec![k2, h1]);
            m.call(b, f_out_i, vec![k3, h2]);
            m.terminate(b, Term::Ret);

            m.optimise(opt::ALL);
            let c = m.census();
            let bytes = m.write();
            (
                c.get("precise_fmad_split").unwrap(),
                c.get("f16_emulated").unwrap(),
                bytes,
            )
        })
    };

    let (fmad_tf, f16_tf, bytes_tf) = run_order(true);
    let (fmad_uf, f16_uf, bytes_uf) = run_order(false);
    assert_eq!(fmad_tf, 1, "tagged-first CSE must keep precise_fmad_split=1");
    assert_eq!(fmad_uf, 1, "untagged-first CSE must propagate precise_fmad_split=1");
    assert_eq!(f16_tf, 1, "tagged-first CSE must keep f16_emulated=1");
    assert_eq!(f16_uf, 1, "untagged-first CSE must propagate f16_emulated=1");
    assert_eq!(bytes_tf, bytes_uf, "provenance propagation must not alter emitted bitcode");
}

#[test]
fn clone_provenance_preserves_f16_and_fmad_when_only_clone_survives() {
    counting(|| {
        let mut m = Module::default();
        let i32t = m.int(32);
        let f32t = m.float();
        let void_t = m.void();
        let main_ty = m.func_ty(void_t, vec![]);
        m.ptr(main_ty);
        m.function("main", main_ty, None, true);
        let f_in = decl(&mut m, "dx.op.loadInput.f32", Some(Attr::ReadNone), f32t, vec![i32t, i32t]);
        let f_cvt = decl(&mut m, "dx.op.legacyF32ToF16", Some(Attr::ReadNone), i32t, vec![i32t, f32t]);
        let f_out_f = decl(&mut m, "dx.op.storeOutput.f32", Some(Attr::NoUnwind), void_t, vec![i32t, f32t]);
        let f_out_i = decl(&mut m, "dx.op.storeOutput.i32", Some(Attr::NoUnwind), void_t, vec![i32t, i32t]);

        let b = m.new_block();
        let (k0, k1, k2, op130) = (m.i32(0), m.i32(1), m.i32(2), m.i32(130));
        let a = m.call(b, f_in, vec![k0, k0]);
        let bb = m.call(b, f_in, vec![k0, k1]);
        let cc = m.call(b, f_in, vec![k0, k2]);

        // Original instructions (will be dropped by drop_dead because unread).
        let mul_orig = m.bin(b, Bin::Mul, a, bb);
        let sum_orig = m.bin(b, Bin::Add, mul_orig, cc);
        m.tag(sum_orig, Tag::PreciseFmadSplit);
        let h_orig = m.call(b, f_cvt, vec![op130, sum_orig]);
        m.note_f16_emulated(&[h_orig]);

        // Cloned instructions in the surviving path (distinct operands so CSE does not merge).
        let mul_clone = m.bin(b, Bin::Mul, bb, cc);
        let sum_clone = m.bin(b, Bin::Add, mul_clone, a);
        let h_clone = m.call(b, f_cvt, vec![op130, sum_clone]);
        if let (V::Inst(so), V::Inst(sc), V::Inst(ho), V::Inst(hc)) = (sum_orig, sum_clone, h_orig, h_clone) {
            m.clone_census_provenance(so, sc);
            m.clone_census_provenance(ho, hc);
        }
        m.call(b, f_out_f, vec![k0, sum_clone]);
        m.call(b, f_out_i, vec![k1, h_clone]);
        m.terminate(b, Term::Ret);

        m.optimise(opt::ALL);
        let c = m.census();
        assert_eq!(c.get("precise_fmad_split"), Some(1));
        assert_eq!(c.get("f16_emulated"), Some(1));
    });
}

#[test]
fn packed_f16_dual_half_clone_counts_as_one_when_only_clones_survive() {
    counting(|| {
        let mut m = Module::default();
        let i32t = m.int(32);
        let f32t = m.float();
        let void_t = m.void();
        let main_ty = m.func_ty(void_t, vec![]);
        m.ptr(main_ty);
        m.function("main", main_ty, None, true);
        let f_in = decl(&mut m, "dx.op.loadInput.f32", Some(Attr::ReadNone), f32t, vec![i32t, i32t]);
        let f_cvt = decl(&mut m, "dx.op.legacyF32ToF16", Some(Attr::ReadNone), i32t, vec![i32t, f32t]);
        let f_out_i = decl(&mut m, "dx.op.storeOutput.i32", Some(Attr::NoUnwind), void_t, vec![i32t, i32t]);

        let b = m.new_block();
        let (k0, k1, k2, k3, op130) = (m.i32(0), m.i32(1), m.i32(2), m.i32(3), m.i32(130));
        let a = m.call(b, f_in, vec![k0, k0]);
        let bb = m.call(b, f_in, vec![k0, k1]);
        let cc = m.call(b, f_in, vec![k0, k2]);
        let dd = m.call(b, f_in, vec![k0, k3]);

        // Original packed f16 op: both halves bound to the same op_id (both dropped as dead).
        let lo_orig = m.call(b, f_cvt, vec![op130, a]);
        let hi_orig = m.call(b, f_cvt, vec![op130, bb]);
        m.note_f16_emulated(&[lo_orig, hi_orig]);

        // Both halves cloned to surviving distinct instructions (Cartesian pair cloning would miscount as 3).
        let lo_clone = m.call(b, f_cvt, vec![op130, cc]);
        let hi_clone = m.call(b, f_cvt, vec![op130, dd]);
        if let (V::Inst(lo0), V::Inst(hi0), V::Inst(lo1), V::Inst(hi1)) =
            (lo_orig, hi_orig, lo_clone, hi_clone)
        {
            m.clone_census_provenance(lo0, lo1);
            m.clone_census_provenance(hi0, hi1);
        }
        m.call(b, f_out_i, vec![k0, lo_clone]);
        m.call(b, f_out_i, vec![k1, hi_clone]);
        m.terminate(b, Term::Ret);

        m.optimise(opt::ALL);
        let c = m.census();
        assert_eq!(
            c.get("f16_emulated"),
            Some(1),
            "cloning both halves of one packed f16 op when only clones survive must count strictly 1"
        );
    });
}

#[test]
fn many_to_one_cse_preserves_all_f16_source_op_ids_deterministically() {
    counting(|| {
        let mut m = Module::default();
        let i32t = m.int(32);
        let f32t = m.float();
        let void_t = m.void();
        let main_ty = m.func_ty(void_t, vec![]);
        m.ptr(main_ty);
        m.function("main", main_ty, None, true);
        let f_in = decl(&mut m, "dx.op.loadInput.f32", Some(Attr::ReadNone), f32t, vec![i32t, i32t]);
        let f_cvt = decl(&mut m, "dx.op.legacyF32ToF16", Some(Attr::ReadNone), i32t, vec![i32t, f32t]);
        let f_out_i = decl(&mut m, "dx.op.storeOutput.i32", Some(Attr::NoUnwind), void_t, vec![i32t, i32t]);

        let b = m.new_block();
        let (k0, k1, k2, op130) = (m.i32(0), m.i32(1), m.i32(2), m.i32(130));
        let a = m.call(b, f_in, vec![k0, k0]);

        // Untracked representative plus two distinct emulated f16 source ops with identical expression.
        let h_rep = m.call(b, f_cvt, vec![op130, a]);
        let h_op1 = m.call(b, f_cvt, vec![op130, a]);
        let h_op2 = m.call(b, f_cvt, vec![op130, a]);
        m.note_f16_emulated(&[h_op1]);
        m.note_f16_emulated(&[h_op2]);

        m.call(b, f_out_i, vec![k0, h_rep]);
        m.call(b, f_out_i, vec![k1, h_op1]);
        m.call(b, f_out_i, vec![k2, h_op2]);
        m.terminate(b, Term::Ret);

        m.optimise(opt::ALL);
        let c = m.census();
        assert_eq!(
            c.get("f16_emulated"),
            Some(2),
            "many-to-one CSE onto an untagged representative must retain all distinct source op_ids"
        );
    });
}

#[test]
fn propagate_census_repl_resolves_over_64_hop_chain_for_f16_and_fmad_tags() {
    counting(|| {
        let mut m = Module::default();
        let i32t = m.int(32);
        let f32t = m.float();
        let i1t = m.int(1);
        let void_t = m.void();
        let main_ty = m.func_ty(void_t, vec![]);
        m.ptr(main_ty);
        m.function("main", main_ty, None, true);

        let f_in_f = decl(&mut m, "dx.op.loadInput.f32", Some(Attr::ReadNone), f32t, vec![i32t, i32t]);
        let f_rdb = decl(&mut m, "rdb", None, i1t, vec![]);
        let f_out_f = decl(&mut m, "dx.op.storeOutput.f32", Some(Attr::NoUnwind), void_t, vec![i32t, f32t]);

        let b0 = m.new_block();
        let mut chain = Vec::with_capacity(80);
        for _ in 0..80 {
            chain.push(m.new_block());
        }
        let alt = m.new_block();
        let join = m.new_block();

        let (k0, k1, k2) = (m.i32(0), m.i32(1), m.i32(2));
        let a = m.call(b0, f_in_f, vec![k0, k0]);
        let b = m.call(b0, f_in_f, vec![k1, k0]);
        let c = m.call(b0, f_in_f, vec![k2, k0]);
        let prod = m.bin(b0, Bin::Mul, a, b);
        let sum = m.bin(b0, Bin::Add, prod, c);
        let cond = m.call(b0, f_rdb, vec![]);

        let top = chain[79];
        m.terminate(b0, Term::CondBr(cond, top, alt));
        m.terminate(alt, Term::Br(join));

        // Build an 80-block reverse-numbered single-pred PHI chain (`top=80 -> 79 -> ... -> 1`),
        // placing BOTH `Tag::PreciseFmadSplit` and `note_f16_emulated` on the tail PHI (`p_1`),
        // which merges across 79 hops onto `p_top` and then onto `sum` (`Bin::Add(Mul(a,b), c)`).
        let p_top = m.phi(top, f32t);
        m.set_phi(p_top, vec![(sum, b0)]);
        let mut prev_blk = top;
        let mut prev_val = p_top;
        for idx in (0..79).rev() {
            let cur_blk = chain[idx];
            m.terminate(prev_blk, Term::Br(cur_blk));
            let p = m.phi(cur_blk, f32t);
            m.set_phi(p, vec![(prev_val, prev_blk)]);
            prev_blk = cur_blk;
            prev_val = p;
        }
        m.tag(prev_val, Tag::PreciseFmadSplit);
        m.note_f16_emulated(&[prev_val]);
        m.terminate(prev_blk, Term::Br(join));

        let jp = m.phi(join, f32t);
        m.set_phi(jp, vec![(prev_val, prev_blk), (sum, alt)]);
        m.call(join, f_out_f, vec![k0, jp]);
        m.terminate(join, Term::Ret);

        m.optimise(opt::ALL);
        let census = m.census();
        assert_eq!(
            census.get("f16_emulated"),
            Some(1),
            ">64-hop census provenance must propagate f16_emulated through 79-hop PHI chain"
        );
        assert_eq!(
            census.get("precise_fmad_split"),
            Some(1),
            ">64-hop census provenance must propagate precise_fmad_split onto surviving fmul+fadd"
        );
    });
}
