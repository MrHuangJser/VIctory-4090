use super::*;
use crate::ir;
use crate::structure;

// s8 initially holds a descriptor address. One arm overwrites it with
// a buffer load and sets v1. Only that arm can use s8 as the stored value.
const WORDS: [u32; 19] = [
    0xbe810380, // s1 = 0 (table address high)
    0xf4080200, 0xfa000000, // load SRV into s[8:11]
    0xf4080300, 0xfa000020, // load UAV into s[12:15]
    0x7e020280, // v1 = 0
    0xbf068002, 0xbf850003, // if s2 == 0, jump to join
    0xf4200204, 0xfa00000c, // s8 = buffer.Load(12)
    0x7e020281, // v1 = 1
    0x7d840280, 0xbf870002, // join: if v1 == 0, jump to constant
    0x7e060208, 0xbf820001, // v3 = s8, jump to store
    0x7e060293, // constant: v3 = 19
    0xe0700000, 0x80030300, // store v3 at byte 0
    0xbf810000, // end
];

fn program(words: &[u32]) -> Program {
    ir::build(
        &words
            .iter()
            .flat_map(|w| w.to_le_bytes())
            .collect::<Vec<_>>(),
        false,
        4,
    )
    .unwrap()
}

#[test]
fn only_the_buffer_load_reaches_the_numeric_read() {
    let p = program(&WORDS);
    let st = structure::structure(&p).unwrap();
    let edges = constant_edges(&p, &st);
    assert_eq!(edges, [(0, 2, 4)]);
    let p = ir::thread_edges(&p, &edges).unwrap();
    let load = &p.blocks[1].insts[0];
    assert_eq!(p.blocks[3].insts[0].read(Reg::S(8)), load.write(Reg::S(8)));
    assert_eq!(
        p.blocks[0].exit,
        Exit::Branch {
            taken: 6,
            not_taken: 1
        }
    );
    assert_eq!(p.blocks[6].exit, Exit::Jump(4));
    assert_eq!(p.blocks[6].insts.len(), p.blocks[2].insts.len());
}

#[test]
fn leaves_unknown_flags_and_divergent_forks_alone() {
    let mut words = WORDS;
    words[5] = 0x7e020202; // v1 = s2
    words[10] = 0x7e020203; // v1 = s3
    let p = program(&words);
    assert!(constant_edges(&p, &structure::structure(&p).unwrap()).is_empty());
    let mut words = WORDS;
    words[6] = 0x7d840080; // compare 0 with lane-dependent v0
    words[7] = 0xbf870003; // branch on VCC
    let p = program(&words);
    assert!(constant_edges(&p, &structure::structure(&p).unwrap()).is_empty());
}
