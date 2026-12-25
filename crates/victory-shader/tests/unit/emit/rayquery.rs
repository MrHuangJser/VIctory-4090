use std::io::Read;

use super::*;
use crate::dxbc::{Container, FourCC};
use crate::emit::shader::SLOT_MEMORY;

fn extract_shader_name(container: &[u8]) -> String {
    // Look for `CS_` ASCII identifier inside the container's debug/name chunks.
    for i in 0..container.len().saturating_sub(4) {
        if &container[i..i + 3] == b"CS_" {
            let end = container[i..]
                .iter()
                .position(|&b| !(b.is_ascii_alphanumeric() || b == b'_'))
                .map_or(container.len(), |n| i + n);
            if (6..=120).contains(&(end - i))
                && let Ok(s) = std::str::from_utf8(&container[i..end])
            {
                return s.to_owned();
            }
        }
    }
    String::from("<unnamed>")
}

#[test]
fn expand_ptr_vals_ignores_implicit_old_dst_on_v_mov_overwrite() {
    // v1 = 1 (instance ptr root); v2 = 2 (unrelated zero/init);
    // v3 = v_mov_b32 v1 (explicit copy -> MUST expand);
    // v1 = v_mov_b32 v2 (overwrites v1; old v1 is only an implicit old-dst read -> MUST NOT expand!).
    let words: &[u32] = &[
        0x7E02_0281, // v_mov_b32 v1, 1
        0x7E04_0282, // v_mov_b32 v2, 2
        0x7E06_0301, // v_mov_b32 v3, v1
        0x7E02_0302, // v_mov_b32 v1, v2
        0xBF81_0000, // s_endpgm
    ];
    let code: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let p = crate::ir::build(&code, false, 8).unwrap();
    let ir = IrIndex::build(&p);
    let root_v1 = p.blocks[0].insts[0].write(Reg::V(1)).unwrap();
    let copy_v3 = p.blocks[0].insts[2].write(Reg::V(3)).unwrap();
    let overwritten_v1 = p.blocks[0].insts[3].write(Reg::V(1)).unwrap();
    let roots = HashSet::from([root_v1]);
    let allowed = HashSet::from([0usize]);
    let expanded = expand_ptr_vals(&ir, &roots, &allowed);
    assert!(expanded.contains(&root_v1));
    assert!(expanded.contains(&copy_v3), "explicit v_mov_b32 copy must propagate");
    assert!(
        !expanded.contains(&overwritten_v1),
        "v_mov_b32 overwrite must not propagate taint through implicit old-dst read"
    );
}

#[test]
fn disjoint_outside_recognizes_atom_phi_else_branch() {
    // Models the `if (v0 == 0) { v1 = 5; } else { v2 = v1 + v3; }` RDNA2 pattern
    // where `s_andn2_b32 exec, s3, exec` at the `else` merge block creates an
    // `Atom::Phi(exec)` that is `true` on the `then` edge and `false` on the `else` path.
    let words: &[u32] = &[
        // B0: v1 = 1; s3 = exec; v_cmpx_eq_u32 0, v0; s_cbranch_execz -> B2
        0x7E02_0281, // 0: v_mov_b32 v1, 1
        0xBE83_037E, // 4: s_mov_b32 s3, exec_lo
        0x7DA4_0080, // 8: v_cmpx_eq_u32 0, v0
        0xBF88_0002, // 12: s_cbranch_execz +2 -> word 6 (B2)
        // B1 (simulated BVH loop block): v1 = 5; s_mov_b32 exec, s4 (saved active = true)
        0x7E02_0285, // 16: v_mov_b32 v1, 5
        0xBEFE_037E, // 20: s_mov_b32 exec_lo, exec_lo
        // B2 (`else` merge): s_andn2_b32 exec, s3, exec; s_cbranch_execz -> B4
        0x8A7E_7E03, // 24: s_andn2_b32 exec_lo, s3, exec_lo
        0xBF88_0001, // 28: s_cbranch_execz +1 -> word 9 (B4)
        // B3 (`else` body): v2 = v1 + v3
        0x4A04_0701, // 32: v_add_nc_u32 v2, v1, v3
        // B4: s_endpgm
        0xBF81_0000, // 36: s_endpgm
    ];
    let code: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let p = crate::ir::build(&code, false, 8).unwrap();
    let st = crate::structure::structure(&p).unwrap();
    let ir = IrIndex::build(&p);
    let loop_v1 = p.blocks[1].insts[0].write(Reg::V(1)).unwrap();
    let loop_blocks = HashSet::from([1usize]);
    let other_skipped = HashSet::new();
    assert!(
        is_only_implicit_or_disjoint_outside(&ir, &st, 1, loop_v1, &loop_blocks, &other_skipped),
        "else-branch read of v1 must be proven disjoint from then-branch def via Atom::Phi"
    );
}

#[test]
fn lift_cached_title_rt_shaders() {
    // A pipeline cache's `known-shaders.bin` (outside the repository): unset, skipped.
    let Ok(path) = std::env::var("VICTORY_KNOWN_SHADERS") else {
        eprintln!("VICTORY_KNOWN_SHADERS unset; skipped");
        return;
    };
    let Ok(mut f) = std::fs::File::open(&path) else {
        eprintln!("no cached known-shaders.bin at {path}; skipped");
        return;
    };
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).unwrap();

    let was_hw = super::super::TEST_HW_RT.replace(Some(true));
    let was_wave = super::super::TEST_HOST_WAVE.replace(Some(32));

    #[cfg(windows)]
    let mut validator = super::super::super::validator::Validator::load(
        super::super::super::validator::Validator::default_path().as_deref(),
    )
    .ok();

    let mut pos = 0usize;
    let mut total_bvh64 = 0usize;
    let mut total_bvh32 = 0usize;
    let mut lifted_shaders = 0usize;
    #[allow(unused_mut)]
    let mut validated = 0usize;
    let mut failed_translate: Vec<(String, String, String)> = Vec::new();
    #[allow(unused_mut)]
    let mut failed_validate: Vec<(String, String, String)> = Vec::new();

    while pos + 37 <= buf.len() {
        let stage = buf[pos];
        let hash = &buf[pos + 1..pos + 33];
        let len = u32::from_le_bytes(buf[pos + 33..pos + 37].try_into().unwrap()) as usize;
        pos += 37;
        if pos + len > buf.len() {
            break;
        }
        let container = &buf[pos..pos + len];
        pos += len;
        // stage 5 = compute
        if stage != 5 {
            continue;
        }
        let Ok(c) = Container::parse(container) else { continue };
        let Some(dxil_part) = c.part(FourCC::DXIL).or(c.part(FourCC::ACCC)) else { continue };
        let Ok(progs) = crate::native_programs(dxil_part.data) else { continue };
        let Some(native) = progs.into_iter().find(|p| p.stage == HwStage::Cs) else { continue };
        let Ok(insts) = crate::gfx10::decode(&native.code) else { continue };
        let n64 = insts.iter().filter(|i| i.name() == Some("image_bvh64_intersect_ray")).count();
        let n32 = insts.iter().filter(|i| i.name() == Some("image_bvh_intersect_ray")).count();
        if n64 == 0 && n32 == 0 {
            continue;
        }
        if n64 > 0 {
            total_bvh64 += 1;
        } else {
            total_bvh32 += 1;
        }
        let hex: String = hash[..8].iter().map(|b| format!("{b:02x}")).collect();
        let name = extract_shader_name(container);
        if let Ok(flt) = std::env::var("VICTORY_SHADER_FILTER")
            && !name.contains(&flt)
            && !hex.contains(&flt)
        {
            continue;
        }
        match super::super::super::translate(container) {
            Ok(hs) => {
                let has_mem = hs.root_srvs.contains(&SLOT_MEMORY);
                let lifted = !hs.tlas_srvs.is_empty();
                if lifted {
                    lifted_shaders += 1;
                    let expect_zero_mem = name.starts_with("CS_ScreenProbes_TraceRays")
                        || name.starts_with("CS_Primary_GatherVBuffer")
                        || name.starts_with("CS_IrradianceCache_GatherVBuffer")
                        || name.starts_with("CS_IrradianceCache_ShadowTrace")
                        || name.starts_with("CS_GatherAlphaVBuffer")
                        || name.starts_with("CS_PPR_Raytrace")
                        || name.starts_with("CS_RaytraceVBuffer")
                        || name.starts_with("CS_RaytraceShadows")
                        || (name.starts_with("CS_RTShadowTrace32")
                            && name.contains("FarOnly"));
                    assert!(
                        !expect_zero_mem || !has_mem,
                        "lifted shader {hex} {name} still references SLOT_MEMORY (un-lifted BVH attr load)"
                    );
                }
                eprintln!(
                    "OK   {hex} {name:64} wave64={} bvh64={n64} bvh32={n32} lifted={lifted} tlas={:?} slot_mem={has_mem} dxil={}B",
                    native.wave64,
                    hs.tlas_srvs,
                    hs.dxil.len()
                );
                #[cfg(windows)]
                if lifted && let Some(v) = validator.as_mut() {
                    let mut copy = hs.dxil.clone();
                    match v.validate(&mut copy) {
                        Ok(()) => validated += 1,
                        Err(e) => {
                            eprintln!("  VALIDATE FAIL {hex} {name}: {e}");
                            failed_validate.push((hex, name, e.to_string()));
                        }
                    }
                }
            }
            Err(e) => {
                eprintln!("FAIL {hex} {name:64} wave64={} bvh64={n64} bvh32={n32}: {e}", native.wave64);
                failed_translate.push((hex, name, e.to_string()));
            }
        }
    }

    super::super::TEST_HW_RT.set(was_hw);
    super::super::TEST_HOST_WAVE.set(was_wave);

    eprintln!(
        "SUMMARY: bvh64={total_bvh64} bvh32={total_bvh32} lifted={lifted_shaders} validated={validated} fail_tr={} fail_val={}",
        failed_translate.len(),
        failed_validate.len()
    );
    assert!(
        failed_translate.is_empty(),
        "translation failures: {failed_translate:#?}"
    );
    assert!(
        failed_validate.is_empty(),
        "dxil.dll validation failures: {failed_validate:#?}"
    );
    assert!(lifted_shaders > 0, "expected at least one lifted bvh64 shader");
}

