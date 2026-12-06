use super::*;

#[test]
fn packed_vertex_outputs_preserve_name_order_and_declared_interpolation() {
    let integer = SigElement {
        name: "TEXCOORD".into(),
        index: 1,
        kind: 0,
        comp: 5,
        interp: 1,
        row: Some(0),
        col: 2,
        cols: 2,
        usage: 3,
        half: false,
    };
    let flat_float = SigElement {
        name: "COLOR".into(),
        index: 0,
        comp: 9,
        col: 0,
        ..integer.clone()
    };
    let smooth_float = SigElement {
        index: 2,
        row: Some(1),
        interp: 2,
        comp: 9,
        ..integer.clone()
    };
    let outputs = [integer, flat_float, smooth_float];
    let mut recovered = super::super::signature(&signature(&outputs, false)).unwrap();
    // DXC orders the row by semantic-name offset even though TEXCOORD
    // occupies z/w and COLOR occupies x/y.
    assert_eq!(recovered[0].name, "TEXCOORD");
    assert_eq!(recovered[1].name, "COLOR");
    // PSV records can be in a different order again.
    let psv = psv(&Psv {
        stage: 1,
        flag: false,
        inputs: &[],
        outputs: &[outputs[2].clone(), outputs[1].clone(), outputs[0].clone()],
        prims: &[],
        mesh: None,
        geometry: None,
        bindings: &[],
        threads: [0; 3],
        wave_size: None,
    });
    recovered[1].interp = 2;
    super::super::vertex_output_interpolation(&psv, &mut recovered).unwrap();
    assert_eq!(recovered.iter().map(|e| e.interp).collect::<Vec<_>>(), [1, 1, 2]);
    assert!(super::super::vertex_output_interpolation(&psv[..psv.len() - 1], &mut recovered)
        .is_err());
}

#[test]
fn md5_core_matches_the_standard() {
    // Standard MD5 of "abc" with standard padding, through md5_block.
    let mut block = b"abc".to_vec();
    block.push(0x80);
    block.resize(56, 0);
    block.extend(24u64.to_le_bytes());
    let mut state = [0x6745_2301u32, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476];
    md5_block(&mut state, block.as_slice().try_into().unwrap());
    let hex: String = state
        .iter()
        .flat_map(|s| s.to_le_bytes())
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(hex, "900150983cd24fb0d6963f7d28e17f72");
}
