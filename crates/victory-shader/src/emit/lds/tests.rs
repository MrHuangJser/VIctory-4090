use std::collections::HashSet;

use super::super::lower;
use crate::native::{
    ComputeIo, HwStage, NativeProgram, ResourceType, RootParam, RootType, StageIo, UsedResource,
};
use crate::{io, ir, resource, structure};

const S_ENDPGM: u32 = 0xBF81_0000;

fn make_cs(body: &[u32], threads: [u32; 3], lds_blocks: u32, extra_vgprs: u16) -> NativeProgram {
    let mut words = vec![
        0xBE85_0380,                         // s_mov_b32 s5, 0
        0x3D << 26 | 0x02 << 18 | 8 << 6 | 2, // s_load_dwordx4 s[8:11], s[4:5], 0
        125 << 25,
    ];
    words.extend_from_slice(body);
    words.push(S_ENDPGM);
    let thread_id_bits = if threads[2] > 1 {
        2
    } else if threads[1] > 1 {
        1
    } else {
        0
    };
    NativeProgram {
        stage: HwStage::Cs,
        wave64: true,
        vgprs: 16.max(extra_vgprs),
        layout: vec![
            RootParam {
                root: RootType::Constants,
                table_offset_dwords: 0,
                sgprs: 4,
                base_register: 0,
                user_data: 0,
                slot: 0,
            },
            RootParam {
                root: RootType::Table,
                table_offset_dwords: 0,
                sgprs: 1,
                base_register: 0,
                user_data: 4,
                slot: 1,
            },
        ],
        used: vec![UsedResource {
            kind: ResourceType::Uav,
            root: RootType::Table,
            table_offset_dwords: 0,
            lower_bound: 0,
            stride: 0,
            dwords: 4,
            user_data: 4,
            slot: 1,
        }],
        io: StageIo::Cs(ComputeIo {
            rsrc2: (5 << 1) | (thread_id_bits << 11) | (lds_blocks << 15),
            threads,
        }),
        code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
    }
}

fn lowered_wave(body: &[u32], threads: [u32; 3], lds_blocks: u32) -> u32 {
    let native = make_cs(body, threads, lds_blocks, 16);
    let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
    let st = structure::structure(&p).expect("structure");
    let res = resource::track(&p, &native.layout, native.stage, Some(&st)).expect("track");
    let io = io::raise(&p, &native).expect("io::raise");
    let was = lower::TEST_HOST_WAVE.replace(Some(32));
    let lowered = lower::lower(&lower::Parts {
        native: &native,
        p: &p,
        st: &st,
        io: &io,
        res: &res,
        inputs: Vec::new(),
        outputs: Vec::new(),
        prims: Vec::new(),
        mesh_stride: 0,
    });
    lower::TEST_HOST_WAVE.set(was);
    lowered.expect("lower").wave_size.unwrap_or(64)
}

fn run_meetings(body: &[u32], threads: [u32; 3], lds_blocks: u32) -> Option<Vec<(bool, bool)>> {
    run_analyze(body, threads, lds_blocks).ok()
}

fn run_analyze(
    body: &[u32],
    threads: [u32; 3],
    lds_blocks: u32,
) -> Result<Vec<(bool, bool)>, super::Refusal> {
    let native = make_cs(body, threads, lds_blocks, 16);
    let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
    let st = structure::structure(&p).expect("structure");
    let res = resource::track(&p, &native.layout, native.stage, Some(&st)).expect("track");
    let io = io::raise(&p, &native).expect("io::raise");
    let all = lower::all_lane_blocks(&st).expect("all_lane_blocks");
    let StageIo::Cs(cs) = native.io else {
        unreachable!();
    };
    super::analyze(&p, &st, &io, &res, cs, &all, &HashSet::new())
}

fn with_write_only_ok<T>(host_wave: u32, enabled: bool, f: impl FnOnce() -> T) -> T {
    let prev_wave = lower::TEST_HOST_WAVE.replace(Some(host_wave));
    let prev_flag = super::TEST_LDS_WRITE_ONLY_OK.replace(Some(enabled));
    let out = f();
    super::TEST_LDS_WRITE_ONLY_OK.set(prev_flag);
    lower::TEST_HOST_WAVE.set(prev_wave);
    out
}

fn wave_why_reasons(body: &[u32], threads: [u32; 3], lds_blocks: u32) -> Vec<&'static str> {
    let native = make_cs(body, threads, lds_blocks, 16);
    let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
    let st = structure::structure(&p).expect("structure");
    let res = resource::track(&p, &native.layout, native.stage, Some(&st)).expect("track");
    let io = io::raise(&p, &native).expect("io::raise");
    let all = lower::all_lane_blocks(&st);
    let StageIo::Cs(cs) = native.io else {
        unreachable!();
    };
    let group = cs.threads.iter().product::<u32>();
    let refusal = all
        .as_ref()
        .and_then(|a| super::analyze(&p, &st, &io, &res, cs, a, &HashSet::new()).err());
    lower::wave64_why_reasons(&p, &st, group, cs.lds_bytes() > 0, all.is_none(), refusal)
}

// Wrap a divergent branch around `inner_words` (`if (v0 < s0) { ... }`).
fn if_v0_lt_s0(inner: &[u32]) -> Vec<u32> {
    let skip = inner.len() as u32; // jump past inner directly to restore EXEC
    let mut out = vec![
        0x7D88_0000, // v_cmp_gt_u32 vcc, s0, v0
        0xBE8C_246A, // s_and_saveexec_b64 s[12:13], vcc
        0xBF88_0000 | skip,
    ];
    out.extend_from_slice(inner);
    out.push(0xBEFE_040C); // s_mov_b64 exec, s[12:13]
    out
}

// DS instruction encoders (GFX10 64-bit VDS encoding: top 6 bits = 0x36).
fn ds_enc(op: u8, off0: u8, off1: u8, addr: u8, data0: u8, data1: u8, vdst: u8) -> [u32; 2] {
    let w0 = (0x36u32 << 26)
        | (u32::from(op) << 18)
        | (u32::from(off1) << 8)
        | u32::from(off0);
    let w1 = (u32::from(vdst) << 24)
        | (u32::from(data1) << 16)
        | (u32::from(data0) << 8)
        | u32::from(addr);
    [w0, w1]
}

fn ds_write_b32(addr: u8, data: u8, off: u16) -> [u32; 2] {
    ds_enc(0x0d, off as u8, (off >> 8) as u8, addr, data, 0, 0)
}
fn ds_read_b32(vdst: u8, addr: u8, off: u16) -> [u32; 2] {
    ds_enc(0x36, off as u8, (off >> 8) as u8, addr, 0, 0, vdst)
}
fn ds_write_b64(addr: u8, data: u8, off: u16) -> [u32; 2] {
    ds_enc(0x4d, off as u8, (off >> 8) as u8, addr, data, 0, 0)
}
fn ds_read_b64(vdst: u8, addr: u8, off: u16) -> [u32; 2] {
    ds_enc(0x76, off as u8, (off >> 8) as u8, addr, 0, 0, vdst)
}
fn ds_write_b128(addr: u8, data: u8, off: u16) -> [u32; 2] {
    ds_enc(0xdf, off as u8, (off >> 8) as u8, addr, data, 0, 0)
}
fn ds_read_b128(vdst: u8, addr: u8, off: u16) -> [u32; 2] {
    ds_enc(0xff, off as u8, (off >> 8) as u8, addr, 0, 0, vdst)
}
fn ds_write_b8(addr: u8, data: u8, off: u16) -> [u32; 2] {
    ds_enc(0x1e, off as u8, (off >> 8) as u8, addr, data, 0, 0)
}
fn ds_read_u8(vdst: u8, addr: u8, off: u16) -> [u32; 2] {
    ds_enc(0x3a, off as u8, (off >> 8) as u8, addr, 0, 0, vdst)
}
fn ds_read2_b32(vdst: u8, addr: u8, off0: u8, off1: u8) -> [u32; 2] {
    ds_enc(0x37, off0, off1, addr, 0, 0, vdst)
}
fn ds_write2_b32(addr: u8, data0: u8, data1: u8, off0: u8, off1: u8) -> [u32; 2] {
    ds_enc(0x0e, off0, off1, addr, data0, data1, 0)
}
fn ds_read2st64_b32(vdst: u8, addr: u8, off0: u8, off1: u8) -> [u32; 2] {
    ds_enc(0x38, off0, off1, addr, 0, 0, vdst)
}
fn ds_add_rtn_u32(vdst: u8, addr: u8, data: u8, off: u16) -> [u32; 2] {
    ds_enc(0x20, off as u8, (off >> 8) as u8, addr, data, 0, vdst)
}
fn ds_cmpst_rtn_b32(vdst: u8, addr: u8, cmp: u8, data: u8, off: u16) -> [u32; 2] {
    ds_enc(0x30, off as u8, (off >> 8) as u8, addr, cmp, data, vdst)
}
fn ds_add_u32(addr: u8, data: u8, off: u16) -> [u32; 2] {
    ds_enc(0x00, off as u8, (off >> 8) as u8, addr, data, 0, 0)
}

