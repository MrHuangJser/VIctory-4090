use super::*;
use crate::emit::bitcode::{Cast, pred};

#[test]
fn wave_fast_skip_emits_wave_any_true_and_preserves_mixed_lane_select() {
    let mut s = crate::emit::shader::Shader::new(false);
    let b = s.entry;
    let ptr_c = s.m.global("gc", s.t.i32, 3);
    let ptr_x = s.m.global("gx", s.t.f32, 3);
    let ptr_o0 = s.m.global("go0", s.t.f32, 3);
    let ptr_o1 = s.m.global("go1", s.t.f32, 3);
    let lane = s.op(b, "waveGetLaneIndex", Attr::ReadNone, s.t.i32, 111, &[]);
    let c_val = s.m.load(b, ptr_c);
    let x = s.m.load(b, ptr_x);
    let sum_lane = s.m.bin(b, Bin::Add, c_val, lane);
    let zero_i = s.m.i32(0);
    let cond = s.m.cmp(b, pred::NE, sum_lane, zero_i);
    // Build an expensive private cone (18 pure ALU + FMad ops) feeding two selects.
    let one = s.m.f32(1.0f32.to_bits());
    let mut acc = x;
    for _ in 0..16 {
        acc = s.op(b, "tertiary.f32", Attr::ReadNone, s.t.f32, 46, &[acc, x, one]);
    }
    let r0 = s.op(b, "unary.f32", Attr::ReadNone, s.t.f32, 24, &[acc]);
    let r1 = s.m.bin(b, Bin::Mul, acc, one);
    let zero_f = s.m.f32(0.0f32.to_bits());
    let sel0 = s.m.select(b, cond, r0, zero_f);
    let sel1 = s.m.select(b, cond, r1, zero_f);
    s.m.store(b, ptr_o0, sel0);
    s.m.store(b, ptr_o1, sel1);
    s.m.terminate(b, Term::Ret);

    let before_blocks = s.m.blocks.len();
    s.m.guard_material_work_with(false, true, true);
    assert_eq!(s.m.blocks.len(), before_blocks + 2, "expected arm + join blocks");
    let any_calls: usize = s.m.blocks[b]
        .body
        .iter()
        .filter(|&&id| s.m.value_call_args(V::Inst(id), "dx.op.waveAnyTrue").is_some())
        .count();
    assert_eq!(any_calls, 1, "per-lane gate must emit dx.op.waveAnyTrue");
    let arm = before_blocks;
    let arm_selects = s.m.blocks[arm]
        .body
        .iter()
        .filter(|&&id| matches!(s.m.insts[id as usize].op, Op::Select(c, _, _) if c == cond))
        .count();
    assert_eq!(arm_selects, 2, "arm must preserve per-lane selects for mixed waves");
    let join = before_blocks + 1;
    assert_eq!(s.m.blocks[join].phis.len(), 2);
}

#[test]
fn inverted_polarity_wave_fast_skip_emits_xor_and_wave_any_true() {
    let mut s = crate::emit::shader::Shader::new(false);
    let b = s.entry;
    let ptr_x = s.m.global("ix", s.t.f32, 3);
    let ptr_o = s.m.global("io", s.t.f32, 3);
    let lane = s.op(b, "waveGetLaneIndex", Attr::ReadNone, s.t.i32, 111, &[]);
    let zero_i = s.m.i32(0);
    let cond = s.m.cmp(b, pred::EQ, lane, zero_i);
    let x = s.m.load(b, ptr_x);
    let one = s.m.f32(1.0f32.to_bits());
    let mut acc = x;
    for _ in 0..18 {
        acc = s.op(b, "tertiary.f32", Attr::ReadNone, s.t.f32, 46, &[acc, x, one]);
    }
    let zero_f = s.m.f32(0.0f32.to_bits());
    // Heavy cone is on the FALSE arm (`take_true == false`).
    let sel = s.m.select(b, cond, zero_f, acc);
    s.m.store(b, ptr_o, sel);
    s.m.terminate(b, Term::Ret);

    let before = s.m.blocks.len();
    s.m.guard_material_work_with(false, true, true);
    assert_eq!(s.m.blocks.len(), before + 2);
    let has_not = s.m.blocks[b]
        .body
        .iter()
        .any(|&id| matches!(s.m.insts[id as usize].op, Op::Bin(Bin::Xor, c, _) if c == cond));
    assert!(has_not, "false-arm wave skip must negate cond before waveAnyTrue");
}

