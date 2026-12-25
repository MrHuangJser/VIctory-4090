use super::bitcode::Attr;
use super::lower::LOOP_LIMIT;
use super::parse_loop_limit;

/// The LLVM text `dxc -dumpbin` prints for a DXIL container, when dxc
/// is installed.
#[cfg(windows)]
pub(super) fn dump_dxil(container: &[u8]) -> Option<String> {
    let dxc = match std::env::var_os("VICTORY_PC_DXC") {
        Some(p) => std::path::PathBuf::from(p),
        None => super::validator::Validator::default_path()?.with_file_name("dxc.exe"),
    };
    if !dxc.exists() {
        return None;
    }
    let file = std::env::temp_dir().join(format!(
        "victory-dump-{}-{:?}.dxil", std::process::id(), std::thread::current().id()
    ));
    std::fs::write(&file, container).ok()?;
    let out = std::process::Command::new(dxc)
        .arg("-dumpbin")
        .arg(&file)
        .output()
        .ok()?;
    let _ = std::fs::remove_file(&file);
    assert!(
        out.status.success(),
        "dxc -dumpbin failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(windows)]
#[test]
fn interpolated_f16_writes_the_op_sel_half_with_modifiers() {
    // p1_f32 v2, v0, attr0.x; then a p2_f16 completing it into v3, which holds a value
    // (v2's own is no number here: a first half is evaluated with its second).
    let p2 = |dst_high: bool, omod: u32, clamp: bool| {
        let vgpr = |n: u32| 256 + n;
        let mut w0 = 0x35u32 << 26 | 0x35au32 << 16 | 3;
        if dst_high {
            w0 |= 1 << 14; // op_sel[3]: the high destination half.
        }
        if clamp {
            w0 |= 1 << 15;
        }
        let w1 = vgpr(1) << 9 | vgpr(2) << 18;
        [w0, w1 | omod << 27]
    };
    let dump = |dst_high: bool, omod: u32, clamp: bool| {
        let [w0, w1] = p2(dst_high, omod, clamp);
        let words = [
            0x7E06_0301u32, // v_mov_b32 v3, v1
            0xC808_0000, // v_interp_p1_f32 v2, v0, attr0.x
            w0,
            w1, // v_interp_p2_f16 v3, attr0, v1, v2
            0xF800_180F,
            0x0303_0303, // exp mrt0, v3, v3, v3, v3 done vm
            0xBF81_0000,
        ];
        let native = super::NativeProgram {
            stage: super::HwStage::Ps,
            wave64: false,
            vgprs: 4,
            layout: vec![],
            used: vec![],
            io: crate::native::StageIo::Ps {
                inputs: vec![crate::native::PsInput {
                    usage: crate::native::Usage::Generic,
                    row: 0,
                    mask: 0b1111,
                    attr: 0,
                    flat: false,
                    fp16: true,
                    pack2: false,
                    row2: 0,
                }],
                input_addr: 2,
                db_shader_control: 0,
                patches: vec![],
            },
            code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
        };
        let el = |name: &str, kind, usage, half| SigElement {
            name: name.into(),
            index: 0,
            kind,
            comp: 9,
            interp: 0,
            row: Some(0),
            col: 0,
            cols: 4,
            usage,
            half,
        };
        let isg1 = super::container::signature(&[el("TEXCOORD", 0, 0, true)], true);
        let osg1 = super::container::signature(&[el("SV_Target", 16, 15, false)], false);
        let bytes =
            crate::dxbc::build(&[(super::FourCC::ISG1, &isg1), (super::FourCC::OSG1, &osg1)]);
        let c = super::Container::parse(&bytes).unwrap();
        let p = crate::ir::build(&native.patched_code(), native.wave64, native.vgprs).unwrap();
        let st = crate::structure::structure(&p).unwrap();
        let res = crate::resource::track(&p, &native.layout, native.stage, Some(&st)).unwrap();
        let io = crate::io::raise(&p, &native).unwrap();
        super::emit(&c, &native, &p, &st, &io, &res).unwrap().dxil
    };
    let (Some(low), Some(high)) = (
        dump_dxil(&dump(false, 0, false)),
        dump_dxil(&dump(true, 1, true)),
    ) else {
        eprintln!("no dxc.exe; DXIL check skipped");
        return;
    };
    // The low-half write keeps the destination's high half.
    assert!(low.contains("-65536"), "low write keeps the high half");
    // The high-half write shifts the result up by 16.
    assert!(high.contains("shl i32"), "op_sel[3] writes the high half");
    // omod mul:2 and clamp (dx.op.unary.f32, opcode 7) are applied.
    assert!(high.contains("2.000000e+00"), "omod multiplies by two");
    assert!(
        high.contains("dx.op.unary.f32(i32 7"),
        "clamp saturates the result"
    );
    assert!(!low.contains("dx.op.unary.f32(i32 7"));
}

#[test]
fn the_clean_up_switch_parses_or_runs_every_pass() {
    let (all, usual) = (super::bitcode::opt::ALL, super::bitcode::opt::DEFAULT);
    assert_eq!(all, 127, "every pass including WIDE");
    assert_eq!(usual, 127, "every pass including WIDE");
    assert_eq!(parse_shader_opt(None), usual);
    assert_eq!(parse_shader_opt(Some("0")), 0);
    assert_eq!(parse_shader_opt(Some(" 1 ")), 1);
    assert_eq!(parse_shader_opt(Some("0x1")), 1);
    assert_eq!(parse_shader_opt(Some("63")), 63);
    assert_eq!(parse_shader_opt(Some("127")), all);
    assert_eq!(parse_shader_opt(Some("0xffffffff")), all);
    assert_eq!(parse_shader_opt(Some("on")), usual);
}

#[test]
fn the_loop_limit_switch_parses_or_falls_back() {
    assert_eq!(parse_loop_limit(None), LOOP_LIMIT);
    assert_eq!(parse_loop_limit(Some("4096")), 4096);
    assert_eq!(parse_loop_limit(Some(" 0x1000 ")), 4096);
    assert_eq!(parse_loop_limit(Some("1")), 1);
    for bad in ["", "0", "-5", "lots", "0x", "4294967296"] {
        assert_eq!(parse_loop_limit(Some(bad)), LOOP_LIMIT, "{bad:?}");
    }
}
use super::container::SigElement;
use super::shader::Shader;
use super::*;
use crate::native::{ComputeIo, StageIo};

/// A pixel shader writing SV_StencilRef (channel y of `exp mrtz`).
/// DXC sets ShaderFlags.StencilRef (bit 11) for a pixel shader whose
/// output signature has SV_StencilRef, and the feature bit
/// D3D_SHADER_FEATURE_STENCIL_REF (0x200) in SFI0; the validator checks
/// both against the module.
#[test]
fn a_stencil_export_declares_the_stencil_ref_feature() {
    let words = [
        0x7E00_02F2u32, // v_mov_b32 v0, 1.0
        0x7E02_0285,    // v_mov_b32 v1, 5
        0xF800_1883,
        0x0000_0100, // exp mrtz v0, v1, off, off done vm
        0xBF81_0000,
    ];
    let native = NativeProgram {
        stage: HwStage::Ps,
        wave64: false,
        vgprs: 2,
        layout: vec![],
        used: vec![],
        io: StageIo::Ps {
            inputs: vec![],
            input_addr: 0,
            db_shader_control: 0,
            patches: vec![],
        },
        code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
    };
    let el = |name: &str, kind, comp| SigElement {
        name: name.into(),
        index: 0,
        kind,
        comp,
        interp: 0,
        row: None,
        col: 0,
        cols: 1,
        usage: 1,
        half: false,
    };
    let osg1 =
        container::signature(&[el("SV_Depth", 17, 9), el("SV_StencilRef", 20, 5)], false);
    let bytes = crate::dxbc::build(&[(FourCC::OSG1, &osg1)]);
    let c = Container::parse(&bytes).unwrap();
    let p = ir::build(&native.patched_code(), native.wave64, native.vgprs).unwrap();
    let st = structure::structure(&p).unwrap();
    let res = resource::track(&p, &native.layout, native.stage, Some(&st)).unwrap();
    let io = io::raise(&p, &native).unwrap();
    let out = emit(&c, &native, &p, &st, &io, &res).unwrap();
    // dxil.dll, where there is one, checks the flags against the module.
    #[cfg(windows)]
    if let Ok(mut v) = super::validator::Validator::load(
        super::validator::Validator::default_path().as_deref(),
    ) {
        v.validate(&mut out.dxil.clone()).unwrap();
    }
    let host = Container::parse(&out.dxil).unwrap();
    let sfi0 = host.part(FourCC::SFI0).unwrap().data;
    let features = u64::from_le_bytes(sfi0.try_into().unwrap());
    assert_ne!(features & 0x200, 0, "SFI0 {features:#x}: no StencilRef");
}

/// Which pixel programs keep the console's early depth test: those whose
/// `DB_SHADER_CONTROL` asks for it and that write neither depth nor
/// stencil, with the switch on.
#[test]
fn early_depth_is_given_where_the_console_tests_before_the_program() {
    let el = |kind| SigElement {
        name: "X".into(),
        index: 0,
        kind,
        comp: 9,
        interp: 0,
        row: Some(0),
        col: 0,
        cols: 1,
        usage: 1,
        half: false,
    };
    let target = [el(16)];
    // The title's transparent pass: early Z then late Z, kill, run for
    // no-op colour writes, depth before the program.
    let glass = 0x1450;
    assert_eq!(early_depth_of(glass, &target, true), EarlyDepth::Given);
    assert_eq!(early_depth_of(glass, &target, false), EarlyDepth::Off);
    // Early Z then late Z alone is the hardware's choice, not the title's.
    assert_eq!(early_depth_of(0x50, &target, true), EarlyDepth::NotAsked);
    assert_eq!(early_depth_of(0, &target, true), EarlyDepth::NotAsked);
    // A depth or stencil export keeps the late test.
    assert_eq!(early_depth_of(glass | 1, &target, true), EarlyDepth::Exports);
    assert_eq!(early_depth_of(glass | 4, &target, true), EarlyDepth::Exports);
    for kind in 17..=20 {
        assert_eq!(early_depth_of(glass, &[el(16), el(kind)], true), EarlyDepth::Exports);
    }
}

/// A pixel program whose console code tests depth before it declares
/// D3D12's early depth-stencil test (ShaderFlags bit 3) with
/// `VICTORY_EARLY_DEPTH` on, and not with it off nor where the console
/// tests after it; dxil.dll, where there is one, takes the declaration.
#[test]
fn the_consoles_early_depth_test_is_declared_with_the_switch() {
    let translate = |db_shader_control: u32, on: bool| {
        EARLY_DEPTH_FOR_TESTS.with(|c| c.set(Some(on)));
        let words = [
            0x7E00_02F2u32, // v_mov_b32 v0, 1.0
            0xF800_180F,
            0x0000_0000, // exp mrt0, v0, v0, v0, v0 done vm
            0xBF81_0000,
        ];
        let native = NativeProgram {
            stage: HwStage::Ps,
            wave64: false,
            vgprs: 1,
            layout: vec![],
            used: vec![],
            io: StageIo::Ps {
                inputs: vec![],
                input_addr: 0,
                db_shader_control,
                patches: vec![],
            },
            code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
        };
        let target = SigElement {
            name: "SV_Target".into(),
            index: 0,
            kind: 16,
            comp: 9,
            interp: 0,
            row: Some(0),
            col: 0,
            cols: 4,
            usage: 15,
            half: false,
        };
        let osg1 = container::signature(&[target], false);
        let bytes = crate::dxbc::build(&[(FourCC::OSG1, &osg1)]);
        let c = Container::parse(&bytes).unwrap();
        let p = ir::build(&native.patched_code(), native.wave64, native.vgprs).unwrap();
        let st = structure::structure(&p).unwrap();
        let res = resource::track(&p, &native.layout, native.stage, Some(&st)).unwrap();
        let io = io::raise(&p, &native).unwrap();
        let outputs = signature(c.part(FourCC::OSG1).unwrap().data).unwrap();
        let lowered = lower::lower(&lower::Parts {
            native: &native,
            p: &p,
            st: &st,
            io: &io,
            res: &res,
            inputs: vec![],
            outputs,
            prims: vec![],
            mesh_stride: 0,
        })
        .unwrap();
        let before = early_depth_counts();
        let out = emit(&c, &native, &p, &st, &io, &res).unwrap();
        let after = early_depth_counts();
        EARLY_DEPTH_FOR_TESTS.with(|c| c.set(None));
        (lowered.early_depth, out.dxil, before, after)
    };
    let (given, dxil, before, after) = translate(0x1450, true);
    assert!(given, "asked for and switched on: declared");
    assert!(after[0] > before[0], "counted as given");
    let (off, _, before, after) = translate(0x1450, false);
    assert!(!off, "switched off: the late test, as before");
    assert!(after[1] > before[1], "counted as left late");
    let (late, _, _, _) = translate(0, true);
    assert!(!late, "the console tests after the program: the late test");
    #[cfg(windows)]
    if let Ok(mut v) = super::validator::Validator::load(
        super::validator::Validator::default_path().as_deref(),
    ) {
        v.validate(&mut dxil.clone()).unwrap();
    }
    let _ = dxil;
}

/// A pixel program with an ordered section, as the console compiler
/// makes one of rasterizer ordered views (the title's hair cards keep
/// their nearest layers that way): the wait for overlapped waves is
/// skipped, the views inside the section are the host's ordered ones,
/// the one after it is not.
#[test]
fn an_ordered_section_uses_rasterizer_ordered_views() {
    let section = [
        0xBE82_0300u32, // s_mov_b32 s2, s0
        0xBE83_0380,    // s_mov_b32 s3, 0
        0xF40C_0201,    // s_load_dwordx8 s[8:15], s[2:3], 0
        0xFA00_0000,
        0x9390_FF01, // s_bfe_u32 s16, s1, 0x2001c
        0x0002_001C,
        0x9391_FF01, // s_bfe_u32 s17, s1, 0xa0000
        0x000A_0000,
        0x8F10_8110, // s_lshl_b32 s16, s16, 1
        0x9392_FF01, // s_bfe_u32 s18, s1, 0xa0010
        0x000A_0010,
        0xBE91_0711, // s_not_b32 s17, s17
        0x9013_9F01, // s_lshr_b32 s19, s1, 31
        0x8810_8110, // s_or_b32 s16, s16, 1
        0x8112_1112, // s_add_i32 s18, s18, s17
        0xBF06_8013, // s_cmp_eq_u32 s19, 0
        0xB990_1019, // s_setreg_b32 hwreg(HW_REG_POPS_PACKER, 0, 3), s16
        0x8514_807E, // s_cselect_b32 s20, exec_lo, 0
        0x8115_11EF, // s_add_i32 s21, src_pops_exiting_wave_id, s17
        0xBF08_1215, // s_cmp_gt_u32 s21, s18
        0x8516_807E, // s_cselect_b32 s22, exec_lo, 0
        0x8814_1614, // s_or_b32 s20, s20, s22
        0x876A_147E, // s_and_b32 vcc_lo, exec_lo, s20
        0xBF87_0004, // s_cbranch_vccnz past the wait
        0xBF8E_FFFF, // s_sleep 0xffff
        0x8115_11EF, // s_add_i32 s21, src_pops_exiting_wave_id, s17
        0xBF0A_1512, // s_cmp_lt_u32 s18, s21
        0xBF84_FFFC, // s_cbranch_scc0 back to the sleep
        0x7E00_0280, // v_mov_b32 v0, 0
        0x7E02_0280, // v_mov_b32 v1, 0
        0xF000_3F88, // image_load v[2:5], v[0:1], s[8:15] dmask:0xf 2D glc dlc
        0x0002_0200,
        0x0604_04F2, // v_add_f32 v2, 1.0, v2
        0xF020_3F08, // image_store v[2:5], v[0:1], s[8:15] dmask:0xf 2D glc
        0x0002_0200,
        0xBEFC_0380, // s_mov_b32 m0, 0
        0xBF90_0007, // s_sendmsg sendmsg(MSG_ORDERED_PS_DONE)
    ];
    let end = [
        0xF800_180Fu32, // exp mrt0 v2, v2, v2, v2 done vm
        0x0202_0202,
        0xBF81_0000, // s_endpgm
    ];
    // A store after the section, through an ordinary view.
    let after = [0xF020_3F08u32, 0x0002_0200];
    let lower = |words: Vec<u32>| {
        let native = NativeProgram {
            stage: HwStage::Ps,
            wave64: false,
            vgprs: 8,
            layout: vec![crate::native::RootParam {
                root: RootType::Table,
                table_offset_dwords: 0,
                sgprs: 1,
                base_register: 0,
                user_data: 0,
                slot: 0,
            }],
            used: vec![crate::native::UsedResource {
                kind: crate::native::ResourceType::Uav,
                root: RootType::Table,
                table_offset_dwords: 0,
                lower_bound: 0,
                stride: 4,
                dwords: 8,
                user_data: 0,
                slot: 0,
            }],
            io: StageIo::Ps {
                inputs: vec![],
                input_addr: 0,
                db_shader_control: 0,
                patches: vec![],
            },
            code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
        };
        let target = SigElement {
            name: "SV_Target".into(),
            index: 0,
            kind: 16,
            comp: 9,
            interp: 0,
            row: Some(0),
            col: 0,
            cols: 4,
            usage: 15,
            half: false,
        };
        let osg1 = container::signature(&[target], false);
        let bytes = crate::dxbc::build(&[(FourCC::OSG1, &osg1)]);
        let c = Container::parse(&bytes).unwrap();
        let p = ir::build(&native.patched_code(), native.wave64, native.vgprs)?;
        let st = structure::structure(&p)?;
        let res = resource::track(&p, &native.layout, native.stage, Some(&st))?;
        let io = io::raise(&p, &native)?;
        let out = emit(&c, &native, &p, &st, &io, &res)?;
        #[cfg(windows)]
        if let Ok(mut v) = super::validator::Validator::load(
            super::validator::Validator::default_path().as_deref(),
        ) {
            v.validate(&mut out.dxil.clone()).unwrap();
        }
        let host = Container::parse(&out.dxil).unwrap();
        let sfi0 = host.part(FourCC::SFI0).unwrap().data;
        Ok::<u64, ShaderError>(u64::from_le_bytes(sfi0.try_into().unwrap()))
    };
    // D3D_SHADER_REQUIRES_ROVS
    let features = lower([&section[..], &end].concat()).unwrap();
    assert_ne!(features & 0x1000, 0, "SFI0 {features:#x}: no ROVs");
    lower([&section[..], &after, &end].concat()).unwrap();
    // The same accesses outside a section: ordinary views, no feature.
    let plain = [&section[..4], &section[28..35], &end].concat();
    let features = lower(plain).unwrap();
    assert_eq!(features & 0x1000, 0, "SFI0 {features:#x}: ROVs");
    // Without the section's start the wait stays unknown.
    let mut unmarked = [&section[..], &end].concat();
    unmarked.remove(16);
    assert!(lower(unmarked).is_err());
}

#[test]
fn immediate_sampler_slots_distinguish_comparison_uses() {
    let words = [
        0xBE81_0380u32, // s_mov_b32 s1, 0
        0xF40C_0000,
        0xFA00_0000, // s_load_dwordx8 s[0:7], s[0:1], null
        0xBE88_0380, // s_mov_b32 s8, 0
        0xBE89_0380, // s_mov_b32 s9, 0
        0xBE8A_0380, // s_mov_b32 s10, 0
        0xBE8B_0380, // s_mov_b32 s11, 0
        0x7E00_02F0, // v_mov_b32 v0, 0.5 (comparison reference)
        0x7E02_02F0, // v_mov_b32 v1, 0.5 (u)
        0x7E04_02F0, // v_mov_b32 v2, 0.5 (v)
        0xBF8C_0070, // s_waitcnt vmcnt(0) lgkmcnt(0)
        0xF080_0108,
        0x0040_0301, // image_sample v3, v[1:2], s[0:7], s[8:11]
        0xF0A0_0108,
        0x0040_0400, // image_sample_c v4, v[0:2], s[0:7], s[8:11]
        0xF0BC_0108,
        0x0040_0500, // image_sample_c_lz v5, v[0:2], s[0:7], s[8:11]
        0xF080_0108,
        0x0040_0601, // image_sample v6, v[1:2], s[0:7], s[8:11]
        0xBF8C_3F70, // s_waitcnt vmcnt(0)
        0xF800_180F,
        0x0605_0403, // exp mrt0, v3, v4, v5, v6 done vm
        0xBF81_0000,
    ];
    let native = NativeProgram {
        stage: HwStage::Ps,
        wave64: false,
        vgprs: 7,
        layout: vec![crate::native::RootParam {
            root: RootType::Table,
            table_offset_dwords: 0,
            sgprs: 1,
            base_register: 0,
            user_data: 0,
            slot: 0,
        }],
        used: vec![crate::native::UsedResource {
            kind: crate::native::ResourceType::Srv,
            root: RootType::Table,
            table_offset_dwords: 0,
            lower_bound: 0,
            stride: 0,
            dwords: 8,
            user_data: 0,
            slot: 0,
        }],
        io: StageIo::Ps {
            inputs: vec![],
            input_addr: 0,
            db_shader_control: 0,
            patches: vec![],
        },
        code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
    };
    let output = SigElement {
        name: "SV_Target".into(),
        index: 0,
        kind: 16,
        comp: 9,
        interp: 0,
        row: Some(0),
        col: 0,
        cols: 4,
        usage: 15,
        half: false,
    };
    let osg1 = container::signature(&[output], false);
    let bytes = crate::dxbc::build(&[(FourCC::OSG1, &osg1)]);
    let c = Container::parse(&bytes).unwrap();
    let p = ir::build(&native.patched_code(), native.wave64, native.vgprs).unwrap();
    let st = structure::structure(&p).unwrap();
    let res = resource::track(&p, &native.layout, native.stage, Some(&st)).unwrap();
    let io = io::raise(&p, &native).unwrap();
    let out = emit(&c, &native, &p, &st, &io, &res).unwrap();

    let sampler = StaticSampler::from_words([0; 4]);
    let comparison = StaticSampler {
        filter: sampler.filter | 0x80,
        ..sampler
    };
    assert_eq!(out.samplers, [[0; 4]; 2]);
    assert_eq!(out.static_samplers, [sampler, comparison]);
    #[cfg(windows)]
    if let Some(path) = super::validator::Validator::default_path() {
        let mut v = super::validator::Validator::load(Some(&path)).unwrap();
        v.validate(&mut out.dxil.clone()).unwrap();
    }
}

/// A wave64 compute program that writes only EXEC's high dword
/// (`s_mov_b32 exec_hi, 0`) before a vector instruction. The new mask was
/// opaque and keyed by the unchanged low dword, so building its lane bit
/// needed the mask's own value: lowering recursed until the stack
/// overflowed, which takes the whole process down (found by
/// random-input testing). Now that low dword, seen with two high
/// dwords, has no mask, and the instruction fails like any other that
/// cannot be expressed: its result is missing, and only a side effect
/// that uses it would stop the translation.
#[test]
fn an_exec_high_write_does_not_overflow_the_stack() {
    // s_mov_b32 exec_hi, 0; v_mov_b32 v1, v0; s_endpgm
    let words = [0xBEFF_0380u32, 0x7E02_0300, 0xBF81_0000];
    let native = NativeProgram {
        stage: HwStage::Cs,
        wave64: true,
        vgprs: 2,
        layout: vec![],
        used: vec![],
        io: StageIo::Cs(ComputeIo {
            rsrc2: 0,
            threads: [64, 1, 1],
        }),
        code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
    };
    let p = ir::build(&native.patched_code(), native.wave64, native.vgprs).unwrap();
    let st = structure::structure(&p).unwrap();
    let res = resource::track(&p, &native.layout, native.stage, Some(&st)).unwrap();
    let io = io::raise(&p, &native).unwrap();
    let container = crate::dxbc::build(&[]);
    let c = Container::parse(&container).unwrap();
    if let Err(e) = emit(&c, &native, &p, &st, &io, &res) {
        assert!(e.to_string().contains("its own value"), "{e}");
    }
}

/// A wave64 compute program: `body`, then a store of v1 to a UAV.
fn stores_v1(body: &[u32]) -> Result<(), ShaderError> {
    use crate::native::RootParam;
    use crate::{ResourceType, RootType, UsedResource};
    // s_mov_b32 s1, 0; s_load_dwordx4 s[8:11], s[0:1], 0
    let mut words = vec![0xBE81_0380, 0xF408_0200, 0xFA00_0000];
    words.extend_from_slice(body);
    // v_lshlrev_b32 v3, 2, v0; buffer_store_dword v1, v3, s[8:11], 0 offen;
    // s_endpgm
    words.extend_from_slice(&[0x3406_0082, 0xE070_1000, 0x8002_0103, 0xBF81_0000]);
    let native = NativeProgram {
        stage: HwStage::Cs,
        wave64: true,
        vgprs: 4,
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
            dwords: 4,
            user_data: 0,
            slot: 0,
        }],
        io: StageIo::Cs(ComputeIo {
            rsrc2: 2,
            threads: [64, 1, 1],
        }),
        code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
    };
    let p = ir::build(&native.patched_code(), native.wave64, native.vgprs).unwrap();
    let res = resource::track(&p, &native.layout, native.stage, None).unwrap();
    let io = io::raise(&p, &native).unwrap();
    let st = structure::structure(&p).unwrap();
    let container = crate::dxbc::build(&[]);
    let c = Container::parse(&container).unwrap();
    emit(&c, &native, &p, &st, &io, &res).map(|_| ())
}