// VOP1 v_mov_b32 (op 1 -> bit 9 = 0x0200):
fn v_mov_k(vdst: u8, k: u8) -> u32 {
    0x7E00_0200 | (u32::from(vdst) << 17) | u32::from(128 + k)
}
fn v_mov_lit(vdst: u8, lit: u32) -> [u32; 2] {
    [0x7E00_02FF | (u32::from(vdst) << 17), lit]
}
fn v_mov_s(vdst: u8, sgpr: u8) -> u32 {
    0x7E00_0200 | (u32::from(vdst) << 17) | u32::from(sgpr)
}
// v_lshlrev_b32 vdst, shift(const), vsrc -> 0x3400_0000 | (vdst << 17) | (vsrc << 9) | (128 + shift)
fn v_lshlrev_k(vdst: u8, shift: u8, vsrc: u8) -> u32 {
    0x3400_0000 | (u32::from(vdst) << 17) | (u32::from(vsrc) << 9) | u32::from(128 + shift)
}
// v_add_nc_u32 vdst, src0_s_or_const, vsrc1 -> 0x4A00_0000 | (vdst << 17) | (vsrc1 << 9) | src0
fn v_add_nc_sv(vdst: u8, src0: u8, vsrc1: u8) -> u32 {
    0x4A00_0000 | (u32::from(vdst) << 17) | (u32::from(vsrc1) << 9) | u32::from(src0)
}
fn v_add_nc_vv(vdst: u8, vsrc0: u8, vsrc1: u8) -> u32 {
    0x4A00_0000 | (u32::from(vdst) << 17) | (u32::from(vsrc1) << 9) | (256 + u32::from(vsrc0))
}
fn v_add_nc_lit(vdst: u8, lit: u32, vsrc1: u8) -> [u32; 2] {
    [
        0x4A00_00FF | (u32::from(vdst) << 17) | (u32::from(vsrc1) << 9),
        lit,
    ]
}
// v_xor_b32 vdst, src0_const, vsrc1 -> 0x3A00_0000
fn v_xor_kv(vdst: u8, k: u8, vsrc1: u8) -> u32 {
    0x3A00_0000 | (u32::from(vdst) << 17) | (u32::from(vsrc1) << 9) | u32::from(128 + k)
}
// v_and_b32 vdst, src0_const, vsrc1 -> 0x3600_0000
fn v_and_kv(vdst: u8, k: u8, vsrc1: u8) -> u32 {
    0x3600_0000 | (u32::from(vdst) << 17) | (u32::from(vsrc1) << 9) | u32::from(128 + k)
}
// v_or_b32 vdst, src0_const, vsrc1 -> 0x3800_0000
fn v_or_kv(vdst: u8, k: u8, vsrc1: u8) -> u32 {
    0x3800_0000 | (u32::from(vdst) << 17) | (u32::from(vsrc1) << 9) | u32::from(128 + k)
}
// v_mul_u32_u24 vdst, src0_const, vsrc1 -> 0x1600_0000
fn v_mul24_kv(vdst: u8, k: u8, vsrc1: u8) -> u32 {
    0x1600_0000 | (u32::from(vdst) << 17) | (u32::from(vsrc1) << 9) | u32::from(128 + k)
}
// v_mul_lo_u32 vdst, src0_lit, vsrc1 -> VOP3 op 0x169
fn v_mul_lo_lit(vdst: u8, lit: u32, vsrc1: u8) -> [u32; 3] {
    [
        (0xD5u32 << 24) | (0x169u32 << 16) | u32::from(vdst),
        ((256 + u32::from(vsrc1)) << 9) | 0xFF,
        lit,
    ]
}
// v_mbcnt_lo_u32_b32 vdst, -1(193), 0(128) -> VOP3 op 0x365
fn v_mbcnt_lo_init(vdst: u8) -> [u32; 2] {
    [
        (0xD4u32 << 24) | (0x365u32 << 16) | u32::from(vdst),
        (128 << 9) | 193,
    ]
}
// v_mbcnt_hi_u32_b32 vdst, -1(193), vsrc -> VOP3 op 0x366
fn v_mbcnt_hi(vdst: u8, vsrc: u8) -> [u32; 2] {
    [
        (0xD4u32 << 24) | (0x366u32 << 16) | u32::from(vdst),
        ((256 + u32::from(vsrc)) << 9) | 193,
    ]
}
fn store_uav(vdata: u8) -> [u32; 2] {
    [0x38u32 << 26 | 0x1Cu32 << 18, 0x80u32 << 24 | 2u32 << 16 | (u32::from(vdata) << 8)]
}

#[test]
fn disjoint_constant_offsets_recover_wave32() {
    let mut inner = vec![v_mov_k(2, 0), v_mov_k(3, 7)];
    inner.extend(ds_write_b32(2, 3, 0));
    inner.extend(ds_read_b32(4, 2, 4));
    inner.extend(store_uav(4));
    let body = if_v0_lt_s0(&inner);
    assert!(run_meetings(&body, [64, 1, 1], 1).is_some());
    assert_eq!(lowered_wave(&body, [64, 1, 1], 1), 32);
}

#[test]
fn overlapping_constant_offsets_refuse_wave32() {
    let mut inner = vec![v_mov_k(2, 0), v_mov_k(3, 7)];
    inner.extend(ds_write_b64(2, 2, 0)); // [0, 8)
    inner.extend(ds_read_b32(4, 2, 4)); // [4, 8) overlaps write!
    inner.extend(store_uav(4));
    let body = if_v0_lt_s0(&inner);
    assert!(run_meetings(&body, [64, 1, 1], 1).is_none());
    assert_eq!(lowered_wave(&body, [64, 1, 1], 1), 64);
}

#[test]
fn wide_b128_disjoint_and_overlap_checks() {
    let mut disjoint = vec![
        v_mov_k(2, 0),
        v_mov_k(4, 1),
        v_mov_k(5, 2),
        v_mov_k(6, 3),
        v_mov_k(7, 4),
    ];
    disjoint.extend(ds_write_b128(2, 4, 0)); // [0, 16)
    disjoint.extend(ds_read_b128(8, 2, 16)); // [16, 32)
    disjoint.extend(store_uav(8));
    assert_eq!(lowered_wave(&if_v0_lt_s0(&disjoint), [64, 1, 1], 1), 32);

    let mut overlap = vec![
        v_mov_k(2, 0),
        v_mov_k(4, 1),
        v_mov_k(5, 2),
        v_mov_k(6, 3),
        v_mov_k(7, 4),
    ];
    overlap.extend(ds_write_b128(2, 4, 0)); // [0, 16)
    overlap.extend(ds_read_b32(8, 2, 12)); // [12, 16) overlaps [0, 16)!
    overlap.extend(store_uav(8));
    assert_eq!(lowered_wave(&if_v0_lt_s0(&overlap), [64, 1, 1], 1), 64);
}

#[test]
fn uniform_base_shared_disjoint_and_mismatch_refused() {
    // Shared root constant base s1 (4-aligned via s_and_b32 s2, s1, -4) + disjoint 0 vs 4.
    let mut body = vec![0x8702_C401]; // s_and_b32 s2, s1, -4 (SOP2 op 0x0e, inline const 196 = -4)
    let mut inner = vec![v_mov_s(2, 2), v_mov_k(3, 9)];
    inner.extend(ds_write_b32(2, 3, 0));
    inner.extend(ds_read_b32(4, 2, 4));
    inner.extend(store_uav(4));
    body.extend(if_v0_lt_s0(&inner));
    assert_eq!(lowered_wave(&body, [64, 1, 1], 1), 32);

    // Unaligned s1 with b8 at +3 and b32 at +4 CAN collide in the same dword!
    let mut mixed_inner = vec![v_mov_s(2, 1), v_mov_k(3, 9)];
    mixed_inner.extend(ds_write_b8(2, 3, 3));
    mixed_inner.extend(ds_read_b32(4, 2, 4));
    mixed_inner.extend(store_uav(4));
    assert_eq!(lowered_wave(&if_v0_lt_s0(&mixed_inner), [64, 1, 1], 1), 64);

    // Two different unknown uniform bases s1 vs s2 -> refused.
    let mut diff_inner = vec![v_mov_s(2, 1), v_mov_s(3, 2), v_mov_k(4, 5)];
    diff_inner.extend(ds_write_b32(2, 4, 0));
    diff_inner.extend(ds_read_b32(5, 3, 4));
    diff_inner.extend(store_uav(5));
    assert_eq!(lowered_wave(&if_v0_lt_s0(&diff_inner), [64, 1, 1], 1), 64);
}

#[test]
fn integer_wrap_tricks_are_refused() {
    // Constant address 0xFFFF_FFFC + offset 4 wraps u32 to 0 -> must refuse.
    let mut inner = vec![v_mov_k(2, 0), v_mov_k(3, 5)];
    inner.extend(v_mov_lit(4, 0xFFFF_FFFC));
    inner.extend(ds_write_b32(2, 3, 0));
    inner.extend(ds_read_b32(5, 4, 4));
    inner.extend(store_uav(5));
    assert_eq!(lowered_wave(&if_v0_lt_s0(&inner), [64, 1, 1], 1), 64);

    // Uniform base s1 vs s1 + 0xFFFF_FFFC (+ 4) -> must refuse.
    let mut wrap_u = vec![v_mov_s(2, 1), v_mov_k(3, 5)];
    wrap_u.extend(v_add_nc_lit(4, 0xFFFF_FFFC, 2));
    wrap_u.extend(ds_write_b32(2, 3, 0));
    wrap_u.extend(ds_read_b32(5, 4, 4));
    wrap_u.extend(store_uav(5));
    assert_eq!(lowered_wave(&if_v0_lt_s0(&wrap_u), [64, 1, 1], 1), 64);

    // Huge lane stride 0x0400_0000 * 64 wraps u32 -> must refuse.
    let mut huge_stride = Vec::new();
    huge_stride.extend(v_mul_lo_lit(2, 0x0400_0000, 0));
    huge_stride.push(v_mov_k(3, 5));
    huge_stride.extend(ds_write_b32(2, 3, 0));
    huge_stride.extend(ds_read_b32(4, 2, 0));
    huge_stride.extend(store_uav(4));
    assert_eq!(lowered_wave(&if_v0_lt_s0(&huge_stride), [64, 1, 1], 1), 64);
}

#[test]
fn dual_offset_and_st64_disjoint_vs_overlap() {
    // ds_write2_b32 off0=0 ([0,4)), off1=1 ([4,8)) and ds_read2_b32 off0=2 ([8,12)), off1=3 ([12,16))
    let mut disjoint = vec![v_mov_k(2, 0), v_mov_k(3, 1), v_mov_k(4, 2)];
    disjoint.extend(ds_write2_b32(2, 3, 4, 0, 1));
    disjoint.extend(ds_read2_b32(6, 2, 2, 3));
    disjoint.extend(store_uav(6));
    assert_eq!(lowered_wave(&if_v0_lt_s0(&disjoint), [64, 1, 1], 1), 32);

    // ds_write2_b32 [0,4) + [8,12) vs ds_read2st64_b32 [0,4) + [256,260) -> overlaps at [0,4)!
    let mut overlap_st64 = vec![v_mov_k(2, 0), v_mov_k(3, 1), v_mov_k(4, 2)];
    overlap_st64.extend(ds_write2_b32(2, 3, 4, 0, 2));
    overlap_st64.extend(ds_read2st64_b32(6, 2, 0, 1));
    overlap_st64.extend(store_uav(6));
    assert_eq!(lowered_wave(&if_v0_lt_s0(&overlap_st64), [64, 1, 1], 2), 64);
}

