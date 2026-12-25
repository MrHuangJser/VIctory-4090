use super::*;

fn element(name: &str, index: u32, kind: u8, comp: u8, row: u32, cols: u8) -> SigElement {
    SigElement {
        name: name.into(),
        index,
        kind,
        comp,
        interp: 0,
        row: Some(row),
        col: 0,
        cols,
        usage: 0,
        half: false,
    }
}

/// A position, a float interpolant and an integer one.
fn outputs() -> Vec<SigElement> {
    vec![
        element("SV_Position", 0, 3, 9, 0, 4),
        element("TEXCOORD", 0, 0, 9, 1, 4),
        element("TEXCOORD", 1, 0, 5, 2, 2),
    ]
}

/// The stage is a geometry shader of triangles in and six strip
/// vertices out, with the vertex shader's outputs on both sides and
/// the primitive id the pixel shader declares; the validator, where
/// there is one, accepts it.
#[test]
fn the_rectangle_stage_is_a_geometry_shader() {
    let wanted = [element("SV_PrimitiveID", 0, 10, 5, 3, 1)];
    let gs = build(outputs(), &wanted).unwrap();
    let c = Container::parse(&gs).unwrap();
    // Program version: geometry (2), shader model 6.6.
    assert_eq!(c.part(FourCC::DXIL).unwrap().data[..4], [0x66, 0, 2, 0]);
    let psv = c.part(FourCC::PSV0).unwrap().data;
    // Triangles in, triangle strips out, stream 0, a position.
    assert_eq!(psv[4..17], [3, 0, 0, 0, 5, 0, 0, 0, 1, 0, 0, 0, 1]);
    // Geometry stage, six vertices, three inputs, four outputs.
    assert_eq!(psv[28..34], [2, 0, 6, 0, 3, 4]);
    let sig = |fourcc| super::super::signature(c.part(fourcc).unwrap().data).unwrap();
    let (ins, outs) = (sig(FourCC::ISG1), sig(FourCC::OSG1));
    assert_eq!(ins.len(), 3);
    assert_eq!(outs.len(), 4);
    for (i, o) in ins.iter().zip(&outs) {
        assert_eq!((&i.name, i.index, i.row), (&o.name, o.index, o.row));
        assert_eq!((i.col, i.cols, i.comp), (o.col, o.cols, o.comp));
    }
    assert_eq!((outs[3].kind, outs[3].row), (10, Some(3)));
    #[cfg(windows)]
    if let Ok(mut v) = super::super::validator::Validator::load(
        super::super::validator::Validator::default_path().as_deref(),
    ) {
        v.validate(&mut gs.clone()).unwrap();
        let plain = build(outputs(), &[]).unwrap();
        v.validate(&mut plain.clone()).unwrap();
    }
}

/// Refused with a reason: no position, a primitive id in a register a
/// vertex output has, more components than six vertices may carry.
#[test]
fn rectangle_stages_that_cannot_be_made_are_refused() {
    assert!(build(outputs()[1..].to_vec(), &[]).is_err());
    let taken = [element("SV_PrimitiveID", 0, 10, 5, 1, 1)];
    assert!(build(outputs(), &taken).is_err());
    let mut many = vec![element("SV_Position", 0, 3, 9, 0, 4)];
    many.extend((1..=43).map(|row| element("TEXCOORD", row - 1, 0, 9, row, 4)));
    assert!(build(many, &[]).is_err());
}

