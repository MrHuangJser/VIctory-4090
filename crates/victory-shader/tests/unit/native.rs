use super::*;

const VS_CODE: [u8; 8] = [1, 2, 3, 4, 5, 6, 7, 8];
const PS_CODE: [u8; 4] = [9, 10, 11, 12];
const VGPRS: u32 = 28;

fn slot(stage: HwStage) -> usize {
    SLOTS.iter().find(|s| s.0 == stage).unwrap().1
}

/// Stage data: no semantics, and every export patch absent.
const STAGE_DATA: usize = PS_PATCHES + MRTS * PATCH_BYTES;

fn empty_stage_data() -> Vec<u8> {
    let mut data = vec![0; STAGE_DATA];
    for mrt in 0..MRTS {
        let at = PS_PATCHES + mrt * PATCH_BYTES;
        data[at..at + 4].copy_from_slice(&u32::MAX.to_le_bytes());
    }
    data
}

/// Where a one-program blob's stage data starts.
fn stage_data_at(blob: &[u8], stage: HwStage) -> usize {
    FSSM_HEADER
        + u64_at(blob, FSSM_HEADER + slot(stage)).unwrap() as usize
        + RECORD_SIZE as usize
}

/// FSSM blob with `programs` as (stage, code) pairs.
fn fssm(programs: &[(HwStage, &[u8])]) -> Vec<u8> {
    let mut payload = GRAPHICS_SLOT_COUNT.to_le_bytes().to_vec();
    payload.resize(slot(HwStage::Cs) + 8, 0);
    for (_, at) in SLOTS {
        payload[at..at + 8].copy_from_slice(&ABSENT.to_le_bytes());
    }
    for &(stage, code) in programs {
        let slot = slot(stage);
        let record = payload.len() as u64;
        payload[slot..slot + 8].copy_from_slice(&record.to_le_bytes());
        let code_at = record + RECORD_SIZE + STAGE_DATA as u64;
        payload.extend_from_slice(&code_at.to_le_bytes());
        payload.extend_from_slice(&(code.len() as u64).to_le_bytes());
        let flags = if stage == HwStage::Ps { FLAG_WAVE32 } else { 0 };
        payload.extend_from_slice(&[0; 4]);
        payload.extend_from_slice(&flags.to_le_bytes());
        payload.resize(record as usize + RECORD_REGS, 0);
        payload.extend_from_slice(&(VGPRS | 31 << 20).to_le_bytes());
        payload.extend_from_slice(&empty_stage_data());
        payload.extend_from_slice(code);
    }
    let mut out = b"FSSM".to_vec();
    out.extend_from_slice(&FSSM_VERSION.to_le_bytes());
    out.extend_from_slice(&(payload.len() as u64).to_le_bytes());
    out.extend_from_slice(&payload);
    out
}

fn xbch(unpacked: &[u8]) -> Vec<u8> {
    let mut buf = vec![0u8; zlib_rs::compress_bound(unpacked.len())];
    let (stream, rc) =
        zlib_rs::compress_slice(&mut buf, unpacked, zlib_rs::DeflateConfig::new(6));
    assert_eq!(rc, zlib_rs::ReturnCode::Ok);
    let mut out = b"XBCH".to_vec();
    out.extend_from_slice(&XBCH_VERSION.to_le_bytes());
    out.extend_from_slice(&(stream.len() as u64).to_le_bytes());
    out.extend_from_slice(&(unpacked.len() as u64).to_le_bytes());
    out.extend_from_slice(stream);
    out
}

/// `DXIL` part data: program header, XDAT index, then the blobs.
fn part(blobs: &[(u32, &[u8])]) -> Vec<u8> {
    let mut out = vec![0u8; XDAT_OFFSET];
    out.extend_from_slice(b"XDAT");
    out.extend_from_slice(&(blobs.len() as u32).to_le_bytes());
    out.extend_from_slice(&0x24u32.to_le_bytes());
    let mut offset = out.len() + 12 * blobs.len();
    for (kind, blob) in blobs {
        for v in [*kind, offset as u32, blob.len() as u32] {
            out.extend_from_slice(&v.to_le_bytes());
        }
        offset += blob.len();
    }
    for (_, blob) in blobs {
        out.extend_from_slice(blob);
    }
    out
}