#[test]
fn atomics_are_rmw_and_require_lane_privacy() {
    // Returning atomic at shared address 0 -> self-RMW conflict -> MUST refuse.
    let mut shared_rtn = vec![v_mov_k(2, 0), v_mov_k(3, 1)];
    shared_rtn.extend(ds_add_rtn_u32(4, 2, 3, 0));
    shared_rtn.extend(store_uav(4));
    assert_eq!(lowered_wave(&if_v0_lt_s0(&shared_rtn), [64, 1, 1], 1), 64);

    // Non-returning atomic ds_add_u32 + ds_write_b32 at shared address -> RMW -> MUST refuse.
    let mut shared_add = vec![v_mov_k(2, 0), v_mov_k(3, 1)];
    shared_add.extend(ds_add_u32(2, 3, 0));
    shared_add.extend(store_uav(3));
    assert_eq!(lowered_wave(&if_v0_lt_s0(&shared_add), [64, 1, 1], 1), 64);

    // ds_cmpst_rtn_b32 at shared address 0 -> MUST refuse.
    let mut shared_cmp = vec![v_mov_k(2, 0), v_mov_k(3, 1), v_mov_k(4, 2)];
    shared_cmp.extend(ds_cmpst_rtn_b32(5, 2, 3, 4, 0));
    shared_cmp.extend(store_uav(5));
    assert_eq!(lowered_wave(&if_v0_lt_s0(&shared_cmp), [64, 1, 1], 1), 64);

    // ds_add_rtn_u32 inside thread's private slot (tid * 4) -> ACCEPTED!
    let mut priv_rtn = vec![v_lshlrev_k(2, 2, 0), v_mov_k(3, 1)];
    priv_rtn.extend(ds_add_rtn_u32(4, 2, 3, 0));
    priv_rtn.extend(store_uav(4));
    assert_eq!(lowered_wave(&if_v0_lt_s0(&priv_rtn), [64, 1, 1], 1), 32);
}

#[test]
fn lane_private_slots_bounds_masks_and_2d() {
    // Valid 8-byte per-thread slot: tid * 8, writes [0..4), reads [4..8) via |4 and +4.
    let mut valid_slot = vec![v_lshlrev_k(2, 3, 0), v_mov_k(3, 7)];
    valid_slot.push(v_or_kv(4, 4, 2)); // (tid << 3) | 4 == tid * 8 + 4
    valid_slot.extend(ds_write_b32(2, 3, 0));
    valid_slot.extend(ds_write_b32(4, 3, 0));
    valid_slot.extend(ds_read_b32(5, 2, 4));
    valid_slot.extend(store_uav(5));
    assert_eq!(lowered_wave(&if_v0_lt_s0(&valid_slot), [64, 1, 1], 2), 32);

    // Stride < width: tid * 4 with b64 (width 8 > stride 4) -> MUST refuse.
    let mut narrow_stride = vec![v_lshlrev_k(2, 2, 0), v_mov_k(4, 1), v_mov_k(5, 2)];
    narrow_stride.extend(ds_write_b64(2, 4, 0));
    narrow_stride.extend(ds_read_b64(6, 2, 0));
    narrow_stride.extend(store_uav(6));
    assert_eq!(lowered_wave(&if_v0_lt_s0(&narrow_stride), [64, 1, 1], 2), 64);

    // Cross-lane XOR mask (tid ^ 1) * 4 paired with tid * 4 -> MUST refuse.
    let mut xor_lane = vec![v_lshlrev_k(2, 2, 0), v_xor_kv(3, 1, 0), v_lshlrev_k(3, 2, 3), v_mov_k(4, 9)];
    xor_lane.extend(ds_write_b32(2, 4, 0));
    xor_lane.extend(ds_read_b32(5, 3, 0));
    xor_lane.extend(store_uav(5));
    assert_eq!(lowered_wave(&if_v0_lt_s0(&xor_lane), [64, 1, 1], 1), 64);

    // Cross-lane neighbor read (tid + 1) * 4 with stride 4 -> MUST refuse.
    let mut neighbor = vec![v_lshlrev_k(2, 2, 0), v_mov_k(3, 9)];
    neighbor.extend(ds_write_b32(2, 3, 0));
    neighbor.extend(ds_read_b32(4, 2, 4));
    neighbor.extend(store_uav(4));
    assert_eq!(lowered_wave(&if_v0_lt_s0(&neighbor), [64, 1, 1], 1), 64);

    // Lane alias tid & 7 when group=64 -> MUST refuse.
    let mut masked_tid = vec![v_and_kv(2, 7, 0), v_lshlrev_k(2, 2, 2), v_mov_k(3, 9)];
    masked_tid.extend(ds_write_b32(2, 3, 0));
    masked_tid.extend(ds_read_b32(4, 2, 0));
    masked_tid.extend(store_uav(4));
    assert_eq!(lowered_wave(&if_v0_lt_s0(&masked_tid), [64, 1, 1], 1), 64);

    // 2D threadgroup [8, 8, 1]: valid (tid_y * 8 + tid_x) * 4 -> ACCEPTED;
    // invalid tid_x * 4 (ignores tid_y!) -> REFUSED.
    let mut two_d_ok = vec![
        v_lshlrev_k(2, 3, 1), // v2 = tid_y * 8
        v_add_nc_vv(2, 0, 2), // v2 = tid_x + tid_y * 8
        v_lshlrev_k(2, 2, 2), // v2 *= 4
        v_mov_k(3, 5),
    ];
    two_d_ok.extend(ds_write_b32(2, 3, 0));
    two_d_ok.extend(ds_read_b32(4, 2, 0));
    two_d_ok.extend(store_uav(4));
    assert_eq!(lowered_wave(&if_v0_lt_s0(&two_d_ok), [8, 8, 1], 1), 32);

    let mut two_d_bad = vec![v_lshlrev_k(2, 2, 0), v_mov_k(3, 5)];
    two_d_bad.extend(ds_write_b32(2, 3, 0));
    two_d_bad.extend(ds_read_b32(4, 2, 0));
    two_d_bad.extend(store_uav(4));
    assert_eq!(lowered_wave(&if_v0_lt_s0(&two_d_bad), [8, 8, 1], 1), 64);
}

#[test]
fn mbcnt_half_only_is_refused_full_pair_is_lane_private() {
    // Half mbcnt only (`v_mbcnt_lo(-1, 0)`): lanes 32..63 all read 32 -> MUST refuse!
    let mut half = Vec::new();
    half.extend(v_mbcnt_lo_init(2));
    half.push(v_lshlrev_k(2, 2, 2));
    half.push(v_mov_k(3, 1));
    half.extend(ds_write_b32(2, 3, 0));
    half.extend(ds_read_b32(4, 2, 0));
    half.extend(store_uav(4));
    assert_eq!(lowered_wave(&if_v0_lt_s0(&half), [64, 1, 1], 1), 64);

    // Full console_lane (`lo(-1, 0)` + `hi(-1, lo)`): group=64 -> ACCEPTED as Wave32!
    let mut full = Vec::new();
    full.extend(v_mbcnt_lo_init(2));
    full.extend(v_mbcnt_hi(2, 2));
    full.push(v_lshlrev_k(2, 2, 2));
    full.push(v_mov_k(3, 1));
    full.extend(ds_write_b32(2, 3, 0));
    full.extend(ds_read_b32(4, 2, 0));
    full.extend(store_uav(4));
    assert_eq!(lowered_wave(&if_v0_lt_s0(&full), [64, 1, 1], 1), 32);

    // Full console_lane on group=128 (two waves share lanes 0..63!) -> MUST refuse!
    assert_eq!(lowered_wave(&if_v0_lt_s0(&full), [128, 1, 1], 1), 64);
}

#[test]
fn waw_and_byte_access_and_u24_checks() {
    // Sub-dword ds_write_b8 + ds_read_u8 per thread with stride 1 -> ACCEPTED.
    let mut b8_priv = vec![v_mov_k(3, 7)];
    b8_priv.extend(ds_write_b8(0, 3, 0));
    b8_priv.extend(ds_read_u8(4, 0, 0));
    b8_priv.extend(store_uav(4));
    assert_eq!(lowered_wave(&if_v0_lt_s0(&b8_priv), [64, 1, 1], 1), 32);

    // WAW on same constant offset 0 without reads -> refused.
    let mut waw = vec![v_mov_k(2, 0), v_mov_k(3, 1), v_mov_k(4, 2)];
    waw.extend(ds_write_b32(2, 3, 0));
    waw.extend(ds_write_b32(2, 4, 0));
    waw.extend(store_uav(3));
    assert_eq!(lowered_wave(&if_v0_lt_s0(&waw), [64, 1, 1], 1), 64);

    // Dual write ds_write2_b32 hitting the exact same offset (off0 == off1 == 0) -> refused.
    let mut self_waw = vec![v_mov_k(2, 0), v_mov_k(3, 1), v_mov_k(4, 2)];
    self_waw.extend(ds_write2_b32(2, 3, 4, 0, 0));
    self_waw.extend(ds_read_b32(5, 2, 4));
    self_waw.extend(store_uav(5));
    assert_eq!(lowered_wave(&if_v0_lt_s0(&self_waw), [64, 1, 1], 1), 64);

    // v_mul_u32_u24(tid, 4) -> ACCEPTED.
    let mut u24 = vec![v_mul24_kv(2, 4, 0), v_mov_k(3, 5)];
    u24.extend(ds_write_b32(2, 3, 0));
    u24.extend(ds_read_b32(4, 2, 0));
    u24.extend(store_uav(4));
    assert_eq!(lowered_wave(&if_v0_lt_s0(&u24), [64, 1, 1], 1), 32);

    // Overlapping stride-1 `ds_write_b32` at `s1 + tid` is refused by default and
    // allowed only under opt-in `VICTORY_LDS_WRITE_ONLY_OK=1` on a 32-lane host.
    let mut write_only = vec![v_add_nc_sv(2, 1, 0), v_mov_k(3, 5)]; // s1 + tid (stride 1, b32)
    write_only.extend(ds_write_b32(2, 3, 0));
    write_only.extend(store_uav(3));
    let write_only_body = if_v0_lt_s0(&write_only);
    with_write_only_ok(32, false, || {
        assert_eq!(lowered_wave(&write_only_body, [64, 1, 1], 1), 64);
    });
    with_write_only_ok(32, true, || {
        assert_eq!(lowered_wave(&write_only_body, [64, 1, 1], 1), 32);
    });
}

