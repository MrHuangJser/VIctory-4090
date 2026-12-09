//! Regression tests for `VICTORY_NAN_SCRUB` on `image_store`: float texture
//! stores must still scrub `NaN`/`±Inf` to `0.0`, while integer / bit-packed
//! stores (such as `R9G9B9E5_SHAREDEXP` packed into `R32_UINT` UAVs via
//! `v_or3_b32` / bitwise ops) must preserve all 32-bit patterns bit-exact,
//! including `E5 == 15, B9 >= 480` (`0x7F80_0000..=0x7FFF_FFFF`) and
//! `E5 == 31, B9 >= 480` (`0xFF80_0000..=0xFFFF_FFFF`).

use super::host::{Dispatch, Host, Root, View};
use super::intersect_tests::build_compute_shader;
use super::lower::TEST_NAN_SCRUB;
use crate::native::{
    ComputeIo, HwStage, NativeProgram, ResourceType, RootParam, RootType, StageIo, UsedResource,
};

fn with_nan_scrub<T>(on: bool, f: impl FnOnce() -> T) -> T {
    struct Reset(Option<bool>);
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_NAN_SCRUB.set(self.0);
        }
    }
    let prev = TEST_NAN_SCRUB.replace(Some(on));
    let _guard = Reset(prev);
    f()
}

/// Patterns that cover every IEEE-754 special class when stored as raw u32 bits
/// into an `R32_UINT` UAV (e.g. bit-packed `R9G9B9E5_SHAREDEXP` values).
const PACKED_U32_PATTERNS: [u32; 12] = [
    0x0000_0001, // E5=0 subnormal (min positive)
    0x007F_FFFF, // E5=0 subnormal (max)
    0x7F7F_FFFF, // E5=15, B9=479 (max finite f32)
    0x7F80_0000, // E5=15, B9=480 (+Inf bit pattern)
    0x7F80_0001, // E5=15, B9=480, R9=1 (+sNaN bit pattern)
    0x7FC0_0001, // E5=15, B9=496, R9=1 (+qNaN bit pattern)
    0x7FFF_FFFF, // E5=15, R9=G9=B9=511 (+qNaN max)
    0x8000_0000, // E5=16, R9=G9=B9=0 (-0.0 bit pattern)
    0x8000_0001, // E5=16, R9=1 (-subnormal)
    0xFF80_0000, // E5=31, B9=480 (-Inf bit pattern)
    0xFF80_0001, // E5=31, B9=480, R9=1 (-sNaN bit pattern)
    0xFFFF_FFFF, // E5=31, R9=G9=B9=511 (-qNaN / u32::MAX sentinel)
];

/// Compute shader that constructs packed 32-bit integers via `v_or_b32` (as
/// `R9G9B9E5_SHAREDEXP` packers do with `v_or3_b32`), broadcasts across
/// `v[4:7]`, and writes each texel with `image_store dmask:0xf` to an
/// `R32_UINT` 2D UAV.
fn packed_uint_store_program() -> NativeProgram {
    let mut words = vec![
        0xBE81_0380, // s_mov_b32 s1, 0
        0xF40C_0400,
        0xFA00_0000, // s_load_dwordx8 s[16:23], s[0:1], 0: 2D R32_UINT UAV
        0xBF8C_C07F, // s_waitcnt lgkmcnt(0)
        0x7E02_0280, // v_mov_b32 v1, 0 (y = 0)
        0x7E10_0280, // v_mov_b32 v8, 0
    ];
    for (i, &pat) in PACKED_U32_PATTERNS.iter().enumerate() {
        // v0 = x = i
        words.extend([0x7E00_02FF, i as u32]);
        // v4 = v_or_b32(lit(pat), v8) — VOP2 op 0x1c (v_or_b32):
        // encoding: 0 | op(0x1c)<<25 | vdst(4)<<17 | vsrc1(8)<<9 | src0(0xff)
        words.extend([(0x1Cu32 << 25) | (4 << 17) | (8 << 9) | 0xFF, pat]);
        words.push(0x7E0A_0304); // v_mov_b32 v5, v4
        words.push(0x7E0C_0304); // v_mov_b32 v6, v4
        words.push(0x7E0E_0304); // v_mov_b32 v7, v4
        // image_store v[4:7], v[0:1], s[16:23] dmask:0xf dim:2D unorm
        words.extend([0xF020_1F08, 0x0004_0400]);
    }
    words.push(0xBF81_0000); // s_endpgm
    NativeProgram {
        stage: HwStage::Cs,
        wave64: false,
        vgprs: 16,
        layout: vec![RootParam {
            root: RootType::Table,
            table_offset_dwords: 0,
            sgprs: 1,
            base_register: 0,
            user_data: 0,
            slot: 0,
        }],
        used: vec![UsedResource {
            kind: ResourceType::Uav,
            root: RootType::Table,
            table_offset_dwords: 0,
            lower_bound: 0,
            stride: 0,
            dwords: 8,
            user_data: 0,
            slot: 0,
        }],
        io: StageIo::Cs(ComputeIo {
            rsrc2: 2 << 1,
            threads: [1, 1, 1],
        }),
        code: words.into_iter().flat_map(u32::to_le_bytes).collect(),
    }
}