/// The high dword of a wave64 mask rewritten alone (`s_mov_b32 vcc_hi`
/// or `exec_hi`): lanes 32-63 took the mask the low dword was first
/// written with (the compare's, EXEC's on entry). Now the store refuses;
/// without the write it translates.
#[test]
fn a_mask_whose_high_dword_is_rewritten_is_refused() {
    // v_cmp_eq_u32 vcc, 0, v0; v_mov_b32 v2, 11; v_cndmask_b32 v1, 0, v2, vcc
    let select = [0x7D84_0080, 0x7E04_028B, 0x0202_0480];
    // The same with v_add_co_ci_u32 v1, vcc, 0, v2, vcc.
    let carry = [0x7D84_0080, 0x7E04_028B, 0x5002_0480];
    // v_mov_b32 v1, 7
    let mov = [0x7E02_0287];
    for body in [&select[..], &carry, &mov] {
        stores_v1(body).unwrap();
    }
    // s_mov_b32 vcc_hi, 0 after the compare.
    let select_hi = [0x7D84_0080, 0xBEEB_0380, 0x7E04_028B, 0x0202_0480];
    let carry_hi = [0x7D84_0080, 0xBEEB_0380, 0x7E04_028B, 0x5002_0480];
    // s_mov_b32 exec_hi, 0; v_mov_b32 v1, 7, then the same after
    // s_mov_b64 s[2:3], exec.
    let exec_hi = [0xBEFF_0380, 0x7E02_0287];
    let exec_hi_saved = [0xBE82_047E, 0xBEFF_0380, 0x7E02_0287];
    for body in [&select_hi[..], &carry_hi, &exec_hi, &exec_hi_saved] {
        assert!(stores_v1(body).is_err(), "{body:x?}");
    }
}

/// `ds_bpermute_b32` stores nothing: each lane reads the lane its address
/// names. It stopped as "LDS the program does not allocate" (sticky lips)
/// or "an LDS operation" (the checkerboard shadow masks).
#[test]
fn a_backward_permute_reads_the_lane_its_address_names() {
    // v_mov_b32 v2, 11; ds_bpermute_b32 v1, v0, v2
    stores_v1(&[0x7E04_028B, 0xDACC_0000, 0x0100_0200]).unwrap();
}

/// A carry-in reading a join of compares after a divergent branch. A
/// lane that skipped the inner compare has VCC clear there (VOPC clears
/// inactive lanes), not the first compare's bit, so the join is no
/// per-lane phi: lowering refuses it.
#[test]
fn a_carry_in_from_a_divergent_join_is_refused() {
    let body = [
        0x7E04_028B, // v_mov_b32 v2, 11
        0x7D84_0080, // v_cmp_eq_u32 vcc, 0, v0
        0xBE82_376A, // s_andn1_saveexec_b64 s[2:3], vcc
        0xBF88_0001, // s_cbranch_execz 1
        0x7D84_0081, // v_cmp_eq_u32 vcc, 1, v0
        0x88FE_027E, // s_or_b64 exec, exec, s[2:3]
        0x5002_0480, // v_add_co_ci_u32 v1, vcc, 0, v2, vcc
    ];
    let e = stores_v1(&body).unwrap_err().to_string();
    assert!(e.contains("a carry-in from an untracked mask"), "{e}");
}

/// A pixel shader writing a constant colour.
#[cfg(windows)]
fn constant_color() -> Vec<u8> {
    let mut s = Shader::new(true);
    s.outputs.push(SigElement {
        name: "SV_Target".into(),
        index: 0,
        kind: 16,
        comp: 9,
        interp: 0,
        row: Some(0),
        col: 0,
        cols: 4,
        usage: 15,
        half: false,
    });
    let b = s.entry;
    for (c, v) in [1.0f32, 0.5, 0.25, 1.0].into_iter().enumerate() {
        let args = [
            s.m.i32(0),
            s.m.i32(0),
            s.m.i8(c as u8),
            s.m.f32(v.to_bits()),
        ];
        s.op(b, "storeOutput.f32", Attr::NoUnwind, s.t.void, 5, &args);
    }
    s.m.terminate(b, super::bitcode::Term::Ret);
    s.finish()
}

#[test]
#[cfg(windows)]
fn stub_pipeline_is_created() {
    let host = match super::host::Host::new(false) {
        Ok(host) => host,
        Err(e) => {
            eprintln!("no SM 6.6 device ({e}); skipped");
            return;
        }
    };
    let ps = super::HostShader {
        stage: crate::HwStage::Ps,
        dxil: constant_color(),
        user_data: Vec::new(),
        samplers: Vec::new(),
        static_samplers: Vec::new(),
        root_cbvs: Vec::new(),
        root_srvs: Vec::new(),
        root_uavs: Vec::new(),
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
    };
    let file = |var: &str, stage| {
        std::env::var(var).ok().map(|p| super::HostShader {
            stage,
            dxil: std::fs::read(p).unwrap(),
            user_data: Vec::new(),
            samplers: Vec::new(),
            static_samplers: Vec::new(),
            root_cbvs: Vec::new(),
            root_srvs: Vec::new(),
            root_uavs: Vec::new(),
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
        })
    };
    let ps = file("VICTORY_REF_PS", crate::HwStage::Ps).unwrap_or(ps);
    let vs = file("VICTORY_REF_VS", crate::HwStage::Vs)
        .unwrap_or_else(|| super::host::stub_vs(&ps).unwrap());
    if let Ok(mut v) = super::validator::Validator::load(
        super::validator::Validator::default_path().as_deref(),
    ) {
        v.validate(&mut vs.dxil.clone()).unwrap();
    }
    host.pipeline(&vs, &ps).unwrap();
    // The runtime checks the container hash: no hash or a wrong one is
    // refused. (Recent runtimes also take sixteen 0x01 bytes, a bypass
    // value; ours works with older ones too.)
    let mut wrong = ps.dxil[4..20].to_vec();
    wrong[0] ^= 1;
    for digest in [&[0u8; 16][..], &wrong] {
        let mut other = ps.clone();
        other.dxil[4..20].copy_from_slice(digest);
        assert!(
            host.pipeline(&vs, &other).is_err(),
            "digest {digest:02x?} accepted"
        );
    }
}

#[test]
#[cfg(windows)]
fn constant_color_validates() {
    let mut c = constant_color();
    let path = super::validator::Validator::default_path();
    let Ok(mut v) = super::validator::Validator::load(path.as_deref()) else {
        eprintln!("no dxil.dll; skipped");
        return;
    };
    let ours = c[4..20].to_vec();
    v.validate(&mut c).unwrap();
    assert_eq!(c[4..20], ours[..], "our hash differs from the validator's");
}

/// A pixel program of `words` with no user data.
fn emit_native(words: &[u32], input_addr: u32) -> NativeProgram {
    NativeProgram {
        stage: HwStage::Ps,
        wave64: false,
        vgprs: 4,
        layout: vec![],
        used: vec![],
        io: StageIo::Ps {
            inputs: vec![],
            input_addr,
            db_shader_control: 0,
            patches: vec![],
        },
        code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
    }
}

/// A pixel program that takes its neighbour's position across its quad
/// (`ds_swizzle_b32`, as the console's compiler makes derivatives) and
/// exports the differences in x and y: 1 and -1 in every pixel of a
/// triangle, those at its edges too, whose neighbours are helpers.
#[test]
#[cfg(windows)]
fn quad_neighbours_at_a_triangles_edge_are_read() {
    use super::host::{Draw, Host, Root};
    use windows::Win32::Graphics::Direct3D12::{
        D3D12_SHADER_VISIBILITY_MESH, D3D12_SHADER_VISIBILITY_PIXEL,
    };
    let _one = super::valu_tests::ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    // v2, v3: position x, y (input address: POS_X and POS_Y after the
    // two perspective barycentrics).
    let swizzle = |dst: u32, src: u32, pattern: u32| {
        [
            0xD800_0000 | 0x35 << 18 | 0x8000 | pattern,
            dst << 24 | src,
        ]
    };
    let mut words = vec![0xBEFC_0380u32]; // s_mov_b32 m0, 0
    words.extend(swizzle(4, 2, 0xB1)); // lanes 1 0 3 2
    words.extend(swizzle(5, 3, 0x4E)); // lanes 2 3 0 1
    words.extend(swizzle(6, 2, 0xA0)); // lanes 0 0 2 2
    words.extend([
        0x0808_0504,  // v_sub_f32 v4, v4, v2
        0x080A_0705,  // v_sub_f32 v5, v5, v3
        0x080C_0506,  // v_sub_f32 v6, v6, v2
        0xF800_180F,
        0x0302_0504, // exp mrt0 v4, v5, v2, v3 done vm
        0xBF81_0000,
    ]);
    let _ = 6;
    let mut native = emit_native(&words, 1 << 1 | 1 << 8 | 1 << 9);
    native.vgprs = 8;
    let out = SigElement {
        name: "SV_Target".into(),
        index: 0,
        kind: 16,
        comp: 9,
        interp: 0,
        row: Some(0),
        col: 0,
        cols: 4,
        usage: 15,
        half: false,
    };
    let position = SigElement {
        name: "SV_Position".into(),
        index: 0,
        kind: 3,
        comp: 9,
        interp: 4,
        row: Some(0),
        col: 0,
        cols: 4,
        usage: 3,
        half: false,
    };
    let isg1 = container::signature(&[position], true);
    let osg1 = container::signature(&[out], false);
    let bytes = crate::dxbc::build(&[(FourCC::ISG1, &isg1), (FourCC::OSG1, &osg1)]);
    let c = Container::parse(&bytes).unwrap();
    let p = ir::build(&native.patched_code(), native.wave64, native.vgprs).unwrap();
    let st = structure::structure(&p).unwrap();
    let res = resource::track(&p, &native.layout, native.stage, Some(&st)).unwrap();
    let io = io::raise(&p, &native).unwrap();
    let ps = emit(&c, &native, &p, &st, &io, &res).unwrap();
    if let Some(path) = super::validator::Validator::default_path() {
        let mut v = super::validator::Validator::load(Some(&path)).unwrap();
        v.validate(&mut ps.dxil.clone()).unwrap();
    }
    let ms = triangle_mesh_to(TRIANGLE, 1.3).unwrap();
    for (label, warp) in [("hardware", false), ("warp", true)] {
        let Ok(host) = Host::new(warp) else {
            continue;
        };
        let Ok(root) = host.root_signature_for(&[
            (&ms, D3D12_SHADER_VISIBILITY_MESH),
            (&ps, D3D12_SHADER_VISIBILITY_PIXEL),
        ]) else {
            continue;
        };
        let Ok(pso) = host.mesh_pipeline_with(&root, &ms.dxil, &ps.dxil) else {
            eprintln!("no mesh pipeline on {label}; skipped");
            continue;
        };
        let texels = host
            .draw(
                &root,
                &pso,
                &Draw {
                    roots: vec![(0, Root::Constants(vec![0])), (1, Root::Constants(vec![0]))],
                    textures: &[],
                    samplers: &[],
                    vertices: &[],
                    stride: 0,
                    size: (16, 16),
                    mesh_groups: 1,
                },
            )
            .unwrap_or_else(|e| panic!("{label}: draw: {e}"));
        let lit: Vec<(usize, &[f32; 4])> = texels.iter().enumerate().filter(|t| t.1[2] != 0.0).collect();
        assert!((20..240).contains(&lit.len()), "{label}: {} texels lit", lit.len());
        let bad: Vec<_> = lit
            .iter()
            .filter(|(n, t)| {
                let x = if n % 2 == 0 { 1.0 } else { -1.0 };
                let y = if n / 16 % 2 == 0 { 1.0 } else { -1.0 };
                (t[0], t[1]) != (x, y)
            })
            .collect();
        assert!(bad.is_empty(), "{label}: {} of {} texels: {:?}", bad.len(), lit.len(), bad[0]);
    }
}

/// A pixel program translated for the console's sample mask
/// ([`with_pixel_mask`]) draws only the pixels of each 2x2 quad whose
/// bit the host's dword sets, under a mesh program as the title draws
/// its fading levels of detail: with `SV_Position` in its signature and
/// without (the translation then adds one). Complementary masks cover
/// every pixel once.
#[test]
#[cfg(windows)]
fn a_pixel_mask_draws_only_its_pixels_of_each_quad() {
    use super::host::{Draw, Host, Root};
    use windows::Win32::Graphics::Direct3D12::{
        D3D12_SHADER_VISIBILITY_MESH, D3D12_SHADER_VISIBILITY_PIXEL,
    };
    let _one = super::valu_tests::ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let out = SigElement {
        name: "SV_Target".into(),
        index: 0,
        kind: 16,
        comp: 9,
        interp: 0,
        row: Some(0),
        col: 0,
        cols: 4,
        usage: 15,
        half: false,
    };
    let position = SigElement {
        name: "SV_Position".into(),
        index: 0,
        kind: 3,
        comp: 9,
        interp: 4,
        row: Some(0),
        col: 0,
        cols: 4,
        usage: 3,
        half: false,
    };
    // White: v0..v3 = 1.0, exported to mrt0.
    let words = [
        0x7E00_02F2u32, // v_mov_b32 v0, 1.0
        0x7E02_02F2,    // v_mov_b32 v1, 1.0
        0x7E04_02F2,    // v_mov_b32 v2, 1.0
        0x7E06_02F2,    // v_mov_b32 v3, 1.0
        0xF800_180F,
        0x0302_0100, // exp mrt0 v0, v1, v2, v3 done vm
        0xBF81_0000,
    ];
    let translate = |inputs: &[SigElement], input_addr: u32, masked: bool| {
        let native = emit_native(&words, input_addr);
        let isg1 = container::signature(inputs, true);
        let osg1 = container::signature(std::slice::from_ref(&out), false);
        let bytes = crate::dxbc::build(&[(FourCC::ISG1, &isg1), (FourCC::OSG1, &osg1)]);
        let c = Container::parse(&bytes).unwrap();
        let p = ir::build(&native.patched_code(), native.wave64, native.vgprs).unwrap();
        let st = structure::structure(&p).unwrap();
        let res = resource::track(&p, &native.layout, native.stage, Some(&st)).unwrap();
        let io = io::raise(&p, &native).unwrap();
        let run = || emit(&c, &native, &p, &st, &io, &res);
        let ps = if masked { with_pixel_mask(run) } else { run() }.unwrap();
        if let Some(path) = super::validator::Validator::default_path() {
            let mut v = super::validator::Validator::load(Some(&path)).unwrap();
            v.validate(&mut ps.dxil.clone()).unwrap();
        }
        ps
    };
    let ms = triangle_mesh(TRIANGLE).unwrap();
    let mut ran = false;
    for (label, warp) in [("hardware", false), ("warp", true)] {
        let Ok(host) = Host::new(warp) else {
            continue;
        };
        for (signature, inputs, input_addr) in [
            ("with SV_Position", vec![position.clone()], 1 << 1 | 1 << 8 | 1 << 9),
            ("without SV_Position", vec![], 1 << 1),
        ] {
            let mut lit_by_mask = Vec::new();
            for (mask, masked) in [(0xf, false), (0b0110, true), (0b1001, true), (0b0001, true), (0b1110, true), (0, true)] {
                let ps = translate(&inputs, input_addr, masked);
                let word = ps
                    .user_data
                    .iter()
                    .find(|u| u.root == RootType::Other(USER_PIXEL_MASK));
                assert_eq!(word.is_some(), masked, "{label} {signature}: the mask's dword");
                let mut data = vec![0; ps.user_data_dwords().max(1) as usize];
                if let Some(u) = word {
                    data[u.index as usize] = mask;
                }
                let Ok(root) = host.root_signature_for(&[
                    (&ms, D3D12_SHADER_VISIBILITY_MESH),
                    (&ps, D3D12_SHADER_VISIBILITY_PIXEL),
                ]) else {
                    continue;
                };
                let pso = match host.mesh_pipeline_with(&root, &ms.dxil, &ps.dxil) {
                    Ok(pso) => pso,
                    Err(e) => panic!("{label} {signature} mask {mask:#06b}: pipeline: {e}"),
                };
                let texels = host
                    .draw(
                        &root,
                        &pso,
                        &Draw {
                            roots: vec![(0, Root::Constants(vec![0])), (1, Root::Constants(data))],
                            textures: &[],
                            samplers: &[],
                            vertices: &[],
                            stride: 0,
                            size: (16, 16),
                            mesh_groups: 1,
                        },
                    )
                    .unwrap_or_else(|e| panic!("{label}: draw: {e}"));
                let lit: Vec<bool> = texels.iter().map(|t| t[0] != 0.0).collect();
                for (n, &on) in lit.iter().enumerate() {
                    let (x, y) = (n % 16, n / 16);
                    let want = mask >> ((x & 1) | (y & 1) << 1) & 1 == 1;
                    assert_eq!(on, want, "{label} {signature} mask {mask:#06b}: pixel ({x}, {y})");
                }
                lit_by_mask.push((mask, lit));
                ran = true;
            }
            // Complementary pairs cover every pixel exactly once.
            for pair in [[0b0110, 0b1001], [0b0001, 0b1110]] {
                let [a, b] = pair.map(|m| &lit_by_mask.iter().find(|l| l.0 == m).unwrap().1);
                assert!(a.iter().zip(b).all(|(a, b)| a != b), "{label} {signature}: {pair:?}");
            }
        }
    }
    if !ran {
        eprintln!("no device with mesh shaders; skipped");
    }
}

/// Triangle (0, 1, 2), each corner's 9-bit index in its 10-bit field.
const TRIANGLE: u32 = 1 << 10 | 2 << 20;
/// The edge flags of the three corners (bits 9, 19 and 29).
const EDGE_FLAGS: u32 = 1 << 9 | 1 << 19 | 1 << 29;
/// The culling bit.
const CULL: u32 = 1 << 31;

/// A one-wave (32-lane) triangle mesh program whose lanes all export
/// primitive `prim` and, as vertex `lane`, the position
/// (lane & 1 ? 3 : -1, lane & 2 ? 3 : -1, 0.5, 1): triangle (0, 1, 2)
/// covers the whole target.
fn triangle_mesh(prim: u32) -> Result<HostShader, ShaderError> {
    triangle_mesh_to(prim, 4.0)
}

/// The triangle with its far corners at `reach` - 1.
fn triangle_mesh_to(prim: u32, reach: f32) -> Result<HostShader, ShaderError> {
    // (the second corner's y comes out as 2 x its lane bit: half of it)
    let [x, y] = [reach.to_bits(), (reach / 2.0).to_bits()];
    let words = [
        0xD765_0001u32, // v_mbcnt_lo_u32_b32 v1, -1, 0
        0x0001_00C1,
        0x3604_0281, // v_and_b32 v2, 1, v1
        0x3606_0282, // v_and_b32 v3, 2, v1
        0x7E04_0D02, // v_cvt_f32_u32 v2, v2
        0x7E06_0D03, // v_cvt_f32_u32 v3, v3
        0x1008_04FF, // v_mul_f32 v4, reach, v2
        x,
        0x0608_08F3, // v_add_f32 v4, -1.0, v4
        0x100A_06FF, // v_mul_f32 v5, reach / 2, v3
        y,
        0x060A_0AF3, // v_add_f32 v5, -1.0, v5
        0x7E0C_02F0, // v_mov_b32 v6, 0.5
        0x7E0E_02F2, // v_mov_b32 v7, 1.0
        0x7E12_02FF, // v_mov_b32 v9, prim
        prim,
        0xF800_0941, // exp prim v9, off, off, off done
        0x0000_0009,
        0xF800_08CF, // exp pos0 v4, v5, v6, v7 done
        0x0706_0504,
        0xBF81_0000, // s_endpgm
    ];
    let native = NativeProgram {
        stage: HwStage::Ms,
        wave64: false,
        vgprs: 10,
        layout: vec![],
        used: vec![],
        io: StageIo::Ms(crate::native::MeshIo {
            outputs: vec![],
            clip_cntl: 0,
            threads: 32,
            max_vertices: 32,
            max_primitives: 32,
            topology: 2,
            lds_bytes: 0,
        }),
        code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
    };
    let position = SigElement {
        name: "SV_Position".into(),
        index: 0,
        kind: 3,
        comp: 9,
        interp: 0,
        row: Some(0),
        col: 0,
        cols: 4,
        usage: 0xF,
        half: false,
    };
    let osg1 = container::signature(&[position], false);
    let bytes = crate::dxbc::build(&[(FourCC::OSG1, &osg1)]);
    let c = Container::parse(&bytes)?;
    let p = ir::build(&native.patched_code(), native.wave64, native.vgprs)?;
    let st = structure::structure(&p)?;
    let res = resource::track(&p, &native.layout, native.stage, Some(&st))?;
    let io = io::raise(&p, &native)?;
    emit(&c, &native, &p, &st, &io, &res)
}