#[test]
fn multi_cluster_mixed_width_loop_phi_and_unknown_ds_refused() {
    // Two disjoint lane-private clusters (0 + tid*4 and 512 + tid*4) -> ACCEPTED (32).
    let mut disjoint_clusters = vec![v_lshlrev_k(2, 2, 0), v_mov_k(3, 5)];
    disjoint_clusters.extend(v_add_nc_lit(4, 512, 2));
    disjoint_clusters.extend(ds_write_b32(2, 3, 0));
    disjoint_clusters.extend(ds_read_b32(5, 2, 0));
    disjoint_clusters.extend(ds_write_b32(4, 5, 0));
    disjoint_clusters.extend(ds_read_b32(6, 4, 0));
    disjoint_clusters.extend(store_uav(6));
    assert_eq!(lowered_wave(&if_v0_lt_s0(&disjoint_clusters), [64, 1, 1], 2), 32);

    // Overlapping clusters (0 + tid*4 = [0..256) and 128 + tid*4 = [128..384)) -> REFUSED (64).
    let mut overlap_clusters = vec![v_lshlrev_k(2, 2, 0), v_mov_k(3, 5)];
    overlap_clusters.extend(v_add_nc_lit(4, 128, 2));
    overlap_clusters.extend(ds_write_b32(2, 3, 0));
    overlap_clusters.extend(ds_read_b32(5, 4, 0));
    overlap_clusters.extend(store_uav(5));
    assert_eq!(lowered_wave(&if_v0_lt_s0(&overlap_clusters), [64, 1, 1], 1), 64);

    // Mixed b32 + b8 in stride-8 private slot (tid*8+0 and tid*8+4) -> ACCEPTED (32);
    // same in stride-6 unaligned slot -> REFUSED (64).
    let mut mixed8 = vec![v_lshlrev_k(2, 3, 0), v_mov_k(3, 5)];
    mixed8.extend(ds_write_b32(2, 3, 0));
    mixed8.extend(ds_write_b8(2, 3, 4));
    mixed8.extend(ds_read_u8(4, 2, 4));
    mixed8.extend(store_uav(4));
    assert_eq!(lowered_wave(&if_v0_lt_s0(&mixed8), [64, 1, 1], 2), 32);

    let mut mixed6 = vec![v_mul24_kv(2, 6, 0), v_mov_k(3, 5)];
    mixed6.extend(ds_write_b32(2, 3, 0));
    mixed6.extend(ds_write_b8(2, 3, 4));
    mixed6.extend(ds_read_u8(4, 2, 4));
    mixed6.extend(store_uav(4));
    assert_eq!(lowered_wave(&if_v0_lt_s0(&mixed6), [64, 1, 1], 1), 64);

    // Returning ds_wrxchg_rtn_b32 at shared 0 -> REFUSED; at tid*4 -> ACCEPTED.
    let mut xchg_shared = vec![v_mov_k(2, 0), v_mov_k(3, 1)];
    xchg_shared.extend(ds_enc(0x2d, 0, 0, 2, 3, 0, 4)); // ds_wrxchg_rtn_b32
    xchg_shared.extend(store_uav(4));
    assert_eq!(lowered_wave(&if_v0_lt_s0(&xchg_shared), [64, 1, 1], 1), 64);

    let mut xchg_priv = vec![v_lshlrev_k(2, 2, 0), v_mov_k(3, 1)];
    xchg_priv.extend(ds_enc(0x2d, 0, 0, 2, 3, 0, 4));
    xchg_priv.extend(store_uav(4));
    assert_eq!(lowered_wave(&if_v0_lt_s0(&xchg_priv), [64, 1, 1], 1), 32);

    // Dual returning ds_wrxchg2_rtn_b32 classification via run_meetings.
    let mut xchg2_shared = vec![v_mov_k(2, 0), v_mov_k(3, 1)];
    xchg2_shared.extend(ds_enc(0x2e, 0, 1, 2, 3, 3, 4));
    xchg2_shared.extend(store_uav(4));
    assert!(run_meetings(&if_v0_lt_s0(&xchg2_shared), [64, 1, 1], 1).is_none());

    let mut xchg2_priv = vec![v_lshlrev_k(2, 3, 0), v_mov_k(3, 1)];
    xchg2_priv.extend(ds_enc(0x2e, 0, 1, 2, 3, 3, 4));
    xchg2_priv.extend(store_uav(4));
    assert!(run_meetings(&if_v0_lt_s0(&xchg2_priv), [64, 1, 1], 2).is_some());

    // Divergent loop Phi inside `!all`: addr = phi(v2) incremented per loop step -> REFUSED.
    // block 1 loop: v2 += 4; ds_write_b32(v2, v3); ds_read_b32(v4, v2); v_cmp_gt vcc, s0, v2; s_cbranch_vccnz -8
    let mut loop_body = vec![
        v_mov_k(2, 0),
        v_mov_k(3, 7),
        0x7D88_0000, // v_cmp_gt_u32 vcc, s0, v0
        0xBE8C_246A, // s_and_saveexec_b64 s[12:13], vcc
        0xBF88_0007, // s_cbranch_execz -> restore
        // loop header (6 dwords before branch back):
        v_add_nc_sv(2, 132, 2), // v2 += 4
        ds_write_b32(2, 3, 0)[0],
        ds_write_b32(2, 3, 0)[1],
        ds_read_b32(4, 2, 0)[0],
        ds_read_b32(4, 2, 0)[1],
        0x7D88_0401, // v_cmp_gt_u32 vcc, s1, v2
        0xBF87_FFF8, // s_cbranch_vccnz loop (-8 words = back to v_add_nc_sv)
        0xBEFE_040C, // s_mov_b64 exec, s[12:13]
    ];
    loop_body.extend(store_uav(4));
    assert_eq!(lowered_wave(&loop_body, [64, 1, 1], 1), 64);

    // ds_nop inside `!all` alongside LDS write/read -> unhandled DS op -> REFUSED (`None`).
    let mut nop_body = vec![v_mov_k(2, 0), v_mov_k(3, 7)];
    nop_body.extend(ds_enc(0x14, 0, 0, 0, 0, 0, 0)); // ds_nop
    nop_body.extend(ds_write_b32(2, 3, 0));
    nop_body.extend(store_uav(3));
    assert!(run_meetings(&if_v0_lt_s0(&nop_body), [64, 1, 1], 1).is_none());
}