/// Compute shader that produces a real float `NaN` (`0.0 / 0.0` via
/// `v_rcp_f32(0.0) * 0.0` with `v_mul_f32`), `+Inf` (`v_rcp_f32(0.0)`),
/// `-Inf` (`-v_rcp_f32(0.0)`), and a finite float (`2.5`), then writes them
/// via `image_store dmask:0xf` to an `RGBA32F` 2D UAV.
fn float_nan_store_program() -> NativeProgram {
    let words = vec![
        0xBE81_0380, // s_mov_b32 s1, 0
        0xF40C_0400,
        0xFA00_0000, // s_load_dwordx8 s[16:23], s[0:1], 0: 2D RGBA32F UAV
        0xBF8C_C07F, // s_waitcnt lgkmcnt(0)
        0x7E00_0280, // v_mov_b32 v0, 0 (x = 0)
        0x7E02_0280, // v_mov_b32 v1, 0 (y = 0)
        0x7E10_0280, // v_mov_b32 v8, 0.0
        // v5 = v_rcp_f32(v8) = +Inf (VOP1 op 0x2a: 0x7E00_0000 | vdst<<17 | op<<9 | src0)
        0x7E00_0000 | (5 << 17) | (0x2A << 9) | (256 + 8),
        // v4 = v_mul_f32(v8, v5) = 0.0 * +Inf = NaN (VOP2 op 0x05)
        (0x05u32 << 25) | (4 << 17) | (5 << 9) | (256 + 8),
        // v6 = v_sub_f32(v8, v5) = 0.0 - +Inf = -Inf (VOP2 op 0x04)
        (0x04u32 << 25) | (6 << 17) | (5 << 9) | (256 + 8),
        // v7 = v_add_f32(2.5, v8) = 2.5 (VOP2 op 0x03)
        (0x03u32 << 25) | (7 << 17) | (8 << 9) | 0xFF,
        2.5f32.to_bits(),
        // image_store v[4:7], v[0:1], s[16:23] dmask:0xf dim:2D unorm
        0xF020_1F08,
        0x0004_0400,
        0xBF81_0000, // s_endpgm
    ];
    NativeProgram {
        stage: HwStage::Cs,
        wave64: false,
        vgprs: 16,
        layout: vec![RootParam {
            root: RootType::Table,
            table_offset_dwords: 0,
            sgprs: 1,
            base_register: 0,
            user_data: 0,
            slot: 0,
        }],
        used: vec![UsedResource {
            kind: ResourceType::Uav,
            root: RootType::Table,
            table_offset_dwords: 0,
            lower_bound: 0,
            stride: 0,
            dwords: 8,
            user_data: 0,
            slot: 0,
        }],
        io: StageIo::Cs(ComputeIo {
            rsrc2: 2 << 1,
            threads: [1, 1, 1],
        }),
        code: words.into_iter().flat_map(u32::to_le_bytes).collect(),
    }
}

#[test]
fn packed_uint_image_store_preserves_r9g9b9e5_bits_under_nan_scrub() {
    let prog = packed_uint_store_program();
    let without_scrub = with_nan_scrub(false, || build_compute_shader(&prog)).unwrap().0;
    let with_scrub = with_nan_scrub(true, || build_compute_shader(&prog)).unwrap().0;

    for (name, warp) in [("WARP", true), ("hardware", false)] {
        let Ok(host) = Host::new(warp) else {
            eprintln!("no SM 6.6 {name} device; skipped");
            continue;
        };
        for (mode, shader) in [("scrub=off", &without_scrub), ("scrub=on", &with_scrub)] {
            let (root, pso) = host.compute_pipeline(shader).unwrap();
            let out = host
                .dispatch(
                    &root,
                    &pso,
                    &Dispatch {
                        roots: vec![(
                            0,
                            Root::Constants(vec![0; shader.user_data_dwords() as usize]),
                        )],
                        views: &[View::UintTextureUav(PACKED_U32_PATTERNS.len() as u32, 1)],
                        samplers: &[],
                        groups: [1, 1, 1],
                    },
                )
                .unwrap();
            let got = &out[0];
            for (i, &want) in PACKED_U32_PATTERNS.iter().enumerate() {
                assert_eq!(
                    got[i], want,
                    "{name} {mode} texel {i}: expected {want:#010x}, got {:#010x}",
                    got[i]
                );
            }
        }
    }
}