#[test]
fn loop_lighting_gate_retargets_self_loop_phis_cleanly() {
    let mut s = crate::emit::shader::Shader::new(false);
    let entry = s.entry;
    let loop_b = s.m.new_block();
    let exit_b = s.m.new_block();
    let ptr_x = s.m.global("lx", s.t.f32, 3);
    let ptr_o = s.m.global("lo", s.t.f32, 3);
    let x = s.m.load(entry, ptr_x);
    let zero_i = s.m.i32(0);
    let one_i = s.m.i32(1);
    let four_i = s.m.i32(4);
    s.m.terminate(entry, Term::Br(loop_b));

    let iv_id = s.m.insts.len() as u32;
    s.m.insts.push(Inst {
        ty: s.t.i32,
        op: Op::Phi(vec![(zero_i, entry)]),
        flags: 0,
    });
    s.m.blocks[loop_b].phis.push(iv_id);
    let iv = V::Inst(iv_id);
    let lane = s.op(loop_b, "waveGetLaneIndex", Attr::ReadNone, s.t.i32, 111, &[]);
    let cond = s.m.cmp(loop_b, pred::NE, lane, iv);
    let one_f = s.m.f32(1.0f32.to_bits());
    let mut acc = x;
    for _ in 0..18 {
        acc = s.op(loop_b, "tertiary.f32", Attr::ReadNone, s.t.f32, 46, &[acc, x, one_f]);
    }
    let zero_f = s.m.f32(0.0f32.to_bits());
    let sel = s.m.select(loop_b, cond, acc, zero_f);
    s.m.store(loop_b, ptr_o, sel);
    let next_iv = s.m.bin(loop_b, Bin::Add, iv, one_i);
    let keep = s.m.cmp(loop_b, pred::IULT, next_iv, four_i);
    if let Op::Phi(ref mut inc) = s.m.insts[iv_id as usize].op {
        inc.push((next_iv, loop_b));
    }
    s.m.terminate(loop_b, Term::CondBr(keep, loop_b, exit_b));
    s.m.terminate(exit_b, Term::Ret);

    let before = s.m.blocks.len();
    s.m.guard_material_work_with(false, true, true);
    assert_eq!(s.m.blocks.len(), before + 2, "loop block must split when allow_loops=true");
    let join = before + 1;
    let Op::Phi(ref inc) = s.m.insts[iv_id as usize].op else { unreachable!() };
    assert!(inc.contains(&(zero_i, entry)));
    assert!(inc.contains(&(next_iv, join)));
    assert!(!inc.iter().any(|&(_, p)| p == loop_b));
}

#[test]
fn side_effect_fence_blocks_moving_across_store() {
    let mut s = crate::emit::shader::Shader::new(false);
    let b = s.entry;
    let ptr_x = s.m.global("fx", s.t.f32, 3);
    let ptr_side = s.m.global("fside", s.t.f32, 3);
    let ptr_o = s.m.global("fo", s.t.f32, 3);
    let lane = s.op(b, "waveGetLaneIndex", Attr::ReadNone, s.t.i32, 111, &[]);
    let zero_i = s.m.i32(0);
    let cond = s.m.cmp(b, pred::NE, lane, zero_i);
    let x = s.m.load(b, ptr_x);
    let one = s.m.f32(1.0f32.to_bits());
    let mut acc = x;
    for _ in 0..18 {
        acc = s.op(b, "tertiary.f32", Attr::ReadNone, s.t.f32, 46, &[acc, x, one]);
    }
    s.m.store(b, ptr_side, one);
    let zero_f = s.m.f32(0.0f32.to_bits());
    let sel = s.m.select(b, cond, acc, zero_f);
    s.m.store(b, ptr_o, sel);
    s.m.terminate(b, Term::Ret);

    let before = s.m.blocks.len();
    s.m.guard_material_work_with(false, true, true);
    assert_eq!(s.m.blocks.len(), before, "store fence must block speculative motion");
}