#[test]
fn non_uniform_sop_cycles_smem_and_shift_overflow_refused() {
    // 1a. s_addc_u32 reading non-uniform SCC from v_readfirstlane -> MUST refuse (`64`).
    // VOP1 op 2: v_readfirstlane_b32 s2, v0 -> 0x7E04_0500.
    // s_cmp_eq_u32 s2, 0 -> SOPC op 0: 0xBF00_8002; s_addc_u32 s3, 0, 0 -> SOP2 op 4: 0x8203_8080;
    // s_lshl_b32 s3, s3, 2 -> SOP2 op 0x1e: 0x8F03_8203.
    let mut addc_body = vec![
        0x7E04_0500, // v_readfirstlane_b32 s2, v0
        0xBF00_8002, // s_cmp_eq_u32 s2, 0
        0x8203_8080, // s_addc_u32 s3, 0, 0
        0x8F03_8203, // s_lshl_b32 s3, s3, 2
    ];
    let mut addc_inner = vec![v_mov_s(2, 3), v_mov_k(3, 7)];
    addc_inner.extend(ds_write_b32(2, 3, 0));
    addc_inner.extend(ds_read_b32(4, 2, 4));
    addc_inner.extend(store_uav(4));
    addc_body.extend(if_v0_lt_s0(&addc_inner));
    assert!(run_meetings(&addc_body, [64, 1, 1], 1).is_none());
    assert_eq!(lowered_wave(&addc_body, [64, 1, 1], 1), 64);

    // 1b. s_bitset0_b32 mutating a non-uniform SGPR (reads old dst) -> MUST refuse (`64`).
    // SOP1 op 0x1b (s_bitset0_b32): 0xBE80_0000 | (sdst<<16) | (0x1b<<8) | src0 = 0xBE82_1B80 (s2, 0)
    let mut bitset_body = vec![
        0x7E04_0500, // v_readfirstlane_b32 s2, v0
        0xBE82_1B80, // s_bitset0_b32 s2, 0
    ];
    let mut bitset_inner = vec![v_mov_s(2, 2), v_mov_k(3, 7)];
    bitset_inner.extend(ds_write_b32(2, 3, 0));
    bitset_inner.extend(ds_read_b32(4, 2, 4));
    bitset_inner.extend(store_uav(4));
    bitset_body.extend(if_v0_lt_s0(&bitset_inner));
    assert!(run_meetings(&bitset_body, [64, 1, 1], 1).is_none());
    assert_eq!(lowered_wave(&bitset_body, [64, 1, 1], 1), 64);

    // 1c. s_and_saveexec_b64 reading EXEC in `all` block -> old EXEC s2 MUST NOT be treated uniform!
    let mut saveexec_body = vec![
        0xBE82_2480, // s_and_saveexec_b64 s[2:3], 0
        0xBEFE_0402, // s_mov_b64 exec, s[2:3]
    ];
    let mut saveexec_inner = vec![v_mov_s(2, 2), v_mov_k(3, 7)];
    saveexec_inner.extend(ds_write_b32(2, 3, 0));
    saveexec_inner.extend(ds_read_b32(4, 2, 4));
    saveexec_inner.extend(store_uav(4));
    saveexec_body.extend(if_v0_lt_s0(&saveexec_inner));
    assert!(run_meetings(&saveexec_body, [64, 1, 1], 1).is_none());

    // 2. Non-uniform s_cbranch_scc0 feeding a scalar Phi -> MUST refuse (`64`).
    let mut phi_cfg_body = vec![
        0x7E04_0500, // v_readfirstlane_b32 s2, v0
        0xBF00_8002, // s_cmp_eq_u32 s2, 0
        0xBF84_0002, // s_cbranch_scc0 else_blk
        0xBE83_0380, // s_mov_b32 s3, 0
        0xBF82_0001, // s_branch join
        0xBE83_0384, // else_blk: s_mov_b32 s3, 4
    ];
    let mut phi_inner = vec![v_mov_s(2, 3), v_mov_k(3, 7)];
    phi_inner.extend(ds_write_b32(2, 3, 0));
    phi_inner.extend(ds_read_b32(4, 2, 4));
    phi_inner.extend(store_uav(4));
    phi_cfg_body.extend(if_v0_lt_s0(&phi_inner));
    assert!(run_meetings(&phi_cfg_body, [64, 1, 1], 1).is_none());

    // 3a. !all loop with constant disjoint [0, 4) write + [4, 8) read (Refinement A) -> MUST refuse (`64`)
    // because cross-iteration WAW on byte 0 has no in-loop barrier!
    let mut loop_ref_a = vec![
        v_mov_k(2, 0),
        v_mov_k(3, 7),
        0x7D88_0000, // v_cmp_gt_u32 vcc, s0, v0
        0xBE8C_246A, // s_and_saveexec_b64 s[12:13], vcc
        0xBF88_0007, // s_cbranch_execz -> restore
        // loop header (6 dwords before s_cbranch_vccnz back to v_add_nc_sv):
        v_add_nc_sv(3, 129, 3), // v3 += 1
        ds_write_b32(2, 3, 0)[0],
        ds_write_b32(2, 3, 0)[1],
        ds_read_b32(4, 2, 4)[0],
        ds_read_b32(4, 2, 4)[1],
        0x7D88_0401, // v_cmp_gt_u32 vcc, s1, v3
        0xBF87_FFF8, // s_cbranch_vccnz loop
        0xBEFE_040C, // s_mov_b64 exec, s[12:13]
    ];
    loop_ref_a.extend(store_uav(4));
    assert!(run_meetings(&loop_ref_a, [64, 1, 1], 1).is_none());
    assert_eq!(lowered_wave(&loop_ref_a, [64, 1, 1], 1), 64);

    // 3b. !all loop with Refinement B lane-private tid * 4 write+read -> ACCEPTED (`32`).
    let mut loop_ref_b = vec![
        v_lshlrev_k(2, 2, 0),
        v_mov_k(3, 7),
        0x7D88_0000, // v_cmp_gt_u32 vcc, s0, v0
        0xBE8C_246A, // s_and_saveexec_b64 s[12:13], vcc
        0xBF88_0007, // s_cbranch_execz -> restore
        v_add_nc_sv(3, 129, 3), // v3 += 1
        ds_write_b32(2, 3, 0)[0],
        ds_write_b32(2, 3, 0)[1],
        ds_read_b32(4, 2, 0)[0],
        ds_read_b32(4, 2, 0)[1],
        0x7D88_0401,
        0xBF87_FFF8,
        0xBEFE_040C,
    ];
    loop_ref_b.extend(store_uav(4));
    assert!(run_meetings(&loop_ref_b, [64, 1, 1], 1).is_some());
    assert_eq!(lowered_wave(&loop_ref_b, [64, 1, 1], 1), 32);

    // 4. Fields::Smem mutable global MEMORY load (s_load_dword s2, s[0:1], 0) + UAV write -> MUST refuse.
    let mut smem_mut = vec![
        0x3D << 26 | 2 << 6, // s_load_dword s2, s[0:1], 0 (s[0:1] = Constants root param -> MEMORY)
        125 << 25,
    ];
    let mut smem_inner = vec![v_mov_s(2, 2), v_mov_k(3, 7)];
    smem_inner.extend(ds_write_b32(2, 3, 0));
    smem_inner.extend(ds_read_b32(4, 2, 4));
    smem_inner.extend(store_uav(4));
    smem_mut.extend(if_v0_lt_s0(&smem_inner));
    assert!(run_meetings(&smem_mut, [64, 1, 1], 1).is_none());

    // 5. sym_shl overflow: (s1 << 16) << 16 wraps coeff to 0, and (tid << 16) << 16 wraps tid to 0 -> REFUSED.
    let mut shl_wrap_u = vec![
        v_lshlrev_k(2, 16, 0),
        v_lshlrev_k(2, 16, 2), // v2 == (tid << 16) << 16 == 0!
        v_mov_k(3, 7),
    ];
    shl_wrap_u.extend(ds_write_b32(2, 3, 0));
    shl_wrap_u.extend(ds_read_b32(4, 2, 0));
    shl_wrap_u.extend(store_uav(4));
    assert!(run_meetings(&if_v0_lt_s0(&shl_wrap_u), [64, 1, 1], 1).is_none());
    assert_eq!(lowered_wave(&if_v0_lt_s0(&shl_wrap_u), [64, 1, 1], 1), 64);

    // Uniform base double shift inside !all: v2 = (s1 << 16) << 16 (wraps coeff to 0 -> looks like 0!)
    // paired with v5 = 0 -> MUST refuse!
    let mut shl_wrap_coeff = vec![
        0x7E04_0201, // v_mov_b32 v2, s1
        v_lshlrev_k(2, 16, 2),
        v_lshlrev_k(2, 16, 2),
        v_mov_k(5, 0),
        v_mov_k(3, 7),
    ];
    shl_wrap_coeff.extend(ds_write_b32(5, 3, 0));
    shl_wrap_coeff.extend(ds_read_b32(4, 2, 0));
    shl_wrap_coeff.extend(store_uav(4));
    assert!(run_meetings(&if_v0_lt_s0(&shl_wrap_coeff), [64, 1, 1], 1).is_none());
    assert_eq!(lowered_wave(&if_v0_lt_s0(&shl_wrap_coeff), [64, 1, 1], 1), 64);
}