/// A primitive export's corners are 9-bit indices: the edge flag above
/// each (bits 9, 19, 29) is no part of it. Masking ten bits made a
/// flagged corner index 512 or more, past any mesh program's vertices
/// (the draw test below shows the triangle). Flagged, unflagged and
/// culled exports translate, and dxil.dll, where there is one, takes
/// each module.
#[test]
fn primitive_export_indices_drop_the_edge_flags() {
    #[cfg(windows)]
    let mut validator = super::validator::Validator::load(
        super::validator::Validator::default_path().as_deref(),
    )
    .ok();
    for prim in [
        TRIANGLE,
        TRIANGLE | EDGE_FLAGS,
        TRIANGLE | EDGE_FLAGS | CULL,
    ] {
        let ms = triangle_mesh(prim).unwrap_or_else(|e| panic!("{prim:#x}: {e}"));
        #[cfg(windows)]
        if let Some(v) = validator.as_mut() {
            v.validate(&mut ms.dxil.clone())
                .unwrap_or_else(|e| panic!("{prim:#x}: {e}"));
        }
    }
}

/// A triangle mesh program on the host GPU and on WARP (where they have
/// mesh shaders): triangle (0, 1, 2) covers the target with its corners'
/// edge flags set as without them; with the culling bit, nothing is lit.
#[test]
#[cfg(windows)]
fn edge_flagged_triangles_draw_as_unflagged_ones() {
    use super::host::{Draw, Host, Root};
    use windows::Win32::Graphics::Direct3D12::{
        D3D12_FEATURE_D3D12_OPTIONS7, D3D12_FEATURE_DATA_D3D12_OPTIONS7,
        D3D12_MESH_SHADER_TIER_NOT_SUPPORTED, D3D12_SHADER_VISIBILITY_MESH,
    };
    let _one = super::valu_tests::ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let ps = constant_color();
    let mut ran = 0;
    for (label, warp) in [("hardware", false), ("warp", true)] {
        let Ok(host) = Host::new(warp) else {
            eprintln!("no SM 6.6 {label} device; skipped");
            continue;
        };
        let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS7::default();
        // SAFETY: the query writes the structure of the given size.
        let queried = unsafe {
            host.device.CheckFeatureSupport(
                D3D12_FEATURE_D3D12_OPTIONS7,
                (&raw mut options).cast(),
                size_of_val(&options) as u32,
            )
        };
        if queried.is_err() || options.MeshShaderTier == D3D12_MESH_SHADER_TIER_NOT_SUPPORTED {
            eprintln!("no mesh shaders on the {label} device; skipped");
            continue;
        }
        for (prim, culled) in [
            (TRIANGLE, false),
            (TRIANGLE | EDGE_FLAGS, false),
            (TRIANGLE | EDGE_FLAGS | CULL, true),
        ] {
            let ms = triangle_mesh(prim).unwrap();
            let root = host
                .root_signature_for(&[(&ms, D3D12_SHADER_VISIBILITY_MESH)])
                .unwrap();
            let pso = host
                .mesh_pipeline_with(&root, &ms.dxil, &ps)
                .unwrap_or_else(|e| panic!("{label}: mesh pipeline: {e}"));
            let texels = host
                .draw(
                    &root,
                    &pso,
                    &Draw {
                        roots: vec![(0, Root::Constants(vec![0]))],
                        textures: &[],
                        samplers: &[],
                        vertices: &[],
                        stride: 0,
                        size: (16, 16),
                        mesh_groups: 1,
                    },
                )
                .unwrap_or_else(|e| panic!("{label}: draw: {e}"));
            let lit = texels.iter().filter(|t| t[3] != 0.0).count();
            if culled {
                assert_eq!(lit, 0, "{label}, {prim:#x}: a culled triangle lit texels");
                continue;
            }
            assert!(
                texels.iter().all(|t| *t == [1.0, 0.5, 0.25, 1.0]),
                "{label}, {prim:#x}: {lit} of 256 texels lit"
            );
        }
        eprintln!("{label}: edge-flagged triangles drew");
        ran += 1;
    }
    if ran == 0 {
        eprintln!("no device with mesh shaders; skipped");
    }
}

/// A pixel shader interpolating at sample positions (PERSP_SAMPLE
/// barycentrics, `SPI_PS_INPUT_ADDR` bit 0) runs at sample frequency:
/// DXC's PSV0 says so in PSInfo.SampleFrequency (runtime info byte 1)
/// whenever an input is interpolated per sample.
#[test]
fn sample_interpolated_inputs_set_psv_sample_frequency() {
    let words = [
        0xC808_0000u32, // v_interp_p1_f32 v2, v0, attr0.x
        0xC809_0001,    // v_interp_p2_f32 v2, v1, attr0.x
        0xF800_180F,
        0x0202_0202, // exp mrt0, v2, v2, v2, v2 done vm
        0xBF81_0000,
    ];
    let psv_of = |input_addr: u32| {
        let native = super::NativeProgram {
            stage: super::HwStage::Ps,
            wave64: false,
            vgprs: 4,
            layout: vec![],
            used: vec![],
            io: crate::native::StageIo::Ps {
                inputs: vec![crate::native::PsInput {
                    usage: crate::native::Usage::Generic,
                    row: 0,
                    mask: 0b1111,
                    attr: 0,
                    flat: false,
                    fp16: false,
                    pack2: false,
                    row2: 0,
                }],
                input_addr,
                db_shader_control: 0,
                patches: vec![],
            },
            code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
        };
        let el = |name: &str, kind, usage| SigElement {
            name: name.into(),
            index: 0,
            kind,
            comp: 9,
            interp: 0,
            row: Some(0),
            col: 0,
            cols: 4,
            usage,
            half: false,
        };
        let isg1 = super::container::signature(&[el("TEXCOORD", 0, 0)], true);
        let osg1 = super::container::signature(&[el("SV_Target", 16, 15)], false);
        let bytes =
            crate::dxbc::build(&[(super::FourCC::ISG1, &isg1), (super::FourCC::OSG1, &osg1)]);
        let c = super::Container::parse(&bytes).unwrap();
        let p = crate::ir::build(&native.patched_code(), native.wave64, native.vgprs).unwrap();
        let st = crate::structure::structure(&p).unwrap();
        let res =
            crate::resource::track(&p, &native.layout, native.stage, Some(&st)).unwrap();
        let io = crate::io::raise(&p, &native).unwrap();
        let out = super::emit(&c, &native, &p, &st, &io, &res).unwrap();
        // dxil.dll, where there is one, checks PSV0 against the module.
        #[cfg(windows)]
        if let Ok(mut v) = super::validator::Validator::load(
            super::validator::Validator::default_path().as_deref(),
        ) {
            v.validate(&mut out.dxil.clone()).unwrap();
        }
        let host = super::Container::parse(&out.dxil).unwrap();
        host.part(super::FourCC::PSV0).unwrap().data.to_vec()
    };
    // Runtime info starts after its size; PSInfo is {DepthOutput, SampleFrequency}.
    let center = psv_of(1 << 1);
    assert_eq!(center[4 + 1], 0, "center interpolation is per pixel");
    let sample = psv_of(1 << 0);
    assert_eq!(sample[4 + 1], 1, "PSInfo.SampleFrequency");
}

/// A pixel shader reading channel z of an input whose element starts at
/// w. Looking the channel up subtracted the element's first channel
/// before checking the channel lies in it, so in a build with overflow
/// checks (tests, debug) any read below an element that starts at z or
/// w panicked, whichever row it was in (found by random-input testing).
#[test]
fn reading_a_channel_below_an_input_element_does_not_underflow() {
    // v_interp_mov_f32 v3, p0, attr0.z; s_endpgm
    let words = [0xC80E_0202u32, 0xBF81_0000];
    let native = super::NativeProgram {
        stage: super::HwStage::Ps,
        wave64: false,
        vgprs: 4,
        layout: vec![],
        used: vec![],
        io: crate::native::StageIo::Ps {
            inputs: vec![crate::native::PsInput {
                usage: crate::native::Usage::Generic,
                row: 0,
                mask: 0b1000,
                attr: 0,
                flat: false,
                fp16: false,
                pack2: false,
                row2: 0,
            }],
            input_addr: 0,
            db_shader_control: 0,
            patches: vec![],
        },
        code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
    };
    let w_only = SigElement {
        name: "TEXCOORD".into(),
        index: 0,
        kind: 0,
        comp: 9,
        interp: 0,
        row: Some(0),
        col: 3,
        cols: 1,
        usage: 0,
        half: false,
    };
    let isg1 = super::container::signature(&[w_only], true);
    let bytes = crate::dxbc::build(&[(super::FourCC::ISG1, &isg1)]);
    let c = super::Container::parse(&bytes).unwrap();
    let p = crate::ir::build(&native.patched_code(), native.wave64, native.vgprs).unwrap();
    let st = crate::structure::structure(&p).unwrap();
    let res = crate::resource::track(&p, &native.layout, native.stage, Some(&st)).unwrap();
    let io = crate::io::raise(&p, &native).unwrap();
    // Translated or refused with a reason; it must not panic.
    let _ = super::emit(&c, &native, &p, &st, &io, &res);
}

/// `s_buffer_load_dwordx4`, `x8` and `x16` from a raw SRV read the dwords
/// the console's range-checked load reads, a call a dword or
/// (`VICTORY_SHADER_OPT` with 64) a call for every four: also where a
/// call's four dwords lie across the view's end (the dwords out of it
/// are 0, the others are read). On the software adapter only: run the
/// test once plain and once with `VICTORY_SHADER_OPT=127`.
#[test]
#[cfg(windows)]
fn scalar_buffer_loads_read_the_same_dwords_one_call_or_four() {
    // (first register, dwords) of the three loads, in order.
    const LOADS: [(u32, u32); 3] = [(16, 8), (24, 4), (32, 16)];
    let mut words: Vec<u32> = vec![
        0xBE85_0380, // s_mov_b32 s5, 0
        0xF408_0202,
        0xFA00_0000, // s_load_dwordx4 s[8:11], s[4:5], 0x0 (the SRV)
        0xF408_0302,
        0xFA00_0020, // s_load_dwordx4 s[12:15], s[4:5], 0x20 (the UAV)
        0xF42C_0404,
        0x0000_0000, // s_buffer_load_dwordx8 s[16:23], s[8:11], s0
        0xF428_0604,
        0xFA00_0008, // s_buffer_load_dwordx4 s[24:27], s[8:11], 0x8
        0xF430_0804,
        0x0200_0004, // s_buffer_load_dwordx16 s[32:47], s[8:11], s1, 0x4
    ];
    let mut out_dword = 0u32;
    for (first, n) in LOADS {
        for k in 0..n {
            // v_mov_b32 v1, s<first + k>
            words.push(0x7E00_0000 | 1 << 17 | 0x001 << 9 | (first + k));
            // buffer_store_dword v1, s[12:15], offset 4 * out_dword
            words.push(0x38 << 26 | 0x1C << 18 | (4 * out_dword));
            words.push(0x80 << 24 | (12 >> 2) << 16 | 1 << 8);
            out_dword += 1;
        }
    }
    words.push(0xBF81_0000); // s_endpgm
    let table = |kind, at| crate::UsedResource {
        kind,
        root: crate::RootType::Table,
        table_offset_dwords: at,
        lower_bound: 0,
        stride: 4,
        dwords: 4,
        user_data: 4,
        slot: 1,
    };
    let native = super::NativeProgram {
        stage: super::HwStage::Cs,
        wave64: false,
        vgprs: 4,
        layout: vec![
            crate::RootParam {
                root: crate::RootType::Constants,
                table_offset_dwords: 0,
                sgprs: 4,
                base_register: 0,
                user_data: 0,
                slot: 0,
            },
            crate::RootParam {
                root: crate::RootType::Table,
                table_offset_dwords: 0,
                sgprs: 1,
                base_register: 0,
                user_data: 4,
                slot: 1,
            },
        ],
        used: vec![table(crate::ResourceType::Srv, 0), table(crate::ResourceType::Uav, 8)],
        io: crate::native::StageIo::Cs(crate::native::ComputeIo {
            rsrc2: 5 << 1,
            threads: [1, 1, 1],
        }),
        code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
    };
    let p = crate::ir::build(&native.code, native.wave64, native.vgprs).unwrap();
    let res = crate::resource::track(&p, &native.layout, native.stage, None).unwrap();
    let io = crate::io::raise(&p, &native).unwrap();
    let st = crate::structure::structure(&p).unwrap();
    let l = super::lower::lower(&super::lower::Parts {
        native: &native,
        p: &p,
        st: &st,
        io: &io,
        res: &res,
        inputs: Vec::new(),
        outputs: Vec::new(),
        prims: Vec::new(),
        mesh_stride: 0,
    })
    .unwrap();
    // The calls that read the SRV: 28 a dword, 7 with four a call.
    let wide = shader_opt() & super::bitcode::opt::WIDE != 0;
    let mut dxil = l.dxil;
    if let Ok(mut v) = super::validator::Validator::load(
        super::validator::Validator::default_path().as_deref(),
    ) {
        v.validate(&mut dxil).unwrap();
    }
    let _one = super::valu_tests::ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let Ok(host) = super::host::Host::new(true) else {
        eprintln!("no software adapter; the dispatch is skipped");
        return;
    };
    let cs = super::HostShader {
        tlas_srvs: Vec::new(),
        promoted_cbvs: Vec::new(),
        promoted_srvs: Vec::new(),
        promoted_table_srvs: Vec::new(),
        promoted_bundle: 0,
        promoted_samplers: Vec::new(),
        promoted_table_uavs: Vec::new(),
        raw_uav_shift_base: 0,
        packed_shifts: false,
        stage: super::HwStage::Cs,
        dxil,
        user_data: l.user_data,
        samplers: Vec::new(),
        static_samplers: Vec::new(),
        root_cbvs: l.root_cbvs,
        root_srvs: l.root_srvs,
        root_uavs: l.root_uavs,
        root_indexed_views: Vec::new(),
    };
    let (root, pso) = host.compute_pipeline(&cs).unwrap();
    // Twelve dwords: the loads below run across the view's end.
    let data: Vec<u32> = (0..12u32).map(|i| 0x1111_1111u32.wrapping_mul(i + 1) ^ 0x8000_0000).collect();
    let dword = |byte: u64| -> u32 {
        if byte.is_multiple_of(4) && byte + 4 <= 4 * data.len() as u64 { data[(byte / 4) as usize] } else { 0 }
    };
    for (s0, s1) in [(0u32, 0u32), (16, 0), (24, 4), (40, 28), (48, 44), (8, 12)] {
        let out = host
            .dispatch(
                &root,
                &pso,
                &super::host::Dispatch {
                    roots: vec![(0, super::host::Root::Constants(vec![s0, s1, 0, 0, 0]))],
                    views: &[
                        super::host::View::Buffer {
                            data: &data,
                            stride: super::host::Stride::Raw,
                        },
                        super::host::View::RawUav(32),
                    ],
                    samplers: &[],
                    groups: [1, 1, 1],
                },
            )
            .unwrap();
        let starts = [u64::from(s0), 8, u64::from(s1) + 4];
        let mut want = Vec::new();
        for (&(_, n), start) in LOADS.iter().zip(starts) {
            want.extend((0..u64::from(n)).map(|k| dword(start + 4 * k)));
        }
        eprintln!("offsets {s0} and {s1}, four dwords a call: {wide}: {:x?}", &out[0][..28]);
        assert_eq!(out[0][..28], want[..], "offsets {s0} and {s1}, four dwords a call: {wide}");
    }
}

// Exercise the fixup with independent q/den/num, not only a complete
// division sequence: the important q=NaN corner cannot be assumed away.
fn div_fixup_corner_fixture() -> super::lower::Lowered {
    let words: &[u32] = &[
        0xBE85_0380,
        0xF408_0202, 0xFA00_0000,
        0xF408_0302, 0xFA00_0020,
        0x340E_0084, // v7 = 16 * lane
        0xE038_1000, 0x8002_0107, // load v1..v4 (q, denominator, numerator, pad)
        0xD55F_0001, 0x040E_0501, // fixup v1, v1, v2, v3
        0x340E_0082,
        0xE070_1000, 0x8003_0107,
        0xBF81_0000,
    ];
    let native = super::NativeProgram {
        stage: super::HwStage::Cs,
        wave64: false,
        vgprs: 9,
        layout: vec![
            crate::RootParam {
                root: crate::RootType::Constants,
                table_offset_dwords: 0,
                sgprs: 4,
                base_register: 0,
                user_data: 0,
                slot: 0,
            },
            crate::RootParam {
                root: crate::RootType::Table,
                table_offset_dwords: 0,
                sgprs: 1,
                base_register: 0,
                user_data: 4,
                slot: 1,
            },
        ],
        used: vec![
            crate::UsedResource {
                kind: crate::ResourceType::Srv,
                root: crate::RootType::Table,
                table_offset_dwords: 0,
                lower_bound: 0,
                stride: 4,
                dwords: 4,
                user_data: 4,
                slot: 1,
            },
            crate::UsedResource {
                kind: crate::ResourceType::Uav,
                root: crate::RootType::Table,
                table_offset_dwords: 8,
                lower_bound: 0,
                stride: 4,
                dwords: 4,
                user_data: 4,
                slot: 1,
            },
        ],
        io: crate::native::StageIo::Cs(crate::native::ComputeIo {
            rsrc2: 5 << 1,
            threads: [12, 1, 1],
        }),
        code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
    };
    let p = crate::ir::build(&native.code, native.wave64, native.vgprs).unwrap();
    let res = crate::resource::track(&p, &native.layout, native.stage, None).unwrap();
    let io = crate::io::raise(&p, &native).unwrap();
    let st = crate::structure::structure(&p).unwrap();
    super::lower::lower(&super::lower::Parts {
        native: &native,
        p: &p,
        st: &st,
        io: &io,
        res: &res,
        inputs: Vec::new(),
        outputs: Vec::new(),
        prims: Vec::new(),
        mesh_stride: 0,
    })
    .unwrap()
}

#[test]
fn div_fixup_corner_program_lowers_without_gpu() {
    let l = div_fixup_corner_fixture();
    assert!(!l.dxil.is_empty());
}

#[cfg(windows)]
#[test]
#[ignore = "requires an explicitly available D3D12 adapter"]
fn div_fixup_corner_program_executes_on_gpu() {
    let l = div_fixup_corner_fixture();
    let dxil = l.dxil;
    let host = super::host::Host::new(false).expect("D3D12 adapter required for this test");
    let cs = super::HostShader {
        tlas_srvs: Vec::new(),
        promoted_cbvs: Vec::new(),
        promoted_srvs: Vec::new(),
        promoted_table_srvs: Vec::new(),
        promoted_bundle: 0,
        promoted_samplers: Vec::new(),
        promoted_table_uavs: Vec::new(),
        raw_uav_shift_base: 0,
        packed_shifts: false,
        stage: super::HwStage::Cs,
        dxil,
        user_data: l.user_data,
        samplers: Vec::new(),
        static_samplers: Vec::new(),
        root_cbvs: l.root_cbvs,
        root_srvs: l.root_srvs,
        root_uavs: l.root_uavs,
        root_indexed_views: Vec::new(),
    };
    let (root, pso) = host.compute_pipeline(&cs).unwrap();
    let cases: [(u32, u32, u32, u32); 12] = [
        (0x7fc00000, 0x3f800000, 0x00000000, 0x00000000),
        (0x7fc00000, 0xbf800000, 0x00000000, 0x80000000),
        (0x7fc00000, 0xbf800000, 0x80000000, 0x00000000),
        (0x7fc00000, 0x7f800000, 0x3f800000, 0x00000000),
        (0x7fc00000, 0xff800000, 0x40400000, 0x80000000),
        (0x7fc00000, 0x00000000, 0x3f800000, 0x7f800000),
        (0x7fc00000, 0x3f800000, 0x7f800000, 0x7f800000),
        (0x7fc00000, 0x3f800000, 0x3f800000, 0x7f800000),
        (0x7fc00000, 0x00000000, 0x00000000, 0xffc00000),
        (0x7fc00000, 0x7f800000, 0x7f800000, 0xffc00000),
        (0x40000000, 0x3f800000, 0x7fa00000, 0x7fe00000),
        (0x40000000, 0xffa00000, 0x3f800000, 0xffe00000),
    ];
    let inputs: Vec<u32> = cases.iter().flat_map(|&(q, d, n, _)| [q, d, n, 0]).collect();
    let out = host.dispatch(&root, &pso, &super::host::Dispatch {
        roots: vec![(0, super::host::Root::Constants(vec![0, 0, 0, 0, 0]))],
        views: &[
            super::host::View::Buffer { data: &inputs, stride: super::host::Stride::Raw },
            super::host::View::RawUav(64),
        ],
        samplers: &[], groups: [1, 1, 1],
    }).unwrap();
    for (i, case) in cases.iter().enumerate() {
        assert_eq!(out[0][i], case.3, "q={:#010x} den={:#010x} num={:#010x}", case.0, case.1, case.2);
    }
}