#[test]
fn nv06_linked_pixel_preserves_mask_metadata() {
    use crate::dxbc::{Container, FourCC};
    use crate::emit::{self, USER_PIXEL_MASK};

    let words = [
        0x7E00_02F2u32,
        0x7E02_02F2,
        0x7E04_02F2,
        0x7E06_02F2,
        0xF800_180F,
        0x0302_0100,
        0xBF81_0000,
    ];

    let code: Vec<u8> = words
        .iter()
        .flat_map(|w| w.to_le_bytes())
        .collect();

    let mut blob = fssm(&[(HwStage::Ps, &code)]);
    let stage = stage_data_at(&blob, HwStage::Ps);

    blob[stage + PS_INPUT_ADDR..][..4]
        .copy_from_slice(&(1u32 << 1).to_le_bytes());

    let native = part(&[(KIND_NATIVE, &xbch(&blob))]);

    // One four-component float SV_Target signature row.
    let mut output = Vec::new();

    for value in [1u32, 8, 0, 40, 0, 64, 3, 0] {
        output.extend_from_slice(&value.to_le_bytes());
    }

    output.extend_from_slice(&[15, 0, 0, 0]);
    output.extend_from_slice(&0u32.to_le_bytes());
    output.extend_from_slice(b"SV_Target\0");

    let bytes = crate::dxbc::build(&[
        (FourCC::DXIL, &native),
        (FourCC::OSG1, &output),
    ]);

    let plain = emit::translate(&bytes).expect("plain pixel");
    let linked = emit::link_pixel(&bytes).expect("linked pixel");

    let masked = emit::with_pixel_mask(|| {
        emit::translate(&bytes)
    }).expect("masked pixel");

    let linked_masked = emit::with_pixel_mask(|| {
        emit::link_pixel(&bytes)
    }).expect("linked masked pixel");

    let has_mask = |shader: &emit::HostShader| {
        shader.user_data.iter().any(|u| {
            u.root == RootType::Other(USER_PIXEL_MASK)
        })
    };

    assert!(!has_mask(&plain));
    assert!(!has_mask(&linked));
    assert!(has_mask(&masked));
    assert!(has_mask(&linked_masked));

    // Linking must preserve the original root-data ABI.
    assert_eq!(plain.user_data, linked.user_data);
    assert_eq!(masked.user_data, linked_masked.user_data);

    assert_eq!(masked.root_cbvs, linked_masked.root_cbvs);
    assert_eq!(masked.root_srvs, linked_masked.root_srvs);
    assert_eq!(masked.root_uavs, linked_masked.root_uavs);
    assert_eq!(masked.samplers, linked_masked.samplers);
    assert_eq!(masked.static_samplers, linked_masked.static_samplers);
    assert_eq!(masked.root_indexed_views, linked_masked.root_indexed_views);

    assert_ne!(linked.dxil, linked_masked.dxil);

    for shader in [&plain, &linked, &masked, &linked_masked] {
        let container = Container::parse(&shader.dxil)
            .expect("valid DXIL container");

        assert!(container.part(FourCC::DXIL).is_some());
        assert!(container.part(FourCC::PSV0).is_some());
    }

    // Scoped settings must not leak into later translations.
    let after = emit::link_pixel(&bytes).expect("linked pixel again");
    assert_eq!(linked, after);

    #[cfg(windows)]
    {
        if let Ok(mut validator) = emit::validator::Validator::load(
            emit::validator::Validator::default_path().as_deref(),
        ) {
            for shader in [&plain, &linked, &masked, &linked_masked] {
                let mut dxil = shader.dxil.clone();
                validator.validate(&mut dxil)
                    .expect("DXIL validation");
            }

            eprintln!("NV06_DXIL_VALIDATOR_PASS");
        } else {
            eprintln!("NV06_DXIL_VALIDATOR_UNAVAILABLE");
        }
    }

    eprintln!("NV06_TRANSLATION_COMPOSITION_PASS");
}