#[test]
fn valu_carry_scratch_sgpr_divergent_barrier_and_special_const_refused() {
    // VOP3B v_add_co_u32 vdst, s[sdst:sdst+1], src0, src1 (opcode 0x30f).
    let v_add_co_u32 = |vdst: u8, sdst: u8, src0: u16, src1: u16| -> [u32; 2] {
        [
            (0xD4u32 << 24) | (0x30Fu32 << 16) | (u32::from(sdst) << 8) | u32::from(vdst),
            (u32::from(src1) << 9) | u32::from(src0),
        ]
    };

    // 1a. v_add_co_u32 carry-out SGPR (`s2`) MUST NOT fold as `tid * 4 + 4` (v.dst).
    let mut carry_priv = vec![v_lshlrev_k(1, 2, 0)]; // v1 = tid * 4
    carry_priv.extend(v_add_co_u32(2, 2, 257, 132)); // v2 = v1 + 4, s[2:3] = carry
    carry_priv.push(v_mov_s(3, 2)); // v3 = carry lo (0, NOT lane-private!)
    carry_priv.push(v_mov_k(4, 7));
    carry_priv.extend(ds_write_b32(3, 4, 0));
    carry_priv.extend(ds_read_b32(5, 3, 0));
    carry_priv.extend(store_uav(5));
    assert!(run_meetings(&if_v0_lt_s0(&carry_priv), [64, 1, 1], 1).is_none());
    assert_eq!(lowered_wave(&if_v0_lt_s0(&carry_priv), [64, 1, 1], 1), 64);

    // 1b. v_add_co_u32 carry-out SGPR (`s2`) from uniform inputs MUST NOT be treated uniform.
    let mut carry_unif = Vec::new();
    carry_unif.extend(v_add_co_u32(2, 2, 1, 132)); // v2 = s1 + 4, s[2:3] = carry mask
    let mut carry_unif_inner = vec![v_mov_s(3, 2), v_mov_k(4, 7)];
    carry_unif_inner.extend(ds_write_b32(3, 4, 0));
    carry_unif_inner.extend(ds_read_b32(5, 3, 4));
    carry_unif_inner.extend(store_uav(5));
    carry_unif.extend(if_v0_lt_s0(&carry_unif_inner));
    assert!(run_meetings(&carry_unif, [64, 1, 1], 1).is_none());

    // 1c. Primary destination `v2` of v_add_co_u32 (`tid * 4 + 4`) remains lane-private (`32`).
    let mut primary_dst = vec![v_lshlrev_k(1, 2, 0)];
    primary_dst.extend(v_add_co_u32(2, 2, 257, 132));
    primary_dst.push(v_mov_k(4, 7));
    primary_dst.extend(ds_write_b32(2, 4, 0));
    primary_dst.extend(ds_read_b32(5, 2, 0));
    primary_dst.extend(store_uav(5));
    assert!(run_meetings(&if_v0_lt_s0(&primary_dst), [64, 1, 1], 1).is_some());
    assert_eq!(lowered_wave(&if_v0_lt_s0(&primary_dst), [64, 1, 1], 1), 32);

    // 2a. Per-wave scratch_wave_offset SGPR (`rsrc2 & 1 != 0`) MUST NOT be treated as
    // group-uniform even when aligned with -4. With 5 user SGPRs and TGID_X enabled (bit 7),
    // TGID_X is s5 and scratch_wave_offset sits at s6 (untouched by the make_cs prologue).
    // Contrast against TGID_Y (bit 8) at the exact same register s6, which IS group-uniform.
    let mut scratch_body_s6 = vec![0x8707_C406]; // s_and_b32 s7, s6, -4
    let mut scratch_inner_s6 = vec![v_mov_s(2, 7), v_mov_k(3, 9)];
    scratch_inner_s6.extend(ds_write_b32(2, 3, 0));
    scratch_inner_s6.extend(ds_read_b32(4, 2, 4));
    scratch_inner_s6.extend(store_uav(4));
    scratch_body_s6.extend(if_v0_lt_s0(&scratch_inner_s6));
    let mut scratch_native = make_cs(&scratch_body_s6, [64, 1, 1], 1, 16);
    if let StageIo::Cs(cs) = &mut scratch_native.io {
        cs.rsrc2 |= (1 << 7) | 1; // TGID_X in s5, scratch_wave_offset in s6
    }
    {
        let p = ir::build(&scratch_native.code, scratch_native.wave64, scratch_native.vgprs)
            .expect("ir::build");
        let st = structure::structure(&p).expect("structure");
        let res = resource::track(&p, &scratch_native.layout, scratch_native.stage, Some(&st))
            .expect("track");
        let io = io::raise(&p, &scratch_native).expect("io::raise");
        let all = lower::all_lane_blocks(&st).expect("all_lane_blocks");
        let StageIo::Cs(cs) = scratch_native.io else {
            unreachable!();
        };
        assert_eq!(cs.initialized_sgprs(), 7);
        assert!(super::meetings(&p, &st, &io, &res, cs, &all).is_none());
    }
    let mut tgid_native = make_cs(&scratch_body_s6, [64, 1, 1], 1, 16);
    if let StageIo::Cs(cs) = &mut tgid_native.io {
        cs.rsrc2 |= (1 << 7) | (1 << 8); // TGID_X in s5, TGID_Y in s6 (group-uniform)
    }
    {
        let p = ir::build(&tgid_native.code, tgid_native.wave64, tgid_native.vgprs)
            .expect("ir::build");
        let st = structure::structure(&p).expect("structure");
        let res = resource::track(&p, &tgid_native.layout, tgid_native.stage, Some(&st))
            .expect("track");
        let io = io::raise(&p, &tgid_native).expect("io::raise");
        let all = lower::all_lane_blocks(&st).expect("all_lane_blocks");
        let StageIo::Cs(cs) = tgid_native.io else {
            unreachable!();
        };
        assert!(super::meetings(&p, &st, &io, &res, cs, &all).is_some());
    }

    // 2b. Uninitialized SGPR `s14` (>= user_sgprs) MUST NOT be treated as group-uniform.
    let mut uninit_body = vec![0x870F_C40E]; // s_and_b32 s15, s14, -4
    let mut uninit_inner = vec![v_mov_s(2, 15), v_mov_k(3, 9)];
    uninit_inner.extend(ds_write_b32(2, 3, 0));
    uninit_inner.extend(ds_read_b32(4, 2, 4));
    uninit_inner.extend(store_uav(4));
    uninit_body.extend(if_v0_lt_s0(&uninit_inner));
    assert!(run_meetings(&uninit_body, [64, 1, 1], 1).is_none());

    // 3a. s_barrier inside `!all` with otherwise-disjoint Refinement A LDS -> MUST refuse.
    let mut bar_disjoint = vec![v_mov_k(2, 0), v_mov_k(3, 7)];
    bar_disjoint.extend(ds_write_b32(2, 3, 0));
    bar_disjoint.push(0xBF8A_0000); // s_barrier
    bar_disjoint.extend(ds_read_b32(4, 2, 4));
    bar_disjoint.extend(store_uav(4));
    assert!(run_meetings(&if_v0_lt_s0(&bar_disjoint), [64, 1, 1], 1).is_none());
    assert_eq!(lowered_wave(&if_v0_lt_s0(&bar_disjoint), [64, 1, 1], 1), 64);

    // 3b. s_barrier inside `!all` with otherwise-lane-private Refinement B LDS -> MUST refuse.
    let mut bar_priv = vec![v_lshlrev_k(2, 2, 0), v_mov_k(3, 7)];
    bar_priv.extend(ds_write_b32(2, 3, 0));
    bar_priv.push(0xBF8A_0000); // s_barrier
    bar_priv.extend(ds_read_b32(4, 2, 0));
    bar_priv.extend(store_uav(4));
    assert!(run_meetings(&if_v0_lt_s0(&bar_priv), [64, 1, 1], 1).is_none());
    assert_eq!(lowered_wave(&if_v0_lt_s0(&bar_priv), [64, 1, 1], 1), 64);

    // 4. Special non-inline SOP const (239 = POPS_EXITING_WAVE_ID) MUST NOT be group-uniform.
    let mut pops_body = vec![
        0xBE82_03EF, // s_mov_b32 s2, 239 (POPS_EXITING_WAVE_ID)
        0x8702_C402, // s_and_b32 s2, s2, -4
    ];
    let mut pops_inner = vec![v_mov_s(2, 2), v_mov_k(3, 9)];
    pops_inner.extend(ds_write_b32(2, 3, 0));
    pops_inner.extend(ds_read_b32(4, 2, 4));
    pops_inner.extend(store_uav(4));
    pops_body.extend(if_v0_lt_s0(&pops_inner));
    assert!(run_meetings(&pops_body, [64, 1, 1], 1).is_none());
}

#[test]
fn write_only_ok_flag_handles_atomics_without_plain_read_and_four_kernels() {
    // 1. Shared-address LDS atomic with NO plain ds_read* in the `!all` region:
    //    default refuses (64); opt-in VICTORY_LDS_WRITE_ONLY_OK=1 on 32-lane host accepts (32);
    //    non-32-lane host keeps refusing even with the opt-in flag set.
    let mut shared_add = vec![v_mov_k(2, 0), v_mov_k(3, 1)];
    shared_add.extend(ds_add_u32(2, 3, 0));
    shared_add.extend(store_uav(3));
    let shared_add = if_v0_lt_s0(&shared_add);

    let mut shared_rtn = vec![v_mov_k(2, 0), v_mov_k(3, 1)];
    shared_rtn.extend(ds_add_rtn_u32(4, 2, 3, 0));
    shared_rtn.extend(store_uav(4));
    let shared_rtn = if_v0_lt_s0(&shared_rtn);

    for kernel in [&shared_add, &shared_rtn] {
        with_write_only_ok(32, false, || {
            assert_eq!(
                run_analyze(kernel, [64, 1, 1], 1),
                Err(super::Refusal::AtomicWithoutPlainRead)
            );
            assert_eq!(lowered_wave(kernel, [64, 1, 1], 1), 64);
            super::with_known_write_only_retry(|| {
                assert_eq!(lowered_wave(kernel, [64, 1, 1], 1), 32);
            });
            assert_eq!(lowered_wave(kernel, [64, 1, 1], 1), 64);
        });
        with_write_only_ok(32, true, || {
            assert!(run_analyze(kernel, [64, 1, 1], 1).is_ok());
            assert_eq!(lowered_wave(kernel, [64, 1, 1], 1), 32);
        });
        with_write_only_ok(64, true, || {
            assert_eq!(
                run_analyze(kernel, [64, 1, 1], 1),
                Err(super::Refusal::AtomicWithoutPlainRead)
            );
        });
    }

    // 2. Shared-address LDS atomic WITH an explicit plain ds_read_b32 in the same `!all`
    //    region MUST stay refused (64) even with VICTORY_LDS_WRITE_ONLY_OK=1.
    let mut atomic_plus_read = vec![v_mov_k(2, 0), v_mov_k(3, 1)];
    atomic_plus_read.extend(ds_add_u32(2, 3, 0));
    atomic_plus_read.extend(ds_read_b32(4, 2, 0));
    atomic_plus_read.extend(store_uav(4));
    let atomic_plus_read = if_v0_lt_s0(&atomic_plus_read);
    with_write_only_ok(32, false, || {
        assert_eq!(
            run_analyze(&atomic_plus_read, [64, 1, 1], 1),
            Err(super::Refusal::ReadWriteOverlap)
        );
        assert_eq!(lowered_wave(&atomic_plus_read, [64, 1, 1], 1), 64);
    });
    with_write_only_ok(32, true, || {
        assert_eq!(
            run_analyze(&atomic_plus_read, [64, 1, 1], 1),
            Err(super::Refusal::ReadWriteOverlap)
        );
        assert_eq!(lowered_wave(&atomic_plus_read, [64, 1, 1], 1), 64);
    });

    // 3. Four-kernel lowering matrix:
    //    (a) same-dword write-only: 64 default -> 32 under opt-in flag on 32-lane host (64 on 64-lane)
    let mut same_waw = vec![v_mov_k(2, 0), v_mov_k(3, 1), v_mov_k(4, 2)];
    same_waw.extend(ds_write_b32(2, 3, 0));
    same_waw.extend(ds_write_b32(2, 4, 0));
    same_waw.extend(store_uav(3));
    let same_waw = if_v0_lt_s0(&same_waw);
    with_write_only_ok(32, false, || {
        assert_eq!(
            run_analyze(&same_waw, [64, 1, 1], 1),
            Err(super::Refusal::WriteWriteOverlap)
        );
        assert_eq!(lowered_wave(&same_waw, [64, 1, 1], 1), 64);
        super::with_known_write_only_retry(|| {
            assert_eq!(
                run_analyze(&same_waw, [64, 1, 1], 1),
                Err(super::Refusal::WriteWriteOverlap)
            );
        });
    });
    with_write_only_ok(32, true, || {
        assert!(run_analyze(&same_waw, [64, 1, 1], 1).is_ok());
        assert_eq!(lowered_wave(&same_waw, [64, 1, 1], 1), 32);
    });
    with_write_only_ok(64, true, || {
        assert_eq!(
            run_analyze(&same_waw, [64, 1, 1], 1),
            Err(super::Refusal::WriteWriteOverlap)
        );
    });

    //    (b) separate writes: 32 in both modes
    let mut sep_writes = vec![v_mov_k(2, 0), v_mov_k(3, 1), v_mov_k(4, 2)];
    sep_writes.extend(ds_write_b32(2, 3, 0));
    sep_writes.extend(ds_write_b32(2, 4, 4));
    sep_writes.extend(store_uav(3));
    let sep_writes = if_v0_lt_s0(&sep_writes);
    for enabled in [false, true] {
        with_write_only_ok(32, enabled, || {
            assert!(run_analyze(&sep_writes, [64, 1, 1], 1).is_ok());
            assert_eq!(lowered_wave(&sep_writes, [64, 1, 1], 1), 32);
        });
    }

    //    (c) overlapping read + write: 64 in both modes
    let mut overlap_rw = vec![v_mov_k(2, 0), v_mov_k(3, 1)];
    overlap_rw.extend(ds_write_b32(2, 3, 0));
    overlap_rw.extend(ds_read_b32(4, 2, 0));
    overlap_rw.extend(store_uav(4));
    let overlap_rw = if_v0_lt_s0(&overlap_rw);
    for enabled in [false, true] {
        with_write_only_ok(32, enabled, || {
            assert_eq!(
                run_analyze(&overlap_rw, [64, 1, 1], 1),
                Err(super::Refusal::ReadWriteOverlap)
            );
            assert_eq!(lowered_wave(&overlap_rw, [64, 1, 1], 1), 64);
        });
    }

    //    (d) read disjoint from both writes: 32 in both modes
    let mut disjoint_r_ww = vec![v_mov_k(2, 0), v_mov_k(3, 1), v_mov_k(4, 2)];
    disjoint_r_ww.extend(ds_write_b32(2, 3, 0));
    disjoint_r_ww.extend(ds_write_b32(2, 4, 4));
    disjoint_r_ww.extend(ds_read_b32(5, 2, 8));
    disjoint_r_ww.extend(store_uav(5));
    let disjoint_r_ww = if_v0_lt_s0(&disjoint_r_ww);
    for enabled in [false, true] {
        with_write_only_ok(32, enabled, || {
            assert!(run_analyze(&disjoint_r_ww, [64, 1, 1], 1).is_ok());
            assert_eq!(lowered_wave(&disjoint_r_ww, [64, 1, 1], 1), 32);
        });
    }

    // 4. Divergent s_barrier and unhandled ds_nop stay refused even under VICTORY_LDS_WRITE_ONLY_OK=1.
    let mut bar_write = vec![v_mov_k(2, 0), v_mov_k(3, 1)];
    bar_write.extend(ds_write_b32(2, 3, 0));
    bar_write.push(0xBF8A_0000); // s_barrier
    bar_write.extend(store_uav(3));
    let bar_write = if_v0_lt_s0(&bar_write);
    with_write_only_ok(32, true, || {
        assert_eq!(
            run_analyze(&bar_write, [64, 1, 1], 1),
            Err(super::Refusal::DivergentBarrier)
        );
    });

    let mut nop_write = vec![v_mov_k(2, 0), v_mov_k(3, 1)];
    nop_write.extend(ds_enc(0x14, 0, 0, 0, 0, 0, 0)); // ds_nop
    nop_write.extend(ds_write_b32(2, 3, 0));
    nop_write.extend(store_uav(3));
    let nop_write = if_v0_lt_s0(&nop_write);
    with_write_only_ok(32, true, || {
        assert_eq!(
            run_analyze(&nop_write, [64, 1, 1], 1),
            Err(super::Refusal::UnknownDs)
        );
    });
}