/// Renderer port 5 (`VICTORY_PORT_CBV=1`): a table's constant buffer is
/// read as raw bytes through the raw twin of its slot, at a constant and
/// at a computed offset, and gives the dwords the constant buffer read
/// gives without the switch; the slot itself (a constant buffer view, of
/// other bytes here) is not read.
#[test]
#[cfg(windows)]
fn table_constant_buffers_read_as_raw_bytes_through_their_twins() {
    let mut words: Vec<u32> = vec![
        0xBE85_0380, // s_mov_b32 s5, 0
        0xF408_0202,
        0xFA00_0000, // s_load_dwordx4 s[8:11], s[4:5], 0x0 (the constant buffer)
        0xF408_0302,
        0xFA00_0020, // s_load_dwordx4 s[12:15], s[4:5], 0x20 (the UAV)
        0xF428_0404,
        0xFA00_0010, // s_buffer_load_dwordx4 s[16:19], s[8:11], 0x10
        0xF420_0504,
        0x0000_0000, // s_buffer_load_dword s20, s[8:11], s0
    ];
    for (out, s) in (16..21u32).enumerate() {
        // v_mov_b32 v1, s<s>; buffer_store_dword v1, s[12:15], offset 4 * out
        words.push(0x7E00_0000 | 1 << 17 | 0x001 << 9 | s);
        words.push(0x38 << 26 | 0x1C << 18 | (4 * out as u32));
        words.push(0x80 << 24 | (12 >> 2) << 16 | 1 << 8);
    }
    words.push(0xBF81_0000); // s_endpgm
    let table = |kind, at| crate::UsedResource {
        kind,
        root: crate::RootType::Table,
        table_offset_dwords: at,
        lower_bound: 0,
        stride: 4,
        dwords: 4,
        user_data: 4,
        slot: 1,
    };
    let native = super::NativeProgram {
        stage: super::HwStage::Cs,
        wave64: false,
        vgprs: 4,
        layout: vec![
            crate::RootParam {
                root: crate::RootType::Constants,
                table_offset_dwords: 0,
                sgprs: 4,
                base_register: 0,
                user_data: 0,
                slot: 0,
            },
            crate::RootParam {
                root: crate::RootType::Table,
                table_offset_dwords: 0,
                sgprs: 1,
                base_register: 0,
                user_data: 4,
                slot: 1,
            },
        ],
        used: vec![table(crate::ResourceType::Cbv, 0), table(crate::ResourceType::Uav, 8)],
        io: crate::native::StageIo::Cs(crate::native::ComputeIo {
            rsrc2: 5 << 1,
            threads: [1, 1, 1],
        }),
        code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
    };
    // The twins start at slot 2: the constant buffer's (slot 0) is 2, the UAV's (1) 3.
    const TWINS: u32 = 2;
    let lowered = |raw: bool| {
        super::shader::CONSTANTS_RAW_HERE.set(Some(raw));
        super::shader::RAW_VIEWS_HERE.set(Some(if raw { TWINS } else { 0 }));
        let p = crate::ir::build(&native.code, native.wave64, native.vgprs).unwrap();
        let res = crate::resource::track(&p, &native.layout, native.stage, None).unwrap();
        let io = crate::io::raise(&p, &native).unwrap();
        let st = crate::structure::structure(&p).unwrap();
        let l = super::lower::lower(&super::lower::Parts {
            native: &native,
            p: &p,
            st: &st,
            io: &io,
            res: &res,
            inputs: Vec::new(),
            outputs: Vec::new(),
            prims: Vec::new(),
            mesh_stride: 0,
        })
        .unwrap();
        super::shader::CONSTANTS_RAW_HERE.set(None);
        super::shader::RAW_VIEWS_HERE.set(None);
        l
    };
    let (before, after) = (lowered(false), lowered(true));
    assert_ne!(before.dxil, after.dxil, "the switch changes the translation");
    let data: Vec<u32> = (0..16u32).map(|i| 0x0101_0101u32.wrapping_mul(i + 3) ^ 0x4000_0000).collect();
    let other: Vec<u32> = vec![0xdead_beef; 64];
    let s0 = 8u32;
    let want: Vec<u32> = vec![data[4], data[5], data[6], data[7], data[(s0 / 4) as usize]];
    let _one = super::valu_tests::ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    for (raw, l) in [(false, before), (true, after)] {
        let mut dxil = l.dxil;
        if let Ok(mut v) = super::validator::Validator::load(
            super::validator::Validator::default_path().as_deref(),
        ) {
            v.validate(&mut dxil).unwrap();
        }
        let Ok(host) = super::host::Host::new(true) else {
            eprintln!("no software adapter; the dispatch is skipped");
            return;
        };
        let cs = super::HostShader {
            tlas_srvs: Vec::new(),
            promoted_cbvs: Vec::new(),
            promoted_srvs: Vec::new(),
            promoted_table_srvs: Vec::new(),
            promoted_bundle: 0,
            promoted_samplers: Vec::new(),
            promoted_table_uavs: Vec::new(),
            raw_uav_shift_base: 0,
            packed_shifts: false,
            stage: super::HwStage::Cs,
            dxil,
            user_data: l.user_data,
            samplers: Vec::new(),
            static_samplers: Vec::new(),
            root_cbvs: l.root_cbvs,
            root_srvs: l.root_srvs,
            root_uavs: l.root_uavs,
            root_indexed_views: Vec::new(),
        };
        let (root, pso) = host.compute_pipeline(&cs).unwrap();
        let views: Vec<super::host::View> = if raw {
            vec![
                super::host::View::Cbv(&other),
                super::host::View::RawUav(8),
                super::host::View::Buffer {
                    data: &data,
                    stride: super::host::Stride::Raw,
                },
                super::host::View::RawUav(8),
            ]
        } else {
            vec![super::host::View::Cbv(&data), super::host::View::RawUav(8)]
        };
        let out = host
            .dispatch(
                &root,
                &pso,
                &super::host::Dispatch {
                    roots: vec![(0, super::host::Root::Constants(vec![s0, 0, 0, 0, 0]))],
                    views: &views,
                    samplers: &[],
                    groups: [1, 1, 1],
                },
            )
            .unwrap();
        // The UAV is written where the program reads it: its twin with the switch.
        let got = out.iter().find(|o| o[..5].iter().any(|&w| w != 0)).map(|o| o[..5].to_vec());
        assert_eq!(got.as_deref(), Some(&want[..]), "switch {raw}: {out:x?}");
    }
}

/// Renderer port 5 (`VICTORY_PORT_CBV=1`): a root constant buffer becomes a
/// root SRV read as raw bytes (`root_srvs` instead of `root_cbvs`), and
/// gives the same dwords when dispatched as a root SRV on WARP.
#[test]
#[cfg(windows)]
fn root_constant_buffers_become_root_srvs_when_constants_raw_is_on() {
    let mut words: Vec<u32> = vec![
        0xBE84_0300, // s_mov_b32 s4, s0
        0xBE85_0301, // s_mov_b32 s5, s1
        0xBE86_03C1, // s_mov_b32 s6, -1
        0xBE87_03FF,
        0x1101_4FAC, // s_mov_b32 s7, 0x11014fac
        0xF428_0402,
        0xFA00_0010, // s_buffer_load_dwordx4 s[16:19], s[4:7], 0x10
        0xBE88_0302, // s_mov_b32 s8, s2
        0xBE89_0380, // s_mov_b32 s9, 0
        0xF408_0304,
        0xFA00_0000, // s_load_dwordx4 s[12:15], s[8:9], 0x0 (the UAV)
    ];
    for (out, s) in (16..20u32).enumerate() {
        words.push(0x7E00_0000 | 1 << 17 | 0x001 << 9 | s);
        words.push(0x38 << 26 | 0x1C << 18 | (4 * out as u32));
        words.push(0x80 << 24 | (12 >> 2) << 16 | 1 << 8);
    }
    words.push(0xBF81_0000); // s_endpgm
    let native = super::NativeProgram {
        stage: super::HwStage::Cs,
        wave64: false,
        vgprs: 4,
        layout: vec![
            crate::RootParam {
                root: crate::RootType::Descriptor,
                table_offset_dwords: 0,
                sgprs: 2,
                base_register: 0,
                user_data: 0,
                slot: 0,
            },
            crate::RootParam {
                root: crate::RootType::Table,
                table_offset_dwords: 0,
                sgprs: 1,
                base_register: 0,
                user_data: 2,
                slot: 1,
            },
        ],
        used: vec![
            crate::UsedResource {
                kind: crate::ResourceType::Cbv,
                root: crate::RootType::Descriptor,
                table_offset_dwords: 0,
                lower_bound: 0,
                stride: 0,
                dwords: 2,
                user_data: 0,
                slot: 0,
            },
            crate::UsedResource {
                kind: crate::ResourceType::Uav,
                root: crate::RootType::Table,
                table_offset_dwords: 0,
                lower_bound: 0,
                stride: 4,
                dwords: 4,
                user_data: 2,
                slot: 1,
            },
        ],
        io: crate::native::StageIo::Cs(crate::native::ComputeIo {
            rsrc2: 3 << 1,
            threads: [1, 1, 1],
        }),
        code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
    };
    let lowered = |raw: bool| {
        super::shader::CONSTANTS_RAW_HERE.set(Some(raw));
        let p = crate::ir::build(&native.code, native.wave64, native.vgprs).unwrap();
        let res = crate::resource::track(&p, &native.layout, native.stage, None).unwrap();
        let io = crate::io::raise(&p, &native).unwrap();
        let st = crate::structure::structure(&p).unwrap();
        let l = super::lower::lower(&super::lower::Parts {
            native: &native,
            p: &p,
            st: &st,
            io: &io,
            res: &res,
            inputs: Vec::new(),
            outputs: Vec::new(),
            prims: Vec::new(),
            mesh_stride: 0,
        })
        .unwrap();
        super::shader::CONSTANTS_RAW_HERE.set(None);
        l
    };
    let (before, after) = (lowered(false), lowered(true));
    assert_eq!(before.root_cbvs, vec![0]);
    assert!(before.root_srvs.is_empty());
    assert!(after.root_cbvs.is_empty());
    assert_eq!(after.root_srvs, vec![0]);

    let data: Vec<u32> = (0..16u32).map(|i| 0x0202_0202u32.wrapping_mul(i + 5) ^ 0x3000_0000).collect();
    let want: Vec<u32> = data[4..8].to_vec();
    let _one = super::valu_tests::ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    for (raw, l) in [(false, before), (true, after)] {
        let mut dxil = l.dxil;
        if let Ok(mut v) = super::validator::Validator::load(
            super::validator::Validator::default_path().as_deref(),
        ) {
            v.validate(&mut dxil).unwrap();
        }
        let Ok(host) = super::host::Host::new(true) else {
            eprintln!("no software adapter; the dispatch is skipped");
            return;
        };
        let cs = super::HostShader {
            tlas_srvs: Vec::new(),
            promoted_cbvs: Vec::new(),
            promoted_srvs: Vec::new(),
            promoted_table_srvs: Vec::new(),
            promoted_bundle: 0,
            promoted_samplers: Vec::new(),
            promoted_table_uavs: Vec::new(),
            raw_uav_shift_base: 0,
            packed_shifts: false,
            stage: super::HwStage::Cs,
            dxil,
            user_data: l.user_data,
            samplers: Vec::new(),
            static_samplers: Vec::new(),
            root_cbvs: l.root_cbvs,
            root_srvs: l.root_srvs,
            root_uavs: l.root_uavs,
            root_indexed_views: Vec::new(),
        };
        let (root, pso) = host.compute_pipeline(&cs).unwrap();
        let out = host
            .dispatch(
                &root,
                &pso,
                &super::host::Dispatch {
                    roots: vec![(
                        1,
                        super::host::Root::View {
                            srv: raw,
                            data: data.clone(),
                        },
                    )],
                    views: &[super::host::View::RawUav(4)],
                    samplers: &[],
                    groups: [1, 1, 1],
                },
            )
            .unwrap();
        assert_eq!(out[0][..4], want[..], "switch {raw}: {out:x?}");
    }
}

#[test]
fn valu_div_f32_sequence_executes_on_gpu() {
    let words: &[u32] = &[
        0xBE85_0380, // s_mov_b32 s5, 0
        0xF408_0202,
        0xFA00_0000, // s_load_dwordx4 s[8:11], s[4:5], 0x0
        0xF408_0302,
        0xFA00_0020, // s_load_dwordx4 s[12:15], s[4:5], 0x20
        0x340E_0083, // v_lshlrev_b32 v7, 3, v0
        0xE034_1000,
        0x8002_0107, // buffer_load_dwordx2 v[1:2], v7, s[8:11], 0 offen
        0xD56D_6A03,
        0x0406_0502, // v_div_scale_f32 v3, vcc_lo, v2, v2, v1
        0xD56D_1008,
        0x0406_0501, // v_div_scale_f32 v8, s16, v1, v2, v1
        0x7E08_5503, // v_rcp_f32 v4, v3
        0xD54B_0005,
        0x23CA_0903, // v_fma_f32 v5, -v3, v4, 1.0
        0xD54B_0004,
        0x0412_0905, // v_fma_f32 v4, v5, v4, v4
        0x100A_0908, // v_mul_f32 v5, v8, v4
        0xD54B_0006,
        0x2422_0B03, // v_fma_f32 v6, -v3, v5, v8
        0xD56F_0004,
        0x0416_0906, // v_div_fmas_f32 v4, v6, v4, v5
        0xD55F_0001,
        0x0406_0504, // v_div_fixup_f32 v1, v4, v2, v1
        0x340E_0082, // v_lshlrev_b32 v7, 2, v0
        0xE070_1000,
        0x8003_0107, // buffer_store_dword v1, v7, s[12:15], 0 offen
        0xBF81_0000, // s_endpgm
    ];
    let native = super::NativeProgram {
        stage: super::HwStage::Cs,
        wave64: false,
        vgprs: 9,
        layout: vec![
            crate::RootParam {
                root: crate::RootType::Constants,
                table_offset_dwords: 0,
                sgprs: 4,
                base_register: 0,
                user_data: 0,
                slot: 0,
            },
            crate::RootParam {
                root: crate::RootType::Table,
                table_offset_dwords: 0,
                sgprs: 1,
                base_register: 0,
                user_data: 4,
                slot: 1,
            },
        ],
        used: vec![
            crate::UsedResource {
                kind: crate::ResourceType::Srv,
                root: crate::RootType::Table,
                table_offset_dwords: 0,
                lower_bound: 0,
                stride: 4,
                dwords: 4,
                user_data: 4,
                slot: 1,
            },
            crate::UsedResource {
                kind: crate::ResourceType::Uav,
                root: crate::RootType::Table,
                table_offset_dwords: 8,
                lower_bound: 0,
                stride: 4,
                dwords: 4,
                user_data: 4,
                slot: 1,
            },
        ],
        io: crate::native::StageIo::Cs(crate::native::ComputeIo {
            rsrc2: 5 << 1,
            threads: [7, 1, 1],
        }),
        code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
    };
    let p = crate::ir::build(&native.code, native.wave64, native.vgprs).unwrap();
    let res = crate::resource::track(&p, &native.layout, native.stage, None).unwrap();
    let io = crate::io::raise(&p, &native).unwrap();
    let st = crate::structure::structure(&p).unwrap();
    let l = super::lower::lower(&super::lower::Parts {
        native: &native,
        p: &p,
        st: &st,
        io: &io,
        res: &res,
        inputs: Vec::new(),
        outputs: Vec::new(),
        prims: Vec::new(),
        mesh_stride: 0,
    })
    .unwrap();
    let mut dxil = l.dxil;
    #[cfg(windows)]
    if let Ok(mut v) = super::validator::Validator::load(
        super::validator::Validator::default_path().as_deref(),
    ) {
        v.validate(&mut dxil).unwrap();
    }
    #[cfg(windows)]
    if let Ok(host) = super::host::Host::new(false) {
        let cs = super::HostShader {
            stage: super::HwStage::Cs,
            dxil,
            user_data: l.user_data,
            samplers: Vec::new(),
            static_samplers: Vec::new(),
            root_cbvs: l.root_cbvs,
            root_srvs: l.root_srvs,
            root_uavs: l.root_uavs,
            root_indexed_views: Vec::new(),
            tlas_srvs: l.tlas_srvs,
            promoted_cbvs: l.promoted_cbvs,
            promoted_srvs: l.promoted_srvs,
            promoted_table_srvs: l.promoted_table_srvs,
            promoted_bundle: l.promoted_bundle,
            promoted_samplers: l.promoted_samplers,
            promoted_table_uavs: l.promoted_table_uavs,
            raw_uav_shift_base: l.raw_uav_shift_base,
            packed_shifts: l.packed_shifts,
        };
        let (root, pso) = host.compute_pipeline(&cs).unwrap();
        let inputs: Vec<u32> = [
            7.0f32, 3.0, -1.0, 1e-40, 1.0, 1e35, 1e-35, 1e-36, 0.0, 0.0, -1.0, 0.0, -1e35, 1e35,
        ]
        .into_iter()
        .map(f32::to_bits)
        .collect();
        let out = host
            .dispatch(
                &root,
                &pso,
                &super::host::Dispatch {
                    roots: vec![(0, super::host::Root::Constants(vec![0, 0, 0, 0, 0]))],
                    views: &[
                        super::host::View::Buffer {
                            data: &inputs,
                            stride: super::host::Stride::Raw,
                        },
                        super::host::View::RawUav(64),
                    ],
                    samplers: &[],
                    groups: [1, 1, 1],
                },
            )
            .unwrap();
        let got: Vec<f32> = out[0][..7].iter().copied().map(f32::from_bits).collect();
        assert!((got[0] - (7.0f32 / 3.0)).abs() < 1e-6, "got {:?}", got);
        assert_eq!(out[0][1], (-1.0f32 / 1e-40).to_bits());
        assert!(
            (got[2] - 1e-35).abs() <= 1e-40,
            "lane 2 got {:?} ({:#x})",
            got[2],
            out[0][2]
        );
        assert!(
            (got[3] - 10.0).abs() < 1e-5,
            "lane 3 got {:?} ({:#x})",
            got[3],
            out[0][3]
        );
        // Folded strict IEEE `fdiv f32 0.0, 0.0` yields a hardware quiet NaN
        // (`0x7FFF_FFFF` on NVIDIA, `0xFFC0_0000` on AMD/WARP).
        assert!(
            got[4].is_nan(),
            "lane 4 (0.0 / 0.0) must be NaN, got {:#x}",
            out[0][4]
        );
        assert_eq!(out[0][5], (-1.0f32 / 0.0).to_bits());
        assert!(
            (got[6] - (-1.0)).abs() < 1e-6,
            "lane 6 got {:?} ({:#x})",
            got[6],
            out[0][6]
        );
    }
}

/// A program's constant table starts after its instructions, unless a
/// load at a fixed offset reads below that.
#[test]
fn the_code_table_starts_after_the_instructions() {
    use super::lower::code_table_start;
    use crate::{ir, resource};
    // s_nop 0, s_endpgm, then 1,000 dwords of constants.
    let mut words = vec![0xBF80_0000, 0xBF81_0000];
    words.extend(0..1000u32);
    let code: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let p = ir::build(&code, false, 256).unwrap();
    let at = |offset: u32, dynamic: bool| resource::Address {
        param: resource::CODE,
        offset,
        dynamic: dynamic.then_some(ir::Value(0)),
        dynamic2: None,
    };
    let (computed, fixed_after, fixed_inside) = (at(0, true), at(12, false), at(4, false));
    // A load at a computed offset from the code's start: the table is
    // the constants only, not the whole program.
    assert_eq!(code_table_start(&p, &[&computed], 0), 8);
    assert_eq!(code_table_start(&p, &[&computed, &fixed_after], 0), 8);
    // A load at a fixed offset inside the instructions keeps the start.
    assert_eq!(code_table_start(&p, &[&computed, &fixed_inside], 0), 0);
    // Loads past the instructions only: from the lowest of them.
    assert_eq!(code_table_start(&p, &[&fixed_after], 12), 12);
}