/// Join-block `Phi` merging a float branch with a packed-integer (`v_or_b32`)
/// branch feeding one `image_store`: the packed-integer branch must never be
/// scrubbed even when the store is sunk past the branch join.
#[test]
fn phi_merged_packed_uint_image_store_preserves_bits_under_nan_scrub() {
    // s2 = 0 (always false for s_cmp_eq_u32 s2, 1), so the shader takes the
    // packed-integer branch and merges into the join block's `image_store`.
    let words = vec![
        0xBE81_0380, // s_mov_b32 s1, 0
        0xF40C_0400,
        0xFA00_0000, // s_load_dwordx8 s[16:23], s[0:1], 0
        0xBF8C_C07F, // s_waitcnt lgkmcnt(0)
        0x7E00_0280, // v_mov_b32 v0, 0
        0x7E02_0280, // v_mov_b32 v1, 0
        0x7E10_0280, // v_mov_b32 v8, 0
        0xBE82_0380, // s_mov_b32 s2, 0
        0xBF00_8102, // s_cmp_eq_u32 s2, 1 (SCC = 0)
        0xBF84_0005, // s_cbranch_scc0 +5 dwords -> int branch
        // Float branch (skipped at runtime, present in CFG -> creates Phi):
        // v4 = v_add_f32(1.0, v8)
        (0x03u32 << 25) | (4 << 17) | (8 << 9) | 242,
        0x7E0A_0304, // v_mov_b32 v5, v4
        0x7E0C_0304, // v_mov_b32 v6, v4
        0x7E0E_0304, // v_mov_b32 v7, v4
        0xBF82_0005, // s_branch +5 dwords -> join
        // Int branch: v4 = v_or_b32(0x7F80_0001, v8) (R9G9B9E5 E5=15, B9=480, R9=1)
        (0x1Cu32 << 25) | (4 << 17) | (8 << 9) | 0xFF,
        0x7F80_0001,
        0x7E0A_0304, // v_mov_b32 v5, v4
        0x7E0C_0304, // v_mov_b32 v6, v4
        0x7E0E_0304, // v_mov_b32 v7, v4
        // Join block: image_store v[4:7], v[0:1], s[16:23] dmask:0xf dim:2D unorm
        0xF020_1F08,
        0x0004_0400,
        0xBF81_0000, // s_endpgm
    ];
    let prog = NativeProgram {
        stage: HwStage::Cs,
        wave64: false,
        vgprs: 16,
        layout: vec![RootParam {
            root: RootType::Table,
            table_offset_dwords: 0,
            sgprs: 1,
            base_register: 0,
            user_data: 0,
            slot: 0,
        }],
        used: vec![UsedResource {
            kind: ResourceType::Uav,
            root: RootType::Table,
            table_offset_dwords: 0,
            lower_bound: 0,
            stride: 0,
            dwords: 8,
            user_data: 0,
            slot: 0,
        }],
        io: StageIo::Cs(ComputeIo {
            rsrc2: 2 << 1,
            threads: [1, 1, 1],
        }),
        code: words.into_iter().flat_map(u32::to_le_bytes).collect(),
    };
    let shader = with_nan_scrub(true, || build_compute_shader(&prog)).unwrap().0;
    for (name, warp) in [("WARP", true), ("hardware", false)] {
        let Ok(host) = Host::new(warp) else {
            eprintln!("no SM 6.6 {name} device; skipped");
            continue;
        };
        let (root, pso) = host.compute_pipeline(&shader).unwrap();
        let out = host
            .dispatch(
                &root,
                &pso,
                &Dispatch {
                    roots: vec![(
                        0,
                        Root::Constants(vec![0; shader.user_data_dwords() as usize]),
                    )],
                    views: &[View::UintTextureUav(1, 1)],
                    samplers: &[],
                    groups: [1, 1, 1],
                },
            )
            .unwrap();
        assert_eq!(
            out[0][0], 0x7F80_0001,
            "{name}: join-phi packed u32 corrupted to {:#010x}",
            out[0][0]
        );
    }
}

#[test]
fn float_image_store_still_scrubs_nan_and_inf() {
    let prog = float_nan_store_program();
    let shader = with_nan_scrub(true, || build_compute_shader(&prog)).unwrap().0;
    for (name, warp) in [("WARP", true), ("hardware", false)] {
        let Ok(host) = Host::new(warp) else {
            eprintln!("no SM 6.6 {name} device; skipped");
            continue;
        };
        let (root, pso) = host.compute_pipeline(&shader).unwrap();
        let out = host
            .dispatch(
                &root,
                &pso,
                &Dispatch {
                    roots: vec![(
                        0,
                        Root::Constants(vec![0; shader.user_data_dwords() as usize]),
                    )],
                    views: &[View::TextureUav(1, 1)],
                    samplers: &[],
                    groups: [1, 1, 1],
                },
            )
            .unwrap();
        let got: Vec<f32> = out[0].iter().take(4).copied().map(f32::from_bits).collect();
        assert_eq!(got, [0.0, 0.0, 0.0, 2.5], "{name}: float NaN/±Inf not scrubbed: {got:?}");
    }
}
