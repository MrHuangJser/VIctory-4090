use super::*;

fn elem(name: &str, kind: u8, comp: u8, interp: u8, row: u32, col: u8, usage: u8) -> SigElement {
    SigElement {
        name: name.into(),
        index: 0,
        kind,
        comp,
        interp,
        row: Some(row),
        col,
        cols: 1,
        usage,
        half: false,
    }
}

#[test]
fn reconcile_row_interp_matches_constant_and_used_siblings() {
    let mut elems = vec![
        elem("TEXCOORD", 0, 9, 2, 7, 0, 0),
        elem("SV_IsFrontFace", 13, 5, 1, 7, 1, 1),
        elem("TEXCOORD", 0, 9, 2, 8, 0, 0),
        elem("TEXCOORD", 0, 9, 3, 8, 1, 1),
    ];
    reconcile_row_interp(&mut elems);
    assert_eq!(elems[0].interp, 1);
    assert_eq!(elems[1].interp, 1);
    assert_eq!(elems[2].interp, 3);
    assert_eq!(elems[3].interp, 3);
}