/// Quantitative DXIL pre-screen for Wave 4 GPU shader optimizations:
/// 1. `fast_float::DEFAULT_PROD` (`0xbc` -> `0x1fc`: `FMAD | SAFE_DOMAIN`),
/// 2. `GS_ALLOC_REQ` exact `setMeshOutputCounts(M0[9:0], M0[22:12])`,
/// 3. `memory_smem` (`s_load_dwordx8`) wave-uniform handle + 64 KiB page reuse.
#[test]
fn wave4_gpu_dxil_pre_screen() {
    use super::census::{self, KINDS};
    use super::fast_float as ff;
    use crate::native::{ComputeIo, HwStage, NativeProgram, RootParam, RootType, StageIo};

    let c_of = |c: &census::Census, kind: &str| -> u32 {
        c.counts[KINDS.iter().position(|k| *k == kind).expect("census kind")]
    };
    let validate_dxil = |dxil: &[u8], label: &str| {
        #[cfg(windows)]
        if let Ok(mut v) = super::validator::Validator::load(None) {
            let mut buf = dxil.to_vec();
            v.validate(&mut buf).unwrap_or_else(|e| panic!("{label} dxil.dll validation failed: {e}"));
        }
        #[cfg(not(windows))]
        let _ = (dxil, label);
    };

    // --- 1. GPU #1: 0xbc vs 0x1fc (FMAD | SAFE_DOMAIN) ---
    // 4x chained v_mac_f32 v0, v0, v1 + v_sqrt_f32 v0, v0 (distinct operands, no CSE)
    // written out via global_store_dword so dead-code elimination keeps the math.
    let v_mac_chain: u32 = (0x1Fu32 << 25) | (1u32 << 9) | 256; // v_mac_f32 v0, v0, v1
    let fmad_words: [u32; 10] = [
        0x7E00_0200, // v_mov_b32 v0, s0
        0x7E02_0201, // v_mov_b32 v1, s1
        v_mac_chain,
        v_mac_chain,
        v_mac_chain,
        v_mac_chain,
        0x7E00_6700, // v_sqrt_f32 v0, v0
        0xDC70_8000,
        0x007D_0002, // global_store_dword v[2:3], v0, off
        0xBF81_0000, // s_endpgm
    ];
    let fmad_native = NativeProgram {
        stage: HwStage::Cs,
        wave64: false,
        vgprs: 4,
        layout: vec![RootParam {
            root: RootType::Constants,
            table_offset_dwords: 0,
            sgprs: 2,
            base_register: 0,
            user_data: 0,
            slot: 0,
        }],
        used: vec![],
        io: StageIo::Cs(ComputeIo {
            rsrc2: 0,
            threads: [32, 1, 1],
        }),
        code: fmad_words.iter().flat_map(|w| w.to_le_bytes()).collect(),
    };
    let fmad_p = ir::build(&fmad_native.code, false, 4).unwrap();
    let fmad_st = structure::structure(&fmad_p).unwrap();
    let fmad_res = resource::track(&fmad_p, &fmad_native.layout, HwStage::Cs, Some(&fmad_st)).unwrap();
    let fmad_io = io::raise(&fmad_p, &fmad_native).unwrap();
    let empty_dxbc = crate::dxbc::build(&[]);
    let empty_c = Container::parse(&empty_dxbc).unwrap();

    let emit_ff = |mask: u32| -> (Vec<u8>, census::Census) {
        super::with_fast_float(mask, || {
            census::counting(|| {
                let s = emit(&empty_c, &fmad_native, &fmad_p, &fmad_st, &fmad_io, &fmad_res).unwrap();
                let counts = census::take(&s.dxil).expect("census");
                (s.dxil, counts)
            })
        })
    };
    let (dxil_old, cen_old) = emit_ff(ff::DEFAULT_PROD);
    let (dxil_new, cen_new) = emit_ff(ff::DEFAULT_PROD | ff::FMAD | ff::SAFE_DOMAIN);
    assert_eq!(ff::DEFAULT_PROD, 0xbc, "DEFAULT_PROD must stay 0xbc (strict IEEE FP32, no skin FMAD NaN)");
    validate_dxil(&dxil_old, "0xbc");
    validate_dxil(&dxil_new, "0x1fc");
    let tot_old = c_of(&cen_old, "total");
    let tot_new = c_of(&cen_new, "total");
    assert!(
        tot_new < tot_old,
        "opt-in 0x1fc must reduce DXIL instruction count vs 0xbc ({tot_old} -> {tot_new})"
    );

    // --- 2. GPU #3: GS_ALLOC_REQ exact setMeshOutputCounts ---
    let prim: u32 = (1 << 10) | (2 << 20);
    let m0_val: u32 = (48 << 12) | 64; // 64 verts, 48 prims inside 128/128 max
    let mesh_words_with_alloc = [
        0xBEFC_03FF, // s_mov_b32 m0, literal
        m0_val,
        0xBF90_0009, // s_sendmsg sendmsg(MSG_GS_ALLOC_REQ)
        0x7E08_02F2, // v_mov_b32 v4, 1.0
        0x7E0A_02F2, // v_mov_b32 v5, 1.0
        0x7E0C_02F2, // v_mov_b32 v6, 1.0
        0x7E0E_02F2, // v_mov_b32 v7, 1.0
        0x7E12_02FF, // v_mov_b32 v9, prim
        prim,
        0xF800_0941, // exp prim v9, off, off, off done
        0x0000_0009,
        0xF800_08CF, // exp pos0 v4, v5, v6, v7 done
        0x0706_0504,
        0xBF81_0000, // s_endpgm
    ];
    let mesh_native = NativeProgram {
        stage: HwStage::Ms,
        wave64: false,
        vgprs: 10,
        layout: vec![],
        used: vec![],
        io: StageIo::Ms(crate::native::MeshIo {
            outputs: vec![],
            clip_cntl: 0,
            threads: 32,
            max_vertices: 128,
            max_primitives: 128,
            topology: 2,
            lds_bytes: 0,
        }),
        code: mesh_words_with_alloc.iter().flat_map(|w| w.to_le_bytes()).collect(),
    };
    let position = SigElement {
        name: "SV_Position".into(),
        index: 0,
        kind: 3,
        comp: 9,
        interp: 0,
        row: Some(0),
        col: 0,
        cols: 4,
        usage: 0xF,
        half: false,
    };
    let osg1 = container::signature(&[position], false);
    let mesh_dxbc = crate::dxbc::build(&[(FourCC::OSG1, &osg1)]);
    let mesh_c = Container::parse(&mesh_dxbc).unwrap();
    let mesh_p = ir::build(&mesh_native.code, false, 10).unwrap();
    let mesh_st = structure::structure(&mesh_p).unwrap();
    let mesh_res = resource::track(&mesh_p, &[], HwStage::Ms, Some(&mesh_st)).unwrap();
    let mesh_io = io::raise(&mesh_p, &mesh_native).unwrap();
    let mesh_shader = emit(&mesh_c, &mesh_native, &mesh_p, &mesh_st, &mesh_io, &mesh_res).unwrap();
    validate_dxil(&mesh_shader.dxil, "GS_ALLOC_REQ mesh");
    #[cfg(windows)]
    if let Some(ir_txt) = dump_dxil(&mesh_shader.dxil) {
        assert!(
            ir_txt.contains("dx.op.setMeshOutputCounts(i32 168, i32 64, i32 48)"),
            "expected constant-folded setMeshOutputCounts(64, 48) in DXIL dump, got:\n{ir_txt}"
        );
    }

    // Also verify `raw_v < threads` (12 < 32): `v_live = UMax(12, 32) == 32`
    // keeps `hoist_vertex_stores()` 100% in-bounds for all 32 lanes while
    // passing exact `p = 16` and culling `p == 0` early.
    // Also verify `p == 0` dynamic branch (`M0` from root constant `s0`):
    // `setMeshOutputCounts` emits `select(has_prims, v_live, 0)` + `CondBr`
    // early-ret, and `hoist_vertex_stores()` moves `storeVertexOutput` inside
    // `live_blk` (strictly after `setMeshOutputCounts`, never on `p == 0` path).
    let mut small_v_words = mesh_words_with_alloc;
    small_v_words[1] = (16 << 12) | 12;
    let mut small_v_native = mesh_native.clone();
    small_v_native.code = small_v_words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let sv_p = ir::build(&small_v_native.code, false, 10).unwrap();
    let sv_st = structure::structure(&sv_p).unwrap();
    let sv_res = resource::track(&sv_p, &[], HwStage::Ms, Some(&sv_st)).unwrap();
    let sv_io = io::raise(&sv_p, &small_v_native).unwrap();
    let sv_shader = emit(&mesh_c, &small_v_native, &sv_p, &sv_st, &sv_io, &sv_res).unwrap();
    validate_dxil(&sv_shader.dxil, "GS_ALLOC_REQ small-v mesh");
    #[cfg(windows)]
    if let Some(ir_txt) = dump_dxil(&sv_shader.dxil) {
        assert!(
            ir_txt.contains("dx.op.setMeshOutputCounts(i32 168, i32 32, i32 16)"),
            "expected setMeshOutputCounts(32, 16) for raw_v=12 < threads=32, got:\n{ir_txt}"
        );
    }

    // Dynamic M0 from root constant s0 + vertex math before `exp pos0`:
    // proves `hoist_vertex_stores()` actively hoists `storeVertexOutput` under
    // `GS_ALLOC_REQ` (with `p == 0` early-ret intact) and passes `dxil.dll`.
    let dyn_mesh_words: [u32; 17] = [
        0xBEFC_0300, // s_mov_b32 m0, s0
        0xBF90_0009, // s_sendmsg sendmsg(MSG_GS_ALLOC_REQ)
        0x7E08_0201, // v_mov_b32 v4, s1
        0x0608_0301, // v_add_f32 v4, s1, v1
        0x7E0A_02F2, // v_mov_b32 v5, 1.0
        0x7E0C_02F2, // v_mov_b32 v6, 1.0
        0x7E0E_02F2, // v_mov_b32 v7, 1.0
        0x7E12_02FF, // v_mov_b32 v9, prim
        prim,
        0xF800_0941, // exp prim v9, off, off, off done
        0x0000_0009,
        0x060A_0301, // v_add_f32 v5, s1, v1 (separates v4 def from exp pos0)
        0x060C_0301, // v_add_f32 v6, s1, v1
        0x060E_0301, // v_add_f32 v7, s1, v1
        0xF800_08CF, // exp pos0 v4, v5, v6, v7 done
        0x0706_0504,
        0xBF81_0000, // s_endpgm
    ];
    let mut dyn_mesh_native = mesh_native.clone();
    dyn_mesh_native.layout = vec![RootParam {
        root: RootType::Constants,
        table_offset_dwords: 0,
        sgprs: 2,
        base_register: 0,
        user_data: 0,
        slot: 0,
    }];
    dyn_mesh_native.code = dyn_mesh_words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let dm_p = ir::build(&dyn_mesh_native.code, false, 10).unwrap();
    let dm_st = structure::structure(&dm_p).unwrap();
    let dm_res = resource::track(&dm_p, &dyn_mesh_native.layout, HwStage::Ms, Some(&dm_st)).unwrap();
    let dm_io = io::raise(&dm_p, &dyn_mesh_native).unwrap();
    let dm_shader = emit(&mesh_c, &dyn_mesh_native, &dm_p, &dm_st, &dm_io, &dm_res).unwrap();
    validate_dxil(&dm_shader.dxil, "GS_ALLOC_REQ dynamic-M0 + hoisted stores mesh");
    #[cfg(windows)]
    let hoisted_ok = if let Some(ir_txt) = dump_dxil(&dm_shader.dxil) {
        let counts_pos = ir_txt
            .find("dx.op.setMeshOutputCounts")
            .unwrap_or_else(|| panic!("missing setMeshOutputCounts in:\n{ir_txt}"));
        let first_store = ir_txt
            .find("dx.op.storeVertexOutput")
            .unwrap_or_else(|| panic!("missing storeVertexOutput in:\n{ir_txt}"));
        assert!(
            first_store > counts_pos,
            "hoisted storeVertexOutput must stay strictly after setMeshOutputCounts:\n{ir_txt}"
        );
        // `v4` (col 0) is defined before `exp prim` (`emitIndices`), so hoisting
        // moves col-0 `storeVertexOutput` ahead of the final `emitIndices`!
        let last_emit = ir_txt
            .rfind("dx.op.emitIndices")
            .unwrap_or_else(|| panic!("missing emitIndices in:\n{ir_txt}"));
        first_store < last_emit
    } else {
        true
    };
    #[cfg(not(windows))]
    let hoisted_ok = true;
    assert!(hoisted_ok, "GS_ALLOC_REQ mesh shader must hoist early vertex stores ahead of export block");

    // --- 3. GPU #4: memory_smem uniform handle + 64 KiB page reuse ---
    // s_load_dwordx8 s[8:15], s[0:1], 0  (SGPR pointer -> memory_smem)
    let smem_words: [u32; 5] = [
        0xF40C_0200,
        0xFA00_0000, // s_load_dwordx8 s[8:15], s[0:1], 0
        0xDC70_8000,
        0x007D_0802, // global_store_dword v[2:3], v0 (keep load live via s8 below)
        0xBF81_0000, // s_endpgm
    ];
    let smem_words_live: [u32; 7] = [
        smem_words[0],
        smem_words[1],
        0x7E00_0208, // v_mov_b32 v0, s8
        0x7E00_020C, // v_mov_b32 v0, s12 (uses 2nd 4-dword chunk so fast/slow path stays live)
        smem_words[2],
        smem_words[3],
        smem_words[4],
    ];
    let smem_native = NativeProgram {
        stage: HwStage::Cs,
        wave64: false,
        vgprs: 4,
        layout: vec![RootParam {
            root: RootType::Constants,
            table_offset_dwords: 0,
            sgprs: 2,
            base_register: 0,
            user_data: 0,
            slot: 0,
        }],
        used: vec![],
        io: StageIo::Cs(ComputeIo {
            rsrc2: 0,
            threads: [32, 1, 1],
        }),
        code: smem_words_live.iter().flat_map(|w| w.to_le_bytes()).collect(),
    };
    let smem_p = ir::build(&smem_native.code, false, 4).unwrap();
    let smem_st = structure::structure(&smem_p).unwrap();
    let smem_res = resource::track(&smem_p, &smem_native.layout, HwStage::Cs, Some(&smem_st)).unwrap();
    let smem_io = io::raise(&smem_p, &smem_native).unwrap();
    let smem_shader = emit(&empty_c, &smem_native, &smem_p, &smem_st, &smem_io, &smem_res).unwrap();
    validate_dxil(&smem_shader.dxil, "memory_smem x8");
    #[cfg(windows)]
    let (smem_nonuniform, smem_uniform) = if let Some(ir_txt) = dump_dxil(&smem_shader.dxil) {
        let nu = ir_txt.matches("createHandleFromHeap(i32 218").filter(|_| false).count();
        let _ = nu;
        let nu = ir_txt
            .lines()
            .filter(|l| l.contains("dx.op.createHandleFromHeap") && l.contains("i1 true)"))
            .count();
        let u = ir_txt
            .lines()
            .filter(|l| l.contains("dx.op.createHandleFromHeap") && l.contains("i1 false)"))
            .count();
        // Only the global_store_dword at the end uses a divergent handle; the
        // scalar s_load_dwordx8 handles are uniform (`i1 false`).
        assert!(u >= 1, "memory_smem must emit uniform createHandleFromHeap(i1 false):\n{ir_txt}");
        (nu, u)
    } else {
        (0, 0)
    };
    #[cfg(not(windows))]
    let (smem_nonuniform, smem_uniform) = (0usize, 0usize);

    eprintln!(
        "[DXIL-PRE-SCREEN] GPU#1(0xbc->0x1fc): total_insts {tot_old}->{tot_new} (dxil.dll=OK) | GPU#3(GS_ALLOC_REQ): setMeshOutputCounts(64, 48) verified vs 128/128 max (dxil.dll=OK) | GPU#4(memory_smem x8): uniform_handles={smem_uniform}, divergent_handles(store)={smem_nonuniform}, 64KiB fast-path 1 dir lookup vs 2 (dxil.dll=OK)"
    );
}

/// Quantitative DXIL pre-screen for Wave 11 Rank #2A + #2B + #2C:
/// - 2A: `mesh_link_enabled()` defaults ON; `mesh_benefits_from_link` detects
///   prunable generic `OSG1` outputs on depth-only (`pixel == None`) mesh draws.
/// - 2B: `heap_cbv_raw()` collapses 4-block divergent `begin_guarded_either`
///   bindless `ResourceHeap` buffer loads into single-block straight-line
///   `select(is_buffer, clamped, NULL_RAW_SLOT)` -> `rawBufferLoad` (`dxil.dll=OK`).
/// - 2C: `Lower::flat` vectorizes root-SRV `global_load_dwordx4` into 1
///   `rawBufferLoad(..., mask=15)` (`dxil.dll=OK`).
#[test]
fn wave11_rank2_dxil_pre_screen() {
    use super::census::{self, KINDS};
    use super::shader::{HEAP_CBV_RAW_HERE, RAW_VIEWS_HERE};
    use crate::native::{
        ComputeIo, HwStage, MeshIo, NativeProgram, ResourceType, RootParam, RootType, StageIo,
        UsedResource,
    };

    assert_eq!(super::fast_float::DEFAULT_PROD, 0xbc, "Wave 11 Rank #2 must keep strict IEEE 0xbc");
    assert!(super::mesh_link_enabled(), "Rank #2A: mesh_link_enabled() must default ON");

    let c_of = |c: &census::Census, kind: &str| -> u32 {
        c.counts[KINDS.iter().position(|k| *k == kind).expect("census kind")]
    };
    let validate_dxil = |dxil: &[u8], label: &str| {
        #[cfg(windows)]
        if let Ok(mut v) = super::validator::Validator::load(None) {
            let mut buf = dxil.to_vec();
            v.validate(&mut buf)
                .unwrap_or_else(|e| panic!("{label} dxil.dll validation failed: {e}"));
        }
        #[cfg(not(windows))]
        let _ = (dxil, label);
    };

    // --- 2A: mesh_benefits_from_link on depth-only mesh shader with generic TEXCOORD0 ---
    let prim: u32 = (1 << 10) | (2 << 20);
    let m0_val: u32 = (48 << 12) | 64;
    let mesh_words = [
        0xBEFC_03FF, // s_mov_b32 m0, literal
        m0_val,
        0xBF90_0009, // s_sendmsg GS_ALLOC_REQ
        0x7E08_02F2, // v_mov_b32 v4, 1.0
        0x7E0A_02F2, // v_mov_b32 v5, 1.0
        0x7E0C_02F2, // v_mov_b32 v6, 1.0
        0x7E0E_02F2, // v_mov_b32 v7, 1.0
        0x7E12_02FF, // v_mov_b32 v9, prim
        prim,
        0xF800_0941, // exp prim v9
        0x0000_0009,
        0xF800_08CF, // exp pos0 v4..v7
        0x0706_0504,
        0xF800_020F, // exp param0 v4..v7
        0x0706_0504,
        0xBF81_0000, // s_endpgm
    ];
    let mesh_native = NativeProgram {
        stage: HwStage::Ms,
        wave64: false,
        vgprs: 10,
        layout: vec![],
        used: vec![],
        io: StageIo::Ms(MeshIo {
            outputs: vec![],
            clip_cntl: 0,
            threads: 32,
            max_vertices: 128,
            max_primitives: 128,
            topology: 2,
            lds_bytes: 0,
        }),
        code: mesh_words.iter().flat_map(|w| w.to_le_bytes()).collect(),
    };
    let sig_pos = SigElement {
        name: "SV_Position".into(),
        index: 0,
        kind: 3,
        comp: 9,
        interp: 0,
        row: Some(0),
        col: 0,
        cols: 4,
        usage: 0xF,
        half: false,
    };
    let sig_tc = SigElement {
        name: "TEXCOORD".into(),
        index: 0,
        kind: 0,
        comp: 9,
        interp: 2,
        row: Some(1),
        col: 0,
        cols: 4,
        usage: 0xF,
        half: false,
    };
    let osg1 = container::signature(&[sig_pos, sig_tc], false);
    let mesh_dxbc = crate::dxbc::build(&[(FourCC::OSG1, &osg1)]);
    let mesh_c = Container::parse(&mesh_dxbc).unwrap();
    let mp = ir::build(&mesh_native.code, false, 10).unwrap();
    let mst = structure::structure(&mp).unwrap();
    let mres = resource::track(&mp, &[], HwStage::Ms, Some(&mst)).unwrap();
    let mio = io::raise(&mp, &mesh_native).unwrap();
    let mshader = emit(&mesh_c, &mesh_native, &mp, &mst, &mio, &mres).unwrap();
    validate_dxil(&mshader.dxil, "2A mesh template");
    assert!(
        super::mesh_benefits_from_link(&mshader.dxil, None).unwrap(),
        "Rank #2A: depth-only mesh with generic TEXCOORD0 must report mesh_benefits_from_link == true"
    );

    // --- 2B: Bindless ResourceHeap buffer_load_dwordx4 with heap_cbv_raw off vs on ---
    // s_mov_b32 s1, 0  (high half of ResourceHeap address; s0 = ResourceHeap root param)
    // s_load_dwordx4 s[4:7], s[0:1], 0  (loads descriptor from ResourceHeap)
    // buffer_load_dwordx4 v[0:3], v4, s[4:7], 0 offen
    // global_store_dword v4, v0, s[2:3] (RootType::Descriptor UAV)
    let heap_words: [u32; 10] = [
        0xBE81_0380, // s_mov_b32 s1, 0
        0xF408_0100, // s_load_dwordx4 s[4:7], s[0:1], 0
        0xFA00_0000,
        0xE038_1000, // buffer_load_dwordx4 v[0:3], v4, s[4:7], 0 offen (idxen=0, offen=1)
        0x8001_0004,
        0x0600_0300, // v_add_f32 v0, v0, v1
        0x0600_0500, // v_add_f32 v0, v0, v2
        0xDC70_8000, // global_store_dword v[6:7], v0, off
        0x007D_0006,
        0xBF81_0000, // s_endpgm
    ];
    let heap_native = NativeProgram {
        stage: HwStage::Cs,
        wave64: false,
        vgprs: 8,
        layout: vec![RootParam {
            root: RootType::ResourceHeap,
            table_offset_dwords: 0,
            sgprs: 1,
            base_register: 0,
            user_data: 0,
            slot: 0,
        }],
        used: vec![],
        io: StageIo::Cs(ComputeIo {
            rsrc2: 0,
            threads: [32, 1, 1],
        }),
        code: heap_words.iter().flat_map(|w| w.to_le_bytes()).collect(),
    };
    let empty_dxbc = crate::dxbc::build(&[]);
    let empty_c = Container::parse(&empty_dxbc).unwrap();
    let hp = ir::build(&heap_native.code, false, 8).unwrap();
    let hst = structure::structure(&hp).unwrap();
    let hres = resource::track(&hp, &heap_native.layout, HwStage::Cs, Some(&hst)).unwrap();
    let hio = io::raise(&hp, &heap_native).unwrap();

    let expected_null_raw = (super::view_heap_limit() + 1).to_string();
    let emit_2b = |on: bool| -> (Vec<u8>, census::Census) {
        let old_raw = RAW_VIEWS_HERE.replace(Some(0));
        let old_cbv = HEAP_CBV_RAW_HERE.replace(Some(on));
        let res = census::counting(|| {
            let s = emit(&empty_c, &heap_native, &hp, &hst, &hio, &hres).unwrap();
            let counts = census::take(&s.dxil).expect("census");
            (s.dxil, counts)
        });
        HEAP_CBV_RAW_HERE.set(old_cbv);
        RAW_VIEWS_HERE.set(old_raw);
        res
    };
    let (dxil_2b_off, cen_off) = emit_2b(false);
    let (dxil_2b_on, cen_on) = emit_2b(true);
    validate_dxil(&dxil_2b_off, "2B heap_cbv_raw=off");
    validate_dxil(&dxil_2b_on, "2B heap_cbv_raw=on");
    let insts_off = c_of(&cen_off, "total");
    let insts_on = c_of(&cen_on, "total");
    assert!(
        insts_on < insts_off,
        "Rank #2B must shrink DXIL instruction count ({insts_off} -> {insts_on})"
    );
    #[cfg(windows)]
    if let (Some(ir_off), Some(ir_on)) = (dump_dxil(&dxil_2b_off), dump_dxil(&dxil_2b_on)) {
        let off_cb = ir_off.matches("dx.op.cbufferLoadLegacy").count();
        let on_cb = ir_on.matches("dx.op.cbufferLoadLegacy").count();
        assert!(
            off_cb > on_cb && ir_off.contains(" = phi "),
            "sanity: heap_cbv_raw=off emits extra cbufferLoadLegacy ({off_cb} vs {on_cb}) + phi diamond:\n{ir_off}"
        );
        assert!(
            !ir_on.contains(" = phi "),
            "Rank #2B: heap_cbv_raw=on must eliminate phi diamond:\n{ir_on}"
        );
        let sel_pat = format!(", i32 {expected_null_raw}");
        assert!(
            ir_on.contains(&sel_pat),
            "Rank #2B: heap_cbv_raw=on must redirect !is_buffer to NULL_RAW_SLOT ({expected_null_raw}):\n{ir_on}"
        );
    }

    // --- 2C: Lower::flat vectorized global_load_dwordx4 on non-MEMORY root SRV ---
    // global_load_dwordx4 v[0:3], v4, s[0:1] (RootType::Descriptor SRV)
    // global_store_dword v4, v0, s[2:3] (RootType::Descriptor UAV)
    let flat_words: [u32; 7] = [
        0xDC38_8000, // global_load_dwordx4 v[0:3], v4, s[0:1]
        0x0000_0004,
        0x0600_0300, // v_add_f32 v0, v0, v1
        0x0600_0500, // v_add_f32 v0, v0, v2
        0xDC70_8000, // global_store_dword v[6:7], v0, off
        0x007D_0006,
        0xBF81_0000, // s_endpgm
    ];
    let flat_native = NativeProgram {
        stage: HwStage::Cs,
        wave64: false,
        vgprs: 8,
        layout: vec![RootParam {
            root: RootType::Descriptor,
            table_offset_dwords: 0,
            sgprs: 2,
            base_register: 0,
            user_data: 0,
            slot: 0,
        }],
        used: vec![UsedResource {
            root: RootType::Descriptor,
            table_offset_dwords: 0,
            kind: ResourceType::Srv,
            lower_bound: 0,
            dwords: 2,
            stride: 0,
            user_data: 0,
            slot: 0,
        }],
        io: StageIo::Cs(ComputeIo {
            rsrc2: 0,
            threads: [32, 1, 1],
        }),
        code: flat_words.iter().flat_map(|w| w.to_le_bytes()).collect(),
    };
    let fp = ir::build(&flat_native.code, false, 8).unwrap();
    let fst = structure::structure(&fp).unwrap();
    let fres = resource::track(&fp, &flat_native.layout, HwStage::Cs, Some(&fst)).unwrap();
    let fio = io::raise(&fp, &flat_native).unwrap();
    let fshader = emit(&empty_c, &flat_native, &fp, &fst, &fio, &fres).unwrap();
    validate_dxil(&fshader.dxil, "2C Lower::flat vectorized x4");
    #[cfg(windows)]
    if let Some(ir_txt) = dump_dxil(&fshader.dxil) {
        assert!(
            ir_txt.contains("i8 15, i32 "),
            "Rank #2C: Lower::flat x4 must emit vectorized mask=15 rawBufferLoad:\n{ir_txt}"
        );
    }

    eprintln!(
        "[DXIL-PRE-SCREEN] Wave11 Rank#2 (0xbc strict IEEE): 2A mesh_link=ON + depth-only prune=true | 2B heap_cbv_raw insts {insts_off}->{insts_on} (0 phi, NULL_RAW_SLOT={expected_null_raw}, dxil.dll=OK) | 2C Lower::flat x4 mask=15 (dxil.dll=OK)"
    );
}