#[test]
fn finds_graphics_programs() {
    let native = xbch(&fssm(&[(HwStage::Vs, &VS_CODE), (HwStage::Ps, &PS_CODE)]));
    let data = part(&[(0x0a, b"xbop"), (KIND_NATIVE, &native)]);
    let found = native_programs(&data).unwrap();
    assert_eq!(
        found,
        [
            NativeProgram {
                stage: HwStage::Vs,
                wave64: true,
                vgprs: 28,
                layout: vec![],
                used: vec![],
                io: StageIo::Vs {
                    inputs: vec![],
                    outputs: vec![],
                },
                code: VS_CODE.to_vec()
            },
            NativeProgram {
                stage: HwStage::Ps,
                wave64: false,
                vgprs: 28,
                layout: vec![],
                used: vec![],
                io: StageIo::Ps {
                    inputs: vec![],
                    input_addr: 0,
                    db_shader_control: 0,
                    patches: vec![],
                },
                code: PS_CODE.to_vec()
            },
        ]
    );
}

#[test]
fn finds_unpacked_programs() {
    let cs_code = [13, 14, 15, 16];
    let mut blob = fssm(&[
        (HwStage::Vs, &VS_CODE),
        (HwStage::Ps, &PS_CODE),
        (HwStage::Cs, &cs_code),
    ]);
    let cs = stage_data_at(&blob, HwStage::Cs);
    for (i, value) in [0x9cu32, 8, 4, 1].into_iter().enumerate() {
        let at = cs + CS_RSRC2 + 4 * i;
        blob[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }

    let data = part(&[(KIND_NATIVE_UNPACKED, &blob)]);
    assert_eq!(
        native_programs(&data).unwrap(),
        [
            NativeProgram {
                stage: HwStage::Vs,
                wave64: true,
                vgprs: 28,
                layout: vec![],
                used: vec![],
                io: StageIo::Vs {
                    inputs: vec![],
                    outputs: vec![],
                },
                code: VS_CODE.to_vec(),
            },
            NativeProgram {
                stage: HwStage::Ps,
                wave64: false,
                vgprs: 28,
                layout: vec![],
                used: vec![],
                io: StageIo::Ps {
                    inputs: vec![],
                    input_addr: 0,
                    db_shader_control: 0,
                    patches: vec![],
                },
                code: PS_CODE.to_vec(),
            },
            NativeProgram {
                stage: HwStage::Cs,
                wave64: true,
                vgprs: 28,
                layout: vec![],
                used: vec![],
                io: StageIo::Cs(ComputeIo {
                    rsrc2: 0x9c,
                    threads: [8, 4, 1],
                }),
                code: cs_code.to_vec(),
            },
        ]
    );
}

#[test]
fn reads_mixed_xdat_entries_in_order() {
    let ps = fssm(&[(HwStage::Ps, &PS_CODE)]);
    let cs_code = [13, 14, 15, 16];
    let cs = xbch(&fssm(&[(HwStage::Cs, &cs_code)]));
    let vs = fssm(&[(HwStage::Vs, &VS_CODE)]);
    let mut data = part(&[
        (KIND_NATIVE_UNPACKED, &ps),
        (0xff, b"ignored"),
        (KIND_NATIVE, &cs),
        (KIND_NATIVE_UNPACKED, &vs),
    ]);
    let unknown_offset = XDAT_OFFSET + 12 + 12 + 4;
    data[unknown_offset..unknown_offset + 4].copy_from_slice(&u32::MAX.to_le_bytes());

    let found = native_programs(&data).unwrap();
    let programs: Vec<_> = found.iter().map(|p| (p.stage, p.code.as_slice())).collect();
    assert_eq!(
        programs,
        [
            (HwStage::Ps, PS_CODE.as_slice()),
            (HwStage::Cs, cs_code.as_slice()),
            (HwStage::Vs, VS_CODE.as_slice()),
        ]
    );
}

#[test]
fn rejects_invalid_unpacked_headers() {
    let good = fssm(&[(HwStage::Vs, &VS_CODE)]);
    let parse = |blob: &[u8]| native_programs(&part(&[(KIND_NATIVE_UNPACKED, blob)]));
    for len in 0..FSSM_HEADER {
        assert!(
            matches!(parse(&good[..len]), Err(Malformed(_))),
            "header length {len}"
        );
    }

    let mut bad = good.clone();
    bad[..4].copy_from_slice(b"TEST");
    assert!(matches!(parse(&bad), Err(Malformed(_))), "wrong magic");

    bad = good.clone();
    bad[4..8].copy_from_slice(&(FSSM_VERSION + 1).to_le_bytes());
    assert!(matches!(parse(&bad), Err(Malformed(_))), "unknown version");

    let payload_len = (good.len() - FSSM_HEADER) as u64;
    bad = good;
    for size in [payload_len - 1, payload_len + 1, u64::MAX] {
        bad[8..FSSM_HEADER].copy_from_slice(&size.to_le_bytes());
        assert!(
            matches!(parse(&bad), Err(Malformed(_))),
            "payload size {size}"
        );
    }
}

#[test]
fn rejects_out_of_bounds_unpacked_entries() {
    let blob = fssm(&[(HwStage::Vs, &VS_CODE)]);
    let good = part(&[(KIND_NATIVE_UNPACKED, &blob)]);
    let entry = XDAT_OFFSET + 12;
    for (field, value) in [
        (entry + 4, good.len() as u32 + 1),
        (entry + 8, blob.len() as u32 + 1),
        (entry + 8, u32::MAX),
    ] {
        let mut data = good.clone();
        data[field..field + 4].copy_from_slice(&value.to_le_bytes());
        assert!(matches!(
            native_programs(&data),
            Err(Malformed("XDAT entry out of bounds"))
        ));
    }
}

#[test]
fn reads_root_tables() {
    let mut blob = fssm(&[(HwStage::Ps, &PS_CODE)]);
    let record = FSSM_HEADER + u64_at(&blob, FSSM_HEADER + slot(HwStage::Ps)).unwrap() as usize;
    let tables = (blob.len() - FSSM_HEADER) as u64;
    // A table range in s9 (root slot 1), and an SRV read from it.
    for v in [3u32, 2, 1, 5] {
        blob.extend_from_slice(&v.to_le_bytes());
    }
    blob.extend_from_slice(&[9, 1, 0, 0, 0, 3, 0, 0]);
    for v in [2u32, 5, 4] {
        blob.extend_from_slice(&v.to_le_bytes());
    }
    blob.extend_from_slice(&[8, 9, 1, 0]);
    let payload = (blob.len() - FSSM_HEADER) as u64;
    blob[8..16].copy_from_slice(&payload.to_le_bytes());
    blob[record + RECORD_LAYOUT..][..8].copy_from_slice(&tables.to_le_bytes());
    blob[record + RECORD_USED..][..8].copy_from_slice(&(tables + ENTRY_SIZE).to_le_bytes());
    blob[record + RECORD_COUNTS..][..8].copy_from_slice(&[1, 0, 0, 0, 1, 0, 0, 0]);

    let p = &native_programs(&part(&[(KIND_NATIVE, &xbch(&blob))])).unwrap()[0];
    assert_eq!(
        p.layout,
        [RootParam {
            root: RootType::Table,
            table_offset_dwords: 2,
            sgprs: 1,
            base_register: 5,
            user_data: 9,
            slot: 1
        }]
    );
    assert_eq!(
        p.used,
        [UsedResource {
            kind: ResourceType::Srv,
            root: RootType::Table,
            table_offset_dwords: 2,
            lower_bound: 5,
            stride: 4,
            dwords: 8,
            user_data: 9,
            slot: 1
        }]
    );

    blob[record + RECORD_COUNTS] = 9;
    assert!(native_programs(&part(&[(KIND_NATIVE, &xbch(&blob))])).is_err());
}

#[test]
fn code_for_ir_borrows_without_export_words() {
    for stage in [HwStage::Cs, HwStage::Vs, HwStage::Ps] {
        let data = part(&[(KIND_NATIVE, &xbch(&fssm(&[(stage, &VS_CODE)])))]);
        let mut programs = native_programs(&data).unwrap();
        let p = &mut programs[0];
        let Cow::Borrowed(code) = p.code_for_ir() else {
            panic!("unpatched {stage:?} code was copied");
        };
        assert!(std::ptr::eq(code, p.code.as_slice()));
        let mut owned = p.patched_code();
        owned[0] ^= 1;
        assert_eq!(p.code, VS_CODE);

        if let StageIo::Ps { patches, .. } = &mut p.io {
            patches.push(ExportPatch {
                mrt: 0,
                offset: 0,
                code: Vec::new(),
            });
            assert!(matches!(p.code_for_ir(), Cow::Borrowed(_)));
        }
    }
}

#[test]
fn reads_pixel_io_and_applies_the_full_export_patch() {
    let code = [0xBF80_0000u32; 4]; // s_nop
    let bytes: Vec<u8> = code.iter().flat_map(|w| w.to_le_bytes()).collect();
    let mut blob = fssm(&[(HwStage::Ps, &bytes)]);
    let e = stage_data_at(&blob, HwStage::Ps);
    // TEXCOORD in row 1 (xy), read as attr0, flat.
    blob[e + PS_INPUTS..][..8].copy_from_slice(&[6, 1, 3, 0, 0, 0, 1, 1]);
    blob[e + PS_INPUT_COUNT..][..4].copy_from_slice(&1u32.to_le_bytes());
    blob[e + PS_INPUT_ADDR..][..4].copy_from_slice(&2u32.to_le_bytes());
    blob[e + PS_PATCH_SIZE..][..4].copy_from_slice(&2u32.to_le_bytes());
    // MRT1 at dword 1: the 32_ABGR variant is `exp mrt1 v0-v3 done`.
    let patch = e + PS_PATCHES + PATCH_BYTES;
    blob[patch..][..4].copy_from_slice(&1u32.to_le_bytes());
    let full = patch + 4 + PATCH_FULL * PATCH_SLOT_DWORDS * 4;
    blob[full..][..8].copy_from_slice(&[0x1f, 0x18, 0, 0xf8, 0, 1, 2, 3]);

    let p = &native_programs(&part(&[(KIND_NATIVE, &xbch(&blob))])).unwrap()[0];
    let StageIo::Ps {
        inputs,
        input_addr,
        patches,
        ..
    } = &p.io
    else {
        panic!("{:?}", p.io)
    };
    let input = PsInput {
        usage: Usage::Generic,
        row: 1,
        mask: 3,
        attr: 0,
        flat: true,
        fp16: false,
        pack2: false,
        row2: 0,
    };
    assert_eq!((&inputs[..], *input_addr), (&[input][..], 2));
    assert_eq!(patches.len(), 1);
    assert_eq!((patches[0].mrt, patches[0].offset), (1, 1));
    let Cow::Owned(patched) = p.code_for_ir() else {
        panic!("export patches need an owned copy");
    };
    assert_eq!(p.patched_code(), patched);
    assert_eq!(p.code, bytes);
    assert_eq!(patched[..4], p.code[..4]);
    assert_eq!(patched[4..12], [0x1f, 0x18, 0, 0xf8, 0, 1, 2, 3]);
    assert_eq!(patched[12..], p.code[12..]);

    blob[patch..][..4].copy_from_slice(&3u32.to_le_bytes());
    assert!(native_programs(&part(&[(KIND_NATIVE, &xbch(&blob))])).is_err());
}

#[test]
fn finds_mesh_and_compute_programs() {
    for stage in [HwStage::Ms, HwStage::Cs] {
        let data = part(&[(KIND_NATIVE, &xbch(&fssm(&[(stage, &VS_CODE)])))]);
        let found = native_programs(&data).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].stage, stage);
    }
}

