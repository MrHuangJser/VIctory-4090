use super::*;
use crate::emit::bitcode::{Cast, Term, pred};

/// Builds a compute shader via our own DXIL emitter (`Shader`) that runs
/// `TraceRayInline`, commits non-opaque triangle candidates in a `Proceed`
/// loop, and writes all committed hit attributes to root UAV `u0, space1`.
fn build_ray_query_dxil() -> Vec<u8> {
    let mut s = Shader::new(false);
    s.threads = Some([1, 1, 1]);
    let entry = s.entry;
    let tlas = s.root_tlas_handle(SLOT_TLAS_BASE);
    let uav = s.root_uav_handle(0);
    let rq = s.allocate_ray_query(entry, 0);

    let zero = s.m.i32(0);
    let mask = s.m.i32(0xFF);
    let ox = s.m.f32(0.25f32.to_bits());
    let oy = s.m.f32(0.25f32.to_bits());
    let oz = s.m.f32((-2.0f32).to_bits());
    let tmin = s.m.f32(0.001f32.to_bits());
    let dx = s.m.f32(0.0f32.to_bits());
    let dy = s.m.f32(0.0f32.to_bits());
    let dz = s.m.f32(1.0f32.to_bits());
    let tmax = s.m.f32(100.0f32.to_bits());
    s.ray_query_trace_inline(entry, rq, tlas, zero, mask, [ox, oy, oz], tmin, [dx, dy, dz], tmax);

    let loop_hdr = s.m.new_block();
    let loop_body = s.m.new_block();
    let commit_blk = s.m.new_block();
    let loop_latch = s.m.new_block();
    let done = s.m.new_block();

    s.m.terminate(entry, Term::Br(loop_hdr));
    let cont = s.ray_query_proceed(loop_hdr, rq);
    s.m.terminate(loop_hdr, Term::CondBr(cont, loop_body, done));

    let ctype = s.ray_query_state_i32(loop_body, rq, rq_op::CANDIDATE_TYPE);
    let is_tri = s.m.cmp(loop_body, pred::EQ, ctype, zero);
    s.m.terminate(loop_body, Term::CondBr(is_tri, commit_blk, loop_latch));

    s.ray_query_commit_non_opaque(commit_blk, rq);
    s.m.terminate(commit_blk, Term::Br(loop_latch));
    s.m.terminate(loop_latch, Term::Br(loop_hdr));

    let status = s.ray_query_state_i32(done, rq, rq_op::COMMITTED_STATUS);
    let ray_t = s.ray_query_state_f32(done, rq, rq_op::COMMITTED_RAY_T);
    let bary_u = s.ray_query_state_vec_f32(done, rq, rq_op::COMMITTED_TRIANGLE_BARYCENTRICS, 0);
    let bary_v = s.ray_query_state_vec_f32(done, rq, rq_op::COMMITTED_TRIANGLE_BARYCENTRICS, 1);
    let front = s.ray_query_state_i1(done, rq, rq_op::COMMITTED_TRIANGLE_FRONT_FACE);
    let inst_id = s.ray_query_state_i32(done, rq, rq_op::COMMITTED_INSTANCE_ID);
    let inst_idx = s.ray_query_state_i32(done, rq, rq_op::COMMITTED_INSTANCE_INDEX);
    let contrib = s.ray_query_state_i32(done, rq, rq_op::COMMITTED_INSTANCE_CONTRIBUTION);
    let geom = s.ray_query_state_i32(done, rq, rq_op::COMMITTED_GEOMETRY_INDEX);
    let prim = s.ray_query_state_i32(done, rq, rq_op::COMMITTED_PRIMITIVE_INDEX);

    let i32t = s.t.i32;
    let void = s.t.void;
    let ray_t_bits = s.m.cast(done, Cast::Bitcast, ray_t, i32t);
    let bary_u_bits = s.m.cast(done, Cast::Bitcast, bary_u, i32t);
    let bary_v_bits = s.m.cast(done, Cast::Bitcast, bary_v, i32t);
    let front_u32 = s.m.cast(done, Cast::ZExt, front, i32t);
    let undef = s.m.undef(i32t);
    let mask4 = s.m.i8(15);
    let align4 = s.m.i32(4);
    let off0 = s.m.i32(0);
    let off16 = s.m.i32(16);
    let off32 = s.m.i32(32);

    s.op(
        done,
        "rawBufferStore.i32",
        Attr::NoUnwind,
        void,
        140,
        &[uav, off0, undef, status, ray_t_bits, bary_u_bits, bary_v_bits, mask4, align4],
    );
    s.op(
        done,
        "rawBufferStore.i32",
        Attr::NoUnwind,
        void,
        140,
        &[uav, off16, undef, front_u32, inst_id, inst_idx, contrib, mask4, align4],
    );
    s.op(
        done,
        "rawBufferStore.i32",
        Attr::NoUnwind,
        void,
        140,
        &[uav, off32, undef, geom, prim, zero, zero, mask4, align4],
    );
    s.m.terminate(done, Term::Ret);
    s.finish()
}