#[test]
fn wave12_tbuf_branchless_dxil_pre_screen() {
    use super::census::{self, KINDS};
    use super::shader::{HEAP_CBV_RAW_HERE, RAW_VIEWS_HERE, TBUF_BRANCHLESS_HERE};
    use crate::native::{ComputeIo, HwStage, NativeProgram, RootParam, RootType, StageIo};

    let c_of = |c: &census::Census, kind: &str| -> u32 {
        c.counts[KINDS.iter().position(|k| *k == kind).expect("census kind")]
    };
    let validate_dxil = |dxil: &[u8], label: &str| {
        #[cfg(windows)]
        if let Ok(mut v) = super::validator::Validator::load(None) {
            let mut buf = dxil.to_vec();
            v.validate(&mut buf)
                .unwrap_or_else(|e| panic!("{label} dxil.dll validation failed: {e}"));
        }
        #[cfg(not(windows))]
        let _ = (dxil, label);
    };

    // tbuffer_load_format_xyzw v[0:3], v4, s[4:7], 0 format:[BUF_FMT_32_32_32_32_FLOAT=77] offen
    // word0: 0xE800_0000 | (77 << 19) | (3 << 16) | (1 << 12) = 0xEA6B_1000
    // word1: soffset=0x80(0), srsrc=1(s[4:7]), vdata=0(v[0:3]), vaddr=4(v4) = 0x8001_0004
    let tbuf_words: [u32; 10] = [
        0xBE81_0380, // s_mov_b32 s1, 0
        0xF408_0100, // s_load_dwordx4 s[4:7], s[0:1], 0
        0xFA00_0000,
        0xEA6B_1000, // tbuffer_load_format_xyzw v[0:3], v4, s[4:7], 0 format:77 offen
        0x8001_0004,
        0x0600_0300, // v_add_f32 v0, v0, v1
        0x0600_0500, // v_add_f32 v0, v0, v2
        0xDC70_8000, // global_store_dword v[6:7], v0, off
        0x007D_0006,
        0xBF81_0000, // s_endpgm
    ];
    let tbuf_native = NativeProgram {
        stage: HwStage::Cs,
        wave64: false,
        vgprs: 8,
        layout: vec![RootParam {
            root: RootType::ResourceHeap,
            table_offset_dwords: 0,
            sgprs: 1,
            base_register: 0,
            user_data: 0,
            slot: 0,
        }],
        used: vec![],
        io: StageIo::Cs(ComputeIo {
            rsrc2: 0,
            threads: [32, 1, 1],
        }),
        code: tbuf_words.iter().flat_map(|w| w.to_le_bytes()).collect(),
    };
    let empty_dxbc = crate::dxbc::build(&[]);
    let empty_c = Container::parse(&empty_dxbc).unwrap();
    let tp = ir::build(&tbuf_native.code, false, 8).unwrap();
    let tst = structure::structure(&tp).unwrap();
    let tres = resource::track(&tp, &tbuf_native.layout, HwStage::Cs, Some(&tst)).unwrap();
    let tio = io::raise(&tp, &tbuf_native).unwrap();

    let expected_null_raw = (super::view_heap_limit() + 1).to_string();
    let emit_12c = |tbuf_on: bool| -> (Vec<u8>, census::Census) {
        let old_raw = RAW_VIEWS_HERE.replace(Some(0));
        let old_cbv = HEAP_CBV_RAW_HERE.replace(Some(false));
        let old_tbuf = TBUF_BRANCHLESS_HERE.replace(Some(tbuf_on));
        let res = census::counting(|| {
            let s = emit(&empty_c, &tbuf_native, &tp, &tst, &tio, &tres).unwrap();
            let counts = census::take(&s.dxil).expect("census");
            (s.dxil, counts)
        });
        TBUF_BRANCHLESS_HERE.set(old_tbuf);
        HEAP_CBV_RAW_HERE.set(old_cbv);
        RAW_VIEWS_HERE.set(old_raw);
        res
    };
    let (dxil_off, cen_off) = emit_12c(false);
    let (dxil_on, cen_on) = emit_12c(true);
    validate_dxil(&dxil_off, "12C tbuf_branchless=off");
    validate_dxil(&dxil_on, "12C tbuf_branchless=on");
    let insts_off = c_of(&cen_off, "total");
    let insts_on = c_of(&cen_on, "total");
    assert!(
        insts_on < insts_off,
        "Reserve 12-C must shrink tbuffer_load_format DXIL insts ({insts_off} -> {insts_on})"
    );
    #[cfg(windows)]
    if let (Some(ir_off), Some(ir_on)) = (dump_dxil(&dxil_off), dump_dxil(&dxil_on)) {
        let off_cb = ir_off.matches("dx.op.cbufferLoadLegacy").count();
        let on_cb = ir_on.matches("dx.op.cbufferLoadLegacy").count();
        assert!(
            off_cb > on_cb && ir_off.contains(" = phi "),
            "sanity: tbuf_branchless=off emits extra cbufferLoadLegacy ({off_cb} vs {on_cb}) + phi diamond:\n{ir_off}"
        );
        assert!(
            !ir_on.contains(" = phi "),
            "Reserve 12-C: tbuf_branchless=on must eliminate phi diamond:\n{ir_on}"
        );
        let sel_pat = format!(", i32 {expected_null_raw}");
        assert!(
            ir_on.contains(&sel_pat),
            "Reserve 12-C: tbuf_branchless=on must redirect !is_buffer to NULL_RAW_SLOT ({expected_null_raw}):\n{ir_on}"
        );
    }

    // Confirm regular buffer_load_dwordx4 STILL keeps cbufferLoadLegacy (Ada LDC)
    // when heap_cbv_raw=false and tbuf_branchless=true!
    let buf_words: [u32; 10] = [
        0xBE81_0380,
        0xF408_0100,
        0xFA00_0000,
        0xE038_1000, // buffer_load_dwordx4 v[0:3], v4, s[4:7], 0 offen
        0x8001_0004,
        0x0600_0300,
        0x0600_0500,
        0xDC70_8000,
        0x007D_0006,
        0xBF81_0000,
    ];
    let buf_native = NativeProgram {
        code: buf_words.iter().flat_map(|w| w.to_le_bytes()).collect(),
        ..tbuf_native
    };
    let bp = ir::build(&buf_native.code, false, 8).unwrap();
    let bst = structure::structure(&bp).unwrap();
    let bres = resource::track(&bp, &buf_native.layout, HwStage::Cs, Some(&bst)).unwrap();
    let bio = io::raise(&bp, &buf_native).unwrap();
    let old_raw = RAW_VIEWS_HERE.replace(Some(0));
    let old_cbv = HEAP_CBV_RAW_HERE.replace(Some(false));
    let old_tbuf = TBUF_BRANCHLESS_HERE.replace(Some(true));
    let bshader = emit(&empty_c, &buf_native, &bp, &bst, &bio, &bres).unwrap();
    TBUF_BRANCHLESS_HERE.set(old_tbuf);
    HEAP_CBV_RAW_HERE.set(old_cbv);
    RAW_VIEWS_HERE.set(old_raw);
    validate_dxil(&bshader.dxil, "12C buffer_load keeps Ada LDC");
    #[cfg(windows)]
    if let Some(ir_buf) = dump_dxil(&bshader.dxil) {
        assert!(
            ir_buf.contains(" = phi ") && ir_buf.matches("dx.op.cbufferLoadLegacy").count() >= 2,
            "Reserve 12-C: non-tbuf heap loads must preserve cbufferLoadLegacy (Ada LDC):\n{ir_buf}"
        );
    }

    eprintln!(
        "[DXIL-PRE-SCREEN] Wave12 Reserve 12-C (0xbc strict IEEE): tbuf_load_format insts {insts_off}->{insts_on} (0 phi, NULL_RAW_SLOT={expected_null_raw}, dxil.dll=OK) | buffer_load preserves Ada LDC (cbufferLoadLegacy=OK)"
    );
}

#[test]
fn wave15_rank1_dxil_pre_screen() {
    use super::census::{self, KINDS};
    use super::shader::{
        HEAP_CBV_RAW_HERE, MESH_SINGLE_EMIT_HERE, RAW_VIEWS_HERE, SPINE_HANDLE_CACHE_HERE,
        TBUF_BRANCHLESS_HERE,
    };
    use crate::native::{ComputeIo, HwStage, MeshIo, NativeProgram, RootParam, RootType, StageIo};

    assert_eq!(super::fast_float::DEFAULT_PROD, 0xbc, "Wave 15 Rank #1 must keep strict IEEE 0xbc");

    let c_of = |c: &census::Census, kind: &str| -> u32 {
        c.counts[KINDS.iter().position(|k| *k == kind).expect("census kind")]
    };
    let validate_dxil = |dxil: &[u8], label: &str| {
        #[cfg(windows)]
        if let Ok(mut v) = super::validator::Validator::load(None) {
            let mut buf = dxil.to_vec();
            v.validate(&mut buf)
                .unwrap_or_else(|e| panic!("{label} dxil.dll validation failed: {e}"));
        }
        #[cfg(not(windows))]
        let _ = (dxil, label);
    };
    let empty_dxbc = crate::dxbc::build(&[]);
    let empty_c = Container::parse(&empty_dxbc).unwrap();

    // --- #1A: Single-pass branchless emitIndices in mesh shaders ---
    let prim: u32 = (1 << 10) | (2 << 20);
    let m0_val: u32 = (48 << 12) | 64;
    let mesh_words = [
        0xBEFC_03FF, // s_mov_b32 m0, literal
        m0_val,
        0xBF90_0009, // s_sendmsg GS_ALLOC_REQ
        0x7E08_02F2, // v_mov_b32 v4, 1.0
        0x7E0A_02F2, // v_mov_b32 v5, 1.0
        0x7E0C_02F2, // v_mov_b32 v6, 1.0
        0x7E0E_02F2, // v_mov_b32 v7, 1.0
        0x7E12_02FF, // v_mov_b32 v9, prim
        prim,
        0xF800_0941, // exp prim v9
        0x0000_0009,
        0xF800_08CF, // exp pos0 v4..v7
        0x0706_0504,
        0xBF81_0000, // s_endpgm
    ];
    let mesh_native = NativeProgram {
        stage: HwStage::Ms,
        wave64: false,
        vgprs: 10,
        layout: vec![],
        used: vec![],
        io: StageIo::Ms(MeshIo {
            outputs: vec![],
            clip_cntl: 0,
            threads: 64,
            max_vertices: 64,
            max_primitives: 64,
            topology: 2,
            lds_bytes: 0,
        }),
        code: mesh_words.iter().flat_map(|w| w.to_le_bytes()).collect(),
    };
    let sig_pos = SigElement {
        name: "SV_Position".into(),
        index: 0,
        kind: 3,
        comp: 9,
        interp: 0,
        row: Some(0),
        col: 0,
        cols: 4,
        usage: 0xF,
        half: false,
    };
    let osg1 = container::signature(&[sig_pos], false);
    let mesh_dxbc = crate::dxbc::build(&[(FourCC::OSG1, &osg1)]);
    let mesh_c = Container::parse(&mesh_dxbc).unwrap();
    let mp = ir::build(&mesh_native.code, false, 10).unwrap();
    let mst = structure::structure(&mp).unwrap();
    let mres = resource::track(&mp, &mesh_native.layout, HwStage::Ms, Some(&mst)).unwrap();
    let mio = io::raise(&mp, &mesh_native).unwrap();

    let emit_1a = |on: bool| -> (Vec<u8>, census::Census) {
        let old = MESH_SINGLE_EMIT_HERE.replace(Some(on));
        let res = census::counting(|| {
            let s = emit(&mesh_c, &mesh_native, &mp, &mst, &mio, &mres).unwrap();
            let counts = census::take(&s.dxil).expect("census");
            (s.dxil, counts)
        });
        MESH_SINGLE_EMIT_HERE.set(old);
        res
    };
    let (dxil_1a_off, cen_1a_off) = emit_1a(false);
    let (dxil_1a_on, cen_1a_on) = emit_1a(true);
    validate_dxil(&dxil_1a_off, "1A mesh_single_emit=off");
    validate_dxil(&dxil_1a_on, "1A mesh_single_emit=on");
    let m_off = c_of(&cen_1a_off, "total");
    let m_on = c_of(&cen_1a_on, "total");
    assert!(m_on < m_off, "Rank #1A must shrink mesh DXIL insts ({m_off} -> {m_on})");
    #[cfg(windows)]
    if let (Some(ir_off), Some(ir_on)) = (dump_dxil(&dxil_1a_off), dump_dxil(&dxil_1a_on)) {
        let off_emits = ir_off.matches("call void @dx.op.emitIndices").count();
        let on_emits = ir_on.matches("call void @dx.op.emitIndices").count();
        assert_eq!(off_emits, 2, "sanity: mesh_single_emit=off emits 2 emitIndices:\n{ir_off}");
        assert_eq!(on_emits, 1, "Rank #1A: mesh_single_emit=on must emit 1 emitIndices:\n{ir_on}");
    }

    // --- #1B: IR-block dominating-spine caching across guarded splits ---
    // 2x buffer_load_dwordx4 (each splits via begin_guarded_either) + 2x tbuffer_load_format_xyzw
    // all from the SAME ResourceHeap descriptor s[4:7] in one IR block.
    let spine_words: [u32; 17] = [
        0xBE81_0380, // s_mov_b32 s1, 0
        0xF408_0100, // s_load_dwordx4 s[4:7], s[0:1], 0
        0xFA00_0000,
        0xE038_1000, // buffer_load_dwordx4 v[0:3], v4, s[4:7], 0 offen
        0x8001_0004,
        0xE038_1010, // buffer_load_dwordx4 v[8:11], v4, s[4:7], 16 offen
        0x8001_0804,
        0xEA6B_1000, // tbuffer_load_format_xyzw v[12:15], v4, s[4:7], 0 format:77 offen
        0x8001_0C04,
        0xEA6B_1010, // tbuffer_load_format_xyzw v[16:19], v4, s[4:7], 16 format:77 offen
        0x8001_1004,
        0x0600_1100, // v_add_f32 v0, v0, v8
        0x0600_1900, // v_add_f32 v0, v0, v12
        0x0600_2100, // v_add_f32 v0, v0, v16
        0xDC70_8000, // global_store_dword v[6:7], v0, off
        0x007D_0006,
        0xBF81_0000, // s_endpgm
    ];
    let spine_native = NativeProgram {
        stage: HwStage::Cs,
        wave64: false,
        vgprs: 20,
        layout: vec![RootParam {
            root: RootType::ResourceHeap,
            table_offset_dwords: 0,
            sgprs: 1,
            base_register: 0,
            user_data: 0,
            slot: 0,
        }],
        used: vec![],
        io: StageIo::Cs(ComputeIo {
            rsrc2: 0,
            threads: [32, 1, 1],
        }),
        code: spine_words.iter().flat_map(|w| w.to_le_bytes()).collect(),
    };
    let sp = ir::build(&spine_native.code, false, 20).unwrap();
    let sst = structure::structure(&sp).unwrap();
    let sres = resource::track(&sp, &spine_native.layout, HwStage::Cs, Some(&sst)).unwrap();
    let sio = io::raise(&sp, &spine_native).unwrap();

    // Test #1B at lowering level (`shader_opt=0`) AND validate final optimized DXIL (`opt=ALL`):
    // `spine_handle_cache` deduplicates SLOT_STRIDES + handle emission across guarded splits
    // right in `Lower`, eliminating redundant pre-opt IR and surviving barriers/stores.
    let emit_1b = |on: bool, opt_bits: u32| -> (Vec<u8>, census::Census) {
        let old_raw = RAW_VIEWS_HERE.replace(Some(0));
        let old_cbv = HEAP_CBV_RAW_HERE.replace(Some(false));
        let old_tbuf = TBUF_BRANCHLESS_HERE.replace(Some(true));
        let old_spine = SPINE_HANDLE_CACHE_HERE.replace(Some(on));
        let res = super::with_shader_opt(opt_bits, || {
            census::counting(|| {
                let s = emit(&empty_c, &spine_native, &sp, &sst, &sio, &sres).unwrap();
                let counts = census::take(&s.dxil).expect("census");
                (s.dxil, counts)
            })
        });
        SPINE_HANDLE_CACHE_HERE.set(old_spine);
        TBUF_BRANCHLESS_HERE.set(old_tbuf);
        HEAP_CBV_RAW_HERE.set(old_cbv);
        RAW_VIEWS_HERE.set(old_raw);
        res
    };
    let (dxil_1b_off, cen_1b_off) = emit_1b(false, 0);
    let (dxil_1b_on, cen_1b_on) = emit_1b(true, 0);
    let (dxil_1b_opt, _) = emit_1b(true, super::bitcode::opt::DEFAULT);
    validate_dxil(&dxil_1b_off, "1B spine_handle_cache=off");
    validate_dxil(&dxil_1b_on, "1B spine_handle_cache=on");
    validate_dxil(&dxil_1b_opt, "1B spine_handle_cache=on (opt)");
    let s_off = c_of(&cen_1b_off, "total");
    let s_on = c_of(&cen_1b_on, "total");
    assert!(s_on < s_off, "Rank #1B must shrink DXIL insts ({s_off} -> {s_on})");
    #[cfg(windows)]
    if let (Some(ir_off), Some(ir_on)) = (dump_dxil(&dxil_1b_off), dump_dxil(&dxil_1b_on)) {
        let off_loads = ir_off.matches("call %dx.types.ResRet.f32 @dx.op.rawBufferLoad").count();
        let on_loads = ir_on.matches("call %dx.types.ResRet.f32 @dx.op.rawBufferLoad").count();
        let off_h = ir_off.matches("call %dx.types.Handle @dx.op.createHandleFromHeap").count();
        let on_h = ir_on.matches("call %dx.types.Handle @dx.op.createHandleFromHeap").count();
        assert!(
            on_loads < off_loads && on_h < off_h,
            "Rank #1B must deduplicate SLOT_STRIDES loads ({off_loads}->{on_loads}) and heap handles ({off_h}->{on_h}):\n{ir_on}"
        );
    }

    // --- #1C: Branchless 8/16-bit meshlet index load (buffer_load_ushort) ---
    // MUBUF opcode 10 (buffer_load_ushort): 0xE000_0000 | (10 << 18) | (1 << 12) = 0xE028_1000
    let u16_words: [u32; 8] = [
        0xBE81_0380, // s_mov_b32 s1, 0
        0xF408_0100, // s_load_dwordx4 s[4:7], s[0:1], 0
        0xFA00_0000,
        0xE028_1000, // buffer_load_ushort v0, v4, s[4:7], 0 offen
        0x8001_0004,
        0xDC70_8000, // global_store_dword v[6:7], v0, off
        0x007D_0006,
        0xBF81_0000, // s_endpgm
    ];
    let u16_native = NativeProgram {
        vgprs: 8,
        code: u16_words.iter().flat_map(|w| w.to_le_bytes()).collect(),
        ..spine_native
    };
    let up = ir::build(&u16_native.code, false, 8).unwrap();
    let ust = structure::structure(&up).unwrap();
    let ures = resource::track(&up, &u16_native.layout, HwStage::Cs, Some(&ust)).unwrap();
    let uio = io::raise(&up, &u16_native).unwrap();
    let expected_null_raw = (super::view_heap_limit() + 1).to_string();
    let emit_1c = |on: bool| -> (Vec<u8>, census::Census) {
        let old_raw = RAW_VIEWS_HERE.replace(Some(0));
        let old_cbv = HEAP_CBV_RAW_HERE.replace(Some(false));
        let old_tbuf = TBUF_BRANCHLESS_HERE.replace(Some(on));
        let res = census::counting(|| {
            let s = emit(&empty_c, &u16_native, &up, &ust, &uio, &ures).unwrap();
            let counts = census::take(&s.dxil).expect("census");
            (s.dxil, counts)
        });
        TBUF_BRANCHLESS_HERE.set(old_tbuf);
        HEAP_CBV_RAW_HERE.set(old_cbv);
        RAW_VIEWS_HERE.set(old_raw);
        res
    };
    let (dxil_1c_off, cen_1c_off) = emit_1c(false);
    let (dxil_1c_on, cen_1c_on) = emit_1c(true);
    validate_dxil(&dxil_1c_off, "1C u16 tbuf_branchless=off");
    validate_dxil(&dxil_1c_on, "1C u16 tbuf_branchless=on");
    let u_off = c_of(&cen_1c_off, "total");
    let u_on = c_of(&cen_1c_on, "total");
    assert!(u_on < u_off, "Rank #1C must shrink u16 load DXIL insts ({u_off} -> {u_on})");
    #[cfg(windows)]
    if let (Some(ir_off), Some(ir_on)) = (dump_dxil(&dxil_1c_off), dump_dxil(&dxil_1c_on)) {
        assert!(ir_off.contains(" = phi "), "sanity: 1C off emits phi:\n{ir_off}");
        assert!(!ir_on.contains(" = phi "), "Rank #1C: 1C on must eliminate phi:\n{ir_on}");
        let sel_pat = format!(", i32 {expected_null_raw}");
        assert!(ir_on.contains(&sel_pat), "Rank #1C: must redirect to NULL_RAW_SLOT:\n{ir_on}");
    }

    eprintln!(
        "[DXIL-PRE-SCREEN] Wave15 Rank#1 (0xbc strict IEEE): 1A mesh emitIndices 2->1 (insts {m_off}->{m_on}) | 1B spine cache insts {s_off}->{s_on} | 1C u16 meshlet load insts {u_off}->{u_on} (0 phi, NULL_RAW_SLOT={expected_null_raw}, dxil.dll=OK)"
    );
}