/// Compiles every lifted RT compute shader of the title (both `bvh64` and `bvh32`)
/// into a real D3D12 compute PSO on the host GPU (via vkd3d-proton + driver
/// SPIR-V compiler), ensuring zero DXIL-to-SPIR-V or driver regressions
/// before launching the title.
#[cfg(windows)]
#[test]
fn lifted_title_rt_shaders_compile_to_d3d12_psos() {
    use windows::Win32::Graphics::Direct3D12::*;

    // A pipeline cache's `known-shaders.bin` (outside the repository): unset, skipped.
    let Ok(path) = std::env::var("VICTORY_KNOWN_SHADERS") else {
        eprintln!("VICTORY_KNOWN_SHADERS unset; skipped");
        return;
    };
    let Ok(mut f) = std::fs::File::open(&path) else {
        eprintln!("no cached known-shaders.bin at {path}; skipped");
        return;
    };
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).unwrap();

    let Ok(host) = crate::emit::host::Host::new(false) else {
        eprintln!("no D3D12 host GPU; skipped");
        return;
    };
    let mut opts5 = D3D12_FEATURE_DATA_D3D12_OPTIONS5::default();
    // SAFETY: plain feature query.
    let tier_ok = unsafe {
        host.device.CheckFeatureSupport(
            D3D12_FEATURE_D3D12_OPTIONS5,
            (&raw mut opts5).cast(),
            size_of_val(&opts5) as u32,
        )
    }
    .is_ok()
        && opts5.RaytracingTier.0 >= D3D12_RAYTRACING_TIER_1_1.0;
    assert!(tier_ok, "expected DXR 1.1 on host GPU");

    let mut validator = super::super::super::validator::Validator::load(
        super::super::super::validator::Validator::default_path().as_deref(),
    )
    .ok();

    let was_hw = super::super::TEST_HW_RT.replace(Some(true));
    let was_wave = super::super::TEST_HOST_WAVE.replace(Some(32));

    let mut pos = 0usize;
    let mut compiled = 0usize;
    let mut failures: Vec<(String, String, String)> = Vec::new();

    while pos + 37 <= buf.len() {
        let stage = buf[pos];
        let hash = &buf[pos + 1..pos + 33];
        let len = u32::from_le_bytes(buf[pos + 33..pos + 37].try_into().unwrap()) as usize;
        pos += 37;
        if pos + len > buf.len() {
            break;
        }
        let container = &buf[pos..pos + len];
        pos += len;
        if stage != 5 {
            continue;
        }
        let Ok(c) = Container::parse(container) else { continue };
        let Some(dxil_part) = c.part(FourCC::DXIL).or(c.part(FourCC::ACCC)) else { continue };
        let Ok(progs) = crate::native_programs(dxil_part.data) else { continue };
        let Some(native) = progs.into_iter().find(|p| p.stage == HwStage::Cs) else { continue };
        let Ok(insts) = crate::gfx10::decode(&native.code) else { continue };
        let is_rt = insts.iter().any(|i| {
            matches!(
                i.name(),
                Some("image_bvh64_intersect_ray" | "image_bvh_intersect_ray")
            )
        });
        if !is_rt {
            continue;
        }
        let hex: String = hash[..8].iter().map(|b| format!("{b:02x}")).collect();
        let name = extract_shader_name(container);
        if let Ok(flt) = std::env::var("VICTORY_SHADER_FILTER")
            && !name.contains(&flt)
            && !hex.contains(&flt)
        {
            continue;
        }
        let mut hs = match super::super::super::translate(container) {
            Ok(hs) => hs,
            Err(e) => {
                failures.push((hex, name, format!("translate: {e}")));
                continue;
            }
        };
        if hs.tlas_srvs.is_empty() {
            continue;
        }
        if let Some(v) = validator.as_mut()
            && let Err(e) = v.validate(&mut hs.dxil)
        {
            failures.push((hex, name, format!("dxil.dll: {e}")));
            continue;
        }

        // Build exact matching D3D12 root signature (mirrors `victory-gpu/src/pipeline/host.rs`).
        let mut params: Vec<D3D12_ROOT_PARAMETER1> = Vec::new();
        let dwords = hs.user_data_dwords();
        if dwords > 0 {
            params.push(D3D12_ROOT_PARAMETER1 {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
                Anonymous: D3D12_ROOT_PARAMETER1_0 {
                    Constants: D3D12_ROOT_CONSTANTS {
                        ShaderRegister: 0,
                        RegisterSpace: crate::emit::USER_DATA_SPACE,
                        Num32BitValues: dwords,
                    },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            });
        }
        for (slots, kind) in [
            (&hs.root_cbvs, D3D12_ROOT_PARAMETER_TYPE_CBV),
            (&hs.root_srvs, D3D12_ROOT_PARAMETER_TYPE_SRV),
            (&hs.root_uavs, D3D12_ROOT_PARAMETER_TYPE_UAV),
        ] {
            for &slot in slots {
                params.push(D3D12_ROOT_PARAMETER1 {
                    ParameterType: kind,
                    Anonymous: D3D12_ROOT_PARAMETER1_0 {
                        Descriptor: D3D12_ROOT_DESCRIPTOR1 {
                            ShaderRegister: u32::from(slot),
                            RegisterSpace: crate::emit::ROOT_CBV_SPACE,
                            Flags: D3D12_ROOT_DESCRIPTOR_FLAG_DATA_VOLATILE,
                        },
                    },
                    ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
                });
            }
        }
        let samplers: Vec<D3D12_STATIC_SAMPLER_DESC> = hs
            .static_samplers
            .iter()
            .enumerate()
            .map(|(n, s)| D3D12_STATIC_SAMPLER_DESC {
                Filter: D3D12_FILTER(s.filter_for_host(false) as i32),
                AddressU: D3D12_TEXTURE_ADDRESS_MODE(s.address[0] as i32),
                AddressV: D3D12_TEXTURE_ADDRESS_MODE(s.address[1] as i32),
                AddressW: D3D12_TEXTURE_ADDRESS_MODE(s.address[2] as i32),
                MipLODBias: s.mip_lod_bias,
                MaxAnisotropy: s.max_anisotropy,
                ComparisonFunc: D3D12_COMPARISON_FUNC(s.comparison as i32),
                BorderColor: D3D12_STATIC_BORDER_COLOR(s.border as i32),
                MinLOD: s.min_lod,
                MaxLOD: s.max_lod,
                ShaderRegister: n as u32,
                RegisterSpace: crate::emit::SAMPLER_SPACE,
                ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            })
            .collect();
        let rs_desc = D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
            Version: D3D_ROOT_SIGNATURE_VERSION_1_1,
            Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 {
                Desc_1_1: D3D12_ROOT_SIGNATURE_DESC1 {
                    NumParameters: params.len() as u32,
                    pParameters: if params.is_empty() { std::ptr::null() } else { params.as_ptr() },
                    NumStaticSamplers: samplers.len() as u32,
                    pStaticSamplers: if samplers.is_empty() { std::ptr::null() } else { samplers.as_ptr() },
                    Flags: D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED
                        | D3D12_ROOT_SIGNATURE_FLAG_SAMPLER_HEAP_DIRECTLY_INDEXED,
                },
            },
        };
        // SAFETY: valid root signature + validated DXIL bytecode.
        let pso_res: windows::core::Result<ID3D12PipelineState> = unsafe {
            let mut blob = None;
            D3D12SerializeVersionedRootSignature(&rs_desc, &mut blob, None).and_then(|()| {
                let blob = blob.unwrap();
                let rs_bytes = std::slice::from_raw_parts(
                    blob.GetBufferPointer().cast::<u8>(),
                    blob.GetBufferSize(),
                );
                let root: ID3D12RootSignature = host.device.CreateRootSignature(0, rs_bytes)?;
                host.device
                    .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                        pRootSignature: std::mem::transmute_copy(&root),
                        CS: D3D12_SHADER_BYTECODE {
                            pShaderBytecode: hs.dxil.as_ptr().cast(),
                            BytecodeLength: hs.dxil.len(),
                        },
                        ..Default::default()
                    })
            })
        };
        match pso_res {
            Ok(_pso) => {
                compiled += 1;
                eprintln!("PSO-OK {hex} {name}");
            }
            Err(e) => {
                eprintln!("PSO-FAIL {hex} {name}: {e}");
                failures.push((hex, name, format!("CreateComputePipelineState: {e}")));
            }
        }
    }

    super::super::TEST_HW_RT.set(was_hw);
    super::super::TEST_HOST_WAVE.set(was_wave);

    eprintln!("PSO-SUMMARY: compiled={compiled} failures={}", failures.len());
    assert!(failures.is_empty(), "PSO compile failures: {failures:#?}");
    assert!(compiled > 0, "expected compiled lifted RT PSOs");
}