/// A vertex shader that passes a position and a float4 through, and a
/// pixel shader that writes the float4.
#[cfg(windows)]
fn pass_through() -> (super::super::HostShader, super::super::HostShader) {
    let position = SigElement {
        interp: 4,
        usage: 15,
        ..element("SV_Position", 0, 3, 9, 0, 4)
    };
    let coord = SigElement {
        interp: 2,
        usage: 15,
        ..element("TEXCOORD", 0, 0, 9, 1, 4)
    };
    let mut vs = Shader::new(false);
    vs.inputs = vec![
        SigElement {
            usage: 15,
            ..element("POSITION", 0, 0, 9, 0, 4)
        },
        SigElement {
            interp: 0,
            ..coord.clone()
        },
    ];
    vs.outputs = vec![position.clone(), coord.clone()];
    let mut ps = Shader::new(true);
    ps.inputs = vec![
        SigElement {
            usage: 0,
            ..position
        },
        coord,
    ];
    ps.outputs = vec![SigElement {
        usage: 15,
        ..element("SV_Target", 0, 16, 9, 0, 4)
    }];
    // Vertex: output id from input id. Pixel: target 0 from input 1.
    for (s, copies) in [(&mut vs, &[(0, 0), (1, 1)][..]), (&mut ps, &[(1, 0)][..])] {
        let b = s.entry;
        for &(from, to) in copies {
            for col in 0..4 {
                let args = [s.m.i32(from), s.m.i32(0), s.m.i8(col), s.m.undef(s.t.i32)];
                let v = s.op(b, "loadInput.f32", Attr::ReadNone, s.t.f32, 4, &args);
                let args = [s.m.i32(to), s.m.i32(0), s.m.i8(col), v];
                s.op(b, "storeOutput.f32", Attr::NoUnwind, s.t.void, 5, &args);
            }
        }
        s.m.terminate(b, Term::Ret);
    }
    let host = |stage, s: Shader| super::super::HostShader {
        stage,
        dxil: s.finish(),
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
    (
        host(crate::native::HwStage::Vs, vs),
        host(crate::native::HwStage::Ps, ps),
    )
}

/// Three corners of the whole target, the corner between the other two
/// first (as the tiled lighting sends its tiles), second (as
/// full-screen rectangles come) or third: with the stage every texel
/// is drawn and the interpolant continues into the fourth corner's
/// half; without it part of the target is not drawn.
#[test]
#[cfg(windows)]
fn rectangles_are_drawn_whole() {
    use super::super::host::{Draw, Host};
    let Ok(host) = Host::new(false) else {
        eprintln!("no SM 6.6 device; skipped");
        return;
    };
    let (vs, ps) = pass_through();
    if let Ok(mut v) = super::super::validator::Validator::load(
        super::super::validator::Validator::default_path().as_deref(),
    ) {
        v.validate(&mut vs.dxil.clone()).unwrap();
        v.validate(&mut ps.dxil.clone()).unwrap();
    }
    let gs = rect_list_gs(&vs.dxil, Some(&ps.dxil[..])).unwrap();
    let root = host.root_signature(&vs, &ps).unwrap();
    // Position (z 0.5, w 1) and an interpolant that is the position.
    let vertex = |(x, y): (f32, f32)| [x, y, 0.5, 1.0, x, y, 0.0, 1.0];
    for (name, corners) in [
        ("corner first", [(-1.0, 1.0), (-1.0, -1.0), (1.0, 1.0)]),
        ("corner second", [(-1.0, 1.0), (-1.0, -1.0), (1.0, -1.0)]),
        ("corner third", [(-1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)]),
    ] {
        let vertices = corners.map(vertex).concat();
        let draw = |gs: Option<&[u8]>| {
            let pso = host
                .pipeline_with_gs(&root, &vs.dxil, gs, &ps.dxil)
                .unwrap();
            let d = Draw {
                roots: Vec::new(),
                textures: &[],
                samplers: &[],
                vertices: &vertices,
                stride: 32,
                size: (8, 8),
                mesh_groups: 0,
            };
            host.draw(&root, &pso, &d).unwrap()
        };
        let whole = draw(Some(&gs[..]));
        for (i, texel) in whole.iter().enumerate() {
            let (x, y) = ((i % 8) as f32, (i / 8) as f32);
            let want = [(x + 0.5) / 4.0 - 1.0, 1.0 - (y + 0.5) / 4.0, 0.0, 1.0];
            assert!(
                texel.iter().zip(want).all(|(a, b)| (a - b).abs() < 1e-4),
                "{name}: texel {i} is {texel:?}, not {want:?}"
            );
        }
        let half = draw(None);
        let missing = half.iter().zip(&whole).filter(|(a, b)| a != b).count();
        assert!(missing >= 24, "{name}: only {missing} texels need the stage");
    }
}