#[test]
fn wave64_why_distinguishes_write_write_atomic_and_mixed_read_write() {
    // (a) Two plain writes to the same dword -> write/write overlap, NOT read+write.
    let mut same_waw = vec![v_mov_k(2, 0), v_mov_k(3, 1), v_mov_k(4, 2)];
    same_waw.extend(ds_write_b32(2, 3, 0));
    same_waw.extend(ds_write_b32(2, 4, 0));
    same_waw.extend(store_uav(3));
    let waw_why = wave_why_reasons(&if_v0_lt_s0(&same_waw), [64, 1, 1], 1);
    assert!(waw_why.contains(&"overlapping LDS writes in one lane-branch region"));
    assert!(!waw_why.contains(&"an LDS read and write in one lane-branch region"));

    // (b) Shared atomic with no plain ds_read* -> atomic-without-plain-read, NOT read+write.
    let mut shared_atomic = vec![v_mov_k(2, 0), v_mov_k(3, 1)];
    shared_atomic.extend(ds_add_u32(2, 3, 0));
    shared_atomic.extend(store_uav(3));
    let atomic_why = wave_why_reasons(&if_v0_lt_s0(&shared_atomic), [64, 1, 1], 1);
    assert!(atomic_why.contains(&"an LDS atomic with no plain LDS read in one lane-branch region"));
    assert!(!atomic_why.contains(&"an LDS read and write in one lane-branch region"));

    // (c) Mixed region with explicit plain ds_read* + atomic/write -> read and write.
    let mut mixed_atomic = vec![v_mov_k(2, 0), v_mov_k(3, 1)];
    mixed_atomic.extend(ds_add_u32(2, 3, 0));
    mixed_atomic.extend(ds_read_b32(4, 2, 0));
    mixed_atomic.extend(store_uav(4));
    let mixed_why = wave_why_reasons(&if_v0_lt_s0(&mixed_atomic), [64, 1, 1], 1);
    assert!(mixed_why.contains(&"an LDS read and write in one lane-branch region"));

    // (d) Divergent s_barrier inside `!all` -> barrier reason.
    let mut bar_inner = vec![v_mov_k(2, 0), v_mov_k(3, 1)];
    bar_inner.extend(ds_write_b32(2, 3, 0));
    bar_inner.push(0xBF8A_0000); // s_barrier
    bar_inner.extend(ds_read_b32(4, 2, 4));
    bar_inner.extend(store_uav(4));
    let bar_why = wave_why_reasons(&if_v0_lt_s0(&bar_inner), [64, 1, 1], 1);
    assert!(bar_why.contains(&"a barrier in a lane-branch region"));
}

#[test]
fn partial_workgroup_byte_alias_is_refused() {
    let make_byte_access = |kind: super::Kind, tid_x: u64, off: u64| super::Access {
        kind,
        width: 1,
        expr: Some(super::ResolvedAddr {
            uniforms: Vec::new(),
            uniform_tz: 32,
            tid: [tid_x, 0, 0],
            console_lane: 0,
            off,
        }),
        uniform_data: false,
    };

    // Partial workgroups (`n = 33`, `n = 63`) and full multiples (`32`, `64`):
    // write at `tid.x` (`[0, n)`) aliases uniform read at `off = n - 1` (written by thread `n - 1`).
    for n in [32u32, 33, 63, 64] {
        let write = make_byte_access(super::Kind::Write, 1, 0);
        let alias_read = make_byte_access(super::Kind::Read, 0, u64::from(n - 1));
        assert!(
            !super::region_lane_private(&[write.clone(), alias_read.clone()], [n, 1, 1]),
            "n={n}: byte write [0, {n}) aliases uniform byte read at {}",
            n - 1
        );
        assert!(
            !super::region_lane_private(&[alias_read, write.clone()], [n, 1, 1]),
            "n={n}: reversed order must also reject byte alias at {}",
            n - 1
        );

        // Disjoint uniform byte read at `off = n` (immediately past `[0, n)`) stays accepted.
        let disjoint_read = make_byte_access(super::Kind::Read, 0, u64::from(n));
        assert!(
            super::region_lane_private(&[write, disjoint_read], [n, 1, 1]),
            "n={n}: uniform byte read at {n} is disjoint from [0, {n})"
        );
    }

    // End-to-end shader lowering check for `n = 33` and `n = 63`:
    // `ds_write_b8(v0, v3, 0)` + `ds_read_u8(v4, 0, n - 1)` inside `!all` must stay Wave64,
    // while `off = n` recovers Wave32.
    for n in [33u32, 63] {
        let mut alias_inner = vec![v_mov_k(2, 0), v_mov_k(3, 7)];
        alias_inner.extend(ds_write_b8(0, 3, 0));
        alias_inner.extend(ds_read_u8(4, 2, (n - 1) as u16));
        alias_inner.extend(store_uav(4));
        let alias_body = if_v0_lt_s0(&alias_inner);
        assert_eq!(
            run_analyze(&alias_body, [n, 1, 1], 1),
            Err(super::Refusal::ReadWriteOverlap),
            "n={n}: end-to-end analysis must refuse cross-lane byte alias"
        );
        assert_eq!(lowered_wave(&alias_body, [n, 1, 1], 1), 64);

        let mut disjoint_inner = vec![v_mov_k(2, 0), v_mov_k(3, 7)];
        disjoint_inner.extend(ds_write_b8(0, 3, 0));
        disjoint_inner.extend(ds_read_u8(4, 2, n as u16));
        disjoint_inner.extend(store_uav(4));
        let disjoint_body = if_v0_lt_s0(&disjoint_inner);
        assert!(
            run_analyze(&disjoint_body, [n, 1, 1], 1).is_ok(),
            "n={n}: disjoint byte read at {n} should be accepted"
        );
        assert_eq!(lowered_wave(&disjoint_body, [n, 1, 1], 1), 32);
    }
}

#[test]
fn exhaustive_byte_access_oracle_has_zero_false_accepts() {
    let mut total = 0usize;
    let mut false_accepts = 0usize;
    let mut sharing_cases = 0usize;
    for n in 32u64..=65 {
        for stride in [1u64, 2, 4] {
            for initial in 0u64..4 {
                for r in 0u64..=(n * stride + 4) {
                    total += 1;
                    let write = super::Access {
                        kind: super::Kind::Write,
                        width: 1,
                        expr: Some(super::ResolvedAddr {
                            uniforms: Vec::new(),
                            uniform_tz: 32,
                            tid: [stride, 0, 0],
                            console_lane: 0,
                            off: initial,
                        }),
                        uniform_data: false,
                    };
                    let read = super::Access {
                        kind: super::Kind::Read,
                        width: 1,
                        expr: Some(super::ResolvedAddr {
                            uniforms: Vec::new(),
                            uniform_tz: 32,
                            tid: [0, 0, 0],
                            console_lane: 0,
                            off: r,
                        }),
                        uniform_data: false,
                    };
                    let shares = (0..n).any(|tid| initial + stride * tid == r);
                    if shares {
                        sharing_cases += 1;
                    }
                    let accepted = super::region_lane_private(&[write, read], [n as u32, 1, 1]);
                    if shares && accepted {
                        false_accepts += 1;
                    }
                }
            }
        }
    }
    assert_eq!(total, 48_212);
    assert!(sharing_cases > 0);
    assert_eq!(false_accepts, 0);
}