/// Executes a real lifted Template B (`bvh32`) RT shader
/// (`CS_LaserLightShadowRaytracing`) end-to-end on the host GPU's RT cores
/// against a real DXR 1.1 BLAS + TLAS, verifying hit distance (`t + 0.04`),
/// miss (`FLT_MAX`), and inactive-lane preservation (`FLT_MAX`).
#[cfg(windows)]
#[test]
fn lifted_title_laser_shadow_executes_on_rt_cores() {
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::*;
    use windows::core::Interface;

    // A pipeline cache's `known-shaders.bin` (outside the repository): unset, skipped.
    let Ok(path) = std::env::var("VICTORY_KNOWN_SHADERS") else {
        eprintln!("VICTORY_KNOWN_SHADERS unset; skipped");
        return;
    };
    let Ok(mut f) = std::fs::File::open(&path) else {
        eprintln!("no cached known-shaders.bin at {path}; skipped");
        return;
    };
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).unwrap();

    let mut target_container: Option<&[u8]> = None;
    let mut pos = 0usize;
    while pos + 37 <= buf.len() {
        let stage = buf[pos];
        let len = u32::from_le_bytes(buf[pos + 33..pos + 37].try_into().unwrap()) as usize;
        pos += 37;
        if pos + len > buf.len() {
            break;
        }
        let container = &buf[pos..pos + len];
        pos += len;
        if stage == 5
            && extract_shader_name(container).contains("CS_LaserLightShadowRaytracing")
            && let Ok(c) = Container::parse(container)
            && let Some(dp) = c.part(FourCC::DXIL).or(c.part(FourCC::ACCC))
            && let Ok(progs) = crate::native_programs(dp.data)
            && let Some(nat) = progs.into_iter().find(|p| p.stage == HwStage::Cs)
            && let Ok(insts) = crate::gfx10::decode(&nat.code)
            && insts.iter().any(|i| i.name() == Some("image_bvh_intersect_ray"))
        {
            target_container = Some(container);
            break;
        }
    }
    let Some(container) = target_container else {
        eprintln!("CS_LaserLightShadowRaytracing not in known-shaders.bin; skipped");
        return;
    };

    let was_hw = super::super::TEST_HW_RT.replace(Some(true));
    let was_wave = super::super::TEST_HOST_WAVE.replace(Some(32));
    let mut hs = super::super::super::translate(container)
        .expect("translate CS_LaserLightShadowRaytracing");
    super::super::TEST_HW_RT.set(was_hw);
    super::super::TEST_HOST_WAVE.set(was_wave);

    assert!(!hs.tlas_srvs.is_empty(), "expected lifted TLAS SRV");
    assert!(!hs.root_srvs.contains(&SLOT_MEMORY), "expected SLOT_MEMORY eliminated");

    if let Ok(mut v) = super::super::super::validator::Validator::load(
        super::super::super::validator::Validator::default_path().as_deref(),
    ) {
        v.validate(&mut hs.dxil).expect("dxil.dll validation");
    }

    let Ok(host) = crate::emit::host::Host::new(false) else {
        return;
    };
    let make_buf = |heap: D3D12_HEAP_TYPE,
                    bytes: u64,
                    flags: D3D12_RESOURCE_FLAGS,
                    state: D3D12_RESOURCE_STATES|
     -> ID3D12Resource {
        let mut res: Option<ID3D12Resource> = None;
        unsafe {
            host.device
                .CreateCommittedResource(
                    &D3D12_HEAP_PROPERTIES { Type: heap, ..Default::default() },
                    D3D12_HEAP_FLAG_NONE,
                    &D3D12_RESOURCE_DESC {
                        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                        Width: bytes.max(256),
                        Height: 1,
                        DepthOrArraySize: 1,
                        MipLevels: 1,
                        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                        Flags: flags,
                        ..Default::default()
                    },
                    state,
                    None,
                    &mut res,
                )
                .expect("CreateCommittedResource");
        }
        res.unwrap()
    };

    unsafe {
        let dev5: ID3D12Device5 = host.device.cast().expect("ID3D12Device5");

        // Build exact matching root signature.
        let mut params: Vec<D3D12_ROOT_PARAMETER1> = Vec::new();
        let ud_dwords = hs.user_data_dwords();
        let ud_param = if ud_dwords > 0 {
            let idx = params.len() as u32;
            params.push(D3D12_ROOT_PARAMETER1 {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
                Anonymous: D3D12_ROOT_PARAMETER1_0 {
                    Constants: D3D12_ROOT_CONSTANTS {
                        ShaderRegister: 0,
                        RegisterSpace: crate::emit::USER_DATA_SPACE,
                        Num32BitValues: ud_dwords,
                    },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            });
            Some(idx)
        } else {
            None
        };
        let mut tlas_param = None;
        let mut strides_param = None;
        for (slots, kind) in [
            (&hs.root_cbvs, D3D12_ROOT_PARAMETER_TYPE_CBV),
            (&hs.root_srvs, D3D12_ROOT_PARAMETER_TYPE_SRV),
            (&hs.root_uavs, D3D12_ROOT_PARAMETER_TYPE_UAV),
        ] {
            for &slot in slots {
                let p_idx = params.len() as u32;
                if kind == D3D12_ROOT_PARAMETER_TYPE_SRV && slot == SLOT_TLAS_BASE {
                    tlas_param = Some(p_idx);
                }
                if kind == D3D12_ROOT_PARAMETER_TYPE_SRV && slot == crate::emit::SLOT_STRIDES {
                    strides_param = Some(p_idx);
                }
                params.push(D3D12_ROOT_PARAMETER1 {
                    ParameterType: kind,
                    Anonymous: D3D12_ROOT_PARAMETER1_0 {
                        Descriptor: D3D12_ROOT_DESCRIPTOR1 {
                            ShaderRegister: u32::from(slot),
                            RegisterSpace: crate::emit::ROOT_CBV_SPACE,
                            Flags: D3D12_ROOT_DESCRIPTOR_FLAG_DATA_VOLATILE,
                        },
                    },
                    ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
                });
            }
        }
        let rs_desc = D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
            Version: D3D_ROOT_SIGNATURE_VERSION_1_1,
            Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 {
                Desc_1_1: D3D12_ROOT_SIGNATURE_DESC1 {
                    NumParameters: params.len() as u32,
                    pParameters: params.as_ptr(),
                    Flags: D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED
                        | D3D12_ROOT_SIGNATURE_FLAG_SAMPLER_HEAP_DIRECTLY_INDEXED,
                    ..Default::default()
                },
            },
        };
        let mut blob = None;
        D3D12SerializeVersionedRootSignature(&rs_desc, &mut blob, None).unwrap();
        let blob = blob.unwrap();
        let rs_bytes = std::slice::from_raw_parts(
            blob.GetBufferPointer().cast::<u8>(),
            blob.GetBufferSize(),
        );
        let root: ID3D12RootSignature = host.device.CreateRootSignature(0, rs_bytes).unwrap();
        let pso: ID3D12PipelineState = host
            .device
            .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                CS: D3D12_SHADER_BYTECODE {
                    pShaderBytecode: hs.dxil.as_ptr().cast(),
                    BytecodeLength: hs.dxil.len(),
                },
                ..Default::default()
            })
            .expect("CreateComputePipelineState for CS_LaserLightShadowRaytracing");

        // Build BLAS with 2 triangles at z=0:
        //   tri 0 (front-facing CW from -Z): (0,0,0), (0,1,0), (1,0,0) -> normal (0,0,-1) -> HIT!
        //   tri 1 (back-facing CCW from -Z): (3,0,0), (4,0,0), (3,1,0) -> normal (0,0,+1) -> CULLED by RAY_FLAG_CULL_BACK_FACING_TRIANGLES (0x10)!
        let verts: [f32; 18] = [
            0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 1.0, 0.0, 0.0,
            3.0, 0.0, 0.0, 4.0, 0.0, 0.0, 3.0, 1.0, 0.0,
        ];
        let vb = make_buf(
            D3D12_HEAP_TYPE_UPLOAD,
            size_of_val(&verts) as u64,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_GENERIC_READ,
        );
        let mut ptr = std::ptr::null_mut();
        vb.Map(0, None, Some(&mut ptr)).unwrap();
        std::ptr::copy_nonoverlapping(verts.as_ptr().cast::<u8>(), ptr.cast(), size_of_val(&verts));
        vb.Unmap(0, None);

        let geom = D3D12_RAYTRACING_GEOMETRY_DESC {
            Type: D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES,
            Flags: D3D12_RAYTRACING_GEOMETRY_FLAG_OPAQUE,
            Anonymous: D3D12_RAYTRACING_GEOMETRY_DESC_0 {
                Triangles: D3D12_RAYTRACING_GEOMETRY_TRIANGLES_DESC {
                    VertexFormat: DXGI_FORMAT_R32G32B32_FLOAT,
                    VertexCount: 6,
                    VertexBuffer: D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE {
                        StartAddress: vb.GetGPUVirtualAddress(),
                        StrideInBytes: 12,
                    },
                    ..Default::default()
                },
            },
        };
        let blas_inputs = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
            Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_BOTTOM_LEVEL,
            Flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE,
            NumDescs: 1,
            DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
            Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 {
                pGeometryDescs: &geom,
            },
        };
        let mut blas_info = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
        dev5.GetRaytracingAccelerationStructurePrebuildInfo(&blas_inputs, &mut blas_info);
        let blas_buf = make_buf(
            D3D12_HEAP_TYPE_DEFAULT,
            blas_info.ResultDataMaxSizeInBytes,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE,
        );
        let blas_scratch = make_buf(
            D3D12_HEAP_TYPE_DEFAULT,
            blas_info.ScratchDataSizeInBytes,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_COMMON,
        );
        let inst = D3D12_RAYTRACING_INSTANCE_DESC {
            Transform: [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0],
            _bitfield1: 0x01 | (0xFF << 24),
            _bitfield2: 0,
            AccelerationStructure: blas_buf.GetGPUVirtualAddress(),
        };
        let inst_buf = make_buf(
            D3D12_HEAP_TYPE_UPLOAD,
            size_of_val(&inst) as u64,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_GENERIC_READ,
        );
        inst_buf.Map(0, None, Some(&mut ptr)).unwrap();
        std::ptr::copy_nonoverlapping((&raw const inst).cast::<u8>(), ptr.cast(), size_of_val(&inst));
        inst_buf.Unmap(0, None);

        let tlas_inputs = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
            Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_TOP_LEVEL,
            Flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE,
            NumDescs: 1,
            DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
            Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 {
                InstanceDescs: inst_buf.GetGPUVirtualAddress(),
            },
        };
        let mut tlas_info = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
        dev5.GetRaytracingAccelerationStructurePrebuildInfo(&tlas_inputs, &mut tlas_info);
        let tlas_buf = make_buf(
            D3D12_HEAP_TYPE_DEFAULT,
            tlas_info.ResultDataMaxSizeInBytes,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE,
        );
        let tlas_scratch = make_buf(
            D3D12_HEAP_TYPE_DEFAULT,
            tlas_info.ScratchDataSizeInBytes,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_COMMON,
        );

        // Create shader inputs:
        //  - active_mask_buf: bits 0, 1, 2 set (lanes 0..2 active, lane 3 inactive)
        //  - rays_buf (stride 512 bytes):
        //      lane 0: origin=(0.25, 0.25, -2.0) -> front-facing tri 0 at t=2.0 -> stores 2.04!
        //      lane 1: origin=(3.25, 0.25, -2.0) -> back-facing tri 1 -> CULLED -> stores FLT_MAX!
        //      lane 2: origin=(8.0,  8.0,  -2.0) -> empty space -> MISS -> stores FLT_MAX!
        //      lane 3: inactive (aimed at tri 0) -> SKIPPED -> stores FLT_MAX!
        let mask_buf = make_buf(
            D3D12_HEAP_TYPE_UPLOAD,
            256,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_GENERIC_READ,
        );
        mask_buf.Map(0, None, Some(&mut ptr)).unwrap();
        *(ptr as *mut u32) = 0b0111;
        mask_buf.Unmap(0, None);

        let rays_buf = make_buf(
            D3D12_HEAP_TYPE_UPLOAD,
            512 * 32,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_GENERIC_READ,
        );
        rays_buf.Map(0, None, Some(&mut ptr)).unwrap();
        std::ptr::write_bytes(ptr.cast::<u8>(), 0, 512 * 32);
        let write_ray = |lane: usize, ox: f32, oy: f32, oz: f32| {
            let base = (ptr as *mut u8).add(lane * 512);
            *(base.add(0) as *mut f32) = ox;
            *(base.add(4) as *mut f32) = oy;
            *(base.add(8) as *mut f32) = oz;
            // offset 12: u32 with f16 tmax in high 16 bits (`v_cvt_f32_f16 v4, v4 src0_sel:WORD_1`)
            *(base.add(12) as *mut u32) = 0x5640u32 << 16; // 100.0 in f16
            // offset 20: f16 dir.x (lo) | f16 dir.y (hi), offset 24: f16 dir.z (lo)
            *(base.add(20) as *mut u32) = 0;
            *(base.add(24) as *mut u32) = 0x3C00u32; // +1.0 in f16
        };
        write_ray(0, 0.25, 0.25, -2.0);
        write_ray(1, 3.25, 0.25, -2.0);
        write_ray(2, 8.0, 8.0, -2.0);
        write_ray(3, 0.25, 0.25, -2.0);
        rays_buf.Unmap(0, None);

        let out_uav = make_buf(
            D3D12_HEAP_TYPE_DEFAULT,
            512,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        );
        let readback = make_buf(
            D3D12_HEAP_TYPE_READBACK,
            512,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_COPY_DEST,
        );
        let strides_buf = make_buf(
            D3D12_HEAP_TYPE_UPLOAD,
            256,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_GENERIC_READ,
        );
        strides_buf.Map(0, None, Some(&mut ptr)).unwrap();
        std::ptr::write_bytes(ptr.cast::<u8>(), 0, 256);
        let sw = std::slice::from_raw_parts_mut(ptr as *mut u32, 64);
        sw[5] = 512; // slot 5: rays_buf stride 512
        sw[16] = 4;  // slot 16: mask_buf stride 4
        sw[18] = 8;  // slot 18: out_uav stride 8
        strides_buf.Unmap(0, None);

        // Shader-visible CBV/SRV/UAV descriptor heap with 32 descriptors:
        //   table 0 base = 0  -> off_dw=40 -> index 5  (rays_buf SRV, stride 512)
        //   table 1 base = 16 -> off_dw=0  -> index 16 (mask_buf SRV, R32_UINT)
        //                     -> off_dw=16 -> index 18 (out_uav UAV, stride 8)
        let heap: ID3D12DescriptorHeap = host
            .device
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: 32,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                ..Default::default()
            })
            .unwrap();
        let step = host
            .device
            .GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV)
            as usize;
        let h0 = heap.GetCPUDescriptorHandleForHeapStart().ptr;
        let cpu_at = |idx: usize| D3D12_CPU_DESCRIPTOR_HANDLE { ptr: h0 + idx * step };

        // Slot 5: rays_buf raw SRV (`ByteAddressBuffer`, stride 512 bytes in `strides_buf`).
        // Translated shaders access untyped buffers via `rawBufferLoad`, and raw reads
        // through structured views return zeros on NVIDIA (see `victory-gpu/src/descriptor/host.rs` `raw_window`).
        host.device.CreateShaderResourceView(
            &rays_buf,
            Some(&D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT_R32_TYPELESS,
                ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    Buffer: D3D12_BUFFER_SRV {
                        FirstElement: 0,
                        NumElements: 32 * 512 / 4,
                        StructureByteStride: 0,
                        Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                    },
                },
            }),
            cpu_at(5),
        );
        // Slot 16: mask_buf typed R32_UINT SRV (`buffer_load_format_x`)
        host.device.CreateShaderResourceView(
            &mask_buf,
            Some(&D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT_R32_UINT,
                ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    Buffer: D3D12_BUFFER_SRV {
                        FirstElement: 0,
                        NumElements: 64,
                        StructureByteStride: 0,
                        Flags: D3D12_BUFFER_SRV_FLAG_NONE,
                    },
                },
            }),
            cpu_at(16),
        );
        // Slot 18: out_uav raw UAV (`RWByteAddressBuffer`, stride 8 bytes in `strides_buf`).
        // Translated shaders access untyped buffers via `rawBufferStore`, matching `raw_window`.
        host.device.CreateUnorderedAccessView(
            &out_uav,
            None,
            Some(&D3D12_UNORDERED_ACCESS_VIEW_DESC {
                Format: DXGI_FORMAT_R32_TYPELESS,
                ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
                Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                    Buffer: D3D12_BUFFER_UAV {
                        FirstElement: 0,
                        NumElements: 32 * 8 / 4,
                        StructureByteStride: 0,
                        CounterOffsetInBytes: 0,
                        Flags: D3D12_BUFFER_UAV_FLAG_RAW,
                    },
                },
            }),
            cpu_at(18),
        );

        // Populate user-data root constants matching `hs.user_data`.
        let mut ud_vals = vec![0u32; ud_dwords as usize];
        for u in &hs.user_data {
            let idx = u.index as usize;
            if idx < ud_vals.len() {
                ud_vals[idx] = match (u.root, u.slot) {
                    (RootType::Table, 0) => 0,
                    (RootType::Table, 1) => 16 * 32,
                    _ => 0,
                };
            }
        }

        let queue: ID3D12CommandQueue = host
            .device
            .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                ..Default::default()
            })
            .unwrap();
        let alloc: ID3D12CommandAllocator = host
            .device
            .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
            .unwrap();
        let list: ID3D12GraphicsCommandList4 = host
            .device
            .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None)
            .unwrap();

        let uav_barrier = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
            ..Default::default()
        };
        list.BuildRaytracingAccelerationStructure(
            &D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC {
                DestAccelerationStructureData: blas_buf.GetGPUVirtualAddress(),
                Inputs: blas_inputs,
                SourceAccelerationStructureData: 0,
                ScratchAccelerationStructureData: blas_scratch.GetGPUVirtualAddress(),
            },
            None,
        );
        list.ResourceBarrier(std::slice::from_ref(&uav_barrier));
        list.BuildRaytracingAccelerationStructure(
            &D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC {
                DestAccelerationStructureData: tlas_buf.GetGPUVirtualAddress(),
                Inputs: tlas_inputs,
                SourceAccelerationStructureData: 0,
                ScratchAccelerationStructureData: tlas_scratch.GetGPUVirtualAddress(),
            },
            None,
        );
        list.ResourceBarrier(&[uav_barrier]);

        list.SetDescriptorHeaps(&[Some(heap.clone())]);
        list.SetComputeRootSignature(&root);
        list.SetPipelineState(&pso);
        if let Some(p) = ud_param {
            list.SetComputeRoot32BitConstants(p, ud_dwords, ud_vals.as_ptr().cast(), 0);
        }
        if let Some(p) = tlas_param {
            list.SetComputeRootShaderResourceView(p, tlas_buf.GetGPUVirtualAddress());
        }
        if let Some(p) = strides_param {
            list.SetComputeRootShaderResourceView(p, strides_buf.GetGPUVirtualAddress());
        }
        list.Dispatch(1, 1, 1);

        list.ResourceBarrier(&[D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                    pResource: std::mem::transmute_copy(&out_uav),
                    Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                    StateBefore: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    StateAfter: D3D12_RESOURCE_STATE_COPY_SOURCE,
                }),
            },
        }]);
        list.CopyBufferRegion(&readback, 0, &out_uav, 0, 64);
        list.Close().unwrap();

        let cl: ID3D12CommandList = list.cast().unwrap();
        queue.ExecuteCommandLists(&[Some(cl)]);
        let fence: ID3D12Fence = host.device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
        queue.Signal(&fence, 1).unwrap();
        while fence.GetCompletedValue() < 1 {
            std::thread::yield_now();
        }

        let mut rb_ptr = std::ptr::null_mut();
        readback.Map(0, None, Some(&mut rb_ptr)).unwrap();
        let out = std::slice::from_raw_parts(rb_ptr.cast::<u32>(), 16).to_vec();
        readback.Unmap(0, None);

        // Stride 8 -> lane i writes dword 0 of element i -> index `i * 2`.
        let lane0_f = f32::from_bits(out[0]);
        let lane1_bits = out[2];
        let lane2_bits = out[4];
        let lane3_bits = out[6];
        eprintln!(
            "LASER-RT-CORE: lane0={lane0_f} ({:#x}) lane1={:#x} lane2={:#x} lane3={:#x}",
            out[0], lane1_bits, lane2_bits, lane3_bits
        );
        assert!(
            (lane0_f - 2.04).abs() < 1e-3,
            "lane 0 front-facing hit at t=2.0 should store 2.0 + 0.04 = 2.04, got {lane0_f} ({:#x})",
            out[0]
        );
        assert_eq!(lane1_bits, 0x7f7f_ffff, "lane 1 back-facing triangle must be culled (FLT_MAX)");
        assert_eq!(lane2_bits, 0x7f7f_ffff, "lane 2 miss must store FLT_MAX");
        assert_eq!(lane3_bits, 0x7f7f_ffff, "lane 3 inactive must store FLT_MAX");
    }
}