#[test]
fn reads_mesh_outputs_and_limits() {
    let mut blob = fssm(&[(HwStage::Ms, &VS_CODE)]);
    let e = stage_data_at(&blob, HwStage::Ms);
    // param0 is row 1 per vertex, param2 row 0 of the primitive signature.
    blob[e + VS_OUTPUTS..][..12].copy_from_slice(&[6, 1, 0, 0, 0, 0, 6, 0, 0x82, 0, 0, 0]);
    blob[e + VS_OUTPUT_COUNT..][..4].copy_from_slice(&2u32.to_le_bytes());
    blob[e + MS_CLIP_CNTL..][..4].copy_from_slice(&0x0040_000Fu32.to_le_bytes());
    // 128 lanes, 128 vertices, 64 primitives, 13 user SGPRs, triangles.
    blob[e + MS_INFO..][..8].copy_from_slice(&[0x80, 0, 0x80, 0, 0x40, 0, 13, 2]);
    let record = e - RECORD_SIZE as usize;
    blob[record + RECORD_LDS..][..4].copy_from_slice(&16u32.to_le_bytes());
    let p = &native_programs(&part(&[(KIND_NATIVE, &xbch(&blob))])).unwrap()[0];
    let out = |row, param| VsOutput {
        usage: Usage::Generic,
        row,
        param,
        fp16: false,
        pack2: false,
    };
    assert_eq!(
        p.io,
        StageIo::Ms(MeshIo {
            outputs: vec![out(1, 0), out(0, 0x82)],
            clip_cntl: 0x0040_000F,
            threads: 128,
            max_vertices: 128,
            max_primitives: 64,
            topology: 2,
            lds_bytes: 16,
        })
    );
}