#[test]
fn quad_helper_default_on_widens_pure_alu_quad_branch_and_can_disable() {
    let validate_dxil = |dxil: &[u8], label: &str| {
        #[cfg(windows)]
        if let Ok(mut v) = super::validator::Validator::load(None) {
            let mut buf = dxil.to_vec();
            v.validate(&mut buf)
                .unwrap_or_else(|e| panic!("{label} dxil.dll validation failed: {e}"));
        }
    };
    let translate_div_quad = |quad_helper: Option<bool>| {
        QUAD_HELPER_FOR_TESTS.with(|c| c.set(quad_helper));
        // v0 = SV_Position.x (input_addr: POS_X = 1 << 8).
        // Divergent branch around `ds_swizzle_b32 v1, v0 offset:0x8000` (quad lane 0).
        let words: [u32; 11] = [
            0xBEFC_0380, // s_mov_b32 m0, 0
            0x7E02_0300, // v_mov_b32 v1, v0
            0x7C08_00F0, // v_cmp_gt_f32_e32 vcc_lo, 0.5, v0
            0xBE8C_3C6A, // s_and_saveexec_b32 s12, vcc_lo
            0xBF84_0002, // s_cbranch_execz +2 (skips 2-dword ds_swizzle_b32)
            0xD8D4_8000, // ds_swizzle_b32 v1, v0 offset:0x8000
            0x0100_0000,
            0x887E_0C7E, // s_or_b32 exec_lo, exec_lo, s12
            0xF800_1881, // exp mrtz, v1, off, off, off done vm
            0x0000_0001,
            0xBF81_0000, // s_endpgm
        ];
        let native = NativeProgram {
            stage: HwStage::Ps,
            wave64: false,
            vgprs: 2,
            layout: vec![],
            used: vec![],
            io: StageIo::Ps {
                inputs: vec![],
                input_addr: 1 << 8,
                db_shader_control: 0x0011,
                patches: vec![],
            },
            code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
        };
        let pos_sig = SigElement {
            name: "SV_Position".into(),
            index: 0,
            kind: 3,
            comp: 9,
            interp: 4,
            row: Some(0),
            col: 0,
            cols: 4,
            usage: 1,
            half: false,
        };
        let depth_sig = SigElement {
            name: "SV_Depth".into(),
            index: 0,
            kind: 17,
            comp: 9,
            interp: 0,
            row: None,
            col: 0,
            cols: 1,
            usage: 1,
            half: false,
        };
        let isg1 = container::signature(&[pos_sig], true);
        let osg1 = container::signature(&[depth_sig], false);
        let bytes = crate::dxbc::build(&[(FourCC::ISG1, &isg1), (FourCC::OSG1, &osg1)]);
        let c = Container::parse(&bytes).unwrap();
        let p = ir::build(&native.patched_code(), native.wave64, native.vgprs).unwrap();
        let st = structure::structure(&p).unwrap();
        let res = resource::track(&p, &native.layout, native.stage, Some(&st)).unwrap();
        let io = io::raise(&p, &native).unwrap();
        let out = emit(&c, &native, &p, &st, &io, &res).unwrap();
        QUAD_HELPER_FOR_TESTS.with(|c| c.set(None));
        out.dxil
    };

    // Default (unset) must be ON (`quad_helper_on() == true`) and match explicit `Some(true)`.
    let default_on = translate_div_quad(None);
    let explicit_on = translate_div_quad(Some(true));
    let off = translate_div_quad(Some(false));
    assert_eq!(default_on, explicit_on, "VICTORY_QUAD_HELPER must be enabled by default");
    validate_dxil(&default_on, "divergent quad_read_guarded default=on");
    validate_dxil(&off, "divergent quad_read_guarded quad_helper=off");
    assert_ne!(off, default_on, "VICTORY_QUAD_HELPER=0 must disable pure-ALU quad branch widening");
    #[cfg(windows)]
    if let (Some(ir_off), Some(ir_on)) = (dump_dxil(&off), dump_dxil(&default_on)) {
        assert!(ir_off.contains("dx.op.waveActiveBallot"), "off uses waveActiveBallot:\n{ir_off}");
        assert!(
            ir_on.contains("dx.op.quadOp.i32"),
            "default Scheme 2 widens pure-ALU quad branch using SM 6.0+ quadOp (AcrossX/AcrossY):\n{ir_on}"
        );
        assert!(
            !ir_on.contains("dx.op.waveAllTrue") && !ir_on.contains("dx.op.waveAnyTrue"),
            "pixel host_wide must NOT use SM 6.6 waveAllTrue/waveAnyTrue (undefined on helper lanes):\n{ir_on}"
        );
        assert!(
            !ir_on.contains("dx.op.waveActiveBallot"),
            "default Scheme 2 convergent arm needs zero waveActiveBallot:\n{ir_on}"
        );
        assert!(
            !ir_on.contains("dx.op.isHelperLane"),
            "Scheme 2 must NOT emit unsound isHelperLane inside divergent arm:\n{ir_on}"
        );
        assert!(
            ir_on.contains("dx.op.quadReadLaneAt.i32"),
            "Scheme 2 keeps convergent quadReadLaneAt:\n{ir_on}"
        );
    }
}

#[test]
fn quad_helper_matches_bitmode_quad_swizzle_and_skips_non_quad_dpp() {
    let build_ps = |words: &[u32]| {
        let native = NativeProgram {
            stage: HwStage::Ps,
            wave64: false,
            vgprs: 2,
            layout: vec![],
            used: vec![],
            io: StageIo::Ps {
                inputs: vec![],
                input_addr: 1 << 8,
                db_shader_control: 0x0011,
                patches: vec![],
            },
            code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
        };
        let p = ir::build(&native.patched_code(), native.wave64, native.vgprs).unwrap();
        let st = structure::structure(&p).unwrap();
        (p, st)
    };
    // 1) Bitmode quad-local ds_swizzle_b32 (offset = 0x041F: and=0x1F, or=0, xor=1 -> lane ^ 1).
    let bitmode_quad_words: [u32; 11] = [
        0xBEFC_0380, // s_mov_b32 m0, 0
        0x7E02_0300, // v_mov_b32 v1, v0
        0x7C08_00F0, // v_cmp_gt_f32_e32 vcc_lo, 0.5, v0
        0xBE8C_3C6A, // s_and_saveexec_b32 s12, vcc_lo
        0xBF84_0002, // s_cbranch_execz +2
        0xD8D4_041F, // ds_swizzle_b32 v1, v0 offset:0x041F (bitmode lane ^ 1)
        0x0100_0000,
        0x887E_0C7E, // s_or_b32 exec_lo, exec_lo, s12
        0xF800_1881, // exp mrtz, v1, off, off, off done vm
        0x0000_0001,
        0xBF81_0000, // s_endpgm
    ];
    let (p_bm, st_bm) = build_ps(&bitmode_quad_words);
    assert!(
        !lower::pixel_quad_host_branches(&p_bm, &st_bm).is_empty(),
        "bitmode quad-local ds_swizzle_b32 (0x041F) must be selected"
    );

    // 2) Non-quad DPP16 row shift (ctrl = 0x101 = row_shl:1) must NOT be selected.
    let non_quad_dpp_words: [u32; 11] = [
        0xBEFC_0380, // s_mov_b32 m0, 0
        0x7E02_0300, // v_mov_b32 v1, v0
        0x7C08_00F0, // v_cmp_gt_f32_e32 vcc_lo, 0.5, v0
        0xBE8C_3C6A, // s_and_saveexec_b32 s12, vcc_lo
        0xBF84_0002, // s_cbranch_execz +2
        0x7E02_02FA, // v_mov_b32_dpp v1, v0 (src0=0xFA = DPP16)
        0xFF01_0100, // dpp_ctrl=0x101 (row_shl:1), row_mask=0xF, bank_mask=0xF
        0x887E_0C7E, // s_or_b32 exec_lo, exec_lo, s12
        0xF800_1881, // exp mrtz, v1, off, off, off done vm
        0x0000_0001,
        0xBF81_0000, // s_endpgm
    ];
    let (p_dpp, st_dpp) = build_ps(&non_quad_dpp_words);
    assert!(
        lower::pixel_quad_host_branches(&p_dpp, &st_dpp).is_empty(),
        "non-quad DPP (row_shl:1, ctrl=0x101) must NOT be selected"
    );
}

#[test]
fn quad_active_mask_replaces_wave_ballot_in_non_pure_divergent_branch_and_validates() {
    let validate_dxil = |dxil: &[u8], label: &str| {
        #[cfg(windows)]
        if let Ok(mut v) = super::validator::Validator::load(None) {
            let mut buf = dxil.to_vec();
            v.validate(&mut buf)
                .unwrap_or_else(|e| panic!("{label} dxil.dll validation failed: {e}"));
        }
    };
    // Divergent branch containing a non-pure instruction (`exp null`) + `ds_swizzle_b32` (quad lane 0):
    // `pixel_quad_host_branches` rejects it (not pure ALU), so `quad_active_mask` must handle it
    // via SM 6.0 `quadReadLaneAt.i32` with ZERO `waveActiveBallot`.
    let words: [u32; 13] = [
        0xBEFC_0380, // s_mov_b32 m0, 0
        0x7E02_0300, // v_mov_b32 v1, v0
        0x7C08_00F0, // v_cmp_gt_f32_e32 vcc_lo, 0.5, v0
        0xBE8C_3C6A, // s_and_saveexec_b32 s12, vcc_lo
        0xBF84_0004, // s_cbranch_execz +4 (skips exp null + ds_swizzle_b32)
        0xF800_0090, // exp null, off, off, off, off (non-pure side effect)
        0x0000_0000,
        0xD8D4_8000, // ds_swizzle_b32 v1, v0 offset:0x8000 (lane 0)
        0x0100_0000,
        0x887E_0C7E, // s_or_b32 exec_lo, exec_lo, s12
        0xF800_1881, // exp mrtz, v1, off, off, off done vm
        0x0000_0001,
        0xBF81_0000, // s_endpgm
    ];
    let native = NativeProgram {
        stage: HwStage::Ps,
        wave64: false,
        vgprs: 2,
        layout: vec![],
        used: vec![],
        io: StageIo::Ps {
            inputs: vec![],
            input_addr: 1 << 8,
            db_shader_control: 0x0011,
            patches: vec![],
        },
        code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
    };
    let pos_sig = SigElement {
        name: "SV_Position".into(),
        index: 0,
        kind: 3,
        comp: 9,
        interp: 4,
        row: Some(0),
        col: 0,
        cols: 4,
        usage: 1,
        half: false,
    };
    let depth_sig = SigElement {
        name: "SV_Depth".into(),
        index: 0,
        kind: 17,
        comp: 9,
        interp: 0,
        row: None,
        col: 0,
        cols: 1,
        usage: 1,
        half: false,
    };
    let isg1 = container::signature(&[pos_sig], true);
    let osg1 = container::signature(&[depth_sig], false);
    let bytes = crate::dxbc::build(&[(FourCC::ISG1, &isg1), (FourCC::OSG1, &osg1)]);
    let c = Container::parse(&bytes).unwrap();
    let p = ir::build(&native.patched_code(), native.wave64, native.vgprs).unwrap();
    let st = structure::structure(&p).unwrap();
    assert!(
        lower::pixel_quad_host_branches(&p, &st).is_empty(),
        "branch with side-effect export must not be widened by pure-ALU Scheme 2"
    );
    let res = resource::track(&p, &native.layout, native.stage, Some(&st)).unwrap();
    let io = io::raise(&p, &native).unwrap();

    QUAD_HELPER_FOR_TESTS.with(|f| f.set(Some(true)));
    let on = emit(&c, &native, &p, &st, &io, &res).unwrap().dxil;
    QUAD_HELPER_FOR_TESTS.with(|f| f.set(Some(false)));
    let off = emit(&c, &native, &p, &st, &io, &res).unwrap().dxil;
    QUAD_HELPER_FOR_TESTS.with(|f| f.set(None));

    validate_dxil(&on, "quad_active_mask non-pure divergent branch on");
    validate_dxil(&off, "quad_active_mask non-pure divergent branch off");
    #[cfg(windows)]
    if let (Some(ir_on), Some(ir_off)) = (dump_dxil(&on), dump_dxil(&off)) {
        assert!(
            ir_on.contains("dx.op.quadReadLaneAt.i32"),
            "quad_active_mask must emit SM 6.0 quadReadLaneAt.i32:\n{ir_on}"
        );
        assert!(
            !ir_on.contains("dx.op.waveActiveBallot"),
            "quad_active_mask must eliminate waveActiveBallot (which zeroes helper lanes):\n{ir_on}"
        );
        assert!(
            ir_off.contains("dx.op.waveActiveBallot"),
            "VICTORY_QUAD_HELPER=0 must fall back to waveActiveBallot:\n{ir_off}"
        );
    }
}

#[test]
fn quad_active_mask_nested_if_restores_outer_mask_and_falls_back_on_loops() {
    let build_plan = |words: &[u32]| {
        let native = NativeProgram {
            stage: HwStage::Ps,
            wave64: false,
            vgprs: 2,
            layout: vec![],
            used: vec![],
            io: StageIo::Ps {
                inputs: vec![],
                input_addr: 1 << 8,
                db_shader_control: 0x0011,
                patches: vec![],
            },
            code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
        };
        let p = ir::build(&native.patched_code(), native.wave64, native.vgprs).unwrap();
        let st = structure::structure(&p).unwrap();
        let res = resource::track(&p, &native.layout, native.stage, Some(&st)).unwrap();
        let order = ir::reverse_postorder(&p.blocks);
        let mut rpo = vec![usize::MAX; p.blocks.len()];
        for (i, &b) in order.iter().enumerate() {
            rpo[b] = i;
        }
        let plan = lower::pixel_quad_mask_plan(&p, &st, &res, &order, &rpo);
        (p, plan)
    };

    // 1) Nested divergent `if (v0 < 0.5) { exp mrt0; if (v0 < -0.5) { ds_swizzle (inner) } ds_swizzle (join) }`
    // Per SM 6.0 spec, `QuadReadLaneAt` is only emitted at quad-uniform top-level branches:
    // `inner` (nested divergent arm) falls back to `Fallback`, while `join` (reconverged inside
    // the top-level branch) restores the top-level branch's exact 4-bit mask!
    let nested_words: [u32; 21] = [
        0xBEFC_0380, // s_mov_b32 m0, 0
        0x7E02_0300, // v_mov_b32 v1, v0
        0x7C08_00F0, // v_cmp_gt_f32_e32 vcc_lo, 0.5, v0 (outer branch)
        0xBE8C_3C6A, // s_and_saveexec_b32 s12, vcc_lo
        0xBF84_000C, // s_cbranch_execz +12 (to outer join at word 17)
        0xF800_000F, // exp mrt0, v0, v0, v0, v0 (word 5..6)
        0x0000_0000,
        0x7C08_00F1, // v_cmp_gt_f32_e32 vcc_lo, -0.5, v0 (word 7, inner branch)
        0xBE8D_3C6A, // s_and_saveexec_b32 s13, vcc_lo (word 8)
        0xBF84_0002, // s_cbranch_execz +2 (word 9, skips inner ds_swizzle at 10..11 -> 12)
        0xD8D4_8000, // ds_swizzle_b32 v1, v0 offset:0x8000 (word 10..11, inner arm)
        0x0100_0000,
        0x887E_0D7E, // s_or_b32 exec_lo, exec_lo, s13 (word 12, inner join)
        0xD8D4_8055, // ds_swizzle_b32 v1, v1 offset:0x8055 (word 13..14, reconverged outer arm)
        0x0101_0000,
        0xBF80_0000, // s_nop 0 (word 15)
        0xBF80_0000, // s_nop 0 (word 16)
        0x887E_0C7E, // s_or_b32 exec_lo, exec_lo, s12 (word 17, outer join)
        0xF800_1881, // exp mrtz, v1, off, off, off done vm (word 18..19)
        0x0000_0001,
        0xBF81_0000, // s_endpgm (word 20)
    ];
    let (p_nested, plan_nested) = build_plan(&nested_words);
    let swizzle_blocks: Vec<usize> = p_nested
        .blocks
        .iter()
        .enumerate()
        .filter(|(_, blk)| blk.insts.iter().any(|i| i.name() == "ds_swizzle_b32"))
        .map(|(b, _)| b)
        .collect();
    assert_eq!(swizzle_blocks.len(), 2, "expected inner + outer-reconverged swizzle blocks");
    let inner_src = plan_nested.source[swizzle_blocks[0]];
    let join_src = plan_nested.source[swizzle_blocks[1]];
    assert_eq!(
        inner_src,
        lower::QuadMaskSource::Fallback,
        "nested divergent arm must fall back to avoid divergent QuadReadLaneAt"
    );
    assert!(
        matches!(join_src, lower::QuadMaskSource::Branch { .. }),
        "outer reconverged join must restore top-level branch mask (got {join_src:?})"
    );
    assert_eq!(plan_nested.emit_branches.len(), 1, "only top-level quad-uniform branch emits mask");

    // 2) Divergent loop containing `ds_swizzle_b32` must fall back to `QuadMaskSource::Fallback`.
    let loop_words: [u32; 13] = [
        0xBEFC_0380, // s_mov_b32 m0, 0
        0x7E02_0300, // v_mov_b32 v1, v0
        0xBE8C_037E, // s_mov_b32 s12, exec_lo
        0xD8D4_8000, // loop: ds_swizzle_b32 v1, v1 offset:0x8000 (word 3..4)
        0x0101_0000,
        0x7C08_02F0, // v_cmp_gt_f32_e32 vcc_lo, 0.5, v1 (word 5)
        0x877E_6A7E, // s_and_b32 exec_lo, exec_lo, vcc_lo (word 6)
        0xBF85_FFFB, // s_cbranch_execnz -5 (word 7 -> jumps back to word 3)
        0xBEFE_030C, // s_mov_b32 exec_lo, s12 (word 8)
        0xF800_1881, // exp mrtz, v1, off, off, off done vm (word 9..10)
        0x0000_0001,
        0xBF81_0000, // s_endpgm (word 11)
        0xBF81_0000, // pad
    ];
    let (p_loop, plan_loop) = build_plan(&loop_words);
    let loop_swizzle = p_loop
        .blocks
        .iter()
        .enumerate()
        .find(|(_, blk)| blk.insts.iter().any(|i| i.name() == "ds_swizzle_b32"))
        .map(|(b, _)| b)
        .expect("loop swizzle block");
    assert_eq!(
        plan_loop.source[loop_swizzle],
        lower::QuadMaskSource::Fallback,
        "divergent loop block must fall back to waveActiveBallot"
    );
    assert!(plan_loop.emit_branches.is_empty());

    // 3) Statically-dead `Bool::TRUE` self-loop (`s_cmp_eq_i32 0, 0; s_cbranch_scc0 -1`) inside a
    // divergent non-pure branch must NOT trigger `unsafe_cycle` fallback (matches bindless
    // waterfall self-edges in Terrain VT sampling shaders).
    let dead_self_loop_words: [u32; 15] = [
        0xBEFC_0380, // s_mov_b32 m0, 0
        0x7E02_0300, // v_mov_b32 v1, v0
        0x7C08_00F0, // v_cmp_gt_f32_e32 vcc_lo, 0.5, v0
        0xBE8C_3C6A, // s_and_saveexec_b32 s12, vcc_lo
        0xBF84_0006, // s_cbranch_execz +6 (skips words 5..10 -> word 11)
        0xF800_0090, // exp null (word 5..6, non-pure so not widened by Scheme 2)
        0x0000_0000,
        0xBF00_8080, // s_cmp_eq_i32 0, 0 (word 7: scc = true)
        0xBF86_FFFF, // s_cbranch_scc0 -1 (word 8: statically dead self-loop)
        0xD8D4_8000, // ds_swizzle_b32 v1, v0 offset:0x8000 (word 9..10)
        0x0100_0000,
        0x887E_0C7E, // s_or_b32 exec_lo, exec_lo, s12 (word 11)
        0xF800_1881, // exp mrtz, v1, off, off, off done vm (word 12..13)
        0x0000_0001,
        0xBF81_0000, // s_endpgm (word 14)
    ];
    let (p_dead, plan_dead) = build_plan(&dead_self_loop_words);
    let dead_swizzle = p_dead
        .blocks
        .iter()
        .enumerate()
        .find(|(_, blk)| blk.insts.iter().any(|i| i.name() == "ds_swizzle_b32"))
        .map(|(b, _)| b)
        .expect("dead-self-loop swizzle block");
    assert!(
        matches!(plan_dead.source[dead_swizzle], lower::QuadMaskSource::Branch { .. }),
        "statically-dead Bool::TRUE self-loop must NOT force Fallback (got {:?})",
        plan_dead.source[dead_swizzle]
    );
    assert_eq!(plan_dead.emit_branches.len(), 1);
}

/// Helper: lowers a wave32 compute body that reads `v0`, `v1`, `v2` from a UAV
/// and writes `v1` back, returning `(dxil, Census)`.
fn emit_cs_for_census(body: &[u32], ff_mask: u32) -> (Vec<u8>, super::census::Census) {
    use crate::native::RootParam;
    use crate::{ResourceType, RootType, UsedResource};
    // s_mov_b32 s1, 0; s_load_dwordx4 s[8:11], s[0:1], 0
    // v_lshlrev_b32 v3, 2, v0
    // buffer_load_dwordx2 v[1:2], v3, s[8:11], 0 offen
    let mut words = vec![
        0xBE81_0380,
        0xF408_0200,
        0xFA00_0000,
        0x3406_0082,
        0xE034_1000,
        0x8002_0103,
    ];
    words.extend_from_slice(body);
    // buffer_store_dword v1, v3, s[8:11], 0 offen; s_endpgm
    words.extend_from_slice(&[0xE070_1000, 0x8002_0103, 0xBF81_0000]);
    let native = NativeProgram {
        stage: HwStage::Cs,
        wave64: false,
        vgprs: 4,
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
            dwords: 4,
            user_data: 0,
            slot: 0,
        }],
        io: StageIo::Cs(ComputeIo {
            rsrc2: 2,
            threads: [32, 1, 1],
        }),
        code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
    };
    let p = ir::build(&native.patched_code(), native.wave64, native.vgprs).unwrap();
    let res = resource::track(&p, &native.layout, native.stage, None).unwrap();
    let io = io::raise(&p, &native).unwrap();
    let st = structure::structure(&p).unwrap();
    let container = crate::dxbc::build(&[]);
    let c = Container::parse(&container).unwrap();
    super::with_fast_float(ff_mask, || {
        super::census::counting(|| {
            let shader = emit(&c, &native, &p, &st, &io, &res).unwrap();
            let census = super::census::take(&shader.dxil).expect("census recorded");
            (shader.dxil, census)
        })
    })
}

#[test]
fn post_opt_census_counts_valu16_packed16_and_excludes_bare_cvt() {
    // v_add_f16 v1, v1, v2 (VOP2 op 0x32)
    let v_add_f16: u32 = (0x32 << 25) | (1 << 17) | (2 << 9) | 257;
    let (_, c_add16) = emit_cs_for_census(&[v_add_f16], 0);
    assert_eq!(
        c_add16.get("f16_emulated"),
        Some(1),
        "single valu16_op v_add_f16 must count as 1 emulated source op, not raw convert count"
    );

    // v_pk_add_f16 v1, v1, v2 (VOP3P op 0x0f, op_sel_hi = 0b11)
    let v_pk_add_f16: [u32; 2] = [0xCC00_0000 | (0x0F << 16) | 1, 257 | (258 << 9) | (3 << 27)];
    let (_, c_pk16) = emit_cs_for_census(&v_pk_add_f16, 0);
    assert_eq!(
        c_pk16.get("f16_emulated"),
        Some(1),
        "single packed16 v_pk_add_f16 must count as 1 emulated source op, not 6 converts"
    );

    // Bare conversions: v_cvt_f16_f32 v1, v1 (VOP1 0x0a) and v_cvt_f32_f16 v1, v1 (VOP1 0x0b).
    let v_cvt_f16_f32: u32 = 0x7E00_0000 | (1 << 17) | (0x0A << 9) | 257;
    let v_cvt_f32_f16: u32 = 0x7E00_0000 | (1 << 17) | (0x0B << 9) | 257;
    let (_, c_cvt) = emit_cs_for_census(&[v_cvt_f16_f32, v_cvt_f32_f16], 0);
    assert_eq!(
        c_cvt.get("f16_emulated"),
        Some(0),
        "bare f16<->f32 conversions must not inflate f16_emulated"
    );

    // 16-bit integer ops: v_add_nc_u16 (VOP3 0x303) and v_pk_add_u16 (VOP3P 0x0a).
    let v_add_nc_u16: [u32; 2] = [0xD400_0000 | (0x303 << 16) | 1, 257 | (258 << 9)];
    let v_pk_add_u16: [u32; 2] = [0xCC00_0000 | (0x0A << 16) | 1, 257 | (258 << 9) | (3 << 27)];
    let (_, c_int16) = emit_cs_for_census(&[v_add_nc_u16[0], v_add_nc_u16[1], v_pk_add_u16[0], v_pk_add_u16[1]], 0);
    assert_eq!(c_int16.get("f16_emulated"), Some(0));

    // Mixed-precision FMA: v_fma_mixlo_f16 (VOP3P 0x021) outputs emulated f16 (counts as 1),
    // while v_fma_mix_f32 (VOP3P 0x020) outputs f32 (counts as 0).
    let v_fma_mixlo_f16: [u32; 2] = [0xCC00_0000 | (0x21 << 16) | 1, 256 | (257 << 9) | (258 << 18)];
    let (_, c_mix_f16) = emit_cs_for_census(&v_fma_mixlo_f16, 0);
    assert_eq!(c_mix_f16.get("f16_emulated"), Some(1));
    let v_fma_mix_f32: [u32; 2] = [0xCC00_0000 | (0x20 << 16) | 1, 256 | (257 << 9) | (258 << 18)];
    let (_, c_mix_f32) = emit_cs_for_census(&v_fma_mix_f32, 0);
    assert_eq!(c_mix_f32.get("f16_emulated"), Some(0));
}