#[test]
fn pixel_stage_disallows_dynamic_wave_any_true_skip() {
    let mut s = crate::emit::shader::Shader::new(false);
    s.m.set_pixel_stage();
    let b = s.entry;
    let ptr_x = s.m.global("px", s.t.f32, 3);
    let ptr_o = s.m.global("po", s.t.f32, 3);
    let lane = s.op(b, "waveGetLaneIndex", Attr::ReadNone, s.t.i32, 111, &[]);
    let zero_i = s.m.i32(0);
    let cond = s.m.cmp(b, pred::NE, lane, zero_i);
    let x = s.m.load(b, ptr_x);
    let one = s.m.f32(1.0f32.to_bits());
    let mut acc = x;
    for _ in 0..18 {
        acc = s.op(b, "tertiary.f32", Attr::ReadNone, s.t.f32, 46, &[acc, x, one]);
    }
    let zero_f = s.m.f32(0.0f32.to_bits());
    let sel = s.m.select(b, cond, acc, zero_f);
    s.m.store(b, ptr_o, sel);
    s.m.terminate(b, Term::Ret);

    let before = s.m.blocks.len();
    s.m.guard_material_work_with(false, true, true);
    assert_eq!(
        s.m.blocks.len(),
        before,
        "pixel stage must never emit dynamic waveAnyTrue skip"
    );
}

#[test]
fn derivative_opcode_blocks_hoisting_into_gate() {
    let mut s = crate::emit::shader::Shader::new(false);
    let b = s.entry;
    let ptr_x = s.m.global("dx", s.t.f32, 3);
    let ptr_o = s.m.global("do", s.t.f32, 3);
    let lane = s.op(b, "waveGetLaneIndex", Attr::ReadNone, s.t.i32, 111, &[]);
    let zero_i = s.m.i32(0);
    let cond = s.m.cmp(b, pred::NE, lane, zero_i);
    let x = s.m.load(b, ptr_x);
    let one = s.m.f32(1.0f32.to_bits());
    let mut acc = x;
    for _ in 0..18 {
        acc = s.op(b, "tertiary.f32", Attr::ReadNone, s.t.f32, 46, &[acc, x, one]);
    }
    // DXIL opcode 83 = DerivCoarseX; must act as a hard non-movable op.
    let ddx = s.op(b, "unary.f32", Attr::ReadNone, s.t.f32, 83, &[acc]);
    let zero_f = s.m.f32(0.0f32.to_bits());
    let sel = s.m.select(b, cond, ddx, zero_f);
    s.m.store(b, ptr_o, sel);
    s.m.terminate(b, Term::Ret);

    let before = s.m.blocks.len();
    s.m.guard_material_work_with(false, true, true);
    assert_eq!(
        s.m.blocks.len(),
        before,
        "derivative opcodes 83..=86 must never move into a gate"
    );
}

#[test]
fn wave_fast_skip_compute_shader_passes_dxil_validation() {
    let mut s = crate::emit::shader::Shader::new(false);
    s.threads = Some([64, 1, 1]);
    s.lds_dwords = 4;
    let b = s.entry;
    let lds = s.lds();
    let tid = s.op(b, "flattenedThreadIdInGroup.i32", Attr::ReadNone, s.t.i32, 96, &[]);
    let zero_i = s.m.i32(0);
    let one_i = s.m.i32(1);
    let p0 = s.m.element(b, lds, zero_i);
    let p1 = s.m.element(b, lds, one_i);
    let raw_x = s.m.load(b, p0);
    let x = s.m.cast(b, Cast::Bitcast, raw_x, s.t.f32);
    let cond = s.m.cmp(b, pred::NE, tid, zero_i);
    let one_f = s.m.f32(1.0f32.to_bits());
    let mut acc = x;
    for _ in 0..18 {
        acc = s.op(b, "tertiary.f32", Attr::ReadNone, s.t.f32, 46, &[acc, x, one_f]);
    }
    let zero_f = s.m.f32(0.0f32.to_bits());
    let sel = s.m.select(b, cond, acc, zero_f);
    let out_bits = s.m.cast(b, Cast::Bitcast, sel, s.t.i32);
    s.m.store(b, p1, out_bits);
    s.m.terminate(b, Term::Ret);

    s.m.guard_material_work_with(false, true, true);
    if s.m.usage().wave_ops {
        s.flags |= crate::emit::shader::flags::WAVE_OPS;
    }
    let mut blob = s.finish();
    if let Some(path) = crate::emit::validator::Validator::default_path() {
        let mut v = crate::emit::validator::Validator::load(Some(&path)).expect("load dxil.dll");
        v.validate(&mut blob)
            .expect("DXIL validation of wave-fast-skip guarded compute shader");
    }
}