#[test]
fn mesh_stage_io_ignores_unused_vs_input_count() {
    let mut blob = fssm(&[(HwStage::Ms, &VS_CODE)]);
    let e = stage_data_at(&blob, HwStage::Ms);
    // Mesh stage data has no vertex inputs; E+0xc4 is unused by MS.
    blob[e + VS_INPUT_COUNT..][..4].copy_from_slice(&u32::MAX.to_le_bytes());
    let p = &native_programs(&part(&[(KIND_NATIVE, &xbch(&blob))])).unwrap()[0];
    assert!(matches!(p.io, StageIo::Ms(_)));
}

#[test]
fn compute_dispatch_settings() {
    // 5 user SGPRs, group id x and y, thread ids in v0-v1, 1 KiB LDS.
    let cs = ComputeIo {
        rsrc2: 0x1098A,
        threads: [16, 16, 1],
    };
    assert_eq!(cs.user_sgprs(), 5);
    assert_eq!(cs.system_sgprs(), ([Some(5), Some(6), None], None));
    assert_eq!((cs.thread_id_vgprs(), cs.lds_bytes()), (2, 1024));
    // 6 user SGPRs, all three group ids, v0-v2, no LDS.
    let cs = ComputeIo {
        rsrc2: 0x138C,
        threads: [8, 8, 1],
    };
    assert_eq!(cs.system_sgprs(), ([Some(6), Some(7), Some(8)], None));
    assert_eq!((cs.thread_id_vgprs(), cs.lds_bytes()), (3, 0));
}