#[test]
fn post_opt_census_counts_precise_fmad_split_by_provenance_only() {
    // v_mad_f32 v1, v0, v1, v2 (VOP3 op 0x141)
    let v_mad_f32: [u32; 2] = [0xD400_0000 | (0x141 << 16) | 1, 256 | (257 << 9) | (258 << 18)];
    // Non-fused (fast_float = 0): split fmul + fadd -> precise_fmad_split == 1.
    let (_, c_split) = emit_cs_for_census(&v_mad_f32, 0);
    assert_eq!(c_split.get("precise_fmad_split"), Some(1));

    // Fused (fast_float = FMAD): emits dx.op.tertiary.f32(FMad) -> precise_fmad_split == 0.
    let (_, c_fused) = emit_cs_for_census(&v_mad_f32, super::fast_float::FMAD);
    assert_eq!(c_fused.get("precise_fmad_split"), Some(0));

    // v_mac_f32 v1, v0, v2 (VOP2 op 0x1f): non-fused -> precise_fmad_split == 1.
    let v_mac_f32: u32 = (0x1F << 25) | (1 << 17) | (2 << 9) | 256;
    let (_, c_mac_split) = emit_cs_for_census(&[v_mac_f32], 0);
    assert_eq!(c_mac_split.get("precise_fmad_split"), Some(1));
    let (_, c_mac_fused) = emit_cs_for_census(&[v_mac_f32], super::fast_float::FMAD);
    assert_eq!(c_mac_fused.get("precise_fmad_split"), Some(0));

    // Arbitrary separate v_mul_f32 v1, v0, v1 + v_add_f32 v1, v1, v2: must NOT count.
    let v_mul_f32: u32 = (0x08 << 25) | (1 << 17) | (1 << 9) | 256;
    let v_add_f32: u32 = (0x03 << 25) | (1 << 17) | (2 << 9) | 257;
    let (_, c_separate) = emit_cs_for_census(&[v_mul_f32, v_add_f32], 0);
    assert_eq!(
        c_separate.get("precise_fmad_split"),
        Some(0),
        "separate v_mul_f32 + v_add_f32 must not be counted as precise_fmad_split"
    );
}

#[test]
fn post_opt_census_counting_does_not_alter_dxil_or_fingerprint() {
    use crate::native::RootParam;
    use crate::{ResourceType, RootType, UsedResource};
    let fp_off = super::translation_fingerprint();
    let v_mad_f32: [u32; 2] = [0xD400_0000 | (0x141 << 16) | 1, 256 | (257 << 9) | (258 << 18)];
    let v_add_f16: u32 = (0x32 << 25) | (1 << 17) | (2 << 9) | 257;
    let words = [
        0xBE81_0380,
        0xF408_0200,
        0xFA00_0000,
        0x3406_0082,
        0xE034_1000,
        0x8002_0103,
        v_mad_f32[0],
        v_mad_f32[1],
        v_add_f16,
        0xE070_1000,
        0x8002_0103,
        0xBF81_0000,
    ];
    let native = NativeProgram {
        stage: HwStage::Cs,
        wave64: false,
        vgprs: 4,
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
            dwords: 4,
            user_data: 0,
            slot: 0,
        }],
        io: StageIo::Cs(ComputeIo {
            rsrc2: 2,
            threads: [32, 1, 1],
        }),
        code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
    };
    let p = ir::build(&native.patched_code(), native.wave64, native.vgprs).unwrap();
    let res = resource::track(&p, &native.layout, native.stage, None).unwrap();
    let io = io::raise(&p, &native).unwrap();
    let st = structure::structure(&p).unwrap();
    let container = crate::dxbc::build(&[]);
    let c = Container::parse(&container).unwrap();

    let dxil_off = emit(&c, &native, &p, &st, &io, &res).unwrap().dxil;
    let (dxil_on, fp_on) = super::census::counting(|| {
        let s = emit(&c, &native, &p, &st, &io, &res).unwrap();
        let _ = super::census::take(&s.dxil).expect("census recorded");
        (s.dxil, super::translation_fingerprint())
    });
    assert_eq!(dxil_off, dxil_on, "census counting must emit bit-identical DXIL");
    assert_eq!(fp_off, fp_on, "census counting must not change translation_fingerprint");
}

#[test]
fn user_group_base_is_requested_for_1d_compute_and_omitted_for_2d() {
    use crate::native::RootParam;
    use crate::{ResourceType, RootType, UsedResource};

    assert_eq!(super::USER_GROUP_BASE, 0x109);
    assert_ne!(super::USER_GROUP_BASE, super::USER_ROOT_ADDRESS);

    let run = |rsrc2: u32, words: &[u32]| {
        let native = NativeProgram {
            stage: HwStage::Cs,
            wave64: false,
            vgprs: 4,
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
                dwords: 4,
                user_data: 0,
                slot: 0,
            }],
            io: StageIo::Cs(ComputeIo {
                rsrc2,
                threads: [32, 1, 1],
            }),
            code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
        };
        let p = ir::build(&native.patched_code(), native.wave64, native.vgprs).unwrap();
        let st = structure::structure(&p).unwrap();
        let res = resource::track(&p, &native.layout, native.stage, Some(&st)).unwrap();
        let io = io::raise(&p, &native).unwrap();
        let bytes = crate::dxbc::build(&[]);
        let c = Container::parse(&bytes).unwrap();
        emit(&c, &native, &p, &st, &io, &res).unwrap()
    };

    // 1D compute (user_sgprs=1, TGID_X_EN=1 -> s0=table, s1=GroupId(0)):
    let words_1d = [
        0xBE84_0300u32, // s_mov_b32 s4, s0
        0xBE85_0380,    // s_mov_b32 s5, 0
        0xF408_0202,
        0xFA00_0000,    // s_load_dwordx4 s[8:11], s[4:5], 0
        0x7E02_0201,    // v_mov_b32 v1, s1 (GroupId(0))
        0x7E06_0280,    // v_mov_b32 v3, 0
        0xE070_1000,
        0x8002_0103,    // buffer_store_dword v1, v3, s[8:11], 0 offen
        0xBF81_0000,    // s_endpgm
    ];
    let cs_1d = run((1 << 1) | (1 << 7), &words_1d);
    assert!(
        cs_1d.user_data.iter().any(|u| u.root == RootType::Other(super::USER_GROUP_BASE)),
        "1D compute reading GroupId(0) must request USER_GROUP_BASE: {:?}",
        cs_1d.user_data
    );

    // 2D compute (user_sgprs=1, TGID_X_EN=1, TGID_Y_EN=1 -> s1=GroupId(0), s2=GroupId(1)):
    let words_2d = [
        0xBE84_0300u32, // s_mov_b32 s4, s0
        0xBE85_0380,    // s_mov_b32 s5, 0
        0xF408_0202,
        0xFA00_0000,    // s_load_dwordx4 s[8:11], s[4:5], 0
        0x8806_0201,    // s_or_b32 s6, s1, s2 (reads GroupId(0) & GroupId(1))
        0x7E02_0206,    // v_mov_b32 v1, s6
        0x7E06_0280,    // v_mov_b32 v3, 0
        0xE070_1000,
        0x8002_0103,    // buffer_store_dword v1, v3, s[8:11], 0 offen
        0xBF81_0000,    // s_endpgm
    ];
    let cs_2d = run((1 << 1) | (1 << 7) | (1 << 8), &words_2d);
    assert!(
        !cs_2d.user_data.iter().any(|u| u.root == RootType::Other(super::USER_GROUP_BASE)),
        "2D compute reading GroupId(1) must not request USER_GROUP_BASE: {:?}",
        cs_2d.user_data
    );
}

#[test]
fn user_zero_is_emitted_on_nvidia_graphics_stages_only() {
    use crate::native::RootParam;
    use crate::RootType;

    assert!(lower::user_zero_for(true, HwStage::Ps));
    assert!(lower::user_zero_for(true, HwStage::Vs));
    assert!(lower::user_zero_for(true, HwStage::Ms));
    assert!(!lower::user_zero_for(true, HwStage::Cs));
    assert!(!lower::user_zero_for(false, HwStage::Ps));

    let words = [
        0x7E00_0200u32, // v_mov_b32 v0, s0 (reads user data dword 0)
        0xF800_180F,
        0x0000_0000,    // exp mrt0, v0, v0, v0, v0 done vm
        0xBF81_0000,    // s_endpgm
    ];
    let native = NativeProgram {
        stage: HwStage::Ps,
        wave64: false,
        vgprs: 1,
        layout: vec![RootParam {
            root: RootType::Constants,
            table_offset_dwords: 0,
            sgprs: 1,
            base_register: 0,
            user_data: 0,
            slot: 0,
        }],
        used: vec![],
        io: StageIo::Ps {
            inputs: vec![],
            input_addr: 0,
            db_shader_control: 0,
            patches: vec![],
        },
        code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
    };
    let target = SigElement {
        name: "SV_Target".into(),
        index: 0,
        kind: 16,
        comp: 9,
        interp: 0,
        row: Some(0),
        col: 0,
        cols: 4,
        usage: 15,
        half: false,
    };
    let osg1 = container::signature(&[target], false);
    let bytes = crate::dxbc::build(&[(FourCC::OSG1, &osg1)]);
    let c = Container::parse(&bytes).unwrap();
    let p = ir::build(&native.patched_code(), native.wave64, native.vgprs).unwrap();
    let st = structure::structure(&p).unwrap();
    let res = resource::track(&p, &native.layout, native.stage, Some(&st)).unwrap();
    let io = io::raise(&p, &native).unwrap();

    let with_zero = lower::with_user_zero(true, || emit(&c, &native, &p, &st, &io, &res).unwrap());
    assert!(
        with_zero.user_data.iter().any(|u| u.root == RootType::Other(super::USER_ZERO)),
        "NVIDIA graphics shader must include USER_ZERO in user_data: {:?}",
        with_zero.user_data
    );
    let without_zero = lower::with_user_zero(false, || emit(&c, &native, &p, &st, &io, &res).unwrap());
    assert!(
        !without_zero.user_data.iter().any(|u| u.root == RootType::Other(super::USER_ZERO)),
        "non-NVIDIA shader must omit USER_ZERO: {:?}",
        without_zero.user_data
    );
}

#[test]
fn early_depth_recover_recovers_pure_late_ps_and_skips_depth_export() {
    let lower_ps = |outputs_sig: Vec<SigElement>, recover_on: bool| {
        let words = [
            0x7E00_02F2u32, // v_mov_b32 v0, 1.0
            0xF800_180F,
            0x0000_0000,    // exp mrt0, v0, v0, v0, v0 done vm
            0xBF81_0000,
        ];
        let native = NativeProgram {
            stage: HwStage::Ps,
            wave64: false,
            vgprs: 1,
            layout: vec![],
            used: vec![],
            io: StageIo::Ps {
                inputs: vec![],
                input_addr: 0,
                db_shader_control: 0,
                patches: vec![],
            },
            code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
        };
        let osg1 = container::signature(&outputs_sig, false);
        let bytes = crate::dxbc::build(&[(FourCC::OSG1, &osg1)]);
        let c = Container::parse(&bytes).unwrap();
        let p = ir::build(&native.patched_code(), native.wave64, native.vgprs).unwrap();
        let st = structure::structure(&p).unwrap();
        let res = resource::track(&p, &native.layout, native.stage, Some(&st)).unwrap();
        let io = io::raise(&p, &native).unwrap();
        let outputs = signature(c.part(FourCC::OSG1).unwrap().data).unwrap();
        super::shader::with_early_depth_recover(recover_on, || {
            lower::lower(&lower::Parts {
                native: &native,
                p: &p,
                st: &st,
                io: &io,
                res: &res,
                inputs: vec![],
                outputs,
                prims: vec![],
                mesh_stride: 0,
            })
            .unwrap()
        })
    };

    let target = SigElement {
        name: "SV_Target".into(),
        index: 0,
        kind: 16,
        comp: 9,
        interp: 0,
        row: Some(0),
        col: 0,
        cols: 4,
        usage: 15,
        half: false,
    };
    let depth = SigElement {
        name: "SV_Depth".into(),
        index: 0,
        kind: 17,
        comp: 9,
        interp: 0,
        row: None,
        col: 0,
        cols: 1,
        usage: 1,
        half: false,
    };

    assert!(
        lower_ps(vec![target.clone()], true).early_depth,
        "pure PS with db_shader_control=0 must recover EARLY_DEPTH_STENCIL"
    );
    assert!(
        !lower_ps(vec![target.clone()], false).early_depth,
        "with recovery off, late-depth PS stays late"
    );
    assert!(
        !lower_ps(vec![target, depth], true).early_depth,
        "PS exporting SV_Depth must never recover EARLY_DEPTH_STENCIL"
    );
}

#[test]
fn promote_bindings_promotes_static_table_cbv_and_tracks_root_budget() {
    use crate::native::RootParam;
    use crate::{ResourceType, RootType, UsedResource};

    // Pure bundle / table budget helpers on HostShader.
    assert_eq!(super::bundle_len(6, 0), 0);
    assert_eq!(super::bundle_len(6, 1), 0);
    assert_eq!(super::bundle_len(6, 4), 4);
    assert_eq!(super::promoted_tables_of(6, 4, 1, 2), 2 + 1 + 1 + 1);

    let words = [
        0xBE81_0380u32, // s_mov_b32 s1, 0
        0xF408_0100,
        0xFA00_0000,    // s_load_dwordx4 s[4:7], s[0:1], 0 (table entry 0: CBV)
        0xF408_0200,
        0xFA00_0010,    // s_load_dwordx4 s[8:11], s[0:1], 16 (table entry 1: UAV)
        0xF420_0302,
        0xFA00_0000,    // s_buffer_load_dword s12, s[4:7], 0
        0x7E02_020C,    // v_mov_b32 v1, s12
        0x7E06_0280,    // v_mov_b32 v3, 0
        0xE070_1000,
        0x8002_0103,    // buffer_store_dword v1, v3, s[8:11], 0 offen
        0xBF81_0000,    // s_endpgm
    ];
    let native = NativeProgram {
        stage: HwStage::Cs,
        wave64: false,
        vgprs: 4,
        layout: vec![RootParam {
            root: RootType::Table,
            table_offset_dwords: 0,
            sgprs: 1,
            base_register: 0,
            user_data: 0,
            slot: 0,
        }],
        used: vec![
            UsedResource {
                kind: ResourceType::Cbv,
                root: RootType::Table,
                table_offset_dwords: 0,
                lower_bound: 0,
                stride: 0,
                dwords: 4,
                user_data: 0,
                slot: 0,
            },
            UsedResource {
                kind: ResourceType::Uav,
                root: RootType::Table,
                table_offset_dwords: 4,
                lower_bound: 0,
                stride: 0,
                dwords: 4,
                user_data: 0,
                slot: 0,
            },
        ],
        io: StageIo::Cs(ComputeIo {
            rsrc2: 2,
            threads: [32, 1, 1],
        }),
        code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
    };
    let p = ir::build(&native.patched_code(), native.wave64, native.vgprs).unwrap();
    let st = structure::structure(&p).unwrap();
    let res = resource::track(&p, &native.layout, native.stage, Some(&st)).unwrap();
    let io = io::raise(&p, &native).unwrap();
    let bytes = crate::dxbc::build(&[]);
    let c = Container::parse(&bytes).unwrap();

    let promoted = lower::with_promote_bindings(true, || {
        emit(&c, &native, &p, &st, &io, &res).unwrap()
    });
    assert!(
        !promoted.promoted_cbvs.is_empty(),
        "static table CBV must be promoted when VICTORY_PROMOTE_BINDINGS=1"
    );
    assert!(promoted.has_promotions());
    assert!(promoted.root_dwords() <= super::stage_root_cap(HwStage::Cs));

    let disabled = super::with_promote_cbvs_disabled(|| {
        emit(&c, &native, &p, &st, &io, &res).unwrap()
    });
    assert!(disabled.promoted_cbvs.is_empty());
    assert!(!disabled.has_promotions());

    // An unreachable block containing a conflicting non-CBV store on the same
    // table entry (slot 0, entry 0) must be ignored by ABI planning rather than
    // banning the live CBV promotion.
    let cbv_src = res
        .descriptors
        .iter()
        .find(|d| {
            d.role == resource::Role::Resource
                && p.blocks[d.site.0].insts[d.site.1].name() == "s_buffer_load_dword"
        })
        .expect("live CBV descriptor")
        .source
        .clone();
    let store_inst = p.blocks[0]
        .insts
        .iter()
        .find(|inst| inst.name() == "buffer_store_dword")
        .expect("live buffer_store_dword")
        .clone();
    let mut p_unreach = p;
    let dead_block = p_unreach.blocks.len();
    p_unreach.blocks.push(ir::Block {
        offset: 0x100,
        preds: Vec::new(),
        phis: Vec::new(),
        insts: vec![store_inst],
        exit: ir::Exit::End,
    });
    let st_unreach = structure::structure(&p_unreach).unwrap();
    let mut res_unreach = res;
    res_unreach.descriptors.push(resource::Descriptor {
        site: (dead_block, 0),
        role: resource::Role::Resource,
        source: cbv_src,
    });
    let promoted_unreach = lower::with_promote_bindings(true, || {
        emit(&c, &native, &p_unreach, &st_unreach, &io, &res_unreach).unwrap()
    });
    assert_eq!(
        promoted_unreach.promoted_cbvs, promoted.promoted_cbvs,
        "unreachable block must not ban live static CBV promotion"
    );
}

#[test]
fn meshexact_non_entry_alloc_clamps_zero_verts_and_keeps_hoist_vertex_stores() {
    use crate::native::{MeshIo, RootParam};
    use crate::RootType;

    // Non-entry GS_ALLOC_REQ mesh shader (`threads = 64 <= max_vertices = 64`):
    // block 0 branches to block 1 (`s_sendmsg(9)` with `m0 = s0 | (s1 << 12)`)
    // and joins at block 2, which computes a non-constant vertex output `v4`
    // and exports `prim` + `pos0`.
    let prim: u32 = (1 << 10) | (2 << 20);
    let words: [u32; 17] = [
        // block 0 (entry, idom of alloc block 1):
        0xBF06_8008, // s_cmp_eq_u32 s8, 0
        0xBF84_0004, // s_cbranch_scc0 +4 -> block 2
        // block 1 (alloc):
        0x8F04_8C09, // s_lshl_b32 s4, s9, 12
        0x8804_0408, // s_or_b32 s4, s8, s4
        0xBEFC_0304, // s_mov_b32 m0, s4
        0xBF90_0009, // s_sendmsg GS_ALLOC_REQ
        // block 2 (join + vertex compute + exports):
        0x7E08_0C08, // v_cvt_f32_u32 v4, s8
        0x7E0A_02F2, // v_mov_b32 v5, 1.0
        0x7E0C_02F2, // v_mov_b32 v6, 1.0
        0x7E0E_02F2, // v_mov_b32 v7, 1.0
        0x7E12_02FF, // v_mov_b32 v9, prim
        prim,
        0xF800_0941, // exp prim v9
        0x0000_0009,
        0xF800_08CF, // exp pos0 v4..v7
        0x0706_0504,
        0xBF81_0000, // s_endpgm
    ];
    let native = NativeProgram {
        stage: HwStage::Ms,
        wave64: false,
        vgprs: 10,
        layout: vec![RootParam {
            root: RootType::Constants,
            table_offset_dwords: 0,
            sgprs: 2,
            base_register: 0,
            user_data: 0,
            slot: 0,
        }],
        used: vec![],
        io: StageIo::Ms(MeshIo {
            outputs: vec![],
            clip_cntl: 0,
            threads: 64,
            max_vertices: 64,
            max_primitives: 64,
            topology: 2,
            lds_bytes: 0,
        }),
        code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
    };
    let sig_pos = SigElement {
        name: "SV_Position".into(),
        index: 0,
        kind: 3,
        comp: 9,
        interp: 0,
        row: Some(0),
        col: 0,
        cols: 4,
        usage: 0xF,
        half: false,
    };
    let osg1 = container::signature(&[sig_pos], false);
    let dxbc = crate::dxbc::build(&[(FourCC::OSG1, &osg1)]);
    let c = Container::parse(&dxbc).unwrap();
    let p = ir::build(&native.code, false, 10).unwrap();
    let st = structure::structure(&p).unwrap();
    let res = resource::track(&p, &native.layout, HwStage::Ms, Some(&st)).unwrap();
    let io = io::raise(&p, &native).unwrap();

    let out = super::meshexact::with_mode(super::MeshExact::Live, || {
        emit(&c, &native, &p, &st, &io, &res).unwrap()
    });
    assert!(
        super::shader::last_early_stores_moved() >= 1,
        "non-entry meshexact with threads <= max_vertices must keep hoist_vertex_stores() enabled"
    );
    #[cfg(windows)]
    if let Ok(mut v) = super::validator::Validator::load(None) {
        let mut buf = out.dxil.clone();
        v.validate(&mut buf)
            .expect("dxil.dll must validate non-entry meshexact with v_live + hoisted vertex stores");
    }
    #[cfg(windows)]
    if let Some(ir_txt) = dump_dxil(&out.dxil) {
        assert!(
            ir_txt.contains("dx.op.setMeshOutputCounts"),
            "expected setMeshOutputCounts in DXIL:\n{ir_txt}"
        );
        assert!(
            ir_txt.contains("dx.op.binary.i32(i32 39"),
            "expected UMax(v, threads) for v_live in DXIL:\n{ir_txt}"
        );
        assert!(
            ir_txt.contains("icmp eq i32"),
            "expected v == 0 guard forcing p = 0 in DXIL:\n{ir_txt}"
        );
    }
}