#[test]
fn emitted_ray_query_container_parses() {
    let dxil = build_ray_query_dxil();
    let c = crate::dxbc::Container::parse(&dxil).expect("valid DXBC");
    let sfi0 = c.part(crate::dxbc::FourCC(*b"SFI0")).expect("SFI0");
    let flags = u64::from_le_bytes(sfi0.data[..8].try_into().unwrap());
    assert_ne!(flags & 0x10_0000, 0, "SFI0 must declare Raytracing_Tier_1_1");
}

#[cfg(windows)]
#[test]
fn emitted_ray_query_validates_and_runs_on_rt_cores() {
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::*;
    use windows::core::Interface;

    let mut dxil = build_ray_query_dxil();
    if let Ok(mut v) = crate::emit::validator::Validator::load(
        crate::emit::validator::Validator::default_path().as_deref(),
    ) {
        v.validate(&mut dxil)
            .expect("dxil.dll must accept emitted RayQuery DXIL");
    } else {
        // A bare runner has no validator: what follows needs one.
        eprintln!("dxil.dll not found beside the test binary; skipped");
        return;
    }

    let Ok(host) = crate::emit::host::Host::new(false) else {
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
    if !tier_ok {
        eprintln!("no DXR 1.1 on the host GPU; skipped");
        return;
    }

    let make_buf = |heap: D3D12_HEAP_TYPE,
                    bytes: u64,
                    flags: D3D12_RESOURCE_FLAGS,
                    state: D3D12_RESOURCE_STATES|
     -> ID3D12Resource {
        let mut res: Option<ID3D12Resource> = None;
        unsafe {
            host.device
                .CreateCommittedResource(
                    &D3D12_HEAP_PROPERTIES {
                        Type: heap,
                        ..Default::default()
                    },
                    D3D12_HEAP_FLAG_NONE,
                    &D3D12_RESOURCE_DESC {
                        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                        Width: bytes.max(256),
                        Height: 1,
                        DepthOrArraySize: 1,
                        MipLevels: 1,
                        SampleDesc: DXGI_SAMPLE_DESC {
                            Count: 1,
                            Quality: 0,
                        },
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
        // Root signature: param 0 = SRV t240 space1 (TLAS), param 1 = UAV u0 space1.
        let params = [
            D3D12_ROOT_PARAMETER1 {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_SRV,
                Anonymous: D3D12_ROOT_PARAMETER1_0 {
                    Descriptor: D3D12_ROOT_DESCRIPTOR1 {
                        ShaderRegister: u32::from(SLOT_TLAS_BASE),
                        RegisterSpace: ROOT_CBV_SPACE,
                        Flags: D3D12_ROOT_DESCRIPTOR_FLAG_NONE,
                    },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            },
            D3D12_ROOT_PARAMETER1 {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_UAV,
                Anonymous: D3D12_ROOT_PARAMETER1_0 {
                    Descriptor: D3D12_ROOT_DESCRIPTOR1 {
                        ShaderRegister: 0,
                        RegisterSpace: ROOT_CBV_SPACE,
                        Flags: D3D12_ROOT_DESCRIPTOR_FLAG_NONE,
                    },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            },
        ];
        let rs_desc = D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
            Version: D3D_ROOT_SIGNATURE_VERSION_1_1,
            Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 {
                Desc_1_1: D3D12_ROOT_SIGNATURE_DESC1 {
                    NumParameters: params.len() as u32,
                    pParameters: params.as_ptr(),
                    ..Default::default()
                },
            },
        };
        let mut blob = None;
        D3D12SerializeVersionedRootSignature(&rs_desc, &mut blob, None).expect("serialize rs");
        let blob = blob.unwrap();
        let rs_bytes = std::slice::from_raw_parts(
            blob.GetBufferPointer().cast::<u8>(),
            blob.GetBufferSize(),
        );
        let root: ID3D12RootSignature =
            host.device.CreateRootSignature(0, rs_bytes).expect("create rs");
        let pso: ID3D12PipelineState = host
            .device
            .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                CS: D3D12_SHADER_BYTECODE {
                    pShaderBytecode: dxil.as_ptr().cast(),
                    BytecodeLength: dxil.len(),
                },
                ..Default::default()
            })
            .expect("create compute PSO from emitted RayQuery DXIL");

        // Geom 0 (NON-OPAQUE): z=0; Geom 1 (OPAQUE): z=2.
        // Our emitted shader commits non-opaque hits, so it MUST hit Geom 0 at t=2.0!
        let verts: [f32; 18] = [
            0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0,
            0.0, 0.0, 2.0, 1.0, 0.0, 2.0, 0.0, 1.0, 2.0,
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

        let geoms = [
            D3D12_RAYTRACING_GEOMETRY_DESC {
                Type: D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES,
                Flags: D3D12_RAYTRACING_GEOMETRY_FLAG_NONE,
                Anonymous: D3D12_RAYTRACING_GEOMETRY_DESC_0 {
                    Triangles: D3D12_RAYTRACING_GEOMETRY_TRIANGLES_DESC {
                        VertexFormat: DXGI_FORMAT_R32G32B32_FLOAT,
                        VertexCount: 3,
                        VertexBuffer: D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE {
                            StartAddress: vb.GetGPUVirtualAddress(),
                            StrideInBytes: 12,
                        },
                        ..Default::default()
                    },
                },
            },
            D3D12_RAYTRACING_GEOMETRY_DESC {
                Type: D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES,
                Flags: D3D12_RAYTRACING_GEOMETRY_FLAG_OPAQUE,
                Anonymous: D3D12_RAYTRACING_GEOMETRY_DESC_0 {
                    Triangles: D3D12_RAYTRACING_GEOMETRY_TRIANGLES_DESC {
                        VertexFormat: DXGI_FORMAT_R32G32B32_FLOAT,
                        VertexCount: 3,
                        VertexBuffer: D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE {
                            StartAddress: vb.GetGPUVirtualAddress() + 36,
                            StrideInBytes: 12,
                        },
                        ..Default::default()
                    },
                },
            },
        ];
        let blas_inputs = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
            Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_BOTTOM_LEVEL,
            Flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE,
            NumDescs: 2,
            DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
            Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 {
                pGeometryDescs: geoms.as_ptr(),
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
            _bitfield1: 0x4321 | (0xFF << 24),
            _bitfield2: 0x77,
            AccelerationStructure: blas_buf.GetGPUVirtualAddress(),
        };
        let inst_buf = make_buf(
            D3D12_HEAP_TYPE_UPLOAD,
            size_of_val(&inst) as u64,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_GENERIC_READ,
        );
        let mut ptr = std::ptr::null_mut();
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
        let out_uav = make_buf(
            D3D12_HEAP_TYPE_DEFAULT,
            256,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        );
        let readback = make_buf(
            D3D12_HEAP_TYPE_READBACK,
            256,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_COPY_DEST,
        );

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

        list.SetComputeRootSignature(&root);
        list.SetPipelineState(&pso);
        list.SetComputeRootShaderResourceView(0, tlas_buf.GetGPUVirtualAddress());
        list.SetComputeRootUnorderedAccessView(1, out_uav.GetGPUVirtualAddress());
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
        list.CopyBufferRegion(&readback, 0, &out_uav, 0, 48);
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
        let out = std::slice::from_raw_parts(rb_ptr.cast::<u32>(), 12).to_vec();
        readback.Unmap(0, None);

        assert_eq!(out[0], 1, "expected COMMITTED_TRIANGLE_HIT");
        let t = f32::from_bits(out[1]);
        let u = f32::from_bits(out[2]);
        let v = f32::from_bits(out[3]);
        assert!((t - 2.0).abs() < 1e-4, "expected non-opaque hit at t=2.0, got {t}");
        assert!((u - 0.25).abs() < 1e-4 && (v - 0.25).abs() < 1e-4, "bary=({u},{v})");
        assert_eq!(out[5], 0x4321, "InstanceID");
        assert_eq!(out[6], 0, "InstanceIndex");
        assert_eq!(out[7], 0x77, "InstanceContribution");
        assert_eq!(out[8], 0, "GeometryIndex (non-opaque geom 0 must win over opaque geom 1)");
        assert_eq!(out[9], 0, "PrimitiveIndex");
    }
}

#[test]
fn ray_query_matrix_opcodes_match_dxil_spec() {
    assert_eq!(rq_op::CANDIDATE_OBJ_TO_WORLD_3X4, 186);
    assert_eq!(rq_op::CANDIDATE_WORLD_TO_OBJ_3X4, 187);
    assert_eq!(rq_op::COMMITTED_OBJ_TO_WORLD_3X4, 188);
    assert_eq!(rq_op::COMMITTED_WORLD_TO_OBJ_3X4, 189);
}