/// Builds a compute shader exercising [`emit_sanitize_ray_desc`] on one 8-dword
/// case per thread group (`SV_GroupID.x`) from root CBV `b0, space1` and writing
/// `[valid, safe_mask, safe_tmin, safe_tmax, safe_ox, safe_oy, safe_oz, safe_dz]`
/// to root UAV `u0, space1`.
///
/// When `via_float_cbuf` is `true`, `tmin` and `tmax` are loaded via
/// `cbufferLoadLegacy.f32` and bitcast `f32 -> i32` so `opt.rs`'s `f32_abs_of` /
/// `fprops` folding is exercised directly under `VICTORY_FAST_FLOAT`.
fn build_sanitize_ray_desc_uav_shader(
    use_dynamic_tmin: bool,
    via_float_cbuf: bool,
) -> (crate::emit::HostShader, bool, bool) {
    use crate::emit::HostShader;
    use crate::emit::bitcode::Attr;
    use crate::emit::shader::Shader;

    let mut s = Shader::new(false);
    s.threads = Some([1, 1, 1]);
    let b = s.entry;
    let (i32t, f32t, void) = (s.t.i32, s.t.f32, s.t.void);
    let (zero, one) = (s.m.i32(0), s.m.i32(1));
    let mask_in = s.m.i32(0xA5);

    let h_cbv = s.root_cbv_handle(0);
    let h_uav = s.root_uav_handle(0);
    let gid = s.op(b, "groupId.i32", Attr::ReadNone, i32t, 94, &[zero]);
    let row0_idx = s.m.bin(b, Bin::Shl, gid, one);
    let row1_idx = s.m.bin(b, Bin::Or, row0_idx, one);

    let (tmin_raw_i32, tmax_raw_i32, ox_i32, oy_i32) = if via_float_cbuf {
        let cbuf_f32 = s
            .m
            .named_struct("dx.types.CBufRet.f32", vec![f32t, f32t, f32t, f32t]);
        let row0_f = s.op(
            b,
            "cbufferLoadLegacy.f32",
            Attr::ReadOnly,
            cbuf_f32,
            59,
            &[h_cbv, row0_idx],
        );
        let e0 = s.m.extract(b, row0_f, 0);
        let e1 = s.m.extract(b, row0_f, 1);
        let e2 = s.m.extract(b, row0_f, 2);
        let e3 = s.m.extract(b, row0_f, 3);
        (
            s.m.cast(b, Cast::Bitcast, e0, i32t),
            s.m.cast(b, Cast::Bitcast, e1, i32t),
            s.m.cast(b, Cast::Bitcast, e2, i32t),
            s.m.cast(b, Cast::Bitcast, e3, i32t),
        )
    } else {
        let row0 = s.op(
            b,
            "cbufferLoadLegacy.i32",
            Attr::ReadOnly,
            s.t.cbuf_ret,
            59,
            &[h_cbv, row0_idx],
        );
        (
            s.m.extract(b, row0, 0),
            s.m.extract(b, row0, 1),
            s.m.extract(b, row0, 2),
            s.m.extract(b, row0, 3),
        )
    };
    let row1 = s.op(
        b,
        "cbufferLoadLegacy.i32",
        Attr::ReadOnly,
        s.t.cbuf_ret,
        59,
        &[h_cbv, row1_idx],
    );
    let oz_i32 = s.m.extract(b, row1, 0);
    let dx_i32 = s.m.extract(b, row1, 1);
    let dy_i32 = s.m.extract(b, row1, 2);
    let dz_i32 = s.m.extract(b, row1, 3);

    let origin_i32 = [ox_i32, oy_i32, oz_i32];
    let dir_i32 = [dx_i32, dy_i32, dz_i32];
    let origin = origin_i32.map(|v| s.m.cast(b, Cast::Bitcast, v, f32t));
    let dir = dir_i32.map(|v| s.m.cast(b, Cast::Bitcast, v, f32t));
    let tmin_opt = use_dynamic_tmin.then_some(tmin_raw_i32);

    let (valid, safe_mask, safe_origin, safe_tmin, safe_dir, safe_tmax) = emit_sanitize_ray_desc(
        &mut s.m,
        f32t,
        b,
        mask_in,
        (origin_i32, origin),
        (dir_i32, dir),
        tmin_opt,
        tmax_raw_i32,
        false,
    );

    let valid_i32 = s.m.select(b, valid, one, zero);
    let safe_tmin_i32 = s.m.cast(b, Cast::Bitcast, safe_tmin, i32t);
    let safe_tmax_i32 = s.m.cast(b, Cast::Bitcast, safe_tmax, i32t);
    let safe_ox_i32 = s.m.cast(b, Cast::Bitcast, safe_origin[0], i32t);
    let safe_oy_i32 = s.m.cast(b, Cast::Bitcast, safe_origin[1], i32t);
    let safe_oz_i32 = s.m.cast(b, Cast::Bitcast, safe_origin[2], i32t);
    let safe_dz_i32 = s.m.cast(b, Cast::Bitcast, safe_dir[2], i32t);

    let k5 = s.m.i32(5);
    let k16 = s.m.i32(16);
    let byte_off0 = s.m.bin(b, Bin::Shl, gid, k5);
    let byte_off1 = s.m.bin(b, Bin::Add, byte_off0, k16);
    let undef = s.m.undef(i32t);
    let mask4 = s.m.i8(0xF);
    let align4 = s.m.i32(4);

    s.op(
        b,
        "rawBufferStore.i32",
        Attr::NoUnwind,
        void,
        140,
        &[
            h_uav,
            byte_off0,
            undef,
            valid_i32,
            safe_mask,
            safe_tmin_i32,
            safe_tmax_i32,
            mask4,
            align4,
        ],
    );
    s.op(
        b,
        "rawBufferStore.i32",
        Attr::NoUnwind,
        void,
        140,
        &[
            h_uav,
            byte_off1,
            undef,
            safe_ox_i32,
            safe_oy_i32,
            safe_oz_i32,
            safe_dz_i32,
            mask4,
            align4,
        ],
    );
    s.m.terminate(b, Term::Ret);

    let has_fcmp = s.m.has_float_cmp();
    let has_fmax = s.m.call_args("dx.op.binary.f32").next().is_some();
    let dxil = s.finish();
    let host = HostShader {
        stage: HwStage::Cs,
        dxil,
        user_data: Vec::new(),
        samplers: Vec::new(),
        static_samplers: Vec::new(),
        root_cbvs: vec![0],
        root_srvs: Vec::new(),
        root_uavs: vec![0],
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
    (host, has_fcmp, has_fmax)
}

#[test]
fn sanitize_ray_desc_emits_zero_fcmp_zero_fmax_and_validates_for_both_tmin_paths() {
    use crate::emit::bitcode::Attr;
    use crate::emit::shader::Shader;

    #[cfg(windows)]
    let mut validator = {
        let explicit = crate::emit::validator::Validator::default_path();
        if explicit.is_some() || std::env::var_os("VICTORY_DXIL").is_some() {
            Some(
                crate::emit::validator::Validator::load(explicit.as_deref())
                    .expect("Windows SDK / VICTORY_DXIL dxil.dll validator must load"),
            )
        } else {
            crate::emit::validator::Validator::load(None).ok()
        }
    };

    for use_dynamic_tmin in [false, true] {
        let (mut uav_shader, has_fcmp, has_fmax) =
            build_sanitize_ray_desc_uav_shader(use_dynamic_tmin, false);
        assert!(
            !has_fcmp,
            "use_dynamic_tmin={use_dynamic_tmin}: sanitize_ray_desc must emit 0 fcmp instructions"
        );
        assert!(
            !has_fmax,
            "use_dynamic_tmin={use_dynamic_tmin}: sanitize_ray_desc must emit 0 binary.f32 (FMax)"
        );
        #[cfg(windows)]
        if let Some(val) = validator.as_mut() {
            val.validate(&mut uav_shader.dxil).unwrap_or_else(|e| {
                panic!(
                    "dxil.dll rejected sanitize_ray_desc UAV shader (dyn_tmin={use_dynamic_tmin}): {e}"
                )
            });
        }

        // Also test direct wiring into `allocate_ray_query` + `ray_query_trace_inline`
        // for both `can_skip_invalid = true` (`CondBr` skip) and `false` (dummy-ray fallback).
        for skip_invalid in [false, true] {
            let mut s = Shader::new(false);
            s.threads = Some([1, 1, 1]);
            s.user_data = 8;
            let b = s.entry;
            let f32t = s.t.f32;
            let (zero, one) = (s.m.i32(0), s.m.i32(1));
            let f0 = s.m.f32(0.0f32.to_bits());
            let h_ud = s.user_data_handle();
            let tlas = s.root_tlas_handle(SLOT_TLAS_BASE);
            let rq = s.allocate_ray_query(b, ray_flag::SKIP_PROCEDURAL_PRIMITIVES);

            let row0 = s.op(
                b,
                "cbufferLoadLegacy.i32",
                Attr::ReadOnly,
                s.t.cbuf_ret,
                59,
                &[h_ud, zero],
            );
            let row1 = s.op(
                b,
                "cbufferLoadLegacy.i32",
                Attr::ReadOnly,
                s.t.cbuf_ret,
                59,
                &[h_ud, one],
            );
            let tmin_i32 = s.m.extract(b, row0, 0);
            let tmax_i32 = s.m.extract(b, row0, 1);
            let raw_tmin_f32 = s.m.cast(b, Cast::Bitcast, tmin_i32, f32t);
            let raw_tmax_f32 = s.m.cast(b, Cast::Bitcast, tmax_i32, f32t);
            let origin_i32 = [
                s.m.extract(b, row0, 2),
                s.m.extract(b, row0, 3),
                s.m.extract(b, row1, 0),
            ];
            let dir_i32 = [
                s.m.extract(b, row1, 1),
                s.m.extract(b, row1, 2),
                s.m.extract(b, row1, 3),
            ];
            let origin = origin_i32.map(|v| s.m.cast(b, Cast::Bitcast, v, f32t));
            let dir = dir_i32.map(|v| s.m.cast(b, Cast::Bitcast, v, f32t));

            let (ray_valid, safe_mask, safe_origin, safe_tmin, safe_dir, safe_tmax) =
                emit_sanitize_ray_desc(
                    &mut s.m,
                    f32t,
                    b,
                    one,
                    (origin_i32, origin),
                    (dir_i32, dir),
                    use_dynamic_tmin.then_some(tmin_i32),
                    tmax_i32,
                    skip_invalid,
                );

            let (trace_blk, exit_blk) = if skip_invalid {
                let tb = s.m.new_block();
                let eb = s.m.new_block();
                s.m.terminate(b, Term::CondBr(ray_valid, tb, eb));
                (tb, eb)
            } else {
                let eb = s.m.new_block();
                (b, eb)
            };
            s.ray_query_trace_inline(
                trace_blk,
                rq,
                tlas,
                zero,
                safe_mask,
                safe_origin,
                safe_tmin,
                safe_dir,
                safe_tmax,
            );
            let proceed_blk = s.m.new_block();
            s.m.terminate(trace_blk, Term::Br(proceed_blk));
            let more = s.ray_query_proceed(proceed_blk, rq);
            s.m.terminate(proceed_blk, Term::CondBr(more, proceed_blk, exit_blk));
            s.m.terminate(exit_blk, Term::Ret);

            assert!(!s.m.has_float_cmp(), "TraceRayInline IR must have 0 fcmp");
            assert!(
                s.m.call_args("dx.op.binary.f32").next().is_none(),
                "TraceRayInline IR must have 0 binary.f32 (FMax)"
            );
            {
                let trace_calls: Vec<&[V]> =
                    s.m.call_args("dx.op.rayQuery_TraceRayInline").collect();
                assert_eq!(trace_calls.len(), 1);
                let args = trace_calls[0];
                // [0]=op(179), [1]=rq, [2]=tlas, [3]=flags, [4]=mask, [5..8]=origin, [8]=tmin, [9..12]=dir, [12]=tmax
                assert_eq!(args.len(), 13);
                assert_eq!(args[4], safe_mask);
                assert_eq!(args[8], safe_tmin);
                assert_eq!(args[12], safe_tmax);
                assert_ne!(
                    safe_tmax, raw_tmax_f32,
                    "TMax must pass through -0.0 canonicalization & dummy-ray select"
                );
                if use_dynamic_tmin {
                    assert_ne!(
                        safe_tmin, raw_tmin_f32,
                        "TMin::Value must pass clamped safe_tmin, not raw tmin"
                    );
                } else {
                    assert_eq!(
                        safe_tmin, f0,
                        "TMin::Zero fast path must pass literal +0.0 without select/bitcast"
                    );
                }
            }

            let mut container = s.finish();
            assert!(!container.is_empty());
            #[cfg(windows)]
            if let Some(val) = validator.as_mut() {
                val.validate(&mut container).unwrap_or_else(|e| {
                    panic!(
                        "dxil.dll rejected TraceRayInline shader (dyn_tmin={use_dynamic_tmin}, skip={skip_invalid}): {e}"
                    )
                });
            }
        }
    }
}

#[test]
fn sanitize_ray_desc_constant_folds_cleanly_in_opt() {
    use crate::emit::bitcode::Attr;
    use crate::emit::shader::Shader;

    // Constant negative TMin (-2.0) with valid positive TMax (10.0) folds `valid -> true`,
    // `safe_tmin -> +0.0`, `safe_tmax -> 10.0`, `safe_mask -> 0xFF`.
    let mut s = Shader::new(false);
    let b = s.entry;
    let f32t = s.t.f32;
    let mask = s.m.i32(0xFF);
    let f0 = s.m.f32(0.0f32.to_bits());
    let f1 = s.m.f32(1.0f32.to_bits());
    let k10 = s.m.i32(10.0f32.to_bits());
    let origin_i32 = [s.m.i32(0); 3];
    let origin = [f0; 3];
    let dir_i32 = [s.m.i32(0), s.m.i32(0), s.m.i32(1.0f32.to_bits())];
    let dir = [f0, f0, f1];

    let k_neg2 = s.m.i32((-2.0f32).to_bits());
    let k_snan = s.m.i32(0x7F80_0001);

    let (valid_ok, mask_ok, _, tmin_ok, _, tmax_ok) = emit_sanitize_ray_desc(
        &mut s.m,
        f32t,
        b,
        mask,
        (origin_i32, origin),
        (dir_i32, dir),
        Some(k_neg2),
        k10,
        false,
    );
    // Constant +sNaN TMin folds `valid -> false` and dummy ray `(mask=0, tmin=+0.0, tmax=+0.0)`.
    let (valid_nan, mask_nan, _, tmin_nan, _, tmax_nan) = emit_sanitize_ray_desc(
        &mut s.m,
        f32t,
        b,
        mask,
        (origin_i32, origin),
        (dir_i32, dir),
        Some(k_snan),
        k10,
        false,
    );
    let h_uav = s.root_uav_handle(0);
    let (i32t, void, zero) = (s.t.i32, s.t.void, s.m.i32(0));
    let v_ok_i = s.m.select(b, valid_ok, mask_ok, zero);
    let v_nan_i = s.m.select(b, valid_nan, mask_nan, zero);
    let tmin_ok_i = s.m.cast(b, Cast::Bitcast, tmin_ok, i32t);
    let tmax_ok_i = s.m.cast(b, Cast::Bitcast, tmax_ok, i32t);
    let tmin_nan_i = s.m.cast(b, Cast::Bitcast, tmin_nan, i32t);
    let tmax_nan_i = s.m.cast(b, Cast::Bitcast, tmax_nan, i32t);
    let (undef, mask4, align4, off16) = (s.m.undef(i32t), s.m.i8(0xF), s.m.i32(4), s.m.i32(16));
    s.op(
        b,
        "rawBufferStore.i32",
        Attr::NoUnwind,
        void,
        140,
        &[
            h_uav,
            zero,
            undef,
            v_ok_i,
            tmin_ok_i,
            tmax_ok_i,
            v_nan_i,
            mask4,
            align4,
        ],
    );
    s.op(
        b,
        "rawBufferStore.i32",
        Attr::NoUnwind,
        void,
        140,
        &[
            h_uav,
            off16,
            undef,
            tmin_nan_i,
            tmax_nan_i,
            zero,
            zero,
            mask4,
            align4,
        ],
    );
    s.m.terminate(b, Term::Ret);
    s.m.optimise(crate::emit::bitcode::opt::DEFAULT);

    let stores: Vec<&[V]> = s.m.call_args("dx.op.rawBufferStore.i32").collect();
    assert_eq!(stores.len(), 2);
    // Args of rawBufferStore: [0]=op(140), [1]=uav, [2]=off, [3]=undef, [4..8]=vals
    assert_eq!(stores[0][4], mask, "(-2.0, 10.0) must fold valid*mask -> 0xFF");
    assert_eq!(stores[0][5], zero, "(-2.0, 10.0) must fold clamped tmin -> +0.0 (0)");
    assert_eq!(stores[0][6], k10, "(-2.0, 10.0) must fold safe_tmax -> 10.0");
    assert_eq!(stores[0][7], zero, "(+sNaN, 10.0) must fold valid*mask -> 0");
    assert_eq!(stores[1][4], zero, "(+sNaN, 10.0) must fold safe_tmin -> +0.0");
    assert_eq!(stores[1][5], zero, "(+sNaN, 10.0) must fold safe_tmax -> +0.0");
}

#[derive(Clone, Copy)]
struct SanitizeCase {
    name: &'static str,
    input: [u32; 8],
    want_dyn_valid: u32,
    want_dyn_tmin: u32,
    want_dyn_tmax: u32,
}

fn sanitize_binary32_cases() -> Vec<SanitizeCase> {
    let std_o = [1.0f32.to_bits(), (-2.0f32).to_bits(), 3.5f32.to_bits()];
    let std_d = [0.0f32.to_bits(), (-0.5f32).to_bits(), 2.0f32.to_bits()];
    let mk = |name: &'static str,
              tmin: u32,
              tmax: u32,
              o: [u32; 3],
              d: [u32; 3],
              want_dyn_valid: u32,
              want_dyn_tmin: u32,
              want_dyn_tmax: u32| SanitizeCase {
        name,
        input: [tmin, tmax, o[0], o[1], o[2], d[0], d[1], d[2]],
        want_dyn_valid,
        want_dyn_tmin,
        want_dyn_tmax,
    };
    let fb = f32::to_bits;
    let pos_zero = 0x0000_0000u32;
    let neg_zero = 0x8000_0000u32;
    let pos_sub_min = 0x0000_0001u32;
    let pos_sub_2 = 0x0000_0002u32;
    let pos_sub_max = 0x007F_FFFFu32;
    let neg_sub_min = 0x8000_0001u32;
    let neg_sub_2 = 0x8000_0002u32;
    let neg_sub_max = 0x807F_FFFFu32;
    let pos_inf = 0x7F80_0000u32;
    let neg_inf = 0xFF80_0000u32;
    let pos_snan = 0x7F80_0001u32;
    let neg_snan = 0xFF80_0001u32;
    let pos_qnan = 0x7FC0_0000u32;
    let neg_qnan = 0xFFC0_0000u32;
    let max_nan = 0xFFFF_FFFFu32;

    vec![
        // Positive finite & ordering
        mk("positive_normal_ordered", fb(0.5), fb(10.0), std_o, std_d, 1, fb(0.5), fb(10.0)),
        mk("positive_tmin_eq_tmax", fb(1.25), fb(1.25), std_o, std_d, 1, fb(1.25), fb(1.25)),
        mk("positive_tmin_gt_tmax", fb(2.0), fb(1.0), std_o, std_d, 0, 0, 0),
        mk("pos_zero_to_pos_zero", pos_zero, pos_zero, std_o, std_d, 1, 0, 0),
        // Negative finite TMin clamping
        mk("neg_finite_clamps_to_pos_zero", fb(-1.0), fb(10.0), std_o, std_d, 1, 0, fb(10.0)),
        mk("neg_max_finite_clamps_to_pos_zero", fb(-f32::MAX), fb(1.0), std_o, std_d, 1, 0, fb(1.0)),
        mk("neg_finite_with_pos_zero_tmax", fb(-1.0), pos_zero, std_o, std_d, 1, 0, 0),
        mk("neg_finite_with_neg_zero_tmax", fb(-1.0), neg_zero, std_o, std_d, 1, 0, 0),
        mk("neg_finite_with_neg_finite_tmax", fb(-1.0), fb(-0.5), std_o, std_d, 0, 0, 0),
        // Signed zeros (-0.0 canonicalized to +0.0 on both TMin and TMax)
        mk("neg_zero_tmin_pos_tmax", neg_zero, fb(5.0), std_o, std_d, 1, 0, fb(5.0)),
        mk("neg_zero_tmin_pos_zero_tmax", neg_zero, pos_zero, std_o, std_d, 1, 0, 0),
        mk("pos_zero_tmin_neg_zero_tmax", pos_zero, neg_zero, std_o, std_d, 1, 0, 0),
        mk("neg_zero_tmin_neg_zero_tmax", neg_zero, neg_zero, std_o, std_d, 1, 0, 0),
        // Negative subnormals (FTZ-immune: clamp TMin -> +0.0, reject TMax < 0)
        mk("neg_subnormal_min_tmin_clamps", neg_sub_min, fb(1.0), std_o, std_d, 1, 0, fb(1.0)),
        mk("neg_subnormal_max_tmin_zero_tmax", neg_sub_max, pos_zero, std_o, std_d, 1, 0, 0),
        mk("pos_zero_tmin_neg_subnormal_tmax_rejected", pos_zero, neg_sub_min, std_o, std_d, 0, 0, 0),
        mk("neg_subnormal_both_rejected", neg_sub_2, neg_sub_min, std_o, std_d, 0, 0, 0),
        // Positive subnormals (exact IEEE-754 integer-bit order without FTZ flushing)
        mk("pos_subnormal_tmin_pos_zero_tmax_rejected", pos_sub_min, pos_zero, std_o, std_d, 0, 0, 0),
        mk("pos_subnormal_tmin_neg_zero_tmax_rejected", pos_sub_min, neg_zero, std_o, std_d, 0, 0, 0),
        mk("pos_subnormal_equal_preserved", pos_sub_min, pos_sub_min, std_o, std_d, 1, pos_sub_min, pos_sub_min),
        mk("pos_subnormal_ordered_preserved", pos_sub_min, pos_sub_max, std_o, std_d, 1, pos_sub_min, pos_sub_max),
        mk("pos_subnormal_reversed_rejected", pos_sub_2, pos_sub_min, std_o, std_d, 0, 0, 0),
        mk("pos_subnormal_max_gt_min_rejected", pos_sub_max, pos_sub_min, std_o, std_d, 0, 0, 0),
        // Infinities
        mk("neg_inf_tmin_clamps_to_pos_zero", neg_inf, fb(1.0), std_o, std_d, 1, 0, fb(1.0)),
        mk("neg_inf_tmin_neg_zero_tmax", neg_inf, neg_zero, std_o, std_d, 1, 0, 0),
        mk("neg_inf_both_rejected", neg_inf, neg_inf, std_o, std_d, 0, 0, 0),
        mk("pos_finite_tmin_pos_inf_tmax_valid", fb(0.5), pos_inf, std_o, std_d, 1, fb(0.5), pos_inf),
        mk("pos_inf_both_valid", pos_inf, pos_inf, std_o, std_d, 1, pos_inf, pos_inf),
        mk("pos_inf_tmin_finite_tmax_rejected", pos_inf, fb(100.0), std_o, std_d, 0, 0, 0),
        mk("pos_finite_tmin_neg_inf_tmax_rejected", fb(0.5), neg_inf, std_o, std_d, 0, 0, 0),
        // NaNs (quiet & signaling, positive & negative)
        mk("pos_qnan_tmin_rejected", pos_qnan, fb(10.0), std_o, std_d, 0, 0, 0),
        mk("neg_qnan_tmin_rejected", neg_qnan, fb(10.0), std_o, std_d, 0, 0, 0),
        mk("pos_snan_tmin_rejected", pos_snan, fb(10.0), std_o, std_d, 0, 0, 0),
        mk("neg_snan_tmin_rejected", neg_snan, fb(10.0), std_o, std_d, 0, 0, 0),
        mk("max_payload_nan_tmin_rejected", max_nan, fb(10.0), std_o, std_d, 0, 0, 0),
        mk("pos_qnan_tmax_rejected", fb(0.5), pos_qnan, std_o, std_d, 0, 0, 0),
        mk("neg_qnan_tmax_rejected", fb(-1.0), neg_qnan, std_o, std_d, 0, 0, 0),
        mk("pos_snan_tmax_rejected", fb(0.5), pos_snan, std_o, std_d, 0, 0, 0),
        mk("neg_snan_tmax_rejected", fb(0.5), neg_snan, std_o, std_d, 0, 0, 0),
        mk("both_qnan_rejected", pos_qnan, pos_qnan, std_o, std_d, 0, 0, 0),
        // Origin / direction finiteness & non-zero direction
        mk("origin_x_nan_rejected", fb(0.5), fb(1.0), [pos_qnan, 0, 0], std_d, 0, 0, 0),
        mk("origin_y_pos_inf_rejected", fb(0.5), fb(1.0), [0, pos_inf, 0], std_d, 0, 0, 0),
        mk("origin_z_neg_inf_rejected", fb(0.5), fb(1.0), [0, 0, neg_inf], std_d, 0, 0, 0),
        mk("dir_x_nan_rejected", fb(0.5), fb(1.0), std_o, [pos_qnan, 0, fb(1.0)], 0, 0, 0),
        mk("dir_y_pos_inf_rejected", fb(0.5), fb(1.0), std_o, [0, pos_inf, fb(1.0)], 0, 0, 0),
        mk("dir_z_neg_snan_rejected", fb(0.5), fb(1.0), std_o, [0, fb(1.0), neg_snan], 0, 0, 0),
        mk("dir_all_pos_zero_rejected", fb(0.5), fb(1.0), std_o, [pos_zero; 3], 0, 0, 0),
        mk("dir_all_neg_zero_rejected", fb(0.5), fb(1.0), std_o, [neg_zero; 3], 0, 0, 0),
        mk("dir_mixed_signed_zero_rejected", fb(0.5), fb(1.0), std_o, [neg_zero, pos_zero, neg_zero], 0, 0, 0),
        mk("dir_single_pos_subnormal_valid", fb(0.5), fb(1.0), std_o, [0, pos_sub_min, 0], 1, fb(0.5), fb(1.0)),
    ]
}

#[cfg(windows)]
fn verify_sanitize_shader_on_hosts(
    hosts: &[(&str, crate::emit::host::Host)],
    val: &mut crate::emit::validator::Validator,
    cases: &[SanitizeCase],
    use_dynamic_tmin: bool,
    via_float_cbuf: bool,
    mode_tag: &str,
) {
    use crate::emit::host::{Dispatch, Root};

    let (mut shader, has_fcmp, has_fmax) =
        build_sanitize_ray_desc_uav_shader(use_dynamic_tmin, via_float_cbuf);
    assert!(!has_fcmp, "{mode_tag}: must have 0 fcmp");
    assert!(!has_fmax, "{mode_tag}: must have 0 binary.f32");
    val.validate(&mut shader.dxil)
        .unwrap_or_else(|e| panic!("{mode_tag}: dxil.dll validation failed: {e}"));

    let flat_inputs: Vec<u32> = cases.iter().flat_map(|c| c.input).collect();
    for (label, host) in hosts {
        let (root, pso) = host
            .compute_pipeline(&shader)
            .unwrap_or_else(|e| panic!("{label}/{mode_tag}: compute_pipeline failed: {e}"));
        let dispatch = Dispatch {
            roots: vec![
                (0, Root::Constants(vec![0])),
                (
                    1,
                    Root::View {
                        srv: false,
                        data: flat_inputs.clone(),
                    },
                ),
                (2, Root::Uav(vec![0u32; cases.len() * 8])),
            ],
            views: &[],
            samplers: &[],
            groups: [cases.len() as u32, 1, 1],
        };
        let uavs = host
            .dispatch(&root, &pso, &dispatch)
            .unwrap_or_else(|e| panic!("{label}/{mode_tag}: dispatch failed: {e}"));
        assert_eq!(uavs.len(), 1);
        let words = &uavs[0];
        assert_eq!(words.len(), cases.len() * 8);

        for (idx, c) in cases.iter().enumerate() {
            // `cbufferLoadLegacy.f32` may quiet signaling NaNs on some x86/WARP paths,
            // which still remain NaN and must still be rejected (`valid = 0`).
            let got = &words[idx * 8..(idx + 1) * 8];
            let (want_valid, want_tmin, want_tmax) = if use_dynamic_tmin {
                (c.want_dyn_valid, c.want_dyn_tmin, c.want_dyn_tmax)
            } else {
                let origin_dir_ok = c.input[2..8]
                    .iter()
                    .all(|&b| (b & 0x7FFF_FFFF) < 0x7F80_0000)
                    && ((c.input[5] | c.input[6] | c.input[7]) & 0x7FFF_FFFF) != 0;
                let canon_tmax = if c.input[1] == 0x8000_0000 {
                    0
                } else {
                    c.input[1]
                };
                if origin_dir_ok && canon_tmax <= 0x7F80_0000 {
                    (1, 0, canon_tmax)
                } else {
                    (0, 0, 0)
                }
            };
            let want = if want_valid == 1 {
                [
                    1,
                    0xA5,
                    want_tmin,
                    want_tmax,
                    c.input[2],
                    c.input[3],
                    c.input[4],
                    c.input[7],
                ]
            } else {
                // Dummy-ray fallback invariant: mask=0, tmin=+0.0, tmax=+0.0, origin=(0,0,0), dir=(0,0,+1.0).
                [0, 0, 0, 0, 0, 0, 0, 1.0f32.to_bits()]
            };
            assert_eq!(
                got,
                &want,
                "{label}/{mode_tag}/dyn_tmin={use_dynamic_tmin}/case[{}] ({}): input={:#x?}",
                idx,
                c.name,
                c.input
            );
        }
    }
}

#[cfg(windows)]
#[test]
fn sanitize_ray_desc_binary32_matrix_on_gpu_and_warp() {
    let Ok(mut val) = crate::emit::validator::Validator::load(
        crate::emit::validator::Validator::default_path().as_deref(),
    ) else {
        eprintln!("dxil.dll not found; skipping GPU/WARP sanitize_ray_desc execution test");
        return;
    };
    let mut hosts = Vec::new();
    for (label, warp) in [("hardware", false), ("warp", true)] {
        match crate::emit::host::Host::new(warp) {
            Ok(h) => hosts.push((label, h)),
            Err(e) => eprintln!("no SM 6.6 {label} device ({e}); skipped"),
        }
    }
    if hosts.is_empty() {
        eprintln!("no SM 6.6 hardware or WARP device available; skipped");
        return;
    }

    let cases = sanitize_binary32_cases();
    for use_dynamic_tmin in [false, true] {
        verify_sanitize_shader_on_hosts(&hosts, &mut val, &cases, use_dynamic_tmin, false, "strict");
    }
}

#[test]
fn sanitize_ray_desc_fast_float_prod_and_all_parity() {
    use crate::emit::{fast_float, with_fast_float};

    // 1. Bare-runner IR & bitcode parity check across strict (0), DEFAULT_PROD (0xbc), and ALL (0x1ff).
    for use_dynamic_tmin in [false, true] {
        for via_float_cbuf in [false, true] {
            let (strict, fcmp0, fmax0) = with_fast_float(0, || {
                build_sanitize_ray_desc_uav_shader(use_dynamic_tmin, via_float_cbuf)
            });
            let (prod, fcmp_prod, fmax_prod) = with_fast_float(fast_float::DEFAULT_PROD, || {
                build_sanitize_ray_desc_uav_shader(use_dynamic_tmin, via_float_cbuf)
            });
            let (all, fcmp_all, fmax_all) = with_fast_float(fast_float::ALL, || {
                build_sanitize_ray_desc_uav_shader(use_dynamic_tmin, via_float_cbuf)
            });
            assert!(!fcmp0 && !fcmp_prod && !fcmp_all);
            assert!(!fmax0 && !fmax_prod && !fmax_all);
            assert_eq!(
                strict.dxil, prod.dxil,
                "DEFAULT_PROD (0xbc) must emit bit-identical DXIL for pure-integer sanitize_ray_desc"
            );
            assert_eq!(
                strict.dxil, all.dxil,
                "ALL (0x1ff) must emit bit-identical DXIL for pure-integer sanitize_ray_desc"
            );
        }
    }

    // 2. Hardware GPU + WARP runtime parity under DEFAULT_PROD (0xbc) and ALL (0x1ff) when available.
    #[cfg(windows)]
    {
        let Ok(mut val) = crate::emit::validator::Validator::load(
            crate::emit::validator::Validator::default_path().as_deref(),
        ) else {
            eprintln!("dxil.dll not found; skipping GPU/WARP fast_float execution parity");
            return;
        };
        let mut hosts = Vec::new();
        for (label, warp) in [("hardware", false), ("warp", true)] {
            if let Ok(h) = crate::emit::host::Host::new(warp) {
                hosts.push((label, h));
            }
        }
        if hosts.is_empty() {
            return;
        }
        let cases = sanitize_binary32_cases();
        for (bits, tag) in [
            (fast_float::DEFAULT_PROD, "fast_float_prod_0xbc"),
            (fast_float::ALL, "fast_float_all_0x1ff"),
        ] {
            with_fast_float(bits, || {
                for use_dynamic_tmin in [false, true] {
                    for via_float_cbuf in [false, true] {
                        let full_tag = format!("{tag}/via_f32={via_float_cbuf}");
                        verify_sanitize_shader_on_hosts(
                            &hosts,
                            &mut val,
                            &cases,
                            use_dynamic_tmin,
                            via_float_cbuf,
                            &full_tag,
                        );
                    }
                }
            });
        }
    }
}

#[test]
fn sanitize_ray_desc_skip_invalid_elides_nine_dummy_selects_and_preserves_canonicalization() {
    use crate::emit::bitcode::Attr;
    use crate::emit::shader::Shader;

    let build = |use_dynamic_tmin: bool, skip_invalid: bool| {
        let mut s = Shader::new(false);
        s.threads = Some([1, 1, 1]);
        s.user_data = 8;
        let b = s.entry;
        let f32t = s.t.f32;
        let (zero, one) = (s.m.i32(0), s.m.i32(1));
        let h_ud = s.user_data_handle();
        let row0 = s.op(b, "cbufferLoadLegacy.i32", Attr::ReadOnly, s.t.cbuf_ret, 59, &[h_ud, zero]);
        let row1 = s.op(b, "cbufferLoadLegacy.i32", Attr::ReadOnly, s.t.cbuf_ret, 59, &[h_ud, one]);
        let tmin_i32 = s.m.extract(b, row0, 0);
        let tmax_i32 = s.m.extract(b, row0, 1);
        let origin_i32 = [
            s.m.extract(b, row0, 2),
            s.m.extract(b, row0, 3),
            s.m.extract(b, row1, 0),
        ];
        let dir_i32 = [
            s.m.extract(b, row1, 1),
            s.m.extract(b, row1, 2),
            s.m.extract(b, row1, 3),
        ];
        let origin = origin_i32.map(|v| s.m.cast(b, Cast::Bitcast, v, f32t));
        let dir = dir_i32.map(|v| s.m.cast(b, Cast::Bitcast, v, f32t));
        let mask_in = s.m.i32(0xFF);
        let (valid, safe_mask, safe_origin, safe_tmin, safe_dir, safe_tmax) =
            emit_sanitize_ray_desc(
                &mut s.m,
                f32t,
                b,
                mask_in,
                (origin_i32, origin),
                (dir_i32, dir),
                use_dynamic_tmin.then_some(tmin_i32),
                tmax_i32,
                skip_invalid,
            );
        let selects = s.m.select_count();
        (s, valid, mask_in, origin, dir, safe_mask, safe_origin, safe_tmin, safe_dir, safe_tmax, selects)
    };

    // Dynamic TMin: skip_invalid=false has 11 selects (max_key + clamped_tmin + 9 dummy);
    // skip_invalid=true keeps ONLY the 2 valid-path canonicalization selects (9 eliminated).
    let (_, _, _, _, _, _, _, _, _, _, sel_dyn_keep) = build(true, false);
    let (_, _, mask_in, origin, dir, safe_mask, safe_origin, _, safe_dir, _, sel_dyn_skip) =
        build(true, true);
    assert_eq!(sel_dyn_keep, 11, "dummy-ray dynamic TMin path must have 11 selects");
    assert_eq!(sel_dyn_skip, 2, "skip_invalid dynamic TMin path must elide all 9 dummy selects");
    assert_eq!(safe_mask, mask_in);
    assert_eq!(safe_origin, origin);
    assert_eq!(safe_dir, dir);

    // TMin::Zero: skip_invalid=false has 9 selects (max_key + 8 dummy);
    // skip_invalid=true keeps ONLY 1 valid-path canonicalization select (max_key -0.0 -> +0.0).
    let (_, _, _, _, _, _, _, _, _, _, sel_z_keep) = build(false, false);
    let (_, _, _, _, _, _, _, _, _, _, sel_z_skip) = build(false, true);
    assert_eq!(sel_z_keep, 9, "dummy-ray TMin::Zero path must have 9 selects");
    assert_eq!(sel_z_skip, 1, "skip_invalid TMin::Zero path must elide all 8 dummy selects");

    // Constant-fold check: negative TMin (-2.0) and -0.0 TMax still canonicalize to (+0.0, +0.0)
    // with `valid == true` when `skip_invalid == true`!
    let mut s = Shader::new(false);
    let b = s.entry;
    let f32t = s.t.f32;
    let (i32t, void, zero) = (s.t.i32, s.t.void, s.m.i32(0));
    let f0 = s.m.f32(0.0f32.to_bits());
    let f1 = s.m.f32(1.0f32.to_bits());
    let origin_i32 = [zero; 3];
    let dir_i32 = [zero, zero, s.m.i32(1.0f32.to_bits())];
    let k_mask = s.m.i32(0x7F);
    let k_neg2 = s.m.i32((-2.0f32).to_bits());
    let k_neg0 = s.m.i32((-0.0f32).to_bits());
    let (valid, safe_mask, _, safe_tmin, _, safe_tmax) = emit_sanitize_ray_desc(
        &mut s.m,
        f32t,
        b,
        k_mask,
        (origin_i32, [f0; 3]),
        (dir_i32, [f0, f0, f1]),
        Some(k_neg2),
        k_neg0,
        true,
    );
    let h_uav = s.root_uav_handle(0);
    let v_i = s.m.select(b, valid, safe_mask, zero);
    let tmin_i = s.m.cast(b, Cast::Bitcast, safe_tmin, i32t);
    let tmax_i = s.m.cast(b, Cast::Bitcast, safe_tmax, i32t);
    let undef = s.m.undef(i32t);
    let mask4 = s.m.i8(0xF);
    let align4 = s.m.i32(4);
    s.op(
        b,
        "rawBufferStore.i32",
        Attr::NoUnwind,
        void,
        140,
        &[h_uav, zero, undef, v_i, tmin_i, tmax_i, zero, mask4, align4],
    );
    s.m.terminate(b, Term::Ret);
    s.m.optimise(crate::emit::bitcode::opt::ALL);
    let store_args: Vec<Vec<V>> = s.m.call_args("dx.op.rawBufferStore.i32").map(|a| a.to_vec()).collect();
    assert_eq!(store_args.len(), 1);
    assert_eq!(s.m.int_k(store_args[0][4]), Some((32, 0x7F)), "valid ray must preserve mask");
    assert_eq!(s.m.int_k(store_args[0][5]), Some((32, 0)), "negative TMin must still clamp to +0.0");
    assert_eq!(s.m.int_k(store_args[0][6]), Some((32, 0)), "-0.0 TMax must still canonicalize to +0.0");
}

#[test]
fn is_eliminated_excludes_inline_callback_outer_slice() {
    let mut plan = Plan::default();
    plan.by_header.insert(1, 0);
    plan.skipped_blocks.insert(2);
    plan.skipped_blocks.insert(3);
    plan.callback_blocks.insert(2);
    plan.query_list.push(Query {
        header: 1,
        latch: 3,
        exit: 4,
        loop_blocks: [1, 2, 3].into_iter().collect(),
        entry_preds: vec![0],
        tlas: TlasSource::RootTable { tlas_slot: 0 },
        origin_vals: [Value(0); 3],
        dir_vals: [Value(0); 3],
        tmax_val: Value(0),
        active_mask: None,
        tmin: TMin::Zero,
        instance_mask: InstanceMask::Const(0xFF),
        const_ray_flags: 0,
        dyn_ray_flags: None,
        callback: Some(Callback {
            kind: CallbackKind::Inline {
                block: 2,
                start: 4,
                end: 9,
            },
            cand_t: Value(0),
            cand_inv_d: None,
            cand_u: None,
            cand_v: None,
            cand_ff: None,
            cand_tris: Vec::new(),
            cand_insts: Vec::new(),
            cand_flags: Vec::new(),
            committed_t_old: Value(0),
            committed_tri_old: None,
            committed_inst_old: None,
            committed_u_old: None,
            committed_v_old: None,
            committed_ff_old: None,
            commit_decision: CommitDecision::Never,
            abort_on_commit: false,
            prebound_lanes: Vec::new(),
            prebound_mask_phis: Vec::new(),
            dead_old_dsts: Vec::new(),
            forwarded_in_loop_vals: Vec::new(),
        }),
        accumulators: Vec::new(),
        live_outs: Vec::new(),
    });

    assert!(plan.is_eliminated(1, 0), "lifted header must be eliminated");
    assert!(plan.is_eliminated(3, 0), "non-callback skipped block must be eliminated");
    assert!(plan.is_eliminated(2, 0), "inst before inline callback start must be eliminated");
    assert!(plan.is_eliminated(2, 3), "inst at start - 1 must be eliminated");
    assert!(!plan.is_eliminated(2, 4), "inst at inline callback start must stay live");
    assert!(!plan.is_eliminated(2, 8), "inst at inline callback end - 1 must stay live");
    assert!(plan.is_eliminated(2, 9), "inst at inline callback end must be eliminated");
    assert!(!plan.is_eliminated(4, 0), "post-loop exit block must stay live");
}