#[test]
fn initialized_sgprs_covers_user_system_and_scratch() {
    // 5 user SGPRs, group ids x and y (s5, s6), no scratch: s0..=s6.
    let cs = ComputeIo {
        rsrc2: 0x1098A,
        threads: [16, 16, 1],
    };
    assert_eq!(cs.initialized_sgprs(), 7);
    // All three group ids after 6 user SGPRs, plus the info SGPR: s0..=s9.
    let cs = ComputeIo {
        rsrc2: 0x78C,
        threads: [8, 8, 1],
    };
    assert_eq!(cs.initialized_sgprs(), 10);
    // The same with scratch enabled adds the wave offset: s0..=s10.
    let cs = ComputeIo {
        rsrc2: 0x78D,
        threads: [8, 8, 1],
    };
    assert_eq!(cs.initialized_sgprs(), 11);
}

#[test]
fn reads_every_native_blob() {
    let es = xbch(&fssm(&[(HwStage::Es, &VS_CODE)]));
    let vs = xbch(&fssm(&[(HwStage::Vs, &VS_CODE)]));
    let data = part(&[(0x12, &[0; 16]), (KIND_NATIVE, &es), (KIND_NATIVE, &vs)]);
    let stages: Vec<_> = native_programs(&data)
        .unwrap()
        .iter()
        .map(|p| p.stage)
        .collect();
    assert_eq!(stages, [HwStage::Es, HwStage::Vs]);
}