#[test]
fn unordered_lds_accesses_are_ignored_in_analyze() {
    // An overlapping read+write in a `!all` region is refused when ordered,
    // and accepted without extra meetings when marked unordered by `LdsOrder`.
    let mut inner = Vec::new();
    inner.push(v_mov_k(2, 0));
    inner.push(v_mov_k(3, 7));
    inner.extend(ds_write_b32(2, 3, 0));
    inner.extend(ds_read_b32(4, 2, 0));
    inner.extend(store_uav(4));
    let body = if_v0_lt_s0(&inner);
    let native = make_cs(&body, [64, 1, 1], 1, 16);
    let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
    let st = structure::structure(&p).expect("structure");
    let res = resource::track(&p, &native.layout, native.stage, Some(&st)).expect("track");
    let io = io::raise(&p, &native).expect("io::raise");
    let StageIo::Cs(cs) = native.io else {
        unreachable!();
    };
    let all = lower::all_lane_blocks(&st).expect("all_lane_blocks");

    assert_eq!(
        super::analyze(&p, &st, &io, &res, cs, &all, &HashSet::new()),
        Err(super::Refusal::ReadWriteOverlap)
    );

    let mut unordered = HashSet::new();
    for (b, block) in p.blocks.iter().enumerate() {
        if all[b] {
            continue;
        }
        for (k, inst) in block.insts.iter().enumerate() {
            if matches!(inst.fields, crate::gfx10::Fields::Ds { .. }) {
                unordered.insert((b, k));
            }
        }
    }
    let meet = super::analyze(&p, &st, &io, &res, cs, &all, &unordered)
        .expect("unordered accesses should not refuse or force meetings");
    assert!(meet.iter().all(|&(a, b)| !a && !b));
}

#[test]
fn refinement_a_refuses_uniform_address_write_with_lane_varying_data() {
    // 1. Acyclic `!all` region with uniform address `[0]` written with lane-varying `v0`
    //    and disjoint read at `[16]` MUST be refused (Wave 0 & Wave 1 race writing different values).
    let mut inner = vec![v_mov_k(2, 0)];
    inner.extend(ds_write_b32(2, 0, 0)); // data = v0 (tid.x, lane-varying)
    inner.extend(ds_read_b32(4, 2, 16)); // disjoint [16, 20)
    inner.extend(store_uav(4));
    let body = if_v0_lt_s0(&inner);
    assert_eq!(
        run_analyze(&body, [64, 1, 1], 1),
        Err(super::Refusal::ReadWriteOverlap)
    );
    assert_eq!(lowered_wave(&body, [64, 1, 1], 1), 64);

    // 2. Dual write `ds_write2_b32` with uniform data0 (`v3=1`) and lane-varying data1 (`v0`)
    //    + disjoint read at `[16]` MUST also be refused.
    let mut dual_bad = vec![v_mov_k(2, 0), v_mov_k(3, 1)];
    dual_bad.extend(ds_write2_b32(2, 3, 0, 0, 1));
    dual_bad.extend(ds_read_b32(4, 2, 16));
    dual_bad.extend(store_uav(4));
    let dual_body = if_v0_lt_s0(&dual_bad);
    assert_eq!(
        run_analyze(&dual_body, [64, 1, 1], 1),
        Err(super::Refusal::ReadWriteOverlap)
    );
    assert_eq!(lowered_wave(&dual_body, [64, 1, 1], 1), 64);

    // 3. Positive control: uniform user SGPR data (`v3 = s1`) at `[0]` + disjoint read at `[16]`
    //    is accepted by Refinement A and recovers Wave32.
    let mut uniform_ok = vec![v_mov_k(2, 0), v_mov_s(3, 1)];
    uniform_ok.extend(ds_write_b32(2, 3, 0));
    uniform_ok.extend(ds_read_b32(4, 2, 16));
    uniform_ok.extend(store_uav(4));
    let ok_body = if_v0_lt_s0(&uniform_ok);
    assert!(run_analyze(&ok_body, [64, 1, 1], 1).is_ok());
    assert_eq!(lowered_wave(&ok_body, [64, 1, 1], 1), 32);
}

#[test]
fn unproven_write_only_regions_refused_by_default_and_allowed_only_with_opt_in() {
    // (a) Unresolved dynamic WAW (`v9` uninitialized -> `expr == None`) across two writes in `!all`.
    let mut dyn_waw = vec![v_mov_k(3, 1), v_mov_k(4, 2)];
    dyn_waw.extend(ds_write_b32(9, 3, 0));
    dyn_waw.extend(ds_write_b32(9, 4, 0));
    dyn_waw.extend(store_uav(3));
    let dyn_waw_body = if_v0_lt_s0(&dyn_waw);
    with_write_only_ok(32, false, || {
        assert_eq!(
            run_analyze(&dyn_waw_body, [64, 1, 1], 1),
            Err(super::Refusal::UnprovenWrite)
        );
        assert_eq!(lowered_wave(&dyn_waw_body, [64, 1, 1], 1), 64);
    });
    with_write_only_ok(32, true, || {
        assert!(run_analyze(&dyn_waw_body, [64, 1, 1], 1).is_ok());
        assert_eq!(lowered_wave(&dyn_waw_body, [64, 1, 1], 1), 32);
    });
    with_write_only_ok(64, true, || {
        assert_eq!(
            run_analyze(&dyn_waw_body, [64, 1, 1], 1),
            Err(super::Refusal::UnprovenWrite)
        );
    });

    // (b) Unresolved dynamic cyclic write inside a `!all` loop (`expr == None`).
    let mut cyc_body = vec![
        v_mov_k(2, 0),
        v_mov_k(3, 7),
        0x7D88_0000, // v_cmp_gt_u32 vcc, s0, v0
        0xBE8C_246A, // s_and_saveexec_b64 s[12:13], vcc
        0xBF88_0005, // s_cbranch_execz -> restore
        v_add_nc_sv(2, 132, 2),
        ds_write_b32(9, 3, 0)[0],
        ds_write_b32(9, 3, 0)[1],
        0x7D88_0401, // v_cmp_gt_u32 vcc, s1, v2
        0xBF87_FFFA, // s_cbranch_vccnz loop (-6 words)
        0xBEFE_040C, // s_mov_b64 exec, s[12:13]
    ];
    cyc_body.extend(store_uav(3));
    with_write_only_ok(32, false, || {
        assert_eq!(
            run_analyze(&cyc_body, [64, 1, 1], 1),
            Err(super::Refusal::CyclicSharedWrite)
        );
        assert_eq!(lowered_wave(&cyc_body, [64, 1, 1], 1), 64);
    });
    with_write_only_ok(32, true, || {
        assert!(run_analyze(&cyc_body, [64, 1, 1], 1).is_ok());
        assert_eq!(lowered_wave(&cyc_body, [64, 1, 1], 1), 32);
    });

    // (c) Overlapping stride-1 `ds_write_b32 [tid], 1` (stride 1 < width 4).
    let mut stride1 = vec![v_mov_k(3, 1)];
    stride1.extend(ds_write_b32(0, 3, 0));
    stride1.extend(store_uav(3));
    let stride1_body = if_v0_lt_s0(&stride1);
    with_write_only_ok(32, false, || {
        assert_eq!(
            run_analyze(&stride1_body, [64, 1, 1], 1),
            Err(super::Refusal::UnprovenWrite)
        );
        assert_eq!(lowered_wave(&stride1_body, [64, 1, 1], 1), 64);
    });
    with_write_only_ok(32, true, || {
        assert!(run_analyze(&stride1_body, [64, 1, 1], 1).is_ok());
        assert_eq!(lowered_wave(&stride1_body, [64, 1, 1], 1), 32);
    });

    // (d) Single uniform-address write with lane-varying data (`ds_write_b32 [0], v0`).
    let mut uniform_lane_data = vec![v_mov_k(2, 0)];
    uniform_lane_data.extend(ds_write_b32(2, 0, 0));
    uniform_lane_data.extend(store_uav(0));
    let uld_body = if_v0_lt_s0(&uniform_lane_data);
    with_write_only_ok(32, false, || {
        assert_eq!(
            run_analyze(&uld_body, [64, 1, 1], 1),
            Err(super::Refusal::UnprovenWrite)
        );
        assert_eq!(lowered_wave(&uld_body, [64, 1, 1], 1), 64);
    });
    with_write_only_ok(32, true, || {
        assert!(run_analyze(&uld_body, [64, 1, 1], 1).is_ok());
        assert_eq!(lowered_wave(&uld_body, [64, 1, 1], 1), 32);
    });
}

#[test]
fn shared_dag_eval_val_stays_linear_time() {
    // VOP3 v_add3_u32 (op 0x36d): vdst = s0 + s1 + s2.
    let v_add3 = |vdst: u8, s0: u8, s1: u8, s2: u8| -> [u32; 2] {
        [
            (0xD4u32 << 24) | (0x36Du32 << 16) | u32::from(vdst),
            ((256 + u32::from(s2)) << 18)
                | ((256 + u32::from(s1)) << 9)
                | (256 + u32::from(s0)),
        ]
    };

    // 40-step shared DAG of v_add_nc_u32(v2, v2) (2^40 calls without memoization).
    let mut add2_inner = vec![v_mov_k(2, 0), v_mov_k(3, 5)];
    for _ in 0..40 {
        add2_inner.push(v_add_nc_vv(2, 2, 2));
    }
    add2_inner.extend(ds_write_b32(2, 3, 0));
    add2_inner.extend(ds_read_b32(4, 2, 4));
    add2_inner.extend(store_uav(4));
    let add2_body = if_v0_lt_s0(&add2_inner);
    let t0 = std::time::Instant::now();
    assert!(run_analyze(&add2_body, [64, 1, 1], 1).is_ok());
    assert!(
        t0.elapsed().as_secs() < 2,
        "40-step shared add2 DAG should evaluate in O(N) time, took {:?}",
        t0.elapsed()
    );

    // 32-step shared DAG of v_add3_u32(v2, v2, v2) (3^32 calls without memoization).
    let mut add3_inner = vec![v_mov_k(2, 0), v_mov_k(3, 5)];
    for _ in 0..32 {
        add3_inner.extend(v_add3(2, 2, 2, 2));
    }
    add3_inner.extend(ds_write_b32(2, 3, 0));
    add3_inner.extend(ds_read_b32(4, 2, 4));
    add3_inner.extend(store_uav(4));
    let add3_body = if_v0_lt_s0(&add3_inner);
    let t1 = std::time::Instant::now();
    assert!(run_analyze(&add3_body, [64, 1, 1], 1).is_ok());
    assert!(
        t1.elapsed().as_secs() < 2,
        "32-step shared add3 DAG should evaluate in O(N) time, took {:?}",
        t1.elapsed()
    );
}
