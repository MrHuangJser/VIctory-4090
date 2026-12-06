use super::*;
use crate::native::{ComputeIo, RootParam, RootType};

fn param(root: RootType, user_data: u8, sgprs: u32, slot: u8) -> RootParam {
    RootParam {
        root,
        table_offset_dwords: 0,
        sgprs,
        base_register: 0,
        user_data,
        slot,
    }
}

/// A compute program with `registers` user SGPRs and the group id after
/// them.
fn native(words: &[u32], registers: u32, layout: Vec<RootParam>) -> NativeProgram {
    NativeProgram {
        stage: HwStage::Cs,
        wave64: false,
        vgprs: 256,
        layout,
        used: vec![],
        io: StageIo::Cs(ComputeIo {
            rsrc2: registers << 1 | 1 << 7,
            threads: [1, 1, 1],
        }),
        code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
    }
}

// s_and_b32 s3, s1, 0xff; s_mov_b32 s2, s0; s_load_dword s5, s[2:3],
// 0x10; s_load_dwordx2 s[0:1], s[2:3], 0; s_endpgm.
const TABLE: [u32; 8] = [
    0x8703_FF01,
    0x0000_00FF,
    0xBE82_0300,
    0xF400_0141,
    0xFA00_0010,
    0xF404_0001,
    0xFA00_0000,
    0xBF81_0000,
];

#[test]
fn loads_of_the_spilled_table_become_entry_registers() {
    let n = native(
        &TABLE,
        4,
        vec![
            param(RootType::Descriptor, 16, 2, 0),
            param(RootType::Descriptor, 18, 2, 1),
            param(RootType::Constants, 20, 16, 2),
        ],
    );
    let mut p = ir::build(&n.code, false, 256).unwrap();
    assert_eq!(user_data(&mut p, &n), 2);
    let names: Vec<&str> = p.blocks.iter().flat_map(|b| &b.insts).map(|i| i.name()).collect();
    assert!(!names.iter().any(|n| n.starts_with("s_load_")), "{names:?}");
    // The pointer is gone with the loads; byte 0x10 is index 20, the
    // first root constant, and bytes 0-7 are the first root view.
    let mut regs: Vec<Reg> = p.inputs.iter().map(|i| i.0).collect();
    regs.sort();
    assert_eq!(regs, [Reg::S(16), Reg::S(17), Reg::S(20)]);
}

#[test]
fn parameters_in_registers_are_left_alone() {
    // The same code where s0 and s1 are a root view the layout declares.
    let n = native(&TABLE, 6, vec![param(RootType::Descriptor, 0, 2, 0)]);
    let mut p = ir::build(&n.code, false, 256).unwrap();
    let before = p.clone();
    assert_eq!(user_data(&mut p, &n), 0);
    assert_eq!(p, before);
}

#[test]
fn a_used_dword_no_parameter_declares_keeps_its_load() {
    // As above with `s_mov_b32 s6, s5` before the end: the dword at
    // byte 0x10 (index 20) is read, and here nothing declares it.
    let mut words = TABLE.to_vec();
    words.insert(7, 0xBE86_0305);
    let n = native(&words, 4, vec![param(RootType::Descriptor, 16, 2, 0)]);
    let mut p = ir::build(&n.code, false, 256).unwrap();
    assert_eq!(user_data(&mut p, &n), 1);
    let loads = p
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .filter(|i| i.name().starts_with("s_load_"))
        .count();
    assert_eq!(loads, 1);
    // The pointer is still read, by the load that stays.
    assert!(p.inputs.iter().any(|i| i.0 == Reg::S(0)));
}