#[test]
fn pc_layout_has_none() {
    assert!(native_programs(&[0u8; 64]).unwrap().is_empty());
    assert!(
        native_programs(&part(&[(0x0a, b"xbop")]))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn rejects_corrupt_blobs() {
    let good = xbch(&fssm(&[(HwStage::Ls, &VS_CODE)]));
    let corrupt = |at: usize, byte: u8| {
        let mut blob = good.clone();
        blob[at] = byte;
        native_programs(&part(&[(KIND_NATIVE, &blob)]))
    };
    assert!(corrupt(4, 9).is_err(), "unknown version");
    assert!(corrupt(16, 0xFF).is_err(), "stated size");
    assert!(corrupt(XBCH_HEADER + 2, 0xFF).is_err(), "zlib stream");
    assert!(native_programs(&part(&[(KIND_NATIVE, &good[..20])])).is_err());

    let mut bad_record = fssm(&[(HwStage::Ls, &VS_CODE)]);
    let at = FSSM_HEADER + slot(HwStage::Ls);
    bad_record[at..at + 8].copy_from_slice(&u64::MAX.to_le_bytes());
    assert!(native_programs(&part(&[(KIND_NATIVE, &xbch(&bad_record))])).is_err());
}

#[test]
fn rejects_truncated_oversized_and_bad_checksum_xbch_streams() {
    let plain = fssm(&[(HwStage::Vs, &VS_CODE)]);
    let good = xbch(&plain);
    assert_eq!(unpack(&good).unwrap(), plain);

    // Truncated zlib stream (drop last byte, update packed length).
    let mut truncated = good[..good.len() - 1].to_vec();
    let new_packed = (truncated.len() - XBCH_HEADER) as u64;
    truncated[8..16].copy_from_slice(&new_packed.to_le_bytes());
    assert!(unpack(&truncated).is_err());

    // Stated unpacked size smaller than the inflated output.
    let mut oversized = good.clone();
    oversized[16..24].copy_from_slice(&((plain.len() - 1) as u64).to_le_bytes());
    assert!(unpack(&oversized).is_err());

    // Stated unpacked size larger than the inflated output.
    let mut underfilled = good.clone();
    underfilled[16..24].copy_from_slice(&((plain.len() + 1) as u64).to_le_bytes());
    assert!(unpack(&underfilled).is_err());

    // Corrupt Adler-32 trailer.
    let mut bad_adler = good.clone();
    *bad_adler.last_mut().unwrap() ^= 1;
    assert!(unpack(&bad_adler).is_err());
}

/// A 32-byte metadata record.
#[allow(clippy::too_many_arguments)]
fn record(tag: u8, kind: u8, root: u8, offset: u32, register: u32, dwords: u8, user: u8, slot: u8) -> [u8; 32] {
    let mut r = [0u8; 32];
    r[0] = tag;
    r[4] = kind;
    r[5] = root;
    r[8..12].copy_from_slice(&offset.to_le_bytes());
    r[12..16].copy_from_slice(&register.to_le_bytes());
    r[16..20].copy_from_slice(&4u32.to_le_bytes());
    r[20] = dwords;
    r[21] = user;
    r[22] = slot;
    r[24..28].copy_from_slice(&u32::MAX.to_le_bytes());
    r
}

/// Version 3 metadata shaped as the title's: an SRV table, a UAV table,
/// a declaration, the hash.
fn loose_v3() -> Vec<u8> {
    let mut m = vec![0u8; 0x38];
    m[0] = 3;
    m.extend(record(0x41, 0, 3, 0, 266, 8, 4, 0));
    m.extend(record(0x41, 3, 3, 8, 25, 8, 4, 0));
    m.extend(record(0x42, 0, 0, 0, 266, 0, 0, 0));
    m.extend(record(0x43, 0, 0, 0, 0, 0, 0, 0));
    let size = (m.len() - 0x14) as u32;
    m[4..8].copy_from_slice(&size.to_le_bytes());
    m
}

fn packet(threads: [u16; 3], rsrc2: u32) -> Vec<u8> {
    let mut p = vec![0u8; 0x1c];
    for (i, t) in threads.iter().enumerate() {
        p[PACKET_THREADS + 2 * i..][..2].copy_from_slice(&t.to_le_bytes());
    }
    p[PACKET_RSRC1..][..4].copy_from_slice(&0x402c_0345u32.to_le_bytes());
    p[PACKET_RSRC2..][..4].copy_from_slice(&rsrc2.to_le_bytes());
    p
}

#[test]
fn loose_metadata_reads_both_versions() {
    let m = loose_metadata(&loose_v3()).unwrap();
    assert_eq!((m.version, m.code_dwords), (3, 0));
    assert_eq!(m.layout.len(), 1);
    assert_eq!(m.used.iter().map(|u| (u.kind, u.lower_bound)).collect::<Vec<_>>(),
        [(ResourceType::Srv, 266), (ResourceType::Uav, 25)]);
    let mut v2 = vec![2, 0, 0, 0, 0, 0, 0, 0, 0x66, 0, 0, 0, 0x40, 8, 1, 0];
    v2.extend(record(0x41, 2, 3, 0x10, 2, 4, 8, 2));
    v2.extend(record(0x43, 0, 0, 0, 0, 0, 0, 0));
    let size = (v2.len() - 0xc) as u32;
    v2[4..8].copy_from_slice(&size.to_le_bytes());
    let m = loose_metadata(&v2).unwrap();
    assert_eq!((m.version, m.code_dwords, m.used[0].kind), (2, 0x66, ResourceType::Cbv));
    v2.push(0);
    assert!(loose_metadata(&v2).is_err());
}

#[test]
fn loose_compute_parts_make_a_container() {
    let mut code = vec![0u8; 0x40];
    code[0x3c..].copy_from_slice(&0xbf81_0000u32.to_le_bytes());
    let c = loose_compute(&packet([8, 8, 1], 0x8c), &code, &loose_v3()).unwrap();
    let c = crate::Container::parse(&c).unwrap();
    let p = native_programs(c.part(crate::FourCC::ACCC).unwrap().data).unwrap().remove(0);
    assert_eq!(p.stage, HwStage::Cs);
    assert_eq!(p.code, code);
    assert_eq!(p.io, StageIo::Cs(ComputeIo { rsrc2: 0x8c, threads: [8, 8, 1] }));
    assert_eq!(p.used.len(), 2);
    // The registers as read back after the title reused them: no thread
    // group, no RSRC2.
    assert!(loose_compute(&packet([0x49ef, 0, 1], 0), &code, &loose_v3()).is_err());
    assert!(loose_compute(&packet([64, 32, 1], 0x8c), &code, &loose_v3()).is_err());
}
